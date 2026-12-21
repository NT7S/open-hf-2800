//! `ohf-bench` — Deterministic virtual-time two-station HF QSO benchmark, 4-rung
//! Gap-to-Capacity engine (Shannon -> Genie-PHY -> Genie-L2 -> Actual), propagation/space-weather
//! envelope estimator, passive ZC-UW WAV channel sounder, and on-air QSO scorecard.

pub mod busy_sim;
pub mod capacity;
pub mod channel;
pub mod harness;
pub mod prop;
pub mod prop_sim;
pub mod scorecard;
