//! Persistent client & station configuration (`client.toml`).

use std::fs;
use std::path::PathBuf;
use directories::ProjectDirs;
use ohf_proto::{
    DEFAULT_API_PORT, DEFAULT_TELEMETRY_PORT, DEFAULT_WINLINK_CTRL_PORT, DEFAULT_WINLINK_DATA_PORT,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonMode {
    /// GUI spawns and supervises a local `ohf-modemd` / `ohf-daemon` child process.
    ManagedLocal,
    /// GUI connects to an already-running local or LAN daemon (`host:api_port`).
    Remote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PttKind {
    Vox,
    Flrig,
    Rigctld,
    Civ,
    Rts,
    Dtr,
}

impl PttKind {
    pub fn cli_name(self) -> &'static str {
        match self {
            Self::Vox => "vox",
            Self::Flrig => "flrig",
            Self::Rigctld => "rigctld",
            Self::Civ => "civ",
            Self::Rts => "rts",
            Self::Dtr => "dtr",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Vox => "VOX / SignaLink",
            Self::Flrig => "FLRIG (XML-RPC)",
            Self::Rigctld => "Hamlib rigctld",
            Self::Civ => "Icom CI-V Serial",
            Self::Rts => "Serial RTS",
            Self::Dtr => "Serial DTR",
        }
    }
}

/// A one-click starting point for the managed rigctld fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RigctldPreset {
    pub label: &'static str,
    pub model: u32,
    pub rig_path: &'static str,
    pub serial_speed: u32,
}

pub const RIGCTLD_PRESETS: [RigctldPreset; 1] = [RigctldPreset {
    label: "FlexRadio SmartSDR CAT (TCP)",
    model: 2036,
    rig_path: "127.0.0.1:60000",
    serial_speed: 0,
}];

