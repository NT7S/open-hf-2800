//! Main operator GUI layout: Top RF/Link HUD, Chat & Files, Rapid QSO (4-Slot), Winlink Bridge & Setup Wizard.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chrono::Utc;
use eframe::egui::{self, Color32, RichText};
use ohf_app::{
    build_github_issue_url, build_mailto_url, detect_install_kind, ensure_qsl_templates_seeded,
    export_diagnostics_bundle, format_plain_summary, format_rapid_qso_cq, format_rf_freq_mhz,
    sync_auto_cq_text,
    freq_to_band, import_qsl_template, list_qsl_templates, parse_qsy_input_for_profile,
    render_qsl_for_state, AppController, ConnectionState, DaemonMode, DiagnosticReportInput,
    ExportedBundle, FeatureSupport, FrontendParity, ProfileSyncState, PttKind, QslTemplateEntry,
    QsoLogEntry, ReportKind, TransferDir, UiFeature, UpdateState, AGENT_INSTRUCTIONS_FILENAME,
    CURRENT_VERSION, DEFAULT_RAPID_QSO_CQ, DEFAULT_REPORT_EMAIL, DEFAULT_TEMPLATE_FILENAME,
    GITHUB_RELEASES_PAGE,
};
use ohf_proto::{
    state_flags, AdvisoryKind, BandplanError, BandplanProfile, CalibrateMode, CallingMode,
    CallingPreset, ProfileSource, StreamId, DEFAULT_NARROW_SLOTS_HZ, USB_CARRIER_HZ,
};

use crate::deep_snr_tab::{show_deep_snr_tab, DeepSnrTabState};
use crate::rf_deck::show_rf_deck;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTab {
    ChatFiles,
    RapidQso,
    Roundtable,
    DeepSnr,
    BandAdvisor,
    Winlink,
    Setup,
}

#[derive(Debug, Clone)]
enum ProfileImportOutcome {
    Imported(String),
    ConfirmOverwrite { id: String, src: PathBuf },
    Error(String),
}

pub struct OhfGuiApp {
    ctrl: Arc<AppController>,
    tab: ActiveTab,
    capture_dir: Option<PathBuf>,
    capture_step: usize,
    capture_wait_frames: usize,
    capture_requested: bool,
    capture_shot: Arc<Mutex<Option<Arc<egui::ColorImage>>>>,
    // Chat & Files form state
    connect_peer_input: String,
    was_connected: bool,
    connect_gear: String,
    last_wide_connect_gear: String,
    last_narrow_only: bool,
    chat_input: String,
    cq_input: String,
    /// Last auto-expanded `rapid_qso_cq` value placed in `cq_input`, so updating callsign/grid in
    /// the First-Run Wizard or Setup (or editing Tab 2 `CQ Msg:`) refreshes `cq_input` unless the
    /// operator manually typed custom text into Tab 1.
    cq_input_auto: String,
    rapid_cq_dirty: bool,
    auto_cq_interval_sec: u32,
    auto_cq_timeout_min: u32,
    auto_cq_stop_on_reply: bool,
    file_path_input: String,
    // QSL Card Studio modal state
    show_qsl_modal: bool,
    qsl_templates: Vec<QslTemplateEntry>,
    qsl_selected_template: String,
    qsl_peer_override: String,
    qsl_feedback_msg: Option<String>,
    qsl_import_result: Arc<Mutex<Option<Result<QslTemplateEntry, String>>>>,
    // QSO form state
    qso_call: String,
    qso_grid: String,
    qso_their_sig: String,
    qso_their_sig_info: String,
    qso_rst_sent: String,
    qso_rst_rcvd: String,
    qso_comment: String,
    qso_custom_msg: String,
    pota_ref_dirty: bool,
    pota_spot_confirm_until: Option<std::time::Instant>,
    selected_heard: Option<String>,
    // Roundtable & FLAMP Bulletin form state
    tg_join_input: String,
    tg_active_target: String,
    tg_msg_input: String,
    bul_dst_input: String,
    bul_title_input: String,
    bul_body_input: String,
    bul_file_input: String,
    bul_compress: bool,
    // Frequency entry
    freq_mhz_input: String,
    show_logs_drawer: bool,
    show_report_modal: bool,
    show_update_modal: bool,
    // Bandplan Profile Duplicate & Customize modal state
    show_profile_modal: bool,
    profile_edit_draft: Option<BandplanProfile>,
    profile_edit_id: String,
    profile_edit_name: String,
    profile_edit_new_band: String,
    profile_edit_new_label: String,
    profile_edit_new_mhz: String,
    profile_edit_new_narrow: bool,
    profile_edit_new_note: String,
    profile_edit_feedback: Option<String>,
    profile_import_result: Arc<Mutex<Option<ProfileImportOutcome>>>,
    pending_profile_overwrite: Option<(String, PathBuf)>,
    /// Per-tab: was anything pending (or TX Hold on) last frame? Used to pop the TX queue panel open once.
    txq_was_active: std::collections::HashMap<String, bool>,
    report_input: DiagnosticReportInput,
    last_exported_bundle: Option<ExportedBundle>,
    report_feedback_msg: Option<String>,
    deck_height: f32,
    // Setup: "Auto-expire pending TX (seconds)" text and its validation message (None = valid).
    tx_expire_input: String,
    tx_expire_err: Option<String>,
    // Setup: "Auto-Join Talkgroups" comma-separated list and validation message (None = valid).
    default_talkgroups_input: String,
    default_talkgroups_err: Option<String>,
    // Setup & session: Coordinated CAT QSY inputs, antenna whitelist, and cross-band confirm modal.
    qsy_peer_input: String,
    qsy_peer_narrow: bool,
    /// Outgoing QSY awaiting the operator's confirm (cross-band or bandplan advisory).
    qsy_confirm_modal: Option<ohf_app::PendingQsyConfirm>,
    /// Setup changed the QSY auto-accept policy; pushed live once the state lock is released.
    pending_qsy_cfg_push: Option<(Option<bool>, Option<Vec<String>>)>,
    qsy_auto_bands_input: String,
    qsy_auto_bands_err: Option<String>,
    // Setup & Deep-SNR tab: OHFD30/60/120 center frequency input, deferred live actions & tab state.
    ohfd_center_input: String,
    ohfd_center_err: Option<String>,
    pending_ohfd_cfg_push: Option<(Option<bool>, Option<f32>)>,
    deep_snr_tab: DeepSnrTabState,
    // Band Advisor tab state (strictly advisory; never auto-keys or auto-QSYs)
    advisor_query: String,
    advisor_sfi_input: String,
    advisor_kp_input: String,
    advisor_solar_err: Option<String>,
    advisor_last_solar_sync: Option<chrono::DateTime<chrono::Utc>>,
    // Setup: opt-in iGate / reporting fan-out port validation state.
    aprs_port_input: String,
    aprs_port_err: Option<String>,
    // Setup Step 4: live/momentary TX calibration & real-time Digital TX Gain streaming.
    cal_mode: CalibrateMode,
    cal_hold_active: bool,
    cal_started_at: Option<std::time::Instant>,
    last_live_tx_gain: Option<f32>,
    last_live_tx_gain_at: std::time::Instant,
    // Optional opt-in render-rate telemetry (`OHF_GUI_LOG_STATS=1`) for CI resource-budget checks.
    log_render_stats: bool,
    stats_window_start: std::time::Instant,
    stats_window_frames: u64,
    // Live ACDS Responder Nodes directory cache (`https://ohf2800.org/api/v1/nodes`)
    live_nodes: Arc<Mutex<ohf_app::LiveNodesSnapshot>>,
    live_nodes_loading: Arc<AtomicBool>,
    live_nodes_fetched_at: Option<std::time::Instant>,
    live_nodes_last_url: String,
}

/// fix11: does the Setup "Auto-expire pending TX" value differ from what the running daemon reports?
/// `running` is `None` when there is no status yet; then nothing is flagged.
fn expire_setting_differs(shown: Option<f32>, running: Option<Option<f32>>) -> bool {
    match running {
        None => false,
        Some(run) => match (shown, run) {
            (None, None) => false,
            (Some(a), Some(b)) => (a - b).abs() > 0.05,
            _ => true,
        },
    }
}

impl OhfGuiApp {
    pub fn new(ctrl: Arc<AppController>, capture_dir: Option<PathBuf>) -> Self {
        let is_capture = capture_dir.is_some();
        let (
            first_run,
            should_auto_start,
            freq_mhz,
            acq_iv,
            acq_to,
            acq_stop,
            qsl_sel,
            qsl_dir,
            auto_check_updates,
            tx_expire_text,
            default_tg_text,
            auto_bands_text,
            ohfd_center_text,
            aprs_port_text,
            narrow_only_init,
            cq_text_init,
            app_solar_sync,
        ) = {
            let st = ctrl.state.lock().unwrap();
            (
                !st.config.first_run_complete,
                st.config.should_auto_start_modem(),
                format!("{:.3}", st.config.manual_freq_hz / 1e6),
                st.config.auto_cq_interval_sec,
                st.config.auto_cq_timeout_min,
                st.config.auto_cq_stop_on_reply,
                st.config.qsl_selected_template.clone(),
                PathBuf::from(&st.config.qsl_templates_dir),
                st.config.auto_check_updates,
                ohf_app::config::format_tx_expire_input(st.config.effective_tx_expire_sec()),
                ohf_app::config::format_default_talkgroups(&st.config.default_talkgroups),
                ohf_app::config::format_auto_bands(&st.config.qsy_auto_bands),
                format!("{:.0}", st.config.ohfd_center_hz),
                st.config.aprs_port.to_string(),
                st.config.narrow_only,
                // Same expanded `rapid_qso_cq` text the TUI `/cq` and `/autocq` send by default.
                format_rapid_qso_cq(
                    &st.config.rapid_qso_cq,
                    &st.config.callsign,
                    &st.config.grid,
                ),
                st.solar_indices.updated_utc,
            )
        };
        let _ = ensure_qsl_templates_seeded(&qsl_dir);
        let qsl_templates = list_qsl_templates(&qsl_dir);
        let qsl_selected = if qsl_templates.iter().any(|t| t.filename == qsl_sel) {
            qsl_sel
        } else {
            qsl_templates
                .first()
                .map(|t| t.filename.clone())
                .unwrap_or_else(|| DEFAULT_TEMPLATE_FILENAME.to_owned())
        };
        let app = Self {
            ctrl,
            tab: if first_run && !is_capture {
                ActiveTab::Setup
            } else {
                ActiveTab::ChatFiles
            },
            capture_dir,
            capture_step: 0,
            capture_wait_frames: 4,
            capture_requested: false,
            capture_shot: Arc::new(Mutex::new(None)),
            connect_peer_input: if is_capture { "W7AW".into() } else { String::new() },
            was_connected: is_capture,
            connect_gear: if narrow_only_init { "N1".into() } else { "G2".into() },
            last_wide_connect_gear: "G2".into(),
            last_narrow_only: narrow_only_init,
            chat_input: String::new(),
            cq_input: cq_text_init.clone(),
            cq_input_auto: cq_text_init,
            rapid_cq_dirty: false,
            auto_cq_interval_sec: acq_iv,
            auto_cq_timeout_min: acq_to,
            auto_cq_stop_on_reply: acq_stop,
            file_path_input: String::new(),
            show_qsl_modal: false,
            qsl_templates,
            qsl_selected_template: qsl_selected,
            qsl_peer_override: String::new(),
            qsl_feedback_msg: None,
            qsl_import_result: Arc::new(Mutex::new(None)),
            qso_call: if is_capture { "K7POTA".into() } else { String::new() },
            qso_grid: if is_capture { "CN85".into() } else { String::new() },
            qso_their_sig: if is_capture { "POTA".into() } else { String::new() },
            qso_their_sig_info: if is_capture { "US-3182".into() } else { String::new() },
            qso_rst_sent: if is_capture { "+14".into() } else { "+10".into() },
            qso_rst_rcvd: if is_capture { "+12".into() } else { "+10".into() },
            qso_comment: if is_capture { "POTA US-3182".into() } else { String::new() },
            qso_custom_msg: String::new(),
            pota_ref_dirty: false,
            pota_spot_confirm_until: None,
            selected_heard: if is_capture { Some("K7POTA".into()) } else { None },
            tg_join_input: String::new(),
            tg_active_target: "#PNWNET".into(),
            tg_msg_input: String::new(),
            bul_dst_input: "#PNWNET".into(),
            bul_title_input: "bulletin.txt".into(),
            bul_body_input: String::new(),
            bul_file_input: String::new(),
            bul_compress: true,
            freq_mhz_input: freq_mhz,
            show_logs_drawer: false,
            show_report_modal: false,
            show_update_modal: false,
            show_profile_modal: false,
            profile_edit_draft: None,
            profile_edit_id: String::new(),
            profile_edit_name: String::new(),
            profile_edit_new_band: "80m".into(),
            profile_edit_new_label: String::new(),
            profile_edit_new_mhz: String::new(),
            profile_edit_new_narrow: false,
            profile_edit_new_note: String::new(),
            profile_edit_feedback: None,
            profile_import_result: Arc::new(Mutex::new(None)),
            pending_profile_overwrite: None,
            txq_was_active: Default::default(),
            report_input: DiagnosticReportInput::default(),
            last_exported_bundle: None,
            report_feedback_msg: None,
            deck_height: 270.0,
            tx_expire_input: tx_expire_text,
            tx_expire_err: None,
            default_talkgroups_input: default_tg_text,
            default_talkgroups_err: None,
            qsy_peer_input: "+5".into(),
            qsy_peer_narrow: false,
            qsy_confirm_modal: None,
            pending_qsy_cfg_push: None,
            qsy_auto_bands_input: auto_bands_text,
            qsy_auto_bands_err: None,
            ohfd_center_input: ohfd_center_text,
            ohfd_center_err: None,
            pending_ohfd_cfg_push: None,
            deep_snr_tab: DeepSnrTabState::default(),
            advisor_query: if is_capture { "EM12".into() } else { String::new() },
            advisor_sfi_input: if is_capture { "158".into() } else { "145".into() },
            advisor_kp_input: "2.0".into(),
            advisor_solar_err: None,
            advisor_last_solar_sync: if is_capture {
                app_solar_sync
            } else {
                None
            },
            aprs_port_input: aprs_port_text,
            aprs_port_err: None,
            cal_mode: CalibrateMode::BurstG4,
            cal_hold_active: false,
            cal_started_at: None,
            last_live_tx_gain: None,
            last_live_tx_gain_at: std::time::Instant::now(),
            log_render_stats: std::env::var_os("OHF_GUI_LOG_STATS").is_some(),
            stats_window_start: std::time::Instant::now(),
            stats_window_frames: 0,
            live_nodes: Arc::new(Mutex::new(ohf_app::LiveNodesSnapshot::default())),
            live_nodes_loading: Arc::new(AtomicBool::new(false)),
            live_nodes_fetched_at: None,
            live_nodes_last_url: String::new(),
        };
        if !is_capture {
            // Always populate local audio & serial device lists immediately on startup,
            // and auto-start/connect if setup already completed.
            app.ctrl.refresh_devices();
            if auto_check_updates {
                app.ctrl.check_for_updates(false);
            }
            if should_auto_start {
                let c = Arc::clone(&app.ctrl);
                std::thread::spawn(move || c.start_or_connect());
            }
        }
        app
    }

    fn trigger_live_nodes_refresh(&mut self, force: bool, ctx: &egui::Context) {
        let base_url = {
            let st = self.ctrl.state.lock().unwrap();
            let u = st.config.responder_nodes_url.trim().to_owned();
            if u.is_empty() {
                ohf_app::DEFAULT_LIVE_NODES_URL.to_owned()
            } else {
                u
            }
        };
        let url_changed = self.live_nodes_last_url != base_url;
        let had_error = self.live_nodes.lock().unwrap().error.is_some();
        if !force && !url_changed && !had_error {
            if let Some(prev) = self.live_nodes_fetched_at {
                if prev.elapsed() < std::time::Duration::from_secs(30) {
                    return;
                }
            }
        }
        if self
            .live_nodes_loading
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        self.live_nodes_last_url = base_url.clone();
        self.live_nodes_fetched_at = Some(std::time::Instant::now());
        {
            let mut g = self.live_nodes.lock().unwrap();
            g.error = None;
            if url_changed {
                g.nodes.clear();
                g.online = 0;
                g.idle = 0;
                g.in_qso = 0;
                g.fetched_utc = None;
            }
        }
        let slot = Arc::clone(&self.live_nodes);
        let loading = Arc::clone(&self.live_nodes_loading);
        let ctx_c = ctx.clone();
        std::thread::spawn(move || {
            match ohf_app::fetch_live_nodes(&base_url) {
                Ok(snap) => {
                    *slot.lock().unwrap() = snap;
                }
                Err(err) => {
                    let mut g = slot.lock().unwrap();
                    g.nodes.clear();
                    g.online = 0;
                    g.idle = 0;
                    g.in_qso = 0;
                    g.fetched_utc = None;
                    g.error = Some(err);
                }
            }
            loading.store(false, Ordering::SeqCst);
            ctx_c.request_repaint();
        });
    }

    /// True when all Setup tab inputs pass validation (shared between Setup Save buttons and
    /// top-HUD Start/Retry so invalid Setup drafts are never persisted to `client.toml`).
    fn is_setup_valid(&self) -> bool {
        let (ml_telem_url_ok, ohfd_dir_web_url_ok, resp_nodes_url_ok, resp_sched_ok) = {
            let st = self.ctrl.state.lock().unwrap();
            let cfg = &st.config;
            let active_prof = &st.active_bandplan().profile;
            (
                cfg.ml_telemetry_url.trim().is_empty()
                    || ohf_app::config::is_valid_ml_telemetry_url(&cfg.ml_telemetry_url),
                !cfg.ohfd_directory_enabled
                    || cfg.ohfd_directory_web_url.trim().is_empty()
                    || ohf_app::config::is_valid_public_https_url(&cfg.ohfd_directory_web_url),
                !cfg.responder_enabled
                    || cfg.responder_nodes_url.trim().is_empty()
                    || ohf_app::config::is_valid_ml_telemetry_url(&cfg.responder_nodes_url),
                !cfg.responder_enabled
                    || ohf_app::validate_responder_schedule(
                        &cfg.responder_schedule,
                        active_prof,
                        cfg.narrow_only,
                    )
                    .is_ok(),
            )
        };
        self.tx_expire_err.is_none()
            && self.default_talkgroups_err.is_none()
            && self.qsy_auto_bands_err.is_none()
            && self.aprs_port_err.is_none()
            && ml_telem_url_ok
            && ohfd_dir_web_url_ok
            && resp_nodes_url_ok
            && resp_sched_ok
    }

    /// Persist `first_run_complete = true` from a HUD Start/Retry click only when Setup inputs
    /// pass validation and the station is ready (configured callsign or remote attach mode).
    fn maybe_mark_first_run_complete_and_save(&self) -> bool {
        if !self.is_setup_valid() {
            return false;
        }
        let mark_done = {
            let mut st = self.ctrl.state.lock().unwrap();
            if !st.config.first_run_complete && st.config.is_ready_to_mark_setup_complete() {
                st.config.first_run_complete = true;
                true
            } else {
                false
            }
        };
        if mark_done {
            self.ctrl.save_config();
        }
        mark_done
    }

    fn show_top_hud(&mut self, ui: &mut egui::Ui) {
        let (
            conn_state,
            link_status,
            wf_flags,
            wf_has_rows,
            callsign_cfg,
            narrow_only_cfg,
            profile_name,
            auto_cq,
            update_state,
            coaching,
            active_bandplan,
            gpu_is_software,
        ) = {
            let st = self.ctrl.state.lock().unwrap();
            (
                st.conn_state.clone(),
                st.link_status.clone(),
                st.waterfall.state_flags,
                st.waterfall.total_rows > 0,
                st.config.callsign.clone(),
                st.config.narrow_only,
                st.profile_name.clone(),
                st.auto_cq.clone(),
                st.update_state.clone(),
                st.coaching.snapshot(std::time::Instant::now()),
                st.active_bandplan().profile.clone(),
                st.gpu_is_software,
            )
        };
        let daemon_connected = matches!(conn_state, ConnectionState::Connected { .. });

        egui::Panel::top("top_hud").show(ui, |ui| {
            ui.add_space(2.0);
            // Row 1: Station identity, daemon state, CAT frequency & band presets (left, wrapping)
            // plus live UTC clock, Report, and Logs pinned right via `Sides::shrink_left` so
            // left and right controls never overlap even at 920 px with a profile badge.
            let mut show_logs_local = self.show_logs_drawer;
            let mut open_report_local = false;
            egui::Sides::new().shrink_left().show(
                ui,
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;

                        let call = link_status
                            .as_ref()
                            .map(|s| s.callsign.as_str())
                            .unwrap_or(callsign_cfg.as_str());
                        ui.label(
                            RichText::new("open-hf-2800")
                                .strong()
                                .size(14.0)
                                .color(Color32::from_rgb(80, 220, 245)),
                        );
                        if let Some(p) = &profile_name {
                            pill(
                                ui,
                                p,
                                Color32::from_rgb(56, 38, 78),
                                Color32::from_rgb(225, 195, 255),
                            );
                        }
                        pill(ui, call, Color32::from_rgb(35, 50, 72), Color32::WHITE);

                let lifecycle_busy = self.ctrl.is_lifecycle_busy();
                match &conn_state {
                    ConnectionState::Connected {
                        api_port,
                        telemetry_port,
                        managed,
                        ..
                    } => {
                        let lbl = if *managed {
                            format!("LOCAL :{api_port}/:{telemetry_port}")
                        } else {
                            format!("REMOTE :{api_port}")
                        };
                        pill(
                            ui,
                            &lbl,
                            Color32::from_rgb(20, 72, 46),
                            Color32::from_rgb(130, 250, 175),
                        );
                        let stop_lbl = if lifecycle_busy { "Stopping..." } else { "Stop" };
                        if ui
                            .add_enabled(!lifecycle_busy, egui::Button::new(stop_lbl).small())
                            .on_disabled_hover_text("Daemon start/stop transition is already in progress.")
                            .clicked()
                        {
                            let c = Arc::clone(&self.ctrl);
                            std::thread::spawn(move || c.stop_or_disconnect());
                        }
                    }
                    ConnectionState::Connecting => {
                        pill(
                            ui,
                            "STARTING...",
                            Color32::from_rgb(82, 65, 20),
                            Color32::from_rgb(255, 225, 110),
                        );
                    }
                    ConnectionState::Disconnected => {
                        pill(
                            ui,
                            if lifecycle_busy { "BUSY..." } else { "OFFLINE" },
                            Color32::from_rgb(60, 40, 40),
                            Color32::from_rgb(230, 160, 160),
                        );
                        if ui
                            .add_enabled(!lifecycle_busy, egui::Button::new("Start / Connect").small())
                            .on_disabled_hover_text("Daemon start/stop transition is already in progress.")
                            .clicked()
                        {
                            self.maybe_mark_first_run_complete_and_save();
                            let c = Arc::clone(&self.ctrl);
                            std::thread::spawn(move || c.start_or_connect());
                        }
                    }
                    ConnectionState::Error(msg) => {
                        pill(
                            ui,
                            "ERROR",
                            Color32::from_rgb(115, 28, 28),
                            Color32::from_rgb(255, 200, 200),
                        )
                        .on_hover_text(msg);
                        if ui
                            .add_enabled(!lifecycle_busy, egui::Button::new("Retry").small())
                            .on_disabled_hover_text("Daemon start/stop transition is already in progress.")
                            .clicked()
                        {
                            self.maybe_mark_first_run_complete_and_save();
                            let c = Arc::clone(&self.ctrl);
                            std::thread::spawn(move || c.start_or_connect());
                        }
                    }
                }

                ui.separator();

                if link_status.as_ref().is_some_and(|s| s.responder_enabled) {
                    pill(
                        ui,
                        "ACDS",
                        Color32::from_rgb(18, 92, 76),
                        Color32::from_rgb(175, 255, 225),
                    )
                    .on_hover_text(
                        "Interactive ACDS Responder (--responder) is active on this daemon",
                    );
                }

                let top_cat = link_status.as_ref().map(CatStatus::from);
                let cat_live = top_cat.as_ref().and_then(|c| c.live) == Some(true);
                let calibrating_tx = link_status.as_ref().map(|s| s.calibrating_tx).unwrap_or(false);
                if let Some((text, color)) = cat_problem(top_cat.as_ref()) {
                    let is_down = top_cat.as_ref().and_then(|c| c.live) == Some(false);
                    let pill_bg = if is_down {
                        Color32::from_rgb(135, 28, 28)
                    } else {
                        Color32::from_rgb(118, 68, 16)
                    };
                    let (cfg_ptt, cfg_kw_rts) = {
                        let st = self.ctrl.state.lock().unwrap();
                        (st.config.ptt_kind, st.config.kenwood_rts_high)
                    };
                    pill(ui, &text, pill_bg, color)
                        .on_hover_text(cat_problem_help(top_cat.as_ref(), cfg_ptt, cfg_kw_rts));
                } else if let Some(f) = link_status.as_ref().and_then(|s| s.dial_freq_hz) {
                    ui.label(
                        RichText::new(format!("{:.4} MHz", f / 1e6))
                            .monospace()
                            .strong()
                            .size(12.5)
                            .color(Color32::from_rgb(250, 215, 110)),
                    )
                    .on_hover_text(if cat_live {
                        "Live transceiver dial frequency via CAT"
                    } else {
                        "Manual dial frequency (no live CAT)"
                    });
                }

                let qsy_hint = if cat_live {
                    "Enter frequency in MHz (14.145), kHz (14145), Hz, or band (20m) and press Enter or QSY to tune via CAT"
                } else {
                    "Enter frequency in MHz (14.145), kHz (14145), Hz, or band (20m) and press Enter or QSY"
                };
                let resp = ui
                    .add_enabled(
                        !calibrating_tx,
                        egui::TextEdit::singleline(&mut self.freq_mhz_input)
                            .desired_width(68.0)
                            .hint_text("14.145"),
                    )
                    .on_hover_text(qsy_hint);
                let enter_pressed =
                    !calibrating_tx && resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let qsy_clicked = ui
                    .add_enabled(!calibrating_tx, egui::Button::new("QSY").small())
                    .on_hover_text(if cat_live {
                        "Tune transceiver via CAT"
                    } else {
                        "Set dial frequency"
                    })
                    .clicked();
                if enter_pressed || qsy_clicked {
                    if let Some((hz, preset_mode)) =
                        parse_qsy_input_for_profile(&self.freq_mhz_input, &active_bandplan)
                    {
                        self.freq_mhz_input = format!("{:.4}", hz / 1e6);
                        if let Some(m) = preset_mode {
                            self.ctrl.select_calling_preset(hz, m);
                        } else {
                            self.ctrl.set_freq_hz(hz);
                        }
                    } else {
                        self.ctrl.state.lock().unwrap().set_last_notice(
                            "Invalid QSY frequency — enter MHz (14.145), kHz (14145), Hz, or band (20m, 80m n).",
                        );
                    }
                }

                let cur_dial_hz = link_status.as_ref().and_then(|s| s.dial_freq_hz);
                let cur_preset_label = cur_dial_hz.and_then(|f| {
                    active_bandplan
                        .all_calling_presets()
                        .into_iter()
                        .find(|(_, p)| (p.dial_hz as f64 - f).abs() < 500.0)
                        .map(|(_, p)| ohf_app::calling_preset_short_label(&p.label, p.mode))
                });
                let cur_band = cur_preset_label.unwrap_or_else(|| {
                    cur_dial_hz
                        .map(freq_to_band)
                        .filter(|b| !b.is_empty())
                        .unwrap_or("Band")
                        .to_owned()
                });
                let auto_switch_mode = self.ctrl.state.lock().unwrap().config.auto_narrow_on_preset;
                let preset_tip = format!(
                    "Select a calling frequency preset for active profile: {} ({})",
                    active_bandplan.name, active_bandplan.id
                );
                if calibrating_tx {
                    ui.add_enabled(
                        false,
                        egui::Button::new(&cur_band).min_size(egui::vec2(80.0, 0.0)),
                    )
                    .on_hover_text(preset_tip);
                } else {
                    egui::ComboBox::from_id_salt("qsy_band_pick")
                        .width(96.0)
                        .selected_text(cur_band)
                        .show_ui(ui, |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "Profile: {} ({})",
                                    active_bandplan.name, active_bandplan.id
                                ))
                                .size(10.5)
                                .color(Color32::from_rgb(155, 190, 220)),
                            );
                            ui.separator();
                            for (_band_def, preset) in active_bandplan.all_calling_presets() {
                                let target_hz = preset.dial_hz as f64;
                                let mhz = target_hz / 1e6;
                                let selected = cur_dial_hz
                                    .map(|f| (f - target_hz).abs() < 500.0)
                                    .unwrap_or(false);
                                let short_label =
                                    ohf_app::calling_preset_short_label(&preset.label, preset.mode);
                                let mode_badge = if preset.acds {
                                    if preset.mode.is_narrow() {
                                        "ACDS Narrow".to_owned()
                                    } else {
                                        "ACDS Wide".to_owned()
                                    }
                                } else {
                                    ohf_app::calling_preset_mode_badge(
                                        preset.mode,
                                        active_bandplan.rules.wide_max_bw_hz,
                                    )
                                };
                                let badge_color = if preset.acds {
                                    if preset.mode.is_narrow() {
                                        Color32::from_rgb(165, 240, 175)
                                    } else {
                                        Color32::from_rgb(105, 235, 200)
                                    }
                                } else if preset.mode.is_narrow() {
                                    Color32::from_rgb(255, 205, 110)
                                } else {
                                    Color32::from_rgb(130, 205, 255)
                                };
                                let row_txt = if preset.note.is_empty() {
                                    format!("{short_label:<10}  {:>7.4} MHz  [{mode_badge:<11}]", mhz)
                                } else {
                                    format!(
                                        "{short_label:<10}  {:>7.4} MHz  [{mode_badge:<11}]  ({})",
                                        mhz, preset.note
                                    )
                                };
                                let mode_action = if !auto_switch_mode {
                                    ""
                                } else if preset.mode.is_narrow() {
                                    " · switches to 500 Hz Narrow+OHFD"
                                } else {
                                    " · switches to Wide"
                                };
                                let tip = if cat_live {
                                    format!(
                                        "QSY via CAT to {mhz:.4} MHz ({short_label} · {mode_badge}{mode_action})"
                                    )
                                } else {
                                    format!(
                                        "Set dial frequency to {mhz:.4} MHz ({short_label} · {mode_badge}{mode_action})"
                                    )
                                };
                                if ui
                                    .selectable_label(
                                        selected,
                                        RichText::new(row_txt)
                                            .monospace()
                                            .size(11.5)
                                            .color(badge_color),
                                    )
                                    .on_hover_text(tip)
                                    .clicked()
                                {
                                    self.freq_mhz_input = format!("{mhz:.4}");
                                    self.ctrl.select_calling_preset(target_hz, preset.mode);
                                }
                            }
                        })
                        .response
                        .on_hover_text(preset_tip);
                }
                    });
                },
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    // `egui::Sides` lays out the right closure right-to-left, so adding
                    // Logs -> Report -> UTC renders visually left-to-right as [UTC] [Report] [Logs].
                    ui.toggle_value(&mut show_logs_local, "Logs");
                    if ui
                        .small_button("Report")
                        .on_hover_text("Export diagnostics .zip or report a bug / enhancement")
                        .clicked()
                    {
                        open_report_local = true;
                    }
                    show_utc_clock_pill(ui, gpu_is_software, daemon_connected);
                },
            );
            self.show_logs_drawer = show_logs_local;
            if open_report_local {
                self.show_report_modal = true;
                self.report_feedback_msg = None;
            }

            ui.add_space(2.0);

            // Row 2: Live RF state, active link gear/bps, § 97.119 ID timer & tx_check badge.
            // Wraps so the right-hand badges (ID, TX CLEAN) never clip on 1024–1280 px windows.
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;

                let is_tx = (wf_flags & state_flags::PTT) != 0;
                let is_busy = if wf_has_rows {
                    (wf_flags & state_flags::BUSY) != 0
                } else {
                    link_status
                        .as_ref()
                        .map(|s| s.channel_busy)
                        .unwrap_or(false)
                };
                if is_tx {
                    pill(ui, "TX", Color32::from_rgb(175, 32, 32), Color32::WHITE);
                } else if is_busy {
                    pill(
                        ui,
                        "BUSY",
                        Color32::from_rgb(135, 92, 18),
                        Color32::from_rgb(255, 235, 150),
                    );
                } else {
                    pill(
                        ui,
                        "RX",
                        Color32::from_rgb(22, 68, 56),
                        Color32::from_rgb(130, 240, 200),
                    );
                }

                if let Some(st) = &link_status {
                    let mut ign = st.ignore_busy;
                    if ui
                        .add_enabled(!st.unattended, egui::Checkbox::new(&mut ign, "Override BUSY"))
                        .changed()
                    {
                        self.ctrl.set_ignore_busy(ign);
                    }

                    if st.tx_waiting_busy {
                        let held = st.tx_waiting_sec.map(|t| format!(" for {t:.0}s")).unwrap_or_default();
                        let desc = st.tx_waiting_desc.as_deref().unwrap_or("queued transmission");
                        pill(
                            ui,
                            &format!("TX waiting: channel busy{held}"),
                            Color32::from_rgb(120, 60, 10),
                            Color32::from_rgb(255, 220, 140),
                        )
                        .on_hover_text(format!(
                            "Listen-before-talk is holding: {desc}. Tick Override BUSY to send anyway \
                             (listen first). Details and detector levels are in the Logs pane ([BUSY] lines)."
                        ));
                        if !st.ignore_busy
                            && !st.unattended
                            && ui
                                .small_button("Send anyway (Override BUSY)")
                                .on_hover_text("Turns the modem's BUSY override on; listen before you transmit.")
                                .clicked()
                        {
                            self.ctrl.set_ignore_busy(true);
                        }
                    }

                    if st.nav_remaining_sec > 0.05 {
                        let nav_tip = match st.nav_source.as_deref() {
                            Some(src) if !src.is_empty() => format!(
                                "Virtual Carrier Sense (NAV) active from overheard third-party exchange ({src}). \
                                 Shared-channel datagrams defer automatically to avoid hidden-node collisions."
                            ),
                            _ => "Virtual Carrier Sense (NAV) active from overheard third-party burst.".into(),
                        };
                        pill(
                            ui,
                            &format!("NAV {:.1}s", st.nav_remaining_sec),
                            Color32::from_rgb(130, 74, 16),
                            Color32::from_rgb(255, 224, 150),
                        )
                        .on_hover_text(nav_tip);
                    }
                    if !st.accept_inbound_connects {
                        pill(
                            ui,
                            "LISTEN OFF",
                            Color32::from_rgb(110, 40, 40),
                            Color32::from_rgb(255, 205, 205),
                        )
                        .on_hover_text(
                            "A Winlink/VARA TNC client sent LISTEN OFF: inbound calls are refused and \
                             auto-beacons, roundtable/PING acknowledgements and relays are paused. \
                             Clears when that client sends LISTEN ON or disconnects.",
                        );
                    }
                    if st.csma_backoff_sec > 0.05 {
                        pill(
                            ui,
                            &format!("CSMA {:.1}s", st.csma_backoff_sec),
                            Color32::from_rgb(30, 76, 118),
                            Color32::from_rgb(185, 230, 255),
                        )
                        .on_hover_text("Slotted CSMA/CA random contention backoff before shared-channel TX.");
                    }
                    if !st.qsy_state.is_empty() && st.qsy_state != "idle" {
                        let tgt = st
                            .qsy_target_hz
                            .map(|f| format!("{:.4} MHz", f / 1e6))
                            .unwrap_or_default();
                        let rem = if st.qsy_remaining_sec > 0.05 {
                            format!(" ({:.0}s)", st.qsy_remaining_sec)
                        } else {
                            String::new()
                        };
                        let lbl = format!("QSY {} {tgt}{rem}", st.qsy_state.to_ascii_uppercase());
                        pill(
                            ui,
                            &lbl,
                            Color32::from_rgb(120, 62, 145),
                            Color32::from_rgb(245, 225, 255),
                        )
                        .on_hover_text(
                            "Active coordinated CAT QSY handshake. If bidirectional contact is not verified before fallback expires, both radios roll back atomically.",
                        );
                        if ui.small_button("Cancel QSY").clicked() {
                            self.ctrl.cancel_qsy();
                        }
                    }

                    let mut hold = st.tx_hold;
                    let hold_btn = egui::Button::new(
                        RichText::new(if hold { "⏸ TX HOLD: ON" } else { "TX Hold" })
                            .strong()
                            .color(if hold { Color32::BLACK } else { Color32::from_rgb(220, 225, 235) }),
                    )
                    .fill(if hold { Color32::from_rgb(255, 170, 40) } else { Color32::from_rgb(45, 52, 66) });
                    if ui
                        .add(hold_btn)
                        .on_hover_text(
                            "Pause the TX queue: while on, nothing keys and queued items stay pending. \
                             Turning it on during a burst aborts the burst and drops PTT. Any auto-expire timer keeps running.",
                        )
                        .clicked()
                    {
                        hold = !hold;
                        self.ctrl.set_tx_hold(hold);
                    }
                    if !st.tx_pending.is_empty() {
                        pill(
                            ui,
                            &format!("Pending TX: {}", st.tx_pending.len()),
                            Color32::from_rgb(90, 70, 20),
                            Color32::from_rgb(255, 225, 140),
                        )
                        .on_hover_text("Queued or waiting transmissions. See Pending TX in Chat & Files or Rapid QSO.");
                    }
                    let can_abort = st.state != "IDLE"
                        || st.in_flight_seq.is_some()
                        || st.tx_queue_bytes > 0
                        || !st.tx_pending.is_empty()
                        || st.calibrating_tx;
                    if can_abort {
                        let abort_btn = egui::Button::new(
                            RichText::new("Abort")
                                .strong()
                                .color(Color32::from_rgb(255, 220, 220)),
                        )
                        .fill(Color32::from_rgb(145, 36, 36));
                        if ui
                            .add(abort_btn)
                            .on_hover_text(
                                "Immediately abort active TX, connect/retry loops, and pending queues, returning to IDLE.",
                            )
                            .clicked()
                        {
                            self.ctrl.abort_link();
                        }
                    }

                    let peer_s = st.peer.as_deref().unwrap_or("IDLE");
                    let (link_lbl, link_bg, link_fg) = match st.state.as_str() {
                        "CONNECTED" => (
                            format!("CONNECTED · {} · TX {} ({} bps)", peer_s, st.tx_gear, st.tx_bps),
                            Color32::from_rgb(20, 118, 60),
                            Color32::from_rgb(225, 255, 232),
                        ),
                        "CONNECTING" => (
                            format!("CONNECTING · {} · TX {}", peer_s, st.tx_gear),
                            Color32::from_rgb(138, 86, 18),
                            Color32::from_rgb(255, 238, 175),
                        ),
                        "DISCONNECTING" => (
                            match st.peer.as_deref() {
                                Some(p) => format!("DISCONNECTING · {p}"),
                                None => "DISCONNECTING · EOT ID".to_owned(),
                            },
                            Color32::from_rgb(100, 62, 24),
                            Color32::from_rgb(255, 224, 180),
                        ),
                        _ => (
                            format!("IDLE · TX {} ({} bps)", st.tx_gear, st.tx_bps),
                            Color32::from_rgb(30, 42, 60),
                            Color32::from_rgb(190, 225, 250),
                        ),
                    };
                    pill(ui, &link_lbl, link_bg, link_fg).on_hover_text(
                        "TX gear is per-direction: each station chooses its own outbound gear from the peer's SNR/EVM reports.",
                    );

                    let hud_fast_qso_in_flight = self
                        .ctrl
                        .state
                        .lock()
                        .unwrap()
                        .pota_qso
                        .in_flight_peer()
                        .map(str::to_owned);
                    if ui
                        .add_enabled(
                            hud_fast_qso_in_flight.is_none(),
                            egui::Button::new(format!("ID {:.0}s", st.id_due_in_sec)).small(),
                        )
                        .on_hover_text("Transmit FCC § 97.119 station identification now")
                        .on_disabled_hover_text(
                            hud_fast_qso_in_flight
                                .as_deref()
                                .map(|p| {
                                    format!(
                                        "Fast-QSO TX / Chase RV3 ACK wait to {p} is in progress — wait for ACK/timeout or cancel TX first."
                                    )
                                })
                                .unwrap_or_default(),
                        )
                        .clicked()
                    {
                        let _ = self.ctrl.id_now();
                    }

                    let tx_check_poor = st.tx_check.is_poor_suspected();
                    let (bg, fg, lbl) = match st.tx_check.state.as_str() {
                        "confirmed" => (
                            Color32::from_rgb(22, 85, 48),
                            Color32::from_rgb(140, 255, 180),
                            format!(
                                "TX CLEAN ({:.1} dB)",
                                st.tx_check.best_evm_db.unwrap_or(-26.0)
                            ),
                        ),
                        "not_confirmed" => {
                            if tx_check_poor {
                                (
                                    Color32::from_rgb(135, 32, 32),
                                    Color32::from_rgb(255, 210, 210),
                                    format!(
                                        "CHECK ALC ({:.1} dB)",
                                        st.tx_check.best_evm_db.unwrap_or(0.0)
                                    ),
                                )
                            } else {
                                (
                                    Color32::from_rgb(95, 76, 20),
                                    Color32::from_rgb(255, 232, 130),
                                    format!(
                                        "TX UNCONF ({:.1} dB)",
                                        st.tx_check.best_evm_db.unwrap_or(0.0)
                                    ),
                                )
                            }
                        }
                        _ => (
                            Color32::from_rgb(44, 50, 60),
                            Color32::from_rgb(170, 180, 195),
                            "TX CHECK: --".into(),
                        ),
                    };
                    let tip = st
                        .tx_check
                        .hint
                        .clone()
                        .unwrap_or_else(|| "Peer-reported EVM <= -26 dB confirms clean <2.8 kHz TX".into());
                    pill(ui, &lbl, bg, fg).on_hover_text(tip);

                    let showing_check_alc = tx_check_poor;
                    if !showing_check_alc {
                        if let Some(alert) = &coaching.tx_drive_alert {
                            pill(
                                ui,
                                alert.pill_label(),
                                Color32::from_rgb(148, 52, 22),
                                Color32::from_rgb(255, 226, 195),
                            )
                            .on_hover_text(alert.tooltip());
                        }
                    }
                    if let Some(alert) = &coaching.narrow_filter_alert {
                        pill(
                            ui,
                            alert.pill_label(),
                            Color32::from_rgb(122, 82, 16),
                            Color32::from_rgb(255, 234, 165),
                        )
                        .on_hover_text(alert.tooltip());
                    }

                    if let Some(adv) = &st.bandplan_advisory {
                        let (adv_lbl, adv_bg, adv_fg) = match adv.kind {
                            AdvisoryKind::SuggestNarrow => (
                                format!("BANDPLAN: ≤{} Hz", adv.max_bw_hz.max(500)),
                                Color32::from_rgb(132, 84, 16),
                                Color32::from_rgb(255, 236, 170),
                            ),
                            AdvisoryKind::Keepout => (
                                "KEEP-OUT".to_owned(),
                                Color32::from_rgb(148, 42, 24),
                                Color32::from_rgb(255, 225, 210),
                            ),
                            AdvisoryKind::ModeOrChannel => (
                                "BANDPLAN".to_owned(),
                                Color32::from_rgb(138, 72, 20),
                                Color32::from_rgb(255, 230, 180),
                            ),
                        };
                        pill(ui, &adv_lbl, adv_bg, adv_fg).on_hover_text(&adv.message);
                        if adv.kind == AdvisoryKind::SuggestNarrow
                            && !st.narrow_only
                            && ui
                                .small_button("Switch to 500 Hz Narrow")
                                .on_hover_text("Switch this session to 500 Hz Narrow Only (G0/N1–N3) without restarting the modem")
                                .clicked()
                        {
                            self.ctrl.set_narrow_only_live(true);
                        }
                    }

                    if st.rx_audio_stalled {
                        let stall_lbl = if st.rx_audio_stalls > 0 {
                            format!("RX AUDIO STALLED ({})", st.rx_audio_stalls)
                        } else {
                            "RX AUDIO STALLED".to_owned()
                        };
                        pill(
                            ui,
                            &stall_lbl,
                            Color32::from_rgb(165, 24, 24),
                            Color32::from_rgb(255, 220, 220),
                        )
                        .on_hover_text(
                            "No audio callbacks are arriving from the RX input device; automatic stream reopen is in progress. \
                             Check your audio input source, virtual audio routing, OS microphone privacy permissions, \
                             USB audio cable, or restart the modem in Setup.",
                        );
                    } else if st.rx_audio_silent {
                        pill(
                            ui,
                            "RX SILENT (< -100 dBFS)",
                            Color32::from_rgb(138, 76, 16),
                            Color32::from_rgb(255, 234, 165),
                        )
                        .on_hover_text(
                            "RX audio callbacks are active, but samples are flat digital silence (< -100 dBFS). \
                             Check that your audio input / virtual audio channel is enabled and unmuted, \
                             or check your rig's USB AF Output level and Audio Input selection in Setup.",
                        );
                    }

                    if let Some(ref tx_err) = st.last_tx_audio_error {
                        let tx_lbl = if st.tx_audio_errors > 1 {
                            format!("TX AUDIO ERR ({})", st.tx_audio_errors)
                        } else {
                            "TX AUDIO ERROR".to_owned()
                        };
                        pill(
                            ui,
                            &tx_lbl,
                            Color32::from_rgb(165, 24, 24),
                            Color32::from_rgb(255, 220, 220),
                        )
                        .on_hover_text(format!(
                            "TX audio output failed: {tx_err}. Check your TX audio output device or virtual audio routing \
                             and Logs pane. This warning clears after the next clean transmission."
                        ));
                    }

                    if st.rx_audio_drops > 0 {
                        let drop_lbl = format!("RX DROPS: {}", st.rx_audio_drops);
                        let drop_tip = format!(
                            "Dropped {} RX audio block(s) because CPU or audio capture fell behind real time \
                             (queue depth: {} blk, shed blocks: {} recent / {} session). Decoding will fail while drops occur. \
                             Uncheck '4-Slot 500 Hz RX' in Setup, lower Waterfall FPS to 30, disable Windows Battery Saver, or close heavy apps.",
                            st.rx_audio_drops, st.rx_queue_depth, st.rx_scans_shed_recent, st.rx_scans_shed
                        );
                        pill(
                            ui,
                            &drop_lbl,
                            Color32::from_rgb(155, 28, 28),
                            Color32::from_rgb(255, 220, 220),
                        )
                        .on_hover_text(drop_tip);
                    } else if st.rx_queue_depth >= 8 || st.rx_scans_shed_recent > 0 {
                        let lag_lbl = if st.rx_queue_depth >= 8 {
                            format!("RX CPU LAG ({} blk)", st.rx_queue_depth)
                        } else {
                            format!("RX CPU LOAD ({} blk)", st.rx_scans_shed_recent)
                        };
                        let lag_tip = format!(
                            "RX audio scanning is near this CPU's real-time limit (queue depth: {} blk, \
                             shed blocks: {} in last 30s / {} session). Backpressure prevented audio drops, and this warning \
                             clears automatically after 30 s of healthy RX. For more headroom on modest PCs, uncheck \
                             '4-Slot 500 Hz RX' in Setup, lower Waterfall FPS to 30, or switch Windows off Battery Saver.",
                            st.rx_queue_depth, st.rx_scans_shed_recent, st.rx_scans_shed
                        );
                        pill(
                            ui,
                            &lag_lbl,
                            Color32::from_rgb(130, 82, 16),
                            Color32::from_rgb(255, 234, 160),
                        )
                        .on_hover_text(lag_tip);
                    }
                } else if narrow_only_cfg {
                    pill(
                        ui,
                        "500 Hz NARROW",
                        Color32::from_rgb(45, 58, 82),
                        Color32::from_rgb(175, 215, 255),
                    );
                }

                // Dynamic alert buttons (Update / STOP AUTO-CQ) live in Row 2's wrapping flow so
                // Row 1 never crowds or overlaps QSY controls on 920 px windows.
                match &update_state {
                    UpdateState::Available(rel) => {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(format!("Update v{}", rel.version))
                                        .monospace()
                                        .strong()
                                        .size(11.0)
                                        .color(Color32::from_rgb(220, 255, 235)),
                                )
                                .fill(Color32::from_rgb(22, 98, 62)),
                            )
                            .on_hover_text(format!(
                                "New version v{} available (current: v{CURRENT_VERSION}) — click to view & update",
                                rel.version
                            ))
                            .clicked()
                        {
                            self.show_update_modal = true;
                        }
                    }
                    UpdateState::Downloading { version, .. }
                    | UpdateState::LaunchingInstaller { version, .. } => {
                        if ui
                            .small_button(format!("Updating v{version}..."))
                            .clicked()
                        {
                            self.show_update_modal = true;
                        }
                    }
                    UpdateState::ManualInstallReady { version, .. }
                        if ui
                            .small_button(format!("v{version} Ready"))
                            .clicked() =>
                    {
                        self.show_update_modal = true;
                    }
                    _ => {}
                }
                if auto_cq.active {
                    let rem = auto_cq.remaining_timeout_sec();
                    let lbl = format!("STOP AUTO-CQ {:02}:{:02}", rem / 60, rem % 60);
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(lbl)
                                    .monospace()
                                    .strong()
                                    .size(11.0)
                                    .color(Color32::from_rgb(255, 225, 130)),
                            )
                            .fill(Color32::from_rgb(115, 62, 14)),
                        )
                        .on_hover_text("Auto-CQ is running — click to stop immediately")
                        .clicked()
                    {
                        self.ctrl.stop_auto_cq("Stopped from top bar");
                    }
                }
            });

            // Always-visible global session banner across every tab when CONNECTED or CONNECTING (#36)
            if let Some(st) = &link_status {
                if let Some((badge, detail, is_connected)) = session_banner_spec(
                    &st.state,
                    st.peer.as_deref(),
                    &st.tx_gear,
                    st.tx_bps,
                    st.rx_snr_db,
                ) {
                    let (banner_bg, border_col, badge_bg, text_col) = if is_connected {
                        (
                            Color32::from_rgb(18, 74, 42),
                            Color32::from_rgb(56, 196, 108),
                            Color32::from_rgb(30, 148, 76),
                            Color32::from_rgb(220, 255, 230),
                        )
                    } else {
                        (
                            Color32::from_rgb(66, 44, 14),
                            Color32::from_rgb(220, 155, 45),
                            Color32::from_rgb(165, 102, 20),
                            Color32::from_rgb(255, 236, 175),
                        )
                    };
                    ui.add_space(2.0);
                    egui::Frame::group(ui.style())
                        .fill(banner_bg)
                        .stroke(egui::Stroke::new(1.0_f32, border_col))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                pill(ui, badge, badge_bg, Color32::WHITE);
                                ui.label(
                                    RichText::new(detail)
                                        .monospace()
                                        .strong()
                                        .size(12.0)
                                        .color(text_col),
                                );
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    let abort_btn = egui::Button::new(
                                        RichText::new("Abort")
                                            .small()
                                            .strong()
                                            .color(Color32::from_rgb(255, 225, 225)),
                                    )
                                    .fill(Color32::from_rgb(145, 36, 36));
                                    if ui
                                        .add(abort_btn)
                                        .on_hover_text("Immediately abort session/TX and return to IDLE")
                                        .clicked()
                                    {
                                        self.ctrl.abort_link();
                                    }
                                    if is_connected && ui.small_button("Disconnect").clicked() {
                                        self.ctrl.disconnect_peer();
                                    }
                                    if self.tab != ActiveTab::ChatFiles
                                        && ui
                                            .small_button("Open Chat")
                                            .on_hover_text("Switch to Chat & Files for this active session")
                                            .clicked()
                                    {
                                        self.tab = ActiveTab::ChatFiles;
                                    }
                                });
                            });
                        });
                }
            }
            ui.add_space(2.0);
        });
    }

    fn show_chat_files_tab(&mut self, ui: &mut egui::Ui) {
        let (
            heard_calls,
            link_state,
            chat_msgs,
            transfers,
            active_slot,
            auto_cq,
            daemon_connected,
            link_status_for_chat,
            narrow_only_now,
            fast_qso_in_flight,
            is_hunter_role,
        ) = {
            let st = self.ctrl.state.lock().unwrap();
            let narrow_only_now = st.effective_narrow_only();
            (
                st.heard.keys().cloned().collect::<Vec<_>>(),
                st.link_status.as_ref().map(|s| (s.state.clone(), s.peer.clone())),
                st.chat.clone(),
                st.transfers.clone(),
                st.active_slot_hz,
                st.auto_cq.clone(),
                matches!(st.conn_state, ConnectionState::Connected { .. }),
                st.link_status.clone(),
                narrow_only_now,
                st.pota_qso.in_flight_peer().map(str::to_owned),
                st.config.pota_qso.effective_role() == ohf_app::FieldQsoRole::Hunter,
            )
        };
        sync_connect_gear_for_mode(
            &mut self.connect_gear,
            &mut self.last_wide_connect_gear,
            &mut self.last_narrow_only,
            narrow_only_now,
        );

        let state_str = link_state
            .as_ref()
            .map(|(s, _)| s.as_str())
            .unwrap_or("IDLE");
        let is_conn = matches!(state_str, "CONNECTED" | "CONNECTING");
        let is_connected = state_str == "CONNECTED";
        let has_active_tx = link_status_for_chat
            .as_ref()
            .map(|ls| {
                ls.state != "IDLE"
                    || ls.in_flight_seq.is_some()
                    || ls.tx_queue_bytes > 0
                    || !ls.tx_pending.is_empty()
                    || ls.calibrating_tx
            })
            .unwrap_or(false);
        // Auto-populate Peer field on connect, and clear it cleanly when a session drops back to IDLE
        if is_conn {
            if let Some((_, Some(active_peer))) = &link_state {
                if self.connect_peer_input != *active_peer {
                    self.connect_peer_input = active_peer.clone();
                }
            }
        } else if self.was_connected {
            self.connect_peer_input.clear();
        }
        self.was_connected = is_conn;

        // Connection & CQ bar
        ui.horizontal_wrapped(|ui| {
            if is_conn {
                let st_lbl = link_state
                    .as_ref()
                    .map(|(s, _)| s.as_str())
                    .unwrap_or("CONNECTED");
                pill(
                    ui,
                    st_lbl,
                    Color32::from_rgb(20, 82, 48),
                    Color32::from_rgb(135, 250, 180),
                );
            } else {
                pill(
                    ui,
                    "IDLE",
                    Color32::from_rgb(46, 52, 62),
                    Color32::from_rgb(175, 185, 200),
                );
            }
            ui.label("Peer:");
            ui.add_enabled(
                !is_conn,
                egui::TextEdit::singleline(&mut self.connect_peer_input)
                    .desired_width(110.0)
                    .hint_text("K7POTA-1"),
            );
            if !is_conn && !heard_calls.is_empty() {
                egui::ComboBox::from_id_salt("heard_pick")
                    .width(92.0)
                    .selected_text("Heard...")
                    .show_ui(ui, |ui| {
                        for cs in &heard_calls {
                            if ui.selectable_label(false, cs).clicked() {
                                self.connect_peer_input = cs.clone();
                            }
                        }
                    });
            }
            if !is_conn {
                let nodes_snap = self.live_nodes.lock().unwrap().clone();
                let nodes_busy = self.live_nodes_loading.load(Ordering::Relaxed);
                let nodes_label = if nodes_snap.online > 0 {
                    format!("Live Nodes ({})", nodes_snap.online)
                } else {
                    "Live Nodes".to_owned()
                };
                let active_dir_host = self
                    .live_nodes_last_url
                    .trim()
                    .trim_start_matches("https://")
                    .trim_start_matches("http://")
                    .split('/')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("ohf2800.org")
                    .to_owned();
                let (active_prof, enforce_bp, narrow_locked) = {
                    let st = self.ctrl.state.lock().unwrap();
                    (
                        st.active_bandplan().profile.clone(),
                        st.link_status
                            .as_ref()
                            .map(|ls| ls.enforce_bandplan)
                            .unwrap_or(st.config.enforce_bandplan),
                        st.link_status
                            .as_ref()
                            .is_some_and(|ls| ls.narrow_locked)
                            || st.config.narrow_only,
                    )
                };
                let can_qsy_connect = daemon_connected && fast_qso_in_flight.is_none();
                let mut picked_node: Option<ohf_app::LiveNodeEntry> = None;
                let mut want_refresh = false;
                let mut force_refresh = false;
                let menu_resp = ui.menu_button(
                    RichText::new(nodes_label).color(Color32::from_rgb(125, 235, 195)),
                    |ui| {
                        want_refresh = true;
                        ui.set_min_width(360.0);
                        ui.set_max_width(540.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("Live ACDS Responders ({active_dir_host})"))
                                    .strong()
                                    .size(11.5),
                            );
                            if ui
                                .add_enabled(!nodes_busy, egui::Button::new("Refresh").small())
                                .clicked()
                            {
                                force_refresh = true;
                            }
                        });
                        if !can_qsy_connect {
                            ui.label(
                                RichText::new(if !daemon_connected {
                                    "Modem offline — start/connect daemon to QSY & Connect."
                                } else {
                                    "Fast-QSO TX in progress — wait before QSY & Connect."
                                })
                                .size(10.5)
                                .color(Color32::from_rgb(245, 185, 110)),
                            );
                        }
                        if let Some(ref err) = nodes_snap.error {
                            let short_err: String = err.chars().take(120).collect();
                            ui.label(
                                RichText::new(short_err)
                                    .size(10.5)
                                    .color(Color32::from_rgb(245, 175, 100)),
                            );
                        }
                        ui.separator();
                        if nodes_snap.nodes.is_empty() {
                            ui.label(
                                RichText::new(if nodes_busy {
                                    "Fetching live ACDS nodes..."
                                } else if nodes_snap.error.is_some() {
                                    "Click Refresh to retry."
                                } else {
                                    "No ACDS responder nodes reported in last 24h."
                                })
                                .size(11.0)
                                .color(Color32::from_rgb(155, 170, 185)),
                            );
                        } else {
                            egui::ScrollArea::vertical()
                                .id_salt("live_nodes_menu_scroll")
                                .max_height(320.0)
                                .show(ui, |ui| {
                                    for n in &nodes_snap.nodes {
                                        let mhz = n.dial_hz as f64 / 1e6;
                                        let mode_s = if n.is_narrow() { "OHF500" } else { "OHF2800" };
                                        let state_s = if !n.online {
                                            "OFFLINE"
                                        } else if n.is_in_qso() {
                                            "IN QSO"
                                        } else {
                                            "IDLE"
                                        };
                                        let policy_block: Option<String> = if !n.is_narrow()
                                            && narrow_locked
                                        {
                                            Some(
                                                "Wide (OHF2800) node blocked: Narrow Only lock is enabled in Setup."
                                                    .into(),
                                            )
                                        } else {
                                            ohf_app::validate_live_node_dial(
                                                &active_prof,
                                                enforce_bp,
                                                n.dial_hz,
                                                n.is_narrow(),
                                            )
                                            .err()
                                        };
                                        let col = if policy_block.is_some() || !n.online {
                                            Color32::from_rgb(145, 155, 168)
                                        } else if n.is_in_qso() {
                                            Color32::from_rgb(255, 200, 110)
                                        } else {
                                            Color32::from_rgb(120, 240, 185)
                                        };
                                        let note_trunc: String =
                                            n.station_note.chars().take(42).collect();
                                        let row = format!(
                                            "{:<9} {:>4} {:>7.4} MHz  {:<7} [{state_s}]  {note_trunc}",
                                            n.callsign, n.band, mhz, mode_s,
                                        );
                                        let tip = if let Some(ref reason) = policy_block {
                                            format!(
                                                "Blocked by active bandplan ({}): {reason}",
                                                active_prof.id
                                            )
                                        } else {
                                            format!(
                                                "{}QSY to {mhz:.4} MHz ({mode_s}) & Connect to {}\nCmds: {}{}",
                                                if n.online { "1-click " } else { "Last seen offline — click to " },
                                                n.callsign,
                                                n.commands.join(", "),
                                                if n.schedule_note.is_empty() {
                                                    String::new()
                                                } else {
                                                    format!("\nSchedule: {}", n.schedule_note)
                                                }
                                            )
                                        };
                                        let clicked = ui
                                            .add_enabled(
                                                can_qsy_connect && policy_block.is_none(),
                                                egui::Button::selectable(
                                                    false,
                                                    RichText::new(row)
                                                        .monospace()
                                                        .size(11.0)
                                                        .color(col),
                                                ),
                                            )
                                            .on_hover_text(tip)
                                            .clicked();
                                        if clicked {
                                            picked_node = Some(n.clone());
                                            ui.close();
                                        }
                                    }
                                });
                        }
                    },
                );
                menu_resp.response.on_hover_text(
                    "Browse live ACDS Responder nodes from ohf2800.org/nodes and 1-click QSY & Connect",
                );
                if force_refresh {
                    self.trigger_live_nodes_refresh(true, ui.ctx());
                } else if want_refresh {
                    self.trigger_live_nodes_refresh(false, ui.ctx());
                }
                if let Some(node) = picked_node {
                    if node.dial_hz > 0 {
                        self.freq_mhz_input = format!("{:.4}", node.dial_hz as f64 / 1e6);
                    }
                    self.connect_peer_input = node.callsign.clone();
                    self.connect_gear = if node.is_narrow() {
                        "N1".into()
                    } else {
                        "G2".into()
                    };
                    let narrow = node.is_narrow();
                    // Serialized QSY + settle + CONNECT on one thread holding qsy_mu.
                    self.ctrl
                        .qsy_and_connect_node(node.callsign, node.dial_hz, narrow);
                }
            }
            egui::ComboBox::from_id_salt("init_gear")
                .width(54.0)
                .selected_text(&self.connect_gear)
                .show_ui(ui, |ui| {
                    let gears: &[&str] = if narrow_only_now {
                        &["G0", "N1", "N2", "N3"]
                    } else {
                        &["G0", "G1", "G2", "G3", "G4", "G5", "G6", "G7", "N1", "N2", "N3"]
                    };
                    for g in gears {
                        ui.selectable_value(&mut self.connect_gear, (*g).into(), *g);
                    }
                });
            if !is_conn {
                if ui.button("Connect").clicked() && !self.connect_peer_input.trim().is_empty() {
                    let tx_carrier = effective_tx_carrier_hz(&self.connect_gear, active_slot);
                    self.ctrl.connect_peer(
                        self.connect_peer_input.clone(),
                        Some(self.connect_gear.clone()),
                        Some(tx_carrier),
                    );
                }
            } else if is_connected && ui.button("Disconnect").clicked() {
                self.ctrl.disconnect_peer();
            }
            if has_active_tx {
                let abort_btn = egui::Button::new(
                    RichText::new("Abort")
                        .strong()
                        .color(Color32::from_rgb(255, 220, 220)),
                )
                .fill(Color32::from_rgb(145, 36, 36));
                if ui
                    .add(abort_btn)
                    .on_hover_text(
                        "Immediately cancel TX, connect/ARQ retries, or disconnect wait and return to IDLE.",
                    )
                    .clicked()
                {
                    self.ctrl.abort_link();
                }
            }

            ui.separator();
            ui.add(
                egui::TextEdit::singleline(&mut self.cq_input)
                    .desired_width(195.0)
                    .hint_text("CQ message..."),
            );
            let chat_qso_lock_tip = fast_qso_in_flight.as_ref().map(|p| {
                format!(
                    "Fast-QSO TX / Chase RV3 ACK wait to {p} is in progress — wait for ACK/timeout or cancel TX on Tab 2."
                )
            });
            if ui
                .add_enabled(fast_qso_in_flight.is_none(), egui::Button::new("Send CQ"))
                .on_disabled_hover_text(
                    chat_qso_lock_tip
                        .as_deref()
                        .unwrap_or("Fast-QSO TX is in progress."),
                )
                .clicked()
            {
                let tx_carrier = effective_tx_carrier_hz(&self.connect_gear, active_slot);
                self.ctrl.send_dgram(
                    "CQ",
                    &self.cq_input,
                    StreamId::RawCq as u8,
                    Some(self.connect_gear.clone()),
                    Some(tx_carrier),
                );
            }

            if auto_cq.active {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Stop Auto-CQ")
                                .strong()
                                .color(Color32::from_rgb(255, 230, 145)),
                        )
                        .fill(Color32::from_rgb(130, 52, 18)),
                    )
                    .clicked()
                {
                    self.ctrl.stop_auto_cq("Stopped by operator");
                }
            } else if ui
                .add_enabled(
                    daemon_connected && !is_conn && fast_qso_in_flight.is_none() && !is_hunter_role,
                    egui::Button::new("Auto-CQ"),
                )
                .on_hover_text(format!(
                    "Periodically transmit CQ every {}s with automatic timeout after {} min",
                    self.auto_cq_interval_sec, self.auto_cq_timeout_min
                ))
                .on_disabled_hover_text(if let Some(tip) = &chat_qso_lock_tip {
                    tip.as_str()
                } else if is_hunter_role {
                    "Switch Role to Activator on Tab 2 before starting Auto-CQ."
                } else {
                    "Connect the modem and return to IDLE before starting Auto-CQ."
                })
                .on_disabled_hover_text(if !daemon_connected {
                    "Start the modem in Setup first"
                } else {
                    "Disconnect from active peer before starting Auto-CQ"
                })
                .clicked()
            {
                let tx_carrier = effective_tx_carrier_hz(&self.connect_gear, active_slot);
                self.ctrl.start_auto_cq(
                    self.cq_input.clone(),
                    StreamId::RawCq as u8,
                    self.connect_gear.clone(),
                    tx_carrier,
                    self.auto_cq_interval_sec,
                    self.auto_cq_timeout_min,
                    self.auto_cq_stop_on_reply,
                );
            }

            let timer_lbl = format!("{}s / {}m", self.auto_cq_interval_sec, self.auto_cq_timeout_min);
            ui.menu_button(timer_lbl, |ui| {
                ui.label(RichText::new("Auto-CQ Timer Settings").strong());
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("Repeat every:");
                    ui.add(
                        egui::DragValue::new(&mut self.auto_cq_interval_sec)
                            .range(15..=600)
                            .suffix(" s"),
                    );
                });
                ui.horizontal(|ui| {
                    for s in [30u32, 45, 60, 90, 120] {
                        if ui.selectable_label(self.auto_cq_interval_sec == s, format!("{s}s")).clicked() {
                            self.auto_cq_interval_sec = s;
                        }
                    }
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Auto-stop timeout:");
                    ui.add(
                        egui::DragValue::new(&mut self.auto_cq_timeout_min)
                            .range(1..=240)
                            .suffix(" min"),
                    );
                });
                ui.horizontal(|ui| {
                    for m in [10u32, 15, 30, 60, 120] {
                        if ui.selectable_label(self.auto_cq_timeout_min == m, format!("{m}m")).clicked() {
                            self.auto_cq_timeout_min = m;
                        }
                    }
                });
                ui.add_space(4.0);
                ui.checkbox(
                    &mut self.auto_cq_stop_on_reply,
                    "Auto-stop on incoming reply or connect",
                );
            });
        });

        // Coordinated CAT QSY strip (shown when CONNECTED with live CAT)
        if is_connected {
            if let Some(ref ls) = link_status_for_chat {
                if ls.cat_live == Some(true) {
                    if let Some(dial_hz) = ls.dial_freq_hz {
                        let qsy_busy = !ls.qsy_state.is_empty() && ls.qsy_state != "idle";
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Coord QSY:")
                                    .small()
                                    .strong()
                                    .color(Color32::from_rgb(185, 215, 255)),
                            );
                            if ui
                                .add_enabled(!qsy_busy, egui::Button::new("-5 kHz").small())
                                .on_hover_text("Propose same-band coordinated QSY -5 kHz off calling channel")
                                .clicked()
                            {
                                self.ctrl.propose_qsy(
                                    dial_hz - 5_000.0,
                                    None,
                                    None,
                                    Some("off-calling".into()),
                                    false,
                                );
                            }
                            if ui
                                .add_enabled(!qsy_busy, egui::Button::new("+5 kHz").small())
                                .on_hover_text("Propose same-band coordinated QSY +5 kHz off calling channel")
                                .clicked()
                            {
                                self.ctrl.propose_qsy(
                                    dial_hz + 5_000.0,
                                    None,
                                    None,
                                    Some("off-calling".into()),
                                    false,
                                );
                            }
                            ui.add(
                                egui::TextEdit::singleline(&mut self.qsy_peer_input)
                                    .hint_text("-3 / 14.142 / 40m")
                                    .desired_width(110.0),
                            );
                            ui.checkbox(&mut self.qsy_peer_narrow, "500 Hz")
                                .on_hover_text("Request 500 Hz Narrow mode on the target frequency.");
                            if ui
                                .add_enabled(!qsy_busy, egui::Button::new("QSY Peer").small())
                                .on_hover_text(
                                    "Propose fail-safe coordinated CAT QSY (rolls back automatically if the new slot is noisy or dead).",
                                )
                                .clicked()
                            {
                                let raw = self.qsy_peer_input.trim();
                                let resolved: Option<(f64, bool)> = if raw.starts_with('+') || raw.starts_with('-') {
                                    raw.trim_end_matches(|c: char| c.is_ascii_alphabetic())
                                        .trim()
                                        .parse::<f64>()
                                        .ok()
                                        .map(|khz| (dial_hz + khz * 1_000.0, false))
                                } else {
                                    let prof = self.ctrl.state.lock().unwrap().active_bandplan().profile.clone();
                                    ohf_app::parse_qsy_input_for_profile(raw, &prof)
                                        .map(|(f, mode)| (f, mode == Some(ohf_proto::CallingMode::Narrow)))
                                };
                                if let Some((target_hz, preset_narrow)) = resolved {
                                    let req_narrow = preset_narrow || self.qsy_peer_narrow;
                                    let old_b = ohf_app::freq_to_band(dial_hz);
                                    let new_b = ohf_app::freq_to_band(target_hz);
                                    let is_xb = old_b != new_b || old_b.is_empty();
                                    let whitelisted = ls
                                        .qsy_auto_bands
                                        .iter()
                                        .any(|b| b.eq_ignore_ascii_case(new_b));
                                    if is_xb && !whitelisted {
                                        self.qsy_confirm_modal = Some(ohf_app::PendingQsyConfirm {
                                            freq_hz: target_hz,
                                            fallback_sec: None,
                                            narrow: Some(req_narrow),
                                            reason: None,
                                            message: format!(
                                                "Cross-band QSY ({old_b} -> {new_b}, {:.4} MHz): confirm your antenna/ATU is ready for {new_b} (or add '{new_b}' to Setup auto_bands).",
                                                target_hz / 1e6
                                            ),
                                        });
                                    } else {
                                        self.ctrl.propose_qsy(
                                            target_hz,
                                            None,
                                            Some(req_narrow),
                                            None,
                                            false,
                                        );
                                    }
                                } else {
                                    self.ctrl.state.lock().unwrap().set_last_notice(format!(
                                        "Could not parse QSY target {raw:?} (use e.g. +5, 14.120, or 40m)."
                                    ));
                                }
                            }
                        });
                    }
                }
            }
        }

        // Live Auto-CQ status strip
        if auto_cq.active {
            let next_s = auto_cq.remaining_next_tx_sec();
            let rem_s = auto_cq.remaining_timeout_sec();
            egui::Frame::group(ui.style())
                .fill(Color32::from_rgb(56, 36, 12))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        pill(
                            ui,
                            "AUTO-CQ",
                            Color32::from_rgb(165, 92, 16),
                            Color32::WHITE,
                        );
                        ui.label(
                            RichText::new(format!(
                                "Sent: {}  |  Gear: {}  |  Next CQ: {}  |  Auto-stop in: {:02}:{:02}",
                                auto_cq.sent_count,
                                auto_cq.gear,
                                if auto_cq.deferred_busy {
                                    "waiting for clear channel...".to_owned()
                                } else {
                                    format!("{next_s}s")
                                },
                                rem_s / 60,
                                rem_s % 60
                            ))
                            .monospace()
                            .size(11.5)
                            .color(Color32::from_rgb(255, 224, 145)),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Stop").clicked() {
                                self.ctrl.stop_auto_cq("Stopped by operator");
                            }
                        });
                    });
                });
        }

        ui.separator();

        // Split: Left = Chat (65%), Right = Resumable Files & Auto-Inbox (35%)
        let avail = ui.available_width();
        let gap = ui.spacing().item_spacing.x;
        let file_w = (avail * 0.34)
            .clamp(240.0, 380.0)
            .min((avail - gap - 260.0).max(200.0));
        let chat_w = (avail - file_w - gap).max(240.0);
        // TX queue panel goes in first, docked at the bottom, so the columns get only the space left over.
        self.show_tx_queues_bottom(ui, "chat");

        // Lay out the two columns inside a frameless CentralPanel over the exact rect remaining above
        // `txq_bottom` so neither column (nor the Send box) can ever overlap Pending TX / Sent (#46).
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                let body_h = ui.available_height().max(0.0);

                ui.horizontal_top(|ui| {
                    // CHAT COLUMN: dock the Send bar at the bottom of the column first, then give
                    // the framed chat ScrollArea whatever height remains above it.
                    ui.allocate_ui_with_layout(
                        egui::vec2(chat_w, body_h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            egui::Panel::bottom("chat_send_bar")
                                .resizable(false)
                                .show_separator_line(false)
                                .frame(egui::Frame::new().inner_margin(egui::Margin {
                                    top: 4,
                                    ..Default::default()
                                }))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        let can_stream_chat = daemon_connected && is_conn;
                                        let send_reserve = 58.0 + ui.spacing().item_spacing.x;
                                        let resp = ui.add_enabled(
                                            can_stream_chat,
                                            egui::TextEdit::singleline(&mut self.chat_input)
                                                .id(egui::Id::unique("chat_send_input"))
                                                .desired_width((ui.available_width() - send_reserve).max(120.0))
                                                .hint_text(if can_stream_chat {
                                                    "Type UTF-8 / emoji message (URGENT Stream #1)..."
                                                } else {
                                                    "Connect to a peer above for Stream #1 chat (or use Send CQ / Rapid QSO)..."
                                                }),
                                        );
                                        let send_now = ui
                                            .add_enabled(can_stream_chat, egui::Button::new("Send"))
                                            .on_disabled_hover_text(
                                                "Connect to a peer first for reliable Stream #1 chat (or use Send CQ / Rapid QSO for datagrams)",
                                            )
                                            .clicked()
                                            || (can_stream_chat
                                                && resp.lost_focus()
                                                && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                                        if send_now && !self.chat_input.trim().is_empty() {
                                            let msg = std::mem::take(&mut self.chat_input);
                                            self.ctrl.send_chat(&msg);
                                            resp.request_focus();
                                        }
                                    });
                                });

                            let chat_frame = egui::Frame::group(ui.style())
                                .fill(Color32::from_rgb(13, 17, 24));
                            let frame_v = chat_frame.inner_margin.sum().y
                                + chat_frame.outer_margin.sum().y
                                + 2.0 * chat_frame.stroke.width;
                            let scroll_h = (ui.available_height() - frame_v).max(16.0);
                            chat_frame.show(ui, |ui| {
                                egui::ScrollArea::vertical()
                                    .id_salt("chat_scroll")
                                    .stick_to_bottom(true)
                                    .auto_shrink([false, false])
                                    .max_height(scroll_h)
                                    .show(ui, |ui| {
                                        ui.set_min_width((chat_w - 16.0).max(80.0));
                                        for m in &chat_msgs {
                                            ui.horizontal_wrapped(|ui| {
                                                ui.label(
                                                    RichText::new(m.utc.format("%H:%M:%S").to_string())
                                                        .monospace()
                                                        .size(10.5)
                                                        .color(Color32::from_rgb(105, 120, 140)),
                                                );
                                                if let Some(freq_lbl) = format_rf_freq_mhz(m.rf_freq_hz) {
                                                    ui.label(
                                                        RichText::new(freq_lbl)
                                                            .monospace()
                                                            .size(10.5)
                                                            .color(Color32::from_rgb(130, 165, 200)),
                                                    );
                                                }
                                                let from_col = if m.is_system {
                                                    Color32::from_rgb(240, 190, 85)
                                                } else if m.is_local {
                                                    Color32::from_rgb(95, 225, 175)
                                                } else {
                                                    Color32::from_rgb(95, 200, 250)
                                                };
                                                ui.label(
                                                    RichText::new(format!("<{}>", m.from))
                                                        .monospace()
                                                        .strong()
                                                        .color(from_col),
                                                );
                                                ui.label(&m.text);
                                                if !m.is_local && !m.is_system && daemon_connected && !is_conn {
                                                    if let Some(peer_cs) = m.reply_callsign.as_deref() {
                                                        let conn_btn = egui::Button::new(
                                                            RichText::new(format!("Connect {peer_cs}"))
                                                                .small()
                                                                .strong()
                                                                .color(Color32::from_rgb(165, 255, 195)),
                                                        )
                                                        .fill(Color32::from_rgb(22, 86, 52));
                                                        if ui
                                                            .add(conn_btn)
                                                            .on_hover_text(format!(
                                                                "One-click connect to {peer_cs} using {}",
                                                                self.connect_gear
                                                            ))
                                                            .clicked()
                                                        {
                                                            self.connect_peer_input = peer_cs.to_owned();
                                                            let rx_slot = m.reply_carrier_hz.unwrap_or(active_slot);
                                                            let tx_carrier =
                                                                effective_tx_carrier_hz(&self.connect_gear, rx_slot);
                                                            self.ctrl.connect_peer(
                                                                peer_cs.to_owned(),
                                                                Some(self.connect_gear.clone()),
                                                                Some(tx_carrier),
                                                            );
                                                        }
                                                    }
                                                }
                                                if m.is_local {
                                                    if let Some((state, reason, left, hover)) =
                                                        m.tx_badge(link_status_for_chat.as_ref())
                                                    {
                                                        let (txt, col) = tx_state_style(&state, &reason);
                                                        let cd = left.map(|s| format!(" ({s:.0}s)")).unwrap_or_default();
                                                        ui.label(
                                                            RichText::new(format!("[{txt}{cd}]"))
                                                                .small()
                                                                .strong()
                                                                .color(col),
                                                        )
                                                        .on_hover_text(hover);
                                                    }
                                                }
                                            });
                                        }
                                    });
                            });
                        },
                    );

                    // FILES & INBOX COLUMN
                    ui.allocate_ui_with_layout(
                        egui::vec2(file_w, body_h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                let rx_dir = self.ctrl.state.lock().unwrap().config.rx_dir.clone();
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Resumable Files & Inbox").strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .small_button("Open Inbox")
                            .on_hover_text(&rx_dir)
                            .clicked()
                        {
                            let _ = std::fs::create_dir_all(&rx_dir);
                            open_in_file_manager(&rx_dir);
                        }
                    });
                });
                ui.add_space(3.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            is_conn,
                            egui::Button::new(RichText::new("📁 Choose & Send File...").strong()),
                        )
                        .on_disabled_hover_text("Connect to a peer first to send a file")
                        .clicked()
                    {
                        let ctrl_c = Arc::clone(&self.ctrl);
                        std::thread::spawn(move || {
                            if let Some(path) = rfd::FileDialog::new()
                                .set_title("Choose File to Send over HF")
                                .pick_file()
                            {
                                ctrl_c.send_file(&path);
                            }
                        });
                    }
                    if ui
                        .button(RichText::new("Send QSL...").strong())
                        .on_hover_text("Preview, customize, or transmit a template-based ASCII QSL card filled live from the modem")
                        .clicked()
                    {
                        self.refresh_qsl_templates();
                        self.qsl_feedback_msg = None;
                        self.show_qsl_modal = true;
                    }
                });
                ui.add_space(3.0);
                ui.horizontal(|ui| {
                    let send_reserve = 58.0 + ui.spacing().item_spacing.x;
                    ui.add(
                        egui::TextEdit::singleline(&mut self.file_path_input)
                            .desired_width((ui.available_width() - send_reserve).max(90.0))
                            .hint_text("Or paste file path..."),
                    );
                    if ui
                        .add_enabled(is_conn, egui::Button::new("Send"))
                        .clicked()
                        && !self.file_path_input.trim().is_empty()
                    {
                        let raw_p = self.file_path_input.trim().trim_start_matches("file://");
                        let p = PathBuf::from(raw_p);
                        self.ctrl.send_file(&p);
                        self.file_path_input.clear();
                    }
                });
                ui.add_space(4.0);
                egui::ScrollArea::vertical()
                    .id_salt("files_scroll")
                    .max_height(ui.available_height().max(16.0))
                    .show(ui, |ui| {
                        if transfers.is_empty() {
                            ui.label(
                                RichText::new("No file transfers yet.")
                                    .italics()
                                    .color(Color32::from_rgb(115, 130, 145)),
                            );
                        }
                        let now_utc = chrono::Utc::now();
                        for t in transfers.iter().rev() {
                            let ts_label = t.format_timestamp_and_age(now_utc);
                            let ts_hover = t.format_timestamp_tooltip(now_utc);
                            let open_path = if t.done { t.path.as_deref() } else { None };
                            // Keep card container hover-only so single-clicking the "Open" / "Abort"
                            // button is never intercepted or confused with a double-click gesture.
                            let card_resp = ui
                                .scope_builder(
                                    egui::UiBuilder::new()
                                        .id_salt(("xfer_card", t.id))
                                        .sense(egui::Sense::hover()),
                                    |ui| {
                                        egui::Frame::group(ui.style())
                                            .fill(Color32::from_rgb(18, 24, 34))
                                            .show(ui, |ui| {
                                                let dir_lbl = match t.dir {
                                                    TransferDir::Outgoing => "TX",
                                                    TransferDir::Incoming => "RX",
                                                };
                                                egui::Sides::new().shrink_left().show(
                                                    ui,
                                                    |ui| {
                                                        pill(
                                                            ui,
                                                            dir_lbl,
                                                            if t.dir == TransferDir::Outgoing {
                                                                Color32::from_rgb(35, 65, 95)
                                                            } else {
                                                                Color32::from_rgb(28, 78, 56)
                                                            },
                                                            Color32::WHITE,
                                                        );
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(&t.name).strong(),
                                                            )
                                                            .truncate(),
                                                        );
                                                    },
                                                    |ui| {
                                                        if let Some(p) = open_path {
                                                            let lower = t.name.to_ascii_lowercase();
                                                            let is_qsl_or_img = lower.contains("qsl")
                                                                || lower.ends_with(".svg")
                                                                || lower.ends_with(".png")
                                                                || lower.ends_with(".jpg")
                                                                || lower.ends_with(".jpeg")
                                                                || lower.ends_with(".webp");
                                                            let open_btn = egui::Button::new(
                                                                RichText::new("Open")
                                                                    .small()
                                                                    .strong()
                                                                    .color(Color32::WHITE),
                                                            )
                                                            .small()
                                                            .fill(if is_qsl_or_img {
                                                                Color32::from_rgb(24, 102, 78)
                                                            } else {
                                                                Color32::from_rgb(42, 78, 118)
                                                            });
                                                            if ui
                                                                .add(open_btn)
                                                                .on_hover_cursor(
                                                                    egui::CursorIcon::PointingHand,
                                                                )
                                                                .clicked()
                                                            {
                                                                open_in_file_manager(p);
                                                            }
                                                        } else if !t.done {
                                                            let abort_btn = egui::Button::new(
                                                                RichText::new("Abort")
                                                                    .small()
                                                                    .strong()
                                                                    .color(Color32::from_rgb(
                                                                        255, 195, 195,
                                                                    )),
                                                            )
                                                            .fill(Color32::from_rgb(120, 32, 36));
                                                            if ui
                                                                .add(abort_btn)
                                                                .on_hover_text(
                                                                    "Abort this file transfer without disconnecting the QSO",
                                                                )
                                                                .clicked()
                                                            {
                                                                self.ctrl.abort_file_transfer(
                                                                    t.dir.clone(),
                                                                );
                                                            }
                                                        }
                                                    },
                                                );
                                                let frac = if t.size == 0 {
                                                    1.0
                                                } else {
                                                    (t.bytes_done as f32 / t.size as f32)
                                                        .clamp(0.0, 1.0)
                                                };
                                                ui.add(
                                                    egui::ProgressBar::new(frac)
                                                        .text(format!(
                                                            "{} / {} B ({:.0}%)",
                                                            t.bytes_done,
                                                            t.size,
                                                            frac * 100.0
                                                        ))
                                                        .desired_height(14.0),
                                                );
                                                ui.horizontal_wrapped(|ui| {
                                                    if let Some(err) = &t.error {
                                                        ui.label(
                                                            RichText::new(err)
                                                                .size(10.5)
                                                                .color(Color32::from_rgb(
                                                                    245, 120, 110,
                                                                )),
                                                        );
                                                    } else if let Some(ok) = t.sha_ok {
                                                        let col = if ok {
                                                            Color32::from_rgb(115, 240, 165)
                                                        } else {
                                                            Color32::from_rgb(245, 100, 100)
                                                        };
                                                        ui.label(
                                                            RichText::new(if ok {
                                                                "SHA-256 PASS"
                                                            } else {
                                                                "SHA-256 FAIL"
                                                            })
                                                            .size(10.5)
                                                            .color(col),
                                                        );
                                                    }
                                                    if !t.peer.is_empty() {
                                                        let prep = match t.dir {
                                                            TransferDir::Incoming => "from",
                                                            TransferDir::Outgoing => "to",
                                                        };
                                                        ui.label(
                                                            RichText::new(format!(
                                                                "{prep} {}",
                                                                t.peer
                                                            ))
                                                            .size(10.5)
                                                            .color(Color32::from_rgb(
                                                                145, 162, 182,
                                                            )),
                                                        );
                                                    }
                                                    ui.label(
                                                        RichText::new(&ts_label)
                                                            .monospace()
                                                            .size(10.5)
                                                            .color(Color32::from_rgb(
                                                                175, 195, 215,
                                                            )),
                                                    );
                                                });
                                            });
                                    },
                                )
                                .response;
                            if let Some(p) = open_path {
                                card_resp.on_hover_text(format!(
                                    "{}\n{ts_hover}\nClick Open to view {p}",
                                    t.name
                                ));
                            } else {
                                card_resp.on_hover_text(format!("{}\n{ts_hover}", t.name));
                            }
                            ui.add_space(3.0);
                        }
                    });
                        },
                    );
                });
            });
    }

    fn show_rapid_qso_tab(&mut self, ui: &mut egui::Ui) {
        let (
            heard,
            feed,
            qso_log,
            active_slot,
            slots_active,
            cfg_narrow_slots,
            narrow_only_now,
            mycall,
            mygrid,
            dial_hz,
            manual_freq_hz,
            mut rapid_cq_tmpl,
            mut pota_cfg,
            pota_qso_snap,
            activation_stats,
            auto_cq,
        ) = {
            let st = self.ctrl.state.lock().unwrap();
            let slots_active = match st.link_status.as_ref() {
                Some(ls) => !ls.narrow_slots_hz.is_empty(),
                None => st.config.narrow_slots_enabled,
            };
            let narrow_only_now = st.effective_narrow_only();
            let stats = ohf_app::compute_activation_stats(
                &st.qso_log,
                &st.config.pota_qso,
                Utc::now().date_naive(),
            );
            (
                st.heard.values().cloned().collect::<Vec<_>>(),
                st.qso_feed.clone(),
                st.qso_log.clone(),
                st.active_slot_hz,
                slots_active,
                st.config.narrow_slots_enabled,
                narrow_only_now,
                st.config.callsign.clone(),
                st.config.grid.clone(),
                st.link_status.as_ref().and_then(|s| s.dial_freq_hz),
                st.config.manual_freq_hz,
                st.config.rapid_qso_cq.clone(),
                st.config.pota_qso.clone(),
                st.pota_qso.clone(),
                stats,
                st.auto_cq.clone(),
            )
        };
        let pileup: Vec<_> = pota_qso_snap.pileup.iter().cloned().collect();
        let active_fast_qso = pota_qso_snap.active.clone();
        let last_auto_logged = pota_qso_snap.last_auto_logged.clone();

        // Keep `R:` (`RST_RCVD`) populated from the active Fast-QSO exchange/SACK so manual
        // `Log ADIF` clicks never drop received signal reports (Issue #181).
        if let Some(aq) = &active_fast_qso {
            if !self.qso_call.trim().is_empty()
                && ohf_app::same_station_callsign(&aq.peer_call, &self.qso_call)
                && self.qso_rst_rcvd.trim().is_empty()
                && !aq.rst_rcvd.trim().is_empty()
            {
                self.qso_rst_rcvd = aq.rst_rcvd.clone();
            }
        }

        let guidance = ohf_app::compute_fast_qso_guidance(
            &pota_cfg,
            &pota_qso_snap,
            &self.qso_call,
            auto_cq.active,
            auto_cq.sent_count,
            auto_cq.remaining_next_tx_sec(),
            std::time::Instant::now(),
        );
        if guidance.hunter_cooldown_sec > 0
            || guidance.activator_cooldown_sec > 0
            || auto_cq.active
        {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs(1));
        }

        let in_flight_peer = pota_qso_snap.in_flight_peer().map(str::to_owned);
        let any_tx_in_flight = in_flight_peer.is_some();
        let in_flight_tip = match &in_flight_peer {
            Some(p) => format!(
                "Fast-QSO TX / Chase RV3 ACK wait to {p} is in progress — wait for ACK/timeout or click Cancel TX."
            ),
            None => "Fast-QSO transmission is in progress.".into(),
        };

        // Field / POTA / SOTA Fast-QSO Mode Strip
        let mut pota_cfg_changed = false;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Field Mode:").strong());
            egui::ComboBox::from_id_salt("pota_mode_combo")
                .width(86.0)
                .selected_text(pota_cfg.mode.label())
                .show_ui(ui, |ui| {
                    for m in ohf_app::FieldQsoMode::ALL {
                        if ui.selectable_value(&mut pota_cfg.mode, m, m.label()).changed() {
                            pota_cfg_changed = true;
                        }
                    }
                });
            if pota_cfg.mode != ohf_app::FieldQsoMode::Casual {
                egui::ComboBox::from_id_salt("pota_role_combo")
                    .width(92.0)
                    .selected_text(pota_cfg.role.label())
                    .show_ui(ui, |ui| {
                        for r in [ohf_app::FieldQsoRole::Activator, ohf_app::FieldQsoRole::Hunter] {
                            if ui.selectable_value(&mut pota_cfg.role, r, r.label()).changed() {
                                pota_cfg_changed = true;
                            }
                        }
                    });
                ui.label("My Ref:");
                let ref_resp = ui
                    .add(
                        egui::TextEdit::singleline(&mut pota_cfg.my_ref)
                            .desired_width(96.0)
                            .hint_text(if pota_cfg.mode == ohf_app::FieldQsoMode::Sota {
                                "W7O/WV-001"
                            } else {
                                "US-1234"
                            }),
                    )
                    .on_hover_text("Your ADIF MY_SIG_INFO reference (POTA park / SOTA summit / contest exchange)");
                if ref_resp.changed() {
                    self.ctrl.state.lock().unwrap().config.pota_qso.my_ref = pota_cfg.my_ref.clone();
                    self.pota_ref_dirty = true;
                }
                if (ref_resp.lost_focus() || ui.input(|i| i.key_pressed(egui::Key::Enter)))
                    && self.pota_ref_dirty
                {
                    self.pota_ref_dirty = false;
                    pota_cfg_changed = true;
                }
            }
            ui.label("Narrow:");
            egui::ComboBox::from_id_salt("pota_gear_combo")
                .width(94.0)
                .selected_text(pota_cfg.narrow_gear.label())
                .show_ui(ui, |ui| {
                    for g in ohf_app::NarrowQsoGear::ALL {
                        if ui.selectable_value(&mut pota_cfg.narrow_gear, g, g.label()).changed() {
                            pota_cfg_changed = true;
                        }
                    }
                });
            let mut qack_on = pota_cfg.effective_quick_ack();
            let qack_hint = if pota_cfg.mode == ohf_app::FieldQsoMode::Casual {
                "Casual mode defaults Quick-ACK OFF to match v0.7.0 airtime; check to request L2 SACK + Chase RV3 retries in Casual mode"
            } else {
                "Request automatic L2 SACK + 2x Chase RV3 retries on unicast Rapid QSO turns (2-turn POTA/SOTA flow)"
            };
            if ui
                .checkbox(&mut qack_on, "Quick-ACK")
                .on_hover_text(qack_hint)
                .changed()
            {
                pota_cfg.set_effective_quick_ack(qack_on);
                pota_cfg_changed = true;
            }
            if ui
                .checkbox(&mut pota_cfg.auto_log_on_ack, "Auto-Log")
                .on_hover_text("Automatically append confirmed 2-turn QSOs to ADIF (with 1-click Undo)")
                .changed()
            {
                pota_cfg_changed = true;
            }
            if activation_stats.target_qsos > 0 {
                let ref_missing = pota_cfg.effective_my_sig_info().is_empty();
                let badge = if ref_missing {
                    format!("0/{} (Set Ref)", activation_stats.target_qsos)
                } else if activation_stats.activated {
                    format!(
                        "{}/{} ACTIVATED!",
                        activation_stats.unique_calls_today, activation_stats.target_qsos
                    )
                } else {
                    format!(
                        "{}/{} QSOs",
                        activation_stats.unique_calls_today, activation_stats.target_qsos
                    )
                };
                let (bg, fg) = if ref_missing {
                    (Color32::from_rgb(92, 66, 22), Color32::from_rgb(255, 226, 156))
                } else if activation_stats.activated {
                    (Color32::from_rgb(20, 96, 56), Color32::from_rgb(185, 255, 210))
                } else {
                    (Color32::from_rgb(30, 62, 102), Color32::from_rgb(185, 225, 255))
                };
                pill(ui, &badge, bg, fg);
                if activation_stats.p2p_count > 0 {
                    let x2x_lbl = if pota_cfg.mode == ohf_app::FieldQsoMode::Sota {
                        format!("S2S: {}", activation_stats.p2p_count)
                    } else {
                        format!("P2P: {}", activation_stats.p2p_count)
                    };
                    pill(
                        ui,
                        &x2x_lbl,
                        Color32::from_rgb(76, 48, 108),
                        Color32::from_rgb(225, 200, 255),
                    );
                }
            }
            if pota_cfg.mode != ohf_app::FieldQsoMode::Casual {
                if any_tx_in_flight {
                    self.pota_spot_confirm_until = None;
                }
                let spot_armed = !any_tx_in_flight
                    && self
                        .pota_spot_confirm_until
                        .is_some_and(|t| std::time::Instant::now() <= t);
                if !spot_armed {
                    self.pota_spot_confirm_until = None;
                }
                let spot_btn = if spot_armed {
                    egui::Button::new(
                        RichText::new("Confirm Spot (28s)")
                            .strong()
                            .color(Color32::from_rgb(255, 232, 165)),
                    )
                    .fill(Color32::from_rgb(132, 66, 16))
                } else {
                    egui::Button::new("Spot (OHFD30)")
                };
                if ui
                    .add_enabled(!any_tx_in_flight, spot_btn)
                    .on_hover_text(
                        "2-click confirmed OHFD30 Schema 5 Self-Spot (28s burst in 2500–2700 Hz sub-band with your RF frequency & park ref)",
                    )
                    .on_disabled_hover_text(&in_flight_tip)
                    .clicked()
                {
                    if spot_armed {
                        self.pota_spot_confirm_until = None;
                        let _ = self.ctrl.send_pota_ohfd_self_spot();
                    } else {
                        self.pota_spot_confirm_until = Some(
                            std::time::Instant::now() + std::time::Duration::from_secs(5),
                        );
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_secs(5));
                    }
                }
            } else {
                self.pota_spot_confirm_until = None;
            }
            if let Some(last_log) = &last_auto_logged {
                if ui
                    .small_button(format!("Undo {}", last_log.call))
                    .on_hover_text("Remove the last auto-logged QSO from the session log and ADIF file")
                    .clicked()
                {
                    self.ctrl.undo_last_auto_qso();
                }
            }
        });
        if pota_cfg_changed {
            self.ctrl.set_pota_qso_config(pota_cfg.clone());
        }

        // 4-Slot Selector + Micro-Beacon button
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Active Slot:").strong());
            for (idx, &hz) in DEFAULT_NARROW_SLOTS_HZ.iter().enumerate() {
                let sel = (active_slot - hz).abs() < 40.0;
                if ui
                    .selectable_label(sel, format!("S{} ({:.0} Hz)", idx + 1, hz))
                    .clicked()
                {
                    self.ctrl.state.lock().unwrap().active_slot_hz = hz;
                }
            }
            let wide_sel = (active_slot - USB_CARRIER_HZ).abs() < 40.0;
            if ui.selectable_label(wide_sel, "Wide (1500 Hz)").clicked() {
                self.ctrl.state.lock().unwrap().active_slot_hz = USB_CARRIER_HZ;
            }
            ui.separator();
            if ui
                .add_enabled(!any_tx_in_flight, egui::Button::new("Send Micro-Beacon"))
                .on_hover_text("Transmit a short micro-beacon on the active slot")
                .on_disabled_hover_text(&in_flight_tip)
                .clicked()
            {
                let _ = self.ctrl.send_beacon_now();
            }
            if let Some((pill_text, pill_state)) = &guidance.status_pill {
                ui.separator();
                let (bg, fg) = match pill_state {
                    ohf_app::QsoStepState::Done => {
                        (Color32::from_rgb(20, 96, 56), Color32::from_rgb(180, 255, 205))
                    }
                    ohf_app::QsoStepState::Error => {
                        (Color32::from_rgb(122, 34, 34), Color32::from_rgb(255, 200, 200))
                    }
                    ohf_app::QsoStepState::Waiting => {
                        (Color32::from_rgb(112, 74, 18), Color32::from_rgb(255, 230, 155))
                    }
                    ohf_app::QsoStepState::Active => {
                        (Color32::from_rgb(22, 72, 128), Color32::from_rgb(195, 230, 255))
                    }
                    ohf_app::QsoStepState::Upcoming => {
                        (Color32::from_rgb(38, 48, 62), Color32::from_rgb(190, 205, 220))
                    }
                };
                pill(ui, pill_text, bg, fg);
                if let Some(a) = active_fast_qso.as_ref().filter(|a| a.phase.is_in_flight()) {
                    let cancel_btn = egui::Button::new(
                        RichText::new("Cancel TX").color(Color32::from_rgb(255, 205, 205)),
                    )
                    .small()
                    .fill(Color32::from_rgb(122, 34, 34));
                    if ui
                        .add(cancel_btn)
                        .on_hover_text(
                            "Cancel this in-flight Fast-QSO burst / Chase RV3 retry in the modem",
                        )
                        .clicked()
                    {
                        self.ctrl.cancel_pending_tx(a.tx_seq, Some("DGRAM".into()));
                    }
                }
            }
        });
        if !slots_active {
            ui.horizontal_wrapped(|ui| {
                let msg = if cfg_narrow_slots {
                    "Note: 4-Slot 500 Hz RX is enabled in Setup, but the running modem is monitoring 1500 Hz only \
                     (older daemon or unsupported backend). Click 'Save & Start / Restart Modem' in Setup to apply."
                } else {
                    "Note: 4-Slot 500 Hz RX is off (RX is monitoring 1500 Hz only). \
                     Enable 4-Slot 500 Hz RX to receive replies on S1–S4."
                };
                ui.label(
                    RichText::new(msg)
                        .size(11.0)
                        .color(Color32::from_rgb(240, 200, 110)),
                );
                if !cfg_narrow_slots && ui.small_button("Enable 4-Slot RX").clicked() {
                    self.ctrl.set_narrow_slots_live(true);
                }
            });
        }

        // Guided 4-Step QSO Progression Strip (Issue #181): dims completed steps, highlights the
        // single active/next step, and shows a plain-English coach hint underneath.
        if pota_cfg.mode != ohf_app::FieldQsoMode::Casual
            || active_fast_qso.is_some()
            || !pileup.is_empty()
        {
            egui::Frame::NONE
                .fill(Color32::from_rgb(16, 22, 32))
                .stroke(egui::Stroke::new(1.0, Color32::from_rgb(42, 58, 80)))
                .corner_radius(6.0)
                .inner_margin(egui::Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("QSO Progress:")
                                .size(11.0)
                                .strong()
                                .color(Color32::from_rgb(145, 170, 198)),
                        );
                        for step in &guidance.steps {
                            let (prefix, bg, stroke_c, title_c, sub_c) = match step.state {
                                ohf_app::QsoStepState::Done => (
                                    "✓ ",
                                    Color32::from_rgb(18, 28, 36),
                                    Color32::from_rgb(38, 64, 54),
                                    Color32::from_rgb(125, 185, 148),
                                    Color32::from_rgb(95, 115, 130),
                                ),
                                ohf_app::QsoStepState::Active => (
                                    "▶ ",
                                    Color32::from_rgb(20, 56, 98),
                                    Color32::from_rgb(76, 168, 255),
                                    Color32::from_rgb(230, 244, 255),
                                    Color32::from_rgb(175, 212, 245),
                                ),
                                ohf_app::QsoStepState::Waiting => (
                                    "● ",
                                    Color32::from_rgb(64, 46, 16),
                                    Color32::from_rgb(232, 174, 62),
                                    Color32::from_rgb(255, 234, 175),
                                    Color32::from_rgb(218, 190, 128),
                                ),
                                ohf_app::QsoStepState::Error => (
                                    "! ",
                                    Color32::from_rgb(74, 24, 24),
                                    Color32::from_rgb(235, 96, 96),
                                    Color32::from_rgb(255, 212, 212),
                                    Color32::from_rgb(228, 162, 162),
                                ),
                                ohf_app::QsoStepState::Upcoming => (
                                    "",
                                    Color32::from_rgb(18, 24, 34),
                                    Color32::from_rgb(36, 46, 62),
                                    Color32::from_rgb(112, 128, 148),
                                    Color32::from_rgb(84, 98, 116),
                                ),
                            };
                            egui::Frame::NONE
                                .fill(bg)
                                .stroke(egui::Stroke::new(1.0, stroke_c))
                                .corner_radius(5.0)
                                .inner_margin(egui::Margin::symmetric(7, 3))
                                .show(ui, |ui| {
                                    ui.vertical(|ui| {
                                        ui.label(
                                            RichText::new(format!("{prefix}{}", step.title))
                                                .size(11.5)
                                                .strong()
                                                .color(title_c),
                                        );
                                        ui.label(
                                            RichText::new(&step.subtitle).size(10.0).color(sub_c),
                                        );
                                    });
                                });
                        }
                    });
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new(&guidance.coach_hint)
                            .size(11.5)
                            .color(Color32::from_rgb(208, 224, 242)),
                    );
                });
        }

        ui.separator();

        // QSO Exchange Macro & ADIF Logging Bar
        let explicit_narrow = pota_cfg.narrow_gear != ohf_app::NarrowQsoGear::Auto;
        let is_narrow_now = explicit_narrow
            || narrow_only_now
            || (active_slot - USB_CARRIER_HZ).abs() >= 40.0;
        let qso_gear_owned = if is_narrow_now {
            ohf_app::select_narrow_qso_gear(pota_cfg.narrow_gear, true, None, None)
        } else {
            rapid_qso_gear(narrow_only_now, active_slot)
        };
        let qso_gear = qso_gear_owned.as_str();
        let tu_target_call = if !self.qso_call.trim().is_empty() {
            self.qso_call.trim().to_owned()
        } else {
            active_fast_qso
                .as_ref()
                .map(|a| a.peer_call.clone())
                .unwrap_or_default()
        };
        let next_pileup_exists = !tu_target_call.is_empty()
            && pileup
                .iter()
                .any(|p| !ohf_app::same_station_callsign(&p.call, &tu_target_call));
        ui.horizontal_wrapped(|ui| {
            ui.label("Work:");
            ui.add(
                egui::TextEdit::singleline(&mut self.qso_call)
                    .desired_width(88.0)
                    .hint_text("CALLSIGN"),
            );
            ui.label("Grid:");
            ui.add(
                egui::TextEdit::singleline(&mut self.qso_grid)
                    .desired_width(58.0)
                    .hint_text("CN85"),
            );
            ui.label("Ref:");
            ui.add(
                egui::TextEdit::singleline(&mut self.qso_their_sig_info)
                    .desired_width(72.0)
                    .hint_text("SIG_INFO"),
            )
            .on_hover_text("Their park / summit reference (ADIF SIG_INFO for P2P / S2S)");
            ui.label("S:");
            ui.add(
                egui::TextEdit::singleline(&mut self.qso_rst_sent)
                    .desired_width(38.0)
                    .hint_text("+10"),
            );
            ui.label("R:");
            ui.add(
                egui::TextEdit::singleline(&mut self.qso_rst_rcvd)
                    .desired_width(38.0)
                    .hint_text("+10"),
            );
            if ui
                .add_enabled(!any_tx_in_flight, egui::Button::new("Clear"))
                .on_hover_text("Clear Work, Grid, Ref, S, R fields, cooldowns, and completed pills")
                .on_disabled_hover_text(&in_flight_tip)
                .clicked()
                && self.ctrl.clear_active_fast_qso().is_ok()
            {
                self.qso_call.clear();
                self.qso_grid.clear();
                self.qso_their_sig.clear();
                self.qso_their_sig_info.clear();
                self.qso_rst_sent.clear();
                self.qso_rst_rcvd.clear();
            }

            let primary_fill = Color32::from_rgb(26, 98, 178);
            let primary_text = Color32::from_rgb(240, 248, 255);
            let dimmed_text = Color32::from_rgb(138, 152, 170);
            let qack_on = pota_cfg.effective_quick_ack();
            let is_hunter = pota_cfg.effective_role() == ohf_app::FieldQsoRole::Hunter;

            // CQ + Field-Aware Auto-CQ (Activator / Casual); always show Stop Auto-CQ if active
            if !is_hunter {
                let cq_preview =
                    ohf_app::format_field_cq_text(&pota_cfg, &rapid_cq_tmpl, &mycall, &mygrid);
                let cq_is_next = guidance.next_action == ohf_app::FastQsoNextAction::CallCq
                    && !any_tx_in_flight;
                let cq_done = guidance.steps[0].state == ohf_app::QsoStepState::Done
                    && !cq_is_next;
                let cq_btn = if cq_is_next {
                    egui::Button::new(RichText::new("Next → CQ").strong().color(primary_text))
                        .fill(primary_fill)
                } else if cq_done {
                    egui::Button::new(RichText::new("✓ CQ").color(dimmed_text))
                } else {
                    egui::Button::new("CQ")
                };
                if ui
                    .add_enabled(!any_tx_in_flight, cq_btn)
                    .on_hover_text(format!("Transmit CQ @{active_slot:.0} Hz: {cq_preview}"))
                    .on_disabled_hover_text(&in_flight_tip)
                    .clicked()
                {
                    self.qso_call.clear();
                    self.qso_grid.clear();
                    self.qso_their_sig.clear();
                    self.qso_their_sig_info.clear();
                    self.qso_rst_sent.clear();
                    self.qso_rst_rcvd.clear();
                    self.ctrl.send_fast_qso_cq(Some(active_slot));
                }

                // Field-aware Auto-CQ right next to CQ (Issue #181)
                if !auto_cq.active {
                    let acq_btn = egui::Button::new("Auto-CQ");
                    if ui
                        .add_enabled(!any_tx_in_flight, acq_btn)
                        .on_hover_text(format!(
                            "Start periodic Field CQ every {}s on @{active_slot:.0} Hz (auto-stops on reply or in {}m)",
                            self.auto_cq_interval_sec, self.auto_cq_timeout_min
                        ))
                        .on_disabled_hover_text(&in_flight_tip)
                        .clicked()
                    {
                        self.qso_call.clear();
                        self.qso_grid.clear();
                        self.qso_their_sig.clear();
                        self.qso_their_sig_info.clear();
                        self.qso_rst_sent.clear();
                        self.qso_rst_rcvd.clear();
                        self.ctrl.start_fast_qso_auto_cq(
                            active_slot,
                            self.auto_cq_interval_sec,
                            self.auto_cq_timeout_min,
                            self.auto_cq_stop_on_reply,
                        );
                    }
                }
            }
            if auto_cq.active {
                let next_s = auto_cq.remaining_next_tx_sec();
                let stop_btn = egui::Button::new(
                    RichText::new(format!("Stop Auto-CQ (#{} · {next_s}s)", auto_cq.sent_count))
                        .strong()
                        .color(Color32::from_rgb(255, 224, 176)),
                )
                .fill(Color32::from_rgb(138, 62, 18));
                if ui
                    .add(stop_btn)
                    .on_hover_text("Stop periodic Field Auto-CQ immediately")
                    .clicked()
                {
                    self.ctrl.stop_auto_cq("Stopped from Rapid QSO");
                }
            }
            if !is_hunter {
                let acq_lbl = format!(
                    "{}s/{}m",
                    self.auto_cq_interval_sec, self.auto_cq_timeout_min
                );
                ui.menu_button(RichText::new(acq_lbl).size(11.0), |ui| {
                    ui.label(RichText::new("Rapid QSO Auto-CQ").strong());
                    ui.horizontal(|ui| {
                        ui.label("Interval (s):");
                        ui.add(
                            egui::DragValue::new(&mut self.auto_cq_interval_sec)
                                .range(15..=600)
                                .speed(5),
                        );
                    });
                    ui.horizontal(|ui| {
                        for s in [30u32, 45, 60, 90] {
                            if ui
                                .selectable_label(self.auto_cq_interval_sec == s, format!("{s}s"))
                                .clicked()
                            {
                                self.auto_cq_interval_sec = s;
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Auto-stop (m):");
                        ui.add(
                            egui::DragValue::new(&mut self.auto_cq_timeout_min)
                                .range(1..=60)
                                .speed(1),
                        );
                    });
                    ui.checkbox(
                        &mut self.auto_cq_stop_on_reply,
                        "Stop automatically on reply",
                    );
                });
            }

            // Primary Exchange / Call button with dynamic Next-Step emphasis & cooldown lock
            let hunter_cooling = is_hunter && guidance.hunter_cooldown_sec > 0;
            let hunter_awaiting_rr73 = is_hunter
                && !qack_on
                && !pota_qso_snap.hunter_awaiting_rr73_for.is_empty()
                && ohf_app::same_station_callsign(
                    &pota_qso_snap.hunter_awaiting_rr73_for,
                    &self.qso_call,
                );
            let act_cooling = !is_hunter && !qack_on && guidance.activator_cooldown_sec > 0;
            let exch_enabled = !self.qso_call.trim().is_empty()
                && !any_tx_in_flight
                && !hunter_cooling
                && !hunter_awaiting_rr73
                && !act_cooling;
            let exch_is_next =
                guidance.next_action == ohf_app::FastQsoNextAction::SendExchange && exch_enabled;
            let exch_done = if is_hunter {
                guidance.steps[1].state == ohf_app::QsoStepState::Done && !exch_is_next
            } else {
                guidance.steps[2].state == ohf_app::QsoStepState::Done && !exch_is_next
            };
            let hunter_recall_for_target = is_hunter
                && !self.qso_call.trim().is_empty()
                && ((guidance.hunter_cooldown_sec == 0
                    && !pota_qso_snap.hunter_standby_peer.is_empty()
                    && ohf_app::same_station_callsign(
                        &pota_qso_snap.hunter_standby_peer,
                        &self.qso_call,
                    ))
                    || active_fast_qso.as_ref().is_some_and(|a| {
                        ohf_app::same_station_callsign(&a.peer_call, &self.qso_call)
                            && matches!(
                                a.phase,
                                ohf_app::FastQsoAckPhase::NoAck { .. }
                                    | ohf_app::FastQsoAckPhase::Failed { .. }
                            )
                    }));
            let exch_base_label = if is_hunter {
                if hunter_cooling {
                    format!("In Queue — Wait {}s", guidance.hunter_cooldown_sec)
                } else if hunter_recall_for_target {
                    if qack_on {
                        "Re-Call (EXCH + ACK)".into()
                    } else {
                        "Re-Call (EXCH)".into()
                    }
                } else if qack_on {
                    "Call (EXCH + ACK)".into()
                } else {
                    "Call (EXCH)".into()
                }
            } else if act_cooling {
                format!("Wait {}s", guidance.activator_cooldown_sec)
            } else if qack_on {
                "EXCH + 73 (ACK)".into()
            } else if pota_cfg.mode == ohf_app::FieldQsoMode::Casual {
                "Reply".into()
            } else {
                "EXCH".into()
            };
            let exch_btn = if exch_is_next {
                egui::Button::new(
                    RichText::new(format!("Next → {exch_base_label}"))
                        .strong()
                        .color(primary_text),
                )
                .fill(primary_fill)
            } else if exch_done {
                egui::Button::new(RichText::new(format!("✓ {exch_base_label}")).color(dimmed_text))
            } else {
                egui::Button::new(exch_base_label)
            };
            let exch_disabled_tip = if hunter_awaiting_rr73 {
                format!(
                    "{} already sent their report — click Next → RR73 to confirm and log (or Clear to start over).",
                    self.qso_call.trim()
                )
            } else if hunter_cooling {
                format!(
                    "Copied by {} — stand by in their pileup queue (re-call unlocks in {}s or immediately if they call CQ again).",
                    self.qso_call.trim(),
                    guidance.hunter_cooldown_sec
                )
            } else if act_cooling {
                format!(
                    "Waiting for {}'s reply (retry unlocks in {}s or immediately on RX).",
                    self.qso_call.trim(),
                    guidance.activator_cooldown_sec
                )
            } else if any_tx_in_flight {
                in_flight_tip.clone()
            } else {
                "Select a station from the list or type a callsign in Work: first.".into()
            };
            if ui
                .add_enabled(exch_enabled, exch_btn)
                .on_hover_text(if is_hunter {
                    "Send Turn-1 exchange (your report, grid & park ref) on the Activator's slot"
                } else if qack_on {
                    "Send 2-turn EXCH + 73 with Quick-ACK + Chase RV3 (Hunter's auto-SACK completes & logs the QSO)"
                } else {
                    "Send exchange on the caller's slot"
                })
                .on_disabled_hover_text(exch_disabled_tip)
                .clicked()
            {
                let ref_trimmed = self.qso_their_sig_info.trim();
                let their_sig = if ref_trimmed.is_empty() {
                    String::new()
                } else {
                    ohf_app::infer_sig_from_ref(ref_trimmed)
                        .unwrap_or("")
                        .to_owned()
                };
                self.ctrl.send_fast_qso_turn(
                    &self.qso_call,
                    "EXCH",
                    "",
                    None,
                    None,
                    &self.qso_grid,
                    &their_sig,
                    ref_trimmed,
                    &self.qso_rst_sent,
                    &self.qso_rst_rcvd,
                );
            }

            // TU + Next (Activator pileup tail-ending)
            if !is_hunter {
                let tunext_enabled = next_pileup_exists && !any_tx_in_flight;
                let tunext_is_next =
                    guidance.next_action == ohf_app::FastQsoNextAction::SendTuNext && tunext_enabled;
                let tunext_label = match &guidance.preferred_next_call {
                    Some(nc) if next_pileup_exists => format!("TU + Next ({nc})"),
                    _ => "TU + Next".into(),
                };
                let tunext_btn = if tunext_is_next {
                    egui::Button::new(
                        RichText::new(format!("Next → {tunext_label}"))
                            .strong()
                            .color(primary_text),
                    )
                    .fill(primary_fill)
                } else {
                    egui::Button::new(tunext_label)
                };
                let tunext_disabled_tip = if any_tx_in_flight {
                    in_flight_tip.as_str()
                } else {
                    "Needs another waiting station (distinct from your current target) in the Narrow Pileup Queue to tail-end (use CQ when pileup is empty)."
                };
                if ui
                    .add_enabled(tunext_enabled, tunext_btn)
                    .on_hover_text(
                        "Tail-end TUNEXT: thank the current station and send exchange to the next non-dupe caller in 1 burst",
                    )
                    .on_disabled_hover_text(tunext_disabled_tip)
                    .clicked()
                {
                    if let Some(next_call) = self.ctrl.send_fast_qso_tu_next(&tu_target_call) {
                        if let Some(next_item) = pileup.iter().find(|p| p.call == next_call) {
                            self.qso_call = next_item.call.clone();
                            self.qso_grid = next_item.grid.clone();
                            self.qso_their_sig = next_item.sig.clone();
                            self.qso_their_sig_info = next_item.sig_info.clone();
                            self.qso_rst_sent = format!("{:+.0}", next_item.snr_db);
                            self.qso_rst_rcvd = next_item
                                .their_snr_db
                                .map(|s| format!("{s:+}"))
                                .unwrap_or_default();
                        }
                    }
                }
            }

            // RR73 (primary ONLY in classic 3-turn Hunter mode; visually subdued optional courtesy in Quick-ACK mode)
            let rr73_enabled = !self.qso_call.trim().is_empty() && !any_tx_in_flight;
            let rr73_is_next =
                guidance.next_action == ohf_app::FastQsoNextAction::SendRr73 && rr73_enabled;
            let rr73_lbl = if qack_on { "RR73 (opt)" } else { "RR73" };
            let rr73_btn = if rr73_is_next {
                egui::Button::new(
                    RichText::new(format!("Next → {rr73_lbl}"))
                        .strong()
                        .color(primary_text),
                )
                .fill(primary_fill)
            } else if qack_on {
                egui::Button::new(RichText::new(rr73_lbl).color(dimmed_text))
            } else {
                egui::Button::new(rr73_lbl)
            };
            if ui
                .add_enabled(rr73_enabled, rr73_btn)
                .on_hover_text(if qack_on {
                    "Optional courtesy RR73 (not required when Quick-ACK is ON — automatic L2 SACK already confirms the QSO)"
                } else {
                    "Send final RR73 / TU confirmation and log the QSO"
                })
                .on_disabled_hover_text(if any_tx_in_flight {
                    in_flight_tip.as_str()
                } else {
                    "Select a station from the list or type a callsign in Work: first."
                })
                .clicked()
            {
                let ref_trimmed = self.qso_their_sig_info.trim();
                let their_sig = if ref_trimmed.is_empty() {
                    String::new()
                } else {
                    ohf_app::infer_sig_from_ref(ref_trimmed)
                        .unwrap_or("")
                        .to_owned()
                };
                self.ctrl.send_fast_qso_turn(
                    &self.qso_call,
                    "TU",
                    "RR73",
                    None,
                    None,
                    &self.qso_grid,
                    &their_sig,
                    ref_trimmed,
                    &self.qso_rst_sent,
                    &self.qso_rst_rcvd,
                );
            }
            let log_btn = if pota_cfg.auto_log_on_ack && pota_cfg.mode != ohf_app::FieldQsoMode::Casual {
                egui::Button::new(RichText::new("Log ADIF").color(dimmed_text))
            } else {
                egui::Button::new("Log ADIF")
            };
            if ui
                .add_enabled(!self.qso_call.trim().is_empty(), log_btn)
                .on_hover_text("Manually append a QSO record to ADIF (Auto-Log already records confirmed QSOs)")
                .clicked()
            {
                let ref_trimmed = self.qso_their_sig_info.trim().to_ascii_uppercase();
                let their_sig = if ref_trimmed.is_empty() {
                    String::new()
                } else {
                    ohf_app::infer_sig_from_ref(&ref_trimmed)
                        .unwrap_or(pota_cfg.mode.sig_tag())
                        .to_owned()
                };
                let (log_sig, log_sig_info) = if their_sig.is_empty() || ref_trimmed.is_empty() {
                    (String::new(), String::new())
                } else {
                    (their_sig, ref_trimmed)
                };
                self.ctrl.log_qso(QsoLogEntry {
                    call: self.qso_call.trim().to_ascii_uppercase(),
                    utc: Utc::now(),
                    freq_hz: ohf_app::effective_rf_freq_hz(dial_hz, manual_freq_hz, active_slot),
                    submode: if is_narrow_now {
                        "OHF500".into()
                    } else {
                        "OHF2800".into()
                    },
                    rst_sent: self.qso_rst_sent.clone(),
                    rst_rcvd: self.qso_rst_rcvd.clone(),
                    gridsquare: self.qso_grid.clone(),
                    comment: self.qso_comment.clone(),
                    my_call: mycall.clone(),
                    my_grid: mygrid.clone(),
                    my_sig: pota_cfg.effective_my_sig(),
                    my_sig_info: pota_cfg.effective_my_sig_info(),
                    sig: log_sig,
                    sig_info: log_sig_info,
                });
            }
        });

        ui.horizontal_wrapped(|ui| {
            ui.label("CQ Msg:");
            let cq_resp = ui
                .add(
                    egui::TextEdit::singleline(&mut rapid_cq_tmpl)
                        .desired_width(240.0)
                        .hint_text(DEFAULT_RAPID_QSO_CQ),
                )
                .on_hover_text(
                    "Editable CQ text for the CQ button (saved automatically). \
                     Use {CALL} and {GRID} for automatic substitution, or enter custom text (e.g. CQ POTA US-1234 DE {CALL} {GRID}).",
                );
            if cq_resp.changed() {
                self.ctrl.state.lock().unwrap().config.rapid_qso_cq = rapid_cq_tmpl.clone();
                self.rapid_cq_dirty = true;
            }
            if cq_resp.lost_focus() && self.rapid_cq_dirty {
                self.rapid_cq_dirty = false;
                self.ctrl.save_config();
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.qso_custom_msg)
                    .desired_width(240.0)
                    .hint_text("Free-text QSO exchange on active slot..."),
            );
            if ui
                .add_enabled(
                    !any_tx_in_flight && !self.qso_custom_msg.trim().is_empty(),
                    egui::Button::new("Send QSO Burst"),
                )
                .on_hover_text("Transmit free-text QSO burst on the active slot")
                .on_disabled_hover_text(if any_tx_in_flight {
                    in_flight_tip.as_str()
                } else {
                    "Enter a free-text QSO message first."
                })
                .clicked()
            {
                let dst = if self.qso_call.trim().is_empty() {
                    "CQ"
                } else {
                    self.qso_call.trim()
                };
                let txt = std::mem::take(&mut self.qso_custom_msg);
                self.ctrl.send_dgram(
                    dst,
                    &txt,
                    StreamId::Qso as u8,
                    Some(qso_gear.into()),
                    Some(active_slot),
                );
            }
            ui.label("Note:");
            ui.add(
                egui::TextEdit::singleline(&mut self.qso_comment)
                    .desired_width(120.0)
                    .hint_text("QSO note / ref"),
            );
        });

        ui.separator();

        // Split: Left = Heard Stations (click to work), Right = Live Overheard QSO Feed + ADIF Log
        let avail = ui.available_width();
        let gap = ui.spacing().item_spacing.x;
        let left_w = ((avail - gap) * 0.48).max(240.0);
        let right_w = (avail - left_w - gap).max(200.0);
        self.show_tx_queues_bottom(ui, "rapid");

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                let h = ui.available_height().max(0.0);
                ui.horizontal_top(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(left_w, h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            if !pileup.is_empty() || pota_cfg.mode != ohf_app::FieldQsoMode::Casual {
                                ui.horizontal(|ui| {
                                    let q_lbl = if pota_cfg.effective_role()
                                        == ohf_app::FieldQsoRole::Activator
                                    {
                                        format!("Narrow Pileup Queue ({})", pileup.len())
                                    } else {
                                        format!("Heard Activators / Replies ({})", pileup.len())
                                    };
                                    ui.label(
                                        RichText::new(q_lbl)
                                            .strong()
                                            .color(Color32::from_rgb(130, 235, 195)),
                                    );
                                    if ui
                                        .add_enabled(!pileup.is_empty(), egui::Button::new("Clear").small())
                                        .clicked()
                                    {
                                        self.ctrl.clear_pota_pileup();
                                    }
                                });
                                if pileup.is_empty() {
                                    ui.label(
                                        RichText::new("Waiting for callers / CQs across S1–S4...")
                                            .size(11.0)
                                            .color(Color32::from_rgb(135, 155, 175)),
                                    );
                                } else {
                                    egui::ScrollArea::vertical()
                                        .id_salt("pota_pileup_scroll")
                                        .max_height((h * 0.42).max(90.0))
                                        .show(ui, |ui| {
                                            egui::Grid::new("pota_pileup_grid")
                                                .striped(true)
                                                .min_col_width(40.0)
                                                .show(ui, |ui| {
                                                    ui.strong("Call");
                                                    ui.strong("Slot");
                                                    ui.strong("SNR");
                                                    ui.strong("Ref");
                                                    ui.strong("Action");
                                                    ui.end_row();
                                                    for pe in &pileup {
                                                        let slot_lbl = ohf_app::narrow_slot_index(pe.carrier_hz)
                                                            .map(|n| format!("S{n}"))
                                                            .unwrap_or_else(|| format!("{:.0}", pe.carrier_hz));
                                                        ui.horizontal(|ui| {
                                                            let lbl = ui.selectable_label(
                                                                ohf_app::same_station_callsign(
                                                                    &self.qso_call,
                                                                    &pe.call,
                                                                ),
                                                                &pe.call,
                                                            );
                                                            if lbl.clicked() {
                                                                self.qso_call = pe.call.clone();
                                                                self.qso_grid = pe.grid.clone();
                                                                self.qso_their_sig = pe.sig.clone();
                                                                self.qso_their_sig_info = pe.sig_info.clone();
                                                                self.qso_rst_sent = format!("{:+.0}", pe.snr_db);
                                                                self.qso_rst_rcvd = pe
                                                                    .their_snr_db
                                                                    .map(|s| format!("{s:+}"))
                                                                    .unwrap_or_default();
                                                                let mut st = self.ctrl.state.lock().unwrap();
                                                                st.active_slot_hz = pe.carrier_hz;
                                                                if !pe.is_dupe
                                                                    && ohf_app::same_station_callsign(
                                                                        &st.pota_qso.last_completed_call,
                                                                        &pe.call,
                                                                    )
                                                                {
                                                                    st.pota_qso.clear_completed();
                                                                    if st.pota_qso.active.as_ref().is_some_and(|a| {
                                                                        ohf_app::same_station_callsign(&a.peer_call, &pe.call)
                                                                            && matches!(
                                                                                a.phase,
                                                                                ohf_app::FastQsoAckPhase::Idle
                                                                                    | ohf_app::FastQsoAckPhase::Acked { .. }
                                                                            )
                                                                    }) {
                                                                        st.pota_qso.active = None;
                                                                    }
                                                                }
                                                            }
                                                            if pe.is_dupe {
                                                                pill(
                                                                    ui,
                                                                    "DUPE",
                                                                    Color32::from_rgb(112, 52, 24),
                                                                    Color32::from_rgb(255, 215, 170),
                                                                );
                                                            }
                                                        });
                                                        ui.monospace(slot_lbl);
                                                        ui.monospace(format!("{:+.0}", pe.snr_db));
                                                        ui.monospace(if pe.sig_info.is_empty() {
                                                            pe.grid.as_str()
                                                        } else {
                                                            pe.sig_info.as_str()
                                                        });
                                                        let is_preferred_pick = guidance.next_action
                                                            == ohf_app::FastQsoNextAction::PickStation
                                                            && guidance
                                                                .preferred_next_call
                                                                .as_deref()
                                                                .is_some_and(|c| {
                                                                    ohf_app::same_station_callsign(
                                                                        c,
                                                                        &pe.call,
                                                                    )
                                                                });
                                                        let pick_lbl = if pota_cfg.effective_role()
                                                            == ohf_app::FieldQsoRole::Hunter
                                                        {
                                                            "Select"
                                                        } else {
                                                            "Work"
                                                        };
                                                        ui.horizontal(|ui| {
                                                            let pick_btn = if is_preferred_pick {
                                                                egui::Button::new(
                                                                    RichText::new(pick_lbl)
                                                                        .strong()
                                                                        .color(Color32::from_rgb(
                                                                            240, 248, 255,
                                                                        )),
                                                                )
                                                                .small()
                                                                .fill(Color32::from_rgb(
                                                                    26, 98, 178,
                                                                ))
                                                            } else {
                                                                egui::Button::new(pick_lbl).small()
                                                            };
                                                            if ui
                                                                .add(pick_btn)
                                                                .on_hover_text(
                                                                    "Load station into Work / Grid / Ref / S / R and snap slot (does not transmit yet)",
                                                                )
                                                                .clicked()
                                                            {
                                                                self.qso_call = pe.call.clone();
                                                                self.qso_grid = pe.grid.clone();
                                                                self.qso_their_sig = pe.sig.clone();
                                                                self.qso_their_sig_info =
                                                                    pe.sig_info.clone();
                                                                self.qso_rst_sent =
                                                                    format!("{:+.0}", pe.snr_db);
                                                                self.qso_rst_rcvd = pe
                                                                    .their_snr_db
                                                                    .map(|s| format!("{s:+}"))
                                                                    .unwrap_or_default();
                                                                let mut st = self
                                                                    .ctrl
                                                                    .state
                                                                    .lock()
                                                                    .unwrap();
                                                                st.active_slot_hz = pe.carrier_hz;
                                                                if !pe.is_dupe
                                                                    && ohf_app::same_station_callsign(
                                                                        &st.pota_qso.last_completed_call,
                                                                        &pe.call,
                                                                    )
                                                                {
                                                                    st.pota_qso.clear_completed();
                                                                    if st.pota_qso.active.as_ref().is_some_and(|a| {
                                                                        ohf_app::same_station_callsign(&a.peer_call, &pe.call)
                                                                            && matches!(
                                                                                a.phase,
                                                                                ohf_app::FastQsoAckPhase::Idle
                                                                                    | ohf_app::FastQsoAckPhase::Acked { .. }
                                                                            )
                                                                    }) {
                                                                        st.pota_qso.active = None;
                                                                    }
                                                                }
                                                            }
                                                            if ui
                                                                .small_button("×")
                                                                .on_hover_text(format!(
                                                                    "Dismiss {} from the queue (e.g., skip a persistent dupe)",
                                                                    pe.call
                                                                ))
                                                                .clicked()
                                                            {
                                                                if ohf_app::same_station_callsign(
                                                                    &self.qso_call,
                                                                    &pe.call,
                                                                ) {
                                                                    self.qso_call.clear();
                                                                    self.qso_grid.clear();
                                                                    self.qso_their_sig.clear();
                                                                    self.qso_their_sig_info.clear();
                                                                    self.qso_rst_sent.clear();
                                                                    self.qso_rst_rcvd.clear();
                                                                }
                                                                self.ctrl
                                                                    .dismiss_pota_pileup_call(&pe.call);
                                                            }
                                                        });
                                                        ui.end_row();
                                                    }
                                                });
                                        });
                                }
                                ui.separator();
                            }
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "Heard Stations ({}) — double-click to populate Work & Peer",
                                        heard.len()
                                    ))
                                    .strong(),
                                );
                                if ui
                                    .add_enabled(!heard.is_empty(), egui::Button::new("Clear").small())
                                    .on_hover_text("Clear the Heard Stations list")
                                    .clicked()
                                {
                                    self.ctrl.clear_heard();
                                    self.selected_heard = None;
                                }
                            });
                            egui::ScrollArea::vertical()
                                .id_salt("heard_scroll")
                                .max_height(ui.available_height().max(16.0))
                                .show(ui, |ui| {
                        egui::Grid::new("heard_grid")
                            .striped(true)
                            .min_col_width(48.0)
                            .show(ui, |ui| {
                                ui.strong("Call");
                                ui.strong("Slot");
                                ui.strong("Gear");
                                ui.strong("SNR");
                                ui.strong("Grid");
                                ui.strong("Age");
                                ui.end_row();
                                for hst in &heard {
                                    let age = (Utc::now() - hst.last_seen).num_seconds().max(0);
                                    let is_sel = self
                                        .selected_heard
                                        .as_deref()
                                        .map(|s| s == hst.callsign)
                                        .unwrap_or(false);
                                    let r_call = ui
                                        .selectable_label(is_sel, &hst.callsign)
                                        .on_hover_text("Double-click to set Work & Peer");
                                    let r_slot = ui.selectable_label(is_sel, format!("{:.0}", hst.carrier_hz));
                                    let r_gear = ui.selectable_label(is_sel, &hst.gear);
                                    let r_snr = ui.selectable_label(is_sel, format!("{:+.1}", hst.snr_db));
                                    let r_grid = ui.selectable_label(is_sel, &hst.grid);
                                    let r_age = ui.selectable_label(is_sel, format!("{age}s"));
                                    let clicked = r_call.clicked()
                                        || r_slot.clicked()
                                        || r_gear.clicked()
                                        || r_snr.clicked()
                                        || r_grid.clicked()
                                        || r_age.clicked();
                                    let dbl = r_call.double_clicked()
                                        || r_slot.double_clicked()
                                        || r_gear.double_clicked()
                                        || r_snr.double_clicked()
                                        || r_grid.double_clicked()
                                        || r_age.double_clicked();
                                    if clicked {
                                        self.selected_heard = Some(hst.callsign.clone());
                                    }
                                    if dbl {
                                        self.selected_heard = Some(hst.callsign.clone());
                                        self.qso_call = hst.callsign.clone();
                                        self.qso_grid = hst.grid.clone();
                                        self.qso_rst_sent = format!("{:+.0}", hst.snr_db);
                                        if let Some(pe) = pileup.iter().find(|p| {
                                            ohf_app::same_station_callsign(&p.call, &hst.callsign)
                                        }) {
                                            self.qso_their_sig = pe.sig.clone();
                                            self.qso_their_sig_info = pe.sig_info.clone();
                                            self.qso_rst_rcvd = pe
                                                .their_snr_db
                                                .map(|s| format!("{s:+}"))
                                                .unwrap_or_default();
                                        } else {
                                            self.qso_their_sig.clear();
                                            self.qso_their_sig_info.clear();
                                            self.qso_rst_rcvd.clear();
                                        }
                                        if !self.was_connected {
                                            self.connect_peer_input = hst.callsign.clone();
                                        }
                                        self.ctrl.state.lock().unwrap().active_slot_hz = hst.carrier_hz;
                                    }
                                    ui.end_row();
                                }
                            });
                    });
                        },
                    );

                    ui.allocate_ui_with_layout(
                        egui::vec2(right_w, h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.label(
                                RichText::new(format!("Live 4-Slot Activity & Logged QSOs ({})", qso_log.len()))
                                    .strong(),
                            );
                            egui::ScrollArea::vertical()
                                .id_salt("qso_feed_scroll")
                                .stick_to_bottom(true)
                                .max_height(ui.available_height().max(16.0))
                                .show(ui, |ui| {
                        for item in &feed {
                            ui.horizontal_wrapped(|ui| {
                                let freq_part = format_rf_freq_mhz(item.rf_freq_hz)
                                    .map(|f| format!(" {f}"))
                                    .unwrap_or_default();
                                ui.label(
                                    RichText::new(format!(
                                        "{}{} @{:.0} {} {:+.0}dB",
                                        item.utc.format("%H:%M:%S"),
                                        freq_part,
                                        item.carrier_hz,
                                        item.gear,
                                        item.snr_db.unwrap_or(0.0)
                                    ))
                                    .monospace()
                                    .size(10.5)
                                    .color(Color32::from_rgb(130, 155, 180)),
                                );
                                let src_resp = ui.add(
                                    egui::Label::new(
                                        RichText::new(format!("{} -> {}", item.src, item.dst))
                                            .strong()
                                            .color(if item.addressed_to_us {
                                                Color32::from_rgb(120, 245, 175)
                                            } else {
                                                Color32::from_rgb(120, 200, 245)
                                            }),
                                    )
                                    .sense(egui::Sense::click()),
                                );
                                if src_resp.double_clicked() {
                                    self.qso_call = item.src.clone();
                                    if let Some(s) = item.snr_db {
                                        self.qso_rst_sent = format!("{s:+.0}");
                                    } else {
                                        self.qso_rst_sent.clear();
                                    }
                                    if let Some(pe) = pileup.iter().find(|p| {
                                        ohf_app::same_station_callsign(&p.call, &item.src)
                                    }) {
                                        self.qso_grid = pe.grid.clone();
                                        self.qso_their_sig = pe.sig.clone();
                                        self.qso_their_sig_info = pe.sig_info.clone();
                                        self.qso_rst_rcvd = pe
                                            .their_snr_db
                                            .map(|s| format!("{s:+}"))
                                            .unwrap_or_default();
                                    } else {
                                        self.qso_grid.clear();
                                        self.qso_their_sig.clear();
                                        self.qso_their_sig_info.clear();
                                        self.qso_rst_rcvd.clear();
                                    }
                                    if !self.was_connected {
                                        self.connect_peer_input = item.src.clone();
                                    }
                                    self.ctrl.state.lock().unwrap().active_slot_hz = item.carrier_hz;
                                }
                                ui.label(&item.text);
                            });
                        }
                    });
                        },
                    );
                });
            });
    }

    fn show_roundtable_tab(&mut self, ui: &mut egui::Ui) {
        let (
            joined_groups,
            relay_enabled,
            relay_tx_count,
            unattended,
            nav_sec,
            nav_src,
            csma_sec,
            tg_feed,
            bulletins,
        ) = {
            let st = self.ctrl.state.lock().unwrap();
            let ls = st.link_status.as_ref();
            (
                ls.map(|s| s.joined_talkgroups.clone()).unwrap_or_default(),
                ls.map(|s| s.relay_enabled).unwrap_or(false),
                ls.map(|s| s.relay_tx_count).unwrap_or(0),
                ls.map(|s| s.unattended).unwrap_or(false),
                ls.map(|s| s.nav_remaining_sec).unwrap_or(0.0),
                ls.and_then(|s| s.nav_source.clone()),
                ls.map(|s| s.csma_backoff_sec).unwrap_or(0.0),
                st.talkgroup_feed.iter().cloned().collect::<Vec<_>>(),
                st.bulletins.clone(),
            )
        };

        // Shared-channel MAC strip
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Shared-Channel MAC:").strong());
            if nav_sec > 0.05 {
                let src_s = nav_src.as_deref().unwrap_or("third-party");
                pill(
                    ui,
                    &format!("NAV {:.1}s ({src_s})", nav_sec),
                    Color32::from_rgb(130, 74, 16),
                    Color32::from_rgb(255, 224, 150),
                );
            } else if csma_sec > 0.05 {
                pill(
                    ui,
                    &format!("CSMA Backoff {:.1}s", csma_sec),
                    Color32::from_rgb(30, 76, 118),
                    Color32::from_rgb(185, 230, 255),
                );
            } else {
                pill(
                    ui,
                    "Channel Clear (NAV 0.0s)",
                    Color32::from_rgb(22, 68, 56),
                    Color32::from_rgb(130, 240, 200),
                );
            }
            ui.separator();
            let mut rel = relay_enabled;
            let rel_cb = ui
                .add_enabled(
                    !unattended,
                    egui::Checkbox::new(&mut rel, "1-Hop Auto-Relay (Attended)"),
                )
                .on_hover_text(
                    "Attended-only 1-hop skip-zone relay for joined #TALKGROUPs. \
                     Re-transmits under your own callsign (§ 97.119) with randomized backoff \
                     and automatic suppression if another station relays first. Hard-blocked in --unattended mode.",
                );
            if rel_cb.changed() {
                self.ctrl.set_relay_enabled(rel);
            }
            ui.label(
                RichText::new(format!("Relayed: {relay_tx_count}"))
                    .small()
                    .color(Color32::from_rgb(175, 190, 210)),
            );
            if ui
                .add_enabled(!unattended, egui::Button::new("Relay Last").small())
                .on_hover_text("Manually relay the most recent direct #TALKGROUP message (1-hop, attended-only).")
                .clicked()
            {
                let g = if self.tg_active_target.trim().is_empty() {
                    None
                } else {
                    Some(self.tg_active_target.trim().to_owned())
                };
                self.ctrl.relay_last_talkgroup(g);
            }
        });
        ui.separator();

        ui.columns(2, |cols| {
            // ---------------- Left column: #TALKGROUP Roundtable ----------------
            cols[0].heading("#TALKGROUP Roundtable");
            cols[0].horizontal(|ui| {
                ui.label("Join:");
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.tg_join_input)
                        .hint_text("#PNWNET")
                        .desired_width(120.0),
                );
                let submit = ui.button("Join").clicked()
                    || (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                if submit && !self.tg_join_input.trim().is_empty() {
                    let g = self.tg_join_input.trim().to_owned();
                    self.ctrl.join_talkgroup(&g);
                    let norm = if g.starts_with('#') {
                        g.to_ascii_uppercase()
                    } else {
                        format!("#{}", g.to_ascii_uppercase())
                    };
                    self.tg_active_target = norm.clone();
                    self.bul_dst_input = norm;
                    self.tg_join_input.clear();
                }
            });

            cols[0].horizontal_wrapped(|ui| {
                if joined_groups.is_empty() {
                    ui.label(
                        RichText::new("No talkgroups joined yet — join e.g. #PNWNET above.")
                            .small()
                            .color(Color32::from_rgb(160, 170, 185)),
                    );
                } else {
                    for g in &joined_groups {
                        let selected = self.tg_active_target.eq_ignore_ascii_case(g);
                        let btn = egui::Button::new(RichText::new(g).strong().color(if selected {
                            Color32::BLACK
                        } else {
                            Color32::from_rgb(190, 230, 255)
                        }))
                        .fill(if selected {
                            Color32::from_rgb(95, 200, 255)
                        } else {
                            Color32::from_rgb(35, 50, 72)
                        })
                        .small();
                        if ui.add(btn).clicked() {
                            self.tg_active_target = g.clone();
                            self.bul_dst_input = g.clone();
                        }
                        if ui
                            .small_button("×")
                            .on_hover_text(format!("Leave {g}"))
                            .clicked()
                        {
                            self.ctrl.leave_talkgroup(g);
                        }
                    }
                }
            });

            cols[0].add_space(4.0);
            let feed_h = (cols[0].available_height() - 42.0).max(120.0);
            egui::Frame::group(cols[0].style())
                .fill(Color32::from_rgb(14, 18, 26))
                .show(&mut cols[0], |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("roundtable_tg_feed")
                        .max_height(feed_h)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            if tg_feed.is_empty() {
                                ui.label(
                                    RichText::new("Waiting for #TALKGROUP roundtable traffic...")
                                        .italics()
                                        .color(Color32::from_rgb(130, 145, 165)),
                                );
                            }
                            for m in &tg_feed {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(m.ts.format("%H:%M:%S").to_string())
                                            .monospace()
                                            .small()
                                            .color(Color32::from_rgb(120, 132, 150)),
                                    );
                                    ui.label(
                                        RichText::new(&m.group)
                                            .monospace()
                                            .strong()
                                            .color(Color32::from_rgb(110, 210, 255)),
                                    );
                                    let orig_color = if m.outgoing {
                                        Color32::from_rgb(120, 235, 175)
                                    } else {
                                        Color32::from_rgb(245, 215, 130)
                                    };
                                    ui.label(RichText::new(&m.orig).strong().color(orig_color));
                                    if let Some(ref via) = m.via {
                                        ui.label(
                                            RichText::new(format!("(via {via})"))
                                                .small()
                                                .color(Color32::from_rgb(255, 175, 90)),
                                        );
                                    }
                                    if let Some(snr) = m.snr_db {
                                        ui.label(
                                            RichText::new(format!("[{snr:+.1} dB]"))
                                                .small()
                                                .color(Color32::from_rgb(145, 160, 180)),
                                        );
                                    }
                                    ui.label(&m.text);
                                });
                            }
                        });
                });

            cols[0].add_space(4.0);
            cols[0].horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.tg_active_target)
                        .hint_text("#PNWNET")
                        .desired_width(92.0),
                );
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.tg_msg_input)
                        .hint_text("Type roundtable message...")
                        .desired_width((ui.available_width() - 62.0).max(80.0)),
                );
                let rt_in_flight = self
                    .ctrl
                    .state
                    .lock()
                    .unwrap()
                    .pota_qso
                    .in_flight_peer()
                    .map(str::to_owned);
                let send_btn = ui
                    .add_enabled(rt_in_flight.is_none(), egui::Button::new("Send"))
                    .on_disabled_hover_text(
                        rt_in_flight
                            .as_deref()
                            .map(|p| {
                                format!(
                                    "Fast-QSO TX / Chase RV3 ACK wait to {p} is in progress — wait for ACK/timeout or cancel TX first."
                                )
                            })
                            .unwrap_or_default(),
                    );
                let send = send_btn.clicked()
                    || (rt_in_flight.is_none()
                        && resp.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                if send && !self.tg_msg_input.trim().is_empty() {
                    let target = self.tg_active_target.trim().to_owned();
                    let msg = self.tg_msg_input.trim().to_owned();
                    if self.ctrl.send_talkgroup_chat(&target, &msg, None, None).is_ok() {
                        self.tg_msg_input.clear();
                    }
                }
            });

            // ---------------- Right column: FLAMP-Style Multicast Bulletins ----------------
            cols[1].heading("FLAMP-Style Multicast Bulletins (<= 64 KiB)");
            egui::Frame::group(cols[1].style()).show(&mut cols[1], |ui| {
                ui.horizontal(|ui| {
                    ui.label("To:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.bul_dst_input)
                            .hint_text("#PNWNET / QST")
                            .desired_width(96.0),
                    );
                    ui.label("Title:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.bul_title_input)
                            .hint_text("net-report.txt")
                            .desired_width(130.0),
                    );
                    ui.checkbox(&mut self.bul_compress, "zstd");
                });
                ui.add(
                    egui::TextEdit::multiline(&mut self.bul_body_input)
                        .hint_text("Enter bulletin text to multicast in numbered blocks...")
                        .desired_rows(3)
                        .desired_width(f32::INFINITY),
                );
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!unattended, egui::Button::new("Send Text Bulletin"))
                        .on_disabled_hover_text("Multicast bulletin TX is attended-only (--unattended mode).")
                        .clicked()
                        && !self.bul_body_input.trim().is_empty()
                    {
                        let dst = if self.bul_dst_input.trim().is_empty() {
                            "QST".to_owned()
                        } else {
                            self.bul_dst_input.trim().to_owned()
                        };
                        let title = if self.bul_title_input.trim().is_empty() {
                            "bulletin.txt".to_owned()
                        } else {
                            self.bul_title_input.trim().to_owned()
                        };
                        let bytes = self.bul_body_input.as_bytes().to_vec();
                        if self
                            .ctrl
                            .send_bulletin(&dst, &title, bytes, None, self.bul_compress, None)
                            .is_ok()
                        {
                            self.bul_body_input.clear();
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.bul_file_input)
                            .hint_text("Or file path (<= 64 KiB)")
                            .desired_width((ui.available_width() - 165.0).max(120.0)),
                    );
                    if ui.small_button("Browse…").clicked() {
                        if let Some(p) = rfd::FileDialog::new().pick_file() {
                            self.bul_file_input = p.to_string_lossy().into_owned();
                        }
                    }
                    if ui
                        .add_enabled(!unattended, egui::Button::new("Send File").small())
                        .on_disabled_hover_text("Multicast bulletin TX is attended-only (--unattended mode).")
                        .clicked()
                        && !self.bul_file_input.trim().is_empty()
                    {
                        let dst = if self.bul_dst_input.trim().is_empty() {
                            "QST".to_owned()
                        } else {
                            self.bul_dst_input.trim().to_owned()
                        };
                        let path = PathBuf::from(self.bul_file_input.trim());
                        self.ctrl
                            .send_bulletin_file(&dst, &path, None, self.bul_compress, None);
                    }
                });
            });

            cols[1].add_space(4.0);
            cols[1].label(RichText::new("Active & Received Bulletins").strong());
            egui::ScrollArea::vertical()
                .id_salt("roundtable_bulletins")
                .show(&mut cols[1], |ui| {
                    if bulletins.is_empty() {
                        ui.label(
                            RichText::new("No active bulletins yet.")
                                .italics()
                                .color(Color32::from_rgb(130, 145, 165)),
                        );
                    }
                    for b in bulletins.iter().rev() {
                        egui::Frame::group(ui.style())
                            .fill(Color32::from_rgb(18, 22, 32))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(format!("[#{}]", b.bid))
                                            .monospace()
                                            .strong()
                                            .color(Color32::from_rgb(110, 210, 255)),
                                    );
                                    let title = if b.title.is_empty() {
                                        "(awaiting header)"
                                    } else {
                                        b.title.as_str()
                                    };
                                    ui.label(RichText::new(title).strong());
                                });
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(format!("{} -> {}", b.orig, b.dst))
                                            .small()
                                            .color(Color32::from_rgb(175, 188, 208)),
                                    );
                                    let blk_text = if b.total_blocks > 0 {
                                        format!("{}/{} blks", b.received_blocks, b.total_blocks)
                                    } else {
                                        format!("{} blks", b.received_blocks)
                                    };
                                    ui.label(RichText::new(blk_text).monospace().small());
                                    if b.phase == "complete" {
                                        match b.sha_ok {
                                            Some(true) => {
                                                pill(
                                                    ui,
                                                    "SHA OK",
                                                    Color32::from_rgb(20, 95, 55),
                                                    Color32::from_rgb(165, 250, 195),
                                                );
                                            }
                                            Some(false) => {
                                                pill(
                                                    ui,
                                                    "SHA MISMATCH",
                                                    Color32::from_rgb(145, 30, 30),
                                                    Color32::WHITE,
                                                );
                                            }
                                            None => {}
                                        }
                                    } else if b.phase == "tx_started" {
                                        pill(
                                            ui,
                                            "TX",
                                            Color32::from_rgb(35, 70, 120),
                                            Color32::from_rgb(195, 225, 255),
                                        );
                                    }
                                });

                                if !b.missing_blocks.is_empty() || b.want_header {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "Missing: {:?}{}",
                                                b.missing_blocks,
                                                if b.want_header { " (+ header)" } else { "" }
                                            ))
                                            .small()
                                            .color(Color32::from_rgb(255, 200, 110)),
                                        );
                                        if !b.outgoing
                                            && b.phase != "complete"
                                            && ui
                                                .add_enabled(!unattended, egui::Button::new("Request Fills").small())
                                                .on_disabled_hover_text("Bulletin fill requests are attended-only (--unattended mode).")
                                                .clicked()
                                        {
                                            let dst = if !b.dst.trim().is_empty() {
                                                b.dst.trim().to_owned()
                                            } else if !self.tg_active_target.trim().is_empty() {
                                                self.tg_active_target.trim().to_owned()
                                            } else if !self.bul_dst_input.trim().is_empty() {
                                                self.bul_dst_input.trim().to_owned()
                                            } else {
                                                "QST".to_owned()
                                            };
                                            self.ctrl.request_bulletin_fills(
                                                &b.orig, b.bid, &dst, None, None,
                                            );
                                        }
                                    });
                                }

                                if !b.pending_fill_requesters.is_empty() {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "Fill req from {}: {:?}",
                                                b.pending_fill_requesters.join(", "),
                                                b.pending_fill_blocks
                                            ))
                                            .small()
                                            .color(Color32::from_rgb(255, 175, 95)),
                                        );
                                        if ui
                                            .add_enabled(
                                                !unattended,
                                                egui::Button::new("Send Fills").small(),
                                            )
                                            .clicked()
                                        {
                                            self.ctrl.send_bulletin_fills(
                                                b.bid, Some(b.orig.clone()), None, vec![], false, None, None,
                                            );
                                        }
                                    });
                                } else if b.outgoing || b.phase == "complete" {
                                    ui.horizontal(|ui| {
                                        if ui
                                            .add_enabled(
                                                !unattended,
                                                egui::Button::new("Rebroadcast All").small(),
                                            )
                                            .clicked()
                                        {
                                            let all_blks: Vec<u16> = (0..b.total_blocks).collect();
                                            self.ctrl.send_bulletin_fills(
                                                b.bid, Some(b.orig.clone()), None, all_blks, true, None, None,
                                            );
                                        }
                                    });
                                }

                                if let Some(ref p) = b.saved_path {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(format!("Saved: {p}"))
                                                .small()
                                                .color(Color32::from_rgb(135, 225, 175)),
                                        );
                                        if ui.small_button("Open").clicked() {
                                            open_in_file_manager(p);
                                        }
                                    });
                                }
                                if let Some(ref prev) = b.preview_text {
                                    ui.label(
                                        RichText::new(prev)
                                            .small()
                                            .color(Color32::from_rgb(210, 220, 235)),
                                    );
                                }
                                if let Some(ref err) = b.error {
                                    ui.label(
                                        RichText::new(format!("Error: {err}"))
                                            .small()
                                            .color(Color32::from_rgb(255, 120, 120)),
                                    );
                                }
                            });
                    }
                });
        });
    }

    fn show_winlink_tab(&mut self, ui: &mut egui::Ui) {
        let (
            enabled,
            cfg_ctrl_p,
            cfg_data_p,
            live_ctrl_p,
            live_data_p,
            wl_pending_restart,
            wl_listening_live,
            kiss_en,
            cfg_kiss_p,
            live_kiss_p,
            kiss_pending_restart,
            connected,
            buf_b,
            conflict_warn,
            is_managed_local,
            lifecycle_busy,
            tx_active,
            qso_active,
            active_cfg_path,
            is_portable,
        ) = {
            let st = self.ctrl.state.lock().unwrap();
            let (lc, ld, wl_pend) = st.displayed_winlink_ports();
            let (lk, k_pend) = st.displayed_kiss_port();
            (
                st.config.winlink_enabled,
                st.config.winlink_ctrl_port,
                st.config.winlink_data_port,
                lc,
                ld,
                wl_pend,
                st.is_winlink_listening_live(),
                st.config.kiss_enabled,
                st.config.kiss_port,
                lk,
                k_pend,
                st.winlink_connected,
                st.winlink_buffer_bytes,
                st.config.tnc_port_conflict_warning(),
                st.config.daemon_mode == DaemonMode::ManagedLocal,
                st.lifecycle_busy,
                st.is_tx_active(),
                st.winlink_connected
                    || st.link_status.as_ref().is_some_and(|ls| ls.state != "IDLE"),
                st.active_config_path().to_string_lossy().to_string(),
                st.portable_dir.is_some(),
            )
        };
        let mut restart_modem = false;

        egui::ScrollArea::vertical().id_salt("tnc_scroll").show(ui, |ui| {
            let kiss_hdr = live_kiss_p
                .map(|p| format!(":{p}"))
                .unwrap_or_else(|| format!(":{cfg_kiss_p} off"));
            ui.heading(format!(
                "TNC Bridges — Winlink / Pat / BPQ32 (:{live_ctrl_p}/:{live_data_p}) & KISS ({kiss_hdr})"
            ));
            ui.add_space(6.0);
            if let Some(ref warn) = conflict_warn {
                ui.colored_label(Color32::from_rgb(245, 195, 70), format!("Warning: {warn}"));
                ui.add_space(4.0);
            }

            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label(RichText::new("1. VARA-HF Compatible TCP TNC (Pat, Winlink Express, BPQ32, VarAC, RadioMail)").strong());
                let mut en = enabled;
                if ui
                    .checkbox(&mut en, "Enable VARA-HF compatible TCP TNC Shim (applies on daemon restart)")
                    .changed()
                {
                    {
                        let mut st = self.ctrl.state.lock().unwrap();
                        st.config.winlink_enabled = en;
                    }
                    self.ctrl.save_config();
                }

                ui.add_space(4.0);
                let mut w_ctrl = cfg_ctrl_p;
                let mut w_data = cfg_data_p;
                let mut w_ctrl_changed = false;
                let mut w_data_changed = false;
                ui.horizontal(|ui| {
                    ui.strong("Control Port (127.0.0.1):");
                    w_ctrl_changed = ui
                        .add(
                            egui::DragValue::new(&mut w_ctrl)
                                .range(1024..=65534)
                                .speed(0.25)
                                .update_while_editing(false),
                        )
                        .on_hover_text(
                            "TCP Control port for VARA-HF clients (e.g., 8300, 8310, 8320 for multi-TRX gateways). \
                             Data port follows Control+1 automatically unless customized. Press Enter then click 'Restart Modem Now' to apply.",
                        )
                        .changed();
                    ui.strong("Data Port:");
                    w_data_changed = ui
                        .add(
                            egui::DragValue::new(&mut w_data)
                                .range(1024..=65535)
                                .speed(0.25)
                                .update_while_editing(false),
                        )
                        .on_hover_text(
                            "TCP Data port (VARA-HF convention is Control+1). Press Enter then click 'Restart Modem Now' to apply.",
                        )
                        .changed();
                    ui.separator();
                    ui.strong("Client:");
                    ui.label(if connected {
                        format!("Connected (:{live_ctrl_p}/:{live_data_p})")
                    } else if wl_listening_live {
                        format!("Listening on :{live_ctrl_p}/:{live_data_p} (idle)")
                    } else {
                        "Not listening".to_owned()
                    });
                    ui.separator();
                    ui.strong("In-Flight Buffer:");
                    ui.monospace(format!("{buf_b} bytes"));
                });
                if wl_pending_restart {
                    let pending_txt = if enabled {
                        format!(
                            "Pending modem restart: saved :{cfg_ctrl_p}/:{cfg_data_p} (daemon currently {}).",
                            if wl_listening_live {
                                format!("bound to :{live_ctrl_p}/:{live_data_p}")
                            } else {
                                "not listening — port may be in use by another instance or disabled".to_owned()
                            }
                        )
                    } else {
                        format!(
                            "Pending modem restart: Winlink TNC disabled in config (daemon still listening on :{live_ctrl_p}/:{live_data_p})."
                        )
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(Color32::from_rgb(245, 195, 70), pending_txt);
                        if is_managed_local {
                            let can_restart = !lifecycle_busy && conflict_warn.is_none() && !tx_active;
                            let disabled_reason = if tx_active {
                                "Disabled while transmitting or calibrating TX"
                            } else if conflict_warn.is_some() {
                                "Resolve the TCP port conflict warning above before restarting"
                            } else {
                                "Modem start/stop transition is already in progress"
                            };
                            let active_tip = if qso_active {
                                "Restart local ohf-modemd with the saved TCP ports (disconnects any active link/Winlink session)"
                            } else {
                                "Restart local ohf-modemd so the saved TCP ports take effect immediately"
                            };
                            if ui
                                .add_enabled(
                                    can_restart,
                                    egui::Button::new(if lifecycle_busy {
                                        "Restarting..."
                                    } else {
                                        "Restart Modem Now"
                                    })
                                    .small(),
                                )
                                .on_hover_text(active_tip)
                                .on_disabled_hover_text(disabled_reason)
                                .clicked()
                            {
                                restart_modem = true;
                            }
                        }
                    });
                }
                if w_ctrl_changed || w_data_changed {
                    let mut saved = false;
                    {
                        let mut st = self.ctrl.state.lock().unwrap();
                        let mut last_err: Option<String> = None;
                        if w_ctrl_changed {
                            match st.config.set_winlink_ctrl_port(w_ctrl) {
                                Ok(()) => saved = true,
                                Err(e) => last_err = Some(e),
                            }
                        }
                        if w_data_changed {
                            match st.config.set_winlink_data_port(w_data) {
                                Ok(()) => saved = true,
                                Err(e) => last_err = Some(e),
                            }
                        }
                        if let Some(e) = last_err {
                            st.set_last_notice(e);
                        } else if saved {
                            let msg = format!(
                                "Winlink TCP ports set to :{}/:{} (restart modem to apply).",
                                st.config.winlink_ctrl_port, st.config.winlink_data_port
                            );
                            st.set_last_notice(msg);
                        }
                    }
                    if saved {
                        self.ctrl.save_config();
                    }
                }
                let ptt_vox_label = PttKind::Vox.label_for_winlink_port(live_ctrl_p);
                ui.label(
                    RichText::new(format!(
                        "Supports MYCALL, LISTEN (ON/OFF/CQ), CONNECT, DISCONNECT, ABORT, BW500/2300/2750, \
                         PING/PONG, PENDING/CANCELPENDING, IAMALIVE, SN, BITRATE, BUFFER, BUSY, and PTT ON/OFF. \
                         For multi-TRX gateways, either launch with `--profile <name>` OR drop an empty `portable.txt` (or `client.toml`) into each copied folder for VARA-style isolated config & ports. \
                         If your client app controls CAT/PTT directly, pick '{ptt_vox_label}' in Setup."
                    ))
                    .size(11.0)
                    .color(Color32::from_rgb(160, 185, 210)),
                );
                let cfg_tag = if is_portable { " [Portable]" } else { "" };
                ui.label(
                    RichText::new(format!("Active config{cfg_tag}: {active_cfg_path}"))
                        .monospace()
                        .size(10.5)
                        .color(Color32::from_rgb(135, 155, 175)),
                );
                ui.add_space(4.0);
                let snippet_hdr = if wl_pending_restart && wl_listening_live {
                    format!(
                        "Pat (`pat configure`) snippet under `varahf` (currently bound :{live_ctrl_p}; restart modem for :{cfg_ctrl_p}):"
                    )
                } else {
                    "Pat (`pat configure`) snippet under `varahf`:".to_owned()
                };
                ui.label(snippet_hdr);
                let snippet = format!(
                    "{{\n  \"varahf\": {{\n    \"addr\": \"127.0.0.1:{live_ctrl_p}\",\n    \"bandwidth\": 2750\n  }}\n}}"
                );
                let mut readonly = snippet.clone();
                ui.add(
                    egui::TextEdit::multiline(&mut readonly)
                        .code_editor()
                        .desired_rows(5)
                        .desired_width(360.0),
                );
            });

            ui.add_space(8.0);

            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label(RichText::new("2. Optional KISS-over-TCP TNC (APRSISCE/32, PinPoint, YAAC, BPQ32 KISS)").strong());
                let mut k_en = kiss_en;
                let mut k_port = cfg_kiss_p;
                let mut k_en_changed = false;
                let mut k_port_changed = false;
                ui.horizontal(|ui| {
                    k_en_changed = ui
                        .checkbox(&mut k_en, "Enable KISS-over-TCP Server (applies on daemon restart)")
                        .changed();
                    ui.separator();
                    ui.label("Port:");
                    k_port_changed = ui
                        .add(
                            egui::DragValue::new(&mut k_port)
                                .range(1024..=65535)
                                .speed(0.25)
                                .update_while_editing(false),
                        )
                        .changed();
                });
                if kiss_pending_restart {
                    let pending_k = match (live_kiss_p, kiss_en) {
                        (Some(live), true) => format!(
                            "Pending modem restart: saved KISS :{cfg_kiss_p} (daemon currently bound to :{live})."
                        ),
                        (Some(live), false) => format!(
                            "Pending modem restart: KISS disabled in config (daemon still listening on :{live})."
                        ),
                        (None, true) => format!(
                            "Pending modem restart: KISS enabled on :{cfg_kiss_p} (not listening yet)."
                        ),
                        (None, false) => String::new(),
                    };
                    if !pending_k.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            ui.colored_label(Color32::from_rgb(245, 195, 70), pending_k);
                            if is_managed_local {
                                let can_restart =
                                    !lifecycle_busy && conflict_warn.is_none() && !tx_active;
                                let disabled_reason = if tx_active {
                                    "Disabled while transmitting or calibrating TX"
                                } else if conflict_warn.is_some() {
                                    "Resolve the TCP port conflict warning above before restarting"
                                } else {
                                    "Modem start/stop transition is already in progress"
                                };
                                let active_tip = if qso_active {
                                    "Restart local ohf-modemd with the saved KISS port (disconnects any active link/Winlink session)"
                                } else {
                                    "Restart local ohf-modemd so the saved KISS port takes effect immediately"
                                };
                                if ui
                                    .add_enabled(
                                        can_restart,
                                        egui::Button::new(if lifecycle_busy {
                                            "Restarting..."
                                        } else {
                                            "Restart Modem Now"
                                        })
                                        .small(),
                                    )
                                    .on_hover_text(active_tip)
                                    .on_disabled_hover_text(disabled_reason)
                                    .clicked()
                                {
                                    restart_modem = true;
                                }
                            }
                        });
                    }
                }
                if k_en_changed || k_port_changed {
                    let mut saved = false;
                    {
                        let mut st = self.ctrl.state.lock().unwrap();
                        if k_en_changed {
                            st.config.kiss_enabled = k_en;
                            saved = true;
                        }
                        if k_port_changed {
                            match st.config.set_kiss_port(k_port) {
                                Ok(()) => saved = true,
                                Err(e) => st.set_last_notice(e),
                            }
                        }
                    }
                    if saved {
                        self.ctrl.save_config();
                    }
                }
                ui.label(
                    RichText::new(format!(
                        "Maps KISS data frames 1:1 onto open-hf-2800 FEC-only datagrams (Stream #12) with automatic § 97.119 ID and LBT. \
                         Best for APRS / UI / short packet traffic; use TCP :{live_ctrl_p}/:{live_data_p} above for connected Winlink/BBS/bulk sessions to avoid double-ARQ."
                    ))
                    .size(11.0)
                    .color(Color32::from_rgb(160, 185, 210)),
                );
            });
        });

        if restart_modem && is_managed_local {
            let blocked_by_tx = {
                let mut st = self.ctrl.state.lock().unwrap();
                if st.is_tx_active() {
                    st.set_last_notice(
                        "Cannot restart modem while transmitting or calibrating TX.",
                    );
                    true
                } else {
                    false
                }
            };
            if !blocked_by_tx {
                let c = Arc::clone(&self.ctrl);
                std::thread::spawn(move || c.start_or_connect());
            }
        }
    }

    /// Push live Digital TX Gain updates to the running daemon (throttled while dragging, immediate on release).
    fn push_live_tx_gain(&mut self, gain: f32, is_connected: bool, force: bool) {
        if !is_connected || !gain.is_finite() {
            return;
        }
        let g = gain.clamp(0.05, 1.0);
        let unchanged = self
            .last_live_tx_gain
            .map(|prev| (prev - g).abs() < 0.0005)
            .unwrap_or(false);
        if unchanged {
            return;
        }
        let now = std::time::Instant::now();
        if force || now.duration_since(self.last_live_tx_gain_at).as_millis() >= 50 {
            self.last_live_tx_gain = Some(g);
            self.last_live_tx_gain_at = now;
            self.ctrl.set_tx_gain(g);
        }
    }

    fn show_setup_tab(&mut self, ui: &mut egui::Ui) {
        let (
            audio_in_list,
            audio_out_list,
            serial_list,
            devices_probing,
            device_probe_error,
            tx_check,
            first_run,
            conn_state,
            dial_hz,
            cat_status,
            calibrating_tx,
            tx_hold,
            unattended,
            narrow_only,
            live_tx_gain,
        ) = {
            let st = self.ctrl.state.lock().unwrap();
            (
                st.audio_inputs.clone(),
                st.audio_outputs.clone(),
                st.serial_ports.clone(),
                st.devices_probing,
                st.device_probe_error.clone(),
                st.link_status.as_ref().map(|s| s.tx_check.clone()),
                !st.config.first_run_complete,
                st.conn_state.clone(),
                st.link_status.as_ref().and_then(|s| s.dial_freq_hz),
                st.link_status.as_ref().map(CatStatus::from),
                st.link_status.as_ref().map(|s| s.calibrating_tx).unwrap_or(false),
                st.link_status.as_ref().map(|s| s.tx_hold).unwrap_or(false),
                st.link_status.as_ref().map(|s| s.unattended).unwrap_or(false),
                st.effective_narrow_only(),
                st.link_status.as_ref().and_then(|s| s.tx_gain),
            )
        };
        let is_connected = matches!(conn_state, ConnectionState::Connected { .. });
        if calibrating_tx {
            if self.cal_started_at.is_none() {
                self.cal_started_at = Some(std::time::Instant::now());
            }
        } else if !self.cal_hold_active {
            self.cal_started_at = None;
        }
        let mut live_gain_update: Option<(f32, bool)> = None;
        let mut live_busy_update = false;
        let mut live_expire_update: Option<Option<f32>> = None;
        let mut live_narrow_slots: Option<bool> = None;
        let mut live_monitor: Option<bool> = None;
        let mut live_cw_id: Option<bool> = None;
        let mut live_narrow_only_setup: Option<bool> = None;
        let mut live_profile_select: Option<String> = None;
        let mut live_enforce_bandplan: Option<bool> = None;
        let mut sync_profiles_clicked = false;
        let mut import_profile_clicked = false;
        let mut reload_profiles_clicked = false;
        let mut open_customizer_for: Option<BandplanProfile> = None;

        if first_run {
            egui::Frame::group(ui.style())
                .fill(Color32::from_rgb(20, 46, 68))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("Welcome to open-hf-2800 — Station Setup & Calibration Wizard")
                            .strong()
                            .size(14.0)
                            .color(Color32::from_rgb(130, 230, 255)),
                    );
                    ui.label("Configure your callsign, USB-DATA audio devices, and CAT/PTT driver below, then click Save & Start Modem.");
                });
            ui.add_space(6.0);
        }

        egui::ScrollArea::vertical().id_salt("setup_scroll").show(ui, |ui| {
            let mut refresh_clicked = false;
            let mut open_deep_snr_clicked = false;
            let mut ml_telem_preview_clicked = false;
            let mut ml_telem_upload_clicked = false;
            let mut live_acm_mode_update: Option<String> = None;
            let mut live_busy_ml_mode_update: Option<String> = None;
            let mut st = self.ctrl.state.lock().unwrap();
            let ohfd_status_snap = st.link_status.as_ref().map(|ls| {
                (
                    ls.ohfd_enabled.unwrap_or(st.config.ohfd_enabled),
                    ls.ohfd_center_hz.unwrap_or(st.config.ohfd_center_hz),
                    ls.ohfd_rx_count,
                    ls.ohfd_tx_count,
                )
            });
            let igate_status_snap = st.link_status.as_ref().map(|ls| {
                (
                    ls.igate_active.unwrap_or(false),
                    ls.igate_aprs_sent,
                    ls.igate_sondehub_sent,
                    ls.igate_psk_forwarded,
                    ls.igate_last_error.clone(),
                )
            });
            let ml_telem_status_snap = st.link_status.as_ref().map(|ls| {
                (
                    ls.ml_telemetry_enabled.unwrap_or(false),
                    ls.ml_telemetry_include_audio,
                    ls.ml_telemetry_uploaded,
                    ls.ml_telemetry_queued,
                    ls.ml_telemetry_last_upload_utc.clone(),
                    ls.ml_telemetry_last_error.clone(),
                )
            });
            let ml_acm_model_ver = st
                .link_status
                .as_ref()
                .and_then(|ls| ls.ml_acm_model_version.clone());
            let ml_busy_model_ver = st
                .link_status
                .as_ref()
                .and_then(|ls| ls.ml_busy_model_version.clone());
            let aprs_pass_status = ohf_app::config::aprs_passcode_status(
                st.link_status.as_ref().and_then(|ls| ls.igate_aprs_passcode_set),
                st.config.aprs_igate_enabled,
            );
            // fix11: what the running daemon reports it uses (None = not connected, or a daemon older than fix11).
            let running_busy: Option<(String, f32)> = if is_connected {
                st.link_status.as_ref().and_then(|ls| {
                    ls.busy_sensitivity
                        .as_ref()
                        .map(|p| (p.to_ascii_lowercase(), ls.busy_threshold_offset_db.unwrap_or(0.0) as f32))
                })
            } else {
                None
            };
            let running_tx_expire: Option<Option<f32>> = if is_connected {
                st.link_status.as_ref().map(|ls| ls.tx_expire_sec.map(|v| v as f32))
            } else {
                None
            };
            let running_narrow_slots_active: Option<bool> = if is_connected {
                st.link_status.as_ref().map(|ls| !ls.narrow_slots_hz.is_empty())
            } else {
                None
            };
            let running_pskreporter_active: Option<bool> = if is_connected {
                st.link_status.as_ref().and_then(|ls| ls.pskreporter_active)
            } else {
                None
            };
            let setup_acds_ctx = (
                st.active_bandplan().profile.clone(),
                st.link_status.as_ref().and_then(|ls| ls.dial_freq_hz),
                st.link_status.as_ref().and_then(|ls| ls.cat_live) == Some(true),
                st.link_status
                    .as_ref()
                    .map(|ls| ls.narrow_only)
                    .unwrap_or(st.config.narrow_only),
                st.link_status
                    .as_ref()
                    .map(|ls| ls.responder_enabled)
                    .unwrap_or(false),
            );
            let running_narrow_locked: bool = is_connected
                && st
                    .link_status
                    .as_ref()
                    .map(|ls| ls.narrow_locked)
                    .unwrap_or(false);
            // fix11 review: only claim "doesn't report" once a status frame has arrived.
            let have_link_status = is_connected && st.link_status.is_some();
            let profile_list: Vec<(String, String, ProfileSource, String, String, u32, u32)> = st
                .bandplan_registry
                .list()
                .into_iter()
                .map(|e| {
                    (
                        e.profile.id.clone(),
                        e.profile.name.clone(),
                        e.source,
                        e.profile.authority.clone(),
                        e.profile.revision.clone(),
                        e.profile.rules.id_interval_sec,
                        e.profile.rules.wide_max_bw_hz,
                    )
                })
                .collect();
            let active_bp = st.active_bandplan().clone();
            let suggested_bp = st
                .suggested_bandplan_for_callsign()
                .map(|e| (e.profile.id.clone(), e.profile.name.clone()));
            let sync_state = st.profile_sync_state.clone();
            let custom_dir_hint = st
                .bandplan_registry
                .custom_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            let active_band = st
                .link_status
                .as_ref()
                .and_then(|s| s.dial_freq_hz)
                .or_else(|| {
                    if st.config.manual_freq_hz.is_finite() && st.config.manual_freq_hz > 0.0 {
                        Some(st.config.manual_freq_hz)
                    } else {
                        None
                    }
                })
                .and_then(|hz| ohf_app::ClientConfig::normalize_tx_gain_band(freq_to_band(hz)));
            let cfg = &mut st.config;

            // STEP 1: Station Identity & Daemon Mode
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label(RichText::new("1. Station Identity & Daemon Mode").strong());
                egui::Grid::new("setup_step1").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                    ui.label("Callsign (with optional -SSID):");
                    ui.text_edit_singleline(&mut cfg.callsign);
                    ui.end_row();

                    ui.label("Maidenhead Grid (4 or 6 char):");
                    ui.text_edit_singleline(&mut cfg.grid);
                    ui.end_row();

                    ui.label("Rig Max / Nominal Power:")
                        .on_hover_text("Nominal full-drive rig output power (used for beacons, QSL cards, and OHFD estimated output power).");
                    ui.horizontal_wrapped(|ui| {
                        ui.add(
                            egui::DragValue::new(&mut cfg.pwr_dbm)
                                .range(0..=60)
                                .suffix(" dBm"),
                        );
                        ui.label(
                            RichText::new(format!(
                                "≈ {}",
                                ohf_proto::format_power_watts(ohf_proto::dbm_to_watts(
                                    cfg.pwr_dbm as f64
                                ))
                            ))
                            .monospace(),
                        );
                        for &(label, dbm) in &[
                            ("5W", 37u8),
                            ("10W", 40),
                            ("25W", 44),
                            ("50W", 47),
                            ("100W", 50),
                        ] {
                            if ui.selectable_label(cfg.pwr_dbm == dbm, label).clicked() {
                                cfg.pwr_dbm = dbm;
                            }
                        }
                    });
                    ui.end_row();

                    ui.label("Daemon Connection Mode:");
                    ui.horizontal(|ui| {
                        ui.radio_value(&mut cfg.daemon_mode, DaemonMode::ManagedLocal, "Managed Local (Auto-Start)");
                        ui.radio_value(&mut cfg.daemon_mode, DaemonMode::Remote, "Remote Daemon (LAN / Pi)");
                    });
                    ui.end_row();

                    if cfg.daemon_mode == DaemonMode::Remote {
                        ui.label("Remote Host / API / OHFT Ports:");
                        ui.horizontal(|ui| {
                            ui.add(egui::TextEdit::singleline(&mut cfg.remote_host).desired_width(130.0));
                            ui.add(egui::DragValue::new(&mut cfg.remote_api_port));
                            ui.add(egui::DragValue::new(&mut cfg.remote_telemetry_port));
                        });
                        ui.end_row();
                    } else {
                        ui.label("Daemon Binary Override (optional):");
                        ui.add(
                            egui::TextEdit::singleline(&mut cfg.daemon_cmd)
                                .desired_width(260.0)
                                .hint_text("Auto-detect ohf-modemd / ohf-daemon"),
                        );
                        ui.end_row();
                    }

                    ui.label("Mode Options:");
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .checkbox(&mut cfg.narrow_only, "500 Hz Narrow Only (30m / ACDS)")
                                .on_hover_text(
                                    "Restrict TX to 500 Hz narrowband gears (G0/N1–N3). \
                                     Applies live when possible; clearing a startup --narrow-only lock requires a modem restart.",
                                )
                                .changed()
                            {
                                live_narrow_only_setup = Some(cfg.narrow_only);
                            }
                            if ui
                                .checkbox(&mut cfg.narrow_slots_enabled, "4-Slot 500 Hz RX")
                                .on_hover_text(
                                    "Monitor all four 500 Hz narrowband slots (S1–S4) simultaneously alongside Wide RX. \
                                     Applies immediately to the running modem. Recommended for 2018+ quad-core CPUs; \
                                     leave unchecked on modest/older shack PCs for lower-CPU single-carrier (1500 Hz) Wide + Narrow RX.",
                                )
                                .changed()
                            {
                                live_narrow_slots = Some(cfg.narrow_slots_enabled);
                            }
                        });
                        ui.horizontal(|ui| {
                            if ui.checkbox(&mut cfg.monitor_dgrams, "Monitor All QSOs").changed() {
                                live_monitor = Some(cfg.monitor_dgrams);
                            }
                            if ui
                                .checkbox(&mut cfg.cw_id_enabled, "CW ID (EOT / 10m)")
                                .on_hover_text(
                                    "Transmit a raised-cosine audio CW station ID (DE <CALL>, 18 WPM @ 750 Hz, <=20 WPM) \
                                     after QSO disconnect and when the periodic station ID timer expires.",
                                )
                                .changed()
                            {
                                live_cw_id = Some(cfg.cw_id_enabled);
                            }
                        });
                        if let Some(active) = running_narrow_slots_active {
                            if active != cfg.narrow_slots_enabled {
                                ui.label(
                                    RichText::new(if active {
                                        "Running modem still has 4-Slot 500 Hz RX active — click 'Save & Start / Restart Modem' to disable."
                                    } else {
                                        "Running modem is still monitoring 1500 Hz only — click 'Save & Start / Restart Modem' to apply."
                                    })
                                    .size(11.0)
                                    .color(Color32::from_rgb(245, 200, 100)),
                                );
                            }
                        }
                        if running_narrow_locked && !cfg.narrow_only {
                            ui.label(
                                RichText::new(
                                    "Running modem was started with --narrow-only (locked) — click 'Save & Start / Restart Modem' to unlock Wide mode.",
                                )
                                .size(11.0)
                                .color(Color32::from_rgb(245, 200, 100)),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label("PSKReporter:");
                    ui.vertical(|ui| {
                        let psk_hover =
                            "Off by default. Changes apply on Save & Start / Restart Modem (Managed Local mode).";
                        ui.checkbox(
                            &mut cfg.pskreporter_enabled,
                            "Report decoded stations to PSKReporter",
                        )
                        .on_hover_text(psk_hover);
                        let psk_target_host = cfg.effective_pskreporter_host();
                        ui.label(
                            RichText::new(format!(
                                "Opt-in. When enabled, sends your callsign, grid square, optional antenna/rig, \
                                 and fully decoded spots (callsign, frequency, SNR, mode) to {psk_target_host} via UDP. \
                                 Header-only CRC failures are not spotted by default, and PSKReporter lists your station \
                                 as an active monitor once at least one spot is reported. Nothing is sent while unchecked. \
                                 Changes apply on Save & Start / Restart Modem."
                            ))
                            .size(11.0)
                            .color(Color32::from_rgb(165, 178, 195)),
                        );
                        ui.horizontal(|ui| {
                            ui.label("Antenna (optional):");
                            let ant_hint = if !cfg.qsl_ant.trim().is_empty() {
                                format!("Fallback: {} (from QSL Antenna)", cfg.qsl_ant.trim())
                            } else {
                                "e.g. 40/20m Dipole (falls back to QSL Antenna)".to_owned()
                            };
                            ui.add(
                                egui::TextEdit::singleline(&mut cfg.pskreporter_antenna)
                                    .desired_width(260.0)
                                    .hint_text(ant_hint),
                            )
                            .on_hover_text(psk_hover);
                        });
                        ui.horizontal(|ui| {
                            ui.label("Rig (optional):");
                            let rig_hint = if let Some(label) = cfg.selected_rigctld_preset_label() {
                                format!("Fallback: {label} (radio preset)")
                            } else if !cfg.qsl_rig.trim().is_empty() {
                                format!("Fallback: {} (from QSL Rig)", cfg.qsl_rig.trim())
                            } else {
                                "e.g. IC-7300 (radio preset, else QSL Rig)".to_owned()
                            };
                            ui.add(
                                egui::TextEdit::singleline(&mut cfg.pskreporter_rig)
                                    .desired_width(260.0)
                                    .hint_text(rig_hint),
                            )
                            .on_hover_text(psk_hover);
                        });
                        if let Some(warning) =
                            cfg.pskreporter_running_mismatch_warning(running_pskreporter_active)
                        {
                            ui.label(
                                RichText::new(warning)
                                    .size(11.0)
                                    .color(Color32::from_rgb(245, 200, 100)),
                            );
                        }
                        for warning in cfg.pskreporter_setup_warnings() {
                            ui.label(
                                RichText::new(warning)
                                    .size(11.0)
                                    .color(Color32::from_rgb(245, 200, 100)),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label("Deep-SNR (OHFD):");
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            let en_resp = ui.checkbox(
                                &mut cfg.ohfd_enabled,
                                "Listen on OHFD30/60/120 (200 Hz async sub-band)",
                            );
                            if en_resp.changed() {
                                let hz = self.pending_ohfd_cfg_push.take().and_then(|(_, h)| h);
                                self.pending_ohfd_cfg_push = Some((Some(cfg.ohfd_enabled), hz));
                            }
                            ui.label("Center (Hz):");
                            let hz_resp = ui
                                .add(
                                    egui::TextEdit::singleline(&mut self.ohfd_center_input)
                                        .desired_width(64.0)
                                        .hint_text("2600"),
                                )
                                .on_hover_text(
                                    "Center audio frequency for the 200 Hz OHFD sub-band (default 2600 Hz = 2500–2700 Hz, clear of narrow slots S1–S4).",
                                );
                            if hz_resp.changed() {
                                match self.ohfd_center_input.trim().parse::<f32>() {
                                    Ok(v) if v.is_finite() && (400.0..=3_200.0).contains(&v) => {
                                        cfg.ohfd_center_hz = v;
                                        self.ohfd_center_err = None;
                                    }
                                    _ => {
                                        self.ohfd_center_err =
                                            Some("Enter 400..3200 Hz".to_owned());
                                    }
                                }
                            }
                            if ui
                                .small_button("Apply")
                                .on_hover_text("Push OHFD enabled/center frequency to the running daemon")
                                .clicked()
                                && self.ohfd_center_err.is_none()
                            {
                                self.pending_ohfd_cfg_push =
                                    Some((Some(cfg.ohfd_enabled), Some(cfg.ohfd_center_hz)));
                            }
                        });
                        if let Some(err) = &self.ohfd_center_err {
                            ui.label(
                                RichText::new(err)
                                    .size(11.0)
                                    .color(Color32::from_rgb(255, 130, 120)),
                            );
                        }
                        ui.horizontal(|ui| {
                            if let Some((en, hz, rx, tx)) = &ohfd_status_snap {
                                let state_txt = if *en {
                                    format!("RX {rx} · TX {tx} · {hz:.0} Hz")
                                } else {
                                    format!("OFF · RX {rx} · TX {tx}")
                                };
                                ui.label(
                                    RichText::new(state_txt)
                                        .monospace()
                                        .size(10.5)
                                        .color(Color32::from_rgb(165, 190, 210)),
                                );
                            }
                            if ui.small_button("Open Deep-SNR Tab →").clicked() {
                                open_deep_snr_clicked = true;
                            }
                        });
                    });
                    ui.end_row();

                    ui.label("iGate / Fan-Out (opt-in):");
                    ui.vertical(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.checkbox(&mut cfg.aprs_igate_enabled, "APRS-IS iGate")
                                .on_hover_text("Upload OHFD schemas 0..=6, 7.2 (ExtendedCall), and StreamID.APRS TNC2 packets to APRS-IS (restart modem to apply)");
                            ui.checkbox(&mut cfg.sondehub_enabled, "SondeHub Amateur")
                                .on_hover_text("Upload OHFD schema 1 balloon telemetry via OS curl (restart modem to apply)");
                            ui.checkbox(&mut cfg.pskreporter_ohfd_enabled, "PSKReporter OHFD")
                                .on_hover_text("Forward OHFD30/60/120 spots into the opt-in PSKReporter IPFIX worker (requires PSKReporter enabled + restart)");
                            ui.checkbox(&mut cfg.ohfd_directory_enabled, "OHFD Directory (ohfd.org)")
                                .on_hover_text("List your station on ohfd.org and upload decoded OHFD spots while tuned to a canonical OHFD Narrow calling frequency (never reports on Wide or other frequencies; Save & Restart to apply)");
                        });
                        if cfg.ohfd_directory_enabled {
                            ui.horizontal_wrapped(|ui| {
                                ui.checkbox(&mut cfg.ohfd_directory_no_spots, "Directory heartbeats only (no spots)")
                                    .on_hover_text("Show your station as online on ohfd.org without uploading decoded spots");
                                ui.label("Station URL:");
                                let web_resp = ui.add(
                                    egui::TextEdit::singleline(&mut cfg.ohfd_directory_web_url)
                                        .desired_width(200.0)
                                        .hint_text("https://... (optional KiwiSDR / page)"),
                                );
                                if web_resp.changed() {
                                    cfg.ohfd_directory_web_url
                                        .retain(|c| !c.is_whitespace() && !c.is_ascii_control());
                                }
                            });
                            if !cfg.ohfd_directory_web_url.trim().is_empty()
                                && !ohf_app::config::is_valid_public_https_url(&cfg.ohfd_directory_web_url)
                            {
                                ui.label(
                                    RichText::new("Station URL must be a public https:// URL (or leave blank).")
                                        .size(10.5)
                                        .color(Color32::from_rgb(255, 130, 120)),
                                );
                            }
                            if !cfg.ohfd_enabled {
                                ui.label(
                                    RichText::new("OHFD Directory requires Deep-SNR OHFD RX enabled above.")
                                        .size(10.5)
                                        .color(Color32::from_rgb(245, 200, 100)),
                                );
                            } else if cfg.callsign.trim().is_empty()
                                || cfg.callsign.trim().eq_ignore_ascii_case("N0CALL")
                                || cfg.grid.trim().len() < 4
                            {
                                ui.label(
                                    RichText::new("OHFD Directory requires a valid station callsign and 4- or 6-char Maidenhead grid.")
                                        .size(10.5)
                                        .color(Color32::from_rgb(245, 200, 100)),
                                );
                            } else {
                                ui.label(
                                    RichText::new("Reports online to ohfd.org only when tuned to a canonical OHFD Narrow calling frequency (e.g. 20m N 14.0850 MHz, 30m N 10.1450 MHz, 40m N 7.0440 MHz).")
                                        .size(10.0)
                                        .color(Color32::from_rgb(155, 180, 205)),
                                );
                            }
                        }
                        ui.horizontal(|ui| {
                            ui.label("APRS Host:");
                            let host_resp = ui.add(
                                egui::TextEdit::singleline(&mut cfg.aprs_host)
                                    .desired_width(150.0)
                                    .hint_text("rotate.aprs2.net"),
                            );
                            if host_resp.changed() {
                                cfg.aprs_host
                                    .retain(|c| !c.is_whitespace() && !c.is_ascii_control());
                            }
                            ui.label("Port:");
                            let port_resp = ui.add(
                                egui::TextEdit::singleline(&mut self.aprs_port_input)
                                    .desired_width(54.0)
                                    .hint_text("14580"),
                            );
                            if port_resp.changed() {
                                match self.aprs_port_input.trim().parse::<u16>() {
                                    Ok(p) if p > 0 => {
                                        cfg.aprs_port = p;
                                        self.aprs_port_err = None;
                                    }
                                    _ => self.aprs_port_err = Some("1..65535".to_owned()),
                                }
                            }
                            if let Some(err) = &self.aprs_port_err {
                                ui.label(
                                    RichText::new(err)
                                        .size(10.5)
                                        .color(Color32::from_rgb(255, 130, 120)),
                                );
                            }
                        });
                        if cfg.aprs_igate_enabled || aprs_pass_status.1 {
                            // Reported by the daemon: its environment, not this GUI's, holds the passcode.
                            let (txt, problem) = aprs_pass_status;
                            ui.label(
                                RichText::new(format!(
                                    "APRS-IS passcode: {txt} (never stored in config.toml or logs)"
                                ))
                                .size(10.5)
                                .color(if problem {
                                    Color32::from_rgb(245, 200, 100)
                                } else {
                                    Color32::from_rgb(155, 180, 205)
                                }),
                            );
                        }
                        if cfg.pskreporter_ohfd_enabled && !cfg.pskreporter_enabled {
                            ui.label(
                                RichText::new("PSKReporter OHFD requires 'Enable PSKReporter Spotting' above to be checked too.")
                                    .size(10.5)
                                    .color(Color32::from_rgb(245, 200, 100)),
                            );
                        }
                        if let Some((active, aprs_n, sh_n, psk_n, last_err)) = &igate_status_snap {
                            let txt = if *active {
                                format!("Running: APRS {aprs_n} · SondeHub {sh_n} · PSK {psk_n} (Save & Restart after edits)")
                            } else {
                                "Stopped (Save & Restart after enabling sinks)".to_owned()
                            };
                            ui.label(
                                RichText::new(txt)
                                    .monospace()
                                    .size(10.0)
                                    .color(Color32::from_rgb(155, 180, 205)),
                            );
                            if let Some(err) = last_err {
                                ui.label(
                                    RichText::new(format!("iGate: {err}"))
                                        .size(10.5)
                                        .color(Color32::from_rgb(245, 180, 100)),
                                );
                            }
                        }
                    });
                    ui.end_row();

                    ui.label("ML Training Data (opt-in):");
                    ui.vertical(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.checkbox(
                                &mut cfg.ml_telemetry_enabled,
                                "Upload anonymized link, ACM, BUSY & propagation telemetry",
                            )
                            .on_hover_text(
                                "Automatically bundle and upload scrubbed PHY/L2/ACM/BUSY/propagation JSONL telemetry when idle/after QSOs to help train future ML models (Save & Restart to apply).",
                            );
                        });
                        ui.add_enabled_ui(cfg.ml_telemetry_enabled, |ui| {
                            ui.checkbox(
                                &mut cfg.ml_telemetry_include_audio,
                                "Also include short RX audio clips (raw audio can identify stations, <= 2.5 MB)",
                            )
                            .on_hover_text(
                                "Captures short 3 s 12 kHz mono clips on BUSY transitions and clear background noise (plus failed-burst WAVs when 'Save failed-burst WAVs' is also enabled). Unlike JSONL, raw RX audio waveforms are NOT anonymized and can contain decodable OHF headers, voice, CW, or other digital modes.",
                            );
                        });
                        ui.label(
                            RichText::new(
                                "JSONL privacy: strict allowlist — callsigns salted-hashed, grids truncated to 4 chars; never uploads chat, files, filenames, passcodes, or local paths. Optional audio clips carry raw band audio.",
                            )
                            .size(10.0)
                            .color(Color32::from_rgb(145, 165, 185)),
                        );
                        ui.horizontal(|ui| {
                            ui.label("Endpoint:");
                            let url_resp = ui.add(
                                egui::TextEdit::singleline(&mut cfg.ml_telemetry_url)
                                    .desired_width(270.0)
                                    .hint_text(ohf_app::config::DEFAULT_ML_TELEMETRY_URL),
                            );
                            if url_resp.changed() {
                                cfg.ml_telemetry_url
                                    .retain(|c| !c.is_whitespace() && !c.is_ascii_control());
                            }
                            if ui
                                .small_button("Preview Bundle")
                                .on_hover_text("Build a local scrubbed ml_telemetry_preview.zip without uploading")
                                .clicked()
                            {
                                ml_telem_preview_clicked = true;
                            }
                            let live_ml_enabled = ml_telem_status_snap
                                .as_ref()
                                .is_some_and(|s| s.0);
                            if ui
                                .add_enabled(
                                    live_ml_enabled,
                                    egui::Button::new("Upload Now").small(),
                                )
                                .on_hover_text(if live_ml_enabled {
                                    "Flush and upload any pending ML telemetry bundle immediately"
                                } else {
                                    "Enable ML training telemetry and Save & Restart before uploading"
                                })
                                .clicked()
                            {
                                ml_telem_upload_clicked = true;
                            }
                        });
                        if !cfg.ml_telemetry_url.trim().is_empty()
                            && !ohf_app::config::is_valid_ml_telemetry_url(&cfg.ml_telemetry_url)
                        {
                            ui.label(
                                RichText::new(
                                    "Endpoint URL must be https://... with no userinfo (or http://localhost / http://127.0.0.1 for local testing).",
                                )
                                .size(10.0)
                                .color(Color32::from_rgb(245, 165, 95)),
                            );
                        }
                        if let Some((en, aud, up, q, last_utc, last_err)) = &ml_telem_status_snap {
                            let mode_txt = if *en {
                                if *aud {
                                    "Active (+audio)"
                                } else {
                                    "Active (JSONL only)"
                                }
                            } else {
                                "Disabled (Save & Restart after enabling)"
                            };
                            let last_s = last_utc
                                .as_deref()
                                .map(|t| format!(" · last {t}"))
                                .unwrap_or_default();
                            ui.label(
                                RichText::new(format!(
                                    "{mode_txt} · Uploaded {up} · Queued {q}{last_s}"
                                ))
                                .monospace()
                                .size(10.0)
                                .color(Color32::from_rgb(155, 180, 205)),
                            );
                            if let Some(err) = last_err {
                                ui.label(
                                    RichText::new(format!("ML telemetry: {err}"))
                                        .size(10.5)
                                        .color(Color32::from_rgb(245, 180, 100)),
                                );
                            }
                        }
                    });
                    ui.end_row();

                    ui.label("Unattended / ACDS Responder:");
                    ui.vertical(|ui| {
                        let (ref bp_prof, dial_opt, cat_ok, narrow_now, live_resp) = setup_acds_ctx;
                        let comp = ohf_app::evaluate_acds_compliance(
                            bp_prof,
                            dial_opt,
                            cat_ok,
                            narrow_now,
                            None,
                        );
                        let (bg, fg) = match comp.level {
                            ohf_app::AcdsComplianceLevel::OkWide => (
                                Color32::from_rgb(20, 96, 72),
                                Color32::from_rgb(185, 255, 225),
                            ),
                            ohf_app::AcdsComplianceLevel::OkNarrow => (
                                Color32::from_rgb(28, 76, 112),
                                Color32::from_rgb(185, 228, 255),
                            ),
                            ohf_app::AcdsComplianceLevel::WarnNarrowRequired => (
                                Color32::from_rgb(122, 80, 18),
                                Color32::from_rgb(255, 232, 165),
                            ),
                            ohf_app::AcdsComplianceLevel::Blocked => (
                                Color32::from_rgb(120, 32, 36),
                                Color32::from_rgb(255, 200, 200),
                            ),
                        };
                        ui.horizontal_wrapped(|ui| {
                            ui.checkbox(&mut cfg.unattended, "Unattended automatic control (--unattended)")
                                .on_hover_text(
                                    "Enables regulatory automatic-control enforcement (requires live CAT in US/regional profiles; Save & Restart to apply).",
                                );
                            ui.checkbox(&mut cfg.responder_enabled, "Enable ACDS Responder (--responder)")
                                .on_hover_text(
                                    "Interactive session host: auto-greets inbound CONNECT peers and serves HELP, WX, QSL, TEST, BOARD, POST, LIST, GET, BYE plus external plugins in <data_dir>/responder_plugins.toml (Save & Restart to apply).",
                                );
                            if live_resp {
                                pill(
                                    ui,
                                    "ACTIVE",
                                    Color32::from_rgb(22, 92, 74),
                                    Color32::from_rgb(180, 255, 225),
                                );
                            }
                        });
                        ui.horizontal_wrapped(|ui| {
                            pill(ui, &comp.badge, bg, fg);
                            ui.label(
                                RichText::new(&comp.detail)
                                    .size(10.5)
                                    .color(Color32::from_rgb(175, 195, 215)),
                            );
                        });
                        if cfg.responder_enabled {
                            ui.horizontal(|ui| {
                                ui.label("Station note:");
                                ui.add(
                                    egui::TextEdit::singleline(&mut cfg.responder_note)
                                        .desired_width(240.0)
                                        .hint_text("e.g. IC-7300 20W EFHW Oregon"),
                                );
                            });
                            ui.horizontal_wrapped(|ui| {
                                let mut wide_min = ((cfg.responder_max_wide_sec + 30) / 60).clamp(1, 120) as u32;
                                ui.label("Max QSO Wide:");
                                if ui
                                    .add(
                                        egui::DragValue::new(&mut wide_min)
                                            .range(1..=120)
                                            .suffix(" min")
                                            .update_while_editing(false),
                                    )
                                    .changed()
                                {
                                    cfg.responder_max_wide_sec = u64::from(wide_min) * 60;
                                }
                                let mut narrow_min = ((cfg.responder_max_narrow_sec + 30) / 60).clamp(1, 120) as u32;
                                ui.label("Narrow:");
                                if ui
                                    .add(
                                        egui::DragValue::new(&mut narrow_min)
                                            .range(1..=120)
                                            .suffix(" min")
                                            .update_while_editing(false),
                                    )
                                    .changed()
                                {
                                    cfg.responder_max_narrow_sec = u64::from(narrow_min) * 60;
                                }
                                let mut idle_s = cfg.responder_idle_sec.clamp(15, 600) as u32;
                                ui.label("Idle:");
                                if ui
                                    .add(
                                        egui::DragValue::new(&mut idle_s)
                                            .range(15..=600)
                                            .suffix(" s")
                                            .update_while_editing(false),
                                    )
                                    .changed()
                                {
                                    cfg.responder_idle_sec = u64::from(idle_s);
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.label("UTC schedule:");
                                ui.add(
                                    egui::TextEdit::singleline(&mut cfg.responder_schedule)
                                        .desired_width(240.0)
                                        .hint_text("03:00=80m ACDS,14:00=20m ACDS"),
                                );
                            });
                            if let Err(sched_err) = ohf_app::validate_responder_schedule(
                                &cfg.responder_schedule,
                                bp_prof,
                                cfg.narrow_only,
                            ) {
                                ui.label(
                                    RichText::new(sched_err)
                                        .size(10.0)
                                        .color(Color32::from_rgb(245, 165, 95)),
                                );
                            }
                            ui.horizontal(|ui| {
                                ui.label("Nodes directory:");
                                let nurl_resp = ui.add(
                                    egui::TextEdit::singleline(&mut cfg.responder_nodes_url)
                                        .desired_width(210.0)
                                        .hint_text("https://ohf2800.org (blank = off)"),
                                );
                                if nurl_resp.changed() {
                                    cfg.responder_nodes_url
                                        .retain(|c| !c.is_whitespace() && !c.is_ascii_control());
                                }
                                if ui.small_button("Use ohf2800.org").clicked() {
                                    cfg.responder_nodes_url =
                                        ohf_app::DEFAULT_LIVE_NODES_URL.to_owned();
                                }
                            });
                            if !cfg.responder_nodes_url.trim().is_empty()
                                && !ohf_app::config::is_valid_ml_telemetry_url(
                                    &cfg.responder_nodes_url,
                                )
                            {
                                ui.label(
                                    RichText::new(
                                        "Nodes directory URL must be https://... with no userinfo (or http://localhost / http://127.0.0.1 for local testing).",
                                    )
                                    .size(10.0)
                                    .color(Color32::from_rgb(245, 165, 95)),
                                );
                            }
                            ui.horizontal(|ui| {
                                ui.label("Local WX file:");
                                ui.add(
                                    egui::TextEdit::singleline(&mut cfg.responder_wx_file)
                                        .desired_width(240.0)
                                        .hint_text("Optional text file read by WX cmd"),
                                );
                            });
                            ui.label(
                                RichText::new(
                                    "Regulatory note: verify unattended/ACDS rules for your national licence (e.g. US § 97.221(b), Canada ISED RBR-4, UK/EU club/NoV). Optional OHF_NODES_TOKEN env var claims your callsign on ohf2800.org/nodes.",
                                )
                                .size(10.0)
                                .color(Color32::from_rgb(145, 165, 185)),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label("ACM Policy (Gear Adaptation):");
                    ui.horizontal_wrapped(|ui| {
                        let cur_acm = ohf_app::config::normalize_acm_mode(&cfg.acm_mode);
                        let acm_label = |m: &str| match m {
                            "shadow" => "ML Shadow (Classic active + log ML)",
                            "ml" => "ML Active (Compiled GBDT)",
                            _ => "Classic (Rule-based, default)",
                        };
                        egui::ComboBox::from_id_salt("setup_acm_mode")
                            .selected_text(acm_label(cur_acm))
                            .width(245.0)
                            .show_ui(ui, |ui| {
                                for m in ["classic", "shadow", "ml"] {
                                    if ui
                                        .selectable_label(cur_acm == m, acm_label(m))
                                        .clicked()
                                        && cur_acm != m
                                    {
                                        cfg.acm_mode = m.to_owned();
                                        live_acm_mode_update = Some(m.to_owned());
                                    }
                                }
                            });
                        if let Some(ref ver) = ml_acm_model_ver {
                            ui.label(
                                RichText::new(format!("model {ver}"))
                                    .monospace()
                                    .size(10.0)
                                    .color(Color32::from_rgb(145, 175, 200)),
                            );
                        }
                    })
                    .response
                    .on_hover_text(
                        "Classic: deterministic v0.6.0 rules. Shadow: runs the compiled GBDT predictor alongside Classic and logs predictions to acm_step telemetry. ML Active: uses the pure-Rust GBDT predictor with deterministic survival and bandplan guardrails (pushes live when connected).",
                    );
                    ui.end_row();

                    ui.label("Channel-BUSY Policy:");
                    ui.horizontal_wrapped(|ui| {
                        let cur_busy_ml = ohf_app::config::normalize_busy_ml_mode(&cfg.busy_ml_mode);
                        let busy_ml_label = |m: &str| match m {
                            "shadow" => "ML Shadow (Classic active + log ML)",
                            "ml" => "ML Active (Compiled GBDT)",
                            _ => "Classic (fix11 rules, default)",
                        };
                        egui::ComboBox::from_id_salt("setup_busy_ml_mode")
                            .selected_text(busy_ml_label(cur_busy_ml))
                            .width(245.0)
                            .show_ui(ui, |ui| {
                                for m in ["classic", "shadow", "ml"] {
                                    if ui
                                        .selectable_label(cur_busy_ml == m, busy_ml_label(m))
                                        .clicked()
                                        && cur_busy_ml != m
                                    {
                                        cfg.busy_ml_mode = m.to_owned();
                                        live_busy_ml_mode_update = Some(m.to_owned());
                                    }
                                }
                            });
                        if let Some(ref ver) = ml_busy_model_ver {
                            ui.label(
                                RichText::new(format!("model {ver}"))
                                    .monospace()
                                    .size(10.0)
                                    .color(Color32::from_rgb(145, 175, 200)),
                            );
                        }
                    })
                    .response
                    .on_hover_text(
                        "Classic: deterministic fix11 multi-branch BUSY detector. Shadow: runs the compiled GBDT hop classifier alongside Classic (0% change to TX inhibit) and logs predictions to busy telemetry. ML Active: uses the pure-Rust GBDT classifier with deterministic strong-signal and cold-start guardrails (pushes live when connected).",
                    );
                    ui.end_row();

                    ui.label("Auto-Join Talkgroups:");
                    ui.vertical(|ui| {
                        let resp = ui
                            .add(
                                egui::TextEdit::singleline(&mut self.default_talkgroups_input)
                                    .desired_width(260.0)
                                    .hint_text("#PNWNET, #ARES (comma-separated, optional)"),
                            )
                            .on_hover_text(
                                "Talkgroups passed as --talkgroup when starting the managed ohf-modemd daemon (up to 8).",
                            );
                        if resp.changed() || self.default_talkgroups_err.is_some() {
                            match ohf_app::config::parse_default_talkgroups_input(
                                &self.default_talkgroups_input,
                            ) {
                                Ok(groups) => {
                                    cfg.default_talkgroups = groups;
                                    self.default_talkgroups_err = None;
                                }
                                Err(e) => self.default_talkgroups_err = Some(e),
                            }
                        }
                        if let Some(err) = &self.default_talkgroups_err {
                            ui.label(
                                RichText::new(err)
                                    .small()
                                    .color(Color32::from_rgb(255, 130, 120)),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label("Coordinated CAT QSY:");
                    ui.vertical(|ui| {
                        let same_resp = ui.checkbox(
                            &mut cfg.qsy_auto_same_band,
                            "Auto-accept clean same-band QSY (<= 25 kHz)",
                        );
                        if same_resp.changed() {
                            let bands = self.pending_qsy_cfg_push.take().and_then(|(_, b)| b);
                            self.pending_qsy_cfg_push = Some((Some(cfg.qsy_auto_same_band), bands));
                        }
                        same_resp.on_hover_text(
                            "Automatically accept peer QSY_REQ moves within 25 kHz on the same band when CAT is live and no bandplan advisory applies.",
                        );
                        ui.horizontal(|ui| {
                            ui.label("Auto-QSY Antenna Bands:");
                            let resp = ui
                                .add(
                                    egui::TextEdit::singleline(&mut self.qsy_auto_bands_input)
                                        .desired_width(180.0)
                                        .hint_text("e.g. 40m, 20m (blank = always confirm)"),
                                )
                                .on_hover_text(
                                    "Pre-configured antenna/ATU band whitelist allowed to auto-accept cross-band QSY requests without prompting.",
                                );
                            if resp.changed() || self.qsy_auto_bands_err.is_some() {
                                match ohf_app::config::parse_auto_bands_input(
                                    &self.qsy_auto_bands_input,
                                ) {
                                    Ok(bands) => {
                                        if resp.changed() && cfg.qsy_auto_bands != bands {
                                            let same =
                                                self.pending_qsy_cfg_push.take().and_then(|(a, _)| a);
                                            self.pending_qsy_cfg_push =
                                                Some((same, Some(bands.clone())));
                                        }
                                        cfg.qsy_auto_bands = bands;
                                        self.qsy_auto_bands_err = None;
                                    }
                                    Err(e) => self.qsy_auto_bands_err = Some(e),
                                }
                            }
                        });
                        if let Some(err) = &self.qsy_auto_bands_err {
                            ui.label(
                                RichText::new(err)
                                    .small()
                                    .color(Color32::from_rgb(255, 130, 120)),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label("Bandplan Profile:");
                    ui.vertical(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            let sel_text = format!(
                                "{} [{}]",
                                active_bp.profile.name,
                                active_bp.source.badge()
                            );
                            egui::ComboBox::from_id_salt("bandplan_profile_pick")
                                .width(270.0)
                                .selected_text(sel_text)
                                .show_ui(ui, |ui| {
                                    for (id, name, src, _auth, rev, id_s, wide_bw) in &profile_list {
                                        let is_sel = *id == cfg.bandplan_profile_id;
                                        let row = format!(
                                            "{name}  [{}]  ({id}, {:.1}k, ID {}m)",
                                            src.badge(),
                                            *wide_bw as f64 / 1000.0,
                                            id_s / 60
                                        );
                                        if ui
                                            .selectable_label(is_sel, row)
                                            .on_hover_text(format!("Revision {rev}"))
                                            .clicked()
                                        {
                                            cfg.bandplan_profile_id = id.clone();
                                            live_profile_select = Some(id.clone());
                                        }
                                    }
                                });
                            if ui
                                .add_enabled(
                                    !matches!(sync_state, ProfileSyncState::Checking),
                                    egui::Button::new("Check Verified Profiles").small(),
                                )
                                .on_hover_text(
                                    "Fetch curated country/regional bandplan profiles from NT7S/open-hf-2800 (main branch over HTTPS; SHA-256 checked against manifest.json for download integrity)",
                                )
                                .clicked()
                            {
                                sync_profiles_clicked = true;
                            }
                            if ui
                                .small_button("Import (.toml)…")
                                .on_hover_text("Validate and import a local .toml bandplan profile into your custom profiles folder")
                                .clicked()
                            {
                                import_profile_clicked = true;
                            }
                            if ui
                                .small_button("Duplicate & Customize…")
                                .on_hover_text("Clone the active profile into your custom folder and edit its calling presets")
                                .clicked()
                            {
                                open_customizer_for = Some(active_bp.profile.clone());
                            }
                            if ui
                                .small_button("Reload")
                                .on_hover_text(format!("Reload profiles from disk ({custom_dir_hint})"))
                                .clicked()
                            {
                                reload_profiles_clicked = true;
                            }
                        });

                        ui.label(
                            RichText::new(format!(
                                "{} · rev {} · wide {:.1} kHz · ID every {} min",
                                active_bp.profile.authority,
                                active_bp.profile.revision,
                                active_bp.profile.rules.wide_max_bw_hz as f64 / 1000.0,
                                active_bp.profile.rules.id_interval_sec / 60
                            ))
                            .size(11.0)
                            .color(Color32::from_rgb(155, 185, 210)),
                        );

                        if let Some((sug_id, sug_name)) = &suggested_bp {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "Callsign {} matches {sug_name} ({sug_id})",
                                        cfg.callsign.trim()
                                    ))
                                    .size(11.5)
                                    .color(Color32::from_rgb(255, 222, 130)),
                                );
                                if ui.small_button(format!("Switch to {sug_id}")).clicked() {
                                    cfg.bandplan_profile_id = sug_id.clone();
                                    live_profile_select = Some(sug_id.clone());
                                }
                            });
                        }

                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .checkbox(
                                    &mut cfg.enforce_bandplan,
                                    "Enforce bandplan bandwidth limits (strict)",
                                )
                                .on_hover_text(
                                    "When unchecked (default), voluntary bandplan limits (e.g. RSGB 80m ≤500 Hz) \
                                     show a non-blocking coaching alert with a 1-click Switch to Narrow button. \
                                     When checked, they hard-block wide TX just like statutory legal limits.",
                                )
                                .changed()
                            {
                                live_enforce_bandplan = Some(cfg.enforce_bandplan);
                            }
                            ui.checkbox(
                                &mut cfg.auto_narrow_on_preset,
                                "Auto-switch Wide/Narrow on presets",
                            )
                            .on_hover_text(
                                "Automatically switch session mode to Wide or 500 Hz Narrow+OHFD when picking a calling preset (never overrides a permanent Setup / --narrow-only lock).",
                            );
                        });

                        let sync_msg = sync_state.summary();
                        if !sync_msg.is_empty() {
                            let col = match &sync_state {
                                ProfileSyncState::Error(_) => Color32::from_rgb(255, 145, 130),
                                ProfileSyncState::Updated { .. } => Color32::from_rgb(125, 240, 170),
                                _ => Color32::from_rgb(155, 200, 235),
                            };
                            ui.label(RichText::new(sync_msg).size(11.0).color(col));
                        }
                    });
                    ui.end_row();
                });
            });

            ui.add_space(6.0);

            // STEP 2: Audio Interfaces
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("2. USB-DATA Audio Interfaces").strong());
                    if ui
                        .add_enabled(!devices_probing, egui::Button::new("Refresh Devices").small())
                        .clicked()
                    {
                        refresh_clicked = true;
                    }
                    if devices_probing {
                        ui.label(
                            RichText::new("Probing audio & serial devices...")
                                .size(11.0)
                                .color(Color32::from_rgb(155, 200, 235)),
                        );
                    } else if let Some(err) = &device_probe_error {
                        ui.label(
                            RichText::new(err)
                                .size(11.0)
                                .color(Color32::from_rgb(255, 145, 130)),
                        );
                    } else if audio_in_list.is_empty() && audio_out_list.is_empty() {
                        ui.label(
                            RichText::new("No devices detected — click Refresh Devices, or type a device name below")
                                .size(11.0)
                                .color(Color32::from_rgb(245, 200, 100)),
                        );
                    }
                });
                egui::Grid::new("setup_step2").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                    ui.label("RX Audio Input:");
                    audio_device_picker(ui, "ain_pick", &mut cfg.audio_in, &audio_in_list, devices_probing);
                    ui.end_row();

                    ui.label("TX Audio Output:");
                    audio_device_picker(ui, "aout_pick", &mut cfg.audio_out, &audio_out_list, devices_probing);
                    ui.end_row();

                    ui.label("BUSY Sensitivity:");
                    ui.horizontal(|ui| {
                        let low = cfg.busy_sensitivity.eq_ignore_ascii_case("low");
                        if ui.selectable_label(!low, "Normal").clicked() && low {
                            cfg.busy_sensitivity = "normal".into();
                            live_busy_update = true;
                        }
                        if ui
                            .selectable_label(low, "Low")
                            .on_hover_text(
                                "Raises the BUSY wideband/tonal/peak thresholds by 3 dB and needs 7 of 9 hops, \
                                 so band-noise swells are less likely to hold TX. Real signals still read busy.",
                            )
                            .clicked()
                            && !low
                        {
                            cfg.busy_sensitivity = "low".into();
                            live_busy_update = true;
                        }
                        ui.label("Extra offset (dB):");
                        let offset_resp = ui
                            .add(egui::DragValue::new(&mut cfg.busy_threshold_offset_db).speed(0.5).range(-6.0..=12.0))
                            .on_hover_text("Advanced: added to the preset's thresholds.");
                        // Apply when the drag ends or the typed value is committed (Enter / leaving the field),
                        // not on every keystroke (fix11 review).
                        if offset_resp.drag_stopped() || offset_resp.lost_focus() {
                            live_busy_update = true;
                        }
                        if let Some((run_preset, run_extra)) = &running_busy {
                            let shown = cfg.busy_sensitivity.trim().to_ascii_lowercase();
                            if shown != *run_preset || (cfg.busy_threshold_offset_db - run_extra).abs() > 0.05 {
                                ui.label(
                                    RichText::new(format!(
                                        "Running modem: {} ({:+.1} dB). Not applied yet; applies when you release the control.",
                                        run_preset, run_extra
                                    ))
                                    .color(Color32::from_rgb(245, 200, 100)),
                                );
                            }
                        } else if have_link_status {
                            ui.label(
                                RichText::new("This modem doesn't report its BUSY settings; changes apply on restart.")
                                    .color(Color32::from_rgb(245, 200, 100)),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label("Auto-expire pending TX (seconds):");
                    ui.horizontal(|ui| {
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut self.tx_expire_input)
                                .desired_width(70.0)
                                .hint_text("never"),
                        );
                        if resp.changed() || self.tx_expire_err.is_some() {
                            match ohf_app::config::parse_tx_expire_input(&self.tx_expire_input) {
                                Ok(v) => {
                                    cfg.tx_expire_sec = v;
                                    self.tx_expire_err = None;
                                }
                                Err(e) => self.tx_expire_err = Some(e),
                            }
                        }
                        if (resp.lost_focus() || resp.drag_stopped())
                            && self.tx_expire_err.is_none()
                            && expire_setting_differs(cfg.effective_tx_expire_sec(), running_tx_expire)
                            && is_connected
                        {
                            live_expire_update = Some(cfg.tx_expire_sec);
                        }
                        if let Some(running) = running_tx_expire {
                            if self.tx_expire_err.is_none() && expire_setting_differs(cfg.effective_tx_expire_sec(), Some(running)) {
                                let shown = match running {
                                    Some(v) => format!("{v:.0} s"),
                                    None => "never".to_string(),
                                };
                                ui.label(
                                    RichText::new(format!("Running modem: {shown}. Not applied yet; press Enter or leave the field."))
                                        .color(Color32::from_rgb(245, 200, 100)),
                                );
                            }
                        }
                        if let Some(err) = &self.tx_expire_err {
                            ui.label(RichText::new(err).color(Color32::from_rgb(255, 120, 110)));
                        } else if cfg.effective_tx_expire_sec().is_none() {
                            ui.label(
                                "Blank = never expire: a waiting message stays queued until the channel clears \
                                 (use Cancel / TX Hold to drop it).",
                            );
                        } else {
                            ui.label("A message held by BUSY or TX Hold is dropped after this long. Blank or 0 = never.");
                        }
                    });
                    ui.end_row();

                    let gain_lbl = match active_band.as_deref() {
                        Some(b) => format!("Digital TX Gain ({b}, remembered per band):"),
                        None => "Digital TX Gain (keep OS mixer ~100%, set power at rig):".to_owned(),
                    };
                    ui.label(gain_lbl);
                    let (gain_resp, gain_changed, gain_force) = tx_gain_slider(ui, &mut cfg.tx_gain);
                    if gain_changed || gain_resp.drag_stopped() {
                        cfg.set_tx_gain_for_band(active_band.as_deref(), cfg.tx_gain);
                        live_gain_update = Some((cfg.tx_gain, gain_force || gain_resp.drag_stopped()));
                    }
                    ui.end_row();
                });
            });

            ui.add_space(6.0);

            // STEP 3: CAT & PTT
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label(RichText::new("3. CAT & PTT Control").strong());
                egui::Grid::new("setup_step3").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                    ui.label("PTT Driver:");
                    egui::ComboBox::from_id_salt("ptt_kind")
                        .width(230.0)
                        .selected_text(cfg.ptt_kind.label_for_winlink_port(cfg.winlink_ctrl_port))
                        .show_ui(ui, |ui| {
                            for k in [
                                PttKind::Vox,
                                PttKind::Flrig,
                                PttKind::Rigctld,
                                PttKind::Civ,
                                PttKind::Kenwood,
                                PttKind::Rts,
                                PttKind::Dtr,
                            ] {
                                ui.selectable_value(
                                    &mut cfg.ptt_kind,
                                    k,
                                    k.label_for_winlink_port(cfg.winlink_ctrl_port),
                                );
                            }
                        });
                    ui.end_row();

                    match cfg.ptt_kind {
                        PttKind::Flrig => {
                            ui.label("FLRIG Host / Port:");
                            ui.horizontal(|ui| {
                                ui.add(egui::TextEdit::singleline(&mut cfg.flrig_host).desired_width(130.0));
                                ui.add(egui::DragValue::new(&mut cfg.flrig_port));
                            });
                            ui.end_row();
                        }
                        PttKind::Rigctld => {
                            let bundled = bundled_rigctld();
                            ui.label("rigctld:");
                            ui.horizontal(|ui| {
                                let resp = ui.add_enabled(
                                    bundled.is_some(),
                                    egui::Checkbox::new(&mut cfg.rigctld_managed, "Start rigctld for me"),
                                );
                                if bundled.is_none() {
                                    resp.on_disabled_hover_text(
                                        "No hamlib/rigctld next to ohf-gui and none on PATH. Run your own rigctld and enter its port below.",
                                    );
                                } else {
                                    resp.on_hover_text(
                                        "The modem starts Hamlib rigctld with the model and rig path below, restarts it if it \
                                         dies, and stops it when the modem stops. Off = use a rigctld you run yourself \
                                         (WSJT-X, a script, a service).",
                                    );
                                }
                            });
                            ui.end_row();

                            let managed = cfg.rigctld_managed && bundled.is_some();
                            if managed {
                                ui.label("Radio preset:");
                                egui::ComboBox::from_id_salt("rigctld_preset")
                                    .width(230.0)
                                    .selected_text(
                                        cfg.selected_rigctld_preset_label().unwrap_or("Custom"),
                                    )
                                    .show_ui(ui, |ui| {
                                        for p in ohf_app::config::RIGCTLD_PRESETS {
                                            if ui.selectable_label(false, p.label).clicked() {
                                                cfg.rigctld_model = p.model;
                                                cfg.rigctld_serial_speed = p.serial_speed;
                                                if !p.rig_path.is_empty() {
                                                    cfg.rigctld_rig_path = p.rig_path.into();
                                                } else if ohf_app::config::is_tcp_rig_path(
                                                    &cfg.rigctld_rig_path,
                                                ) {
                                                    cfg.rigctld_rig_path.clear();
                                                }
                                            }
                                        }
                                    });
                                ui.end_row();

                                ui.label("Hamlib Model / Rig Path / Baud:");
                                ui.horizontal(|ui| {
                                    ui.add(egui::DragValue::new(&mut cfg.rigctld_model).range(1..=99999))
                                        .on_hover_text("Hamlib model number (rigctl -l lists them). 2031 = TS-590S, 2037 = TS-590SG, 2036 = Flex SmartSDR.");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut cfg.rigctld_rig_path)
                                            .desired_width(130.0)
                                            .hint_text(if cfg!(windows) {
                                                "COM3 or 127.0.0.1:60000"
                                            } else {
                                                "/dev/ttyUSB0 or 127.0.0.1:60000"
                                            }),
                                    );
                                    if !serial_list.is_empty() {
                                        egui::ComboBox::from_id_salt("rigctld_port_pick")
                                            .selected_text("Detected...")
                                            .show_ui(ui, |ui| {
                                                for p in &serial_list {
                                                    if ui
                                                        .selectable_label(
                                                            false,
                                                            format!("{} ({})", p.port, p.description),
                                                        )
                                                        .clicked()
                                                    {
                                                        cfg.rigctld_rig_path = p.port.clone();
                                                    }
                                                }
                                            });
                                    }
                                    ui.add(egui::DragValue::new(&mut cfg.rigctld_serial_speed).range(0..=460800))
                                        .on_hover_text("Serial baud rate; 0 = Hamlib default. Ignored for TCP rigs.");
                                });
                                ui.end_row();
                                if cfg.rigctld_model == 1 || cfg.rigctld_model == 6 {
                                    ui.label("");
                                    ui.label(
                                        RichText::new("Model 1/6 is Hamlib's Dummy rig, not a radio.")
                                            .color(Color32::from_rgb(255, 150, 90)),
                                    );
                                    ui.end_row();
                                }
                                ui.label("rigctld Listen Port:");
                                ui.add(egui::DragValue::new(&mut cfg.rigctld_port));
                                ui.end_row();
                            } else {
                                ui.label("rigctld Host / Port:");
                                ui.horizontal(|ui| {
                                    ui.add(egui::TextEdit::singleline(&mut cfg.rigctld_host).desired_width(130.0));
                                    ui.add(egui::DragValue::new(&mut cfg.rigctld_port));
                                });
                                ui.end_row();
                            }
                        }
                        PttKind::Civ => {
                            ui.label("CI-V Port / Baud / Addr:");
                            ui.horizontal(|ui| {
                                ui.add(egui::TextEdit::singleline(&mut cfg.civ_port).desired_width(130.0));
                                if !serial_list.is_empty() {
                                    egui::ComboBox::from_id_salt("civ_pick")
                                        .selected_text("Detected...")
                                        .show_ui(ui, |ui| {
                                            for p in &serial_list {
                                                if ui
                                                    .selectable_label(false, format!("{} ({})", p.port, p.description))
                                                    .clicked()
                                                {
                                                    cfg.civ_port = p.port.clone();
                                                }
                                            }
                                        });
                                }
                                ui.add(egui::DragValue::new(&mut cfg.civ_baud));
                                ui.add(egui::TextEdit::singleline(&mut cfg.civ_addr).desired_width(54.0));
                            });
                            ui.end_row();
                        }
                        PttKind::Kenwood => {
                            ui.label("CAT Port / Baud:");
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut cfg.kenwood_port)
                                        .desired_width(130.0)
                                        .hint_text(if cfg!(windows) { "COM5" } else { "/dev/ttyUSB0" }),
                                );
                                if !serial_list.is_empty() {
                                    egui::ComboBox::from_id_salt("kw_cat_pick")
                                        .selected_text("Detected...")
                                        .show_ui(ui, |ui| {
                                            for p in &serial_list {
                                                if ui
                                                    .selectable_label(false, format!("{} ({})", p.port, p.description))
                                                    .clicked()
                                                {
                                                    cfg.kenwood_port = p.port.clone();
                                                }
                                            }
                                        });
                                }
                                ui.add(egui::DragValue::new(&mut cfg.kenwood_baud));
                            });
                            ui.end_row();

                            ui.label("PTT Method / Separate Port:");
                            ui.horizontal(|ui| {
                                let kw_mode_norm = cfg.kenwood_ptt_mode.trim().to_ascii_lowercase();
                                let mode_lbl = match kw_mode_norm.as_str() {
                                    "cat_data" | "tx1" => "CAT DATA (TX1;/RX;)",
                                    "rts" => "Serial RTS",
                                    "dtr" => "Serial DTR",
                                    _ => "CAT (TX;/RX;)",
                                };
                                egui::ComboBox::from_id_salt("kw_ptt_mode")
                                    .width(155.0)
                                    .selected_text(mode_lbl)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut cfg.kenwood_ptt_mode, "cat".into(), "CAT (TX;/RX;)");
                                        ui.selectable_value(
                                            &mut cfg.kenwood_ptt_mode,
                                            "cat_data".into(),
                                            "CAT DATA (TX1;/RX;)",
                                        )
                                        .on_hover_text(
                                            "Kenwood DATA SEND (TX1;): mutes front mic and routes rear USB/DATA audio (TS-590S Menu #63=USB, TS-590SG Menu #69=USB, TS-890S).",
                                        );
                                        ui.selectable_value(&mut cfg.kenwood_ptt_mode, "rts".into(), "Serial RTS");
                                        ui.selectable_value(&mut cfg.kenwood_ptt_mode, "dtr".into(), "Serial DTR");
                                    });
                                let kw_mode_after = cfg.kenwood_ptt_mode.trim().to_ascii_lowercase();
                                if kw_mode_after == "rts" || kw_mode_after == "dtr" {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut cfg.kenwood_ptt_port)
                                            .desired_width(130.0)
                                            .hint_text("Same as CAT, or COMx"),
                                    );
                                    if !serial_list.is_empty() {
                                        egui::ComboBox::from_id_salt("kw_ptt_pick")
                                            .selected_text("Detected...")
                                            .show_ui(ui, |ui| {
                                                for p in &serial_list {
                                                    if ui
                                                        .selectable_label(false, format!("{} ({})", p.port, p.description))
                                                        .clicked()
                                                    {
                                                        cfg.kenwood_ptt_port = p.port.clone();
                                                    }
                                                }
                                            });
                                    }
                                }
                                let same_port_rts_ptt = kw_mode_after == "rts"
                                    && (cfg.kenwood_ptt_port.trim().is_empty()
                                        || cfg.kenwood_ptt_port.trim() == cfg.kenwood_port.trim());
                                ui.add_enabled(
                                    !same_port_rts_ptt,
                                    egui::Checkbox::new(
                                        &mut cfg.kenwood_rts_high,
                                        "Assert RTS high (TS-590S/SG)",
                                    ),
                                )
                                .on_hover_text(
                                    "Hold RTS high (DTR low) while the CAT port is open. Required by Kenwood TS-590S/SG USB CAT to answer FA; dial polls (both CAT and CAT DATA modes). Leave unchecked on TS-890S, Elecraft, Flex, or any interface where RTS keys TX.",
                                );
                            });
                            ui.end_row();
                        }
                        PttKind::Rts | PttKind::Dtr => {
                            ui.label("Serial Port:");
                            ui.horizontal(|ui| {
                                ui.add(egui::TextEdit::singleline(&mut cfg.serial_port).desired_width(160.0));
                                if !serial_list.is_empty() {
                                    egui::ComboBox::from_id_salt("ser_pick")
                                        .selected_text("Detected...")
                                        .show_ui(ui, |ui| {
                                            for p in &serial_list {
                                                if ui
                                                    .selectable_label(false, format!("{} ({})", p.port, p.description))
                                                    .clicked()
                                                {
                                                    cfg.serial_port = p.port.clone();
                                                }
                                            }
                                        });
                                }
                            });
                            ui.end_row();
                        }
                        PttKind::Vox => {}
                    }
                });
            });

            let busy_fields = (cfg.busy_sensitivity.clone(), cfg.busy_threshold_offset_db);
            drop(st);
            if let Some((g, force)) = live_gain_update.take() {
                self.push_live_tx_gain(g, is_connected, force);
            }
            // fix11: BUSY sensitivity / offset and pending-TX auto-expire go to the running daemon right away.
            if live_busy_update {
                self.ctrl.set_busy_settings_live(busy_fields.0, busy_fields.1);
            }
            if let Some(expire) = live_expire_update {
                self.ctrl.set_tx_expire_live(expire);
            }
            if let Some((same, bands)) = self.pending_qsy_cfg_push.take() {
                self.ctrl.set_qsy_config_live(same, bands);
            }
            if let Some((en, hz)) = self.pending_ohfd_cfg_push.take() {
                self.ctrl.set_ohfd_config_live(en, hz, None);
            }
            if open_deep_snr_clicked {
                self.tab = ActiveTab::DeepSnr;
            }
            if ml_telem_preview_clicked {
                self.ctrl.ml_telemetry_preview();
            }
            if ml_telem_upload_clicked {
                self.ctrl.ml_telemetry_upload_now();
            }
            if let Some(acm_m) = live_acm_mode_update {
                self.ctrl.set_acm_mode_live(&acm_m);
            }
            if let Some(busy_m) = live_busy_ml_mode_update {
                self.ctrl.set_busy_ml_mode_live(&busy_m);
            }
            if refresh_clicked {
                self.ctrl.refresh_devices();
            }
            if let Some(en) = live_narrow_slots {
                self.ctrl.set_narrow_slots_live(en);
            }
            if let Some(en) = live_monitor {
                self.ctrl.set_monitor_dgrams_live(en);
            }
            if let Some(en) = live_cw_id {
                self.ctrl.set_cw_id_live(en);
            }
            if let Some(en) = live_narrow_only_setup {
                self.ctrl.set_narrow_only_setup(en);
            }
            if let Some(pid) = live_profile_select {
                let _ = self.ctrl.set_bandplan_profile(&pid);
            }
            if let Some(enf) = live_enforce_bandplan {
                self.ctrl.set_enforce_bandplan(enf);
            }
            if sync_profiles_clicked {
                self.ctrl.check_verified_profiles();
            }
            if reload_profiles_clicked {
                self.ctrl.reload_bandplan_profiles();
            }
            if import_profile_clicked {
                let ctrl_c = Arc::clone(&self.ctrl);
                let out_slot = Arc::clone(&self.profile_import_result);
                let ctx_c = ui.ctx().clone();
                std::thread::spawn(move || {
                    if let Some(src) = rfd::FileDialog::new()
                        .set_title("Import Bandplan Profile (.toml)")
                        .add_filter("TOML Bandplan Profile", &["toml"])
                        .pick_file()
                    {
                        let outcome = match ctrl_c.import_profile_file(&src, false) {
                            Ok((p, dest)) => ProfileImportOutcome::Imported(format!(
                                "Imported {} ({}) -> {}",
                                p.name,
                                p.id,
                                dest.display()
                            )),
                            Err(BandplanError::AlreadyExists(id)) => {
                                ProfileImportOutcome::ConfirmOverwrite { id, src }
                            }
                            Err(e) => ProfileImportOutcome::Error(e.to_string()),
                        };
                        if let Ok(mut s) = out_slot.lock() {
                            *s = Some(outcome);
                        }
                        ctx_c.request_repaint();
                    }
                });
            }
            if let Some(draft) = open_customizer_for {
                let base_id = draft.id.clone();
                let new_id = if base_id.ends_with("-custom") {
                    base_id
                } else {
                    format!("{base_id}-custom")
                };
                self.profile_edit_id = new_id;
                self.profile_edit_name = format!("{} (Custom)", draft.name);
                self.profile_edit_new_band = draft
                    .bands
                    .first()
                    .map(|b| b.band.clone())
                    .unwrap_or_else(|| "80m".into());
                self.profile_edit_new_label.clear();
                self.profile_edit_new_mhz.clear();
                self.profile_edit_new_note.clear();
                self.profile_edit_new_narrow = false;
                self.profile_edit_feedback = None;
                self.profile_edit_draft = Some(draft);
                self.show_profile_modal = true;
            }
            ui.add_space(8.0);

            // APPLY / START MODEM BUTTON (right after Steps 1-3 so Step 4 tests live hardware!)
            let pending_restart = self.ctrl.state.lock().unwrap().pending_restart_settings();
            if !pending_restart.is_empty() {
                egui::Frame::NONE
                    .fill(Color32::from_rgb(72, 48, 14))
                    .stroke(egui::Stroke::new(1.0, Color32::from_rgb(232, 174, 62)))
                    .corner_radius(5.0)
                    .inner_margin(egui::Margin::symmetric(8, 5))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            pill(
                                ui,
                                "Restart required",
                                Color32::from_rgb(156, 94, 18),
                                Color32::from_rgb(255, 240, 200),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "Modified startup-only setting(s): {} — click 'Save & Start / Restart Modem' below to apply.",
                                    pending_restart.join(", ")
                                ))
                                .size(11.5)
                                .color(Color32::from_rgb(255, 228, 168)),
                            );
                        });
                    });
                ui.add_space(4.0);
            }
            ui.horizontal(|ui| {
                let lifecycle_busy = self.ctrl.is_lifecycle_busy();
                let setup_valid = self.is_setup_valid();
                let start_label = if lifecycle_busy {
                    "Starting / Stopping Modem..."
                } else if !pending_restart.is_empty() {
                    "Save & Restart Modem (Apply Changes)"
                } else {
                    "Save & Start / Restart Modem"
                };
                let start_btn = if !pending_restart.is_empty() && !lifecycle_busy {
                    egui::Button::new(
                        RichText::new(start_label)
                            .strong()
                            .size(13.0)
                            .color(Color32::from_rgb(255, 244, 214)),
                    )
                    .fill(Color32::from_rgb(156, 90, 18))
                } else {
                    egui::Button::new(RichText::new(start_label).strong().size(13.0))
                };
                if ui
                    .add_enabled(setup_valid && !lifecycle_busy, start_btn)
                    .on_disabled_hover_text(if lifecycle_busy {
                        "Modem start/stop transition is already in progress."
                    } else {
                        "Fix highlighted validation errors in Setup before saving."
                    })
                    .clicked()
                {
                    {
                        let mut st = self.ctrl.state.lock().unwrap();
                        st.config.first_run_complete = true;
                    }
                    self.ctrl.save_config();
                    let c = Arc::clone(&self.ctrl);
                    std::thread::spawn(move || c.start_or_connect());
                }
                if ui
                    .add_enabled(setup_valid, egui::Button::new("Save Only"))
                    .on_disabled_hover_text("Fix highlighted validation errors in Setup before saving.")
                    .clicked()
                {
                    {
                        let mut st = self.ctrl.state.lock().unwrap();
                        if !st.config.first_run_complete
                            && st.config.is_ready_to_mark_setup_complete()
                        {
                            st.config.first_run_complete = true;
                        }
                    }
                    self.ctrl.save_config();
                }
                {
                    let mut auto_start = self.ctrl.state.lock().unwrap().config.auto_start_modem;
                    if ui
                        .checkbox(&mut auto_start, "Auto-start modem on launch")
                        .on_hover_text(
                            "Automatically start and connect the modem whenever open-hf-2800 opens (once a callsign or remote daemon is configured).",
                        )
                        .changed()
                    {
                        {
                            let mut st = self.ctrl.state.lock().unwrap();
                            st.config.auto_start_modem = auto_start;
                        }
                        if setup_valid {
                            self.ctrl.save_config();
                        }
                    }
                }
                match &conn_state {
                    ConnectionState::Connected { .. } => {
                        if let Some((text, color)) = cat_problem(cat_status.as_ref()) {
                            let (cfg_ptt, cfg_kw_rts) = {
                                let st = self.ctrl.state.lock().unwrap();
                                (st.config.ptt_kind, st.config.kenwood_rts_high)
                            };
                            ui.label(RichText::new(format!("Modem live · {text}")).strong().color(color))
                                .on_hover_text(cat_problem_help(cat_status.as_ref(), cfg_ptt, cfg_kw_rts));
                        } else if let Some(f) = dial_hz {
                            ui.label(
                                RichText::new(format!("Modem live · CAT {:.4} MHz", f / 1e6))
                                    .monospace()
                                    .color(Color32::from_rgb(125, 240, 170)),
                            );
                        } else {
                            ui.label(
                                RichText::new("Modem live")
                                    .color(Color32::from_rgb(125, 240, 170)),
                            );
                        }
                    }
                    ConnectionState::Connecting => {
                        ui.label(
                            RichText::new("Starting modem...")
                                .color(Color32::from_rgb(245, 210, 110)),
                        );
                    }
                    ConnectionState::Error(msg) => {
                        ui.label(
                            RichText::new(format!("Start failed: {msg}"))
                                .color(Color32::from_rgb(255, 130, 120)),
                        );
                        if ui.small_button("Show Logs").clicked() {
                            self.show_logs_drawer = true;
                        }
                    }
                    ConnectionState::Disconnected => {
                        ui.label(
                            RichText::new("Click Save & Start Modem to apply settings before testing PTT")
                                .color(Color32::from_rgb(245, 200, 100)),
                        );
                    }
                }
            });

            ui.add_space(8.0);

            // STEP 4: Calibration & Live Hardware Verification
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label(RichText::new("4. Hardware Verification & Zero-ALC Calibration").strong());
                ui.label("Set rig to USB-DATA, 2.8-3.0 kHz filter, NB/NR/COMP OFF, AGC-Slow. Transmit into a dummy load and adjust Digital TX Gain / USB MOD for 0-1 bar ALC.");
                ui.add_space(4.0);

                // Live Digital TX Gain slider right inside Step 4 so the operator can tune ALC smoothly while transmitting.
                let mut step4_gain_update: Option<(f32, bool)> = None;
                let mut save_gain_clicked = false;
                ui.horizontal_wrapped(|ui| {
                    let active_band = self.ctrl.active_band_key();
                    let live_lbl = match active_band.as_deref() {
                        Some(b) => format!("Live Digital TX Gain ({b}):"),
                        None => "Live Digital TX Gain:".to_owned(),
                    };
                    ui.label(RichText::new(live_lbl).strong());
                    let mut cur_gain = self.ctrl.state.lock().unwrap().config.tx_gain;
                    let (resp, gain_changed, gain_force) = tx_gain_slider(ui, &mut cur_gain);
                    if gain_changed || resp.drag_stopped() {
                        self.ctrl
                            .state
                            .lock()
                            .unwrap()
                            .config
                            .set_tx_gain_for_band(active_band.as_deref(), cur_gain);
                        step4_gain_update = Some((cur_gain, gain_force || resp.drag_stopped()));
                    }
                    if ui
                        .small_button("Save Gain")
                        .on_hover_text("Persist the current Digital TX Gain for this band to client.toml without restarting the modem")
                        .clicked()
                    {
                        save_gain_clicked = true;
                    }
                    if let Some(g_live) = live_tx_gain {
                        ui.label(
                            RichText::new(format!("(daemon live: {:.2})", g_live))
                                .monospace()
                                .size(11.0)
                                .color(Color32::from_rgb(135, 195, 165)),
                        );
                    }
                });
                if let Some((g, force)) = step4_gain_update {
                    self.push_live_tx_gain(g, is_connected, force);
                }
                if save_gain_clicked {
                    let saved = self.ctrl.save_active_band_tx_gain();
                    let msg = match saved {
                        Some((b, g)) => format!("Saved Digital TX Gain {g:.2} for {b} to config."),
                        None => "Saved Digital TX Gain to config.".to_owned(),
                    };
                    self.ctrl.state.lock().unwrap().set_last_notice(msg);
                }

                ui.add_space(4.0);
                let can_cal_start = is_connected && !tx_hold && !unattended;
                let disabled_tip = if !is_connected {
                    "Click 'Save & Start / Restart Modem' above first"
                } else if unattended {
                    "TX calibration is disabled in --unattended mode"
                } else {
                    "Turn TX Hold OFF in the top bar before calibrating"
                };

                // Waveform picker (G4/N1 OFDM with real PAPR vs clean 1500 Hz tone)
                ui.horizontal_wrapped(|ui| {
                    ui.label("Calibration signal:");
                    let ofdm_lbl = if narrow_only { "N1 Narrow OFDM" } else { "G4 OFDM (real PAPR)" };
                    ui.add_enabled_ui(!calibrating_tx, |ui| {
                        ui.radio_value(&mut self.cal_mode, CalibrateMode::BurstG4, ofdm_lbl);
                        ui.radio_value(&mut self.cal_mode, CalibrateMode::Tone, "1500 Hz Tone");
                    });
                });

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(can_cal_start && !calibrating_tx, egui::Button::new("Test PTT (0.5 s)"))
                        .on_disabled_hover_text(disabled_tip)
                        .clicked()
                    {
                        let _ = self.ctrl.ptt_test(500);
                    }

                    // Momentary click-and-hold calibration TX button (K5CG request)
                    let hold_lbl = if self.cal_hold_active {
                        RichText::new("📡 CALIBRATING — RELEASE TO STOP").strong().color(Color32::WHITE)
                    } else {
                        RichText::new("Hold to Calibrate TX").strong()
                    };
                    let mut hold_btn = egui::Button::new(hold_lbl).sense(egui::Sense::click_and_drag());
                    if self.cal_hold_active {
                        hold_btn = hold_btn.fill(Color32::from_rgb(190, 42, 42));
                    }
                    let hold_enabled = can_cal_start && (!calibrating_tx || self.cal_hold_active);
                    let hold_resp = ui
                        .add_enabled(hold_enabled, hold_btn)
                        .on_hover_text("Press and hold mouse button to transmit continuously; release to drop PTT immediately (15 s watchdog limit).")
                        .on_disabled_hover_text(disabled_tip);
                    let pointer_down = ui.ctx().input(|i| i.pointer.primary_down());
                    let held_now = hold_enabled && hold_resp.is_pointer_button_down_on() && pointer_down;
                    if held_now && !self.cal_hold_active {
                        self.cal_hold_active = true;
                        self.cal_started_at = Some(std::time::Instant::now());
                        self.ctrl.calibrate_tx_with_duration(self.cal_mode, 15.0);
                    } else if !held_now && self.cal_hold_active {
                        self.cal_hold_active = false;
                        self.cal_started_at = None;
                        self.ctrl.stop_calibrate_tx();
                    }

                    // Toggle Start / Stop calibration TX button (hands-free so operator can drag the Live TX Gain slider)
                    let rem_sec = self
                        .cal_started_at
                        .map(|t| (15.0_f32 - t.elapsed().as_secs_f32()).max(0.0))
                        .unwrap_or(15.0);
                    if calibrating_tx && !self.cal_hold_active {
                        let stop_btn = egui::Button::new(
                            RichText::new(format!("■ STOP CALIBRATION TX ({:.0}s)", rem_sec.ceil()))
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(Color32::from_rgb(195, 38, 38));
                        if ui
                            .add(stop_btn)
                            .on_hover_text("Immediately stops calibration TX and drops PTT (or press Esc).")
                            .clicked()
                        {
                            self.cal_started_at = None;
                            self.ctrl.stop_calibrate_tx();
                        }
                    } else if ui
                        .add_enabled(
                            can_cal_start && !self.cal_hold_active,
                            egui::Button::new("Start Calibration TX (15s)"),
                        )
                        .on_hover_text(
                            "Click once to transmit continuously for up to 15 s (PttWatchdog limit) while you drag Live Digital TX Gain. Click STOP or press Esc anytime.",
                        )
                        .on_disabled_hover_text(disabled_tip)
                        .clicked()
                    {
                        self.cal_started_at = Some(std::time::Instant::now());
                        self.ctrl.calibrate_tx_with_duration(self.cal_mode, 15.0);
                    }

                    if calibrating_tx {
                        ui.label(
                            RichText::new("TX LIVE · Esc to stop")
                                .strong()
                                .color(Color32::from_rgb(255, 115, 95)),
                        );
                    }

                    if let Some(tc) = &tx_check {
                        let tc_poor = tc.is_poor_suspected();
                        let (summary, col) = match tc.state.as_str() {
                            "confirmed" => (
                                format!(
                                    "Peer TX check: Clean ({:.1} dB EVM)",
                                    tc.best_evm_db.unwrap_or(-26.0)
                                ),
                                Color32::from_rgb(130, 235, 165),
                            ),
                            "not_confirmed" => {
                                let evm_txt = tc
                                    .best_evm_db
                                    .map(|e| format!("{e:.1} dB EVM"))
                                    .unwrap_or_else(|| "--".into());
                                if tc_poor {
                                    (
                                        format!("Peer TX check: Check ALC (best {evm_txt})"),
                                        Color32::from_rgb(255, 130, 120),
                                    )
                                } else {
                                    (
                                        format!("Peer TX check: Not yet confirmed (best {evm_txt})"),
                                        Color32::from_rgb(245, 220, 125),
                                    )
                                }
                            }
                            _ => (
                                "Peer TX check: Waiting for on-air Wide QSO reports".into(),
                                Color32::from_rgb(175, 185, 200),
                            ),
                        };
                        let mut tip = String::from(
                            "Passive cleanliness check measured by remote stations during connected Wide (G1–G7) QSOs and returned in SACKs — Calibration TX does not update this. A peer report of -26.0 dB EVM or better confirms clean <2.8 kHz TX.",
                        );
                        if let Some(h) = &tc.hint {
                            tip.push_str("\n\n");
                            tip.push_str(h);
                        }
                        ui.label(RichText::new(summary).monospace().size(11.0).color(col))
                            .on_hover_text(tip);
                    }
                });
            });

            ui.add_space(8.0);

            // STEP 5: Software Updates (GitHub Releases)
            let (update_state, mut auto_upd, mut include_pre, gpu_info, gpu_sw) = {
                let st = self.ctrl.state.lock().unwrap();
                (
                    st.update_state.clone(),
                    st.config.auto_check_updates,
                    st.config.update_include_prereleases,
                    st.gpu_adapter_info.clone(),
                    st.gpu_is_software,
                )
            };
            let install_kind = detect_install_kind();
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("5. Software Updates").strong());
                    ui.label(
                        RichText::new(format!("v{CURRENT_VERSION} · {}", install_kind.label()))
                            .monospace()
                            .size(10.5)
                            .color(Color32::from_rgb(150, 175, 200)),
                    );
                });
                if let Some(gpu) = &gpu_info {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("Graphics: {gpu}"))
                                .monospace()
                                .size(10.0)
                                .color(if gpu_sw {
                                    Color32::from_rgb(245, 200, 95)
                                } else {
                                    Color32::from_rgb(130, 155, 180)
                                }),
                        );
                        if gpu_sw {
                            ui.label(
                                RichText::new(format!(
                                    "(software fallback — waterfall UI capped to {} Hz to save CPU)",
                                    ohf_app::SOFTWARE_RENDERER_MAX_WAKE_FPS
                                ))
                                .size(10.0)
                                .color(Color32::from_rgb(245, 200, 95)),
                            );
                        }
                    });
                }
                ui.horizontal_wrapped(|ui| {
                    let mut pref_changed = false;
                    pref_changed |= ui
                        .checkbox(&mut auto_upd, "Check for updates on startup")
                        .changed();
                    pref_changed |= ui
                        .checkbox(&mut include_pre, "Include beta / pre-release updates")
                        .changed();
                    if pref_changed {
                        {
                            let mut st = self.ctrl.state.lock().unwrap();
                            st.config.auto_check_updates = auto_upd;
                            st.config.update_include_prereleases = include_pre;
                        }
                        self.ctrl.save_config();
                    }
                });
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    let busy = matches!(
                        update_state,
                        UpdateState::Checking
                            | UpdateState::Downloading { .. }
                            | UpdateState::LaunchingInstaller { .. }
                    );
                    if ui
                        .add_enabled(!busy, egui::Button::new("Check for Updates"))
                        .clicked()
                    {
                        self.ctrl.check_for_updates(true);
                    }
                    match &update_state {
                        UpdateState::Idle => {}
                        UpdateState::Checking => {
                            ui.label(
                                RichText::new("Checking GitHub Releases...")
                                    .color(Color32::from_rgb(165, 200, 235)),
                            );
                        }
                        UpdateState::UpToDate { latest_tag } => {
                            let msg = match latest_tag {
                                Some(t) => format!("Up to date (latest: {t})."),
                                None => "Up to date.".into(),
                            };
                            ui.label(RichText::new(msg).color(Color32::from_rgb(130, 240, 175)));
                        }
                        UpdateState::Available(rel) => {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(format!("View & Install v{}", rel.version))
                                            .strong()
                                            .color(Color32::WHITE),
                                    )
                                    .fill(Color32::from_rgb(24, 108, 66)),
                                )
                                .clicked()
                            {
                                self.show_update_modal = true;
                            }
                        }
                        UpdateState::Downloading { version, stage } => {
                            ui.label(
                                RichText::new(format!("v{version}: {stage}"))
                                    .color(Color32::from_rgb(245, 210, 110)),
                            );
                        }
                        UpdateState::ManualInstallReady {
                            version, file_path, ..
                        } => {
                            ui.label(
                                RichText::new(format!(
                                    "Verified v{version} package saved to {}",
                                    file_path.display()
                                ))
                                .color(Color32::from_rgb(130, 240, 175)),
                            );
                            if ui.small_button("View Instructions").clicked() {
                                self.show_update_modal = true;
                            }
                            if ui.small_button("Open Folder").clicked() {
                                if let Some(p) = file_path.parent() {
                                    open_in_file_manager(&p.to_string_lossy());
                                }
                            }
                        }
                        UpdateState::LaunchingInstaller { detail, .. } => {
                            ui.label(
                                RichText::new(detail).color(Color32::from_rgb(130, 240, 175)),
                            );
                        }
                        UpdateState::Error(err) => {
                            ui.label(
                                RichText::new(format!("Update error: {err}"))
                                    .color(Color32::from_rgb(255, 130, 120)),
                            );
                        }
                    }
                });
            });
        });
    }
}

impl OhfGuiApp {
    /// Keep Tab 1's `cq_input` synchronized with `config.rapid_qso_cq`, `callsign`, and `grid`
    /// whenever the operator hasn't typed a custom override into Tab 1 (prevents first-run
    /// `"CQ DE N0CALL"` from sticking after the First-Run Wizard or Setup edits).
    fn sync_auto_cq_input(&mut self) {
        let expanded = {
            let st = self.ctrl.state.lock().unwrap();
            format_rapid_qso_cq(
                &st.config.rapid_qso_cq,
                &st.config.callsign,
                &st.config.grid,
            )
        };
        sync_auto_cq_text(&mut self.cq_input, &mut self.cq_input_auto, expanded);
    }
}

impl eframe::App for OhfGuiApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.sync_auto_cq_input();
        if self.log_render_stats {
            self.stats_window_frames += 1;
            let elapsed = self.stats_window_start.elapsed().as_secs_f64();
            if elapsed >= 1.0 {
                let fps = self.stats_window_frames as f64 / elapsed;
                eprintln!(
                    "[ohf-gui] render_stats: frames={} elapsed_sec={:.2} fps={:.1}",
                    self.stats_window_frames, elapsed, fps
                );
                self.stats_window_frames = 0;
                self.stats_window_start = std::time::Instant::now();
            }
        }
        let ctx = &ui.ctx().clone();
        if self.ctrl.state.lock().unwrap().update_restart_requested {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        // Automated docs screenshot capture state machine (`--capture-docs <dir>`)
        if let Some(dir) = self.capture_dir.clone() {
            let nat = ctx.native_pixels_per_point().unwrap_or(1.0);
            if nat > 0.0 && (ctx.pixels_per_point() - 1.0).abs() > 0.01 {
                ctx.set_zoom_factor(1.0 / nat);
                self.capture_wait_frames = self.capture_wait_frames.max(3);
            }
            const STEPS: [(ActiveTab, &str); 7] = [
                (ActiveTab::ChatFiles, "01_chat_files"),
                (ActiveTab::RapidQso, "02_rapid_qso"),
                (ActiveTab::Winlink, "03_winlink"),
                (ActiveTab::Setup, "04_setup"),
                (ActiveTab::Roundtable, "05_roundtable"),
                (ActiveTab::DeepSnr, "06_deep_snr"),
                (ActiveTab::BandAdvisor, "07_band_advisor"),
            ];
            let shot = self.capture_shot.lock().unwrap().take();
            if let Some(img) = shot {
                if self.capture_step < STEPS.len() {
                    let name = STEPS[self.capture_step].1;
                    let _ = std::fs::create_dir_all(&dir);
                    let w = img.width();
                    let h = img.height();
                    let mut rgb = Vec::with_capacity(w * h * 3);
                    for px in img.pixels() {
                        rgb.push(px.r());
                        rgb.push(px.g());
                        rgb.push(px.b());
                    }
                    let hdr = format!("P6\n{w} {h}\n255\n");
                    let mut ppm = Vec::with_capacity(hdr.len() + rgb.len());
                    ppm.extend_from_slice(hdr.as_bytes());
                    ppm.extend_from_slice(&rgb);
                    let _ = std::fs::write(dir.join(format!("{name}.ppm")), ppm);
                    self.capture_step += 1;
                    self.capture_requested = false;
                    self.capture_wait_frames = 3;
                }
            }
            if self.capture_step >= STEPS.len() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                self.tab = STEPS[self.capture_step].0;
                if self.tab == ActiveTab::DeepSnr {
                    self.deep_snr_tab.rep_plan = crate::deep_snr_tab::RepeatPlanChoice::Cycle60_120;
                    self.deep_snr_tab.rep_offset = crate::deep_snr_tab::RepeatOffsetChoice::Spread;
                    self.deep_snr_tab.rep_power_step = ohf_app::OhfdPowerStep::StepDown3dB;
                }
                if self.capture_wait_frames > 0 {
                    self.capture_wait_frames -= 1;
                } else if !self.capture_requested {
                    self.capture_requested = true;
                    let slot = Arc::clone(&self.capture_shot);
                    let ctx_c = ctx.clone();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                        egui::ScreenshotCallback::new(move |img| {
                            *slot.lock().unwrap() = Some(img);
                            ctx_c.request_repaint();
                        }),
                    ));
                }
                ctx.request_repaint();
            }
        }

        // Handle OS drag-and-drop files onto the window -> send via Stream #2!
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        for f in dropped {
            self.ctrl.send_file(f.path());
            self.tab = ActiveTab::ChatFiles;
        }

        // Visual drag-hover overlay when OS/WM sends hovered_files
        let hovering_file = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if hovering_file {
            let screen = ctx.content_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("file_drop_overlay"),
            ));
            painter.rect_filled(screen, 0.0, Color32::from_rgba_unmultiplied(12, 24, 38, 185));
            painter.text(
                screen.center(),
                egui::Align2::CENTER_CENTER,
                "Drop file to transmit over HF (Stream #2)",
                egui::FontId::proportional(22.0),
                Color32::from_rgb(120, 235, 255),
            );
        }

        // Top HUD
        self.show_top_hud(ui);

        // Optional Daemon Diagnostics Log Drawer
        if self.show_logs_drawer {
            egui::Panel::bottom("logs_drawer")
                .resizable(true)
                .default_size(130.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong("Daemon Log");
                        if ui.small_button("Close").clicked() {
                            self.show_logs_drawer = false;
                        }
                    });
                    let logs = self.ctrl.daemon_logs.lock().unwrap().clone();
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for line in &logs {
                                ui.label(RichText::new(line).monospace().size(10.5));
                            }
                        });
                });
        }

        // Central Panel: High-Refresh RF Deck + Workspace Tabs
        egui::CentralPanel::default().show(ui, |ui| {
            // Notice banner if present
            let notice = self.ctrl.state.lock().unwrap().last_notice.clone();
            if let Some(msg) = notice {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(msg).color(Color32::from_rgb(250, 200, 95)));
                    if ui.small_button("×").clicked() {
                        self.ctrl.state.lock().unwrap().last_notice = None;
                    }
                });
            }

            // Resizable RF Deck (Spectrum + 60-144+ Hz GPU Waterfall + Constellation + Audio Meters)
            show_rf_deck(ui, &self.ctrl, self.deck_height);

            // Draggable splitter handle between RF deck and workspace tabs
            let (sep_rect, sep_resp) = ui.allocate_exact_size(
                egui::Vec2::new(ui.available_width(), 6.0),
                egui::Sense::drag(),
            );
            if sep_resp.dragged() {
                self.deck_height = (self.deck_height + sep_resp.drag_delta().y).clamp(185.0, 520.0);
            }
            let sep_col = if sep_resp.hovered() || sep_resp.dragged() {
                Color32::from_rgb(85, 195, 235)
            } else {
                Color32::from_rgb(42, 52, 68)
            };
            ui.painter().line_segment(
                [
                    egui::Pos2::new(sep_rect.left(), sep_rect.center().y),
                    egui::Pos2::new(sep_rect.right(), sep_rect.center().y),
                ],
                egui::Stroke::new(2.0_f32, sep_col),
            );

            if self.show_report_modal {
                self.show_report_dialog(ctx);
            }
            if self.show_qsl_modal {
                self.show_qsl_dialog(ctx);
            }
            if self.show_update_modal {
                self.show_update_dialog(ctx);
            }
            // Drain any background local-file profile import result regardless of active tab
            if let Ok(mut slot) = self.profile_import_result.lock() {
                if let Some(res) = slot.take() {
                    match res {
                        ProfileImportOutcome::Imported(msg) => {
                            self.ctrl.state.lock().unwrap().set_last_notice(msg);
                        }
                        ProfileImportOutcome::ConfirmOverwrite { id, src } => {
                            self.pending_profile_overwrite = Some((id, src));
                        }
                        ProfileImportOutcome::Error(err) => {
                            self.ctrl.state.lock().unwrap().last_notice =
                                Some(format!("Profile import failed: {err}"));
                        }
                    }
                }
            }
            if self.show_profile_modal {
                self.show_profile_customizer_dialog(ctx);
            }
            if self.pending_profile_overwrite.is_some() {
                self.show_profile_overwrite_confirm(ctx);
            }
            self.show_incoming_qsy_dialog(ctx);
            if let Some((same, bands)) = self.pending_qsy_cfg_push.take() {
                self.ctrl.set_qsy_config_live(same, bands);
            }
            if let Some((en, hz)) = self.pending_ohfd_cfg_push.take() {
                self.ctrl.set_ohfd_config_live(en, hz, None);
            }
            let session_connected_now = {
                let st = self.ctrl.state.lock().unwrap();
                matches!(st.conn_state, ConnectionState::Connected { .. })
                    && st
                        .link_status
                        .as_ref()
                        .is_some_and(|ls| ls.state == "CONNECTED")
            };
            if !session_connected_now {
                self.qsy_confirm_modal = None;
            }
            if self.qsy_confirm_modal.is_none() && session_connected_now {
                // The daemon refused a proposal that only needs the operator's confirmation
                // (cross-band or bandplan advisory): ask, instead of leaving a dead-end error.
                let pending = self.ctrl.state.lock().unwrap().pending_qsy_confirm.take();
                if let Some(p) = pending {
                    self.qsy_confirm_modal = Some(p);
                }
            }
            if self.qsy_confirm_modal.is_some() {
                self.show_outbound_qsy_confirm_dialog(ctx);
            }

            // Tab Bar
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, ActiveTab::ChatFiles, "💬 Chat & Files");
                ui.selectable_value(&mut self.tab, ActiveTab::RapidQso, "⚡ Rapid QSO (4-Slot)");
                ui.selectable_value(&mut self.tab, ActiveTab::Roundtable, "🌐 Roundtable");
                ui.selectable_value(&mut self.tab, ActiveTab::DeepSnr, "📡 Deep-SNR (OHFD)");
                ui.selectable_value(&mut self.tab, ActiveTab::BandAdvisor, "🧭 Band Advisor");
                ui.selectable_value(&mut self.tab, ActiveTab::Winlink, "✉ Winlink / Pat");
                ui.selectable_value(&mut self.tab, ActiveTab::Setup, "⚙ Setup & Calibration");
            });
            ui.separator();

            match self.tab {
                ActiveTab::ChatFiles => self.show_chat_files_tab(ui),
                ActiveTab::RapidQso => self.show_rapid_qso_tab(ui),
                ActiveTab::Roundtable => self.show_roundtable_tab(ui),
                ActiveTab::DeepSnr => {
                    let is_conn = matches!(
                        self.ctrl.state.lock().unwrap().conn_state,
                        ConnectionState::Connected { .. }
                    );
                    show_deep_snr_tab(
                        ui,
                        &self.ctrl,
                        &mut self.deep_snr_tab,
                        &mut self.ohfd_center_input,
                        &mut self.ohfd_center_err,
                        is_conn,
                    );
                }
                ActiveTab::BandAdvisor => self.show_band_advisor_tab(ui),
                ActiveTab::Winlink => self.show_winlink_tab(ui),
                ActiveTab::Setup => self.show_setup_tab(ui),
            }
        });

        // Safety interlocks for momentary / toggled calibration TX:
        // - Drop momentary hold if operator leaves Setup tab, window loses focus, or primary mouse button is released.
        // - Pressing Escape anywhere immediately stops any active calibration TX.
        let cal_active_now = self
            .ctrl
            .state
            .lock()
            .ok()
            .and_then(|s| s.link_status.as_ref().map(|ls| ls.calibrating_tx))
            .unwrap_or(false);
        let (focused, primary_down, esc_pressed) = ctx.input(|i| {
            (
                i.focused,
                i.pointer.primary_down(),
                i.key_pressed(egui::Key::Escape),
            )
        });
        if (self.cal_hold_active && (self.tab != ActiveTab::Setup || !focused || !primary_down))
            || ((cal_active_now || self.cal_started_at.is_some()) && esc_pressed)
        {
            self.cal_hold_active = false;
            self.cal_started_at = None;
            self.ctrl.stop_calibrate_tx();
        }
        if cal_active_now {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
    }

    fn on_exit(&mut self) {
        if self.rapid_cq_dirty {
            self.rapid_cq_dirty = false;
            self.ctrl.save_config();
        }
        let cal_active = self.cal_hold_active
            || self
                .ctrl
                .state
                .lock()
                .ok()
                .and_then(|s| s.link_status.as_ref().map(|ls| ls.calibrating_tx))
                .unwrap_or(false);
        if cal_active {
            self.cal_hold_active = false;
            self.ctrl.stop_calibrate_tx_sync();
        }
        self.ctrl.shutdown_managed_daemon_on_exit();
    }
}

impl OhfGuiApp {
    fn show_report_dialog(&mut self, ctx: &egui::Context) {
        let mut open = self.show_report_modal;
        egui::Window::new("Report Issue / Export Diagnostics")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(500.0)
            .show(ctx, |ui| {
                ui.label("Create a privacy-safe .zip bundle containing your session JSONL logs, daemon output, rig/mode settings, tx_check EVM, and optional failed-burst WAVs.");
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.strong("Type:");
                    ui.radio_value(&mut self.report_input.kind, ReportKind::Bug, "Bug Report");
                    ui.radio_value(
                        &mut self.report_input.kind,
                        ReportKind::Enhancement,
                        "Enhancement",
                    );
                    ui.radio_value(
                        &mut self.report_input.kind,
                        ReportKind::TrialReport,
                        "On-Air Trial",
                    );
                });

                ui.add_space(4.0);
                egui::Grid::new("report_grid")
                    .num_columns(2)
                    .spacing([10.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Transceiver Model:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.report_input.rig_model)
                                .desired_width(310.0)
                                .hint_text("e.g., Icom IC-7300 / Yaesu FT-710 / Elecraft K3S"),
                        );
                        ui.end_row();

                        ui.label("Band / Power / Ant:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.report_input.band_power)
                                .desired_width(310.0)
                                .hint_text("e.g., 20m 14.145 MHz, 25W, dipole"),
                        );
                        ui.end_row();
                    });

                ui.add_space(4.0);
                ui.label("What happened or what would you like improved?");
                ui.add(
                    egui::TextEdit::multiline(&mut self.report_input.summary)
                        .desired_rows(4)
                        .desired_width(470.0)
                        .hint_text("Describe the issue, trial result, or suggestion..."),
                );

                ui.checkbox(
                    &mut self.report_input.include_failed_wavs,
                    "Include up to 5 recent failed-burst WAV files (helpful for RF/decode bugs)",
                );

                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button(RichText::new("📦 Export Diagnostics .zip").strong())
                        .clicked()
                    {
                        let res = {
                            let st = self.ctrl.state.lock().unwrap();
                            let dlogs = self.ctrl.daemon_logs.lock().unwrap();
                            export_diagnostics_bundle(&st, &dlogs, &self.report_input)
                        };
                        match res {
                            Ok(bundle) => {
                                let msg = format!(
                                    "Saved {} ({} KB: report.json, {} JSONL, {} WAV)",
                                    bundle.zip_path.display(),
                                    (bundle.zip_bytes / 1024).max(1),
                                    bundle.jsonl_count,
                                    bundle.wav_count
                                );
                                if let Some(parent) = bundle.zip_path.parent() {
                                    open_in_file_manager(&parent.to_string_lossy());
                                }
                                self.last_exported_bundle = Some(bundle);
                                self.report_feedback_msg = Some(msg);
                            }
                            Err(e) => {
                                self.report_feedback_msg = Some(format!("Export failed: {e}"));
                            }
                        }
                    }

                    if ui.button("🌐 Open GitHub Issue").clicked() {
                        let url = {
                            let st = self.ctrl.state.lock().unwrap();
                            build_github_issue_url(&st, &self.report_input)
                        };
                        ctx.open_url(egui::OpenUrl::new_tab(url));
                    }

                    if ui
                        .button("✉ Email Report")
                        .on_hover_text(format!(
                            "Opens your mail app addressed to {DEFAULT_REPORT_EMAIL} with [open-hf-2800] subject tag (attach the exported .zip)"
                        ))
                        .clicked()
                    {
                        let url = {
                            let st = self.ctrl.state.lock().unwrap();
                            let zp = self.last_exported_bundle.as_ref().map(|b| b.zip_path.as_path());
                            build_mailto_url(DEFAULT_REPORT_EMAIL, &st, &self.report_input, zp)
                        };
                        ctx.open_url(egui::OpenUrl::same_tab(url));
                    }

                    if ui.button("📋 Copy Summary").clicked() {
                        let txt = {
                            let st = self.ctrl.state.lock().unwrap();
                            let zp = self.last_exported_bundle.as_ref().map(|b| b.zip_path.as_path());
                            format_plain_summary(&st, &self.report_input, zp)
                        };
                        ctx.copy_text(txt);
                        self.report_feedback_msg = Some("Copied report summary to clipboard.".into());
                    }
                });

                if let Some(msg) = &self.report_feedback_msg {
                    ui.add_space(6.0);
                    ui.label(RichText::new(msg).color(Color32::from_rgb(130, 240, 175)).size(11.5));
                }
            });
        self.show_report_modal = open;
    }

    fn refresh_qsl_templates(&mut self) {
        let dir = PathBuf::from(&self.ctrl.state.lock().unwrap().config.qsl_templates_dir);
        let _ = ensure_qsl_templates_seeded(&dir);
        self.qsl_templates = list_qsl_templates(&dir);
        if !self
            .qsl_templates
            .iter()
            .any(|t| t.filename == self.qsl_selected_template)
        {
            self.qsl_selected_template = self
                .qsl_templates
                .first()
                .map(|t| t.filename.clone())
                .unwrap_or_else(|| DEFAULT_TEMPLATE_FILENAME.to_owned());
        }
    }

    fn show_qsl_dialog(&mut self, ctx: &egui::Context) {
        // Consume any completed async template import
        let imported = self.qsl_import_result.lock().unwrap().take();
        if let Some(res) = imported {
            match res {
                Ok(entry) => {
                    self.refresh_qsl_templates();
                    self.qsl_selected_template = entry.filename.clone();
                    {
                        let mut st = self.ctrl.state.lock().unwrap();
                        st.config.qsl_selected_template = entry.filename.clone();
                    }
                    self.ctrl.save_config();
                    self.qsl_feedback_msg = Some(format!(
                        "Imported template '{}' into qsl_templates.",
                        entry.filename
                    ));
                }
                Err(e) => {
                    self.qsl_feedback_msg = Some(format!("Import failed: {e}"));
                }
            }
        }

        let mut open = self.show_qsl_modal;
        egui::Window::new("QSL Card Studio — Live Template & HF Transfer")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(720.0)
            .default_height(610.0)
            .show(ctx, |ui| {
                let (templates_dir, is_connected) = {
                    let st = self.ctrl.state.lock().unwrap();
                    (
                        st.config.qsl_templates_dir.clone(),
                        st.link_status
                            .as_ref()
                            .map(|s| s.state == "CONNECTED")
                            .unwrap_or(false),
                    )
                };

                // Template selector + import/folder buttons
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Template:").strong());
                    egui::ComboBox::from_id_salt("qsl_tmpl_pick")
                        .width(230.0)
                        .selected_text(&self.qsl_selected_template)
                        .show_ui(ui, |ui| {
                            for t in &self.qsl_templates {
                                if ui
                                    .selectable_value(
                                        &mut self.qsl_selected_template,
                                        t.filename.clone(),
                                        &t.filename,
                                    )
                                    .clicked()
                                {
                                    self.ctrl.state.lock().unwrap().config.qsl_selected_template =
                                        t.filename.clone();
                                    self.ctrl.save_config();
                                }
                            }
                        });
                    if ui.small_button("↻ Refresh").clicked() {
                        self.refresh_qsl_templates();
                    }
                    if ui
                        .small_button("Import Template...")
                        .on_hover_text("Copy a custom .txt or .qsl template into your QSL templates folder")
                        .clicked()
                    {
                        let tdir = PathBuf::from(&templates_dir);
                        let slot = Arc::clone(&self.qsl_import_result);
                        let ctx_c = ctx.clone();
                        std::thread::spawn(move || {
                            if let Some(src) = rfd::FileDialog::new()
                                .set_title("Import QSL Card Template (.txt / .qsl)")
                                .add_filter("QSL Templates", &["txt", "qsl"])
                                .pick_file()
                            {
                                let r = import_qsl_template(&src, &tdir)
                                    .map_err(|e| e.to_string());
                                *slot.lock().unwrap() = Some(r);
                                ctx_c.request_repaint();
                            }
                        });
                    }
                    if ui
                        .small_button("Templates Folder")
                        .on_hover_text(&templates_dir)
                        .clicked()
                    {
                        let _ = ensure_qsl_templates_seeded(std::path::Path::new(&templates_dir));
                        open_in_file_manager(&templates_dir);
                    }
                    if ui
                        .small_button("Agent Guide")
                        .on_hover_text("Open AGENT_INSTRUCTIONS.md (tag reference & AI QSL design guide)")
                        .clicked()
                    {
                        let dir = PathBuf::from(&templates_dir);
                        let _ = ensure_qsl_templates_seeded(&dir);
                        let guide = dir.join(AGENT_INSTRUCTIONS_FILENAME);
                        open_in_file_manager(&guide.to_string_lossy());
                    }
                });

                ui.add_space(4.0);

                // Editable station & card fields (persisted in client.toml)
                let mut cfg_changed = false;
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    let mut st = self.ctrl.state.lock().unwrap();
                    let cfg = &mut st.config;
                    egui::Grid::new("qsl_fields_grid")
                        .num_columns(6)
                        .spacing([8.0, 4.0])
                        .show(ui, |ui| {
                            ui.label("Op:");
                            cfg_changed |= ui
                                .add(egui::TextEdit::singleline(&mut cfg.qsl_operator).desired_width(105.0).hint_text("JASON"))
                                .changed();
                            ui.label("QTH:");
                            cfg_changed |= ui
                                .add(egui::TextEdit::singleline(&mut cfg.qsl_qth).desired_width(120.0).hint_text("AMITY, OR"))
                                .changed();
                            ui.label("URL:");
                            cfg_changed |= ui
                                .add(egui::TextEdit::singleline(&mut cfg.qsl_url).desired_width(125.0).hint_text("nt7s.com"))
                                .changed();
                            ui.end_row();

                            ui.label("Rig:");
                            cfg_changed |= ui
                                .add(egui::TextEdit::singleline(&mut cfg.qsl_rig).desired_width(105.0).hint_text("IC-7300"))
                                .changed();
                            ui.label("Power:");
                            cfg_changed |= ui
                                .add(egui::TextEdit::singleline(&mut cfg.qsl_pwr).desired_width(120.0).hint_text("45 W"))
                                .changed();
                            ui.label("Ant:");
                            cfg_changed |= ui
                                .add(egui::TextEdit::singleline(&mut cfg.qsl_ant).desired_width(125.0).hint_text("Dipole"))
                                .changed();
                            ui.end_row();
                        });

                    ui.add_space(3.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Card ID:");
                        cfg_changed |= ui
                            .add(egui::TextEdit::singleline(&mut cfg.qsl_card_prefix).desired_width(58.0).hint_text("BETA"))
                            .changed();
                        ui.label("#");
                        cfg_changed |= ui
                            .add(egui::DragValue::new(&mut cfg.qsl_card_counter).range(1..=99999))
                            .changed();
                        ui.separator();
                        ui.label("Peer override:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.qsl_peer_override)
                                .desired_width(88.0)
                                .hint_text("auto"),
                        );
                        ui.separator();
                        cfg_changed |= ui.radio_value(&mut cfg.qsl_tnx, false, "PSE QSL").changed();
                        cfg_changed |= ui.radio_value(&mut cfg.qsl_tnx, true, "TNX QSL").changed();
                    });
                    ui.add_space(3.0);
                    ui.horizontal(|ui| {
                        ui.label("Remarks:");
                        cfg_changed |= ui
                            .add(
                                egui::TextEdit::singleline(&mut cfg.qsl_remarks)
                                    .desired_width(ui.available_width() - 8.0)
                                    .hint_text("Thanks for beta testing open-hf-2800! 73!"),
                            )
                            .changed();
                    });
                });
                if cfg_changed {
                    self.ctrl.save_config();
                }

                ui.add_space(4.0);

                // Live rendered preview
                let peer_ov = (!self.qsl_peer_override.trim().is_empty())
                    .then_some(self.qsl_peer_override.trim());
                let preview = {
                    let st = self.ctrl.state.lock().unwrap();
                    render_qsl_for_state(&st, &self.qsl_selected_template, peer_ov)
                };

                egui::Frame::group(ui.style())
                    .fill(Color32::from_rgb(11, 15, 22))
                    .show(ui, |ui| {
                        egui::ScrollArea::both()
                            .id_salt("qsl_preview_scroll")
                            .max_height(315.0)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&preview.text)
                                            .monospace()
                                            .size(11.5)
                                            .color(Color32::from_rgb(185, 240, 210)),
                                    )
                                    .extend(),
                                );
                            });
                    });

                // Diagnostics / size strip
                ui.horizontal_wrapped(|ui| {
                    let col_warn = preview.max_cols > 80 || preview.non_ascii_chars > 0;
                    let status_col = if col_warn {
                        Color32::from_rgb(250, 195, 90)
                    } else {
                        Color32::from_rgb(135, 160, 185)
                    };
                    let ascii_note = if preview.non_ascii_chars == 0 {
                        "7-bit ASCII OK".to_owned()
                    } else {
                        format!("{} non-ASCII chars", preview.non_ascii_chars)
                    };
                    ui.label(
                        RichText::new(format!(
                            "File: {}  |  {} lines  |  {} cols max  |  {} B raw  |  {}",
                            preview.filename,
                            preview.lines,
                            preview.max_cols,
                            preview.bytes_raw,
                            ascii_note
                        ))
                        .monospace()
                        .size(10.5)
                        .color(status_col),
                    );
                });

                ui.add_space(4.0);

                // Action buttons
                ui.horizontal_wrapped(|ui| {
                    let send_btn = ui
                        .add_enabled(
                            is_connected,
                            egui::Button::new(
                                RichText::new("Send QSL Over HF (Stream #2)")
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(24, 108, 66)),
                        )
                        .on_disabled_hover_text(
                            "Connect to a peer first to transmit over HF — or use Save .txt Copy",
                        );
                    if send_btn.clicked() {
                        match self.ctrl.send_qsl_card(&self.qsl_selected_template, peer_ov) {
                            Ok((path, res)) => {
                                self.qsl_feedback_msg = Some(format!(
                                    "Queued '{}' ({} B) on Stream #2! Archived copy -> {}",
                                    res.filename,
                                    res.bytes_raw,
                                    path.display()
                                ));
                            }
                            Err(e) => {
                                self.qsl_feedback_msg = Some(format!("Send failed: {e}"));
                            }
                        }
                    }

                    if ui.button("Save .txt Copy").clicked() {
                        match self.ctrl.save_qsl_card_copy(&self.qsl_selected_template, peer_ov, None) {
                            Ok((path, res)) => {
                                self.qsl_feedback_msg = Some(format!(
                                    "Saved '{}' ({} B) -> {}",
                                    res.filename,
                                    res.bytes_raw,
                                    path.display()
                                ));
                            }
                            Err(e) => {
                                self.qsl_feedback_msg = Some(format!("Save failed: {e}"));
                            }
                        }
                    }

                    if ui.button("Copy Text").clicked() {
                        ctx.copy_text(preview.text.clone());
                        self.qsl_feedback_msg = Some("Copied rendered QSL card to clipboard.".into());
                    }
                });

                if let Some(msg) = &self.qsl_feedback_msg {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(msg)
                            .color(Color32::from_rgb(130, 240, 175))
                            .size(11.5),
                    );
                }
            });
        self.show_qsl_modal = open;
    }

    fn show_update_dialog(&mut self, ctx: &egui::Context) {
        let mut open = self.show_update_modal;
        let mut close_clicked = false;
        let update_state = self.ctrl.state.lock().unwrap().update_state.clone();
        let install_kind = detect_install_kind();
        egui::Window::new("Software Update — open-hf-2800")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("Current version:");
                    ui.monospace(format!("v{CURRENT_VERSION}"));
                    ui.separator();
                    ui.label(
                        RichText::new(install_kind.label())
                            .size(11.0)
                            .color(Color32::from_rgb(155, 180, 205)),
                    );
                });
                ui.add_space(6.0);

                match &update_state {
                    UpdateState::Available(rel) => {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("New version available: {}", rel.tag_name))
                                    .strong()
                                    .size(14.0)
                                    .color(Color32::from_rgb(120, 240, 175)),
                            );
                            if rel.prerelease {
                                pill(
                                    ui,
                                    "BETA",
                                    Color32::from_rgb(85, 62, 18),
                                    Color32::from_rgb(255, 225, 130),
                                );
                            }
                        });
                        if !rel.published_at.is_empty() {
                            ui.label(
                                RichText::new(format!("Published: {}", rel.published_at))
                                    .monospace()
                                    .size(10.5)
                                    .color(Color32::from_rgb(145, 165, 185)),
                            );
                        }
                        ui.add_space(6.0);

                        if !rel.body.trim().is_empty() {
                            ui.strong("Release Notes:");
                            egui::Frame::group(ui.style())
                                .fill(Color32::from_rgb(11, 15, 22))
                                .show(ui, |ui| {
                                    egui::ScrollArea::vertical()
                                        .id_salt("update_notes_scroll")
                                        .max_height(220.0)
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(rel.body.trim())
                                                    .monospace()
                                                    .size(11.0),
                                            );
                                        });
                                });
                            ui.add_space(6.0);
                        }

                        ui.label(
                            RichText::new(
                                "Downloads are verified against SHA256SUMS.txt before applying. \
                                 The modem will unkey and stop cleanly before upgrading.",
                            )
                            .size(11.0)
                            .color(Color32::from_rgb(165, 185, 205)),
                        );
                        ui.add_space(8.0);

                        ui.horizontal_wrapped(|ui| {
                            if let Some(btn_label) = install_kind.action_button_label() {
                                let matched_asset = rel.asset_for(&install_kind);
                                let can_install = matched_asset.is_some()
                                    && rel.checksums_url_for(&install_kind).is_some();
                                let btn = egui::Button::new(
                                    RichText::new(btn_label).strong().color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(24, 108, 66));
                                let resp = ui.add_enabled(can_install, btn);
                                let resp = if let Some(asset) = &matched_asset {
                                    resp.on_hover_text(format!("Package: {}", asset.name))
                                } else {
                                    resp.on_disabled_hover_text(
                                        "Release does not include a matching package or SHA256SUMS file for this platform yet",
                                    )
                                };
                                if resp.clicked() {
                                    self.ctrl.install_available_update((**rel).clone());
                                }
                            }
                            if ui.button("Open Release Page").clicked() {
                                ctx.open_url(egui::OpenUrl::new_tab(&rel.html_url));
                            }
                            if ui.button("Later").clicked() {
                                close_clicked = true;
                            }
                        });
                    }
                    UpdateState::Downloading { version, stage } => {
                        ui.label(
                            RichText::new(format!("Updating to v{version}..."))
                                .strong()
                                .color(Color32::from_rgb(245, 210, 110)),
                        );
                        ui.label(stage);
                    }
                    UpdateState::LaunchingInstaller { detail, .. } => {
                        ui.label(
                            RichText::new(detail)
                                .strong()
                                .color(Color32::from_rgb(120, 240, 175)),
                        );
                    }
                    UpdateState::ManualInstallReady {
                        version,
                        file_path,
                        command_hint,
                        guidance,
                    } => {
                        ui.label(
                            RichText::new(format!("SHA-256 verified! Package for v{version} saved to:"))
                                .strong()
                                .color(Color32::from_rgb(120, 240, 175)),
                        );
                        ui.monospace(file_path.display().to_string());
                        ui.add_space(4.0);
                        ui.label(guidance);
                        if let Some(cmd) = command_hint {
                            ui.add_space(4.0);
                            egui::Frame::group(ui.style())
                                .fill(Color32::from_rgb(11, 15, 22))
                                .show(ui, |ui| {
                                    ui.monospace(cmd);
                                });
                        }
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            if let Some(cmd) = command_hint {
                                if ui.button("Copy Command").clicked() {
                                    ctx.copy_text(cmd.clone());
                                }
                            }
                            if ui.button("Open Download Folder").clicked() {
                                if let Some(parent) = file_path.parent() {
                                    open_in_file_manager(&parent.to_string_lossy());
                                }
                            }
                            if ui.button("Close").clicked() {
                                close_clicked = true;
                            }
                        });
                    }
                    UpdateState::Checking => {
                        ui.label("Checking GitHub Releases...");
                    }
                    UpdateState::UpToDate { latest_tag } => {
                        let msg = match latest_tag {
                            Some(t) => format!("You are running the latest version (latest: {t})."),
                            None => "You are running the latest version.".into(),
                        };
                        ui.label(RichText::new(msg).color(Color32::from_rgb(130, 240, 175)));
                        if ui.button("Open Releases Page").clicked() {
                            ctx.open_url(egui::OpenUrl::new_tab(GITHUB_RELEASES_PAGE));
                        }
                    }
                    UpdateState::Error(err) => {
                        ui.label(
                            RichText::new(format!("Update failed: {err}"))
                                .color(Color32::from_rgb(255, 130, 120)),
                        );
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("Retry Check").clicked() {
                                self.ctrl.check_for_updates(true);
                            }
                            if ui.button("Open Releases Page").clicked() {
                                ctx.open_url(egui::OpenUrl::new_tab(GITHUB_RELEASES_PAGE));
                            }
                        });
                    }
                    UpdateState::Idle => {
                        if ui.button("Check for Updates Now").clicked() {
                            self.ctrl.check_for_updates(true);
                        }
                    }
                }
            });
        self.show_update_modal = open && !close_clicked;
    }

    fn show_profile_customizer_dialog(&mut self, ctx: &egui::Context) {
        let mut open = self.show_profile_modal;
        let mut save_and_close = false;
        let custom_dir = self
            .ctrl
            .state
            .lock()
            .unwrap()
            .bandplan_registry
            .custom_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "profiles/custom".into());

        egui::Window::new("Duplicate & Customize Bandplan Profile")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(560.0)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!(
                        "Saves an editable TOML profile into {custom_dir} (never overwritten by updates)."
                    ))
                    .size(11.0)
                    .color(Color32::from_rgb(155, 185, 210)),
                );
                ui.add_space(4.0);

                egui::Grid::new("profile_custom_meta")
                    .num_columns(2)
                    .spacing([10.0, 4.0])
                    .show(ui, |ui| {
                        ui.label("Profile ID (slug):");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.profile_edit_id)
                                .desired_width(220.0)
                                .hint_text("e.g. uk-rsgb-custom"),
                        );
                        ui.end_row();
                        ui.label("Display Name:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.profile_edit_name)
                                .desired_width(300.0)
                                .hint_text("e.g. UK RSGB (My Shack)"),
                        );
                        ui.end_row();
                    });

                ui.separator();
                ui.label(RichText::new("Calling Frequency Presets").strong());

                let mut to_remove: Option<(usize, usize)> = None;
                let mut band_names: Vec<String> = Vec::new();
                if let Some(draft) = &self.profile_edit_draft {
                    band_names = draft.bands.iter().map(|b| b.band.clone()).collect();
                    egui::ScrollArea::vertical()
                        .id_salt("profile_custom_presets")
                        .max_height(210.0)
                        .show(ui, |ui| {
                            egui::Grid::new("profile_presets_tbl")
                                .striped(true)
                                .num_columns(5)
                                .spacing([10.0, 3.0])
                                .show(ui, |ui| {
                                    ui.strong("Band");
                                    ui.strong("Label");
                                    ui.strong("Dial (MHz)");
                                    ui.strong("Mode");
                                    ui.strong("");
                                    ui.end_row();
                                    for (bi, b) in draft.bands.iter().enumerate() {
                                        for (pi, c) in b.calling.iter().enumerate() {
                                            ui.monospace(&b.band);
                                            ui.monospace(&c.label);
                                            ui.monospace(format!("{:.4}", c.dial_hz as f64 / 1e6));
                                            ui.label(if c.mode.is_narrow() {
                                                "500 Hz"
                                            } else {
                                                "Wide"
                                            });
                                            if ui.small_button("Remove").clicked() {
                                                to_remove = Some((bi, pi));
                                            }
                                            ui.end_row();
                                        }
                                    }
                                });
                        });
                }
                if let (Some((bi, pi)), Some(draft)) = (to_remove, self.profile_edit_draft.as_mut()) {
                    if let Some(band) = draft.bands.get_mut(bi) {
                        if pi < band.calling.len() {
                            band.calling.remove(pi);
                        }
                    }
                }

                ui.add_space(4.0);
                ui.label(RichText::new("Add Calling Preset").strong().size(12.0));
                ui.horizontal_wrapped(|ui| {
                    egui::ComboBox::from_id_salt("profile_add_band")
                        .width(64.0)
                        .selected_text(&self.profile_edit_new_band)
                        .show_ui(ui, |ui| {
                            for b in &band_names {
                                ui.selectable_value(&mut self.profile_edit_new_band, b.clone(), b);
                            }
                        });
                    ui.add(
                        egui::TextEdit::singleline(&mut self.profile_edit_new_label)
                            .desired_width(90.0)
                            .hint_text("Label (80m Net)"),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.profile_edit_new_mhz)
                            .desired_width(78.0)
                            .hint_text("MHz (3.608)"),
                    );
                    ui.checkbox(&mut self.profile_edit_new_narrow, "500 Hz");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.profile_edit_new_note)
                            .desired_width(110.0)
                            .hint_text("Note (optional)"),
                    );
                    if ui.small_button("+ Add").clicked() {
                        match self.profile_edit_new_mhz.trim().parse::<f64>() {
                            Ok(mhz) if mhz.is_finite() && mhz > 0.1 && mhz < 1500.0 => {
                                let hz = (mhz * 1e6).round() as u64;
                                let lbl = if self.profile_edit_new_label.trim().is_empty() {
                                    format!(
                                        "{}{}",
                                        self.profile_edit_new_band,
                                        if self.profile_edit_new_narrow { " N" } else { "" }
                                    )
                                } else {
                                    self.profile_edit_new_label.trim().to_owned()
                                };
                                if let Some(draft) = self.profile_edit_draft.as_mut() {
                                    if let Some(band) = draft
                                        .bands
                                        .iter_mut()
                                        .find(|b| b.band == self.profile_edit_new_band)
                                    {
                                        band.calling.push(CallingPreset {
                                            label: lbl,
                                            dial_hz: hz,
                                            mode: if self.profile_edit_new_narrow {
                                                CallingMode::Narrow
                                            } else {
                                                CallingMode::Wide
                                            },
                                            carrier_hz: None,
                                            acds: false,
                                            note: self.profile_edit_new_note.trim().to_owned(),
                                        });
                                        self.profile_edit_new_label.clear();
                                        self.profile_edit_new_mhz.clear();
                                        self.profile_edit_new_note.clear();
                                        self.profile_edit_feedback = None;
                                    } else {
                                        self.profile_edit_feedback = Some(format!(
                                            "Band {} not found in profile",
                                            self.profile_edit_new_band
                                        ));
                                    }
                                }
                            }
                            _ => {
                                self.profile_edit_feedback =
                                    Some("Enter a valid dial frequency in MHz (e.g. 3.608).".into());
                            }
                        }
                    }
                });

                if let Some(msg) = &self.profile_edit_feedback {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(msg)
                            .size(11.5)
                            .color(Color32::from_rgb(255, 145, 130)),
                    );
                }

                ui.separator();
                ui.horizontal(|ui| {
                    if ui
                        .button(RichText::new("Save & Activate Custom Profile").strong())
                        .clicked()
                    {
                        if let Some(base) = &self.profile_edit_draft {
                            match base.clone_as_custom(&self.profile_edit_id, &self.profile_edit_name)
                            {
                                Ok(custom_prof) => match self.ctrl.save_custom_profile(custom_prof.clone()) {
                                    Ok(_) => {
                                        let _ = self.ctrl.set_bandplan_profile(&custom_prof.id);
                                        save_and_close = true;
                                    }
                                    Err(e) => {
                                        self.profile_edit_feedback = Some(e);
                                    }
                                },
                                Err(e) => {
                                    self.profile_edit_feedback = Some(e.to_string());
                                }
                            }
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        save_and_close = true;
                    }
                });
            });
        self.show_profile_modal = open && !save_and_close;
    }

    fn show_incoming_qsy_dialog(&mut self, ctx: &egui::Context) {
        let prompt = self.ctrl.state.lock().unwrap().pending_qsy.clone();
        let Some(p) = prompt else {
            return;
        };
        let mut decided = false;
        egui::Window::new("Incoming Coordinated CAT QSY Request")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                let fb = p.from_band.as_deref().unwrap_or("?");
                let tb = p.to_band.as_deref().unwrap_or("?");
                ui.label(
                    RichText::new(format!(
                        "{} proposes coordinated QSY: {:.4} MHz ({fb}) -> {:.4} MHz ({tb})",
                        p.peer,
                        p.from_hz / 1e6,
                        p.to_hz / 1e6
                    ))
                    .strong(),
                );
                ui.label(format!(
                    "Mode: {}  |  Atomic fallback rollback: {} s",
                    if p.narrow { "500 Hz Narrow" } else { "Wide" },
                    p.fallback_sec
                ));
                if let Some(ref r) = p.reason {
                    if !r.is_empty() {
                        ui.label(format!("Reason: {r}"));
                    }
                }
                if p.is_cross_band {
                    ui.colored_label(
                        Color32::from_rgb(255, 200, 90),
                        format!(
                            "Cross-band QSY ({fb} -> {tb}): verify your antenna/ATU supports {tb} before accepting."
                        ),
                    );
                }
                if let Some(ref adv) = p.advisory {
                    ui.colored_label(
                        Color32::from_rgb(255, 165, 95),
                        format!("Bandplan advisory: {adv}"),
                    );
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .button(RichText::new("Accept QSY").strong().color(Color32::from_rgb(120, 240, 160)))
                        .clicked()
                    {
                        let _ = self.ctrl.respond_qsy(true, Some(p.qid));
                        decided = true;
                    }
                    if ui.button("Decline").clicked() {
                        let _ = self.ctrl.respond_qsy(false, Some(p.qid));
                        decided = true;
                    }
                });
            });
        if decided {
            self.ctrl.state.lock().unwrap().pending_qsy = None;
        }
    }

    fn show_outbound_qsy_confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(p) = self.qsy_confirm_modal.clone() else {
            return;
        };
        let mut close = false;
        egui::Window::new("Confirm Cross-Band / Advisory Coordinated QSY")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(RichText::new(&p.message).color(Color32::from_rgb(255, 210, 110)));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .button(RichText::new("Confirm & Propose QSY").strong())
                        .clicked()
                    {
                        self.ctrl.propose_qsy(
                            p.freq_hz,
                            p.fallback_sec,
                            p.narrow,
                            p.reason.clone(),
                            true,
                        );
                        close = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if close {
            self.qsy_confirm_modal = None;
        }
    }

    fn show_profile_overwrite_confirm(&mut self, ctx: &egui::Context) {
        let Some((id, src)) = self.pending_profile_overwrite.clone() else {
            return;
        };
        let mut open = true;
        let mut done = false;
        egui::Window::new("Overwrite Existing Custom Profile?")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(420.0)
            .show(ctx, |ui| {
                ui.label(format!(
                    "A custom bandplan profile with ID '{id}' already exists."
                ));
                ui.label(
                    RichText::new(format!("Source file: {}", src.display()))
                        .size(11.0)
                        .color(Color32::from_rgb(165, 190, 215)),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .button(RichText::new("Overwrite Custom Profile").strong())
                        .clicked()
                    {
                        match self.ctrl.import_profile_file(&src, true) {
                            Ok((p, dest)) => {
                                self.ctrl.state.lock().unwrap().set_last_notice(format!(
                                    "Overwrote custom profile {} ({}) -> {}",
                                    p.name,
                                    p.id,
                                    dest.display()
                                ));
                            }
                            Err(e) => {
                                self.ctrl.state.lock().unwrap().last_notice =
                                    Some(format!("Profile import failed: {e}"));
                            }
                        }
                        done = true;
                    }
                    if ui.button("Cancel").clicked() {
                        done = true;
                    }
                });
            });
        if !open || done {
            self.pending_profile_overwrite = None;
        }
    }

    /// Dock the TX queue panel at the bottom of `ui`; the caller lays out its columns in what remains.
    fn show_tx_queues_bottom(&mut self, ui: &mut egui::Ui, id_salt: &str) {
        let scroll_max_h = txq_scroll_max_height(ui.available_height());
        let _resp = egui::Panel::bottom(("txq_bottom", id_salt))
            .resizable(false)
            .show_separator_line(true)
            .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(0, 4)))
            .show(ui, |ui| self.show_tx_queues_panel(ui, id_salt, scroll_max_h));
        #[cfg(test)]
        ui.ctx().data_mut(|d| {
            d.insert_temp(egui::Id::unique(("txq_rect", id_salt)), _resp.response.rect);
        });
    }

    /// Pending TX queue and Sent TX list, shown in both Chat & Files and Rapid QSO.
    fn show_tx_queues_panel(&mut self, ui: &mut egui::Ui, id_salt: &str, scroll_max_h: f32) {
        let (pending, history, tx_hold, timeout) = {
            let st = self.ctrl.state.lock().unwrap();
            match st.link_status.as_ref() {
                Some(ls) => (
                    ls.tx_pending.clone(),
                    ls.tx_history.clone(),
                    ls.tx_hold,
                    ls.tx_expire_sec.unwrap_or(0.0),
                ),
                None => (Vec::new(), Vec::new(), false, 0.0),
            }
        };
        let active = !pending.is_empty() || tx_hold;
        let was_active = self.txq_was_active.insert(id_salt.to_owned(), active).unwrap_or(false);
        let sent_count = history.iter().filter(|h| h.state == "sent").count();
        let dropped_count = history
            .iter()
            .filter(|h| matches!(h.state.as_str(), "expired" | "canceled" | "failed"))
            .count();
        let hist_summary = if dropped_count > 0 {
            format!("Sent ({sent_count})   ·   Dropped/Failed ({dropped_count})")
        } else {
            format!("Sent ({sent_count})")
        };
        egui::CollapsingHeader::new(
            RichText::new(format!(
                "Pending TX ({}){}   ·   {}",
                pending.len(),
                if tx_hold { "   ⏸ TX HOLD" } else { "" },
                hist_summary,
            ))
            .strong(),
        )
        .id_salt(("tx_queues", id_salt))
        .default_open(active)
        .open(txq_force_open(was_active, active))
        .show(ui, |ui| {
            ui.columns(2, |cols| {
                cols[0].horizontal(|ui| {
                    ui.label(RichText::new("Pending TX").strong());
                    if pending.iter().any(|p| p.state != "sending") && ui.small_button("Cancel All").clicked() {
                        self.ctrl.cancel_pending_tx(None, None);
                    }
                    if timeout <= 0.0 {
                        ui.label(
                            RichText::new("no auto-expire: waiting messages stay until the channel clears or you Cancel")
                                .small()
                                .color(Color32::from_rgb(140, 150, 165)),
                        );
                    } else {
                        ui.label(RichText::new(format!("held items auto-expire after {timeout:.0} s")).small());
                    }
                });
                egui::ScrollArea::vertical()
                    .id_salt(("tx_pending", id_salt))
                    .max_height(scroll_max_h)
                    .show(&mut cols[0], |ui| {
                        if pending.is_empty() {
                            ui.label(RichText::new("Nothing pending.").color(Color32::from_rgb(140, 150, 165)));
                        }
                        for item in &pending {
                            ui.horizontal_wrapped(|ui| {
                                let (txt, col) = pending_state_style(item);
                                ui.label(RichText::new(txt).strong().color(col));
                                let cd = pending_wait_note(item);
                                ui.label(
                                    RichText::new(format!(
                                        "{} seq={} {} {} B{}",
                                        item.kind, item.seq, item.gear, item.bytes, cd
                                    ))
                                    .monospace(),
                                );
                                if item.state != "sending" && ui.small_button("Cancel").clicked() {
                                    self.ctrl.cancel_pending_tx(Some(item.seq), Some(item.kind.clone()));
                                }
                            });
                        }
                    });

                cols[1].label(RichText::new("Recent TX log").strong());
                egui::ScrollArea::vertical()
                    .id_salt(("tx_history", id_salt))
                    .max_height(scroll_max_h)
                    .stick_to_bottom(true)
                    .show(&mut cols[1], |ui| {
                        let rows: Vec<_> = history
                            .iter()
                            .filter(|h| matches!(h.state.as_str(), "sent" | "expired" | "canceled" | "failed"))
                            .collect();
                        if rows.is_empty() {
                            ui.label(RichText::new("Nothing sent yet.").color(Color32::from_rgb(140, 150, 165)));
                        }
                        for h in rows {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(&h.utc).monospace().size(10.5).color(Color32::from_rgb(105, 120, 140)));
                                let (txt, col) = tx_state_style(&h.state, &h.reason);
                                ui.label(RichText::new(txt).strong().color(col));
                                let dur = h.dur_sec.map(|d| format!(" {d:.2}s")).unwrap_or_default();
                                let why = if h.reason.is_empty() { String::new() } else { format!(" — {}", h.reason) };
                                ui.label(RichText::new(format!("{} seq={} {} {} B{}{}", h.kind, h.seq, h.gear, h.bytes, dur, why)).monospace());
                            });
                        }
                    });
            });
        });
    }

}

/// Open the TX queue panel once when something becomes pending (or TX Hold turns on), then leave it
/// to the operator. egui's `default_open` alone only applies before the header's state is first saved.
fn txq_force_open(was_active: bool, active: bool) -> Option<bool> {
    (active && !was_active).then_some(true)
}

fn is_narrow_gear_id(gear: &str) -> bool {
    matches!(
        gear.trim().to_ascii_uppercase().as_str(),
        "G0" | "N0" | "N1" | "N1H" | "N2" | "N2H" | "N3" | "N4" | "N5"
    )
}

/// Issue #70: keep Chat & Files' gear selector aligned with live `narrow_only` mode so switching
/// to a 500 Hz calling preset (with Auto-narrow enabled) or clicking "Switch to 500 Hz Narrow"
/// immediately switches `G1`–`G7` -> `N1` instead of letting Send CQ / Connect fail a regulatory
/// check, and restores the previous wide gear when switching back to Wide mode.
fn sync_connect_gear_for_mode(
    connect_gear: &mut String,
    last_wide_gear: &mut String,
    last_narrow_only: &mut bool,
    narrow_only: bool,
) {
    if narrow_only {
        if !*last_narrow_only {
            // Remember the Wide-mode pick, even a manual narrow one (e.g. N2), for the way back.
            *last_wide_gear = connect_gear.clone();
        }
        if !is_narrow_gear_id(connect_gear) {
            *connect_gear = "N1".to_owned();
        }
    } else if *last_narrow_only && is_narrow_gear_id(connect_gear) {
        *connect_gear = last_wide_gear.clone();
    }
    *last_narrow_only = narrow_only;
}

/// Rapid QSO bar gear: the shared `ohf_app::rapid_qso_gear` rule with the GUI's Wide default `G2`.
fn rapid_qso_gear(narrow_only: bool, active_slot_hz: f32) -> String {
    ohf_app::rapid_qso_gear(narrow_only, active_slot_hz, "G2")
}

fn effective_tx_carrier_hz(gear: &str, active_slot: f32) -> f32 {
    if is_narrow_gear_id(gear) {
        active_slot
    } else {
        USB_CARRIER_HZ
    }
}

/// Audio device row for Setup: a drop-down of detected devices plus a free-text field.
///
/// The drop-down stores the stable `"<name>, <host API>"` id. The text field accepts any part of
/// a device name (case-insensitive, every word must match, as python-sounddevice does), which Linux
/// ALSA users need because the `(hw:N,M)` part of the full name changes on replug or reboot.
fn audio_device_picker(
    ui: &mut egui::Ui,
    salt: &str,
    value: &mut String,
    list: &[ohf_proto::AudioDeviceInfo],
    probing: bool,
) {
    use ohf_app::audio_select::{self as asel, AudioSelection};
    let sel = asel::resolve_audio_selection(value, list);
    // While probing, or when nothing was listed, we can't tell whether the device exists:
    // show what's saved without claiming "(not found)".
    let unknown = probing || list.is_empty();
    let missing = !unknown && matches!(sel, AudioSelection::Missing { .. });
    let text = if unknown && !value.trim().is_empty() {
        if probing {
            format!("{} (checking...)", value.trim())
        } else {
            value.trim().to_string()
        }
    } else {
        asel::audio_selection_text(value, list)
    };
    let warn = Color32::from_rgb(255, 170, 80);
    ui.vertical(|ui| {
        egui::ComboBox::from_id_salt(salt)
            .width(420.0)
            .selected_text(if missing { RichText::new(text).color(warn) } else { RichText::new(text) })
            .show_ui(ui, |ui| {
                if ui.selectable_label(value.trim().is_empty(), "Default device").clicked() {
                    value.clear();
                }
                for d in list {
                    let id = asel::stable_id_in(d, list);
                    let selected = matches!(&sel, AudioSelection::Found { id: sid, .. } if *sid == id);
                    if ui.selectable_label(selected, asel::device_label_in(d, list)).clicked() {
                        *value = id;
                    }
                }
            });
        ui.horizontal(|ui| {
            ui.label(RichText::new("or type a name:").size(11.0));
            ui.add(
                egui::TextEdit::singleline(value)
                    .desired_width(300.0)
                    .hint_text("e.g. USB Audio CODEC"),
            )
            .on_hover_text(
                "Any part of the device name; case doesn't matter and every word must match. \
                 On Linux PipeWire you can pick a WirePlumber device above or type its name \
                 (e.g. \"FTdx10\"). On Linux ALSA use the stable part (\"USB Audio CODEC\"), \
                 not the (hw:N,M) card number, which changes after a replug or reboot.",
            );
        });
        if missing {
            ui.label(
                RichText::new(asel::missing_hint(value, list))
                    .size(11.0)
                    .color(warn),
            );
        }
    });
}

fn open_in_file_manager(path: &str) {
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(path).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("explorer").arg(path).spawn();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UtcClockPlan {
    show_seconds: bool,
    repaint_after: Option<std::time::Duration>,
}

/// Decide the UTC HUD clock precision and background repaint cadence.
///
/// Hardware GPUs tick `HH:MM:SS UTC` at 1 Hz aligned to whole UTC seconds.
/// Software CPU rasterizers (Windows WARP / Linux llvmpipe / RDP) burn ~0.75–0.80 CPU-s per
/// rendered frame on WARP's multi-threaded spinpool, so they render `HH:MM UTC` and only
/// schedule a minute-aligned wake while connected to a daemon (staying completely asleep at
/// 0% CPU when idle/disconnected).
fn utc_clock_plan(
    now_utc: chrono::DateTime<chrono::Utc>,
    gpu_is_software: bool,
    daemon_connected: bool,
) -> UtcClockPlan {
    if !gpu_is_software {
        let subsec_ms = u64::from(now_utc.timestamp_subsec_millis()).min(999);
        let ms_to_next_sec = (1000 - subsec_ms).clamp(50, 1000);
        UtcClockPlan {
            show_seconds: true,
            repaint_after: Some(std::time::Duration::from_millis(ms_to_next_sec)),
        }
    } else if daemon_connected {
        let sec = now_utc.timestamp().rem_euclid(60) as u64;
        let subsec_ms = u64::from(now_utc.timestamp_subsec_millis()).min(999);
        let ms_to_next_min = ((60 - sec) * 1000)
            .saturating_sub(subsec_ms)
            .clamp(1000, 60_000);
        UtcClockPlan {
            show_seconds: false,
            repaint_after: Some(std::time::Duration::from_millis(ms_to_next_min)),
        }
    } else {
        UtcClockPlan {
            show_seconds: false,
            repaint_after: None,
        }
    }
}

/// Prominent, compact live UTC clock badge for the top HUD bar (`HH:MM:SS UTC` on hardware GPUs,
/// `HH:MM UTC` on software CPU rasterizers to keep idle CPU near 0% on Windows WARP / RDP).
fn show_utc_clock_pill(
    ui: &mut egui::Ui,
    gpu_is_software: bool,
    daemon_connected: bool,
) -> egui::Response {
    let now_utc = chrono::Utc::now();
    let plan = utc_clock_plan(now_utc, gpu_is_software, daemon_connected);
    if let Some(wait) = plan.repaint_after {
        ui.ctx().request_repaint_after(wait);
    }

    let label = if plan.show_seconds {
        now_utc.format("%H:%M:%S UTC").to_string()
    } else {
        now_utc.format("%H:%M UTC").to_string()
    };
    egui::Frame::new()
        .fill(Color32::from_rgb(16, 38, 58))
        .stroke(egui::Stroke::new(1.0, Color32::from_rgb(72, 152, 215)))
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(label)
                        .monospace()
                        .strong()
                        .size(12.5)
                        .color(Color32::from_rgb(215, 245, 255)),
                )
                .extend(),
            )
        })
        .response
        .on_hover_ui(|ui| {
            let utc_now = chrono::Utc::now();
            let local_now = chrono::Local::now();
            ui.label(
                RichText::new(format!("UTC: {}", utc_now.format("%Y-%m-%d %H:%M:%S UTC")))
                    .monospace(),
            );
            ui.label(
                RichText::new(format!(
                    "Local: {}",
                    local_now.format("%Y-%m-%d %H:%M:%S %:z")
                ))
                .monospace(),
            );
        })
}

fn pill(ui: &mut egui::Ui, text: &str, bg: Color32, fg: Color32) -> egui::Response {
    egui::Frame::new()
        .fill(bg)
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new(text).monospace().strong().size(11.0).color(fg))
                    .extend(),
            );
        })
        .response
}

/// CAT health fields copied out of `LinkStatus` for display.
#[derive(Debug, Clone, PartialEq)]
struct CatStatus {
    live: Option<bool>,
    model: Option<i64>,
    name: Option<String>,
}

impl From<&ohf_proto::LinkStatus> for CatStatus {
    fn from(s: &ohf_proto::LinkStatus) -> Self {
        Self {
            live: s.cat_live,
            model: s.cat_rig_model,
            name: s.cat_rig_name.clone(),
        }
    }
}

/// A short warning when CAT is down or rigctld is driving Hamlib's Dummy rig; `None` when fine.
fn cat_problem(cat: Option<&CatStatus>) -> Option<(String, Color32)> {
    let cat = cat?;
    if cat.live == Some(false) {
        return Some(("CAT disconnected".into(), Color32::from_rgb(255, 120, 110)));
    }
    if cat.model.is_some_and(ohf_app::config::is_hamlib_dummy_model) {
        return Some((
            "CAT: Dummy rig".into(),
            Color32::from_rgb(255, 170, 80),
        ));
    }
    None
}

fn cat_problem_help(
    cat: Option<&CatStatus>,
    ptt_kind: PttKind,
    kenwood_rts_high: bool,
) -> String {
    match cat {
        Some(c) if c.live == Some(false) => match ptt_kind {
            PttKind::Kenwood if !kenwood_rts_high => {
                "The modem can't read the dial over Kenwood CAT (no reply to FA;). Check the COM \
                 port and baud rate (e.g. TS-590S Menu #62 / TS-590SG Menu #68), and on Kenwood \
                 TS-590S/SG tick 'Assert RTS high (TS-590S/SG)' in Setup -> Step 3. The frequency \
                 is hidden rather than shown stale."
                    .into()
            }
            PttKind::Kenwood => {
                "The modem can't read the dial over Kenwood CAT (no reply to FA;). Check the COM \
                 port, USB cable, and baud rate (e.g. TS-590S Menu #62 / TS-590SG Menu #68). The \
                 frequency is hidden rather than shown stale."
                    .into()
            }
            PttKind::Civ => {
                "The modem can't read the dial over Icom CI-V. Check the COM port, baud rate, and \
                 hex CI-V address in Setup -> Step 3. The frequency is hidden rather than shown stale."
                    .into()
            }
            _ => {
                "The modem can't read the dial over CAT. Check that rigctld (or FLRIG) is running \
                 and the host/port in Setup match. The frequency is hidden rather than shown stale."
                    .into()
            }
        },
        Some(c) if c.model.is_some_and(ohf_app::config::is_hamlib_dummy_model) => format!(
            "rigctld is running Hamlib's Dummy rig, not your radio: model {} ({}). Start rigctld with your radio's model, \
             e.g. -m 2036 -r 127.0.0.1:60000 for FlexRadio SmartSDR CAT, or tick 'Start rigctld for me' in Setup.",
            c.model.unwrap_or_default(),
            c.name.as_deref().unwrap_or("Dummy")
        ),
        _ => String::new(),
    }
}

/// Bundled or PATH rigctld, looked up once per GUI run.
fn bundled_rigctld() -> Option<&'static std::path::Path> {
    static FOUND: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    FOUND.get_or_init(ohf_app::supervisor::find_rigctld_exe).as_deref()
}

#[cfg(test)]
mod pending_tx_ui_tests {
    use super::*;
    use ohf_proto::TxQueueItem;

    fn item(state: &str, reason: &str, held: f64, left: Option<f64>) -> TxQueueItem {
        TxQueueItem {
            kind: "DGRAM/CHAT".into(),
            seq: 7,
            gear: "G4".into(),
            bytes: 12,
            state: state.into(),
            reason: reason.into(),
            held_sec: held,
            expires_in_sec: left,
        }
    }

    #[test]
    fn no_expiry_waiting_item_shows_no_countdown_but_elapsed_wait() {
        let it = item("waiting", "channel busy", 125.0, None);
        assert_eq!(pending_state_style(&it).0, "⏸ Waiting for clear channel (no expiry)");
        assert_eq!(pending_wait_note(&it), "  waited 2m 05s");
        assert!(!pending_wait_note(&it).contains("expires"));
    }

    #[test]
    fn tx_hold_item_without_expiry_says_so() {
        let it = item("waiting", "TX Hold", 8.0, None);
        assert_eq!(pending_state_style(&it).0, "⏸ Held by TX Hold (no expiry)");
        assert_eq!(pending_wait_note(&it), "  waited 8s");
    }

    #[test]
    fn countdown_shown_only_when_an_expiry_is_set() {
        let it = item("waiting", "channel busy", 4.0, Some(26.0));
        assert_eq!(pending_state_style(&it).0, "⏸ Waiting (channel busy)");
        assert_eq!(pending_wait_note(&it), "  expires in 26s");
    }

    #[test]
    fn queued_and_sending_rows_have_no_wait_note() {
        assert_eq!(pending_wait_note(&item("queued", "", 0.0, None)), "");
        assert_eq!(pending_wait_note(&item("sending", "", 0.0, None)), "");
    }

    #[test]
    fn elapsed_formatting() {
        assert_eq!(fmt_elapsed(0.0), "0s");
        assert_eq!(fmt_elapsed(59.4), "59s");
        assert_eq!(fmt_elapsed(60.0), "1m 00s");
        assert_eq!(fmt_elapsed(3725.0), "62m 05s");
    }

    #[test]
    fn chat_send_box_never_overlaps_pending_tx_panel() {
        // Regression test for #46: with a full chat log and Pending TX/Sent either
        // collapsed or expanded across compact and normal heights, the Send TextEdit
        // must stay strictly above the bottom Pending TX / Sent panel.
        for expanded in [false, true] {
            for tab_height in [220.0_f32, 300.0, 450.0] {
                let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
                let ctrl = Arc::new(AppController::with_profile(
                    ohf_app::ClientConfig::default(),
                    None,
                    wake,
                ));
                {
                    let mut st = ctrl.state.lock().unwrap();
                    crate::demo_seed::seed_demo_state(&mut st);
                    for i in 0..40_u64 {
                        st.chat.push_back(ohf_app::ChatMessage {
                            id: 1000 + i,
                            utc: Utc::now(),
                            from: "W7AW".into(),
                            text: format!("Test chat line #{i} filling the scrollback buffer"),
                            is_local: i % 2 == 0,
                            is_system: false,
                            tx_seq: None,
                            tx_status: None,
                            reply_callsign: None,
                            reply_carrier_hz: None,
                            rf_freq_hz: Some(14_146_500.0),
                        });
                    }
                    if let Some(ls) = st.link_status.as_mut() {
                        if expanded {
                            ls.tx_pending = vec![item("waiting", "channel busy", 12.0, None)];
                        } else {
                            ls.tx_pending.clear();
                        }
                        ls.tx_history = vec![ohf_proto::TxHistoryItem {
                            utc: "2026-12-12T21:00:00Z".into(),
                            state: "sent".into(),
                            kind: "DGRAM/CHAT".into(),
                            seq: 1,
                            gear: "G4".into(),
                            bytes: 24,
                            held_sec: 0.0,
                            dur_sec: Some(0.85),
                            reason: String::new(),
                        }];
                    }
                }
                let mut app = OhfGuiApp::new(ctrl, Some(PathBuf::from("/tmp/ohf-test-capture")));
                let ctx = egui::Context::default();
                for _ in 0..3 {
                    let input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(1240.0, tab_height),
                        )),
                        ..Default::default()
                    };
                    let mut out = ctx.run_ui(input, |ui| {
                        egui::CentralPanel::default().show(ui, |ui| {
                            app.show_chat_files_tab(ui);
                        });
                    });
                    out.textures_delta.clear();
                }
                let send_rect = ctx
                    .read_response(egui::Id::unique("chat_send_input"))
                    .expect("chat_send_input should have a layout rect")
                    .rect;
                let txq_rect: egui::Rect = ctx
                    .data(|d| d.get_temp(egui::Id::unique(("txq_rect", "chat"))))
                    .expect("txq_bottom should record its layout rect");
                assert!(
                    txq_rect.height() >= 18.0,
                    "expanded={expanded} tab_height={tab_height}: txq_bottom panel should be visible ({txq_rect:?})"
                );
                assert!(
                    send_rect.top() >= 0.0 && send_rect.height() >= 16.0,
                    "expanded={expanded} tab_height={tab_height}: send box rect invalid ({send_rect:?})"
                );
                assert!(
                    send_rect.bottom() <= txq_rect.top() + 0.5,
                    "expanded={expanded} tab_height={tab_height}: Send box ({send_rect:?}) overlaps Pending TX/Sent panel ({txq_rect:?})"
                );
            }
        }
    }

    #[test]
    fn right_edge_controls_fit_inside_window_at_min_and_default_widths() {
        for win_w in [920.0_f32, 1240.0] {
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
            let ctrl = Arc::new(AppController::with_profile(
                ohf_app::ClientConfig::default(),
                None,
                wake,
            ));
            {
                let mut st = ctrl.state.lock().unwrap();
                crate::demo_seed::seed_demo_state(&mut st);
            }
            let mut app = OhfGuiApp::new(ctrl, Some(PathBuf::from("/tmp/ohf-test-capture")));
            let ctx = egui::Context::default();
            for tab in [ActiveTab::ChatFiles, ActiveTab::RapidQso] {
                app.tab = tab;
                let mut max_right = 0.0_f32;
                let mut panel_right = win_w;
                for _ in 0..3 {
                    let input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(win_w, 820.0),
                        )),
                        ..Default::default()
                    };
                    let mut out = ctx.run_ui(input, |ui| {
                        app.show_top_hud(ui);
                        let resp = egui::CentralPanel::default().show(ui, |ui| {
                            let avail_right = ui.max_rect().right();
                            crate::rf_deck::show_rf_deck(ui, &app.ctrl, app.deck_height);
                            ui.separator();
                            match app.tab {
                                ActiveTab::ChatFiles => app.show_chat_files_tab(ui),
                                ActiveTab::RapidQso => app.show_rapid_qso_tab(ui),
                                _ => {}
                            }
                            (ui.min_rect().right(), avail_right)
                        });
                        max_right = resp.inner.0;
                        panel_right = resp.inner.1;
                    });
                    out.textures_delta.clear();
                }
                assert!(
                    max_right <= panel_right + 0.5,
                    "tab={tab:?} win_w={win_w}: content right edge {max_right:.1} overflows inner right margin {panel_right:.1}"
                );
            }
        }
    }

    #[test]
    fn top_hud_utc_clock_visible_and_within_bounds() {
        fn collect_texts(
            shapes: &[egui::epaint::ClippedShape],
        ) -> Vec<(String, usize, egui::Rect, egui::Rect)> {
            fn walk(
                shape: &egui::Shape,
                clip: egui::Rect,
                out: &mut Vec<(String, usize, egui::Rect, egui::Rect)>,
            ) {
                match shape {
                    egui::Shape::Text(ts) => {
                        out.push((
                            ts.galley.text().to_owned(),
                            ts.galley.rows.len(),
                            ts.visual_bounding_rect(),
                            clip,
                        ));
                    }
                    egui::Shape::Vec(v) => {
                        for s in v {
                            walk(s, clip, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for cs in shapes {
                walk(&cs.shape, cs.clip_rect, &mut out);
            }
            out
        }

        for win_w in [920.0_f32, 1240.0] {
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
            let ctrl = Arc::new(AppController::with_profile(
                ohf_app::ClientConfig::default(),
                Some("portable".into()),
                wake,
            ));
            {
                let mut st = ctrl.state.lock().unwrap();
                crate::demo_seed::seed_demo_state(&mut st);
                st.update_state = UpdateState::Available(Box::new(ohf_app::ReleaseInfo {
                    tag_name: "v0.7.0-beta.3".into(),
                    version: "0.7.0-beta.3".into(),
                    prerelease: true,
                    published_at: "2026-12-28T01:00:00Z".into(),
                    html_url: "https://example.invalid/release".into(),
                    body: String::new(),
                    setup_exe_name: None,
                    setup_exe_url: None,
                    portable_zip_name: None,
                    portable_zip_url: None,
                    checksums_url: None,
                    unified_checksums_url: None,
                    assets: Vec::new(),
                }));
                st.auto_cq.active = true;
                st.auto_cq.started_at = Some(std::time::Instant::now());
                st.auto_cq.timeout_min = 15;
            }
            let mut app = OhfGuiApp::new(ctrl, Some(PathBuf::from("/tmp/ohf-test-capture")));
            let ctx = egui::Context::default();
            let mut last_shapes = Vec::new();
            let mut repaint_delay = std::time::Duration::MAX;
            for _ in 0..3 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(win_w, 820.0),
                    )),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(input, |ui| {
                    app.show_top_hud(ui);
                });
                out.textures_delta.clear();
                repaint_delay = out
                    .viewport_output
                    .get(&egui::ViewportId::ROOT)
                    .map(|v| v.repaint_delay)
                    .unwrap_or(std::time::Duration::MAX);
                last_shapes = out.shapes;
            }
            let texts = collect_texts(&last_shapes);
            let (txt, rows, utc_rect, utc_clip) = texts
                .iter()
                .find(|(t, _, _, _)| {
                    t.ends_with(" UTC") && t.len() == 12 && t.chars().nth(2) == Some(':')
                })
                .cloned()
                .expect("UTC clock pill must be painted in top HUD");
            assert_eq!(rows, 1, "win_w={win_w}: UTC clock '{txt}' must stay on 1 line");
            assert!(
                utc_rect.left() >= 0.0
                    && utc_rect.right() <= win_w + 0.5
                    && utc_rect.right() <= utc_clip.right() + 0.5,
                "win_w={win_w}: UTC clock '{txt}' ({utc_rect:?}) overflowed top HUD / clip ({utc_clip:?})"
            );
            assert!(
                repaint_delay <= std::time::Duration::from_secs(1),
                "UTC clock must schedule a <= 1s repaint so it ticks live (got {repaint_delay:?})"
            );

            // Verify right-side Row 1 controls (UTC, Report, Logs) stay inside win_w and never
            // overlap left-side controls (open-hf-2800, portable, QSY, dial MHz) even with
            // Update + STOP AUTO-CQ active.
            let report_rect = texts
                .iter()
                .find(|(t, _, _, _)| t == "Report")
                .map(|(_, _, r, _)| *r)
                .expect("Report button visible");
            let logs_rect = texts
                .iter()
                .find(|(t, _, _, _)| t == "Logs")
                .map(|(_, _, r, _)| *r)
                .expect("Logs button visible");
            assert!(
                utc_rect.right() < report_rect.left() && report_rect.right() < logs_rect.left(),
                "win_w={win_w}: expected [UTC] [Report] [Logs] order without overlap"
            );
            assert!(logs_rect.right() <= win_w + 0.5);
            for (t, _, r, _) in &texts {
                if matches!(t.as_str(), "open-hf-2800" | "portable" | "QSY")
                    || t.ends_with(" MHz")
                {
                    for (rt_name, rt) in [
                        ("UTC", utc_rect),
                        ("Report", report_rect),
                        ("Logs", logs_rect),
                    ] {
                        assert!(
                            !r.intersects(rt),
                            "win_w={win_w}: left HUD control '{t}' ({r:?}) overlaps right control '{rt_name}' ({rt:?})"
                        );
                    }
                }
            }
            assert!(
                texts.iter().any(|(t, _, r, _)| t.starts_with("Update v") && r.right() <= win_w + 0.5),
                "win_w={win_w}: Update button must be visible inside win_w"
            );
            assert!(
                texts.iter().any(|(t, _, r, _)| t.starts_with("STOP AUTO-CQ") && r.right() <= win_w + 0.5),
                "win_w={win_w}: STOP AUTO-CQ button must be visible inside win_w"
            );
        }
    }

    #[test]
    fn chat_files_cards_show_utc_timestamp_and_age_without_overflow() {
        fn collect_texts(
            shapes: &[egui::epaint::ClippedShape],
        ) -> Vec<(String, egui::Rect, egui::Rect)> {
            fn walk(
                shape: &egui::Shape,
                clip: egui::Rect,
                out: &mut Vec<(String, egui::Rect, egui::Rect)>,
            ) {
                match shape {
                    egui::Shape::Text(ts) => {
                        out.push((ts.galley.text().to_owned(), ts.visual_bounding_rect(), clip));
                    }
                    egui::Shape::Vec(v) => {
                        for s in v {
                            walk(s, clip, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for cs in shapes {
                walk(&cs.shape, cs.clip_rect, &mut out);
            }
            out
        }

        for win_w in [920.0_f32, 1240.0] {
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
            let ctrl = Arc::new(AppController::with_profile(
                ohf_app::ClientConfig::default(),
                None,
                wake,
            ));
            let now = chrono::Utc::now();
            {
                let mut st = ctrl.state.lock().unwrap();
                st.transfers.push(ohf_app::FileTransferItem {
                    id: 1,
                    dir: TransferDir::Incoming,
                    name: "overnight_synoptic_weather_chart_v2.png".into(),
                    peer: "AA7US".into(),
                    size: 18_420,
                    bytes_done: 18_420,
                    sha256: String::new(),
                    sha_ok: Some(true),
                    path: Some("/tmp/overnight_synoptic_weather_chart_v2.png".into()),
                    done: true,
                    error: None,
                    started_utc: now
                        - chrono::Duration::hours(26)
                        - chrono::Duration::minutes(17),
                    completed_utc: Some(
                        now - chrono::Duration::hours(26) - chrono::Duration::minutes(15),
                    ),
                });
                st.transfers.push(ohf_app::FileTransferItem {
                    id: 2,
                    dir: TransferDir::Incoming,
                    name: "20261227_pacific_northwest_synoptic_weather_chart_very_long_filename.png".into(),
                    peer: "W7AW".into(),
                    size: 12_800,
                    bytes_done: 12_800,
                    sha256: String::new(),
                    sha_ok: Some(true),
                    path: Some("/tmp/long.png".into()),
                    done: true,
                    error: None,
                    started_utc: now
                        - chrono::Duration::minutes(5)
                        - chrono::Duration::seconds(15),
                    completed_utc: Some(
                        now - chrono::Duration::minutes(4) - chrono::Duration::seconds(15),
                    ),
                });
                st.transfers.push(ohf_app::FileTransferItem {
                    id: 3,
                    dir: TransferDir::Incoming,
                    name: "errored_transfer.bin".into(),
                    peer: "K5PO".into(),
                    size: 8_000,
                    bytes_done: 2_000,
                    sha256: String::new(),
                    sha_ok: None,
                    path: None,
                    done: true,
                    error: Some("Transfer aborted after link dropped mid-session".into()),
                    started_utc: now
                        - chrono::Duration::minutes(12)
                        - chrono::Duration::seconds(30),
                    completed_utc: Some(
                        now - chrono::Duration::minutes(11) - chrono::Duration::seconds(15),
                    ),
                });
                st.transfers.push(ohf_app::FileTransferItem {
                    id: 4,
                    dir: TransferDir::Outgoing,
                    name: "field_report.pdf".into(),
                    peer: "W7AW".into(),
                    size: 24_800,
                    bytes_done: 10_000,
                    sha256: String::new(),
                    sha_ok: None,
                    path: Some("/tmp/field_report.pdf".into()),
                    done: false,
                    error: None,
                    started_utc: now - chrono::Duration::seconds(42),
                    completed_utc: None,
                });
            }
            let mut app = OhfGuiApp::new(ctrl, Some(PathBuf::from("/tmp/ohf-test-capture")));
            let ctx = egui::Context::default();
            let mut last_shapes = Vec::new();
            let mut max_right = 0.0_f32;
            let mut panel_right = win_w;
            for _ in 0..3 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(win_w, 820.0),
                    )),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(input, |ui| {
                    let resp = egui::CentralPanel::default().show(ui, |ui| {
                        let avail_right = ui.max_rect().right();
                        app.show_chat_files_tab(ui);
                        (ui.min_rect().right(), avail_right)
                    });
                    max_right = resp.inner.0;
                    panel_right = resp.inner.1;
                });
                out.textures_delta.clear();
                last_shapes = out.shapes;
            }
            assert!(
                max_right <= panel_right + 0.5,
                "win_w={win_w}: Chat & Files overflowed right margin ({max_right:.1} > {panel_right:.1})"
            );
            let texts = collect_texts(&last_shapes);
            assert!(
                texts.iter().any(|(t, r, c)| {
                    t.contains("UTC · 4m ago")
                        && r.right() <= panel_right + 0.5
                        && r.right() <= c.right() + 0.5
                }),
                "win_w={win_w}: expected recent received file UTC timestamp + 4m ago, got: {:?}",
                texts.iter().map(|(t, _, _)| t).collect::<Vec<_>>()
            );
            assert!(
                texts.iter().any(|(t, r, c)| {
                    t.contains("UTC · 1d 2h ago")
                        && r.right() <= panel_right + 0.5
                        && r.right() <= c.right() + 0.5
                }),
                "win_w={win_w}: expected overnight received file UTC timestamp + 1d 2h ago"
            );
            assert!(
                texts.iter().any(|(t, r, c)| {
                    t.contains("UTC · 11m ago")
                        && r.right() <= panel_right + 0.5
                        && r.right() <= c.right() + 0.5
                }),
                "win_w={win_w}: expected errored pathless card UTC timestamp + 11m ago"
            );
            assert!(
                texts.iter().any(|(t, r, c)| {
                    t.starts_with("Started ")
                        && t.contains("UTC · ")
                        && r.right() <= panel_right + 0.5
                        && r.right() <= c.right() + 0.5
                }),
                "win_w={win_w}: expected active transfer Started UTC + elapsed time"
            );
            let open_btns: Vec<_> = texts.iter().filter(|(t, _, _)| t == "Open").collect();
            assert_eq!(open_btns.len(), 2, "win_w={win_w}: both completed cards must show Open button");
            for (_, r, c) in &open_btns {
                assert!(
                    r.right() <= panel_right + 0.5 && r.right() <= c.right() + 0.5,
                    "win_w={win_w}: Open button clipped or overflowed by long filename ({r:?} vs {c:?})"
                );
            }
            // Hovering the `"Open"` button must hit the button itself (never be shadowed by
            // the enclosing `xfer_card` background interaction).
            let open_center = open_btns[0].1.center();
            let mut hover_out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(win_w, 820.0),
                    )),
                    events: vec![egui::Event::PointerMoved(open_center)],
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        app.show_chat_files_tab(ui);
                    });
                },
            );
            hover_out.textures_delta.clear();
            let hovered_texts = collect_texts(&hover_out.shapes);
            assert!(
                !hovered_texts.iter().any(|(t, _, _)| t.contains("Double-click to open")),
                "win_w={win_w}: hovering the Open button must hit the Open button, not the card click overlay"
            );
            let abort_btn = texts
                .iter()
                .find(|(t, _, _)| t == "Abort")
                .expect("active transfer must show Abort button");
            assert!(
                abort_btn.1.right() <= panel_right + 0.5 && abort_btn.1.right() <= abort_btn.2.right() + 0.5,
                "win_w={win_w}: Abort button clipped or overflowed"
            );
        }
    }

    #[test]
    fn utc_clock_software_renderer_sleeps_when_idle_and_ticks_minute_when_connected() {
        use chrono::TimeZone;

        // Pure cadence planner checks (hardware 1 Hz, software+connected 1/min, software+idle asleep).
        let t = chrono::Utc.with_ymd_and_hms(2026, 12, 28, 2, 35, 17).unwrap();
        let hw = utc_clock_plan(t, false, false);
        assert!(hw.show_seconds);
        assert_eq!(hw.repaint_after, Some(std::time::Duration::from_millis(1000)));

        let sw_idle = utc_clock_plan(t, true, false);
        assert!(!sw_idle.show_seconds);
        assert_eq!(sw_idle.repaint_after, None);

        let sw_conn = utc_clock_plan(t, true, true);
        assert!(!sw_conn.show_seconds);
        assert_eq!(sw_conn.repaint_after, Some(std::time::Duration::from_secs(43)));

        // Live egui render regression: idle Setup screen on a software CPU renderer (Windows WARP /
        // Linux llvmpipe) must render `HH:MM UTC` and schedule NO background repaint (`Duration::MAX`).
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let ctrl = Arc::new(AppController::with_profile(
            ohf_app::ClientConfig::default(),
            None,
            wake,
        ));
        {
            let mut st = ctrl.state.lock().unwrap();
            st.gpu_is_software = true;
            st.conn_state = ConnectionState::Disconnected;
        }
        let mut app = OhfGuiApp::new(Arc::clone(&ctrl), Some(PathBuf::from("/tmp/ohf-test-capture")));
        app.tab = ActiveTab::Setup;
        let ctx = egui::Context::default();
        let mut idle_delay = std::time::Duration::ZERO;
        let mut last_shapes = Vec::new();
        for i in 0..5 {
            let input = egui::RawInput {
                time: Some(i as f64 * 0.5),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1240.0, 820.0),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                app.show_top_hud(ui);
                egui::CentralPanel::default().show(ui, |ui| {
                    crate::rf_deck::show_rf_deck(ui, &app.ctrl, app.deck_height);
                    ui.separator();
                    app.show_setup_tab(ui);
                });
            });
            out.textures_delta.clear();
            idle_delay = out
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|v| v.repaint_delay)
                .unwrap_or(std::time::Duration::ZERO);
            last_shapes = out.shapes;
        }
        assert_eq!(
            idle_delay,
            std::time::Duration::MAX,
            "idle software-CPU GUI must stay asleep (got repaint_delay={idle_delay:?}; Windows WARP burns ~80% CPU at 1 Hz)"
        );
        let saw_hhmm_utc = last_shapes.iter().any(|cs| {
            matches!(&cs.shape, egui::Shape::Text(ts) if {
                let s = ts.galley.text();
                s.len() == 9 && s.as_bytes()[2] == b':' && s.ends_with(" UTC")
            })
        });
        assert!(saw_hhmm_utc, "software-CPU HUD must render HH:MM UTC");

        // Once connected on software CPU, HUD schedules a minute-aligned wake (1..=60 s).
        {
            let mut st = ctrl.state.lock().unwrap();
            st.conn_state = ConnectionState::Connected {
                host: "127.0.0.1".into(),
                api_port: 7350,
                telemetry_port: 7351,
                managed: false,
            };
        }
        let mut conn_delay = std::time::Duration::ZERO;
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1240.0, 820.0),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                app.show_top_hud(ui);
            });
            out.textures_delta.clear();
            conn_delay = out
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|v| v.repaint_delay)
                .unwrap_or(std::time::Duration::ZERO);
        }
        assert!(
            conn_delay >= std::time::Duration::from_secs(1)
                && conn_delay <= std::time::Duration::from_secs(60),
            "connected software-CPU HUD should schedule minute-aligned repaint, got {conn_delay:?}"
        );
    }
}

#[cfg(test)]
mod cat_ui_tests {
    use super::*;

    #[test]
    fn txq_panel_opens_once_when_work_appears() {
        assert_eq!(txq_force_open(false, true), Some(true));
        assert_eq!(txq_force_open(true, true), None, "operator may collapse it while items stay pending");
        assert_eq!(txq_force_open(true, false), None);
        assert_eq!(txq_force_open(false, false), None);
    }

    #[test]
    fn cat_problem_flags_disconnect_and_dummy_only() {
        let ok = CatStatus { live: Some(true), model: Some(2036), name: None };
        assert!(cat_problem(Some(&ok)).is_none());
        let none = CatStatus { live: None, model: None, name: None };
        assert!(cat_problem(Some(&none)).is_none());
        let down = CatStatus { live: Some(false), model: None, name: None };
        assert_eq!(cat_problem(Some(&down)).unwrap().0, "CAT disconnected");
        let dummy = CatStatus { live: Some(true), model: Some(1), name: Some("Hamlib Dummy".into()) };
        let (short, _) = cat_problem(Some(&dummy)).unwrap();
        assert!(short.contains("Dummy"));
        assert!(short.len() <= 20, "top-bar label must stay short: {short}");
        assert!(cat_problem_help(Some(&dummy), PttKind::Rigctld, false).contains("not your radio"));
        let kw_help = cat_problem_help(Some(&down), PttKind::Kenwood, false);
        assert!(kw_help.contains("Assert RTS high (TS-590S/SG)"), "{kw_help}");
        let kw_help_hi = cat_problem_help(Some(&down), PttKind::Kenwood, true);
        assert!(!kw_help_hi.contains("Assert RTS high"), "{kw_help_hi}");
        let rig_help = cat_problem_help(Some(&down), PttKind::Rigctld, false);
        assert!(rig_help.contains("rigctld"), "{rig_help}");
    }

    #[test]
    fn tx_gain_stepping_rounds_and_clamps_cleanly() {
        assert_eq!(step_tx_gain(0.80, 1), 0.81);
        assert_eq!(step_tx_gain(0.80, -1), 0.79);
        assert_eq!(step_tx_gain(0.05, -1), 0.05);
        assert_eq!(step_tx_gain(1.00, 1), 1.00);
        // Guard against binary floating-point drift over repeated 0.01 steps.
        let mut g = 0.05f32;
        for _ in 0..95 {
            g = step_tx_gain(g, 1);
        }
        assert_eq!(g, 1.00);
    }

    #[test]
    fn parse_qsy_input_handles_mhz_khz_hz_and_bands() {
        use ohf_app::parse_qsy_input_hz;
        assert_eq!(parse_qsy_input_hz("14.115"), Some(14_115_000.0));
        assert_eq!(parse_qsy_input_hz("14.115 MHz"), Some(14_115_000.0));
        assert_eq!(parse_qsy_input_hz("7088"), Some(7_088_000.0));
        assert_eq!(parse_qsy_input_hz("7088 kHz"), Some(7_088_000.0));
        assert_eq!(parse_qsy_input_hz("14115000"), Some(14_115_000.0));
        assert_eq!(parse_qsy_input_hz("14115000Hz"), Some(14_115_000.0));
        assert_eq!(parse_qsy_input_hz("20m"), Some(14_145_000.0));
        assert_eq!(parse_qsy_input_hz("40M"), Some(7_088_000.0));
        assert_eq!(parse_qsy_input_hz("160m"), Some(1_845_000.0));
        assert_eq!(parse_qsy_input_hz("80m"), Some(3_581_000.0));
        assert_eq!(parse_qsy_input_hz("60m"), Some(5_357_000.0));
        assert_eq!(parse_qsy_input_hz("60m ch1"), Some(5_330_500.0));
        assert_eq!(parse_qsy_input_hz("60m5"), Some(5_403_500.0));
        assert_eq!(parse_qsy_input_hz("17m"), Some(18_095_000.0));
        assert_eq!(parse_qsy_input_hz("15m"), Some(21_165_000.0));
        assert_eq!(parse_qsy_input_hz("12m"), Some(24_908_000.0));
        assert_eq!(parse_qsy_input_hz("6m"), Some(50_330_000.0));
        assert_eq!(parse_qsy_input_hz(""), None);
        assert_eq!(parse_qsy_input_hz("abc"), None);
        assert_eq!(parse_qsy_input_hz("-7.088"), None);
        assert_eq!(parse_qsy_input_hz("2000 MHz"), None);
    }

    #[test]
    fn gui_parity_contract_supports_every_ui_feature() {
        let (supported, adapted, gui_only) = ohf_app::verify_frontend_parity::<GuiParity>();
        assert_eq!(supported, UiFeature::ALL.len());
        assert_eq!(adapted, 0);
        assert_eq!(gui_only, 0);
    }

    #[test]
    fn hud_start_and_retry_do_not_save_invalid_setup_or_mark_first_run_complete() {
        let dir = std::env::temp_dir().join(format!(
            "ohf_gui_hud_valid_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("client.toml");

        let cfg = ohf_app::ClientConfig {
            callsign: "HB9AK".into(),
            first_run_complete: false,
            ml_telemetry_url: "http://example.com".into(), // invalid (non-HTTPS, non-loopback)
            ..Default::default()
        };

        let ctrl = Arc::new(AppController::with_config_location(
            cfg,
            None,
            Some(dir.clone()),
            Arc::new(|| {}),
        ));
        let app = OhfGuiApp::new(Arc::clone(&ctrl), Some(dir.clone()));

        assert!(
            !app.is_setup_valid(),
            "invalid non-HTTPS telemetry URL must fail shared Setup validation"
        );
        assert!(
            !app.maybe_mark_first_run_complete_and_save(),
            "HUD Start/Retry must NOT mark first_run_complete or save invalid Setup"
        );
        assert!(
            !ctrl.state.lock().unwrap().config.first_run_complete,
            "first_run_complete must remain false when Setup is invalid"
        );
        assert!(
            !cfg_path.exists(),
            "client.toml must not be written with an invalid telemetry URL"
        );

        // Once the invalid URL is cleared, HUD Start/Retry marks setup complete and saves cleanly.
        ctrl.state.lock().unwrap().config.ml_telemetry_url.clear();
        assert!(app.is_setup_valid());
        assert!(app.maybe_mark_first_run_complete_and_save());
        assert!(ctrl.state.lock().unwrap().config.first_run_complete);
        let saved = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(saved.contains("first_run_complete = true"), "{saved}");
        assert!(!saved.contains("http://example.com"), "{saved}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qsy_bar_has_80m_preset_at_3581_matching_typed_preset() {
        use ohf_app::parse_qsy_input_hz;
        let us = ohf_proto::builtin_profile("us-fcc").unwrap();
        let b80 = us
            .all_calling_presets()
            .into_iter()
            .find(|(_, c)| c.label == "80m")
            .map(|(_, c)| c.dial_hz as f64);
        assert_eq!(b80, Some(3_581_000.0));
        // Preset and typed band name agree.
        assert_eq!(parse_qsy_input_hz("80m"), b80);
        assert_eq!(
            parse_qsy_input_for_profile("80m", &us),
            Some((3_581_000.0, Some(CallingMode::Wide)))
        );
        // 3.585-3.600 MHz is the 80 m Winlink ACDS segment; the calling dial must be below it.
        assert!(b80.unwrap() < 3_585_000.0);

        // UK/RSGB splits 80m Wide (3.635 MHz, above 3.600-3.620 ACDS & 3.630 DV) and 80m Narrow+OHFD (3.585 MHz).
        let uk = ohf_proto::builtin_profile("uk-rsgb").unwrap();
        assert_eq!(
            parse_qsy_input_for_profile("80m", &uk),
            Some((3_635_000.0, Some(CallingMode::Wide)))
        );
        assert_eq!(
            parse_qsy_input_for_profile("80m n", &uk),
            Some((3_585_000.0, Some(CallingMode::Narrow)))
        );
    }

    #[test]
    fn sync_connect_gear_switches_between_wide_and_narrow_on_preset_mode_change_issue_70() {
        let mut gear = "G2".to_owned();
        let mut last_wide = "G2".to_owned();
        let mut was_narrow = false;

        // Switching to a 500 Hz preset flips narrow_only -> true: wide G2 snaps to N1.
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, true);
        assert_eq!(gear, "N1");
        assert_eq!(last_wide, "G2");
        assert!(was_narrow);

        // Operator chooses N2 while narrow: must stay N2 across frames.
        gear = "N2".to_owned();
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, true);
        assert_eq!(gear, "N2");

        // Switching back to a Wide preset flips narrow_only -> false: restores saved wide G2.
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, false);
        assert_eq!(gear, "G2");
        assert!(!was_narrow);

        // Manual narrow pick while in Wide mode is preserved (not overridden).
        gear = "N2".to_owned();
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, false);
        assert_eq!(gear, "N2");

        // ...including across a Wide -> Narrow -> Wide round trip: N2 comes back, not G2.
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, true);
        assert_eq!(gear, "N2");
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, false);
        assert_eq!(gear, "N2");

        // A wide pick made after that round trip is again restored after the next one.
        gear = "G5".to_owned();
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, false);
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, true);
        assert_eq!(gear, "N1");
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, false);
        assert_eq!(gear, "G5");
    }

    #[test]
    fn rapid_qso_gear_defaults_to_rugged_n1_on_narrow_mode_or_narrow_slots() {
        assert_eq!(rapid_qso_gear(false, USB_CARRIER_HZ), "G2");
        assert_eq!(rapid_qso_gear(true, USB_CARRIER_HZ), "N1");
        for slot in [600.0_f32, 1150.0, 1700.0, 2250.0] {
            assert_eq!(rapid_qso_gear(false, slot), "N1", "slot {slot} Hz must use N1");
            assert_eq!(rapid_qso_gear(true, slot), "N1", "narrow slot {slot} Hz must use N1");
        }
    }

    #[test]
    fn session_banner_spec_only_shows_for_active_sessions() {
        assert!(session_banner_spec("IDLE", None, "G2", 1800, Some(10.0)).is_none());
        assert!(session_banner_spec("DISCONNECTING", Some("K5MMI"), "G2", 1800, None).is_none());

        let (badge_c, detail_c, conn_c) =
            session_banner_spec("CONNECTING", Some("K5MMI"), "G2", 1800, None).unwrap();
        assert_eq!(badge_c, "CONNECTING");
        assert!(!conn_c);
        assert!(detail_c.contains("K5MMI"));

        let (badge_ok, detail_ok, conn_ok) =
            session_banner_spec("CONNECTED", Some("K5MMI"), "G4", 5400, Some(14.2)).unwrap();
        assert_eq!(badge_ok, "CONNECTED");
        assert!(conn_ok);
        assert!(detail_ok.contains("K5MMI") && detail_ok.contains("TX G4") && detail_ok.contains("+14.2 dB"));
    }
}

/// Build the global Top HUD session banner `(badge, detail_text, is_connected)` when in a session (#36).
fn session_banner_spec(
    state: &str,
    peer: Option<&str>,
    gear: &str,
    bps: u32,
    snr_db: Option<f32>,
) -> Option<(&'static str, String, bool)> {
    let p = peer.unwrap_or("PEER");
    match state {
        "CONNECTED" => {
            let mut detail = format!("In session with {p}  |  TX {gear} ({bps} bps)");
            if let Some(snr) = snr_db {
                detail.push_str(&format!("  |  RX SNR {snr:+.1} dB"));
            }
            Some(("CONNECTED", detail, true))
        }
        "CONNECTING" => Some((
            "CONNECTING",
            format!("Calling {p} ({gear}) — waiting for CONN_ACK..."),
            false,
        )),
        _ => None,
    }
}

/// Compiler-enforced parity contract for `ohf-gui`.
///
/// Must match every [`UiFeature`] exhaustively (no `_ =>` wildcard) so adding any
/// new operator feature to `ohf-app` forces both `ohf-gui` and `ohf-tui` to update.
#[allow(dead_code)]
pub struct GuiParity;

impl FrontendParity for GuiParity {
    fn frontend_name() -> &'static str {
        "ohf-gui"
    }

    fn support_for(feature: UiFeature) -> FeatureSupport {
        match feature {
            UiFeature::ConnectAndLinkControl => FeatureSupport::Supported("Chat & Files connect bar + Rapid QSO"),
            UiFeature::ChatAndDgrams => FeatureSupport::Supported("Chat & Files Stream #1 / DGRAM panel"),
            UiFeature::FileTransfer => FeatureSupport::Supported("Chat & Files Send / Inbox panel"),
            UiFeature::RapidQsoAndAutoCq => FeatureSupport::Supported("Rapid QSO (4-Slot) tab + Auto-CQ"),
            UiFeature::HeardListAndSpots => FeatureSupport::Supported("Rapid QSO Heard table + spot badges"),
            UiFeature::WinlinkTncMonitor => FeatureSupport::Supported("Winlink / Pat tab + KISS status"),
            UiFeature::CatQsyAndBandPresets => FeatureSupport::Supported("Top HUD QSY input + band presets"),
            UiFeature::RfSpectrumAndMeters => FeatureSupport::Supported("GPU spectrum, waterfall & audio meters"),
            UiFeature::IqConstellationPlot => FeatureSupport::Supported("RF Deck equalized IQ constellation plot"),
            UiFeature::CoachingAndChannelHealth => FeatureSupport::Supported("Top HUD pills + Channel Health card"),
            UiFeature::BeaconAndCwId => FeatureSupport::Supported("Setup/HUD Beacon TX & Part 97 CW ID"),
            UiFeature::PendingTxQueueControl => FeatureSupport::Supported("Chat & Files Pending TX / Sent panel"),
            UiFeature::SetupAndRigConfig => FeatureSupport::Supported("Setup & Calibration tab"),
            UiFeature::AdifQsoLogging => FeatureSupport::Supported("Rapid QSO Log QSO + ADIF 3.1.4 export"),
            UiFeature::QslCardVisualPreview => FeatureSupport::Supported("QSL Card template visual PNG preview"),
            UiFeature::DiagnosticsBundleExport => FeatureSupport::Supported("Report Issue / Diagnostics .zip modal"),
            UiFeature::AutoUpdater => FeatureSupport::Supported("Top HUD Update pill + one-click modal"),
            UiFeature::SafetyHotkeysAbortHoldId => FeatureSupport::Supported("Top HUD Abort, TX Hold & ID Now buttons"),
            UiFeature::BandplanProfiles => FeatureSupport::Supported(
                "Setup regional profile picker, verified catalog sync, TOML import, Duplicate & Customize, and HUD bandplan coaching",
            ),
            UiFeature::RoundtableAndBulletins => FeatureSupport::Supported(
                "Roundtable tab (#TALKGROUP join/chat, attended 1-hop relay, FLAMP multicast bulletins & fills) + HUD NAV/CSMA pills",
            ),
            UiFeature::CoordinatedCatQsy => FeatureSupport::Supported(
                "Chat & Files Coord QSY bar (+5/-5/target + cross-band confirm modal), incoming QSY approval dialog, HUD QSY pill, and Setup auto_bands whitelist",
            ),
            UiFeature::PskReporterSpotting => FeatureSupport::Supported(
                "Setup & Calibration opt-in PSKReporter checkbox plus optional Antenna and Rig fields",
            ),
            UiFeature::DeepSnrOhfd => FeatureSupport::Supported(
                "Dedicated Deep-SNR (OHFD) tab with zoomed slow waterfall (0.78 Hz/bin, 1s/2s scroll), OHFD30/60/120 TX controls, heard table, IQ dump, Setup shortcut, and D waterfall overlay",
            ),
            UiFeature::IgateFanout => FeatureSupport::Supported(
                "Setup opt-in APRS-IS iGate, SondeHub Amateur & PSKReporter OHFD toggles + host/port, env-only passcode status badge, and live counters in Setup & Deep-SNR tab",
            ),
            UiFeature::PerBandTxGain => FeatureSupport::Supported(
                "Setup and Step 4 Digital TX Gain sliders save the gain for the active band; the saved gain is applied automatically on band change",
            ),
            UiFeature::OhfdTxDriveAndPower => FeatureSupport::Supported(
                "Deep-SNR tab OHFD Drive slider (0 to -30 dB) with Est. out readout and Payload Pwr dropdown (Auto / N/A / 28 table steps)",
            ),
            UiFeature::OhfdTxAbort => FeatureSupport::Supported(
                "Deep-SNR tab TX ACTIVE badge and red Stop TX button while an OHFD beacon is on air",
            ),
            UiFeature::RigNominalPower => FeatureSupport::Supported(
                "Setup Step 1 Rig Max / Nominal Power (dBm with watts readout and 5/10/25/50/100 W quick picks)",
            ),
            UiFeature::AudioHealthWatchdog => FeatureSupport::Supported(
                "Top bar RX AUDIO STALLED / RX SILENT / TX AUDIO ERROR pills + chat/notice alerts",
            ),
            UiFeature::MlTrainingTelemetry => FeatureSupport::Supported(
                "Setup opt-in ML training telemetry + separate RX audio clips checkbox, configurable endpoint URL, Preview Bundle & Upload Now buttons, and live upload counters",
            ),
            UiFeature::MlAcmMode => FeatureSupport::Supported(
                "Setup Step 1 ACM Policy selector (Classic / ML Shadow / ML Active GBDT) with live push and model version readout",
            ),
            UiFeature::MlBusyMode => FeatureSupport::Supported(
                "Setup Step 1 Channel-BUSY Policy selector (Classic / ML Shadow / ML Active GBDT) with live push and model version readout",
            ),
            UiFeature::BandAdvisor => FeatureSupport::Supported(
                "Band Advisor tab (target callsign/grid/preset query, ranked open % / expected SNR / recommended Wide-Narrow-OHFD gear, live spot fusion, optional NOAA SWPC solar fetch, and tune-only QSY buttons)",
            ),
            UiFeature::OhfdBandHopping => FeatureSupport::Supported(
                "Deep-SNR tab Band Hopping bar (Round-Robin / Coordinated UTC with solar periods / ML Smart Hop, configurable dwell & settle, per-band RX/TX matrix, sticky-on-activity, and manual-QSY auto-stop)",
            ),
            UiFeature::HudUtcClock => FeatureSupport::Supported(
                "Top HUD right-aligned live UTC clock pill (HH:MM:SS UTC at 1 Hz on hardware GPUs, HH:MM UTC on software CPU renderers, with UTC + local hover tooltip)",
            ),
            UiFeature::OhfdTxHistory => FeatureSupport::Supported(
                "Deep-SNR tab Transmissions Sent table beside Heard / Decodes (side-by-side >= 720 px, stacked below) with full OHFD TX lifecycle and Clear button",
            ),
            UiFeature::PotaFastQso => FeatureSupport::Supported(
                "Rapid QSO tab Field/POTA/SOTA strip (Activator/Hunter, My Ref, Auto/manual narrow gear, Quick-ACK + Chase RV3 status pill, 4-slot pileup queue, EXCH/RR73/TU+Next macros, X/10 activation badge, Auto-ADIF with Undo, and 1-button OHFD30 Schema 5 self-spot)",
            ),
        }
    }
}

impl OhfGuiApp {
    fn show_band_advisor_tab(&mut self, ui: &mut egui::Ui) {
        let mut run_query: Option<String> = None;
        let mut refresh_solar = false;
        let mut apply_manual_solar: Option<(f32, f32)> = None;
        let mut tune_preset: Option<(f64, CallingMode)> = None;

        let (my_grid, solar, solar_fetching, solar_err, report, adv_err, is_conn, tx_active) = {
            let st = self.ctrl.state.lock().unwrap();
            (
                st.config.grid.clone(),
                st.solar_indices.clone(),
                st.solar_fetching,
                st.solar_last_error.clone(),
                st.band_advisor_report.clone(),
                st.band_advisor_error.clone(),
                matches!(st.conn_state, ConnectionState::Connected { .. }),
                st.is_tx_active(),
            )
        };

        // Keep manual SFI/Kp inputs in sync whenever live NOAA (or /solar) updates arrive.
        if solar.updated_utc.is_some() && solar.updated_utc != self.advisor_last_solar_sync {
            self.advisor_sfi_input = format!("{:.0}", solar.sfi);
            self.advisor_kp_input = format!("{:.1}", solar.kp);
            self.advisor_last_solar_sync = solar.updated_utc;
            self.advisor_solar_err = None;
            if report.is_some() {
                run_query = Some(self.advisor_query.clone());
            }
        }

        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new("Best-Band & Propagation Advisor")
                    .strong()
                    .size(15.0)
                    .color(Color32::from_rgb(130, 210, 255)),
            );
            ui.label(
                RichText::new(format!(
                    "model {} · strictly advisory (never auto-keys)",
                    ohf_app::PROP_MODEL_VERSION
                ))
                .size(11.0)
                .color(Color32::from_rgb(155, 170, 185)),
            );
        });
        ui.add_space(4.0);

        // Target query bar
        ui.horizontal_wrapped(|ui| {
            ui.label("Target (Callsign or Grid):");
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.advisor_query)
                    .desired_width(170.0)
                    .hint_text("e.g. W7AW, EM12, CN85"),
            );
            if (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                || ui.button("Advise").clicked()
            {
                run_query = Some(self.advisor_query.clone());
            }
            ui.separator();
            for (lbl, preset) in [
                ("Local / NVIS", "local"),
                ("Regional (~900 km)", "regional"),
                ("DX (~4500 km)", "dx"),
            ] {
                if ui.small_button(lbl).clicked() {
                    self.advisor_query = preset.to_owned();
                    run_query = Some(preset.to_owned());
                }
            }
        });

        // Solar indices strip (offline-first + optional NOAA SWPC refresh + manual override)
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!(
                    "Solar: SFI {:.0} · Kp {:.1} · A {} [{}]",
                    solar.sfi,
                    solar.kp,
                    solar.a_index,
                    solar.source.label()
                ))
                .monospace()
                .size(11.5)
                .color(Color32::from_rgb(235, 205, 115)),
            );
            let btn_lbl = if solar_fetching {
                "Fetching NOAA..."
            } else {
                "Refresh NOAA Solar"
            };
            if ui
                .add_enabled(!solar_fetching, egui::Button::new(btn_lbl).small())
                .clicked()
            {
                refresh_solar = true;
            }
            ui.separator();
            ui.label(RichText::new("Manual SFI:").size(11.0));
            ui.add(egui::TextEdit::singleline(&mut self.advisor_sfi_input).desired_width(42.0));
            ui.label(RichText::new("Kp:").size(11.0));
            ui.add(egui::TextEdit::singleline(&mut self.advisor_kp_input).desired_width(34.0));
            if ui.small_button("Apply").clicked() {
                match (
                    self.advisor_sfi_input.trim().parse::<f32>(),
                    self.advisor_kp_input.trim().parse::<f32>(),
                ) {
                    (Ok(s), Ok(k)) => {
                        self.advisor_solar_err = None;
                        apply_manual_solar = Some((s, k));
                    }
                    _ => {
                        self.advisor_solar_err =
                            Some("Enter numeric SFI (60..300) and Kp (0..9).".into());
                    }
                }
            }
        });

        if my_grid.trim().is_empty() {
            ui.colored_label(
                Color32::from_rgb(255, 195, 90),
                "Tip: Set your station Maidenhead Grid in Setup (Step 1) to enable Band Advisor predictions.",
            );
        }
        if let Some(ref err) = self.advisor_solar_err {
            ui.colored_label(Color32::from_rgb(255, 120, 120), err);
        }
        if let Some(err) = solar_err {
            ui.colored_label(
                Color32::from_rgb(245, 165, 95),
                format!("Solar fetch note: {err}"),
            );
        }
        if let Some(err) = adv_err {
            ui.colored_label(Color32::from_rgb(255, 120, 120), err);
        }

        ui.separator();

        if let Some(rep) = report {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!(
                        "{} -> {}  ({:.0} km, {:.0} deg)  ·  Profile: {}  ·  SFI {:.0} Kp {:.1}  ·  UTC {}",
                        rep.my_grid,
                        rep.target.label,
                        rep.target.distance_km,
                        rep.target.bearing_deg,
                        rep.profile_id,
                        rep.solar.sfi,
                        rep.solar.kp,
                        rep.generated_utc.format("%H:%M:%S")
                    ))
                    .monospace()
                    .size(11.5)
                    .color(Color32::from_rgb(175, 220, 200)),
                );
            });
            ui.add_space(4.0);

            egui::ScrollArea::both()
                .id_salt("band_advisor_table_scroll")
                .show(ui, |ui| {
                    egui::Grid::new("band_advisor_grid")
                        .striped(true)
                        .spacing([12.0, 6.0])
                        .show(ui, |ui| {
                            for hdr in [
                                "Band",
                                "Calling MHz",
                                "Open %",
                                "Exp SNR",
                                "Recommended Mode",
                                "Evidence",
                                "Rationale",
                                "Tune",
                            ] {
                                ui.label(RichText::new(hdr).strong());
                            }
                            ui.end_row();

                            for b in &rep.bands {
                                let open_pct = (b.open_prob * 100.0).round();
                                let open_col = if open_pct >= 70.0 {
                                    Color32::from_rgb(100, 230, 130)
                                } else if open_pct >= 35.0 {
                                    Color32::from_rgb(245, 210, 95)
                                } else {
                                    Color32::from_rgb(170, 140, 140)
                                };
                                ui.label(RichText::new(&b.band).strong().monospace());
                                ui.label(
                                    RichText::new(format!("{:.4}", b.dial_hz / 1e6)).monospace(),
                                );
                                ui.label(
                                    RichText::new(format!("{open_pct:>3.0}%"))
                                        .monospace()
                                        .strong()
                                        .color(open_col),
                                );
                                ui.label(
                                    RichText::new(format!("{:+.1} dB", b.expected_snr_db))
                                        .monospace(),
                                );
                                ui.label(RichText::new(&b.rec_mode_gear).monospace());
                                let ev_col = match b.evidence {
                                    ohf_app::BandEvidence::LiveTarget { .. } => {
                                        Color32::from_rgb(110, 240, 150)
                                    }
                                    ohf_app::BandEvidence::LiveCorridor { .. } => {
                                        Color32::from_rgb(130, 215, 255)
                                    }
                                    ohf_app::BandEvidence::BandActive { .. } => {
                                        Color32::from_rgb(235, 205, 115)
                                    }
                                    ohf_app::BandEvidence::PhysicsMl => {
                                        Color32::from_rgb(160, 175, 190)
                                    }
                                };
                                ui.label(
                                    RichText::new(b.evidence.badge())
                                        .size(11.0)
                                        .color(ev_col),
                                );
                                ui.label(RichText::new(&b.rationale).size(11.0));
                                let tune_enabled = is_conn && !tx_active;
                                let tune_tip = if tx_active {
                                    "Disabled while transmitting or calibrating TX"
                                } else {
                                    "CAT QSY to this band's authorized calling frequency (also syncs Wide/Narrow when Auto-narrow on preset is enabled; never transmits)"
                                };
                                if ui
                                    .add_enabled(tune_enabled, egui::Button::new("Tune").small())
                                    .on_hover_text(tune_tip)
                                    .clicked()
                                {
                                    tune_preset = Some((b.dial_hz, b.calling_mode));
                                }
                                ui.end_row();
                            }
                        });
                });
        } else {
            ui.label(
                RichText::new(
                    "Enter a callsign (heard with grid), a 4/6-char Maidenhead grid, or click Local / Regional / DX to rank bands authorized by your active regional bandplan profile.",
                )
                .color(Color32::from_rgb(165, 180, 195)),
            );
        }

        if refresh_solar {
            self.ctrl.refresh_solar_indices();
        }
        if let Some((sfi, kp)) = apply_manual_solar {
            match self.ctrl.set_solar_indices_manual(sfi, kp) {
                Ok(idx) => {
                    self.advisor_solar_err = None;
                    self.advisor_last_solar_sync = idx.updated_utc;
                    if run_query.is_none()
                        && self.ctrl.state.lock().unwrap().band_advisor_report.is_some()
                    {
                        run_query = Some(self.advisor_query.clone());
                    }
                }
                Err(e) => {
                    self.advisor_solar_err = Some(e);
                }
            }
        }
        if let Some(q) = run_query {
            let _ = self.ctrl.run_band_advisor(&q);
        }
        if let Some((dial_hz, mode)) = tune_preset {
            self.ctrl.select_calling_preset(dial_hz, mode);
        }
    }
}

/// Step Digital TX Gain in exact 0.01 increments clamped to `[0.05, 1.00]`.
fn step_tx_gain(cur: f32, steps: i32) -> f32 {
    let cents = ((cur * 100.0).round() as i32 + steps).clamp(5, 100);
    cents as f32 / 100.0
}

/// Digital TX Gain slider that retains keyboard focus after mouse adjustment so
/// Left/Right arrows (native `egui::Slider` step) and mouse scroll wheel (up/down)
/// make exact `0.01` fine adjustments without scrolling the enclosing Setup view.
/// Returns `(response, changed, force_immediate_send)`.
fn tx_gain_slider(ui: &mut egui::Ui, gain: &mut f32) -> (egui::Response, bool, bool) {
    let resp = ui
        .add(egui::Slider::new(gain, 0.05..=1.00).step_by(0.01))
        .on_hover_text("Drag, or use Left/Right arrows or mouse wheel for 0.01 fine steps");

    // Keep keyboard focus on the slider after clicking or dragging it with the mouse.
    if resp.dragged() || resp.drag_stopped() || resp.clicked() {
        resp.request_focus();
    }

    let mut changed = resp.changed();
    // Keyboard arrow steps and drag releases should send immediately; continuous drags throttle.
    let mut force = changed && !resp.dragged();

    // Mouse scroll wheel (up/down) steps by exact +/-0.01 per detent while hovered or focused,
    // consuming vertical scroll so the Setup ScrollArea does not jump while tuning ALC.
    if resp.hovered() || resp.has_focus() {
        let mut wheel_steps: i32 = 0;
        ui.input_mut(|i| {
            i.events.retain(|ev| {
                if let egui::Event::MouseWheel { delta, .. } = ev {
                    if delta.y > 0.0 {
                        wheel_steps += 1;
                        return false;
                    } else if delta.y < 0.0 {
                        wheel_steps -= 1;
                        return false;
                    }
                }
                true
            });
            if wheel_steps != 0 {
                i.smooth_scroll_delta.y = 0.0;
            }
        });
        if wheel_steps != 0 {
            let next = step_tx_gain(*gain, wheel_steps);
            if (next - *gain).abs() > 1e-6 {
                *gain = next;
                changed = true;
                force = true;
            }
            resp.request_focus();
        }
    }

    (resp, changed, force)
}

/// `45s`, or `2m 05s` once it passes a minute.
fn fmt_elapsed(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s < 60 {
        format!("{s}s")
    } else {
        format!("{}m {:02}s", s / 60, s % 60)
    }
}

/// Label and color for a row in the Pending TX list. A waiting item with no expiry says so.
fn pending_state_style(item: &ohf_proto::TxQueueItem) -> (String, Color32) {
    if item.state == "waiting" && item.expires_in_sec.is_none() {
        let txt = if item.reason == "TX Hold" {
            "⏸ Held by TX Hold (no expiry)"
        } else {
            "⏸ Waiting for clear channel (no expiry)"
        };
        return (txt.into(), Color32::from_rgb(255, 200, 90));
    }
    tx_state_style(&item.state, &item.reason)
}

/// Trailing text for a Pending TX row: the expiry countdown when one is set, else the time waited so far.
fn pending_wait_note(item: &ohf_proto::TxQueueItem) -> String {
    match (item.expires_in_sec, item.state.as_str()) {
        (Some(left), _) => format!("  expires in {left:.0}s"),
        (None, "waiting") => format!("  waited {}", fmt_elapsed(item.held_sec)),
        _ => String::new(),
    }
}

/// Cap the Pending TX / Sent scroll areas proportionally on compact windows so expanding
/// the TX queue drawer never starves the Chat & Files / Rapid QSO columns above it.
fn txq_scroll_max_height(avail_h: f32) -> f32 {
    (avail_h * 0.28).clamp(48.0, 140.0)
}

/// Label and color for a TX item state.
fn tx_state_style(state: &str, reason: &str) -> (String, Color32) {
    match state {
        "queued" => ("⏳ Queued".into(), Color32::from_rgb(170, 185, 205)),
        "waiting" => (
            if reason == "TX Hold" { "⏸ Waiting (TX Hold)".into() } else { "⏸ Waiting (channel busy)".into() },
            Color32::from_rgb(255, 200, 90),
        ),
        "sending" => ("📡 Sending".into(), Color32::from_rgb(255, 120, 90)),
        "sent" => ("✔ Sent".into(), Color32::from_rgb(110, 230, 150)),
        "expired" => ("⌛ Expired".into(), Color32::from_rgb(255, 140, 80)),
        "canceled" => ("✖ Canceled".into(), Color32::from_rgb(190, 190, 200)),
        "failed" => ("⚠ Failed".into(), Color32::from_rgb(255, 100, 100)),
        other => (other.to_string(), Color32::GRAY),
    }
}
