//! Rung 2A: Polyanskiy-Poor-Verdu (2010) finite-blocklength normal approximation for
//! `open-hf-2800`'s `N = 576`-bit QC-LDPC codewords and UW pilot overhead.
//!
//! Re-exported from `ohf_proto::capacity` so `ohf-bench` and `ohf-app` share one implementation.

pub use ohf_proto::capacity::{
    ohf_ppv_ceiling_bps, ohf_ppv_from_h_profile_db, ppv_finite_block_bps, DEFAULT_TARGET_BLER,
    OHF_LDPC_N_BITS,
};
