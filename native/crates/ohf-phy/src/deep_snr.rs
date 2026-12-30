//! `OHFD30` / `OHFD60` / `OHFD120` — Deep-SNR Asynchronous Narrowband Beacon & Telemetry PHY.
//!
//! Designed for −20 to −28 dB SNR (2500 Hz ref), single-frame legal identification + 6-char grid +
//! signed TX power + typed telemetry (zero WSPR Type-3 hash collisions), simultaneous 3-tier RX
//! inside a 200 Hz sub-band (default 2500–2700 Hz, above the 4 existing 500 Hz narrow slots), and
//! trivial continuous-phase 8-FSK transmission on Si5351 / microcontroller hardware.
//!
//! Wire format summary:
//! - Info payload: 120 bits (15 bytes)
//!   - `0..42`  : 8-char position-free Base-38 callsign (`" 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/"`)
//!   - `42..46` : 4-bit SSID (`0..=15`)
//!   - `46..71` : 25-bit 6-char Maidenhead grid (`0..18_662_400`) or `0x1FF_FFFF` (`NO_FIX`)
//!   - `71..76` : 5-bit TX power index (`-30..=+60 dBm` in `0/3/7` steps, `31 = N/A`)
//!   - `76..79` : 3-bit rolling sequence (`0..=7`)
//!   - `79..82` : 3-bit self-describing payload schema (`0..=7`)
//!   - `82..120`: 38-bit schema-specific telemetry / status payload
//! - Integrity: 24-bit `CRC-24Q` appended -> 144 message bits (18 bytes)
//! - FEC: Systematic `Z=8` `QC-LDPC(432, 144)` (exact rate 1/3, zero 4-cycles, 648-byte flash table)
//! - Whitening + Interleaving: 16-bit LFSR whitening + coprime permutation `(i * 137 + 19) % 432`
//! - Modulation: Gray-coded continuous-phase 8-FSK (144 data symbols + 4×7 Costas sync = 172 sym)
//! - Tiers (at 800 Hz complex baseband = 48 kHz ÷ 60):
//!   - `OHFD30`  : `T_sym = 160 ms`, `df = 6.2500 Hz`, `27.52 s`, 128-pt FFT
//!   - `OHFD60`  : `T_sym = 320 ms`, `df = 3.1250 Hz`, `55.04 s`, 256-pt FFT
//!   - `OHFD120` : `T_sym = 640 ms`, `df = 1.5625 Hz`, `110.08 s`, 512-pt FFT

use std::collections::VecDeque;
use std::f64::consts::TAU;
use std::sync::OnceLock;

use num_complex::Complex64;
use rustfft::FftPlanner;
use thiserror::Error;

use crate::blanker::{complex_excess_kurtosis, robust_rms_estimate};
use crate::framing::{crc24q, pack_maidenhead_grid, unpack_maidenhead_grid};

/// Complex baseband sample rate for OHFD processing (`48_000 / 60 = 800 Hz`).
pub const OHFD_BASEBAND_FS_HZ: f64 = 800.0;
/// Default USB-DATA center frequency (Hz), occupying `2500–2700 Hz` cleanly above narrow Slot 4.
pub const OHFD_DEFAULT_CENTER_HZ: f64 = 2_600.0;
/// Nominal sub-band width (Hz).
pub const OHFD_SUBBAND_BW_HZ: f64 = 200.0;

pub const OHFD_INFO_BITS: usize = 120;
pub const OHFD_INFO_BYTES: usize = 15;
pub const OHFD_CRC_BITS: usize = 24;
pub const OHFD_MSG_BITS: usize = 144;
pub const OHFD_MSG_BYTES: usize = 18;
pub const OHFD_CODE_BITS: usize = 432;
pub const OHFD_CODE_BYTES: usize = 54;
pub const OHFD_PARITY_BITS: usize = 288;
pub const OHFD_PARITY_BYTES: usize = 36;
pub const OHFD_DATA_SYMBOLS: usize = 144;
pub const OHFD_TOTAL_SYMBOLS: usize = 172;
pub const OHFD_SYNC_POSITIONS: [usize; 4] = [0, 55, 110, 165];

const CALL_ALPHABET: &[u8] = b" 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/";
const CALL_BASE: u64 = 38;
const CALL_CHARS_BASE: usize = 8;
const GRID_NO_FIX: u32 = 0x1FF_FFFF;
const GRID_MAX_VALID: u32 = 18 * 18 * 10 * 10 * 24 * 24;
const PWR_NA_IDX: u8 = 31;

/// Extended WSPR `0/3/7` power sequence covering `-30 dBm` (1 uW) through `+60 dBm` (1 kW).
/// Canonical 5-bit `OHFD` wire power table in dBm (`-30..=+60` in `0/3/7` steps; index `31` = N/A).
pub use ohf_proto::OHFD_POWER_TABLE_DBM;

/// 6-bit cleartext alphabet (`64` unique printable ASCII chars) for Schema 0/4 short text/tags.
const TEXT6_ALPHABET: &[u8; 64] =
    b" 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/-+.?!:#@*=_()[]<>,;^$%&'\"~";

/// 3-bit Gray mapping: binary `0..=7` -> 8-FSK tone index `0..=7`.
pub const GRAY8_ENC: [u8; 8] = [0, 1, 3, 2, 6, 7, 5, 4];
/// Inverse 3-bit Gray mapping: 8-FSK tone index `0..=7` -> 3-bit value `0..=7`.
pub const GRAY8_DEC: [u8; 8] = [0, 1, 3, 2, 7, 6, 4, 5];

/// Order-7 Costas sync arrays (`max pairwise cross-correlation <= 2`) identifying each OHFD tier.
pub const OHFD_COSTAS: [[u8; 7]; 3] = [
    [0, 1, 5, 3, 6, 2, 4], // OHFD30
    [0, 1, 6, 4, 3, 5, 2], // OHFD60
    [1, 3, 2, 5, 6, 0, 4], // OHFD120
];

/// `Z=8` `QC-LDPC(432, 144)` base parity-check matrix (`36` check block-rows, exact row weight `5`,
/// info col weight `4`, parity col weight `3`, zero 4-cycles, full-rank `H_p`, seed=114).
pub const OHFD_LDPC_H_BASE: [[(u8, u8); 5]; 36] = [
    [(7, 3), (18, 3), (33, 7), (45, 3), (46, 3)],
    [(9, 1), (12, 7), (17, 6), (35, 3), (49, 0)],
    [(5, 5), (7, 5), (19, 3), (28, 2), (42, 4)],
    [(14, 1), (18, 6), (19, 4), (20, 1), (21, 4)],
    [(6, 5), (8, 1), (37, 0), (45, 4), (48, 4)],
    [(3, 5), (11, 1), (26, 0), (30, 4), (37, 6)],
    [(3, 5), (14, 4), (23, 7), (24, 3), (41, 1)],
    [(8, 6), (11, 4), (17, 2), (21, 2), (29, 6)],
    [(4, 0), (9, 1), (10, 6), (41, 2), (52, 4)],
    [(13, 7), (20, 5), (48, 3), (50, 7), (53, 6)],
    [(2, 6), (6, 2), (19, 5), (43, 3), (47, 5)],
    [(5, 4), (11, 0), (12, 1), (32, 6), (40, 5)],
    [(1, 4), (2, 1), (11, 2), (39, 0), (51, 5)],
    [(17, 1), (22, 6), (42, 6), (44, 4), (50, 6)],
    [(7, 3), (8, 5), (35, 5), (39, 3), (43, 3)],
    [(14, 6), (15, 6), (28, 6), (45, 1), (51, 5)],
    [(20, 6), (25, 7), (26, 7), (29, 4), (40, 1)],
    [(15, 1), (16, 2), (17, 7), (18, 0), (41, 7)],
    [(12, 0), (13, 4), (23, 0), (36, 2), (47, 5)],
    [(14, 2), (27, 6), (42, 0), (43, 2), (46, 2)],
    [(1, 3), (5, 5), (8, 7), (25, 0), (33, 7)],
    [(5, 2), (10, 4), (13, 4), (30, 6), (39, 3)],
    [(0, 4), (31, 6), (33, 3), (35, 2), (36, 3)],
    [(3, 1), (4, 4), (12, 3), (25, 2), (48, 0)],
    [(1, 4), (6, 5), (16, 6), (22, 6), (34, 1)],
    [(0, 1), (13, 0), (21, 2), (32, 4), (34, 4)],
    [(0, 6), (9, 4), (26, 4), (44, 4), (51, 4)],
    [(2, 2), (9, 2), (16, 3), (38, 1), (50, 0)],
    [(22, 1), (37, 2), (47, 5), (52, 4), (53, 5)],
    [(4, 1), (24, 7), (31, 4), (32, 5), (53, 7)],
    [(4, 0), (6, 7), (27, 4), (30, 1), (38, 0)],
    [(2, 1), (7, 6), (24, 0), (34, 3), (40, 3)],
    [(0, 0), (15, 4), (38, 2), (49, 1), (52, 1)],
    [(10, 1), (15, 6), (23, 6), (27, 1), (31, 0)],
    [(3, 0), (10, 2), (16, 7), (28, 1), (49, 5)],
    [(1, 4), (29, 4), (36, 1), (44, 5), (46, 6)],
];

/// Exact 648-byte (`18 × 36`) circulant systematic generator matrix `P` for `G_sys = [I_144 | P]`.
/// Each byte is the first row of an `8 × 8` circulant block over GF(2) — directly portable to C99
/// / `JTEncode` PROGMEM flash.
pub const OHFD_LDPC_G_CIRC: [[u8; 36]; 18] = [
    [0xBC, 0x69, 0x6E, 0x56, 0xF5, 0x81, 0x46, 0x76, 0x34, 0x81, 0xA6, 0x65, 0x11, 0x63, 0x3B, 0xEC, 0xBE, 0x4D, 0x50, 0x94, 0x3A, 0x88, 0x76, 0x79, 0x1D, 0xBD, 0x72, 0x90, 0xE2, 0x06, 0xD9, 0x6A, 0x74, 0x44, 0x5E, 0xE4],
    [0xF8, 0xCD, 0x23, 0x4A, 0xD3, 0x14, 0x3D, 0x68, 0x0A, 0x73, 0x39, 0xA4, 0x60, 0xE3, 0xEC, 0xD8, 0x7E, 0x72, 0xFE, 0x30, 0xF7, 0x03, 0xD9, 0xF1, 0xA8, 0xCA, 0x52, 0xA2, 0xD7, 0x7F, 0xA1, 0x93, 0xEF, 0x58, 0x7C, 0x7A],
    [0x5B, 0x3C, 0xC9, 0x68, 0x1B, 0x02, 0x8D, 0x62, 0x9D, 0x9C, 0x73, 0x86, 0x42, 0xB9, 0x79, 0xC4, 0x63, 0xE6, 0x7A, 0xE6, 0x4D, 0x12, 0xF2, 0xB6, 0xC2, 0x89, 0x05, 0xE7, 0xF0, 0x5F, 0x89, 0x37, 0x98, 0x98, 0xAD, 0xE4],
    [0x15, 0xFA, 0x4D, 0x07, 0x28, 0xCE, 0x64, 0xBD, 0x33, 0x65, 0xF9, 0x70, 0x6F, 0x79, 0xC4, 0x7B, 0x05, 0x73, 0x09, 0x57, 0x88, 0x7B, 0x89, 0x2A, 0x03, 0xB6, 0xE8, 0x82, 0x20, 0x57, 0xF7, 0x9B, 0x11, 0xDB, 0x8A, 0x7A],
    [0x63, 0xF1, 0xD6, 0xA6, 0xD5, 0x55, 0xE4, 0xD2, 0x6C, 0x82, 0xC2, 0x6A, 0x31, 0x50, 0x13, 0xA5, 0xBA, 0x85, 0xE5, 0xFD, 0xCA, 0x89, 0x26, 0xC6, 0x48, 0x9F, 0x20, 0x9C, 0xA5, 0x16, 0x43, 0x2C, 0x95, 0x4C, 0xB9, 0x28],
    [0xAF, 0x5A, 0xEF, 0x19, 0x96, 0xA0, 0xDD, 0x86, 0xE6, 0x95, 0x1C, 0x91, 0x29, 0x03, 0x94, 0x2D, 0xD2, 0x38, 0x29, 0xD1, 0x0B, 0x09, 0x69, 0x5F, 0x2B, 0xE9, 0xAE, 0x07, 0x7A, 0x20, 0x1A, 0xC1, 0x16, 0x48, 0xD7, 0x98],
    [0x1F, 0xE7, 0x58, 0x90, 0x62, 0xBA, 0x24, 0x62, 0x6C, 0xE1, 0x9C, 0x09, 0xBE, 0x6D, 0x60, 0xC4, 0x44, 0x39, 0x33, 0x1E, 0x23, 0xF5, 0xC0, 0x3E, 0xD4, 0x11, 0xC3, 0x69, 0x3A, 0xB3, 0x89, 0xC9, 0x46, 0xAF, 0x8F, 0x91],
    [0x24, 0x8C, 0x2B, 0x79, 0x10, 0x7E, 0xF5, 0x5D, 0xD8, 0x35, 0x1A, 0x97, 0x45, 0xF5, 0x5C, 0xBA, 0x02, 0x34, 0x0F, 0x32, 0xD9, 0x2A, 0xB8, 0x48, 0xC1, 0x7A, 0x89, 0x56, 0x59, 0x12, 0x75, 0xA1, 0xB3, 0x51, 0x12, 0x5C],
    [0x84, 0x84, 0xC2, 0xCE, 0x21, 0xA1, 0x58, 0x92, 0xC2, 0xDB, 0x57, 0x6C, 0x13, 0xDF, 0x97, 0xA5, 0x24, 0xAE, 0x0C, 0xCF, 0x9B, 0x98, 0x2F, 0x09, 0x97, 0x20, 0x06, 0xA6, 0x78, 0x8C, 0x4A, 0x75, 0x37, 0xC4, 0x42, 0x46],
    [0x85, 0xD8, 0x05, 0x6E, 0x9D, 0xDD, 0x1F, 0x37, 0x28, 0x56, 0xB6, 0xE6, 0xDC, 0xDB, 0x28, 0x6E, 0xB3, 0x4D, 0x16, 0x97, 0xDC, 0xE6, 0x50, 0x0B, 0xC1, 0xD3, 0x9F, 0xA5, 0xC6, 0x2C, 0xDC, 0x6B, 0xBB, 0x37, 0xD2, 0x6E],
    [0x23, 0x75, 0x20, 0xFD, 0x22, 0x00, 0x91, 0x11, 0x23, 0xB3, 0x60, 0xDF, 0xFC, 0x66, 0x3B, 0x22, 0x44, 0xC2, 0x70, 0xB3, 0xC2, 0xE6, 0x76, 0x46, 0xA2, 0xED, 0x14, 0x7F, 0x7E, 0x0E, 0x44, 0x16, 0x85, 0x37, 0x93, 0x93],
    [0x41, 0xC7, 0xCA, 0x9B, 0xD5, 0x09, 0x30, 0x6F, 0xCB, 0xCB, 0x70, 0x99, 0xB7, 0xD5, 0x5C, 0xDE, 0xBA, 0xE0, 0x00, 0xC6, 0xD3, 0xBD, 0xBC, 0x82, 0xFF, 0x3E, 0x36, 0xD1, 0x7D, 0x48, 0xBD, 0x07, 0xA7, 0xFD, 0xA0, 0x9D],
    [0x97, 0x2F, 0xAD, 0xC4, 0x69, 0x32, 0xE8, 0xF6, 0x69, 0x05, 0x2C, 0x4C, 0x6A, 0x86, 0x1C, 0xED, 0x2D, 0x50, 0xF1, 0x3F, 0x84, 0x53, 0x30, 0x2F, 0x9C, 0x12, 0xF3, 0x2C, 0x65, 0xAB, 0xDF, 0xC2, 0x09, 0x9A, 0xCB, 0x3F],
    [0xA1, 0x5B, 0x29, 0xF8, 0x96, 0x80, 0xD8, 0x85, 0xC7, 0xD1, 0x3B, 0x8F, 0x56, 0x83, 0xE4, 0x0B, 0xD2, 0x76, 0x2C, 0x8A, 0xB1, 0xB3, 0xC9, 0x43, 0x63, 0x6A, 0x5A, 0xBE, 0xAF, 0xC1, 0x16, 0xB3, 0x63, 0x9D, 0xD0, 0x91],
    [0x58, 0xF9, 0x70, 0x86, 0xBB, 0xBF, 0xD6, 0xF7, 0x74, 0x5F, 0x96, 0x68, 0xAB, 0x51, 0xD6, 0xEF, 0x77, 0x2D, 0xF3, 0x3B, 0xA2, 0x5D, 0xAD, 0xB0, 0x59, 0xE9, 0x9E, 0x6C, 0xCA, 0x83, 0xDF, 0x69, 0x45, 0xEA, 0x2C, 0x49],
    [0x2B, 0x80, 0x5E, 0xE7, 0x85, 0x40, 0x11, 0x13, 0xB9, 0xCF, 0x91, 0x7E, 0x7C, 0xAF, 0x49, 0x26, 0xB0, 0x23, 0xCA, 0xF9, 0x04, 0xE3, 0x92, 0x54, 0x24, 0x6F, 0xA6, 0xD3, 0x9A, 0x5B, 0x4C, 0x19, 0x08, 0x1F, 0x15, 0xB6],
    [0xA1, 0xA6, 0x0C, 0xA1, 0xD7, 0xEA, 0x7F, 0x5F, 0x0E, 0xC1, 0xF7, 0x1A, 0x25, 0x39, 0x82, 0xBE, 0xEA, 0xAF, 0xA0, 0x71, 0x56, 0x29, 0x05, 0x47, 0xAE, 0x97, 0x47, 0x6A, 0x20, 0x43, 0x7D, 0x7D, 0xA8, 0x49, 0xD1, 0xF8],
    [0x69, 0xB8, 0xD5, 0xA7, 0x9E, 0x9A, 0x3D, 0x55, 0x20, 0x4D, 0xEA, 0x72, 0xE4, 0x3C, 0x3A, 0xAA, 0xD3, 0xD1, 0xA3, 0xB9, 0x1D, 0x27, 0x74, 0x52, 0xE6, 0x60, 0x19, 0xCE, 0x0D, 0xA0, 0x55, 0xAE, 0x3A, 0x39, 0x94, 0x34],
];

#[derive(Debug, Error)]
pub enum OhfdError {
    #[error("invalid OHFD callsign '{0}'")]
    InvalidCallsign(String),
    #[error("invalid OHFD SSID {0} (must be 0..=15)")]
    InvalidSsid(u8),
    #[error("invalid Maidenhead grid '{0}'")]
    InvalidGrid(String),
    #[error("invalid OHFD payload: {0}")]
    InvalidPayload(String),
}

/// Deep-SNR duration / tone-spacing tier (`OHFD30` / `OHFD60` / `OHFD120`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OhfdTier {
    Ohfd30 = 0,
    Ohfd60 = 1,
    Ohfd120 = 2,
}

impl OhfdTier {
    pub const ALL: [OhfdTier; 3] = [Self::Ohfd30, Self::Ohfd60, Self::Ohfd120];

    pub fn mode_name(self) -> &'static str {
        match self {
            Self::Ohfd30 => "OHFD30",
            Self::Ohfd60 => "OHFD60",
            Self::Ohfd120 => "OHFD120",
        }
    }

    pub fn idx(self) -> usize {
        self as usize
    }

    /// Samples per symbol at `800 Hz` baseband (exact power of 2: `128`, `256`, `512`).
    pub fn samples_per_symbol_800hz(self) -> usize {
        match self {
            Self::Ohfd30 => 128,
            Self::Ohfd60 => 256,
            Self::Ohfd120 => 512,
        }
    }

    /// Symbol duration in seconds (`0.16`, `0.32`, `0.64`).
    pub fn symbol_sec(self) -> f64 {
        (self.samples_per_symbol_800hz() as f64) / OHFD_BASEBAND_FS_HZ
    }

    /// Orthogonal tone spacing `df = 1 / T_sym` (`6.25`, `3.125`, `1.5625` Hz).
    pub fn tone_spacing_hz(self) -> f64 {
        1.0 / self.symbol_sec()
    }

    /// Occupied 8-FSK bandwidth (`8 * df`: `50`, `25`, `12.5` Hz).
    pub fn bandwidth_hz(self) -> f64 {
        8.0 * self.tone_spacing_hz()
    }

    /// Exact frame duration in seconds (`27.52`, `55.04`, `110.08` s).
    pub fn frame_duration_sec(self) -> f64 {
        (OHFD_TOTAL_SYMBOLS as f64) * self.symbol_sec()
    }

    /// Exact frame length in 800 Hz baseband samples.
    pub fn frame_samples_800hz(self) -> usize {
        OHFD_TOTAL_SYMBOLS * self.samples_per_symbol_800hz()
    }

    /// Order-7 Costas sync array unique to this tier.
    pub fn costas(self) -> [u8; 7] {
        OHFD_COSTAS[self.idx()]
    }
}

/// One contiguous frequency-table segment for the 15-bit `OHFD` Schema 5 / 7.1 `freq_idx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OhfdFreqSegment {
    pub band: &'static str,
    pub start_hz: u32,
    pub step_hz: u32,
    pub count: u16,
}

/// Sentinel 15-bit `freq_idx` meaning no frequency / N/A (`0x7FFF`).
pub const OHFD_FREQ_IDX_NA: u16 = 0x7FFF;

/// Canonical 21-segment amateur cross-band frequency table (`160m`–`70cm`, `32,322` channels).
///
/// Pure integer table (zero division on microcontrollers): exact `100 Hz` steps across all HF
/// bands `160m–12m`, `10m` CW/Digi/SSB, `6m` CW/SSB/Digi, and `2m` weak-signal (`144.000–144.350 MHz`),
/// plus `5 kHz` / `12.5 kHz` FM simplex channels on `10m`, `6m`, `2m`, and `70cm`.
pub const OHFD_SPOT_FREQ_SEGMENTS: &[OhfdFreqSegment] = &[
    OhfdFreqSegment { band: "160m", start_hz:   1_800_000, step_hz:    100, count: 2_001 }, // 1.800–2.000 MHz
    OhfdFreqSegment { band: "80m",  start_hz:   3_500_000, step_hz:    100, count: 5_001 }, // 3.500–4.000 MHz
    OhfdFreqSegment { band: "60m",  start_hz:   5_250_000, step_hz:    100, count: 1_601 }, // 5.250–5.410 MHz
    OhfdFreqSegment { band: "40m",  start_hz:   7_000_000, step_hz:    100, count: 3_001 }, // 7.000–7.300 MHz
    OhfdFreqSegment { band: "30m",  start_hz:  10_100_000, step_hz:    100, count:   501 }, // 10.100–10.150 MHz
    OhfdFreqSegment { band: "20m",  start_hz:  14_000_000, step_hz:    100, count: 3_501 }, // 14.000–14.350 MHz
    OhfdFreqSegment { band: "17m",  start_hz:  18_068_000, step_hz:    100, count: 1_001 }, // 18.068–18.168 MHz
    OhfdFreqSegment { band: "15m",  start_hz:  21_000_000, step_hz:    100, count: 4_501 }, // 21.000–21.450 MHz
    OhfdFreqSegment { band: "12m",  start_hz:  24_890_000, step_hz:    100, count: 1_001 }, // 24.890–24.990 MHz
    OhfdFreqSegment { band: "10m",  start_hz:  28_000_000, step_hz:    100, count: 2_001 }, // 28.000–28.200 MHz CW/Digi
    OhfdFreqSegment { band: "10m",  start_hz:  28_300_000, step_hz:    100, count: 2_001 }, // 28.300–28.500 MHz SSB
    OhfdFreqSegment { band: "10m",  start_hz:  29_500_000, step_hz:  5_000, count:    41 }, // 29.500–29.700 MHz FM
    OhfdFreqSegment { band: "6m",   start_hz:  50_000_000, step_hz:    100, count: 1_501 }, // 50.000–50.150 MHz CW/SSB
    OhfdFreqSegment { band: "6m",   start_hz:  50_250_000, step_hz:    100, count: 1_001 }, // 50.250–50.350 MHz Digi/SSB
    OhfdFreqSegment { band: "6m",   start_hz:  52_500_000, step_hz:  5_000, count:    21 }, // 52.500–52.600 MHz FM
    OhfdFreqSegment { band: "2m",   start_hz: 144_000_000, step_hz:    100, count: 3_501 }, // 144.000–144.350 MHz Weak-Sig
    OhfdFreqSegment { band: "2m",   start_hz: 145_200_000, step_hz: 12_500, count:    33 }, // 145.200–145.600 MHz FM R1/R3
    OhfdFreqSegment { band: "2m",   start_hz: 146_400_000, step_hz:  5_000, count:    41 }, // 146.400–146.600 MHz FM R2
    OhfdFreqSegment { band: "2m",   start_hz: 147_420_000, step_hz:  5_000, count:    34 }, // 147.420–147.585 MHz FM R2
    OhfdFreqSegment { band: "70cm", start_hz: 433_400_000, step_hz: 12_500, count:    17 }, // 433.400–433.600 MHz FM R1
    OhfdFreqSegment { band: "70cm", start_hz: 446_000_000, step_hz:  5_000, count:    21 }, // 446.000–446.100 MHz FM R2
];

/// Total valid channel count in [`OHFD_SPOT_FREQ_SEGMENTS`] (`32,322`).
pub const OHFD_SPOT_FREQ_COUNT: u16 = 32_322;

/// Map an RF frequency in Hz to its nearest 15-bit `OHFD` `freq_idx` (`None` if out of band).
pub fn ohfd_freq_hz_to_idx(freq_hz: u32) -> Option<u16> {
    let mut base: u32 = 0;
    for seg in OHFD_SPOT_FREQ_SEGMENTS {
        let end_hz = seg.start_hz + ((seg.count as u32) - 1) * seg.step_hz;
        if freq_hz >= seg.start_hz && freq_hz <= end_hz {
            let offset = (freq_hz - seg.start_hz + seg.step_hz / 2) / seg.step_hz;
            if offset < (seg.count as u32) {
                return Some((base + offset) as u16);
            }
        }
        base += seg.count as u32;
    }
    None
}

/// Map a 15-bit `OHFD` `freq_idx` back to `(band_name, freq_hz)` (`None` for N/A or reserved).
pub fn ohfd_idx_to_band_freq_hz(idx: u16) -> Option<(&'static str, u32)> {
    if idx >= OHFD_SPOT_FREQ_COUNT {
        return None;
    }
    let mut rem = idx as u32;
    for seg in OHFD_SPOT_FREQ_SEGMENTS {
        if rem < (seg.count as u32) {
            return Some((seg.band, seg.start_hz + rem * seg.step_hz));
        }
        rem -= seg.count as u32;
    }
    None
}

/// Map a 15-bit `OHFD` `freq_idx` back to its RF frequency in Hz (`None` for N/A or reserved).
pub fn ohfd_idx_to_freq_hz(idx: u16) -> Option<u32> {
    ohfd_idx_to_band_freq_hz(idx).map(|(_, f)| f)
}

/// Quantize a balloon altitude in meters into the 10-bit Schema 1 piecewise code:
/// - `0..=799` → `0..=15,980 m` in `20 m` steps (U4B pico-balloon precision),
/// - `800..=1022` → `16,000..=42,640 m` in `120 m` steps (stratospheric latex HABs),
/// - `1023` → N/A.
pub fn pack_balloon_altitude_m(alt_m: Option<u16>) -> u16 {
    let Some(m) = alt_m else {
        return 1023;
    };
    if m < 15_990 {
        (((m as u32) + 10) / 20).min(799) as u16
    } else {
        (800 + ((m.saturating_sub(16_000) as u32) + 60) / 120).min(1022) as u16
    }
}

/// Decode a 10-bit Schema 1 piecewise altitude code back into meters (`1023` = `None`).
pub fn unpack_balloon_altitude_m(raw: u16) -> Option<u16> {
    let r = raw & 0x3FF;
    if r == 1023 {
        None
    } else if r < 800 {
        Some(r * 20)
    } else {
        Some(16_000 + (r - 800) * 120)
    }
}

/// Schema 1 GPS time / fix status (`5` bits).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OhfdBalloonGpsTime {
    /// Live GPS fix quantized to an even UTC second (`0, 2, 4, ..., 58` stored as `even_sec`).
    LiveEvenSec(u8),
    /// Stale or cached GPS fix (`raw == 30`, excluded from SondeHub & live APRS position plots).
    Stale,
    /// No GPS lock / N/A (`raw == 31`).
    NoFix,
}

impl OhfdBalloonGpsTime {
    pub fn is_live(self) -> bool {
        matches!(self, Self::LiveEvenSec(_))
    }

    pub fn even_sec(self) -> Option<u8> {
        match self {
            Self::LiveEvenSec(s) => Some(s),
            Self::Stale | Self::NoFix => None,
        }
    }
}

/// Top-12 non-US POTA entities with dedicated 14-bit (`0..=16,383`) blocks in Schema 5 `activity_ref`.
pub const OHFD_POTA_TOP12_ENTITIES: [&str; 12] = [
    "CA", "GB", "DE", "AU", "JP", "FR", "IT", "ES", "PL", "NL", "SE", "NZ",
];

/// 4-bit operating mode code for Schema 5 (`SelfSpot`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum OhfdSpotMode {
    Cw = 0,
    Ssb = 1,
    Fm = 2,
    Am = 3,
    Ohf500 = 4,
    Ohf2800 = 5,
    Ft8 = 6,
    Ft4 = 7,
    Js8 = 8,
    Jtty = 9,
    Rtty = 10,
    Psk = 11,
    Olivia = 12,
    Reserved13 = 13,
    Other = 14,
    Qrt = 15,
}

impl OhfdSpotMode {
    pub fn from_u8(v: u8) -> Self {
        match v & 0x0F {
            0 => Self::Cw,
            1 => Self::Ssb,
            2 => Self::Fm,
            3 => Self::Am,
            4 => Self::Ohf500,
            5 => Self::Ohf2800,
            6 => Self::Ft8,
            7 => Self::Ft4,
            8 => Self::Js8,
            9 => Self::Jtty,
            10 => Self::Rtty,
            11 => Self::Psk,
            12 => Self::Olivia,
            13 => Self::Reserved13,
            14 => Self::Other,
            _ => Self::Qrt,
        }
    }

    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Cw => "CW",
            Self::Ssb => "SSB",
            Self::Fm => "FM",
            Self::Am => "AM",
            Self::Ohf500 => "OHF500",
            Self::Ohf2800 => "OHF2800",
            Self::Ft8 => "FT8",
            Self::Ft4 => "FT4",
            Self::Js8 => "JS8",
            Self::Jtty => "JTTY",
            Self::Rtty => "RTTY",
            Self::Psk => "PSK",
            Self::Olivia => "OLIVIA",
            Self::Reserved13 => "RESERVED",
            Self::Other => "OTHER",
            Self::Qrt => "QRT",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "CW" => Some(Self::Cw),
            "SSB" | "USB" | "LSB" => Some(Self::Ssb),
            "FM" => Some(Self::Fm),
            "AM" => Some(Self::Am),
            "OHF500" | "NARROW" => Some(Self::Ohf500),
            "OHF2800" | "WIDE" => Some(Self::Ohf2800),
            "FT8" => Some(Self::Ft8),
            "FT4" => Some(Self::Ft4),
            "JS8" | "JS8CALL" => Some(Self::Js8),
            "JTTY" => Some(Self::Jtty),
            "RTTY" => Some(Self::Rtty),
            "PSK" | "PSK31" | "BPSK31" => Some(Self::Psk),
            "OLIVIA" | "MFSK" => Some(Self::Olivia),
            "OTHER" | "SEE_TEXT" => Some(Self::Other),
            "QRT" => Some(Self::Qrt),
            _ => None,
        }
    }
}

/// 19-bit hex-partitioned program/activity reference for Schema 5 (`SelfSpot`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OhfdActivityRef {
    /// `0x00000..=0x0FFFF`: POTA US (`US-0000` .. `US-65535`).
    PotaUs(u16),
    /// `0x10000..=0x3FFFF`: POTA Top-12 entity (`entity_idx 0..=11`, `num 0..=16,383`).
    PotaEntity { entity_idx: u8, num: u16 },
    /// `0x40000..=0x4FFFF`: POTA global (entity inferred from `grid6` / callsign prefix, `0..=65,535`).
    PotaGlobal(u16),
    /// `0x50000..=0x7BFFF`: SOTA global summit table index (`0..=180,223`).
    Sota(u32),
    /// `0x7C000..=0x7EFFF`: WWFF park number (`0..=12,287`, prefix inferred from `grid6`).
    Wwff(u16),
    /// `0x7F000`: General CQ (no award program).
    GeneralCq,
    /// `0x7F001..=0x7F004`: `OHF500` narrow slot `1..=4` rendezvous.
    Ohf500Slot(u8),
    /// `0x7F005`: `OHF2800` wide rendezvous.
    Ohf2800Rendezvous,
    /// `0x7F006`: Program reference carried in paired Schema 4 (`category=1`) frame.
    SeePairedText,
    /// `0x7F007..=0x7FFFE`: Reserved for future award programs.
    Reserved(u32),
    /// `0x7FFFF`: None / N/A.
    None,
}

impl OhfdActivityRef {
    pub fn pack_19(self) -> Result<u32, OhfdError> {
        match self {
            Self::PotaUs(n) => Ok(n as u32),
            Self::PotaEntity { entity_idx, num } => {
                if entity_idx >= 12 || num > 0x3FFF {
                    return Err(OhfdError::InvalidPayload(format!(
                        "invalid POTA entity ({entity_idx}, {num})"
                    )));
                }
                Ok(0x10000 + ((entity_idx as u32) << 14) + (num as u32))
            }
            Self::PotaGlobal(n) => Ok(0x40000 | (n as u32)),
            Self::Sota(id) => {
                if id > 180_223 {
                    return Err(OhfdError::InvalidPayload(format!("SOTA id {id} > 180223")));
                }
                Ok(0x50000 + id)
            }
            Self::Wwff(n) => {
                if n > 12_287 {
                    return Err(OhfdError::InvalidPayload(format!("WWFF num {n} > 12287")));
                }
                Ok(0x7C000 + (n as u32))
            }
            Self::GeneralCq => Ok(0x7F000),
            Self::Ohf500Slot(slot) => {
                if !(1..=4).contains(&slot) {
                    return Err(OhfdError::InvalidPayload(format!(
                        "OHF500 slot {slot} not in 1..=4"
                    )));
                }
                Ok(0x7F000 + (slot as u32))
            }
            Self::Ohf2800Rendezvous => Ok(0x7F005),
            Self::SeePairedText => Ok(0x7F006),
            Self::Reserved(raw) => {
                if !(0x7F007..=0x7FFFE).contains(&raw) {
                    return Err(OhfdError::InvalidPayload(format!(
                        "reserved activity_ref 0x{raw:05X} out of range"
                    )));
                }
                Ok(raw)
            }
            Self::None => Ok(0x7FFFF),
        }
    }

