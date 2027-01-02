//! Optional `client.toml` configuration file loader (`--config` / `--portable`) and
//! `--tnc-data-port` auto-defaulting for headless `ohf-modemd` deployments (Issue #150).
//!
//! Lets operators configure a station once in `ohf-gui` / `ohf-tui` (or edit a `client.toml`
//! directly) and launch `ohf-modemd --config path/to/client.toml` or `ohf-modemd --portable`,
//! while allowing any explicit CLI flag to override the corresponding config-file field.

use std::fs;
use std::path::{Path, PathBuf};

use clap::parser::ValueSource;
use clap::ArgMatches;
use serde::Deserialize;

use crate::Cli;

/// Default OHFD Skimmer Directory URL matching `ohf-app::config::DEFAULT_OHFD_DIRECTORY_URL`.
const DEFAULT_OHFD_DIRECTORY_URL: &str = "https://ohfd.org";

/// Subset of `ohf-app`'s `ClientConfig` (`client.toml`) relevant to `ohf-modemd`.
///
/// Every field is `Option<T>` so absent keys preserve `ohf-modemd`'s built-in CLI defaults,
/// while GUI-only keys in `client.toml` (colors, QSL card fields, Auto-CQ, etc.) are ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct DaemonFileConfig {
    // Station identity
    pub callsign: Option<String>,
    pub grid: Option<String>,
    pub pwr_dbm: Option<u8>,
    pub beacon_interval_sec: Option<f64>,

    // Audio & rig
    pub audio_backend: Option<String>,
    pub audio_in: Option<String>,
    pub audio_out: Option<String>,
    pub tx_gain: Option<f64>,
    pub ptt_kind: Option<String>,
    pub flrig_host: Option<String>,
    pub flrig_port: Option<u16>,
    pub rigctld_host: Option<String>,
    pub rigctld_port: Option<u16>,
    pub rigctld_managed: Option<bool>,
    pub rigctld_model: Option<u32>,
    pub rigctld_rig_path: Option<String>,
    pub rigctld_serial_speed: Option<u32>,
    pub busy_sensitivity: Option<String>,
    pub busy_threshold_offset_db: Option<f64>,
    pub tx_expire_sec: Option<f64>,
    pub serial_port: Option<String>,
    pub civ_port: Option<String>,
    pub civ_baud: Option<u32>,
    pub civ_addr: Option<String>,
    pub kenwood_port: Option<String>,
    pub kenwood_baud: Option<u32>,
    pub kenwood_ptt_mode: Option<String>,
    pub kenwood_ptt_port: Option<String>,
    pub kenwood_rts_high: Option<bool>,
    pub manual_freq_hz: Option<f64>,

    // Mode & protocol
    pub initial_gear: Option<String>,
    pub max_gear: Option<String>,
    pub narrow_only: Option<bool>,
    pub narrow_slots_enabled: Option<bool>,
    pub monitor_dgrams: Option<bool>,
    pub cw_id_enabled: Option<bool>,
    pub bandplan_profile_id: Option<String>,
    pub enforce_bandplan: Option<bool>,
    pub default_talkgroups: Option<Vec<String>>,
    pub qsy_auto_same_band: Option<bool>,
    pub qsy_auto_bands: Option<Vec<String>>,

    // Winlink / KISS / Daemon IPC / Inbox / Logs / Display
    pub api_port: Option<u16>,
    pub telemetry_port: Option<i32>,
    pub winlink_enabled: Option<bool>,
    pub winlink_ctrl_port: Option<u16>,
    pub winlink_data_port: Option<u16>,
    pub tnc_vara_version: Option<String>,
    pub kiss_enabled: Option<bool>,
    pub kiss_port: Option<u16>,
    pub rx_dir: Option<String>,
    pub log_dir: Option<String>,
    pub save_failed_wavs: Option<bool>,
    pub max_failed_wavs: Option<usize>,
    pub waterfall_fps: Option<u16>,

    // PSKReporter
    pub pskreporter_enabled: Option<bool>,
    pub pskreporter_antenna: Option<String>,
    pub pskreporter_rig: Option<String>,
    pub pskreporter_host: Option<String>,
    pub pskreporter_port: Option<u16>,
    pub pskreporter_mode: Option<String>,
    pub pskreporter_include_hdr_only: Option<bool>,

    // OHFD / iGate / Directory
    pub ohfd_enabled: Option<bool>,
    pub ohfd_center_hz: Option<f32>,
    pub aprs_igate_enabled: Option<bool>,
    pub aprs_host: Option<String>,
    pub aprs_port: Option<u16>,
    pub sondehub_enabled: Option<bool>,
    pub pskreporter_ohfd_enabled: Option<bool>,
    pub ohfd_directory_enabled: Option<bool>,
    pub ohfd_directory_url: Option<String>,
    pub ohfd_directory_web_url: Option<String>,
    pub ohfd_directory_no_spots: Option<bool>,
    pub ohfd_ack_gateway: Option<bool>,
    pub ohfd_ack_max_per_hour: Option<u32>,
    pub ohfd_ack_tx_backoff_db: Option<f64>,

    // ML telemetry & policy modes
    pub ml_telemetry_enabled: Option<bool>,
    pub ml_telemetry_include_audio: Option<bool>,
    pub ml_telemetry_url: Option<String>,
    pub acm_mode: Option<String>,
    pub busy_ml_mode: Option<String>,

    // Unattended ACDS Responder / BBS host
    pub unattended: Option<bool>,
    pub responder_enabled: Option<bool>,
    pub responder_note: Option<String>,
    pub responder_max_wide_sec: Option<u64>,
    pub responder_max_narrow_sec: Option<u64>,
    pub responder_idle_sec: Option<u64>,
    pub responder_schedule: Option<String>,
    pub responder_nodes_url: Option<String>,
    pub responder_wx_file: Option<String>,
}

#[inline]
fn is_cli_set(matches: &ArgMatches, id: &str) -> bool {
    matches.value_source(id) == Some(ValueSource::CommandLine)
}