/// Hamlib's built-in test rigs (1 = Dummy, 6 = Dummy without VFO). Neither is a real radio.
pub fn is_hamlib_dummy_model(model: i64) -> bool {
    model == 1 || model == 6
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColormapKind {
    ClassicSdr,
    Viridis,
    Inferno,
    AmberMono,
}

impl ColormapKind {
    pub const ALL: [Self; 4] = [Self::ClassicSdr, Self::Viridis, Self::Inferno, Self::AmberMono];

    pub fn label(self) -> &'static str {
        match self {
            Self::ClassicSdr => "Classic SDR",
            Self::Viridis => "Viridis",
            Self::Inferno => "Inferno",
            Self::AmberMono => "Amber Mono",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientConfig {
    pub first_run_complete: bool,
    pub daemon_mode: DaemonMode,
    /// Optional explicit daemon binary path (auto-discovers `ohf-modemd` / `ohf-daemon` if empty).
    pub daemon_cmd: String,
    pub remote_host: String,
    pub remote_api_port: u16,
    pub remote_telemetry_port: u16,

    // Station identity
    pub callsign: String,
    pub grid: String,
    pub pwr_dbm: u8,
    pub beacon_interval_sec: f64,
    pub beacon_caps: u8,

    // Audio & rig
    pub audio_backend: String,
    pub audio_in: String,
    pub audio_out: String,
    pub tx_gain: f32,
    pub ptt_kind: PttKind,
    pub flrig_host: String,
    pub flrig_port: u16,
    pub rigctld_host: String,
    pub rigctld_port: u16,
    /// Let the daemon start and stop the bundled `hamlib/rigctld` itself (off = use a rigctld you run).
    pub rigctld_managed: bool,
    /// Hamlib model for the managed rigctld (2036 = FlexRadio SmartSDR CAT).
    pub rigctld_model: u32,
    /// Rig path for the managed rigctld: COM port, /dev/tty*, or host:port (SmartSDR CAT TCP).
    pub rigctld_rig_path: String,
    /// Serial baud for the managed rigctld (0 = Hamlib default; unused for TCP rigs).
    pub rigctld_serial_speed: u32,
    /// BUSY detector sensitivity: "normal" (defaults) or "low" (+3 dB thresholds, 7-of-9 hops).
    #[serde(default = "default_busy_sensitivity")]
    pub busy_sensitivity: String,
    /// Advanced: extra dB added to the BUSY thresholds on top of the preset.
    #[serde(default)]
    pub busy_threshold_offset_db: f32,
    /// Drop transmissions held by BUSY / TX Hold after this many seconds (0 = never, opt-in).
    #[serde(default = "default_busy_hold_timeout")]
    pub busy_hold_timeout_sec: f32,
    pub serial_port: String,
    pub civ_port: String,
    pub civ_baud: u32,
    pub civ_addr: String,
    pub manual_freq_hz: f64,

    // Mode & protocol
    pub initial_gear: String,
    pub max_gear: String,
    pub narrow_only: bool,
    pub narrow_slots_enabled: bool,
    pub monitor_dgrams: bool,

    // Winlink / Inbox / Logs
    pub winlink_enabled: bool,
    pub winlink_ctrl_port: u16,
    pub winlink_data_port: u16,
    pub rx_dir: String,
    pub log_dir: String,
    pub save_failed_wavs: bool,
    pub adif_log_path: String,

    // QSL card templates & station card defaults
    pub qsl_templates_dir: String,
    pub qsl_sent_dir: String,
    pub qsl_selected_template: String,
    pub qsl_operator: String,
    pub qsl_qth: String,
    pub qsl_url: String,
    pub qsl_rig: String,
    pub qsl_pwr: String,
    pub qsl_ant: String,
    pub qsl_remarks: String,
    pub qsl_card_prefix: String,
    pub qsl_card_counter: u32,
    pub qsl_tnx: bool,

    // Auto-CQ defaults
    pub auto_cq_interval_sec: u32,
    pub auto_cq_timeout_min: u32,
    pub auto_cq_stop_on_reply: bool,

    // High-refresh SDR display settings
    pub waterfall_fps: u16,
    pub ref_level_db: f32,
    pub dyn_range_db: f32,
    pub colormap: ColormapKind,
    pub spectrum_avg: f32,
    pub peak_hold: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        let base_data = ProjectDirs::from("org", "open-hf-2800", "open-hf-2800")
            .map(|p| p.data_local_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            first_run_complete: false,
            daemon_mode: DaemonMode::ManagedLocal,
            daemon_cmd: String::new(),
            remote_host: "127.0.0.1".into(),
            remote_api_port: DEFAULT_API_PORT,
            remote_telemetry_port: DEFAULT_TELEMETRY_PORT,
            callsign: "N0CALL".into(),
            grid: String::new(),
            pwr_dbm: 40,
            beacon_interval_sec: 0.0,
            beacon_caps: ohf_proto::beacon_caps::WIDE,
            audio_backend: "sounddevice".into(),
            audio_in: String::new(),
            audio_out: String::new(),
            tx_gain: 0.50,
            ptt_kind: PttKind::Vox,
            flrig_host: "127.0.0.1".into(),
            flrig_port: 12345,
            rigctld_host: "127.0.0.1".into(),
            rigctld_port: 4532,
            rigctld_managed: false,
            rigctld_model: RIGCTLD_PRESETS[0].model,
            rigctld_rig_path: RIGCTLD_PRESETS[0].rig_path.into(),
            rigctld_serial_speed: 0,
            busy_sensitivity: default_busy_sensitivity(),
            busy_threshold_offset_db: 0.0,
            busy_hold_timeout_sec: default_busy_hold_timeout(),
            serial_port: "/dev/ttyUSB0".into(),
            civ_port: "/dev/ttyUSB0".into(),
            civ_baud: 19200,
            civ_addr: "0x94".into(),
            manual_freq_hz: 14_115_000.0,
            initial_gear: "G2".into(),
            max_gear: "G7".into(),
            narrow_only: false,
            narrow_slots_enabled: true,
            monitor_dgrams: true,
            winlink_enabled: true,
            winlink_ctrl_port: DEFAULT_WINLINK_CTRL_PORT,
            winlink_data_port: DEFAULT_WINLINK_DATA_PORT,
            rx_dir: base_data.join("inbox").to_string_lossy().into_owned(),
            log_dir: base_data.join("logs").to_string_lossy().into_owned(),
            save_failed_wavs: true,
            adif_log_path: base_data.join("ohf_qso_log.adi").to_string_lossy().into_owned(),
            qsl_templates_dir: base_data.join("qsl_templates").to_string_lossy().into_owned(),
            qsl_sent_dir: base_data.join("qsl_sent").to_string_lossy().into_owned(),
            qsl_selected_template: "default_open_hf_2800.txt".into(),
            qsl_operator: String::new(),
            qsl_qth: String::new(),
            qsl_url: String::new(),
            qsl_rig: String::new(),
            qsl_pwr: String::new(),
            qsl_ant: String::new(),
            qsl_remarks: "Thanks for the QSO on open-hf-2800! 73!".into(),
            qsl_card_prefix: "BETA".into(),
            qsl_card_counter: 1,
            qsl_tnx: false,
            auto_cq_interval_sec: 45,
            auto_cq_timeout_min: 30,
            auto_cq_stop_on_reply: true,
            waterfall_fps: 60,
            ref_level_db: -5.0,
            dyn_range_db: 95.0,
            colormap: ColormapKind::ClassicSdr,
            spectrum_avg: 0.35,
            peak_hold: true,
        }
    }
}

fn sanitize_profile(name: &str) -> String {
    name.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

fn default_busy_sensitivity() -> String {
    "normal".to_string()
}

fn default_busy_hold_timeout() -> f32 {
    30.0
}

impl ClientConfig {
    pub fn default_for_profile(profile: Option<&str>) -> Self {
        let mut cfg = Self::default();
        if let Some(raw) = profile {
            let p = sanitize_profile(raw);
            if !p.is_empty() {
                let base_data = ProjectDirs::from("org", "open-hf-2800", "open-hf-2800")
                    .map(|d| d.data_local_dir().to_path_buf())
                    .unwrap_or_else(|| PathBuf::from("."));
                cfg.winlink_enabled = false;
                cfg.rx_dir = base_data.join(format!("inbox_{p}")).to_string_lossy().into_owned();
                cfg.log_dir = base_data.join(format!("logs_{p}")).to_string_lossy().into_owned();
            }
        }
        cfg
    }

    pub fn config_path() -> PathBuf {
        Self::config_path_for(None)
    }

    pub fn config_path_for(profile: Option<&str>) -> PathBuf {
        let fname = match profile.map(sanitize_profile) {
            Some(p) if !p.is_empty() => format!("client_{p}.toml"),
            _ => "client.toml".to_owned(),
        };
        if let Some(dirs) = ProjectDirs::from("org", "open-hf-2800", "open-hf-2800") {
            dirs.config_dir().join(fname)
        } else {
            PathBuf::from(fname)
        }
    }

    pub fn load() -> Self {
        Self::load_profile(None)
    }

    pub fn load_profile(profile: Option<&str>) -> Self {
        let path = Self::config_path_for(profile);
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(cfg) = toml::from_str::<Self>(&raw) {
                return cfg;
            }
        }
        Self::default_for_profile(profile)
    }

    pub fn save(&self) -> Result<PathBuf, std::io::Error> {
        self.save_profile(None)
    }

    pub fn save_profile(&self, profile: Option<&str>) -> Result<PathBuf, std::io::Error> {
        let path = Self::config_path_for(profile);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = toml::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        fs::write(&path, body)?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_client_toml_without_new_fields_still_loads() {
        let raw = "ptt_kind = \"rigctld\"\naudio_in = \"13\"\naudio_out = \"51\"\nrigctld_port = 4532\n";
        let cfg: ClientConfig = toml::from_str(raw).unwrap();
        assert_eq!(cfg.audio_in, "13");
        assert!(!cfg.rigctld_managed, "managed rigctld must stay opt-in for existing setups");
        assert_eq!(cfg.rigctld_model, 2036);
        assert_eq!(cfg.rigctld_rig_path, "127.0.0.1:60000");
    }

    #[test]
    fn dummy_models_are_flagged() {
        assert!(is_hamlib_dummy_model(1));
        assert!(is_hamlib_dummy_model(6));
        assert!(!is_hamlib_dummy_model(2036));
    }
}