    pub fn unpack_19(raw: u32) -> Self {
        let v = raw & 0x7FFFF;
        match v {
            0x00000..=0x0FFFF => Self::PotaUs(v as u16),
            0x10000..=0x3FFFF => Self::PotaEntity {
                entity_idx: ((v - 0x10000) >> 14) as u8,
                num: (v & 0x3FFF) as u16,
            },
            0x40000..=0x4FFFF => Self::PotaGlobal((v & 0xFFFF) as u16),
            0x50000..=0x7BFFF => Self::Sota(v - 0x50000),
            0x7C000..=0x7EFFF => Self::Wwff((v - 0x7C000) as u16),
            0x7F000 => Self::GeneralCq,
            0x7F001..=0x7F004 => Self::Ohf500Slot((v - 0x7F000) as u8),
            0x7F005 => Self::Ohf2800Rendezvous,
            0x7F006 => Self::SeePairedText,
            0x7FFFF => Self::None,
            other => Self::Reserved(other),
        }
    }

    pub fn display_ref(self) -> String {
        match self {
            Self::PotaUs(n) => format!("US-{n:04}"),
            Self::PotaEntity { entity_idx, num } => {
                let code = OHFD_POTA_TOP12_ENTITIES
                    .get(entity_idx as usize)
                    .copied()
                    .unwrap_or("XX");
                format!("{code}-{num:04}")
            }
            Self::PotaGlobal(n) => format!("POTA-{n:04}"),
            Self::Sota(id) => format!("SOTA#{id}"),
            Self::Wwff(n) => format!("WWFF-{n:04}"),
            Self::GeneralCq => "CQ".to_owned(),
            Self::Ohf500Slot(s) => format!("OHF500-S{s}"),
            Self::Ohf2800Rendezvous => "OHF2800".to_owned(),
            Self::SeePairedText => "SEE_TEXT".to_owned(),
            Self::Reserved(r) => format!("RSVD-0x{r:05X}"),
            Self::None => String::new(),
        }
    }

    /// Parse human-readable POTA/CQ/OHF500 reference strings (e.g. `"US-3186"`, `"CA-0123"`,
    /// `"POTA-4567"`, `"SOTA#1234"`, `"WWFF-0123"`, `"CQ"`, `"OHF500-S2"`, `"OHF2800"`, `"SEE_TEXT"`).
    pub fn parse_str(s: &str) -> Option<Self> {
        let up = s.trim().to_ascii_uppercase();
        if up.is_empty() || up == "NONE" {
            return Some(Self::None);
        }
        if up == "CQ" {
            return Some(Self::GeneralCq);
        }
        if up == "OHF2800" {
            return Some(Self::Ohf2800Rendezvous);
        }
        if up == "SEE_TEXT" {
            return Some(Self::SeePairedText);
        }
        if let Some(slot_s) = up.strip_prefix("OHF500-S") {
            let slot: u8 = slot_s.parse().ok()?;
            return (1..=4).contains(&slot).then_some(Self::Ohf500Slot(slot));
        }
        if let Some(id_s) = up.strip_prefix("SOTA#") {
            let id: u32 = id_s.parse().ok()?;
            return (id <= 180_223).then_some(Self::Sota(id));
        }
        if let Some(n_s) = up.strip_prefix("WWFF-") {
            let n: u16 = n_s.parse().ok()?;
            return (n <= 12_287).then_some(Self::Wwff(n));
        }
        if let Some(n_s) = up.strip_prefix("POTA-") {
            let n: u16 = n_s.parse().ok()?;
            return Some(Self::PotaGlobal(n));
        }
        if let Some((prefix, num_s)) = up.split_once('-') {
            let num: u16 = num_s.parse().ok()?;
            if prefix == "US" || prefix == "K" {
                return Some(Self::PotaUs(num));
            }
            if let Some(idx) = OHFD_POTA_TOP12_ENTITIES.iter().position(|&e| e == prefix) {
                if num <= 0x3FFF {
                    return Some(Self::PotaEntity {
                        entity_idx: idx as u8,
                        num,
                    });
                }
                return Some(Self::PotaGlobal(num));
            }
        }
        None
    }
}

/// Human-readable label for Schema 6 4-bit `check_in_status` (`0..=15`).
pub fn ohfd_checkin_status_label(code: u8) -> &'static str {
    match code & 0x0F {
        0 => "NONE",
        1 => "OK",
        2 => "CAMPED",
        3 => "MOVING",
        4 => "DELAYED",
        5 => "LOW_BATT",
        6 => "WX_HOLD",
        7 => "ASSIST",
        8 => "SOS",
        _ => "RESERVED",
    }
}

/// Human-readable label for Schema 7.0 3-bit `reason` (`0..=7`).
pub fn ohfd_page_ack_reason_label(code: u8) -> &'static str {
    match code & 0x07 {
        0 => "QSO_REQ",
        1 => "MAIL_WAITING",
        2 => "OHF500_NOW",
        3 => "SKED_NOW",
        4 => "SPOT_OK",
        5 => "SPOT_REJECTED",
        6 => "CHECKIN_OK",
        _ => "EMCOMM_ACK",
    }
}

/// Human-readable label for Schema 7.1 3-bit `net_mode` (`0..=7`).
pub fn ohfd_emcomm_net_mode_label(code: u8) -> &'static str {
    match code & 0x07 {
        0 => "FM",
        1 => "SSB",
        2 => "CW",
        3 => "OHF500",
        4 => "OHF2800",
        5 => "JS8",
        6 => "WINLINK",
        _ => "OTHER",
    }
}

/// Sub-typed 35-bit control-plane payload carried inside Schema 7 (`3 b sub_id + 35 b body`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OhfdControlPayload {
    /// Sub-type `7.0`: Wake-On-HF Direct Page & Closed-Loop ACK.
    PageAck {
        /// Unhashed 1..=6 char Base-38 target callsign.
        target_call: String,
        /// 3-bit reason (`0=QSO_REQ..7=EMCOMM_ACK`).
        reason: u8,
    },
    /// Sub-type `7.1`: EmComm / Grid-Down SitRep.
    EmcommSitrep {
        /// 4-bit severity (`0=GREEN, 1=YELLOW, 2=ORANGE, 3=RED, 4..=15 reserved`).
        severity: u8,
        /// 4-bit needs bitmask (`0x1=POWER_OUT, 0x2=WATER_NEED, 0x4=MED_NEED, 0x8=COMMS_ONLY`).
        needs_mask: u8,
        /// 4-bit headcount bucket (`0=N/A, 1=1, 2=2, 3=3-5, 4=6-10, 5=11-25, 6=26-50, 7=51-100, 8=101-250, 9=251+`).
        headcount_bucket: u8,
        /// Battery voltage in decivolts (`0..=150` = `0.0..=15.0 V` in 0.5 V steps; `None` = N/A).
        battery_dv: Option<u8>,
        /// Optional local net frequency index (reuses Schema 5's 15-bit table; `None` = N/A).
        net_freq_idx: Option<u16>,
        /// 3-bit local net mode (`0=FM, 1=SSB, 2=CW, 3=OHF500, 4=OHF2800, 5=JS8, 6=WINLINK, 7=OTHER`).
        net_mode: u8,
    },
    /// Sub-type `7.2`: Extended 9..=11 char compound callsign continuation (chars 9..=11 + caps + aux11).
    ExtendedCall {
        call_suffix: String,
        caps: u8,
        aux11: u16,
    },
    /// Sub-types `7.3..=7.6`: Reserved for post-v1.0 growth.
    Reserved { sub_id: u8, bits35: u64 },
    /// Sub-type `7.7`: Cleartext 35-bit experimental payload.
    Raw { bits35: u64 },
}

/// Schema-tagged 38-bit typed telemetry/status payload (`schema 0..=7`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OhfdPayload {
    /// Schema 0: Propagation beacon & station capability status.
    Beacon {
        /// `ohf_proto::beacon_caps` bitmask.
        caps: u8,
        /// Up to 5 chars of 6-bit text tag (e.g. `"POTA"`, `"QRP"`, `"14115"`).
        tag: String,
    },
    /// Schema 1: High-altitude balloon / pico-balloon tracker (SondeHub-mergeable UTC + U4B precision).
    Balloon {
        /// 5-bit GPS fix / quantized even UTC second (`LiveEvenSec(0..=58)`, `Stale`, or `NoFix`).
        gps_time: OhfdBalloonGpsTime,
        /// Optional 7th & 8th Maidenhead digits (`0..=99`, `None` = not present).
        grid8_suffix: Option<u8>,
        /// Altitude in meters (piecewise: 20 m steps `0..=15,980 m`, 120 m steps `16,000..=42,640 m`; `None` = N/A).
        altitude_m: Option<u16>,
        /// Temperature in Celsius (`-70..=+54` in 2 C steps, `None` = N/A).
        temp_c: Option<i8>,
        /// Battery/solar voltage in millivolts (`1800..=5520` in 60 mV steps, `None` = N/A).
        voltage_mv: Option<u16>,
        /// Groundspeed in knots (`0..=168` in 12 kt steps, `None` = N/A).
        speed_kt: Option<u8>,
    },
    /// Schema 2: Weather / remote repeater / solar site monitor (`0.5 °C` temp, `930–1056 hPa`).
    Weather {
        /// Supply voltage in decivolts (`0..=252` = `0.0..=25.2 V` in 0.2 V steps, `None` = N/A).
        voltage_dv: Option<u8>,
        /// Temperature in tenths of a degree Celsius (`-450..=+820` = `-45.0..=+82.0 °C`, quantized to 0.5 °C steps; `None` = N/A).
        temp_tenths_c: Option<i16>,
        /// Barometric pressure in hPa (`930..=1056` in 1 hPa steps, `None` = N/A).
        pressure_hpa: Option<u16>,
        /// Relative humidity percent (`0..=100` in 2% steps, `None` = N/A).
        humidity_pct: Option<u8>,
        /// Wind speed in knots (`0..=60` in 2 kt steps, `None` = N/A).
        wind_kt: Option<u8>,
        /// 5-bit health/alarm mask (`0..=31`: `MAINS_OK`, `SOLAR_CHG`, `LOW_BATT`, `TEMP_ALM`, `AUX_ALM`).
        alarm_flags: u8,
    },
    /// Schema 3: Generic APRS `T#` telemetry (4 × 8-bit channels + 6 digital status bits).
    AprsTelemetry {
        ch: [u8; 4],
        digital_bits: u8,
    },
    /// Schema 4: Short cleartext / POTA / SOTA / EmComm tag (up to 6 chars + 2-bit category).
    ShortText {
        category: u8,
        text: String,
    },
    /// Schema 5: Universal cross-band Self-Spot & Rendezvous (`160m–70cm`, 4-bit mode, 19-bit POTA/SOTA/WWFF/CQ ref).
    SelfSpot {
        /// 15-bit cross-band frequency index (`0..=32,321`; `None` encodes `0x7FFF` = N/A).
        freq_idx: Option<u16>,
        /// 4-bit operating mode (`CW`, `SSB`, `OHF500`, `JTTY`, `OTHER`, `QRT`, ...).
        mode: OhfdSpotMode,
        /// 19-bit hex-partitioned program/activity reference.
        activity: OhfdActivityRef,
    },
    /// Schema 6: High-precision sub-subsquare position + HF Check-In status.
    PrecisionPos {
        lat_sub7: u8,
        lon_sub7: u8,
        /// Compass course in degrees (`0..=348` in 12° steps; `None` = N/A).
        course_deg: Option<u16>,
        /// Speed in knots (`0..=60` in 2 kt steps; `None` = N/A).
        speed_kt: Option<u8>,
        /// Supply voltage in decivolts (`0..=150` = `0.0..=15.0 V` in 0.5 V steps; `None` = N/A).
        voltage_dv: Option<u8>,
        /// Temperature in Celsius (`-40..=+80` in 4 °C steps; `None` = N/A).
        temp_c: Option<i8>,
        /// 4-bit HF Check-In status (`0=NONE, 1=OK, 2=CAMPED, 3=MOVING, 4=DELAYED, 5=LOW_BATT, 6=WX_HOLD, 7=ASSIST, 8=SOS`).
        check_in_status: u8,
    },
    /// Schema 7: Sub-typed control plane (`3 b sub_id + 35 b body`).
    Control(OhfdControlPayload),
}

/// Complete decoded or to-be-transmitted `OHFD` frame (`120` information bits).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OhfdFrame {
    /// Callsign (`1..=8` chars `[0-9A-Z/]`, or up to `11` chars when using Schema `7.2` `ExtendedCall`).
    pub callsign: String,
    /// Native SSID (`0..=15`).
    pub ssid: u8,
    /// Optional 6-character Maidenhead grid (`None` encodes `NO_FIX`).
    pub grid: Option<String>,
    /// Optional TX power in dBm (`-30..=+60` quantized to nearest `0/3/7` step; `None` = N/A).
    pub power_dbm: Option<i8>,
    /// 3-bit rolling packet sequence (`0..=7`) for multi-iGate deduplication.
    pub seq: u8,
    /// Typed 38-bit payload.
    pub payload: OhfdPayload,
}

impl OhfdFrame {
    /// Full display callsign including any Schema `7.2` `ExtendedCall` suffix and `-SSID`.
    pub fn full_callsign(&self) -> String {
        let mut s = self.callsign.clone();
        if let OhfdPayload::Control(OhfdControlPayload::ExtendedCall { call_suffix, .. }) =
            &self.payload
        {
            s.push_str(call_suffix);
        }
        if self.ssid > 0 {
            format!("{s}-{}", self.ssid)
        } else {
            s
        }
    }
}

/// Quantize TX power in dBm to the 5-bit `OHFD_POWER_TABLE_DBM` index (`31 = N/A`).
pub fn pack_power_dbm(dbm: Option<i8>) -> u8 {
    let Some(v) = dbm else {
        return PWR_NA_IDX;
    };
    let mut best_idx = 0usize;
    let mut best_err = i16::MAX;
    for (i, &p) in OHFD_POWER_TABLE_DBM.iter().enumerate() {
        let err = (p as i16 - v as i16).abs();
        if err < best_err {
            best_err = err;
            best_idx = i;
        }
    }
    best_idx as u8
}

/// Unpack 5-bit power index to `Option<i8>` dBm. Returns `Err` for reserved indices `28..=30`.
pub fn unpack_power_dbm(idx: u8) -> Result<Option<i8>, OhfdError> {
    if idx == PWR_NA_IDX {
        return Ok(None);
    }
    if (idx as usize) < OHFD_POWER_TABLE_DBM.len() {
        Ok(Some(OHFD_POWER_TABLE_DBM[idx as usize]))
    } else {
        Err(OhfdError::InvalidPayload(format!(
            "reserved power index {idx}"
        )))
    }
}

fn call_char_idx(ch: u8) -> Option<u64> {
    CALL_ALPHABET.iter().position(|&c| c == ch).map(|i| i as u64)
}

fn pack_base38(s: &str, width: usize) -> Result<u64, OhfdError> {
    let clean = s.trim().to_ascii_uppercase();
    if clean.len() > width {
        return Err(OhfdError::InvalidCallsign(s.to_owned()));
    }
    let bytes = clean.as_bytes();
    let mut val: u64 = 0;
    for i in 0..width {
        let ch = if i < bytes.len() { bytes[i] } else { b' ' };
        if i < bytes.len() && ch == b' ' {
            return Err(OhfdError::InvalidCallsign(s.to_owned()));
        }
        let idx = call_char_idx(ch).ok_or_else(|| OhfdError::InvalidCallsign(s.to_owned()))?;
        val = val * CALL_BASE + idx;
    }
    Ok(val)
}

fn unpack_base38_canonical(mut val: u64, width: usize, require_non_empty: bool) -> Result<String, OhfdError> {
    let mut max_val = 1u64;
    for _ in 0..width {
        max_val *= CALL_BASE;
    }
    if val >= max_val {
        return Err(OhfdError::InvalidCallsign("out-of-range base38".to_owned()));
    }
    let mut chars = vec![b' '; width];
    for i in (0..width).rev() {
        chars[i] = CALL_ALPHABET[(val % CALL_BASE) as usize];
        val /= CALL_BASE;
    }
    // Canonical check: no leading spaces, no embedded spaces after non-space chars.
    let mut seen_space = false;
    let mut non_space_len = 0usize;
    for &ch in &chars {
        if ch == b' ' {
            seen_space = true;
        } else {
            if seen_space {
                return Err(OhfdError::InvalidCallsign("non-canonical spacing".to_owned()));
            }
            non_space_len += 1;
        }
    }
    if require_non_empty && non_space_len == 0 {
        return Err(OhfdError::InvalidCallsign("empty callsign".to_owned()));
    }
    Ok(std::str::from_utf8(&chars[..non_space_len])
        .unwrap_or("")
        .to_owned())
}

fn pack_text6(s: &str, max_chars: usize) -> Result<u64, OhfdError> {
    let up = s.trim_end().to_ascii_uppercase();
    let b = up.as_bytes();
    if b.len() > max_chars {
        return Err(OhfdError::InvalidPayload(format!(
            "text '{s}' exceeds {max_chars} chars"
        )));
    }
    let mut out = 0u64;
    for i in 0..max_chars {
        let ch = if i < b.len() { b[i] } else { b' ' };
        let idx = TEXT6_ALPHABET
            .iter()
            .position(|&c| c == ch)
            .ok_or_else(|| OhfdError::InvalidPayload(format!("unsupported char '{}'", ch as char)))?;
        out = (out << 6) | (idx as u64);
    }
    Ok(out)
}

fn unpack_text6(mut val: u64, max_chars: usize) -> String {
    let mut chars = vec![b' '; max_chars];
    for i in (0..max_chars).rev() {
        chars[i] = TEXT6_ALPHABET[(val & 0x3F) as usize];
        val >>= 6;
    }
    std::str::from_utf8(&chars).unwrap_or("").trim_end().to_owned()
}

/// Bit-level MSB-first writer into a 15-byte (`120`-bit) buffer.
struct BitWriter15 {
    buf: [u8; OHFD_INFO_BYTES],
    pos: usize,
}

impl BitWriter15 {
    fn new() -> Self {
        Self {
            buf: [0u8; OHFD_INFO_BYTES],
            pos: 0,
        }
    }

    fn push_bits(&mut self, val: u64, nbits: usize) {
        debug_assert!(self.pos + nbits <= OHFD_INFO_BITS);
        for i in (0..nbits).rev() {
            if ((val >> i) & 1) != 0 {
                self.buf[self.pos / 8] |= 1u8 << (7 - (self.pos % 8));
            }
            self.pos += 1;
        }
    }
}

struct BitReader15<'a> {
    buf: &'a [u8; OHFD_INFO_BYTES],
    pos: usize,
}

impl<'a> BitReader15<'a> {
    fn new(buf: &'a [u8; OHFD_INFO_BYTES]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_bits(&mut self, nbits: usize) -> u64 {
        debug_assert!(self.pos + nbits <= OHFD_INFO_BITS);
        let mut out = 0u64;
        for _ in 0..nbits {
            let bit = (self.buf[self.pos / 8] >> (7 - (self.pos % 8))) & 1;
            out = (out << 1) | (bit as u64);
            self.pos += 1;
        }
        out
    }
}

/// Pack an [`OhfdFrame`] into its canonical 15-byte (`120`-bit) payload.
pub fn pack_ohfd_frame(frame: &OhfdFrame) -> Result<[u8; OHFD_INFO_BYTES], OhfdError> {
    if frame.ssid > 15 {
        return Err(OhfdError::InvalidSsid(frame.ssid));
    }
    let call_clean = frame.callsign.trim().to_ascii_uppercase();
    if call_clean.len() < 2 || call_clean.len() > CALL_CHARS_BASE {
        return Err(OhfdError::InvalidCallsign(frame.callsign.clone()));
    }
    let call42 = pack_base38(&call_clean, CALL_CHARS_BASE)?;

    let grid25 = match &frame.grid {
        None => GRID_NO_FIX,
        Some(g) if g.trim().is_empty() => GRID_NO_FIX,
        Some(g) => {
            let (code, is_6) =
                pack_maidenhead_grid(g).map_err(|e| OhfdError::InvalidGrid(e.to_string()))?;
            if !is_6 && g.trim().len() != 4 {
                return Err(OhfdError::InvalidGrid(g.clone()));
            }
            code
        }
    };

    let pwr5 = pack_power_dbm(frame.power_dbm);
    let seq3 = frame.seq & 0x07;

    let (schema3, p38): (u8, u64) = match &frame.payload {
        OhfdPayload::Beacon { caps, tag } => {
            let tag30 = pack_text6(tag, 5)?;
            (0, ((*caps as u64) << 30) | tag30)
        }
        OhfdPayload::Balloon {
            gps_time,
            grid8_suffix,
            altitude_m,
            temp_c,
            voltage_mv,
            speed_kt,
        } => {
            let gt = match gps_time {
                OhfdBalloonGpsTime::LiveEvenSec(sec) if *sec <= 58 && sec.is_multiple_of(2) => {
                    (*sec / 2) as u64
                }
                OhfdBalloonGpsTime::LiveEvenSec(sec) => {
                    return Err(OhfdError::InvalidPayload(format!(
                        "gps_even_sec {sec} must be an even UTC second in 0..=58"
                    )));
                }
                OhfdBalloonGpsTime::Stale => 30,
                OhfdBalloonGpsTime::NoFix => 31,
            };
            let g8 = match grid8_suffix {
                Some(v) if *v <= 99 => *v as u64,
                Some(v) => {
                    return Err(OhfdError::InvalidPayload(format!(
                        "grid8_suffix {v} > 99"
                    )))
                }
                None => 127,
            };
            let alt = pack_balloon_altitude_m(*altitude_m) as u64;
            let temp = match temp_c {
                Some(t) => (((*t).clamp(-70, 54) as i16 + 70 + 1) / 2).min(62) as u64,
                None => 63,
            };
            let volt = match voltage_mv {
                Some(mv) => (((*mv).clamp(1800, 5520) - 1800 + 30) / 60).min(62) as u64,
                None => 63,
            };
            let spd = match speed_kt {
                Some(kt) => ((*kt as u64 + 6) / 12).min(14),
                None => 15,
            };
            let val = (gt << 33) | (g8 << 26) | (alt << 16) | (temp << 10) | (volt << 4) | spd;
            (1, val)
        }
        OhfdPayload::Weather {
            voltage_dv,
            temp_tenths_c,
            pressure_hpa,
            humidity_pct,
            wind_kt,
            alarm_flags,
        } => {
            let v = match voltage_dv {
                Some(dv) => (*dv as u64).div_ceil(2).min(126),
                None => 127,
            };
            let t = match temp_tenths_c {
                Some(t10) => {
                    let shifted = ((*t10).clamp(-450, 820) + 450) as u64;
                    ((shifted + 2) / 5).min(254)
                }
                None => 255,
            };
            let p = match pressure_hpa {
                Some(h) => ((*h).clamp(930, 1056) - 930) as u64,
                None => 127,
            };
            let h = match humidity_pct {
                Some(pct) => ((*pct).min(100) as u64).div_ceil(2),
                None => 63,
            };
            let w = match wind_kt {
                Some(kt) => (*kt as u64).div_ceil(2).min(30),
                None => 31,
            };
            let alm = (*alarm_flags & 0x1F) as u64;
            let val = (v << 31) | (t << 23) | (p << 16) | (h << 10) | (w << 5) | alm;
            (2, val)
        }
        OhfdPayload::AprsTelemetry { ch, digital_bits } => {
            let val = ((ch[0] as u64) << 30)
                | ((ch[1] as u64) << 22)
                | ((ch[2] as u64) << 14)
                | ((ch[3] as u64) << 6)
                | ((*digital_bits & 0x3F) as u64);
            (3, val)
        }
        OhfdPayload::ShortText { category, text } => {
            let txt36 = pack_text6(text, 6)?;
            (4, (((*category & 0x03) as u64) << 36) | txt36)
        }
        OhfdPayload::SelfSpot {
            freq_idx,
            mode,
            activity,
        } => {
            let fi = match freq_idx {
                Some(i) if *i < OHFD_SPOT_FREQ_COUNT => *i as u64,
                Some(i) => {
                    return Err(OhfdError::InvalidPayload(format!(
                        "freq_idx {i} >= {OHFD_SPOT_FREQ_COUNT}"
                    )));
                }
                None => OHFD_FREQ_IDX_NA as u64,
            };
            let m4 = (mode.as_u8() & 0x0F) as u64;
            let act19 = activity.pack_19()? as u64;
            (5, (fi << 23) | (m4 << 19) | act19)
        }
        OhfdPayload::PrecisionPos {
            lat_sub7,
            lon_sub7,
            course_deg,
            speed_kt,
            voltage_dv,
            temp_c,
            check_in_status,
        } => {
            let la = (*lat_sub7 & 0x7F) as u64;
            let lo = (*lon_sub7 & 0x7F) as u64;
            let crs = match course_deg {
                Some(deg) => ((((*deg % 360) + 6) / 12) % 30) as u64,
                None => 31,
            };
            let spd = match speed_kt {
                Some(kt) => (*kt as u64).div_ceil(2).min(30),
                None => 31,
            };
            let volt = match voltage_dv {
                Some(dv) => ((*dv as u64 + 2) / 5).min(30),
                None => 31,
            };
            let tmp = match temp_c {
                Some(c) => (((*c).clamp(-40, 80) as i16 + 40 + 2) / 4).min(30) as u64,
                None => 31,
            };
            if *check_in_status > 8 {
                return Err(OhfdError::InvalidPayload(format!(
                    "reserved check_in_status {check_in_status} > 8"
                )));
            }
            let cis = (*check_in_status & 0x0F) as u64;
            let val = (la << 31)
                | (lo << 24)
                | (crs << 19)
                | (spd << 14)
                | (volt << 9)
                | (tmp << 4)
                | cis;
            (6, val)
        }
        OhfdPayload::Control(ctrl) => {
            let (sub_id, body35): (u64, u64) = match ctrl {
                OhfdControlPayload::PageAck {
                    target_call,
                    reason,
                } => {
                    let clean = target_call.trim().to_ascii_uppercase();
                    if clean.is_empty() || clean.len() > 6 {
                        return Err(OhfdError::InvalidCallsign(target_call.clone()));
                    }
                    let call32 = pack_base38(&clean, 6)?;
                    (0, (call32 << 3) | ((*reason & 0x07) as u64))
                }
                OhfdControlPayload::EmcommSitrep {
                    severity,
                    needs_mask,
                    headcount_bucket,
                    battery_dv,
                    net_freq_idx,
                    net_mode,
                } => {
                    let sev = (*severity & 0x0F) as u64;
                    let needs = (*needs_mask & 0x0F) as u64;
                    let hc = (*headcount_bucket & 0x0F) as u64;
                    let batt = match battery_dv {
                        Some(dv) => ((*dv as u64 + 2) / 5).min(30),
                        None => 31,
                    };
                    let nfi = match net_freq_idx {
                        Some(i) if *i < OHFD_SPOT_FREQ_COUNT => *i as u64,
                        Some(i) => {
                            return Err(OhfdError::InvalidPayload(format!(
                                "net_freq_idx {i} >= {OHFD_SPOT_FREQ_COUNT}"
                            )));
                        }
                        None => OHFD_FREQ_IDX_NA as u64,
                    };
                    let nm = (*net_mode & 0x07) as u64;
                    (
                        1,
                        (sev << 31) | (needs << 27) | (hc << 23) | (batt << 18) | (nfi << 3) | nm,
                    )
                }
                OhfdControlPayload::ExtendedCall {
                    call_suffix,
                    caps,
                    aux11,
                } => {
                    let suf16 = pack_base38(call_suffix, 3)?;
                    (
                        2,
                        (suf16 << 19) | ((*caps as u64) << 11) | ((*aux11 & 0x7FF) as u64),
                    )
                }
                OhfdControlPayload::Reserved { sub_id, bits35 } => {
                    if !(3..=6).contains(sub_id) {
                        return Err(OhfdError::InvalidPayload(format!(
                            "reserved control sub_id {sub_id} must be 3..=6"
                        )));
                    }
                    (*sub_id as u64, *bits35 & ((1u64 << 35) - 1))
                }
                OhfdControlPayload::Raw { bits35 } => (7, *bits35 & ((1u64 << 35) - 1)),
            };
            (7, (sub_id << 35) | (body35 & ((1u64 << 35) - 1)))
        }
    };

    let mut w = BitWriter15::new();
    w.push_bits(call42, 42);
    w.push_bits(frame.ssid as u64, 4);
    w.push_bits(grid25 as u64, 25);
    w.push_bits(pwr5 as u64, 5);
    w.push_bits(seq3 as u64, 3);
    w.push_bits(schema3 as u64, 3);
    w.push_bits(p38, 38);
    Ok(w.buf)
}

/// Unpack a 15-byte (`120`-bit) payload with strict canonical validation (rejects random noise).
pub fn unpack_ohfd_frame(raw: &[u8; OHFD_INFO_BYTES]) -> Result<OhfdFrame, OhfdError> {
    let mut r = BitReader15::new(raw);
    let call42 = r.read_bits(42);
    let ssid = r.read_bits(4) as u8;
    let grid25 = r.read_bits(25) as u32;
    let pwr5 = r.read_bits(5) as u8;
    let seq = r.read_bits(3) as u8;
    let schema = r.read_bits(3) as u8;
    let p38 = r.read_bits(38);

    let callsign = unpack_base38_canonical(call42, CALL_CHARS_BASE, true)?;
    // At least 3 chars for a real amateur callsign (or >=2 for special calls; reject 1-char noise).
    if callsign.len() < 2 {
        return Err(OhfdError::InvalidCallsign(callsign));
    }

    let grid = if grid25 == GRID_NO_FIX {
        None
    } else if grid25 < GRID_MAX_VALID {
        Some(unpack_maidenhead_grid(grid25, true))
    } else {
        return Err(OhfdError::InvalidGrid(format!("invalid code {grid25}")));
    };

    let power_dbm = unpack_power_dbm(pwr5)?;

    let payload = match schema {
        0 => OhfdPayload::Beacon {
            caps: ((p38 >> 30) & 0xFF) as u8,
            tag: unpack_text6(p38 & ((1u64 << 30) - 1), 5),
        },
        1 => {
            let gt_raw = ((p38 >> 33) & 0x1F) as u8;
            let gps_time = match gt_raw {
                0..=29 => OhfdBalloonGpsTime::LiveEvenSec(gt_raw * 2),
                30 => OhfdBalloonGpsTime::Stale,
                _ => OhfdBalloonGpsTime::NoFix,
            };
            let g8_raw = ((p38 >> 26) & 0x7F) as u8;
            let grid8_suffix = if g8_raw == 127 {
                None
            } else if g8_raw <= 99 {
                Some(g8_raw)
            } else {
                return Err(OhfdError::InvalidPayload(format!("invalid grid8 {g8_raw}")));
            };
            let alt_raw = ((p38 >> 16) & 0x3FF) as u16;
            let altitude_m = unpack_balloon_altitude_m(alt_raw);
            let temp_raw = ((p38 >> 10) & 0x3F) as u8;
            let temp_c = if temp_raw == 63 {
                None
            } else {
                Some(((temp_raw as i16) * 2 - 70) as i8)
            };
            let volt_raw = ((p38 >> 4) & 0x3F) as u16;
            let voltage_mv = if volt_raw == 63 {
                None
            } else {
                Some(1800 + volt_raw * 60)
            };
            let spd_raw = (p38 & 0x0F) as u8;
            let speed_kt = if spd_raw == 15 {
                None
            } else {
                Some(spd_raw * 12)
            };
            OhfdPayload::Balloon {
                gps_time,
                grid8_suffix,
                altitude_m,
                temp_c,
                voltage_mv,
                speed_kt,
            }
        }
        2 => {
            let v_raw = ((p38 >> 31) & 0x7F) as u8;
            let voltage_dv = if v_raw == 127 { None } else { Some(v_raw * 2) };
            let t_raw = ((p38 >> 23) & 0xFF) as u16;
            let temp_tenths_c = if t_raw == 255 {
                None
            } else {
                Some((t_raw as i16) * 5 - 450)
            };
            let p_raw = ((p38 >> 16) & 0x7F) as u16;
            let pressure_hpa = if p_raw == 127 {
                None
            } else {
                Some(930 + p_raw)
            };
            let h_raw = ((p38 >> 10) & 0x3F) as u8;
            let humidity_pct = if h_raw == 63 {
                None
            } else if h_raw <= 50 {
                Some(h_raw * 2)
            } else {
                return Err(OhfdError::InvalidPayload(format!("invalid rh {h_raw}")));
            };
            let w_raw = ((p38 >> 5) & 0x1F) as u8;
            let wind_kt = if w_raw == 31 { None } else { Some(w_raw * 2) };
            let alarm_flags = (p38 & 0x1F) as u8;
            OhfdPayload::Weather {
                voltage_dv,
                temp_tenths_c,
                pressure_hpa,
                humidity_pct,
                wind_kt,
                alarm_flags,
            }
        }
        3 => OhfdPayload::AprsTelemetry {
            ch: [
                ((p38 >> 30) & 0xFF) as u8,
                ((p38 >> 22) & 0xFF) as u8,
                ((p38 >> 14) & 0xFF) as u8,
                ((p38 >> 6) & 0xFF) as u8,
            ],
            digital_bits: (p38 & 0x3F) as u8,
        },
        4 => OhfdPayload::ShortText {
            category: ((p38 >> 36) & 0x03) as u8,
            text: unpack_text6(p38 & ((1u64 << 36) - 1), 6),
        },
        5 => {
            let fi_raw = ((p38 >> 23) & 0x7FFF) as u16;
            let freq_idx = if fi_raw == OHFD_FREQ_IDX_NA {
                None
            } else if fi_raw < OHFD_SPOT_FREQ_COUNT {
                Some(fi_raw)
            } else {
                return Err(OhfdError::InvalidPayload(format!(
                    "reserved freq_idx {fi_raw}"
                )));
            };
            let mode = OhfdSpotMode::from_u8(((p38 >> 19) & 0x0F) as u8);
            let activity = OhfdActivityRef::unpack_19((p38 & 0x7FFFF) as u32);
            OhfdPayload::SelfSpot {
                freq_idx,
                mode,
                activity,
            }
        }
        6 => {
            let lat_sub7 = ((p38 >> 31) & 0x7F) as u8;
            let lon_sub7 = ((p38 >> 24) & 0x7F) as u8;
            let crs_raw = ((p38 >> 19) & 0x1F) as u16;
            let course_deg = if crs_raw == 31 {
                None
            } else if crs_raw < 30 {
                Some(crs_raw * 12)
            } else {
                return Err(OhfdError::InvalidPayload(format!(
                    "reserved course_deg raw {crs_raw}"
                )));
            };
            let spd_raw = ((p38 >> 14) & 0x1F) as u8;
            let speed_kt = if spd_raw == 31 {
                None
            } else {
                Some(spd_raw * 2)
            };
            let v_raw = ((p38 >> 9) & 0x1F) as u8;
            let voltage_dv = if v_raw == 31 { None } else { Some(v_raw * 5) };
            let t_raw = ((p38 >> 4) & 0x1F) as u8;
            let temp_c = if t_raw == 31 {
                None
            } else {
                Some(((t_raw as i16) * 4 - 40) as i8)
            };
            let check_in_status = (p38 & 0x0F) as u8;
            if check_in_status > 8 {
                return Err(OhfdError::InvalidPayload(format!(
                    "reserved check_in_status {check_in_status}"
                )));
            }
            OhfdPayload::PrecisionPos {
                lat_sub7,
                lon_sub7,
                course_deg,
                speed_kt,
                voltage_dv,
                temp_c,
                check_in_status,
            }
        }
        7 => {
            let sub_id = ((p38 >> 35) & 0x07) as u8;
            let body35 = p38 & ((1u64 << 35) - 1);
            let ctrl = match sub_id {
                0 => {
                    let call32 = (body35 >> 3) & 0xFFFF_FFFF;
                    let target_call = unpack_base38_canonical(call32, 6, true)?;
                    let reason = (body35 & 0x07) as u8;
                    OhfdControlPayload::PageAck {
                        target_call,
                        reason,
                    }
                }
                1 => {
                    let severity = ((body35 >> 31) & 0x0F) as u8;
                    let needs_mask = ((body35 >> 27) & 0x0F) as u8;
                    let headcount_bucket = ((body35 >> 23) & 0x0F) as u8;
                    let batt_raw = ((body35 >> 18) & 0x1F) as u8;
                    let battery_dv = if batt_raw == 31 {
                        None
                    } else {
                        Some(batt_raw * 5)
                    };
                    let nfi_raw = ((body35 >> 3) & 0x7FFF) as u16;
                    let net_freq_idx = if nfi_raw == OHFD_FREQ_IDX_NA {
                        None
                    } else if nfi_raw < OHFD_SPOT_FREQ_COUNT {
                        Some(nfi_raw)
                    } else {
                        return Err(OhfdError::InvalidPayload(format!(
                            "reserved net_freq_idx {nfi_raw}"
                        )));
                    };
                    let net_mode = (body35 & 0x07) as u8;
                    OhfdControlPayload::EmcommSitrep {
                        severity,
                        needs_mask,
                        headcount_bucket,
                        battery_dv,
                        net_freq_idx,
                        net_mode,
                    }
                }
                2 => {
                    let suf16 = (body35 >> 19) & 0xFFFF;
                    let call_suffix = unpack_base38_canonical(suf16, 3, false)?;
                    let caps = ((body35 >> 11) & 0xFF) as u8;
                    let aux11 = (body35 & 0x7FF) as u16;
                    OhfdControlPayload::ExtendedCall {
                        call_suffix,
                        caps,
                        aux11,
                    }
                }
                3..=6 => OhfdControlPayload::Reserved { sub_id, bits35: body35 },
                _ => OhfdControlPayload::Raw { bits35: body35 },
            };
            OhfdPayload::Control(ctrl)
        }
        _ => unreachable!(),
    };

    Ok(OhfdFrame {
        callsign,
        ssid,
        grid,
        power_dbm,
        seq,
        payload,
    })
}

