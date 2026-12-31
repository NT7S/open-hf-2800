//! Interactive TUI application state and keyboard event handling (`ohf-tui`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ohf_app::{
    AppController, ClientConfig, DaemonMode, DiagnosticReportInput, PttKind, QsoLogEntry,
    ReportKind, UpdateState,
};

use crate::commands::{execute_input_line, export_diagnostics_unlocked, CommandOutcome};

/// How long a "press again to confirm" prompt stays armed.
pub const CONFIRM_WINDOW: Duration = Duration::from_secs(3);

/// Narrowband + wide carrier slot presets cycled by hotkey `s` on Tab 2.
pub const SLOT_PRESETS_HZ: [f32; 5] = [600.0, 1150.0, 1500.0, 1700.0, 2250.0];

/// Top-level operator tabs in `ohf-tui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiTab {
    ChatFiles = 0,
    RapidQso = 1,
    Roundtable = 2,
    QueueLogs = 3,
    Setup = 4,
    Help = 5,
    DeepSnr = 6,
}

impl TuiTab {
    pub const ALL: [Self; 7] = [
        Self::ChatFiles,
        Self::RapidQso,
        Self::Roundtable,
        Self::QueueLogs,
        Self::Setup,
        Self::Help,
        Self::DeepSnr,
    ];

    pub const fn title(self) -> &'static str {
        match self {
            Self::ChatFiles => "1:Chat",
            Self::RapidQso => "2:Rapid QSO",
            Self::Roundtable => "3:Roundtable",
            Self::QueueLogs => "4:Queue",
            Self::Setup => "5:Setup",
            Self::Help => "6:Help",
            Self::DeepSnr => "7:OHFD",
        }
    }

    pub const fn from_index(idx: usize) -> Self {
        match idx % 7 {
            0 => Self::ChatFiles,
            1 => Self::RapidQso,
            2 => Self::Roundtable,
            3 => Self::QueueLogs,
            4 => Self::Setup,
            5 => Self::Help,
            _ => Self::DeepSnr,
        }
    }

    pub const fn next(self) -> Self {
        Self::from_index((self as usize) + 1)
    }

    pub const fn prev(self) -> Self {
        Self::from_index((self as usize + 6) % 7)
    }
}

/// Active keyboard input mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    /// Tab hotkeys and navigation active.
    Normal,
    /// Typing chat text or `/slash` commands in the bottom input line.
    Command,
    /// Editing the selected field in Tab 5 (`Setup & Rig`).
    SetupEdit,
}

/// Editable fields exposed on Tab 5 (`Setup & Rig`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupField {
    Callsign,
    Grid,
    PskReporterEnabled,
    PskReporterAntenna,
    PskReporterRig,
    PwrDbm,
    DaemonMode,
    RemoteHost,
    RemoteApiPort,
    RemoteTelemetryPort,
    AudioIn,
    AudioOut,
    TxGain,
    PttKind,
    RigPath,
    KenwoodPttMode,
    KenwoodRtsHigh,
    BusySensitivity,
    BusyOffsetDb,
    TxExpireSec,
    InitialGear,
    MaxGear,
    NarrowOnly,
    BandplanProfile,
    EnforceBandplan,
    NarrowSlotsEnabled,
    CwIdEnabled,
    DefaultTalkgroups,
    QsyAutoSameBand,
    QsyAutoBands,
    OhfdEnabled,
    OhfdCenterHz,
    AprsIgateEnabled,
    AprsHost,
    AprsPort,
    SondeHubEnabled,
    PskReporterOhfdEnabled,
    OhfdDirectoryEnabled,
    OhfdDirectoryNoSpots,
    OhfdDirectoryWebUrl,
    MlTelemetryEnabled,
    MlTelemetryIncludeAudio,
    MlTelemetryUrl,
    AcmMode,
    BusyMlMode,
    WinlinkEnabled,
    WinlinkCtrlPort,
    WinlinkDataPort,
    KissEnabled,
    KissPort,
    RxDir,
}

impl SetupField {
    pub const ALL: &'static [Self] = &[
        Self::Callsign,
        Self::Grid,
        Self::PskReporterEnabled,
        Self::PskReporterAntenna,
        Self::PskReporterRig,
        Self::PwrDbm,
        Self::DaemonMode,
        Self::RemoteHost,
        Self::RemoteApiPort,
        Self::RemoteTelemetryPort,
        Self::AudioIn,
        Self::AudioOut,
        Self::TxGain,
        Self::PttKind,
        Self::RigPath,
        Self::KenwoodPttMode,
        Self::KenwoodRtsHigh,
        Self::BusySensitivity,
        Self::BusyOffsetDb,
        Self::TxExpireSec,
        Self::InitialGear,
        Self::MaxGear,
        Self::NarrowOnly,
        Self::BandplanProfile,
        Self::EnforceBandplan,
        Self::NarrowSlotsEnabled,
        Self::CwIdEnabled,
        Self::DefaultTalkgroups,
        Self::QsyAutoSameBand,
        Self::QsyAutoBands,
        Self::OhfdEnabled,
        Self::OhfdCenterHz,
        Self::AprsIgateEnabled,
        Self::AprsHost,
        Self::AprsPort,
        Self::SondeHubEnabled,
        Self::PskReporterOhfdEnabled,
        Self::OhfdDirectoryEnabled,
        Self::OhfdDirectoryNoSpots,
        Self::OhfdDirectoryWebUrl,
        Self::MlTelemetryEnabled,
        Self::MlTelemetryIncludeAudio,
        Self::MlTelemetryUrl,
        Self::AcmMode,
        Self::BusyMlMode,
        Self::WinlinkEnabled,
        Self::WinlinkCtrlPort,
        Self::WinlinkDataPort,
        Self::KissEnabled,
        Self::KissPort,
        Self::RxDir,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Callsign => "Callsign",
            Self::Grid => "Maidenhead Grid",
            Self::PskReporterEnabled => "PSKReporter Spotting (Enter=toggle)",
            Self::PskReporterAntenna => "PSKReporter Antenna (optional)",
            Self::PskReporterRig => "PSKReporter Rig (optional)",
            Self::PwrDbm => "TX Power (dBm)",
            Self::DaemonMode => "Daemon Mode (Enter=toggle)",
            Self::RemoteHost => "Remote Daemon Host",
            Self::RemoteApiPort => "Remote API Port",
            Self::RemoteTelemetryPort => "Remote Telemetry Port",
            Self::AudioIn => "Audio Input Device",
            Self::AudioOut => "Audio Output Device",
            Self::TxGain => "Digital TX Gain (0.05..1.00)",
            Self::PttKind => "PTT / CAT Driver (Enter=cycle)",
            Self::RigPath => "CAT / Serial Port / Rig Path",
            Self::KenwoodPttMode => "Kenwood PTT Method (Enter=cycle)",
            Self::KenwoodRtsHigh => "Kenwood CAT RTS High (TS-590S/SG, Enter=toggle)",
            Self::BusySensitivity => "BUSY Sensitivity (Enter=toggle)",
            Self::BusyOffsetDb => "BUSY Offset (dB)",
            Self::TxExpireSec => "Pending TX Expire (s, blank=off)",
            Self::InitialGear => "Initial Gear (Enter=cycle)",
            Self::MaxGear => "Max Gear (Enter=cycle)",
            Self::NarrowOnly => "Narrow 500 Hz Only (Enter=toggle)",
            Self::BandplanProfile => "Bandplan Profile (Enter=cycle)",
            Self::EnforceBandplan => "Enforce Bandplan Strict (Enter=toggle)",
            Self::NarrowSlotsEnabled => "Decode 4 Narrow Slots (Enter=toggle)",
            Self::CwIdEnabled => "CW ID Enabled (Enter=toggle)",
            Self::DefaultTalkgroups => "Auto-Join Talkgroups (#GRP, ...)",
            Self::QsyAutoSameBand => "QSY Auto-Accept Same-Band (Enter=toggle)",
            Self::QsyAutoBands => "QSY Auto-Bands Whitelist (e.g. 40m, 20m)",
            Self::OhfdEnabled => "Deep-SNR OHFD30/60/120 (Enter=toggle)",
            Self::OhfdCenterHz => "OHFD Sub-band Center Hz (default 2600)",
            Self::AprsIgateEnabled => "APRS-IS iGate (Enter=toggle, env passcode)",
            Self::AprsHost => "APRS-IS Host",
            Self::AprsPort => "APRS-IS Port",
            Self::SondeHubEnabled => "SondeHub Amateur Upload (Enter=toggle)",
            Self::PskReporterOhfdEnabled => "PSKReporter OHFD Spots (Enter=toggle)",
            Self::OhfdDirectoryEnabled => {
                "OHFD Directory ohfd.org (Enter=toggle, Narrow freqs only)"
            }
            Self::OhfdDirectoryNoSpots => "OHFD Directory Heartbeats Only (Enter=toggle)",
            Self::OhfdDirectoryWebUrl => "OHFD Directory Station URL (optional https://)",
            Self::MlTelemetryEnabled => "ML Training Telemetry Upload (Enter=toggle, opt-in)",
            Self::MlTelemetryIncludeAudio => {
                "ML Training RX Audio Clips (Enter=toggle, raw audio can identify stations)"
            }
            Self::MlTelemetryUrl => "ML Training Telemetry Endpoint URL",
            Self::AcmMode => "ACM Policy Mode (Enter=cycle classic/shadow/ml)",
            Self::BusyMlMode => "Channel-BUSY Policy Mode (Enter=cycle classic/shadow/ml)",
            Self::WinlinkEnabled => "Winlink TNC Shim (Enter=toggle)",
            Self::WinlinkCtrlPort => "Winlink Control Port (1024..65534, Data=Ctrl+1)",
            Self::WinlinkDataPort => "Winlink Data Port (1024..65535)",
            Self::KissEnabled => "KISS-over-TCP (Enter=toggle)",
            Self::KissPort => "KISS-over-TCP Port (1024..65535)",
            Self::RxDir => "Received Files Inbox Dir",
        }
    }

    pub fn value_from(self, cfg: &ClientConfig) -> String {
        match self {
            Self::Callsign => cfg.callsign.clone(),
            Self::Grid => cfg.grid.clone(),
            Self::PskReporterEnabled => {
                let warnings = cfg.pskreporter_setup_warnings();
                if warnings.is_empty() {
                    yes_no(cfg.pskreporter_enabled).into()
                } else if warnings.len() == 1 {
                    format!("{} (1 warning — see below)", yes_no(cfg.pskreporter_enabled))
                } else {
                    format!(
                        "{} ({} warnings — see below)",
                        yes_no(cfg.pskreporter_enabled),
                        warnings.len()
                    )
                }
            }
            Self::PskReporterAntenna => {
                let explicit = cfg.pskreporter_antenna.trim();
                if !explicit.is_empty() {
                    explicit.to_owned()
                } else {
                    let eff = cfg.effective_pskreporter_antenna();
                    if eff.is_empty() {
                        "(none)".into()
                    } else {
                        format!("(fallback: {eff})")
                    }
                }
            }
            Self::PskReporterRig => {
                let explicit = cfg.pskreporter_rig.trim();
                if !explicit.is_empty() {
                    explicit.to_owned()
                } else {
                    let eff = cfg.effective_pskreporter_rig();
                    if eff.is_empty() {
                        "(none)".into()
                    } else {
                        format!("(fallback: {eff})")
                    }
                }
            }
            Self::PwrDbm => cfg.pwr_dbm.to_string(),
            Self::DaemonMode => match cfg.daemon_mode {
                DaemonMode::ManagedLocal => "ManagedLocal (supervised)".into(),
                DaemonMode::Remote => "Remote (attach)".into(),
            },
            Self::RemoteHost => cfg.remote_host.clone(),
            Self::RemoteApiPort => cfg.remote_api_port.to_string(),
            Self::RemoteTelemetryPort => cfg.remote_telemetry_port.to_string(),
            Self::AudioIn => {
                if cfg.audio_in.is_empty() {
                    "(system default)".into()
                } else {
                    cfg.audio_in.clone()
                }
            }
            Self::AudioOut => {
                if cfg.audio_out.is_empty() {
                    "(system default)".into()
                } else {
                    cfg.audio_out.clone()
                }
            }
            Self::TxGain => format!("{:.2}", cfg.tx_gain),
            Self::PttKind => cfg.ptt_kind.label_for_winlink_port(cfg.winlink_ctrl_port),
            Self::RigPath => match cfg.ptt_kind {
                PttKind::Rigctld => {
                    if cfg.rigctld_managed {
                        cfg.rigctld_rig_path.clone()
                    } else {
                        format!("{}:{}", cfg.rigctld_host, cfg.rigctld_port)
                    }
                }
                PttKind::Flrig => format!("{}:{}", cfg.flrig_host, cfg.flrig_port),
                PttKind::Civ => cfg.civ_port.clone(),
                PttKind::Kenwood => cfg.kenwood_port.clone(),
                PttKind::Rts | PttKind::Dtr => cfg.serial_port.clone(),
                PttKind::Vox => "(none)".into(),
            },
            Self::KenwoodPttMode => {
                let norm = cfg.kenwood_ptt_mode.trim().to_ascii_lowercase();
                let mode = match norm.as_str() {
                    "cat_data" | "tx1" => "CAT DATA (TX1;/RX;)",
                    "rts" => "Serial RTS",
                    "dtr" => "Serial DTR",
                    "cat" => "CAT (TX;/RX;)",
                    other => other,
                };
                if cfg.ptt_kind == PttKind::Kenwood {
                    mode.to_owned()
                } else {
                    format!("{mode} (Kenwood CAT only)")
                }
            }
            Self::KenwoodRtsHigh => {
                let norm = cfg.kenwood_ptt_mode.trim().to_ascii_lowercase();
                let same_port_rts = norm == "rts"
                    && (cfg.kenwood_ptt_port.trim().is_empty()
                        || cfg.kenwood_ptt_port.trim() == cfg.kenwood_port.trim());
                if cfg.ptt_kind != PttKind::Kenwood {
                    format!("{} (Kenwood CAT only)", yes_no(cfg.kenwood_rts_high))
                } else if same_port_rts {
                    "OFF (same-port RTS PTT)".into()
                } else {
                    yes_no(cfg.kenwood_rts_high).into()
                }
            }
            Self::BusySensitivity => cfg.busy_sensitivity.clone(),
            Self::BusyOffsetDb => format!("{:+.1}", cfg.busy_threshold_offset_db),
            Self::TxExpireSec => cfg
                .effective_tx_expire_sec()
                .map(|s| format!("{s:.0}"))
                .unwrap_or_else(|| "off".into()),
            Self::InitialGear => cfg.initial_gear.clone(),
            Self::MaxGear => cfg.max_gear.clone(),
            Self::NarrowOnly => yes_no(cfg.narrow_only).into(),
            Self::BandplanProfile => cfg.bandplan_profile_id.clone(),
            Self::EnforceBandplan => yes_no(cfg.enforce_bandplan).into(),
            Self::NarrowSlotsEnabled => yes_no(cfg.narrow_slots_enabled).into(),
            Self::CwIdEnabled => yes_no(cfg.cw_id_enabled).into(),
            Self::DefaultTalkgroups => {
                if cfg.default_talkgroups.is_empty() {
                    "(none)".into()
                } else {
                    ohf_app::config::format_default_talkgroups(&cfg.default_talkgroups)
                }
            }
            Self::QsyAutoSameBand => yes_no(cfg.qsy_auto_same_band).into(),
            Self::QsyAutoBands => {
                if cfg.qsy_auto_bands.is_empty() {
                    "(always confirm cross-band)".into()
                } else {
                    ohf_app::config::format_auto_bands(&cfg.qsy_auto_bands)
                }
            }
            Self::OhfdEnabled => yes_no(cfg.ohfd_enabled).into(),
            Self::OhfdCenterHz => format!("{:.0}", cfg.ohfd_center_hz),
            Self::AprsIgateEnabled => yes_no(cfg.aprs_igate_enabled).into(),
            Self::AprsHost => cfg.aprs_host.clone(),
            Self::AprsPort => cfg.aprs_port.to_string(),
            Self::SondeHubEnabled => yes_no(cfg.sondehub_enabled).into(),
            Self::PskReporterOhfdEnabled => yes_no(cfg.pskreporter_ohfd_enabled).into(),
            Self::OhfdDirectoryEnabled => yes_no(cfg.ohfd_directory_enabled).into(),
            Self::OhfdDirectoryNoSpots => yes_no(cfg.ohfd_directory_no_spots).into(),
            Self::OhfdDirectoryWebUrl => cfg.ohfd_directory_web_url.clone(),
            Self::MlTelemetryEnabled => yes_no(cfg.ml_telemetry_enabled).into(),
            Self::MlTelemetryIncludeAudio => yes_no(cfg.ml_telemetry_include_audio).into(),
            Self::MlTelemetryUrl => cfg.ml_telemetry_url.clone(),
            Self::AcmMode => ohf_app::config::normalize_acm_mode(&cfg.acm_mode).to_owned(),
            Self::BusyMlMode => {
                ohf_app::config::normalize_busy_ml_mode(&cfg.busy_ml_mode).to_owned()
            }
            Self::WinlinkEnabled => format!(
                "{} (:{}/:{})",
                yes_no(cfg.winlink_enabled),
                cfg.winlink_ctrl_port,
                cfg.winlink_data_port
            ),
            Self::WinlinkCtrlPort => cfg.winlink_ctrl_port.to_string(),
            Self::WinlinkDataPort => cfg.winlink_data_port.to_string(),
            Self::KissEnabled => format!("{} (:{})", yes_no(cfg.kiss_enabled), cfg.kiss_port),
            Self::KissPort => cfg.kiss_port.to_string(),
            Self::RxDir => cfg.rx_dir.clone(),
        }
    }
}

