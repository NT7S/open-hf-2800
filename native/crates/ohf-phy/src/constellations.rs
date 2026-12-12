//! Operational constellations (`pi/2-BPSK`, `QPSK`, `8-PSK`, `16/32/64/128-APSK`) and soft LLR demapping.
//!
//! Direct bit-exact port of `sim/open_hf_sim/constellations.py`.

use std::f64::consts::PI;
use std::sync::OnceLock;

use num_complex::Complex64;

use crate::tables::ConstellationId;

/// Unit-average-energy complex constellation with Gray / 2-opt bit labeling.
#[derive(Debug, Clone)]
pub struct Constellation {
    pub id: ConstellationId,
    pub bits_per_symbol: usize,
    pub points: Vec<Complex64>,
    /// Flat row-major `[M * m]` bit labels in `{0, 1}`.
    pub bit_labels: Vec<u8>,
    pub pi2_rotate: bool,
    /// Precomputed indices for bit `b == 0` and bit `b == 1` (`m` vectors each of length `M/2`).
    mask0_indices: Vec<Vec<usize>>,
    mask1_indices: Vec<Vec<usize>>,
}

impl Constellation {
    pub fn order(&self) -> usize {
        self.points.len()
    }
}

fn gray_code(n: usize) -> Vec<usize> {
    (0..n).map(|i| i ^ (i >> 1)).collect()
}

fn build_bit_labels(order: usize, width: usize) -> (Vec<u8>, Vec<Vec<usize>>, Vec<Vec<usize>>) {
    let mut labels = Vec::with_capacity(order * width);
    let mut m0 = vec![Vec::with_capacity(order / 2); width];
    let mut m1 = vec![Vec::with_capacity(order / 2); width];
    for sym in 0..order {
        for b in 0..width {
            let bit = ((sym >> (width - 1 - b)) & 1) as u8;
            labels.push(bit);
            if bit == 0 {
                m0[b].push(sym);
            } else {
                m1[b].push(sym);
            }
        }
    }
    (labels, m0, m1)
}

fn optimize_quadrant_labels(pts_q0: &[Complex64], n_bits: usize) -> Vec<usize> {
    let m = pts_q0.len();
    let mut order: Vec<usize> = (0..m).collect();
    order.sort_by(|&a, &b| {
        let ra = (pts_q0[a].norm() * 1e6).round() / 1e6;
        let rb = (pts_q0[b].norm() * 1e6).round() / 1e6;
        ra.total_cmp(&rb)
            .then_with(|| pts_q0[a].arg().total_cmp(&pts_q0[b].arg()))
    });

    let gray = gray_code(m);
    let mut labels = vec![0usize; m];
    for (rank, &idx) in order.iter().enumerate() {
        labels[idx] = gray[rank];
    }

    let mut d2 = vec![0.0f64; m * m];
    let mut d2_min = f64::INFINITY;
    for i in 0..m {
        for j in 0..m {
            if i == j {
                d2[i * m + j] = f64::INFINITY;
            } else {
                let v = (pts_q0[i] - pts_q0[j]).norm_sqr();
                d2[i * m + j] = v;
                if v < d2_min {
                    d2_min = v;
                }
            }
        }
    }

    let mut w = vec![0.0f64; m * m];
    for i in 0..m {
        for j in 0..m {
            if i != j {
                w[i * m + j] = (-d2[i * m + j] / (1.5 * d2_min)).exp();
            }
        }
    }

    let popcnt: Vec<f64> = (0..(1usize << n_bits))
        .map(|v| (v.count_ones()) as f64)
        .collect();

    let mut improved = true;
    let mut passes = 0;
    while improved && passes < 8 {
        improved = false;
        passes += 1;
        for i in 0..m {
            for j in (i + 1)..m {
                let li = labels[i];
                let lj = labels[j];
                let mut delta = 0.0f64;
                for k in 0..m {
                    let lk = labels[k];
                    let old_k = popcnt[li ^ lk] * w[i * m + k] + popcnt[lj ^ lk] * w[j * m + k];
                    let new_k = popcnt[lj ^ lk] * w[i * m + k] + popcnt[li ^ lk] * w[j * m + k];
                    delta += new_k - old_k;
                }
                if delta < -1e-12 {
                    labels[i] = lj;
                    labels[j] = li;
                    improved = true;
                }
            }
        }
    }
    labels
}

