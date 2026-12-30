//! `ohf-igate` — Opt-in reporting & telemetry fan-out gateway for `open-hf-2800`.
//!
//! Fans out decoded Deep-SNR (`OHFD30` / `OHFD60` / `OHFD120`) frames and `StreamId::Aprs`
//! TNC2 packets to the external network suited to each job:
//! - **PSKReporter** (IPFIX/UDP, forwarded via `ohf-modemd`'s existing reporter): propagation spots
//! - **APRS-IS** (`rotate.aprs2.net:14580`): Beacon, Balloon, Weather, `T#` telemetry, ShortText,
//!   ExtendedCall, PrecisionPos, and `StreamId::Aprs` TNC2 frames
//! - **SondeHub Amateur** (`PUT https://api.v2.sondehub.org/amateur/telemetry`): schema 1 balloon
//!   telemetry with sensor fields, SNR, and frequency
//!
//! All sinks are strictly opt-in (off by default). Secrets (`aprs_passcode`) are never logged.

pub mod aprs;
pub mod directory;
pub mod fanout;
pub mod model;
pub mod sondehub;

pub use aprs::{
    format_aprs_login, format_ohfd_aprs_packet, format_tnc2_relay_packet, is_public_aprs_host,
    AprsIsTransport, TcpAprsIsTransport, DEFAULT_APRS_HOST, DEFAULT_APRS_PORT,
};
pub use directory::{
    canonical_ohfd_band_for_rx_freq, claim_spot_ack, complete_spot_ack, format_directory_heartbeat,
    format_directory_spot, format_directory_spot_with_token, format_directory_telemetry,
    is_canonical_ohfd_rx_freq, is_canonical_ohfd_spot_rf_freq, is_public_directory_url,
    validate_directory_base_url, CurlHttpPostTransport, DialFreqSourceFn, DialsFreqSourceFn,
    DirectoryCallsignSourceFn, DirectoryConfig, HttpPostTransport, OhfdDirectoryClient,
    SpotAckItem, CANONICAL_OHFD_DIALS_HZ, DEFAULT_DIRECTORY_HEARTBEAT_SEC,
    OHFD_CANONICAL_AUDIO_CENTER_HZ, OHFD_DIAL_MATCH_TOLERANCE_HZ,
};
pub use fanout::{
    CallsignSourceFn, IgateConfig, IgateEventSink, IgateStatsSnapshot, OhfIgate, PskForwardFn,
    DEFAULT_DEDUPE_SEC,
};
pub use model::{aprs_passcode, grid_to_lat_lon, OhfdDecodeEvent};
pub use sondehub::{
    format_sondehub_payload, is_public_sondehub_url, CurlHttpPutTransport, HttpPutTransport,
    DEFAULT_SONDEHUB_URL,
};
