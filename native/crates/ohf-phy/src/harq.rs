//! Type-II Incremental Redundancy HARQ (5G-NR-style Extended QC-LDPC, `RV0`..`RV3`).
//!
//! Direct bit-exact port of `modem/open_hf_l2/harq.py`.

use std::sync::OnceLock;

use ohf_proto::GearId;

use crate::ldpc::{get_ldpc_code, QcLdpcCode};
use crate::tables::{CodeRate, IR_EXT_BITS, IR_EXT_MB};

fn compile_extended_graph(base: &QcLdpcCode, ext_blocks: &[&[i8]]) -> QcLdpcCode {
    let z = base.z;
    let n_ext = ext_blocks.len();
    let m_ext_b = IR_EXT_MB * n_ext;
    let m_tot = base.m_bits + m_ext_b * z;
    let n_tot = base.n_bits + m_ext_b * z;

    let mut edge_c = base.edge_c.clone();
    let mut edge_v = base.edge_v.clone();

    for (b_idx, &h_ext) in ext_blocks.iter().enumerate() {
        let row_off = base.m_bits + b_idx * IR_EXT_BITS;
        let col_p_off = base.n_bits + b_idx * IR_EXT_BITS;
        for br in 0..IR_EXT_MB {
            for bc in 0..base.k_b {
                let sh = h_ext[br * base.k_b + bc];
                if sh >= 0 {
                    let sh = sh as usize;
                    for i in 0..z {
                        edge_c.push(row_off + br * z + i);
                        edge_v.push(bc * z + ((i + sh) % z));
                    }
                }
            }
            for i in 0..z {
                edge_c.push(row_off + br * z + i);
                edge_v.push(col_p_off + br * z + i);
            }
        }
    }

    QcLdpcCode::from_edges(
        format!("{}+IR{}", base.rate_label, n_ext),
        base.k_bits,
        m_tot,
        n_tot,
        z,
        base.k_b,
        base.m_b + m_ext_b,
        base.r_mid,
        base.base_hd.clone(),
        edge_c,
        edge_v,
    )
}

fn encode_ext_parity_batch(u_bits: &[u8], h_ext: &[i8], k_b: usize, z: usize) -> Vec<u8> {
    let k_bits = k_b * z;
    assert_eq!(u_bits.len() % k_bits, 0);
    let n_cw = u_bits.len() / k_bits;
    let mut out = vec![0u8; n_cw * IR_EXT_BITS];

    for cw in 0..n_cw {
        let u = &u_bits[cw * k_bits..(cw + 1) * k_bits];
        let p = &mut out[cw * IR_EXT_BITS..(cw + 1) * IR_EXT_BITS];
        for r in 0..IR_EXT_MB {
            let p_row = &mut p[r * z..(r + 1) * z];
            for c in 0..k_b {
                let sh = h_ext[r * k_b + c];
                if sh >= 0 {
                    let sh = sh as usize;
                    let u_blk = &u[c * z..(c + 1) * z];
                    for i in 0..z {
                        p_row[i] ^= u_blk[(i + sh) % z] & 1;
                    }
                }
            }
        }
    }
    out
}

/// Rate-compatible Type-II IR-HARQ codec wrapping a base `N=576` QC-LDPC code.
#[derive(Debug)]
pub struct IrHarqCodec {
    pub base: &'static QcLdpcCode,
    pub h_ext1: &'static [i8],
    pub h_ext2: &'static [i8],
    pub joint1: QcLdpcCode, // RV0 + RV1 (864 bits)
    pub joint2: QcLdpcCode, // RV0 + RV1 + RV2 (1152 bits)
}

impl IrHarqCodec {
    pub fn k_bits(&self) -> usize {
        self.base.k_bits
    }

    pub fn n_bits_rv0(&self) -> usize {
        self.base.n_bits
    }

    pub fn rv_bit_length(&self, rv: u8) -> usize {
        match rv {
            0 | 3 => self.base.n_bits,
            1 | 2 => IR_EXT_BITS,
            _ => panic!("invalid HARQ RV: {rv}"),
        }
    }

    /// Encode a batch of `n_cw` codewords (`info_bits.len() == n_cw * k_bits`) for `rv` in `0..=3`.
    pub fn encode_rv(&self, info_bits: &[u8], rv: u8) -> Vec<u8> {
        match rv {
            0 | 3 => self.base.encode_batch(info_bits),
            1 => encode_ext_parity_batch(info_bits, self.h_ext1, self.base.k_b, self.base.z),
            2 => encode_ext_parity_batch(info_bits, self.h_ext2, self.base.k_b, self.base.z),
            _ => panic!("invalid HARQ RV: {rv}"),
        }
    }
}

fn build_harq_codec(rate: CodeRate) -> IrHarqCodec {
    let base = get_ldpc_code(rate);
    let (h_ext1, h_ext2) = rate
        .harq_ext_matrices()
        .expect("IR-HARQ only defined for payload rates 1/3..5/6");
    let joint1 = compile_extended_graph(base, &[h_ext1]);
    let joint2 = compile_extended_graph(base, &[h_ext1, h_ext2]);
    IrHarqCodec {
        base,
        h_ext1,
        h_ext2,
        joint1,
        joint2,
    }
}

