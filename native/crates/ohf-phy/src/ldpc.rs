//! Quasi-Cyclic LDPC (IRA dual-diagonal) encoder and CSR Normalized Min-Sum decoder.
//!
//! Direct bit-exact port of `sim/open_hf_sim/fec.py`, using cache-friendly CSR adjacency lists
//! for fast flooding NMS decoding across base `N=576` and IR-HARQ extended (`N=864, 1152`) graphs.

use std::sync::OnceLock;

use crate::tables::{CodeRate, QC_LDPC_N, QC_LDPC_Z};

/// Compiled QC-LDPC Tanner graph ready for fast encoding and Normalized Min-Sum decoding.
#[derive(Debug, Clone)]
pub struct QcLdpcCode {
    pub rate_label: String,
    pub rate: f64,
    pub n_bits: usize,
    pub k_bits: usize,
    pub m_bits: usize,
    pub z: usize,
    pub k_b: usize,
    pub m_b: usize,
    pub r_mid: usize,
    /// Flattened systematic base matrix H_d (`m_b x k_b`, `-1` for zero block).
    pub base_hd: Vec<i8>,
    pub n_edges: usize,
    pub edge_c: Vec<usize>,
    pub edge_v: Vec<usize>,
    /// CSR check-node -> edge indices (`len = m_bits + 1`).
    c_offsets: Vec<usize>,
    c_edges: Vec<usize>,
    /// CSR variable-node -> edge indices (`len = n_bits + 1`).
    v_offsets: Vec<usize>,
    v_edges: Vec<usize>,
}

/// Output of decoding one or more LDPC codewords.
#[derive(Debug, Clone)]
pub struct LdpcDecodeResult {
    pub info_hat: Vec<u8>,
    pub coded_hat: Vec<u8>,
    pub ext_llrs: Vec<f64>,
    pub converged: Vec<bool>,
}

