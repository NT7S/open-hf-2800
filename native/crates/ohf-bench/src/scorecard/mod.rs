pub mod bundle;
pub mod report;
pub mod sounder;
pub mod twin;

pub use bundle::{
    grade_on_air_qso, grade_on_air_sessions, load_session_input, load_session_jsonl,
    parse_session_jsonl_str, split_session_log, synthesize_metadata_from_hints,
    synthesize_peer_rx_from_tx_log, BundleReportHints, GradeOptions, OnAirGradeReport,
    ParsedAcmStep, ParsedRxEvent, ParsedSessionLog, ParsedTxEvent, QsoMetadata,
    DEFAULT_MAX_IDLE_GAP_SEC,
};
pub use report::{format_markdown_report, format_terminal_table, render_html_report};
pub use sounder::{default_usb_carrier_hz, extract_empirical_trace_from_wav, read_wav_mono_16bit};
pub use twin::{run_digital_twin, DigitalTwinComparison};