const fn yes_no(v: bool) -> &'static str {
    if v {
        "ON"
    } else {
        "OFF"
    }
}

const ALL_PTT_KINDS: [PttKind; 7] = [
    PttKind::Vox,
    PttKind::Flrig,
    PttKind::Rigctld,
    PttKind::Civ,
    PttKind::Kenwood,
    PttKind::Rts,
    PttKind::Dtr,
];

const ALL_GEARS: [&str; 9] = ["G0", "N1", "G1", "G2", "G3", "G4", "G5", "G6", "G7"];

/// The daemon-attach settings that CLI flags can override for one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnSettings {
    pub daemon_mode: DaemonMode,
    pub remote_host: String,
    pub remote_api_port: u16,
    pub remote_telemetry_port: u16,
}

/// Which attach settings the operator changed on the Setup tab this session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConnEdits {
    pub daemon_mode: bool,
    pub remote_host: bool,
    pub remote_api_port: bool,
    pub remote_telemetry_port: bool,
}

impl ConnSettings {
    pub fn from_config(cfg: &ClientConfig) -> Self {
        Self {
            daemon_mode: cfg.daemon_mode,
            remote_host: cfg.remote_host.clone(),
            remote_api_port: cfg.remote_api_port,
            remote_telemetry_port: cfg.remote_telemetry_port,
        }
    }

    pub fn write_to(&self, cfg: &mut ClientConfig) {
        cfg.daemon_mode = self.daemon_mode;
        cfg.remote_host = self.remote_host.clone();
        cfg.remote_api_port = self.remote_api_port;
        cfg.remote_telemetry_port = self.remote_telemetry_port;
    }

    /// What to write to disk: values the operator edited in Setup come from `runtime`
    /// (the live session config); everything else keeps the value already `saved`, so a
    /// `--host`/default-remote CLI override never leaks into the shared profile.
    pub fn merge_for_save(runtime: &Self, saved: &Self, edits: ConnEdits) -> Self {
        Self {
            daemon_mode: if edits.daemon_mode { runtime.daemon_mode } else { saved.daemon_mode },
            remote_host: if edits.remote_host {
                runtime.remote_host.clone()
            } else {
                saved.remote_host.clone()
            },
            remote_api_port: if edits.remote_api_port {
                runtime.remote_api_port
            } else {
                saved.remote_api_port
            },
            remote_telemetry_port: if edits.remote_telemetry_port {
                runtime.remote_telemetry_port
            } else {
                saved.remote_telemetry_port
            },
        }
    }
}

/// Top-level `ohf-tui` controller and UI view state.
pub struct TuiApp {
    pub ctrl: Arc<AppController>,
    pub active_tab: TuiTab,
    pub input_mode: InputMode,
    pub show_rf_deck: bool,
    pub input: String,
    pub input_cursor: usize,
    pub history: Vec<String>,
    pub history_idx: Option<usize>,
    pub status_banner: Option<(String, bool)>,
    /// Snapshot of `AppState.last_notice_seq` when `status_banner` was last set; newer async
    /// daemon notices (e.g. a rejected `STREAM_ABORT`) supersede the local banner.
    pub status_banner_notice_seq: u64,
    pub active_slot_idx: usize,
    pub heard_selected: usize,
    pub tx_pending_selected: usize,
    pub setup_selected: usize,
    pub setup_edit_buf: String,
    pub setup_dirty: bool,
    pub chat_scroll_from_bottom: u16,
    pub logs_scroll_from_bottom: u16,
    pub should_quit: bool,
    /// Attach settings as saved in the profile (before CLI overrides).
    pub saved_conn: ConnSettings,
    /// Attach settings the operator changed on the Setup tab this session.
    pub conn_edits: ConnEdits,
    /// A radio-affecting single-key action waiting for its confirming second press.
    pub pending_confirm: Option<(char, Instant)>,
    /// Selected row index in Tab 7 (`OHFD`) heard list (0 = newest).
    pub ohfd_selected: usize,
    /// Selected TX tier index in Tab 7 (`OHFD`): 0=OHFD30, 1=OHFD60, 2=OHFD120.
    pub ohfd_tier_idx: usize,
}

impl TuiApp {
    pub fn new(ctrl: Arc<AppController>, show_rf_deck: bool) -> Self {
        let saved_conn = ConnSettings::from_config(&ctrl.state.lock().unwrap().config);
        Self {
            ctrl,
            active_tab: TuiTab::ChatFiles,
            input_mode: InputMode::Normal,
            show_rf_deck,
            input: String::new(),
            input_cursor: 0,
            history: Vec::new(),
            history_idx: None,
            status_banner: None,
            status_banner_notice_seq: 0,
            active_slot_idx: 2, // 1500 Hz wide center
            heard_selected: 0,
            tx_pending_selected: 0,
            setup_selected: 0,
            setup_edit_buf: String::new(),
            setup_dirty: false,
            chat_scroll_from_bottom: 0,
            logs_scroll_from_bottom: 0,
            should_quit: false,
            saved_conn,
            conn_edits: ConnEdits::default(),
            pending_confirm: None,
            ohfd_selected: 0,
            ohfd_tier_idx: 0,
        }
    }

    pub fn active_slot_hz(&self) -> f32 {
        SLOT_PRESETS_HZ[self.active_slot_idx % SLOT_PRESETS_HZ.len()]
    }

    pub fn set_notice(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status_banner = Some((msg.into(), is_error));
        self.status_banner_notice_seq = self.ctrl.state.lock().unwrap().last_notice_seq;
    }

    /// Process a single terminal keyboard event. Returns `true` if UI should redraw.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        let ctrl_mod = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt_mod = key.modifiers.contains(KeyModifiers::ALT);

        // Any key other than the one being confirmed cancels a pending confirmation.
        if let Some((armed, _)) = self.pending_confirm {
            let same = matches!(key.code, KeyCode::Char(c) if c.to_ascii_lowercase() == armed);
            if !same {
                self.pending_confirm = None;
            }
        }

        // --- Global safety & navigation hotkeys (active in every mode & tab) ---
        if ctrl_mod {
            match key.code {
                KeyCode::Char('q') | KeyCode::Char('c') => {
                    self.should_quit = true;
                    return true;
                }
                KeyCode::Char('a') | KeyCode::Char('x') => {
                    self.ctrl.stop_auto_cq("Operator aborted");
                    self.ctrl.abort_link();
                    self.set_notice("ABORT sent — TX halted and Auto-CQ stopped.", false);
                    return true;
                }
                KeyCode::Char('t') => {
                    let next = {
                        let st = self.ctrl.state.lock().unwrap();
                        !st.link_status.as_ref().map(|ls| ls.tx_hold).unwrap_or(false)
                    };
                    self.ctrl.set_tx_hold(next);
                    self.set_notice(
                        if next {
                            "TX HOLD enabled."
                        } else {
                            "TX HOLD cleared."
                        },
                        false,
                    );
                    return true;
                }
                KeyCode::Char('s') if self.active_tab == TuiTab::Setup => {
                    self.request_save_and_reconnect();
                    return true;
                }
                _ => {}
            }
        }

        if alt_mod {
            if let KeyCode::Char(c @ '1'..='7') = key.code {
                let idx = (c as usize) - ('1' as usize);
                self.active_tab = TuiTab::from_index(idx);
                if self.input_mode == InputMode::SetupEdit {
                    self.input_mode = InputMode::Normal;
                }
                return true;
            }
        }

        match key.code {
            KeyCode::F(1) => {
                self.active_tab = TuiTab::Help;
                self.input_mode = InputMode::Normal;
                return true;
            }
            KeyCode::F(2) => {
                self.show_rf_deck = !self.show_rf_deck;
                return true;
            }
            KeyCode::F(8) => {
                let next = {
                    let st = self.ctrl.state.lock().unwrap();
                    !st.link_status.as_ref().map(|ls| ls.tx_hold).unwrap_or(false)
                };
                self.ctrl.set_tx_hold(next);
                self.set_notice(
                    if next {
                        "TX HOLD enabled."
                    } else {
                        "TX HOLD cleared."
                    },
                    false,
                );
                return true;
            }
            KeyCode::F(9) => {
                if self.ctrl.id_now() {
                    self.set_notice("CW ID TX requested.", false);
                } else {
                    let msg = self
                        .ctrl
                        .state
                        .lock()
                        .unwrap()
                        .last_notice
                        .clone()
                        .unwrap_or_else(|| {
                            "Fast-QSO TX is in progress — wait or run /cancel.".into()
                        });
                    self.set_notice(msg, true);
                }
                return true;
            }
            KeyCode::F(10) => {
                self.ctrl.stop_auto_cq("Operator aborted");
                self.ctrl.abort_link();
                self.set_notice("ABORT sent — TX halted and Auto-CQ stopped.", false);
                return true;
            }
            _ => {}
        }