impl QcLdpcCode {
    /// Build a compiled graph from explicit edge lists (shared by base & IR-HARQ extended graphs).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_edges(
        rate_label: String,
        k_bits: usize,
        m_bits: usize,
        n_bits: usize,
        z: usize,
        k_b: usize,
        m_b: usize,
        r_mid: usize,
        base_hd: Vec<i8>,
        edge_c: Vec<usize>,
        edge_v: Vec<usize>,
    ) -> Self {
        let n_edges = edge_c.len();
        let mut c_deg = vec![0usize; m_bits];
        let mut v_deg = vec![0usize; n_bits];
        for e in 0..n_edges {
            c_deg[edge_c[e]] += 1;
            v_deg[edge_v[e]] += 1;
        }

        let mut c_offsets = Vec::with_capacity(m_bits + 1);
        let mut acc = 0usize;
        for &d in &c_deg {
            c_offsets.push(acc);
            acc += d;
        }
        c_offsets.push(acc);

        let mut v_offsets = Vec::with_capacity(n_bits + 1);
        let mut acc_v = 0usize;
        for &d in &v_deg {
            v_offsets.push(acc_v);
            acc_v += d;
        }
        v_offsets.push(acc_v);

        let mut c_cursor = c_offsets[..m_bits].to_vec();
        let mut v_cursor = v_offsets[..n_bits].to_vec();
        let mut c_edges = vec![0usize; n_edges];
        let mut v_edges = vec![0usize; n_edges];
        for e in 0..n_edges {
            let cn = edge_c[e];
            let vn = edge_v[e];
            c_edges[c_cursor[cn]] = e;
            c_cursor[cn] += 1;
            v_edges[v_cursor[vn]] = e;
            v_cursor[vn] += 1;
        }

        Self {
            rate_label,
            rate: (k_bits as f64) / (n_bits as f64),
            n_bits,
            k_bits,
            m_bits,
            z,
            k_b,
            m_b,
            r_mid,
            base_hd,
            n_edges,
            edge_c,
            edge_v,
            c_offsets,
            c_edges,
            v_offsets,
            v_edges,
        }
    }

    /// Encode one codeword (`info_bits.len() == self.k_bits`) -> `self.n_bits` coded bits (`0`/`1`).
    pub fn encode_one(&self, info_bits: &[u8]) -> Vec<u8> {
        assert_eq!(info_bits.len(), self.k_bits);
        let z = self.z;
        let mut s = vec![0u8; self.m_b * z];

        // Syndrome s = H_d * u (mod 2): (P^shift * v)[i] = v[(i + shift) % z]
        for r in 0..self.m_b {
            let s_row = &mut s[r * z..(r + 1) * z];
            for c in 0..self.k_b {
                let sh = self.base_hd[r * self.k_b + c];
                if sh >= 0 {
                    let sh = sh as usize;
                    let u_blk = &info_bits[c * z..(c + 1) * z];
                    for i in 0..z {
                        s_row[i] ^= u_blk[(i + sh) % z] & 1;
                    }
                }
            }
        }

        // Dual-diagonal IRA parity solve
        let mut p = vec![0u8; self.m_b * z];
        for r in 0..self.m_b {
            for i in 0..z {
                p[i] ^= s[r * z + i];
            }
        }
        // p[1] = s[0] ^ roll(p[0], -1)
        for i in 0..z {
            p[z + i] = s[i] ^ p[(i + 1) % z];
        }
        for row in 1..(self.m_b - 1) {
            for i in 0..z {
                let mut val = s[row * z + i] ^ p[row * z + i];
                if row == self.r_mid {
                    val ^= p[i];
                }
                p[(row + 1) * z + i] = val;
            }
        }

        let mut coded = Vec::with_capacity(self.n_bits);
        for &b in info_bits {
            coded.push(b & 1);
        }
        coded.extend_from_slice(&p);
        coded
    }

    /// Encode a batch of `n_cw` codewords (`info_bits.len() == n_cw * self.k_bits`).
    pub fn encode_batch(&self, info_bits: &[u8]) -> Vec<u8> {
        assert_eq!(info_bits.len() % self.k_bits, 0);
        let n_cw = info_bits.len() / self.k_bits;
        let mut out = Vec::with_capacity(n_cw * self.n_bits);
        for cw in 0..n_cw {
            let encoded = self.encode_one(&info_bits[cw * self.k_bits..(cw + 1) * self.k_bits]);
            out.extend_from_slice(&encoded);
        }
        out
    }

    /// Check whether `H * bits^T == 0 (mod 2)` for a single codeword.
    pub fn check_syndrome(&self, bits: &[u8]) -> bool {
        assert_eq!(bits.len(), self.n_bits);
        for cn in 0..self.m_bits {
            let start = self.c_offsets[cn];
            let end = self.c_offsets[cn + 1];
            let mut parity = 0u8;
            for &e in &self.c_edges[start..end] {
                parity ^= bits[self.edge_v[e]] & 1;
            }
            if parity != 0 {
                return false;
            }
        }
        true
    }

    /// Decode a single codeword via Normalized Min-Sum (`nms_alpha = 0.75`).
    pub fn decode_one(
        &self,
        channel_llrs: &[f64],
        max_iter: usize,
        nms_alpha: f64,
        llr_clip: f64,
    ) -> (Vec<u8>, Vec<u8>, Vec<f64>, bool) {
        assert_eq!(channel_llrs.len(), self.n_bits);
        let clip = llr_clip as f32;
        let alpha = nms_alpha as f32;
        let n = self.n_bits;
        let m = self.m_bits;
        let e_len = self.n_edges;

        let mut ch = vec![0.0f32; n];
        for i in 0..n {
            ch[i] = (channel_llrs[i] as f32).clamp(-clip, clip);
        }

        let mut v2c = vec![0.0f32; e_len];
        for e in 0..e_len {
            v2c[e] = ch[self.edge_v[e]];
        }
        let mut c2v = vec![0.0f32; e_len];
        let mut post = ch.clone();
        let mut hard = vec![0u8; n];
        let mut converged = false;

        for _ in 0..max_iter {
            // Check-node update (min1 / min2)
            for cn in 0..m {
                let start = self.c_offsets[cn];
                let end = self.c_offsets[cn + 1];
                let edges = &self.c_edges[start..end];
                if edges.is_empty() {
                    continue;
                }
                let mut tot_neg = false;
                let mut min1 = f32::INFINITY;
                let mut min2 = f32::INFINITY;
                let mut idx1 = 0usize;

                for (pos, &e) in edges.iter().enumerate() {
                    let val = v2c[e];
                    if val < 0.0 {
                        tot_neg = !tot_neg;
                    }
                    let mag = val.abs();
                    if mag < min1 {
                        min2 = min1;
                        min1 = mag;
                        idx1 = pos;
                    } else if mag < min2 {
                        min2 = mag;
                    }
                }

                let scaled_min1 = (alpha * min1).min(clip);
                let scaled_min2 = (alpha * min2).min(clip);
                for (pos, &e) in edges.iter().enumerate() {
                    let neg_i = v2c[e] < 0.0;
                    let out_neg = tot_neg ^ neg_i;
                    let mag = if pos == idx1 { scaled_min2 } else { scaled_min1 };
                    c2v[e] = if out_neg { -mag } else { mag };
                }
            }

            // Variable-node update + hard decision
            for vn in 0..n {
                let start = self.v_offsets[vn];
                let end = self.v_offsets[vn + 1];
                let mut sum = ch[vn];
                for &e in &self.v_edges[start..end] {
                    sum += c2v[e];
                }
                post[vn] = sum;
                hard[vn] = u8::from(sum < 0.0);
            }

            // Syndrome check
            let mut ok = true;
            for cn in 0..m {
                let start = self.c_offsets[cn];
                let end = self.c_offsets[cn + 1];
                let mut parity = 0u8;
                for &e in &self.c_edges[start..end] {
                    parity ^= hard[self.edge_v[e]];
                }
                if parity != 0 {
                    ok = false;
                    break;
                }
            }
            if ok {
                converged = true;
                break;
            }

            // Extrinsic V2C for next iteration
            for e in 0..e_len {
                let vn = self.edge_v[e];
                v2c[e] = (post[vn] - c2v[e]).clamp(-clip, clip);
            }
        }

        let coded_hat = hard;
        let info_hat = coded_hat[..self.k_bits].to_vec();
        let mut ext_llrs = Vec::with_capacity(n);
        for i in 0..n {
            ext_llrs.push(((post[i] - ch[i]) as f64).clamp(-llr_clip, llr_clip));
        }
        (info_hat, coded_hat, ext_llrs, converged)
    }

    /// Decode a batch of `n_cw` codewords (`channel_llrs.len() == n_cw * self.n_bits`).
    pub fn decode_batch(
        &self,
        channel_llrs: &[f64],
        max_iter: usize,
        nms_alpha: f64,
        llr_clip: f64,
    ) -> LdpcDecodeResult {
        assert_eq!(channel_llrs.len() % self.n_bits, 0);
        let n_cw = channel_llrs.len() / self.n_bits;
        let mut info_hat = Vec::with_capacity(n_cw * self.k_bits);
        let mut coded_hat = Vec::with_capacity(n_cw * self.n_bits);
        let mut ext_llrs = Vec::with_capacity(n_cw * self.n_bits);
        let mut converged = Vec::with_capacity(n_cw);

        for cw in 0..n_cw {
            let slice = &channel_llrs[cw * self.n_bits..(cw + 1) * self.n_bits];
            let (ih, ch, ext, conv) = self.decode_one(slice, max_iter, nms_alpha, llr_clip);
            info_hat.extend_from_slice(&ih);
            coded_hat.extend_from_slice(&ch);
            ext_llrs.extend_from_slice(&ext);
            converged.push(conv);
        }
        LdpcDecodeResult {
            info_hat,
            coded_hat,
            ext_llrs,
            converged,
        }
    }
}