fn build_quadrant_apsk(
    id: ConstellationId,
    bits_per_symbol: usize,
    ring_counts: &[usize],
    ring_radii: &[f64],
) -> Constellation {
    let mut pts_q0 = Vec::new();
    for (&cnt, &rad) in ring_counts.iter().zip(ring_radii.iter()) {
        assert_eq!(cnt % 4, 0);
        let per_q = cnt / 4;
        let off = (PI / 2.0) / (2.0 * per_q as f64);
        for k in 0..per_q {
            let ang = off + (k as f64) * (PI / 2.0) / (per_q as f64);
            pts_q0.push(Complex64::new(rad * ang.cos(), rad * ang.sin()));
        }
    }
    let intra_bits = bits_per_symbol - 2;
    let q0_lbl = optimize_quadrant_labels(&pts_q0, intra_bits);

    let m = 1usize << bits_per_symbol;
    let mut points = vec![Complex64::new(0.0, 0.0); m];
    for (k, &z) in pts_q0.iter().enumerate() {
        let lbl = q0_lbl[k];
        points[(0b00 << intra_bits) | lbl] = z;
        points[(0b01 << intra_bits) | lbl] = -z.conj();
        points[(0b11 << intra_bits) | lbl] = -z;
        points[(0b10 << intra_bits) | lbl] = z.conj();
    }
    let mean_p: f64 = points.iter().map(|p| p.norm_sqr()).sum::<f64>() / (m as f64);
    let norm = mean_p.sqrt();
    for p in &mut points {
        *p /= norm;
    }
    let (bit_labels, mask0_indices, mask1_indices) = build_bit_labels(m, bits_per_symbol);
    Constellation {
        id,
        bits_per_symbol,
        points,
        bit_labels,
        pi2_rotate: false,
        mask0_indices,
        mask1_indices,
    }
}

fn build_square_qam(id: ConstellationId, bits_per_symbol: usize) -> Constellation {
    let half = bits_per_symbol / 2;
    let side = 1usize << half;
    let gray = gray_code(side);
    let m = 1usize << bits_per_symbol;
    let mut points = vec![Complex64::new(0.0, 0.0); m];
    for i_idx in 0..side {
        let li = -((side as f64) - 1.0) + 2.0 * (i_idx as f64);
        for q_idx in 0..side {
            let lq = -((side as f64) - 1.0) + 2.0 * (q_idx as f64);
            let sym_idx = (gray[i_idx] << half) | gray[q_idx];
            points[sym_idx] = Complex64::new(li, lq);
        }
    }
    let mean_p: f64 = points.iter().map(|p| p.norm_sqr()).sum::<f64>() / (m as f64);
    let norm = mean_p.sqrt();
    for p in &mut points {
        *p /= norm;
    }
    let (bit_labels, mask0_indices, mask1_indices) = build_bit_labels(m, bits_per_symbol);
    Constellation {
        id,
        bits_per_symbol,
        points,
        bit_labels,
        pi2_rotate: false,
        mask0_indices,
        mask1_indices,
    }
}

fn build_constellation(id: ConstellationId) -> Constellation {
    match id {
        ConstellationId::Pi2Bpsk => {
            let points = vec![Complex64::new(1.0, 0.0), Complex64::new(-1.0, 0.0)];
            let (bit_labels, mask0_indices, mask1_indices) = build_bit_labels(2, 1);
            Constellation {
                id,
                bits_per_symbol: 1,
                points,
                bit_labels,
                pi2_rotate: true,
                mask0_indices,
                mask1_indices,
            }
        }
        ConstellationId::Qpsk => build_square_qam(id, 2),
        ConstellationId::Psk8 => {
            let gray = gray_code(8);
            let mut points = vec![Complex64::new(0.0, 0.0); 8];
            for k in 0..8 {
                let ang = 2.0 * PI * (k as f64) / 8.0 + PI / 8.0;
                points[gray[k]] = Complex64::new(ang.cos(), ang.sin());
            }
            let (bit_labels, mask0_indices, mask1_indices) = build_bit_labels(8, 3);
            Constellation {
                id,
                bits_per_symbol: 3,
                points,
                bit_labels,
                pi2_rotate: false,
                mask0_indices,
                mask1_indices,
            }
        }
        ConstellationId::Apsk16 => build_quadrant_apsk(id, 4, &[4, 12], &[1.0, 2.85]),
        ConstellationId::Apsk32 => build_quadrant_apsk(id, 5, &[4, 12, 16], &[1.0, 2.72, 4.87]),
        ConstellationId::Apsk64 => {
            build_quadrant_apsk(id, 6, &[4, 12, 20, 28], &[1.0, 2.65, 4.35, 6.10])
        }
        ConstellationId::Apsk128 => build_quadrant_apsk(
            id,
            7,
            &[8, 16, 24, 32, 48],
            &[1.0, 2.15, 3.35, 4.65, 6.20],
        ),
    }
}

