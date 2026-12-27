//! Frozen Layer 1 Wire v2 (`0x42`) static FEC/HARQ tables, gear specs, and closed-form sequences.
//!
//! Direct bit-exact port of `sim/open_hf_sim/l1_tables.py` and `sim/open_hf_sim/waveforms/uw_sc_fde.py`.

use num_complex::Complex64;
use ohf_proto::GearId;
use std::f64::consts::PI;

pub const L1_WIRE_VERSION: u8 = 2;
pub const L1_HEADER_MAGIC_NIBBLE: u8 = 0x40;
pub const L1_HEADER_MAGIC_VER: u8 = L1_HEADER_MAGIC_NIBBLE | (L1_WIRE_VERSION & 0x0F); // 0x42
pub const L1_HEADER_BYTES: usize = 18;

pub const QC_LDPC_Z: usize = 24;
pub const QC_LDPC_N: usize = 576;
pub const IR_EXT_MB: usize = 12;
pub const IR_EXT_BITS: usize = IR_EXT_MB * QC_LDPC_Z; // 288

pub const INTERLEAVER_TAG_HEADER: usize = 0;
pub const INTERLEAVER_MULTIPLIERS: [usize; 5] = [383, 383, 293, 417, 239];

pub const WIDE_PREAMBLE_LEN: usize = 256;
pub const NARROW_PREAMBLE_LEN: usize = 256;
pub const WIDE_PREAMBLE_LFSR_POLY: u16 = 0x11D;
pub const WIDE_PREAMBLE_LFSR_INIT: u8 = 0xA5;
pub const NARROW_PREAMBLE_LFSR_POLY: u16 = 0x171;
pub const NARROW_PREAMBLE_LFSR_INIT: u8 = 0x5A;

pub const FILLER_LFSR_INIT_BASE: u16 = 0x4A80;
pub const FILLER_LFSR_RV_XOR: u16 = 0x1357;

pub const RRC_SPAN_SYM: usize = 24;
pub const ZC_ROOT: usize = 5;

/// Canonical supported QC-LDPC code rates for open-hf-2800.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodeRate {
    R1_4,
    R1_3,
    R1_2,
    R2_3,
    R3_4,
    R5_6,
}

impl CodeRate {
    pub const ALL: [CodeRate; 6] = [
        Self::R1_4,
        Self::R1_3,
        Self::R1_2,
        Self::R2_3,
        Self::R3_4,
        Self::R5_6,
    ];

    pub const HARQ_RATES: [CodeRate; 5] = [
        Self::R1_3,
        Self::R1_2,
        Self::R2_3,
        Self::R3_4,
        Self::R5_6,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::R1_4 => "1/4",
            Self::R1_3 => "1/3",
            Self::R1_2 => "1/2",
            Self::R2_3 => "2/3",
            Self::R3_4 => "3/4",
            Self::R5_6 => "5/6",
        }
    }

    pub fn from_label(s: &str) -> Option<Self> {
        match s.trim() {
            "1/4" => Some(Self::R1_4),
            "1/3" => Some(Self::R1_3),
            "1/2" => Some(Self::R1_2),
            "2/3" => Some(Self::R2_3),
            "3/4" => Some(Self::R3_4),
            "5/6" => Some(Self::R5_6),
            _ => None,
        }
    }

    pub fn k_b(self) -> usize {
        match self {
            Self::R1_4 => 6,
            Self::R1_3 => 8,
            Self::R1_2 => 12,
            Self::R2_3 => 16,
            Self::R3_4 => 18,
            Self::R5_6 => 20,
        }
    }

    pub fn m_b(self) -> usize {
        24 - self.k_b()
    }

    pub fn k_bits(self) -> usize {
        self.k_b() * QC_LDPC_Z
    }

    pub fn m_bits(self) -> usize {
        self.m_b() * QC_LDPC_Z
    }

    pub fn rate_f64(self) -> f64 {
        self.k_bits() as f64 / QC_LDPC_N as f64
    }

    /// Return flattened systematic base matrix H_d (row-major `m_b x k_b`, `-1` = zero block).
    pub fn base_hd(self) -> &'static [i8] {
        match self {
            Self::R1_4 => &BASE_HD_1_4,
            Self::R1_3 => &BASE_HD_1_3,
            Self::R1_2 => &BASE_HD_1_2,
            Self::R2_3 => &BASE_HD_2_3,
            Self::R3_4 => &BASE_HD_3_4,
            Self::R5_6 => &BASE_HD_5_6,
        }
    }

    /// Return `(H_ext1, H_ext2)` flattened `12 x k_b` matrices for Type-II IR-HARQ (`R1/3`..`R5/6`).
    pub fn harq_ext_matrices(self) -> Option<(&'static [i8], &'static [i8])> {
        match self {
            Self::R1_4 => None,
            Self::R1_3 => Some((&HARQ_EXT1_1_3, &HARQ_EXT2_1_3)),
            Self::R1_2 => Some((&HARQ_EXT1_1_2, &HARQ_EXT2_1_2)),
            Self::R2_3 => Some((&HARQ_EXT1_2_3, &HARQ_EXT2_2_3)),
            Self::R3_4 => Some((&HARQ_EXT1_3_4, &HARQ_EXT2_3_4)),
            Self::R5_6 => Some((&HARQ_EXT1_5_6, &HARQ_EXT2_5_6)),
        }
    }
}