fn compile_base_code(rate: CodeRate) -> QcLdpcCode {
    let z = QC_LDPC_Z;
    let k_b = rate.k_b();
    let m_b = rate.m_b();
    let n_b = k_b + m_b;
    let r_mid = m_b / 2;
    let hd = rate.base_hd();

    let mut full_h = vec![-1i8; m_b * n_b];
    for r in 0..m_b {
        for c in 0..k_b {
            full_h[r * n_b + c] = hd[r * k_b + c];
        }
    }
    // Dual-diagonal IRA parity submatrix H_p
    full_h[k_b] = 1;
    full_h[r_mid * n_b + k_b] = 0;
    full_h[(m_b - 1) * n_b + k_b] = 1;
    for j in 1..m_b {
        full_h[(j - 1) * n_b + (k_b + j)] = 0;
        full_h[j * n_b + (k_b + j)] = 0;
    }

    let mut edge_c = Vec::new();
    let mut edge_v = Vec::new();
    for br in 0..m_b {
        for bc in 0..n_b {
            let sh = full_h[br * n_b + bc];
            if sh >= 0 {
                let sh = sh as usize;
                for i in 0..z {
                    edge_c.push(br * z + i);
                    edge_v.push(bc * z + ((i + sh) % z));
                }
            }
        }
    }

    QcLdpcCode::from_edges(
        rate.label().to_owned(),
        k_b * z,
        m_b * z,
        QC_LDPC_N,
        z,
        k_b,
        m_b,
        r_mid,
        hd.to_vec(),
        edge_c,
        edge_v,
    )
}

/// Return a cached static reference to the compiled `N=576` QC-LDPC code for `rate`.
pub fn get_ldpc_code(rate: CodeRate) -> &'static QcLdpcCode {
    static R1_4: OnceLock<QcLdpcCode> = OnceLock::new();
    static R1_3: OnceLock<QcLdpcCode> = OnceLock::new();
    static R1_2: OnceLock<QcLdpcCode> = OnceLock::new();
    static R2_3: OnceLock<QcLdpcCode> = OnceLock::new();
    static R3_4: OnceLock<QcLdpcCode> = OnceLock::new();
    static R5_6: OnceLock<QcLdpcCode> = OnceLock::new();
    match rate {
        CodeRate::R1_4 => R1_4.get_or_init(|| compile_base_code(rate)),
        CodeRate::R1_3 => R1_3.get_or_init(|| compile_base_code(rate)),
        CodeRate::R1_2 => R1_2.get_or_init(|| compile_base_code(rate)),
        CodeRate::R2_3 => R2_3.get_or_init(|| compile_base_code(rate)),
        CodeRate::R3_4 => R3_4.get_or_init(|| compile_base_code(rate)),
        CodeRate::R5_6 => R5_6.get_or_init(|| compile_base_code(rate)),
    }
}
