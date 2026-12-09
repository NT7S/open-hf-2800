//! `ohf-app` — UI-agnostic client controller, daemon supervisor, ADIF logger & waterfall store.

pub mod adif;
pub mod client;
pub mod config;
pub mod diagnostics;
pub mod qsl;
pub mod state;
pub mod supervisor;
pub mod updater;
pub mod waterfall;

pub use adif::{freq_to_band, QsoLogEntry};
pub use config::{ClientConfig, ColormapKind, DaemonMode, PttKind};
pub use diagnostics::{
    build_github_issue_url, build_mailto_url, export_diagnostics_bundle,
    export_diagnostics_bundle_to, format_plain_summary, DiagnosticReportInput, ExportedBundle,
    ReportKind, DEFAULT_REPORT_EMAIL,
};
pub use qsl::{
    build_qsl_context, ensure_qsl_templates_seeded, import_qsl_template, list_qsl_templates,
    load_qsl_template_text, render_qsl_for_state, render_qsl_template, QslRenderResult,
    QslTemplateEntry, AGENT_INSTRUCTIONS_FILENAME, AGENT_INSTRUCTIONS_MD,
    DEFAULT_QSL_TEMPLATE, DEFAULT_TEMPLATE_FILENAME,
};
pub use state::{
    pack_file_stream_payload, AppController, AppState, AutoCqStatus, ChatMessage, ConnectionState,
    FileTransferItem, HeardEntry, QsoFeedItem, TransferDir,
};
pub use updater::{
    detect_install_kind, InstallKind, ReleaseInfo, UpdateCheckOutcome, UpdateState,
    CURRENT_VERSION, GITHUB_RELEASES_PAGE,
};
pub use waterfall::{WaterfallStore, WATERFALL_BINS, WATERFALL_HISTORY_ROWS};

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_proto::{dbfs_to_u8, FftRow, AUDIO_FS_HZ};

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

        let mut cfg = ClientConfig::default();
        cfg.callsign = "NT7S-1".into();
        cfg.log_dir = log_dir.to_string_lossy().into_owned();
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
}
