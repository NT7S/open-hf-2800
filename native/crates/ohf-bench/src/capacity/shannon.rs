//! Rung 1: Exact AWGN and frequency-selective fading Shannon capacity calculators + `Eb/N0`.
//!
//! Re-exported from `ohf_proto::capacity` so `ohf-bench` and `ohf-app` share one implementation.

pub use ohf_proto::capacity::{
    effective_eb_n0_db, shannon_awgn_bps, shannon_fading_bps, shannon_from_h_profile_db,
    REF_NOISE_BW_HZ,
};