/// Return a cached static reference to one of the 7 operational constellations.
pub fn get_constellation(id: ConstellationId) -> &'static Constellation {
    static C_PI2: OnceLock<Constellation> = OnceLock::new();
    static C_QPSK: OnceLock<Constellation> = OnceLock::new();
    static C_8PSK: OnceLock<Constellation> = OnceLock::new();
    static C_16: OnceLock<Constellation> = OnceLock::new();
    static C_32: OnceLock<Constellation> = OnceLock::new();
    static C_64: OnceLock<Constellation> = OnceLock::new();
    static C_128: OnceLock<Constellation> = OnceLock::new();
    match id {
        ConstellationId::Pi2Bpsk => C_PI2.get_or_init(|| build_constellation(id)),
        ConstellationId::Qpsk => C_QPSK.get_or_init(|| build_constellation(id)),
        ConstellationId::Psk8 => C_8PSK.get_or_init(|| build_constellation(id)),
        ConstellationId::Apsk16 => C_16.get_or_init(|| build_constellation(id)),
        ConstellationId::Apsk32 => C_32.get_or_init(|| build_constellation(id)),
        ConstellationId::Apsk64 => C_64.get_or_init(|| build_constellation(id)),
        ConstellationId::Apsk128 => C_128.get_or_init(|| build_constellation(id)),
    }
}

/// Map MSB-first binary slice (length divisible by `bits_per_symbol`) to complex symbols.
pub fn map_bits(bits: &[u8], c: &Constellation, start_index: usize) -> Vec<Complex64> {
    let m = c.bits_per_symbol;
    assert_eq!(bits.len() % m, 0, "bit length {} not divisible by m={}", bits.len(), m);
    let n_sym = bits.len() / m;
    let mut out = Vec::with_capacity(n_sym);
    for s in 0..n_sym {
        let mut idx = 0usize;
        for b in 0..m {
            idx = (idx << 1) | ((bits[s * m + b] & 1) as usize);
        }
        let mut sym = c.points[idx];
        if c.pi2_rotate && ((s + start_index) & 1) == 1 {
            sym = Complex64::new(-sym.im, sym.re);
        }
        out.push(sym);
    }
    out
}

/// Hard-decision nearest-neighbor demapper returning MSB-first `u8` bits in `{0, 1}`.
pub fn demap_hard(symbols: &[Complex64], c: &Constellation, start_index: usize) -> Vec<u8> {
    let m = c.bits_per_symbol;
    let mut bits = Vec::with_capacity(symbols.len() * m);
    for (s, &raw) in symbols.iter().enumerate() {
        let y = if c.pi2_rotate && ((s + start_index) & 1) == 1 {
            Complex64::new(raw.im, -raw.re)
        } else {
            raw
        };
        let mut best_idx = 0usize;
        let mut best_d2 = f64::INFINITY;
        for (idx, &p) in c.points.iter().enumerate() {
            let d2 = (y - p).norm_sqr();
            if d2 < best_d2 {
                best_d2 = d2;
                best_idx = idx;
            }
        }
        bits.extend_from_slice(&c.bit_labels[best_idx * m..(best_idx + 1) * m]);
    }
    bits
}

