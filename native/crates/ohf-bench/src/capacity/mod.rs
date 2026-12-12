pub mod attribution;
pub mod finite_block;
pub mod genie;
pub mod shannon;

pub use attribution::{build_scorecard, LossBudget, QsoScorecard, ScorecardInputs};
pub use finite_block::{ohf_ppv_ceiling_bps, ppv_finite_block_bps, DEFAULT_TARGET_BLER, OHF_LDPC_N_BITS};
pub use genie::{
    data_burst_wire_and_app_bytes, effective_post_eq_sinr_db, evaluate_genie_ceilings,
    exact_burst_duration_sec, gear_phy_bps, gear_rv0_success_prob, sack_wire_bytes, GenieEstimate,
};
pub use shannon::{
    effective_eb_n0_db, shannon_awgn_bps, shannon_fading_bps, shannon_from_h_profile_db,
    REF_NOISE_BW_HZ,
};