/// Supported operational constellations for open-hf-2800 L1 v2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConstellationId {
    Pi2Bpsk,
    Qpsk,
    Psk8,
    Apsk16,
    Apsk32,
    Apsk64,
    Apsk128,
}

impl ConstellationId {
    pub const ALL: [ConstellationId; 7] = [
        Self::Pi2Bpsk,
        Self::Qpsk,
        Self::Psk8,
        Self::Apsk16,
        Self::Apsk32,
        Self::Apsk64,
        Self::Apsk128,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Pi2Bpsk => "pi2_bpsk",
            Self::Qpsk => "qpsk",
            Self::Psk8 => "8psk",
            Self::Apsk16 => "16apsk",
            Self::Apsk32 => "32apsk",
            Self::Apsk64 => "64apsk",
            Self::Apsk128 => "128apsk",
        }
    }

    pub fn bits_per_symbol(self) -> usize {
        match self {
            Self::Pi2Bpsk => 1,
            Self::Qpsk => 2,
            Self::Psk8 => 3,
            Self::Apsk16 => 4,
            Self::Apsk32 => 5,
            Self::Apsk64 => 6,
            Self::Apsk128 => 7,
        }
    }
}

/// Complete physical-layer specification for one operational gear (`G0`..`G7`, `N1`..`N3`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GearSpec {
    pub gear_id: GearId,
    pub label: &'static str,
    pub modulation: ConstellationId,
    pub code_rate: CodeRate,
    pub narrow_mode: bool,
}

pub fn gear_spec(gear: GearId) -> GearSpec {
    match gear {
        GearId::G0 => GearSpec {
            gear_id: GearId::G0,
            label: "Narrow 400Bd pi/2-BPSK R1/3",
            modulation: ConstellationId::Pi2Bpsk,
            code_rate: CodeRate::R1_3,
            narrow_mode: true,
        },
        GearId::G1 => GearSpec {
            gear_id: GearId::G1,
            label: "Wide 2400Bd pi/2-BPSK R1/3",
            modulation: ConstellationId::Pi2Bpsk,
            code_rate: CodeRate::R1_3,
            narrow_mode: false,
        },
        GearId::G1H => GearSpec {
            gear_id: GearId::G1H,
            label: "Wide 2400Bd QPSK R1/3",
            modulation: ConstellationId::Qpsk,
            code_rate: CodeRate::R1_3,
            narrow_mode: false,
        },
        GearId::G2 => GearSpec {
            gear_id: GearId::G2,
            label: "Wide 2400Bd QPSK R1/2",
            modulation: ConstellationId::Qpsk,
            code_rate: CodeRate::R1_2,
            narrow_mode: false,
        },
        GearId::G3 => GearSpec {
            gear_id: GearId::G3,
            label: "Wide 2400Bd 8-PSK R2/3",
            modulation: ConstellationId::Psk8,
            code_rate: CodeRate::R2_3,
            narrow_mode: false,
        },
        GearId::G4 => GearSpec {
            gear_id: GearId::G4,
            label: "Wide 2400Bd 16-APSK R3/4",
            modulation: ConstellationId::Apsk16,
            code_rate: CodeRate::R3_4,
            narrow_mode: false,
        },
        GearId::G5 => GearSpec {
            gear_id: GearId::G5,
            label: "Wide 2400Bd 32-APSK R3/4",
            modulation: ConstellationId::Apsk32,
            code_rate: CodeRate::R3_4,
            narrow_mode: false,
        },
        GearId::G6 => GearSpec {
            gear_id: GearId::G6,
            label: "Wide 2400Bd 64-APSK R5/6",
            modulation: ConstellationId::Apsk64,
            code_rate: CodeRate::R5_6,
            narrow_mode: false,
        },
        GearId::G7 => GearSpec {
            gear_id: GearId::G7,
            label: "Wide 2400Bd 128-APSK R5/6",
            modulation: ConstellationId::Apsk128,
            code_rate: CodeRate::R5_6,
            narrow_mode: false,
        },
        GearId::N0 => GearSpec {
            gear_id: GearId::N0,
            label: "Narrow 400Bd QPSK R1/3 (32/16)",
            modulation: ConstellationId::Qpsk,
            code_rate: CodeRate::R1_3,
            narrow_mode: true,
        },
        GearId::N1 => GearSpec {
            gear_id: GearId::N1,
            label: "Narrow 400Bd QPSK R1/2",
            modulation: ConstellationId::Qpsk,
            code_rate: CodeRate::R1_2,
            narrow_mode: true,
        },
        GearId::N1H => GearSpec {
            gear_id: GearId::N1H,
            label: "Narrow 400Bd QPSK R3/4 (48/16)",
            modulation: ConstellationId::Qpsk,
            code_rate: CodeRate::R3_4,
            narrow_mode: true,
        },
        GearId::N2 => GearSpec {
            gear_id: GearId::N2,
            label: "Narrow 400Bd 8-PSK R2/3",
            modulation: ConstellationId::Psk8,
            code_rate: CodeRate::R2_3,
            narrow_mode: true,
        },
        GearId::N2H => GearSpec {
            gear_id: GearId::N2H,
            label: "Narrow 400Bd 16-APSK R2/3 (40/16)",
            modulation: ConstellationId::Apsk16,
            code_rate: CodeRate::R2_3,
            narrow_mode: true,
        },
        GearId::N3 => GearSpec {
            gear_id: GearId::N3,
            label: "Narrow 400Bd 16-APSK R3/4",
            modulation: ConstellationId::Apsk16,
            code_rate: CodeRate::R3_4,
            narrow_mode: true,
        },
        GearId::N4 => GearSpec {
            gear_id: GearId::N4,
            label: "Narrow 400Bd 32-APSK R2/3 (48/16)",
            modulation: ConstellationId::Apsk32,
            code_rate: CodeRate::R2_3,
            narrow_mode: true,
        },
        GearId::N5 => GearSpec {
            gear_id: GearId::N5,
            label: "Narrow 400Bd 64-APSK R5/6 (48/16)",
            modulation: ConstellationId::Apsk64,
            code_rate: CodeRate::R5_6,
            narrow_mode: true,
        },
    }
}

