//! `ohf-app` — UI-agnostic client controller, daemon supervisor, ADIF logger & waterfall store.

pub mod adif;
pub mod audio_select;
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
    dgram_state_from_link_status, pack_file_stream_payload, AppController, AppState, AutoCqStatus,
    ChatMessage, ChatTxStatus, ConnectionState, FileTransferItem, HeardEntry, QsoFeedItem,
    TransferDir,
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

    #[test]
    fn dgram_and_stream_tx_badges_latch_and_ignore_non_dgram_or_restart_seq() {
        use ohf_proto::{LinkStatus, ServerEvent, TxCheckStatus, TxHistoryItem, TxQueueItem};
        use std::collections::BTreeMap;
        use std::sync::Arc;

        fn blank_status() -> LinkStatus {
            LinkStatus {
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
                tx_pending: vec![],
                tx_history: vec![],
                rx_snr_db: None,
                rx_evm_db: None,
                tx_check: TxCheckStatus {
                    state: "waiting".into(),
                    reports: 0,
                    best_evm_db: None,
                    best_peer: None,
                    best_gear: None,
                    best_utc: None,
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
                stream_tx_acked: BTreeMap::new(),
                stream_tx_queued: BTreeMap::new(),
                stream_tx_unacked: BTreeMap::new(),
                capabilities: vec![],
                peer_capabilities: vec![],
                beacon_enabled: false,
                beacon_grid: String::new(),
                beacon_interval_sec: 0.0,
                id_count: 0,
                id_due_in_sec: 540.0,
            }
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
}