/// Return a cached static `IrHarqCodec` for any operational payload rate (`1/3`..`5/6`).
pub fn get_ir_harq_codec(rate: CodeRate) -> &'static IrHarqCodec {
    static H1_3: OnceLock<IrHarqCodec> = OnceLock::new();
    static H1_2: OnceLock<IrHarqCodec> = OnceLock::new();
    static H2_3: OnceLock<IrHarqCodec> = OnceLock::new();
    static H3_4: OnceLock<IrHarqCodec> = OnceLock::new();
    static H5_6: OnceLock<IrHarqCodec> = OnceLock::new();
    match rate {
        CodeRate::R1_3 => H1_3.get_or_init(|| build_harq_codec(rate)),
        CodeRate::R1_2 => H1_2.get_or_init(|| build_harq_codec(rate)),
        CodeRate::R2_3 => H2_3.get_or_init(|| build_harq_codec(rate)),
        CodeRate::R3_4 => H3_4.get_or_init(|| build_harq_codec(rate)),
        CodeRate::R5_6 => H5_6.get_or_init(|| build_harq_codec(rate)),
        CodeRate::R1_4 => panic!("R=1/4 header code does not have IR-HARQ extension matrices"),
    }
}

/// Per-frame soft LLR accumulator at the receiver for Type-II IR-HARQ combining.
#[derive(Debug, Clone)]
pub struct HarqSoftEntry {
    pub seq: u16,
    pub gear_id: GearId,
    pub payload_len: u16,
    pub code_rate: CodeRate,
    pub n_cw: usize,
    /// Flat `(n_cw * 576)` LLR buffer for RV0/RV3.
    pub llr_rv0: Option<Vec<f64>>,
    /// Flat `(n_cw * 288)` LLR buffer for RV1.
    pub llr_rv1: Option<Vec<f64>>,
    /// Flat `(n_cw * 288)` LLR buffer for RV2.
    pub llr_rv2: Option<Vec<f64>>,
    pub rv_count: usize,
    pub received_rvs: Vec<u8>,
}

impl HarqSoftEntry {
    pub fn new(seq: u16, gear_id: GearId, payload_len: u16, code_rate: CodeRate, n_cw: usize) -> Self {
        Self {
            seq,
            gear_id,
            payload_len,
            code_rate,
            n_cw,
            llr_rv0: None,
            llr_rv1: None,
            llr_rv2: None,
            rv_count: 0,
            received_rvs: Vec::new(),
        }
    }

    pub fn add_llrs(&mut self, rv: u8, llrs: &[f64]) {
        self.rv_count += 1;
        self.received_rvs.push(rv);
        let slot = match rv {
            0 | 3 => &mut self.llr_rv0,
            1 => &mut self.llr_rv1,
            2 => &mut self.llr_rv2,
            _ => panic!("invalid HARQ RV: {rv}"),
        };
        match slot {
            Some(buf) => {
                assert_eq!(buf.len(), llrs.len());
                for (a, &b) in buf.iter_mut().zip(llrs.iter()) {
                    *a += b;
                }
            }
            None => {
                *slot = Some(llrs.to_vec());
            }
        }
    }

    pub fn next_requested_rv(&self) -> u8 {
        if self.llr_rv0.is_none() {
            0
        } else if self.llr_rv1.is_none() {
            1
        } else if self.llr_rv2.is_none() {
            2
        } else {
            3
        }
    }

    /// Jointly decode all accumulated soft LLRs on the deepest extended QC-LDPC graph.
    /// Returns `(info_hat [n_cw * K], converged [n_cw])`.
    pub fn decode_combined(&self, max_iter: usize, llr_clip: f64) -> (Vec<u8>, Vec<bool>) {
        let codec = get_ir_harq_codec(self.code_rate);
        let n0 = codec.base.n_bits;
        let zeros0;
        let l0: &[f64] = match &self.llr_rv0 {
            Some(v) => v,
            None => {
                zeros0 = vec![0.0f64; self.n_cw * n0];
                &zeros0
            }
        };

        if let Some(l2) = &self.llr_rv2 {
            let zeros1;
            let l1: &[f64] = match &self.llr_rv1 {
                Some(v) => v,
                None => {
                    zeros1 = vec![0.0f64; self.n_cw * IR_EXT_BITS];
                    &zeros1
                }
            };
            let n_joint = n0 + 2 * IR_EXT_BITS;
            let mut joint = Vec::with_capacity(self.n_cw * n_joint);
            for cw in 0..self.n_cw {
                joint.extend_from_slice(&l0[cw * n0..(cw + 1) * n0]);
                joint.extend_from_slice(&l1[cw * IR_EXT_BITS..(cw + 1) * IR_EXT_BITS]);
                joint.extend_from_slice(&l2[cw * IR_EXT_BITS..(cw + 1) * IR_EXT_BITS]);
            }
            let res = codec.joint2.decode_batch(&joint, max_iter, 0.75, llr_clip);
            return (res.info_hat, res.converged);
        }

        if let Some(l1) = &self.llr_rv1 {
            let n_joint = n0 + IR_EXT_BITS;
            let mut joint = Vec::with_capacity(self.n_cw * n_joint);
            for cw in 0..self.n_cw {
                joint.extend_from_slice(&l0[cw * n0..(cw + 1) * n0]);
                joint.extend_from_slice(&l1[cw * IR_EXT_BITS..(cw + 1) * IR_EXT_BITS]);
            }
            let res = codec.joint1.decode_batch(&joint, max_iter, 0.75, llr_clip);
            return (res.info_hat, res.converged);
        }

        let res = codec.base.decode_batch(l0, max_iter, 0.75, llr_clip);
        (res.info_hat, res.converged)
    }
}