#[inline]
fn is_cli_pair_set(matches: &ArgMatches, pos_id: &str, neg_id: &str) -> bool {
    is_cli_set(matches, pos_id) || is_cli_set(matches, neg_id)
}

fn ptt_uses_cat_dial_freq(backend: &str, ptt: &str) -> bool {
    if backend.trim().eq_ignore_ascii_case("udp") {
        return false;
    }
    matches!(
        ptt.trim().to_ascii_lowercase().as_str(),
        "flrig" | "rigctld" | "civ" | "kenwood"
    )
}

fn resolve_config_dir_path(raw: &str, cfg_dir: Option<&Path>) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        return trimmed.to_owned();
    }
    if let Some(base) = cfg_dir {
        if !base.as_os_str().is_empty() {
            return base.join(p).to_string_lossy().into_owned();
        }
    }
    trimmed.to_owned()
}

/// Resolve the `client.toml` path from `--config` / `--portable`.
///
/// Explicit `--config <PATH>` always takes precedence over `--portable`.
pub(crate) fn resolve_config_path(
    explicit: Option<&Path>,
    portable: bool,
    exe_dir: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    if let Some(p) = explicit {
        return Ok(Some(p.to_path_buf()));
    }
    if portable {
        let dir = exe_dir.ok_or_else(|| {
            "Cannot locate executable directory for --portable (pass --config <PATH> explicitly)"
                .to_owned()
        })?;
        let candidate = dir.join("client.toml");
        if !candidate.is_file() {
            return Err(format!(
                "--portable config file not found: {} (create it via ohf-gui --portable or pass --config <PATH>)",
                candidate.display()
            ));
        }
        return Ok(Some(candidate));
    }
    Ok(None)
}

/// Result of applying `--config` / `--portable` and port defaults.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct AppliedConfig {
    pub path: Option<PathBuf>,
    /// True when `--api-port` was explicitly passed on the CLI or `api_port` was set in `client.toml`.
    pub api_port_explicit: bool,
    /// True when `--telemetry-port` was explicitly passed on the CLI or `telemetry_port` was set in `client.toml`.
    pub telemetry_port_explicit: bool,
}

/// Apply `--config` / `--portable` settings (with explicit CLI flags winning) and resolve
/// `--tnc-data-port` auto-default (`tnc_ctrl_port + 1` when `--tnc-ctrl-port` is explicitly set
/// without `--tnc-data-port`, Issue #150).
pub(crate) fn apply_config_and_port_defaults(
    cli: &mut Cli,
    matches: &ArgMatches,
    exe_dir: Option<&Path>,
) -> Result<AppliedConfig, String> {
    let cfg_path = resolve_config_path(cli.config.as_deref(), cli.portable, exe_dir)?;
    let portable_mode = cli.config.is_none() && cli.portable;
    let mut cfg_set_ctrl_without_data = false;
    let mut api_port_explicit = is_cli_set(matches, "api_port");
    let mut telemetry_port_explicit = is_cli_set(matches, "telemetry_port");

    if let Some(ref path) = cfg_path {
        let raw = fs::read_to_string(path).map_err(|e| {
            format!("Failed to read config file {}: {e}", path.display())
        })?;
        let cfg: DaemonFileConfig = toml::from_str(&raw).map_err(|e| {
            format!("Failed to parse TOML config file {}: {e}", path.display())
        })?;
        let cfg_dir = path.parent().filter(|p| !p.as_os_str().is_empty());
        if cfg.api_port.is_some() {
            api_port_explicit = true;
        }
        if cfg.telemetry_port.is_some() {
            telemetry_port_explicit = true;
        }
        apply_file_config(
            cli,
            matches,
            &cfg,
            cfg_dir,
            portable_mode,
            &mut cfg_set_ctrl_without_data,
        )?;
    }

    // Issue #150: when `--tnc-ctrl-port` is explicitly passed on the CLI (or set in client.toml
    // without a companion `winlink_data_port`) and `--tnc-data-port` was NOT explicitly passed,
    // default the data port to `tnc_ctrl_port + 1` so multi-instance BPQ32 / Winlink gateways
    // do not collide on TCP 8301.
    let cli_ctrl_set = is_cli_set(matches, "tnc_ctrl_port");
    let cli_data_set = is_cli_set(matches, "tnc_data_port");
    if (cli_ctrl_set || cfg_set_ctrl_without_data) && !cli_data_set && cli.tnc_ctrl_port > 0 {
        cli.tnc_data_port = cli.tnc_ctrl_port.checked_add(1).ok_or_else(|| {
            "--tnc-ctrl-port 65535 cannot auto-derive --tnc-data-port; pass --tnc-data-port explicitly"
                .to_owned()
        })?;
    }

    Ok(AppliedConfig {
        path: cfg_path,
        api_port_explicit,
        telemetry_port_explicit,
    })
}