/// Append CRC-24Q to the 15-byte payload, yielding 18 message bytes (`144` bits).
pub fn append_ohfd_crc24(info: &[u8; OHFD_INFO_BYTES]) -> [u8; OHFD_MSG_BYTES] {
    let crc = crc24q(info);
    let mut out = [0u8; OHFD_MSG_BYTES];
    out[..OHFD_INFO_BYTES].copy_from_slice(info);
    out[15] = ((crc >> 16) & 0xFF) as u8;
    out[16] = ((crc >> 8) & 0xFF) as u8;
    out[17] = (crc & 0xFF) as u8;
    out
}

/// Verify CRC-24Q on 18 message bytes and return the 15-byte payload on match.
pub fn verify_ohfd_crc24(msg: &[u8; OHFD_MSG_BYTES]) -> Option<[u8; OHFD_INFO_BYTES]> {
    let info: [u8; OHFD_INFO_BYTES] = msg[..OHFD_INFO_BYTES].try_into().ok()?;
    let rx_crc = ((msg[15] as u32) << 16) | ((msg[16] as u32) << 8) | (msg[17] as u32);
    if rx_crc == crc24q(&info) {
        Some(info)
    } else {
        None
    }
}

/// Byte-circulant GF(2) multiply `u * circ(g)` (identical to the 6-line C99 microcontroller loop).
#[inline]
fn circ8_mul(u: u8, g: u8) -> u8 {
    let mut acc = 0u8;
    for r in 0..8u32 {
        if ((u >> (7 - r)) & 1) != 0 {
            acc ^= g.rotate_right(r);
        }
    }
    acc
}

/// Systematic `Z=8` `QC-LDPC(432, 144)` encoder: 18 message bytes -> 54 codeword bytes (`432` bits).
pub fn encode_ohfd_ldpc(msg: &[u8; OHFD_MSG_BYTES]) -> [u8; OHFD_CODE_BYTES] {
    let mut cw = [0u8; OHFD_CODE_BYTES];
    cw[..OHFD_MSG_BYTES].copy_from_slice(msg);
    for bj in 0..OHFD_PARITY_BYTES {
        let mut acc = 0u8;
        for bi in 0..OHFD_MSG_BYTES {
            acc ^= circ8_mul(msg[bi], OHFD_LDPC_G_CIRC[bi][bj]);
        }
        cw[OHFD_MSG_BYTES + bj] = acc;
    }
    cw
}

/// Deterministic 432-bit whitening mask from a 16-bit maximal-length LFSR (`x^16+x^14+x^13+x^11+1`).
pub fn ohfd_whitening_bits() -> [u8; OHFD_CODE_BITS] {
    let mut mask = [0u8; OHFD_CODE_BITS];
    let mut lfsr: u16 = 0xACE1;
    for bit in &mut mask {
        *bit = (lfsr & 1) as u8;
        let fb = ((lfsr) ^ (lfsr >> 2) ^ (lfsr >> 3) ^ (lfsr >> 5)) & 1;
        lfsr = (lfsr >> 1) | (fb << 15);
    }
    mask
}

#[inline]
fn interleave_idx(i: usize) -> usize {
    (i * 137 + 19) % OHFD_CODE_BITS
}

/// Encode an [`OhfdFrame`] into its exact 172 8-FSK channel symbols (`0..=7`).
pub fn encode_ohfd_symbols(
    frame: &OhfdFrame,
    tier: OhfdTier,
) -> Result<[u8; OHFD_TOTAL_SYMBOLS], OhfdError> {
    let info = pack_ohfd_frame(frame)?;
    let msg = append_ohfd_crc24(&info);
    let cw = encode_ohfd_ldpc(&msg);
    let whiten = ohfd_whitening_bits();

    let mut interleaved = [0u8; OHFD_CODE_BITS];
    for i in 0..OHFD_CODE_BITS {
        let bit = ((cw[i / 8] >> (7 - (i % 8))) & 1) ^ whiten[i];
        interleaved[interleave_idx(i)] = bit;
    }

    let mut data_syms = [0u8; OHFD_DATA_SYMBOLS];
    for k in 0..OHFD_DATA_SYMBOLS {
        let val = ((interleaved[3 * k] as usize) << 2)
            | ((interleaved[3 * k + 1] as usize) << 1)
            | (interleaved[3 * k + 2] as usize);
        data_syms[k] = GRAY8_ENC[val];
    }

    let costas = tier.costas();
    let mut syms = [0u8; OHFD_TOTAL_SYMBOLS];
    let mut d_idx = 0usize;
    let mut out_idx = 0usize;
    for block in 0..4 {
        syms[out_idx..out_idx + 7].copy_from_slice(&costas);
        out_idx += 7;
        if block < 3 {
            syms[out_idx..out_idx + 48].copy_from_slice(&data_syms[d_idx..d_idx + 48]);
            d_idx += 48;
            out_idx += 48;
        }
    }
    debug_assert_eq!(out_idx, OHFD_TOTAL_SYMBOLS);
    debug_assert_eq!(d_idx, OHFD_DATA_SYMBOLS);
    Ok(syms)
}

/// Configuration for modulating `OHFD` channel symbols.
#[derive(Debug, Clone)]
pub struct OhfdModConfig {
    /// Output sample rate (`800.0` for baseband sims, `48_000.0` for real audio).
    pub fs_hz: f64,
    /// Carrier frequency offset (Hz) for tone 0 (complex baseband) or audio Hz (real audio).
    pub carrier_hz: f64,
    /// Optional Gaussian smoothing `BT` (`None` = exact rectangular CP-8FSK like Si5351;
    /// `Some(2.0)` = FT8-like smooth GFSK).
    pub gfsk_bt: Option<f64>,
    /// Optional frequency step quantization in Hz (e.g. `Some(0.01)` to model `Si5351Arduino`).
    pub freq_quant_hz: Option<f64>,
    /// Optional linear frequency drift during the transmission (Hz/min, modeling crystal warm-up).
    pub drift_hz_per_min: f64,
    /// Smooth raised-cosine edge ramp duration in milliseconds (prevents key clicks).
    pub edge_ramp_ms: f64,
}

impl Default for OhfdModConfig {
    fn default() -> Self {
        Self {
            fs_hz: OHFD_BASEBAND_FS_HZ,
            carrier_hz: 0.0,
            gfsk_bt: None,
            freq_quant_hz: None,
            drift_hz_per_min: 0.0,
            edge_ramp_ms: 10.0,
        }
    }
}

/// Modulate 172 `OHFD` symbols into a unit-power continuous-phase complex baseband waveform.
pub fn modulate_ohfd_complex(
    symbols: &[u8; OHFD_TOTAL_SYMBOLS],
    tier: OhfdTier,
    cfg: &OhfdModConfig,
) -> Vec<Complex64> {
    let sp_sym = (tier.symbol_sec() * cfg.fs_hz).round() as usize;
    let total_samples = OHFD_TOTAL_SYMBOLS * sp_sym;
    let df = tier.tone_spacing_hz();

    // Instantaneous tone sequence (optionally Gaussian-filtered for GFSK).
    let mut inst_freq = vec![0.0f64; total_samples];
    for (k, &tone) in symbols.iter().enumerate() {
        let mut f = cfg.carrier_hz + (tone as f64) * df;
        if let Some(q) = cfg.freq_quant_hz {
            if q > 0.0 {
                f = (f / q).round() * q;
            }
        }
        let start = k * sp_sym;
        inst_freq[start..start + sp_sym].fill(f);
    }

    if let Some(bt) = cfg.gfsk_bt {
        if bt > 0.0 {
            let sigma = (0.5 * (2.0f64.ln()).sqrt() / (std::f64::consts::PI * bt)) * (sp_sym as f64);
            let half = (3.0 * sigma).ceil() as usize;
            if half > 0 {
                let mut kernel = vec![0.0f64; 2 * half + 1];
                let mut sum = 0.0;
                for (i, slot) in kernel.iter_mut().enumerate() {
                    let x = (i as isize - half as isize) as f64;
                    let w = (-0.5 * (x / sigma).powi(2)).exp();
                    *slot = w;
                    sum += w;
                }
                for w in &mut kernel {
                    *w /= sum;
                }
                let raw = inst_freq.clone();
                for (n, dst) in inst_freq.iter_mut().enumerate() {
                    let mut acc = 0.0;
                    for (j, &w) in kernel.iter().enumerate() {
                        let idx = (n as isize + j as isize - half as isize)
                            .clamp(0, (total_samples - 1) as isize)
                            as usize;
                        acc += raw[idx] * w;
                    }
                    *dst = acc;
                }
            }
        }
    }

    // Add optional linear crystal drift and integrate phase continuously.
    let drift_hz_per_sec = cfg.drift_hz_per_min / 60.0;
    let inv_fs = 1.0 / cfg.fs_hz;
    let ramp = ((cfg.edge_ramp_ms * 1e-3) * cfg.fs_hz).round() as usize;
    let ramp = ramp.min(total_samples / 4);

    let mut out = Vec::with_capacity(total_samples);
    let mut phase = 0.0f64;
    for (n, &f_base) in inst_freq.iter().enumerate() {
        let t = (n as f64) * inv_fs;
        let f = f_base + drift_hz_per_sec * t;
        let mut amp = 1.0;
        if ramp > 0 {
            if n < ramp {
                amp = 0.5 * (1.0 - (std::f64::consts::PI * (n as f64) / (ramp as f64)).cos());
            } else if n >= total_samples - ramp {
                let rem = (total_samples - 1 - n) as f64;
                amp = 0.5 * (1.0 - (std::f64::consts::PI * rem / (ramp as f64)).cos());
            }
        }
        out.push(Complex64::new(amp * phase.cos(), amp * phase.sin()));
        phase = (phase + TAU * f * inv_fs).rem_euclid(TAU);
    }
    out
}

/// Modulate 172 `OHFD` symbols into 48 kHz real USB audio centered around `tone0_hz`.
pub fn modulate_ohfd_audio(
    symbols: &[u8; OHFD_TOTAL_SYMBOLS],
    tier: OhfdTier,
    tone0_hz: f64,
    gfsk_bt: Option<f64>,
) -> Vec<f64> {
    let cfg = OhfdModConfig {
        fs_hz: 48_000.0,
        carrier_hz: tone0_hz,
        gfsk_bt,
        ..OhfdModConfig::default()
    };
    modulate_ohfd_complex(symbols, tier, &cfg)
        .into_iter()
        .map(|c| c.re)
        .collect()
}

/// Mix 48 kHz real USB audio down by `center_hz`, apply a 2-stage Blackman-Harris anti-alias
/// low-pass filter (`±105 Hz` flat passband, `>120 dB` stopband by `±150 Hz` to wall off narrow
/// Slot 4 at `2470 Hz` when centered at `2600 Hz`), and decimate by `60` (`15 × 4`) to `800 Hz`
/// complex baseband (`[-400, +400]` Hz).
pub fn decimate_audio_to_ohfd_baseband(audio_48k: &[f64], center_hz: f64) -> Vec<Complex64> {
    let mut decim = OhfdStreamingDecimator::new(center_hz);
    decim.push_chunk(audio_48k)
}

/// Stateful streaming 48 kHz → 800 Hz (`15 × 4`) complex baseband decimator preserving exact
/// NCO phase and both FIR delay lines across arbitrary chunk boundaries (zero edge truncation
/// and zero phase jumps for non-integer `center_hz`).
pub struct OhfdStreamingDecimator {
    center_hz: f64,
    osc_phase: Complex64,
    osc_step: Complex64,
    stage1_buf: VecDeque<Complex64>,
    stage1_phase: usize,
    stage2_buf: VecDeque<Complex64>,
    stage2_phase: usize,
    renorm_counter: usize,
}

impl OhfdStreamingDecimator {
    const FS_IN: f64 = 48_000.0;
    const DECIM1: usize = 15; // 48 kHz -> 3.2 kHz
    const HALF1: usize = 60; // 121-tap anti-alias LPF
    const LEN1: usize = 2 * Self::HALF1 + 1;
    const FC1_NORM: f64 = 420.0 / Self::FS_IN;

    const FS_MID: f64 = 3_200.0;
    const DECIM2: usize = 4; // 3.2 kHz -> 800 Hz
    const HALF2: usize = 256; // 513-tap brickwall channel filter (-0.1 dB @ ±100 Hz, -35 dB @ ±130 Hz, -124 dB @ ±150 Hz)
    const LEN2: usize = 2 * Self::HALF2 + 1;
    const FC2_NORM: f64 = 116.0 / Self::FS_MID;

    fn blackman_harris_lpf(half_taps: usize, fc_norm: f64) -> Vec<f64> {
        let len = 2 * half_taps + 1;
        let mut h = vec![0.0f64; len];
        let mut sum = 0.0;
        for (i, slot) in h.iter_mut().enumerate() {
            let m = i as f64 - half_taps as f64;
            let sinc = if m == 0.0 {
                2.0 * fc_norm
            } else {
                (TAU * fc_norm * m).sin() / (std::f64::consts::PI * m)
            };
            let u = TAU * (i as f64) / ((len - 1) as f64);
            let win = 0.35875 - 0.48829 * u.cos() + 0.14128 * (2.0 * u).cos()
                - 0.01168 * (3.0 * u).cos();
            let v = sinc * win;
            *slot = v;
            sum += v;
        }
        for v in &mut h {
            *v /= sum;
        }
        h
    }

