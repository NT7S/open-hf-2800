//! Type-II Incremental Redundancy HARQ (5G-NR-style Extended QC-LDPC, `RV0`..`RV3`).
//!
//! Direct bit-exact port of `modem/open_hf_l2/harq.py`.

use std::sync::OnceLock;

use num_complex::Complex64;
use ohf_proto::GearId;

use crate::constellations::get_constellation;
use crate::equalizer::{equalize_blocks_soft_ic_llrs, UwCirEstimate};
use crate::framing::{bits_to_bytes, unpack_payload_with_crc32};
use crate::ldpc::{get_ldpc_code, LdpcDecodeResult, QcLdpcCode};
use crate::tables::{
    closed_form_interleaver, interleaver_tag_for_rv, lfsr_filler_bits, CodeRate, ConstellationId,
    IR_EXT_BITS, IR_EXT_MB,
};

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

/// Stored per-RV baseband symbol observation enabling joint multi-RV Turbo Soft-IC + BICM-ID
/// equalization across RV0 + RV1/RV2/RV3 on the extended QC-LDPC graph.
#[derive(Debug, Clone)]
pub struct HarqRvObservation {
    pub rv: u8,
    pub rx_syms: Vec<Complex64>,
    pub n_blocks: usize,
    pub n_data: usize,
    pub n_uw: usize,
    pub l_pre: usize,
    pub l_post: usize,
    pub modulation: ConstellationId,
    pub cir: UwCirEstimate,
    pub excess_isr: Option<Vec<f64>>,
    /// Pass-0 linear MMSE coded-bit LLRs for this observation, preserved if evicted after > 4 RVs.
    pub init_llrs: Vec<f64>,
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
    /// Bounded (<= 4) raw symbol/CIR observations for joint multi-RV Turbo Soft-IC + BICM-ID.
    pub observations: Vec<HarqRvObservation>,
    /// Accumulated Pass-0 LLRs from any observations evicted after > 4 transmissions (slots 0/1/2).
    evicted_llrs: [Option<Vec<f64>>; 3],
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
            observations: Vec::new(),
            evicted_llrs: [None, None, None],
        }
    }

    fn rv_slot_index(rv: u8) -> Option<usize> {
        match rv {
            0 | 3 => Some(0),
            1 => Some(1),
            2 => Some(2),
            _ => None,
        }
    }

    pub fn add_observation(&mut self, obs: HarqRvObservation) {
        const MAX_OBS: usize = 4;
        if self.observations.len() >= MAX_OBS {
            // Prefer evicting the lowest-SNR observation sharing the same RV slot (preserving RV
            // diversity), otherwise evict the globally lowest-SNR observation. Preserve its Pass-0
            // LLRs in `evicted_llrs` so multi-RV turbo passes never lose combining energy.
            let target_slot = Self::rv_slot_index(obs.rv);
            let evict_idx = self
                .observations
                .iter()
                .enumerate()
                .filter(|(_, o)| Self::rv_slot_index(o.rv) == target_slot)
                .min_by(|(_, a), (_, b)| a.cir.est_snr_db.total_cmp(&b.cir.est_snr_db))
                .or_else(|| {
                    self.observations
                        .iter()
                        .enumerate()
                        .min_by(|(_, a), (_, b)| a.cir.est_snr_db.total_cmp(&b.cir.est_snr_db))
                })
                .map(|(idx, _)| idx)
                .unwrap_or(0);
            let old = self.observations.remove(evict_idx);
            if !old.init_llrs.is_empty() {
                if let Some(s_idx) = Self::rv_slot_index(old.rv) {
                    match &mut self.evicted_llrs[s_idx] {
                        Some(buf) if buf.len() == old.init_llrs.len() => {
                            for (a, &b) in buf.iter_mut().zip(old.init_llrs.iter()) {
                                *a += b;
                            }
                        }
                        slot => *slot = Some(old.init_llrs),
                    }
                }
            }
        }
        self.observations.push(obs);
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

    fn decode_joint_buffers(
        &self,
        l0_opt: Option<&[f64]>,
        l1_opt: Option<&[f64]>,
        l2_opt: Option<&[f64]>,
        max_iter: usize,
        llr_clip: f64,
    ) -> (LdpcDecodeResult, usize) {
        let codec = get_ir_harq_codec(self.code_rate);
        let n0 = codec.base.n_bits;
        let zeros0;
        let l0: &[f64] = match l0_opt {
            Some(v) => v,
            None => {
                zeros0 = vec![0.0f64; self.n_cw * n0];
                &zeros0
            }
        };

        if let Some(l2) = l2_opt {
            let zeros1;
            let l1: &[f64] = match l1_opt {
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
            return (res, n_joint);
        }

        if let Some(l1) = l1_opt {
            let n_joint = n0 + IR_EXT_BITS;
            let mut joint = Vec::with_capacity(self.n_cw * n_joint);
            for cw in 0..self.n_cw {
                joint.extend_from_slice(&l0[cw * n0..(cw + 1) * n0]);
                joint.extend_from_slice(&l1[cw * IR_EXT_BITS..(cw + 1) * IR_EXT_BITS]);
            }
            let res = codec.joint1.decode_batch(&joint, max_iter, 0.75, llr_clip);
            return (res, n_joint);
        }

        let res = codec.base.decode_batch(l0, max_iter, 0.75, llr_clip);
        (res, n0)
    }

    /// Jointly decode all accumulated soft LLRs on the deepest extended QC-LDPC graph, returning
    /// the full [`LdpcDecodeResult`] (including extrinsic LLRs) and joint codeword length `N_joint`.
    pub fn decode_combined_full(&self, max_iter: usize, llr_clip: f64) -> (LdpcDecodeResult, usize) {
        self.decode_joint_buffers(
            self.llr_rv0.as_deref(),
            self.llr_rv1.as_deref(),
            self.llr_rv2.as_deref(),
            max_iter,
            llr_clip,
        )
    }

    /// Jointly decode all accumulated soft LLRs on the deepest extended QC-LDPC graph.
    /// Returns `(info_hat [n_cw * K], converged [n_cw])`.
    pub fn decode_combined(&self, max_iter: usize, llr_clip: f64) -> (Vec<u8>, Vec<bool>) {
        let (res, _) = self.decode_combined_full(max_iter, llr_clip);
        (res.info_hat, res.converged)
    }

    /// Jointly decode accumulated HARQ RVs, running up to `turbo_passes` iterations of
    /// **Joint Multi-RV Turbo Soft-IC + BICM-ID** across all stored RV observations whenever
    /// Pass 0 fails CRC-32 and `rv_count >= 2`.
    ///
    /// Pass 0 uses the stored linear MMSE LLRs directly (zero extra cost when Pass 0 already
    /// passes CRC-32). Passes `1..turbo_passes` feed the joint extended-LDPC extrinsic LLRs back
    /// into every stored RV burst's equalizer + BICM-ID demapper to produce fresh pure-extrinsic
    /// LLRs without positive-feedback self-reinforcement.
    ///
    /// Returns `(best_info_hat, best_converged, decoded_payload_if_crc_ok)`.
    pub fn decode_combined_with_turbo(
        &self,
        max_iter: usize,
        llr_clip: f64,
        turbo_passes: usize,
        payload_len: usize,
    ) -> (Vec<u8>, Vec<bool>, Option<Vec<u8>>) {
        let (mut dec, n_joint) = self.decode_combined_full(max_iter, llr_clip);
        let bytes0 = bits_to_bytes(&dec.info_hat);
        let (pay0, ok0) = unpack_payload_with_crc32(&bytes0, payload_len);
        if ok0 || turbo_passes <= 1 || self.rv_count < 2 || self.observations.is_empty() {
            return (dec.info_hat, dec.converged, ok0.then_some(pay0));
        }

        let codec = get_ir_harq_codec(self.code_rate);
        let n0 = codec.base.n_bits;
        let mut best_info = dec.info_hat.clone();
        let mut best_conv = dec.converged.clone();
        let mut best_conv_cnt = best_conv.iter().filter(|&&b| b).count();

        let add_into = |slot: &mut Option<Vec<f64>>, llrs: &[f64]| match slot {
            Some(buf) => {
                for (a, &b) in buf.iter_mut().zip(llrs.iter()) {
                    *a += b;
                }
            }
            None => *slot = Some(llrs.to_vec()),
        };

        for _p_idx in 1..turbo_passes {
            let mut l0_p: Option<Vec<f64>> = self.evicted_llrs[0].clone();
            let mut l1_p: Option<Vec<f64>> = self.evicted_llrs[1].clone();
            let mut l2_p: Option<Vec<f64>> = self.evicted_llrs[2].clone();

            for obs in &self.observations {
                let (bit_off, bits_per_cw) = match obs.rv {
                    0 | 3 => (0usize, n0),
                    1 => {
                        if n_joint < n0 + IR_EXT_BITS {
                            continue;
                        }
                        (n0, IR_EXT_BITS)
                    }
                    2 => {
                        if n_joint < n0 + 2 * IR_EXT_BITS {
                            continue;
                        }
                        (n0 + IR_EXT_BITS, IR_EXT_BITS)
                    }
                    _ => continue,
                };
                let total_rv_bits = self.n_cw * bits_per_cw;
                let rv_tag = interleaver_tag_for_rv(obs.rv);
                let (perm, inv_perm) = closed_form_interleaver(total_rv_bits, rv_tag);
                let c = get_constellation(obs.modulation);
                let slot_bits = obs.n_blocks * obs.n_data * c.bits_per_symbol;
                if slot_bits < total_rv_bits {
                    continue;
                }

                // While CRC-32 has failed, keep damped extrinsic LLRs for every codeword (never
                // hard-locking +/-20 onto a codeword that may have falsely converged on wrong bits,
                // so subsequent turbo passes can always revise it).
                let (ext_ic, apriori) = Self::build_turbo_feedback_slot(
                    &dec.ext_llrs,
                    &perm,
                    n_joint,
                    bit_off,
                    bits_per_cw,
                    slot_bits,
                    rv_tag,
                );

                let llrs_slot = equalize_blocks_soft_ic_llrs(
                    &obs.rx_syms,
                    obs.n_blocks,
                    obs.n_data,
                    obs.n_uw,
                    obs.l_pre,
                    obs.l_post,
                    obs.modulation,
                    llr_clip,
                    &obs.cir,
                    obs.excess_isr.as_deref(),
                    &ext_ic,
                    &apriori,
                );
                let llrs_cw: Vec<f64> = inv_perm.iter().map(|&idx| llrs_slot[idx]).collect();
                match obs.rv {
                    0 | 3 => add_into(&mut l0_p, &llrs_cw),
                    1 => add_into(&mut l1_p, &llrs_cw),
                    2 => add_into(&mut l2_p, &llrs_cw),
                    _ => {}
                }
            }

            // Preserve any RV slot whose raw observation was evicted after > 4 transmissions.
            let l0_use = l0_p.as_deref().or(self.llr_rv0.as_deref());
            let l1_use = l1_p.as_deref().or(self.llr_rv1.as_deref());
            let l2_use = l2_p.as_deref().or(self.llr_rv2.as_deref());
            let (next_dec, _) = self.decode_joint_buffers(l0_use, l1_use, l2_use, max_iter, llr_clip);
            dec = next_dec;

            let bytes = bits_to_bytes(&dec.info_hat);
            let (pay, ok) = unpack_payload_with_crc32(&bytes, payload_len);
            if ok {
                return (dec.info_hat, dec.converged, Some(pay));
            }
            let conv_cnt = dec.converged.iter().filter(|&&b| b).count();
            if conv_cnt >= best_conv_cnt {
                best_conv_cnt = conv_cnt;
                best_info = dec.info_hat.clone();
                best_conv = dec.converged.clone();
            }
        }

        (best_info, best_conv, None)
    }

    fn build_turbo_feedback_slot(
        ext_llrs: &[f64],
        perm: &[usize],
        n_joint: usize,
        bit_off: usize,
        bits_per_cw: usize,
        slot_bits: usize,
        rv_tag: usize,
    ) -> (Vec<f64>, Vec<f64>) {
        let total_rv_bits = perm.len();
        let mut ext_ic = vec![0.0f64; slot_bits];
        let mut apriori = vec![0.0f64; slot_bits];
        for (i, &local_bit) in perm.iter().enumerate() {
            let cw_idx = local_bit / bits_per_cw;
            let in_cw = local_bit % bits_per_cw;
            let joint_bit = cw_idx * n_joint + bit_off + in_cw;
            let e = ext_llrs[joint_bit];
            ext_ic[i] = 0.85 * e;
            apriori[i] = (0.75 * e).clamp(-12.0, 12.0);
        }
        if slot_bits > total_rv_bits && (1..=4).contains(&rv_tag) {
            let filler = lfsr_filler_bits(slot_bits - total_rv_bits, (rv_tag - 1) as u8);
            for (j, &fb) in filler.iter().enumerate() {
                let hard_llr = if fb == 0 { 20.0 } else { -20.0 };
                ext_ic[total_rv_bits + j] = hard_llr;
                apriori[total_rv_bits + j] = hard_llr.clamp(-12.0, 12.0);
            }
        }
        (ext_ic, apriori)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::equalizer::UwCirEstimate;

    fn dummy_obs(rv: u8) -> HarqRvObservation {
        HarqRvObservation {
            rv,
            rx_syms: vec![Complex64::new(0.0, 0.0); 160],
            n_blocks: 1,
            n_data: 96,
            n_uw: 32,
            l_pre: 3,
            l_post: 11,
            modulation: ConstellationId::Qpsk,
            cir: UwCirEstimate {
                h_uws: vec![Complex64::new(1.0, 0.0); 30],
                n_taps: 15,
                l_pre: 3,
                l_post: 11,
                tap_pdp: vec![1.0; 15],
                uw_noise_ratio: 0.01,
                h_blocks: vec![Complex64::new(1.0, 0.0); 128],
                ch_h_profile_db: vec![0.0; 16],
                est_noise_var: 0.1,
                est_snr_db: 10.0,
                coh: 0.995,
                n_start: 11,
                n_obs: 18,
            },
            excess_isr: None,
            init_llrs: vec![0.25f64; if rv == 0 || rv == 3 { 576 } else { IR_EXT_BITS }],
        }
    }

    #[test]
    fn harq_soft_entry_bounds_observations_and_handles_rv1_without_rv0() {
        let mut entry = HarqSoftEntry::new(7, GearId::G2, 32, CodeRate::R1_2, 1);
        for (idx, rv) in [0u8, 1, 2, 3, 1, 0].into_iter().enumerate() {
            let mut obs = dummy_obs(rv);
            obs.cir.est_snr_db = 5.0 + (idx as f64);
            entry.add_observation(obs);
            assert!(
                entry.observations.len() <= 4,
                "observations must stay bounded at <= 4, got {}",
                entry.observations.len()
            );
        }
        // Evicted RV0 and RV1 Pass-0 LLRs must be preserved for turbo passes.
        assert!(entry.evicted_llrs[0].is_some());
        assert!(entry.evicted_llrs[1].is_some());

        // RV1 arriving without RV0 (rv_count == 1) must not panic or trigger multi-RV turbo.
        let mut rv1_only = HarqSoftEntry::new(8, GearId::G2, 32, CodeRate::R1_2, 1);
        rv1_only.add_llrs(1, &vec![0.1f64; IR_EXT_BITS]);
        rv1_only.add_observation(dummy_obs(1));
        let (info, conv, pay) = rv1_only.decode_combined_with_turbo(10, 20.0, 3, 32);
        assert_eq!(info.len(), 288);
        assert_eq!(conv.len(), 1);
        assert!(pay.is_none());
    }

    #[test]
    fn multi_rv_turbo_revises_falsely_converged_codeword_when_crc_fails() {
        // Construct a 2-codeword G4 (16-APSK R3/4) HARQ entry where Pass 0 has CW 0 falsely
        // converged on an all-zero valid LDPC codeword while CW 1 fails to converge (CRC-32 fails).
        // Because multi-RV turbo never hard-locks +/-20 onto a converged codeword while CRC-32 has
        // failed, Pass 1's Soft-IC + BICM-ID across the true RV0+RV1 observations revises CW 0 and
        // recovers the exact payload.
        use crate::constellations::map_bits;
        use crate::equalizer::estimate_uw_cirs;
        use crate::framing::{bytes_to_bits, pack_payload_with_crc32};
        use crate::tables::{zadoff_chu_sequence, ZC_ROOT};

        let codec = get_ir_harq_codec(CodeRate::R3_4);
        let n_cw = 2usize;
        let payload: Vec<u8> = (0..100u8).map(|i| i.wrapping_mul(37).wrapping_add(11)).collect();
        let framed = pack_payload_with_crc32(&payload);
        let mut info_bits = bytes_to_bits(&framed);
        info_bits.resize(n_cw * codec.k_bits(), 0);

        let rv0_bits = codec.encode_rv(&info_bits, 0);
        let rv1_bits = codec.encode_rv(&info_bits, 1);
        assert!(rv0_bits[..576].contains(&1), "CW 0 must be non-zero");

        let c = get_constellation(ConstellationId::Apsk16);
        let (n_data, n_uw, l_pre, l_post) = (96usize, 32usize, 3usize, 11usize);
        let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);
        let build_obs = |rv: u8, coded: &[u8]| -> HarqRvObservation {
            let tag = interleaver_tag_for_rv(rv);
            let (perm, _) = closed_form_interleaver(coded.len(), tag);
            let n_blocks = coded.len().div_ceil(n_data * c.bits_per_symbol);
            let slot_bits = n_blocks * n_data * c.bits_per_symbol;
            let mut slot = vec![0u8; slot_bits];
            for (i, &p) in perm.iter().enumerate() {
                slot[i] = coded[p];
            }
            if slot_bits > coded.len() {
                let filler = lfsr_filler_bits(slot_bits - coded.len(), (tag - 1) as u8);
                slot[coded.len()..].copy_from_slice(&filler);
            }
            let syms = map_bits(&slot, c, 0);
            let mut tx = Vec::with_capacity(n_uw + n_blocks * (n_data + n_uw));
            tx.extend_from_slice(&uw);
            for k in 0..n_blocks {
                tx.extend_from_slice(&syms[k * n_data..(k + 1) * n_data]);
                tx.extend_from_slice(&uw);
            }
            // Apply a 2-path channel (0 and +2 sym) so incorrect +/-20 hard-lock destroys ISI IC!
            let amp = std::f64::consts::FRAC_1_SQRT_2;
            let mut rx = vec![Complex64::new(0.0, 0.0); tx.len()];
            for i in 0..tx.len() {
                rx[i] = tx[i] * amp;
                if i >= 2 {
                    rx[i] += tx[i - 2] * Complex64::new(0.0, amp);
                }
            }
            let cir = estimate_uw_cirs(&rx, n_blocks, n_data, n_uw, l_pre, l_post);
            HarqRvObservation {
                rv,
                rx_syms: rx,
                n_blocks,
                n_data,
                n_uw,
                l_pre,
                l_post,
                modulation: ConstellationId::Apsk16,
                cir,
                excess_isr: None,
                init_llrs: Vec::new(),
            }
        };

        let mut entry = HarqSoftEntry::new(42, GearId::G4, payload.len() as u16, CodeRate::R3_4, n_cw);
        // Seed Pass-0 LLR buffers so CW 0 falsely converges to all-zeros (a valid LDPC codeword!)
        // with small extrinsic magnitude, while CW 1 has saturated conflicting errors (cannot
        // converge on Pass 0).
        let mut fake_l0 = vec![0.0f64; n_cw * 576];
        for v in &mut fake_l0[..576] {
            *v = 0.25; // weak all-zero codeword -> converges on Pass 0 with soft ext_llrs
        }
        for (idx, v) in fake_l0[576..].iter_mut().enumerate() {
            *v = if idx % 3 == 0 { -20.0 } else { 20.0 };
        }
        let mut fake_l1 = vec![0.0f64; n_cw * IR_EXT_BITS];
        for v in &mut fake_l1[..IR_EXT_BITS] {
            *v = 0.25;
        }
        for (idx, v) in fake_l1[IR_EXT_BITS..].iter_mut().enumerate() {
            *v = if idx % 3 == 0 { -20.0 } else { 20.0 };
        }
        entry.add_llrs(0, &fake_l0);
        entry.add_llrs(1, &fake_l1);
        entry.add_observation(build_obs(0, &rv0_bits));
        entry.add_observation(build_obs(1, &rv1_bits));

        // Confirm Pass 0 indeed has CW 0 falsely converged and CW 1 unconverged (CRC fails).
        let (dec0, n_joint) = entry.decode_combined_full(40, 20.0);
        assert!(dec0.converged[0], "test setup requires CW 0 to falsely converge on Pass 0");
        assert!(!dec0.converged[1], "test setup requires CW 1 to remain unconverged on Pass 0");

        // Verify feedback slot uses damped extrinsic LLRs even for converged CW 0 (no +/-20 lock).
        let (perm0, _) = closed_form_interleaver(n_cw * 576, interleaver_tag_for_rv(0));
        let (ext_ic, apriori) = HarqSoftEntry::build_turbo_feedback_slot(
            &dec0.ext_llrs,
            &perm0,
            n_joint,
            0,
            576,
            entry.observations[0].n_blocks * n_data * c.bits_per_symbol,
            interleaver_tag_for_rv(0),
        );
        let max_cw0_ext = perm0
            .iter()
            .enumerate()
            .filter(|&(_, &local_bit)| local_bit < 576)
            .map(|(i, _)| ext_ic[i].abs())
            .fold(0.0f64, f64::max);
        let max_cw0_ap = perm0
            .iter()
            .enumerate()
            .filter(|&(_, &local_bit)| local_bit < 576)
            .map(|(i, _)| apriori[i].abs())
            .fold(0.0f64, f64::max);
        assert!(
            max_cw0_ext < 19.0 && max_cw0_ap < 11.5,
            "converged CW 0 must stay soft/revisable while CRC-32 failed (max_ext={max_cw0_ext:.2}, max_ap={max_cw0_ap:.2})"
        );

        // Multi-RV turbo must NOT hard-lock +/-20 onto falsely converged CW 0, so Pass 1 revises
        // CW 0 from the real RV0+RV1 observations and recovers the true payload.
        let (_, conv, pay_opt) = entry.decode_combined_with_turbo(40, 20.0, 3, payload.len());
        assert!(
            conv.iter().all(|&b| b) && pay_opt.as_deref() == Some(payload.as_slice()),
            "multi-RV turbo must revise a falsely converged codeword when CRC fails (conv={conv:?}, ok={})",
            pay_opt.is_some()
        );
    }
}