/// Wide vs. Narrow framing geometry at 19.2 kHz complex baseband (`BenchModem._mode_geom`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModeGeom {
    pub narrow_mode: bool,
    pub baud: f64,
    pub alpha: f64,
    pub sps: usize,
    pub n_data: usize,
    pub n_uw: usize,
    pub hdr_blocks: usize,
    pub l_pre: usize,
    pub l_post: usize,
}

impl ModeGeom {
    pub fn n_block(self) -> usize {
        self.n_data + self.n_uw
    }
}

pub fn mode_geom(narrow_mode: bool) -> ModeGeom {
    if narrow_mode {
        ModeGeom {
            narrow_mode: true,
            baud: 400.0,
            alpha: 0.18,
            sps: 48,
            n_data: 24,
            n_uw: 16,
            hdr_blocks: 24,
            l_pre: 2,
            l_post: 3,
        }
    } else {
        ModeGeom {
            narrow_mode: false,
            baud: 2400.0,
            alpha: 0.15,
            sps: 8,
            n_data: 96,
            n_uw: 32,
            hdr_blocks: 6,
            l_pre: 3,
            l_post: 11,
        }
    }
}

/// Payload block geometry for a given operational gear.
///
/// The burst header always uses [`mode_geom(narrow)`] (`24/16` narrow, `96/32` wide) so blind
/// header acquisition is uniform across all gears. Phase B narrow gears expand `n_data` (keeping
/// the rock-solid 16-symbol Zadoff-Chu UW) for higher data duty cycle: `N0` uses `32/16` (66.7%,
/// 267 sym/s), `N2H` uses `40/16` (71.4%, 286 sym/s), and `N1H`/`N4`/`N5` use `48/16` (75.0%,
/// 300 sym/s — matching wide mode's 75% efficiency).
pub fn payload_geom(gear: GearId) -> ModeGeom {
    let spec = gear_spec(gear);
    let mut g = mode_geom(spec.narrow_mode);
    match gear {
        GearId::N0 => g.n_data = 32,
        GearId::N2H => g.n_data = 40,
        GearId::N1H | GearId::N4 | GearId::N5 => g.n_data = 48,
        _ => {}
    }
    g
}

/// Interleaver tag for RV (`0..=3`): `0` = header, `1..=4` = RV0..RV3.
#[inline]
pub fn interleaver_tag_for_rv(rv: u8) -> usize {
    ((rv & 0x03) as usize) + 1
}