fn apply_file_config(
    cli: &mut Cli,
    matches: &ArgMatches,
    cfg: &DaemonFileConfig,
    cfg_dir: Option<&Path>,
    portable_mode: bool,
    cfg_set_ctrl_without_data: &mut bool,
) -> Result<(), String> {
    // Station identity (skip unconfigured placeholder `N0CALL`, matching `ClientConfig::has_configured_callsign`)
    if !is_cli_set(matches, "callsign") {
        if let Some(ref v) = cfg.callsign {
            let trimmed = v.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("N0CALL") {
                cli.callsign = trimmed.to_ascii_uppercase();
            }
        }
    }
    if !is_cli_set(matches, "grid") {
        if let Some(ref v) = cfg.grid {
            cli.grid = v.trim().to_owned();
        }
    }
    if !is_cli_set(matches, "pwr_dbm") {
        if let Some(v) = cfg.pwr_dbm {
            cli.pwr_dbm = v;
        }
    }
    if !is_cli_set(matches, "beacon_interval") {
        if let Some(v) = cfg.beacon_interval_sec {
            if v.is_finite() && v >= 0.0 {
                cli.beacon_interval = v;
            }
        }
    }

    // Audio & rig
    if !is_cli_set(matches, "backend") {
        if let Some(ref v) = cfg.audio_backend {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                cli.backend = trimmed.to_owned();
            }
        }
    }
    if !is_cli_set(matches, "audio_in") && !is_cli_set(matches, "source") {
        if let Some(ref v) = cfg.audio_in {
            cli.audio_in = v.trim().to_owned();
        }
    }
    if !is_cli_set(matches, "audio_out") && !is_cli_set(matches, "sink") {
        if let Some(ref v) = cfg.audio_out {
            cli.audio_out = v.trim().to_owned();
        }
    }
    if !is_cli_set(matches, "tx_gain") {
        if let Some(v) = cfg.tx_gain {
            if v.is_finite() {
                cli.tx_gain = v.clamp(0.05, 1.0);
            }
        }
    }
    if !is_cli_set(matches, "ptt") {
        if let Some(ref v) = cfg.ptt_kind {
            let norm = v.trim().to_ascii_lowercase();
            if matches!(
                norm.as_str(),
                "vox" | "flrig" | "rigctld" | "civ" | "kenwood" | "rts" | "dtr"
            ) {
                cli.ptt = norm;
            } else if !norm.is_empty() {
                return Err(format!(
                    "Invalid ptt_kind {v:?} in config file (expected one of: vox, flrig, rigctld, civ, kenwood, rts, dtr)"
                ));
            }
        }
    }
    if !is_cli_set(matches, "flrig_host") {
        if let Some(ref v) = cfg.flrig_host {
            if !v.trim().is_empty() {
                cli.flrig_host = v.trim().to_owned();
            }
        }
    }
    if !is_cli_set(matches, "flrig_port") {
        if let Some(v) = cfg.flrig_port {
            cli.flrig_port = v;
        }
    }
    if !is_cli_set(matches, "rigctld_managed") {
        if let Some(v) = cfg.rigctld_managed {
            cli.rigctld_managed = v;
        }
    }
    if !is_cli_set(matches, "rigctld_host") {
        if cli.rigctld_managed {
            cli.rigctld_host = "127.0.0.1".to_owned();
        } else if let Some(ref v) = cfg.rigctld_host {
            if !v.trim().is_empty() {
                cli.rigctld_host = v.trim().to_owned();
            }
        }
    }
    if !is_cli_set(matches, "rigctld_port") {
        if let Some(v) = cfg.rigctld_port {
            cli.rigctld_port = v;
        }
    }
    if !is_cli_set(matches, "rigctld_model") {
        if let Some(v) = cfg.rigctld_model {
            cli.rigctld_model = v;
        }
    }
    if !is_cli_set(matches, "rigctld_rig_path") {
        if let Some(ref v) = cfg.rigctld_rig_path {
            cli.rigctld_rig_path = v.trim().to_owned();
        }
    }
    if !is_cli_set(matches, "rigctld_serial_speed") {
        if let Some(v) = cfg.rigctld_serial_speed {
            cli.rigctld_serial_speed = v;
        }
    }
    if !is_cli_set(matches, "serial_port") {
        if let Some(ref v) = cfg.serial_port {
            if !v.trim().is_empty() {
                cli.serial_port = v.trim().to_owned();
            }
        }
    }
    if !is_cli_set(matches, "civ_port") {
        if let Some(ref v) = cfg.civ_port {
            if !v.trim().is_empty() {
                cli.civ_port = v.trim().to_owned();
            }
        }
    }
    if !is_cli_set(matches, "civ_baud") {
        if let Some(v) = cfg.civ_baud {
            cli.civ_baud = v;
        }
    }
    if !is_cli_set(matches, "civ_addr") {
        if let Some(ref v) = cfg.civ_addr {
            if !v.trim().is_empty() {
                cli.civ_addr = v.trim().to_owned();
            }
        }
    }
    if !is_cli_set(matches, "kenwood_port") {
        if let Some(ref v) = cfg.kenwood_port {
            if !v.trim().is_empty() {
                cli.kenwood_port = v.trim().to_owned();
            }
        }
    }
    if !is_cli_set(matches, "kenwood_baud") {
        if let Some(v) = cfg.kenwood_baud {
            cli.kenwood_baud = v;
        }
    }
    if !is_cli_set(matches, "kenwood_ptt_mode") {
        if let Some(ref v) = cfg.kenwood_ptt_mode {
            if !v.trim().is_empty() {
                let mode = ohf_rig::KenwoodPttMode::parse(v).map_err(|e| {
                    format!("Invalid kenwood_ptt_mode in config file: {e}")
                })?;
                cli.kenwood_ptt_mode = mode.as_cli_str().to_owned();
            }
        }
    }
    if !is_cli_set(matches, "kenwood_ptt_port") {
        if let Some(ref v) = cfg.kenwood_ptt_port {
            cli.kenwood_ptt_port = v.trim().to_owned();
        }
    }
    if !is_cli_set(matches, "kenwood_rts_high") {
        if let Some(v) = cfg.kenwood_rts_high {
            cli.kenwood_rts_high = v;
        }
    }
    if !is_cli_set(matches, "freq_hz") && !ptt_uses_cat_dial_freq(&cli.backend, &cli.ptt) {
        if let Some(v) = cfg.manual_freq_hz {
            if v.is_finite() && v > 0.0 {
                cli.freq_hz = v;
            }
        }
    }

    // BUSY & TX expiry
    if !is_cli_set(matches, "busy_sensitivity") {
        if let Some(ref v) = cfg.busy_sensitivity {
            let trimmed = v.trim().to_ascii_lowercase();
            if !trimmed.is_empty() {
                cli.busy_sensitivity = trimmed;
            }
        }
    }
    if !is_cli_set(matches, "busy_threshold_offset_db") {
        if let Some(v) = cfg.busy_threshold_offset_db {
            if v.is_finite() {
                cli.busy_threshold_offset_db = v;
            }
        }
    }
    if !is_cli_set(matches, "tx_expire_sec") {
        if let Some(v) = cfg.tx_expire_sec {
            if v.is_finite() && v >= 1.0 {
                cli.tx_expire_sec = v.min(86_400.0);
            }
        }
    }

    // Mode & protocol
    if !is_cli_set(matches, "initial_gear") {
        if let Some(ref v) = cfg.initial_gear {
            if !v.trim().is_empty() {
                cli.initial_gear = v.trim().to_owned();
            }
        }
    }
    if !is_cli_set(matches, "max_gear") {
        if let Some(ref v) = cfg.max_gear {
            if !v.trim().is_empty() {
                cli.max_gear = v.trim().to_owned();
            }
        }
    }
    if !is_cli_set(matches, "narrow_only") {
        if let Some(v) = cfg.narrow_only {
            cli.narrow_only = v;
        }
    }
    if !is_cli_set(matches, "narrow_slots") && cfg.narrow_slots_enabled == Some(true) {
        cli.narrow_slots = "default".to_owned();
    }
    if !is_cli_set(matches, "monitor") {
        if let Some(v) = cfg.monitor_dgrams {
            cli.monitor = v;
        }
    }
    if !is_cli_pair_set(matches, "cw_id", "no_cw_id") {
        if let Some(v) = cfg.cw_id_enabled {
            cli.cw_id = v;
            cli.no_cw_id = !v;
        }
    }
    if !is_cli_set(matches, "profile") {
        if let Some(ref v) = cfg.bandplan_profile_id {
            if !v.trim().is_empty() {
                cli.profile = v.trim().to_owned();
            }
        }
    }
    if !is_cli_set(matches, "enforce_bandplan") {
        if let Some(v) = cfg.enforce_bandplan {
            cli.enforce_bandplan = v;
        }
    }
    if !is_cli_set(matches, "talkgroups") {
        if let Some(ref v) = cfg.default_talkgroups {
            cli.talkgroups = v
                .iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
        }
    }
    if !is_cli_set(matches, "no_qsy_auto_same_band") {
        if let Some(v) = cfg.qsy_auto_same_band {
            cli.no_qsy_auto_same_band = !v;
        }
    }
    if !is_cli_set(matches, "auto_bands") {
        if let Some(ref v) = cfg.qsy_auto_bands {
            cli.auto_bands = v
                .iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
        }
    }

    // Daemon API / Telemetry ports (optional headless overrides in client.toml, Issue #155)
    if !is_cli_set(matches, "api_port") {
        if let Some(p) = cfg.api_port {
            cli.api_port = p;
        }
    }
    if !is_cli_set(matches, "telemetry_port") {
        if let Some(p) = cfg.telemetry_port {
            if !(-1..=65535).contains(&p) {
                return Err(format!(
                    "Invalid telemetry_port {p} in config file (expected -1 to disable, 0 for ephemeral, or 1..=65535)"
                ));
            }
            cli.telemetry_port = p;
        }
    }

    // Winlink TNC & KISS
    let winlink_on = cfg.winlink_enabled.unwrap_or(true);
    if !winlink_on {
        if !is_cli_set(matches, "tnc_ctrl_port") {
            cli.tnc_ctrl_port = 0;
        }
    } else {
        if !is_cli_set(matches, "tnc_ctrl_port") {
            if let Some(p) = cfg.winlink_ctrl_port {
                cli.tnc_ctrl_port = p;
                if cfg.winlink_data_port.is_none() {
                    *cfg_set_ctrl_without_data = true;
                }
            }
        }
        if !is_cli_set(matches, "tnc_data_port") {
            if let Some(p) = cfg.winlink_data_port {
                cli.tnc_data_port = p;
            }
        }
    }
    if !is_cli_set(matches, "tnc_vara_version") {
        if let Some(ref v) = cfg.tnc_vara_version {
            cli.tnc_vara_version = v.trim().to_owned();
        }
    }

    if !is_cli_set(matches, "kiss_port") {
        match cfg.kiss_enabled {
            Some(false) => cli.kiss_port = 0,
            Some(true) => {
                cli.kiss_port = cfg
                    .kiss_port
                    .filter(|&p| p > 0)
                    .unwrap_or(ohf_proto::DEFAULT_KISS_PORT);
            }
            None => {
                if let Some(p) = cfg.kiss_port {
                    cli.kiss_port = p;
                }
            }
        }
    }

    // Directories, logs & waterfall (resolve relative paths against the config file directory,
    // matching `ohf-app`'s portable `client.toml` relativization).
    if !is_cli_set(matches, "rx_dir") {
        if let Some(ref v) = cfg.rx_dir {
            let resolved = resolve_config_dir_path(v, cfg_dir);
            if !resolved.is_empty() {
                cli.rx_dir = resolved;
            }
        } else if portable_mode {
            if let Some(base) = cfg_dir {
                cli.rx_dir = base.join("inbox").to_string_lossy().into_owned();
            }
        }
    }
    let mut cfg_explicitly_disabled_log_dir = false;
    if !is_cli_set(matches, "log_dir") {
        if let Some(ref v) = cfg.log_dir {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                cli.log_dir.clear();
                cfg_explicitly_disabled_log_dir = true;
            } else {
                cli.log_dir = resolve_config_dir_path(trimmed, cfg_dir);
            }
        } else if portable_mode {
            if let Some(base) = cfg_dir {
                cli.log_dir = base.join("ohf_logs").to_string_lossy().into_owned();
            }
        }
    }
    if !is_cli_pair_set(matches, "save_failed_wavs", "no_save_failed_wavs") {
        if cfg_explicitly_disabled_log_dir {
            // Matches `ohf-app::supervisor::build_daemon_args`: clearing `log_dir` disables failed
            // WAV capture so `effective_log_dir` does not silently create `./ohf_logs`.
            cli.save_failed_wavs = false;
            cli.no_save_failed_wavs = false;
        } else if let Some(v) = cfg.save_failed_wavs {
            cli.save_failed_wavs = v;
            cli.no_save_failed_wavs = !v;
        }
    }
    if !is_cli_set(matches, "max_failed_wavs") {
        if let Some(v) = cfg.max_failed_wavs {
            cli.max_failed_wavs = v;
        }
    }
    if !is_cli_set(matches, "waterfall_fps") {
        if let Some(v) = cfg.waterfall_fps {
            cli.waterfall_fps = v.clamp(15, 240);
        }
    }

    // PSKReporter
    if !is_cli_pair_set(matches, "pskreporter", "no_pskreporter") {
        if let Some(v) = cfg.pskreporter_enabled {
            cli.pskreporter = v;
            cli.no_pskreporter = !v;
        }
    }
    if !is_cli_set(matches, "pskreporter_host") {
        if let Some(ref v) = cfg.pskreporter_host {
            if !v.trim().is_empty() {
                cli.pskreporter_host = v.trim().to_owned();
            }
        }
    }
    if !is_cli_set(matches, "pskreporter_port") {
        if let Some(v) = cfg.pskreporter_port {
            if v > 0 {
                cli.pskreporter_port = v;
            }
        }
    }
    if !is_cli_set(matches, "pskreporter_mode") {
        if let Some(ref v) = cfg.pskreporter_mode {
            cli.pskreporter_mode = v.trim().to_owned();
        }
    }
    if !is_cli_set(matches, "pskreporter_antenna") {
        if let Some(ref v) = cfg.pskreporter_antenna {
            cli.pskreporter_antenna = v.trim().to_owned();
        }
    }
    if !is_cli_set(matches, "pskreporter_rig") {
        if let Some(ref v) = cfg.pskreporter_rig {
            cli.pskreporter_rig = v.trim().to_owned();
        }
    }
    if !is_cli_set(matches, "pskreporter_include_hdr_only") {
        if let Some(v) = cfg.pskreporter_include_hdr_only {
            cli.pskreporter_include_hdr_only = v;
        }
    }

    // OHFD / iGate / Directory
    if !is_cli_pair_set(matches, "ohfd", "no_ohfd") {
        if let Some(v) = cfg.ohfd_enabled {
            cli.ohfd = v;
            cli.no_ohfd = !v;
        }
    }
    if !is_cli_set(matches, "ohfd_center_hz") {
        if let Some(v) = cfg.ohfd_center_hz {
            if v.is_finite() {
                cli.ohfd_center_hz = v;
            }
        }
    }
    if !is_cli_pair_set(matches, "aprs_igate", "no_aprs_igate") {
        if let Some(v) = cfg.aprs_igate_enabled {
            cli.aprs_igate = v;
            cli.no_aprs_igate = !v;
        }
    }
    if !is_cli_set(matches, "aprs_host") {
        if let Some(ref v) = cfg.aprs_host {
            if !v.trim().is_empty() {
                cli.aprs_host = v.trim().to_owned();
            }
        }
    }
    if !is_cli_set(matches, "aprs_port") {
        if let Some(v) = cfg.aprs_port {
            if v > 0 {
                cli.aprs_port = v;
            }
        }
    }
    if !is_cli_pair_set(matches, "sondehub", "no_sondehub") {
        if let Some(v) = cfg.sondehub_enabled {
            cli.sondehub = v;
            cli.no_sondehub = !v;
        }
    }
    if !is_cli_pair_set(matches, "pskreporter_ohfd", "no_pskreporter_ohfd") {
        if let Some(v) = cfg.pskreporter_ohfd_enabled {
            cli.pskreporter_ohfd = v;
            cli.no_pskreporter_ohfd = !v;
        }
    }
    if cfg.ohfd_directory_enabled == Some(true) {
        if !is_cli_set(matches, "directory_url") {
            let url = cfg
                .ohfd_directory_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_OHFD_DIRECTORY_URL);
            cli.directory_url = url.to_owned();
        }
        if !is_cli_set(matches, "directory_web_url") {
            if let Some(ref v) = cfg.ohfd_directory_web_url {
                cli.directory_web_url = v.trim().to_owned();
            }
        }
        if !is_cli_set(matches, "directory_no_spots") {
            if let Some(v) = cfg.ohfd_directory_no_spots {
                cli.directory_no_spots = v;
            }
        }
    }
    if !is_cli_pair_set(matches, "ohfd_ack_gateway", "no_ohfd_ack_gateway") {
        if let Some(v) = cfg.ohfd_ack_gateway {
            cli.ohfd_ack_gateway = v;
            cli.no_ohfd_ack_gateway = !v;
        }
    }
    if !is_cli_set(matches, "ohfd_ack_max_per_hour") {
        if let Some(v) = cfg.ohfd_ack_max_per_hour {
            cli.ohfd_ack_max_per_hour = v;
        }
    }
    if !is_cli_set(matches, "ohfd_ack_tx_backoff_db") {
        if let Some(v) = cfg.ohfd_ack_tx_backoff_db {
            if v.is_finite() {
                cli.ohfd_ack_tx_backoff_db = v;
            }
        }
    }

    // ML telemetry & policy modes
    if !is_cli_pair_set(matches, "ml_telemetry", "no_ml_telemetry") {
        if let Some(v) = cfg.ml_telemetry_enabled {
            cli.ml_telemetry = v;
            cli.no_ml_telemetry = !v;
        }
    }
    if !is_cli_pair_set(matches, "ml_telemetry_audio", "no_ml_telemetry_audio") {
        if let Some(v) = cfg.ml_telemetry_include_audio {
            cli.ml_telemetry_audio = v;
            cli.no_ml_telemetry_audio = !v;
        }
    }
    if !is_cli_set(matches, "ml_telemetry_url") {
        if let Some(ref v) = cfg.ml_telemetry_url {
            if !v.trim().is_empty() {
                cli.ml_telemetry_url = v.trim().to_owned();
            }
        }
    }
    if !is_cli_set(matches, "acm_mode") {
        if let Some(ref v) = cfg.acm_mode {
            if !v.trim().is_empty() {
                cli.acm_mode = v.trim().to_ascii_lowercase();
            }
        }
    }
    if !is_cli_set(matches, "busy_ml_mode") {
        if let Some(ref v) = cfg.busy_ml_mode {
            if !v.trim().is_empty() {
                cli.busy_ml_mode = v.trim().to_ascii_lowercase();
            }
        }
    }

    // Unattended ACDS Responder
    if !is_cli_pair_set(matches, "unattended", "no_unattended") {
        if let Some(v) = cfg.unattended {
            cli.unattended = v;
            cli.no_unattended = !v;
        }
    }
    if !is_cli_pair_set(matches, "responder", "no_responder") {
        if let Some(v) = cfg.responder_enabled {
            cli.responder = v;
            cli.no_responder = !v;
        }
    }
    if !is_cli_set(matches, "responder_note") {
        if let Some(ref v) = cfg.responder_note {
            cli.responder_note = v.trim().to_owned();
        }
    }
    if !is_cli_set(matches, "responder_max_wide_sec") {
        if let Some(v) = cfg.responder_max_wide_sec {
            cli.responder_max_wide_sec = v;
        }
    }
    if !is_cli_set(matches, "responder_max_narrow_sec") {
        if let Some(v) = cfg.responder_max_narrow_sec {
            cli.responder_max_narrow_sec = v;
        }
    }
    if !is_cli_set(matches, "responder_idle_sec") {
        if let Some(v) = cfg.responder_idle_sec {
            cli.responder_idle_sec = v;
        }
    }
    if !is_cli_set(matches, "responder_schedule") {
        if let Some(ref v) = cfg.responder_schedule {
            cli.responder_schedule = v.trim().to_owned();
        }
    }
    if !is_cli_set(matches, "responder_nodes_url") {
        if let Some(ref v) = cfg.responder_nodes_url {
            cli.responder_nodes_url = v.trim().to_owned();
        }
    }
    if !is_cli_set(matches, "responder_wx_file") {
        if let Some(ref v) = cfg.responder_wx_file {
            cli.responder_wx_file = resolve_config_dir_path(v, cfg_dir);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, FromArgMatches};

    fn parse_for_test(args: &[&str], exe_dir: Option<&Path>) -> Result<(Cli, Option<PathBuf>), String> {
        let (cli, applied) = parse_and_apply_for_test(args, exe_dir)?;
        Ok((cli, applied.path))
    }

    fn parse_and_apply_for_test(
        args: &[&str],
        exe_dir: Option<&Path>,
    ) -> Result<(Cli, AppliedConfig), String> {
        let matches = Cli::command()
            .try_get_matches_from(args)
            .map_err(|e| e.to_string())?;
        let mut cli = Cli::from_arg_matches(&matches).map_err(|e| e.to_string())?;
        let applied = apply_config_and_port_defaults(&mut cli, &matches, exe_dir)?;
        Ok((cli, applied))
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "ohf_modemd_cfg_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn tnc_data_port_auto_defaults_to_ctrl_plus_one_when_ctrl_explicit() {
        // Default (neither passed): 8300 / 8301
        let (def, _) = parse_for_test(&["ohf-modemd", "--callsign", "HB9AK-1"], None).unwrap();
        assert_eq!((def.tnc_ctrl_port, def.tnc_data_port), (8300, 8301));

        // Explicit --tnc-ctrl-port without --tnc-data-port -> ctrl + 1
        let (auto_p, _) = parse_for_test(
            &["ohf-modemd", "--callsign", "HB9AK-1", "--tnc-ctrl-port", "8310"],
            None,
        )
        .unwrap();
        assert_eq!((auto_p.tnc_ctrl_port, auto_p.tnc_data_port), (8310, 8311));

        // Explicit --tnc-data-port wins over ctrl + 1
        let (custom, _) = parse_for_test(
            &[
                "ohf-modemd",
                "--callsign",
                "HB9AK-1",
                "--tnc-ctrl-port",
                "8310",
                "--tnc-data-port",
                "8399",
            ],
            None,
        )
        .unwrap();
        assert_eq!((custom.tnc_ctrl_port, custom.tnc_data_port), (8310, 8399));

        // --tnc-ctrl-port 0 disables Winlink TNC without changing data port
        let (off, _) = parse_for_test(
            &["ohf-modemd", "--callsign", "HB9AK-1", "--tnc-ctrl-port", "0"],
            None,
        )
        .unwrap();
        assert_eq!(off.tnc_ctrl_port, 0);

        // Overflow guard at 65535 without explicit --tnc-data-port
        let err = parse_for_test(
            &["ohf-modemd", "--callsign", "HB9AK-1", "--tnc-ctrl-port", "65535"],
            None,
        )
        .unwrap_err();
        assert!(err.contains("65535"), "{err}");
    }

    #[test]
    fn config_file_loads_client_toml_and_cli_flags_override() {
        let dir = temp_dir("override");
        let cfg_path = dir.join("client.toml");
        let abs_inbox = dir.join("custom_inbox");
        let abs_logs = dir.join("custom_logs");
        let abs_inbox_toml = toml::Value::String(abs_inbox.to_string_lossy().into_owned()).to_string();
        let abs_logs_toml = toml::Value::String(abs_logs.to_string_lossy().into_owned()).to_string();
        fs::write(
            &cfg_path,
            format!(
                r#"
# GUI-only keys must be silently ignored
first_run_complete = true
colormap = "viridis"
rapid_qso_cq = "CQ DE HB9AK"

callsign = "hb9ak-1"
grid = "JN47ab"
pwr_dbm = 43
audio_backend = "sounddevice"
audio_in = "USB Audio CODEC (in)"
audio_out = "USB Audio CODEC (out)"
tx_gain = 0.28
ptt_kind = "civ"
civ_port = "COM5"
civ_baud = 19200
civ_addr = "0x94"
initial_gear = "G1"
max_gear = "G5"
narrow_only = false
narrow_slots_enabled = true
cw_id_enabled = false
bandplan_profile_id = "iaru-r1"
enforce_bandplan = true
busy_sensitivity = "low"
busy_threshold_offset_db = -1.5
tx_expire_sec = 45.0
winlink_enabled = true
winlink_ctrl_port = 8310
winlink_data_port = 8311
tnc_vara_version = "4.8.9"
kiss_enabled = true
kiss_port = 8110
rx_dir = {abs_inbox_toml}
log_dir = {abs_logs_toml}
save_failed_wavs = true
max_failed_wavs = 12
ohfd_enabled = false
acm_mode = "ml"
busy_ml_mode = "shadow"
"#
            ),
        )
        .unwrap();

        let cfg_str = cfg_path.to_string_lossy().into_owned();
        // 1. Pure --config loads every daemon setting from client.toml
        let (cli, loaded) = parse_for_test(&["ohf-modemd", "--config", &cfg_str], None).unwrap();
        assert_eq!(loaded.as_deref(), Some(cfg_path.as_path()));
        assert_eq!(cli.callsign, "HB9AK-1");
        assert_eq!(cli.grid, "JN47ab");
        assert_eq!(cli.pwr_dbm, 43);
        assert_eq!(cli.audio_in, "USB Audio CODEC (in)");
        assert_eq!(cli.audio_out, "USB Audio CODEC (out)");
        assert!((cli.tx_gain - 0.28).abs() < 1e-6);
        assert_eq!(cli.ptt, "civ");
        assert_eq!(cli.civ_port, "COM5");
        assert_eq!(cli.initial_gear, "G1");
        assert_eq!(cli.max_gear, "G5");
        assert_eq!(cli.narrow_slots, "default");
        assert!(cli.no_cw_id && !cli.cw_id);
        assert_eq!(cli.profile, "iaru-r1");
        assert!(cli.enforce_bandplan);
        assert_eq!(cli.busy_sensitivity, "low");
        assert!((cli.busy_threshold_offset_db - (-1.5)).abs() < 1e-6);
        assert!((cli.tx_expire_sec - 45.0).abs() < 1e-6);
        assert_eq!((cli.tnc_ctrl_port, cli.tnc_data_port), (8310, 8311));
        assert_eq!(cli.tnc_vara_version, "4.8.9");
        assert_eq!(cli.kiss_port, 8110);
        assert_eq!(cli.rx_dir, abs_inbox.to_string_lossy());
        assert_eq!(cli.log_dir, abs_logs.to_string_lossy());
        assert!(cli.save_failed_wavs && !cli.no_save_failed_wavs);
        assert_eq!(cli.max_failed_wavs, 12);
        assert!(cli.no_ohfd && !cli.ohfd);
        assert_eq!(cli.acm_mode, "ml");
        assert_eq!(cli.busy_ml_mode, "shadow");

        // 2. Explicit CLI flags override client.toml (including negated boolean pairs and TNC port auto-default)
        let (ov, _) = parse_for_test(
            &[
                "ohf-modemd",
                "--config",
                &cfg_str,
                "--callsign",
                "HB9AK-2",
                "--tnc-ctrl-port",
                "8320",
                "--ohfd",
                "--cw-id",
                "--no-save-failed-wavs",
                "--acm-mode",
                "classic",
            ],
            None,
        )
        .unwrap();
        assert_eq!(ov.callsign, "HB9AK-2");
        assert_eq!((ov.tnc_ctrl_port, ov.tnc_data_port), (8320, 8321));
        assert!(ov.ohfd && !ov.no_ohfd);
        assert!(ov.cw_id && !ov.no_cw_id);
        assert!(!crate::effective_save_failed_wavs(&ov));
        assert_eq!(ov.acm_mode, "classic");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn portable_discovers_sibling_client_toml_and_errors_if_missing() {
        let dir = temp_dir("portable");
        // Missing client.toml -> clean error
        let missing_err = parse_for_test(&["ohf-modemd", "--portable"], Some(&dir)).unwrap_err();
        assert!(missing_err.contains("client.toml"), "{missing_err}");

        // Present client.toml with winlink_ctrl_port only -> auto-derives data port = ctrl + 1
        fs::write(
            dir.join("client.toml"),
            r#"
callsign = "NT7S-10"
winlink_enabled = true
winlink_ctrl_port = 8340
"#,
        )
        .unwrap();
        let (cli, loaded) = parse_for_test(&["ohf-modemd", "--portable"], Some(&dir)).unwrap();
        assert_eq!(loaded.as_deref(), Some(dir.join("client.toml").as_path()));
        assert_eq!(cli.callsign, "NT7S-10");
        assert_eq!((cli.tnc_ctrl_port, cli.tnc_data_port), (8340, 8341));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn winlink_disabled_in_config_zeros_tnc_ctrl_port_unless_cli_overrides() {
        let dir = temp_dir("winlink_off");
        let cfg_path = dir.join("client.toml");
        fs::write(
            &cfg_path,
            r#"
callsign = "K5PO"
winlink_enabled = false
winlink_ctrl_port = 8300
kiss_enabled = false
kiss_port = 8100
"#,
        )
        .unwrap();
        let cfg_str = cfg_path.to_string_lossy().into_owned();
        let (off, _) = parse_for_test(&["ohf-modemd", "--config", &cfg_str], None).unwrap();
        assert_eq!(off.tnc_ctrl_port, 0);
        assert_eq!(off.kiss_port, 0);

        let (on, _) = parse_for_test(
            &["ohf-modemd", "--config", &cfg_str, "--tnc-ctrl-port", "8350"],
            None,
        )
        .unwrap();
        assert_eq!((on.tnc_ctrl_port, on.tnc_data_port), (8350, 8351));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_resolves_relative_paths_portable_defaults_kiss_n0call_udp_and_invalid_ptt() {
        let dir = temp_dir("edge_cases");
        let cfg_path = dir.join("client.toml");

        // 1. Relative rx_dir/log_dir resolve against config dir; kiss_enabled=true defaults to 8100;
        //    placeholder N0CALL is ignored; audio_backend="udp" still applies manual_freq_hz.
        fs::write(
            &cfg_path,
            r#"
callsign = "N0CALL"
audio_backend = "udp"
ptt_kind = "civ"
manual_freq_hz = 14145000.0
kiss_enabled = true
rx_dir = "inbox"
log_dir = "ohf_logs"
"#,
        )
        .unwrap();
        let cfg_str = cfg_path.to_string_lossy().into_owned();
        let (cli, _) = parse_for_test(&["ohf-modemd", "--config", &cfg_str], None).unwrap();
        assert!(cli.callsign.is_empty(), "placeholder N0CALL in client.toml must not auto-arm TX");
        assert_eq!(cli.kiss_port, ohf_proto::DEFAULT_KISS_PORT);
        assert_eq!(cli.rx_dir, dir.join("inbox").to_string_lossy());
        assert_eq!(cli.log_dir, dir.join("ohf_logs").to_string_lossy());
        assert!((cli.freq_hz - 14_145_000.0).abs() < 1.0);

        // 2. Empty log_dir in client.toml suppresses save_failed_wavs so effective_log_dir stays empty.
        fs::write(
            &cfg_path,
            r#"
callsign = "NT7S"
log_dir = ""
save_failed_wavs = true
"#,
        )
        .unwrap();
        let (nolog, _) = parse_for_test(&["ohf-modemd", "--config", &cfg_str], None).unwrap();
        assert!(!crate::effective_save_failed_wavs(&nolog));
        assert!(crate::effective_log_dir(&nolog).is_empty());

        // 3. --portable with omitted rx_dir/log_dir defaults to <exe_dir>/inbox & <exe_dir>/ohf_logs.
        fs::write(&cfg_path, "callsign = \"NT7S\"\n").unwrap();
        let (port, _) = parse_for_test(&["ohf-modemd", "--portable"], Some(&dir)).unwrap();
        assert_eq!(port.rx_dir, dir.join("inbox").to_string_lossy());
        assert_eq!(port.log_dir, dir.join("ohf_logs").to_string_lossy());

        // 4. Invalid ptt_kind in client.toml returns an explicit error instead of falling back to vox.
        fs::write(&cfg_path, "callsign = \"NT7S\"\nptt_kind = \"hamlib\"\n").unwrap();
        let err = parse_for_test(&["ohf-modemd", "--config", &cfg_str], None).unwrap_err();
        assert!(err.contains("Invalid ptt_kind"), "{err}");

        // 5. Invalid kenwood_ptt_mode typo (e.g. "cat-data") returns an error instead of
        //    silently falling back to "cat" (TX; MIC SEND).
        fs::write(&cfg_path, "callsign = \"NT7S\"\nkenwood_ptt_mode = \"cat-data\"\n").unwrap();
        let err_kw = parse_for_test(&["ohf-modemd", "--config", &cfg_str], None).unwrap_err();
        assert!(err_kw.contains("Invalid kenwood_ptt_mode"), "{err_kw}");

        fs::write(
            &cfg_path,
            "callsign = \"NT7S\"\nkenwood_ptt_mode = \" TX1 \"\nkenwood_rts_high = true\n",
        )
        .unwrap();
        let (kw_ok, _) = parse_for_test(&["ohf-modemd", "--config", &cfg_str], None).unwrap();
        assert_eq!(kw_ok.kenwood_ptt_mode, "cat_data");
        assert!(kw_ok.kenwood_rts_high);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn api_and_telemetry_ports_load_from_config_and_track_explicitness_issue_155() {
        let dir = temp_dir("issue155_ports");
        let cfg_path = dir.join("client.toml");
        let cfg_str = cfg_path.to_string_lossy().into_owned();

        // 1. Neither CLI nor client.toml specifies api_port / telemetry_port -> not explicit
        //    (allows second headless instance to fall back to ephemeral ports cleanly).
        fs::write(&cfg_path, "callsign = \"HB9AK-1\"\nwinlink_ctrl_port = 8310\n").unwrap();
        let (def, applied_def) =
            parse_and_apply_for_test(&["ohf-modemd", "--config", &cfg_str], None).unwrap();
        assert_eq!(def.api_port, 7350);
        assert_eq!(def.telemetry_port, 7351);
        assert!(!applied_def.api_port_explicit);
        assert!(!applied_def.telemetry_port_explicit);

        // 2. Setting api_port / telemetry_port in client.toml applies them and marks them explicit.
        fs::write(
            &cfg_path,
            "callsign = \"HB9AK-1\"\napi_port = 7360\ntelemetry_port = 7361\n",
        )
        .unwrap();
        let (pinned, applied_pin) =
            parse_and_apply_for_test(&["ohf-modemd", "--config", &cfg_str], None).unwrap();
        assert_eq!(pinned.api_port, 7360);
        assert_eq!(pinned.telemetry_port, 7361);
        assert!(applied_pin.api_port_explicit);
        assert!(applied_pin.telemetry_port_explicit);

        // 3. CLI overrides client.toml (including telemetry_port = -1 to disable).
        let (over, applied_over) = parse_and_apply_for_test(
            &[
                "ohf-modemd",
                "--config",
                &cfg_str,
                "--api-port",
                "0",
                "--telemetry-port",
                "-1",
            ],
            None,
        )
        .unwrap();
        assert_eq!(over.api_port, 0);
        assert_eq!(over.telemetry_port, -1);
        assert!(applied_over.api_port_explicit);
        assert!(applied_over.telemetry_port_explicit);

        // 4. Out-of-range telemetry_port in client.toml is rejected cleanly.
        fs::write(&cfg_path, "callsign = \"HB9AK-1\"\ntelemetry_port = 70000\n").unwrap();
        let err_hi = parse_and_apply_for_test(&["ohf-modemd", "--config", &cfg_str], None)
            .unwrap_err();
        assert!(err_hi.contains("Invalid telemetry_port"), "{err_hi}");

        fs::write(&cfg_path, "callsign = \"HB9AK-1\"\ntelemetry_port = -2\n").unwrap();
        let err_lo = parse_and_apply_for_test(&["ohf-modemd", "--config", &cfg_str], None)
            .unwrap_err();
        assert!(err_lo.contains("Invalid telemetry_port"), "{err_lo}");

        let _ = fs::remove_dir_all(&dir);
    }
}
