//! Realistic HF demo state seeder for `--capture-docs` documentation screenshots.

use chrono::{Duration, TimeZone, Utc};
use ohf_app::{
    advise_bands, resolve_target, AppState, BulletinItem, ConnectionState, FileTransferItem,
    HeardEntry, OhfdRxRecord, OhfdTxRecord, PttKind, QsoFeedItem, QsoLogEntry, SolarIndices,
    SolarSource,
    SpotObservation, TalkgroupMessage, TransferDir, OHFD_WF_BINS,
};
use ohf_proto::{
    builtin_profile, dbfs_to_u8, f32_to_q12, tag_flags, AudioDeviceInfo, ConstellationFrame,
    FftRow, GearId, LinkStatus, SerialPortInfo, TxCheckStatus, WaterfallTag, AUDIO_FS_HZ,
    DEFAULT_NARROW_SLOTS_HZ, OHFD_DEFAULT_CENTER_HZ, OHFD_SUBBAND_BW_HZ,
};
use std::collections::BTreeMap;

pub fn seed_demo_state(st: &mut AppState) {
    st.config.first_run_complete = true;
    st.config.callsign = "NT7S-1".into();
    st.config.grid = "CN85kc".into();
    st.config.audio_in = "USB Audio CODEC (IC-7300), ALSA".into();
    st.config.audio_out = "USB Audio CODEC (IC-7300), ALSA".into();
    st.config.tx_gain = 0.50;
    st.config.ptt_kind = PttKind::Civ;
    st.config.civ_port = "/dev/ttyUSB0".into();
    st.config.civ_baud = 19200;
    st.config.civ_addr = "0x94".into();
    st.config.waterfall_fps = 120;
    st.config.ref_level_db = -10.0;
    st.config.dyn_range_db = 90.0;
    st.config.winlink_enabled = true;
    st.config.narrow_slots_enabled = true;
    st.config.pskreporter_enabled = true;
    st.config.ohfd_enabled = true;
    st.config.aprs_igate_enabled = true;
    st.config.sondehub_enabled = true;
    st.config.pskreporter_ohfd_enabled = true;
    st.config.ohfd_directory_enabled = true;
    st.config.default_talkgroups = vec!["#PNWNET".into(), "#ARES".into()];
    st.config.qsy_auto_same_band = true;
    st.config.qsy_auto_bands = vec!["40m".into(), "20m".into()];
    st.active_slot_hz = 1500.0;

    st.conn_state = ConnectionState::Connected {
        host: "127.0.0.1".into(),
        api_port: 7350,
        telemetry_port: 7351,
        managed: true,
    };

    st.audio_inputs = vec![AudioDeviceInfo {
        id: "USB Audio CODEC (IC-7300), ALSA".into(),
        name: "USB Audio CODEC (IC-7300)".into(),
        is_default: false,
        sample_rates: vec![48000],
        hostapi: Some("ALSA".into()),
        index: Some(0),
    }];
    st.audio_outputs = st.audio_inputs.clone();
    st.serial_ports = vec![SerialPortInfo {
        port: "/dev/ttyUSB0".into(),
        description: "Silicon Labs CP2102 IC-7300".into(),
        vid: Some(0x10C4),
        pid: Some(0xEA60),
    }];

    st.link_status = Some(LinkStatus {
        callsign: "NT7S-1".into(),
        state: "CONNECTED".into(),
        peer: Some("W7AW".into()),
        session_id: 0x4A21,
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
        narrow_slots_hz: DEFAULT_NARROW_SLOTS_HZ.to_vec(),
        monitor_dgrams: true,
        dial_freq_hz: Some(14_115_000.0),
        cat_live: Some(true),
        cat_rig_model: None,
        cat_rig_name: Some("IC-7300".into()),
        tx_waiting_busy: false,
        tx_waiting_desc: None,
        tx_waiting_sec: None,
        tx_hold: false,
        tx_expire_sec: None,
        busy_sensitivity: Some("normal".into()),
        busy_threshold_offset_db: Some(0.0),
        tx_pending: Vec::new(),
        tx_history: Vec::new(),
        rx_snr_db: Some(19.4),
        rx_evm_db: Some(-27.2),
        tx_check: TxCheckStatus {
            state: "confirmed".into(),
            reports: 14,
            strong_reports: 14,
            best_evm_db: Some(-27.2),
            best_peer: Some("W7AW".into()),
            best_gear: Some("G4".into()),
            best_utc: Some("2026-12-23T19:40:00Z".into()),
            poor_suspected: false,
            hint: None,
        },
        rx_cfo_hz: 4.2,
        hum_freq_hz: 0.0,
        delay_spread_ms: 0.42,
        doppler_coherence: 0.996,
        tx_queue_bytes: 1240,
        pending_dgrams: 0,
        pending_beacons: 0,
        heard_count: 4,
        in_flight_seq: Some(42),
        in_flight_rv: Some(0),
        frames_tx: 18,
        frames_rx: 21,
        harq_repairs_tx: 1,
        harq_repairs_rx: 0,
        bytes_tx_app: 14200,
        bytes_rx_app: 18800,
        bytes_tx_wire: 16400,
        stream_tx_acked: BTreeMap::new(),
        stream_tx_queued: BTreeMap::new(),
        stream_tx_unacked: BTreeMap::new(),
        capabilities: vec!["chat".into(), "file".into(), "qso".into(), "winlink".into()],
        peer_capabilities: vec!["chat".into(), "file".into(), "qso".into(), "winlink".into()],
        beacon_enabled: false,
        beacon_grid: "CN85kc".into(),
        beacon_interval_sec: 0.0,
        id_count: 2,
        id_due_in_sec: 482.0,
        cw_id_enabled: true,
        cw_id_tx_count: 0,
        calibrating_tx: false,
        tx_gain: Some(0.50),
        rx_audio_drops: 0,
        rx_queue_depth: 0,
        rx_scans_shed: 0,
        rx_scans_shed_recent: 0,
        rx_audio_stalls: 0,
        rx_audio_stalled: false,
        rx_audio_silent: false,
        tx_audio_errors: 0,
        last_tx_audio_error: None,
        rx_channel_seq: 12,
        rx_doppler_hz: 0.35,
        rx_blanked_frac: 0.004,
        rx_h_profile_db: vec![
            -1.4, -0.8, -0.3, 0.1, 0.4, 0.6, 0.2, 0.0,
            -0.1, 0.3, 0.5, 0.2, -0.2, -0.6, -1.0, -1.6,
        ],
        rx_h_profile_wide: true,
        peer_report_seq: 8,
        peer_rx_snr_db: Some(21.4),
        peer_rx_evm_db: Some(-27.2),
        peer_tx_gear: Some("G4".into()),
        profile_id: "us-fcc".into(),
        profile_name: "United States (FCC Part 97)".into(),
        enforce_bandplan: false,
        bandplan_advisory: None,
        nav_remaining_sec: 0.0,
        nav_source: None,
        csma_backoff_sec: 0.0,
        accept_inbound_connects: true,
        joined_talkgroups: vec!["#PNWNET".into(), "#ARES".into()],
        relay_enabled: true,
        relay_tx_count: 2,
        qsy_state: "idle".into(),
        qsy_qid: None,
        qsy_target_hz: None,
        qsy_old_hz: None,
        qsy_remaining_sec: 0.0,
        qsy_cross_band: false,
        qsy_reason: None,
        qsy_advisory: None,
        qsy_auto_same_band: true,
        qsy_auto_bands: vec!["40m".into(), "20m".into()],
        pskreporter_active: Some(true),
        ohfd_enabled: Some(true),
        ohfd_center_hz: Some(2600.0),
        ohfd_rx_count: 4,
        ohfd_tx_count: 2,
        ohfd_tx_active: false,
        ohfd_tx_backoff_supported: true,
        ohfd_last_scan_ms: Some(11.4),
        ohfd_last_error: None,
        ohfd_log_path: Some("/home/jason/.local/share/open-hf-2800/ohfd_spots.jsonl".into()),
        igate_active: Some(true),
        igate_aprs_sent: 3,
        igate_sondehub_sent: 1,
        igate_psk_forwarded: 4,
        igate_last_error: None,
        igate_aprs_passcode_set: Some(true),
        ml_telemetry_enabled: None,
        ml_telemetry_include_audio: false,
        ml_telemetry_uploaded: 0,
        ml_telemetry_queued: 0,
        ml_telemetry_last_upload_utc: None,
        ml_telemetry_last_error: None,
        acm_mode: Some("classic".into()),
        ml_acm_model_version: Some("gbdt-v2".into()),
        busy_ml_mode: Some("classic".into()),
        ml_busy_model_version: Some("busy-gbdt-v1".into()),
        responder_enabled: false,
    });
    if let Some(ls) = st.link_status.clone() {
        st.coaching.on_link_status(&ls, std::time::Instant::now());
    }

    // Seed active attended repeating OHFD TX sequencer for Deep-SNR tab screenshot
    st.ohfd_repeat = ohf_app::OhfdRepeatStatus {
        active: true,
        config: ohf_app::OhfdRepeatConfig {
            tier_plan: ohf_app::OhfdTierPlan::Cycle60_120,
            is_short_text: false,
            text: String::new(),
            gap_sec: 120,
            jitter_max_sec: 15,
            offset_plan: ohf_app::OhfdOffsetPlan::Spread,
            power_step: ohf_app::OhfdPowerStep::StepDown3dB,
            max_tx: Some(10),
        },
        phase: ohf_app::OhfdRepeatPhase::Waiting {
            wait_until: std::time::Instant::now() + std::time::Duration::from_secs(103),
            total_wait_sec: 128,
            next_tier: "OHFD120".into(),
            deferred_busy: false,
        },
        sent_count: 2,
        last_tier: Some("OHFD60".into()),
        last_offset_hz: Some(-32.5),
        last_backoff_db: Some(9.0),
        last_power_dbm: Some(33),
        last_stop_reason: None,
    };

    st.winlink_connected = true;
    st.winlink_buffer_bytes = 2480;

    // Seed realistic 260 rows of SSB passband waterfall + bursts (deterministic LCG noise)
    let mut rng: u64 = 0x5EED_2800_1234_5678;
    let mut next_u = || -> f32 {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((rng >> 40) as f32) / (1u64 << 24) as f32
    };

    let n_bins = st.waterfall.n_bins;
    let hz_per_bin = (AUDIO_FS_HZ as f32) / 4096.0;
    for r in 0..280u64 {
        let mut bins = vec![0u8; n_bins];
        for (i, b) in bins.iter_mut().enumerate() {
            let hz = i as f32 * hz_per_bin;
            // Realistic 2.8 kHz SSB filter passband shape
            let passband_db = if hz < 180.0 {
                -102.0 + (hz / 180.0) * 32.0
            } else if hz <= 2780.0 {
                -70.0 + ((hz - 1500.0) / 1500.0).cos() * 2.5
            } else if hz <= 3250.0 {
                -70.0 - ((hz - 2780.0) / 470.0) * 34.0
            } else {
                -105.0
            };
            let mut db = passband_db + (next_u() - 0.5) * 7.0;

            // Burst 1: Wide G4 burst (rows 150..215) across 300..2700 Hz
            if (150..=215).contains(&r) && (300.0..=2700.0).contains(&hz) {
                let edge = ((hz - 300.0).min(2700.0 - hz) / 140.0).clamp(0.0, 1.0);
                // Mild selective Watterson fade notch near 1920 Hz
                let notch = -7.5 * (-((hz - 1920.0) / 110.0).powi(2)).exp();
                db = db.max(-34.0 + edge * 6.0 + notch + (next_u() - 0.5) * 4.0);
            }
            // Burst 2: Narrow N2 QSO on Slot 1 (600 Hz, rows 210..265)
            if (210..=265).contains(&r) && (380.0..=820.0).contains(&hz) {
                let env = (1.0 - ((hz - 600.0).abs() / 220.0).powi(4)).clamp(0.0, 1.0);
                db = db.max(-38.0 + env * 12.0 + (next_u() - 0.5) * 3.5);
            }
            // Burst 3: Narrow G0 micro-beacon on Slot 3 (1700 Hz, rows 235..278)
            if (235..=278).contains(&r) && (1490.0..=1910.0).contains(&hz) {
                let env = (1.0 - ((hz - 1700.0).abs() / 210.0).powi(4)).clamp(0.0, 1.0);
                db = db.max(-44.0 + env * 11.0 + (next_u() - 0.5) * 3.5);
            }
            *b = dbfs_to_u8(db);
        }
        st.waterfall.push_fft_row(
            &FftRow {
                ts_us: (r + 1) * 8_333, // 120 Hz pacing
                fs_hz: AUDIO_FS_HZ,
                fft_size: 4096,
                bin_start: 0,
                state_flags: 0,
                rx_rms_dbfs: -31.0,
                rx_peak_dbfs: -15.5,
                tx_rms_dbfs: -120.0,
                bins,
            },
            0.35,
        );
        if r == 205 {
            st.waterfall.push_tag(WaterfallTag {
                t_start_us: 1,
                t_end_us: 2,
                carrier_hz: 1500.0,
                bw_hz: 2600.0,
                snr_db: 19.4,
                gear_idx: GearId::G4 as u8,
                tag_flags: tag_flags::CRC_OK | tag_flags::TO_US,
                callsign: "W7AW".into(),
                label: "G4 +19dB".into(),
            });
        }
        if r == 248 {
            st.waterfall.push_tag(WaterfallTag {
                t_start_us: 1,
                t_end_us: 2,
                carrier_hz: 600.0,
                bw_hz: 450.0,
                snr_db: 14.2,
                gear_idx: GearId::N2 as u8,
                tag_flags: tag_flags::CRC_OK | tag_flags::NARROW,
                callsign: "K7POTA".into(),
                label: "N2 +14dB".into(),
            });
        }
        if r == 266 {
            st.waterfall.push_tag(WaterfallTag {
                t_start_us: 1,
                t_end_us: 2,
                carrier_hz: 1700.0,
                bw_hz: 450.0,
                snr_db: 8.6,
                gear_idx: GearId::G0 as u8,
                tag_flags: tag_flags::CRC_OK | tag_flags::NARROW | tag_flags::BEACON,
                callsign: "N7SOTA".into(),
                label: "G0 +9dB DN06".into(),
            });
        }
    }
    st.waterfall.measured_fps = 120.0;

    // Seed crisp 16-APSK (4+12 concentric rings) equalized constellation
    let mut pts = Vec::with_capacity(288);
    let inner_r = 0.52_f32;
    let outer_r = 1.12_f32;
    for k in 0..288 {
        let (ang, rad) = if k % 4 == 0 {
            let idx = (k / 4) % 4;
            ((idx as f32) * std::f32::consts::FRAC_PI_2 + std::f32::consts::FRAC_PI_4, inner_r)
        } else {
            let idx = k % 12;
            ((idx as f32) * (std::f32::consts::TAU / 12.0), outer_r)
        };
        let n_i = (next_u() + next_u() - 1.0) * 0.055;
        let n_q = (next_u() + next_u() - 1.0) * 0.055;
        pts.push((
            f32_to_q12(rad * ang.cos() + n_i),
            f32_to_q12(rad * ang.sin() + n_q),
        ));
    }
    st.waterfall.push_constellation(ConstellationFrame {
        ts_us: 2_330_000,
        gear_idx: GearId::G4 as u8,
        rv: 0,
        carrier_hz: 1500.0,
        snr_db: 19.4,
        evm_db: -27.2,
        pts,
    });

    // Seed Chat history
    st.push_chat("SYSTEM", "Link state -> CONNECTED (peer: W7AW)", false, true);
    st.push_chat("NT7S-1", "GM from Amity OR! Signal is solid +19 dB here on 20m.", true, false);
    if let Some(m) = st.chat.back_mut() {
        m.rf_freq_hz = Some(14_116_500.0);
    }
    st.push_chat("W7AW", "Solid copy in Seattle! ACM stepped straight up to G4 (5400 bps).", false, false);
    if let Some(m) = st.chat.back_mut() {
        m.rf_freq_hz = Some(14_116_500.0);
    }
    st.push_chat("FILE", "Received 'wx_chart_pnw.png' (SHA-256 PASS)", false, true);
    st.push_chat("NT7S-1", "Got the weather chart cleanly, sending field report now.", true, false);
    if let Some(m) = st.chat.back_mut() {
        m.rf_freq_hz = Some(14_116_500.0);
    }

    // Seed File Transfers (1 completed RX + 1 active TX)
    let now = Utc::now();
    st.transfers.push(FileTransferItem {
        id: 1,
        dir: TransferDir::Incoming,
        name: "wx_chart_pnw.png".into(),
        peer: "W7AW".into(),
        size: 18_420,
        bytes_done: 18_420,
        sha256: "9686ed8dd5bfd7fb1f0735a43bfb9fcb5b7b511e7c3e6731ba116e84dce1c4ba".into(),
        sha_ok: Some(true),
        path: Some("/home/jason/.local/share/open-hf-2800/inbox/wx_chart_pnw.png".into()),
        done: true,
        error: None,
        started_utc: now - Duration::seconds(275),
        completed_utc: Some(now - Duration::seconds(240)),
    });
    st.transfers.push(FileTransferItem {
        id: 2,
        dir: TransferDir::Outgoing,
        name: "field_report.pdf".into(),
        peer: "W7AW".into(),
        size: 24_800,
        bytes_done: 16_864,
        sha256: "4e1243bd22c66e76c2ba9eddc1f91394e57f9f83".into(),
        sha_ok: None,
        path: Some("/home/jason/Documents/field_report.pdf".into()),
        done: false,
        error: None,
        started_utc: now - Duration::seconds(42),
        completed_utc: None,
    });

    // Seed Heard Stations + 4-Slot Activity Feed + ADIF Log
    for (call, age_s, snr, evm, slot, gear, grid, caps, kind) in [
        ("W7AW", 4, 19.4, -27.2, 1500.0, "G4", "CN87", vec!["WIDE", "WINLINK"], "DATA"),
        ("K7POTA", 18, 14.2, -23.1, 600.0, "N2", "CN85", vec!["POTA", "QRP"], "DGRAM"),
        ("N7SOTA", 37, 8.6, -18.4, 1700.0, "G0", "DN06", vec!["SOTA", "QRP"], "BEACON"),
        ("VE7DX", 64, 11.8, -21.0, 2250.0, "N3", "CN89", vec!["WIDE"], "DGRAM"),
    ] {
        st.heard.insert(
            call.into(),
            HeardEntry {
                callsign: call.into(),
                last_seen: now - Duration::seconds(age_s),
                snr_db: snr,
                evm_db: evm,
                carrier_hz: slot,
                rf_freq_hz: Some(14_115_000.0),
                gear: gear.into(),
                grid: grid.into(),
                caps: caps.into_iter().map(String::from).collect(),
                last_kind: kind.into(),
                rx_count: 3,
            },
        );
    }

    for (age_s, src, dst, slot, gear, snr, text, to_us) in [
        (52, "VE7DX", "CQ", 2250.0, "N3", 11.8, "CQ DE VE7DX CN89", false),
        (37, "N7SOTA", "BEACON", 1700.0, "G0", 8.6, "Beacon DN06 37 dBm SOTA,QRP", false),
        (18, "K7POTA", "CQ", 600.0, "N2", 14.2, "CQ POTA US-3182 DE K7POTA CN85", false),
        (7, "K7POTA", "NT7S-1", 600.0, "N2", 14.8, "NT7S-1 DE K7POTA +12 CN85", true),
    ] {
        st.qso_feed.push_back(QsoFeedItem {
            utc: now - Duration::seconds(age_s),
            src: src.into(),
            dst: dst.into(),
            carrier_hz: slot,
            rf_freq_hz: Some(14_145_000.0 + slot as f64),
            gear: gear.into(),
            snr_db: Some(snr),
            text: text.into(),
            addressed_to_us: to_us,
        });
    }

    st.qso_log.push(QsoLogEntry {
        call: "K7POTA".into(),
        utc: now - Duration::seconds(12),
        freq_hz: Some(14_115_000.0),
        submode: "OHF500".into(),
        rst_sent: "+14".into(),
        rst_rcvd: "+12".into(),
        gridsquare: "CN85".into(),
        comment: "POTA US-3182".into(),
        my_call: "NT7S".into(),
        my_grid: "CN85".into(),
        my_sig: "POTA".into(),
        my_sig_info: "US-3182".into(),
        sig: String::new(),
        sig_info: String::new(),
    });

    // Seed Roundtable #TALKGROUP feed (including a 1-hop skip-zone relayed message)
    for (age_s, group, orig, via, hop, seq, gear, snr, outgoing, text) in [
        (
            95,
            "#PNWNET",
            "W7AW",
            None,
            0,
            101,
            "G2",
            Some(18.6),
            false,
            "PNW Roundtable open on 14.115 MHz — check-ins welcome!",
        ),
        (
            72,
            "#PNWNET",
            "NT7S-1",
            None,
            0,
            102,
            "G2",
            None,
            true,
            "NT7S-1 checking in from Amity OR (CN85kc), 1-hop relay enabled.",
        ),
        (
            44,
            "#PNWNET",
            "K7BOI",
            Some("W7AW"),
            1,
            103,
            "G2",
            Some(16.8),
            false,
            "K7BOI in Boise ID — skip zone to OR, thanks W7AW for the 1-hop relay!",
        ),
        (
            18,
            "#ARES",
            "K7ARES",
            None,
            0,
            104,
            "G2",
            Some(13.4),
            false,
            "Sending ICS-213 Yamhill County WX advisory bulletin now; request fills if needed.",
        ),
    ] {
        st.talkgroup_feed.push_back(TalkgroupMessage {
            ts: now - Duration::seconds(age_s),
            group: group.into(),
            orig: orig.into(),
            via: via.map(String::from),
            hop,
            seq,
            gear: gear.into(),
            snr_db: snr,
            outgoing,
            text: text.into(),
        });
    }

    // Seed FLAMP-style Multicast Bulletins (1 complete SHA-256 PASS + 1 in-progress awaiting fills)
    st.bulletins.push(BulletinItem {
        bid: 1,
        orig: "W7AW".into(),
        dst: "#PNWNET".into(),
        title: "PNW Net Schedule & Frequencies".into(),
        outgoing: false,
        phase: "complete".into(),
        total_blocks: 3,
        received_blocks: 3,
        missing_blocks: vec![],
        want_header: false,
        total_bytes: 1_420,
        sha256_hex: Some("8a4d2c91f0b17e6a3d551109e8f2c4a6b90123456789abcdef0123456789abcd".into()),
        sha_ok: Some(true),
        saved_path: Some("/home/jason/.local/share/open-hf-2800/inbox/bulletin_W7AW_1_pnw_schedule.txt".into()),
        preview_text: Some("PNW Net meets Tue/Thu 0300Z on 7.088 MHz (40m) & 14.115 MHz (20m).".into()),
        pending_fill_requesters: vec![],
        pending_fill_blocks: vec![],
        snr_db: Some(18.9),
        error: None,
        updated_at: now - Duration::seconds(80),
    });
    st.bulletins.push(BulletinItem {
        bid: 2,
        orig: "K7ARES".into(),
        dst: "#ARES".into(),
        title: "ICS-213 Yamhill County WX Advisory".into(),
        outgoing: false,
        phase: "receiving".into(),
        total_blocks: 6,
        received_blocks: 4,
        missing_blocks: vec![2, 5],
        want_header: false,
        total_bytes: 2_840,
        sha256_hex: None,
        sha_ok: None,
        saved_path: None,
        preview_text: None,
        pending_fill_requesters: vec!["VE7DX".into()],
        pending_fill_blocks: vec![2],
        snr_db: Some(13.4),
        error: None,
        updated_at: now - Duration::seconds(14),
    });

    // Seed Deep-SNR (OHFD30/60/120) zoomed slow waterfall + decoded packets
    let ohfd_min_hz = OHFD_DEFAULT_CENTER_HZ - 0.5 * OHFD_SUBBAND_BW_HZ;
    let ohfd_hz_per_bin = OHFD_SUBBAND_BW_HZ / (OHFD_WF_BINS as f32);
    for r in 0..96u64 {
        let mut bins = vec![0u8; OHFD_WF_BINS];
        for (i, b) in bins.iter_mut().enumerate() {
            let hz = ohfd_min_hz + (i as f32) * ohfd_hz_per_bin;
            let mut db = -74.0 + (next_u() - 0.5) * 6.5;
            // Track 1: VE7DX OHFD30 short-text near 2542.4 Hz (rows 55..85)
            if (55..=85).contains(&r) {
                let hop = ((r * 7 + 3) % 4) as f32 * 4.0 - 6.0;
                let d = (hz - (2542.4 + hop)).abs();
                if d < 3.5 {
                    db = db.max(-44.0 - d * 4.5 + (next_u() - 0.5) * 3.0);
                }
            }
            // Track 2: K7POTA OHFD60 weather near 2578.6 Hz (rows 20..80)
            if (20..=80).contains(&r) {
                let hop = ((r * 5 + 1) % 4) as f32 * 2.5 - 3.75;
                let d = (hz - (2578.6 + hop)).abs();
                if d < 2.8 {
                    db = db.max(-52.0 - d * 5.0 + (next_u() - 0.5) * 3.0);
                }
            }
            // Track 3: OK1HRA OHFD120 DX beacon near 2621.2 Hz (rows 6..94)
            if (6..=94).contains(&r) {
                let hop = ((r * 3 + 2) % 4) as f32 * 1.6 - 2.4;
                let d = (hz - (2621.2 + hop)).abs();
                if d < 2.4 {
                    db = db.max(-56.5 - d * 5.5 + (next_u() - 0.5) * 2.5);
                }
            }
            // Track 4: W7AW-11 OHFD30 balloon telemetry near 2658.0 Hz (rows 62..92)
            if (62..=92).contains(&r) {
                let hop = ((r * 11) % 4) as f32 * 4.0 - 6.0;
                let d = (hz - (2658.0 + hop)).abs();
                if d < 3.5 {
                    db = db.max(-47.0 - d * 4.5 + (next_u() - 0.5) * 3.0);
                }
            }
            *b = dbfs_to_u8(db);
        }
        st.ohfd_waterfall
            .push_row(OHFD_DEFAULT_CENTER_HZ, OHFD_SUBBAND_BW_HZ, 1.0, &bins);
        if r == 78 {
            st.ohfd_waterfall
                .push_tag(2578.6, 12.0, "K7POTA -22.7dB".into());
        }
        if r == 84 {
            st.ohfd_waterfall
                .push_tag(2542.4, 16.0, "VE7DX -15.2dB".into());
        }
        if r == 90 {
            st.ohfd_waterfall
                .push_tag(2658.0, 16.0, "W7AW-11 -18.4dB".into());
        }
        if r == 93 {
            st.ohfd_waterfall
                .push_tag(2621.2, 8.0, "OK1HRA -26.1dB".into());
        }
    }

    for (age_s, tier, call, grid, pwr, seq, schema, payload, hz, snr, drift, stage) in [
        (
            240,
            "OHFD30",
            "VE7DX",
            Some("CN89"),
            Some(20),
            12,
            1,
            ohf_app::serde_json::from_str(r#"{"kind": "short_text", "text": "QRP 100MW DIPOLE"}"#).unwrap(),
            2542.4,
            -15.2,
            0.04,
            "S1",
        ),
        (
            165,
            "OHFD60",
            "K7POTA",
            Some("CN85"),
            Some(23),
            7,
            3,
            ohf_app::serde_json::from_str(r#"{"kind": "weather", "temp_c": 9, "pressure_hpa": 1016, "humidity_pct": 74}"#).unwrap(),
            2578.6,
            -22.7,
            -0.06,
            "S2",
        ),
        (
            75,
            "OHFD30",
            "W7AW-11",
            Some("CN87"),
            Some(10),
            19,
            2,
            ohf_app::serde_json::from_str(r#"{"kind": "balloon", "altitude_m": 12400, "temp_c": -42, "voltage_mv": 4120}"#).unwrap(),
            2658.0,
            -18.4,
            0.12,
            "S1",
        ),
        (
            22,
            "OHFD120",
            "OK1HRA",
            Some("JO70"),
            Some(30),
            4,
            0,
            ohf_app::serde_json::from_str(r#"{"kind": "beacon", "tag": "IONOSPOTTER"}"#).unwrap(),
            2621.2,
            -26.1,
            -0.02,
            "S3",
        ),
    ] {
        st.ohfd_rx_log.push_back(OhfdRxRecord {
            ts_utc: (now - Duration::seconds(age_s))
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string(),
            tier: tier.into(),
            full_callsign: call.into(),
            grid: grid.map(String::from),
            power_dbm: pwr,
            seq,
            schema,
            payload,
            carrier_hz: hz,
            rf_freq_hz: Some(14_117_000.0 + hz as f64),
            snr_2500_db: snr,
            drift_hz_per_min: drift,
            decoder_stage: stage.into(),
            raw_hex: "a4f1092c88e0b317".into(),
        });
    }

    for (tx_id, age_s, state, tier, pwr, bk, seq, payload, tone0, dial, dur, src, reason) in [
        (
            1u64,
            420i64,
            "sent",
            "OHFD30",
            Some(30i8),
            10.0f32,
            0u8,
            ohf_app::serde_json::from_str::<ohf_app::serde_json::Value>(
                r#"{"kind": "beacon", "caps": 0, "tag": "POTA"}"#,
            )
            .unwrap(),
            2584.2f32,
            14_085_000.0f64,
            27.5f32,
            Some("Repeat"),
            None,
        ),
        (
            2,
            180,
            "sent",
            "OHFD60",
            Some(30),
            10.0,
            1,
            ohf_app::serde_json::from_str::<ohf_app::serde_json::Value>(
                r#"{"kind": "short_text", "category": 0, "text": "TEST"}"#,
            )
            .unwrap(),
            2612.8,
            10_145_000.0,
            55.0,
            Some("Hop"),
            None,
        ),
    ] {
        let started = now - Duration::seconds(age_s);
        let finished = started + Duration::seconds(dur.round() as i64);
        st.ohfd_tx_log.push_back(OhfdTxRecord {
            conn_epoch: 0,
            tx_id,
            state: state.into(),
            ts_utc: started.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            completed_utc: Some(finished.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
            tier: tier.into(),
            full_callsign: "NT7S-1".into(),
            grid: Some("CN85kc".into()),
            power_dbm: pwr,
            tx_backoff_db: bk,
            seq,
            schema: if payload.get("kind").and_then(|v| v.as_str()) == Some("short_text") {
                4
            } else {
                0
            },
            payload,
            tone0_hz: tone0,
            dial_freq_hz: Some(dial),
            rf_freq_hz: Some(dial + tone0 as f64),
            duration_sec: dur,
            reason,
            source: src.map(String::from),
        });
    }

    // Seed Band Advisor with live NOAA-style solar indices and a genuine CN85kc -> EM12 report
    let advisor_utc = Utc.with_ymd_and_hms(2026, 12, 23, 19, 30, 0).unwrap();
    let solar = SolarIndices {
        sfi: 158.0,
        kp: 2.0,
        a_index: 8,
        source: SolarSource::NoaaLive,
        updated_utc: Some(advisor_utc),
    };
    st.solar_indices = solar.clone();
    if let Some(profile) = builtin_profile("us-fcc") {
        if let Ok(target) = resolve_target("EM12", &st.config.grid, &st.heard, &st.ohfd_rx_log) {
            let live_spots = vec![
                SpotObservation {
                    band: "20m".into(),
                    callsign: "W5KUB".into(),
                    grid: Some("EM12".into()),
                    snr_2500_db: 14.2,
                    age_min: 4.0,
                    is_ohfd: false,
                },
                SpotObservation {
                    band: "17m".into(),
                    callsign: "N5TX".into(),
                    grid: Some("EM13".into()),
                    snr_2500_db: 9.8,
                    age_min: 7.0,
                    is_ohfd: false,
                },
                SpotObservation {
                    band: "40m".into(),
                    callsign: "K5PO".into(),
                    grid: Some("EM12".into()),
                    snr_2500_db: -4.5,
                    age_min: 11.0,
                    is_ohfd: true,
                },
            ];
            st.band_advisor_report = Some(advise_bands(
                &profile,
                &st.config.grid,
                target,
                advisor_utc,
                &solar,
                50.0,
                false,
                &live_spots,
            ));
        }
    }
}
