//! Deterministic PRNG (`Xoshiro256++` seeded via `SplitMix64`) with standard normal,
//! complex circular Gaussian, Poisson, and Fisher-Yates permutation samplers.
//!
//! Zero external RNG crate dependencies so simulation results are bit-for-bit reproducible
//! across platforms and Rust toolchain upgrades.

use std::f64::consts::TAU;

use num_complex::Complex64;

#[derive(Debug, Clone)]
pub struct Rng64 {
    s: [u64; 4],
    spare_normal: Option<f64>,
}

fn splitmix64(x: &mut u64) -> u64 {
    *x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

impl Rng64 {
    pub fn from_seed(seed: u64) -> Self {
        let mut x = seed ^ 0x4F48_4632_3830_3055; // "OHF2800U"
        let s = [
            splitmix64(&mut x),
            splitmix64(&mut x),
            splitmix64(&mut x),
            splitmix64(&mut x),
        ];
        Self {
            s,
            spare_normal: None,
        }
    }

    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        let result = (self.s[0].wrapping_add(self.s[3]))
            .rotate_left(23)
            .wrapping_add(self.s[0]);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        result
    }

    /// Uniform float in `[0.0, 1.0)`.
    #[inline]
    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
    }

    /// Uniform float in `[lo, hi)`.
    #[inline]
    pub fn uniform(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.next_f64()
    }

    /// Standard normal `N(0, 1)` via Box-Muller transform.
    #[inline]
    pub fn standard_normal(&mut self) -> f64 {
        if let Some(z) = self.spare_normal.take() {
            return z;
        }
        let u1 = self.next_f64().max(1e-15);
        let u2 = self.next_f64();
        let r = (-2.0 * u1.ln()).sqrt();
        let theta = TAU * u2;
        self.spare_normal = Some(r * theta.sin());
        r * theta.cos()
    }

    /// Complex circularly symmetric Gaussian `CN(0, variance)`.
    #[inline]
    pub fn complex_normal(&mut self, variance: f64) -> Complex64 {
        let std_1d = (variance.max(0.0) * 0.5).sqrt();
        Complex64::new(
            std_1d * self.standard_normal(),
            std_1d * self.standard_normal(),
        )
    }

    /// Poisson random variate with mean `lambda >= 0` (Knuth algorithm for small lambda,
    /// rejection / normal fallback for larger lambda).
    pub fn poisson(&mut self, lambda: f64) -> u32 {
        if !lambda.is_finite() || lambda <= 0.0 {
            return 0;
        }
        if lambda < 30.0 {
            let l = (-lambda).exp();
            let mut k = 0u32;
            let mut p = 1.0f64;
            loop {
                k += 1;
                p *= self.next_f64().max(1e-15);
                if p <= l {
                    return k - 1;
                }
            }
        }
        // Normal approximation for large lambda (not hit by Middleton Class A A <= 1)
        let z = (lambda + lambda.sqrt() * self.standard_normal()).round();
        z.max(0.0).min(u32::MAX as f64) as u32
    }

    /// In-place Fisher-Yates shuffle.
    pub fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = (self.next_u64() as usize) % (i + 1);
            slice.swap(i, j);
        }
    }

    /// Fill a buffer with deterministic incompressible bytes (for RF benchmark payloads).
    pub fn fill_bytes(&mut self, dst: &mut [u8]) {
        let mut i = 0;
        while i < dst.len() {
            let v = self.next_u64().to_le_bytes();
            let n = (dst.len() - i).min(8);
            dst[i..i + n].copy_from_slice(&v[..n]);
            i += n;
        }
    }
}