        match self.input_mode {
            InputMode::Command => self.handle_command_key(key),
            InputMode::SetupEdit => self.handle_setup_edit_key(key),
            InputMode::Normal => self.handle_normal_key(key),
        }
    }

    fn handle_command_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => {
                self.input_mode = InputMode::Normal;
                true
            }
            KeyCode::Enter => {
                let line = std::mem::take(&mut self.input);
                self.input_cursor = 0;
                self.history_idx = None;
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    if self.history.last().map(|s| s.as_str()) != Some(trimmed) {
                        self.history.push(trimmed.to_owned());
                        if self.history.len() > 100 {
                            self.history.remove(0);
                        }
                    }
                    let (outcome, seq_before) = self.run_command(trimmed);
                    match outcome {
                        CommandOutcome::Notice(m) => self.set_command_notice(m, false, seq_before),
                        CommandOutcome::Error(e) => self.set_command_notice(e, true, seq_before),
                        CommandOutcome::SwitchTab(idx) => {
                            self.active_tab = TuiTab::from_index(idx);
                            self.input_mode = InputMode::Normal;
                        }
                        CommandOutcome::Quit => self.should_quit = true,
                        CommandOutcome::Silent => {}
                    }
                }
                if self.active_tab != TuiTab::ChatFiles {
                    self.input_mode = InputMode::Normal;
                }
                true
            }
            KeyCode::Backspace => {
                if self.input_cursor > 0 {
                    let prev = prev_char_boundary(&self.input, self.input_cursor);
                    self.input.drain(prev..self.input_cursor);
                    self.input_cursor = prev;
                }
                true
            }
            KeyCode::Delete => {
                if self.input_cursor < self.input.len() {
                    let next = next_char_boundary(&self.input, self.input_cursor);
                    self.input.drain(self.input_cursor..next);
                }
                true
            }
            KeyCode::Left => {
                self.input_cursor = prev_char_boundary(&self.input, self.input_cursor);
                true
            }
            KeyCode::Right => {
                self.input_cursor = next_char_boundary(&self.input, self.input_cursor);
                true
            }
            KeyCode::Home => {
                self.input_cursor = 0;
                true
            }
            KeyCode::End => {
                self.input_cursor = self.input.len();
                true
            }
            KeyCode::Up => {
                if !self.history.is_empty() {
                    let idx = match self.history_idx {
                        None => self.history.len() - 1,
                        Some(i) => i.saturating_sub(1),
                    };
                    self.history_idx = Some(idx);
                    self.input = self.history[idx].clone();
                    self.input_cursor = self.input.len();
                }
                true
            }
            KeyCode::Down => {
                if let Some(i) = self.history_idx {
                    if i + 1 < self.history.len() {
                        self.history_idx = Some(i + 1);
                        self.input = self.history[i + 1].clone();
                    } else {
                        self.history_idx = None;
                        self.input.clear();
                    }
                    self.input_cursor = self.input.len();
                }
                true
            }
            // Unbound Ctrl/Alt chords (Ctrl+W, Ctrl+U, ...) must not type their bare letter.
            KeyCode::Char(_)
                if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                false
            }
            KeyCode::Char(ch) => {
                self.input.insert(self.input_cursor, ch);
                self.input_cursor += ch.len_utf8();
                true
            }
            _ => false,
        }
    }

    fn handle_setup_edit_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => {
                self.setup_edit_buf.clear();
                self.input_mode = InputMode::Normal;
                true
            }
            KeyCode::Enter => {
                let field = SetupField::ALL[self.setup_selected % SetupField::ALL.len()];
                let val = std::mem::take(&mut self.setup_edit_buf);
                self.input_mode = InputMode::Normal;
                self.apply_setup_text_edit(field, &val);
                true
            }
            KeyCode::Backspace => {
                self.setup_edit_buf.pop();
                true
            }
            KeyCode::Char(_)
                if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                false
            }
            KeyCode::Char(ch) => {
                self.setup_edit_buf.push(ch);
                true
            }
            _ => false,
        }
    }

    fn handle_normal_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Char('1') => {
                self.active_tab = TuiTab::ChatFiles;
                return true;
            }
            KeyCode::Char('2') => {
                self.active_tab = TuiTab::RapidQso;
                return true;
            }
            KeyCode::Char('3') => {
                self.active_tab = TuiTab::Roundtable;
                return true;
            }
            KeyCode::Char('4') => {
                self.active_tab = TuiTab::QueueLogs;
                return true;
            }
            KeyCode::Char('5') => {
                self.active_tab = TuiTab::Setup;
                return true;
            }
            KeyCode::Char('6') | KeyCode::Char('?') => {
                self.active_tab = TuiTab::Help;
                return true;
            }
            KeyCode::Char('7') => {
                self.active_tab = TuiTab::DeepSnr;
                return true;
            }
            KeyCode::Tab => {
                self.active_tab = self.active_tab.next();
                return true;
            }
            KeyCode::BackTab => {
                self.active_tab = self.active_tab.prev();
                return true;
            }
            KeyCode::Char('/') => {
                self.input = "/".into();
                self.input_cursor = 1;
                self.input_mode = InputMode::Command;
                return true;
            }
            KeyCode::Char(':') => {
                self.input.clear();
                self.input_cursor = 0;
                self.input_mode = InputMode::Command;
                return true;
            }
            KeyCode::Char('i') => {
                self.input_mode = InputMode::Command;
                return true;
            }
            KeyCode::Char('q') => {
                self.should_quit = true;
                return true;
            }
            _ => {}
        }

        // --- Tab-specific normal-mode actions ---
        match self.active_tab {
            TuiTab::ChatFiles => match key.code {
                KeyCode::Enter => {
                    self.input_mode = InputMode::Command;
                    true
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.chat_scroll_from_bottom = self.chat_scroll_from_bottom.saturating_add(1);
                    true
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.chat_scroll_from_bottom = self.chat_scroll_from_bottom.saturating_sub(1);
                    true
                }
                KeyCode::PageUp => {
                    self.chat_scroll_from_bottom = self.chat_scroll_from_bottom.saturating_add(8);
                    true
                }
                KeyCode::PageDown => {
                    self.chat_scroll_from_bottom = self.chat_scroll_from_bottom.saturating_sub(8);
                    true
                }
                KeyCode::End => {
                    self.chat_scroll_from_bottom = 0;
                    true
                }
                _ => false,
            },
            TuiTab::RapidQso => self.handle_rapid_qso_key(key),
            TuiTab::QueueLogs => self.handle_queue_logs_key(key),
            TuiTab::Setup => self.handle_setup_key(key),
            TuiTab::DeepSnr => self.handle_deep_snr_key(key),
            TuiTab::Help | TuiTab::Roundtable => false,
        }
    }

    fn handle_deep_snr_key(&mut self, key: KeyEvent) -> bool {
        const TIERS: [&str; 3] = ["OHFD30", "OHFD60", "OHFD120"];
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.ohfd_selected = self.ohfd_selected.saturating_sub(1);
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let len = self.ctrl.state.lock().unwrap().ohfd_rx_log.len();
                if len > 0 {
                    self.ohfd_selected = (self.ohfd_selected + 1).min(len - 1);
                }
                true
            }
            KeyCode::Char('t') => {
                self.ohfd_tier_idx = (self.ohfd_tier_idx + 1) % TIERS.len();
                let t = TIERS[self.ohfd_tier_idx];
                self.set_notice(format!("OHFD TX tier set to {t}."), false);
                true
            }
            KeyCode::Char('v') => {
                let next = {
                    let mut st = self.ctrl.state.lock().unwrap();
                    let next = if st.ohfd_waterfall.slow_factor == 1 { 2 } else { 1 };
                    st.ohfd_waterfall.set_slow_factor(next);
                    next
                };
                self.set_notice(format!("OHFD waterfall scroll set to {next} s/row."), false);
                true
            }
            KeyCode::Char('e') => {
                let next = {
                    let st = self.ctrl.state.lock().unwrap();
                    !st.link_status
                        .as_ref()
                        .and_then(|ls| ls.ohfd_enabled)
                        .unwrap_or(st.config.ohfd_enabled)
                };
                self.ctrl.set_ohfd_config_live(Some(next), None, None);
                self.set_notice(
                    format!("OHFD background RX {}.", if next { "enabled" } else { "disabled" }),
                    false,
                );
                true
            }
            KeyCode::Char('b') => {
                let tier = TIERS[self.ohfd_tier_idx % TIERS.len()];
                if self.confirm_or_arm(
                    'b',
                    &format!("Press b again within 3 s to transmit {tier} beacon."),
                ) {
                    let seq_before = self.ctrl.state.lock().unwrap().last_notice_seq;
                    self.ctrl.send_ohfd_beacon(tier, None);
                    self.set_command_notice(
                        format!("Queued {tier} beacon transmission..."),
                        false,
                        seq_before,
                    );
                }
                true
            }
            KeyCode::Char('r') => {
                let rep_active = self.ctrl.state.lock().unwrap().ohfd_repeat.active;
                if rep_active {
                    let seq_before = self.ctrl.state.lock().unwrap().last_notice_seq;
                    self.ctrl.stop_ohfd_repeat("Stopped by operator", false);
                    self.set_command_notice(
                        "Stopped OHFD repeat sequence.".to_owned(),
                        false,
                        seq_before,
                    );
                } else {
                    let tier = TIERS[self.ohfd_tier_idx % TIERS.len()];
                    if self.confirm_or_arm(
                        'r',
                        &format!("Press r again within 3 s to start repeating {tier} (2m pause, 10 TX)."),
                    ) {
                        let seq_before = self.ctrl.state.lock().unwrap().last_notice_seq;
                        self.ctrl.start_ohfd_repeat(ohf_app::OhfdRepeatConfig {
                            tier_plan: ohf_app::OhfdTierPlan::Single(tier.to_owned()),
                            ..Default::default()
                        });
                        self.set_command_notice(
                            format!("Started repeating {tier} (2m pause, +0..15s jitter, 10 TX)."),
                            false,
                            seq_before,
                        );
                    }
                }
                true
            }
            KeyCode::Char('h') => {
                let (hop_active, mut cfg, seq_before) = {
                    let st = self.ctrl.state.lock().unwrap();
                    (
                        st.ohfd_hop.active,
                        st.config.ohfd_hop.clone(),
                        st.last_notice_seq,
                    )
                };
                if hop_active {
                    self.ctrl.stop_ohfd_hop("Stopped by operator", true);
                    self.set_command_notice(
                        "Stopped OHFD band hopping.".to_owned(),
                        false,
                        seq_before,
                    );
                } else {
                    let tier = TIERS[self.ohfd_tier_idx % TIERS.len()];
                    cfg.tx_tier = tier.to_owned();
                    let label = cfg.mode.label();
                    let dwell_s = ohf_app::format_hop_dwell_label(cfg.dwell_sec);
                    let proceed = if cfg.tx_enabled {
                        self.confirm_or_arm(
                            'h',
                            &format!(
                                "Press h again within 3 s to start TX-enabled OHFD band hopping ({label}, {dwell_s}, {tier})."
                            ),
                        )
                    } else {
                        true
                    };
                    if proceed {
                        let seq_now = self.ctrl.state.lock().unwrap().last_notice_seq;
                        let is_short = cfg.tx_is_short_text;
                        let tx_txt = cfg.tx_text.clone();
                        self.ctrl.start_ohfd_hop(cfg, is_short, tx_txt);
                        self.set_command_notice(
                            format!("Starting OHFD band hopping ({label}, {dwell_s} dwell)..."),
                            false,
                            seq_now,
                        );
                    }
                }
                true
            }
            KeyCode::Char('x') => {
                let seq_before = self.ctrl.state.lock().unwrap().last_notice_seq;
                self.ctrl.abort_ohfd_tx();
                self.set_command_notice(
                    "Requested OHFD TX abort...".to_owned(),
                    false,
                    seq_before,
                );
                true
            }
            KeyCode::Char('-') | KeyCode::Char('+') | KeyCode::Char('=') => {
                let delta: f32 = if matches!(key.code, KeyCode::Char('-')) {
                    1.0 // more backoff = lower drive
                } else {
                    -1.0 // less backoff = higher drive
                };
                let cur = self.ctrl.state.lock().unwrap().config.ohfd_tx_backoff_db_clamped();
                let next = self.ctrl.set_ohfd_tx_backoff_db(cur + delta, true);
                let est = ohf_proto::format_power_watts(
                    self.ctrl.state.lock().unwrap().config.estimated_ohfd_tx_watts(),
                );
                let drive_s = ohf_proto::format_ohfd_drive_db(next);
                self.set_notice(
                    format!("OHFD TX drive set to {drive_s} (est. ~{est})."),
                    false,
                );
                true
            }
            KeyCode::Char('d') => {
                self.ctrl.dump_ohfd_capture();
                self.set_notice("Requested rolling 800 Hz OHFD IQ capture dump...", false);
                true
            }
            KeyCode::Char('c') => {
                self.ctrl.clear_ohfd_rx_log();
                self.ohfd_selected = 0;
                self.set_notice("Cleared OHFD heard list.", false);
                true
            }
            _ => false,
        }
    }

    fn handle_rapid_qso_key(&mut self, key: KeyEvent) -> bool {
        let heard_list: Vec<(String, f32, f32, String)> = {
            let st = self.ctrl.state.lock().unwrap();
            st.heard
                .values()
                .map(|h| (h.callsign.clone(), h.carrier_hz, h.snr_db, h.grid.clone()))
                .collect()
        };
        let count = heard_list.len();
        if count > 0 && self.heard_selected >= count {
            self.heard_selected = count - 1;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.heard_selected = self.heard_selected.saturating_sub(1);
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if count > 0 {
                    self.heard_selected = (self.heard_selected + 1).min(count - 1);
                }
                true
            }
            KeyCode::Enter => {
                if let Some((call, hz, _, _)) = heard_list.get(self.heard_selected) {
                    self.ctrl.connect_peer(call.clone(), None, Some(*hz));
                    self.set_notice(format!("Connecting to {call} ({hz:.0} Hz)..."), false);
                } else {
                    self.set_notice("No heard station selected.", true);
                }
                true
            }
            KeyCode::Char('s') => {
                self.active_slot_idx = (self.active_slot_idx + 1) % SLOT_PRESETS_HZ.len();
                let hz = self.active_slot_hz();
                self.ctrl.state.lock().unwrap().active_slot_hz = hz;
                self.set_notice(format!("Active carrier slot set to {hz:.0} Hz."), false);
                true
            }
            KeyCode::Char('c') => {
                let (outcome, seq_before) = self.run_command("/cq");
                self.show_outcome(outcome, seq_before);
                true
            }
            KeyCode::Char('a') => {
                let active = self.ctrl.state.lock().unwrap().auto_cq.active;
                let cmd = if active { "/autocq stop" } else { "/autocq start" };
                let (outcome, seq_before) = self.run_command(cmd);
                self.show_outcome(outcome, seq_before);
                true
            }
            KeyCode::Char('l') => {
                if let Some((call, slot_hz, snr, grid)) = heard_list.get(self.heard_selected) {
                    let (freq_hz, submode, their_sig, their_sig_info) = {
                        let st = self.ctrl.state.lock().unwrap();
                        let freq = ohf_app::effective_rf_freq_hz(
                            st.link_status.as_ref().and_then(|ls| ls.dial_freq_hz),
                            st.config.manual_freq_hz,
                            *slot_hz,
                        );
                        let is_narrow = st.effective_narrow_only()
                            || st.config.pota_qso.narrow_gear != ohf_app::NarrowQsoGear::Auto
                            || (*slot_hz - ohf_proto::USB_CARRIER_HZ).abs() >= 40.0;
                        let sub = if is_narrow {
                            "OHF500".to_owned()
                        } else {
                            "OHF2800".to_owned()
                        };
                        let (sig, sig_info) = st.heard_fast_qso_sig_for_call(call);
                        (freq, sub, sig, sig_info)
                    };
                    self.ctrl.log_qso(QsoLogEntry {
                        call: call.clone(),
                        utc: Utc::now(),
                        freq_hz,
                        submode,
                        rst_sent: format!("{snr:+.0}"),
                        rst_rcvd: "+00".into(),
                        gridsquare: grid.clone(),
                        comment: "Logged via ohf-tui".into(),
                        sig: their_sig,
                        sig_info: their_sig_info,
                        ..Default::default()
                    });
                    self.set_notice(format!("Logged ADIF QSO with {call}."), false);
                } else {
                    self.set_notice("Select a heard station first or use /log <CALL>.", true);
                }
                true
            }
            KeyCode::Char('C') => {
                self.ctrl.clear_heard();
                self.ctrl.clear_pota_pileup();
                let cleared_active = self.ctrl.clear_active_fast_qso();
                self.heard_selected = 0;
                if cleared_active {
                    self.set_notice(
                        "Cleared heard stations, pileup queue, and active Quick-ACK.",
                        false,
                    );
                } else {
                    self.set_notice(
                        "Cleared heard/pileup; in-flight Fast-QSO kept (run /cancel to abort TX).",
                        true,
                    );
                }
                true
            }
            KeyCode::Char('w') => {
                // Work the first non-dupe pileup station if present, otherwise the selected heard station.
                let target = {
                    let st = self.ctrl.state.lock().unwrap();
                    st.pota_qso
                        .pileup
                        .iter()
                        .find(|p| !p.is_dupe)
                        .or_else(|| st.pota_qso.pileup.front())
                        .map(|p| p.call.clone())
                        .or_else(|| heard_list.get(self.heard_selected).map(|(c, _, _, _)| c.clone()))
                };
                if let Some(call) = target {
                    let (outcome, seq_before) = self.run_command(&format!("/work {call}"));
                    self.show_outcome(outcome, seq_before);
                } else {
                    self.set_notice("No caller in pileup or heard list — use /work <CALL>.", true);
                }
                true
            }
            KeyCode::Char('r') => {
                let target = {
                    let st = self.ctrl.state.lock().unwrap();
                    st.pota_qso
                        .active
                        .as_ref()
                        .map(|a| a.peer_call.clone())
                        .or_else(|| heard_list.get(self.heard_selected).map(|(c, _, _, _)| c.clone()))
                };
                if let Some(call) = target {
                    let (outcome, seq_before) = self.run_command(&format!("/rr73 {call}"));
                    self.show_outcome(outcome, seq_before);
                } else {
                    self.set_notice("No active QSO peer — use /rr73 <CALL>.", true);
                }
                true
            }
            KeyCode::Char('t') => {
                let (outcome, seq_before) = self.run_command("/tunext");
                self.show_outcome(outcome, seq_before);
                true
            }
            KeyCode::Char('x') => {
                let target = {
                    let st = self.ctrl.state.lock().unwrap();
                    heard_list
                        .get(self.heard_selected)
                        .and_then(|(c, _, _, _)| {
                            st.pota_qso
                                .pileup
                                .iter()
                                .find(|p| ohf_app::same_station_callsign(&p.call, c))
                                .map(|p| p.call.clone())
                        })
                        .or_else(|| st.pota_qso.pileup.front().map(|p| p.call.clone()))
                };
                if let Some(call) = target {
                    let (outcome, seq_before) = self.run_command(&format!("/dismiss {call}"));
                    self.show_outcome(outcome, seq_before);
                } else {
                    self.set_notice("Pileup queue is already empty.", false);
                }
                true
            }
            KeyCode::Char('g') => {
                let mut cfg = self.ctrl.state.lock().unwrap().config.pota_qso.clone();
                cfg.narrow_gear = cfg.narrow_gear.next();
                let lbl = cfg.narrow_gear.label();
                self.ctrl.set_pota_qso_config(cfg);
                self.set_notice(format!("Narrow Fast-QSO gear: {lbl}"), false);
                true
            }
            KeyCode::Char('u') => {
                let (outcome, seq_before) = self.run_command("/autolog undo");
                self.show_outcome(outcome, seq_before);
                true
            }
            KeyCode::Char('p') => {
                if self.confirm_or_arm(
                    'p',
                    "Press [p] again within 3s to transmit OHFD30 self-spot (28s)",
                ) {
                    let (outcome, seq_before) = self.run_command("/spot confirm");
                    self.show_outcome(outcome, seq_before);
                }
                true
            }
            _ => false,
        }
    }

    fn handle_queue_logs_key(&mut self, key: KeyEvent) -> bool {
        let pending_seqs: Vec<u16> = {
            let st = self.ctrl.state.lock().unwrap();
            st.link_status
                .as_ref()
                .map(|ls| ls.tx_pending.iter().map(|p| p.seq).collect())
                .unwrap_or_default()
        };
        let count = pending_seqs.len();
        if count > 0 && self.tx_pending_selected >= count {
            self.tx_pending_selected = count - 1;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.tx_pending_selected = self.tx_pending_selected.saturating_sub(1);
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if count > 0 {
                    self.tx_pending_selected = (self.tx_pending_selected + 1).min(count - 1);
                }
                true
            }
            KeyCode::Char('x') => {
                if let Some(&seq) = pending_seqs.get(self.tx_pending_selected) {
                    self.ctrl.cancel_pending_tx(Some(seq), None);
                    self.set_notice(format!("Canceled pending TX seq={seq}."), false);
                } else {
                    self.set_notice("No pending TX selected.", true);
                }
                true
            }
            KeyCode::Char('X') => {
                self.ctrl.cancel_pending_tx(None, None);
                self.set_notice("Canceled all pending TX items.", false);
                true
            }
            KeyCode::Char('b') => {
                if self.ctrl.send_beacon_now() {
                    self.set_notice("Beacon TX requested.", false);
                } else {
                    let msg = self
                        .ctrl
                        .state
                        .lock()
                        .unwrap()
                        .last_notice
                        .clone()
                        .unwrap_or_else(|| {
                            "Fast-QSO TX is in progress — wait or run /cancel.".into()
                        });
                    self.set_notice(msg, true);
                }
                true
            }
            KeyCode::Char('f') => {
                // Quick-cycle active profile's calling band presets via CAT QSY
                let (cur_hz, presets) = {
                    let st = self.ctrl.state.lock().unwrap();
                    let cur = st
                        .link_status
                        .as_ref()
                        .and_then(|ls| ls.dial_freq_hz)
                        .unwrap_or(0.0);
                    let list: Vec<(String, f64, ohf_proto::CallingMode)> = st
                        .active_bandplan()
                        .profile
                        .all_calling_presets()
                        .into_iter()
                        .map(|(_, c)| (c.label.clone(), c.dial_hz as f64, c.mode))
                        .collect();
                    (cur, list)
                };
                if !presets.is_empty() {
                    let next_idx = presets
                        .iter()
                        .position(|(_, hz, _)| (hz - cur_hz).abs() < 500.0)
                        .map(|i| (i + 1) % presets.len())
                        .unwrap_or(0);
                    let (label, hz, mode) = &presets[next_idx];
                    self.ctrl.select_calling_preset(*hz, *mode);
                    let short = ohf_app::calling_preset_short_label(label, *mode);
                    let tag = if mode.is_narrow() {
                        "Narrow+OHFD"
                    } else {
                        "Wide"
                    };
                    self.set_notice(
                        format!("QSY preset {short}: {:.4} MHz [{tag}]", hz / 1e6),
                        false,
                    );
                }
                true
            }
            KeyCode::PageUp => {
                self.logs_scroll_from_bottom = self.logs_scroll_from_bottom.saturating_add(8);
                true
            }
            KeyCode::PageDown => {
                self.logs_scroll_from_bottom = self.logs_scroll_from_bottom.saturating_sub(8);
                true
            }
            KeyCode::End => {
                self.logs_scroll_from_bottom = 0;
                true
            }
            _ => false,
        }
    }

    fn handle_setup_key(&mut self, key: KeyEvent) -> bool {
        let total = SetupField::ALL.len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.setup_selected = self.setup_selected.saturating_sub(1);
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.setup_selected = (self.setup_selected + 1).min(total - 1);
                true
            }
            KeyCode::Enter => {
                let field = SetupField::ALL[self.setup_selected % total];
                self.activate_setup_field(field);
                true
            }
            KeyCode::Char('S') | KeyCode::Char('s') => {
                self.request_save_and_reconnect();
                true
            }
            KeyCode::Char('R') | KeyCode::Char('r') => {
                self.ctrl.refresh_devices();
                self.set_notice("Probing local audio and serial devices...", false);
                true
            }
            KeyCode::Char('T') | KeyCode::Char('t') => {
                if self.confirm_or_arm('t', "Press t again within 3 s to key PTT for 500 ms.") {
                    self.ctrl.ptt_test(500);
                    self.set_notice("PTT test requested (500 ms).", false);
                }
                true
            }
            KeyCode::Char('D') | KeyCode::Char('d') => {
                let input = DiagnosticReportInput {
                    kind: ReportKind::Bug,
                    summary: "Exported from ohf-tui Setup tab".into(),
                    ..DiagnosticReportInput::default()
                };
                match export_diagnostics_unlocked(&self.ctrl, &input) {
                    Ok(bundle) => {
                        let msg = format!(
                            "Diagnostics saved: {} ({} KiB)",
                            bundle.zip_path.display(),
                            bundle.zip_bytes / 1024
                        );
                        self.set_notice(msg, false);
                    }
                    Err(e) => {
                        self.set_notice(format!("Diagnostics export failed: {e}"), true);
                    }
                }
                true
            }
            KeyCode::Char('U') | KeyCode::Char('u') => {
                let avail = {
                    let st = self.ctrl.state.lock().unwrap();
                    match &st.update_state {
                        UpdateState::Available(rel) => Some((**rel).clone()),
                        _ => None,
                    }
                };
                if let Some(rel) = avail {
                    let tag = rel.tag_name.clone();
                    let prompt = format!(
                        "Press u again within 3 s to install {tag} (stops the modem and exits ohf-tui)."
                    );
                    if self.confirm_or_arm('u', &prompt) {
                        self.ctrl.install_available_update(rel);
                        self.set_notice(format!("Downloading & applying {tag}..."), false);
                    }
                } else {
                    self.ctrl.check_for_updates(true);
                    self.set_notice("Checking GitHub Releases for updates...", false);
                }
                true
            }
            _ => false,
        }
    }

    fn activate_setup_field(&mut self, field: SetupField) {
        let mut st = self.ctrl.state.lock().unwrap();
        match field {
            SetupField::PskReporterEnabled => {
                st.config.pskreporter_enabled = !st.config.pskreporter_enabled;
                self.setup_dirty = true;
            }
            SetupField::DaemonMode => {
                st.config.daemon_mode = match st.config.daemon_mode {
                    DaemonMode::ManagedLocal => DaemonMode::Remote,
                    DaemonMode::Remote => DaemonMode::ManagedLocal,
                };
                self.conn_edits.daemon_mode = true;
                self.setup_dirty = true;
            }
            SetupField::PttKind => {
                let idx = ALL_PTT_KINDS
                    .iter()
                    .position(|&p| p == st.config.ptt_kind)
                    .unwrap_or(0);
                st.config.ptt_kind = ALL_PTT_KINDS[(idx + 1) % ALL_PTT_KINDS.len()];
                self.setup_dirty = true;
            }
            SetupField::KenwoodPttMode => {
                let next = match st.config.kenwood_ptt_mode.trim().to_ascii_lowercase().as_str() {
                    "cat" => "cat_data",
                    "cat_data" | "tx1" => "rts",
                    "rts" => "dtr",
                    _ => "cat",
                };
                st.config.kenwood_ptt_mode = next.to_owned();
                self.setup_dirty = true;
            }
            SetupField::KenwoodRtsHigh => {
                let norm = st.config.kenwood_ptt_mode.trim().to_ascii_lowercase();
                let same_port_rts = st.config.ptt_kind == PttKind::Kenwood
                    && norm == "rts"
                    && (st.config.kenwood_ptt_port.trim().is_empty()
                        || st.config.kenwood_ptt_port.trim() == st.config.kenwood_port.trim());
                if same_port_rts {
                    drop(st);
                    self.set_notice(
                        "RTS is used for PTT on this port; switch Kenwood PTT Method or set a separate PTT port first.",
                        true,
                    );
                } else {
                    st.config.kenwood_rts_high = !st.config.kenwood_rts_high;
                    self.setup_dirty = true;
                }
            }
            SetupField::BusySensitivity => {
                st.config.busy_sensitivity = if st.config.busy_sensitivity == "low" {
                    "normal".into()
                } else {
                    "low".into()
                };
                let sens = st.config.busy_sensitivity.clone();
                let off = st.config.busy_threshold_offset_db;
                drop(st);
                self.ctrl.set_busy_settings_live(sens, off);
                self.setup_dirty = true;
            }
            SetupField::InitialGear => {
                let idx = ALL_GEARS
                    .iter()
                    .position(|&g| g == st.config.initial_gear)
                    .unwrap_or(3);
                st.config.initial_gear = ALL_GEARS[(idx + 1) % ALL_GEARS.len()].to_owned();
                self.setup_dirty = true;
            }
            SetupField::MaxGear => {
                let idx = ALL_GEARS
                    .iter()
                    .position(|&g| g == st.config.max_gear)
                    .unwrap_or(8);
                st.config.max_gear = ALL_GEARS[(idx + 1) % ALL_GEARS.len()].to_owned();
                self.setup_dirty = true;
            }
            SetupField::NarrowOnly => {
                let next = !st.config.narrow_only;
                drop(st);
                self.ctrl.set_narrow_only_setup(next);
            }
            SetupField::BandplanProfile => {
                let ids: Vec<String> = st
                    .bandplan_registry
                    .list()
                    .into_iter()
                    .map(|e| e.profile.id.clone())
                    .collect();
                if !ids.is_empty() {
                    let idx = ids
                        .iter()
                        .position(|id| id == &st.config.bandplan_profile_id)
                        .map(|i| (i + 1) % ids.len())
                        .unwrap_or(0);
                    let next_id = ids[idx].clone();
                    drop(st);
                    let _ = self.ctrl.set_bandplan_profile(&next_id);
                }
            }
            SetupField::EnforceBandplan => {
                let next = !st.config.enforce_bandplan;
                drop(st);
                self.ctrl.set_enforce_bandplan(next);
            }
            SetupField::NarrowSlotsEnabled => {
                let next = !st.config.narrow_slots_enabled;
                drop(st);
                self.ctrl.set_narrow_slots_live(next);
            }
            SetupField::CwIdEnabled => {
                let next = !st.config.cw_id_enabled;
                drop(st);
                self.ctrl.set_cw_id_live(next);
            }
            SetupField::QsyAutoSameBand => {
                let next = !st.config.qsy_auto_same_band;
                drop(st);
                // Push to the running daemon too (remote-attach included), not just the config.
                self.ctrl.set_qsy_config_live(Some(next), None);
                self.setup_dirty = true;
            }
            SetupField::OhfdEnabled => {
                let next = !st.config.ohfd_enabled;
                drop(st);
                self.ctrl.set_ohfd_config_live(Some(next), None, None);
                self.setup_dirty = true;
            }
            SetupField::AprsIgateEnabled => {
                st.config.aprs_igate_enabled = !st.config.aprs_igate_enabled;
                self.setup_dirty = true;
            }
            SetupField::SondeHubEnabled => {
                st.config.sondehub_enabled = !st.config.sondehub_enabled;
                self.setup_dirty = true;
            }
            SetupField::PskReporterOhfdEnabled => {
                st.config.pskreporter_ohfd_enabled = !st.config.pskreporter_ohfd_enabled;
                self.setup_dirty = true;
            }
            SetupField::OhfdDirectoryEnabled => {
                st.config.ohfd_directory_enabled = !st.config.ohfd_directory_enabled;
                self.setup_dirty = true;
            }
            SetupField::OhfdDirectoryNoSpots => {
                st.config.ohfd_directory_no_spots = !st.config.ohfd_directory_no_spots;
                self.setup_dirty = true;
            }
            SetupField::MlTelemetryEnabled => {
                st.config.ml_telemetry_enabled = !st.config.ml_telemetry_enabled;
                self.setup_dirty = true;
            }
            SetupField::MlTelemetryIncludeAudio => {
                st.config.ml_telemetry_include_audio = !st.config.ml_telemetry_include_audio;
                self.setup_dirty = true;
            }
            SetupField::AcmMode => {
                let next = match ohf_app::config::normalize_acm_mode(&st.config.acm_mode) {
                    "classic" => "shadow",
                    "shadow" => "ml",
                    _ => "classic",
                };
                st.config.acm_mode = next.to_owned();
                self.setup_dirty = true;
                drop(st);
                self.ctrl.set_acm_mode_live(next);
            }
            SetupField::BusyMlMode => {
                let next = match ohf_app::config::normalize_busy_ml_mode(&st.config.busy_ml_mode) {
                    "classic" => "shadow",
                    "shadow" => "ml",
                    _ => "classic",
                };
                st.config.busy_ml_mode = next.to_owned();
                self.setup_dirty = true;
                drop(st);
                self.ctrl.set_busy_ml_mode_live(next);
            }
            SetupField::WinlinkEnabled => {
                st.config.winlink_enabled = !st.config.winlink_enabled;
                self.setup_dirty = true;
            }
            SetupField::KissEnabled => {
                st.config.kiss_enabled = !st.config.kiss_enabled;
                self.setup_dirty = true;
            }
            SetupField::AudioIn if !st.audio_inputs.is_empty() => {
                use ohf_app::audio_select as asel;
                let mut ids: Vec<String> = Vec::with_capacity(st.audio_inputs.len() + 1);
                ids.push(String::new());
                for d in &st.audio_inputs {
                    ids.push(asel::stable_id_in(d, &st.audio_inputs));
                }
                let cur_id = match asel::resolve_audio_selection(&st.config.audio_in, &st.audio_inputs) {
                    asel::AudioSelection::Default => String::new(),
                    asel::AudioSelection::Found { id, .. } => id,
                    asel::AudioSelection::Missing { .. } => st.config.audio_in.clone(),
                };
                let idx = ids
                    .iter()
                    .position(|id| id == &cur_id)
                    .map(|i| (i + 1) % ids.len())
                    .unwrap_or(0);
                st.config.audio_in = ids[idx].clone();
                self.setup_dirty = true;
            }
            SetupField::AudioOut if !st.audio_outputs.is_empty() => {
                use ohf_app::audio_select as asel;
                let mut ids: Vec<String> = Vec::with_capacity(st.audio_outputs.len() + 1);
                ids.push(String::new());
                for d in &st.audio_outputs {
                    ids.push(asel::stable_id_in(d, &st.audio_outputs));
                }
                let cur_id = match asel::resolve_audio_selection(&st.config.audio_out, &st.audio_outputs) {
                    asel::AudioSelection::Default => String::new(),
                    asel::AudioSelection::Found { id, .. } => id,
                    asel::AudioSelection::Missing { .. } => st.config.audio_out.clone(),
                };
                let idx = ids
                    .iter()
                    .position(|id| id == &cur_id)
                    .map(|i| (i + 1) % ids.len())
                    .unwrap_or(0);
                st.config.audio_out = ids[idx].clone();
                self.setup_dirty = true;
            }
            other => {
                let cur = match other {
                    SetupField::PskReporterAntenna => st.config.pskreporter_antenna.clone(),
                    SetupField::PskReporterRig => st.config.pskreporter_rig.clone(),
                    SetupField::AudioIn => st.config.audio_in.clone(),
                    SetupField::AudioOut => st.config.audio_out.clone(),
                    SetupField::TxExpireSec => st
                        .config
                        .effective_tx_expire_sec()
                        .map(|s| format!("{s:.0}"))
                        .unwrap_or_default(),
                    SetupField::DefaultTalkgroups => {
                        ohf_app::config::format_default_talkgroups(&st.config.default_talkgroups)
                    }
                    SetupField::QsyAutoBands => {
                        ohf_app::config::format_auto_bands(&st.config.qsy_auto_bands)
                    }
                    _ => other.value_from(&st.config),
                };
                drop(st);
                self.setup_edit_buf = cur;
                self.input_mode = InputMode::SetupEdit;
            }
        }
    }

    fn apply_setup_text_edit(&mut self, field: SetupField, raw: &str) {
        let trimmed = raw.trim();
        let mut live_gain: Option<f32> = None;
        let mut live_busy: Option<(String, f32)> = None;
        let mut live_expire: Option<Option<f32>> = None;
        let mut live_qsy_bands: Option<Vec<String>> = None;
        let mut live_ohfd_center: Option<f32> = None;
        let mut err: Option<String> = None;
        {
            let mut st = self.ctrl.state.lock().unwrap();
            match field {
                SetupField::Callsign => st.config.callsign = trimmed.to_ascii_uppercase(),
                SetupField::Grid => st.config.grid = trimmed.to_owned(),
                SetupField::PskReporterAntenna => st.config.pskreporter_antenna = trimmed.to_owned(),
                SetupField::PskReporterRig => st.config.pskreporter_rig = trimmed.to_owned(),
                SetupField::PwrDbm => match trimmed.parse::<u8>() {
                    Ok(v) if v <= 60 => st.config.pwr_dbm = v,
                    _ => err = Some("TX Power dBm must be 0..=60".into()),
                },
                SetupField::RemoteHost => {
                    st.config.remote_host = trimmed.to_owned();
                    self.conn_edits.remote_host = true;
                }
                SetupField::RemoteApiPort => match trimmed.parse::<u16>() {
                    Ok(p) if p > 0 => {
                        st.config.remote_api_port = p;
                        self.conn_edits.remote_api_port = true;
                    }
                    _ => err = Some("Invalid API port".into()),
                },
                SetupField::RemoteTelemetryPort => match trimmed.parse::<u16>() {
                    Ok(p) if p > 0 => {
                        st.config.remote_telemetry_port = p;
                        self.conn_edits.remote_telemetry_port = true;
                    }
                    _ => err = Some("Invalid telemetry port".into()),
                },
                SetupField::AudioIn => st.config.audio_in = trimmed.to_owned(),
                SetupField::AudioOut => st.config.audio_out = trimmed.to_owned(),
                SetupField::TxGain => match trimmed.parse::<f32>() {
                    Ok(g) if g.is_finite() && (0.05..=1.5).contains(&g) => {
                        let band = st
                            .link_status
                            .as_ref()
                            .and_then(|s| s.dial_freq_hz)
                            .map(ohf_app::freq_to_band);
                        st.config.set_tx_gain_for_band(band, g);
                        live_gain = Some(g);
                    }
                    _ => err = Some("TX Gain must be 0.05..=1.50".into()),
                },
                SetupField::RigPath => match st.config.ptt_kind {
                    PttKind::Rigctld => {
                        if st.config.rigctld_managed {
                            st.config.rigctld_rig_path = trimmed.to_owned();
                        } else if let Some((h, p)) = trimmed.rsplit_once(':') {
                            if let Ok(port) = p.parse::<u16>() {
                                st.config.rigctld_host = h.to_owned();
                                st.config.rigctld_port = port;
                            } else {
                                err = Some("Expected host:port for rigctld".into());
                            }
                        } else {
                            st.config.rigctld_host = trimmed.to_owned();
                        }
                    }
                    PttKind::Flrig => {
                        if let Some((h, p)) = trimmed.rsplit_once(':') {
                            if let Ok(port) = p.parse::<u16>() {
                                st.config.flrig_host = h.to_owned();
                                st.config.flrig_port = port;
                            } else {
                                err = Some("Expected host:port for FLRIG".into());
                            }
                        } else {
                            st.config.flrig_host = trimmed.to_owned();
                        }
                    }
                    PttKind::Civ => st.config.civ_port = trimmed.to_owned(),
                    PttKind::Kenwood => st.config.kenwood_port = trimmed.to_owned(),
                    PttKind::Rts | PttKind::Dtr => st.config.serial_port = trimmed.to_owned(),
                    PttKind::Vox => {}
                },
                SetupField::BusyOffsetDb => match trimmed.parse::<f32>() {
                    Ok(v) if v.is_finite() && (-10.0..=20.0).contains(&v) => {
                        st.config.busy_threshold_offset_db = v;
                        live_busy = Some((st.config.busy_sensitivity.clone(), v));
                    }
                    _ => err = Some("BUSY offset dB must be -10..=20".into()),
                },
                SetupField::TxExpireSec => {
                    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("off") || trimmed == "0" {
                        st.config.tx_expire_sec = None;
                        live_expire = Some(None);
                    } else if let Ok(v) = trimmed.parse::<f32>() {
                        if v.is_finite() && (5.0..=3600.0).contains(&v) {
                            st.config.tx_expire_sec = Some(v);
                            live_expire = Some(Some(v));
                        } else {
                            err = Some("TX expire must be 5..=3600 s or blank".into());
                        }
                    } else {
                        err = Some("TX expire must be a number of seconds or blank".into());
                    }
                }
                SetupField::DefaultTalkgroups => {
                    match ohf_app::config::parse_default_talkgroups_input(trimmed) {
                        Ok(groups) => st.config.default_talkgroups = groups,
                        Err(e) => err = Some(e),
                    }
                }
                SetupField::QsyAutoBands => {
                    match ohf_app::config::parse_auto_bands_input(trimmed) {
                        Ok(bands) => {
                            st.config.qsy_auto_bands = bands.clone();
                            live_qsy_bands = Some(bands);
                        }
                        Err(e) => err = Some(e),
                    }
                }
                SetupField::OhfdCenterHz => match trimmed.parse::<f32>() {
                    Ok(v) if v.is_finite() && (400.0..=3_200.0).contains(&v) => {
                        st.config.ohfd_center_hz = v;
                        live_ohfd_center = Some(v);
                    }
                    _ => err = Some("OHFD center Hz must be 400..=3200".into()),
                },
                SetupField::AprsHost => {
                    let clean: String = trimmed
                        .chars()
                        .filter(|c| !c.is_whitespace() && !c.is_ascii_control())
                        .collect();
                    st.config.aprs_host = if clean.is_empty() {
                        ohf_app::config::DEFAULT_APRS_HOST.to_owned()
                    } else {
                        clean
                    };
                }
                SetupField::AprsPort => match trimmed.parse::<u16>() {
                    Ok(p) if p > 0 => st.config.aprs_port = p,
                    _ => err = Some("APRS-IS port must be 1..=65535".into()),
                },
                SetupField::OhfdDirectoryWebUrl => {
                    let clean: String = trimmed
                        .chars()
                        .filter(|c| !c.is_whitespace() && !c.is_ascii_control())
                        .collect();
                    if clean.is_empty() {
                        st.config.ohfd_directory_web_url.clear();
                    } else if ohf_app::config::is_valid_public_https_url(&clean) {
                        st.config.ohfd_directory_web_url = clean;
                    } else {
                        err = Some(
                            "OHFD Directory station URL must be a public https:// URL (or blank)"
                                .into(),
                        );
                    }
                }
                SetupField::MlTelemetryUrl => {
                    let clean: String = trimmed
                        .chars()
                        .filter(|c| !c.is_whitespace() && !c.is_ascii_control())
                        .collect();
                    if clean.is_empty() {
                        st.config.ml_telemetry_url =
                            ohf_app::config::DEFAULT_ML_TELEMETRY_URL.to_owned();
                    } else if ohf_app::config::is_valid_ml_telemetry_url(&clean) {
                        st.config.ml_telemetry_url = clean;
                    } else {
                        err = Some(
                            "ML telemetry URL must be https://... (or http://127.0.0.1 / http://localhost)"
                                .into(),
                        );
                    }
                }
                SetupField::WinlinkCtrlPort => match trimmed.parse::<u16>() {
                    Ok(p) => {
                        if let Err(e) = st.config.set_winlink_ctrl_port(p) {
                            err = Some(e);
                        }
                    }
                    Err(_) => err = Some("Winlink Control port must be 1024..=65534".into()),
                },
                SetupField::WinlinkDataPort => match trimmed.parse::<u16>() {
                    Ok(p) => {
                        if let Err(e) = st.config.set_winlink_data_port(p) {
                            err = Some(e);
                        }
                    }
                    Err(_) => err = Some("Winlink Data port must be 1024..=65535".into()),
                },
                SetupField::KissPort => match trimmed.parse::<u16>() {
                    Ok(p) => {
                        if let Err(e) = st.config.set_kiss_port(p) {
                            err = Some(e);
                        }
                    }
                    Err(_) => err = Some("KISS port must be 1024..=65535".into()),
                },
                SetupField::RxDir => st.config.rx_dir = trimmed.to_owned(),
                _ => {}
            }
        }
        if let Some(e) = err {
            self.set_notice(e, true);
            return;
        }
        self.setup_dirty = true;
        if let Some(g) = live_gain {
            self.ctrl.set_tx_gain(g);
        }
        if let Some((sens, off)) = live_busy {
            self.ctrl.set_busy_settings_live(sens, off);
        }
        if let Some(exp) = live_expire {
            self.ctrl.set_tx_expire_live(exp);
        }
        if let Some(bands) = live_qsy_bands {
            self.ctrl.set_qsy_config_live(None, Some(bands));
        }
        if let Some(hz) = live_ohfd_center {
            self.ctrl.set_ohfd_config_live(None, Some(hz), None);
        }
    }

    /// Show a command outcome in the notice bar (errors included).
    /// Run a command line, also returning `last_notice_seq` from *before* it was dispatched, so a
    /// notice the command or the daemon raises meanwhile (e.g. "Cannot send file", a rejected
    /// STREAM_ABORT) is newer than the command's own banner and wins.
    pub(crate) fn run_command(&mut self, line: &str) -> (CommandOutcome, u64) {
        let seq_before = self.ctrl.state.lock().unwrap().last_notice_seq;
        let outcome = execute_input_line(line, &self.ctrl, self.active_slot_hz());
        let trimmed = line.trim_start();
        let is_acm_change = {
            let mut parts = trimmed.split_whitespace();
            matches!(
                (
                    parts.next().map(str::to_ascii_lowercase).as_deref(),
                    parts.next().map(str::to_ascii_lowercase).as_deref(),
                ),
                (
                    Some("/acm") | Some("/busyml"),
                    Some(
                        "classic"
                            | "rule"
                            | "rules"
                            | "off"
                            | "shadow"
                            | "log"
                            | "eval"
                            | "ml"
                            | "active"
                            | "on"
                    )
                )
            )
        };
        let lower_trimmed = trimmed.to_ascii_lowercase();
        if matches!(outcome, CommandOutcome::Notice(_))
            && (lower_trimmed.starts_with("/igate aprs")
                || lower_trimmed.starts_with("/igate sondehub")
                || lower_trimmed.starts_with("/igate psk")
                || lower_trimmed.starts_with("/igate directory")
                || lower_trimmed.starts_with("/igate ohfd.org")
                || lower_trimmed.starts_with("/mltelem on")
                || lower_trimmed.starts_with("/mltelem off")
                || lower_trimmed.starts_with("/mltelem audio")
                || is_acm_change)
        {
            self.setup_dirty = true;
        }
        (outcome, seq_before)
    }

    /// Show a command's banner while letting notices raised since `seq_before` supersede it.
    fn set_command_notice(&mut self, msg: impl Into<String>, is_error: bool, seq_before: u64) {
        self.status_banner = Some((msg.into(), is_error));
        self.status_banner_notice_seq = seq_before;
    }

    pub(crate) fn show_outcome(&mut self, outcome: CommandOutcome, seq_before: u64) {
        match outcome {
            CommandOutcome::Notice(m) => self.set_command_notice(m, false, seq_before),
            CommandOutcome::Error(e) => self.set_command_notice(e, true, seq_before),
            _ => {}
        }
    }

    /// Return `true` if `key` was already armed within [`CONFIRM_WINDOW`] (the action should
    /// run now); otherwise arm it, show `prompt`, and return `false`.
    fn confirm_or_arm(&mut self, key: char, prompt: &str) -> bool {
        let now = Instant::now();
        if let Some((armed, at)) = self.pending_confirm {
            if armed == key && now.duration_since(at) <= CONFIRM_WINDOW {
                self.pending_confirm = None;
                return true;
            }
        }
        self.pending_confirm = Some((key, now));
        self.set_notice(prompt.to_owned(), false);
        false
    }

    /// Save + reconnect drops any live link, so it needs a second press while connected.
    fn request_save_and_reconnect(&mut self) {
        let link_active = {
            let st = self.ctrl.state.lock().unwrap();
            st.link_status.as_ref().is_some_and(|ls| ls.peer.is_some())
        };
        if link_active
            && !self.confirm_or_arm(
                's',
                "A link is active: press s again within 3 s to save and reconnect (drops the link).",
            )
        {
            return;
        }
        self.save_and_reconnect_setup();
    }

    fn save_and_reconnect_setup(&mut self) {
        // Write the profile with CLI attach overrides replaced by their saved values (unless
        // edited here), then put the live session's attach settings back for the reconnect.
        let (runtime, to_save) = {
            let mut st = self.ctrl.state.lock().unwrap();
            let runtime = ConnSettings::from_config(&st.config);
            let to_save = ConnSettings::merge_for_save(&runtime, &self.saved_conn, self.conn_edits);
            to_save.write_to(&mut st.config);
            (runtime, to_save)
        };
        self.ctrl.save_config();
        runtime.write_to(&mut self.ctrl.state.lock().unwrap().config);
        self.saved_conn = to_save;
        self.setup_dirty = false;
        self.ctrl.start_or_connect();
        self.set_notice("Saved profile config and reconnected daemon.", false);
    }
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    if idx == 0 {
        return 0;
    }
    let mut i = idx.min(s.len()) - 1;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut i = idx + 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;
    use std::thread;
    use std::time::{Duration, Instant};

    use ohf_app::ConnectionState;
    use ohf_proto::{dbfs_to_u8, FftRow, LinkStatus, ServerEvent, TelemetryFrame, AUDIO_FS_HZ};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    #[test]
    fn tui_attaches_remotely_receives_status_and_ohft_and_dispatches_commands() {
        let api_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api_port = api_listener.local_addr().unwrap().port();
        let tel_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tel_port = tel_listener.local_addr().unwrap().port();

        let received_cmds: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let cmds_bg = Arc::clone(&received_cmds);

        let api_thread = thread::spawn(move || {
            let (stream, _) = api_listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut writer = stream.try_clone().unwrap();
            let status: LinkStatus = serde_json::from_value(serde_json::json!({
                "callsign": "NT7S",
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
                "narrow_slots_hz": [600.0, 1150.0, 1700.0, 2250.0],
                "monitor_dgrams": true,
                "dial_freq_hz": 7_088_000.0,
                "rx_snr_db": null,
                "rx_evm_db": null,
                "tx_check": { "state": "--", "reports": 0, "best_evm_db": null },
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
                "id_due_in_sec": 580.0
            }))
            .unwrap();
            let ev = format!(
                "{}\n",
                serde_json::to_string(&ServerEvent::LinkStatus(Box::new(status))).unwrap()
            );
            let _ = writer.write_all(ev.as_bytes());
            let _ = writer.flush();

            let reader = BufReader::new(stream);
            for line in reader.lines().map_while(Result::ok) {
                let mut g = cmds_bg.lock().unwrap();
                g.push(line.clone());
                let ack = "{\"ok\":true}\n";
                let _ = writer.write_all(ack.as_bytes());
                let _ = writer.flush();
                // SET_FREQ and ABORT are sent from different threads, so either can arrive
                // first: keep reading until both have been seen.
                let saw_freq = g.iter().any(|c| c.contains("SET_FREQ"));
                let saw_abort = g.iter().any(|c| c.contains("\"ABORT\""));
                if saw_freq && saw_abort {
                    break;
                }
            }
        });

        let tel_thread = thread::spawn(move || {
            let (mut stream, _) = tel_listener.accept().unwrap();
            let frame = TelemetryFrame::FftRow(FftRow {
                ts_us: 1_000_000,
                fs_hz: AUDIO_FS_HZ,
                fft_size: 4096,
                bin_start: 0,
                state_flags: 0,
                rx_rms_dbfs: -38.0,
                rx_peak_dbfs: -15.0,
                tx_rms_dbfs: -120.0,
                bins: vec![dbfs_to_u8(-85.0); 308],
            });
            let wire = frame.encode(1, 0).unwrap();
            let _ = stream.write_all(&wire);
            let _ = stream.flush();
            thread::sleep(Duration::from_millis(300));
        });

        let cfg = ClientConfig {
            daemon_mode: DaemonMode::Remote,
            remote_host: "127.0.0.1".into(),
            remote_api_port: api_port,
            remote_telemetry_port: tel_port,
            ..ClientConfig::default()
        };

        let ctrl = Arc::new(AppController::new(cfg, Arc::new(|| {})));
        ctrl.start_or_connect();
        let mut app = TuiApp::new(Arc::clone(&ctrl), true);

        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            let ready = {
                let st = ctrl.state.lock().unwrap();
                matches!(st.conn_state, ConnectionState::Connected { managed: false, .. })
                    && st.link_status.is_some()
                    && st.waterfall.total_rows >= 1
            };
            if ready {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        // Verify live status + OHFT telemetry rendered into the TUI
        let backend = TestBackend::new(100, 30);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| crate::ui::render(f, &app)).unwrap();
        let rendered: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered.contains("NT7S"), "missing callsign in rendered TUI");
        assert!(rendered.contains("REMOTE"), "missing REMOTE badge");
        assert!(rendered.contains("7.0880 MHz"), "missing live dial frequency");

        // Send `/qsy 20m` via command bar and `F10` Abort
        for ch in "/qsy 20m".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::F(10), KeyModifiers::NONE));

        let cmd_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < cmd_deadline {
            let cmds = received_cmds.lock().unwrap();
            let saw_freq = cmds.iter().any(|c| c.contains("SET_FREQ") && c.contains("14145000"));
            let saw_abort = cmds.iter().any(|c| c.contains("\"ABORT\""));
            if saw_freq && saw_abort {
                break;
            }
            drop(cmds);
            thread::sleep(Duration::from_millis(20));
        }
        {
            let cmds = received_cmds.lock().unwrap();
            assert!(
                cmds.iter().any(|c| c.contains("SET_FREQ") && c.contains("14145000")),
                "expected SET_FREQ 14145000, got: {cmds:?}"
            );
            assert!(
                cmds.iter().any(|c| c.contains("\"ABORT\"")),
                "expected ABORT command, got: {cmds:?}"
            );
        }

        ctrl.stop_or_disconnect();
        let _ = api_thread.join();
        let _ = tel_thread.join();
    }

    #[test]
    fn save_keeps_profile_attach_settings_unless_edited_in_setup() {
        let saved = ConnSettings {
            daemon_mode: DaemonMode::ManagedLocal,
            remote_host: "pi.local".into(),
            remote_api_port: 7350,
            remote_telemetry_port: 7351,
        };
        // Default CLI: remote attach to 127.0.0.1 on default ports, for this session only.
        let runtime = ConnSettings {
            daemon_mode: DaemonMode::Remote,
            remote_host: "127.0.0.1".into(),
            remote_api_port: 9000,
            remote_telemetry_port: 9001,
        };
        assert_eq!(
            ConnSettings::merge_for_save(&runtime, &saved, ConnEdits::default()),
            saved,
            "CLI overrides must not be written to the shared profile"
        );
        let edits = ConnEdits {
            remote_host: true,
            ..ConnEdits::default()
        };
        let merged = ConnSettings::merge_for_save(&runtime, &saved, edits);
        assert_eq!(merged.remote_host, "127.0.0.1");
        assert_eq!(merged.daemon_mode, DaemonMode::ManagedLocal);
        assert_eq!(merged.remote_api_port, 7350);

        // Setup edits are tracked: toggling Daemon Mode and editing the host mark them.
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));
        let mut app = TuiApp::new(ctrl, false);
        app.activate_setup_field(SetupField::DaemonMode);
        app.apply_setup_text_edit(SetupField::RemoteHost, "10.0.0.5");
        app.apply_setup_text_edit(SetupField::RemoteApiPort, "not-a-port");
        assert!(app.conn_edits.daemon_mode && app.conn_edits.remote_host);
        assert!(!app.conn_edits.remote_api_port, "a rejected edit must not count");
    }

    #[test]
    fn remote_attach_never_sends_shutdown_on_reconnect_or_exit() {
        let api_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api_port = api_listener.local_addr().unwrap().port();
        let tel_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tel_port = tel_listener.local_addr().unwrap().port();

        // Fake headless daemon: record every command line on every connection until EOF.
        let received: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_bg = Arc::clone(&received);
        let api_thread = thread::spawn(move || {
            let _ = api_listener.set_nonblocking(false);
            for _ in 0..2 {
                let Ok((stream, _)) = api_listener.accept() else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut writer = stream.try_clone().unwrap();
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    rec_bg.lock().unwrap().push(line);
                    let _ = writer.write_all(b"{\"ok\":true}\n");
                }
            }
        });
        let tel_thread = thread::spawn(move || {
            let mut held = Vec::new();
            for _ in 0..2 {
                if let Ok((s, _)) = tel_listener.accept() {
                    held.push(s);
                }
            }
            thread::sleep(Duration::from_millis(200));
        });

        let cfg = ClientConfig {
            daemon_mode: DaemonMode::Remote,
            remote_host: "127.0.0.1".into(),
            remote_api_port: api_port,
            remote_telemetry_port: tel_port,
            ..ClientConfig::default()
        };
        let ctrl = Arc::new(AppController::new(cfg, Arc::new(|| {})));
        let wait_connected = |ctrl: &Arc<AppController>| {
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                if matches!(
                    ctrl.state.lock().unwrap().conn_state,
                    ConnectionState::Connected { managed: false, .. }
                ) {
                    return true;
                }
                thread::sleep(Duration::from_millis(20));
            }
            false
        };

        // Connect, then reconnect the way Setup save does, then exit (drop) like main() does.
        ctrl.start_or_connect();
        assert!(wait_connected(&ctrl), "first remote attach failed");
        ctrl.start_or_connect();
        assert!(wait_connected(&ctrl), "reconnect failed");
        let app = TuiApp::new(Arc::clone(&ctrl), false);
        drop(app);
        drop(ctrl);

        let _ = api_thread.join();
        let _ = tel_thread.join();
        let cmds = received.lock().unwrap();
        assert!(
            !cmds.iter().any(|c| c.contains("SHUTDOWN")),
            "remote daemon must never be told to SHUTDOWN, got: {cmds:?}"
        );
    }

    #[test]
    fn radio_affecting_setup_keys_need_a_second_press() {
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));
        let mut app = TuiApp::new(Arc::clone(&ctrl), false);
        app.active_tab = TuiTab::Setup;
        let press = |app: &mut TuiApp, c: char| {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        };
        let notice = |app: &TuiApp| app.status_banner.clone().unwrap_or_default().0.to_lowercase();

        press(&mut app, 't');
        assert!(notice(&app).contains("press t again"), "{}", notice(&app));
        assert_eq!(app.pending_confirm.map(|p| p.0), Some('t'));
        press(&mut app, 't');
        assert!(notice(&app).contains("ptt test requested"), "{}", notice(&app));
        assert!(app.pending_confirm.is_none());

        // Another key in between cancels the pending confirmation.
        press(&mut app, 't');
        press(&mut app, 'j');
        assert!(app.pending_confirm.is_none());
        press(&mut app, 't');
        assert!(notice(&app).contains("press t again"));

        // An expired confirmation re-arms instead of firing.
        app.pending_confirm = Some(('t', Instant::now() - CONFIRM_WINDOW - Duration::from_millis(1)));
        press(&mut app, 't');
        assert!(notice(&app).contains("press t again"));

        // Save asks for confirmation only while a link is up.
        ctrl.state.lock().unwrap().link_status = Some(
            serde_json::from_value(serde_json::json!({
                "callsign": "NT7S", "state": "CONNECTED", "peer": "W7AW", "session_id": 1,
                "last_disconnect_reason": null, "tx_gear": "G2", "tx_bps": 1800,
                "narrow_only": false, "narrow_locked": false, "unattended": false,
                "regulatory_blocks": 0, "channel_busy": false, "ignore_busy": false,
                "session_carrier_hz": 1500.0, "narrow_slots_hz": [600.0, 1150.0, 1700.0, 2250.0],
                "monitor_dgrams": true, "dial_freq_hz": null, "rx_snr_db": null, "rx_evm_db": null,
                "tx_check": { "state": "--", "reports": 0, "best_evm_db": null },
                "rx_cfo_hz": 0.0, "hum_freq_hz": 0.0, "delay_spread_ms": 0.0,
                "doppler_coherence": 1.0, "tx_queue_bytes": 0, "pending_dgrams": 0,
                "pending_beacons": 0, "heard_count": 0, "in_flight_seq": null,
                "in_flight_rv": null, "frames_tx": 0, "frames_rx": 0, "harq_repairs_tx": 0,
                "harq_repairs_rx": 0, "bytes_tx_app": 0, "bytes_rx_app": 0,
                "bytes_tx_wire": 0, "id_due_in_sec": 580.0
            }))
            .unwrap(),
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(notice(&app).contains("press s again"), "{}", notice(&app));
        assert_eq!(app.pending_confirm.map(|p| p.0), Some('s'));
    }

    #[test]
    fn heard_list_log_key_uses_live_narrow_submode_issue_70() {
        let tmp = std::env::temp_dir().join(format!("ohf_tui_heard_log_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let cfg = ClientConfig {
            callsign: "NT7S".into(),
            narrow_only: false, // Setup's permanent narrow lock is OFF
            adif_log_path: tmp.join("log.adi").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let ctrl = Arc::new(AppController::new(cfg, Arc::new(|| {})));
        {
            let mut st = ctrl.state.lock().unwrap();
            st.heard.insert(
                "W7AW".into(),
                ohf_app::HeardEntry {
                    callsign: "W7AW".into(),
                    last_seen: chrono::Utc::now(),
                    snr_db: 6.0,
                    evm_db: -18.0,
                    carrier_hz: 1150.0,
                    rf_freq_hz: None,
                    gear: "N1".into(),
                    grid: "CN87".into(),
                    caps: Vec::new(),
                    last_kind: "CQ".into(),
                    rx_count: 1,
                },
            );
            // Session switched to 500 Hz narrow live (`/qsy 40m n` with auto-narrow on).
            st.link_status = Some(
                serde_json::from_value(serde_json::json!({
                    "callsign": "NT7S", "state": "IDLE", "peer": null, "session_id": 0,
                    "tx_gear": "N1", "tx_bps": 240,
                    "narrow_only": true, "narrow_locked": false, "unattended": false,
                    "regulatory_blocks": 0, "channel_busy": false, "ignore_busy": false,
                    "session_carrier_hz": 1500.0, "narrow_slots_hz": [],
                    "monitor_dgrams": false, "dial_freq_hz": 7_044_000.0, "rx_snr_db": null, "rx_evm_db": null,
                    "tx_check": { "state": "none", "reports": 0 },
                    "rx_cfo_hz": 0.0, "hum_freq_hz": 0.0, "delay_spread_ms": 0.0,
                    "doppler_coherence": 1.0, "tx_queue_bytes": 0, "pending_dgrams": 0,
                    "pending_beacons": 0, "heard_count": 1, "in_flight_seq": null,
                    "in_flight_rv": null, "frames_tx": 0, "frames_rx": 0, "harq_repairs_tx": 0,
                    "harq_repairs_rx": 0, "bytes_tx_app": 0, "bytes_rx_app": 0,
                    "bytes_tx_wire": 0, "id_due_in_sec": 580.0
                }))
                .unwrap(),
            );
        }
        let mut app = TuiApp::new(Arc::clone(&ctrl), false);
        app.active_tab = TuiTab::RapidQso;
        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));

        let submode = ctrl.state.lock().unwrap().qso_log.last().map(|q| q.submode.clone());
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(submode.as_deref(), Some("OHF500"));
    }

    #[test]
    fn unbound_ctrl_and_alt_chords_do_not_type_letters() {
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));
        let mut app = TuiApp::new(ctrl, false);
        app.input_mode = InputMode::Command;
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::SHIFT));
        assert_eq!(app.input, "hi");
    }

    #[test]
    fn setup_tab_edits_and_validates_fields() {
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));
        let mut app = TuiApp::new(Arc::clone(&ctrl), false);
        app.handle_key(KeyEvent::new(KeyCode::Char('5'), KeyModifiers::NONE));
        assert_eq!(app.active_tab, TuiTab::Setup);

        // First field is Callsign -> Enter edits it
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.input_mode, InputMode::SetupEdit);
        app.setup_edit_buf = "nt7s".into();
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.input_mode, InputMode::Normal);
        assert_eq!(ctrl.state.lock().unwrap().config.callsign, "NT7S");
        assert!(app.setup_dirty);

        // Auto-Join Talkgroups normalizes valid entries and rejects invalid ones.
        app.apply_setup_text_edit(SetupField::DefaultTalkgroups, "pnwnet, #ares/7");
        assert_eq!(
            ctrl.state.lock().unwrap().config.default_talkgroups,
            vec!["#PNWNET".to_owned(), "#ARES/7".to_owned()]
        );
        app.apply_setup_text_edit(SetupField::DefaultTalkgroups, "#QST");
        assert_eq!(
            ctrl.state.lock().unwrap().config.default_talkgroups,
            vec!["#PNWNET".to_owned(), "#ARES/7".to_owned()],
            "invalid talkgroup edit must preserve prior config"
        );

        // Winlink Control / Data & KISS port edits (issue #105).
        app.apply_setup_text_edit(SetupField::WinlinkCtrlPort, "8310");
        {
            let st = ctrl.state.lock().unwrap();
            assert_eq!(st.config.winlink_ctrl_port, 8310);
            assert_eq!(
                st.config.winlink_data_port, 8311,
                "Data port must auto-follow Control+1 when tracking adjacent"
            );
        }
        app.apply_setup_text_edit(SetupField::WinlinkDataPort, "8315");
        assert_eq!(ctrl.state.lock().unwrap().config.winlink_data_port, 8315);
        app.apply_setup_text_edit(SetupField::WinlinkDataPort, "8310");
        assert_eq!(
            ctrl.state.lock().unwrap().config.winlink_data_port,
            8315,
            "Data == Control collision must be rejected"
        );
        app.apply_setup_text_edit(SetupField::KissPort, "8110");
        assert_eq!(ctrl.state.lock().unwrap().config.kiss_port, 8110);

        // Coordinated QSY auto_bands whitelist & toggle
        app.activate_setup_field(SetupField::QsyAutoSameBand);
        assert!(!ctrl.state.lock().unwrap().config.qsy_auto_same_band);
        app.apply_setup_text_edit(SetupField::QsyAutoBands, "40M, 20m");
        assert_eq!(
            ctrl.state.lock().unwrap().config.qsy_auto_bands,
            vec!["40m".to_owned(), "20m".to_owned()]
        );
        app.apply_setup_text_edit(SetupField::QsyAutoBands, "2m");
        assert_eq!(
            ctrl.state.lock().unwrap().config.qsy_auto_bands,
            vec!["40m".to_owned(), "20m".to_owned()],
            "invalid band edit must preserve prior auto_bands"
        );

        // With a modem attached (remote-attach included), QSY Setup edits reach the daemon live.
        let (conn, log) = ohf_app::testkit::FakeDaemon::spawn(|_| serde_json::json!({"ok": true}));
        ctrl.attach_connection_for_test(conn);
        app.activate_setup_field(SetupField::QsyAutoSameBand);
        let cmd = ohf_app::testkit::FakeDaemon::wait_for_cmd(&log, "SET_QSY_CONFIG")
            .expect("toggling QSY auto-accept must push SET_QSY_CONFIG");
        assert_eq!(cmd["auto_accept_same_band"], serde_json::json!(true));
        app.apply_setup_text_edit(SetupField::QsyAutoBands, "15m");
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(5)
            && !log.lock().unwrap().iter().any(|v| v["auto_bands"] == serde_json::json!(["15m"]))
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            log.lock().unwrap().iter().any(|v| v["auto_bands"] == serde_json::json!(["15m"])),
            "auto_bands edit must push SET_QSY_CONFIG"
        );
    }

    #[test]
    fn setup_tab_cycles_audio_devices_using_stable_ids() {
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));
        {
            let mut st = ctrl.state.lock().unwrap();
            st.audio_inputs = vec![
                ohf_proto::AudioDeviceInfo {
                    id: "FTdx10, PipeWire".into(),
                    name: "FTdx10".into(),
                    is_default: true,
                    sample_rates: vec![48_000],
                    hostapi: Some("PipeWire".into()),
                    index: None,
                },
                ohf_proto::AudioDeviceInfo {
                    id: "pipewire:alsa_input.usb-CODEC-00.analog-stereo.2".into(),
                    name: "USB Audio CODEC".into(),
                    is_default: false,
                    sample_rates: vec![48_000],
                    hostapi: Some("PipeWire".into()),
                    index: None,
                },
            ];
        }
        let mut app = TuiApp::new(Arc::clone(&ctrl), false);

        // Starts at Default ("") -> first PipeWire device -> second PipeWire device -> back to Default.
        app.activate_setup_field(SetupField::AudioIn);
        assert_eq!(ctrl.state.lock().unwrap().config.audio_in, "FTdx10, PipeWire");
        app.activate_setup_field(SetupField::AudioIn);
        assert_eq!(
            ctrl.state.lock().unwrap().config.audio_in,
            "pipewire:alsa_input.usb-CODEC-00.analog-stereo.2"
        );
        app.activate_setup_field(SetupField::AudioIn);
        assert_eq!(ctrl.state.lock().unwrap().config.audio_in, "");
    }

    #[test]
    fn setup_tab_toggles_and_edits_pskreporter_fields() {
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));
        let mut app = TuiApp::new(Arc::clone(&ctrl), false);

        assert_eq!(SetupField::PskReporterEnabled.label(), "PSKReporter Spotting (Enter=toggle)");
        assert_eq!(SetupField::PskReporterAntenna.label(), "PSKReporter Antenna (optional)");
        assert_eq!(SetupField::PskReporterRig.label(), "PSKReporter Rig (optional)");

        {
            let cfg = &ctrl.state.lock().unwrap().config;
            assert!(!cfg.pskreporter_enabled);
            assert_eq!(SetupField::PskReporterEnabled.value_from(cfg), "OFF");
            assert_eq!(SetupField::PskReporterAntenna.value_from(cfg), "(none)");
            assert_eq!(SetupField::PskReporterRig.value_from(cfg), "(none)");
        }

        // VOX and no manual dial frequency: spots would have no RF frequency.
        ctrl.state.lock().unwrap().config.manual_freq_hz = 0.0;
        // Toggle PSKReporter spotting on via Enter activation.
        app.activate_setup_field(SetupField::PskReporterEnabled);
        assert!(app.setup_dirty);
        assert!(ctrl.state.lock().unwrap().config.pskreporter_enabled);
        // Same warnings as the GUI (shared `pskreporter_setup_warnings`): no call/grid/CAT yet.
        // Row cell stays compact (never clips warnings mid-sentence); full text renders in bottom box.
        let shown = SetupField::PskReporterEnabled.value_from(&ctrl.state.lock().unwrap().config);
        assert_eq!(shown, "ON (3 warnings — see below)");
        {
            let mut st = ctrl.state.lock().unwrap();
            st.config.callsign = "K5PO".into();
            st.config.grid = "EM12ab".into();
            st.config.manual_freq_hz = 14_145_000.0;
            st.config.qsl_ant = "40m Dipole".into();
            st.config.qsl_rig = "IC-705".into();
        }
        assert_eq!(
            SetupField::PskReporterEnabled.value_from(&ctrl.state.lock().unwrap().config),
            "ON"
        );
        // Active QSL fallbacks are shown instead of misleading "(none)".
        assert_eq!(
            SetupField::PskReporterAntenna.value_from(&ctrl.state.lock().unwrap().config),
            "(fallback: 40m Dipole)"
        );
        assert_eq!(
            SetupField::PskReporterRig.value_from(&ctrl.state.lock().unwrap().config),
            "(fallback: IC-705)"
        );

        // Entering edit mode on empty Antenna/Rig starts with an empty buffer, not "(none)".
        app.activate_setup_field(SetupField::PskReporterAntenna);
        assert_eq!(app.input_mode, InputMode::SetupEdit);
        assert_eq!(app.setup_edit_buf, "");
        app.input_mode = InputMode::Normal;

        app.setup_dirty = false;
        app.apply_setup_text_edit(SetupField::PskReporterAntenna, "  EFHW 40-10  ");
        assert!(app.setup_dirty);
        assert_eq!(ctrl.state.lock().unwrap().config.pskreporter_antenna, "EFHW 40-10");
        assert_eq!(
            SetupField::PskReporterAntenna.value_from(&ctrl.state.lock().unwrap().config),
            "EFHW 40-10"
        );

        app.setup_dirty = false;
        app.apply_setup_text_edit(SetupField::PskReporterRig, "IC-7300");
        assert!(app.setup_dirty);
        assert_eq!(ctrl.state.lock().unwrap().config.pskreporter_rig, "IC-7300");
        assert_eq!(
            SetupField::PskReporterRig.value_from(&ctrl.state.lock().unwrap().config),
            "IC-7300"
        );

        // /mltelem config toggles mark setup_dirty; lookalike loopback URLs are rejected.
        app.setup_dirty = false;
        let (out, _) = app.run_command("/mltelem on");
        assert!(matches!(out, CommandOutcome::Notice(_)));
        assert!(app.setup_dirty);
        assert!(ctrl.state.lock().unwrap().config.ml_telemetry_enabled);

        app.setup_dirty = false;
        let (out, _) = app.run_command("/mltelem audio on");
        assert!(matches!(out, CommandOutcome::Notice(_)));
        assert!(app.setup_dirty);
        assert!(ctrl.state.lock().unwrap().config.ml_telemetry_include_audio);

        app.setup_dirty = false;
        app.apply_setup_text_edit(SetupField::MlTelemetryUrl, "http://localhost.evil.com/v1");
        assert!(!app.setup_dirty);
        assert_eq!(
            ctrl.state.lock().unwrap().config.ml_telemetry_url,
            ohf_app::config::DEFAULT_ML_TELEMETRY_URL
        );

        // /acm sets config.acm_mode, marks setup_dirty, and rejects unknown modes.
        app.setup_dirty = false;
        let (out, _) = app.run_command("/acm shadow");
        assert!(matches!(out, CommandOutcome::Notice(_)));
        assert!(app.setup_dirty);
        assert_eq!(ctrl.state.lock().unwrap().config.acm_mode, "shadow");

        let (out_bad, _) = app.run_command("/acm turbo");
        assert!(matches!(out_bad, CommandOutcome::Error(_)));

        // /busyml sets config.busy_ml_mode, marks setup_dirty, and rejects unknown modes.
        app.setup_dirty = false;
        let (out_b, _) = app.run_command("/busyml shadow");
        assert!(matches!(out_b, CommandOutcome::Notice(_)));
        assert!(app.setup_dirty);
        assert_eq!(ctrl.state.lock().unwrap().config.busy_ml_mode, "shadow");

        let (out_b_ml, _) = app.run_command("/busyml ml");
        assert!(matches!(out_b_ml, CommandOutcome::Notice(_)));
        assert_eq!(ctrl.state.lock().unwrap().config.busy_ml_mode, "ml");

        let (out_b_bad, _) = app.run_command("/busyml turbo");
        assert!(matches!(out_b_bad, CommandOutcome::Error(_)));

        // /solar set + /advise work offline using config.grid and active bandplan profile.
        ctrl.state.lock().unwrap().config.grid = "CN85kc".into();
        let (out_s, _) = app.run_command("/solar set 160 2.0");
        assert!(matches!(out_s, CommandOutcome::Notice(_)));
        let (out_s_bad, _) = app.run_command("/solar set 999 2.0");
        assert!(matches!(out_s_bad, CommandOutcome::Error(_)));
        let (out_a, _) = app.run_command("/advise EM12");
        assert!(matches!(out_a, CommandOutcome::Notice(_)));
        assert!(ctrl.state.lock().unwrap().band_advisor_report.is_some());
        let (out_a_bad, _) = app.run_command("/advise ZZ99BAD");
        assert!(matches!(out_a_bad, CommandOutcome::Error(_)));

        // /igate directory on|off toggles ohfd_directory_enabled, marks setup_dirty, and Setup validates station URL.
        app.setup_dirty = false;
        assert!(!ctrl.state.lock().unwrap().config.ohfd_directory_enabled);
        let (out_dir, _) = app.run_command("/igate directory on");
        assert!(matches!(out_dir, CommandOutcome::Notice(_)));
        assert!(app.setup_dirty);
        assert!(ctrl.state.lock().unwrap().config.ohfd_directory_enabled);
        app.apply_setup_text_edit(SetupField::OhfdDirectoryWebUrl, "http://insecure.example");
        assert!(ctrl.state.lock().unwrap().config.ohfd_directory_web_url.is_empty());
        app.apply_setup_text_edit(SetupField::OhfdDirectoryWebUrl, "https://nt7s.com");
        assert_eq!(
            ctrl.state.lock().unwrap().config.ohfd_directory_web_url,
            "https://nt7s.com"
        );

        // SetupField::KenwoodPttMode lets TUI operators select CAT DATA (TX1;/RX;) directly.
        ctrl.state.lock().unwrap().config.ptt_kind = PttKind::Kenwood;
        ctrl.state.lock().unwrap().config.kenwood_ptt_mode = "cat".into();
        app.setup_dirty = false;
        assert_eq!(
            SetupField::KenwoodPttMode.value_from(&ctrl.state.lock().unwrap().config),
            "CAT (TX;/RX;)"
        );
        app.activate_setup_field(SetupField::KenwoodPttMode);
        assert!(app.setup_dirty);
        assert_eq!(ctrl.state.lock().unwrap().config.kenwood_ptt_mode, "cat_data");
        assert_eq!(
            SetupField::KenwoodPttMode.value_from(&ctrl.state.lock().unwrap().config),
            "CAT DATA (TX1;/RX;)"
        );
        app.activate_setup_field(SetupField::KenwoodPttMode);
        assert_eq!(ctrl.state.lock().unwrap().config.kenwood_ptt_mode, "rts");
        app.activate_setup_field(SetupField::KenwoodPttMode);
        assert_eq!(ctrl.state.lock().unwrap().config.kenwood_ptt_mode, "dtr");
        app.activate_setup_field(SetupField::KenwoodPttMode);
        assert_eq!(ctrl.state.lock().unwrap().config.kenwood_ptt_mode, "cat");

        // SetupField::KenwoodRtsHigh toggles explicit RTS high for TS-590S/SG in TUI Setup.
        app.setup_dirty = false;
        assert_eq!(
            SetupField::KenwoodRtsHigh.value_from(&ctrl.state.lock().unwrap().config),
            "OFF"
        );
        app.activate_setup_field(SetupField::KenwoodRtsHigh);
        assert!(app.setup_dirty);
        assert!(ctrl.state.lock().unwrap().config.kenwood_rts_high);
        assert_eq!(
            SetupField::KenwoodRtsHigh.value_from(&ctrl.state.lock().unwrap().config),
            "ON"
        );

        // Same-port RTS PTT locks out toggling KenwoodRtsHigh so the hidden flag isn't mutated silently.
        {
            let mut st = ctrl.state.lock().unwrap();
            st.config.kenwood_ptt_mode = "rts".into();
            st.config.kenwood_ptt_port.clear();
            st.config.kenwood_rts_high = false;
        }
        app.setup_dirty = false;
        assert_eq!(
            SetupField::KenwoodRtsHigh.value_from(&ctrl.state.lock().unwrap().config),
            "OFF (same-port RTS PTT)"
        );
        app.activate_setup_field(SetupField::KenwoodRtsHigh);
        assert!(!app.setup_dirty);
        assert!(!ctrl.state.lock().unwrap().config.kenwood_rts_high);
    }
}