fn gcd_usize(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// Exact closed-form integer coprime affine interleaver `(perm, inv_perm)` (zero RNG).
pub fn closed_form_interleaver(n_bits: usize, tag: usize) -> (Vec<usize>, Vec<usize>) {
    if n_bits == 0 {
        return (Vec::new(), Vec::new());
    }
    let mult = INTERLEAVER_MULTIPLIERS[tag % INTERLEAVER_MULTIPLIERS.len()];
    let mut stride = ((n_bits * mult) / 1000).max(1);
    while gcd_usize(stride, n_bits) != 1 {
        stride += 1;
    }
    let offset = (n_bits * tag * 73) / 256;
    let mut perm = vec![0usize; n_bits];
    let mut inv = vec![0usize; n_bits];
    for (i, perm_slot) in perm.iter_mut().enumerate().take(n_bits) {
        let p = (stride * i + offset) % n_bits;
        *perm_slot = p;
        inv[p] = i;
    }
    (perm, inv)
}

/// Deterministic padding filler bits via 15-bit Fibonacci LFSR (`x^15 + x^14 + 1`).
pub fn lfsr_filler_bits(n_bits: usize, rv: u8) -> Vec<u8> {
    if n_bits == 0 {
        return Vec::new();
    }
    let mut state = (FILLER_LFSR_INIT_BASE ^ (((rv & 0x03) as u16) * FILLER_LFSR_RV_XOR)) & 0x7FFF;
    if state == 0 {
        state = FILLER_LFSR_INIT_BASE;
    }
    let mut out = Vec::with_capacity(n_bits);
    for _ in 0..n_bits {
        let bit = (((state >> 14) ^ (state >> 13)) & 1) as u8;
        out.push(bit);
        state = ((state << 1) | (bit as u16)) & 0x7FFF;
    }
    out
}

/// Closed-form 256-symbol constant-modulus pi/2-BPSK LFSR m-sequence thumbtack preamble.
pub fn lfsr_preamble_symbols(narrow_mode: bool) -> Vec<Complex64> {
    let length = if narrow_mode {
        NARROW_PREAMBLE_LEN
    } else {
        WIDE_PREAMBLE_LEN
    };
    let mask = if narrow_mode {
        (NARROW_PREAMBLE_LFSR_POLY & 0xFF) as u8
    } else {
        (WIDE_PREAMBLE_LFSR_POLY & 0xFF) as u8
    };
    let mut reg = if narrow_mode {
        NARROW_PREAMBLE_LFSR_INIT
    } else {
        WIDE_PREAMBLE_LFSR_INIT
    };
    const ROT: [Complex64; 4] = [
        Complex64::new(1.0, 0.0),
        Complex64::new(0.0, 1.0),
        Complex64::new(-1.0, 0.0),
        Complex64::new(0.0, -1.0),
    ];
    let mut out = Vec::with_capacity(length);
    for i in 0..length {
        let bit = (reg & 1) as f64;
        let fb = ((reg & mask).count_ones() & 1) as u8;
        reg = (reg >> 1) | (fb << 7);
        let bpsk = 1.0 - 2.0 * bit;
        out.push(ROT[i & 3] * bpsk);
    }
    out
}

/// Unit-amplitude CAZAC Zadoff-Chu sequence of even or odd length.
pub fn zadoff_chu_sequence(length: usize, root: usize) -> Vec<Complex64> {
    let len_f = length as f64;
    let r_f = root as f64;
    let mut out = Vec::with_capacity(length);
    for n in 0..length {
        let nf = n as f64;
        let phase = if length.is_multiple_of(2) {
            -PI * r_f * (nf * nf) / len_f
        } else {
            -PI * r_f * nf * (nf + 1.0) / len_f
        };
        out.push(Complex64::new(phase.cos(), phase.sin()));
    }
    out
}

// ============================================================================
// Frozen girth >= 6 QC-LDPC systematic base matrices H_d (m_b x k_b, Z=24)
// ============================================================================

#[rustfmt::skip]
const BASE_HD_1_4: [i8; 18 * 6] = [
    10, -1, -1, -1, -1, -1,
    -1, -1, -1, -1, 22, 19,
    -1, -1, -1, 16, -1, -1,
    -1, -1, 16, -1, -1, -1,
    -1, -1, -1,  1, -1, -1,
    12, -1, -1, -1, -1, 19,
    -1,  2, -1, -1, -1, -1,
    -1, 11, -1, -1, -1,  9,
    -1,  1, -1, -1, -1, -1,
    -1, -1, -1, -1, -1, -1,
    -1, -1, -1, -1,  3, -1,
    -1, -1,  9, -1,  5, -1,
    21, -1, -1, -1, -1, -1,
    -1, 16, -1, -1, -1, -1,
    -1, -1, -1, 13, -1, -1,
     0, -1, -1, -1, -1, -1,
    -1, -1, 21, -1, -1, -1,
    -1, -1,  6, -1, -1, -1,
];

#[rustfmt::skip]
const BASE_HD_1_3: [i8; 16 * 8] = [
    -1, 10, -1, -1, 18, -1, -1, -1,
    -1,  7, -1, -1, -1, -1,  8, -1,
    -1, -1,  2, -1, -1, 12, -1, -1,
    -1, 19, -1, -1, 18, -1, -1, -1,
     3, -1, -1, -1, -1, 23, -1, -1,
    -1, -1,  9, -1, -1, -1, 20, -1,
    -1, -1, 14, 18, -1, -1, -1, -1,
    -1, -1,  0, -1, -1, 14, -1, -1,
    -1, -1, -1,  0, -1, -1, -1, -1,
    -1, -1, 19, -1, -1, -1, -1, 18,
    -1,  5, -1, -1,  9, -1, -1, -1,
    23, -1, -1, -1, -1,  4, -1,  5,
     5, -1, -1, 11, -1, -1, -1, 19,
    10, -1, -1, -1, 18, -1, -1, -1,
    -1, 12, -1, 23, -1, -1, -1, -1,
     9, -1, -1, -1, -1, -1, 19, -1,
];

#[rustfmt::skip]
const BASE_HD_1_2: [i8; 12 * 12] = [
    15, -1, -1, -1, 22, -1, -1, -1,  3, -1, -1, -1,
    -1, 22, -1, -1, -1,  9, 15, -1, -1, -1, -1, -1,
     3, -1, -1, -1, 15, 22, -1, -1, -1, 23, -1, -1,
    -1, 12, -1, -1, -1,  0, -1, 19, -1, -1, -1, -1,
    -1, 13, -1, -1, -1,  7, -1, -1, -1,  2, -1, 15,
    -1, -1,  6, 16, -1, -1, 10, -1, -1, -1, 17, -1,
    -1, -1, -1, -1, 15, -1, -1, -1,  1, -1, -1, -1,
    10, -1, -1, 23, -1, -1, -1, -1,  2, -1, 12, -1,
    -1, -1,  6, -1, 16, -1, -1, -1, -1, 11, -1, -1,
    -1,  8, 15, -1, -1, -1, -1, 22, -1, -1,  0, -1,
    -1, -1, 23, 14, -1, -1, -1,  2, -1, -1, -1, 13,
     7, -1, -1, 19, -1, -1,  8, -1, -1, -1, -1,  6,
];

#[rustfmt::skip]
const BASE_HD_2_3: [i8; 8 * 16] = [
    18, -1, 22, -1, -1, -1,  0, 10, -1, 12, -1, -1, -1, -1,  6,  6,
    -1, 15, -1, 16, 10, -1, -1,  5, -1, -1, 23, 12, -1, -1, -1, -1,
    -1,  4, 17, -1,  4, -1,  9, -1, -1,  6, -1, -1, 23, -1, 16, -1,
    -1,  7, -1, 22, 20, -1,  4, -1, -1, -1, -1, 15, -1,  7, -1, 20,
    -1, -1, -1,  5, -1,  5, -1,  1, -1,  1, -1, -1, -1,  5, -1, -1,
     3, -1,  9,  9, -1, -1, -1, -1,  3, -1, -1,  9, 21, -1, -1, -1,
    18, -1, 19, -1, -1, 14, -1, -1, 14, -1, 10, -1,  6, -1, -1,  1,
    16, 21, -1, -1, -1, 22, -1, -1,  4, -1, 20, -1, -1, 16, 20, -1,
];

#[rustfmt::skip]
const BASE_HD_3_4: [i8; 6 * 18] = [
    -1,  0,  8,  9, 15, -1,  9, -1,  8, -1, 20, -1, -1, -1,  2, 23,  9, -1,
    21, 11,  9, -1, -1, -1, 23, 15, -1,  9, -1, 11,  0, -1, 14, -1, 15, -1,
     0, -1, 23, 23, -1, 22, -1, -1, 15,  7, 19, -1, -1,  1, -1, 19, -1, 20,
    -1, -1, 19, -1, 12, 16, -1,  5, -1, 16, -1, 17, 13, -1, 10, -1, -1, 17,
     3,  2, -1,  9, -1,  6, 12, -1, 21, -1, -1, 20, -1, 17, -1, -1, 14,  5,
     2, 17, -1, 19, 18, -1, -1,  9, -1, -1, 22, -1, 10,  6, -1, 13, -1, -1,
];

#[rustfmt::skip]
const BASE_HD_5_6: [i8; 4 * 20] = [
     5, 18,  1, -1,  4, -1,  0,  7, 11,  1, 14, 21, -1, 17, 18,  5, -1, 20,  1, -1,
    22,  5,  2, 15, -1, 19, -1, 14,  2,  3, 19, -1, 22, 20,  6, -1,  1, -1, 19, 13,
    -1, -1, 12,  0, 14, 20, 19,  4, -1, 16, -1,  1,  9, -1, 11,  1, 23,  1, -1,  4,
    17, 10, -1,  8,  1,  3, 15, -1, 22, -1, 18,  5, 22,  0, -1, 15, 15, 22,  2, 16,
];

// ============================================================================
// Frozen Type-II IR-HARQ extension matrices (H_ext1 / H_ext2, 12 x k_b, Z=24)
// ============================================================================

#[rustfmt::skip]
const HARQ_EXT1_1_3: [i8; 12 * 8] = [
    18, -1, 13, -1, -1, -1, 19, -1,
    -1, -1, -1,  5, -1, 11, -1, 15,
    13, 16, -1, -1, 16, -1, -1, -1,
    -1, -1,  7, -1, -1,  9, -1,  0,
    -1, -1, -1, 21, 20, -1,  7, -1,
    -1,  4, -1, -1, -1,  3,  4, -1,
    -1, -1, 16,  6, 17, -1, -1, -1,
    22, 17, -1, -1, -1, -1, -1, 13,
    16, -1, -1, 10, -1, -1, 22, -1,
    -1, 16,  0, -1, -1, 18, -1, -1,
    -1, -1, 11, -1,  2, -1, -1, 15,
     8, 21, -1, -1, -1, -1, 11, -1,
];

#[rustfmt::skip]
const HARQ_EXT2_1_3: [i8; 12 * 8] = [
    15, 20, -1, -1, -1, -1, 17, -1,
    -1, -1, -1, 11, -1, 22, -1,  3,
    23, -1,  8, -1,  3, -1, -1, -1,
    -1, 14, -1, -1, -1, 16, -1, 10,
    -1, -1,  0,  1, -1, -1,  7, -1,
    23, -1, -1,  2,  7, -1, -1, -1,
    -1,  0, -1, -1, 23,  0, -1, -1,
    -1, -1, 13, -1, -1, -1,  9,  3,
    12, -1, -1, -1, -1, 22,  3, -1,
    -1,  4, -1, 11,  9, -1, -1, -1,
    -1, -1, 23,  5, -1, -1, -1, 14,
    14,  3, -1, -1, 22, -1, -1, -1,
];

#[rustfmt::skip]
const HARQ_EXT1_1_2: [i8; 12 * 12] = [
    -1,  0,  0, -1, -1, -1, -1, -1, -1, 23, 22, -1,
    -1, -1, -1, -1, 17, 14, -1, 13,  2, -1, -1, -1,
    19, -1, -1, 16, -1, -1,  9, -1, -1, -1, -1, 16,
    -1,  1, -1, -1, 20, -1,  7, -1, -1, -1, -1, 18,
    15, -1, -1, -1, -1, 23, -1, -1, 21, 16, -1, -1,
    -1, -1,  7,  5, -1, -1, -1, 14, -1, -1, 16, -1,
    -1,  6, -1, -1, -1, -1,  5, -1, 20, -1, -1,  7,
     7, -1, -1, -1, -1, -1, -1, 19, -1,  7, 12, -1,
    -1, -1, 21, 11, 10, 17, -1, -1, -1, -1, -1, -1,
    -1, -1,  7, -1, 15, 16, -1, -1, -1,  2, -1, -1,
    -1, -1, -1, 16, -1, -1, 16, 21, -1, -1, -1,  5,
    16,  0, -1, -1, -1, -1, -1, -1, 15, -1, 12, -1,
];

#[rustfmt::skip]
const HARQ_EXT2_1_2: [i8; 12 * 12] = [
    -1, -1, 19,  3, -1, -1, -1, -1,  9, -1,  1, -1,
    -1, -1, -1, -1, -1,  6, 19,  4, -1, 10, -1, -1,
    19,  0, -1, -1,  2, -1, -1, -1, -1, -1, -1, 22,
    -1, 21, -1, -1, -1,  0, -1,  8, -1, -1, -1, 11,
     3, -1, -1,  6, -1, -1, 13, -1, -1, -1,  6, -1,
    -1, -1, 14, -1, 16, -1, -1, -1, 17,  1, -1, -1,
    19, -1, -1, -1, -1, 18, 21, 10, -1, -1, -1, -1,
    -1, 18, -1, -1, 21, -1, -1, -1,  2, 10, -1, -1,
    -1, -1, 19, 23, -1, -1, -1, -1, -1, -1,  9,  5,
    -1, -1, -1, 11, -1, 20, -1, 16, -1, 22, -1, -1,
    -1, 19, -1, -1, 15, -1, -1, -1,  8, -1, -1,  9,
     0, -1, 19, -1, -1, -1,  4, -1, -1, -1, 15, -1,
];

#[rustfmt::skip]
const HARQ_EXT1_2_3: [i8; 12 * 16] = [
    -1, 10, -1, -1, -1, -1, 18, -1, -1, -1, -1,  0, 15, -1, -1, 15,
    -1, -1, 17, -1, 17, 12, -1, -1, 15, -1, -1, -1, -1,  8, -1, -1,
     1, -1, -1,  6, -1, -1, -1,  6, -1, 14,  4, -1, -1, -1, -1, -1,
    -1, 12, -1, -1, -1, -1, -1, -1, -1, -1, -1, 15, 15, -1,  2, 16,
     2, -1, -1, 16, 20, -1, -1, -1, -1,  1, -1, -1, -1, 22, -1, -1,
    -1, -1, 23, -1, -1, -1, 12, 16, -1, -1, 17, -1, -1, -1,  6, -1,
    -1, -1,  9, -1, -1, 21, -1, 14, 19, -1, -1, -1, -1, -1,  1, -1,
     5, -1, -1, 21, -1, -1,  7, -1, -1, -1, -1,  1, -1, -1, -1, 19,
    -1, -1, -1, -1, 22, -1, -1, -1, 22, 21, 13, -1, 21, -1, -1, -1,
    -1,  2, 20, -1, -1, 23, -1, -1, -1, -1, 12, -1, -1,  2, -1, -1,
    -1, -1, -1, -1, -1, -1, 19, 16,  7, -1, -1, -1, -1, -1, 11,  6,
     6, -1, -1, -1, 21, 12, -1, -1, -1, -1, -1,  5, -1, 23, -1, -1,
];

#[rustfmt::skip]
const HARQ_EXT2_2_3: [i8; 12 * 16] = [
    -1, -1, -1, -1,  5, -1,  6, -1, -1, -1, -1, -1, -1, 11,  7, 21,
    -1, -1, -1, 16, -1, -1, -1, -1, -1, 10, 16,  3,  6, -1, -1, -1,
    11, -1, 15, -1, -1,  7, -1, 11, 17, -1, -1, -1, -1, -1, -1, -1,
    -1,  9, -1, -1, -1, 14, -1, -1, -1, -1, -1,  4, 16, -1,  5, -1,
     3, -1, 12, -1, -1, -1,  3, -1, -1, 11, -1, -1, -1, 18, -1, -1,
    -1,  2, -1, 17,  7, -1, -1, 14, -1, -1, 23, -1, -1, -1, -1, -1,
    -1, -1,  0, -1, -1, -1, -1, 23, 19,  7, -1, -1, -1, -1, -1,  8,
    -1, -1, -1,  8, -1, -1, -1, -1, 20, -1, -1, -1, -1, 23,  7,  1,
    -1, 13, -1, -1, -1, 10, 12, -1, -1, -1, -1, 12, 10, -1, -1, -1,
     3, -1, 20, -1,  0, -1, -1, -1, -1, -1,  3, -1, -1, -1, -1,  2,
    -1, 17, -1, 11, 18, -1, 21,  1, -1, -1, -1, -1, -1, -1, -1, -1,
    -1, -1, -1, -1, -1, -1, -1, -1, -1, 15,  2, -1, 12,  6, 23, -1,
];

#[rustfmt::skip]
const HARQ_EXT1_3_4: [i8; 12 * 18] = [
     4, -1, -1, -1, -1, -1, -1, -1,  0,  5, -1, -1, -1, -1,  1, -1,  3,  6,
    -1, -1,  1,  7, -1,  6, -1, -1, -1, -1, 12, -1, -1,  5, -1,  9, -1, -1,
    -1, 13, -1, -1,  3, -1, 23, 20, -1, -1, -1,  9, 22, -1, -1, -1, -1, -1,
    -1,  1,  5, -1, -1, -1, -1, -1, -1, 22, -1, 15, -1, 13, 23, -1, -1, -1,
    20, -1, -1, 17, -1, -1, -1, -1,  3, -1,  7, -1, 17, -1, -1, -1, 16, -1,
    -1, -1, -1, -1, 14,  9,  6, 22, -1, -1, -1, -1, -1, -1, -1,  1, -1, 10,
    -1, 23, -1, -1, 13, -1, -1, -1,  0,  5, 17, -1, -1, -1, -1, -1, 13, -1,
    -1, -1, -1, -1, -1,  5,  9,  5, -1, -1, -1,  7, -1, 14,  0, -1, -1, -1,
    13, -1, 21,  3, -1, -1, -1, -1, -1, -1, -1, -1,  7, -1, -1,  9, -1, 21,
     3, -1, -1,  5, 10, -1, -1, 16, -1, -1, -1, -1, -1, -1,  9, -1, 23, -1,
    -1, 18, 22, -1, -1, -1,  7, -1, -1, -1, 16, -1, 15,  8, -1, -1, -1, -1,
    -1, -1, -1, -1, -1, 22, -1, -1, 14,  5, -1,  9, -1, -1, -1, 11, -1,  0,
];

#[rustfmt::skip]
const HARQ_EXT2_3_4: [i8; 12 * 18] = [
     7, -1, 23, -1, -1, -1, 15, -1, 15, -1, -1, -1, -1, -1, -1, -1, 12, 14,
    -1, 20, -1, -1, -1,  4, -1, 12, -1, 12, -1, -1,  4, -1, 17, -1, -1, -1,
    -1, -1, -1, 17, 19, -1, -1, -1, -1, -1, 21,  7, -1, 10, -1, 16, -1, -1,
    -1, -1, -1, -1,  6, 18,  7,  7, 14, -1, -1, -1, -1, -1, -1, -1, -1, 20,
    18,  9,  1, -1, -1, -1, -1, -1, -1, -1, -1, -1, 18, -1,  1,  5, -1, -1,
    -1, -1, -1, 13, -1, -1, -1, -1, -1, 18,  8,  6, -1, 21, -1, -1,  2, -1,
    -1, -1, -1, -1, -1,  1, -1, 18, -1, 12, -1, -1, 13, 16, -1,  0, -1, -1,
    -1, -1, -1, 18, 18, -1, 20, -1, -1, -1, -1, 10, -1, -1,  5, -1, -1, 13,
     6, 19, 20, -1, -1, -1, -1, -1,  0, -1,  6, -1, -1, -1, -1, -1, 23, -1,
    -1, 12, -1, -1, -1,  9, 23, -1, 21, -1, 17, -1, -1, -1, -1, -1, -1, 19,
    -1, -1, 20, -1, -1, -1, -1, 23, -1, -1, -1,  6, 22, -1, -1, 20, 15, -1,
    23, -1, -1, 17,  4, -1, -1, -1, -1, 21, -1, -1, -1, 17, 11, -1, -1, -1,
];

#[rustfmt::skip]
const HARQ_EXT1_5_6: [i8; 12 * 20] = [
    22, 18, -1,  1, -1, -1, -1, -1, -1, -1, -1, 10, -1, -1, -1,  5, -1, -1, 14, -1,
    -1, -1, 16, -1, -1, 17, -1, 12, -1,  3, -1, -1, -1, -1, 22, -1, -1, -1, -1, 18,
    -1, -1, -1, -1, -1, -1, 23, -1, 17, -1, 14, -1, 12, 19, -1, -1,  4, -1, -1, -1,
    -1,  3, -1, -1, 12, -1, -1,  8, 14, -1, -1, -1, 23, -1, -1, -1, -1, 15, -1, -1,
    -1, -1, -1, -1, -1, 11,  6, -1, -1, 13, -1, -1, -1, -1, -1,  4, -1,  1, -1, 18,
    -1, -1, -1, -1,  9, -1, -1, -1, -1, -1, -1, 10, -1, 14, 15, -1,  0, -1,  5, -1,
    14, -1,  4, 21, -1, -1, -1, -1, 17, -1,  0, -1, -1, -1, -1, -1, -1,  6, -1, -1,
    -1, -1,  6, -1, -1, 16, -1, -1, -1, -1,  3,  1, -1, -1,  5, -1, -1, -1, -1, 10,
    18,  2, -1,  1, 18, -1, -1, -1, -1,  4, -1, -1, -1, 22, -1, -1, -1, -1, -1, -1,
    -1, -1, -1, -1, -1, -1,  8,  0, -1, -1, -1, -1, 17, -1, -1, 23, 17, -1, 11, -1,
    -1, -1, -1, -1, -1, 21,  0, -1, -1, -1, -1, -1, -1, -1, -1, 13,  6,  2, -1, 14,
    -1, -1, 16, 18, 19, -1, -1,  3, -1, -1, -1, 23, 21, -1, -1, -1, -1, -1, -1, -1,
];

#[rustfmt::skip]
const HARQ_EXT2_5_6: [i8; 12 * 20] = [
    -1, 21, -1, -1,  0, -1,  0, -1, -1, -1, -1,  3, -1,  5, -1, -1,  0, -1, -1, -1,
    18, -1, -1,  0, -1, -1, -1,  5,  4, 22, -1, -1, -1, -1, 22, -1, -1, -1, -1, -1,
    -1, -1,  6, -1, -1, 11, -1, -1, -1, -1, 23, -1, -1, -1, -1, 13, -1, 22, -1, 16,
    -1, -1, 21, -1, -1, -1, -1,  2, -1, 13, -1, -1, 16, -1, -1, 16, -1, -1, 16, -1,
    17, -1, -1, -1, 11, -1,  0, -1, 10, -1, -1, -1, -1, 12, -1, -1, -1, -1, 23, -1,
    -1,  3, -1, 15, -1, -1, -1, -1, -1, -1, 15,  0, -1, -1, 13, -1, 18, -1, -1, -1,
    -1,  2, 12, -1, -1,  1, -1, -1, -1, -1, -1, -1,  8, -1, -1, -1, -1, 19, -1, 13,
    -1, -1, -1, -1,  3, -1, -1, -1,  1, 19, -1, -1, -1, -1, -1,  9, 16, -1, 13, -1,
    -1, -1, -1,  7, -1, 16, 18, -1, -1, -1,  8, 20, -1, -1, -1, -1, -1,  7, -1, -1,
     9, -1, -1, -1, -1, -1, -1, 16, -1, -1, -1, -1, 17, 16, 19, -1, -1, -1, -1,  9,
    -1, 13, -1, -1,  9, -1, -1, 18, -1, 23,  6, -1, -1, -1, -1, -1,  9, -1, -1, -1,
     0, -1, -1, 19, -1, -1, -1, -1, -1, -1, -1, -1, 17, -1, 17, 11, -1, -1, -1, 20,
];