/// Max-log bit LLR demapper: `LLR(b) = log(P(b=0|y) / P(b=1|y))` (positive => bit 0).
pub fn demap_llr_max_log(
    symbols: &[Complex64],
    noise_var: &[f64],
    c: &Constellation,
    start_index: usize,
    llr_clip: f64,
) -> Vec<f64> {
    assert_eq!(symbols.len(), noise_var.len());
    let m = c.bits_per_symbol;
    let n_sym = symbols.len();
    let mut llrs = vec![0.0f64; n_sym * m];

    if m == 1 {
        for s in 0..n_sym {
            let raw = symbols[s];
            let y = if c.pi2_rotate && ((s + start_index) & 1) == 1 {
                Complex64::new(raw.im, -raw.re)
            } else {
                raw
            };
            let nv = noise_var[s].max(1e-9);
            let mut val = 4.0 * y.re / nv;
            if llr_clip > 0.0 {
                val = val.clamp(-llr_clip, llr_clip);
            }
            llrs[s] = val;
        }
        return llrs;
    }

    let order = c.order();
    let mut metrics = vec![0.0f64; order];
    for s in 0..n_sym {
        let y = symbols[s];
        let inv_nv = -1.0 / noise_var[s].max(1e-9);
        for (k, &p) in c.points.iter().enumerate() {
            let dr = y.re - p.re;
            let di = y.im - p.im;
            metrics[k] = (dr * dr + di * di) * inv_nv;
        }
        for b in 0..m {
            let mut max0 = f64::NEG_INFINITY;
            for &k in &c.mask0_indices[b] {
                if metrics[k] > max0 {
                    max0 = metrics[k];
                }
            }
            let mut max1 = f64::NEG_INFINITY;
            for &k in &c.mask1_indices[b] {
                if metrics[k] > max1 {
                    max1 = metrics[k];
                }
            }
            let mut val = max0 - max1;
            if llr_clip > 0.0 {
                val = val.clamp(-llr_clip, llr_clip);
            }
            llrs[s * m + b] = val;
        }
    }
    llrs
}

#[inline]
fn logaddexp_zero(x: f64) -> f64 {
    if x > 0.0 {
        x + (-x).exp().ln_1p()
    } else {
        x.exp().ln_1p()
    }
}

/// Compute soft symbol mean `E[x]` and variance `Var(x)` from bit LLRs for Iterative Turbo-FDE.
pub fn soft_symbols_from_llrs(
    llrs: &[f64],
    c: &Constellation,
    start_index: usize,
) -> (Vec<Complex64>, Vec<f64>) {
    let m = c.bits_per_symbol;
    assert_eq!(llrs.len() % m, 0);
    let n_sym = llrs.len() / m;
    let mut mean = Vec::with_capacity(n_sym);
    let mut var = Vec::with_capacity(n_sym);

    if m == 1 {
        for (s, &llr_s) in llrs.iter().enumerate().take(n_sym) {
            let l = llr_s.clamp(-20.0, 20.0);
            let mu_re = (0.5 * l).tanh();
            let v = (1.0 - mu_re * mu_re).max(1e-6);
            let mut mu = Complex64::new(mu_re, 0.0);
            if c.pi2_rotate && ((s + start_index) & 1) == 1 {
                mu = Complex64::new(-mu.im, mu.re);
            }
            mean.push(mu);
            var.push(v);
        }
        return (mean, var);
    }

    let order = c.order();
    let mut log_p0 = [0.0f64; 8];
    let mut log_p1 = [0.0f64; 8];
    let mut log_ps = vec![0.0f64; order];

    for s in 0..n_sym {
        for b in 0..m {
            let l = llrs[s * m + b].clamp(-20.0, 20.0);
            log_p0[b] = -logaddexp_zero(-l);
            log_p1[b] = -logaddexp_zero(l);
        }
        let mut max_lp = f64::NEG_INFINITY;
        for (k, lp_slot) in log_ps.iter_mut().enumerate().take(order) {
            let mut lp = 0.0f64;
            for b in 0..m {
                lp += if c.bit_labels[k * m + b] == 0 {
                    log_p0[b]
                } else {
                    log_p1[b]
                };
            }
            *lp_slot = lp;
            if lp > max_lp {
                max_lp = lp;
            }
        }
        let mut sum_p = 0.0f64;
        let mut acc_mu = Complex64::new(0.0, 0.0);
        let mut acc_e2 = 0.0f64;
        for (&lp, &pt) in log_ps.iter().zip(c.points.iter()).take(order) {
            let pk = (lp - max_lp).exp();
            sum_p += pk;
            acc_mu += pt * pk;
            acc_e2 += pt.norm_sqr() * pk;
        }
        let inv_s = 1.0 / sum_p.max(1e-30);
        let mu = acc_mu * inv_s;
        let e2 = acc_e2 * inv_s;
        let v = (e2 - mu.norm_sqr()).max(1e-6);
        mean.push(mu);
        var.push(v);
    }

    (mean, var)
}
