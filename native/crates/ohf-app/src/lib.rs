//! `ohf-app` — UI-agnostic client controller, daemon supervisor, ADIF logger & waterfall store.

pub mod adif;
pub mod advisor;
pub mod audio_select;
pub mod client;
#[doc(hidden)]
pub mod testkit;
pub mod coaching;
pub mod config;
pub mod diagnostics;
pub mod nodes;
pub mod ohfd_hop;
pub mod ohfd_seq;
pub mod parity;
pub mod pota_qso;
pub mod profiles_sync;
pub mod qsl;
pub mod state;
pub mod supervisor;
pub mod updater;
pub mod waterfall;

pub use serde_json;

pub use adif::{
    calling_preset_mode_badge, calling_preset_short_label, effective_rf_freq_hz, freq_to_band,
    parse_qsy_input_for_profile, parse_qsy_input_hz, QsoLogEntry, CALLING_BAND_PRESETS,
};
pub use advisor::{
    advise_bands, collect_live_spots, extract_prop_features, fetch_noaa_solar_indices,
    format_advisor_report_lines, great_circle_path, heuristic_band_score, maidenhead_to_latlon,
    normalize_grid, parse_noaa_f107_json, parse_noaa_kp_json, resolve_target, solar_elevation_deg,
    BandAdvice, BandAdvisorReport, BandEvidence, PropGbdtModel, PropGbdtNode, ResolvedTarget,
    SolarIndices, SolarSource, SpotObservation, NOAA_F107_URL, NOAA_KP_URL, PROP_FEATURE_NAMES,
    PROP_MODEL_VERSION, PROP_NUM_FEATURES, PROP_OPEN_MODEL, PROP_SNR_MODEL,
};
pub use parity::{verify_frontend_parity, FeatureSupport, FrontendParity, UiFeature};
pub use pota_qso::{
    base_callsign, build_pota_ohfd_self_spot_payload, compute_activation_stats,
    compute_fast_qso_guidance, decode_qso_payload, extract_activity_ref, format_field_cq_text,
    infer_sig_from_ref, is_dupe_qso, is_dupe_qso_with_peer_ref, narrow_slot_index,
    recommended_retry_timeout_sec, same_base_callsign, same_station_callsign,
    select_narrow_qso_gear, ActivationStats, ActiveFastQso, DecodedQsoPayload, FastQsoAckPhase,
    FastQsoGuidance, FastQsoNextAction, FieldQsoMode, FieldQsoRole, NarrowQsoGear, PileupEntry,
    PotaQsoConfig, PotaQsoState, QsoMessage, QsoProgressStep, QsoStepState,
    ACTIVATOR_CLASSIC_COOLDOWN_SECS, DEFAULT_FAST_QSO_RETRIES, HUNTER_CLASSIC_COOLDOWN_SECS,
    HUNTER_QACK_STANDBY_SECS, MAX_FAST_QSO_RETRIES, MAX_PILEUP_QUEUE,
};
pub use profiles_sync::{
    default_profiles_dir, parse_and_verify_manifest, sha256_hex, sync_verified_profiles_online,
    sync_verified_profiles_with_fetcher, verify_sha256_hex, ProfileSyncState,
    PROFILES_MANIFEST_URL, PROFILES_RAW_BASE_URL,
};
pub use coaching::{
    compute_passband_edges, if_rolloff_shape, summarize_channel_health, ChannelHealthSummary,
    CoachingMonitor, CoachingSnapshot, HealthLevel, IfFilterDetector, IfRolloffShape,
    NarrowFilterAlert, PassbandEdgeStats, SessionEfficiencySummary, TxDriveAlert,
};
pub use config::{
    normalize_profile_opt, restart_required_settings_diff, sanitize_profile, ClientConfig,
    ColormapKind, DaemonMode, OhfdTxPowerMode, PttKind, DEFAULT_MAX_FAILED_WAVS,
    DEFAULT_RAPID_QSO_CQ,
};
pub use diagnostics::{
    build_github_issue_url, build_mailto_url, capture_diagnostics_snapshot,
    export_diagnostics_bundle, export_diagnostics_bundle_to, format_plain_summary,
    reports_dir, write_diagnostics_bundle, DiagnosticReportInput, DiagnosticsSnapshot,
    ExportedBundle, ReportKind, DEFAULT_REPORT_EMAIL,
};
pub use nodes::{
    evaluate_acds_compliance, fetch_live_nodes, parse_live_nodes_json, validate_live_node_dial,
    validate_responder_schedule, AcdsComplianceLevel, AcdsComplianceStatus, LiveNodeEntry,
    LiveNodesSnapshot, DEFAULT_LIVE_NODES_URL,
};
pub use ohfd_hop::{
    classify_solar_period, coordinated_utc_slot, coordinated_utc_slot_ms, format_hop_dwell_label,
    pick_next_hop_band, plan_dwell_tx_delay_sec, resolve_hop_candidates, score_bands_for_ml_hop,
    HopSelection, OhfdHopBandConfig, OhfdHopCandidate, OhfdHopConfig, OhfdHopMode, OhfdHopPhase,
    OhfdHopStatus, SolarPeriod, OHFD_HOP_ALL_BANDS, OHFD_HOP_CANONICAL_UTC_BANDS,
    OHFD_HOP_DEFAULT_DWELL_SEC, OHFD_HOP_DEFAULT_SETTLE_SEC, OHFD_HOP_LISTEN_IN_MIN_SEC,
    OHFD_HOP_MANUAL_QSY_TOL_HZ, OHFD_HOP_MAX_DWELL_SEC, OHFD_HOP_MAX_SETTLE_SEC,
    OHFD_HOP_MIN_DWELL_SEC, OHFD_HOP_MIN_SETTLE_SEC, OHFD_HOP_POST_TX_GUARD_SEC,
    OHFD_HOP_QSY_GRACE_SEC,
};
pub use ohfd_seq::{
    compute_step_drive_and_power, next_jitter_sec, ohfd_tier_duration_sec,
    ohfd_tier_max_offset_hz, seed_jitter_rng, OhfdOffsetPlan, OhfdPowerStep, OhfdRepeatConfig,
    OhfdRepeatPhase, OhfdRepeatStatus, OhfdTierPlan, OHFD_REPEAT_BUSY_RETRY_SEC,
    OHFD_REPEAT_MAX_GAP_SEC, OHFD_REPEAT_MAX_JITTER_SEC, OHFD_REPEAT_MIN_GAP_SEC,
};
pub use qsl::{
    build_qsl_context, ensure_qsl_templates_seeded, import_qsl_template, list_qsl_templates,
    load_qsl_template_text, render_qsl_for_state, render_qsl_template, QslRenderResult,
    QslTemplateEntry, AGENT_INSTRUCTIONS_FILENAME, AGENT_INSTRUCTIONS_MD,
    DEFAULT_QSL_TEMPLATE, DEFAULT_TEMPLATE_FILENAME,
};
pub use state::{
    dgram_state_from_link_status, format_compact_age_secs, format_rapid_qso_cq, format_rf_freq_mhz,
    pack_file_stream_payload, rapid_qso_gear, read_bulletin_file, sync_auto_cq_text,
    telemetry_wake_interval, ActiveTncPorts, AppController, AppState, AutoCqStatus, BulletinItem,
    ChatMessage, ChatTxStatus, ConnectionState, FileTransferItem, HeardEntry, OhfdRxRecord,
    OhfdTxRecord, PendingQsyConfirm, PendingQsyPrompt, QsoFeedItem, TalkgroupMessage,
    TelemetryWakePacer, TransferDir, NARROW_QSO_GEAR, SOFTWARE_RENDERER_MAX_WAKE_FPS,
};
pub use updater::{
    detect_install_kind, ApplyUpdateResult, InstallKind, LinuxPkgManager, ReleaseAsset,
    ReleaseInfo, UpdateCheckOutcome, UpdateState, CURRENT_VERSION, GITHUB_RELEASES_PAGE,
};
pub use waterfall::{
    colormap_rgb, downsample_u8_max, OhfdWaterfallStore, StampedOhfdTag, WaterfallStore,
    OHFD_WF_BINS, OHFD_WF_HISTORY_ROWS, WATERFALL_BINS, WATERFALL_HISTORY_ROWS,
};

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_proto::{dbfs_to_u8, FftRow, AUDIO_FS_HZ};

    /// Full `LinkStatus` with neutral values for tests (hoisted for reuse, PR #100 review).
    pub(crate) fn blank_link_status() -> ohf_proto::LinkStatus {
        ohf_proto::LinkStatus {
            callsign: "K5PO".into(),
            state: "IDLE".into(),
            peer: None,
            session_id: 0,
            last_disconnect_reason: None,
            tx_gear: "G2".into(),
            tx_bps: 700,
            narrow_only: false,
            narrow_locked: false,
            unattended: false,
            regulatory_blocks: 0,
            channel_busy: false,
            ignore_busy: false,
            session_carrier_hz: 1500.0,
            narrow_slots_hz: vec![],
            monitor_dgrams: false,
            dial_freq_hz: Some(14_115_000.0),
            cat_live: Some(true),
            cat_rig_model: Some(2036),
            cat_rig_name: Some("SmartSDR".into()),
            tx_waiting_busy: false,
            tx_waiting_desc: None,
            tx_waiting_sec: None,
            tx_hold: false,
            tx_expire_sec: None,
            busy_sensitivity: None,
            busy_threshold_offset_db: None,
            tx_pending: vec![],
            tx_history: vec![],
            rx_snr_db: None,
            rx_evm_db: None,
            tx_check: ohf_proto::TxCheckStatus {
                state: "waiting".into(),
                reports: 0,
                strong_reports: 0,
                best_evm_db: None,
                best_peer: None,
                best_gear: None,
                best_utc: None,
                poor_suspected: false,
                hint: None,
            },
            rx_cfo_hz: 0.0,
            hum_freq_hz: 0.0,
            delay_spread_ms: 0.0,
            doppler_coherence: 0.0,
            tx_queue_bytes: 0,
            pending_dgrams: 0,
            pending_beacons: 0,
            heard_count: 0,
            in_flight_seq: None,
            in_flight_rv: None,
            frames_tx: 0,
            frames_rx: 0,
            harq_repairs_tx: 0,
            harq_repairs_rx: 0,
            bytes_tx_app: 0,
            bytes_rx_app: 0,
            bytes_tx_wire: 0,
            stream_tx_acked: std::collections::BTreeMap::new(),
            stream_tx_queued: std::collections::BTreeMap::new(),
            stream_tx_unacked: std::collections::BTreeMap::new(),
            capabilities: vec![],
            peer_capabilities: vec![],
            beacon_enabled: false,
            beacon_grid: String::new(),
            beacon_interval_sec: 0.0,
            id_count: 0,
            id_due_in_sec: 540.0,
            cw_id_enabled: true,
            cw_id_tx_count: 0,
            calibrating_tx: false,
            tx_gain: None,
            rx_audio_drops: 0,
            rx_queue_depth: 0,
            rx_scans_shed: 0,
            rx_scans_shed_recent: 0,
            rx_audio_stalls: 0,
            rx_audio_stalled: false,
            rx_audio_silent: false,
            tx_audio_errors: 0,
            last_tx_audio_error: None,
            rx_channel_seq: 0,
            rx_doppler_hz: 0.0,
            rx_blanked_frac: 0.0,
            rx_h_profile_db: vec![],
            rx_h_profile_wide: false,
            peer_report_seq: 0,
            peer_rx_snr_db: None,
            peer_rx_evm_db: None,
            peer_tx_gear: None,
            profile_id: "us-fcc".into(),
            profile_name: "United States (FCC Part 97)".into(),
            enforce_bandplan: false,
            bandplan_advisory: None,
            nav_remaining_sec: 0.0,
            nav_source: None,
            csma_backoff_sec: 0.0,
            accept_inbound_connects: true,
            joined_talkgroups: vec![],
            relay_enabled: false,
            relay_tx_count: 0,
            qsy_state: "idle".into(),
            qsy_qid: None,
            qsy_target_hz: None,
            qsy_old_hz: None,
            qsy_remaining_sec: 0.0,
            qsy_cross_band: false,
            qsy_reason: None,
            qsy_advisory: None,
            qsy_auto_same_band: true,
            qsy_auto_bands: vec![],
            pskreporter_active: None,
        ohfd_enabled: None,
        ohfd_center_hz: None,
        ohfd_rx_count: 0,
        ohfd_tx_count: 0,
        ohfd_tx_active: false,
        ohfd_tx_backoff_supported: false,
        ohfd_last_scan_ms: None,
        ohfd_last_error: None,
        ohfd_log_path: None,
        igate_active: None,
        igate_aprs_sent: 0,
        igate_sondehub_sent: 0,
        igate_psk_forwarded: 0,
        igate_last_error: None,
        igate_aprs_passcode_set: None,
        ml_telemetry_enabled: None,
        ml_telemetry_include_audio: false,
        ml_telemetry_uploaded: 0,
        ml_telemetry_queued: 0,
        ml_telemetry_last_upload_utc: None,
        ml_telemetry_last_error: None,
        acm_mode: None,
        ml_acm_model_version: None,
        busy_ml_mode: None,
        ml_busy_model_version: None,
        responder_enabled: false,
        }
    }

    #[test]
    fn waterfall_ring_updates_spectrum_and_peak_hold() {
        let mut wf = WaterfallStore::new(308, 64);
        let mut bins = vec![dbfs_to_u8(-90.0); 308];
        bins[128] = dbfs_to_u8(-20.0);
        wf.push_fft_row(
            &FftRow {
                ts_us: 1_000_000,
                fs_hz: AUDIO_FS_HZ,
                fft_size: 4096,
                bin_start: 0,
                state_flags: 0,
                rx_rms_dbfs: -45.0,
                rx_peak_dbfs: -20.0,
                tx_rms_dbfs: -120.0,
                bins,
            },
            0.5,
        );
        assert_eq!(wf.total_rows, 1);
        assert_eq!(wf.write_row, 1);
        assert!(wf.peak_hold_db[128] > -21.0);
    }

    #[test]
    fn adif_record_formats_cleanly() {
        let rec = QsoLogEntry {
            call: "nt7s".into(),
            utc: chrono::DateTime::parse_from_rfc3339("2026-12-06T21:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
            freq_hz: Some(14_115_000.0),
            submode: "OHF2800".into(),
            rst_sent: "+18".into(),
            rst_rcvd: "+15".into(),
            gridsquare: "CN85kc".into(),
            comment: "POTA K-1234".into(),
            ..Default::default()
        };
        let adif = rec.format_adif_record();
        assert!(adif.contains("<CALL:4>NT7S"));
        assert!(adif.contains("<BAND:3>20m"));
        assert!(adif.contains("<SUBMODE:7>OHF2800"));
        assert!(adif.ends_with("<EOR>\n"));
    }

    #[test]
    fn file_payload_packer_matches_stream2_wire_header() {
        let tmp = std::env::temp_dir().join("ohf_app_test_file.txt");
        std::fs::write(&tmp, b"Hello HF 73!").unwrap();
        let (packed, name, sha, size) = pack_file_stream_payload(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(name, "ohf_app_test_file.txt");
        assert_eq!(size, 12);
        assert_eq!(sha.len(), 64);
        let meta_len = u32::from_be_bytes(packed[0..4].try_into().unwrap()) as usize;
        assert_eq!(packed.len(), 4 + meta_len + 12);
        assert_eq!(&packed[4 + meta_len..], b"Hello HF 73!");
    }

    #[test]
    fn file_packer_refuses_files_over_transfer_limit() {
        let limit = ohf_proto::MAX_FILE_SIZE_BYTES as u64;
        assert!(state::check_file_size_limit(limit).is_ok());
        let err = state::check_file_size_limit(limit + 1).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("16 MiB"), "{err}");

        // Sparse file reporting MAX + 1 bytes: refused before being read
        let tmp = std::env::temp_dir().join(format!("ohf_app_big_{}.bin", std::process::id()));
        std::fs::File::create(&tmp).unwrap().set_len(limit + 1).unwrap();
        let res = pack_file_stream_payload(&tmp);
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(res.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn diagnostics_bundle_packs_json_logs_and_wavs() {
        let tmp = std::env::temp_dir().join("ohf_diag_bundle_test");
        let _ = std::fs::remove_dir_all(&tmp);
        let log_dir = tmp.join("logs");
        let wav_dir = log_dir.join("failed_bursts");
        std::fs::create_dir_all(&wav_dir).unwrap();
        std::fs::write(
            log_dir.join("ohf_session_NT7S_20261207.jsonl"),
            b"{\"kind\":\"startup\"}\n",
        )
        .unwrap();
        std::fs::write(wav_dir.join("fail_001.wav"), b"RIFF0000WAVE").unwrap();

        let cfg = ClientConfig {
            callsign: "NT7S-1".into(),
            log_dir: log_dir.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let st = AppState::new(cfg, Some("test".into()));
        let mut dlogs = std::collections::VecDeque::new();
        dlogs.push_back("[ohf-daemon] ready".into());
        let input = DiagnosticReportInput {
            kind: ReportKind::Bug,
            rig_model: "IC-7300".into(),
            band_power: "20m 25W".into(),
            summary: "Sample bug".into(),
            include_failed_wavs: true,
        };

        let out = export_diagnostics_bundle_to(&tmp, &st, &dlogs, &input).unwrap();
        assert_eq!(out.jsonl_count, 1);
        assert_eq!(out.wav_count, 1);
        assert!(out.zip_path.is_file());
        let f = std::fs::File::open(&out.zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(f).unwrap();
        assert!(archive.by_name("report.json").is_ok());
        assert!(archive.by_name("daemon.log").is_ok());
        assert!(archive.by_name("logs/ohf_session_NT7S_20261207.jsonl").is_ok());
        assert!(archive.by_name("failed_bursts/fail_001.wav").is_ok());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn bulletin_and_relay_frames_stay_out_of_qso_feed_and_group_chat_is_not_duplicated() {
        use base64::engine::general_purpose::STANDARD as B64;
        use base64::Engine as _;
        use ohf_proto::{ServerEvent, StreamId};

        let dgram = |dst: &str, stream_id: u8, data: &[u8]| ServerEvent::DgramRx {
            src: "W7AW".into(),
            dst: dst.into(),
            addressed_to_us: false,
            stream_id,
            seq: 1,
            gear: "G2".into(),
            snr_db: Some(10.0),
            evm_db: None,
            cfo_hz: None,
            carrier_hz: Some(1500.0),
            rf_freq_hz: None,
            delay_spread_ms: None,
            coherence: None,
            data_b64: B64.encode(data),
        };
        let mut st = AppState::new(ClientConfig::default(), None);
        let chat0 = st.chat.len();

        // 50 bulletin blocks + a relay envelope: binary CBOR, never shown as QSO/chat text.
        for _ in 0..50 {
            st.apply_event(dgram("#PNWNET", StreamId::Bulletin as u8, &[0xa5, 0x62, 0x6f, 0x70, 0xff]));
        }
        st.apply_event(dgram("#PNWNET", StreamId::Relay as u8, &[0xa6, 0x61, 0x76, 0x01]));
        assert!(st.qso_feed.is_empty(), "bulletin/relay frames leaked into the QSO feed");
        assert_eq!(st.chat.len(), chat0);

        // #TALKGROUP chat goes to the Roundtable feed only (via TALKGROUP_RX), not main chat or Rapid QSO.
        st.apply_event(dgram("#PNWNET", StreamId::Chat as u8, b"Hello net"));
        assert_eq!(st.chat.len(), chat0, "group chat duplicated into the main chat");
        assert!(st.qso_feed.is_empty(), "group chat leaked into the Rapid QSO feed");

        // Ordinary directed / CQ chat is unchanged.
        st.apply_event(dgram("NT7S", StreamId::Chat as u8, b"hi there"));
        assert_eq!(st.chat.len(), chat0 + 1);
        assert_eq!(st.qso_feed.len(), 1);
    }

    #[test]
    fn auto_cq_stops_automatically_on_connect_and_addressed_reply() {
        use ohf_proto::ServerEvent;

        let mut st = AppState::new(ClientConfig::default(), None);
        st.auto_cq.active = true;
        st.auto_cq.stop_on_reply = true;
        st.apply_event(ServerEvent::DgramRx {
            src: "W7AW".into(),
            dst: "NT7S".into(),
            addressed_to_us: true,
            stream_id: 0,
            seq: 1,
            gear: "G2".into(),
            snr_db: Some(12.0),
            evm_db: Some(-20.0),
            cfo_hz: None,
            carrier_hz: Some(1500.0),
            rf_freq_hz: Some(14_116_500.0),
            delay_spread_ms: None,
            coherence: None,
            data_b64: "REVOVDdTIEtB".into(),
        });
        assert!(!st.auto_cq.active);
        assert!(st
            .auto_cq
            .last_stop_reason
            .as_deref()
            .unwrap_or("")
            .contains("W7AW"));

        st.auto_cq.active = true;
        st.apply_event(ServerEvent::State {
            state: "CONNECTED".into(),
            peer: Some("K7POTA".into()),
        });
        assert!(!st.auto_cq.active);
        assert!(st
            .auto_cq
            .last_stop_reason
            .as_deref()
            .unwrap_or("")
            .contains("CONNECTED"));
    }

    #[test]
    fn legacy_client_config_toml_deserializes_with_new_beta4_defaults() {
        // Simulates a user upgrading from v0.4.0-beta.2 before Kenwood CAT or KISS fields existed.
        let legacy_toml = r#"
first_run_complete = true
daemon_mode = "managed_local"
callsign = "NT7S"
grid = "CN85kc"
audio_backend = "sounddevice"
audio_in = "USB Audio CODEC"
audio_out = "USB Audio CODEC"
tx_gain = 0.65
ptt_kind = "civ"
civ_port = "COM4"
winlink_enabled = true
"#;
        let cfg: ClientConfig = toml::from_str(legacy_toml).expect("legacy config must deserialize");
        assert_eq!(cfg.callsign, "NT7S");
        assert_eq!(cfg.grid, "CN85kc");
        assert_eq!(cfg.ptt_kind, PttKind::Civ);
        assert_eq!(cfg.civ_port, "COM4");
        assert!(cfg.winlink_enabled);
        // New beta.3 / beta.4 defaults must populate cleanly without clobbering user settings
        assert!(!cfg.kiss_enabled);
        assert_eq!(cfg.kiss_port, ohf_proto::DEFAULT_KISS_PORT);
        assert_eq!(cfg.kenwood_baud, 38_400);
        assert_eq!(cfg.kenwood_ptt_mode, "cat");
        assert_eq!(cfg.kenwood_ptt_port, "");

        // Round-trip new Kenwood + KISS fields
        let mut modern = cfg;
        modern.ptt_kind = PttKind::Kenwood;
        modern.kenwood_port = "COM10".into();
        modern.kenwood_ptt_mode = "rts".into();
        modern.kenwood_ptt_port = "COM11".into();
        modern.kiss_enabled = true;
        modern.kiss_port = 8105;
        let encoded = toml::to_string_pretty(&modern).unwrap();
        let decoded: ClientConfig = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.ptt_kind, PttKind::Kenwood);
        assert_eq!(decoded.kenwood_port, "COM10");
        assert_eq!(decoded.kenwood_ptt_mode, "rts");
        assert_eq!(decoded.kenwood_ptt_port, "COM11");
        assert!(decoded.kiss_enabled);
        assert_eq!(decoded.kiss_port, 8105);
    }

    #[test]
    fn app_state_syncs_link_status_override_busy_cat_freq_and_tx_meter() {
        use ohf_proto::{AudioMeter, LinkStatus, ServerEvent, TelemetryFrame, TxCheckStatus};

        let mut st = AppState::new(ClientConfig::default(), None);
        let status = LinkStatus {
            callsign: "NT7S".into(),
            state: "IDLE".into(),
            peer: None,
            session_id: 0,
            last_disconnect_reason: None,
            tx_gear: "G2".into(),
            tx_bps: 1800,
            narrow_only: false,
            narrow_locked: false,
            unattended: false,
            regulatory_blocks: 0,
            channel_busy: true,
            ignore_busy: true,
            session_carrier_hz: 1500.0,
            narrow_slots_hz: vec![],
            monitor_dgrams: false,
            dial_freq_hz: Some(7_078_000.0),
            cat_live: Some(true),
            cat_rig_model: Some(2036),
            cat_rig_name: Some("SmartSDR".into()),
            tx_waiting_busy: false,
            tx_waiting_desc: None,
            tx_waiting_sec: None,
            tx_hold: false,
            tx_expire_sec: None,
            busy_sensitivity: None,
            busy_threshold_offset_db: None,
            tx_pending: vec![],
            tx_history: vec![],
            rx_snr_db: Some(12.5),
            rx_evm_db: Some(-18.0),
            tx_check: TxCheckStatus {
                state: "ok".into(),
                reports: 3,
                strong_reports: 3,
                best_evm_db: Some(-24.0),
                best_peer: Some("W7AW".into()),
                best_gear: Some("G4".into()),
                best_utc: None,
                poor_suspected: false,
                hint: None,
            },
            rx_cfo_hz: 0.4,
            hum_freq_hz: 0.0,
            delay_spread_ms: 0.5,
            doppler_coherence: 0.98,
            tx_queue_bytes: 0,
            pending_dgrams: 0,
            pending_beacons: 0,
            heard_count: 1,
            in_flight_seq: None,
            in_flight_rv: None,
            frames_tx: 4,
            frames_rx: 2,
            harq_repairs_tx: 0,
            harq_repairs_rx: 0,
            bytes_tx_app: 120,
            bytes_rx_app: 64,
            bytes_tx_wire: 200,
            stream_tx_acked: Default::default(),
            stream_tx_queued: Default::default(),
            stream_tx_unacked: Default::default(),
            capabilities: vec!["winlink".into(), "kiss".into()],
            peer_capabilities: vec![],
            beacon_enabled: false,
            beacon_grid: String::new(),
            beacon_interval_sec: 0.0,
            id_count: 1,
            id_due_in_sec: 540.0,
            cw_id_enabled: true,
            cw_id_tx_count: 0,
            calibrating_tx: false,
            tx_gain: Some(0.5),
            rx_audio_drops: 0,
            rx_queue_depth: 0,
            rx_scans_shed: 0,
            rx_scans_shed_recent: 0,
            rx_audio_stalls: 0,
            rx_audio_stalled: false,
            rx_audio_silent: false,
            tx_audio_errors: 0,
            last_tx_audio_error: None,
            rx_channel_seq: 0,
            rx_doppler_hz: 0.0,
            rx_blanked_frac: 0.0,
            rx_h_profile_db: vec![],
            rx_h_profile_wide: false,
            peer_report_seq: 0,
            peer_rx_snr_db: None,
            peer_rx_evm_db: None,
            peer_tx_gear: None,
            profile_id: "us-fcc".into(),
            profile_name: "United States (FCC Part 97)".into(),
            enforce_bandplan: false,
            bandplan_advisory: None,
            nav_remaining_sec: 0.0,
            nav_source: None,
            csma_backoff_sec: 0.0,
            accept_inbound_connects: true,
            joined_talkgroups: vec![],
            relay_enabled: false,
            relay_tx_count: 0,
            qsy_state: "idle".into(),
            qsy_qid: None,
            qsy_target_hz: None,
            qsy_old_hz: None,
            qsy_remaining_sec: 0.0,
            qsy_cross_band: false,
            qsy_reason: None,
            qsy_advisory: None,
            qsy_auto_same_band: true,
            qsy_auto_bands: vec![],
            pskreporter_active: None,
            ohfd_enabled: None,
            ohfd_center_hz: None,
            ohfd_rx_count: 0,
            ohfd_tx_count: 0,
            ohfd_tx_active: false,
            ohfd_tx_backoff_supported: false,
            ohfd_last_scan_ms: None,
            ohfd_last_error: None,
            ohfd_log_path: None,
            igate_active: None,
            igate_aprs_sent: 0,
            igate_sondehub_sent: 0,
            igate_psk_forwarded: 0,
            igate_last_error: None,
            igate_aprs_passcode_set: None,
        ml_telemetry_enabled: None,
        ml_telemetry_include_audio: false,
        ml_telemetry_uploaded: 0,
        ml_telemetry_queued: 0,
        ml_telemetry_last_upload_utc: None,
        ml_telemetry_last_error: None,
        acm_mode: None,
        ml_acm_model_version: None,
        busy_ml_mode: None,
        ml_busy_model_version: None,
        responder_enabled: false,
        };
        st.apply_event(ServerEvent::LinkStatus(Box::new(status)));
        let ls = st.link_status.as_ref().expect("link_status populated");
        assert!(ls.ignore_busy);
        assert_eq!(ls.dial_freq_hz, Some(7_078_000.0));

        // AudioMeter updates live TX RMS + peak during PTT
        st.apply_telemetry(TelemetryFrame::AudioMeter(AudioMeter {
            ts_us: 2_000_000,
            rx_rms_dbfs: -52.0,
            rx_peak_dbfs: -38.0,
            tx_rms_dbfs: -12.5,
            tx_peak_dbfs: -3.2,
            state_flags: 0x01,
        }));
        assert!((st.waterfall.tx_rms_dbfs - (-12.5)).abs() < 0.01);
        assert!((st.waterfall.tx_peak_dbfs - (-3.2)).abs() < 0.01);

        // Next RX FFT row with idle TX clears tx_peak_dbfs cleanly
        st.apply_telemetry(TelemetryFrame::FftRow(FftRow {
            ts_us: 2_050_000,
            fs_hz: AUDIO_FS_HZ,
            fft_size: 4096,
            bin_start: 0,
            state_flags: 0,
            rx_rms_dbfs: -50.0,
            rx_peak_dbfs: -35.0,
            tx_rms_dbfs: -120.0,
            bins: vec![dbfs_to_u8(-90.0); 308],
        }));
        assert!(st.waterfall.tx_peak_dbfs <= -119.0);
    }

    #[test]
    fn dgram_and_stream_tx_badges_latch_and_ignore_non_dgram_or_restart_seq() {
        use ohf_proto::{LinkStatus, ServerEvent, TxHistoryItem, TxQueueItem};
        use std::sync::Arc;

        fn blank_status() -> LinkStatus {
            blank_link_status()
        }

        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));

        // 1. send_chat while offline or IDLE must NOT append a fake unbadged message.
        ctrl.send_chat("ghost line");
        assert!(ctrl.state.lock().unwrap().chat.is_empty());

        let mut st = AppState::new(ClientConfig::default(), None);
        st.conn_state = ConnectionState::Connected {
            host: "127.0.0.1".into(),
            api_port: 7350,
            telemetry_port: 0,
            managed: false,
        };
        let epoch = st.conn_epoch;
        let msg_id = st.push_chat_with_status(
            "K5PO -> CQ",
            "CQ POTA",
            true,
            false,
            Some(ChatTxStatus::Dgram {
                epoch,
                seq: 1,
                state: "queued".into(),
                reason: String::new(),
                expires_in_sec: None,
            }),
        );

        // 2. BEACON seq=1 marked "sent" must NOT mark DGRAM seq=1 as "sent"!
        let mut ls = blank_status();
        ls.tx_pending.push(TxQueueItem {
            kind: "DGRAM/RAW_CQ".into(),
            seq: 1,
            gear: "G2".into(),
            bytes: 7,
            state: "waiting".into(),
            reason: "channel busy".into(),
            held_sec: 4.0,
            expires_in_sec: Some(26.0),
        });
        ls.tx_history.push(TxHistoryItem {
            utc: "12:00:00Z".into(),
            state: "sent".into(),
            kind: "BEACON".into(),
            seq: 1,
            gear: "G0".into(),
            bytes: 0,
            held_sec: 0.0,
            dur_sec: Some(0.9),
            reason: String::new(),
        });
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        let badge = st.chat_by_id(msg_id).unwrap().tx_badge(st.link_status.as_ref()).unwrap();
        assert_eq!(badge.0, "waiting");
        assert_eq!(badge.2, Some(26.0));

        // 3. Active burst ("sending") shows "sending", never "sent", until completed.
        ls.tx_pending[0].state = "sending".into();
        ls.tx_pending[0].reason.clear();
        ls.tx_pending[0].expires_in_sec = None;
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        let badge = st.chat_by_id(msg_id).unwrap().tx_badge(st.link_status.as_ref()).unwrap();
        assert_eq!(badge.0, "sending");

        // 4. Once "sent", terminal state latches across tx_history eviction AND daemon restarts!
        ls.tx_pending.clear();
        ls.tx_history.push(TxHistoryItem {
            utc: "12:00:05Z".into(),
            state: "sent".into(),
            kind: "DGRAM/RAW_CQ".into(),
            seq: 1,
            gear: "G2".into(),
            bytes: 7,
            held_sec: 4.0,
            dur_sec: Some(3.8),
            reason: String::new(),
        });
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        // Evict all history entries (simulating >50 later TX items) + reuse seq=1 as "waiting":
        ls.tx_history.clear();
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        let badge = st.chat_by_id(msg_id).unwrap().tx_badge(st.link_status.as_ref()).unwrap();
        assert_eq!(badge.0, "sent");

        // 5. Stream #1 message tracks stream_tx_acked["1"] and cancels on disconnect before ACK.
        let s_epoch = st.conn_epoch;
        let sm1 = st.push_chat_with_status(
            "K5PO",
            "hello",
            true,
            false,
            Some(ChatTxStatus::Stream {
                epoch: s_epoch,
                end_offset: 6,
                state: "queued".into(),
                reason: String::new(),
            }),
        );
        let sm2 = st.push_chat_with_status(
            "K5PO",
            "world",
            true,
            false,
            Some(ChatTxStatus::Stream {
                epoch: s_epoch,
                end_offset: 12,
                state: "queued".into(),
                reason: String::new(),
            }),
        );
        ls.state = "CONNECTED".into();
        ls.peer = Some("NT7S".into());
        ls.stream_tx_acked.insert("1".into(), 6);
        ls.stream_tx_unacked.insert("1".into(), 6);
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        assert_eq!(st.chat_by_id(sm1).unwrap().tx_badge(st.link_status.as_ref()).unwrap().0, "sent");
        assert_eq!(st.chat_by_id(sm2).unwrap().tx_badge(st.link_status.as_ref()).unwrap().0, "queued");

        // Disconnect before sm2 is ACKed -> sm2 becomes "canceled", sm1 stays "sent", tx_pending cleared.
        st.on_modem_disconnected("modem stopped", false);
        assert_eq!(st.chat_by_id(sm1).unwrap().tx_badge(st.link_status.as_ref()).unwrap().0, "sent");
        assert_eq!(st.chat_by_id(sm2).unwrap().tx_badge(st.link_status.as_ref()).unwrap().0, "canceled");
    }

    fn push_stream1(st: &mut AppState, len: u64) -> u64 {
        // Same bookkeeping as `AppController::send_chat`.
        let end_offset = st.stream1_queued_bytes() + len;
        st.set_stream1_queued_bytes_for_test(end_offset);
        let epoch = st.conn_epoch;
        st.push_chat_with_status(
            "K5PO",
            "x",
            true,
            false,
            Some(ChatTxStatus::Stream { epoch, end_offset, state: "queued".into(), reason: String::new() }),
        )
    }

    fn stream_end(st: &AppState, id: u64) -> u64 {
        match st.chat_by_id(id).unwrap().tx_status.as_ref() {
            Some(ChatTxStatus::Stream { end_offset, .. }) => *end_offset,
            other => panic!("expected Stream status, got {other:?}"),
        }
    }

    #[test]
    fn stream1_rollback_handles_consecutive_failures_while_a_later_send_succeeds() {
        // Rapid sends: D succeeded earlier, then A (10 B) and B (20 B) fail while C (5 B) succeeds.
        let mut st = AppState::new(ClientConfig::default(), None);
        let epoch = st.conn_epoch;
        let d = push_stream1(&mut st, 7);
        let a = push_stream1(&mut st, 10);
        let b = push_stream1(&mut st, 20);
        let c = push_stream1(&mut st, 5);
        assert_eq!((stream_end(&st, d), stream_end(&st, a), stream_end(&st, b), stream_end(&st, c)), (7, 17, 37, 42));
        assert_eq!(st.stream1_queued_bytes(), 42);

        st.rollback_stream1_send(epoch, a, 10);
        assert_eq!((stream_end(&st, d), stream_end(&st, b), stream_end(&st, c)), (7, 27, 32));
        // B's own recorded offset is stale now; the rollback must still move C.
        st.rollback_stream1_send(epoch, b, 20);
        assert_eq!(stream_end(&st, d), 7, "earlier messages never move");
        assert_eq!(stream_end(&st, c), 12, "C must wait only for D (7) + C (5) bytes");
        assert_eq!(st.stream1_queued_bytes(), 12);
    }

    #[test]
    fn stream1_rollback_in_reverse_order_and_stale_epoch_is_a_noop() {
        let mut st = AppState::new(ClientConfig::default(), None);
        let epoch = st.conn_epoch;
        let a = push_stream1(&mut st, 10);
        let b = push_stream1(&mut st, 20);
        let c = push_stream1(&mut st, 5);
        // B fails first (its RPC returned first), then A.
        st.rollback_stream1_send(epoch, b, 20);
        assert_eq!((stream_end(&st, a), stream_end(&st, c)), (10, 15));
        st.rollback_stream1_send(epoch, a, 10);
        assert_eq!(stream_end(&st, c), 5);
        assert_eq!(st.stream1_queued_bytes(), 5);

        // A reply for an old connection must not touch the new one's counters.
        st.rollback_stream1_send(epoch + 1, c, 5);
        assert_eq!((stream_end(&st, c), st.stream1_queued_bytes()), (5, 5));
    }

    #[test]
    fn incoming_cq_populates_one_click_connect_metadata() {
        use ohf_proto::ServerEvent;

        let mut st = AppState::new(ClientConfig::default(), None);
        st.apply_event(ServerEvent::DgramRx {
            src: "K5CG".into(),
            dst: "CQ".into(),
            addressed_to_us: true,
            stream_id: 0,
            seq: 7,
            gear: "G2".into(),
            snr_db: Some(10.5),
            evm_db: Some(-18.2),
            cfo_hz: None,
            carrier_hz: Some(1500.0),
            rf_freq_hz: Some(28_111_500.0),
            delay_spread_ms: None,
            coherence: None,
            data_b64: "Q1EgQ1EgSzVDRw==".into(),
        });
        let last = st.chat.back().expect("CQ should append a chat entry");
        assert_eq!(last.reply_callsign.as_deref(), Some("K5CG"));
        assert_eq!(last.reply_carrier_hz, Some(1500.0));
        assert!(!last.is_local && !last.is_system);
    }

    #[test]
    fn adif_band_covers_160m_through_6m_including_60m_channels() {
        for (hz, expected) in [
            (1_845_000.0, "160m"),
            (3_585_000.0, "80m"),
            (5_330_500.0, "60m"),
            (5_357_000.0, "60m"),
            (5_403_500.0, "60m"),
            // ADIF 60m starts at 5.06 MHz; the QSY engine uses the same table.
            (5_100_000.0, "60m"),
            (7_088_000.0, "40m"),
            (10_133_000.0, "30m"),
            (14_115_000.0, "20m"),
            (18_095_000.0, "17m"),
            (21_115_000.0, "15m"),
            (24_908_000.0, "12m"),
            (28_110_000.0, "10m"),
            (50_320_000.0, "6m"),
        ] {
            assert_eq!(freq_to_band(hz), expected, "freq_hz={hz}");
        }
    }

    #[test]
    fn diagnostics_bundle_falls_back_to_cat_rig_name_and_exports_tx_check() {
        use std::io::Read;

        let tmp = std::env::temp_dir().join(format!(
            "ohf_app_diag_cat_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let mut st = AppState::new(
            ClientConfig {
                callsign: "NT7S".into(),
                ..Default::default()
            },
            None,
        );
        let ls = ohf_proto::LinkStatus {
            callsign: "NT7S".into(),
            state: "IDLE".into(),
            peer: None,
            session_id: 0,
            last_disconnect_reason: None,
            tx_gear: "G4".into(),
            tx_bps: 5400,
            narrow_only: false,
            narrow_locked: false,
            unattended: false,
            regulatory_blocks: 0,
            channel_busy: false,
            ignore_busy: false,
            session_carrier_hz: 1500.0,
            narrow_slots_hz: vec![],
            monitor_dgrams: false,
            dial_freq_hz: Some(14_115_000.0),
            cat_live: Some(true),
            cat_rig_model: Some(3073),
            cat_rig_name: Some("Icom IC-7300".into()),
            tx_waiting_busy: false,
            tx_waiting_desc: None,
            tx_waiting_sec: None,
            tx_hold: false,
            tx_expire_sec: None,
            busy_sensitivity: None,
            busy_threshold_offset_db: None,
            tx_pending: vec![],
            tx_history: vec![],
            rx_snr_db: Some(20.0),
            rx_evm_db: Some(-25.0),
            tx_check: ohf_proto::TxCheckStatus {
                state: "confirmed".into(),
                reports: 4,
                strong_reports: 4,
                best_evm_db: Some(-27.5),
                best_peer: Some("W7AW".into()),
                best_gear: Some("G4".into()),
                best_utc: None,
                poor_suspected: false,
                hint: None,
            },
            rx_cfo_hz: 0.0,
            hum_freq_hz: 0.0,
            delay_spread_ms: 0.2,
            doppler_coherence: 0.99,
            tx_queue_bytes: 0,
            pending_dgrams: 0,
            pending_beacons: 0,
            heard_count: 1,
            in_flight_seq: None,
            in_flight_rv: None,
            frames_tx: 4,
            frames_rx: 4,
            harq_repairs_tx: 0,
            harq_repairs_rx: 0,
            bytes_tx_app: 120,
            bytes_rx_app: 120,
            bytes_tx_wire: 200,
            stream_tx_acked: Default::default(),
            stream_tx_queued: Default::default(),
            stream_tx_unacked: Default::default(),
            capabilities: vec![],
            peer_capabilities: vec![],
            beacon_enabled: false,
            beacon_grid: String::new(),
            beacon_interval_sec: 0.0,
            id_count: 1,
            id_due_in_sec: 540.0,
            cw_id_enabled: true,
            cw_id_tx_count: 0,
            calibrating_tx: false,
            tx_gain: Some(0.5),
            rx_audio_drops: 0,
            rx_queue_depth: 0,
            rx_scans_shed: 0,
            rx_scans_shed_recent: 0,
            rx_audio_stalls: 0,
            rx_audio_stalled: false,
            rx_audio_silent: false,
            tx_audio_errors: 0,
            last_tx_audio_error: None,
            rx_channel_seq: 0,
            rx_doppler_hz: 0.0,
            rx_blanked_frac: 0.0,
            rx_h_profile_db: vec![],
            rx_h_profile_wide: false,
            peer_report_seq: 0,
            peer_rx_snr_db: None,
            peer_rx_evm_db: None,
            peer_tx_gear: None,
            profile_id: "us-fcc".into(),
            profile_name: "United States (FCC Part 97)".into(),
            enforce_bandplan: false,
            bandplan_advisory: None,
            nav_remaining_sec: 0.0,
            nav_source: None,
            csma_backoff_sec: 0.0,
            accept_inbound_connects: true,
            joined_talkgroups: vec![],
            relay_enabled: false,
            relay_tx_count: 0,
            qsy_state: "idle".into(),
            qsy_qid: None,
            qsy_target_hz: None,
            qsy_old_hz: None,
            qsy_remaining_sec: 0.0,
            qsy_cross_band: false,
            qsy_reason: None,
            qsy_advisory: None,
            qsy_auto_same_band: true,
            qsy_auto_bands: vec![],
            pskreporter_active: None,
            ohfd_enabled: None,
            ohfd_center_hz: None,
            ohfd_rx_count: 0,
            ohfd_tx_count: 0,
            ohfd_tx_active: false,
            ohfd_tx_backoff_supported: false,
            ohfd_last_scan_ms: None,
            ohfd_last_error: None,
            ohfd_log_path: None,
            igate_active: None,
            igate_aprs_sent: 0,
            igate_sondehub_sent: 0,
            igate_psk_forwarded: 0,
            igate_last_error: None,
            igate_aprs_passcode_set: None,
        ml_telemetry_enabled: None,
        ml_telemetry_include_audio: false,
        ml_telemetry_uploaded: 0,
        ml_telemetry_queued: 0,
        ml_telemetry_last_upload_utc: None,
        ml_telemetry_last_error: None,
        acm_mode: None,
        ml_acm_model_version: None,
        busy_ml_mode: None,
        ml_busy_model_version: None,
        responder_enabled: false,
        };
        st.link_status = Some(ls);

        let dlogs = std::collections::VecDeque::new();
        let input = DiagnosticReportInput {
            kind: ReportKind::TrialReport,
            rig_model: String::new(), // blank: should auto-fill from CAT
            band_power: "20m 50W".into(),
            summary: "Clean skywave trial".into(),
            include_failed_wavs: false,
        };

        let out = export_diagnostics_bundle_to(&tmp, &st, &dlogs, &input).unwrap();
        let f = std::fs::File::open(&out.zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(f).unwrap();
        let mut rtxt = String::new();
        archive.by_name("report.json").unwrap().read_to_string(&mut rtxt).unwrap();
        let v: serde_json::Value = serde_json::from_str(&rtxt).unwrap();
        assert_eq!(v["rig_model"], "Icom IC-7300");
        assert_eq!(v["cat_rig_model"], 3073);
        assert_eq!(v["cat_rig_name"], "Icom IC-7300");
        assert_eq!(v["tx_check"]["state"], "confirmed");
        assert_eq!(v["tx_check"]["reports"], 4);

        let plain = format_plain_summary(&st, &input, Some(&out.zip_path));
        assert!(plain.contains("Rig: Icom IC-7300 (CAT)"));
        let gh_url = build_github_issue_url(&st, &input);
        assert!(gh_url.contains("Icom%20IC-7300"));

        // With CAT down, a leftover rig name must not fill in the report.
        st.link_status.as_mut().unwrap().cat_live = Some(false);
        let out = export_diagnostics_bundle_to(&tmp, &st, &dlogs, &input).unwrap();
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&out.zip_path).unwrap()).unwrap();
        let mut rtxt = String::new();
        archive.by_name("report.json").unwrap().read_to_string(&mut rtxt).unwrap();
        let v: serde_json::Value = serde_json::from_str(&rtxt).unwrap();
        assert_eq!(v["rig_model"], "");
        assert!(v["cat_rig_name"].is_null());
        assert!(v["cat_rig_model"].is_null());
        assert!(format_plain_summary(&st, &input, None).contains("Rig: (specify)"));
        assert!(!build_github_issue_url(&st, &input).contains("IC-7300"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn github_issue_urls_match_actual_issue_template_field_ids_issue_72() {
        let st = crate::state::AppState::new(ClientConfig::default(), None);
        let tmpl_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../.github/ISSUE_TEMPLATE");

        for (kind, expected_key, expected_keys) in [
            (
                ReportKind::Bug,
                "summary",
                &["template", "title", "version", "rig", "band_mode", "summary"][..],
            ),
            (
                ReportKind::Enhancement,
                "problem",
                &["template", "title", "problem"][..],
            ),
            (
                ReportKind::TrialReport,
                "notes",
                &["template", "title", "rig", "path", "metrics", "notes"][..],
            ),
        ] {
            let input = DiagnosticReportInput {
                kind,
                rig_model: "IC-7300mk2".into(),
                band_power: "40m 50W".into(),
                summary: "Entered feedback text".into(),
                include_failed_wavs: false,
            };
            let url = build_github_issue_url(&st, &input);
            let query = url.split_once('?').expect("URL must have query").1;
            let mut params = std::collections::HashMap::<String, String>::new();
            for pair in query.split('&') {
                let (k, v) = pair.split_once('=').expect("query param");
                params.insert(k.to_owned(), v.to_owned());
            }
            assert_eq!(
                params.get("template").map(String::as_str),
                Some(kind.github_template())
            );
            let actual_keys: std::collections::HashSet<&str> =
                params.keys().map(String::as_str).collect();
            let wanted_keys: std::collections::HashSet<&str> =
                expected_keys.iter().copied().collect();
            assert_eq!(
                actual_keys, wanted_keys,
                "{kind:?} URL query keys mismatch: {url}"
            );
            let body_val = params
                .get(expected_key)
                .unwrap_or_else(|| panic!("{kind:?} URL missing '{expected_key}': {url}"));
            assert!(
                body_val.contains("Entered%20feedback%20text"),
                "{kind:?} URL must transfer entered text into '{expected_key}', got: {url}"
            );
            if kind == ReportKind::TrialReport {
                assert!(
                    body_val.contains("ohf-gui%20"),
                    "TrialReport notes should include version context: {url}"
                );
                // `rig` is "Transceiver, Power & Antenna": the power must land there.
                assert!(
                    params["rig"].contains("IC-7300mk2") && params["rig"].contains("50W"),
                    "TrialReport rig must carry power: {url}"
                );
            }

            // In full repo checkouts (including CI), also cross-check every emitted parameter
            // against actual `id:` fields in `.github/ISSUE_TEMPLATE/*.yml`.
            // (`native/build_on_random.sh` syncs only `native/` and `profiles/`.)
            if tmpl_dir.is_dir() {
                let yml = std::fs::read_to_string(tmpl_dir.join(kind.github_template()))
                    .expect("issue template YAML must exist");
                let ids: std::collections::HashSet<&str> = yml
                    .lines()
                    .filter_map(|line| line.trim().strip_prefix("id:"))
                    .map(str::trim)
                    .collect();
                for key in params.keys() {
                    if key == "template" || key == "title" {
                        continue;
                    }
                    assert!(
                        ids.contains(key.as_str()),
                        "{kind:?} URL emits unknown query param '{key}' not in {} (valid ids: {ids:?})",
                        kind.github_template()
                    );
                }
            }
        }
    }

    #[test]
    fn running_auto_cq_moves_off_wide_gear_when_session_goes_narrow_issue_70() {
        use ohf_proto::{LinkStatus, ServerEvent};
        let status = |narrow_only: bool| -> LinkStatus {
            serde_json::from_value(serde_json::json!({
                "callsign": "NT7S", "state": "IDLE", "peer": null, "session_id": 0,
                "tx_gear": "G2", "tx_bps": 1800,
                "narrow_only": narrow_only, "narrow_locked": false, "unattended": false,
                "regulatory_blocks": 0, "channel_busy": false, "ignore_busy": false,
                "session_carrier_hz": 1500.0, "narrow_slots_hz": [],
                "monitor_dgrams": false, "dial_freq_hz": 7_044_000.0, "rx_snr_db": null, "rx_evm_db": null,
                "tx_check": { "state": "none", "reports": 0 },
                "rx_cfo_hz": 0.0, "hum_freq_hz": 0.0, "delay_spread_ms": 0.0,
                "doppler_coherence": 1.0, "tx_queue_bytes": 0, "pending_dgrams": 0,
                "pending_beacons": 0, "heard_count": 0, "in_flight_seq": null,
                "in_flight_rv": null, "frames_tx": 0, "frames_rx": 0, "harq_repairs_tx": 0,
                "harq_repairs_rx": 0, "bytes_tx_app": 0, "bytes_rx_app": 0,
                "bytes_tx_wire": 0, "id_due_in_sec": 580.0
            }))
            .unwrap()
        };
        let mut st = crate::state::AppState::new(ClientConfig::default(), None);
        st.auto_cq.active = true;
        st.auto_cq.gear = "G2".into();

        // Still Wide: the operator's gear is kept.
        st.apply_event(ServerEvent::LinkStatus(Box::new(status(false))));
        assert_eq!(st.auto_cq.gear, "G2");
        assert!(!st.effective_narrow_only());

        // Auto-narrow preset flips the live session narrow: Auto-CQ must not keep calling at G2.
        st.apply_event(ServerEvent::LinkStatus(Box::new(status(true))));
        assert!(st.effective_narrow_only());
        assert_eq!(st.auto_cq.gear, "N1");
        assert!(st.chat.iter().any(|m| m.text.contains("Auto-CQ gear G2 -> N1")));

        // Back to Wide: N1 is legal there too, so it is left alone.
        st.apply_event(ServerEvent::LinkStatus(Box::new(status(false))));
        assert_eq!(st.auto_cq.gear, "N1");

        // An inactive Auto-CQ is never touched; offline falls back to Setup's narrow_only.
        st.auto_cq.active = false;
        st.auto_cq.gear = "G4".into();
        st.apply_event(ServerEvent::LinkStatus(Box::new(status(true))));
        assert_eq!(st.auto_cq.gear, "G4");
        st.link_status = None;
        st.config.narrow_only = true;
        assert!(st.effective_narrow_only());
    }

    #[test]
    fn offline_narrow_toggle_does_not_become_setup_narrow_lock() {
        let ctrl = std::sync::Arc::new(crate::state::AppController::new(
            ClientConfig::default(),
            std::sync::Arc::new(|| {}),
        ));
        assert!(!ctrl.state.lock().unwrap().config.narrow_only);
        ctrl.set_narrow_only_live(true);
        let start = std::time::Instant::now();
        while ctrl.state.lock().unwrap().last_notice.is_none()
            && start.elapsed() < std::time::Duration::from_secs(5)
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Copy out and release the lock before asserting: a failed assert while holding it would
        // poison the mutex and abort in AppController's Drop.
        let (narrow_only, notice) = {
            let st = ctrl.state.lock().unwrap();
            (st.config.narrow_only, st.last_notice.clone().unwrap_or_default())
        };
        assert!(
            !narrow_only,
            "offline /narrow on must not set Setup's permanent narrow_only (=> --narrow-only hard lock)"
        );
        assert!(notice.contains("No modem connected"), "unexpected notice: {notice}");
    }

    #[test]
    fn qsy_proposal_needing_confirmation_raises_a_confirm_prompt_not_a_dead_end() {
        use crate::testkit::FakeDaemon;
        let ctrl = std::sync::Arc::new(crate::state::AppController::new(
            ClientConfig::default(),
            std::sync::Arc::new(|| {}),
        ));
        let (conn, log) = FakeDaemon::spawn(|cmd| {
            if cmd["confirmed"] == serde_json::json!(true) {
                serde_json::json!({"ok": true, "qid": 3})
            } else {
                serde_json::json!({
                    "ok": false,
                    "error": "Bandplan advisory at 14.0950 MHz: narrow only — confirm explicitly",
                    "needs_confirm": true
                })
            }
        });
        ctrl.attach_connection_for_test(conn);

        ctrl.propose_qsy(14_095_000.0, None, None, Some("off-calling".into()), false);
        let start = std::time::Instant::now();
        let mut pending = None;
        while pending.is_none() && start.elapsed() < std::time::Duration::from_secs(5) {
            pending = ctrl.state.lock().unwrap().pending_qsy_confirm.clone();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let p = pending.expect("advisory refusal must raise a confirm prompt");
        assert_eq!(p.freq_hz, 14_095_000.0);
        assert_eq!(p.narrow, None, "confirm must keep the original narrow choice");
        assert!(p.message.contains("Bandplan advisory"));
        assert!(FakeDaemon::wait_for_cmd(&log, "QSY_PROPOSE").is_some());

        // Confirming resends with confirmed=true and clears the prompt.
        ctrl.propose_qsy(p.freq_hz, p.fallback_sec, p.narrow, p.reason, true);
        let start = std::time::Instant::now();
        while log.lock().unwrap().len() < 2 && start.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let second = log.lock().unwrap()[1].clone();
        assert_eq!(second["confirmed"], serde_json::json!(true));
    }

    /// Deep-SNR review: a station callsign with an SSID (`NT7S-7`) must reach `OHFD_TX` as
    /// base callsign + native SSID; `NT7S-7` as the callsign is rejected by the OHFD encoder.
    #[test]
    fn ohfd_tx_splits_station_ssid_into_native_field() {
        use crate::testkit::FakeDaemon;
        assert_eq!(crate::state::split_callsign_ssid("nt7s-7"), ("NT7S".into(), 7));
        assert_eq!(crate::state::split_callsign_ssid("NT7S"), ("NT7S".into(), 0));
        assert_eq!(crate::state::split_callsign_ssid("NT7S-99"), ("NT7S-99".into(), 0));
        let cfg = ClientConfig {
            callsign: "NT7S-7".into(),
            ..ClientConfig::default()
        };
        let ctrl = std::sync::Arc::new(crate::state::AppController::new(
            cfg,
            std::sync::Arc::new(|| {}),
        ));
        let (conn, log) = FakeDaemon::spawn(|_| serde_json::json!({"ok": true}));
        ctrl.attach_connection_for_test(conn);

        // Connected before first LINK_STATUS arrives: non-zero backoff fails closed so a fast send
        // cannot hit an older remote daemon at full drive.
        ctrl.send_ohfd_beacon("OHFD30", None);
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert!(
            !log.lock().unwrap().iter().any(|v| v["cmd"] == "OHFD_TX"),
            "backed-off OHFD_TX must wait for initial LINK_STATUS before transmitting"
        );
        let wait_notice = ctrl.state.lock().unwrap().last_notice.clone().unwrap_or_default();
        assert!(
            wait_notice.contains("waiting for daemon status"),
            "expected wait notice, got: {wait_notice}"
        );

        // Once daemon advertises backoff support, OHFD_TX proceeds with split SSID + backoff.
        let mut supported_daemon = blank_link_status();
        supported_daemon.ohfd_tx_backoff_supported = true;
        ctrl.state.lock().unwrap().link_status = Some(supported_daemon.clone());
        ctrl.send_ohfd_beacon("OHFD30", None);
        let cmd = FakeDaemon::wait_for_cmd(&log, "OHFD_TX").expect("OHFD_TX must be sent");
        assert_eq!(cmd["callsign"], serde_json::json!("NT7S"), "{cmd}");
        assert_eq!(cmd["ssid"], serde_json::json!(7), "{cmd}");
        // Default config: pwr_dbm=40, ohfd_tx_backoff_db=10.0, mode=Auto -> power_dbm=30, backoff=10.0.
        assert_eq!(cmd["power_dbm"], serde_json::json!(30), "{cmd}");
        assert_eq!(cmd["tx_backoff_db"], serde_json::json!(10.0), "{cmd}");

        // Fixed power override + custom backoff + OHFD_ABORT.
        ctrl.set_ohfd_tx_backoff_db(15.0, false);
        ctrl.state.lock().unwrap().config.ohfd_tx_power_mode = OhfdTxPowerMode::Fixed;
        ctrl.state.lock().unwrap().config.ohfd_tx_power_dbm = 37;
        log.lock().unwrap().clear();
        ctrl.send_ohfd_beacon("OHFD60", None);
        let cmd2 = FakeDaemon::wait_for_cmd(&log, "OHFD_TX").expect("second OHFD_TX");
        assert_eq!(cmd2["power_dbm"], serde_json::json!(37), "{cmd2}");
        assert_eq!(cmd2["tx_backoff_db"], serde_json::json!(15.0), "{cmd2}");

        // Omit power mode omits power_dbm from JSON.
        ctrl.state.lock().unwrap().config.ohfd_tx_power_mode = OhfdTxPowerMode::Omit;
        log.lock().unwrap().clear();
        ctrl.send_ohfd_beacon("OHFD30", None);
        let cmd3 = FakeDaemon::wait_for_cmd(&log, "OHFD_TX").expect("third OHFD_TX");
        assert!(cmd3.get("power_dbm").is_none(), "Omit mode must omit power_dbm: {cmd3}");

        // PR #100 review: a daemon that does not advertise backoff support would drop
        // `tx_backoff_db` and key at full drive, so a backed-off OHFD TX must not be sent to it.
        let mut old_daemon = blank_link_status();
        old_daemon.ohfd_tx_backoff_supported = false;
        ctrl.state.lock().unwrap().link_status = Some(old_daemon.clone());
        log.lock().unwrap().clear();
        ctrl.send_ohfd_beacon("OHFD30", None);
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            !log.lock().unwrap().iter().any(|v| v["cmd"] == "OHFD_TX"),
            "backed-off OHFD_TX must not reach a daemon that ignores tx_backoff_db"
        );
        let notice = ctrl.state.lock().unwrap().last_notice.clone().unwrap_or_default();
        assert!(notice.contains("too old"), "operator must be told why: {notice}");
        // 0 dB backoff is safe on an old daemon; a supporting daemon gets any backoff.
        ctrl.set_ohfd_tx_backoff_db(0.0, false);
        ctrl.send_ohfd_beacon("OHFD30", None);
        assert!(FakeDaemon::wait_for_cmd(&log, "OHFD_TX").is_some(), "0 dB TX must be sent");
        ctrl.set_ohfd_tx_backoff_db(10.0, false);
        old_daemon.ohfd_tx_backoff_supported = true;
        old_daemon.ohfd_tx_active = true;
        ctrl.state.lock().unwrap().link_status = Some(old_daemon);
        log.lock().unwrap().clear();
        ctrl.send_ohfd_beacon("OHFD30", None);
        let cmd4 = FakeDaemon::wait_for_cmd(&log, "OHFD_TX").expect("supporting daemon gets TX");
        assert_eq!(cmd4["tx_backoff_db"], serde_json::json!(10.0), "{cmd4}");

        ctrl.abort_ohfd_tx();
        let abort_cmd = FakeDaemon::wait_for_cmd(&log, "OHFD_ABORT").expect("OHFD_ABORT must be sent");
        assert_eq!(abort_cmd["cmd"], serde_json::json!("OHFD_ABORT"));

        // Disconnect without clearing link_status must clear stale `ohfd_tx_active`.
        ctrl.state.lock().unwrap().on_modem_disconnected("dropped", false);
        assert!(
            !ctrl
                .state
                .lock()
                .unwrap()
                .link_status
                .as_ref()
                .unwrap()
                .ohfd_tx_active,
            "disconnect must clear stale ohfd_tx_active"
        );
    }

    #[test]
    fn qsy_setup_policy_is_pushed_to_an_attached_daemon() {
        use crate::testkit::FakeDaemon;
        let ctrl = std::sync::Arc::new(crate::state::AppController::new(
            ClientConfig::default(),
            std::sync::Arc::new(|| {}),
        ));
        // Offline: config only, no "Modem is offline" error for a Setup edit.
        ctrl.set_qsy_config_live(Some(false), None);
        std::thread::sleep(std::time::Duration::from_millis(50));
        {
            let st = ctrl.state.lock().unwrap();
            assert!(!st.config.qsy_auto_same_band);
            assert!(st.last_notice.is_none(), "offline Setup edit must not raise an error");
        }
        let (conn, log) = FakeDaemon::spawn(|_| serde_json::json!({"ok": true}));
        ctrl.attach_connection_for_test(conn);
        ctrl.set_qsy_config_live(None, Some(vec!["40m".into()]));
        let cmd = FakeDaemon::wait_for_cmd(&log, "SET_QSY_CONFIG")
            .expect("Setup QSY change must reach the running daemon");
        assert_eq!(cmd["auto_bands"], serde_json::json!(["40m"]));
    }

    #[cfg(unix)]
    #[test]
    fn bulletin_file_size_is_checked_before_reading() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ohf-bul-size-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // Oversized (sparse) and unreadable: only a metadata check can report "too large";
        // reading it first fails with "permission denied" instead.
        let big = dir.join("big.bin");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(ohf_proto::MAX_BULLETIN_BYTES as u64 + 1).unwrap();
        drop(f);
        std::fs::set_permissions(&big, std::fs::Permissions::from_mode(0o000)).unwrap();
        let err = read_bulletin_file(&big).unwrap_err();
        assert!(err.contains("too large"), "{err}");

        // Normal file is read as-is.
        let ok = dir.join("ok.txt");
        std::fs::write(&ok, b"net bulletin").unwrap();
        assert_eq!(read_bulletin_file(&ok).unwrap(), b"net bulletin");

        let _ = std::fs::set_permissions(&big, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn profile_sync_reloads_live_registry_and_pushes_updated_active_profile() {
        use ohf_proto::{builtin_profile, ProfileRegistry, ProfileSource};

        let root = std::env::temp_dir().join(format!("ohf_sync_apply_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut st = crate::state::AppState::new(ClientConfig::default(), None);
        st.bandplan_registry = ProfileRegistry::load_from_dir(&root);
        st.config.bandplan_profile_id = "uk-rsgb".into();

        // While the sync ran: a custom profile was saved through the live registry...
        let mut custom = builtin_profile("iaru-r1").unwrap();
        custom.id = "my-club".into();
        st.bandplan_registry.save_custom(&custom).unwrap();
        // ...and the sync installed a newer uk-rsgb into verified/ on disk.
        let mut uk = builtin_profile("uk-rsgb").unwrap();
        uk.revision = "2099-01-01".into();
        let mut other = ProfileRegistry::load_from_dir(&root);
        other
            .save_verified_toml("uk-rsgb", &uk.to_toml_pretty().unwrap())
            .unwrap();

        let push = st.apply_profile_sync_outcome(Ok((vec!["uk-rsgb".into()], 0)));
        let (p, _enf) = push.expect("active profile updated by sync must be pushed to the daemon");
        assert_eq!(p.revision, "2099-01-01");
        assert_eq!(st.active_bandplan().source, ProfileSource::Verified);
        assert!(st.bandplan_registry.get("my-club").is_some(), "custom saved during sync lost");

        // Installing some other profile doesn't push.
        assert!(st
            .apply_profile_sync_outcome(Ok((vec!["iaru-r3".into()], 1)))
            .is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn disconnect_and_state_drop_clear_stale_qsy_modals_and_sanitize_auto_bands() {
        use ohf_proto::ServerEvent;

        let cfg = ClientConfig {
            qsy_auto_bands: vec!["40M".into(), "bogus_band".into(), "4m".into(), "40m".into()],
            ..Default::default()
        };
        let args = crate::supervisor::build_daemon_args(&cfg, None);
        let idx = args.iter().position(|a| a == "--auto-bands").expect("--auto-bands emitted");
        assert_eq!(args[idx + 1], "40m,4m");

        let mut st = crate::state::AppState::new(cfg, None);
        st.pending_qsy = Some(PendingQsyPrompt {
            qid: 3,
            peer: "W7AW".into(),
            from_hz: 14_115_000.0,
            to_hz: 7_088_000.0,
            from_band: Some("20m".into()),
            to_band: Some("40m".into()),
            is_cross_band: true,
            narrow: false,
            fallback_sec: 15,
            advisory: None,
            reason: None,
        });
        st.pending_qsy_confirm = Some(PendingQsyConfirm {
            freq_hz: 7_088_000.0,
            fallback_sec: None,
            narrow: Some(false),
            reason: None,
            message: "confirm cross-band".into(),
        });
        st.apply_event(ServerEvent::State {
            state: "IDLE".into(),
            peer: None,
        });
        assert!(st.pending_qsy.is_none());
        assert!(st.pending_qsy_confirm.is_none());

        // Re-arm and verify on_modem_disconnected clears modals + transient link_status fields.
        st.pending_qsy_confirm = Some(PendingQsyConfirm {
            freq_hz: 7_088_000.0,
            fallback_sec: None,
            narrow: None,
            reason: None,
            message: "confirm".into(),
        });
        st.on_modem_disconnected("stopped", false);
        assert!(st.pending_qsy.is_none());
        assert!(st.pending_qsy_confirm.is_none());
    }

    #[test]
    fn narrow_slots_and_mode_options_push_live_and_persist_to_profile() {
        use crate::testkit::FakeDaemon;
        let prof = format!("test-live-slots-{}", std::process::id());
        let cfg_path = ClientConfig::config_path_for(Some(&prof));
        let _ = std::fs::remove_file(&cfg_path);

        let ctrl = std::sync::Arc::new(crate::state::AppController::with_profile(
            ClientConfig::default(),
            Some(prof.clone()),
            std::sync::Arc::new(|| {}),
        ));
        ctrl.state.lock().unwrap().link_status = Some(ohf_proto::LinkStatus {
            callsign: "M9IAN".into(),
            state: "IDLE".into(),
            peer: None,
            session_id: 0,
            last_disconnect_reason: None,
            tx_gear: "G2".into(),
            tx_bps: 1800,
            narrow_only: false,
            narrow_locked: false,
            unattended: false,
            regulatory_blocks: 0,
            channel_busy: false,
            ignore_busy: false,
            session_carrier_hz: 1500.0,
            narrow_slots_hz: vec![],
            monitor_dgrams: false,
            dial_freq_hz: Some(3_581_000.0),
            cat_live: None,
            cat_rig_model: None,
            cat_rig_name: None,
            tx_waiting_busy: false,
            tx_waiting_desc: None,
            tx_waiting_sec: None,
            tx_hold: false,
            tx_expire_sec: None,
            busy_sensitivity: None,
            busy_threshold_offset_db: None,
            tx_pending: vec![],
            tx_history: vec![],
            rx_snr_db: None,
            rx_evm_db: None,
            tx_check: ohf_proto::TxCheckStatus {
                state: "none".into(),
                reports: 0,
                strong_reports: 0,
                best_evm_db: None,
                best_peer: None,
                best_gear: None,
                best_utc: None,
                poor_suspected: false,
                hint: None,
            },
            rx_cfo_hz: 0.0,
            hum_freq_hz: 0.0,
            delay_spread_ms: 0.0,
            doppler_coherence: 1.0,
            tx_queue_bytes: 0,
            pending_dgrams: 0,
            pending_beacons: 0,
            heard_count: 0,
            in_flight_seq: None,
            in_flight_rv: None,
            frames_tx: 0,
            frames_rx: 0,
            harq_repairs_tx: 0,
            harq_repairs_rx: 0,
            bytes_tx_app: 0,
            bytes_rx_app: 0,
            bytes_tx_wire: 0,
            stream_tx_acked: Default::default(),
            stream_tx_queued: Default::default(),
            stream_tx_unacked: Default::default(),
            capabilities: vec![],
            peer_capabilities: vec![],
            beacon_enabled: false,
            beacon_grid: String::new(),
            beacon_interval_sec: 0.0,
            id_count: 0,
            id_due_in_sec: 600.0,
            cw_id_enabled: false,
            cw_id_tx_count: 0,
            calibrating_tx: false,
            tx_gain: Some(0.5),
            rx_audio_drops: 0,
            rx_queue_depth: 0,
            rx_scans_shed: 0,
            rx_scans_shed_recent: 0,
            rx_audio_stalls: 0,
            rx_audio_stalled: false,
            rx_audio_silent: false,
            tx_audio_errors: 0,
            last_tx_audio_error: None,
            rx_channel_seq: 0,
            rx_doppler_hz: 0.0,
            rx_blanked_frac: 0.0,
            rx_h_profile_db: vec![],
            rx_h_profile_wide: false,
            peer_report_seq: 0,
            peer_rx_snr_db: None,
            peer_rx_evm_db: None,
            peer_tx_gear: None,
            profile_id: "uk-rsgb".into(),
            profile_name: "United Kingdom (RSGB 2026 / Ofcom)".into(),
            enforce_bandplan: false,
            bandplan_advisory: None,
            nav_remaining_sec: 0.0,
            nav_source: None,
            csma_backoff_sec: 0.0,
            accept_inbound_connects: true,
            joined_talkgroups: vec![],
            relay_enabled: false,
            relay_tx_count: 0,
            qsy_state: "idle".into(),
            qsy_qid: None,
            qsy_target_hz: None,
            qsy_old_hz: None,
            qsy_remaining_sec: 0.0,
            qsy_cross_band: false,
            qsy_reason: None,
            qsy_advisory: None,
            qsy_auto_same_band: true,
            qsy_auto_bands: vec![],
            pskreporter_active: None,
            ohfd_enabled: None,
            ohfd_center_hz: None,
            ohfd_rx_count: 0,
            ohfd_tx_count: 0,
            ohfd_tx_active: false,
            ohfd_tx_backoff_supported: false,
            ohfd_last_scan_ms: None,
            ohfd_last_error: None,
            ohfd_log_path: None,
            igate_active: None,
            igate_aprs_sent: 0,
            igate_sondehub_sent: 0,
            igate_psk_forwarded: 0,
            igate_last_error: None,
            igate_aprs_passcode_set: None,
        ml_telemetry_enabled: None,
        ml_telemetry_include_audio: false,
        ml_telemetry_uploaded: 0,
        ml_telemetry_queued: 0,
        ml_telemetry_last_upload_utc: None,
        ml_telemetry_last_error: None,
        acm_mode: None,
        ml_acm_model_version: None,
        busy_ml_mode: None,
        ml_busy_model_version: None,
        responder_enabled: false,
        });

        let (conn, log) = FakeDaemon::spawn(|cmd| match cmd["cmd"].as_str().unwrap_or("") {
            "SET_NARROW_SLOTS" => {
                let en = cmd["enabled"].as_bool().unwrap_or(false);
                let slots = if en {
                    serde_json::json!([600.0, 1150.0, 1700.0, 2250.0])
                } else {
                    serde_json::json!([])
                };
                serde_json::json!({"ok": true, "cmd": "SET_NARROW_SLOTS", "enabled": en, "narrow_slots_hz": slots})
            }
            "SET_MONITOR" => serde_json::json!({"ok": true, "cmd": "SET_MONITOR", "monitor_dgrams": cmd["enabled"]}),
            "SET_CW_ID" => serde_json::json!({"ok": true, "cmd": "SET_CW_ID", "cw_id_enabled": cmd["enabled"]}),
            "SET_NARROW_ONLY" => serde_json::json!({"ok": true, "cmd": "SET_NARROW_ONLY", "narrow_only": cmd["enabled"]}),
            _ => serde_json::json!({"ok": true}),
        });
        ctrl.attach_connection_for_test(conn);

        // Enable 4-Slot 500 Hz RX live
        ctrl.set_narrow_slots_live(true);
        let cmd = FakeDaemon::wait_for_cmd(&log, "SET_NARROW_SLOTS").expect("SET_NARROW_SLOTS sent");
        assert_eq!(cmd["enabled"], serde_json::json!(true));
        let start = std::time::Instant::now();
        while ctrl.state.lock().unwrap().link_status.as_ref().unwrap().narrow_slots_hz.is_empty()
            && start.elapsed() < std::time::Duration::from_secs(5)
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            ctrl.state.lock().unwrap().link_status.as_ref().unwrap().narrow_slots_hz,
            ohf_proto::DEFAULT_NARROW_SLOTS_HZ.to_vec()
        );
        assert!(ClientConfig::load_profile(Some(&prof)).narrow_slots_enabled);

        // Monitor, CW ID, and Narrow Only setup toggles also push live
        ctrl.set_monitor_dgrams_live(true);
        assert!(FakeDaemon::wait_for_cmd(&log, "SET_MONITOR").is_some());
        ctrl.set_cw_id_live(true);
        assert!(FakeDaemon::wait_for_cmd(&log, "SET_CW_ID").is_some());
        ctrl.set_narrow_only_setup(true);
        assert!(FakeDaemon::wait_for_cmd(&log, "SET_NARROW_ONLY").is_some());

        let start = std::time::Instant::now();
        while (!ctrl.state.lock().unwrap().link_status.as_ref().unwrap().narrow_only
            || !ctrl.state.lock().unwrap().link_status.as_ref().unwrap().monitor_dgrams
            || !ctrl.state.lock().unwrap().link_status.as_ref().unwrap().cw_id_enabled)
            && start.elapsed() < std::time::Duration::from_secs(5)
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let disk = ClientConfig::load_profile(Some(&prof));
        assert!(disk.narrow_slots_enabled);
        assert!(disk.monitor_dgrams);
        assert!(disk.cw_id_enabled);
        assert!(disk.narrow_only);

        let _ = std::fs::remove_file(&cfg_path);
    }

    #[test]
    fn rapid_qso_cq_defaults_to_cq_de_call_grid_and_supports_custom_templates() {
        let cfg = ClientConfig::default();
        assert_eq!(cfg.rapid_qso_cq, DEFAULT_RAPID_QSO_CQ);
        assert!(!cfg.rapid_qso_cq.to_ascii_uppercase().contains("POTA"));

        assert_eq!(
            format_rapid_qso_cq(&cfg.rapid_qso_cq, "nt7s", "cn85kc"),
            "CQ DE NT7S CN85kc"
        );
        assert_eq!(
            format_rapid_qso_cq(&cfg.rapid_qso_cq, "NT7S", ""),
            "CQ DE NT7S"
        );
        assert_eq!(
            format_rapid_qso_cq("CQ POTA US-1234 DE {call} {grid}", "nt7s", "CN85"),
            "CQ POTA US-1234 DE NT7S CN85"
        );
        assert_eq!(
            format_rapid_qso_cq("CQ DX DE NT7S", "NT7S", "CN85"),
            "CQ DX DE NT7S"
        );
        // Empty template safely falls back to the default template
        assert_eq!(format_rapid_qso_cq("   ", "NT7S", "CN85"), "CQ DE NT7S CN85");

        // TOML round-trip preserves custom rapid_qso_cq and omits default fallback cleanly
        let custom = ClientConfig {
            rapid_qso_cq: "CQ SOTA DE {CALL} {GRID}".into(),
            ..Default::default()
        };
        let toml_s = toml::to_string_pretty(&custom).unwrap();
        let parsed: ClientConfig = toml::from_str(&toml_s).unwrap();
        assert_eq!(parsed.rapid_qso_cq, "CQ SOTA DE {CALL} {GRID}");
    }

    #[test]
    fn chat_and_qso_feed_stamp_rf_freq_across_band_changes() {
        use ohf_proto::ServerEvent;

        assert_eq!(format_rf_freq_mhz(Some(14_146_500.0)).as_deref(), Some("14.1465 MHz"));
        assert_eq!(format_rf_freq_mhz(Some(0.0)), None);
        assert_eq!(format_rf_freq_mhz(None), None);

        let mut st = AppState::new(ClientConfig::default(), None);
        // 20m incoming DGRAM
        st.apply_event(ServerEvent::DgramRx {
            src: "K5PO".into(),
            dst: "CQ".into(),
            addressed_to_us: true,
            stream_id: 0,
            seq: 1,
            gear: "N2".into(),
            snr_db: Some(8.5),
            evm_db: Some(-14.0),
            cfo_hz: None,
            carrier_hz: Some(1500.0),
            rf_freq_hz: Some(14_146_500.0),
            delay_spread_ms: None,
            coherence: None,
            data_b64: "Q1EgREUgSzVQTw==".into(),
        });
        // Later switch to 40m
        st.apply_event(ServerEvent::DgramRx {
            src: "W7AW".into(),
            dst: "CQ".into(),
            addressed_to_us: true,
            stream_id: 0,
            seq: 2,
            gear: "G2".into(),
            snr_db: Some(12.0),
            evm_db: Some(-19.0),
            cfo_hz: None,
            carrier_hz: Some(1500.0),
            rf_freq_hz: Some(7_089_500.0),
            delay_spread_ms: None,
            coherence: None,
            data_b64: "Q1EgREUgVzdBVw==".into(),
        });

        assert_eq!(st.chat.len(), 2);
        assert_eq!(st.chat[0].rf_freq_hz, Some(14_146_500.0));
        assert_eq!(st.chat[1].rf_freq_hz, Some(7_089_500.0));
        assert_eq!(st.qso_feed.len(), 2);
        assert_eq!(st.qso_feed[0].rf_freq_hz, Some(14_146_500.0));
        assert_eq!(st.qso_feed[1].rf_freq_hz, Some(7_089_500.0));
    }

    #[test]
    fn file_abort_events_update_transfer_cards_and_controller_sends_stream_abort() {
        use std::sync::Arc;
        use crate::testkit::FakeDaemon;
        use ohf_proto::ServerEvent;

        let ctrl = AppController::new(ClientConfig::default(), Arc::new(|| {}));
        let (conn, log) = FakeDaemon::spawn(|cmd| match cmd["cmd"].as_str().unwrap_or("") {
            "STREAM_ABORT" => serde_json::json!({
                "ok": true,
                "cmd": "STREAM_ABORT",
                "stream_id": cmd["stream_id"],
                "side": cmd["side"],
                "aborted": true
            }),
            _ => serde_json::json!({"ok": true}),
        });
        ctrl.attach_connection_for_test(conn);

        {
            let mut st = ctrl.state.lock().unwrap();
            st.transfers.push(FileTransferItem {
                id: 1,
                dir: TransferDir::Outgoing,
                name: "big.zip".into(),
                size: 100_000,
                bytes_done: 20_000,
                peer: "K5PO".into(),
                sha256: String::new(),
                sha_ok: None,
                path: None,
                done: false,
                error: None,
                started_utc: chrono::Utc::now(),
                completed_utc: None,
            });
            st.transfers.push(FileTransferItem {
                id: 2,
                dir: TransferDir::Incoming,
                name: "photo.jpg".into(),
                size: 50_000,
                bytes_done: 10_000,
                peer: "K5PO".into(),
                sha256: String::new(),
                sha_ok: None,
                path: None,
                done: false,
                error: None,
                started_utc: chrono::Utc::now(),
                completed_utc: None,
            });
        }

        ctrl.abort_file_transfer(TransferDir::Outgoing);
        let cmd = FakeDaemon::wait_for_cmd(&log, "STREAM_ABORT").expect("STREAM_ABORT sent");
        assert_eq!(cmd["stream_id"], serde_json::json!(2));
        assert_eq!(cmd["side"], serde_json::json!("tx"));

        // Local StreamAbort event marks the outgoing card done with an abort message
        {
            let mut st = ctrl.state.lock().unwrap();
            st.apply_event(ServerEvent::StreamAbort {
                stream_id: 2,
                side: "tx".into(),
                by: "local".into(),
            });
            assert!(st.transfers[0].done);
            assert!(st.transfers[0].error.as_deref().unwrap_or("").contains("Aborted"));

            // Incoming FileRx aborted event marks the incoming card done with error
            st.apply_event(ServerEvent::FileRx {
                phase: "aborted".into(),
                name: Some("photo.jpg".into()),
                size: Some(50_000),
                bytes_rx: Some(10_000),
                pct: None,
                path: None,
                sha256: None,
                sha_ok: None,
                snr_db: None,
                peer: Some("K5PO".into()),
                error: Some("Aborted by peer".into()),
            });
            assert!(st.transfers[1].done);
            assert_eq!(st.transfers[1].error.as_deref(), Some("Aborted by peer"));
        }
    }

    #[test]
    fn stream_abort_marks_every_queued_card_and_cq_placeholders_ignore_case_pr81() {
        use ohf_proto::ServerEvent;

        let mut st = AppState::new(ClientConfig::default(), None);
        for (id, name) in [(1, "a.zip"), (2, "b.zip")] {
            st.transfers.push(FileTransferItem {
                id,
                dir: TransferDir::Outgoing,
                name: name.into(),
                size: 10_000,
                bytes_done: if id == 1 { 4_000 } else { 0 },
                peer: "K5PO".into(),
                sha256: String::new(),
                sha_ok: None,
                path: None,
                done: false,
                error: None,
                started_utc: chrono::Utc::now(),
                completed_utc: None,
            });
        }
        // The daemon drops the whole Stream #2 queue, so the file on the air (a.zip, the OLDEST
        // card) must not be left "sending" forever.
        st.apply_event(ServerEvent::StreamAbort {
            stream_id: 2,
            side: "tx".into(),
            by: "local".into(),
        });
        assert!(st.transfers.iter().all(|t| t.done && t.error.is_some()));

        assert_eq!(
            format_rapid_qso_cq("CQ DE {Call} {Grid}", "nt7s", "CN85kc"),
            "CQ DE NT7S CN85kc"
        );
        assert_eq!(format_rapid_qso_cq("{cAlL}{CALL}", "nt7s", ""), "NT7SNT7S");
    }

    #[test]
    fn sync_auto_cq_text_updates_after_wizard_and_preserves_manual_edits() {
        let mut cq_input = "CQ DE N0CALL".to_owned();
        let mut cq_auto = cq_input.clone();

        // Completing the First-Run Wizard replaces "CQ DE N0CALL" with the real callsign and grid.
        sync_auto_cq_text(&mut cq_input, &mut cq_auto, "CQ DE W7XYZ CN85kc".into());
        assert_eq!(cq_input, "CQ DE W7XYZ CN85kc");

        // Editing the CQ template updates the untouched text.
        sync_auto_cq_text(&mut cq_input, &mut cq_auto, "CQ POTA US-1234 DE W7XYZ CN85kc".into());
        assert_eq!(cq_input, "CQ POTA US-1234 DE W7XYZ CN85kc");

        // A manual edit survives later config changes.
        cq_input = "CQ DX W7XYZ".into();
        sync_auto_cq_text(&mut cq_input, &mut cq_auto, "CQ DE W7XYZ CN85".into());
        assert_eq!(cq_input, "CQ DX W7XYZ");
    }

    #[test]
    fn pskreporter_mismatch_warning_only_when_restart_helps_pr81() {
        let mut cfg = ClientConfig {
            pskreporter_enabled: true,
            ..Default::default()
        };
        assert!(cfg.pskreporter_running_mismatch_warning(None).is_none(), "older daemon: unknown");
        assert!(cfg.pskreporter_running_mismatch_warning(Some(true)).is_none());
        assert!(cfg
            .pskreporter_running_mismatch_warning(Some(false))
            .is_some_and(|w| w.contains("restart")));
        cfg.pskreporter_enabled = false;
        assert!(cfg.pskreporter_running_mismatch_warning(Some(true)).is_some());
        // Local Setup cannot restart a remote daemon.
        cfg.daemon_mode = DaemonMode::Remote;
        assert!(cfg.pskreporter_running_mismatch_warning(Some(true)).is_none());
        // Simulated UDP backend with the default live host intentionally omits `--pskreporter`,
        // so `running=false` is expected and must not prompt a futile restart.
        cfg.daemon_mode = DaemonMode::ManagedLocal;
        cfg.audio_backend = "udp".into();
        cfg.pskreporter_enabled = true;
        assert!(cfg.pskreporter_running_mismatch_warning(Some(false)).is_none());
        cfg.pskreporter_host = "127.0.0.1".into();
        assert!(cfg.pskreporter_running_mismatch_warning(Some(false)).is_some());
    }

    #[test]
    fn github_issue_url_prefills_title_with_current_version() {
        let mut st = AppState::new(ClientConfig::default(), None);
        st.config.callsign = "NT7S".into();
        let input = DiagnosticReportInput {
            kind: ReportKind::Bug,
            rig_model: "Yaesu FT-857D".into(),
            band_power: "20m 25W".into(),
            summary: "TX audio silent on DIG mode".into(),
            include_failed_wavs: false,
        };
        let url = build_github_issue_url(&st, &input);
        assert!(url.contains("&title="), "expected pre-filled title in URL: {url}");
        assert!(
            url.contains(&format!("ohf-gui%20{CURRENT_VERSION}")),
            "expected current version in title: {url}"
        );
        assert!(!url.contains("0.4.0-beta.1"));
    }

    #[test]
    fn dgram_rf_freq_matches_engine_carrier_rules_and_start_closes_replaced_incoming_pr81() {
        use std::sync::Arc;
        use ohf_proto::{LinkStatus, ServerEvent};

        let ctrl = AppController::new(ClientConfig::default(), Arc::new(|| {}));
        {
            let mut st = ctrl.state.lock().unwrap();
            let ls: LinkStatus = serde_json::from_value(serde_json::json!({
                "callsign": "NT7S",
                "state": "CONNECTED",
                "peer": "K5PO",
                "session_id": 1,
                "tx_gear": "N1",
                "tx_bps": 240,
                "narrow_only": false,
                "narrow_locked": false,
                "unattended": false,
                "regulatory_blocks": 0,
                "channel_busy": false,
                "ignore_busy": false,
                "session_carrier_hz": 600.0,
                "narrow_slots_hz": [],
                "monitor_dgrams": false,
                "dial_freq_hz": 14_145_000.0,
                "rx_snr_db": null,
                "rx_evm_db": null,
                "tx_check": { "state": "none", "reports": 0 },
                "rx_cfo_hz": 0.0,
                "hum_freq_hz": 0.0,
                "delay_spread_ms": 0.0,
                "doppler_coherence": 1.0,
                "tx_queue_bytes": 0,
                "pending_dgrams": 0,
                "pending_beacons": 0,
                "heard_count": 0,
                "in_flight_seq": null,
                "in_flight_rv": null,
                "frames_tx": 0,
                "frames_rx": 0,
                "harq_repairs_tx": 0,
                "harq_repairs_rx": 0,
                "bytes_tx_app": 0,
                "bytes_rx_app": 0,
                "bytes_tx_wire": 0,
                "id_due_in_sec": 600.0
            }))
            .unwrap();
            st.link_status = Some(ls);
        }

        // Wide gear G2 always transmits at 1500 Hz even if carrier_hz=Some(600.0) or session_carrier=600 Hz
        ctrl.send_dgram("CQ", "CQ WIDE", 0, Some("G2".into()), Some(600.0));
        // Narrow gear N1 with explicit slot 600 Hz stamps dial + 600 Hz
        ctrl.send_dgram("CQ", "CQ NARROW", 0, Some("N1".into()), Some(600.0));
        // Narrow gear N1 with carrier_hz=None stamps dial + 1500 Hz (matches engine.rs)
        ctrl.send_dgram("CQ", "CQ NARROW DEFAULT", 0, Some("N1".into()), None);

        let mut st = ctrl.state.lock().unwrap();
        let freqs: Vec<Option<f64>> = st.chat.iter().map(|m| m.rf_freq_hz).collect();
        assert_eq!(
            freqs,
            vec![
                Some(14_146_500.0),
                Some(14_145_600.0),
                Some(14_146_500.0),
            ]
        );

        // Finding #7 defense-in-depth: a new incoming `start` closes any stale unfinished incoming card
        st.apply_event(ServerEvent::FileRx {
            phase: "start".into(),
            name: Some("first.bin".into()),
            size: Some(4096),
            bytes_rx: Some(0),
            pct: Some(0.0),
            path: None,
            sha256: None,
            sha_ok: None,
            snr_db: None,
            peer: Some("K5PO".into()),
            error: None,
        });
        assert!(!st.transfers[0].done);
        st.apply_event(ServerEvent::FileRx {
            phase: "start".into(),
            name: Some("second.bin".into()),
            size: Some(1024),
            bytes_rx: Some(0),
            pct: Some(0.0),
            path: None,
            sha256: None,
            sha_ok: None,
            snr_db: None,
            peer: Some("K5PO".into()),
            error: None,
        });
        assert_eq!(st.transfers.len(), 2);
        assert!(st.transfers[0].done && st.transfers[0].error.is_some());
        assert!(!st.transfers[1].done);
    }

    #[test]
    fn cat_live_transitions_surface_offline_and_reconnect_alerts() {
        use ohf_proto::{LinkStatus, ServerEvent};

        let base_json = serde_json::json!({
            "callsign": "K5PO",
            "state": "IDLE",
            "peer": null,
            "session_id": 0,
            "last_disconnect_reason": null,
            "tx_gear": "G2",
            "tx_bps": 1800,
            "narrow_only": false,
            "narrow_locked": false,
            "unattended": false,
            "regulatory_blocks": 0,
            "channel_busy": false,
            "ignore_busy": false,
            "session_carrier_hz": 1500.0,
            "narrow_slots_hz": [],
            "monitor_dgrams": false,
            "dial_freq_hz": 14_145_000.0,
            "cat_live": true,
            "rx_snr_db": null,
            "rx_evm_db": null,
            "tx_check": { "state": "untested", "reports": 0, "best_evm_db": null },
            "rx_cfo_hz": 0.0,
            "hum_freq_hz": 0.0,
            "delay_spread_ms": 0.0,
            "doppler_coherence": 1.0,
            "tx_queue_bytes": 0,
            "pending_dgrams": 0,
            "pending_beacons": 0,
            "heard_count": 0,
            "in_flight_seq": null,
            "in_flight_rv": null,
            "frames_tx": 0,
            "frames_rx": 0,
            "harq_repairs_tx": 0,
            "harq_repairs_rx": 0,
            "bytes_tx_app": 0,
            "bytes_rx_app": 0,
            "bytes_tx_wire": 0
        });
        let base: LinkStatus = serde_json::from_value(base_json).unwrap();

        let mut st = AppState::new(ClientConfig::default(), None);
        st.apply_event(ServerEvent::LinkStatus(Box::new(base.clone())));
        assert!(st.last_notice.is_none());
        assert!(st.chat.is_empty());

        // CAT drops offline -> clear notice + CAT system chat alert
        let mut cat_down = base.clone();
        cat_down.cat_live = Some(false);
        st.apply_event(ServerEvent::LinkStatus(Box::new(cat_down.clone())));
        assert!(
            st.last_notice
                .as_deref()
                .is_some_and(|n| n.contains("CAT offline")),
            "expected CAT offline notice, got {:?}",
            st.last_notice
        );
        assert_eq!(
            st.chat.iter().filter(|m| m.from == "CAT" && m.is_system).count(),
            1,
            "expected one CAT offline chat alert"
        );

        // Repeated offline poll does not duplicate the CAT chat alert
        st.apply_event(ServerEvent::LinkStatus(Box::new(cat_down.clone())));
        assert_eq!(
            st.chat.iter().filter(|m| m.from == "CAT" && m.is_system).count(),
            1,
            "repeated CAT offline status must not spam duplicate chat alerts"
        );

        // CAT recovers -> clear reconnect notice + CAT system chat alert
        st.apply_event(ServerEvent::LinkStatus(Box::new(base)));
        assert_eq!(st.last_notice.as_deref(), Some("CAT reconnected."));
        assert!(
            st.chat
                .back()
                .is_some_and(|m| m.from == "CAT" && m.is_system && m.text == "CAT reconnected."),
            "expected CAT reconnected chat alert, got {:?}",
            st.chat.back().map(|m| (&m.from, &m.text))
        );

        // Starting directly with CAT offline sets the notice without spamming a chat drop alert
        let mut st_cold = AppState::new(ClientConfig::default(), None);
        st_cold.apply_event(ServerEvent::LinkStatus(Box::new(cat_down)));
        assert!(
            st_cold
                .last_notice
                .as_deref()
                .is_some_and(|n| n.contains("CAT offline")),
            "expected CAT offline notice on initial offline status"
        );
        assert!(
            st_cold.chat.is_empty(),
            "initial offline status should not push a disconnect chat line"
        );
    }

    #[test]
    fn link_status_audio_health_transitions_surface_rx_and_tx_warnings() {
        use ohf_proto::{LinkStatus, ServerEvent};

        let mut st = AppState::new(ClientConfig::default(), None);
        let base: LinkStatus = blank_link_status();
        st.apply_event(ServerEvent::LinkStatus(Box::new(base.clone())));

        // RX stalled -> clear notice pointing to audio source
        let mut rx_stalled = base.clone();
        rx_stalled.rx_audio_stalled = true;
        rx_stalled.rx_audio_stalls = 1;
        st.apply_event(ServerEvent::LinkStatus(Box::new(rx_stalled)));
        assert!(
            st.last_notice
                .as_deref()
                .is_some_and(|n| n.contains("RX audio stalled")),
            "expected RX stall notice, got {:?}",
            st.last_notice
        );

        // RX recovered -> clear recovery notice
        st.apply_event(ServerEvent::LinkStatus(Box::new(base.clone())));
        assert!(
            st.last_notice
                .as_deref()
                .is_some_and(|n| n.contains("RX audio stream recovered")),
            "expected RX recovery notice, got {:?}",
            st.last_notice
        );

        // RX flat silent -> clear notice
        let mut rx_silent = base.clone();
        rx_silent.rx_audio_silent = true;
        st.apply_event(ServerEvent::LinkStatus(Box::new(rx_silent)));
        assert!(
            st.last_notice
                .as_deref()
                .is_some_and(|n| n.contains("flat silent")),
            "expected RX silent notice, got {:?}",
            st.last_notice
        );

        // TX audio error -> clear notice surfacing failure reason
        let mut tx_err = base.clone();
        tx_err.tx_audio_errors = 1;
        tx_err.last_tx_audio_error = Some("TX output stream timed out".into());
        st.apply_event(ServerEvent::LinkStatus(Box::new(tx_err)));
        assert!(
            st.last_notice
                .as_deref()
                .is_some_and(|n| n.contains("TX audio error") && n.contains("timed out")),
            "expected TX audio error notice, got {:?}",
            st.last_notice
        );

        // DaemonAlert followed immediately by matching LinkStatus must NOT duplicate chat alerts.
        let mut st_dedup = AppState::new(ClientConfig::default(), None);
        st_dedup.apply_event(ServerEvent::LinkStatus(Box::new(base.clone())));
        st_dedup.apply_event(ServerEvent::DaemonAlert {
            level: "warning".into(),
            code: "rx_audio_stall".into(),
            message: "RX audio input stalled (2500 ms without callbacks); reopening input stream...".into(),
        });
        let chat_after_alert = st_dedup.chat.len();
        let mut stalled2 = base;
        st_dedup.apply_event(ServerEvent::LinkStatus(Box::new({
            stalled2.rx_audio_stalled = true;
            stalled2.rx_audio_stalls = 1;
            stalled2
        })));
        assert_eq!(
            st_dedup.chat.len(),
            chat_after_alert,
            "LinkStatus must not push a duplicate [AUDIO] chat line right after matching DaemonAlert"
        );
    }

    /// PR #97 review: narrow TX is legal anywhere but wide TX on a narrow segment is not, and the
    /// engine services its TX queue as soon as a QSY completes. Going narrow must switch before
    /// tuning; going wide must tune before switching. A failed narrow QSY reverts the switch on
    /// the daemon and restores the Auto-CQ gear the optimistic switch changed.
    #[test]
    fn select_calling_preset_orders_narrow_switch_by_direction_pr97() {
        use crate::testkit::FakeDaemon;
        use ohf_proto::CallingMode;

        let order = |log: &crate::testkit::CmdLog| -> Vec<String> {
            log.lock()
                .unwrap()
                .iter()
                .map(|v| match v["cmd"].as_str().unwrap_or("") {
                    "SET_NARROW_ONLY" => format!("NARROW={}", v["enabled"]),
                    other => other.to_owned(),
                })
                .collect()
        };
        let wait_n = |log: &crate::testkit::CmdLog, n: usize| {
            let t0 = std::time::Instant::now();
            while log.lock().unwrap().len() < n && t0.elapsed() < std::time::Duration::from_secs(5) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        };
        let setup = |narrow_now: bool, fail_freq: bool| {
            let ctrl = std::sync::Arc::new(crate::state::AppController::new(
                ClientConfig::default(),
                std::sync::Arc::new(|| {}),
            ));
            let mut ls = blank_link_status();
            ls.narrow_only = narrow_now;
            ctrl.state.lock().unwrap().link_status = Some(ls);
            let (conn, log) = FakeDaemon::spawn(move |req| {
                if req["cmd"] == "SET_FREQ" && fail_freq {
                    serde_json::json!({"ok": false, "error": "CAT QSY failed"})
                } else if req["cmd"] == "SET_NARROW_ONLY" {
                    serde_json::json!({"ok": true, "narrow_only": req["enabled"]})
                } else {
                    serde_json::json!({"ok": true, "freq_hz": req["freq_hz"], "source": "cat"})
                }
            });
            ctrl.attach_connection_for_test(conn);
            (ctrl, log)
        };

        // Wide -> narrow preset: switch first, then tune.
        let (ctrl, log) = setup(false, false);
        ctrl.select_calling_preset(10_145_000.0, CallingMode::Narrow);
        wait_n(&log, 2);
        assert_eq!(order(&log), vec!["NARROW=true", "SET_FREQ"]);
        assert!(ctrl.state.lock().unwrap().link_status.as_ref().unwrap().narrow_only);

        // Narrow -> wide preset: tune first, then switch.
        let (ctrl, log) = setup(true, false);
        ctrl.select_calling_preset(14_145_000.0, CallingMode::Wide);
        wait_n(&log, 2);
        assert_eq!(order(&log), vec!["SET_FREQ", "NARROW=false"]);

        // Narrow preset whose QSY fails: the switch is reverted on the daemon, and the Auto-CQ
        // gear forced to N1 by the optimistic switch is restored.
        let (ctrl, log) = setup(false, true);
        {
            let mut st = ctrl.state.lock().unwrap();
            st.auto_cq.active = true;
            st.auto_cq.gear = "G3".into();
        }
        ctrl.select_calling_preset(10_145_000.0, CallingMode::Narrow);
        wait_n(&log, 3);
        assert_eq!(order(&log), vec!["NARROW=true", "SET_FREQ", "NARROW=false"]);
        let (narrow, gear) = {
            let st = ctrl.state.lock().unwrap();
            (st.link_status.as_ref().unwrap().narrow_only, st.auto_cq.gear.clone())
        };
        assert!(!narrow, "narrow flag must be restored");
        assert_eq!(gear, "G3", "Auto-CQ gear must be restored after a failed QSY");
    }

    #[test]
    fn select_calling_preset_does_not_switch_narrow_mode_when_set_freq_fails() {
        use crate::testkit::FakeDaemon;
        use ohf_proto::CallingMode;

        let ctrl = std::sync::Arc::new(crate::state::AppController::new(
            ClientConfig::default(),
            std::sync::Arc::new(|| {}),
        ));
        let mut ls = blank_link_status();
        ls.narrow_only = true;
        ls.dial_freq_hz = Some(10_145_000.0);
        ctrl.state.lock().unwrap().link_status = Some(ls);

        let (conn, log) = FakeDaemon::spawn(|req| {
            if req["cmd"] == "SET_FREQ" {
                serde_json::json!({"ok": false, "error": "Cannot QSY while transmitting"})
            } else {
                serde_json::json!({"ok": true})
            }
        });
        ctrl.attach_connection_for_test(conn);

        // Attempt to select a Wide 20m preset while SET_FREQ is refused.
        ctrl.select_calling_preset(14_145_000.0, CallingMode::Wide);
        assert!(
            FakeDaemon::wait_for_cmd(&log, "SET_FREQ").is_some(),
            "SET_FREQ must be attempted"
        );
        std::thread::sleep(std::time::Duration::from_millis(250));
        assert!(
            !log.lock().unwrap().iter().any(|v| v["cmd"] == "SET_NARROW_ONLY"),
            "SET_NARROW_ONLY must NOT be sent when SET_FREQ fails: {:?}",
            log.lock().unwrap()
        );
        assert!(
            ctrl.state.lock().unwrap().link_status.as_ref().unwrap().narrow_only,
            "optimistic narrow_only change must be rolled back when SET_FREQ fails"
        );
    }

    /// PR #97 final review: `on_modem_disconnected(..., false)` must clear TX audio error state
    /// and alert dedup maps so offline UI never shows a stale error badge and a restarted daemon's
    /// first TX error (`tx_audio_errors == 1`) is still surfaced.
    #[test]
    fn on_modem_disconnected_clears_tx_audio_error_and_rearms_transition_pr97() {
        use ohf_proto::ServerEvent;
        let mut st = AppState::new(ClientConfig::default(), None);
        let mut s1 = blank_link_status();
        s1.tx_audio_errors = 2;
        s1.rx_audio_stalls = 3;
        s1.rx_audio_stalled = true;
        s1.last_tx_audio_error = Some("TX output stream timed out".into());
        st.apply_event(ServerEvent::LinkStatus(Box::new(s1)));
        assert_eq!(st.link_status.as_ref().unwrap().tx_audio_errors, 2);

        st.on_modem_disconnected("daemon restarted", false);
        let ls = st.link_status.as_ref().unwrap();
        assert_eq!(ls.tx_audio_errors, 0);
        assert_eq!(ls.rx_audio_stalls, 0);
        assert!(ls.last_tx_audio_error.is_none());
        assert!(!ls.rx_audio_stalled);

        // Fresh daemon hits its first TX error (count 1 <= prior 2): must still emit [AUDIO].
        let before = st.chat.len();
        let mut s2 = blank_link_status();
        s2.tx_audio_errors = 1;
        s2.last_tx_audio_error = Some("device unplugged".into());
        st.apply_event(ServerEvent::LinkStatus(Box::new(s2)));
        assert!(
            st.chat.iter().skip(before).any(|m| m.from == "AUDIO" && m.text.contains("device unplugged")),
            "first TX error after reconnect must not be suppressed by pre-disconnect count or dedup"
        );
    }

    /// PR #97 final review: dedup must work in both arrival orders (`LinkStatus -> DaemonAlert`
    /// and `DaemonAlert -> LinkStatus`), while two consecutive genuine `DaemonAlert`s both show.
    #[test]
    fn link_status_and_daemon_alert_dedup_both_directions_pr97() {
        use ohf_proto::ServerEvent;
        let mut st = AppState::new(ClientConfig::default(), None);
        st.apply_event(ServerEvent::LinkStatus(Box::new(blank_link_status())));

        // Order 1: LinkStatus arrives first, then matching DaemonAlert -> only 1 chat line.
        let mut err1 = blank_link_status();
        err1.tx_audio_errors = 1;
        err1.last_tx_audio_error = Some("timeout 1".into());
        st.apply_event(ServerEvent::LinkStatus(Box::new(err1)));
        st.apply_event(ServerEvent::DaemonAlert {
            level: "error".into(),
            code: "tx_audio_error".into(),
            message: "TX audio error (oneshot_playback): timeout 1".into(),
        });
        let audio_lines = st
            .chat
            .iter()
            .filter(|m| m.from == "AUDIO" || m.from == "ALERT")
            .count();
        assert_eq!(audio_lines, 1, "LinkStatus -> DaemonAlert must not duplicate: {:?}", st.chat);

        // Order 2: Next genuine DaemonAlert arrives first, then matching LinkStatus -> +1 chat line.
        st.apply_event(ServerEvent::DaemonAlert {
            level: "error".into(),
            code: "tx_audio_error".into(),
            message: "TX audio error (oneshot_playback): timeout 2".into(),
        });
        let mut err2 = blank_link_status();
        err2.tx_audio_errors = 2;
        err2.last_tx_audio_error = Some("timeout 2".into());
        st.apply_event(ServerEvent::LinkStatus(Box::new(err2)));
        let audio_lines = st
            .chat
            .iter()
            .filter(|m| m.from == "AUDIO" || m.from == "ALERT")
            .count();
        assert_eq!(audio_lines, 2, "DaemonAlert -> LinkStatus must not duplicate: {:?}", st.chat);

        // Two consecutive genuine DaemonAlerts within 5 s must both be surfaced.
        st.apply_event(ServerEvent::DaemonAlert {
            level: "error".into(),
            code: "tx_audio_error".into(),
            message: "TX audio error (oneshot_playback): timeout 3".into(),
        });
        let audio_lines = st
            .chat
            .iter()
            .filter(|m| m.from == "AUDIO" || m.from == "ALERT")
            .count();
        assert_eq!(audio_lines, 3, "second genuine DaemonAlert must not be suppressed");
    }

    /// PR #97 final review: rapid `select_calling_preset` clicks while CAT is tuning must
    /// serialize cleanly without interleaving `SET_NARROW_ONLY`/`SET_FREQ` or leaving the rig on
    /// the wrong mode.
    #[test]
    fn rapid_select_calling_preset_clicks_serialize_without_interleaving_pr97() {
        use crate::testkit::FakeDaemon;
        use ohf_proto::CallingMode;

        let ctrl = std::sync::Arc::new(crate::state::AppController::new(
            ClientConfig::default(),
            std::sync::Arc::new(|| {}),
        ));
        let mut ls = blank_link_status();
        ls.narrow_only = false;
        ls.dial_freq_hz = Some(14_145_000.0);
        ctrl.state.lock().unwrap().link_status = Some(ls);

        let (conn, log) = FakeDaemon::spawn(|req| {
            if req["cmd"] == "SET_FREQ" {
                std::thread::sleep(std::time::Duration::from_millis(80));
                serde_json::json!({"ok": true, "freq_hz": req["freq_hz"], "source": "cat"})
            } else if req["cmd"] == "SET_NARROW_ONLY" {
                serde_json::json!({"ok": true, "narrow_only": req["enabled"]})
            } else {
                serde_json::json!({"ok": true})
            }
        });
        ctrl.attach_connection_for_test(conn);

        // Click Narrow 30m, then immediately click Wide 20m while 30m QSY is in flight.
        ctrl.select_calling_preset(10_145_000.0, CallingMode::Narrow);
        std::thread::sleep(std::time::Duration::from_millis(20));
        ctrl.select_calling_preset(14_145_000.0, CallingMode::Wide);

        let t0 = std::time::Instant::now();
        while t0.elapsed() < std::time::Duration::from_secs(5) {
            let done = {
                let l = log.lock().unwrap();
                l.last().is_some_and(|v| v["cmd"] == "SET_NARROW_ONLY" && v["enabled"] == false)
                    || (l.len() == 1 && l[0]["cmd"] == "SET_FREQ" && l[0]["freq_hz"] == 14_145_000.0)
            };
            if done {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        std::thread::sleep(std::time::Duration::from_millis(150));

        let cmds: Vec<String> = log
            .lock()
            .unwrap()
            .iter()
            .map(|v| match v["cmd"].as_str().unwrap_or("") {
                "SET_NARROW_ONLY" => format!("NARROW={}", v["enabled"]),
                "SET_FREQ" => format!("FREQ={}", v["freq_hz"].as_f64().unwrap_or(0.0) as u64),
                other => other.to_owned(),
            })
            .collect();
        // Either Click 1 ran completely before Click 2, or Click 1 was skipped as superseded:
        // in both cases no interleaving is possible and final state is Wide on 14.145 MHz.
        assert!(
            cmds == vec!["NARROW=true", "FREQ=10145000", "FREQ=14145000", "NARROW=false"]
                || cmds == vec!["FREQ=14145000"],
            "unexpected interleaved command sequence: {cmds:?}"
        );
        let st = ctrl.state.lock().unwrap();
        let ls = st.link_status.as_ref().unwrap();
        assert!(!ls.narrow_only, "final mode must be Wide");
        assert_eq!(ls.dial_freq_hz, Some(14_145_000.0));
    }

    /// PR #107 review: while a managed daemon is running, editing Winlink/KISS ports in config
    /// must keep `displayed_winlink_ports()` / `displayed_kiss_port()` anchored to the daemon's
    /// actually bound ports (flagged `pending_restart = true`) until restart; and a conflicting
    /// KISS/Winlink port config must refuse managed start/restart without tearing down the link.
    #[test]
    fn live_tnc_ports_stay_truthful_until_restart_and_conflict_blocks_start_pr107() {
        let cfg = ClientConfig {
            winlink_enabled: true,
            winlink_ctrl_port: 8300,
            winlink_data_port: 8301,
            kiss_enabled: false,
            kiss_port: 8100,
            ..Default::default()
        };
        let ctrl = AppController::new(cfg, std::sync::Arc::new(|| {}));
        {
            let mut st = ctrl.state.lock().unwrap();
            st.conn_state = ConnectionState::Connected {
                host: "127.0.0.1".into(),
                api_port: 41000,
                telemetry_port: 41001,
                managed: true,
            };
            st.active_tnc_ports = Some(ActiveTncPorts {
                winlink_ctrl_port: Some(8300),
                winlink_data_port: Some(8301),
                kiss_port: None,
            });
            assert_eq!(st.displayed_winlink_ports(), (8300, 8301, false));
            assert!(st.is_winlink_listening_live());
            assert_eq!(st.displayed_kiss_port(), (None, false));

            // Edit Winlink Control to 8310 (auto-follows Data to 8311) without restarting.
            st.config.set_winlink_ctrl_port(8310).unwrap();
            assert_eq!(st.displayed_winlink_ports(), (8300, 8301, true));
            assert!(st.is_winlink_listening_live());

            // Enable KISS on 8310 (colliding with Winlink Control 8310): must block managed start.
            st.config.kiss_enabled = true;
            st.config.set_kiss_port(8310).unwrap();
            assert_eq!(st.displayed_kiss_port(), (None, true));
            assert!(st.config.tnc_port_conflict_warning().is_some());
        }

        ctrl.start_or_connect();
        let st = ctrl.state.lock().unwrap();
        assert!(
            matches!(st.conn_state, ConnectionState::Connected { managed: true, .. }),
            "refused start on port conflict must not tear down an active managed session"
        );
        assert!(
            st.last_notice
                .as_deref()
                .is_some_and(|n| n.contains("Cannot start modem") && n.contains("KISS")),
            "expected port-conflict refusal notice, got {:?}",
            st.last_notice
        );
    }

    #[test]
    fn ohfd_repeat_enforces_safety_gates_and_stops_on_link_tx_hold_or_disconnect() {
        let cfg = ClientConfig {
            callsign: "N0CALL".into(),
            ..Default::default()
        };
        let ctrl = std::sync::Arc::new(AppController::new(cfg, std::sync::Arc::new(|| {})));

        // 1. Refuses N0CALL
        ctrl.start_ohfd_repeat(OhfdRepeatConfig::default());
        assert!(!ctrl.state.lock().unwrap().ohfd_repeat.active);
        assert!(ctrl
            .state
            .lock()
            .unwrap()
            .last_notice
            .as_deref()
            .is_some_and(|n| n.contains("callsign")));

        // 2. Refuses offline modem even with valid callsign
        ctrl.state.lock().unwrap().config.callsign = "NT7S".into();
        ctrl.start_ohfd_repeat(OhfdRepeatConfig::default());
        assert!(!ctrl.state.lock().unwrap().ohfd_repeat.active);
        assert!(ctrl
            .state
            .lock()
            .unwrap()
            .last_notice
            .as_deref()
            .is_some_and(|n| n.contains("offline")));

        // 3. Active repeat stops immediately when a link connects, TX Hold latches, or modem disconnects.
        {
            let mut st = ctrl.state.lock().unwrap();
            st.ohfd_repeat.active = true;
            st.ohfd_repeat.sent_count = 2;
            st.ohfd_repeat.phase = OhfdRepeatPhase::Waiting {
                wait_until: std::time::Instant::now() + std::time::Duration::from_secs(60),
                total_wait_sec: 60,
                next_tier: "OHFD120".into(),
                deferred_busy: false,
            };
            st.apply_event(ohf_proto::ServerEvent::State {
                state: "CONNECTED".into(),
                peer: Some("OK1HRA".into()),
            });
            assert!(!st.ohfd_repeat.active, "link activation must stop OHFD repeat");
            assert!(st
                .ohfd_repeat
                .last_stop_reason
                .as_deref()
                .is_some_and(|r| r.contains("CONNECTED")));

            // Re-arm and verify set_tx_hold(true) stops repeat
            st.ohfd_repeat.active = true;
            st.ohfd_repeat.phase = OhfdRepeatPhase::Waiting {
                wait_until: std::time::Instant::now() + std::time::Duration::from_secs(60),
                total_wait_sec: 60,
                next_tier: "OHFD60".into(),
                deferred_busy: false,
            };
        }
        ctrl.set_tx_hold(true);
        assert!(!ctrl.state.lock().unwrap().ohfd_repeat.active, "TX Hold must stop OHFD repeat");

        // Re-arm and verify abort_ohfd_tx stops repeat
        ctrl.state.lock().unwrap().ohfd_repeat.active = true;
        ctrl.abort_ohfd_tx();
        assert!(!ctrl.state.lock().unwrap().ohfd_repeat.active, "abort_ohfd_tx must stop OHFD repeat");

        // Re-arm and verify on_modem_disconnected stops repeat
        {
            let mut st = ctrl.state.lock().unwrap();
            st.ohfd_repeat.active = true;
            st.on_modem_disconnected("modem stopped", true);
            assert!(!st.ohfd_repeat.active, "disconnect must stop OHFD repeat");
        }
    }

    #[test]
    fn ohfd_repeat_cycles_tiers_offsets_and_power_steps_then_stops_at_max_tx() {
        use crate::testkit::FakeDaemon;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cfg = ClientConfig {
            callsign: "NT7S-7".into(),
            grid: "CN85kc".into(),
            pwr_dbm: 50, // 100 W rig
            ohfd_tx_backoff_db: 6.0,
            ohfd_tx_power_mode: OhfdTxPowerMode::Auto,
            ..Default::default()
        };
        let ctrl = std::sync::Arc::new(AppController::new(cfg, std::sync::Arc::new(|| {})));
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let calls_c = std::sync::Arc::clone(&calls);
        let (conn, log) = FakeDaemon::spawn(move |cmd| {
            if cmd["cmd"] == "OHFD_TX" {
                let n = calls_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // First attempt sees a transient busy refusal -> sequencer must defer, not fail or advance step!
                    return serde_json::json!({"ok": false, "error": "OHFD_TX refused: channel is busy"});
                }
            }
            serde_json::json!({"ok": true})
        });
        ctrl.attach_connection_for_test(conn);
        ctrl.state.lock().unwrap().conn_state = ConnectionState::Connected {
            host: "127.0.0.1".into(),
            api_port: 1,
            telemetry_port: 0,
            managed: false,
        };

        // Older daemon without backoff support must refuse start when power stepping or backoff > 0.
        let mut ls = blank_link_status();
        ls.ohfd_tx_backoff_supported = false;
        ctrl.state.lock().unwrap().link_status = Some(ls.clone());
        ctrl.start_ohfd_repeat(OhfdRepeatConfig {
            tier_plan: OhfdTierPlan::Cycle60_120,
            offset_plan: OhfdOffsetPlan::Spread,
            power_step: OhfdPowerStep::StepDown3dB,
            gap_sec: 15,
            jitter_max_sec: 0,
            max_tx: Some(2),
            ..Default::default()
        });
        assert!(
            !ctrl.state.lock().unwrap().ohfd_repeat.active,
            "must refuse start on daemon without backoff support"
        );

        // Enable backoff support and start the 2-TX sequence.
        ls.ohfd_tx_backoff_supported = true;
        ctrl.state.lock().unwrap().link_status = Some(ls);
        ctrl.start_ohfd_repeat(OhfdRepeatConfig {
            tier_plan: OhfdTierPlan::Cycle60_120,
            is_short_text: false,
            text: "TEST".into(),
            offset_plan: OhfdOffsetPlan::Spread,
            power_step: OhfdPowerStep::StepDown3dB,
            gap_sec: 15,
            jitter_max_sec: 0,
            max_tx: Some(2),
        });
        assert!(ctrl.state.lock().unwrap().ohfd_repeat.active);

        // Wait for first attempt (which gets busy refusal -> Waiting with deferred_busy=true, sent_count=0).
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(5) {
            let st = ctrl.state.lock().unwrap();
            if matches!(
                st.ohfd_repeat.phase,
                OhfdRepeatPhase::Waiting {
                    deferred_busy: true,
                    ..
                }
            ) {
                break;
            }
            drop(st);
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        {
            let mut st = ctrl.state.lock().unwrap();
            assert_eq!(st.ohfd_repeat.sent_count, 0, "busy deferral must not consume a TX slot");
            // Fast-forward retry wait so the test completes rapidly.
            if let OhfdRepeatPhase::Waiting {
                ref mut wait_until, ..
            } = st.ohfd_repeat.phase
            {
                *wait_until = std::time::Instant::now();
            }
        }

        // Wait for accepted TX #1 (log len == 2: busy refusal + accepted OHFD60).
        let start = std::time::Instant::now();
        while log.lock().unwrap().len() < 2 && start.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(log.lock().unwrap().len() >= 2, "expected accepted TX #1");

        // Simulate daemon reporting TX #1 active then complete (ohfd_tx_count -> 1).
        {
            let mut st = ctrl.state.lock().unwrap();
            let ls = st.link_status.as_mut().unwrap();
            ls.ohfd_tx_active = true;
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        {
            let mut st = ctrl.state.lock().unwrap();
            let ls = st.link_status.as_mut().unwrap();
            ls.ohfd_tx_active = false;
            ls.ohfd_tx_count = 1;
        }

        // Wait for sequencer to enter cool-down Waiting for OHFD120, then fast-forward cool-down.
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(5) {
            let mut st = ctrl.state.lock().unwrap();
            if let OhfdRepeatPhase::Waiting {
                ref mut wait_until,
                ref next_tier,
                deferred_busy: false,
                ..
            } = st.ohfd_repeat.phase
            {
                assert_eq!(next_tier, "OHFD120");
                *wait_until = std::time::Instant::now();
                break;
            }
            drop(st);
            std::thread::sleep(std::time::Duration::from_millis(25));
        }

        // Wait for TX #2 (OHFD120, log len == 3).
        let start = std::time::Instant::now();
        while log.lock().unwrap().len() < 3 && start.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(log.lock().unwrap().len(), 3, "expected TX #2");

        // Simulate TX #2 completion -> sequencer must auto-stop at max_tx=2.
        {
            let mut st = ctrl.state.lock().unwrap();
            let ls = st.link_status.as_mut().unwrap();
            ls.ohfd_tx_active = false;
            ls.ohfd_tx_count = 2;
        }
        let start = std::time::Instant::now();
        while ctrl.state.lock().unwrap().ohfd_repeat.active
            && start.elapsed() < std::time::Duration::from_secs(5)
        {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        {
            let st = ctrl.state.lock().unwrap();
            assert!(!st.ohfd_repeat.active, "sequencer must stop after max_tx");
            assert_eq!(st.ohfd_repeat.sent_count, 2);
            assert!(st
                .ohfd_repeat
                .last_stop_reason
                .as_deref()
                .is_some_and(|r| r.contains("Completed (2 TX sent)")));
        }

        // Verify the two accepted commands cycled tier, spread offset, split SSID, and stepped power cleanly.
        let cmds = log.lock().unwrap();
        let tx1 = &cmds[1];
        let tx2 = &cmds[2];
        assert_eq!(tx1["tier"], "OHFD60");
        assert_eq!(tx1["callsign"], "NT7S");
        assert_eq!(tx1["ssid"], 7);
        assert_eq!(tx1["tx_backoff_db"], 6.0);
        assert_eq!(tx1["power_dbm"], 43); // 50 - 6 = 44 -> quantized 43 dBm
        assert_eq!(tx1["offset_hz"], -74.5);

        assert_eq!(tx2["tier"], "OHFD120");
        assert_eq!(tx2["tx_backoff_db"], 9.0);
        assert_eq!(tx2["power_dbm"], 40); // 50 - 9 = 41 -> quantized 40 dBm
        assert_eq!(tx2["offset_hz"], -28.0);
    }

    #[test]
    fn ohfd_repeat_infinite_cycle_survives_transient_errors_and_wraps_past_first_cycle() {
        use crate::state::is_transient_ohfd_repeat_error;
        use crate::testkit::FakeDaemon;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Transient vs fatal classifier sanity
        assert!(is_transient_ohfd_repeat_error("OHFD_TX refused: channel is busy"));
        assert!(is_transient_ohfd_repeat_error("Transmitter is already active"));
        assert!(is_transient_ohfd_repeat_error("an OHFD transmission is already active"));
        assert!(is_transient_ohfd_repeat_error("Unknown dial frequency from CAT"));
        assert!(!is_transient_ohfd_repeat_error("OHFD_TX refused in unattended mode"));
        assert!(!is_transient_ohfd_repeat_error("TX Hold is active"));
        assert!(!is_transient_ohfd_repeat_error("OHFD_TX refused while a link session is CONNECTED"));
        assert!(!is_transient_ohfd_repeat_error("Data emission not authorized in US HF phone subband"));

        // Infinite (`max_tx: None`) Cycle 30->60->120 + Step -3 dB x4 must wrap cleanly into TX #4
        // (second cycle, step 3 = -9 dB) even after a transient "Transmitter is already active" refusal.
        let cfg = ClientConfig {
            callsign: "NT7S".into(),
            grid: "CN85kc".into(),
            pwr_dbm: 40,
            ohfd_tx_backoff_db: 6.0,
            ohfd_tx_power_mode: OhfdTxPowerMode::Auto,
            ..Default::default()
        };
        let ctrl = std::sync::Arc::new(AppController::new(cfg, std::sync::Arc::new(|| {})));
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let calls_c = std::sync::Arc::clone(&calls);
        let (conn, log) = FakeDaemon::spawn(move |cmd| {
            if cmd["cmd"] == "OHFD_TX" {
                let n = calls_c.fetch_add(1, Ordering::SeqCst);
                if n == 3 {
                    // Right at the boundary into cycle #2 (TX #4), return transient already-active!
                    return serde_json::json!({"ok": false, "error": "Transmitter is already active"});
                }
            }
            serde_json::json!({"ok": true})
        });
        ctrl.attach_connection_for_test(conn);
        ctrl.state.lock().unwrap().conn_state = ConnectionState::Connected {
            host: "127.0.0.1".into(),
            api_port: 1,
            telemetry_port: 0,
            managed: false,
        };
        let mut ls = blank_link_status();
        ls.ohfd_tx_backoff_supported = true;
        ctrl.state.lock().unwrap().link_status = Some(ls);

        ctrl.start_ohfd_repeat(OhfdRepeatConfig {
            tier_plan: OhfdTierPlan::CycleAll,
            is_short_text: false,
            text: "TEST".into(),
            offset_plan: OhfdOffsetPlan::Random,
            power_step: OhfdPowerStep::StepDown3dB,
            gap_sec: 15,
            jitter_max_sec: 0,
            max_tx: None, // infinite repeat!
        });
        assert!(ctrl.state.lock().unwrap().ohfd_repeat.active);

        let expected_tiers = ["OHFD30", "OHFD60", "OHFD120", "OHFD30", "OHFD60"];
        let expected_backoffs = [6.0, 9.0, 12.0, 15.0, 6.0];
        let mut expected_log_len = 0usize;

        for step in 0..expected_tiers.len() {
            expected_log_len += 1;
            let start = std::time::Instant::now();
            while log.lock().unwrap().len() < expected_log_len
                && start.elapsed() < std::time::Duration::from_secs(5)
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(log.lock().unwrap().len() >= expected_log_len, "step {step} did not fire");

            if step == 3 {
                // Transient refusal at call index 3 must defer without stopping repeat!
                let start_wait = std::time::Instant::now();
                while start_wait.elapsed() < std::time::Duration::from_secs(5) {
                    let mut st = ctrl.state.lock().unwrap();
                    assert!(st.ohfd_repeat.active, "transient refusal must not stop infinite repeat");
                    if let OhfdRepeatPhase::Waiting {
                        ref mut wait_until,
                        deferred_busy: true,
                        ..
                    } = st.ohfd_repeat.phase
                    {
                        *wait_until = std::time::Instant::now();
                        break;
                    }
                    drop(st);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                expected_log_len += 1;
                let start_retry = std::time::Instant::now();
                while log.lock().unwrap().len() < expected_log_len
                    && start_retry.elapsed() < std::time::Duration::from_secs(5)
                {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                assert!(log.lock().unwrap().len() >= expected_log_len, "step 3 retry did not fire");
            }

            // Verify accepted command tier + backoff
            {
                let cmds = log.lock().unwrap();
                let last = cmds.last().unwrap();
                assert_eq!(last["tier"], expected_tiers[step], "step {step} tier");
                assert_eq!(last["tx_backoff_db"], expected_backoffs[step], "step {step} backoff");
            }

            // Simulate daemon completing this TX and fast-forward cool-down
            {
                let mut st = ctrl.state.lock().unwrap();
                let ls = st.link_status.as_mut().unwrap();
                ls.ohfd_tx_active = false;
                ls.ohfd_tx_count = (step as u64) + 1;
            }
            let start_cd = std::time::Instant::now();
            while start_cd.elapsed() < std::time::Duration::from_secs(5) {
                let mut st = ctrl.state.lock().unwrap();
                assert!(st.ohfd_repeat.active, "infinite repeat must stay active after step {step}");
                if let OhfdRepeatPhase::Waiting {
                    ref mut wait_until,
                    deferred_busy: false,
                    ..
                } = st.ohfd_repeat.phase
                {
                    *wait_until = std::time::Instant::now();
                    break;
                }
                drop(st);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }

        assert!(ctrl.state.lock().unwrap().ohfd_repeat.active);
        assert_eq!(ctrl.state.lock().unwrap().ohfd_repeat.sent_count, 5);
        ctrl.stop_ohfd_repeat("Test complete", false);
    }

    #[test]
    fn ohfd_repeat_fails_closed_without_status_blocks_single_shot_and_aborts_inflight_tx() {
        use crate::testkit::FakeDaemon;
        use std::sync::atomic::{AtomicBool, Ordering};

        let cfg = ClientConfig {
            callsign: "NT7S".into(),
            ohfd_tx_backoff_db: 0.0,
            ..Default::default()
        };
        let ctrl = std::sync::Arc::new(AppController::new(cfg, std::sync::Arc::new(|| {})));
        let tx_entered = std::sync::Arc::new(AtomicBool::new(false));
        let tx_entered_c = std::sync::Arc::clone(&tx_entered);
        let (conn, log) = FakeDaemon::spawn(move |cmd| {
            if cmd["cmd"] == "OHFD_TX" {
                tx_entered_c.store(true, Ordering::SeqCst);
                // Hold the RPC open long enough for stop_ohfd_repeat to race with in-flight OHFD_TX.
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            serde_json::json!({"ok": true})
        });
        ctrl.attach_connection_for_test(conn);
        ctrl.state.lock().unwrap().conn_state = ConnectionState::Connected {
            host: "127.0.0.1".into(),
            api_port: 1,
            telemetry_port: 0,
            managed: false,
        };

        // 1. Must refuse start before first LINK_STATUS arrives (fail closed).
        ctrl.start_ohfd_repeat(OhfdRepeatConfig::default());
        assert!(!ctrl.state.lock().unwrap().ohfd_repeat.active);
        assert!(ctrl
            .state
            .lock()
            .unwrap()
            .last_notice
            .as_deref()
            .is_some_and(|n| n.contains("daemon status")));

        // 2. Single-shot send_ohfd_payload must refuse while repeat is active.
        let mut ls = blank_link_status();
        ls.ohfd_tx_backoff_supported = true;
        ctrl.state.lock().unwrap().link_status = Some(ls);
        ctrl.state.lock().unwrap().ohfd_repeat.active = true;
        ctrl.send_ohfd_beacon("OHFD30", None);
        assert!(ctrl
            .state
            .lock()
            .unwrap()
            .last_notice
            .as_deref()
            .is_some_and(|n| n.contains("Stop the active OHFD repeat")));
        ctrl.state.lock().unwrap().ohfd_repeat.active = false;

        // 3. Stopping while OHFD_TX is in flight must immediately send OHFD_ABORT once OHFD_TX returns ok.
        ctrl.start_ohfd_repeat(OhfdRepeatConfig::default());
        let start = std::time::Instant::now();
        while !tx_entered.load(Ordering::SeqCst) && start.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(tx_entered.load(Ordering::SeqCst), "expected OHFD_TX to enter daemon");
        ctrl.stop_ohfd_repeat("Stopped mid-dispatch", false);

        assert!(
            FakeDaemon::wait_for_cmd(&log, "OHFD_ABORT").is_some(),
            "cancelling while OHFD_TX is in flight must send OHFD_ABORT; got {:?}",
            *log.lock().unwrap()
        );
    }

    #[test]
    fn ohfd_hop_enforces_cat_gate_qsys_and_stops_on_manual_qsy_or_link() {
        use crate::testkit::FakeDaemon;
        use ohf_proto::ServerEvent;

        let cfg = ClientConfig {
            callsign: "NT7S".into(),
            grid: "CN85".into(),
            ..Default::default()
        };
        let ctrl = std::sync::Arc::new(AppController::new(cfg, std::sync::Arc::new(|| {})));
        let (conn, log) = FakeDaemon::spawn(|_cmd| serde_json::json!({"ok": true}));
        ctrl.attach_connection_for_test(conn);
        ctrl.state.lock().unwrap().conn_state = ConnectionState::Connected {
            host: "127.0.0.1".into(),
            api_port: 1,
            telemetry_port: 0,
            managed: false,
        };

        // 1. Refuses without live CAT.
        let mut ls = blank_link_status();
        ls.cat_live = Some(false);
        ctrl.state.lock().unwrap().link_status = Some(ls.clone());
        ctrl.start_ohfd_hop(OhfdHopConfig::default(), false, String::new());
        assert!(!ctrl.state.lock().unwrap().ohfd_hop.active);
        assert!(ctrl
            .state
            .lock()
            .unwrap()
            .last_notice
            .as_deref()
            .is_some_and(|n| n.contains("live CAT")));

        // 2. Starts cleanly with live CAT in RX-only Round-Robin and tunes to first band via SET_FREQ.
        ls.cat_live = Some(true);
        ls.dial_freq_hz = Some(14_145_000.0);
        ctrl.state.lock().unwrap().link_status = Some(ls.clone());
        let hop_cfg = OhfdHopConfig {
            mode: OhfdHopMode::RoundRobin,
            dwell_sec: 180,
            settle_sec: 2,
            tx_enabled: false,
            sticky_on_activity: true,
            tx_tier: "OHFD30".into(),
            tx_is_short_text: false,
            tx_text: String::new(),
            bands: vec![
                OhfdHopBandConfig {
                    band: "40m".into(),
                    rx_enabled: true,
                    tx_enabled: false,
                    sunrise: true,
                    day: true,
                    sunset: true,
                    night: true,
                },
                OhfdHopBandConfig {
                    band: "20m".into(),
                    rx_enabled: true,
                    tx_enabled: false,
                    sunrise: true,
                    day: true,
                    sunset: true,
                    night: true,
                },
            ],
        };
        ctrl.start_ohfd_hop(hop_cfg.clone(), false, String::new());
        assert!(ctrl.state.lock().unwrap().ohfd_hop.active);
        assert_eq!(
            ctrl.state.lock().unwrap().ohfd_hop.current_band.as_deref(),
            Some("40m")
        );
        assert!(
            FakeDaemon::wait_for_cmd(&log, "SET_FREQ").is_some(),
            "starting band hopping must issue SET_FREQ to first band"
        );

        // 3. Manual QSY immediately stops band hopping.
        ctrl.set_freq_hz(14_145_000.0);
        assert!(
            !ctrl.state.lock().unwrap().ohfd_hop.active,
            "manual set_freq_hz must immediately stop band hopping"
        );

        // 4. Physical VFO spin reported via LinkStatus outside grace window stops hopping.
        ctrl.start_ohfd_hop(hop_cfg.clone(), false, String::new());
        assert!(ctrl.state.lock().unwrap().ohfd_hop.active);
        {
            let mut st = ctrl.state.lock().unwrap();
            st.ohfd_hop.phase = OhfdHopPhase::Listening;
            st.ohfd_hop.qsy_issued_at =
                Some(std::time::Instant::now() - std::time::Duration::from_secs(10));
        }
        let mut ls_spun = ls.clone();
        ls_spun.dial_freq_hz = Some(14_074_000.0);
        ctrl.state
            .lock()
            .unwrap()
            .apply_event(ServerEvent::LinkStatus(Box::new(ls_spun)));
        assert!(
            !ctrl.state.lock().unwrap().ohfd_hop.active,
            "manual VFO change via LinkStatus must immediately stop band hopping"
        );

        // 5. Single-shot OHFD_TX is refused while band hopping is active; bandplan change stops hopping.
        ctrl.start_ohfd_hop(hop_cfg.clone(), false, String::new());
        assert!(ctrl.state.lock().unwrap().ohfd_hop.active);
        ctrl.send_ohfd_beacon("OHFD30", None);
        assert!(ctrl
            .state
            .lock()
            .unwrap()
            .last_notice
            .as_deref()
            .is_some_and(|n| n.contains("Stop active OHFD band hopping")));
        ctrl.reload_bandplan_profiles();
        assert!(
            !ctrl.state.lock().unwrap().ohfd_hop.active,
            "bandplan profile reload/change must stop active band hopping"
        );

        // 6. Already-active start_ohfd_hop is refused; link activation stops band hopping.
        ctrl.start_ohfd_hop(hop_cfg.clone(), false, String::new());
        assert!(ctrl.state.lock().unwrap().ohfd_hop.active);
        let prev_hops = ctrl.state.lock().unwrap().ohfd_hop.hop_count;
        ctrl.start_ohfd_hop(hop_cfg, false, String::new());
        assert_eq!(ctrl.state.lock().unwrap().ohfd_hop.hop_count, prev_hops);
        assert!(ctrl
            .state
            .lock()
            .unwrap()
            .last_notice
            .as_deref()
            .is_some_and(|n| n.contains("already active")));
        ctrl.state.lock().unwrap().apply_event(ServerEvent::State {
            state: "CONNECTING".into(),
            peer: Some("AA7US".into()),
        });
        assert!(!ctrl.state.lock().unwrap().ohfd_hop.active);
    }

    #[test]
    fn grok_pr159_hop_tx_abort_on_qsy_vfo_and_failed_hopper_qsy_stop() {
        use crate::testkit::FakeDaemon;
        use ohf_proto::ServerEvent;
        use std::sync::atomic::{AtomicBool, Ordering};

        let cfg = ClientConfig {
            callsign: "NT7S".into(),
            grid: "CN85".into(),
            ..Default::default()
        };
        let ctrl = std::sync::Arc::new(AppController::new(cfg, std::sync::Arc::new(|| {})));
        let fail_set_freq = std::sync::Arc::new(AtomicBool::new(false));
        let fail_flag = std::sync::Arc::clone(&fail_set_freq);
        let (conn, log) = FakeDaemon::spawn(move |cmd| {
            if cmd["cmd"] == "SET_FREQ" && fail_flag.load(Ordering::SeqCst) {
                return serde_json::json!({"ok": false, "error": "CAT timeout"});
            }
            serde_json::json!({"ok": true})
        });
        ctrl.attach_connection_for_test(conn);
        ctrl.state.lock().unwrap().conn_state = ConnectionState::Connected {
            host: "127.0.0.1".into(),
            api_port: 1,
            telemetry_port: 0,
            managed: false,
        };
        let mut ls = blank_link_status();
        ls.cat_live = Some(true);
        ls.dial_freq_hz = Some(14_145_000.0);
        ctrl.state.lock().unwrap().link_status = Some(ls.clone());

        let hop_cfg = OhfdHopConfig {
            mode: OhfdHopMode::RoundRobin,
            dwell_sec: 180,
            settle_sec: 2,
            tx_enabled: false,
            sticky_on_activity: true,
            tx_tier: "OHFD30".into(),
            tx_is_short_text: false,
            tx_text: String::new(),
            bands: vec![
                OhfdHopBandConfig {
                    band: "40m".into(),
                    rx_enabled: true,
                    tx_enabled: true,
                    sunrise: true,
                    day: true,
                    sunset: true,
                    night: true,
                },
                OhfdHopBandConfig {
                    band: "20m".into(),
                    rx_enabled: true,
                    tx_enabled: true,
                    sunrise: true,
                    day: true,
                    sunset: true,
                    night: true,
                },
            ],
        };

        // 1. Manual set_freq_hz during hop Transmitting must send OHFD_ABORT and refuse SET_FREQ.
        ctrl.start_ohfd_hop(hop_cfg.clone(), false, String::new());
        assert!(FakeDaemon::wait_for_cmd(&log, "SET_FREQ").is_some());
        log.lock().unwrap().clear();
        {
            let mut st = ctrl.state.lock().unwrap();
            st.ohfd_hop.phase = OhfdHopPhase::Transmitting;
            if let Some(l) = st.link_status.as_mut() {
                l.ohfd_tx_active = true;
            }
        }
        ctrl.set_freq_hz(14_074_000.0);
        assert!(!ctrl.state.lock().unwrap().ohfd_hop.active);
        assert!(
            FakeDaemon::wait_for_cmd(&log, "OHFD_ABORT").is_some(),
            "manual QSY during hop TX must send OHFD_ABORT"
        );
        assert!(
            !log.lock().unwrap().iter().any(|c| c["cmd"] == "SET_FREQ"),
            "set_freq_hz must refuse SET_FREQ while OHFD TX is active"
        );

        // 2. Physical VFO spin via LinkStatus during Transmitting stops hop and aborts TX.
        if let Some(l) = ctrl.state.lock().unwrap().link_status.as_mut() {
            l.ohfd_tx_active = false;
        }
        ctrl.start_ohfd_hop(hop_cfg.clone(), false, String::new());
        assert!(FakeDaemon::wait_for_cmd(&log, "SET_FREQ").is_some());
        log.lock().unwrap().clear();
        {
            let mut st = ctrl.state.lock().unwrap();
            st.ohfd_hop.phase = OhfdHopPhase::Transmitting;
            st.ohfd_hop.qsy_issued_at =
                Some(std::time::Instant::now() - std::time::Duration::from_secs(10));
        }
        let mut ls_spun = ls.clone();
        ls_spun.dial_freq_hz = Some(14_074_000.0);
        ls_spun.ohfd_tx_active = true;
        ctrl.state
            .lock()
            .unwrap()
            .apply_event(ServerEvent::LinkStatus(Box::new(ls_spun)));
        assert!(!ctrl.state.lock().unwrap().ohfd_hop.active);
        assert!(
            FakeDaemon::wait_for_cmd(&log, "OHFD_ABORT").is_some(),
            "VFO spin during hop TX must send OHFD_ABORT"
        );

        // 3. Failed hopper SET_FREQ must immediately stop hopping with CAT tune failed reason.
        if let Some(l) = ctrl.state.lock().unwrap().link_status.as_mut() {
            l.ohfd_tx_active = false;
        }
        fail_set_freq.store(true, Ordering::SeqCst);
        log.lock().unwrap().clear();
        ctrl.start_ohfd_hop(hop_cfg, false, String::new());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while ctrl.state.lock().unwrap().ohfd_hop.active && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            !ctrl.state.lock().unwrap().ohfd_hop.active,
            "failed hopper SET_FREQ must immediately stop hopping"
        );
        assert!(
            ctrl.state
                .lock()
                .unwrap()
                .ohfd_hop
                .last_stop_reason
                .as_deref()
                .is_some_and(|r| r.contains("CAT tune failed")),
            "stop reason must report CAT tune failure, got {:?}",
            ctrl.state.lock().unwrap().ohfd_hop.last_stop_reason
        );
    }

    #[test]
    fn ohfd_tx_log_tracks_daemon_lifecycle_source_tags_disconnect_and_legacy_fallback() {
        let wake: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(|| {});
        let ctrl = AppController::with_profile(ClientConfig::default(), None, wake);

        // 1. Daemon emits `sending` then `sent` with tx_id=42 -> single upserted entry.
        let payload = serde_json::json!({"kind": "beacon", "caps": 0, "tag": "POTA"});
        {
            let mut st = ctrl.state.lock().unwrap();
            st.apply_event(ohf_proto::ServerEvent::OhfdTx {
                tx_id: 42,
                phase: "sending".into(),
                ts_utc: "2026-12-28T01:10:00Z".into(),
                completed_utc: None,
                tier: "OHFD30".into(),
                full_callsign: "NT7S".into(),
                grid: Some("CN85kc".into()),
                power_dbm: Some(30),
                tx_backoff_db: 10.0,
                seq: 3,
                schema: 0,
                payload: payload.clone(),
                tone0_hz: 2584.2,
                dial_freq_hz: Some(14_085_000.0),
                rf_freq_hz: Some(14_087_584.2),
                duration_sec: 27.5,
                reason: None,
            });
            st.apply_event(ohf_proto::ServerEvent::OhfdTx {
                tx_id: 42,
                phase: "sent".into(),
                ts_utc: "2026-12-28T01:10:00Z".into(),
                completed_utc: Some("2026-12-28T01:10:28Z".into()),
                tier: "OHFD30".into(),
                full_callsign: "NT7S".into(),
                grid: Some("CN85kc".into()),
                power_dbm: Some(30),
                tx_backoff_db: 10.0,
                seq: 3,
                schema: 0,
                payload: payload.clone(),
                tone0_hz: 2584.2,
                dial_freq_hz: Some(14_085_000.0),
                rf_freq_hz: Some(14_087_584.2),
                duration_sec: 27.6,
                reason: None,
            });

            // Late RPC reply arriving AFTER terminal `sent` attaches `source = "Single"` without
            // regressing state back to `sending` or duplicating the row.
            let cmd = ohf_proto::ControlCmd::OhfdTx {
                tier: "OHFD30".into(),
                callsign: Some("NT7S".into()),
                ssid: 0,
                grid: Some("CN85kc".into()),
                power_dbm: Some(30),
                seq: None,
                schema: 0,
                payload: payload.clone(),
                offset_hz: None,
                tx_backoff_db: Some(10.0),
            };
            let mut extra = std::collections::BTreeMap::new();
            extra.insert("tx_id".into(), serde_json::json!(42));
            let resp = ohf_proto::ControlResp {
                ok: true,
                cmd: Some("OHFD_TX".into()),
                error: None,
                extra,
            };
            let ep1 = st.conn_epoch;
            st.record_ohfd_tx_reply(&cmd, &resp, "Single", true, ep1);

            assert_eq!(st.ohfd_tx_log.len(), 1);
            let r = &st.ohfd_tx_log[0];
            assert_eq!(r.tx_id, 42);
            assert_eq!(r.state, "sent");
            assert_eq!(r.source.as_deref(), Some("Single"));
            assert_eq!(r.band_label(), "20m");
            assert_eq!(r.payload_summary(), "BEACON tag=POTA");

            // 1b. RPC reply arriving while state == "sending" attaches `source` without clobbering
            //     the daemon's authoritative dial_freq_hz (e.g. during Band Hop QSY).
            let mut ls_old_band = blank_link_status();
            ls_old_band.dial_freq_hz = Some(7_044_000.0); // stale 40m cached in client
            st.link_status = Some(ls_old_band);
            st.apply_event(ohf_proto::ServerEvent::OhfdTx {
                tx_id: 43,
                phase: "sending".into(),
                ts_utc: "2026-12-28T01:11:00Z".into(),
                completed_utc: None,
                tier: "OHFD30".into(),
                full_callsign: "NT7S".into(),
                grid: Some("CN85kc".into()),
                power_dbm: Some(30),
                tx_backoff_db: 10.0,
                seq: 4,
                schema: 0,
                payload: payload.clone(),
                tone0_hz: 2610.0,
                dial_freq_hz: Some(14_085_000.0), // daemon is already on 20m
                rf_freq_hz: Some(14_087_610.0),
                duration_sec: 27.5,
                reason: None,
            });
            let mut extra43 = std::collections::BTreeMap::new();
            extra43.insert("tx_id".into(), serde_json::json!(43));
            let resp43 = ohf_proto::ControlResp {
                ok: true,
                cmd: Some("OHFD_TX".into()),
                error: None,
                extra: extra43,
            };
            st.record_ohfd_tx_reply(&cmd, &resp43, "Hop", false, ep1);
            assert_eq!(st.ohfd_tx_log[1].source.as_deref(), Some("Hop"));
            assert_eq!(
                st.ohfd_tx_log[1].dial_freq_hz,
                Some(14_085_000.0),
                "sending->sending RPC merge must not overwrite daemon dial_freq_hz"
            );
            assert_eq!(st.ohfd_tx_log[1].band_label(), "20m");
            // Complete tx_id=43.
            st.apply_event(ohf_proto::ServerEvent::OhfdTx {
                tx_id: 43,
                phase: "sent".into(),
                ts_utc: "2026-12-28T01:11:00Z".into(),
                completed_utc: Some("2026-12-28T01:11:28Z".into()),
                tier: "OHFD30".into(),
                full_callsign: "NT7S".into(),
                grid: Some("CN85kc".into()),
                power_dbm: Some(30),
                tx_backoff_db: 10.0,
                seq: 4,
                schema: 0,
                payload: payload.clone(),
                tone0_hz: 2610.0,
                dial_freq_hz: Some(14_085_000.0),
                rf_freq_hz: Some(14_087_610.0),
                duration_sec: 27.5,
                reason: None,
            });

            // 2. Legacy daemon (no tx_id in RPC reply): initial LinkStatus does NOT falsely
            //    complete a sending entry; subsequent ohfd_tx_count advance completes it, and
            //    ohfd_tx_active clearing without count advance marks abort vs failed.
            st.link_status = None;
            let legacy_resp = ohf_proto::ControlResp {
                ok: true,
                cmd: Some("OHFD_TX".into()),
                error: None,
                extra: std::collections::BTreeMap::new(),
            };
            st.record_ohfd_tx_reply(&cmd, &legacy_resp, "Repeat", false, ep1);
            let idx_leg1 = st.ohfd_tx_log.len() - 1;
            assert_eq!(st.ohfd_tx_log[idx_leg1].state, "sending");

            let mut ls = blank_link_status();
            ls.ohfd_tx_active = true;
            ls.ohfd_tx_count = 5; // existing daemon count before this TX
            st.apply_event(ohf_proto::ServerEvent::LinkStatus(Box::new(ls.clone())));
            assert_eq!(
                st.ohfd_tx_log[idx_leg1].state, "sending",
                "initial LinkStatus with pre-existing ohfd_tx_count must not falsely mark sent"
            );
            ls.ohfd_tx_active = false;
            ls.ohfd_tx_count = 6;
            st.apply_event(ohf_proto::ServerEvent::LinkStatus(Box::new(ls.clone())));
            assert_eq!(st.ohfd_tx_log[idx_leg1].state, "sent");
            assert_eq!(st.ohfd_tx_log[idx_leg1].source.as_deref(), Some("Repeat"));

            // Legacy abort vs failed
            st.record_ohfd_tx_reply(&cmd, &legacy_resp, "Single", false, ep1);
            let idx_leg_ab = st.ohfd_tx_log.len() - 1;
            ls.ohfd_tx_active = true;
            st.apply_event(ohf_proto::ServerEvent::LinkStatus(Box::new(ls.clone())));
            ls.ohfd_tx_active = false;
            ls.ohfd_last_error = Some("OHFD TX aborted by operator".into());
            st.apply_event(ohf_proto::ServerEvent::LinkStatus(Box::new(ls.clone())));
            assert_eq!(st.ohfd_tx_log[idx_leg_ab].state, "aborted");

            // Consecutive legacy replies without an intervening LinkStatus must not leave the
            // earlier tx_id == 0 row stuck in `sending`.
            st.record_ohfd_tx_reply(&cmd, &legacy_resp, "Repeat", false, ep1);
            let idx_dup1 = st.ohfd_tx_log.len() - 1;
            st.record_ohfd_tx_reply(&cmd, &legacy_resp, "Repeat", false, ep1);
            let idx_dup2 = st.ohfd_tx_log.len() - 1;
            assert_eq!(
                st.ohfd_tx_log[idx_dup1].state, "sent",
                "a newer legacy tx_id==0 reply must finalize any earlier open legacy row"
            );
            assert_eq!(st.ohfd_tx_log[idx_dup2].state, "sending");
            ls.ohfd_tx_active = true;
            st.apply_event(ohf_proto::ServerEvent::LinkStatus(Box::new(ls.clone())));
            ls.ohfd_tx_active = false;
            ls.ohfd_tx_count = 7;
            st.apply_event(ohf_proto::ServerEvent::LinkStatus(Box::new(ls)));
            assert_eq!(st.ohfd_tx_log[idx_dup2].state, "sent");
            assert!(
                !st.ohfd_tx_log.iter().any(|r| r.tx_id == 0 && r.state == "sending"),
                "no legacy tx_id==0 row may remain stuck in sending"
            );

            // 3. Disconnect marks active `sending` row as `aborted`, ignores a late successful
            //    `OHFD_TX` RPC reply for the retired epoch (instead of inserting a stuck `sending`
            //    row), and a new daemon session reusing `tx_id = 42` in a higher `conn_epoch`
            //    inserts a fresh row without corrupting Session 1's `tx_id = 42` entry.
            st.apply_event(ohf_proto::ServerEvent::OhfdTx {
                tx_id: 99,
                phase: "sending".into(),
                ts_utc: "2026-12-28T01:12:00Z".into(),
                completed_utc: None,
                tier: "OHFD60".into(),
                full_callsign: "NT7S".into(),
                grid: None,
                power_dbm: None,
                tx_backoff_db: 0.0,
                seq: 4,
                schema: 4,
                payload: serde_json::json!({"kind": "short_text", "text": "HELLO"}),
                tone0_hz: 2600.0,
                dial_freq_hz: Some(10_145_000.0),
                rf_freq_hz: Some(10_147_600.0),
                duration_sec: 55.0,
                reason: None,
            });
            let idx_disc = st.ohfd_tx_log.len() - 1;
            st.on_modem_disconnected("dropped", false);
            assert_eq!(st.ohfd_tx_log[idx_disc].state, "aborted");
            let count_after_disc = st.ohfd_tx_log.len();
            // Late Ok RPC reply for retired epoch `ep1` with unseen tx_id=777 must be ignored.
            let mut late_extra = std::collections::BTreeMap::new();
            late_extra.insert("tx_id".into(), serde_json::json!(777));
            let late_ok_resp = ohf_proto::ControlResp {
                ok: true,
                cmd: Some("OHFD_TX".into()),
                error: None,
                extra: late_extra,
            };
            st.record_ohfd_tx_reply(&cmd, &late_ok_resp, "Single", true, ep1);
            assert_eq!(
                st.ohfd_tx_log.len(),
                count_after_disc,
                "late successful OHFD_TX reply from retired epoch must not insert a stuck sending row"
            );
            // Late Ok RPC reply for retired epoch matching existing tx_id=99 backfills `source`
            // without reverting its `aborted` state.
            let mut late_99_extra = std::collections::BTreeMap::new();
            late_99_extra.insert("tx_id".into(), serde_json::json!(99));
            let late_99_resp = ohf_proto::ControlResp {
                ok: true,
                cmd: Some("OHFD_TX".into()),
                error: None,
                extra: late_99_extra,
            };
            st.record_ohfd_tx_reply(&cmd, &late_99_resp, "Hop", false, ep1);
            assert_eq!(st.ohfd_tx_log[idx_disc].state, "aborted");
            assert_eq!(st.ohfd_tx_log[idx_disc].source.as_deref(), Some("Hop"));
            assert!(st.ohfd_tx_log[idx_disc]
                .reason
                .as_deref()
                .is_some_and(|m| m.contains("Disconnected")));

            // Simulate reconnect bumping conn_epoch and daemon reusing tx_id=42 on 30m.
            st.conn_epoch += 1;
            let count_before_reuse = st.ohfd_tx_log.len();
            st.apply_event(ohf_proto::ServerEvent::OhfdTx {
                tx_id: 42,
                phase: "sending".into(),
                ts_utc: "2026-12-28T01:20:00Z".into(),
                completed_utc: None,
                tier: "OHFD120".into(),
                full_callsign: "NT7S".into(),
                grid: Some("CN85kc".into()),
                power_dbm: Some(27),
                tx_backoff_db: 13.0,
                seq: 0,
                schema: 0,
                payload: payload.clone(),
                tone0_hz: 2590.0,
                dial_freq_hz: Some(10_145_000.0),
                rf_freq_hz: Some(10_147_590.0),
                duration_sec: 110.0,
                reason: None,
            });
            assert_eq!(st.ohfd_tx_log.len(), count_before_reuse + 1);
            assert_eq!(st.ohfd_tx_log[0].tier, "OHFD30");
            assert_eq!(st.ohfd_tx_log[0].band_label(), "20m");
            assert_eq!(st.ohfd_tx_log.back().unwrap().tier, "OHFD120");
            assert_eq!(st.ohfd_tx_log.back().unwrap().band_label(), "30m");

            // 4. Ring cap at 200 entries.
            for i in 0..220u64 {
                st.apply_event(ohf_proto::ServerEvent::OhfdTx {
                    tx_id: 1000 + i,
                    phase: "sent".into(),
                    ts_utc: "2026-12-28T01:30:00Z".into(),
                    completed_utc: Some("2026-12-28T01:30:28Z".into()),
                    tier: "OHFD30".into(),
                    full_callsign: "NT7S".into(),
                    grid: None,
                    power_dbm: None,
                    tx_backoff_db: 0.0,
                    seq: (i % 8) as u8,
                    schema: 0,
                    payload: payload.clone(),
                    tone0_hz: 2600.0,
                    dial_freq_hz: None,
                    rf_freq_hz: None,
                    duration_sec: 27.5,
                    reason: None,
                });
            }
            assert_eq!(st.ohfd_tx_log.len(), 200);
            assert_eq!(st.ohfd_tx_log.back().unwrap().tx_id, 1219);
        }

        ctrl.clear_ohfd_tx_log();
        assert!(ctrl.state.lock().unwrap().ohfd_tx_log.is_empty());
    }

    #[test]
    fn ohfd_repeat_transmits_while_channel_busy_is_asserted() {
        use crate::testkit::FakeDaemon;

        let cfg = ClientConfig {
            callsign: "NT7S".into(),
            grid: "CN85kc".into(),
            ohfd_tx_backoff_db: 0.0,
            ..Default::default()
        };
        let ctrl = std::sync::Arc::new(AppController::new(cfg, std::sync::Arc::new(|| {})));
        let (conn, log) = FakeDaemon::spawn(move |_cmd| serde_json::json!({"ok": true}));
        ctrl.attach_connection_for_test(conn);
        ctrl.state.lock().unwrap().conn_state = ConnectionState::Connected {
            host: "127.0.0.1".into(),
            api_port: 1,
            telemetry_port: 0,
            managed: false,
        };
        {
            let mut st = ctrl.state.lock().unwrap();
            let mut ls = blank_link_status();
            ls.channel_busy = true;
            ls.ignore_busy = false;
            ls.ohfd_tx_backoff_supported = true;
            st.link_status = Some(ls);
            st.waterfall.state_flags = ohf_proto::state_flags::BUSY;
        }

        ctrl.start_ohfd_repeat(OhfdRepeatConfig {
            tier_plan: OhfdTierPlan::Single("OHFD30".into()),
            is_short_text: false,
            text: "BUSY".into(),
            offset_plan: OhfdOffsetPlan::Random,
            power_step: OhfdPowerStep::Constant,
            gap_sec: 15,
            jitter_max_sec: 0,
            max_tx: Some(1),
        });

        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(3) {
            if log.lock().unwrap().iter().any(|c| c["cmd"] == "OHFD_TX") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let sent_ohfd = log.lock().unwrap().iter().any(|c| c["cmd"] == "OHFD_TX");
        ctrl.stop_ohfd_repeat("Done", false);
        assert!(
            sent_ohfd,
            "OHFD repeat must transmit even when channel_busy and state_flags::BUSY are asserted"
        );
    }

    #[test]
    fn pota_fast_qso_two_turn_quick_ack_tunext_auto_adif_and_undo() {
        use crate::testkit::FakeDaemon;
        use base64::Engine as _;

        let adif_path = std::env::temp_dir().join(format!(
            "ohf_pota_fast_qso_{}.adi",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut cfg = ClientConfig {
            callsign: "NT7S".into(),
            grid: "CN85".into(),
            adif_log_path: adif_path.display().to_string(),
            manual_freq_hz: 14_145_000.0,
            ohfd_tx_backoff_db: 0.0,
            ..Default::default()
        };
        cfg.pota_qso = PotaQsoConfig {
            mode: FieldQsoMode::Pota,
            role: FieldQsoRole::Activator,
            my_ref: "US-1234".into(),
            narrow_gear: NarrowQsoGear::Auto,
            quick_ack_enabled: true,
            casual_quick_ack_opt_in: false,
            max_retries: 2,
            auto_log_on_ack: true,
            use_cbor_qso: true,
        };
        let ctrl = std::sync::Arc::new(AppController::new(cfg, std::sync::Arc::new(|| {})));
        let next_seq = std::sync::Arc::new(std::sync::atomic::AtomicU16::new(700));
        let seq_c = std::sync::Arc::clone(&next_seq);
        let (conn, log) = FakeDaemon::spawn(move |cmd| {
            if cmd["cmd"] == "DGRAM_TX" {
                let s = seq_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                serde_json::json!({"ok": true, "cmd": "DGRAM_TX", "seq": s})
            } else {
                serde_json::json!({"ok": true})
            }
        });
        ctrl.attach_connection_for_test(conn);
        {
            let mut st = ctrl.state.lock().unwrap();
            let mut ls = blank_link_status();
            ls.dial_freq_hz = Some(14_145_000.0);
            ls.cat_live = Some(true);
            ls.narrow_only = true;
            ls.ohfd_tx_backoff_supported = true;
            st.link_status = Some(ls);
        }

        // 1. Two hunters answer on S2 (1150 Hz, weak +1.5 dB, P2P US-5678) and S3 (1700 Hz, strong +18 dB).
        let hunter1_msg = QsoMessage {
            stage: "EXCH".into(),
            exchange: "CN85".into(),
            tu_call: String::new(),
            reference: "US-5678".into(),
            snr_db: Some(2),
            rec_gear: String::new(),
            note: String::new(),
        };
        let hunter2_msg = QsoMessage {
            stage: "CALL".into(),
            exchange: "DN06".into(),
            tu_call: String::new(),
            reference: String::new(),
            snr_db: Some(15),
            rec_gear: String::new(),
            note: String::new(),
        };
        {
            let mut st = ctrl.state.lock().unwrap();
            st.apply_event(ohf_proto::ServerEvent::DgramRx {
                src: "W7HUNT".into(),
                dst: "NT7S".into(),
                addressed_to_us: true,
                stream_id: ohf_proto::StreamId::Qso as u8,
                seq: 11,
                gear: "N0".into(),
                snr_db: Some(1.5),
                evm_db: Some(-7.0),
                cfo_hz: None,
                carrier_hz: Some(1150.0),
                rf_freq_hz: Some(14_146_150.0),
                delay_spread_ms: None,
                coherence: None,
                data_b64: base64::engine::general_purpose::STANDARD.encode(hunter1_msg.pack_cbor()),
            });
            st.apply_event(ohf_proto::ServerEvent::DgramRx {
                src: "K7NEXT".into(),
                dst: "NT7S".into(),
                addressed_to_us: true,
                stream_id: ohf_proto::StreamId::Qso as u8,
                seq: 12,
                gear: "N1".into(),
                snr_db: Some(18.0),
                evm_db: Some(-20.0),
                cfo_hz: None,
                carrier_hz: Some(1700.0),
                rf_freq_hz: Some(14_146_700.0),
                delay_spread_ms: None,
                coherence: None,
                data_b64: base64::engine::general_purpose::STANDARD.encode(hunter2_msg.pack_cbor()),
            });
            assert_eq!(st.pota_qso.pileup.len(), 2);
            let h1 = st
                .pota_qso
                .pileup
                .iter()
                .find(|p| p.call == "W7HUNT")
                .expect("W7HUNT in pileup");
            assert_eq!(h1.sig, "POTA");
            assert_eq!(h1.sig_info, "US-5678");
            assert_eq!(h1.grid, "CN85");
        }

        // 2. Activator works W7HUNT -> must auto-select N0 (+1.5 dB SNR), ack_req=true, max_retries=2, timeout=12.5s.
        ctrl.send_fast_qso_turn("W7HUNT", "EXCH", "", None, None, "", "", "", "", "");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if log.lock().unwrap().iter().any(|c| c["cmd"] == "DGRAM_TX" && c["dst"] == "W7HUNT")
                && ctrl.state.lock().unwrap().pota_qso.active.as_ref().and_then(|a| a.tx_seq) == Some(700)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        {
            let cmds = log.lock().unwrap();
            let tx1 = cmds
                .iter()
                .find(|c| c["cmd"] == "DGRAM_TX" && c["dst"] == "W7HUNT")
                .expect("DGRAM_TX to W7HUNT");
            assert_eq!(tx1["gear"], "N0");
            assert_eq!(tx1["stream_id"], 10);
            assert_eq!(tx1["ack_req"], true);
            assert_eq!(tx1["max_retries"], 2);
            assert_eq!(tx1["retry_timeout_sec"], 12.5);
            assert_eq!(tx1["carrier_hz"], 1150.0);
        }

        // 3. Peer Quick-ACK (ok=true) arrives -> auto-logs W7HUNT with P2P ADIF tags & removes from pileup.
        let flushed = {
            let mut st = ctrl.state.lock().unwrap();
            st.apply_event(ohf_proto::ServerEvent::DgramAck {
                src: "W7HUNT".into(),
                seq: 700,
                ok: true,
                snr_db: Some(3.0),
                evm_db: Some(-10.0),
                rec_gear: Some("N0".into()),
            });
            assert!(matches!(
                st.pota_qso.active.as_ref().map(|a| &a.phase),
                Some(FastQsoAckPhase::Acked { seq: 700, .. })
            ));
            assert_eq!(st.qso_log.len(), 1);
            assert_eq!(st.qso_log[0].call, "W7HUNT");
            assert_eq!(st.qso_log[0].my_sig, "POTA");
            assert_eq!(st.qso_log[0].my_sig_info, "US-1234");
            assert_eq!(st.qso_log[0].sig, "POTA");
            assert_eq!(st.qso_log[0].sig_info, "US-5678");
            assert_eq!(st.pota_qso.pileup.len(), 1);
            std::mem::take(&mut st.pending_auto_logs)
        };
        for entry in &flushed {
            crate::adif::append_adif(&adif_path, entry).expect("write auto-logged ADIF");
        }
        let adif_txt = std::fs::read_to_string(&adif_path).expect("read ADIF");
        assert!(adif_txt.contains("<CALL:6>W7HUNT"));
        assert!(adif_txt.contains("<MY_SIG:4>POTA"));
        assert!(adif_txt.contains("<MY_SIG_INFO:7>US-1234"));
        assert!(adif_txt.contains("<SIG:4>POTA"));
        assert!(adif_txt.contains("<SIG_INFO:7>US-5678"));

        // 4. Tail-end TU+Next to K7NEXT -> must auto-select N2 (+18 dB SNR), slot 1700 Hz, timeout=9.5s.
        let next = ctrl.send_fast_qso_tu_next("W7HUNT");
        assert_eq!(next.as_deref(), Some("K7NEXT"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if log.lock().unwrap().iter().any(|c| c["cmd"] == "DGRAM_TX" && c["dst"] == "K7NEXT")
                && ctrl.state.lock().unwrap().pota_qso.active.as_ref().and_then(|a| a.tx_seq) == Some(701)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        {
            let cmds = log.lock().unwrap();
            let tx2 = cmds
                .iter()
                .find(|c| c["cmd"] == "DGRAM_TX" && c["dst"] == "K7NEXT")
                .expect("TUNEXT to K7NEXT");
            assert_eq!(tx2["gear"], "N2");
            assert_eq!(tx2["carrier_hz"], 1700.0);
            assert_eq!(tx2["retry_timeout_sec"], 9.5);
            let raw = base64::engine::general_purpose::STANDARD
                .decode(tx2["data_b64"].as_str().unwrap())
                .unwrap();
            let DecodedQsoPayload::Structured(m) = decode_qso_payload(&raw) else {
                panic!("expected CBOR TUNEXT");
            };
            assert_eq!(m.stage, "TUNEXT");
            assert_eq!(m.tu_call, "W7HUNT");
            assert_eq!(m.reference, "US-1234");
        }

        // 5. Failed ACK (ok=false) sets NoAck and does NOT falsely auto-log K7NEXT.
        {
            let mut st = ctrl.state.lock().unwrap();
            st.apply_event(ohf_proto::ServerEvent::DgramAck {
                src: "K7NEXT".into(),
                seq: 701,
                ok: false,
                snr_db: None,
                evm_db: None,
                rec_gear: None,
            });
            assert!(matches!(
                st.pota_qso.active.as_ref().map(|a| &a.phase),
                Some(FastQsoAckPhase::NoAck { seq: 701 })
            ));
            assert_eq!(st.qso_log.len(), 1);
        }

        // 6. Undo removes W7HUNT from both session log and ADIF file on disk.
        assert!(ctrl.undo_last_auto_qso());
        assert!(ctrl.state.lock().unwrap().qso_log.is_empty());
        let adif_after_undo = std::fs::read_to_string(&adif_path).expect("read ADIF after undo");
        assert!(!adif_after_undo.contains("<CALL:6>W7HUNT"));

        // 7. 1-button OHFD30 Self-Spot sends Schema 5 with OHF500 + US-1234.
        assert!(ctrl.send_pota_ohfd_self_spot().is_ok());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if log.lock().unwrap().iter().any(|c| c["cmd"] == "OHFD_TX") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        {
            let cmds = log.lock().unwrap();
            let spot = cmds
                .iter()
                .find(|c| c["cmd"] == "OHFD_TX")
                .expect("OHFD_TX self-spot");
            assert_eq!(spot["tier"], "OHFD30");
            assert_eq!(spot["schema"], 5);
            assert_eq!(spot["payload"]["mode"], "OHF500");
            assert_eq!(spot["payload"]["activity"], "US-1234");
            assert!(
                spot["payload"]["freq_hz"].as_u64().is_some(),
                "Schema 5 freq_hz MUST be a JSON integer for ohf-modemd, got {}",
                spot["payload"]["freq_hz"]
            );
        }

        // 8. Adversarial P1 regressions:
        // (a) Non-terminal tx_history ("queued"/"sending") must NEVER fail active Fast-QSO.
        {
            let mut st = ctrl.state.lock().unwrap();
            st.pota_qso.active = Some(ActiveFastQso {
                submit_id: 999,
                peer_call: "W7SSID-0".into(),
                carrier_hz: 1150.0,
                gear: "N0".into(),
                stage: "EXCH".into(),
                tx_seq: Some(801),
                submit_epoch: st.conn_epoch,
                ack_requested: true,
                max_retries: 2,
                phase: FastQsoAckPhase::Queued { seq: 801 },
                rst_sent: "+04".into(),
                rst_rcvd: String::new(),
                their_grid: "CN85".into(),
                their_sig: String::new(),
                their_sig_info: String::new(),
                tu_prev_call: None,
                auto_logged: false,
                started_utc: chrono::Utc::now(),
            });
            let mut ls = blank_link_status();
            ls.tx_history.push(ohf_proto::TxHistoryItem {
                utc: "2026-12-29T17:00:00Z".into(),
                state: "sending".into(),
                kind: "DGRAM/QSO".into(),
                seq: 801,
                gear: "N0".into(),
                bytes: 20,
                dur_sec: Some(5.0),
                reason: String::new(),
                held_sec: 0.0,
            });
            let ep = st.conn_epoch;
            st.reconcile_active_fast_qso_from_status(&ls, ep);
            assert!(
                !matches!(
                    st.pota_qso.active.as_ref().map(|a| &a.phase),
                    Some(FastQsoAckPhase::Failed { .. })
                ),
                "non-terminal 'sending' tx_history entry must NEVER mark active QSO Failed"
            );

            // (b) SSID mismatch (W7SSID-0 vs W7SSID) must still match DgramAck and auto-log,
            //     and unset dial/manual freq (0.0) must NEVER emit bogus 0.001150 MHz FREQ.
            st.link_status.as_mut().unwrap().dial_freq_hz = None;
            st.config.manual_freq_hz = 0.0;
            st.apply_event(ohf_proto::ServerEvent::DgramAck {
                src: "W7SSID".into(),
                seq: 801,
                ok: true,
                snr_db: Some(4.0),
                evm_db: None,
                rec_gear: Some("N1".into()),
            });
            assert!(matches!(
                st.pota_qso.active.as_ref().map(|a| &a.phase),
                Some(FastQsoAckPhase::Acked { seq: 801, .. })
            ));
            let logged = st.qso_log.last().expect("W7SSID-0 auto-logged");
            assert_eq!(logged.call, "W7SSID-0");
            assert_eq!(
                logged.freq_hz, None,
                "unset dial + manual_freq_hz=0 must NOT write 0.001150 MHz"
            );
            // (c) Undo while still in pending_auto_logs cancels before disk write!
            assert_eq!(st.pending_auto_logs.len(), 1);
        }
        assert!(ctrl.undo_last_auto_qso());
        assert!(ctrl.state.lock().unwrap().pending_auto_logs.is_empty());

        // (d) Early DgramAck arriving BEFORE DgramTx TCP reply is replayed via recent_dgram_acks!
        {
            let mut st = ctrl.state.lock().unwrap();
            st.config.manual_freq_hz = 14_145_000.0;
            // Pre-inject the DgramAck for the next seq (702) before send_fast_qso_turn runs.
            let next_s = next_seq.load(std::sync::atomic::Ordering::SeqCst);
            st.apply_event(ohf_proto::ServerEvent::DgramAck {
                src: "K7EARLY".into(),
                seq: next_s,
                ok: true,
                snr_db: Some(6.0),
                evm_db: None,
                rec_gear: Some("N1".into()),
            });
        }
        ctrl.send_fast_qso_turn("K7EARLY", "EXCH", "", None, Some(1150.0), "CN85", "", "", "+05", "");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if matches!(
                ctrl.state.lock().unwrap().pota_qso.active.as_ref().map(|a| &a.phase),
                Some(FastQsoAckPhase::Acked { .. })
            ) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            matches!(
                ctrl.state.lock().unwrap().pota_qso.active.as_ref().map(|a| &a.phase),
                Some(FastQsoAckPhase::Acked { .. })
            ),
            "early DgramAck must replay when DgramTx reply binds tx_seq"
        );
        // Sending follow-up RR73 to K7EARLY must preserve auto_logged and NOT duplicate the ADIF log!
        let count_before_rr73 = ctrl.state.lock().unwrap().qso_log.len();
        assert_eq!(count_before_rr73, 1);
        ctrl.send_fast_qso_turn("K7EARLY", "TU", "RR73", None, Some(1150.0), "CN85", "", "", "+05", "+06");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if ctrl.state.lock().unwrap().pota_qso.active.as_ref().and_then(|a| a.tx_seq).is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let rr73_seq = ctrl.state.lock().unwrap().pota_qso.active.as_ref().and_then(|a| a.tx_seq).unwrap();
        ctrl.state.lock().unwrap().apply_event(ohf_proto::ServerEvent::DgramAck {
            src: "K7EARLY".into(),
            seq: rr73_seq,
            ok: true,
            snr_db: Some(6.0),
            evm_db: None,
            rec_gear: Some("N1".into()),
        });
        assert_eq!(
            ctrl.state.lock().unwrap().qso_log.len(),
            count_before_rr73,
            "follow-up RR73 ACK must NOT create a duplicate auto-ADIF log entry"
        );

        // 9. Grok PR #176 regressions:
        // (a) P1-1: abort_link() while WaitingAck immediately moves active Fast-QSO to Failed,
        //     and a terminal "aborted" tx_history row keeps it Failed across status reconcile.
        {
            let mut st = ctrl.state.lock().unwrap();
            st.pota_qso.active = Some(ActiveFastQso {
                submit_id: 1010,
                peer_call: "K7ABRT".into(),
                carrier_hz: 1150.0,
                gear: "N1".into(),
                stage: "EXCH".into(),
                tx_seq: Some(850),
                submit_epoch: st.conn_epoch,
                ack_requested: true,
                max_retries: 2,
                phase: FastQsoAckPhase::WaitingAck {
                    seq: 850,
                    attempt: 1,
                    max_attempts: 3,
                },
                rst_sent: "+05".into(),
                rst_rcvd: String::new(),
                their_grid: "CN85".into(),
                their_sig: String::new(),
                their_sig_info: String::new(),
                tu_prev_call: None,
                auto_logged: false,
                started_utc: chrono::Utc::now(),
            });
        }
        ctrl.abort_link();
        {
            let mut st = ctrl.state.lock().unwrap();
            assert!(
                matches!(
                    st.pota_qso.active.as_ref().map(|a| &a.phase),
                    Some(FastQsoAckPhase::Failed { .. })
                ),
                "abort_link during WaitingAck must transition active Fast-QSO to Failed"
            );
            let mut ls = blank_link_status();
            ls.tx_history.push(ohf_proto::TxHistoryItem {
                utc: "2026-12-29T17:10:00Z".into(),
                state: "aborted".into(),
                kind: "DGRAM/QSO".into(),
                seq: 850,
                gear: "N1".into(),
                bytes: 20,
                dur_sec: Some(5.0),
                reason: "aborted by operator".into(),
                held_sec: 0.0,
            });
            let ep = st.conn_epoch;
            st.reconcile_active_fast_qso_from_status(&ls, ep);
            assert!(matches!(
                st.pota_qso.active.as_ref().map(|a| &a.phase),
                Some(FastQsoAckPhase::Failed { .. })
            ));
        }

        // (b) P1-2 & P3-4: Default Casual unicast EXCH transmits clean UTF-8 (not CBOR) and
        //     leaves ack_req=false so v0.7.0 peers decode cleanly with no unsolicited SACKs.
        {
            let casual_cfg = PotaQsoConfig::default();
            ctrl.set_pota_qso_config(casual_cfg);
        }
        let before_cmds = log.lock().unwrap().len();
        ctrl.send_fast_qso_turn("W1V070", "EXCH", "CN85", None, Some(1500.0), "CN85", "", "", "+08", "");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if log.lock().unwrap().iter().skip(before_cmds).any(|c| c["cmd"] == "DGRAM_TX") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        {
            use base64::Engine as _;
            let cmds = log.lock().unwrap();
            let tx = cmds
                .iter()
                .skip(before_cmds)
                .find(|c| c["cmd"] == "DGRAM_TX")
                .expect("Casual DGRAM_TX");
            assert_eq!(tx["ack_req"], false, "Casual mode default must not force Quick-ACK");
            let raw = base64::engine::general_purpose::STANDARD
                .decode(tx["data_b64"].as_str().unwrap())
                .unwrap();
            let utf8 = std::str::from_utf8(&raw).expect("Casual unicast EXCH MUST be valid UTF-8");
            assert!(utf8.contains("W1V070") && utf8.contains("NT7S"), "got: {utf8:?}");
        }

        // (c) P2-1: Undo called DURING an in-flight async ADIF flush (delayed writer) must leave
        //     zero copies on disk and in qso_log!
        let race_adif_path = std::env::temp_dir().join(format!(
            "ohf_pota_undo_race_{}.adi",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&race_adif_path);
        let race_entry = crate::adif::QsoLogEntry {
            call: "K7RACE".into(),
            utc: chrono::Utc::now(),
            freq_hz: Some(14_146_150.0),
            submode: "OHF500".into(),
            rst_sent: "+06".into(),
            rst_rcvd: "+07".into(),
            gridsquare: "CN85".into(),
            comment: "race test".into(),
            my_call: "NT7S".into(),
            my_grid: "CN85".into(),
            my_sig: "POTA".into(),
            my_sig_info: "US-1234".into(),
            sig: String::new(),
            sig_info: String::new(),
        };
        {
            let mut st = ctrl.state.lock().unwrap();
            st.config.adif_log_path = race_adif_path.to_string_lossy().into_owned();
            st.qso_log.push(race_entry.clone());
            st.pota_qso.last_auto_logged = Some(race_entry.clone());
            st.pending_auto_logs.push(race_entry.clone());
        }
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let st_for_flush = std::sync::Arc::clone(&ctrl.state);
        let flusher = std::thread::spawn(move || {
            crate::state::flush_pending_auto_logs_with(&st_for_flush, |path, entry| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                crate::adif::append_adif(path, entry)
            });
        });
        entered_rx.recv().unwrap();
        // Undo runs right in the middle of the disk write!
        assert!(ctrl.undo_last_auto_qso());
        release_tx.send(()).unwrap();
        flusher.join().unwrap();
        assert!(
            !ctrl.state.lock().unwrap().qso_log.iter().any(|e| e.call == "K7RACE"),
            "undone QSO must be gone from session qso_log"
        );
        let disk_after_race = std::fs::read_to_string(&race_adif_path).unwrap_or_default();
        assert!(
            !disk_after_race.contains("<CALL:6>K7RACE"),
            "in-flight ADIF flush tombstoned by Undo must leave ZERO copies on disk, got:\n{disk_after_race}"
        );
        let _ = std::fs::remove_file(&race_adif_path);

        // (d) P3-1: ok:false notice must not falsely claim Chase RV3 retries.
        {
            let mut st = ctrl.state.lock().unwrap();
            st.pota_qso.active = Some(ActiveFastQso {
                submit_id: 1011,
                peer_call: "K7CNCL".into(),
                carrier_hz: 1150.0,
                gear: "N1".into(),
                stage: "EXCH".into(),
                tx_seq: Some(851),
                submit_epoch: st.conn_epoch,
                ack_requested: true,
                max_retries: 2,
                phase: FastQsoAckPhase::WaitingAck {
                    seq: 851,
                    attempt: 1,
                    max_attempts: 3,
                },
                rst_sent: "+05".into(),
                rst_rcvd: String::new(),
                their_grid: "CN85".into(),
                their_sig: String::new(),
                their_sig_info: String::new(),
                tu_prev_call: None,
                auto_logged: false,
                started_utc: chrono::Utc::now(),
            });
            st.apply_event(ohf_proto::ServerEvent::DgramAck {
                src: "K7CNCL".into(),
                seq: 851,
                ok: false,
                snr_db: None,
                evm_db: None,
                rec_gear: None,
            });
            let notice = st.last_notice.as_deref().unwrap_or("");
            assert!(
                !notice.contains("Chase RV3"),
                "ok:false notice should not blame Chase RV3 for aborts/cancels: {notice}"
            );
            let ack_chat = st
                .chat
                .iter()
                .rev()
                .find(|m| m.from == "ACK")
                .map(|m| m.text.as_str())
                .unwrap_or("");
            assert!(
                ack_chat.contains("K7CNCL") && !ack_chat.contains("Chase RV3"),
                "ok:false chat line should not blame Chase RV3 for aborts/cancels: {ack_chat}"
            );
        }

        // (e) Real-bench regression (v0.7.1-beta.1): Dual-rig same-base-callsign with different
        //     SSIDs (`NT7S` Hunter hearing `NT7S-1` Activator CQ) MUST enter Heard Activators,
        //     while `NT7S-0` self-echo is still ignored!
        {
            let mut st = ctrl.state.lock().unwrap();
            st.config.callsign = "NT7S".into();
            st.config.pota_qso.mode = FieldQsoMode::Pota;
            st.config.pota_qso.role = FieldQsoRole::Hunter;
            st.pota_qso.pileup.clear();
            let cq_bytes = QsoMessage {
                stage: "CQ".into(),
                exchange: "CN85".into(),
                reference: "US-1234".into(),
                ..Default::default()
            }
            .pack_cbor();
            use base64::Engine as _;
            let cq_b64 = base64::engine::general_purpose::STANDARD.encode(&cq_bytes);
            // Self-echo NT7S-0 -> ignored
            st.apply_event(ohf_proto::ServerEvent::DgramRx {
                src: "NT7S-0".into(),
                dst: "CQ".into(),
                addressed_to_us: false,
                stream_id: ohf_proto::StreamId::Qso as u8,
                seq: 900,
                gear: "N1".into(),
                snr_db: Some(20.0),
                evm_db: Some(-15.0),
                cfo_hz: None,
                carrier_hz: Some(600.0),
                rf_freq_hz: Some(7_044_600.0),
                delay_spread_ms: None,
                coherence: None,
                data_b64: cq_b64.clone(),
            });
            assert!(
                st.pota_qso.pileup.is_empty(),
                "NT7S-0 self-echo must NOT enter Heard Activators"
            );
            // Second rig NT7S-1 -> MUST enter Heard Activators!
            st.apply_event(ohf_proto::ServerEvent::DgramRx {
                src: "NT7S-1".into(),
                dst: "CQ".into(),
                addressed_to_us: false,
                stream_id: ohf_proto::StreamId::Qso as u8,
                seq: 901,
                gear: "N1".into(),
                snr_db: Some(22.0),
                evm_db: Some(-16.0),
                cfo_hz: None,
                carrier_hz: Some(600.0),
                rf_freq_hz: Some(7_044_600.0),
                delay_spread_ms: None,
                coherence: None,
                data_b64: cq_b64,
            });
            assert_eq!(st.pota_qso.pileup.len(), 1);
            assert_eq!(st.pota_qso.pileup[0].call, "NT7S-1");
            assert_eq!(st.pota_qso.pileup[0].sig_info, "US-1234");
        }

        let _ = std::fs::remove_file(&adif_path);
    }

    #[test]
    fn issue_181_review_regressions_cq_reset_undo_role_switch_and_classic_hunter() {
        let adif_path = std::env::temp_dir().join(format!(
            "ohf_issue_181_review_{}.adi",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&adif_path);

        let ctrl = AppController::new(ClientConfig::default(), std::sync::Arc::new(|| {}));
        {
            let mut st = ctrl.state.lock().unwrap();
            st.config.callsign = "NT7S".into();
            st.config.grid = "CN85".into();
            st.config.adif_log_path = adif_path.to_string_lossy().into_owned();
            st.config.pota_qso = PotaQsoConfig {
                mode: FieldQsoMode::Pota,
                role: FieldQsoRole::Activator,
                my_ref: "US-1234".into(),
                quick_ack_enabled: true,
                auto_log_on_ack: true,
                ..Default::default()
            };
        }

        // 1. send_fast_qso_cq clears previous completed active state so Step 1 resets cleanly.
        {
            let mut st = ctrl.state.lock().unwrap();
            st.pota_qso.last_completed_call = "W1AW".into();
            st.pota_qso.last_completed_auto_logged = true;
            st.pota_qso.active = Some(ActiveFastQso {
                submit_id: 1,
                peer_call: "W1AW".into(),
                carrier_hz: 1150.0,
                gear: "N2".into(),
                stage: "EXCH".into(),
                tx_seq: Some(10),
                submit_epoch: 1,
                ack_requested: true,
                max_retries: 2,
                phase: FastQsoAckPhase::Acked {
                    seq: 10,
                    snr_db: Some(12.0),
                    evm_db: None,
                    rec_gear: None,
                },
                rst_sent: "+12".into(),
                rst_rcvd: "+10".into(),
                their_grid: "FN31".into(),
                their_sig: "POTA".into(),
                their_sig_info: "US-5678".into(),
                tu_prev_call: None,
                auto_logged: true,
                started_utc: chrono::Utc::now(),
            });
        }
        ctrl.send_fast_qso_cq(Some(1150.0));
        {
            let st = ctrl.state.lock().unwrap();
            assert!(st.pota_qso.active.is_none());
            assert!(st.pota_qso.last_completed_call.is_empty());
            assert!(!st.pota_qso.last_completed_auto_logged);
        }

        // 2. Undo clears stale completed pill & active.auto_logged.
        {
            let mut st = ctrl.state.lock().unwrap();
            let entry = QsoLogEntry {
                call: "K7UNDO".into(),
                utc: chrono::Utc::now(),
                freq_hz: Some(7_046_250.0),
                submode: "OHF500".into(),
                my_sig: "POTA".into(),
                my_sig_info: "US-1234".into(),
                ..Default::default()
            };
            st.qso_log.push(entry.clone());
            st.pending_auto_logs.push(entry.clone());
            st.pota_qso.last_auto_logged = Some(entry);
            st.pota_qso.last_completed_call = "K7UNDO".into();
            st.pota_qso.last_completed_auto_logged = true;
            st.pota_qso.active = Some(ActiveFastQso {
                submit_id: 2,
                peer_call: "K7UNDO".into(),
                carrier_hz: 1150.0,
                gear: "N2".into(),
                stage: "EXCH".into(),
                tx_seq: Some(11),
                submit_epoch: 1,
                ack_requested: true,
                max_retries: 2,
                phase: FastQsoAckPhase::Acked {
                    seq: 11,
                    snr_db: Some(14.0),
                    evm_db: None,
                    rec_gear: None,
                },
                rst_sent: "+14".into(),
                rst_rcvd: "+12".into(),
                their_grid: "CN85".into(),
                their_sig: String::new(),
                their_sig_info: String::new(),
                tu_prev_call: None,
                auto_logged: true,
                started_utc: chrono::Utc::now(),
            });
        }
        assert!(ctrl.undo_last_auto_qso());
        {
            let st = ctrl.state.lock().unwrap();
            assert!(st.pota_qso.last_completed_call.is_empty());
            assert!(st.pota_qso.active.is_none());
            assert!(st.qso_log.is_empty());
        }

        // 3. apply_dgram_ack_to_active with auto_log_on_ack=false sets last_completed_auto_logged=false
        //    and emits "Auto-Log off" notice (never "Stand by in queue").
        {
            let mut st = ctrl.state.lock().unwrap();
            st.config.pota_qso.auto_log_on_ack = false;
            st.pota_qso.active = Some(ActiveFastQso {
                submit_id: 3,
                peer_call: "K7NLOG".into(),
                carrier_hz: 1150.0,
                gear: "N2".into(),
                stage: "EXCH".into(),
                tx_seq: Some(20),
                submit_epoch: 1,
                ack_requested: true,
                max_retries: 2,
                phase: FastQsoAckPhase::WaitingAck {
                    seq: 20,
                    attempt: 1,
                    max_attempts: 3,
                },
                rst_sent: "+10".into(),
                rst_rcvd: String::new(),
                their_grid: "CN85".into(),
                their_sig: String::new(),
                their_sig_info: String::new(),
                tu_prev_call: None,
                auto_logged: false,
                started_utc: chrono::Utc::now(),
            });
            st.apply_dgram_ack_to_active("K7NLOG", 20, true, Some(10.0), None, None);
            assert_eq!(st.pota_qso.last_completed_call, "K7NLOG");
            assert!(!st.pota_qso.last_completed_auto_logged);
            assert!(!st.pota_qso.last_completed_was_dupe);
            let notice = st.last_notice.as_deref().unwrap_or("");
            assert!(
                notice.contains("Auto-Log off"),
                "expected Auto-Log off notice, got: {notice}"
            );
        }

        // 4. Classic 3-turn Hunter: TUNEXT addressed to us prompts RR73 instead of completing early,
        //    and toggling Quick-ACK clears hunter_awaiting_rr73_for.
        {
            let mut st = ctrl.state.lock().unwrap();
            st.config.pota_qso.role = FieldQsoRole::Hunter;
            st.config.pota_qso.quick_ack_enabled = false;
            st.config.pota_qso.auto_log_on_ack = true;
            st.pota_qso.clear_completed();
            st.pota_qso.active = Some(ActiveFastQso {
                submit_id: 4,
                peer_call: "K7ACT".into(),
                carrier_hz: 1150.0,
                gear: "N2".into(),
                stage: "EXCH".into(),
                tx_seq: Some(30),
                submit_epoch: 1,
                ack_requested: false,
                max_retries: 0,
                phase: FastQsoAckPhase::Idle,
                rst_sent: "+08".into(),
                rst_rcvd: String::new(),
                their_grid: "CN85".into(),
                their_sig: "POTA".into(),
                their_sig_info: "US-9999".into(),
                tu_prev_call: None,
                auto_logged: false,
                started_utc: chrono::Utc::now(),
            });
            let tunext = QsoMessage {
                stage: "TUNEXT".into(),
                exchange: "CN85".into(),
                tu_call: "W7PREV".into(),
                reference: "US-9999".into(),
                snr_db: Some(11),
                ..Default::default()
            }
            .pack_cbor();
            use base64::Engine as _;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&tunext);
            st.apply_event(ohf_proto::ServerEvent::DgramRx {
                src: "K7ACT".into(),
                dst: "NT7S".into(),
                addressed_to_us: true,
                stream_id: ohf_proto::StreamId::Qso as u8,
                seq: 31,
                gear: "N2".into(),
                snr_db: Some(15.0),
                evm_db: Some(-14.0),
                cfo_hz: None,
                carrier_hz: Some(1150.0),
                rf_freq_hz: Some(7_046_250.0),
                delay_spread_ms: None,
                coherence: None,
                data_b64: b64,
            });
            assert_eq!(st.pota_qso.hunter_awaiting_rr73_for, "K7ACT");
            assert!(
                st.pota_qso.last_completed_call.is_empty(),
                "Classic 3-turn Hunter must await RR73 on TUNEXT addressed to us"
            );
            assert!(st.qso_log.is_empty());
        }
        let mut flipped = ctrl.state.lock().unwrap().config.pota_qso.clone();
        flipped.quick_ack_enabled = true;
        ctrl.set_pota_qso_config(flipped);
        assert!(ctrl
            .state
            .lock()
            .unwrap()
            .pota_qso
            .hunter_awaiting_rr73_for
            .is_empty());

        // 5. Offline Classic 3-turn send_fast_qso_turn must NOT arm cooldown or prematurely auto-log.
        {
            let mut st = ctrl.state.lock().unwrap();
            st.config.pota_qso.role = FieldQsoRole::Hunter;
            st.config.pota_qso.quick_ack_enabled = false;
            st.config.pota_qso.auto_log_on_ack = true;
        }
        ctrl.send_fast_qso_turn("K7OFF", "TU", "RR73", None, Some(1150.0), "", "", "", "", "");
        std::thread::sleep(std::time::Duration::from_millis(40));
        {
            let st = ctrl.state.lock().unwrap();
            assert!(
                st.qso_log.is_empty(),
                "offline RR73 must not auto-log before DGRAM_TX succeeds"
            );
            assert!(st.pota_qso.hunter_standby_peer.is_empty());
        }

        // 6. Switching Activator -> Hunter stops active Auto-CQ.
        {
            let mut st = ctrl.state.lock().unwrap();
            st.config.pota_qso.role = FieldQsoRole::Activator;
            st.auto_cq.active = true;
        }
        let mut to_hunter = ctrl.state.lock().unwrap().config.pota_qso.clone();
        to_hunter.role = FieldQsoRole::Hunter;
        ctrl.set_pota_qso_config(to_hunter);
        assert!(!ctrl.state.lock().unwrap().auto_cq.active);

        let _ = std::fs::remove_file(&adif_path);
    }

    #[test]
    fn grok_pr185_in_flight_chase_locks_and_auto_cq_stop_on_reply_race() {
        let adif_path = std::env::temp_dir().join(format!(
            "ohf_grok_pr185_{}.adi",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&adif_path);

        let ctrl = std::sync::Arc::new(AppController::new(
            ClientConfig::default(),
            std::sync::Arc::new(|| {}),
        ));
        {
            let mut st = ctrl.state.lock().unwrap();
            st.config.callsign = "NT7S".into();
            st.config.grid = "CN85".into();
            st.config.adif_log_path = adif_path.to_string_lossy().into_owned();
            st.config.pota_qso = PotaQsoConfig {
                mode: FieldQsoMode::Pota,
                role: FieldQsoRole::Activator,
                my_ref: "US-1234".into(),
                quick_ack_enabled: true,
                auto_log_on_ack: true,
                ..Default::default()
            };
            st.conn_state = ConnectionState::Connected {
                host: "127.0.0.1".into(),
                api_port: 7350,
                telemetry_port: 7351,
                managed: true,
            };
            st.pota_qso.upsert_pileup(PileupEntry {
                call: "K7NEXT".into(),
                carrier_hz: 1700.0,
                snr_db: 12.0,
                their_snr_db: Some(10),
                grid: "CN87".into(),
                sig: "POTA".into(),
                sig_info: "US-9999".into(),
                stage: "EXCH".into(),
                rec_gear: "N2".into(),
                last_heard: chrono::Utc::now(),
                addressed_to_us: true,
                is_dupe: false,
                message_preview: String::new(),
            });
            st.pota_qso.active = Some(ActiveFastQso {
                submit_id: 1,
                peer_call: "K7WAIT".into(),
                carrier_hz: 1150.0,
                gear: "N2".into(),
                stage: "EXCH".into(),
                tx_seq: Some(88),
                submit_epoch: 1,
                ack_requested: true,
                max_retries: 2,
                phase: FastQsoAckPhase::WaitingAck {
                    seq: 88,
                    attempt: 1,
                    max_attempts: 3,
                },
                rst_sent: "+12".into(),
                rst_rcvd: "+09".into(),
                their_grid: "CN85".into(),
                their_sig: "POTA".into(),
                their_sig_info: "US-5678".into(),
                tu_prev_call: None,
                auto_logged: false,
                started_utc: chrono::Utc::now(),
            });
        }

        // High #1 (rounds 1-3) & Medium/Low: CQ, Auto-CQ (Field and custom), TU+Next, EXCH,
        // StreamId::Qso / RawCq / Chat datagrams, OHFD30 self-spot, and micro-beacon MUST NOT
        // transmit while K7WAIT is in-flight; Clear MUST be a no-op (preserving both K7WAIT
        // and any RR73 prompt) until canceled or finished.
        ctrl.state.lock().unwrap().pota_qso.hunter_awaiting_rr73_for = "K7WAIT".into();
        let chat_before_locks = ctrl.state.lock().unwrap().chat.len();
        ctrl.send_fast_qso_cq(Some(1150.0));
        ctrl.start_fast_qso_auto_cq(1150.0, 30, 10, true);
        ctrl.start_auto_cq("hello".into(), ohf_proto::StreamId::Qso as u8, "N1".into(), 1150.0, 30, 10, true);
        ctrl.send_dgram("CQ", "hello", ohf_proto::StreamId::Qso as u8, Some("N1".into()), Some(1150.0));
        ctrl.send_dgram("CQ", "cq chat", ohf_proto::StreamId::RawCq as u8, Some("N1".into()), Some(1150.0));
        ctrl.send_dgram("W1AW", "hi", ohf_proto::StreamId::Chat as u8, Some("N1".into()), Some(1150.0));
        assert!(ctrl.send_pota_ohfd_self_spot().is_err(), "self-spot must refuse during Chase wait");
        assert!(ctrl.send_beacon_now().is_err(), "micro-beacon must refuse during Chase wait");
        assert!(ctrl.id_now().is_err(), "CW ID must refuse during Chase wait");
        assert!(
            ctrl.send_talkgroup_chat("#PNWNET", "hi", None, None).is_err(),
            "talkgroup send must refuse during Chase wait"
        );
        assert!(ctrl.ptt_test(500).is_err(), "PTT test must refuse during Chase wait");
        assert!(
            ctrl.send_bulletin("#PNWNET", "test", b"hello".to_vec(), None, true, None).is_err(),
            "bulletin send must refuse during Chase wait"
        );
        assert!(ctrl.respond_qsy(true, Some(1)).is_err(), "QSY accept must refuse during Chase wait");
        let tg_before = ctrl.state.lock().unwrap().talkgroup_feed.len();
        ctrl.send_ohfd_beacon("OHFD30", None);
        assert!(
            ctrl.state
                .lock()
                .unwrap()
                .last_notice
                .as_deref()
                .is_some_and(|n| n.contains("K7WAIT") && n.contains("OHFD")),
            "OHFD beacon must refuse during Chase wait"
        );
        assert_eq!(ctrl.state.lock().unwrap().talkgroup_feed.len(), tg_before);
        assert!(ctrl.send_fast_qso_tu_next("K7WAIT").is_none());
        ctrl.send_fast_qso_turn("K7NEXT", "EXCH", "", None, Some(1700.0), "", "", "", "", "");
        assert!(
            ctrl.clear_active_fast_qso().is_err(),
            "Clear must not drop an in-flight Chase lock without canceling the daemon burst"
        );
        assert_eq!(
            ctrl.state.lock().unwrap().pota_qso.hunter_awaiting_rr73_for,
            "K7WAIT",
            "refused Clear must not wipe RR73 prompt while in-flight"
        );
        // Subsequent CQ after non-destructive Clear must still be refused!
        ctrl.send_fast_qso_cq(Some(1150.0));
        {
            let mut st = ctrl.state.lock().unwrap();
            assert!(!st.auto_cq.active);
            assert_eq!(
                st.chat.len(),
                chat_before_locks,
                "no QSO/RawCq/Chat burst may transmit while K7WAIT is in-flight"
            );
            assert_eq!(
                st.pota_qso.active.as_ref().map(|a| a.peer_call.as_str()),
                Some("K7WAIT"),
                "in-flight Chase wait for K7WAIT must not be replaced by CQ/Auto-CQ/TU+Next/EXCH/Clear"
            );
            // Late DgramAck for K7WAIT still arrives and auto-logs K7WAIT cleanly!
            st.apply_dgram_ack_to_active("K7WAIT", 88, true, Some(11.0), None, None);
            assert!(st.qso_log.iter().any(|e| e.call == "K7WAIT"));
        }
        assert!(
            ctrl.clear_active_fast_qso().is_ok(),
            "Clear succeeds once K7WAIT is no longer in-flight"
        );
        // Starting a Rapid QSO CQ must stop any already-running OHFD repeat / band-hop sequence.
        {
            let mut st = ctrl.state.lock().unwrap();
            st.ohfd_repeat.active = true;
            st.ohfd_hop.active = true;
        }
        ctrl.send_fast_qso_cq(Some(1150.0));
        {
            let st = ctrl.state.lock().unwrap();
            assert!(!st.ohfd_repeat.active, "Rapid QSO CQ must stop active OHFD repeat");
            assert!(!st.ohfd_hop.active, "Rapid QSO CQ must stop active OHFD hop");
        }
        // Hunter role must refuse custom-message Auto-CQ as well as Field Auto-CQ.
        {
            let mut st = ctrl.state.lock().unwrap();
            st.config.pota_qso.role = FieldQsoRole::Hunter;
        }
        ctrl.start_auto_cq("hello".into(), ohf_proto::StreamId::Qso as u8, "N1".into(), 1150.0, 30, 10, true);
        assert!(!ctrl.state.lock().unwrap().auto_cq.active);
        ctrl.state.lock().unwrap().config.pota_qso.role = FieldQsoRole::Activator;

        // High #2: stop-on-reply bumps auto_cq_gen so a racing worker tick cannot transmit
        // or clear a QSO that just started.
        let old_gen = {
            let mut st = ctrl.state.lock().unwrap();
            st.pota_qso.active = None;
            st.pota_qso.clear_completed();
            st.auto_cq.active = true;
            st.auto_cq.stop_on_reply = true;
            st.auto_cq.field_fast_qso = true;
            st.auto_cq_gen.load(std::sync::atomic::Ordering::SeqCst)
        };
        let call_bytes = QsoMessage {
            stage: "EXCH".into(),
            exchange: "CN85".into(),
            reference: "US-5678".into(),
            snr_db: Some(12),
            ..Default::default()
        }
        .pack_cbor();
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&call_bytes);
        {
            let mut st = ctrl.state.lock().unwrap();
            st.apply_event(ohf_proto::ServerEvent::DgramRx {
                src: "K7RPLY".into(),
                dst: "NT7S".into(),
                addressed_to_us: true,
                stream_id: ohf_proto::StreamId::Qso as u8,
                seq: 99,
                gear: "N2".into(),
                snr_db: Some(14.0),
                evm_db: Some(-14.0),
                cfo_hz: None,
                carrier_hz: Some(1150.0),
                rf_freq_hz: Some(7_046_250.0),
                delay_spread_ms: None,
                coherence: None,
                data_b64: b64,
            });
            assert!(!st.auto_cq.active);
            assert!(
                st.auto_cq_gen.load(std::sync::atomic::Ordering::SeqCst) > old_gen,
                "stop-on-reply must bump auto_cq_gen"
            );
            // Simulate operator immediately starting a QSO with K7RPLY.
            st.pota_qso.active = Some(ActiveFastQso {
                submit_id: 2,
                peer_call: "K7RPLY".into(),
                carrier_hz: 1150.0,
                gear: "N2".into(),
                stage: "EXCH".into(),
                tx_seq: Some(100),
                submit_epoch: 1,
                ack_requested: true,
                max_retries: 2,
                phase: FastQsoAckPhase::Submitting,
                rst_sent: "+14".into(),
                rst_rcvd: "+12".into(),
                their_grid: "CN85".into(),
                their_sig: "POTA".into(),
                their_sig_info: "US-5678".into(),
                tu_prev_call: None,
                auto_logged: false,
                started_utc: chrono::Utc::now(),
            });
        }
        let chat_before = ctrl.state.lock().unwrap().chat.len();
        assert!(
            !ctrl.send_fast_qso_cq_inner(Some(1150.0), Some(old_gen)),
            "stale Auto-CQ tick must abort after stop-on-reply"
        );
        {
            let st = ctrl.state.lock().unwrap();
            assert_eq!(st.chat.len(), chat_before, "stale Auto-CQ must not emit CQ");
            assert_eq!(
                st.pota_qso.active.as_ref().map(|a| a.peer_call.as_str()),
                Some("K7RPLY"),
                "stale Auto-CQ must not clear newly started QSO"
            );
        }

        let _ = std::fs::remove_file(&adif_path);
    }

    #[test]
    fn qsy_and_connect_node_enforces_profile_confirms_cat_readback_and_notifies_on_supersede() {
        use crate::testkit::FakeDaemon;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        let make_ctrl = |status_dial: Arc<Mutex<f64>>,
                         set_freq_returns_stale: Arc<AtomicBool>| {
            let ctrl = Arc::new(crate::state::AppController::new(
                ClientConfig::default(),
                Arc::new(|| {}),
            ));
            let mut ls = blank_link_status();
            ls.cat_live = Some(true);
            ls.dial_freq_hz = Some(14_145_000.0);
            ls.narrow_only = false;
            {
                let mut st = ctrl.state.lock().unwrap();
                st.conn_state = crate::state::ConnectionState::Connected {
                    host: "127.0.0.1".into(),
                    api_port: 8300,
                    telemetry_port: 8301,
                    managed: false,
                };
                st.link_status = Some(ls);
            }
            let sd = Arc::clone(&status_dial);
            let stale = Arc::clone(&set_freq_returns_stale);
            let (conn, log) = FakeDaemon::spawn(move |req| match req["cmd"].as_str().unwrap_or("") {
                "SET_FREQ" => {
                    let f = if stale.load(Ordering::SeqCst) {
                        14_145_000.0
                    } else {
                        req["freq_hz"].as_f64().unwrap_or(0.0)
                    };
                    serde_json::json!({"ok": true, "freq_hz": f, "source": "cat"})
                }
                "STATUS" => {
                    let cur = *sd.lock().unwrap();
                    serde_json::json!({
                        "ok": true,
                        "event": "LINK_STATUS",
                        "cat_live": true,
                        "dial_freq_hz": cur,
                        "narrow_only": false
                    })
                }
                "SET_NARROW_ONLY" => {
                    serde_json::json!({"ok": true, "narrow_only": req["enabled"]})
                }
                _ => serde_json::json!({"ok": true}),
            });
            ctrl.attach_connection_for_test(conn);
            (ctrl, log)
        };

        // 1. Disallowed phone (7.200 MHz) and out-of-band (11.000 MHz) dials must be blocked
        // BEFORE sending SET_FREQ or CONNECT.
        let dial = Arc::new(Mutex::new(14_107_000.0));
        let stale = Arc::new(AtomicBool::new(false));
        let (ctrl, log) = make_ctrl(Arc::clone(&dial), Arc::clone(&stale));
        ctrl.qsy_and_connect_node("K7PHONE".into(), 7_200_000, false);
        assert!(
            ctrl.state
                .lock()
                .unwrap()
                .last_notice
                .as_deref()
                .unwrap_or("")
                .contains("Refused QSY & Connect to K7PHONE"),
            "expected phone-segment refusal notice"
        );
        ctrl.qsy_and_connect_node("K7OOB".into(), 11_000_000, false);
        assert!(
            ctrl.state
                .lock()
                .unwrap()
                .last_notice
                .as_deref()
                .unwrap_or("")
                .contains("Refused QSY & Connect to K7OOB"),
            "expected out-of-band refusal notice"
        );
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert!(
            log.lock().unwrap().is_empty(),
            "disallowed Live Node dials must not send SET_FREQ or CONNECT: {:?}",
            log.lock().unwrap()
        );

        // 2. If SET_FREQ reports a mismatched dial (rig stuck on 14.145), CONNECT must abort.
        stale.store(true, Ordering::SeqCst);
        ctrl.qsy_and_connect_node("NT7S-10".into(), 14_107_000, false);
        assert!(FakeDaemon::wait_for_cmd(&log, "SET_FREQ").is_some());
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert!(
            !log.lock().unwrap().iter().any(|v| v["cmd"] == "CONNECT"),
            "CONNECT must abort when SET_FREQ reply does not match requested dial"
        );
        assert!(
            ctrl.state
                .lock()
                .unwrap()
                .last_notice
                .as_deref()
                .unwrap_or("")
                .contains("aborted"),
            "expected abort notice"
        );

        // 3. If SET_FREQ claims target dial, but post-settle STATUS readback shows old dial,
        // CONNECT must still abort.
        log.lock().unwrap().clear();
        stale.store(false, Ordering::SeqCst);
        *dial.lock().unwrap() = 14_145_000.0;
        ctrl.qsy_and_connect_node("NT7S-10".into(), 14_107_000, false);
        assert!(FakeDaemon::wait_for_cmd(&log, "STATUS").is_some());
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert!(
            !log.lock().unwrap().iter().any(|v| v["cmd"] == "CONNECT"),
            "CONNECT must abort when post-settle CAT STATUS readback disagrees"
        );

        // 4. When post-settle STATUS confirms target dial, CONNECT succeeds.
        log.lock().unwrap().clear();
        *dial.lock().unwrap() = 14_107_000.0;
        ctrl.qsy_and_connect_node("NT7S-10".into(), 14_107_000, false);
        assert!(
            FakeDaemon::wait_for_cmd(&log, "CONNECT").is_some(),
            "CONNECT must fire once SET_FREQ and post-settle STATUS confirm target dial"
        );

        // 5. If another QSY supersedes during the 300 ms settle, CONNECT aborts WITH a notice.
        log.lock().unwrap().clear();
        ctrl.qsy_and_connect_node("NT7S-10".into(), 14_107_000, false);
        assert!(FakeDaemon::wait_for_cmd(&log, "SET_FREQ").is_some());
        std::thread::sleep(std::time::Duration::from_millis(60));
        ctrl.set_freq_hz(14_110_000.0);
        std::thread::sleep(std::time::Duration::from_millis(450));
        assert!(
            !log.lock().unwrap().iter().any(|v| v["cmd"] == "CONNECT"),
            "superseded QSY & Connect must not send CONNECT"
        );
        let notice = ctrl
            .state
            .lock()
            .unwrap()
            .last_notice
            .clone()
            .unwrap_or_default();
        assert!(
            notice.contains("cancelled") || notice.contains("14.1100"),
            "operator must not be left with silent drop, got: {notice}"
        );
    }
}