    fn taps1() -> &'static [f64] {
        static TAPS1: OnceLock<Vec<f64>> = OnceLock::new();
        TAPS1.get_or_init(|| Self::blackman_harris_lpf(Self::HALF1, Self::FC1_NORM))
    }

    fn taps2() -> &'static [f64] {
        static TAPS2: OnceLock<Vec<f64>> = OnceLock::new();
        TAPS2.get_or_init(|| Self::blackman_harris_lpf(Self::HALF2, Self::FC2_NORM))
    }

    pub fn new(center_hz: f64) -> Self {
        let w_step = -TAU * center_hz / Self::FS_IN;
        let mut stage1_buf = VecDeque::with_capacity(Self::LEN1 + 4096);
        stage1_buf.resize(Self::HALF1, Complex64::new(0.0, 0.0));
        let mut stage2_buf = VecDeque::with_capacity(Self::LEN2 + 1024);
        stage2_buf.resize(Self::HALF2, Complex64::new(0.0, 0.0));
        Self {
            center_hz,
            osc_phase: Complex64::new(1.0, 0.0),
            osc_step: Complex64::new(w_step.cos(), w_step.sin()),
            stage1_buf,
            stage1_phase: 0,
            stage2_buf,
            stage2_phase: 0,
            renorm_counter: 0,
        }
    }

    pub fn center_hz(&self) -> f64 {
        self.center_hz
    }

    pub fn reset(&mut self, center_hz: f64) {
        *self = Self::new(center_hz);
    }

    /// Push a contiguous slice of 48 kHz real USB audio and return newly produced 800 Hz complex samples.
    pub fn push_chunk(&mut self, audio_48k: &[f64]) -> Vec<Complex64> {
        let taps1 = Self::taps1();
        let taps2 = Self::taps2();
        let mut mid = Vec::with_capacity(audio_48k.len() / Self::DECIM1 + 2);

        for &x in audio_48k {
            self.stage1_buf.push_back(self.osc_phase * (2.0 * x));
            self.osc_phase *= self.osc_step;
            self.renorm_counter += 1;
            if self.renorm_counter >= 16_384 {
                self.renorm_counter = 0;
                let n = self.osc_phase.norm();
                if n > 0.0 && n.is_finite() {
                    self.osc_phase /= n;
                } else {
                    self.osc_phase = Complex64::new(1.0, 0.0);
                }
            }
            if self.stage1_buf.len() >= Self::LEN1 {
                if self.stage1_phase == 0 {
                    let mut acc = Complex64::new(0.0, 0.0);
                    for (j, &t) in taps1.iter().enumerate() {
                        acc += self.stage1_buf[j] * t;
                    }
                    mid.push(acc);
                }
                self.stage1_phase += 1;
                if self.stage1_phase >= Self::DECIM1 {
                    self.stage1_phase = 0;
                }
                self.stage1_buf.pop_front();
            }
        }

        let mut out = Vec::with_capacity(mid.len() / Self::DECIM2 + 2);
        for s in mid {
            self.stage2_buf.push_back(s);
            if self.stage2_buf.len() >= Self::LEN2 {
                if self.stage2_phase == 0 {
                    let mut acc = Complex64::new(0.0, 0.0);
                    for (j, &t) in taps2.iter().enumerate() {
                        acc += self.stage2_buf[j] * t;
                    }
                    out.push(acc);
                }
                self.stage2_phase += 1;
                if self.stage2_phase >= Self::DECIM2 {
                    self.stage2_phase = 0;
                }
                self.stage2_buf.pop_front();
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// QRM / QRN Preprocessing (Persistent-CW Time-Domain Excision + Kurtosis Blanker)
// ---------------------------------------------------------------------------

/// Detect and subtract stationary narrowband CW carriers / birdies in the time domain so their
/// non-bin-aligned `sinc` sidelobes cannot poison weak 8-FSK tones or noise estimates.
///
/// Uses the **35th percentile across time** per frequency bin: an 8-FSK `OHFD` signal hops across
/// 8 tones (~12.5% duty cycle per bin), so its 35th percentile stays at the thermal noise floor,
/// whereas a persistent CW carrier sits far above it.
fn excise_persistent_cw_tones(bb: &[Complex64], planner: &mut FftPlanner<f64>) -> Vec<Complex64> {
    let seg_len = 800usize; // 1.0 s segments
    if bb.len() < seg_len * 8 {
        return bb.to_vec();
    }
    let n_fft = 2048usize; // 0.39 Hz resolution
    let fft = planner.plan_fft_forward(n_fft);

    let hann: Vec<f64> = (0..seg_len)
        .map(|i| 0.5 * (1.0 - (TAU * (i as f64) / ((seg_len - 1) as f64)).cos()))
        .collect();
    let hann_sum: f64 = hann.iter().sum();
    let hann_pow_scale = hann_sum * hann_sum;

    let max_segs = 48usize;
    let total_segs = bb.len() / seg_len;
    let stride = (total_segs / max_segs).max(1);
    let mut seg_starts: Vec<usize> = (0..total_segs)
        .step_by(stride)
        .map(|s| s * seg_len)
        .collect();
    if seg_starts.len() > max_segs {
        seg_starts.truncate(max_segs);
    }
    let n_segs = seg_starts.len();
    if n_segs < 6 {
        return bb.to_vec();
    }

    let mut work = bb.to_vec();
    let mut fft_buf = vec![Complex64::new(0.0, 0.0); n_fft];
    let mut bin_pows = vec![0.0f32; n_segs * n_fft];
    let mut col = Vec::with_capacity(n_segs);
    let mut pct_spec = vec![0.0f32; n_fft];
    let mut med_scratch = Vec::with_capacity(n_fft);
    let inv_n = 1.0 / (work.len() as f64);

    let chirp_corr = |sig: &[Complex64], f0_hz: f64, drift_hz_per_sec: f64| -> Complex64 {
        let inv_fs = 1.0 / OHFD_BASEBAND_FS_HZ;
        let k_lin = -TAU * f0_hz * inv_fs;
        let k_quad = -0.5 * TAU * drift_hz_per_sec * inv_fs * inv_fs;
        let mut osc = Complex64::new(1.0, 0.0);
        let mut step = Complex64::new(k_lin.cos(), k_lin.sin());
        let dstep = Complex64::new((2.0 * k_quad).cos(), (2.0 * k_quad).sin());
        let mut acc = Complex64::new(0.0, 0.0);
        for &x in sig {
            acc += x * osc;
            osc *= step;
            step *= dstep;
        }
        acc * inv_n
    };

    let mut rejected_bins = vec![false; n_fft];
    let mut reject_drifting = false;

    for _iter in 0..12 {
        let mut seg_peaks = vec![(0isize, 0.0f32); n_segs];
        let mut seg_meds = vec![0.0f32; n_segs];
        for (si, &s0) in seg_starts.iter().enumerate() {
            for (u, &w) in hann.iter().enumerate() {
                fft_buf[u] = work[s0 + u] * w;
            }
            for c in &mut fft_buf[seg_len..] {
                *c = Complex64::new(0.0, 0.0);
            }
            fft.process(&mut fft_buf);
            let row = &mut bin_pows[si * n_fft..(si + 1) * n_fft];
            let mut pb = 0usize;
            let mut pv = 0.0f32;
            for (b, slot) in row.iter_mut().enumerate() {
                let p = fft_buf[b].norm_sqr() as f32;
                *slot = p;
                if p > pv {
                    pv = p;
                    pb = b;
                }
            }
            let sb = if pb <= n_fft / 2 {
                pb as isize
            } else {
                pb as isize - n_fft as isize
            };
            seg_peaks[si] = (sb, pv);
            med_scratch.clear();
            med_scratch.extend_from_slice(row);
            let mid = n_fft / 2;
            let (_, &mut smed, _) =
                med_scratch.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
            seg_meds[si] = smed.max(1e-18);
        }

        let p35_idx = (n_segs * 35) / 100;
        let p75_idx = (n_segs * 75) / 100;
        let mut peak_bin = 0usize;
        let mut peak_val = 0.0f32;
        let mut peak_p75 = 0.0f32;
        for b in 0..n_fft {
            col.clear();
            for si in 0..n_segs {
                col.push(bin_pows[si * n_fft + b]);
            }
            let (_, &mut v75, _) = col.select_nth_unstable_by(p75_idx, |a, b| a.total_cmp(b));
            let (_, &mut v35, _) =
                col[..p75_idx].select_nth_unstable_by(p35_idx, |a, b| a.total_cmp(b));
            pct_spec[b] = v35;
            // A genuine stationary CW carrier stays persistently lit (`v35 / v75 >= 0.08`),
            // whereas a hopping 8-FSK OHFD120 tone only flickers in any bin (`v35 / v75 ~ 0.01`).
            if !rejected_bins[b] && v35 > peak_val && v75 > 0.0 && (v35 / v75) >= 0.08 {
                peak_val = v35;
                peak_p75 = v75;
                peak_bin = b;
            }
        }

        med_scratch.clear();
        med_scratch.extend_from_slice(&pct_spec);
        let mid = n_fft / 2;
        let (_, &mut noise_floor, _) =
            med_scratch.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
        let floor = noise_floor.max(1e-18);

        let mut best_f0: f64 = 0.0;
        let mut best_drift = 0.0f64;
        let mut ref_cw_pow = 0.0f64;
        let mut detected = false;
        let dur_sec = (work.len() as f64) / OHFD_BASEBAND_FS_HZ;

        // First check for a drifting CW line (strong narrowband peaks >= +15 dB above segment
        // median tracing a consistent linear trajectory across >= 60% of segments).
        // Checking this before stationary Branch A prevents a slow 1–2 Hz/min drifting CW carrier
        // from being misclassified as stationary (which fails to cancel its phase chirp).
        // An 8-FSK signal hops randomly across 8 tones and never fits a single narrow line.
        let bin_hz = OHFD_BASEBAND_FS_HZ / (n_fft as f64);
        let strong_pts: Vec<(f64, f64)> = seg_starts
            .iter()
            .enumerate()
            .filter_map(|(si, &s0)| {
                let (sb, pv) = seg_peaks[si];
                if (pv / seg_meds[si]) >= 32.0 {
                    Some((
                        (s0 as f64 + 0.5 * seg_len as f64) / OHFD_BASEBAND_FS_HZ,
                        (sb as f64) * bin_hz,
                    ))
                } else {
                    None
                }
            })
            .collect();
        let min_inliers = (n_segs * 60).div_ceil(100).max(5);
        if !reject_drifting && strong_pts.len() >= min_inliers {
            let mut best_inliers = 0usize;
            let mut best_line = (0.0f64, 0.0f64);
            let step_pair = (strong_pts.len() / 12).max(1);
            for a in (0..strong_pts.len()).step_by(step_pair) {
                for b in ((a + 1)..strong_pts.len()).step_by(step_pair) {
                    let (t1, f1) = strong_pts[a];
                    let (t2, f2) = strong_pts[b];
                    let dt = t2 - t1;
                    if dt < 3.0 {
                        continue;
                    }
                    let slope = (f2 - f1) / dt;
                    if slope.abs() > 0.25 {
                        continue;
                    }
                    let f0_try = f1 - slope * t1;
                    let inliers = strong_pts
                        .iter()
                        .filter(|&&(t, f)| (f - (f0_try + slope * t)).abs() <= 1.2)
                        .count();
                    if inliers > best_inliers {
                        best_inliers = inliers;
                        best_line = (f0_try, slope);
                    }
                }
            }
            if best_inliers >= min_inliers {
                let mut st = 0.0f64;
                let mut sf = 0.0f64;
                let mut stt = 0.0f64;
                let mut stf = 0.0f64;
                let mut cnt = 0.0f64;
                for &(t, f) in &strong_pts {
                    if (f - (best_line.0 + best_line.1 * t)).abs() <= 1.2 {
                        st += t;
                        sf += f;
                        stt += t * t;
                        stf += t * f;
                        cnt += 1.0;
                    }
                }
                let denom = cnt * stt - st * st;
                let (intercept, slope) = if denom.abs() > 1e-6 {
                    let sl = (cnt * stf - st * sf) / denom;
                    ((sf - sl * st) / cnt, sl)
                } else {
                    best_line
                };
                // Take the drifting-chirp path whenever the carrier drifts >= 0.03 Hz across the
                // buffer (eliminating the 0.02-0.07 Hz/min Fresnel dead zone in stationary Branch A);
                // below 0.03 Hz the exact 1D stationary branch loses < 3% coherent power.
                if (slope * dur_sec).abs() >= 0.03 {
                    let mut inlier_pows: Vec<f64> = seg_starts
                        .iter()
                        .enumerate()
                        .filter_map(|(si, &s0)| {
                            let (sb, pv) = seg_peaks[si];
                            let t = (s0 as f64 + 0.5 * seg_len as f64) / OHFD_BASEBAND_FS_HZ;
                            let f = (sb as f64) * bin_hz;
                            if (pv / seg_meds[si]) >= 32.0
                                && (f - (intercept + slope * t)).abs() <= 1.2
                            {
                                Some(pv as f64)
                            } else {
                                None
                            }
                        })
                        .collect();
                    if !inlier_pows.is_empty() {
                        let m = inlier_pows.len() / 2;
                        let (_, &mut mp, _) =
                            inlier_pows.select_nth_unstable_by(m, f64::total_cmp);
                        best_f0 = intercept;
                        best_drift = slope;
                        ref_cw_pow = mp / hann_pow_scale;
                        detected = true;
                    }
                }
            }
        }

        // Fallback Branch A: stationary persistent CW carrier (>= +10.5 dB temporal 35th-pct excess)
        if !detected && peak_p75 > 0.0 && (peak_val / floor) >= 11.2 {
            let signed_bin = if peak_bin <= n_fft / 2 {
                peak_bin as isize
            } else {
                peak_bin as isize - n_fft as isize
            };
            best_f0 = (signed_bin as f64) * OHFD_BASEBAND_FS_HZ / (n_fft as f64);
            best_drift = 0.0;
            ref_cw_pow = (peak_p75 as f64) / hann_pow_scale;
            detected = true;
        }

        if !detected {
            break;
        }

        let is_drifting = best_drift.abs() > 1e-9;
        let t_mid = 0.5 * dur_sec;
        let inv_t2 = 1.0 / (dur_sec * dur_sec).max(1.0);
        // Coarse-to-fine windowed chirp correlator centered on buffer midpoint `t_mid`:
        // correlating on progressively longer windows keeps the sinc mainlobe (~1/T_win)
        // and Fresnel chirp mainlobe (~2/T_win^2) wider than each stage's grid step.
        let chirp_corr_win = |f_mid: f64, drift: f64, win_sec: f64| -> Complex64 {
            let win_n = ((win_sec * OHFD_BASEBAND_FS_HZ).round() as usize).clamp(800, work.len());
            let s0 = (work.len() - win_n) / 2;
            let inv_fs = 1.0 / OHFD_BASEBAND_FS_HZ;
            let mut acc = Complex64::new(0.0, 0.0);
            // Exact centered phase: t_c = t - t_mid (makes f_mid and drift strictly orthogonal!)
            let n0 = (s0 as f64) - 0.5 * (work.len() as f64);
            let k_lin = -TAU * f_mid * inv_fs;
            let k_quad = -0.5 * TAU * drift * inv_fs * inv_fs;
            let ph0 = k_lin * n0 + k_quad * n0 * n0;
            let dph0 = k_lin + k_quad * (2.0 * n0 + 1.0);
            let ddph = 2.0 * k_quad;
            let mut osc = Complex64::new(ph0.cos(), ph0.sin());
            let mut step = Complex64::new(dph0.cos(), dph0.sin());
            let dstep = Complex64::new(ddph.cos(), ddph.sin());
            for &x in &work[s0..s0 + win_n] {
                acc += x * osc;
                osc *= step;
                step *= dstep;
            }
            acc / (win_n as f64)
        };

        // Decoupled orthogonal 1D fine polish around buffer midpoint `t_mid`:
        // Because `t - t_mid` (linear freq) is odd and `(t - t_mid)^2` (quadratic drift) is even,
        // their Hessian cross-term vanishes identically on a centered window, so alternating 1D
        // sweeps converge to < 1e-5 Hz and < 1e-6 Hz/s (> 50 dB cancellation) at 3x lower CPU
        // than a fine 2D grid.
        let fine_polish_1d = |cur_f_mid: &mut f64, cur_dr: &mut f64, refine_drift: bool| {
            let mut bp = chirp_corr_win(*cur_f_mid, *cur_dr, dur_sec).norm_sqr();
            let f_steps = [(0.0005, 4isize), (0.0001, 4), (0.00002, 4)];
            let d_steps = [
                ((0.4 * inv_t2).max(0.000020), 4isize),
                ((0.08 * inv_t2).max(0.000004), 4),
                ((0.015 * inv_t2).max(0.0000008), 4),
            ];
            for idx in 0..f_steps.len() {
                let (df_s, nf) = f_steps[idx];
                let base_fm = *cur_f_mid;
                for kf in -nf..=nf {
                    if kf == 0 {
                        continue;
                    }
                    let fm = base_fm + (kf as f64) * df_s;
                    let p = chirp_corr_win(fm, *cur_dr, dur_sec).norm_sqr();
                    if p > bp {
                        bp = p;
                        *cur_f_mid = fm;
                    }
                }
                if refine_drift {
                    let (dd_s, nd) = d_steps[idx];
                    let base_dr = *cur_dr;
                    for kd in -nd..=nd {
                        if kd == 0 {
                            continue;
                        }
                        let dr = base_dr + (kd as f64) * dd_s;
                        let p = chirp_corr_win(*cur_f_mid, dr, dur_sec).norm_sqr();
                        if p > bp {
                            bp = p;
                            *cur_dr = dr;
                        }
                    }
                }
            }
        };

        let mut best_amp: Complex64;
        let mut best_pow: f64;

        if is_drifting {
            let mut cur_f_mid = best_f0 + best_drift * t_mid;
            let mut cur_drift = best_drift;
            // Smooth 5-stage 2D pyramid (4 s -> 12 s -> 28 s -> 60 s -> dur_sec) followed by
            // decoupled orthogonal 1D fine polish down to 0.00002 Hz / 0.015/T^2 (> 50 dB null).
            let stages = [
                (4.0f64.min(dur_sec), 0.10f64, 0.0f64, 5isize, 0isize),
                (12.0f64.min(dur_sec), 0.03, 0.003, 5, 4),
                (28.0f64.min(dur_sec), 0.010, 0.0008, 4, 4),
                (60.0f64.min(dur_sec), 0.004, 0.00025, 4, 4),
                (dur_sec, 0.002, (1.8 * inv_t2).max(0.00010), 4, 4),
            ];
            for &(win_s, df_m, dd, nf, nd) in &stages {
                let base_fm = cur_f_mid;
                let base_dr = cur_drift;
                let mut bp = -1.0f64;
                for kf in -nf..=nf {
                    let fm = base_fm + (kf as f64) * df_m;
                    for kd in -nd..=nd {
                        let dr = base_dr + (kd as f64) * dd;
                        let p = chirp_corr_win(fm, dr, win_s).norm_sqr();
                        if p > bp {
                            bp = p;
                            cur_f_mid = fm;
                            cur_drift = dr;
                        }
                    }
                }
            }
            fine_polish_1d(&mut cur_f_mid, &mut cur_drift, true);
            best_drift = cur_drift;
            best_f0 = cur_f_mid - cur_drift * t_mid;
            best_amp = chirp_corr(&work, best_f0, best_drift);
            best_pow = best_amp.norm_sqr();
        } else {
            // Stationary CW: fast 3-stage windowed 1D pyramid (16 s -> 48 s -> dur_sec) plus
            // fine 1D polish down to 0.00002 Hz (> 50 dB cancellation on any off-bin tone).
            // Captures `f_mid_16s` as an unbiased midpoint frequency seed for the slow-drift path.
            let mut f_stat = best_f0;
            let mut f_mid_16s = best_f0;
            for &(stage_idx, win_s, df, nf) in &[
                (0usize, 16.0f64.min(dur_sec), 0.04f64, 6isize),
                (1usize, 48.0f64.min(dur_sec), 0.012f64, 4isize),
                (2usize, dur_sec, 0.002f64, 6isize),
            ] {
                let base_f = f_stat;
                let mut bp = -1.0f64;
                for k in -nf..=nf {
                    let f = base_f + (k as f64) * df;
                    let p = chirp_corr_win(f, 0.0, win_s).norm_sqr();
                    if p > bp {
                        bp = p;
                        f_stat = f;
                    }
                }
                if stage_idx == 0 {
                    f_mid_16s = f_stat;
                }
            }
            let mut zero_dr = 0.0f64;
            fine_polish_1d(&mut f_stat, &mut zero_dr, false);
            best_f0 = f_stat;
            best_amp = chirp_corr(&work, best_f0, 0.0);
            best_pow = best_amp.norm_sqr();

            // Whenever stationary coherence drops below 0.85 * ref_cw_pow (true zero-drift CW
            // achieves ~0.95..1.05, whereas even 0.015–0.25 Hz/min slow-drifting birdies suffer
            // Fresnel loss across 118–130 s buffers before hitting the 0.20 coherence gate), run a
            // fast windowed 2D slow-drift pyramid seeded from `f_mid_16s` + orthogonal 1D polish
            // and keep whichever candidate leaves strictly lower full-buffer residual energy.
            if ref_cw_pow > 0.0 && best_pow < 0.85 * ref_cw_pow {
                let mut cur_f_mid = f_mid_16s;
                let mut cur_dr = 0.0f64;
                // Start the 2D drift search at 48 s (where the chirp Fresnel mainlobe 2/T^2 =
                // 0.00087 Hz/s provides real drift observability without noise pulling cur_dr off
                // peak), covering ±0.24 Hz/min, then refine on the full buffer.
                let slow_stages = [
                    (48.0f64.min(dur_sec), 0.010f64, 0.0005f64, 5isize, 8isize),
                    (dur_sec, 0.0025, (1.8 * inv_t2).max(0.00010), 4, 4),
                ];
                for &(win_s, df_step, dd_step, nf, nd) in &slow_stages {
                    let base_fm = cur_f_mid;
                    let base_dr = cur_dr;
                    let mut bp = -1.0f64;
                    for kf in -nf..=nf {
                        let fm = base_fm + (kf as f64) * df_step;
                        for kd in -nd..=nd {
                            let dr = base_dr + (kd as f64) * dd_step;
                            let p = chirp_corr_win(fm, dr, win_s).norm_sqr();
                            if p > bp {
                                bp = p;
                                cur_f_mid = fm;
                                cur_dr = dr;
                            }
                        }
                    }
                }
                fine_polish_1d(&mut cur_f_mid, &mut cur_dr, true);
                let f0_try = cur_f_mid - cur_dr * t_mid;
                let a = chirp_corr(&work, f0_try, cur_dr);
                let p = a.norm_sqr();
                if p.is_finite() && p > best_pow {
                    best_pow = p;
                    best_f0 = f0_try;
                    best_drift = cur_dr;
                    best_amp = a;
                }
            }
        }

        // Coherence gate: a true persistent/drifting CW carrier correlates coherently across
        // the buffer (`best_pow / ref_cw_pow ~ 0.3..1.0`), whereas a strong hopping 8-FSK
        // OHFD120 signal only leaks ~0.002..0.02 coherent power relative to its 75th-pct power.
        // On rejection, mask this candidate and continue so weaker genuine CW birdies elsewhere
        // in the passband still get excised.
        if !best_pow.is_finite()
            || best_pow <= 1e-18
            || (ref_cw_pow > 0.0 && best_pow < 0.20 * ref_cw_pow)
        {
            if is_drifting {
                reject_drifting = true;
            } else {
                for off in -2isize..=2isize {
                    let b = (peak_bin as isize + off).rem_euclid(n_fft as isize) as usize;
                    rejected_bins[b] = true;
                }
            }
            continue;
        }

        // Subtract exact linear-chirp complex sinusoid in time domain
        let inv_fs = 1.0 / OHFD_BASEBAND_FS_HZ;
        let k_lin = TAU * best_f0 * inv_fs;
        let k_quad = 0.5 * TAU * best_drift * inv_fs * inv_fs;
        let mut osc = Complex64::new(1.0, 0.0);
        let mut step = Complex64::new(k_lin.cos(), k_lin.sin());
        let dstep = Complex64::new((2.0 * k_quad).cos(), (2.0 * k_quad).sin());
        for x in &mut work {
            *x -= best_amp * osc;
            osc *= step;
            step *= dstep;
        }
        let _ = _iter;
    }

    work
}

/// Local-window kurtosis-gated QRN impulse blanker for `800 Hz` OHFD complex baseband buffers.
///
/// A long (`130 s`) continuous RX ring buffer containing a strong `27.5 s` `OHFD30` (or partially
/// overlapping `OHFD60`) burst has global excess kurtosis `~1/0.21 - 2 = +2.7 >= 2.0`, so running
/// a global kurtosis blanker against the 79%-quiet global median blanks ~97% of valid strong
/// `OHFD30` signals! Evaluating kurtosis and robust RMS inside local `2.0 s` (`1600`-sample)
/// blocks and capping blanked runs to `<= 300 ms` (`240` samples, with a sustained `200 ms`
/// boundary continuity guard against turn-on/turn-off edges) preserves 100% of strong
/// `OHFD30`/`OHFD60`/`OHFD120` frames in arbitrary-length ring buffers while still zero-blanking
/// real impulsive QRN crashes (including crashes straddling a 2.0 s boundary with decaying FIR
/// ringing tails). Rare QRN bursts lasting 300–500 ms are intentionally left unblanked as a
/// safety margin for burst edges.
fn blank_ohfd_qrn_local(
    bb: &[Complex64],
    threshold_sigma: f64,
    kurtosis_gate: f64,
) -> Vec<Complex64> {
    const LOCAL_WIN_SAMPLES: usize = 1_600; // 2.0 s @ 800 Hz baseband
    const MIN_KURTOSIS_CHUNK_SAMPLES: usize = 128; // Skip noisy kurtosis on tiny trailing chunks
    const MAX_SPIKE_RUN_SAMPLES: usize = 240; // 300 ms @ 800 Hz baseband
    const BOUNDARY_CONT_WIN_SAMPLES: usize = 160; // 200 ms sustained continuation check across boundary
    const MIN_BOUNDARY_CONT_SAMPLES: usize = 32; // 40 ms minimum adjacent slice to claim continuation

    let n = bb.len();
    let mut out = bb.to_vec();
    if n == 0 {
        return out;
    }

    let mut flagged = vec![false; n];
    let mut block_thresh = vec![f64::INFINITY; n.div_ceil(LOCAL_WIN_SAMPLES)];

    for (blk_idx, chunk) in bb.chunks(LOCAL_WIN_SAMPLES).enumerate() {
        let base = blk_idx * LOCAL_WIN_SAMPLES;
        let mut any_non_finite = false;
        for (i, v) in chunk.iter().enumerate() {
            if !v.re.is_finite() || !v.im.is_finite() {
                out[base + i] = Complex64::new(0.0, 0.0);
                any_non_finite = true;
            }
        }
        if chunk.len() < MIN_KURTOSIS_CHUNK_SAMPLES {
            continue;
        }
        if !any_non_finite && complex_excess_kurtosis(chunk) < kurtosis_gate {
            continue;
        }
        let rms = robust_rms_estimate(chunk);
        let thresh = threshold_sigma * rms;
        block_thresh[blk_idx] = thresh;
        for (i, v) in chunk.iter().enumerate() {
            let mag = v.norm();
            if mag.is_finite() && mag > thresh {
                flagged[base + i] = true;
            }
        }
    }

    let has_sustained_continuation = |slice: &[Complex64], thresh: f64| -> bool {
        if slice.len() < MIN_BOUNDARY_CONT_SAMPLES {
            return false;
        }
        let above = slice.iter().filter(|v| v.norm() > thresh).count();
        above * 2 >= slice.len()
    };

    let mut i = 0usize;
    while i < n {
        if !flagged[i] {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && flagged[i] {
            i += 1;
        }
        let end = i;
        let run_len = end - start;
        if run_len > MAX_SPIKE_RUN_SAMPLES {
            continue;
        }
        // If this run terminated only because it hit a 2.0 s block boundary where a sustained
        // strong OHFD frame continues across the adjacent 200 ms window in `out` (already cleaned
        // of non-finite values), leave it intact. Short QRN/FIR ringing tails (< 50% of 200 ms)
        // never satisfy this check and are still blanked cleanly.
        let thresh_start = block_thresh[start / LOCAL_WIN_SAMPLES];
        let thresh_end = block_thresh[(end - 1) / LOCAL_WIN_SAMPLES];
        let continues_left = start > 0
            && start.is_multiple_of(LOCAL_WIN_SAMPLES)
            && has_sustained_continuation(
                &out[start.saturating_sub(BOUNDARY_CONT_WIN_SAMPLES)..start],
                thresh_start,
            );
        let continues_right = end < n
            && end.is_multiple_of(LOCAL_WIN_SAMPLES)
            && has_sustained_continuation(
                &out[end..(end + BOUNDARY_CONT_WIN_SAMPLES).min(n)],
                thresh_end,
            );
        if continues_left || continues_right {
            continue;
        }
        for v in &mut out[start..end] {
            *v = Complex64::new(0.0, 0.0);
        }
    }
    out
}

/// Apply combined QRM/QRN conditioning: pre-blank extreme lightning impulses (so they don't bias
/// CW fitting), excise persistent CW birdies in time domain, then apply local kurtosis-gated
/// impulse blanking.
fn preprocess_ohfd_baseband(bb: &[Complex64], planner: &mut FftPlanner<f64>) -> Vec<Complex64> {
    let work = blank_ohfd_qrn_local(bb, 3.5, 2.0);
    let work = excise_persistent_cw_tones(&work, planner);
    blank_ohfd_qrn_local(&work, 3.2, 2.5)
}

/// Robust noise variance estimator for complex circular Gaussian off-tone powers (`median / ln 2`),
/// immune to partial overlap from a strong neighboring signal hitting a handful of off-tone bins.
fn robust_noise_var_from_powers(powers: &mut [f64]) -> f64 {
    if powers.is_empty() {
        return 1e-18;
    }
    let mid = powers.len() / 2;
    let (_, &mut med, _) = powers.select_nth_unstable_by(mid, f64::total_cmp);
    (med / std::f64::consts::LN_2).max(1e-18)
}

/// Zero-phase O(N) boxcar moving average over `[i - half_w, i + half_w]` (clamped at edges).
fn smooth_complex_boxcar(src: &[Complex64], half_w: usize) -> Vec<Complex64> {
    let n = src.len();
    if n == 0 || half_w == 0 {
        return src.to_vec();
    }
    let mut prefix = Vec::with_capacity(n + 1);
    prefix.push(Complex64::new(0.0, 0.0));
    let mut acc = Complex64::new(0.0, 0.0);
    for &v in src {
        acc += v;
        prefix.push(acc);
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let lo = i.saturating_sub(half_w);
        let hi = i.saturating_add(half_w).saturating_add(1).min(n);
        let cnt = (hi - lo) as f64;
        out.push((prefix[hi] - prefix[lo]) / cnt);
    }
    out
}

/// Synthesize unit-amplitude continuous-phase OHFD reference waveform for SIC subtraction.
fn synth_sic_reference(
    syms: &[u8; OHFD_TOTAL_SYMBOLS],
    tier: OhfdTier,
    f0_hz: f64,
    drift_hz_per_sec: f64,
    gfsk_bt: Option<f64>,
) -> Vec<Complex64> {
    let n_sym = tier.samples_per_symbol_800hz();
    let frame_len = OHFD_TOTAL_SYMBOLS * n_sym;
    let df = tier.tone_spacing_hz();
    let inv_fs = 1.0 / OHFD_BASEBAND_FS_HZ;

    let mut inst_freq = vec![0.0f64; frame_len];
    for (k, &tone) in syms.iter().enumerate() {
        let f = f0_hz + (tone as f64) * df;
        let base = k * n_sym;
        inst_freq[base..base + n_sym].fill(f);
    }

    if let Some(bt) = gfsk_bt {
        if bt > 0.0 {
            let sigma = (0.5 * (2.0f64.ln()).sqrt() / (std::f64::consts::PI * bt)) * (n_sym as f64);
            let half = (3.0 * sigma).ceil() as usize;
            if half > 0 {
                let mut kernel = vec![0.0f64; 2 * half + 1];
                let mut sum = 0.0;
                for (i, slot) in kernel.iter_mut().enumerate() {
                    let x = (i as isize - half as isize) as f64;
                    let w = (-0.5 * (x / sigma).powi(2)).exp();
                    *slot = w;
                    sum += w;
                }
                for w in &mut kernel {
                    *w /= sum;
                }
                let raw = inst_freq.clone();
                for (n, dst) in inst_freq.iter_mut().enumerate() {
                    let mut acc = 0.0;
                    for (j, &w) in kernel.iter().enumerate() {
                        let idx = (n as isize + j as isize - half as isize)
                            .clamp(0, (frame_len - 1) as isize)
                            as usize;
                        acc += raw[idx] * w;
                    }
                    *dst = acc;
                }
            }
        }
    }

    let mut ref_sig = Vec::with_capacity(frame_len);
    let mut phase = 0.0f64;
    for (n, &f_base) in inst_freq.iter().enumerate() {
        let f = f_base + drift_hz_per_sec * ((n as f64) * inv_fs);
        ref_sig.push(Complex64::new(phase.cos(), phase.sin()));
        phase = (phase + TAU * f * inv_fs).rem_euclid(TAU);
    }
    ref_sig
}

/// Per-symbol complex matched-filter projections `z[0..172]` against a fast rectangular reference.
fn sic_symbol_projections(
    work_bb: &[Complex64],
    s0: usize,
    syms: &[u8; OHFD_TOTAL_SYMBOLS],
    tier: OhfdTier,
    f0_hz: f64,
    drift_hz_per_sec: f64,
) -> [Complex64; OHFD_TOTAL_SYMBOLS] {
    let n_sym = tier.samples_per_symbol_800hz();
    let df = tier.tone_spacing_hz();
    let inv_fs = 1.0 / OHFD_BASEBAND_FS_HZ;
    let inv_n = 1.0 / (n_sym as f64);

    let mut z = [Complex64::new(0.0, 0.0); OHFD_TOTAL_SYMBOLS];
    let mut phase = 0.0f64;
    let mut idx = 0usize;
    for (k, slot) in z.iter_mut().enumerate() {
        let f_tone = f0_hz + (syms[k] as f64) * df;
        let mut acc = Complex64::new(0.0, 0.0);
        for _u in 0..n_sym {
            let f = f_tone + drift_hz_per_sec * ((idx as f64) * inv_fs);
            let r_conj = Complex64::new(phase.cos(), -phase.sin());
            acc += work_bb[s0 + idx] * r_conj;
            phase = (phase + TAU * f * inv_fs).rem_euclid(TAU);
            idx += 1;
        }
        *slot = acc * inv_n;
    }
    z
}

/// Reconstruct a decoded `OHFD` signal with all-172-symbol `(s0, f0, drift)` polish, GFSK/CPFSK
/// shape auto-matching, and fading-adaptive `wsprd`-style smooth sliding-window complex envelope
/// estimation, then subtract it from `work_bb` (cancels both steady AWGN and Watterson fading
/// interferers cleanly without carving out overlapping weak signals).
fn subtract_decoded_signal(
    work_bb: &mut [Complex64],
    frame: &OhfdFrame,
    tier: OhfdTier,
    start_sample: f64,
    mut f0_hz: f64,
    mut drift_hz_per_sec: f64,
    snr_2500_db: f64,
) {
    if !start_sample.is_finite() || !f0_hz.is_finite() || !drift_hz_per_sec.is_finite() {
        return;
    }
    let Ok(syms) = encode_ohfd_symbols(frame, tier) else {
        return;
    };
    let n_sym = tier.samples_per_symbol_800hz();
    let frame_len = OHFD_TOTAL_SYMBOLS * n_sym;
    if work_bb.len() < frame_len {
        return;
    }
    let max_s0 = work_bb.len() - frame_len;
    let mut s0 = (start_sample.round().max(0.0) as usize).min(max_s0);
    let t_sym = tier.symbol_sec();
    let t_frame = tier.frame_duration_sec();
    let df = tier.tone_spacing_hz();

    let eval_timing = |s_cand: usize, f_cur: f64, dr_cur: f64| -> f64 {
        let z = sic_symbol_projections(work_bb, s_cand, &syms, tier, f_cur, dr_cur);
        z.iter().map(|c| c.norm_sqr()).sum()
    };

    // 1) Closed-form frequency + drift polish using lag-1 symbol phase differentials across all
    //    172 symbols, with tier-scaled drift clamps and lag-1 coherent-real rollback safety.
    let lag1_halves = |s_cur: usize, f_cur: f64, dr_cur: f64| -> (Complex64, Complex64) {
        let z = sic_symbol_projections(work_bb, s_cur, &syms, tier, f_cur, dr_cur);
        let mut sum_lo = Complex64::new(0.0, 0.0);
        let mut sum_hi = Complex64::new(0.0, 0.0);
        let mid = (OHFD_TOTAL_SYMBOLS - 1) / 2;
        for k in 0..(OHFD_TOTAL_SYMBOLS - 1) {
            let d1 = z[k + 1] * z[k].conj();
            if k < mid {
                sum_lo += d1;
            } else {
                sum_hi += d1;
            }
        }
        (sum_lo, sum_hi)
    };

    let max_dd = (0.35 * df / t_frame).min(0.04);
    let polish_freq_drift = |s_cur: usize, f_cur: &mut f64, dr_cur: &mut f64| {
        let (mut sum_lo, mut sum_hi) = lag1_halves(s_cur, *f_cur, *dr_cur);
        let mut cur_coh = sum_lo.re + sum_hi.re;
        for _ in 0..2 {
            if sum_lo.norm_sqr() <= 1e-18 || sum_hi.norm_sqr() <= 1e-18 {
                break;
            }
            let f_err_lo = sum_lo.arg() / (TAU * t_sym);
            let f_err_hi = sum_hi.arg() / (TAU * t_sym);
            let d_drift = ((f_err_hi - f_err_lo) / (0.5 * t_frame)).clamp(-max_dd, max_dd);
            let d_f0 =
                (0.5 * (f_err_lo + f_err_hi) - d_drift * (0.5 * t_frame)).clamp(-0.35 * df, 0.35 * df);
            let cand_f = *f_cur + d_f0;
            let cand_dr = *dr_cur + d_drift;
            let (next_lo, next_hi) = lag1_halves(s_cur, cand_f, cand_dr);
            let cand_coh = next_lo.re + next_hi.re;
            if cand_coh.is_finite() && cand_coh >= cur_coh {
                *f_cur = cand_f;
                *dr_cur = cand_dr;
                sum_lo = next_lo;
                sum_hi = next_hi;
                cur_coh = cand_coh;
                if d_f0.abs() < 1e-4 && d_drift.abs() < 1e-5 {
                    break;
                }
            } else {
                break;
            }
        }
    };

    polish_freq_drift(s0, &mut f0_hz, &mut drift_hz_per_sec);

    // 2) Coarse-to-fine integer timing polish maximizing incoherent all-172-symbol energy (fading-safe!)
    let mut best_score = eval_timing(s0, f0_hz, drift_hz_per_sec);
    let step_coarse = (n_sym / 32).max(2);
    let mut best_s0 = s0;
    for k in -4isize..=4isize {
        let cand = (s0 as isize + k * (step_coarse as isize)).clamp(0, max_s0 as isize) as usize;
        if cand == s0 {
            continue;
        }
        let sc = eval_timing(cand, f0_hz, drift_hz_per_sec);
        if sc > best_score {
            best_score = sc;
            best_s0 = cand;
        }
    }
    s0 = best_s0;
    let fine_rad = step_coarse as isize;
    for k in -fine_rad..=fine_rad {
        let cand = (s0 as isize + k).clamp(0, max_s0 as isize) as usize;
        if cand == s0 {
            continue;
        }
        let sc = eval_timing(cand, f0_hz, drift_hz_per_sec);
        if sc > best_score {
            best_score = sc;
            best_s0 = cand;
        }
    }
    s0 = best_s0;

    // Final freq + drift polish at exact timing `s0`
    polish_freq_drift(s0, &mut f0_hz, &mut drift_hz_per_sec);

    // 3) Smooth sliding-window complex envelope estimation (two-pass boxcar = zero-phase triangle LPF).
    //    Adapt window bandwidth ONCE from 1.0 s complex block coherence so both GFSK (`BT=1.0`)
    //    and hard-stepped CPFSK (`None`) are compared fairly at the exact same smoothing width:
    //    steady AWGN/Quiet signals use a wide window (zero overfitting of overlapping weak peers)
    //    while fading HF signals (Watterson QSB/Doppler) tighten to ~1.8 Hz two-sided -3 dB BW.
    let seg = &work_bb[s0..s0 + frame_len];
    let e_before: f64 = seg.iter().map(|c| c.norm_sqr()).sum();
    if !e_before.is_finite() || e_before <= 1e-18 {
        return;
    }

    let ref_gfsk = synth_sic_reference(&syms, tier, f0_hz, drift_hz_per_sec, Some(1.0));
    let raw_gfsk: Vec<Complex64> = seg
        .iter()
        .zip(&ref_gfsk)
        .map(|(&x, &r)| x * r.conj())
        .collect();
    let blk_len = 800usize;
    let n_blks = (frame_len / blk_len).max(1);
    let mut g_mean = Complex64::new(0.0, 0.0);
    let mut blks = Vec::with_capacity(n_blks);
    for b in 0..n_blks {
        let lo = b * blk_len;
        let hi = ((b + 1) * blk_len).min(frame_len);
        let acc: Complex64 = raw_gfsk[lo..hi].iter().copied().sum();
        let bm = acc / ((hi - lo) as f64);
        g_mean += bm;
        blks.push(bm);
    }
    g_mean /= n_blks as f64;
    let mean_pow = g_mean.norm_sqr();
    let blk_avg_pow: f64 = blks.iter().map(|c| c.norm_sqr()).sum::<f64>() / (n_blks as f64);
    let is_fading = blk_avg_pow > 1e-12 && (mean_pow / blk_avg_pow) < 0.65;

    let half_w = if is_fading {
        if snr_2500_db >= -12.0 {
            140usize // L=281 two-pass boxcar -> ~0.91 Hz one-sided / ~1.81 Hz two-sided -3 dB BW
        } else {
            280usize
        }
    } else if snr_2500_db >= -6.0 {
        320usize // steady strong signal: absorbs residual drift/Si5351 quant with <0.15% cross-talk
    } else {
        640usize // steady medium/weak signal: near-zero noise/peer overfitting
    };

    let ref_cpfsk = synth_sic_reference(&syms, tier, f0_hz, drift_hz_per_sec, None);
    let raw_cpfsk: Vec<Complex64> = seg
        .iter()
        .zip(&ref_cpfsk)
        .map(|(&x, &r)| x * r.conj())
        .collect();

    let mut best_after = e_before;
    let mut best_sub: Option<(Vec<Complex64>, Vec<Complex64>)> = None;

    for (ref_sig, raw) in [(ref_gfsk, raw_gfsk), (ref_cpfsk, raw_cpfsk)] {
        let pass1 = smooth_complex_boxcar(&raw, half_w);
        let env = smooth_complex_boxcar(&pass1, half_w);

        let e_after: f64 = seg
            .iter()
            .zip(&env)
            .zip(&ref_sig)
            .map(|((&x, &e), &r)| (x - e * r).norm_sqr())
            .sum();
        if e_after.is_finite() && e_after < best_after {
            best_after = e_after;
            best_sub = Some((ref_sig, env));
        }
    }

    if let Some((ref_sig, env)) = best_sub {
        for ((x, &e), &r) in work_bb[s0..s0 + frame_len]
            .iter_mut()
            .zip(&env)
            .zip(&ref_sig)
        {
            *x -= e * r;
        }
    }
}

// ---------------------------------------------------------------------------
// LDPC Graph + Sum-Product Belief Propagation + Bitset GF(2) OSD-2/3 Decoder
// ---------------------------------------------------------------------------

struct OhfdLdpcGraph {
    /// For each check node `0..288`, the 5 adjacent variable nodes `0..432`.
    check_vars: Vec<[usize; 5]>,
    /// For each variable node `0..432`, list of `(check_idx, pos_in_check)`.
    var_checks: Vec<Vec<(usize, usize)>>,
}

fn ldpc_graph() -> &'static OhfdLdpcGraph {
    static GRAPH: OnceLock<OhfdLdpcGraph> = OnceLock::new();
    GRAPH.get_or_init(|| {
        const Z: usize = 8;
        let mut check_vars = vec![[0usize; 5]; OHFD_PARITY_BITS];
        let mut var_checks: Vec<Vec<(usize, usize)>> =
            (0..OHFD_CODE_BITS).map(|_| Vec::with_capacity(4)).collect();

        for (rb, row_spec) in OHFD_LDPC_H_BASE.iter().enumerate() {
            for z in 0..Z {
                let c_row = rb * Z + z;
                for (slot, &(cb, sh)) in row_spec.iter().enumerate() {
                    let v_col = (cb as usize) * Z + ((z + sh as usize) % Z);
                    check_vars[c_row][slot] = v_col;
                    var_checks[v_col].push((c_row, slot));
                }
            }
        }

        OhfdLdpcGraph {
            check_vars,
            var_checks,
        }
    })
}

fn check_syndrome(bits: &[u8; OHFD_CODE_BITS]) -> bool {
    let g = ldpc_graph();
    for vars in &g.check_vars {
        let p = bits[vars[0]] ^ bits[vars[1]] ^ bits[vars[2]] ^ bits[vars[3]] ^ bits[vars[4]];
        if p != 0 {
            return false;
        }
    }
    true
}

fn bits432_to_msg_bytes(bits: &[u8; OHFD_CODE_BITS]) -> [u8; OHFD_MSG_BYTES] {
    let mut msg = [0u8; OHFD_MSG_BYTES];
    for (i, &b) in bits[..OHFD_MSG_BITS].iter().enumerate() {
        if (b & 1) != 0 {
            msg[i / 8] |= 1u8 << (7 - (i % 8));
        }
    }
    msg
}

fn validate_codeword_frame(bits: &[u8; OHFD_CODE_BITS]) -> Option<OhfdFrame> {
    let msg = bits432_to_msg_bytes(bits);
    let info = verify_ohfd_crc24(&msg)?;
    unpack_ohfd_frame(&info).ok()
}

/// Exact Sum-Product Belief Propagation (tanh box-plus rule) with early exit.
/// Returns `(Option<OhfdFrame>, posterior_llrs)`.
fn decode_bp_sum_product(
    ch_llr: &[f64; OHFD_CODE_BITS],
    max_iter: usize,
) -> (Option<OhfdFrame>, [f64; OHFD_CODE_BITS]) {
    let g = ldpc_graph();
    // Messages on edges: c2v[check][0..5], v2c[check][0..5] (stack-allocated: zero heap allocs).
    let mut c2v = [[0.0f64; 5]; OHFD_PARITY_BITS];
    let mut v2c = [[0.0f64; 5]; OHFD_PARITY_BITS];

    // Initialize v2c with channel LLRs (clamped to avoid tanh saturation to +-1.0)
    for (c, vars) in g.check_vars.iter().enumerate() {
        for s in 0..5 {
            v2c[c][s] = ch_llr[vars[s]].clamp(-25.0, 25.0);
        }
    }

    let mut post = *ch_llr;
    let mut hard = [0u8; OHFD_CODE_BITS];

    for _iter in 0..max_iter {
        // Check-node update (exact tanh product rule for degree-5 checks)
        for c in 0..OHFD_PARITY_BITS {
            let mut t = [0.0f64; 5];
            for s in 0..5 {
                t[s] = (0.5 * v2c[c][s]).tanh();
            }
            for (s, c2v_slot) in c2v[c].iter_mut().enumerate() {
                let mut prod = 1.0f64;
                for (j, &tj) in t.iter().enumerate() {
                    if j != s {
                        prod *= tj;
                    }
                }
                let clamped = prod.clamp(-0.999_999_999, 0.999_999_999);
                *c2v_slot = 2.0 * clamped.atanh();
            }
        }

        // Variable-node update + posterior calculation
        for v in 0..OHFD_CODE_BITS {
            let mut sum = ch_llr[v].clamp(-25.0, 25.0);
            for &(c, s) in &g.var_checks[v] {
                sum += c2v[c][s];
            }
            post[v] = sum;
            hard[v] = if sum < 0.0 { 1 } else { 0 };
            for &(c, s) in &g.var_checks[v] {
                v2c[c][s] = (sum - c2v[c][s]).clamp(-25.0, 25.0);
            }
        }

        if check_syndrome(&hard) {
            if let Some(frame) = validate_codeword_frame(&hard) {
                return (Some(frame), post);
            }
        }
    }

    (None, post)
}

#[inline]
fn xor_words7(dst: &mut [u64; 7], src: &[u64; 7]) {
    for k in 0..7 {
        dst[k] ^= src[k];
    }
}

#[inline]
fn get_bit7(w: &[u64; 7], idx: usize) -> bool {
    ((w[idx / 64] >> (idx % 64)) & 1) != 0
}

#[inline]
fn set_bit7(w: &mut [u64; 7], idx: usize) {
    w[idx / 64] |= 1u64 << (idx % 64);
}

/// Bitset GF(2) Ordered Statistics Decoding (`OSD-0..=3`) with strict soft-discrepancy gating.
///
/// Uses `reliability_llr` (typically BP-enhanced posterior) to choose the 144 Most Reliable
/// Independent Positions (MRIPs), and evaluates every candidate against the true `ch_llr`
/// correlation discrepancy so pure-noise false alarms stay strictly zero.
fn decode_osd(
    ch_llr: &[f64; OHFD_CODE_BITS],
    rank_llr: &[f64; OHFD_CODE_BITS],
    osd_order: u8,
    max_norm_discrepancy: f64,
) -> Option<(OhfdFrame, u8, f64)> {
    let g = ldpc_graph();

    // Sort bit indices by ASCENDING |rank_llr| so least-reliable bits become parity pivots first;
    // then the remaining 144 non-pivot columns are guaranteed to be the 144 Most Reliable
    // Independent Positions (MRIPs)!
    let mut order: [usize; OHFD_CODE_BITS] = std::array::from_fn(|i| i);
    order.sort_by(|&a, &b| {
        rank_llr[a]
            .abs()
            .total_cmp(&rank_llr[b].abs())
    });

    // Permute H columns into `order`: col `j` corresponds to original bit `order[j]`.
    let mut rows = [[0u64; 7]; OHFD_PARITY_BITS];
    let mut inv_order = [0usize; OHFD_CODE_BITS];
    for (new_c, &old_c) in order.iter().enumerate() {
        inv_order[old_c] = new_c;
    }
    for (r, vars) in g.check_vars.iter().enumerate() {
        for &old_c in vars {
            set_bit7(&mut rows[r], inv_order[old_c]);
        }
    }

    // Reduced Row Echelon Form (RREF) picking lowest-index (least-reliable) pivot columns first.
    let mut pivot_col_for_row = [usize::MAX; OHFD_PARITY_BITS];
    let mut is_pivot_col = [false; OHFD_CODE_BITS];
    let mut cur_row = 0usize;
    for (col, piv_flag) in is_pivot_col.iter_mut().enumerate() {
        if cur_row >= OHFD_PARITY_BITS {
            break;
        }
        let mut piv = None;
        for (r, row) in rows.iter().enumerate().skip(cur_row) {
            if get_bit7(row, col) {
                piv = Some(r);
                break;
            }
        }
        let Some(p) = piv else {
            continue;
        };
        if p != cur_row {
            rows.swap(p, cur_row);
        }
        let piv_row = rows[cur_row];
        for (r, row) in rows.iter_mut().enumerate() {
            if r != cur_row && get_bit7(row, col) {
                xor_words7(row, &piv_row);
            }
        }
        pivot_col_for_row[cur_row] = col;
        *piv_flag = true;
        cur_row += 1;
    }
    if cur_row != OHFD_PARITY_BITS {
        return None;
    }

    // Collect the 144 MRIP columns in ASCENDING reliability order (index 0 = least reliable MRIP).
    let mut mrip_cols = [0usize; OHFD_MSG_BITS];
    let mut m_idx = 0usize;
    for (col, &is_piv) in is_pivot_col.iter().enumerate() {
        if !is_piv {
            mrip_cols[m_idx] = col;
            m_idx += 1;
        }
    }
    debug_assert_eq!(m_idx, OHFD_MSG_BITS);

    // Build systematic generator rows in ORIGINAL bit numbering (as [u64; 7]) for each of the
    // 144 MRIPs: flipping MRIP `k` flips `gen_mrip[k]` in original codeword coordinates!
    let mut gen_mrip = [[0u64; 7]; OHFD_MSG_BITS];
    for (k, &mc) in mrip_cols.iter().enumerate() {
        set_bit7(&mut gen_mrip[k], order[mc]);
        for r in 0..OHFD_PARITY_BITS {
            if get_bit7(&rows[r], mc) {
                set_bit7(&mut gen_mrip[k], order[pivot_col_for_row[r]]);
            }
        }
    }

    // Hard decisions & weights from TRUE channel LLRs (unbiased soft metric!).
    // Compute discrepancy ONLY over the 288 dependent (non-MRIP) bits so pure noise centers
    // sharply at 0.50 ± 0.03 instead of being diluted by the 144 forced MRIP bits.
    // On every CRC-valid candidate we ALSO enforce a Winsorized (3x median) Rademacher/Hoeffding
    // dependent-bit z-score (`z_dep >= 5.0`), preserving full unclipped soft-LLR sensitivity on
    // weak AWGN signals while preventing 5-10 strong 80m QRM/lightning spikes from collapsing
    // `N_eff` and forging `norm_discrepancy <= 0.30`.
    const MIN_OSD_DEP_ZSCORE: f64 = 5.0;
    let mut y_hard = [0u64; 7];
    let mut dep_mask = [0u64; 7];
    let mut abs_ch = [0.0f64; OHFD_CODE_BITS];
    let mut dep_vals = [0.0f64; OHFD_CODE_BITS];
    let mut dep_len = 0usize;
    let mut sum_abs_dep = 0.0f64;
    for col in 0..OHFD_CODE_BITS {
        let orig = order[col];
        let l = ch_llr[orig];
        if !l.is_finite() {
            return None;
        }
        if l < 0.0 {
            set_bit7(&mut y_hard, orig);
        }
        let a = l.abs();
        abs_ch[orig] = a;
        if is_pivot_col[col] {
            set_bit7(&mut dep_mask, orig);
            dep_vals[dep_len] = a;
            dep_len += 1;
            sum_abs_dep += a;
        }
    }
    if dep_len == 0 || !sum_abs_dep.is_finite() || sum_abs_dep <= 1e-9 {
        return None;
    }
    let med_idx = dep_len / 2;
    let (_, med_ref, _) = dep_vals[..dep_len].select_nth_unstable_by(med_idx, |a, b| a.total_cmp(b));
    let mut dep_scale = *med_ref;
    if dep_scale <= 1e-9 {
        let p75_idx = (dep_len * 3) / 4;
        let (_, p75_ref, _) =
            dep_vals[..dep_len].select_nth_unstable_by(p75_idx, |a, b| a.total_cmp(b));
        dep_scale = *p75_ref;
    }
    if !dep_scale.is_finite() || dep_scale <= 1e-9 {
        return None;
    }
    let dep_cap = 3.0 * dep_scale;
    let mut w_dep = [0.0f64; OHFD_CODE_BITS];
    let mut sum_w_dep = 0.0f64;
    let mut sum_w2_dep = 0.0f64;
    for col in 0..OHFD_CODE_BITS {
        if is_pivot_col[col] {
            let orig = order[col];
            let w = abs_ch[orig].min(dep_cap);
            w_dep[orig] = w;
            sum_w_dep += w;
            sum_w2_dep += w * w;
        }
    }
    let l2_w_dep = sum_w2_dep.sqrt();
    if !sum_w_dep.is_finite() || !l2_w_dep.is_finite() || sum_w_dep <= 1e-9 || l2_w_dep <= 1e-9 {
        return None;
    }
    let max_d_zdep = 0.5 * (sum_w_dep - MIN_OSD_DEP_ZSCORE * l2_w_dep);
    if max_d_zdep < 0.0 {
        return None;
    }
    let max_discrep = max_norm_discrepancy * sum_abs_dep;

    // Order-0 codeword: hard-decide the 144 MRIPs from `rank_llr` and compute dependent bits.
    let mut cw0 = [0u64; 7];
    for (k, &mc) in mrip_cols.iter().enumerate() {
        let orig_bit = order[mc];
        if rank_llr[orig_bit] < 0.0 {
            xor_words7(&mut cw0, &gen_mrip[k]);
        }
    }

    // Helper: compute dependent-bit discrepancy d_dep(cw) = sum_{i in dep: cw[i] != y_hard[i]} |ch_llr[i]|
    let eval_cw = |cw: &[u64; 7], cutoff: f64| -> Option<f64> {
        let mut d = 0.0f64;
        for w in 0..7 {
            let mut diff = (cw[w] ^ y_hard[w]) & dep_mask[w];
            let base = w * 64;
            while diff != 0 {
                let tz = diff.trailing_zeros() as usize;
                d += abs_ch[base + tz];
                if d > cutoff {
                    return None;
                }
                diff &= diff - 1;
            }
        }
        Some(d)
    };

    // Helper: verify Winsorized Rademacher dependent-bit z-score `z_dep >= MIN_OSD_DEP_ZSCORE`
    // (called only on CRC-24Q-passing candidates; zero inner-loop overhead and immune to QRM spikes).
    let passes_winsorized_zdep = |cw: &[u64; 7]| -> bool {
        let mut d_w = 0.0f64;
        for w in 0..7 {
            let mut diff = (cw[w] ^ y_hard[w]) & dep_mask[w];
            let base = w * 64;
            while diff != 0 {
                let tz = diff.trailing_zeros() as usize;
                d_w += w_dep[base + tz];
                if d_w > max_d_zdep {
                    return false;
                }
                diff &= diff - 1;
            }
        }
        true
    };

    let mut best: Option<(OhfdFrame, u8, f64)> = None;
    let mut best_d = max_discrep;

    let mut try_cw = |cw: &[u64; 7], ord: u8| -> Option<f64> {
        if let Some(d) = eval_cw(cw, best_d) {
            let mut bits = [0u8; OHFD_CODE_BITS];
            for (i, b) in bits.iter_mut().enumerate() {
                *b = u8::from(get_bit7(cw, i));
            }
            if let Some(frame) = validate_codeword_frame(&bits) {
                if !passes_winsorized_zdep(cw) {
                    return None;
                }
                let norm = d / sum_abs_dep;
                best_d = d;
                best = Some((frame, ord, norm));
                return Some(norm);
            }
        }
        None
    };

    // Order 0
    if try_cw(&cw0, 0).is_some_and(|norm| norm < 0.12) {
        return best;
    }

    // Order 1 (all 144 MRIPs)
    if osd_order >= 1 {
        for g1 in &gen_mrip {
            let mut cw = cw0;
            xor_words7(&mut cw, g1);
            try_cw(&cw, 1);
        }
    }

    // Order 2 (pairs of the 64 least-reliable MRIPs -> 2,016 tests)
    if osd_order >= 2 {
        let lim2 = 64.min(OHFD_MSG_BITS);
        for i in 0..lim2 {
            let mut cw1 = cw0;
            xor_words7(&mut cw1, &gen_mrip[i]);
            for g2 in &gen_mrip[(i + 1)..lim2] {
                let mut cw2 = cw1;
                xor_words7(&mut cw2, g2);
                try_cw(&cw2, 2);
            }
        }
    }

    // Order 3 (triples of the 22 least-reliable MRIPs -> 1,540 tests)
    if osd_order >= 3 {
        let lim3 = 22.min(OHFD_MSG_BITS);
        for i in 0..lim3 {
            let mut cw1 = cw0;
            xor_words7(&mut cw1, &gen_mrip[i]);
            for j in (i + 1)..lim3 {
                let mut cw2 = cw1;
                xor_words7(&mut cw2, &gen_mrip[j]);
                for g3 in &gen_mrip[(j + 1)..lim3] {
                    let mut cw3 = cw2;
                    xor_words7(&mut cw3, g3);
                    try_cw(&cw3, 3);
                }
            }
        }
    }

    best
}

// ---------------------------------------------------------------------------
// High-Sensitivity Async / Slotted Spectrogram Sync + Exact ln(I_0) Soft Demod
// ---------------------------------------------------------------------------

/// Accurate fast approximation of `ln(I_0(x))` for `x >= 0`.
#[inline]
fn ln_i0(x: f64) -> f64 {
    let ax = x.abs();
    if ax < 3.75 {
        let t = (ax / 3.75).powi(2);
        let i0 = 1.0
            + t * (3.5156229
                + t * (3.0899424
                    + t * (1.2067492 + t * (0.2659732 + t * (0.0360768 + t * 0.0045813)))));
        i0.ln()
    } else {
        let inv = 3.75 / ax;
        let poly = 0.39894228
            + inv
                * (0.01328592
                    + inv
                        * (0.00225319
                            + inv
                                * (-0.00157565
                                    + inv
                                        * (0.00916281
                                            + inv
                                                * (-0.02057706
                                                    + inv
                                                        * (0.02635537
                                                            + inv
                                                                * (-0.01647633
                                                                    + inv * 0.00392377)))))));
        ax + (poly / ax.sqrt()).ln()
    }
}

#[inline]
fn log_sum_exp4(vals: [f64; 4]) -> f64 {
    let m = vals[0].max(vals[1]).max(vals[2]).max(vals[3]);
    let s = (vals[0] - m).exp()
        + (vals[1] - m).exp()
        + (vals[2] - m).exp()
        + (vals[3] - m).exp();
    m + s.ln()
}

/// Which decoder stage recovered the packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OhfdDecoderStage {
    Bp,
    Osd(u8),
}

/// Receiver configuration for `decode_ohfd_baseband`.
#[derive(Debug, Clone)]
pub struct OhfdRxConfig {
    /// Tiers to search simultaneously (default: all 3 `[Ohfd30, Ohfd60, Ohfd120]`).
    pub tiers: Vec<OhfdTier>,
    /// Total frequency search span centered around `0 Hz` baseband (`[-bw/2, +bw/2]`).
    pub search_bw_hz: f64,
    /// Maximum linear frequency drift to search (Hz/min).
    pub max_drift_hz_per_min: f64,
    /// Optional start-time search window `(t_min_sec, t_max_sec)` relative to buffer start.
    /// `None` enables full asynchronous search across the entire buffer.
    pub time_window_sec: Option<(f64, f64)>,
    /// Maximum OSD order (`0..=3`, default `3`).
    pub osd_order: u8,
    /// Maximum coarse sync candidates evaluated per tier.
    pub max_candidates_per_tier: usize,
    /// Maximum dependent-bit normalized discrepancy gate for OSD acceptance (pure noise ~0.50).
    pub osd_max_norm_discrepancy: f64,
    /// Enable persistent-CW time-domain excision and kurtosis-gated QRN impulse blanking.
    pub enable_qrm_mitigation: bool,
    /// Enable multi-pass Successive Interference Cancellation (SIC) signal subtraction.
    pub enable_sic: bool,
}

impl Default for OhfdRxConfig {
    fn default() -> Self {
        Self {
            tiers: OhfdTier::ALL.to_vec(),
            search_bw_hz: 220.0,
            max_drift_hz_per_min: 4.0,
            time_window_sec: None,
            osd_order: 3,
            max_candidates_per_tier: 32,
            osd_max_norm_discrepancy: 0.30,
            enable_qrm_mitigation: true,
            enable_sic: true,
        }
    }
}

/// One decoded `OHFD` packet with measured timing, frequency, drift, and SNR.
#[derive(Debug, Clone)]
pub struct OhfdDecodeResult {
    pub frame: OhfdFrame,
    pub tier: OhfdTier,
    /// Tone-0 baseband frequency offset (Hz).
    pub carrier_offset_hz: f64,
    /// Estimated linear frequency drift (Hz/min).
    pub drift_hz_per_min: f64,
    /// Estimated burst start time (seconds from start of input buffer).
    pub start_sec: f64,
    /// Estimated SNR referenced to 2500 Hz noise bandwidth (dB).
    pub snr_2500_db: f64,
    /// Coarse Costas sync contrast score.
    pub sync_score: f64,
    /// Decoder stage that succeeded (`Bp` or `Osd(order)`).
    pub decoder_stage: OhfdDecoderStage,
}

#[derive(Debug, Clone, Copy)]
struct SyncCandidate {
    t_step: usize,
    f_bin_signed: isize,
    drift_half_bins: isize,
    score: f64,
}

/// Fast phase-continuous 8-tone matched-filter extraction for one symbol at index `sym_idx`
/// relative to frame start `start_sample`, de-rotated with exact quadratic drift phase so all
/// 172 symbols preserve exact carrier phase continuity across the frame!
#[inline]
#[allow(clippy::too_many_arguments)]
fn symbol_tone_corrs_coherent(
    bb: &[Complex64],
    start_sample: usize,
    sym_idx: usize,
    n_sym: usize,
    f0_hz: f64,
    drift_hz_per_sec: f64,
    sym_fft: &dyn rustfft::Fft<f64>,
    fft_buf: &mut [Complex64],
) -> [Complex64; 8] {
    let mut out = [Complex64::new(0.0, 0.0); 8];
    let rel0 = sym_idx * n_sym;
    let s0 = start_sample + rel0;
    if s0 + n_sym > bb.len() {
        return out;
    }
    let inv_fs = 1.0 / OHFD_BASEBAND_FS_HZ;
    let inv_n = 1.0 / (n_sym as f64);
    let k_lin = -TAU * f0_hz * inv_fs;
    let k_quad = -0.5 * TAU * drift_hz_per_sec * inv_fs * inv_fs;

    // Exact phase at start of symbol `rel0`, then incremental per-sample rotation
    let i0 = rel0 as f64;
    let ph0 = k_lin * i0 + k_quad * i0 * (i0 - 1.0);
    let dph0 = k_lin + 2.0 * k_quad * i0;
    let ddph = 2.0 * k_quad;

    let mut osc = Complex64::new(ph0.cos(), ph0.sin());
    let mut step = Complex64::new(dph0.cos(), dph0.sin());
    let dstep = Complex64::new(ddph.cos(), ddph.sin());

    let slice = &bb[s0..s0 + n_sym];
    for (u, &x) in slice.iter().enumerate() {
        fft_buf[u] = x * osc;
        osc *= step;
        step *= dstep;
    }
    sym_fft.process(&mut fft_buf[..n_sym]);
    for m in 0..8 {
        out[m] = fft_buf[m] * inv_n;
    }
    out
}

/// Evaluate Costas sync quality: returns `(non_coherent_snr, coherent_block_snr)` across all
/// 28 sync symbols for a candidate `(start_sample, f0_hz, drift_hz_per_sec)`.
fn eval_sync_fine(
    bb: &[Complex64],
    start_sample: f64,
    f0_hz: f64,
    drift_hz_per_sec: f64,
    tier: OhfdTier,
    sym_fft: &dyn rustfft::Fft<f64>,
    fft_buf: &mut [Complex64],
) -> (f64, f64) {
    if start_sample < 0.0 {
        return (-1e9, -1e9);
    }
    let s_base = start_sample.round() as usize;
    let n_sym = tier.samples_per_symbol_800hz();
    if s_base + OHFD_TOTAL_SYMBOLS * n_sym > bb.len() {
        return (-1e9, -1e9);
    }
    let costas = tier.costas();

    let mut on_sum = 0.0f64;
    let mut off_pows = [0.0f64; 28 * 7];
    let mut off_idx = 0usize;
    let mut coh_sum = 0.0f64;
    for &blk_start in &OHFD_SYNC_POSITIONS {
        let mut blk_vec = Complex64::new(0.0, 0.0);
        for (j, &tone) in costas.iter().enumerate() {
            let corrs = symbol_tone_corrs_coherent(
                bb,
                s_base,
                blk_start + j,
                n_sym,
                f0_hz,
                drift_hz_per_sec,
                sym_fft,
                fft_buf,
            );
            let z_on = corrs[tone as usize];
            blk_vec += z_on;
            let p_on = z_on.norm_sqr();
            on_sum += p_on;
            for (m, c) in corrs.iter().enumerate() {
                if m != tone as usize {
                    off_pows[off_idx] = c.norm_sqr();
                    off_idx += 1;
                }
            }
        }
        coh_sum += blk_vec.norm_sqr() / 7.0;
    }
    let noise_mean = robust_noise_var_from_powers(&mut off_pows[..off_idx]);
    let nc = (on_sum / 28.0) / noise_mean - 1.0;
    let coh = (coh_sum / 4.0) / noise_mean - 1.0;
    (nc, coh)
}

/// Convert 144 per-symbol 8-tone log-likelihoods into de-interleaved, un-whitened bit LLRs.
fn tone_lls_to_codeword_llrs(
    tone_lls: &[[f64; 8]; OHFD_DATA_SYMBOLS],
    whiten: &[u8; OHFD_CODE_BITS],
) -> [f64; OHFD_CODE_BITS] {
    let mut inter_llr = [0.0f64; OHFD_CODE_BITS];
    for (k, tone_ll) in tone_lls.iter().enumerate() {
        for bit_pos in 0..3 {
            let shift = 2 - bit_pos;
            let mut v0 = [0.0f64; 4];
            let mut v1 = [0.0f64; 4];
            let mut i0 = 0usize;
            let mut i1 = 0usize;
            for (tone, &ll) in tone_ll.iter().enumerate() {
                let bits3 = GRAY8_DEC[tone];
                if ((bits3 >> shift) & 1) == 0 {
                    v0[i0] = ll;
                    i0 += 1;
                } else {
                    v1[i1] = ll;
                    i1 += 1;
                }
            }
            inter_llr[3 * k + bit_pos] = log_sum_exp4(v0) - log_sum_exp4(v1);
        }
    }
    let mut ch_llr = [0.0f64; OHFD_CODE_BITS];
    for i in 0..OHFD_CODE_BITS {
        let l = inter_llr[interleave_idx(i)];
        ch_llr[i] = if whiten[i] != 0 { -l } else { l };
    }
    ch_llr
}

/// Two-symbol coherent pair marginalization (`NS=2`, exact `ln I_0(2 A |z1 + z2| / sigma^2)`):
/// recovers ~1.0–1.5 dB over `NS=1` while remaining completely invariant to phase jumps between
/// pairs and resilient to slow skywave Doppler & Si5351 `0.01 Hz` quantization.
fn pair_coherent_llrs(
    data_corrs: &[[Complex64; 8]; OHFD_DATA_SYMBOLS],
    bessel_scale: f64,
    whiten: &[u8; OHFD_CODE_BITS],
) -> [f64; OHFD_CODE_BITS] {
    let mut inter_llr = [0.0f64; OHFD_CODE_BITS];
    let mut pair_ll = [0.0f64; 64];

    for p in 0..(OHFD_DATA_SYMBOLS / 2) {
        let z1 = &data_corrs[2 * p];
        let z2 = &data_corrs[2 * p + 1];
        for m1 in 0..8 {
            for m2 in 0..8 {
                let r = (z1[m1] + z2[m2]).norm();
                pair_ll[m1 * 8 + m2] = ln_i0(bessel_scale * r);
            }
        }
        // Marginalize all 6 bits of the pair (3 bits of symbol 2p, 3 bits of symbol 2p+1)
        for bit_in_pair in 0..6 {
            let is_second = bit_in_pair >= 3;
            let shift = 2 - (bit_in_pair % 3);
            let mut max0 = f64::NEG_INFINITY;
            let mut max1 = f64::NEG_INFINITY;
            for m1 in 0..8 {
                let b1 = GRAY8_DEC[m1];
                for m2 in 0..8 {
                    let v = pair_ll[m1 * 8 + m2];
                    let bit_val = if !is_second {
                        (b1 >> shift) & 1
                    } else {
                        (GRAY8_DEC[m2] >> shift) & 1
                    };
                    if bit_val == 0 {
                        if v > max0 {
                            max0 = v;
                        }
                    } else if v > max1 {
                        max1 = v;
                    }
                }
            }
            let mut s0 = 0.0f64;
            let mut s1 = 0.0f64;
            for m1 in 0..8 {
                let b1 = GRAY8_DEC[m1];
                for m2 in 0..8 {
                    let v = pair_ll[m1 * 8 + m2];
                    let bit_val = if !is_second {
                        (b1 >> shift) & 1
                    } else {
                        (GRAY8_DEC[m2] >> shift) & 1
                    };
                    if bit_val == 0 {
                        s0 += (v - max0).exp();
                    } else {
                        s1 += (v - max1).exp();
                    }
                }
            }
            inter_llr[6 * p + bit_in_pair] = (max0 + s0.ln()) - (max1 + s1.ln());
        }
    }

    let mut ch_llr = [0.0f64; OHFD_CODE_BITS];
    for i in 0..OHFD_CODE_BITS {
        let l = inter_llr[interleave_idx(i)];
        ch_llr[i] = if whiten[i] != 0 { -l } else { l };
    }
    ch_llr
}

/// Full 144-data-symbol post-decode matched-filter verification (`z_144` z-score strictly over
/// the 144 re-encoded data tones vs. 1,008 off-tone noise bins — deliberately excluding the 28
/// shared Costas sync symbols so a strong signal's Costas sidelobes can never validate a wrong
/// OSD codeword!). Stacked on top of CRC-24Q (`2^-24 ≈ 6e-8`), the Gaussian-tail approximation
/// at `z_144 >= 6.0` (BP, `Φ(-6.0) ≈ 1e-9`) through `>= 8.5` (OSD-2/3, `Φ(-8.5) ≈ 1e-17`)
/// rejects OSD noise ghosts while passing real signals down to `-31 dB`.
fn verify_data_symbols_zscore(
    frame: &OhfdFrame,
    tier: OhfdTier,
    all_corrs: &[[Complex64; 8]; OHFD_TOTAL_SYMBOLS],
    min_z144: f64,
) -> Option<(f64, f64)> {
    let syms = encode_ohfd_symbols(frame, tier).ok()?;
    let mut on_pows = [0.0f64; OHFD_DATA_SYMBOLS];
    let mut off_pows = [0.0f64; OHFD_DATA_SYMBOLS * 7];
    let mut on_i = 0usize;
    let mut off_i = 0usize;
    for &sync_pos in &OHFD_SYNC_POSITIONS[..3] {
        let blk_base = sync_pos + 7;
        for j in 0..48 {
            let k = blk_base + j;
            let tone = syms[k] as usize;
            for (m, c) in all_corrs[k].iter().enumerate() {
                let p = c.norm_sqr();
                if !p.is_finite() {
                    return None;
                }
                if m == tone {
                    on_pows[on_i] = p;
                    on_i += 1;
                } else {
                    off_pows[off_i] = p;
                    off_i += 1;
                }
            }
        }
    }
    // Symmetric Winsorized two-sample z-score between `on_pows` and `off_pows`:
    // Both groups are capped identically at `5.0 * noise_mean` (median / ln 2), so under ANY
    // arbitrary interference (unexcised CW, strong overlapping OHFD, impulses) a wrong codeword
    // has exact E[on_mean_c - off_mean_c] = 0 and Var(z144) = 1 (nominal Gaussian tail
    // `Φ(-8.5) ≈ 1e-17` on top of CRC-24Q), while genuine weak signals under partial interference
    // still clear `z144 >= 8.5` cleanly.
    let noise_mean = robust_noise_var_from_powers(&mut off_pows[..off_i]);
    let cap = 5.0 * noise_mean;
    let on_mean_c = on_pows.iter().map(|&p| p.min(cap)).sum::<f64>() / (OHFD_DATA_SYMBOLS as f64);
    let off_mean_c =
        off_pows[..off_i].iter().map(|&p| p.min(cap)).sum::<f64>() / (off_i as f64);
    let off_var_c = (off_pows[..off_i]
        .iter()
        .map(|&p| {
            let d = p.min(cap) - off_mean_c;
            d * d
        })
        .sum::<f64>()
        / (off_i as f64))
        .max(0.25 * noise_mean * noise_mean);
    let diff = on_mean_c - off_mean_c;
    let z144 = diff / (off_var_c * (8.0 / 7.0)).sqrt() * (OHFD_DATA_SYMBOLS as f64).sqrt();
    if z144.is_finite() && z144 >= min_z144 {
        let es_n0 = (diff / noise_mean).max(1e-4);
        Some((es_n0, z144))
    } else {
        None
    }
}

/// Estimate unbiased `SNR_2500` (dB in 2500 Hz noise bandwidth) for a verified decode by
/// measuring the noise floor `N0 * df` from quiet out-of-signal FFT bins inside the flat
/// `[-96, +96] Hz` passband of `OhfdStreamingDecimator`, excluding the decoded signal's
/// 8 tones plus a `±3 * df` GFSK sidelobe guard band.
///
/// Using out-of-signal passband bins avoids two failure modes of the in-band 7-off-tone
/// noise estimator (`verify_data_symbols_zscore`):
/// 1. At high SNR (`> 0 dB` in 2500 Hz), GFSK (`BT = 1.0`) inter-tone transition sidelobes
///    and residual fractional timing/frequency offsets leak ~0.2% of strong on-tone energy
///    into adjacent tone bins, artificially capping `OHFD30` reports near `+0.8..+1.5 dB`.
/// 2. A strong CW/narrowband interferer sitting on one of the 7 off-tone bins inflates
///    `off_pow` and drags the reported SNR down by 10–20 dB.
#[allow(clippy::too_many_arguments)]
fn estimate_snr_2500_db(
    bb: &[Complex64],
    start_sample: usize,
    f0_hz: f64,
    drift_hz_per_sec: f64,
    frame: &OhfdFrame,
    tier: OhfdTier,
    all_corrs: &[[Complex64; 8]; OHFD_TOTAL_SYMBOLS],
    es_n0_fallback: f64,
    sym_fft: &dyn rustfft::Fft<f64>,
    fft_buf: &mut [Complex64],
) -> f64 {
    let df = tier.tone_spacing_hz();
    let fallback_db =
        (10.0 * es_n0_fallback.max(1e-4).log10() + 10.0 * df.log10() - 10.0 * 2500.0f64.log10())
            .clamp(-35.0, 45.0);

    let Ok(syms) = encode_ohfd_symbols(frame, tier) else {
        return fallback_db;
    };
    let n_sym = tier.samples_per_symbol_800hz();
    if start_sample + OHFD_TOTAL_SYMBOLS * n_sym > bb.len() {
        return fallback_db;
    }

    // Identify quiet out-of-signal FFT bins strictly inside the flat [-96, +96] Hz passband
    // (OhfdStreamingDecimator is -0.1 dB at ±100 Hz) and outside the [-3, +10] tone guard band.
    let half_n = (n_sym / 2) as isize;
    let mut oob_bins: Vec<usize> = Vec::new();
    for m_signed in (-half_n + 1)..half_n {
        if (-3..=10).contains(&m_signed) {
            continue;
        }
        let f_abs = f0_hz + (m_signed as f64) * df;
        if f_abs.abs() <= 96.0 {
            let bin = if m_signed >= 0 {
                m_signed as usize
            } else {
                (n_sym as isize + m_signed) as usize
            };
            oob_bins.push(bin);
        }
    }
    if oob_bins.len() < 4 {
        return fallback_db;
    }

    let inv_fs = 1.0 / OHFD_BASEBAND_FS_HZ;
    let k_lin = -TAU * f0_hz * inv_fs;
    let k_quad = -0.5 * TAU * drift_hz_per_sec * inv_fs * inv_fs;

    // Hann window suppresses high-SNR rectangular-FFT sidelobes (>70 dB rejection beyond ±4 bins)
    // while `inv_win_norm = 1 / (N * sum(w^2))` preserves exact `N0 * df` noise scaling.
    let mut hann = Vec::with_capacity(n_sym);
    let mut win_pow_sum = 0.0f64;
    for u in 0..n_sym {
        let w = 0.5 - 0.5 * (TAU * (u as f64) / (n_sym as f64)).cos();
        win_pow_sum += w * w;
        hann.push(w);
    }
    let inv_win_norm = 1.0 / ((n_sym as f64) * win_pow_sum);

    let mut on_pow = 0.0f64;
    let mut bin_acc = vec![0.0f64; oob_bins.len()];

    for &sync_pos in &OHFD_SYNC_POSITIONS[..3] {
        let blk_base = sync_pos + 7;
        for j in 0..48 {
            let k = blk_base + j;
            let tone = syms[k] as usize;
            on_pow += all_corrs[k][tone].norm_sqr();

            let rel0 = k * n_sym;
            let s0 = start_sample + rel0;
            let i0 = rel0 as f64;
            let ph0 = k_lin * i0 + k_quad * i0 * (i0 - 1.0);
            let dph0 = k_lin + 2.0 * k_quad * i0;
            let ddph = 2.0 * k_quad;
            let mut osc = Complex64::new(ph0.cos(), ph0.sin());
            let mut step = Complex64::new(dph0.cos(), dph0.sin());
            let dstep = Complex64::new(ddph.cos(), ddph.sin());
            for (u, &x) in bb[s0..s0 + n_sym].iter().enumerate() {
                fft_buf[u] = x * osc * hann[u];
                osc *= step;
                step *= dstep;
            }
            sym_fft.process(&mut fft_buf[..n_sym]);
            for (bi, &bin) in oob_bins.iter().enumerate() {
                bin_acc[bi] += fft_buf[bin].norm_sqr() * inv_win_norm;
            }
        }
    }

    let inv_syms = 1.0 / (OHFD_DATA_SYMBOLS as f64);
    for v in &mut bin_acc {
        *v *= inv_syms;
    }
    let mid = bin_acc.len() / 2;
    let (_, med, _) = bin_acc.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
    let n0_bin = *med;
    if !n0_bin.is_finite() || n0_bin <= 1e-18 {
        return 45.0;
    }
    let on_mean = on_pow * inv_syms;
    let es_n0 = ((on_mean - n0_bin) / n0_bin).max(1e-4);
    (10.0 * es_n0.log10() + 10.0 * df.log10() - 10.0 * 2500.0f64.log10()).clamp(-35.0, 45.0)
}

/// Helper: run BP-assisted OSD-3 using an already-computed BP posterior (avoids re-running BP).
fn try_osd_only(
    ch_llr: &[f64; OHFD_CODE_BITS],
    post_llr: &[f64; OHFD_CODE_BITS],
    tier: OhfdTier,
    all_corrs: &[[Complex64; 8]; OHFD_TOTAL_SYMBOLS],
    cfg: &OhfdRxConfig,
) -> Option<(OhfdFrame, OhfdDecoderStage, f64)> {
    let mut blended = [0.0f64; OHFD_CODE_BITS];
    for i in 0..OHFD_CODE_BITS {
        blended[i] = 0.5 * ch_llr[i] + 0.5 * post_llr[i].clamp(-20.0, 20.0);
    }
    if let Some((frame, ord, _)) =
        decode_osd(ch_llr, &blended, cfg.osd_order, cfg.osd_max_norm_discrepancy)
    {
        let min_z = if ord >= 2 { 8.5 } else { 6.5 };
        if let Some((es_n0, _)) = verify_data_symbols_zscore(&frame, tier, all_corrs, min_z) {
            return Some((frame, OhfdDecoderStage::Osd(ord), es_n0));
        }
    }
    if let Some((frame, ord, _)) =
        decode_osd(ch_llr, ch_llr, cfg.osd_order, cfg.osd_max_norm_discrepancy)
    {
        let min_z = if ord >= 2 { 8.5 } else { 6.5 };
        if let Some((es_n0, _)) = verify_data_symbols_zscore(&frame, tier, all_corrs, min_z) {
            return Some((frame, OhfdDecoderStage::Osd(ord), es_n0));
        }
    }
    None
}

/// Helper: attempt BP (60 iter) + optional BP-assisted OSD-3 and verify via 144-data-symbol z-score.
/// Returns `(decoded, bp_post_llr)` so callers can reuse `bp_post_llr` without re-running BP.
fn try_decode_llrs(
    ch_llr: &[f64; OHFD_CODE_BITS],
    tier: OhfdTier,
    all_corrs: &[[Complex64; 8]; OHFD_TOTAL_SYMBOLS],
    run_osd: bool,
    cfg: &OhfdRxConfig,
) -> (Option<(OhfdFrame, OhfdDecoderStage, f64)>, [f64; OHFD_CODE_BITS]) {
    let (bp_frame, post_llr) = decode_bp_sum_product(ch_llr, 60);
    if let Some(frame) = bp_frame {
        if let Some((es_n0, _)) = verify_data_symbols_zscore(&frame, tier, all_corrs, 6.0) {
            return (Some((frame, OhfdDecoderStage::Bp, es_n0)), post_llr);
        }
    }
    if !run_osd {
        return (None, post_llr);
    }
    (try_osd_only(ch_llr, &post_llr, tier, all_corrs, cfg), post_llr)
}

/// True when two decode results represent the same transmitted burst — either near the same
/// frequency (`< 2 * df`) or starting simultaneously (`< 2.0 s`, catching `±60/120 Hz` mains-hum
/// modulation sidebands or receiver images that carry identical 15-byte payloads).
fn is_duplicate_burst(a: &OhfdDecodeResult, frame: &OhfdFrame, f0: f64, start_sec: f64, df: f64) -> bool {
    a.frame == *frame
        && ((a.carrier_offset_hz - f0).abs() < 2.0 * df || (a.start_sec - start_sec).abs() < 2.0)
}

/// Insert `cand` into `list`, replacing a matching duplicate only if `cand` has higher SNR.
fn upsert_ohfd_result(list: &mut Vec<OhfdDecodeResult>, cand: OhfdDecodeResult) {
    let df = cand.tier.tone_spacing_hz();
    if let Some(pos) = list
        .iter()
        .position(|r| is_duplicate_burst(r, &cand.frame, cand.carrier_offset_hz, cand.start_sec, df))
    {
        if cand.snr_2500_db > list[pos].snr_2500_db {
            list[pos] = cand;
        }
    } else {
        list.push(cand);
    }
}

/// Detect whether a failed candidate's 144 data-symbol correlation vectors contain genuine
/// multi-symbol collision energy (`>= 8` collided symbols) or a severe interference spike
/// (`>= 1` symbol) that warrants Pass 5's interference-robust soft-erasure decode.
///
/// Under pure complex Gaussian noise, `raw_off_mean > 2.2 * noise_var`, `second_p > 6.0 * noise_var`,
/// and `max_p > 7.0 * exp_sym_pow` each occur on `< 0.2%` of symbols (`< 0.3` symbols expected
/// across 144), so ordinary noise candidates skip Pass 5 cleanly while real overlapping bursts
/// and impulsive interference still trigger it.
fn pass5_collision_detected(
    data_corrs: &[[Complex64; 8]; OHFD_DATA_SYMBOLS],
    sig_pow: f64,
    llr_noise_var: f64,
) -> bool {
    if !sig_pow.is_finite() || !llr_noise_var.is_finite() || llr_noise_var <= 0.0 {
        return false;
    }
    let exp_sym_pow = sig_pow + llr_noise_var;
    let mut collided_syms = 0usize;
    let mut severe_collided_syms = 0usize;
    for corrs in data_corrs {
        let mut max_p = 0.0f64;
        let mut second_p = 0.0f64;
        let mut sum_p = 0.0f64;
        for c in corrs {
            let p = c.norm_sqr();
            if p.is_finite() {
                sum_p += p;
                if p > max_p {
                    second_p = max_p;
                    max_p = p;
                } else if p > second_p {
                    second_p = p;
                }
            }
        }
        let raw_off_mean = (sum_p - max_p) / 7.0;
        if raw_off_mean > 2.2 * llr_noise_var
            || second_p > 6.0 * llr_noise_var
            || max_p > 7.0 * exp_sym_pow
        {
            collided_syms += 1;
        }
        if raw_off_mean > 5.0 * llr_noise_var || max_p > 14.0 * exp_sym_pow {
            severe_collided_syms += 1;
        }
    }
    collided_syms >= 8 || severe_collided_syms >= 1
}

/// Stage-1 coarse spectrogram search + Stage-2 fine alignment + BP/OSD decode for one SIC pass.
fn decode_tier_pass(
    bb: &[Complex64],
    tier: OhfdTier,
    cfg: &OhfdRxConfig,
    planner: &mut FftPlanner<f64>,
    prev_results: &[OhfdDecodeResult],
) -> Vec<OhfdDecodeResult> {
    let n_sym = tier.samples_per_symbol_800hz();
    let frame_len = tier.frame_samples_800hz();
    if bb.len() < frame_len {
        return Vec::new();
    }

    // 4x time oversampling, 2x frequency oversampling (half-bin spacing df/2)
    let hop = n_sym / 4;
    let n_fft = n_sym * 2; // 256 / 512 / 1024 exact power of 2
    let df = tier.tone_spacing_hz();
    let half_bin_hz = df * 0.5;
    let fft = planner.plan_fft_forward(n_fft);

    let n_steps = (bb.len() - n_sym) / hop + 1;
    let frame_steps = (OHFD_TOTAL_SYMBOLS - 1) * 4;
    if n_steps <= frame_steps {
        return Vec::new();
    }

    let drift_max_hz = (cfg.max_drift_hz_per_min / 60.0) * tier.frame_duration_sec();
    let max_drift_hb = (drift_max_hz / half_bin_hz).ceil() as isize;
    let max_drift_hb = max_drift_hb.clamp(0, 10);

    // Frequency bin range for tone 0 (`[-search_bw/2, +search_bw/2 - 7*df]`), reserving room
    // for all 8 tones (+14 half-bins) plus max drift on both sides so indexing never panics.
    let f_min_hz = -0.5 * cfg.search_bw_hz;
    let f_max_hz = 0.5 * cfg.search_bw_hz;
    let bin_min = (f_min_hz / half_bin_hz).floor() as isize;
    let bin_max = ((f_max_hz - 7.0 * df) / half_bin_hz).ceil() as isize;
    let max_valid_bin = (n_fft as isize / 2) - 1 - 14 - max_drift_hb;
    let min_valid_bin = -(n_fft as isize / 2) + 1 + max_drift_hb;
    let bin_min = bin_min.max(min_valid_bin);
    let bin_max = bin_max.min(max_valid_bin);
    if bin_min > bin_max {
        return Vec::new();
    }

    let store_lo = (bin_min - max_drift_hb).max(-(n_fft as isize / 2) + 1);
    let store_hi = (bin_max + 14 + max_drift_hb).min((n_fft as isize / 2) - 1);
    let n_store_bins = (store_hi - store_lo + 1) as usize;

    let mut spec = vec![0.0f32; n_steps * n_store_bins];
    let mut fft_buf = vec![Complex64::new(0.0, 0.0); n_fft];

    for step in 0..n_steps {
        let s0 = step * hop;
        fft_buf[..n_sym].copy_from_slice(&bb[s0..s0 + n_sym]);
        for c in &mut fft_buf[n_sym..] {
            *c = Complex64::new(0.0, 0.0);
        }
        fft.process(&mut fft_buf);
        let row = &mut spec[step * n_store_bins..(step + 1) * n_store_bins];
        for (idx, b_signed) in (store_lo..=store_hi).enumerate() {
            let bin = if b_signed >= 0 {
                b_signed as usize
            } else {
                (n_fft as isize + b_signed) as usize
            };
            row[idx] = fft_buf[bin].norm_sqr() as f32;
        }
    }

    // Per-frequency-bin robust noise floor normalization (median power across time)
    let mut scratch_col = Vec::with_capacity(n_steps);
    for idx in 0..n_store_bins {
        scratch_col.clear();
        for step in 0..n_steps {
            scratch_col.push(spec[step * n_store_bins + idx]);
        }
        let mid = scratch_col.len() / 2;
        let (_, med, _) = scratch_col.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
        let floor = (*med).max(1e-18);
        let inv = 1.0 / floor;
        for step in 0..n_steps {
            // Soft log/sqrt compression prevents impulsive QRN spikes from dominating sync
            let r = spec[step * n_store_bins + idx] * inv;
            spec[step * n_store_bins + idx] = (1.0 + r).ln();
        }
    }

    // Determine start-time step bounds
    let max_t0_step = n_steps - 1 - frame_steps;
    let (t_lo, t_hi) = match cfg.time_window_sec {
        None => (0usize, max_t0_step),
        Some((t_min_s, t_max_s)) => {
            let step_sec = (hop as f64) / OHFD_BASEBAND_FS_HZ;
            let lo = (t_min_s / step_sec).floor().max(0.0) as usize;
            let hi = (t_max_s / step_sec).ceil().max(0.0) as usize;
            (lo.min(max_t0_step), hi.min(max_t0_step))
        }
    };
    if t_lo > t_hi {
        return Vec::new();
    }

    // Precompute the 28 Costas (step_offset, tone_offset_in_half_bins, frac_time) tuples
    let costas = tier.costas();
    let mut sync_taps = [(0usize, 0isize, 0.0f64); 28];
    let mut ti = 0usize;
    for &blk_start in &OHFD_SYNC_POSITIONS {
        for (j, &tone) in costas.iter().enumerate() {
            let sym_idx = blk_start + j;
            sync_taps[ti] = (
                sym_idx * 4,
                (tone as isize) * 2,
                (sym_idx as f64) / ((OHFD_TOTAL_SYMBOLS - 1) as f64),
            );
            ti += 1;
        }
    }

    // Coarse 3D search: `(t0, f_bin, drift_half_bins)`
    let mut raw_cands: Vec<SyncCandidate> = Vec::with_capacity(256);
    // Keep top candidates in a bounded list to avoid allocating huge vectors
    let keep_raw = (cfg.max_candidates_per_tier * 8).max(128);
    let mut min_kept = f64::NEG_INFINITY;

    for drift_hb in -max_drift_hb..=max_drift_hb {
        let mut drift_offs = [0isize; 28];
        for i in 0..28 {
            drift_offs[i] = ((drift_hb as f64) * sync_taps[i].2).round() as isize;
        }
        for t0 in t_lo..=t_hi {
            for f_bin in bin_min..=bin_max {
                let mut score = 0.0f32;
                let base_idx = f_bin - store_lo;
                for i in 0..28 {
                    let row_off = (t0 + sync_taps[i].0) * n_store_bins;
                    let b0 = (base_idx + drift_offs[i]) as usize;
                    let on_bin = (base_idx + sync_taps[i].1 + drift_offs[i]) as usize;
                    let on_val = spec[row_off + on_bin];
                    // Local mean of the 8 tone bins at this symbol
                    let mean8 = (spec[row_off + b0]
                        + spec[row_off + b0 + 2]
                        + spec[row_off + b0 + 4]
                        + spec[row_off + b0 + 6]
                        + spec[row_off + b0 + 8]
                        + spec[row_off + b0 + 10]
                        + spec[row_off + b0 + 12]
                        + spec[row_off + b0 + 14])
                        * 0.125;
                    score += on_val - mean8;
                }
                let sc = score as f64;
                if raw_cands.len() < keep_raw || sc > min_kept {
                    raw_cands.push(SyncCandidate {
                        t_step: t0,
                        f_bin_signed: f_bin,
                        drift_half_bins: drift_hb,
                        score: sc,
                    });
                    if raw_cands.len() > keep_raw * 2 {
                        raw_cands.sort_by(|a, b| b.score.total_cmp(&a.score));
                        raw_cands.truncate(keep_raw);
                        min_kept = raw_cands.last().map(|c| c.score).unwrap_or(f64::NEG_INFINITY);
                    }
                }
            }
        }
    }

    raw_cands.sort_by(|a, b| b.score.total_cmp(&a.score));

    // Non-maximum suppression in (t0, f_bin) so distinct signals/hypotheses get tried
    let mut cands: Vec<SyncCandidate> = Vec::with_capacity(cfg.max_candidates_per_tier);
    for c in raw_cands {
        let dup = cands.iter().any(|prev| {
            prev.t_step.abs_diff(c.t_step) <= 3 && (prev.f_bin_signed - c.f_bin_signed).abs() <= 2
        });
        if !dup {
            cands.push(c);
            if cands.len() >= cfg.max_candidates_per_tier {
                break;
            }
        }
    }

    let whiten = ohfd_whitening_bits();
    let sym_fft = planner.plan_fft_forward(n_sym);
    let mut sym_buf = vec![Complex64::new(0.0, 0.0); n_sym];
    let mut results: Vec<OhfdDecodeResult> = Vec::new();

    for cand in cands {
        let mut best_s0 = (cand.t_step * hop) as f64;
        let mut best_f0 = (cand.f_bin_signed as f64) * half_bin_hz;
        let mut best_drift =
            (cand.drift_half_bins as f64) * half_bin_hz / tier.frame_duration_sec();
        let (mut best_nc, mut best_coh) = eval_sync_fine(
            bb,
            best_s0,
            best_f0,
            best_drift,
            tier,
            sym_fft.as_ref(),
            &mut sym_buf,
        );

        // Two-stage fine grid refinement on `(start_sample, f0_hz, drift_hz_per_sec)`
        // Blending non-coherent + coherent Costas energy locks f0 to <0.02 bin on AWGN/Quiet
        // while still converging cleanly under severe HF Doppler!
        let mut best_obj = best_nc + 0.35 * best_coh;
        for &(dt_frac, df_frac, dd_bins) in &[(0.125, 0.20, 0.25), (0.05, 0.05, 0.06)] {
            let dt = dt_frac * (n_sym as f64);
            let df_step = df_frac * df;
            let dd_step = dd_bins * df / tier.frame_duration_sec();
            let base_s0 = best_s0;
            let base_f0 = best_f0;
            let base_dr = best_drift;
            for it in -2..=2 {
                let s0 = base_s0 + (it as f64) * dt;
                for ifreq in -2..=2 {
                    let f0 = base_f0 + (ifreq as f64) * df_step;
                    let (nc, coh) = eval_sync_fine(
                        bb,
                        s0,
                        f0,
                        base_dr,
                        tier,
                        sym_fft.as_ref(),
                        &mut sym_buf,
                    );
                    let obj = nc + 0.35 * coh;
                    if obj > best_obj {
                        best_obj = obj;
                        best_nc = nc;
                        best_coh = coh;
                        best_s0 = s0;
                        best_f0 = f0;
                    }
                }
            }
            let cur_s0 = best_s0;
            let cur_f0 = best_f0;
            for idr in -2..=2 {
                let dr = base_dr + (idr as f64) * dd_step;
                let (nc, coh) = eval_sync_fine(
                    bb,
                    cur_s0,
                    cur_f0,
                    dr,
                    tier,
                    sym_fft.as_ref(),
                    &mut sym_buf,
                );
                let obj = nc + 0.35 * coh;
                if obj > best_obj {
                    best_obj = obj;
                    best_nc = nc;
                    best_coh = coh;
                    best_drift = dr;
                }
            }
        }

        // Fast pure-noise rejection after 61-point fine sync refinement:
        // On pure noise, the top 32 peaks out of ~250k triples sit around nc ~ 0.4..1.7,
        // coh ~ 0.8..6.3 (median 1.0 / 3.1). Real weak signals down to -28 dB (even on
        // fading channels) clear nc >= 1.50 or coh >= 7.0 with wide margin. Skipping
        // expensive BP + OSD-3 on obvious noise cuts CPU ~4x on modest PCs.
        if best_nc < 1.50 && best_coh < 7.0 {
            continue;
        }
        if !best_s0.is_finite() || best_s0 < 0.0 {
            continue;
        }
        let s_base = best_s0.round() as usize;
        if s_base + frame_len > bb.len() {
            continue;
        }

        // Extract ALL 172 phase-continuous 8-tone matched-filter vectors in one fast FFT pass
        let mut all_corrs = [[Complex64::new(0.0, 0.0); 8]; OHFD_TOTAL_SYMBOLS];
        for (sym_idx, slot) in all_corrs.iter_mut().enumerate() {
            *slot = symbol_tone_corrs_coherent(
                bb,
                s_base,
                sym_idx,
                n_sym,
                best_f0,
                best_drift,
                sym_fft.as_ref(),
                &mut sym_buf,
            );
        }

        // Measure unbiased signal amplitude, robust median noise variance, and per-Costas-block
        // complex phasors
        let mut on_pow = 0.0f64;
        let mut off_pows = [0.0f64; 28 * 7];
        let mut off_idx = 0usize;
        let mut block_phasors = [Complex64::new(0.0, 0.0); 4];
        for (b_idx, &blk_start) in OHFD_SYNC_POSITIONS.iter().enumerate() {
            let mut ph_acc = Complex64::new(0.0, 0.0);
            for (j, &tone) in costas.iter().enumerate() {
                let corrs = &all_corrs[blk_start + j];
                let z_on = corrs[tone as usize];
                ph_acc += z_on;
                let p_on = z_on.norm_sqr();
                on_pow += p_on;
                for (m, c) in corrs.iter().enumerate() {
                    if m != tone as usize {
                        off_pows[off_idx] = c.norm_sqr();
                        off_idx += 1;
                    }
                }
            }
            block_phasors[b_idx] = ph_acc / 7.0;
        }
        let noise_var = robust_noise_var_from_powers(&mut off_pows[..off_idx]);
        let sig_pow = ((on_pow / 28.0) - noise_var).max(0.05 * noise_var);
        let amp_est = sig_pow.sqrt();
        // Cap effective per-symbol Es/N0 used for LLR scaling at 12 (~+10.8 dB).
        // Below that (all weak-signal AWGN/Quiet/Moderate/Near-Far regimes), `llr_noise_var`
        // equals `noise_var` identically. At high SNR under severe Doppler spread (NVIS/Auroral,
        // where f_d ≈ df), the median off-tone bin misses adjacent-tone ICI, causing unclamped
        // `2*A/noise_var` to produce ±200..±1000 hard-saturated LLRs that prevent BP/OSD from
        // correcting Doppler-smeared symbols.
        let llr_noise_var = noise_var.max(sig_pow / 12.0);
        let bessel_scale = (2.0 * amp_est) / llr_noise_var;

        // Collect the 144 data-symbol correlation vectors
        let mut data_corrs = [[Complex64::new(0.0, 0.0); 8]; OHFD_DATA_SYMBOLS];
        let mut d_idx = 0usize;
        for &sync_pos in &OHFD_SYNC_POSITIONS[..3] {
            let blk_base = sync_pos + 7;
            for j in 0..48 {
                data_corrs[d_idx] = all_corrs[blk_base + j];
                d_idx += 1;
            }
        }

        // Pass 1 (fastest, high-Doppler safe): NS=1 non-coherent ln(I_0) + BP only
        let mut nc_tone_lls = [[0.0f64; 8]; OHFD_DATA_SYMBOLS];
        for (k, corrs) in data_corrs.iter().enumerate() {
            for m in 0..8 {
                nc_tone_lls[k][m] = ln_i0(bessel_scale * corrs[m].norm());
            }
        }
        let nc_llr = tone_lls_to_codeword_llrs(&nc_tone_lls, &whiten);
        let (mut decoded, nc_post_llr) = try_decode_llrs(&nc_llr, tier, &all_corrs, false, cfg);

        // Pass 2 (coherent 2-symbol pair marginalization, NS=2): +1.0..1.5 dB on AWGN/Quiet/Moderate
        if decoded.is_none() {
            let pair_llr = pair_coherent_llrs(&data_corrs, bessel_scale, &whiten);
            decoded = try_decode_llrs(&pair_llr, tier, &all_corrs, true, cfg).0;
        }

        // Pass 3 (Costas-interpolated coherent phase-tracked demodulation): up to +2.0 dB on AWGN/Quiet!
        // Require genuinely strong coherent Costas SNR (> 7.5) so noise peaks (coh ~ 3, nc ~ 1) don't trigger it.
        if decoded.is_none() && best_coh > 7.5 && best_coh > best_nc * 1.5 {
            let mut coh_tone_lls = [[0.0f64; 8]; OHFD_DATA_SYMBOLS];
            for block in 0..3 {
                let h0 = block_phasors[block];
                let h1 = block_phasors[block + 1];
                let n0 = h0.norm().max(1e-12);
                let n1 = h1.norm().max(1e-12);
                let u0 = h0 / n0;
                let u1 = h1 / n1;
                // Shortest-arc phase angle between adjacent Costas blocks
                let dtheta = (u1 * u0.conj()).arg();
                for j in 0..48 {
                    let frac = (j as f64 + 4.0) / 55.0;
                    let ph = dtheta * frac;
                    let u_k = u0 * Complex64::new(ph.cos(), ph.sin());
                    let k = block * 48 + j;
                    for m in 0..8 {
                        coh_tone_lls[k][m] = bessel_scale * (data_corrs[k][m] * u_k.conj()).re;
                    }
                }
            }
            let coh_llr = tone_lls_to_codeword_llrs(&coh_tone_lls, &whiten);
            decoded = try_decode_llrs(&coh_llr, tier, &all_corrs, true, cfg).0;
        }

        // Pass 4 (high-Doppler Disturbed/NVIS fallback): reuse Pass 1's BP posterior for OSD-3.
        if decoded.is_none() {
            decoded = try_osd_only(&nc_llr, &nc_post_llr, tier, &all_corrs, cfg);
        }

        // Pass 5 (Crowded-band collision soft-erasure fallback):
        // When an overlapping equal-power or stronger peer collides with symbols, standard
        // uniform-variance LLRs assign huge wrong confidence to collided symbols, poisoning BP
        // and tricking OSD into putting collided bits into the MRIP set.
        // Gate strictly on genuine multi-symbol collision energy or a severe spike so ordinary
        // pure-noise candidates skip Pass 5 cleanly.
        if decoded.is_none() && pass5_collision_detected(&data_corrs, sig_pow, llr_noise_var) {
            let mut rob_tone_lls = [[0.0f64; 8]; OHFD_DATA_SYMBOLS];
            let exp_sym_pow = sig_pow + llr_noise_var;
            let amp_cap = (exp_sym_pow.sqrt() * 1.45).max(amp_est * 1.45);
            for (k, corrs) in data_corrs.iter().enumerate() {
                let mut max_p = 0.0f64;
                let mut sum_p = 0.0f64;
                for c in corrs {
                    let p = c.norm_sqr();
                    if p.is_finite() {
                        sum_p += p;
                        if p > max_p {
                            max_p = p;
                        }
                    }
                }
                let raw_off_mean = (sum_p - max_p) / 7.0;
                let off_mean_k = raw_off_mean.max(llr_noise_var);
                let excess_var = if max_p > 3.0 * exp_sym_pow {
                    max_p * 0.5
                } else {
                    0.0
                };
                let eff_var_k = off_mean_k.max(excess_var);
                let scale_k = (2.0 * amp_est) / eff_var_k;
                for m in 0..8 {
                    let raw_r = corrs[m].norm();
                    let r = if raw_r.is_finite() { raw_r.min(amp_cap) } else { 0.0 };
                    rob_tone_lls[k][m] = ln_i0(scale_k * r);
                }
            }
            let rob_llr = tone_lls_to_codeword_llrs(&rob_tone_lls, &whiten);
            decoded = try_decode_llrs(&rob_llr, tier, &all_corrs, true, cfg).0;
        }

        if let Some((frame, stage, es_n0_172)) = decoded {
            let snr_2500_db = estimate_snr_2500_db(
                bb,
                best_s0.round().max(0.0) as usize,
                best_f0,
                best_drift,
                &frame,
                tier,
                &all_corrs,
                es_n0_172,
                sym_fft.as_ref(),
                &mut sym_buf,
            );
            let start_sec = best_s0 / OHFD_BASEBAND_FS_HZ;

            let superseded_by_prev = prev_results.iter().any(|r| {
                is_duplicate_burst(r, &frame, best_f0, start_sec, df)
                    && r.snr_2500_db >= snr_2500_db
            });
            if !superseded_by_prev {
                upsert_ohfd_result(
                    &mut results,
                    OhfdDecodeResult {
                        frame,
                        tier,
                        carrier_offset_hz: best_f0,
                        drift_hz_per_min: best_drift * 60.0,
                        start_sec,
                        snr_2500_db,
                        sync_score: cand.score,
                        decoder_stage: stage,
                    },
                );
            }
        }
    }

    results
}

/// Decode all configured `OHFD` tiers simultaneously from an `800 Hz` complex baseband buffer.
///
/// When enabled in `cfg`, applies persistent/drifting-CW excision + kurtosis-gated QRN
/// zero-blanking once up front, then runs up to 8 **cross-tier** Successive Interference
/// Cancellation (SIC) passes on a shared buffer — subtracting strongest hits first so decoding
/// loud signals immediately uncovers weaker stations underneath (stopping early when no pass
/// finds new hits).
pub fn decode_ohfd_baseband(
    bb_800hz: &[Complex64],
    cfg: &OhfdRxConfig,
) -> Vec<OhfdDecodeResult> {
    let mut planner = FftPlanner::<f64>::new();
    let mut work_bb = if cfg.enable_qrm_mitigation {
        preprocess_ohfd_baseband(bb_800hz, &mut planner)
    } else {
        bb_800hz.to_vec()
    };

    let max_passes = if cfg.enable_sic { 8usize } else { 1usize };
    let mut out: Vec<OhfdDecodeResult> = Vec::new();
    for pass in 0..max_passes {
        let mut found_any = false;
        for &tier in &cfg.tiers {
            let df = tier.tone_spacing_hz();
            let mut hits = decode_tier_pass(&work_bb, tier, cfg, &mut planner, &out);
            if !hits.is_empty() {
                // Only genuinely new bursts (not SNR-jitter duplicates of previously decoded
                // frames) justify subtracting again or triggering another SIC pass.
                let mut fresh_hits: Vec<OhfdDecodeResult> = Vec::new();
                let mut dup_hits: Vec<OhfdDecodeResult> = Vec::new();
                for r in hits.drain(..) {
                    let already_seen = out.iter().any(|prev| {
                        is_duplicate_burst(prev, &r.frame, r.carrier_offset_hz, r.start_sec, df)
                    });
                    if already_seen {
                        dup_hits.push(r);
                    } else {
                        fresh_hits.push(r);
                    }
                }
                for r in dup_hits {
                    upsert_ohfd_result(&mut out, r);
                }
                if !fresh_hits.is_empty() {
                    found_any = true;
                    if cfg.enable_sic && pass + 1 < max_passes {
                        // Subtract strongest fresh hits first so weaker overlapping bursts decoded
                        // in the same pass have their complex envelopes estimated on a cleaner residual.
                        fresh_hits.sort_by(|a, b| b.snr_2500_db.total_cmp(&a.snr_2500_db));
                        for r in &fresh_hits {
                            subtract_decoded_signal(
                                &mut work_bb,
                                &r.frame,
                                tier,
                                r.start_sec * OHFD_BASEBAND_FS_HZ,
                                r.carrier_offset_hz,
                                r.drift_hz_per_min / 60.0,
                                r.snr_2500_db,
                            );
                        }
                    }
                    for r in fresh_hits {
                        upsert_ohfd_result(&mut out, r);
                    }
                }
            }
        }
        if !found_any {
            break;
        }
    }
    out
}

/// Convenience end-to-end 48 kHz real audio decoder around `center_hz` (default `2600 Hz`).
pub fn decode_ohfd_audio(
    audio_48k: &[f64],
    center_hz: f64,
    cfg: &OhfdRxConfig,
) -> Vec<OhfdDecodeResult> {
    let bb = decimate_audio_to_ohfd_baseband(audio_48k, center_hz);
    decode_ohfd_baseband(&bb, cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qc_ldpc_generator_satisfies_all_288_parity_checks() {
        for seed in 0u8..16 {
            let mut msg = [0u8; OHFD_MSG_BYTES];
            for (i, b) in msg.iter_mut().enumerate() {
                *b = seed.wrapping_mul(37).wrapping_add((i as u8).wrapping_mul(13));
            }
            let cw = encode_ohfd_ldpc(&msg);
            let mut bits = [0u8; OHFD_CODE_BITS];
            for i in 0..OHFD_CODE_BITS {
                bits[i] = (cw[i / 8] >> (7 - (i % 8))) & 1;
            }
            assert!(
                check_syndrome(&bits),
                "syndrome failed for seed {seed}"
            );
        }
    }

    #[test]
    fn all_eight_payload_schemas_and_callsign_edge_cases_roundtrip() {
        let frames = vec![
            OhfdFrame {
                callsign: "NT7S".to_owned(),
                ssid: 0,
                grid: Some("CN85kc".to_owned()),
                power_dbm: Some(10),
                seq: 3,
                payload: OhfdPayload::Beacon {
                    caps: 0x2B,
                    tag: "POTA!".to_owned(),
                },
            },
            OhfdFrame {
                callsign: "VK2FABC".to_owned(),
                ssid: 11,
                grid: Some("QF56od".to_owned()),
                power_dbm: Some(-10),
                seq: 7,
                payload: OhfdPayload::Balloon {
                    gps_time: OhfdBalloonGpsTime::LiveEvenSec(46),
                    grid8_suffix: Some(47),
                    altitude_m: Some(12_360),
                    temp_c: Some(-52),
                    voltage_mv: Some(3_420),
                    speed_kt: Some(84),
                },
            },
            OhfdFrame {
                callsign: "4U1UN".to_owned(),
                ssid: 13,
                grid: None, // NO_FIX pre-sunrise sentinel!
                power_dbm: None,
                seq: 0,
                payload: OhfdPayload::Weather {
                    voltage_dv: Some(128),
                    temp_tenths_c: Some(-125), // -12.5 C
                    pressure_hpa: Some(1052),  // high-pressure Arctic ridge (>1046!)
                    humidity_pct: Some(68),
                    wind_kt: Some(14),
                    alarm_flags: 0x05,
                },
            },
            OhfdFrame {
                callsign: "W0/AA0NT".to_owned(),
                ssid: 7,
                grid: Some("DM79lv".to_owned()),
                power_dbm: Some(-30),
                seq: 2,
                payload: OhfdPayload::AprsTelemetry {
                    ch: [12, 128, 255, 0],
                    digital_bits: 0x2A,
                },
            },
            OhfdFrame {
                callsign: "DL0NGCAT".to_owned(),
                ssid: 15,
                grid: Some("JO62qm".to_owned()),
                power_dbm: Some(60),
                seq: 5,
                payload: OhfdPayload::ShortText {
                    category: 1,
                    text: "US3186".to_owned(),
                },
            },
            OhfdFrame {
                callsign: "NT7S/P".to_owned(),
                ssid: 0,
                grid: Some("CN85kc".to_owned()),
                power_dbm: Some(37),
                seq: 1,
                payload: OhfdPayload::SelfSpot {
                    freq_idx: ohfd_freq_hz_to_idx(14_062_300),
                    mode: OhfdSpotMode::Cw,
                    activity: OhfdActivityRef::PotaUs(3186),
                },
            },
            OhfdFrame {
                callsign: "GB100BBC".to_owned(),
                ssid: 9,
                grid: Some("IO91wm".to_owned()),
                power_dbm: Some(23),
                seq: 4,
                payload: OhfdPayload::PrecisionPos {
                    lat_sub7: 77,
                    lon_sub7: 31,
                    course_deg: Some(264),
                    speed_kt: Some(18),
                    voltage_dv: Some(125),
                    temp_c: Some(12),
                    check_in_status: 2, // CAMPED
                },
            },
            OhfdFrame {
                callsign: "K7ACK".to_owned(),
                ssid: 0,
                grid: Some("CN85kb".to_owned()),
                power_dbm: Some(37),
                seq: 1,
                payload: OhfdPayload::Control(OhfdControlPayload::PageAck {
                    target_call: "NT7S".to_owned(),
                    reason: 4, // SPOT_OK
                }),
            },
            OhfdFrame {
                callsign: "W7EM".to_owned(),
                ssid: 1,
                grid: Some("CN85kc".to_owned()),
                power_dbm: Some(30),
                seq: 2,
                payload: OhfdPayload::Control(OhfdControlPayload::EmcommSitrep {
                    severity: 2,
                    needs_mask: 0x05,
                    headcount_bucket: 4,
                    battery_dv: Some(120),
                    net_freq_idx: ohfd_freq_hz_to_idx(146_520_000),
                    net_mode: 0, // FM
                }),
            },
            OhfdFrame {
                callsign: "VP2E/W1A".to_owned(),
                ssid: 15,
                grid: Some("FK88lf".to_owned()),
                power_dbm: Some(37),
                seq: 1,
                payload: OhfdPayload::Control(OhfdControlPayload::ExtendedCall {
                    call_suffix: "B/P".to_owned(),
                    caps: 0x41,
                    aux11: 0x523,
                }),
            },
            OhfdFrame {
                callsign: "K1ABC/P".to_owned(),
                ssid: 1,
                grid: Some("FN42gv".to_owned()),
                power_dbm: Some(0),
                seq: 6,
                payload: OhfdPayload::Control(OhfdControlPayload::Raw {
                    bits35: 0x5_55AA_1234,
                }),
            },
        ];

        for f in frames {
            let packed = pack_ohfd_frame(&f).expect("pack");
            let unpacked = unpack_ohfd_frame(&packed).expect("unpack");
            assert_eq!(unpacked, f);
            if matches!(
                f.payload,
                OhfdPayload::Control(OhfdControlPayload::ExtendedCall { .. })
            ) {
                assert_eq!(unpacked.full_callsign(), "VP2E/W1AB/P-15");
            }
        }

        // Verify exact 15-bit cross-band table count & key frequencies (HF + 2m CW/SSB/FM + 70cm FM)
        let total: usize = OHFD_SPOT_FREQ_SEGMENTS.iter().map(|s| s.count as usize).sum();
        assert_eq!(total, OHFD_SPOT_FREQ_COUNT as usize);
        for &(hz, band) in &[
            (1_810_000, "160m"),
            (7_032_500, "40m"),
            (14_062_300, "20m"),
            (28_400_000, "10m"),
            (50_125_000, "6m"),
            (52_525_000, "6m"),
            (144_050_200, "2m"),
            (144_200_000, "2m"),
            (145_500_000, "2m"),
            (146_520_000, "2m"),
            (433_500_000, "70cm"),
            (446_000_000, "70cm"),
        ] {
            let idx = ohfd_freq_hz_to_idx(hz).expect("freq in table");
            assert_eq!(ohfd_idx_to_band_freq_hz(idx), Some((band, hz)));
        }
        // Piecewise balloon altitude precision check (20 m below 16 km, 120 m above 16 km)
        assert_eq!(unpack_balloon_altitude_m(pack_balloon_altitude_m(Some(12_340))), Some(12_340));
        assert_eq!(unpack_balloon_altitude_m(pack_balloon_altitude_m(Some(15_980))), Some(15_980));
        assert_eq!(unpack_balloon_altitude_m(pack_balloon_altitude_m(Some(16_000))), Some(16_000));
        assert_eq!(unpack_balloon_altitude_m(pack_balloon_altitude_m(Some(35_200))), Some(35_200));
        assert_eq!(unpack_balloon_altitude_m(pack_balloon_altitude_m(Some(42_640))), Some(42_640));
        assert_eq!(unpack_balloon_altitude_m(pack_balloon_altitude_m(None)), None);
    }

    #[test]
    fn clean_async_baseband_and_48k_audio_roundtrip_with_si5351_quant_and_drift() {
        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 11,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 5,
            payload: OhfdPayload::Balloon {
                gps_time: OhfdBalloonGpsTime::LiveEvenSec(12),
                grid8_suffix: Some(42),
                altitude_m: Some(11_400),
                temp_c: Some(-48),
                voltage_mv: Some(3_480),
                speed_kt: Some(60),
            },
        };
        let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).expect("encode");

        // 1. Baseband async roundtrip with 0.01 Hz Si5351 quantization, 1.73 s random offset,
        //    +37.4 Hz CFO, and +2.2 Hz/min crystal drift!
        let tx = modulate_ohfd_complex(
            &syms,
            OhfdTier::Ohfd30,
            &OhfdModConfig {
                fs_hz: OHFD_BASEBAND_FS_HZ,
                carrier_hz: 37.4,
                gfsk_bt: None,
                freq_quant_hz: Some(0.01),
                drift_hz_per_min: 2.2,
                edge_ramp_ms: 8.0,
            },
        );
        let pad_pre = (1.73 * OHFD_BASEBAND_FS_HZ).round() as usize;
        let pad_post = (2.10 * OHFD_BASEBAND_FS_HZ).round() as usize;
        let mut rx = vec![Complex64::new(0.0, 0.0); pad_pre + tx.len() + pad_post];
        rx[pad_pre..pad_pre + tx.len()].copy_from_slice(&tx);
        // Add tiny deterministic noise floor so noise_var > 0
        for (i, s) in rx.iter_mut().enumerate() {
            let v = ((i.wrapping_mul(2654435761) >> 24) as f64 / 255.0 - 0.5) * 1e-3;
            *s += Complex64::new(v, -v);
        }

        let cfg = OhfdRxConfig {
            tiers: vec![OhfdTier::Ohfd30],
            ..OhfdRxConfig::default()
        };
        let decoded = decode_ohfd_baseband(&rx, &cfg);
        assert_eq!(decoded.len(), 1, "expected 1 decoded OHFD30 frame");
        assert_eq!(decoded[0].frame, frame);
        assert!((decoded[0].carrier_offset_hz - 37.4).abs() < 1.0);
        assert!((decoded[0].start_sec - 1.73).abs() < 0.15);

        // 2. Full 48 kHz real USB audio roundtrip centered in the default 2600 Hz sub-band!
        let audio = modulate_ohfd_audio(&syms, OhfdTier::Ohfd30, 2_618.5, Some(2.0));
        let mut rx_audio = vec![0.0f64; 48_000 + audio.len() + 48_000];
        rx_audio[48_000..48_000 + audio.len()].copy_from_slice(&audio);
        for (i, s) in rx_audio.iter_mut().enumerate() {
            *s += ((i.wrapping_mul(1664525) >> 24) as f64 / 255.0 - 0.5) * 1e-3;
        }
        let decoded_audio = decode_ohfd_audio(&rx_audio, OHFD_DEFAULT_CENTER_HZ, &cfg);
        assert_eq!(decoded_audio.len(), 1, "expected 1 decoded 48 kHz audio frame");
        assert_eq!(decoded_audio[0].frame, frame);
        assert!((decoded_audio[0].carrier_offset_hz - 18.5).abs() < 1.5);
    }

    #[test]
    fn drifting_cw_excision_cancels_1_and_5_hz_per_min_birdies() {
        let fs = OHFD_BASEBAND_FS_HZ;
        let n_samp = (58.0 * fs) as usize;
        let mut planner = FftPlanner::<f64>::new();
        for &drift_hm in &[0.0f64, 1.0, 2.0, 5.0] {
            let dr = drift_hm / 60.0;
            let mut ph = 0.0f64;
            let mut sig = Vec::with_capacity(n_samp);
            for n in 0..n_samp {
                let t = (n as f64) / fs;
                let f = 2.0 + dr * t;
                ph += TAU * f / fs;
                // Deterministic pseudo-noise std ~ 6.35 (matches -21 dB OHFD60) + amp 10.0 CW
                let nu = n as u32;
                let u1 = ((nu.wrapping_mul(2654435761) >> 16) as f64 / 65535.0) - 0.5;
                let u2 = ((nu.wrapping_mul(1664525).wrapping_add(1013904223) >> 16) as f64 / 65535.0) - 0.5;
                sig.push(Complex64::new(10.0 * ph.cos() + u1 * 15.0, 10.0 * ph.sin() + u2 * 15.0));
            }
            let out = excise_persistent_cw_tones(&sig, &mut planner);
            let p_in: f64 = sig.iter().map(|c| c.norm_sqr()).sum::<f64>() / (n_samp as f64);
            let p_out: f64 = out.iter().map(|c| c.norm_sqr()).sum::<f64>() / (n_samp as f64);
            // Pure pseudo-noise power is ~2 * (15^2 / 12) = 37.5; CW adds 100.0 (total ~137.5).
            assert!(
                p_out < 39.0,
                "drift={drift_hm} Hz/min not excised: p_in={p_in:.1}, p_out={p_out:.1}"
            );
        }
    }

    #[test]
    fn text6_alphabet_has_64_unique_chars() {
        let mut seen = [false; 256];
        for (i, &b) in TEXT6_ALPHABET.iter().enumerate() {
            assert!(!seen[b as usize], "duplicate byte 0x{b:02X} ('{}') at index {i}", b as char);
            seen[b as usize] = true;
        }
        assert_eq!(TEXT6_ALPHABET[43], b':');
        assert_eq!(TEXT6_ALPHABET[57], b'^');
    }

    #[test]
    fn streaming_decimator_matches_single_shot_for_fractional_center_hz() {
        let n = 48_000 * 3;
        let center_hz = 2600.5_f64;
        let sig: Vec<f64> = (0..n)
            .map(|i| {
                let t = (i as f64) / 48_000.0;
                (TAU * 2612.3 * t).cos() * 0.5 + (TAU * 2470.0 * t).cos() * 0.4
            })
            .collect();
        let single = decimate_audio_to_ohfd_baseband(&sig, center_hz);
        let mut decim = OhfdStreamingDecimator::new(center_hz);
        let mut streamed = Vec::new();
        for chunk in sig.chunks(48_000) {
            streamed.extend(decim.push_chunk(chunk));
        }
        assert_eq!(single.len(), streamed.len());
        let max_err = single
            .iter()
            .zip(streamed.iter())
            .map(|(a, b)| (*a - *b).norm())
            .fold(0.0_f64, f64::max);
        assert!(max_err < 1e-10, "streaming decimator diverged: max_err={max_err:e}");
    }

    #[test]
    fn decode_tier_pass_wide_search_bw_and_high_drift_does_not_panic() {
        let bb = vec![Complex64::new(0.0, 0.0); OhfdTier::Ohfd30.frame_samples_800hz() + 1600];
        let cfg = OhfdRxConfig {
            search_bw_hz: 800.0,
            max_drift_hz_per_min: 10.0,
            tiers: vec![OhfdTier::Ohfd30],
            ..Default::default()
        };
        let _ = decode_ohfd_baseband(&bb, &cfg);
    }

    #[test]
    fn simultaneous_hum_sideband_duplicate_is_suppressed_keeping_strongest() {
        // Reproduces the 2026-12-19 18:52:25Z OHFD60 capture: a real signal at 2535 Hz (-65 Hz
        // baseband) paired with a -10.7 dB 2x60 Hz hum sideband at 2655 Hz (+55 Hz baseband)
        // carrying the exact same 15-byte frame at the same start time.
        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 0,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 4,
            payload: OhfdPayload::ShortText {
                category: 0,
                text: "D60 OK".to_owned(),
            },
        };
        let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd60).unwrap();
        let main_tx = modulate_ohfd_complex(
            &syms,
            OhfdTier::Ohfd60,
            &OhfdModConfig {
                carrier_hz: -65.0,
                ..OhfdModConfig::default()
            },
        );
        let sideband_tx = modulate_ohfd_complex(
            &syms,
            OhfdTier::Ohfd60,
            &OhfdModConfig {
                carrier_hz: 55.0,
                ..OhfdModConfig::default()
            },
        );
        let sb_gain = 10.0_f64.powf(-10.7 / 20.0);
        let mut bb = vec![Complex64::new(0.0, 0.0); main_tx.len() + 3200];
        // Add low AWGN floor so SNR estimation is well-conditioned.
        let mut x: u64 = 0xCAFE_BABE_1234_5678;
        let mut next_u = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            ((x >> 11) as f64) / ((1u64 << 53) as f64)
        };
        for s in &mut bb {
            let u1 = next_u().max(1e-12);
            let u2 = next_u();
            let g = (-2.0 * u1.ln()).sqrt();
            *s = Complex64::new(g * (TAU * u2).cos(), g * (TAU * u2).sin()) * 0.4;
        }
        let s0 = 1600usize;
        for (i, &v) in main_tx.iter().enumerate() {
            bb[s0 + i] += v * 0.5;
        }
        for (i, &v) in sideband_tx.iter().enumerate() {
            bb[s0 + 32 + i] += v * (0.5 * sb_gain); // +40 ms shift matching real capture
        }
        let cfg = OhfdRxConfig {
            tiers: vec![OhfdTier::Ohfd60],
            search_bw_hz: 200.0,
            enable_qrm_mitigation: false,
            ..OhfdRxConfig::default()
        };
        let hits = decode_ohfd_baseband(&bb, &cfg);
        assert_eq!(
            hits.len(),
            1,
            "expected only the main carrier, got {} hits: {hits:?}",
            hits.len()
        );
        assert!(
            (hits[0].carrier_offset_hz - (-65.0)).abs() < 2.0,
            "expected main carrier at -65 Hz, got {}",
            hits[0].carrier_offset_hz
        );
    }

    #[test]
    fn decode_bp_sum_product_recovers_from_saturated_wrong_channel_llrs() {
        // Simulates high-SNR Doppler ICI where raw channel LLRs reach +/-200 and ~5% of bits
        // have wrong high-confidence signs. Unclamped `ch_llr[v]` overwhelms the degree-3 check
        // sum (~+/-64), making those bits unflippable by BP; clamping to +/-25 allows BP to recover.
        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 0,
            grid: Some("CN85kb".to_owned()),
            power_dbm: Some(10),
            seq: 3,
            payload: OhfdPayload::Beacon {
                caps: 0x01,
                tag: "NVIS".to_owned(),
            },
        };
        let info = pack_ohfd_frame(&frame).unwrap();
        let msg = append_ohfd_crc24(&info);
        let cw = encode_ohfd_ldpc(&msg);
        let mut ch_llr = [0.0f64; OHFD_CODE_BITS];
        for i in 0..OHFD_CODE_BITS {
            let bit = (cw[i / 8] >> (7 - (i % 8))) & 1;
            ch_llr[i] = if bit == 0 { 200.0 } else { -200.0 };
        }
        // Flip 20 well-spaced bits to strongly wrong +/-200.0 signs.
        for k in 0..20 {
            let idx = (k * 21 + 5) % OHFD_CODE_BITS;
            ch_llr[idx] = -ch_llr[idx];
        }
        let (decoded, _post) = decode_bp_sum_product(&ch_llr, 60);
        assert_eq!(
            decoded,
            Some(frame),
            "BP should recover from 20 saturated wrong channel LLRs instead of locking up"
        );
    }

    #[test]
    fn high_snr_severe_doppler_ohfd60_decodes_without_llr_saturation() {
        // End-to-end 0 dB SNR_2500 OHFD60 through a 2-path 3.0 Hz Doppler-spread fading channel
        // (matching ITU-R F.1487 NVIS where f_d ≈ df = 3.125 Hz). Without capping `llr_noise_var`
        // and clamping `ch_llr` in BP, strong signals decode significantly worse than weak ones.
        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 7,
            grid: Some("CN85kb".to_owned()),
            power_dbm: Some(10),
            seq: 2,
            payload: OhfdPayload::Weather {
                voltage_dv: Some(48),
                temp_tenths_c: Some(150),
                pressure_hpa: Some(1013),
                humidity_pct: Some(50),
                wind_kt: Some(6),
                alarm_flags: 0,
            },
        };
        let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd60).unwrap();
        let tx = modulate_ohfd_complex(
            &syms,
            OhfdTier::Ohfd60,
            &OhfdModConfig {
                carrier_hz: 12.0,
                freq_quant_hz: Some(0.01),
                ..OhfdModConfig::default()
            },
        );
        let fs = OHFD_BASEBAND_FS_HZ;
        let delay_samples = (0.004 * fs).round() as usize; // 4 ms second tap
        let sigma_f = 1.5_f64; // f_d = 2 * sigma_f = 3.0 Hz
        let noise_var = (fs / 2500.0) / 10.0; // +10 dB SNR_2500 (strong signal -> severe LLR saturation without cap)
        let noise_std = (0.5 * noise_var).sqrt();

        let next_u = |state: &mut u64| -> f64 {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            ((*state >> 11) as f64) / ((1u64 << 53) as f64)
        };
        let next_g = |state: &mut u64| -> f64 {
            let u1 = next_u(state).max(1e-12);
            let u2 = next_u(state);
            (-2.0 * u1.ln()).sqrt() * (TAU * u2).cos()
        };

        let mut ok_count = 0usize;
        let n_trials = 8usize;
        for trial in 0..n_trials {
            let mut x: u64 = 0xD099_1E00_0000_0001u64
                ^ ((trial as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));

            // Build 2 independent Rayleigh taps (16 sinusoids each, Gaussian Doppler spectrum)
            let mut freqs = [[0.0f64; 16]; 2];
            let mut phases = [[0.0f64; 16]; 2];
            for tap in 0..2 {
                for m in 0..16 {
                    freqs[tap][m] = sigma_f * next_g(&mut x);
                    phases[tap][m] = TAU * next_u(&mut x);
                }
            }
            let tap_scale = (0.5 / 16.0_f64).sqrt();
            let pad = 1600usize;
            let total = tx.len() + 2 * pad;
            let mut rx = Vec::with_capacity(total);
            for n in 0..total {
                let mut v = Complex64::new(noise_std * next_g(&mut x), noise_std * next_g(&mut x));
                if n >= pad && n < pad + tx.len() {
                    let k = n - pad;
                    let t = (k as f64) / fs;
                    let mut h0 = Complex64::new(0.0, 0.0);
                    let mut h1 = Complex64::new(0.0, 0.0);
                    for m in 0..16 {
                        let a0 = TAU * freqs[0][m] * t + phases[0][m];
                        let a1 = TAU * freqs[1][m] * t + phases[1][m];
                        h0 += Complex64::new(a0.cos(), a0.sin());
                        h1 += Complex64::new(a1.cos(), a1.sin());
                    }
                    v += tx[k] * (h0 * tap_scale);
                    if k >= delay_samples {
                        v += tx[k - delay_samples] * (h1 * tap_scale);
                    }
                }
                rx.push(v);
            }
            let cfg = OhfdRxConfig {
                tiers: vec![OhfdTier::Ohfd60],
                search_bw_hz: 200.0,
                max_drift_hz_per_min: 2.0,
                time_window_sec: Some((0.0, 4.0)),
                osd_order: 3,
                max_candidates_per_tier: 24,
                enable_qrm_mitigation: false,
                ..OhfdRxConfig::default()
            };
            if decode_ohfd_baseband(&rx, &cfg).iter().any(|d| d.frame == frame) {
                ok_count += 1;
            }
        }
        assert!(
            ok_count >= 7,
            "expected >= 7/{n_trials} decodes at +10 dB OHFD60 NVIS (3 Hz Doppler), got {ok_count}/{n_trials}"
        );
    }

    #[test]
    fn snr_2500_estimator_is_accurate_at_high_and_low_snr() {
        // Regression test for issue #168 (VK5QI): strong OHFD30 signals (+10 / +20 dB in 2500 Hz)
        // must not hit a ~+1 dB ceiling from GFSK off-tone self-leakage, while low-SNR signals
        // (-18 dB) remain accurately calibrated.
        let frame = OhfdFrame {
            callsign: "VK5QI".to_owned(),
            ssid: 0,
            grid: Some("PF95ig".to_owned()),
            power_dbm: Some(10),
            seq: 1,
            payload: OhfdPayload::ShortText {
                category: 3,
                text: "TEST".to_owned(),
            },
        };
        let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).unwrap();

        let next_u = |state: &mut u64| -> f64 {
            *state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((*state >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
        };
        let next_g = |state: &mut u64| -> f64 {
            let u1 = next_u(state).max(1e-12);
            let u2 = next_u(state);
            (-2.0 * u1.ln()).sqrt() * (TAU * u2).cos()
        };

        // Test both rectangular CP-8FSK (Si5351) and GFSK BT=1.0 (audio TX / real-world off-tone sidelobes).
        for &(label, gfsk_bt) in &[("rect", None), ("gfsk-bt1.0", Some(1.0))] {
            let tx = modulate_ohfd_complex(
                &syms,
                OhfdTier::Ohfd30,
                &OhfdModConfig {
                    carrier_hz: -10.0,
                    gfsk_bt,
                    ..OhfdModConfig::default()
                },
            );

            for &(target_snr_db, tol_db) in &[(20.0f64, 2.0f64), (10.0, 2.0), (-18.0, 2.0)] {
                // Complex AWGN variance for target SNR in 2500 Hz ref BW at fs = 800 Hz:
                // P_sig = 1.0, N0 = 1 / (2500 * 10^(SNR/10)), sigma^2_total = N0 * 800,
                // per real/imag component: sigma = sqrt(N0 * 800 / 2).
                let snr_lin = 10.0f64.powf(target_snr_db / 10.0);
                let n0 = 1.0 / (2500.0 * snr_lin);
                let noise_std = (0.5 * n0 * OHFD_BASEBAND_FS_HZ).sqrt();
                let mut rng = 0x5EED_0168_0000_0001u64
                    ^ (target_snr_db.to_bits())
                    ^ (gfsk_bt.map_or(0u64, f64::to_bits).rotate_left(17));
                let pad = 1600usize;
                let mut rx = Vec::with_capacity(tx.len() + 2 * pad);
                for n in 0..(tx.len() + 2 * pad) {
                    let mut v =
                        Complex64::new(noise_std * next_g(&mut rng), noise_std * next_g(&mut rng));
                    if n >= pad && n < pad + tx.len() {
                        v += tx[n - pad];
                    }
                    rx.push(v);
                }
                let cfg = OhfdRxConfig {
                    tiers: vec![OhfdTier::Ohfd30],
                    search_bw_hz: 220.0,
                    max_drift_hz_per_min: 4.0,
                    time_window_sec: Some((0.0, 4.0)),
                    enable_qrm_mitigation: false,
                    ..OhfdRxConfig::default()
                };
                let decs = decode_ohfd_baseband(&rx, &cfg);
                let hit = decs
                    .iter()
                    .find(|d| d.frame == frame)
                    .unwrap_or_else(|| panic!("[{label}] expected decode at {target_snr_db:+.1} dB"));
                assert!(
                    (hit.snr_2500_db - target_snr_db).abs() <= tol_db,
                    "[{label}] expected SNR near {target_snr_db:+.1} dB (±{tol_db:.1} dB), got {:+.2} dB",
                    hit.snr_2500_db
                );
            }
        }
    }

    #[test]
    fn pr174_review_regressions_pota_top12_even_sec_and_checkin_bounds() {
        // 1. All 12 Top-12 POTA entities must pack to distinct 19-bit refs without bit-16 collision.
        let mut seen = std::collections::HashSet::new();
        for (idx, code) in OHFD_POTA_TOP12_ENTITIES.iter().enumerate() {
            let s = format!("{code}-0123");
            let parsed = OhfdActivityRef::parse_str(&s).expect("parse top-12");
            let packed = parsed.pack_19().expect("pack top-12");
            let expected = 0x10000 + ((idx as u32) << 14) + 123;
            assert_eq!(packed, expected, "{s} packed mismatch");
            assert!(seen.insert(packed), "collision for {s}");
            let unpacked = OhfdActivityRef::unpack_19(packed);
            assert_eq!(unpacked.display_ref(), s);
        }
        assert_eq!(
            OhfdActivityRef::parse_str("JP-0123").unwrap().pack_19().unwrap(),
            0x2007B
        );
        // Full Schema 5 frame round-trip for JP-0123 must stay JP-0123 (never CA-0123).
        let jp_frame = OhfdFrame {
            callsign: "JA1ABC".to_owned(),
            ssid: 0,
            grid: Some("PM95vq".to_owned()),
            power_dbm: Some(30),
            seq: 2,
            payload: OhfdPayload::SelfSpot {
                freq_idx: ohfd_freq_hz_to_idx(14_062_300),
                mode: OhfdSpotMode::Cw,
                activity: OhfdActivityRef::parse_str("JP-0123").unwrap(),
            },
        };
        let raw_jp = pack_ohfd_frame(&jp_frame).unwrap();
        let dec_jp = unpack_ohfd_frame(&raw_jp).unwrap();
        assert_eq!(dec_jp, jp_frame);
        if let OhfdPayload::SelfSpot { activity, .. } = dec_jp.payload {
            assert_eq!(activity.display_ref(), "JP-0123");
        } else {
            panic!("expected SelfSpot");
        }

        // 2. Odd gps_even_sec must be rejected on pack instead of silently flooring.
        let odd_balloon = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 11,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 0,
            payload: OhfdPayload::Balloon {
                gps_time: OhfdBalloonGpsTime::LiveEvenSec(47),
                grid8_suffix: Some(12),
                altitude_m: Some(12000),
                temp_c: Some(-40),
                voltage_mv: Some(3600),
                speed_kt: Some(24),
            },
        };
        assert!(pack_ohfd_frame(&odd_balloon).is_err());

        // 3. Reserved Schema 6 check_in_status (9..=15) must be rejected on both pack and unpack.
        let bad_cis = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 0,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 1,
            payload: OhfdPayload::PrecisionPos {
                lat_sub7: 10,
                lon_sub7: 20,
                course_deg: Some(0),
                speed_kt: Some(0),
                voltage_dv: Some(120),
                temp_c: Some(20),
                check_in_status: 9,
            },
        };
        assert!(pack_ohfd_frame(&bad_cis).is_err());
        let mut valid_raw = pack_ohfd_frame(&OhfdFrame {
            payload: OhfdPayload::PrecisionPos {
                lat_sub7: 10,
                lon_sub7: 20,
                course_deg: Some(0),
                speed_kt: Some(0),
                voltage_dv: Some(120),
                temp_c: Some(20),
                check_in_status: 0,
            },
            ..bad_cis
        })
        .unwrap();
        // Low 4 bits of byte 14 are check_in_status.
        valid_raw[14] = (valid_raw[14] & 0xF0) | 9;
        assert!(unpack_ohfd_frame(&valid_raw).is_err());
    }

    #[test]
    fn strong_ohfd30_ohfd60_ohfd120_in_full_130s_ring_decode_without_qrn_self_blanking() {
        // Real-bench regression (v0.7.1-beta.1): in a full 130 s (104,000-sample) OhfdService ring
        // buffer, a strong 27.5 s OHFD30 burst occupies ~21% of the buffer (global kurtosis ~+2.5),
        // which caused the old global QRN blanker to zero-blank ~97% of the signal.
        // Verify all three tiers decode cleanly inside a full 130 s noise ring buffer with
        // `enable_qrm_mitigation: true`: OHFD30 at +15 dB and +25 dB, OHFD60 at +20 dB, and
        // OHFD120 at +20 dB.
        let ring_samples = 130 * (OHFD_BASEBAND_FS_HZ as usize);
        let spot_frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 1,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(30),
            seq: 2,
            payload: OhfdPayload::SelfSpot {
                freq_idx: ohfd_freq_hz_to_idx(7_044_600),
                mode: OhfdSpotMode::Ohf500,
                activity: OhfdActivityRef::parse_str("US-1234").unwrap(),
            },
        };

        // Deterministic Box-Muller AWGN generator (noise floor sigma = 0.005 in 800 Hz baseband).
        let make_noise = |seed: u64| -> Vec<Complex64> {
            let mut s = seed;
            let mut next_u = || -> f64 {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (((s >> 11) as f64) + 0.5) / ((1u64 << 53) as f64)
            };
            let sigma_comp = 0.005 / 2.0_f64.sqrt();
            (0..ring_samples)
                .map(|_| {
                    let u1 = next_u().max(1e-12);
                    let u2 = next_u();
                    let r = (-2.0 * u1.ln()).sqrt() * sigma_comp;
                    let th = TAU * u2;
                    Complex64::new(r * th.cos(), r * th.sin())
                })
                .collect()
        };

        for (tier, start_sec, snr_2500_db, seed) in [
            (OhfdTier::Ohfd30, 58.0_f64, 15.0_f64, 0x1301u64),
            (OhfdTier::Ohfd30, 12.1_f64, 25.0_f64, 0x1302u64),
            (OhfdTier::Ohfd60, 35.0_f64, 20.0_f64, 0x1303u64),
            (OhfdTier::Ohfd120, 8.0_f64, 20.0_f64, 0x1304u64),
        ] {
            let mut bb = make_noise(seed);
            let syms = encode_ohfd_symbols(&spot_frame, tier).unwrap();
            let sig = modulate_ohfd_complex(
                &syms,
                tier,
                &OhfdModConfig {
                    fs_hz: OHFD_BASEBAND_FS_HZ,
                    carrier_hz: -18.5,
                    gfsk_bt: Some(1.0),
                    ..OhfdModConfig::default()
                },
            );
            // Scale signal amplitude relative to 0.005 RMS noise in 800 Hz BW:
            // SNR_800 = SNR_2500 + 10*log10(2500/800)
            let snr_800_db = snr_2500_db + 10.0 * (2500.0_f64 / 800.0).log10();
            let amp = 0.005 * 10.0_f64.powf(snr_800_db / 20.0);
            let s0 = (start_sec * OHFD_BASEBAND_FS_HZ).round() as usize;
            for (i, &c) in sig.iter().enumerate() {
                bb[s0 + i] += c * amp;
            }
            let cfg = OhfdRxConfig {
                tiers: vec![tier],
                search_bw_hz: 200.0,
                enable_qrm_mitigation: true,
                ..OhfdRxConfig::default()
            };
            let hits = decode_ohfd_baseband(&bb, &cfg);
            assert_eq!(
                hits.len(),
                1,
                "{tier:?} @ {snr_2500_db:+.0} dB in 130 s ring must decode (got {} hits)",
                hits.len()
            );
            assert_eq!(hits[0].frame, spot_frame);
        }
    }

    #[test]
    fn blank_ohfd_qrn_local_blanks_impulses_and_boundary_tails_while_preserving_burst_edges() {
        // Deterministic complex AWGN (sigma = 0.005) spanning 10 blocks (20 s) + 24-sample tail.
        let total_samples = 10 * 1_600 + 24;
        let mut s = 0x51a7_beef_u64;
        let mut next_u = || -> f64 {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (((s >> 11) as f64) + 0.5) / ((1u64 << 53) as f64)
        };
        let sigma_comp = 0.005 / 2.0_f64.sqrt();
        let mut bb: Vec<Complex64> = (0..total_samples)
            .map(|_| {
                let u1 = next_u().max(1e-12);
                let u2 = next_u();
                let r = (-2.0 * u1.ln()).sqrt() * sigma_comp;
                let th = TAU * u2;
                Complex64::new(r * th.cos(), r * th.sin())
            })
            .collect();

        // 1. Mid-block QRN impulse in block 0: [400..430) -> MUST be blanked.
        for v in &mut bb[400..430] {
            *v = Complex64::new(0.25, -0.15);
        }
        // 2. Boundary-straddling QRN crash at end of block 1 ([3170..3200)) with a 6-sample FIR
        //    ringing tail into block 2 ([3200..3206)) -> crash in block 1 MUST STILL be blanked.
        for v in &mut bb[3_170..3_200] {
            *v = Complex64::new(0.25, 0.10);
        }
        for (k, v) in bb[3_200..3_206].iter_mut().enumerate() {
            let decay = 0.05 * 0.85_f64.powi(k as i32);
            *v = Complex64::new(decay, 0.0);
        }
        // 3. `continues_right` + `continues_left`: sustained constant-envelope burst starting
        //    150 ms (120 samples) before block 4 boundary (6400) and ending 150 ms (120 samples)
        //    after block 6 boundary (9600) -> BOTH leading and trailing edges MUST be preserved!
        for v in &mut bb[6_280..9_720] {
            *v = Complex64::new(0.12, 0.0);
        }
        // 4. `run_len > MAX_SPIKE_RUN_SAMPLES` (350 ms = 280 samples) inside block 7:
        //    [11_500..11_780) -> MUST be preserved by the >240-sample run cap.
        for v in &mut bb[11_500..11_780] {
            *v = Complex64::new(0.12, 0.0);
        }
        // 5. `Inf` right before block 9 boundary (14_399) + short QRN run [14_400..14_420) ->
        //    `Inf` must be zeroed and must NOT fool `continues_left`, so [14_400..14_420) blanks.
        bb[14_399] = Complex64::new(f64::INFINITY, 0.0);
        for v in &mut bb[14_400..14_420] {
            *v = Complex64::new(0.25, 0.0);
        }
        // 6. Short 24-sample trailing chunk at end of buffer: inject one `NaN` (must be zeroed)
        //    and keep finite samples untouched (no noisy kurtosis false trigger).
        bb[total_samples - 1] = Complex64::new(f64::NAN, 0.0);
        let finite_tail_before = bb[total_samples - 2];

        let out = blank_ohfd_qrn_local(&bb, 3.5, 2.0);

        assert!(
            out[400..430].iter().all(|v| v.norm() == 0.0),
            "mid-block QRN impulse must be blanked"
        );
        assert!(
            out[3_170..3_200].iter().all(|v| v.norm() == 0.0),
            "boundary-straddling QRN crash with short FIR tail must be blanked"
        );
        assert!(
            out[6_280..6_400].iter().all(|v| v.norm() > 0.10),
            "leading 150 ms burst edge (`continues_right`) must be preserved"
        );
        assert!(
            out[9_600..9_720].iter().all(|v| v.norm() > 0.10),
            "trailing 150 ms burst edge (`continues_left`) must be preserved"
        );
        assert!(
            out[11_500..11_780].iter().all(|v| v.norm() > 0.10),
            "350 ms (>240-sample) step edge must be preserved"
        );
        assert_eq!(out[14_399], Complex64::new(0.0, 0.0), "Inf must be zeroed");
        assert!(
            out[14_400..14_420].iter().all(|v| v.norm() == 0.0),
            "Inf at block boundary must not disable blanking of adjacent QRN"
        );
        assert_eq!(
            out[total_samples - 1],
            Complex64::new(0.0, 0.0),
            "NaN in short trailing chunk must be zeroed"
        );
        assert_eq!(
            out[total_samples - 2],
            finite_tail_before,
            "finite samples in short trailing chunk must remain untouched"
        );
    }

    #[test]
    fn weak_ohfd30_decodes_under_heavy_impulsive_qrn_when_mitigation_enabled() {
        // End-to-end proof that `blank_ohfd_qrn_local` actively rescues a weak OHFD30 signal under
        // heavy `+40 dB` impulsive QRN (including crashes straddling 2.0 s block boundaries) that
        // completely destroys decoding when `enable_qrm_mitigation` is false.
        let ring_samples = 45 * (OHFD_BASEBAND_FS_HZ as usize);
        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 0,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(20),
            seq: 5,
            payload: OhfdPayload::Beacon {
                caps: 0,
                tag: "QRN".to_owned(),
            },
        };
        let mut s = 0x9988_7766_u64;
        let mut next_u = || -> f64 {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (((s >> 11) as f64) + 0.5) / ((1u64 << 53) as f64)
        };
        let sigma_comp = 0.005 / 2.0_f64.sqrt();
        let mut bb: Vec<Complex64> = (0..ring_samples)
            .map(|_| {
                let u1 = next_u().max(1e-12);
                let u2 = next_u();
                let r = (-2.0 * u1.ln()).sqrt() * sigma_comp;
                let th = TAU * u2;
                Complex64::new(r * th.cos(), r * th.sin())
            })
            .collect();

        let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).unwrap();
        let sig = modulate_ohfd_complex(
            &syms,
            OhfdTier::Ohfd30,
            &OhfdModConfig {
                fs_hz: OHFD_BASEBAND_FS_HZ,
                carrier_hz: 14.0,
                gfsk_bt: Some(1.0),
                ..OhfdModConfig::default()
            },
        );
        // Weak signal at SNR_2500 = -16 dB (SNR_800 = -11.05 dB).
        let snr_800_db = -16.0 + 10.0 * (2500.0_f64 / 800.0).log10();
        let amp = 0.005 * 10.0_f64.powf(snr_800_db / 20.0);
        let s0 = 6 * (OHFD_BASEBAND_FS_HZ as usize);
        for (i, &c) in sig.iter().enumerate() {
            bb[s0 + i] += c * amp;
        }
        // Inject 50 severe +40 dB (above 800 Hz noise RMS) 25 ms QRN lightning crashes across the
        // burst (hitting ~35% of symbols plus Costas sync blocks, including a crash straddling a
        // 2.0 s block boundary at `11_185..11_205`) so even Pass-5 soft-erasure fails without
        // time-domain QRN blanking.
        for idx in 0..50usize {
            let cs = if idx == 12 {
                11_185
            } else {
                4_900 + idx * 440
            };
            if cs + 20 < bb.len() {
                for k in 0..20 {
                    let ph = TAU * next_u();
                    bb[cs + k] += Complex64::new(0.50 * ph.cos(), 0.50 * ph.sin());
                }
            }
        }

        let cfg_off = OhfdRxConfig {
            tiers: vec![OhfdTier::Ohfd30],
            search_bw_hz: 200.0,
            enable_qrm_mitigation: false,
            ..OhfdRxConfig::default()
        };
        assert!(
            decode_ohfd_baseband(&bb, &cfg_off).is_empty(),
            "without QRN blanker, heavy +40 dB lightning crashes must break weak OHFD30 decode"
        );

        let cfg_on = OhfdRxConfig {
            tiers: vec![OhfdTier::Ohfd30],
            search_bw_hz: 200.0,
            enable_qrm_mitigation: true,
            ..OhfdRxConfig::default()
        };
        let hits = decode_ohfd_baseband(&bb, &cfg_on);
        assert_eq!(
            hits.len(),
            1,
            "localized QRN blanker must rescue weak -16 dB OHFD30 under +40 dB lightning crashes"
        );
        assert_eq!(hits[0].frame, frame);
    }

    #[test]
    fn sic_v3b_rescues_weak_signals_under_plus_20db_near_far_all_tiers_gfsk_and_si5351() {
        let fs = OHFD_BASEBAND_FS_HZ;
        let total = (122.0 * fs) as usize;
        let noise_var = fs / 2500.0;
        let sigma = (0.5 * noise_var).sqrt();

        let make_noise = |mut seed: u64| -> Vec<Complex64> {
            (0..total)
                .map(|_| {
                    seed = seed
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let u1 = (((seed >> 11) as f64) / ((1u64 << 53) as f64)).max(1e-12);
                    seed = seed
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let u2 = ((seed >> 11) as f64) / ((1u64 << 53) as f64);
                    let r = (-2.0 * u1.ln()).sqrt() * sigma;
                    Complex64::new(r * (TAU * u2).cos(), r * (TAU * u2).sin())
                })
                .collect()
        };

        struct NearFarCase {
            label: &'static str,
            v_tier: OhfdTier,
            v_snr: f64,
            i_tier: OhfdTier,
            i_snr: f64,
            gfsk_bt: Option<f64>,
            i_drift: f64,
        }
        // Cover GFSK BT=1.0, hard-stepped Si5351 (gfsk_bt: None), and cross-tier OHFD120->OHFD30
        // and OHFD60->OHFD120 direct +20 dB near-far overlaps with QRM mitigation enabled.
        let cases = [
            NearFarCase { label: "OHFD30 under +20dB OHFD30 GFSK", v_tier: OhfdTier::Ohfd30, v_snr: -16.0, i_tier: OhfdTier::Ohfd30, i_snr: 4.0, gfsk_bt: Some(1.0), i_drift: 0.25 },
            NearFarCase { label: "OHFD30 under +20dB OHFD60 Si5351", v_tier: OhfdTier::Ohfd30, v_snr: -16.0, i_tier: OhfdTier::Ohfd60, i_snr: 4.0, gfsk_bt: None, i_drift: -0.35 },
            NearFarCase { label: "OHFD30 under +20dB OHFD120 GFSK", v_tier: OhfdTier::Ohfd30, v_snr: -16.0, i_tier: OhfdTier::Ohfd120, i_snr: 4.0, gfsk_bt: Some(1.0), i_drift: -0.30 },
            NearFarCase { label: "OHFD120 under +20dB OHFD60 GFSK", v_tier: OhfdTier::Ohfd120, v_snr: -24.0, i_tier: OhfdTier::Ohfd60, i_snr: -4.0, gfsk_bt: Some(1.0), i_drift: 0.40 },
        ];

        for (idx, c) in cases.iter().enumerate() {
            let NearFarCase { label, v_tier, v_snr, i_tier, i_snr, gfsk_bt, i_drift } = *c;
            let f_v = OhfdFrame {
                callsign: "NT7S".to_owned(),
                ssid: 0,
                grid: Some("CN85kc".to_owned()),
                power_dbm: Some(10),
                seq: idx as u8,
                payload: OhfdPayload::Beacon {
                    caps: 1,
                    tag: "VICTM".to_owned(),
                },
            };
            let f_i = OhfdFrame {
                callsign: "K7LOUD".to_owned(),
                ssid: 0,
                grid: Some("CN85kc".to_owned()),
                power_dbm: Some(37),
                seq: (idx + 3) as u8,
                payload: OhfdPayload::Beacon {
                    caps: 2,
                    tag: "INTRF".to_owned(),
                },
            };

            let mut bb = make_noise(0x51C0_0001 + (idx as u64) * 97);
            let tx_v = modulate_ohfd_complex(
                &encode_ohfd_symbols(&f_v, v_tier).unwrap(),
                v_tier,
                &OhfdModConfig {
                    fs_hz: fs,
                    carrier_hz: -0.5 * v_tier.bandwidth_hz(),
                    gfsk_bt,
                    freq_quant_hz: Some(0.01),
                    drift_hz_per_min: 0.15,
                    edge_ramp_ms: 10.0,
                },
            );
            let tx_i = modulate_ohfd_complex(
                &encode_ohfd_symbols(&f_i, i_tier).unwrap(),
                i_tier,
                &OhfdModConfig {
                    fs_hz: fs,
                    carrier_hz: -0.5 * i_tier.bandwidth_hz() + 1.5,
                    gfsk_bt,
                    freq_quant_hz: Some(0.01),
                    drift_hz_per_min: i_drift,
                    edge_ramp_ms: 10.0,
                },
            );
            let av = 10.0_f64.powf(v_snr / 20.0);
            let ai = 10.0_f64.powf(i_snr / 20.0);
            let sv = (((122.0 - v_tier.frame_duration_sec()) * 0.5) * fs) as usize;
            let si = if i_tier == OhfdTier::Ohfd120 {
                (5.0 * fs) as usize
            } else {
                (44.0 * fs) as usize
            };
            for (k, &v) in tx_v.iter().enumerate() {
                bb[sv + k] += v * av;
            }
            for (k, &v) in tx_i.iter().enumerate() {
                bb[si + k] += v * ai;
            }

            // Prove SIC is what rescues the victim: with SIC disabled, the weak victim must fail
            let cfg_no_sic = OhfdRxConfig {
                tiers: vec![v_tier, i_tier],
                search_bw_hz: 220.0,
                max_drift_hz_per_min: 3.0,
                enable_sic: false,
                enable_qrm_mitigation: true,
                ..OhfdRxConfig::default()
            };
            let no_sic_hits = decode_ohfd_baseband(&bb, &cfg_no_sic);
            assert!(
                !no_sic_hits.iter().any(|d| d.frame == f_v),
                "{label}: victim unexpectedly decoded without SIC"
            );

            let cfg_sic = OhfdRxConfig {
                tiers: OhfdTier::ALL.to_vec(),
                search_bw_hz: 220.0,
                max_drift_hz_per_min: 3.0,
                enable_sic: true,
                enable_qrm_mitigation: true,
                ..OhfdRxConfig::default()
            };
            let hits = decode_ohfd_baseband(&bb, &cfg_sic);
            assert!(
                hits.iter().any(|d| d.frame == f_i && d.tier == i_tier),
                "{label}: strong interferer must decode"
            );
            assert!(
                hits.iter().any(|d| d.frame == f_v && d.tier == v_tier),
                "{label}: weak victim must be rescued by SIC v3b"
            );
            assert_eq!(hits.len(), 2, "{label}: zero false decodes allowed");
        }
    }

    #[test]
    fn cw_exciser_ignores_strong_ohfd120_while_still_excising_coexisting_cw_birdie() {
        let fs = OHFD_BASEBAND_FS_HZ;
        let total = (122.0 * fs) as usize;
        let sigma = (0.5 * fs / 2500.0).sqrt();
        let mut seed = 0xC0DE_1200_u64;
        let mut bb: Vec<Complex64> = (0..total)
            .map(|_| {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let u1 = (((seed >> 11) as f64) / ((1u64 << 53) as f64)).max(1e-12);
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let u2 = ((seed >> 11) as f64) / ((1u64 << 53) as f64);
                let r = (-2.0 * u1.ln()).sqrt() * sigma;
                Complex64::new(r * (TAU * u2).cos(), r * (TAU * u2).sin())
            })
            .collect();

        let f_120 = OhfdFrame {
            callsign: "K7DX".to_owned(),
            ssid: 0,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(30),
            seq: 1,
            payload: OhfdPayload::Beacon {
                caps: 0,
                tag: "OH120".to_owned(),
            },
        };
        let f_30 = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 0,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 2,
            payload: OhfdPayload::Beacon {
                caps: 1,
                tag: "POTA!".to_owned(),
            },
        };

        // +12 dB OHFD120 (STRONGER than the CW birdie so it is inspected first!) overlapping a
        // -16 dB OHFD30, PLUS a weaker +2 dB slow-drifting (0.05 Hz/min -> 0.10 Hz across 122 s)
        // CW birdie right on top of OHFD30's tone 2 (+12.5 Hz from carrier). Proves rejected
        // non-coherent bins do not abort excision of weaker birdies and closes the slow-drift gap.
        let tx_120 = modulate_ohfd_complex(
            &encode_ohfd_symbols(&f_120, OhfdTier::Ohfd120).unwrap(),
            OhfdTier::Ohfd120,
            &OhfdModConfig {
                fs_hz: fs,
                carrier_hz: -6.25,
                gfsk_bt: Some(1.0),
                ..OhfdModConfig::default()
            },
        );
        let tx_30 = modulate_ohfd_complex(
            &encode_ohfd_symbols(&f_30, OhfdTier::Ohfd30).unwrap(),
            OhfdTier::Ohfd30,
            &OhfdModConfig {
                fs_hz: fs,
                carrier_hz: -25.0,
                gfsk_bt: Some(1.0),
                ..OhfdModConfig::default()
            },
        );
        let a120 = 10.0_f64.powf(12.0 / 20.0);
        let a30 = 10.0_f64.powf(-16.0 / 20.0);
        let acw = 10.0_f64.powf(2.0 / 20.0);
        for (i, &v) in tx_120.iter().enumerate() {
            bb[4000 + i] += v * a120;
        }
        for (i, &v) in tx_30.iter().enumerate() {
            bb[36_000 + i] += v * a30;
        }
        let cw_drift_hz_s = 0.05 / 60.0;
        for (n, x) in bb.iter_mut().enumerate() {
            let t = (n as f64) / fs;
            let ph = TAU * (-12.5 * t + 0.5 * cw_drift_hz_s * t * t);
            *x += Complex64::new(acw * ph.cos(), acw * ph.sin());
        }

        let cfg = OhfdRxConfig {
            tiers: OhfdTier::ALL.to_vec(),
            search_bw_hz: 220.0,
            max_drift_hz_per_min: 3.0,
            enable_sic: true,
            enable_qrm_mitigation: true,
            ..OhfdRxConfig::default()
        };
        let hits = decode_ohfd_baseband(&bb, &cfg);
        assert!(
            hits.iter().any(|d| d.frame == f_120 && d.tier == OhfdTier::Ohfd120),
            "strong OHFD120 must decode untouched by CW exciser"
        );
        assert!(
            hits.iter().any(|d| d.frame == f_30 && d.tier == OhfdTier::Ohfd30),
            "weak OHFD30 must survive both +10 dB CW birdie and +4 dB overlapping OHFD120"
        );
        assert_eq!(hits.len(), 2, "zero false decodes expected");
    }

    #[test]
    fn verify_data_symbols_zscore_is_robust_to_partial_interferers_and_rejects_single_spike_forgery() {
        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 0,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 0,
            payload: OhfdPayload::Beacon {
                caps: 1,
                tag: "Z144".to_owned(),
            },
        };
        let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).unwrap();

        // Build realistic unit-variance Rayleigh noise + moderate signal (Es/N0 = 3)
        let mut seed = 0x2144_2144_u64;
        let mut next_u = || -> f64 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (((seed >> 11) as f64) + 0.5) / ((1u64 << 53) as f64)
        };
        let mut next_cn = || -> Complex64 {
            let u1 = next_u().max(1e-12);
            let u2 = next_u();
            let r = (-u1.ln()).sqrt(); // unit total complex variance: E[|z|^2] = 1
            Complex64::new(r * (TAU * u2).cos(), r * (TAU * u2).sin())
        };
        let mut corrs = [[Complex64::new(0.0, 0.0); 8]; OHFD_TOTAL_SYMBOLS];
        for (k, slot) in corrs.iter_mut().enumerate() {
            for c in slot.iter_mut() {
                *c = next_cn();
            }
            slot[syms[k] as usize] += Complex64::new(3.0_f64.sqrt(), 0.0);
        }
        // Blast 1 of 7 off-tone bins on 25% of symbols with +20 dB spikes: valid decode must pass!
        let mut blasted = corrs;
        for k in (0..OHFD_TOTAL_SYMBOLS).step_by(4) {
            let bad_tone = (syms[k] as usize + 1) % 8;
            blasted[k][bad_tone] = Complex64::new(15.0, 0.0);
        }
        assert!(
            verify_data_symbols_zscore(&frame, OhfdTier::Ohfd30, &blasted, 8.5).is_some(),
            "partial off-tone interferers must not reject a valid CRC-24Q decode"
        );

        // Wrong OSD codeword under a +20 dB unexcised CW carrier on tone 3 (randomly hits ~18/144
        // symbols of `frame`!) MUST be rejected by the symmetric Winsorized z-score.
        let mut cw_only = [[Complex64::new(0.0, 0.0); 8]; OHFD_TOTAL_SYMBOLS];
        for slot in &mut cw_only {
            for c in slot.iter_mut() {
                *c = next_cn();
            }
            slot[3] += Complex64::new(10.0, 0.0); // +20 dB CW carrier on tone 3
        }
        assert!(
            verify_data_symbols_zscore(&frame, OhfdTier::Ohfd30, &cw_only, 6.0).is_none(),
            "+20 dB CW carrier must never forge z144 on a wrong codeword"
        );

        // Wrong codeword under a +20 dB overlapping 8-FSK signal (unrelated frame) MUST be rejected.
        let other = OhfdFrame {
            callsign: "W1AW".to_owned(),
            ssid: 0,
            grid: Some("FN31pr".to_owned()),
            power_dbm: Some(30),
            seq: 5,
            payload: OhfdPayload::Beacon {
                caps: 0,
                tag: "OTHER".to_owned(),
            },
        };
        let other_syms = encode_ohfd_symbols(&other, OhfdTier::Ohfd30).unwrap();
        let mut fsk_only = [[Complex64::new(0.0, 0.0); 8]; OHFD_TOTAL_SYMBOLS];
        for (k, slot) in fsk_only.iter_mut().enumerate() {
            for c in slot.iter_mut() {
                *c = next_cn();
            }
            slot[other_syms[k] as usize] += Complex64::new(10.0, 0.0);
        }
        assert!(
            verify_data_symbols_zscore(&frame, OhfdTier::Ohfd30, &fsk_only, 6.0).is_none(),
            "+20 dB overlapping unrelated 8-FSK burst must never forge z144 on a wrong codeword"
        );

        // Non-finite (NaN) correlations MUST be rejected rather than promoted to `cap`.
        let mut nan_corrs = corrs;
        nan_corrs[7][syms[7] as usize] = Complex64::new(f64::NAN, 0.0);
        assert!(
            verify_data_symbols_zscore(&frame, OhfdTier::Ohfd30, &nan_corrs, 6.0).is_none(),
            "NaN correlation must immediately reject candidate"
        );
    }

    #[test]
    fn osd_winsorized_dep_zscore_blocks_qrm_spike_forgery_and_non_finite_llrs() {
        // Build a valid CRC-24Q + LDPC codeword for a dummy frame (`RGT9IW5P`-style ghost forgery test).
        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 0,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 1,
            payload: OhfdPayload::Beacon {
                caps: 0,
                tag: "SPIKE".to_owned(),
            },
        };
        let info = pack_ohfd_frame(&frame).unwrap();
        let msg = append_ohfd_crc24(&info);
        let cw_bytes = encode_ohfd_ldpc(&msg);
        let mut cw_bits = [0u8; OHFD_CODE_BITS];
        for i in 0..OHFD_CODE_BITS {
            cw_bits[i] = (cw_bytes[i / 8] >> (7 - (i % 8))) & 1;
        }
        let bit_sign = |b: u8| if b == 0 { 1.0 } else { -1.0 };

        // Construct an adversarial QRM-spiked channel LLR vector:
        // - Bits 0..144 (the systematic information bits, full-rank MRIPs) match `cw_bits` at |LLR|=25.0
        //   so they are strictly the 144 MRIPs and Order-0 generates `cw_bits`.
        // - 8 dependent bits (144..152) are blasted by QRM/lightning spikes at |LLR|=20.0 that happen to
        //   agree with `cw_bits` (a 1-in-256 coincidence under unbounded weights).
        // - The remaining 280 dependent bits (152..432) are pure random noise (~50% wrong sign, |LLR| ≈ 0.25).
        // With old unbounded `norm_discrepancy`, `sum_abs_dep ≈ 230` and `d ≈ 35`, so `norm ≈ 0.15 <= 0.30`
        // would falsely ACCEPT this ghost! With Winsorized `w_dep` + `z_dep >= 5.0`, it MUST be rejected.
        let mut seed = 0x80B0_F046_u64;
        let mut next_u = || -> f64 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (((seed >> 11) as f64) + 0.5) / ((1u64 << 53) as f64)
        };
        let mut spiked_llr = [0.0f64; OHFD_CODE_BITS];
        for i in 0..144 {
            spiked_llr[i] = 25.0 * bit_sign(cw_bits[i]);
        }
        for i in 144..152 {
            spiked_llr[i] = 20.0 * bit_sign(cw_bits[i]);
        }
        for i in 152..OHFD_CODE_BITS {
            let mag = 0.15 + 0.20 * next_u();
            let s = if i % 2 == 0 { 1.0 } else { -1.0 };
            spiked_llr[i] = mag * s * bit_sign(cw_bits[i]);
        }
        assert!(
            decode_osd(&spiked_llr, &spiked_llr, 3, 0.30).is_none(),
            "8 QRM spikes on dependent bits must NEVER collapse norm_discrepancy and forge an OSD decode"
        );

        // Non-finite LLR must also be rejected immediately.
        let mut nan_llr = [2.0f64; OHFD_CODE_BITS];
        for i in 0..OHFD_CODE_BITS {
            nan_llr[i] = 2.0 * bit_sign(cw_bits[i]);
        }
        nan_llr[200] = f64::NAN;
        assert!(decode_osd(&nan_llr, &nan_llr, 3, 0.30).is_none());

        // Legitimate noisy codeword (~85% dependent-bit accuracy, ~15% flipped) MUST still decode!
        let mut legit_llr = [0.0f64; OHFD_CODE_BITS];
        for i in 0..OHFD_CODE_BITS {
            let mag = if i < 144 { 3.0 } else { 1.0 + next_u() };
            let flip = i >= 144 && (i % 7 == 0);
            let s = if flip { -1.0 } else { 1.0 };
            legit_llr[i] = mag * s * bit_sign(cw_bits[i]);
        }
        let dec = decode_osd(&legit_llr, &legit_llr, 3, 0.30);
        assert!(
            dec.is_some_and(|(f, _, _)| f.callsign == "NT7S"),
            "legitimate weak codeword with ~14% dependent-bit errors must still pass Winsorized z_dep"
        );
    }

    #[test]
    fn sic_v3b_rescues_weak_signal_under_plus_20db_rayleigh_fading_interferer() {
        // Exercises the fading-adaptive SIC branch (`is_fading == true`, `half_w = 140`) directly
        // on a 0.5 Hz Doppler Rayleigh fading channel (ITU-R F.1487 Moderate).
        let fs = OHFD_BASEBAND_FS_HZ;
        let total = (42.0 * fs) as usize;
        let sigma = (0.5 * fs / 2500.0).sqrt();
        let mut seed = 0xFA0E_51C3_u64;
        let mut next_u = || -> f64 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (((seed >> 11) as f64) + 0.5) / ((1u64 << 53) as f64)
        };
        let mut next_gauss = || -> f64 {
            let u1 = next_u().max(1e-12);
            let u2 = next_u();
            (-2.0 * u1.ln()).sqrt() * (TAU * u2).cos()
        };
        let mut bb: Vec<Complex64> = (0..total)
            .map(|_| Complex64::new(sigma * next_gauss(), sigma * next_gauss()))
            .collect();

        let apply_fade = |sig: &[Complex64], fade_seed: &mut u64| -> Vec<Complex64> {
            let mut next_r = || -> f64 {
                *fade_seed = fade_seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (((*fade_seed >> 11) as f64) + 0.5) / ((1u64 << 53) as f64)
            };
            let m = 24usize;
            let sigma_f = 0.25; // f_d = 2 * sigma_f = 0.5 Hz
            let freqs: Vec<f64> = (0..m)
                .map(|_| {
                    let u1 = next_r().max(1e-12);
                    let u2 = next_r();
                    sigma_f * (-2.0 * u1.ln()).sqrt() * (TAU * u2).cos()
                })
                .collect();
            let phases: Vec<f64> = (0..m).map(|_| TAU * next_r()).collect();
            let norm = 1.0 / (m as f64).sqrt();
            sig.iter()
                .enumerate()
                .map(|(n, &x)| {
                    let t = (n as f64) / fs;
                    let mut h = Complex64::new(0.0, 0.0);
                    for i in 0..m {
                        let ph = phases[i] + TAU * freqs[i] * t;
                        h += Complex64::new(ph.cos(), ph.sin());
                    }
                    x * (h * norm)
                })
                .collect()
        };

        let f_v = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 0,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 1,
            payload: OhfdPayload::Beacon {
                caps: 1,
                tag: "FADEV".to_owned(),
            },
        };
        let f_i = OhfdFrame {
            callsign: "K7FADE".to_owned(),
            ssid: 0,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(37),
            seq: 2,
            payload: OhfdPayload::Beacon {
                caps: 2,
                tag: "FADEI".to_owned(),
            },
        };
        let tx_v = modulate_ohfd_complex(
            &encode_ohfd_symbols(&f_v, OhfdTier::Ohfd30).unwrap(),
            OhfdTier::Ohfd30,
            &OhfdModConfig {
                fs_hz: fs,
                carrier_hz: -25.0,
                gfsk_bt: Some(1.0),
                ..OhfdModConfig::default()
            },
        );
        let tx_i = modulate_ohfd_complex(
            &encode_ohfd_symbols(&f_i, OhfdTier::Ohfd30).unwrap(),
            OhfdTier::Ohfd30,
            &OhfdModConfig {
                fs_hz: fs,
                carrier_hz: -23.0,
                gfsk_bt: Some(1.0),
                ..OhfdModConfig::default()
            },
        );
        let mut s_fade = 0x1111_2222_u64;
        let faded_v = apply_fade(&tx_v, &mut s_fade);
        let faded_i = apply_fade(&tx_i, &mut s_fade);
        let av = 10.0_f64.powf(-14.0 / 20.0);
        let ai = 10.0_f64.powf(6.0 / 20.0); // +20 dB fading interferer directly on top!
        for (k, &v) in faded_v.iter().enumerate() {
            bb[4_800 + k] += v * av;
        }
        for (k, &v) in faded_i.iter().enumerate() {
            bb[5_600 + k] += v * ai;
        }

        let cfg_no_sic = OhfdRxConfig {
            tiers: vec![OhfdTier::Ohfd30],
            search_bw_hz: 220.0,
            enable_sic: false,
            enable_qrm_mitigation: true,
            ..OhfdRxConfig::default()
        };
        assert!(
            !decode_ohfd_baseband(&bb, &cfg_no_sic)
                .iter()
                .any(|d| d.frame == f_v),
            "fading victim must fail without SIC under +20 dB fading interferer"
        );

        let cfg_sic = OhfdRxConfig {
            tiers: vec![OhfdTier::Ohfd30],
            search_bw_hz: 220.0,
            enable_sic: true,
            enable_qrm_mitigation: true,
            ..OhfdRxConfig::default()
        };
        let hits = decode_ohfd_baseband(&bb, &cfg_sic);
        assert!(
            hits.iter().any(|d| d.frame == f_i),
            "strong fading interferer must decode"
        );
        assert!(
            hits.iter().any(|d| d.frame == f_v),
            "fading-adaptive SIC must rescue weak fading victim under +20 dB fading interferer"
        );
        assert_eq!(hits.len(), 2, "zero false decodes expected");
    }

    #[test]
    fn sic_v3b_decodes_crowded_12_signal_mixed_tier_subband_with_zero_false_decodes() {
        let fs = OHFD_BASEBAND_FS_HZ;
        let total = (130.0 * fs) as usize;
        let sigma = (0.5 * fs / 2500.0).sqrt();
        let mut seed = 0xC40D_1212_u64;
        let mut next_f = || -> f64 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 11) as f64) / ((1u64 << 53) as f64)
        };
        let mut bb: Vec<Complex64> = (0..total)
            .map(|_| {
                let u1 = next_f().max(1e-12);
                let u2 = next_f();
                let r = (-2.0 * u1.ln()).sqrt() * sigma;
                Complex64::new(r * (TAU * u2).cos(), r * (TAU * u2).sin())
            })
            .collect();

        // 12 overlapping signals (4 OHFD30 + 4 OHFD60 + 4 OHFD120) inside 200 Hz with wide near-far spread
        let specs: &[(OhfdTier, &str, f64, f64, f64)] = &[
            (OhfdTier::Ohfd30, "K7AAA", 1.0, -75.0, 5.0),
            (OhfdTier::Ohfd30, "W7BBB", -15.0, -68.0, 8.0),
            (OhfdTier::Ohfd30, "N7CCC", -2.0, -10.0, 42.0),
            (OhfdTier::Ohfd30, "VE7DDD", -16.0, -4.0, 46.0),
            (OhfdTier::Ohfd60, "AA7EEE", -3.0, -55.0, 10.0),
            (OhfdTier::Ohfd60, "DL1FFF", -19.0, -48.0, 16.0),
            (OhfdTier::Ohfd60, "G3GGG", -5.0, 20.0, 52.0),
            (OhfdTier::Ohfd60, "JA1HHH", -20.0, 28.0, 58.0),
            (OhfdTier::Ohfd120, "VK2III", -8.0, -60.0, 4.0),
            (OhfdTier::Ohfd120, "ZL2JJJ", -24.0, -56.0, 8.0),
            (OhfdTier::Ohfd120, "OH2KKK", -10.0, 15.0, 6.0),
            (OhfdTier::Ohfd120, "SM7LLL", -24.0, 20.0, 10.0),
        ];

        let mut expected = Vec::new();
        for (i, &(tier, call, snr_db, f0_hz, t0_sec)) in specs.iter().enumerate() {
            let frame = OhfdFrame {
                callsign: call.to_owned(),
                ssid: 0,
                grid: Some("CN85kc".to_owned()),
                power_dbm: Some(10),
                seq: (i % 8) as u8,
                payload: OhfdPayload::Beacon {
                    caps: 1,
                    tag: format!("C{:02}", i),
                },
            };
            let tx = modulate_ohfd_complex(
                &encode_ohfd_symbols(&frame, tier).unwrap(),
                tier,
                &OhfdModConfig {
                    fs_hz: fs,
                    carrier_hz: f0_hz,
                    gfsk_bt: Some(1.0),
                    freq_quant_hz: Some(0.01),
                    drift_hz_per_min: if i % 2 == 0 { 0.4 } else { -0.4 },
                    edge_ramp_ms: 10.0,
                },
            );
            let amp = 10.0_f64.powf(snr_db / 20.0);
            let s0 = (t0_sec * fs) as usize;
            for (k, &v) in tx.iter().enumerate() {
                bb[s0 + k] += v * amp;
            }
            expected.push((tier, frame));
        }

        let cfg = OhfdRxConfig {
            tiers: OhfdTier::ALL.to_vec(),
            search_bw_hz: 220.0,
            max_drift_hz_per_min: 3.0,
            enable_sic: true,
            enable_qrm_mitigation: true,
            ..OhfdRxConfig::default()
        };
        let hits = decode_ohfd_baseband(&bb, &cfg);
        let matched = expected
            .iter()
            .filter(|(t, f)| hits.iter().any(|h| h.tier == *t && h.frame == *f))
            .count();
        let false_hits = hits
            .iter()
            .filter(|h| !expected.iter().any(|(t, f)| h.tier == *t && h.frame == *f))
            .count();
        assert_eq!(false_hits, 0, "crowded 12-signal band must have zero false decodes");
        assert!(
            matched >= 11,
            "expected >= 11/12 crowded mixed-tier decodes with SIC v3b, got {matched}/12"
        );
    }

    #[test]
    fn cw_exciser_closes_slow_drift_0p020_hz_min_hole_across_118_to_130s_and_decodes_weak_ohfd30() {
        let fs = OHFD_BASEBAND_FS_HZ;
        let sigma = (0.5 * fs / 2500.0).sqrt();
        let make_awgn = |n_tot: usize, mut seed: u64| -> Vec<Complex64> {
            (0..n_tot)
                .map(|_| {
                    seed = seed
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let u1 = (((seed >> 11) as f64) / ((1u64 << 53) as f64)).max(1e-12);
                    seed = seed
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let u2 = ((seed >> 11) as f64) / ((1u64 << 53) as f64);
                    let r = (-2.0 * u1.ln()).sqrt() * sigma;
                    Complex64::new(r * (TAU * u2).cos(), r * (TAU * u2).sin())
                })
                .collect()
        };
        let mut planner = FftPlanner::<f64>::new();

        // 1) Cancellation check across live OhfdService scan lengths (118, 120, 122, 125, 130 s)
        //    for +12 dB CW at 12.5 Hz drifting at 0.020 Hz/min, plus off-bin stationary 12.54 Hz.
        let cw_cases: &[(&str, usize, f64, f64, f64)] = &[
            ("118s 0.020 Hz/min", 118, 12.5, 0.020, 30.0),
            ("120s 0.020 Hz/min", 120, 12.5, 0.020, 30.0),
            ("122s 0.020 Hz/min", 122, 12.5, 0.020, 30.0),
            ("125s 0.020 Hz/min", 125, 12.5, 0.020, 30.0),
            ("130s 0.020 Hz/min", 130, 12.5, 0.020, 30.0),
            ("130s off-bin stationary", 130, 12.54, 0.0, 30.0),
        ];
        let acw_12 = 10.0_f64.powf(12.0 / 20.0);
        for &(label, dur_s, f_hz, drift_hz_min, min_cancel_db) in cw_cases {
            let n_tot = dur_s * (fs as usize);
            let mut bb = make_awgn(n_tot, 0xC0DC);
            let noise_only = bb.clone();
            let d_hz_s = drift_hz_min / 60.0;
            for (n, x) in bb.iter_mut().enumerate() {
                let t = (n as f64) / fs;
                let ph = TAU * (f_hz * t + 0.5 * d_hz_s * t * t);
                *x += Complex64::new(acw_12 * ph.cos(), acw_12 * ph.sin());
            }
            let cleaned = excise_persistent_cw_tones(&bb, &mut planner);
            let cw_energy: f64 = bb
                .iter()
                .zip(&noise_only)
                .map(|(&a, &b)| (a - b).norm_sqr())
                .sum();
            let resid_energy: f64 = cleaned
                .iter()
                .zip(&noise_only)
                .map(|(&a, &b)| (a - b).norm_sqr())
                .sum();
            let cancel_db = 10.0 * (cw_energy / resid_energy.max(1e-18)).log10();
            assert!(
                cancel_db >= min_cancel_db,
                "{label}: expected >= {min_cancel_db:.1} dB CW cancellation, got {cancel_db:.2} dB"
            );
        }

        // 2) End-to-end weak OHFD30 (-18 dB) under +6 dB 0.020 Hz/min CW sitting right on a burst
        //    tone on a 122 s buffer must decode 5/5 seeds.
        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 0,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 3,
            payload: OhfdPayload::Beacon {
                caps: 1,
                tag: "SLOWC".to_owned(),
            },
        };
        let tx = modulate_ohfd_complex(
            &encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).unwrap(),
            OhfdTier::Ohfd30,
            &OhfdModConfig {
                fs_hz: fs,
                carrier_hz: 0.0, // tones at 0, 6.25, 12.5, 18.75, ... Hz
                gfsk_bt: Some(1.0),
                ..OhfdModConfig::default()
            },
        );
        let a_sig = 10.0_f64.powf(-18.0 / 20.0);
        let a_cw = 10.0_f64.powf(6.0 / 20.0);
        let d_hz_s = 0.020 / 60.0;
        let cfg = OhfdRxConfig {
            tiers: vec![OhfdTier::Ohfd30],
            search_bw_hz: 220.0,
            max_drift_hz_per_min: 3.0,
            enable_sic: true,
            enable_qrm_mitigation: true,
            ..OhfdRxConfig::default()
        };
        for seed in [0xC0DC_u64, 0xC0DD, 0xC0DE, 0xC0DF, 0xC0E0] {
            let mut bb = make_awgn(122 * (fs as usize), seed);
            for (i, &v) in tx.iter().enumerate() {
                bb[24_000 + i] += v * a_sig;
            }
            for (n, x) in bb.iter_mut().enumerate() {
                let t = (n as f64) / fs;
                let ph = TAU * (12.5 * t + 0.5 * d_hz_s * t * t);
                *x += Complex64::new(a_cw * ph.cos(), a_cw * ph.sin());
            }
            let hits = decode_ohfd_baseband(&bb, &cfg);
            assert!(
                hits.iter().any(|h| h.frame == frame && h.tier == OhfdTier::Ohfd30),
                "seed {seed:#x}: -18 dB OHFD30 must decode under +6 dB 0.020 Hz/min CW on 122 s buffer"
            );
        }
    }

    #[test]
    fn pass5_collision_gate_skips_pure_noise_and_triggers_on_real_collisions() {
        let mut seed = 0x5555_1234_u64;
        let mut next_u = || -> f64 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (((seed >> 11) as f64) + 0.5) / ((1u64 << 53) as f64)
        };
        let mut next_cn = || -> Complex64 {
            let u1 = next_u().max(1e-12);
            let u2 = next_u();
            let r = (-u1.ln()).sqrt(); // E[|z|^2] = 1.0
            Complex64::new(r * (TAU * u2).cos(), r * (TAU * u2).sin())
        };

        // 1) Pure Gaussian noise candidates (typical Costas noise peak: sig_pow ~ 0.8 * noise_var)
        //    must NOT trip the Pass 5 collision gate.
        let mut false_triggers = 0usize;
        for _ in 0..200 {
            let mut corrs = [[Complex64::new(0.0, 0.0); 8]; OHFD_DATA_SYMBOLS];
            for slot in &mut corrs {
                for c in slot.iter_mut() {
                    *c = next_cn();
                }
            }
            if pass5_collision_detected(&corrs, 0.8, 1.0) {
                false_triggers += 1;
            }
        }
        assert_eq!(
            false_triggers, 0,
            "Pass 5 collision gate must not fire on ordinary pure-noise candidates"
        );

        // 2) Single severe interference spike (+20 dB) MUST trigger Pass 5.
        let mut spike_corrs = [[Complex64::new(0.0, 0.0); 8]; OHFD_DATA_SYMBOLS];
        for slot in &mut spike_corrs {
            for c in slot.iter_mut() {
                *c = next_cn();
            }
            slot[0] += Complex64::new(2.0, 0.0);
        }
        spike_corrs[42][3] += Complex64::new(10.0, 0.0);
        assert!(
            pass5_collision_detected(&spike_corrs, 4.0, 1.0),
            "severe interference spike must trigger Pass 5"
        );

        // 3) Equal-power overlapping peer hitting 24 symbols (~17% of frame) MUST trigger Pass 5.
        let mut peer_corrs = [[Complex64::new(0.0, 0.0); 8]; OHFD_DATA_SYMBOLS];
        for (k, slot) in peer_corrs.iter_mut().enumerate() {
            for c in slot.iter_mut() {
                *c = next_cn();
            }
            slot[0] += Complex64::new(3.0, 0.0); // Es/N0 = 9
            if k < 24 {
                slot[4] += Complex64::new(3.0, 0.0); // equal-power peer on off-tone 4
            }
        }
        assert!(
            pass5_collision_detected(&peer_corrs, 9.0, 1.0),
            "multi-symbol equal-power collision must trigger Pass 5"
        );
    }
}
