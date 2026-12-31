//! Slash-command parser and dispatcher for `ohf-tui`.

use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use ohf_app::{
    capture_diagnostics_snapshot, format_rapid_qso_cq, parse_qsy_input_for_profile,
    parse_qsy_input_hz, reports_dir, write_diagnostics_bundle, AppController,
    DiagnosticReportInput, ExportedBundle, QsoLogEntry, ReportKind, TransferDir, UpdateState,
    DEFAULT_RAPID_QSO_CQ,
};

/// Result of executing a command-line entry in `ohf-tui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOutcome {
    /// Informational message to surface in the notice bar / chat log.
    Notice(String),
    /// Error message (bad arguments, invalid frequency, etc.).
    Error(String),
    /// Switch active tab (`0..=4`).
    SwitchTab(usize),
    /// Operator asked to quit cleanly.
    Quit,
    /// No local feedback needed (e.g. normal chat text already appended to chat).
    Silent,
}

/// Parse a frequency argument supporting band names, absolute Hz/kHz/MHz, and
/// relative `+kHz` / `-kHz` offsets against the current dial frequency.
pub fn parse_qsy_or_offset_hz(arg: &str, current_freq_hz: Option<f64>) -> Option<f64> {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('+') || trimmed.starts_with('-') {
        let base = current_freq_hz.filter(|f| f.is_finite() && *f > 0.0)?;
        let low = trimmed.to_ascii_lowercase();
        let (num_s, mult) = if let Some(s) = low.strip_suffix("mhz") {
            (s, 1e6)
        } else if let Some(s) = low.strip_suffix("khz") {
            (s, 1e3)
        } else if let Some(s) = low.strip_suffix("hz") {
            (s, 1.0)
        } else {
            // Bare `+5` or `-3` defaults to kHz (standard ham QSY convention).
            (low.as_str(), 1e3)
        };
        let delta: f64 = num_s.parse().ok()?;
        if !delta.is_finite() {
            return None;
        }
        let target = base + delta * mult;
        return if (100_000.0..=1_500_000_000.0).contains(&target) {
            Some(target)
        } else {
            None
        };
    }
    parse_qsy_input_hz(trimmed)
}

/// Calling CQ identifies the station, so refuse it until a real callsign is configured
/// (blank or the `N0CALL` placeholder a fresh profile starts with).
fn missing_callsign_error(ctrl: &AppController) -> Option<CommandOutcome> {
    let unset = {
        let st = ctrl.state.lock().unwrap();
        let call = st.config.callsign.trim();
        call.is_empty() || call.eq_ignore_ascii_case("N0CALL")
    };
    unset.then(|| {
        CommandOutcome::Error(
            "Set your callsign first (Setup tab, Callsign) — CQ must identify your station.".into(),
        )
    })
}

/// Export a diagnostics bundle without holding the state or daemon-log locks during the zip
/// write (session logs and WAVs can take seconds), so telemetry threads never stall on it.
pub fn export_diagnostics_unlocked(
    ctrl: &AppController,
    input: &DiagnosticReportInput,
) -> std::io::Result<ExportedBundle> {
    let snap = {
        let st = ctrl.state.lock().unwrap();
        let logs = ctrl.daemon_logs.lock().unwrap();
        capture_diagnostics_snapshot(&st, &logs, input)
    };
    write_diagnostics_bundle(&reports_dir(), &snap, input)
}

fn parse_on_off(tok: Option<&str>, current: bool) -> Result<bool, String> {
    match tok.map(|s| s.to_ascii_lowercase()).as_deref() {
        None => Ok(!current),
        Some("on" | "1" | "true" | "yes") => Ok(true),
        Some("off" | "0" | "false" | "no") => Ok(false),
        Some(other) => Err(format!("Expected on|off, got '{other}'")),
    }
}

/// Execute either a slash command (`/connect`, `/qsy`, `/file`, ...) or plain chat text.
pub fn execute_input_line(
    raw: &str,
    ctrl: &Arc<AppController>,
    active_slot_hz: f32,
) -> CommandOutcome {
    let line = raw.trim();
    if line.is_empty() {
        return CommandOutcome::Silent;
    }
    if !line.starts_with('/') {
        ctrl.send_chat(line);
        return CommandOutcome::Silent;
    }

    let mut parts = line.split_whitespace();
    let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest: Vec<&str> = parts.collect();

    match cmd.as_str() {
        "/help" | "/?" => CommandOutcome::SwitchTab(5),
        "/quit" | "/q" | "/exit" => CommandOutcome::Quit,

        "/connect" | "/c" => {
            if let Some(peer) = ctrl
                .state
                .lock()
                .unwrap()
                .pota_qso
                .in_flight_peer()
                .map(str::to_owned)
            {
                return CommandOutcome::Error(format!(
                    "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or run /cancel."
                ));
            }
            let Some(peer_raw) = rest.first() else {
                return CommandOutcome::Error("Usage: /connect <CALLSIGN> [GEAR] [CARRIER_HZ]".into());
            };
            let peer = peer_raw.trim().to_ascii_uppercase();
            let gear = rest
                .get(1)
                .map(|g| g.trim().to_ascii_uppercase())
                .filter(|g| !g.is_empty());
            let carrier_hz = if let Some(hz_s) = rest.get(2) {
                match hz_s.parse::<f32>() {
                    Ok(v) if (300.0..=3000.0).contains(&v) => Some(v),
                    _ => {
                        return CommandOutcome::Error(format!(
                            "Invalid carrier Hz '{hz_s}' (expected 300..3000)"
                        ));
                    }
                }
            } else {
                Some(active_slot_hz)
            };
            ctrl.connect_peer(peer.clone(), gear.clone(), carrier_hz);
            CommandOutcome::Notice(format!(
                "Connecting to {peer}{}...",
                gear.map(|g| format!(" ({g})")).unwrap_or_default()
            ))
        }

        "/disconnect" | "/d" => {
            ctrl.disconnect_peer();
            CommandOutcome::Notice("Disconnect requested.".into())
        }

        "/abort" => {
            ctrl.stop_auto_cq("Operator aborted");
            ctrl.abort_link();
            CommandOutcome::Notice("ABORT sent — TX halted and Auto-CQ stopped.".into())
        }

        "/file" => {
            if let Some(peer) = ctrl
                .state
                .lock()
                .unwrap()
                .pota_qso
                .in_flight_peer()
                .map(str::to_owned)
            {
                return CommandOutcome::Error(format!(
                    "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or run /cancel."
                ));
            }
            let path_str = line["/file".len()..].trim();
            if path_str.is_empty() {
                return CommandOutcome::Error("Usage: /file <path-to-file>".into());
            }
            let path = PathBuf::from(path_str);
            if !path.is_file() {
                return CommandOutcome::Error(format!("File not found: {}", path.display()));
            }
            ctrl.send_file(&path);
            CommandOutcome::Notice(format!("Queued file transfer: {}", path.display()))
        }

        "/fileabort" | "/abort-file" => {
            let side_arg = rest.first().map(|s| s.to_ascii_lowercase());
            let dir = match side_arg.as_deref() {
                Some("tx" | "out" | "outgoing" | "send") => TransferDir::Outgoing,
                Some("rx" | "in" | "incoming" | "recv") => TransferDir::Incoming,
                None => {
                    let st = ctrl.state.lock().unwrap();
                    if st
                        .transfers
                        .iter()
                        .rev()
                        .any(|t| !t.done && t.dir == TransferDir::Outgoing)
                    {
                        TransferDir::Outgoing
                    } else if st
                        .transfers
                        .iter()
                        .rev()
                        .any(|t| !t.done && t.dir == TransferDir::Incoming)
                    {
                        TransferDir::Incoming
                    } else {
                        return CommandOutcome::Notice(
                            "No active file transfer to abort (specify /fileabort tx or /fileabort rx to force).".into(),
                        );
                    }
                }
                Some(other) => {
                    return CommandOutcome::Error(format!(
                        "Usage: /fileabort [tx|rx] (got '{other}')"
                    ));
                }
            };
            let label = match dir {
                TransferDir::Outgoing => "outgoing (TX)",
                TransferDir::Incoming => "incoming (RX)",
            };
            ctrl.abort_file_transfer(dir);
            CommandOutcome::Notice(format!("Requested abort of {label} file transfer..."))
        }

        "/cqmsg" => {
            let new_tmpl = line["/cqmsg".len()..].trim();
            if new_tmpl.is_empty() {
                let (tmpl, expanded) = {
                    let st = ctrl.state.lock().unwrap();
                    let t = st.config.rapid_qso_cq.clone();
                    let ex = format_rapid_qso_cq(&t, &st.config.callsign, &st.config.grid);
                    (t, ex)
                };
                return CommandOutcome::Notice(format!(
                    "CQ message template: \"{tmpl}\" -> \"{expanded}\" (use /cqmsg <TEXT> or /cqmsg default)"
                ));
            }
            let updated = if new_tmpl.eq_ignore_ascii_case("default")
                || new_tmpl.eq_ignore_ascii_case("reset")
            {
                DEFAULT_RAPID_QSO_CQ.to_owned()
            } else {
                new_tmpl.to_owned()
            };
            let expanded = {
                let mut st = ctrl.state.lock().unwrap();
                st.config.rapid_qso_cq = updated.clone();
                format_rapid_qso_cq(&st.config.rapid_qso_cq, &st.config.callsign, &st.config.grid)
            };
            ctrl.save_config();
            CommandOutcome::Notice(format!(
                "Saved CQ message template: \"{updated}\" -> \"{expanded}\""
            ))
        }

        "/cq" => {
            if let Some(err) = missing_callsign_error(ctrl) {
                return err;
            }
            if let Some(peer) = ctrl
                .state
                .lock()
                .unwrap()
                .pota_qso
                .in_flight_peer()
                .map(str::to_owned)
            {
                return CommandOutcome::Error(format!(
                    "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or run /cancel."
                ));
            }
            let msg_body = line["/cq".len()..].trim();
            let (call, grid, cq_tmpl, gear, pota_cfg) = {
                let st = ctrl.state.lock().unwrap();
                (
                    st.config.callsign.trim().to_ascii_uppercase(),
                    st.config.grid.trim().to_owned(),
                    st.config.rapid_qso_cq.clone(),
                    ohf_app::rapid_qso_gear(
                        st.effective_narrow_only(),
                        active_slot_hz,
                        &st.config.initial_gear,
                    ),
                    st.config.pota_qso.clone(),
                )
            };
            if msg_body.is_empty() && pota_cfg.mode != ohf_app::FieldQsoMode::Casual {
                ctrl.send_fast_qso_cq(Some(active_slot_hz));
                let preview = ohf_app::format_field_cq_text(&pota_cfg, &cq_tmpl, &call, &grid);
                return CommandOutcome::Notice(format!(
                    "Sent {} CQ on {:.0} Hz: {preview}",
                    pota_cfg.mode.label(),
                    active_slot_hz
                ));
            }
            let text = if msg_body.is_empty() {
                format_rapid_qso_cq(&cq_tmpl, &call, &grid)
            } else {
                msg_body.to_owned()
            };
            ctrl.send_dgram("CQ", &text, 1, Some(gear.clone()), Some(active_slot_hz));
            CommandOutcome::Notice(format!(
                "Sent CQ on {:.0} Hz ({gear}): {text}",
                active_slot_hz
            ))
        }

        "/autocq" => {
            let sub = rest.first().map(|s| s.to_ascii_lowercase());
            match sub.as_deref() {
                Some("stop" | "off") => {
                    ctrl.stop_auto_cq("Stopped by operator");
                    CommandOutcome::Notice("Auto-CQ stopped.".into())
                }
                Some("start" | "on") | None => {
                    if let Some(err) = missing_callsign_error(ctrl) {
                        return err;
                    }
                    if let Some(peer) = ctrl
                        .state
                        .lock()
                        .unwrap()
                        .pota_qso
                        .in_flight_peer()
                        .map(str::to_owned)
                    {
                        return CommandOutcome::Error(format!(
                            "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or run /cancel."
                        ));
                    }
                    let (call, grid, cq_tmpl, def_int, def_to, stop_reply, gear, field_mode, field_role) = {
                        let st = ctrl.state.lock().unwrap();
                        (
                            st.config.callsign.trim().to_ascii_uppercase(),
                            st.config.grid.trim().to_owned(),
                            st.config.rapid_qso_cq.clone(),
                            st.config.auto_cq_interval_sec.max(15),
                            st.config.auto_cq_timeout_min.max(1),
                            st.config.auto_cq_stop_on_reply,
                            ohf_app::rapid_qso_gear(
                                st.effective_narrow_only(),
                                active_slot_hz,
                                &st.config.initial_gear,
                            ),
                            st.config.pota_qso.mode,
                            st.config.pota_qso.effective_role(),
                        )
                    };
                    let start_idx = if matches!(sub.as_deref(), Some("start" | "on")) {
                        1
                    } else {
                        0
                    };
                    let interval = rest
                        .get(start_idx)
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(def_int)
                        .clamp(15, 600);
                    let timeout_min = rest
                        .get(start_idx + 1)
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(def_to)
                        .clamp(1, 60);
                    if field_role == ohf_app::FieldQsoRole::Hunter {
                        return CommandOutcome::Error(
                            "Switch Role to Activator (/role activator) before starting Auto-CQ.".into(),
                        );
                    }
                    if rest.len() <= start_idx + 2 && field_mode != ohf_app::FieldQsoMode::Casual {
                        ctrl.start_fast_qso_auto_cq(
                            active_slot_hz,
                            interval,
                            timeout_min,
                            stop_reply,
                        );
                        return CommandOutcome::Notice(format!(
                            "Field Auto-CQ ({}) started (every {interval}s, timeout {timeout_min}m, slot {:.0} Hz).",
                            field_mode.label(),
                            active_slot_hz
                        ));
                    }
                    let custom_msg = if rest.len() > start_idx + 2 {
                        rest[start_idx + 2..].join(" ")
                    } else {
                        format_rapid_qso_cq(&cq_tmpl, &call, &grid)
                    };
                    ctrl.start_auto_cq(
                        custom_msg,
                        1,
                        gear,
                        active_slot_hz,
                        interval,
                        timeout_min,
                        stop_reply,
                    );
                    CommandOutcome::Notice(format!(
                        "Auto-CQ started (every {interval}s, timeout {timeout_min}m, slot {:.0} Hz).",
                        active_slot_hz
                    ))
                }
                Some(other) => CommandOutcome::Error(format!(
                    "Usage: /autocq [start [interval_s] [timeout_m] [msg] | stop] (got '{other}')"
                )),
            }
        }

        "/qsy" => {
            let arg = line["/qsy".len()..].trim();
            if arg.is_empty() {
                return CommandOutcome::Error(
                    "Usage: /qsy <freq|band|+kHz|-kHz> (e.g. /qsy 14.145, /qsy 80m, /qsy 80m n, /qsy +5)".into(),
                );
            }
            let (cur_hz, active_prof) = {
                let st = ctrl.state.lock().unwrap();
                let hz = st
                    .link_status
                    .as_ref()
                    .and_then(|ls| ls.dial_freq_hz)
                    .or_else(|| {
                        if st.config.manual_freq_hz > 0.0 {
                            Some(st.config.manual_freq_hz)
                        } else {
                            None
                        }
                    });
                (hz, st.active_bandplan().profile.clone())
            };
            if let Some((hz, Some(mode))) = parse_qsy_input_for_profile(arg, &active_prof) {
                ctrl.select_calling_preset(hz, mode);
                let tag = if mode.is_narrow() { "500 Hz" } else { "Wide" };
                return CommandOutcome::Notice(format!(
                    "QSY preset ({}): {:.4} MHz [{tag}]",
                    active_prof.id,
                    hz / 1e6
                ));
            }
            match parse_qsy_or_offset_hz(arg, cur_hz) {
                Some(hz) => {
                    ctrl.set_freq_hz(hz);
                    CommandOutcome::Notice(format!("QSY requested: {:.4} MHz", hz / 1e6))
                }
                None => CommandOutcome::Error(format!(
                    "Could not parse QSY target '{arg}' (relative +/-kHz requires a known dial frequency)."
                )),
            }
        }

        "/qsy-peer" => {
            if rest.is_empty() {
                return CommandOutcome::Error(
                    "Usage: /qsy-peer <freq|band|+kHz|-kHz> [fallback_s] [--narrow] [--confirm]".into(),
                );
            }
            let mut target_tok: Option<&str> = None;
            let mut fallback_sec: Option<u16> = None;
            let mut narrow: Option<bool> = None;
            let mut confirmed = false;
            for &tok in &rest {
                match tok.to_ascii_lowercase().as_str() {
                    "--narrow" | "-n" => narrow = Some(true),
                    "--wide" | "-w" => narrow = Some(false),
                    "--confirm" | "-y" => confirmed = true,
                    "n" | "narrow" if target_tok.is_some() && narrow.is_none() => {
                        narrow = Some(true);
                    }
                    "w" | "wide" if target_tok.is_some() && narrow.is_none() => {
                        narrow = Some(false);
                    }
                    _ => {
                        if target_tok.is_none() {
                            target_tok = Some(tok);
                        } else if fallback_sec.is_none() {
                            match tok.parse::<u16>() {
                                Ok(s) if (6..=60).contains(&s) => fallback_sec = Some(s),
                                _ => {
                                    return CommandOutcome::Error(format!(
                                        "Invalid fallback_sec '{tok}' (use 6..=60 seconds)."
                                    ));
                                }
                            }
                        } else {
                            return CommandOutcome::Error(format!(
                                "Unexpected argument '{tok}'. Usage: /qsy-peer <target> [fallback_s] [--narrow] [--confirm]"
                            ));
                        }
                    }
                }
            }
            let Some(t) = target_tok else {
                return CommandOutcome::Error(
                    "Usage: /qsy-peer <freq|band|+kHz|-kHz> [fallback_s] [--narrow] [--confirm]".into(),
                );
            };
            let (cur_hz, active_prof, auto_bands) = {
                let st = ctrl.state.lock().unwrap();
                let hz = st.link_status.as_ref().and_then(|ls| ls.dial_freq_hz);
                let ab = st
                    .link_status
                    .as_ref()
                    .map(|ls| ls.qsy_auto_bands.clone())
                    .unwrap_or_else(|| st.config.qsy_auto_bands.clone());
                (hz, st.active_bandplan().profile.clone(), ab)
            };
            let resolved = if t.starts_with('+') || t.starts_with('-') {
                parse_qsy_or_offset_hz(t, cur_hz)
            } else if let Some((hz, mode_opt)) = parse_qsy_input_for_profile(t, &active_prof) {
                if narrow.is_none() {
                    if let Some(m) = mode_opt {
                        narrow = Some(m.is_narrow());
                    }
                }
                Some(hz)
            } else {
                parse_qsy_or_offset_hz(t, cur_hz)
            };
            let Some(target_hz) = resolved else {
                return CommandOutcome::Error(format!(
                    "Could not parse QSY target '{t}' (relative +/-kHz requires live CAT dial frequency)."
                ));
            };
            if let Some(old_hz) = cur_hz {
                let old_b = ohf_app::freq_to_band(old_hz);
                let new_b = ohf_app::freq_to_band(target_hz);
                let is_xb = old_b != new_b || old_b.is_empty();
                let wl = auto_bands.iter().any(|b| b.eq_ignore_ascii_case(new_b));
                if is_xb && !wl && !confirmed {
                    return CommandOutcome::Error(format!(
                        "Cross-band QSY ({old_b} -> {new_b}, {:.4} MHz): verify antenna/ATU and rerun with '--confirm' (or add '{new_b}' to auto_bands).",
                        target_hz / 1e6
                    ));
                }
            }
            if let Some(peer) = ctrl
                .state
                .lock()
                .unwrap()
                .pota_qso
                .in_flight_peer()
                .map(str::to_owned)
            {
                return CommandOutcome::Error(format!(
                    "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or run /cancel."
                ));
            }
            ctrl.propose_qsy(target_hz, fallback_sec, narrow, None, confirmed);
            CommandOutcome::Notice(format!(
                "Proposing coordinated QSY to {:.4} MHz{}...",
                target_hz / 1e6,
                if narrow == Some(true) { " [500 Hz]" } else { "" }
            ))
        }

        "/qsy-accept" => {
            let qid = ctrl.state.lock().unwrap().pending_qsy.as_ref().map(|p| p.qid);
            match ctrl.respond_qsy(true, qid) {
                Ok(()) => CommandOutcome::Notice("Accepting incoming coordinated QSY...".into()),
                Err(msg) => CommandOutcome::Error(msg),
            }
        }

        "/qsy-decline" => {
            let qid = ctrl.state.lock().unwrap().pending_qsy.as_ref().map(|p| p.qid);
            let _ = ctrl.respond_qsy(false, qid);
            CommandOutcome::Notice("Declining incoming coordinated QSY...".into())
        }

        "/qsy-cancel" => {
            ctrl.cancel_qsy();
            CommandOutcome::Notice("Cancelling active coordinated QSY...".into())
        }

        "/ohfd" => {
            let sub = rest.first().copied().unwrap_or("").to_ascii_lowercase();
            match sub.as_str() {
                "" | "status" | "log" => {
                    let st = ctrl.state.lock().unwrap();
                    let (en, hz, rx, tx, tx_act, scan_ms) = st
                        .link_status
                        .as_ref()
                        .map(|ls| {
                            (
                                ls.ohfd_enabled.unwrap_or(st.config.ohfd_enabled),
                                ls.ohfd_center_hz.unwrap_or(st.config.ohfd_center_hz),
                                ls.ohfd_rx_count,
                                ls.ohfd_tx_count,
                                ls.ohfd_tx_active,
                                ls.ohfd_last_scan_ms.unwrap_or(0.0),
                            )
                        })
                        .unwrap_or((
                            st.config.ohfd_enabled,
                            st.config.ohfd_center_hz,
                            0,
                            0,
                            false,
                            0.0,
                        ));
                    let backoff = st.config.ohfd_tx_backoff_db_clamped();
                    let est_w = ohf_proto::format_power_watts(st.config.estimated_ohfd_tx_watts());
                    let pwr_s = match st.config.effective_ohfd_tx_power_dbm() {
                        Some(p) => ohf_proto::format_ohfd_power_dbm(p),
                        None => "N/A".to_owned(),
                    };
                    let recent: Vec<String> = st
                        .ohfd_rx_log
                        .iter()
                        .rev()
                        .take(3)
                        .map(|r| r.short_summary())
                        .collect();
                    let drive_s = ohf_proto::format_ohfd_drive_db(backoff);
                    let mut msg = format!(
                        "OHFD {}{} @ {hz:.0} Hz | drive {drive_s} (~{est_w}) | pwr {pwr_s} | RX {rx} TX {tx} | scan {scan_ms:.0} ms",
                        if en { "ON" } else { "OFF" },
                        if tx_act { " [TX ACTIVE]" } else { "" }
                    );
                    if st.ohfd_repeat.active {
                        msg.push_str(&format!(
                            " | REPEAT: {}",
                            st.ohfd_repeat.summary_line(std::time::Instant::now())
                        ));
                    }
                    if st.ohfd_hop.active {
                        msg.push_str(&format!(
                            " | HOP: {}",
                            st.ohfd_hop.summary_line(std::time::Instant::now())
                        ));
                    }
                    if !recent.is_empty() {
                        msg.push_str(" | ");
                        msg.push_str(&recent.join(" ; "));
                    }
                    CommandOutcome::Notice(msg)
                }
                "on" | "1" | "true" => {
                    ctrl.set_ohfd_config_live(Some(true), None, None);
                    CommandOutcome::Notice("OHFD30/60/120 background decoder enabled.".into())
                }
                "off" | "0" | "false" => {
                    ctrl.set_ohfd_config_live(Some(false), None, None);
                    CommandOutcome::Notice("OHFD30/60/120 background decoder disabled.".into())
                }
                "freq" => {
                    let Some(val) = rest.get(1) else {
                        return CommandOutcome::Error("Usage: /ohfd freq <400..3200>".into());
                    };
                    match val.parse::<f32>() {
                        Ok(hz) if hz.is_finite() && (400.0..=3_200.0).contains(&hz) => {
                            ctrl.set_ohfd_config_live(None, Some(hz), None);
                            CommandOutcome::Notice(format!("OHFD sub-band center set to {hz:.0} Hz."))
                        }
                        _ => CommandOutcome::Error("Usage: /ohfd freq <400..3200>".into()),
                    }
                }
                "backoff" | "drive" => {
                    let Some(val) = rest.get(1) else {
                        return CommandOutcome::Error(
                            "Usage: /ohfd backoff <0..30>  (or /ohfd drive <-30..0>)".into(),
                        );
                    };
                    let low = val.trim().to_ascii_lowercase();
                    let raw = low.strip_suffix("db").unwrap_or(&low);
                    match raw.parse::<f32>() {
                        Ok(v) if v.is_finite() => {
                            let backoff = if sub == "drive" {
                                if (-ohf_proto::OHFD_MAX_TX_BACKOFF_DB..=0.0).contains(&v) {
                                    if v == 0.0 { 0.0 } else { -v }
                                } else {
                                    return CommandOutcome::Error(
                                        "Usage: /ohfd drive <-30..0> (dB attenuation)".into(),
                                    );
                                }
                            } else if (0.0..=ohf_proto::OHFD_MAX_TX_BACKOFF_DB).contains(&v) {
                                if v == 0.0 { 0.0 } else { v }
                            } else {
                                return CommandOutcome::Error(
                                    "Usage: /ohfd backoff <0..30> (dB attenuation)".into(),
                                );
                            };
                            let saved = ctrl.set_ohfd_tx_backoff_db(backoff, true);
                            let est_w = ohf_proto::format_power_watts(
                                ctrl.state.lock().unwrap().config.estimated_ohfd_tx_watts(),
                            );
                            let drive_s = ohf_proto::format_ohfd_drive_db(saved);
                            CommandOutcome::Notice(format!(
                                "OHFD TX drive set to {drive_s} (est. out ~{est_w})."
                            ))
                        }
                        _ => CommandOutcome::Error(
                            "Usage: /ohfd backoff <0..30>  (or /ohfd drive <-30..0>)".into(),
                        ),
                    }
                }
                "pwr" | "power" => {
                    let Some(val) = rest.get(1) else {
                        return CommandOutcome::Error(
                            "Usage: /ohfd pwr <auto|na|-30..60>".into(),
                        );
                    };
                    let low = val.trim().to_ascii_lowercase();
                    match low.as_str() {
                        "auto" => {
                            ctrl.set_ohfd_tx_power_setting(ohf_app::OhfdTxPowerMode::Auto, None);
                            let p = ctrl.state.lock().unwrap().config.auto_ohfd_tx_power_dbm();
                            CommandOutcome::Notice(format!(
                                "OHFD payload power set to Auto ({}).",
                                ohf_proto::format_ohfd_power_dbm(p)
                            ))
                        }
                        "na" | "n/a" | "none" | "omit" => {
                            ctrl.set_ohfd_tx_power_setting(ohf_app::OhfdTxPowerMode::Omit, None);
                            CommandOutcome::Notice("OHFD payload power set to N/A (omitted).".into())
                        }
                        _ => {
                            let num = low.trim_end_matches("dbm");
                            match num.parse::<i8>() {
                                Ok(dbm) if (-30..=60).contains(&dbm) => {
                                    let q = ohf_proto::quantize_ohfd_power_dbm(dbm);
                                    ctrl.set_ohfd_tx_power_setting(
                                        ohf_app::OhfdTxPowerMode::Fixed,
                                        Some(q),
                                    );
                                    CommandOutcome::Notice(format!(
                                        "OHFD payload power set to {}.",
                                        ohf_proto::format_ohfd_power_dbm(q)
                                    ))
                                }
                                _ => CommandOutcome::Error(
                                    "Usage: /ohfd pwr <auto|na|-30..60>".into(),
                                ),
                            }
                        }
                    }
                }
                "hop" => {
                    let action = rest.get(1).copied().unwrap_or("status").to_ascii_lowercase();
                    let (mut cfg, hop_running) = {
                        let st = ctrl.state.lock().unwrap();
                        let mut c = st.config.ohfd_hop.clone().sanitized();
                        c.sync_with_profile(&st.active_bandplan().profile);
                        (c, st.ohfd_hop.active)
                    };
                    let restart_note = if hop_running {
                        " (takes effect on next start)"
                    } else {
                        ""
                    };
                    match action.as_str() {
                        "status" => {
                            let st = ctrl.state.lock().unwrap();
                            if st.ohfd_hop.active {
                                CommandOutcome::Notice(format!(
                                    "OHFD HOP: {}",
                                    st.ohfd_hop.summary_line(std::time::Instant::now())
                                ))
                            } else {
                                let rx_b: Vec<&str> = cfg
                                    .bands
                                    .iter()
                                    .filter(|b| b.rx_enabled)
                                    .map(|b| b.band.as_str())
                                    .collect();
                                CommandOutcome::Notice(format!(
                                    "OHFD Hop idle | mode={} dwell={} settle={}s tier={} tx={} sticky={} bands=[{}]",
                                    cfg.mode.label(),
                                    ohf_app::format_hop_dwell_label(cfg.dwell_sec),
                                    cfg.settle_sec,
                                    cfg.tx_tier,
                                    if cfg.tx_enabled { "on" } else { "off" },
                                    if cfg.sticky_on_activity { "on" } else { "off" },
                                    rx_b.join(",")
                                ))
                            }
                        }
                        "start" | "on" => {
                            if let Some(peer) = ctrl
                                .state
                                .lock()
                                .unwrap()
                                .pota_qso
                                .in_flight_peer()
                                .map(str::to_owned)
                            {
                                return CommandOutcome::Error(format!(
                                    "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or run /cancel."
                                ));
                            }
                            let confirmed = rest
                                .get(2)
                                .map(|s| {
                                    matches!(
                                        s.trim().to_ascii_lowercase().as_str(),
                                        "confirm" | "--confirm" | "yes"
                                    )
                                })
                                .unwrap_or(false);
                            if cfg.tx_enabled && !confirmed {
                                return CommandOutcome::Error(
                                    "TX hopping is enabled — run '/ohfd hop start confirm' to start automated RF transmissions (or '/ohfd hop tx off' for RX-only)."
                                        .into(),
                                );
                            }
                            let dwell_s = ohf_app::format_hop_dwell_label(cfg.dwell_sec);
                            let is_short = cfg.tx_is_short_text;
                            let tx_txt = cfg.tx_text.clone();
                            ctrl.start_ohfd_hop(cfg.clone(), is_short, tx_txt);
                            CommandOutcome::Notice(format!(
                                "Starting OHFD band hopping ({}, {dwell_s} dwell, {})...",
                                cfg.mode.label(),
                                if cfg.tx_enabled {
                                    format!("RX+TX {}", cfg.tx_tier)
                                } else {
                                    "RX-only".to_owned()
                                }
                            ))
                        }
                        "stop" | "off" => {
                            ctrl.stop_ohfd_hop("Stopped by operator", true);
                            CommandOutcome::Notice("Stopped OHFD band hopping.".into())
                        }
                        "mode" => {
                            let Some(m_raw) = rest.get(2) else {
                                return CommandOutcome::Error(
                                    "Usage: /ohfd hop mode <round|utc|ml>".into(),
                                );
                            };
                            let Some(m) = ohf_app::OhfdHopMode::parse_str(m_raw) else {
                                return CommandOutcome::Error(
                                    "Usage: /ohfd hop mode <round|utc|ml>".into(),
                                );
                            };
                            cfg.mode = m;
                            ctrl.update_ohfd_hop_config(cfg, true);
                            CommandOutcome::Notice(format!(
                                "OHFD band hopping mode set to {}.{restart_note}",
                                m.label()
                            ))
                        }
                        "tier" => {
                            let Some(t_raw) = rest.get(2) else {
                                return CommandOutcome::Error(
                                    "Usage: /ohfd hop tier <30|60|120>".into(),
                                );
                            };
                            let canon = match t_raw.trim().to_ascii_uppercase().as_str() {
                                "OHFD30" | "D30" | "30" => "OHFD30",
                                "OHFD60" | "D60" | "60" => "OHFD60",
                                "OHFD120" | "D120" | "120" => "OHFD120",
                                _ => {
                                    return CommandOutcome::Error(
                                        "Usage: /ohfd hop tier <30|60|120>".into(),
                                    );
                                }
                            };
                            cfg.tx_tier = canon.to_owned();
                            ctrl.update_ohfd_hop_config(cfg, true);
                            CommandOutcome::Notice(format!(
                                "OHFD band hopping TX tier set to {canon}.{restart_note}"
                            ))
                        }
                        "dwell" => {
                            let Some(val) = rest.get(2) else {
                                return CommandOutcome::Error(
                                    "Usage: /ohfd hop dwell <1..30> (minutes, or <60..1800>s)"
                                        .into(),
                                );
                            };
                            let low = val.trim().to_ascii_lowercase();
                            let secs = if let Some(s) = low.strip_suffix('s') {
                                s.parse::<u32>().ok()
                            } else {
                                low.strip_suffix('m')
                                    .unwrap_or(&low)
                                    .parse::<u32>()
                                    .ok()
                                    .map(|m| m.saturating_mul(60))
                            };
                            match secs {
                                Some(s)
                                    if (ohf_app::OHFD_HOP_MIN_DWELL_SEC
                                        ..=ohf_app::OHFD_HOP_MAX_DWELL_SEC)
                                        .contains(&s) =>
                                {
                                    cfg.dwell_sec = s;
                                    ctrl.update_ohfd_hop_config(cfg, true);
                                    CommandOutcome::Notice(format!(
                                        "OHFD band hopping dwell set to {} ({s}s).{restart_note}",
                                        ohf_app::format_hop_dwell_label(s),
                                    ))
                                }
                                _ => CommandOutcome::Error(
                                    "Usage: /ohfd hop dwell <1..30> (minutes, or <60..1800>s)"
                                        .into(),
                                ),
                            }
                        }
                        "settle" => {
                            let Some(val) = rest.get(2) else {
                                return CommandOutcome::Error(
                                    "Usage: /ohfd hop settle <2..15> (seconds)".into(),
                                );
                            };
                            match val.trim().trim_end_matches('s').parse::<u32>() {
                                Ok(s)
                                    if (ohf_app::OHFD_HOP_MIN_SETTLE_SEC
                                        ..=ohf_app::OHFD_HOP_MAX_SETTLE_SEC)
                                        .contains(&s) =>
                                {
                                    cfg.settle_sec = s;
                                    ctrl.update_ohfd_hop_config(cfg, true);
                                    CommandOutcome::Notice(format!(
                                        "OHFD band hopping settle delay set to {s}s.{restart_note}"
                                    ))
                                }
                                _ => CommandOutcome::Error(
                                    "Usage: /ohfd hop settle <2..15> (seconds)".into(),
                                ),
                            }
                        }
                        "tx" => {
                            let Some(val) = rest.get(2) else {
                                return CommandOutcome::Error(
                                    "Usage: /ohfd hop tx <on|off>".into(),
                                );
                            };
                            match val.trim().to_ascii_lowercase().as_str() {
                                "on" | "1" | "true" => {
                                    cfg.tx_enabled = true;
                                    ctrl.update_ohfd_hop_config(cfg, true);
                                    CommandOutcome::Notice(format!(
                                        "OHFD band hopping TX enabled (for TX-checked bands).{restart_note}"
                                    ))
                                }
                                "off" | "0" | "false" => {
                                    cfg.tx_enabled = false;
                                    ctrl.update_ohfd_hop_config(cfg, true);
                                    CommandOutcome::Notice(format!(
                                        "OHFD band hopping set to RX-only.{restart_note}"
                                    ))
                                }
                                _ => CommandOutcome::Error("Usage: /ohfd hop tx <on|off>".into()),
                            }
                        }
                        "sticky" => {
                            let Some(val) = rest.get(2) else {
                                return CommandOutcome::Error(
                                    "Usage: /ohfd hop sticky <on|off>".into(),
                                );
                            };
                            match val.trim().to_ascii_lowercase().as_str() {
                                "on" | "1" | "true" => {
                                    cfg.sticky_on_activity = true;
                                    ctrl.update_ohfd_hop_config(cfg, true);
                                    CommandOutcome::Notice(format!(
                                        "OHFD ML Smart Hop sticky-on-activity enabled.{restart_note}"
                                    ))
                                }
                                "off" | "0" | "false" => {
                                    cfg.sticky_on_activity = false;
                                    ctrl.update_ohfd_hop_config(cfg, true);
                                    CommandOutcome::Notice(format!(
                                        "OHFD ML Smart Hop sticky-on-activity disabled.{restart_note}"
                                    ))
                                }
                                _ => CommandOutcome::Error(
                                    "Usage: /ohfd hop sticky <on|off>".into(),
                                ),
                            }
                        }
                        "bands" | "txbands" => {
                            let Some(list_raw) = rest.get(2) else {
                                return CommandOutcome::Error(format!(
                                    "Usage: /ohfd hop {action} <40m,30m,20m,...>"
                                ));
                            };
                            let wanted: std::collections::HashSet<String> = list_raw
                                .split(',')
                                .map(|s| s.trim().to_ascii_lowercase())
                                .filter(|s| !s.is_empty())
                                .collect();
                            if wanted.is_empty() {
                                return CommandOutcome::Error(format!(
                                    "Usage: /ohfd hop {action} <40m,30m,20m,...>"
                                ));
                            }
                            let mut matched = Vec::new();
                            for b in &mut cfg.bands {
                                let hit = wanted.contains(&b.band);
                                if action == "bands" {
                                    b.rx_enabled = hit;
                                } else {
                                    b.tx_enabled = hit;
                                }
                                if hit {
                                    matched.push(b.band.clone());
                                }
                            }
                            if matched.is_empty() {
                                return CommandOutcome::Error(format!(
                                    "No recognized profile bands in '{list_raw}'."
                                ));
                            }
                            ctrl.update_ohfd_hop_config(cfg, true);
                            let kind = if action == "bands" { "RX" } else { "TX" };
                            CommandOutcome::Notice(format!(
                                "OHFD band hopping {kind} bands set to: {}.{restart_note}",
                                matched.join(", ")
                            ))
                        }
                        "text" | "msg" => {
                            let Some(arg1) = rest.get(2) else {
                                cfg.tx_is_short_text = false;
                                cfg.tx_text.clear();
                                ctrl.update_ohfd_hop_config(cfg, true);
                                return CommandOutcome::Notice(format!(
                                    "OHFD band hopping TX text cleared (beacon).{restart_note}"
                                ));
                            };
                            let low1 = arg1.trim().to_ascii_lowercase();
                            let (is_short, start_i) = match low1.as_str() {
                                "short" | "text" => (true, 3usize),
                                "beacon" | "tag" => (false, 3usize),
                                _ => (false, 2usize),
                            };
                            let msg = if rest.len() > start_i {
                                rest[start_i..].join(" ")
                            } else {
                                String::new()
                            };
                            cfg.tx_is_short_text = is_short;
                            cfg.tx_text = msg.trim().to_owned();
                            let kind = if is_short { "short_text" } else { "beacon" };
                            let shown = cfg.tx_text.clone();
                            ctrl.update_ohfd_hop_config(cfg, true);
                            CommandOutcome::Notice(format!(
                                "OHFD band hopping TX payload set to {kind} '{shown}'.{restart_note}"
                            ))
                        }
                        "periods" => {
                            let (Some(band_raw), Some(spec_raw)) = (rest.get(2), rest.get(3)) else {
                                return CommandOutcome::Error(
                                    "Usage: /ohfd hop periods <band> <sr,dy,ss,nt|all|day|night>"
                                        .into(),
                                );
                            };
                            let band_k = band_raw.trim().to_ascii_lowercase();
                            let Some(entry) = cfg.bands.iter_mut().find(|b| b.band == band_k)
                            else {
                                return CommandOutcome::Error(format!(
                                    "Unknown band '{band_raw}' in active profile."
                                ));
                            };
                            let spec_l = spec_raw.trim().to_ascii_lowercase();
                            let (sr, dy, ss, nt) = match spec_l.as_str() {
                                "all" => (true, true, true, true),
                                "day" => (true, true, true, false),
                                "night" => (true, false, true, true),
                                _ => {
                                    let toks: std::collections::HashSet<&str> = spec_l
                                        .split(',')
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .collect();
                                    let sr = toks.contains("sr") || toks.contains("sunrise");
                                    let dy = toks.contains("dy") || toks.contains("day");
                                    let ss = toks.contains("ss") || toks.contains("sunset");
                                    let nt = toks.contains("nt") || toks.contains("night");
                                    if !(sr || dy || ss || nt) {
                                        return CommandOutcome::Error(
                                            "Usage: /ohfd hop periods <band> <sr,dy,ss,nt|all|day|night>"
                                                .into(),
                                        );
                                    }
                                    (sr, dy, ss, nt)
                                }
                            };
                            entry.sunrise = sr;
                            entry.day = dy;
                            entry.sunset = ss;
                            entry.night = nt;
                            ctrl.update_ohfd_hop_config(cfg, true);
                            CommandOutcome::Notice(format!(
                                "OHFD hop periods for {band_k}: Sr={sr} Dy={dy} Ss={ss} Nt={nt}.{restart_note}"
                            ))
                        }
                        _ => CommandOutcome::Error(
                            "Usage: /ohfd hop <start|stop|status|mode|tier|dwell|settle|tx|sticky|text|bands|txbands|periods>"
                                .into(),
                        ),
                    }
                }
                "repeat" => {
                    if rest
                        .get(1)
                        .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "stop" | "off"))
                    {
                        ctrl.stop_ohfd_repeat("Stopped by operator", false);
                        return CommandOutcome::Notice("Stopped OHFD repeat sequence.".into());
                    }
                    let mut cfg = ohf_app::OhfdRepeatConfig::default();
                    let mut text_parts: Vec<&str> = Vec::new();
                    let mut explicit_text = false;
                    let mut explicit_tag = false;
                    for tok in rest.iter().skip(1) {
                        if explicit_text {
                            text_parts.push(tok);
                            continue;
                        }
                        let low = tok.to_ascii_lowercase();
                        if let Some(v) = low.strip_prefix("gap=").or_else(|| low.strip_prefix("pause=")) {
                            let secs = if let Some(m) = v.strip_suffix('m') {
                                m.parse::<u32>().ok().map(|n| n.saturating_mul(60))
                            } else {
                                v.strip_suffix('s').unwrap_or(v).parse::<u32>().ok()
                            };
                            match secs {
                                Some(s) if (ohf_app::OHFD_REPEAT_MIN_GAP_SEC..=ohf_app::OHFD_REPEAT_MAX_GAP_SEC).contains(&s) => {
                                    cfg.gap_sec = s;
                                }
                                _ => {
                                    return CommandOutcome::Error(format!(
                                        "Invalid gap={v} (expected {}..={}s, e.g. gap=120 or gap=2m)",
                                        ohf_app::OHFD_REPEAT_MIN_GAP_SEC,
                                        ohf_app::OHFD_REPEAT_MAX_GAP_SEC
                                    ));
                                }
                            }
                        } else if let Some(v) = low.strip_prefix("jitter=") {
                            match v.strip_suffix('s').unwrap_or(v).parse::<u32>() {
                                Ok(s) if s <= ohf_app::OHFD_REPEAT_MAX_JITTER_SEC => {
                                    cfg.jitter_max_sec = s;
                                }
                                _ => {
                                    return CommandOutcome::Error(format!(
                                        "Invalid jitter={v} (expected 0..={}s)",
                                        ohf_app::OHFD_REPEAT_MAX_JITTER_SEC
                                    ));
                                }
                            }
                        } else if let Some(v) = low.strip_prefix("offset=").or_else(|| low.strip_prefix("freq=")) {
                            match v {
                                "random" | "rand" | "auto" => cfg.offset_plan = ohf_app::OhfdOffsetPlan::Random,
                                "spread" | "sweep" => cfg.offset_plan = ohf_app::OhfdOffsetPlan::Spread,
                                _ => match v.strip_suffix("hz").unwrap_or(v).parse::<f32>() {
                                    Ok(hz) if hz.is_finite() && (-90.0..=77.5).contains(&hz) => {
                                        cfg.offset_plan = ohf_app::OhfdOffsetPlan::Fixed(hz);
                                    }
                                    _ => {
                                        return CommandOutcome::Error(
                                            "Invalid offset= (expected random|spread|-90..+77.5)".into(),
                                        );
                                    }
                                },
                            }
                        } else if let Some(v) = low.strip_prefix("step=") {
                            let clean = v.strip_prefix('-').unwrap_or(v);
                            let clean = clean.strip_suffix("db").unwrap_or(clean);
                            match clean {
                                "0" | "off" | "const" => cfg.power_step = ohf_app::OhfdPowerStep::Constant,
                                "3" => cfg.power_step = ohf_app::OhfdPowerStep::StepDown3dB,
                                "6" => cfg.power_step = ohf_app::OhfdPowerStep::StepDown6dB,
                                _ => {
                                    return CommandOutcome::Error(
                                        "Invalid step= (expected 0, -3, or -6)".into(),
                                    );
                                }
                            }
                        } else if let Some(v) = low.strip_prefix("count=").or_else(|| low.strip_prefix("max=")) {
                            match v {
                                "inf" | "none" => cfg.max_tx = None,
                                _ => match v.parse::<u32>() {
                                    Ok(n) if (1..=999).contains(&n) => cfg.max_tx = Some(n),
                                    _ => {
                                        return CommandOutcome::Error(
                                            "Invalid count= (expected 1..999 or inf)".into(),
                                        );
                                    }
                                },
                            }
                        } else if low.starts_with("text=") {
                            explicit_text = true;
                            explicit_tag = false;
                            cfg.is_short_text = true;
                            let v = tok[5..].trim();
                            if !v.is_empty() {
                                text_parts.push(v);
                            }
                        } else if low.starts_with("tag=") {
                            let v = tok[4..].trim();
                            if v.is_empty() {
                                return CommandOutcome::Error(
                                    "Invalid tag= (expected 1..5 chars, e.g. tag=POTA)".into(),
                                );
                            }
                            explicit_tag = true;
                            cfg.is_short_text = false;
                            cfg.text = v.to_owned();
                        } else if tok.contains('=') {
                            return CommandOutcome::Error(format!(
                                "Unknown /ohfd repeat option '{tok}' (valid: gap=, jitter=, offset=, step=, count=, tag=, text=)"
                            ));
                        } else {
                            match low.as_str() {
                                "30" | "d30" | "ohfd30" => {
                                    cfg.tier_plan = ohf_app::OhfdTierPlan::Single("OHFD30".into());
                                }
                                "60" | "d60" | "ohfd60" => {
                                    cfg.tier_plan = ohf_app::OhfdTierPlan::Single("OHFD60".into());
                                }
                                "120" | "d120" | "ohfd120" => {
                                    cfg.tier_plan = ohf_app::OhfdTierPlan::Single("OHFD120".into());
                                }
                                "cycle" | "all" | "30-60-120" => {
                                    cfg.tier_plan = ohf_app::OhfdTierPlan::CycleAll;
                                }
                                "60-120" | "dx" => {
                                    cfg.tier_plan = ohf_app::OhfdTierPlan::Cycle60_120;
                                }
                                "30-60" => {
                                    cfg.tier_plan = ohf_app::OhfdTierPlan::Cycle30_60;
                                }
                                "stop" | "off" => {
                                    return CommandOutcome::Error(
                                        "Use '/ohfd repeat stop' to stop repeating.".into(),
                                    );
                                }
                                _ => {
                                    if explicit_tag {
                                        return CommandOutcome::Error(format!(
                                            "Unexpected argument '{tok}' after tag="
                                        ));
                                    }
                                    text_parts.push(tok);
                                }
                            }
                        }
                    }
                    if explicit_text {
                        let joined = text_parts.join(" ");
                        if joined.trim().is_empty() {
                            return CommandOutcome::Error(
                                "Invalid text= (expected 1..6 chars, e.g. text=TEST)".into(),
                            );
                        }
                        cfg.text = joined;
                    } else if !text_parts.is_empty() && !explicit_tag {
                        cfg.is_short_text = true;
                        cfg.text = text_parts.join(" ");
                    }
                    // Validate fixed offset against the selected tier plan (not just OHFD120's max).
                    if let ohf_app::OhfdOffsetPlan::Fixed(hz) = cfg.offset_plan {
                        let max_off = cfg.tier_plan.max_offset_hz();
                        if !(-90.0..=max_off).contains(&hz) {
                            return CommandOutcome::Error(format!(
                                "offset={hz} out of range for {} (-90..+{max_off:.1} Hz)",
                                cfg.tier_plan.label()
                            ));
                        }
                    }
                    ctrl.start_ohfd_repeat(cfg);
                    let (active, notice) = {
                        let st = ctrl.state.lock().unwrap();
                        (st.ohfd_repeat.active, st.last_notice.clone())
                    };
                    if active {
                        CommandOutcome::Notice(
                            notice.unwrap_or_else(|| "OHFD repeat started.".into()),
                        )
                    } else {
                        CommandOutcome::Error(
                            notice.unwrap_or_else(|| "Could not start OHFD repeat.".into()),
                        )
                    }
                }
                "abort" | "stop" => {
                    ctrl.abort_ohfd_tx();
                    CommandOutcome::Notice("Requested OHFD TX abort & stopped repeat...".into())
                }
                "tx" => {
                    if let Some(peer) = ctrl
                        .state
                        .lock()
                        .unwrap()
                        .pota_qso
                        .in_flight_peer()
                        .map(str::to_owned)
                    {
                        return CommandOutcome::Error(format!(
                            "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or run /cancel."
                        ));
                    }
                    let (tier, note_start) = match rest.get(1).map(|s| s.to_ascii_uppercase()).as_deref() {
                        Some("OHFD30" | "D30" | "30") => ("OHFD30", 2),
                        Some("OHFD60" | "D60" | "60") => ("OHFD60", 2),
                        Some("OHFD120" | "D120" | "120") => ("OHFD120", 2),
                        _ => ("OHFD30", 1),
                    };
                    let note = if rest.len() > note_start {
                        Some(rest[note_start..].join(" "))
                    } else {
                        None
                    };
                    ctrl.send_ohfd_beacon(tier, note.as_deref());
                    CommandOutcome::Notice(format!("Queued {tier} beacon transmission..."))
                }
                "dump" => {
                    ctrl.dump_ohfd_capture();
                    CommandOutcome::Notice("Requested rolling 800 Hz OHFD IQ capture dump...".into())
                }
                _ => CommandOutcome::Error(
                    "Usage: /ohfd [status|on|off|freq <Hz>|backoff <0..30>|pwr <auto|na|-30..60>|tx [tier] [text]|repeat [30|60|120|cycle|60-120|30-60|stop] [gap=120] [jitter=15] [offset=random|spread|Hz] [step=0|-3|-6] [count=10|inf]|hop [start|stop|status|mode|tier|dwell|settle|tx|sticky|text|bands|txbands|periods]|abort|dump]".into(),
                ),
            }
        }

        "/igate" => {
            let sub = rest.first().copied().unwrap_or("").to_ascii_lowercase();
            match sub.as_str() {
                "" | "status" => {
                    let st = ctrl.state.lock().unwrap();
                    let (active, aprs_n, sh_n, psk_n, err) = st
                        .link_status
                        .as_ref()
                        .map(|ls| {
                            (
                                ls.igate_active.unwrap_or(false),
                                ls.igate_aprs_sent,
                                ls.igate_sondehub_sent,
                                ls.igate_psk_forwarded,
                                ls.igate_last_error.clone(),
                            )
                        })
                        .unwrap_or((false, 0, 0, 0, None));
                    let (pass_txt, _) = ohf_app::config::aprs_passcode_status(
                        st.link_status.as_ref().and_then(|ls| ls.igate_aprs_passcode_set),
                        st.config.aprs_igate_enabled,
                    );
                    let mut msg = format!(
                        "iGate {} | APRS {} ({aprs_n}) SH {} ({sh_n}) PSK-OHFD {} ({psk_n}) ohfd.org {} | APRS passcode: {pass_txt}",
                        if active { "ON" } else { "OFF" },
                        if st.config.aprs_igate_enabled { "on" } else { "off" },
                        if st.config.sondehub_enabled { "on" } else { "off" },
                        if st.config.pskreporter_ohfd_enabled { "on" } else { "off" },
                        if st.config.ohfd_directory_enabled { "on" } else { "off" },
                    );
                    if st.config.pskreporter_ohfd_enabled && !st.config.pskreporter_enabled {
                        msg.push_str(" | WARN: enable PSKReporter spotting too");
                    }
                    if let Some(e) = err {
                        msg.push_str(&format!(" | err: {e}"));
                    }
                    CommandOutcome::Notice(msg)
                }
                "aprs" | "sondehub" | "psk" | "directory" | "ohfd.org" => {
                    let mut st = ctrl.state.lock().unwrap();
                    let cur = match sub.as_str() {
                        "aprs" => st.config.aprs_igate_enabled,
                        "sondehub" => st.config.sondehub_enabled,
                        "psk" => st.config.pskreporter_ohfd_enabled,
                        _ => st.config.ohfd_directory_enabled,
                    };
                    let next = match parse_on_off(rest.get(1).copied(), cur) {
                        Ok(v) => v,
                        Err(e) => return CommandOutcome::Error(e),
                    };
                    match sub.as_str() {
                        "aprs" => st.config.aprs_igate_enabled = next,
                        "sondehub" => st.config.sondehub_enabled = next,
                        "psk" => st.config.pskreporter_ohfd_enabled = next,
                        _ => st.config.ohfd_directory_enabled = next,
                    }
                    drop(st);
                    CommandOutcome::Notice(format!(
                        "iGate {sub} set to {} — Save & Reconnect in Setup (5) to apply.",
                        if next { "ON" } else { "OFF" }
                    ))
                }
                _ => CommandOutcome::Error(
                    "Usage: /igate [status|aprs on|off|sondehub on|off|psk on|off|directory on|off]"
                        .into(),
                ),
            }
        }

        "/mltelem" => {
            let sub = rest.first().copied().unwrap_or("status").to_ascii_lowercase();
            match sub.as_str() {
                "status" | "" => {
                    let st = ctrl.state.lock().unwrap();
                    let (active, audio_on, up, q, last_utc, err) = st
                        .link_status
                        .as_ref()
                        .map(|ls| {
                            (
                                ls.ml_telemetry_enabled.unwrap_or(false),
                                ls.ml_telemetry_include_audio,
                                ls.ml_telemetry_uploaded,
                                ls.ml_telemetry_queued,
                                ls.ml_telemetry_last_upload_utc.clone(),
                                ls.ml_telemetry_last_error.clone(),
                            )
                        })
                        .unwrap_or((false, false, 0, 0, None, None));
                    let mut msg = format!(
                        "ML Telemetry {} | cfg: {} (audio: {}) | uploaded {up}, queued {q}",
                        if active {
                            if audio_on { "ON+AUDIO" } else { "ON" }
                        } else {
                            "OFF"
                        },
                        if st.config.ml_telemetry_enabled { "on" } else { "off" },
                        if st.config.ml_telemetry_include_audio { "on" } else { "off" },
                    );
                    if let Some(t) = last_utc {
                        msg.push_str(&format!(" | last {t}"));
                    }
                    if let Some(e) = err {
                        msg.push_str(&format!(" | err: {e}"));
                    }
                    CommandOutcome::Notice(msg)
                }
                "on" | "off" => {
                    let next = sub == "on";
                    {
                        let mut st = ctrl.state.lock().unwrap();
                        st.config.ml_telemetry_enabled = next;
                    }
                    CommandOutcome::Notice(format!(
                        "ML training telemetry set to {} — Save & Reconnect in Setup (5) to apply.",
                        if next { "ON" } else { "OFF" }
                    ))
                }
                "audio" => {
                    let mut st = ctrl.state.lock().unwrap();
                    let next = match parse_on_off(rest.get(1).copied(), st.config.ml_telemetry_include_audio) {
                        Ok(v) => v,
                        Err(e) => return CommandOutcome::Error(e),
                    };
                    st.config.ml_telemetry_include_audio = next;
                    drop(st);
                    CommandOutcome::Notice(if next {
                        "ML training RX audio clips set to ON (note: raw RX audio waveforms can identify stations via OHF headers, voice, or CW) — Save & Reconnect in Setup (5) to apply.".into()
                    } else {
                        "ML training RX audio clips set to OFF — Save & Reconnect in Setup (5) to apply.".into()
                    })
                }
                "preview" => {
                    ctrl.ml_telemetry_preview();
                    CommandOutcome::Notice("Building local scrubbed ML telemetry preview bundle...".into())
                }
                "upload" => {
                    ctrl.ml_telemetry_upload_now();
                    CommandOutcome::Notice("Triggering ML telemetry spool flush & upload...".into())
                }
                _ => CommandOutcome::Error(
                    "Usage: /mltelem [status|on|off|audio on|off|preview|upload]".into(),
                ),
            }
        }

        "/acm" => {
            let sub = rest.first().copied().unwrap_or("status").to_ascii_lowercase();
            match sub.as_str() {
                "status" | "" => {
                    let st = ctrl.state.lock().unwrap();
                    let live = st
                        .link_status
                        .as_ref()
                        .and_then(|ls| ls.acm_mode.as_deref())
                        .unwrap_or("(offline)");
                    let ver = st
                        .link_status
                        .as_ref()
                        .and_then(|ls| ls.ml_acm_model_version.as_deref())
                        .unwrap_or("-");
                    let cfg_m = ohf_app::config::normalize_acm_mode(&st.config.acm_mode);
                    CommandOutcome::Notice(format!(
                        "ACM policy: live={live} | cfg={cfg_m} | model={ver}"
                    ))
                }
                "classic" | "shadow" | "ml" => {
                    ctrl.set_acm_mode_live(&sub);
                    CommandOutcome::Notice(format!("Setting ACM policy mode to {sub}..."))
                }
                _ => CommandOutcome::Error("Usage: /acm [status|classic|shadow|ml]".into()),
            }
        }

        "/busyml" => {
            let sub = rest.first().copied().unwrap_or("status").to_ascii_lowercase();
            match sub.as_str() {
                "status" | "" => {
                    let st = ctrl.state.lock().unwrap();
                    let live = st
                        .link_status
                        .as_ref()
                        .and_then(|ls| ls.busy_ml_mode.as_deref())
                        .unwrap_or("(offline)");
                    let ver = st
                        .link_status
                        .as_ref()
                        .and_then(|ls| ls.ml_busy_model_version.as_deref())
                        .unwrap_or("-");
                    let cfg_m = ohf_app::config::normalize_busy_ml_mode(&st.config.busy_ml_mode);
                    CommandOutcome::Notice(format!(
                        "Channel-BUSY policy: live={live} | cfg={cfg_m} | model={ver}"
                    ))
                }
                "classic" | "shadow" | "ml" => {
                    ctrl.set_busy_ml_mode_live(&sub);
                    CommandOutcome::Notice(format!("Setting Channel-BUSY policy mode to {sub}..."))
                }
                _ => CommandOutcome::Error("Usage: /busyml [status|classic|shadow|ml]".into()),
            }
        }

        "/advise" | "/prop" => {
            let query = rest.join(" ");
            match ctrl.run_band_advisor(&query) {
                Ok(rep) => {
                    let lines = ohf_app::format_advisor_report_lines(&rep, 6);
                    {
                        let mut st = ctrl.state.lock().unwrap();
                        for line in &lines {
                            st.push_chat("ADVISOR", line.clone(), false, true);
                        }
                    }
                    let top = rep
                        .bands
                        .first()
                        .map(|b| {
                            format!(
                                "Best band for {}: {} ({:.4} MHz, {:.0}% open, {:+.1} dB, {})",
                                rep.target.label,
                                b.band,
                                b.dial_hz / 1e6,
                                b.open_prob * 100.0,
                                b.expected_snr_db,
                                b.rec_mode_gear
                            )
                        })
                        .unwrap_or_else(|| "No authorized HF bands in active profile.".into());
                    CommandOutcome::Notice(top)
                }
                Err(e) => CommandOutcome::Error(e),
            }
        }

        "/solar" => {
            let sub = rest.first().copied().unwrap_or("status").to_ascii_lowercase();
            match sub.as_str() {
                "status" | "" => {
                    let st = ctrl.state.lock().unwrap();
                    let s = &st.solar_indices;
                    let fetching = if st.solar_fetching { " (refreshing...)" } else { "" };
                    CommandOutcome::Notice(format!(
                        "Solar indices: SFI {:.0} | Kp {:.1} | A {} [{}]{fetching}",
                        s.sfi,
                        s.kp,
                        s.a_index,
                        s.source.label()
                    ))
                }
                "refresh" | "fetch" | "update" => {
                    ctrl.refresh_solar_indices();
                    CommandOutcome::Notice("Fetching live NOAA SWPC solar indices (SFI/Kp)...".into())
                }
                "set" => {
                    let sfi_s = rest.get(1).copied().unwrap_or("");
                    let kp_s = rest.get(2).copied().unwrap_or("");
                    let Ok(sfi) = sfi_s.parse::<f32>() else {
                        return CommandOutcome::Error("Usage: /solar set <sfi:60..300> <kp:0..9>".into());
                    };
                    let Ok(kp) = kp_s.parse::<f32>() else {
                        return CommandOutcome::Error("Usage: /solar set <sfi:60..300> <kp:0..9>".into());
                    };
                    match ctrl.set_solar_indices_manual(sfi, kp) {
                        Ok(s) => CommandOutcome::Notice(format!(
                            "Solar indices set manually: SFI {:.0} | Kp {:.1} | A {}",
                            s.sfi, s.kp, s.a_index
                        )),
                        Err(e) => CommandOutcome::Error(e),
                    }
                }
                _ => CommandOutcome::Error("Usage: /solar [status|refresh|set <sfi> <kp>]".into()),
            }
        }

        "/narrow" => {
            let arg = rest.first().copied().unwrap_or("").to_ascii_lowercase();
            match arg.as_str() {
                "on" | "1" | "true" => {
                    ctrl.set_narrow_only_live(true);
                    CommandOutcome::Notice("Switching session to 500 Hz Narrow Only...".into())
                }
                "off" | "0" | "false" | "wide" => {
                    ctrl.set_narrow_only_live(false);
                    CommandOutcome::Notice("Switching session to Wide mode...".into())
                }
                _ => CommandOutcome::Error("Usage: /narrow on|off".into()),
            }
        }

        "/profile" => {
            let sub = rest.first().copied().unwrap_or("");
            if sub.is_empty() || sub.eq_ignore_ascii_case("list") {
                let st = ctrl.state.lock().unwrap();
                let active_id = st.active_bandplan().profile.id.clone();
                let summary: Vec<String> = st
                    .bandplan_registry
                    .list()
                    .into_iter()
                    .map(|e| {
                        let mark = if e.profile.id == active_id { "*" } else { "" };
                        format!("{mark}{}[{}]", e.profile.id, e.source.badge())
                    })
                    .collect();
                return CommandOutcome::Notice(format!(
                    "Profiles (*active): {} | /profile <id|sync|import <path>|duplicate <id>|enforce on|off>",
                    summary.join(", ")
                ));
            }
            match sub.to_ascii_lowercase().as_str() {
                "sync" | "update" => {
                    ctrl.check_verified_profiles();
                    CommandOutcome::Notice("Checking verified bandplan profile catalog...".into())
                }
                "reload" => {
                    ctrl.reload_bandplan_profiles();
                    CommandOutcome::Notice("Reloaded bandplan profiles from disk.".into())
                }
                "import" => {
                    let tail = line
                        .splitn(3, char::is_whitespace)
                        .nth(2)
                        .unwrap_or("")
                        .trim();
                    let (overwrite, path_s) = if let Some(after) = tail.strip_prefix("--force") {
                        if after.is_empty() || after.starts_with(char::is_whitespace) {
                            (true, after.trim())
                        } else {
                            (false, tail)
                        }
                    } else if let Some(before) = tail.strip_suffix("--force") {
                        if before.is_empty() || before.ends_with(char::is_whitespace) {
                            (true, before.trim())
                        } else {
                            (false, tail)
                        }
                    } else {
                        (false, tail)
                    };
                    if path_s.is_empty() {
                        return CommandOutcome::Error(
                            "Usage: /profile import [--force] <path.toml>".into(),
                        );
                    }
                    match ctrl.import_profile_file(&PathBuf::from(path_s), overwrite) {
                        Ok((p, dest)) => CommandOutcome::Notice(format!(
                            "Imported {} ({}) -> {}",
                            p.name,
                            p.id,
                            dest.display()
                        )),
                        Err(ohf_proto::BandplanError::AlreadyExists(id)) => CommandOutcome::Error(
                            format!(
                                "Custom profile '{id}' already exists — rerun with '/profile import --force {path_s}' to overwrite it."
                            ),
                        ),
                        Err(e) => CommandOutcome::Error(format!("Import failed: {e}")),
                    }
                }
                "duplicate" | "clone" => {
                    let new_id = rest.get(1).copied().unwrap_or("");
                    if new_id.is_empty() {
                        return CommandOutcome::Error(
                            "Usage: /profile duplicate <new-id> [Display Name]".into(),
                        );
                    }
                    let new_name = if rest.len() > 2 {
                        rest[2..].join(" ")
                    } else {
                        String::new()
                    };
                    match ctrl.duplicate_active_profile(new_id, &new_name) {
                        Ok((p, dest)) => CommandOutcome::Notice(format!(
                            "Duplicated as {} -> {}",
                            p.id,
                            dest.display()
                        )),
                        Err(e) => CommandOutcome::Error(format!("Duplicate failed: {e}")),
                    }
                }
                "enforce" => {
                    let val = rest.get(1).copied().unwrap_or("").to_ascii_lowercase();
                    match val.as_str() {
                        "on" | "true" | "1" => {
                            ctrl.set_enforce_bandplan(true);
                            CommandOutcome::Notice("Strict bandplan enforcement enabled.".into())
                        }
                        "off" | "false" | "0" => {
                            ctrl.set_enforce_bandplan(false);
                            CommandOutcome::Notice(
                                "Bandplan enforcement set to advisory warnings.".into(),
                            )
                        }
                        _ => CommandOutcome::Error("Usage: /profile enforce on|off".into()),
                    }
                }
                other => match ctrl.set_bandplan_profile(other) {
                    Ok(name) => CommandOutcome::Notice(format!("Switched bandplan profile to {name} ({other}).")),
                    Err(e) => CommandOutcome::Error(e),
                },
            }
        }

        "/beacon" => match ctrl.send_beacon_now() {
            Ok(()) => CommandOutcome::Notice("Beacon TX requested.".into()),
            Err(msg) => CommandOutcome::Error(msg),
        },

        "/join" => {
            let Some(group) = rest.first() else {
                return CommandOutcome::Error("Usage: /join <#GROUP>".into());
            };
            ctrl.join_talkgroup(group);
            CommandOutcome::Notice(format!("Joining talkgroup {group}..."))
        }

        "/leave" => {
            let Some(group) = rest.first() else {
                return CommandOutcome::Error("Usage: /leave <#GROUP>".into());
            };
            ctrl.leave_talkgroup(group);
            CommandOutcome::Notice(format!("Leaving talkgroup {group}..."))
        }

        "/groups" => {
            let st = ctrl.state.lock().unwrap();
            let groups = st
                .link_status
                .as_ref()
                .map(|ls| ls.joined_talkgroups.clone())
                .unwrap_or_default();
            let rel = st
                .link_status
                .as_ref()
                .map(|ls| ls.relay_enabled)
                .unwrap_or(false);
            if groups.is_empty() {
                CommandOutcome::Notice(format!(
                    "No talkgroups joined (relay={}). Use /join #PNWNET",
                    if rel { "ON" } else { "off" }
                ))
            } else {
                CommandOutcome::Notice(format!(
                    "Joined talkgroups: {} (relay={})",
                    groups.join(", "),
                    if rel { "ON" } else { "off" }
                ))
            }
        }

        "/say" => {
            let Some(group) = rest.first() else {
                return CommandOutcome::Error("Usage: /say <#GROUP> <message>".into());
            };
            if rest.len() < 2 {
                return CommandOutcome::Error("Usage: /say <#GROUP> <message>".into());
            }
            let text = rest[1..].join(" ");
            match ctrl.send_talkgroup_chat(group, &text, None, None) {
                Ok(()) => CommandOutcome::Notice(format!("Queued roundtable message to {group}.")),
                Err(msg) => CommandOutcome::Error(msg),
            }
        }

        "/relay" => {
            let sub = rest.first().copied().unwrap_or("").to_ascii_lowercase();
            match sub.as_str() {
                "on" | "true" | "1" => {
                    ctrl.set_relay_enabled(true);
                    CommandOutcome::Notice("Requesting attended 1-hop relay ON...".into())
                }
                "off" | "false" | "0" => {
                    ctrl.set_relay_enabled(false);
                    CommandOutcome::Notice("Disabling attended 1-hop relay...".into())
                }
                "last" => {
                    if let Some(peer) = ctrl
                        .state
                        .lock()
                        .unwrap()
                        .pota_qso
                        .in_flight_peer()
                        .map(str::to_owned)
                    {
                        return CommandOutcome::Error(format!(
                            "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or run /cancel."
                        ));
                    }
                    let group = rest.get(1).map(|s| (*s).to_owned());
                    ctrl.relay_last_talkgroup(group);
                    CommandOutcome::Notice("Requesting manual 1-hop relay of last message...".into())
                }
                "" => {
                    let (rel, cnt) = {
                        let st = ctrl.state.lock().unwrap();
                        st.link_status
                            .as_ref()
                            .map(|ls| (ls.relay_enabled, ls.relay_tx_count))
                            .unwrap_or((false, 0))
                    };
                    CommandOutcome::Notice(format!(
                        "1-hop relay: {} ({cnt} relayed) | Usage: /relay on|off|last [#GROUP]",
                        if rel { "ON" } else { "off" }
                    ))
                }
                _ => CommandOutcome::Error("Usage: /relay [on|off|last [#GROUP]]".into()),
            }
        }

        "/bulletin" => {
            let sub = rest.first().copied().unwrap_or("list").to_ascii_lowercase();
            match sub.as_str() {
                "list" => {
                    let st = ctrl.state.lock().unwrap();
                    if st.bulletins.is_empty() {
                        CommandOutcome::Notice(
                            "No active bulletins. Usage: /bulletin send|file|list|req|fill".into(),
                        )
                    } else {
                        let items: Vec<String> = st
                            .bulletins
                            .iter()
                            .rev()
                            .take(6)
                            .map(|b| {
                                format!(
                                    "#{} {} ({} {}/{} {})",
                                    b.bid,
                                    if b.title.is_empty() { "unnamed" } else { b.title.as_str() },
                                    b.orig,
                                    b.received_blocks,
                                    b.total_blocks,
                                    b.phase
                                )
                            })
                            .collect();
                        CommandOutcome::Notice(format!("Bulletins: {}", items.join(" | ")))
                    }
                }
                "send" => {
                    // /bulletin send <#GROUP|QST> <title> | <text>
                    let tail = line
                        .splitn(3, char::is_whitespace)
                        .nth(2)
                        .unwrap_or("")
                        .trim();
                    let Some((dst_and_title, body)) = tail.split_once('|') else {
                        return CommandOutcome::Error(
                            "Usage: /bulletin send <#GROUP|QST> <title> | <message text>".into(),
                        );
                    };
                    let mut dt_parts = dst_and_title.split_whitespace();
                    let Some(dst) = dt_parts.next() else {
                        return CommandOutcome::Error(
                            "Usage: /bulletin send <#GROUP|QST> <title> | <message text>".into(),
                        );
                    };
                    let title: String = dt_parts.collect::<Vec<_>>().join(" ");
                    let body_t = body.trim();
                    if body_t.is_empty() {
                        return CommandOutcome::Error("Bulletin text after '|' must not be empty.".into());
                    }
                    let title_eff = if title.is_empty() { "bulletin.txt" } else { title.as_str() };
                    match ctrl.send_bulletin(
                        dst,
                        title_eff,
                        body_t.as_bytes().to_vec(),
                        None,
                        true,
                        None,
                    ) {
                        Ok(()) => CommandOutcome::Notice(format!(
                            "Queuing bulletin '{title_eff}' to {dst}..."
                        )),
                        Err(msg) => CommandOutcome::Error(msg),
                    }
                }
                "file" => {
                    if let Some(peer) = ctrl
                        .state
                        .lock()
                        .unwrap()
                        .pota_qso
                        .in_flight_peer()
                        .map(str::to_owned)
                    {
                        return CommandOutcome::Error(format!(
                            "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or run /cancel."
                        ));
                    }
                    let Some(dst) = rest.get(1) else {
                        return CommandOutcome::Error("Usage: /bulletin file <#GROUP|QST> <path>".into());
                    };
                    let path_s = rest.get(2..).map(|s| s.join(" ")).unwrap_or_default();
                    if path_s.trim().is_empty() {
                        return CommandOutcome::Error("Usage: /bulletin file <#GROUP|QST> <path>".into());
                    }
                    ctrl.send_bulletin_file(dst, &PathBuf::from(path_s.trim()), None, true, None);
                    CommandOutcome::Notice(format!("Queuing file bulletin '{}' to {dst}...", path_s.trim()))
                }
                "req" => {
                    if let Some(peer) = ctrl
                        .state
                        .lock()
                        .unwrap()
                        .pota_qso
                        .in_flight_peer()
                        .map(str::to_owned)
                    {
                        return CommandOutcome::Error(format!(
                            "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or run /cancel."
                        ));
                    }
                    let (Some(orig), Some(bid_s)) = (rest.get(1), rest.get(2)) else {
                        return CommandOutcome::Error(
                            "Usage: /bulletin req <ORIG> <BID> [DST]".into(),
                        );
                    };
                    let Ok(bid) = bid_s.parse::<u16>() else {
                        return CommandOutcome::Error("Bulletin BID must be an integer 1..=65535.".into());
                    };
                    // Default to the bulletin's own destination; never guess a group.
                    let dst = match rest.get(3) {
                        Some(d) => (*d).to_owned(),
                        None => match ctrl.state.lock().unwrap().bulletin_dst(orig, bid) {
                            Some(d) => d,
                            None => {
                                return CommandOutcome::Error(format!(
                                    "Destination of {orig} bid={bid} is unknown. Usage: /bulletin req <ORIG> <BID> <DST>"
                                ));
                            }
                        },
                    };
                    let dst = dst.as_str();
                    ctrl.request_bulletin_fills(orig, bid, dst, None, None);
                    CommandOutcome::Notice(format!(
                        "Requesting fills for {orig} bid={bid} -> {dst}..."
                    ))
                }
                "fill" => {
                    if let Some(peer) = ctrl
                        .state
                        .lock()
                        .unwrap()
                        .pota_qso
                        .in_flight_peer()
                        .map(str::to_owned)
                    {
                        return CommandOutcome::Error(format!(
                            "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or run /cancel."
                        ));
                    }
                    let Some(bid_s) = rest.get(1) else {
                        return CommandOutcome::Error("Usage: /bulletin fill <BID> [DST]".into());
                    };
                    let Ok(bid) = bid_s.parse::<u16>() else {
                        return CommandOutcome::Error("Bulletin BID must be an integer 1..=65535.".into());
                    };
                    let dst = rest.get(2).map(|s| (*s).to_owned());
                    let orig = ctrl.state.lock().unwrap().bulletin_unique_orig(bid);
                    ctrl.send_bulletin_fills(bid, orig, dst, vec![], false, None, None);
                    CommandOutcome::Notice(format!("Queuing attended fill blocks for bid={bid}..."))
                }
                _ => CommandOutcome::Error(
                    "Usage: /bulletin <list|send <#GROUP> <title> | <text>|file <#GROUP> <path>|req <ORIG> <BID> [DST]|fill <BID> [DST]>".into(),
                ),
            }
        }

        "/id" => match ctrl.id_now() {
            Ok(()) => CommandOutcome::Notice("CW ID TX requested.".into()),
            Err(msg) => CommandOutcome::Error(msg),
        },

        "/hold" => {
            let cur = {
                let st = ctrl.state.lock().unwrap();
                st.link_status.as_ref().map(|ls| ls.tx_hold).unwrap_or(false)
            };
            match parse_on_off(rest.first().copied(), cur) {
                Ok(next) => {
                    ctrl.set_tx_hold(next);
                    CommandOutcome::Notice(if next {
                        "TX HOLD enabled.".into()
                    } else {
                        "TX HOLD cleared.".into()
                    })
                }
                Err(e) => CommandOutcome::Error(e),
            }
        }

        "/ignore-busy" => {
            let cur = {
                let st = ctrl.state.lock().unwrap();
                st.link_status
                    .as_ref()
                    .map(|ls| ls.ignore_busy)
                    .unwrap_or(false)
            };
            match parse_on_off(rest.first().copied(), cur) {
                Ok(next) => {
                    ctrl.set_ignore_busy(next);
                    CommandOutcome::Notice(if next {
                        "BUSY override enabled (use with caution).".into()
                    } else {
                        "BUSY protection restored.".into()
                    })
                }
                Err(e) => CommandOutcome::Error(e),
            }
        }

        "/busy" => {
            let Some(sens_raw) = rest.first() else {
                return CommandOutcome::Error("Usage: /busy <normal|low> [extra_offset_db]".into());
            };
            let sens = sens_raw.to_ascii_lowercase();
            if sens != "normal" && sens != "low" {
                return CommandOutcome::Error("BUSY sensitivity must be 'normal' or 'low'".into());
            }
            let offset = if let Some(off_s) = rest.get(1) {
                match off_s.parse::<f32>() {
                    Ok(v) if (-10.0..=20.0).contains(&v) => v,
                    _ => {
                        return CommandOutcome::Error(
                            "BUSY offset dB must be a number in -10..=20".into(),
                        );
                    }
                }
            } else {
                ctrl.state.lock().unwrap().config.busy_threshold_offset_db
            };
            ctrl.set_busy_settings_live(sens.clone(), offset);
            CommandOutcome::Notice(format!("BUSY updated: {sens} ({offset:+.1} dB)"))
        }

        "/tx-expire" => {
            let Some(val) = rest.first() else {
                return CommandOutcome::Error("Usage: /tx-expire <seconds|off>".into());
            };
            let low = val.to_ascii_lowercase();
            if matches!(low.as_str(), "off" | "none" | "0") {
                ctrl.set_tx_expire_live(None);
                CommandOutcome::Notice("Pending TX auto-expire disabled.".into())
            } else if let Ok(sec) = low.parse::<f32>() {
                if sec.is_finite() && (5.0..=3600.0).contains(&sec) {
                    ctrl.set_tx_expire_live(Some(sec));
                    CommandOutcome::Notice(format!("Pending TX auto-expire set to {sec:.0} s."))
                } else {
                    CommandOutcome::Error("tx-expire must be 5..=3600 seconds or 'off'".into())
                }
            } else {
                CommandOutcome::Error("Usage: /tx-expire <seconds|off>".into())
            }
        }

        "/tx-gain" => {
            let Some(val) = rest.first() else {
                return CommandOutcome::Error("Usage: /tx-gain <0.05..1.50>".into());
            };
            match val.parse::<f32>() {
                Ok(g) if g.is_finite() && (0.05..=1.5).contains(&g) => {
                    match ctrl.set_tx_gain_for_active_band(g, true) {
                        Some(b) => CommandOutcome::Notice(format!(
                            "TX gain set to {g:.2} (saved for {b})."
                        )),
                        None => CommandOutcome::Notice(format!("TX gain set to {g:.2}.")),
                    }
                }
                _ => CommandOutcome::Error("TX gain must be between 0.05 and 1.50".into()),
            }
        }

        "/ptt-test" => {
            let ms = rest
                .first()
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(500)
                .clamp(100, 3000);
            match ctrl.ptt_test(ms) {
                Ok(()) => CommandOutcome::Notice(format!("PTT test requested ({ms} ms).")),
                Err(msg) => CommandOutcome::Error(msg),
            }
        }

        "/cancel" => match rest.first().map(|s| s.to_ascii_lowercase()).as_deref() {
            None | Some("all") => {
                ctrl.cancel_pending_tx(None, None);
                CommandOutcome::Notice("Canceled all pending TX items.".into())
            }
            Some(seq_s) => match seq_s.parse::<u16>() {
                Ok(seq) => {
                    ctrl.cancel_pending_tx(Some(seq), None);
                    CommandOutcome::Notice(format!("Canceled pending TX seq={seq}."))
                }
                Err(_) => CommandOutcome::Error("Usage: /cancel [seq|all]".into()),
            },
        },

        "/clear-heard" => {
            ctrl.clear_heard();
            CommandOutcome::Notice("Cleared heard stations list.".into())
        }

        "/log" => {
            let Some(call_raw) = rest.first() else {
                return CommandOutcome::Error(
                    "Usage: /log <CALL> [RST_SENT] [RST_RCVD] [GRID] [COMMENT...]".into(),
                );
            };
            let call = call_raw.trim().to_ascii_uppercase();
            let (freq_hz, submode, heard_grid, heard_snr, their_sig, their_sig_info) = {
                let st = ctrl.state.lock().unwrap();
                let heard = st.heard.get(&call).or_else(|| {
                    st.heard
                        .values()
                        .find(|h| ohf_app::same_station_callsign(&h.callsign, &call))
                });
                let eff_slot = heard.map(|h| h.carrier_hz).unwrap_or(active_slot_hz);
                let freq = ohf_app::effective_rf_freq_hz(
                    st.link_status.as_ref().and_then(|ls| ls.dial_freq_hz),
                    st.config.manual_freq_hz,
                    eff_slot,
                );
                let is_narrow = st.effective_narrow_only()
                    || st.config.pota_qso.narrow_gear != ohf_app::NarrowQsoGear::Auto
                    || (eff_slot - ohf_proto::USB_CARRIER_HZ).abs() >= 40.0;
                let sub = if is_narrow {
                    "OHF500".to_owned()
                } else {
                    "OHF2800".to_owned()
                };
                let (sig, sig_info) = st.heard_fast_qso_sig_for_call(&call);
                (
                    freq,
                    sub,
                    heard.map(|h| h.grid.clone()).unwrap_or_default(),
                    heard.map(|h| format!("{:+.0}", h.snr_db)).unwrap_or_else(|| "+00".into()),
                    sig,
                    sig_info,
                )
            };
            let rst_sent = rest.get(1).copied().unwrap_or(&heard_snr).to_owned();
            let rst_rcvd = rest.get(2).copied().unwrap_or("+00").to_owned();
            let gridsquare = rest.get(3).copied().unwrap_or(&heard_grid).to_owned();
            let comment = if rest.len() > 4 {
                rest[4..].join(" ")
            } else {
                String::new()
            };
            ctrl.log_qso(QsoLogEntry {
                call: call.clone(),
                utc: Utc::now(),
                freq_hz,
                submode,
                rst_sent,
                rst_rcvd,
                gridsquare,
                comment,
                sig: their_sig,
                sig_info: their_sig_info,
                ..Default::default()
            });
            CommandOutcome::Notice(format!("Logged QSO with {call} to ADIF."))
        }

        "/pota" | "/sota" | "/contest" => {
            let target_mode = match cmd.as_str() {
                "/sota" => ohf_app::FieldQsoMode::Sota,
                "/contest" => ohf_app::FieldQsoMode::Contest,
                _ => ohf_app::FieldQsoMode::Pota,
            };
            let arg = rest.first().copied().unwrap_or("");
            if arg.eq_ignore_ascii_case("status") {
                let (cfg, stats) = {
                    let st = ctrl.state.lock().unwrap();
                    let s = ohf_app::compute_activation_stats(
                        &st.qso_log,
                        &st.config.pota_qso,
                        Utc::now().date_naive(),
                    );
                    (st.config.pota_qso.clone(), s)
                };
                return CommandOutcome::Notice(format!(
                    "Field QSO: mode={} role={} ref={} gear={} ack={} (retries={}) autolog={} today={}/{}",
                    cfg.mode.label(),
                    cfg.role.label(),
                    if cfg.my_ref.is_empty() { "-" } else { cfg.my_ref.as_str() },
                    cfg.narrow_gear.short_id(),
                    if cfg.effective_quick_ack() { "on" } else { "off" },
                    cfg.max_retries,
                    if cfg.auto_log_on_ack { "on" } else { "off" },
                    stats.unique_calls_today,
                    stats.target_qsos,
                ));
            }
            let mut cfg = ctrl.state.lock().unwrap().config.pota_qso.clone();
            if arg.eq_ignore_ascii_case("off") || arg.eq_ignore_ascii_case("casual") {
                cfg.mode = ohf_app::FieldQsoMode::Casual;
                ctrl.set_pota_qso_config(cfg);
                return CommandOutcome::Notice("Field QSO mode set to Casual.".into());
            }
            cfg.mode = target_mode;
            if !arg.is_empty() {
                cfg.my_ref = arg.to_ascii_uppercase();
            }
            let lbl = cfg.mode.label();
            let my_ref = cfg.my_ref.clone();
            ctrl.set_pota_qso_config(cfg);
            if my_ref.is_empty() {
                CommandOutcome::Notice(format!("Field QSO mode set to {lbl} (no ref set)."))
            } else {
                CommandOutcome::Notice(format!("Field QSO mode set to {lbl} (MY_SIG_INFO={my_ref})."))
            }
        }

        "/role" => {
            let Some(arg) = rest.first() else {
                let role = ctrl.state.lock().unwrap().config.pota_qso.role;
                return CommandOutcome::Notice(format!(
                    "Current Field QSO role: {} (usage: /role activator|hunter)",
                    role.label()
                ));
            };
            let Some(role) = ohf_app::FieldQsoRole::parse(arg) else {
                return CommandOutcome::Error("Usage: /role activator|hunter".into());
            };
            let mut cfg = ctrl.state.lock().unwrap().config.pota_qso.clone();
            cfg.role = role;
            ctrl.set_pota_qso_config(cfg);
            CommandOutcome::Notice(format!("Field QSO role set to {}.", role.label()))
        }

        "/qgear" => {
            let Some(arg) = rest.first() else {
                let g = ctrl.state.lock().unwrap().config.pota_qso.narrow_gear;
                return CommandOutcome::Notice(format!(
                    "Current narrow Fast-QSO gear: {} (usage: /qgear auto|g0|n0|n1|n1h|n2)",
                    g.label()
                ));
            };
            let Some(g) = ohf_app::NarrowQsoGear::parse(arg) else {
                return CommandOutcome::Error("Usage: /qgear auto|g0|n0|n1|n1h|n2".into());
            };
            let mut cfg = ctrl.state.lock().unwrap().config.pota_qso.clone();
            cfg.narrow_gear = g;
            ctrl.set_pota_qso_config(cfg);
            CommandOutcome::Notice(format!("Narrow Fast-QSO gear set to {}.", g.label()))
        }

        "/qack" => {
            let Some(arg) = rest.first() else {
                let cfg = ctrl.state.lock().unwrap().config.pota_qso.clone();
                return CommandOutcome::Notice(format!(
                    "Quick-ACK ({}) is {} (max_retries={}; usage: /qack on|off [0..3] | clear)",
                    cfg.mode.label(),
                    if cfg.effective_quick_ack() { "ON" } else { "OFF" },
                    cfg.max_retries
                ));
            };
            let mut cfg = ctrl.state.lock().unwrap().config.pota_qso.clone();
            match arg.to_ascii_lowercase().as_str() {
                "clear" => match ctrl.clear_active_fast_qso() {
                    Ok(()) => return CommandOutcome::Notice("Cleared active Quick-ACK status.".into()),
                    Err(msg) => return CommandOutcome::Error(msg),
                },
                "on" | "true" | "1" => cfg.set_effective_quick_ack(true),
                "off" | "false" | "0" => cfg.set_effective_quick_ack(false),
                _ => {
                    return CommandOutcome::Error(
                        "Usage: /qack on|off [retries 0..3] | clear".into(),
                    )
                }
            }
            if let Some(r_str) = rest.get(1) {
                match r_str.parse::<u8>() {
                    Ok(r) if r <= ohf_app::MAX_FAST_QSO_RETRIES => cfg.max_retries = r,
                    _ => return CommandOutcome::Error("Retries must be 0..=3.".into()),
                }
            }
            let en = cfg.effective_quick_ack();
            let retries = cfg.max_retries;
            ctrl.set_pota_qso_config(cfg);
            CommandOutcome::Notice(format!(
                "Fast-QSO Quick-ACK {} (Chase RV3 retries={retries}).",
                if en { "enabled" } else { "disabled" }
            ))
        }

        "/autolog" => {
            let Some(arg) = rest.first() else {
                let en = ctrl.state.lock().unwrap().config.pota_qso.auto_log_on_ack;
                return CommandOutcome::Notice(format!(
                    "Fast-QSO Auto-Log is {} (usage: /autolog on|off|undo)",
                    if en { "ON" } else { "OFF" }
                ));
            };
            match arg.to_ascii_lowercase().as_str() {
                "undo" => {
                    if ctrl.undo_last_auto_qso() {
                        CommandOutcome::Notice("Undid last auto-logged QSO.".into())
                    } else {
                        CommandOutcome::Error("No recent auto-logged QSO to undo.".into())
                    }
                }
                "on" | "true" | "1" => {
                    let mut cfg = ctrl.state.lock().unwrap().config.pota_qso.clone();
                    cfg.auto_log_on_ack = true;
                    ctrl.set_pota_qso_config(cfg);
                    CommandOutcome::Notice("Fast-QSO Auto-Log enabled.".into())
                }
                "off" | "false" | "0" => {
                    let mut cfg = ctrl.state.lock().unwrap().config.pota_qso.clone();
                    cfg.auto_log_on_ack = false;
                    ctrl.set_pota_qso_config(cfg);
                    CommandOutcome::Notice("Fast-QSO Auto-Log disabled.".into())
                }
                _ => CommandOutcome::Error("Usage: /autolog on|off|undo".into()),
            }
        }

        "/work" => {
            if let Some(err) = missing_callsign_error(ctrl) {
                return err;
            }
            let Some(call_raw) = rest.first() else {
                return CommandOutcome::Error("Usage: /work <CALL> [exchange...]".into());
            };
            let call = call_raw.to_ascii_uppercase();
            let exch = if rest.len() > 1 {
                rest[1..].join(" ")
            } else {
                String::new()
            };
            let (qack, hunter_cd, hunter_awaiting_rr73, act_cd, in_flight_peer) = {
                let st = ctrl.state.lock().unwrap();
                let now = std::time::Instant::now();
                let eff_role = st.config.pota_qso.effective_role();
                let qack_on = st.config.pota_qso.effective_quick_ack();
                let h_cd = if eff_role == ohf_app::FieldQsoRole::Hunter {
                    st.pota_qso.hunter_cooldown_remaining_sec(&call, now)
                } else {
                    0
                };
                let awaiting_rr73 = eff_role == ohf_app::FieldQsoRole::Hunter
                    && !qack_on
                    && !st.pota_qso.hunter_awaiting_rr73_for.is_empty()
                    && ohf_app::same_station_callsign(&st.pota_qso.hunter_awaiting_rr73_for, &call);
                let a_cd = if eff_role == ohf_app::FieldQsoRole::Activator && !qack_on {
                    st.pota_qso.activator_cooldown_remaining_sec(now)
                } else {
                    0
                };
                let in_flight = st.pota_qso.in_flight_peer().map(str::to_owned);
                (qack_on, h_cd, awaiting_rr73, a_cd, in_flight)
            };
            if let Some(peer) = in_flight_peer {
                return CommandOutcome::Error(format!(
                    "Fast-QSO TX / Chase RV3 ACK wait to {peer} is already in progress — wait or run /cancel."
                ));
            }
            if hunter_awaiting_rr73 {
                return CommandOutcome::Error(format!(
                    "{call} already sent their report — press [r] or run /rr73 {call} to confirm and log (or /qack clear to re-call)."
                ));
            }
            if hunter_cd > 0 {
                return CommandOutcome::Error(format!(
                    "In {call}'s pileup queue — stand by ({hunter_cd}s remaining, or /qack clear to override)."
                ));
            }
            if act_cd > 0 {
                return CommandOutcome::Error(format!(
                    "Waiting for {call}'s RR73 — retry unlocks in {act_cd}s (or /qack clear to override)."
                ));
            }
            ctrl.send_fast_qso_turn(&call, "EXCH", &exch, None, None, "", "", "", "", "");
            if qack {
                CommandOutcome::Notice(format!("Sent Quick-ACK EXCH to {call}."))
            } else {
                CommandOutcome::Notice(format!("Sent EXCH to {call}."))
            }
        }

        "/dismiss" => {
            let Some(call_raw) = rest.first() else {
                return CommandOutcome::Error("Usage: /dismiss <CALL>".into());
            };
            let call = call_raw.trim().to_ascii_uppercase();
            if call.is_empty() {
                return CommandOutcome::Error("Usage: /dismiss <CALL>".into());
            }
            ctrl.dismiss_pota_pileup_call(&call);
            CommandOutcome::Notice(format!("Dismissed {call} from pileup queue."))
        }

        "/rr73" => {
            if let Some(err) = missing_callsign_error(ctrl) {
                return err;
            }
            if let Some(peer) = ctrl
                .state
                .lock()
                .unwrap()
                .pota_qso
                .in_flight_peer()
                .map(str::to_owned)
            {
                return CommandOutcome::Error(format!(
                    "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or run /cancel."
                ));
            }
            let call = rest
                .first()
                .map(|s| s.to_ascii_uppercase())
                .or_else(|| {
                    ctrl.state
                        .lock()
                        .unwrap()
                        .pota_qso
                        .active
                        .as_ref()
                        .map(|a| a.peer_call.clone())
                });
            let Some(call) = call else {
                return CommandOutcome::Error("Usage: /rr73 <CALL> (or have an active Fast-QSO peer)".into());
            };
            ctrl.send_fast_qso_turn(&call, "TU", "RR73", None, None, "", "", "", "", "");
            CommandOutcome::Notice(format!("Sent RR73 (TU) to {call}."))
        }

        "/tunext" => {
            if let Some(err) = missing_callsign_error(ctrl) {
                return err;
            }
            if let Some(peer) = ctrl
                .state
                .lock()
                .unwrap()
                .pota_qso
                .in_flight_peer()
                .map(str::to_owned)
            {
                return CommandOutcome::Error(format!(
                    "Waiting for {peer}'s ACK — let it finish before /tunext (or run /cancel)."
                ));
            }
            let cur = rest
                .first()
                .map(|s| s.to_ascii_uppercase())
                .or_else(|| {
                    ctrl.state
                        .lock()
                        .unwrap()
                        .pota_qso
                        .active
                        .as_ref()
                        .map(|a| a.peer_call.clone())
                })
                .unwrap_or_default();
            match ctrl.send_fast_qso_tu_next(&cur) {
                Some(next) => CommandOutcome::Notice(format!("Sent TUNEXT: TU {cur} | NOW {next}.")),
                None => CommandOutcome::Error("No other station waiting in the narrow pileup queue.".into()),
            }
        }

        "/spot" => {
            if let Some(err) = missing_callsign_error(ctrl) {
                return err;
            }
            if let Some(peer) = ctrl
                .state
                .lock()
                .unwrap()
                .pota_qso
                .in_flight_peer()
                .map(str::to_owned)
            {
                return CommandOutcome::Error(format!(
                    "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or run /cancel before self-spotting."
                ));
            }
            if !rest
                .first()
                .is_some_and(|a| a.eq_ignore_ascii_case("confirm"))
            {
                return CommandOutcome::Notice(
                    "OHFD30 self-spot keys a 28s burst — run `/spot confirm` (or press `p` twice) to transmit."
                        .into(),
                );
            }
            match ctrl.send_pota_ohfd_self_spot() {
                Ok(summary) => CommandOutcome::Notice(format!("Queued {summary}.")),
                Err(reason) => CommandOutcome::Error(reason),
            }
        }

        "/diag" => {
            let summary = line["/diag".len()..].trim().to_owned();
            let input = DiagnosticReportInput {
                kind: ReportKind::Bug,
                summary,
                ..DiagnosticReportInput::default()
            };
            match export_diagnostics_unlocked(ctrl, &input) {
                Ok(bundle) => CommandOutcome::Notice(format!(
                    "Diagnostics saved: {} ({} KiB, {} logs, {} WAVs)",
                    bundle.zip_path.display(),
                    bundle.zip_bytes / 1024,
                    bundle.jsonl_count,
                    bundle.wav_count
                )),
                Err(e) => CommandOutcome::Error(format!("Diagnostics export failed: {e}")),
            }
        }

        "/update" => {
            ctrl.check_for_updates(true);
            CommandOutcome::Notice("Checking GitHub Releases for updates...".into())
        }

        "/update-install" => {
            let rel_opt = {
                let st = ctrl.state.lock().unwrap();
                match &st.update_state {
                    UpdateState::Available(rel) => Some((**rel).clone()),
                    _ => None,
                }
            };
            if let Some(rel) = rel_opt {
                let tag = rel.tag_name.clone();
                ctrl.install_available_update(rel);
                CommandOutcome::Notice(format!("Downloading and verifying {tag}..."))
            } else {
                CommandOutcome::Error("No available update cached — run /update first.".into())
            }
        }

        _ => CommandOutcome::Error(format!(
            "Unknown command '{cmd}'. Type /help for available commands."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_app::ClientConfig;

    #[test]
    fn qsy_parser_handles_bands_absolute_and_relative_khz_offsets() {
        assert_eq!(parse_qsy_or_offset_hz("20m", None), Some(14_145_000.0));
        assert_eq!(parse_qsy_or_offset_hz("40m", None), Some(7_088_000.0));
        assert_eq!(parse_qsy_or_offset_hz("14.115", None), Some(14_115_000.0));
        assert_eq!(
            parse_qsy_or_offset_hz("+5", Some(14_115_000.0)),
            Some(14_120_000.0)
        );
        assert_eq!(
            parse_qsy_or_offset_hz("-3.5khz", Some(14_115_000.0)),
            Some(14_111_500.0)
        );
        assert_eq!(
            parse_qsy_or_offset_hz("+500hz", Some(14_115_000.0)),
            Some(14_115_500.0)
        );
        assert_eq!(parse_qsy_or_offset_hz("+5", None), None);
    }

    #[test]
    fn slash_commands_validate_arguments_cleanly() {
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));
        assert_eq!(
            execute_input_line("/help", &ctrl, 1500.0),
            CommandOutcome::SwitchTab(5)
        );
        assert_eq!(
            execute_input_line("/quit", &ctrl, 1500.0),
            CommandOutcome::Quit
        );
        assert!(matches!(
            execute_input_line("/connect", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/connect W7AW G2 9999", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/qsy notafreq", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/busy invalid", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/tx-gain 9.9", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/unknown", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
    }

    #[test]
    fn cq_and_autocq_refuse_to_transmit_without_a_callsign() {
        // A fresh profile (N0CALL placeholder) and a blank callsign are both refused.
        let blank = ClientConfig {
            callsign: "  ".into(),
            ..ClientConfig::default()
        };
        let fresh = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));
        assert!(matches!(
            execute_input_line("/cq", &fresh, 1500.0),
            CommandOutcome::Error(_)
        ));
        let ctrl = Arc::new(AppController::new(blank, Arc::new(|| {})));
        for cmd in ["/cq", "/cq hello", "/autocq", "/autocq start 30 5 test"] {
            match execute_input_line(cmd, &ctrl, 1500.0) {
                CommandOutcome::Error(e) => assert!(e.contains("callsign"), "{cmd}: {e}"),
                other => panic!("{cmd} must be refused without a callsign, got {other:?}"),
            }
        }
        assert!(!ctrl.state.lock().unwrap().auto_cq.active);
        // Stopping Auto-CQ never needs a callsign.
        assert!(matches!(
            execute_input_line("/autocq stop", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
    }

    #[test]
    fn profile_and_narrow_slash_commands_drive_regional_qsy() {
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));
        let test_prof_name = format!("_test_bandplan_{}", std::process::id());
        ctrl.state.lock().unwrap().profile_name = Some(test_prof_name.clone());

        // List profiles
        match execute_input_line("/profile", &ctrl, 1500.0) {
            CommandOutcome::Notice(m) => {
                assert!(m.contains("*us-fcc"), "expected *us-fcc in {m}");
                assert!(m.contains("uk-rsgb"), "expected uk-rsgb in {m}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }

        // Switch to uk-rsgb and check 80m Wide vs 80m N
        match execute_input_line("/profile uk-rsgb", &ctrl, 1500.0) {
            CommandOutcome::Notice(m) => assert!(m.contains("uk-rsgb")),
            other => panic!("expected Notice, got {other:?}"),
        }
        match execute_input_line("/qsy 80m", &ctrl, 1500.0) {
            CommandOutcome::Notice(m) => assert!(m.contains("3.6350"), "got {m}"),
            other => panic!("expected Notice, got {other:?}"),
        }
        match execute_input_line("/qsy 80m n", &ctrl, 1500.0) {
            CommandOutcome::Notice(m) => {
                assert!(m.contains("3.5850") && m.contains("500 Hz"), "got {m}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }
        assert!(matches!(
            execute_input_line("/profile enforce on", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(ctrl.state.lock().unwrap().config.enforce_bandplan);
        assert!(matches!(
            execute_input_line("/narrow on", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/profile nonexistent-xyz", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));

        // `/profile import` refuses to clobber an existing custom profile unless `--force` is passed.
        let tmp_dir = std::env::temp_dir().join(format!("ohf_tui_import_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        ctrl.state.lock().unwrap().bandplan_registry =
            ohf_proto::ProfileRegistry::load_from_dir(&tmp_dir);

        let mut p1 = ohf_proto::builtin_profile("uk-rsgb").unwrap();
        p1.id = "shack-custom".into();
        p1.summary = "First version".into();
        let src1 = tmp_dir.join("v1.toml");
        std::fs::write(&src1, p1.to_toml_pretty().unwrap()).unwrap();

        let mut p2 = p1.clone();
        p2.summary = "Second version".into();
        let src2 = tmp_dir.join("v2.toml");
        std::fs::write(&src2, p2.to_toml_pretty().unwrap()).unwrap();

        assert!(matches!(
            execute_input_line(&format!("/profile import {}", src1.display()), &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert_eq!(
            ctrl.state
                .lock()
                .unwrap()
                .bandplan_registry
                .get("shack-custom")
                .unwrap()
                .profile
                .summary,
            "First version"
        );

        match execute_input_line(&format!("/profile import {}", src2.display()), &ctrl, 1500.0) {
            CommandOutcome::Error(e) => {
                assert!(e.contains("already exists") && e.contains("--force"), "got: {e}");
            }
            other => panic!("expected overwrite refusal Error, got {other:?}"),
        }
        assert_eq!(
            ctrl.state
                .lock()
                .unwrap()
                .bandplan_registry
                .get("shack-custom")
                .unwrap()
                .profile
                .summary,
            "First version"
        );

        assert!(matches!(
            execute_input_line(
                &format!("/profile import --force {}", src2.display()),
                &ctrl,
                1500.0
            ),
            CommandOutcome::Notice(_)
        ));
        assert_eq!(
            ctrl.state
                .lock()
                .unwrap()
                .bandplan_registry
                .get("shack-custom")
                .unwrap()
                .profile
                .summary,
            "Second version"
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
        let _ = std::fs::remove_file(ClientConfig::config_path_for(Some(&test_prof_name)));
    }

    #[test]
    fn roundtable_and_bulletin_slash_commands_validate_arguments() {
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));

        assert!(matches!(
            execute_input_line("/join", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/join #PNWNET", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/leave", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/groups", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/say #PNWNET", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/say #PNWNET Hello net!", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/relay bogus", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/relay", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/bulletin list", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/bulletin send #PNWNET missing-pipe", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/bulletin send #PNWNET net.txt | Check-in open", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/bulletin req NT7S notanumber", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/bulletin fill notanumber", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
    }

    #[test]
    fn bulletin_req_defaults_to_the_bulletins_own_destination() {
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));

        // Unknown bulletin and no DST: refuse instead of transmitting to a made-up group.
        match execute_input_line("/bulletin req NT7S 4242", &ctrl, 1500.0) {
            CommandOutcome::Error(e) => assert!(e.contains("unknown"), "{e}"),
            other => panic!("expected Error, got {other:?}"),
        }

        // A bulletin heard on #EMCOMM: the fill request goes to #EMCOMM.
        ctrl.state
            .lock()
            .unwrap()
            .apply_event(ohf_proto::ServerEvent::BulletinRx {
                phase: "progress".into(),
                bid: 4242,
                orig: "NT7S".into(),
                dst: "#EMCOMM".into(),
                title: "NET.TXT".into(),
                total_blocks: 4,
                received_blocks: 3,
                missing_blocks: vec![1],
                want_header: false,
                total_bytes: 400,
                sha256_hex: None,
                sha_ok: None,
                data_b64: None,
                requester: None,
                snr_db: None,
                error: None,
            });
        match execute_input_line("/bulletin req nt7s 4242", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => {
                assert!(n.contains("#EMCOMM"), "{n}");
                assert!(!n.contains("#PNWNET"), "{n}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }
    }

    #[test]
    fn coordinated_qsy_slash_commands_validate_and_guard_cross_band() {
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));
        let ls: ohf_proto::LinkStatus = serde_json::from_value(serde_json::json!({
            "callsign": "NT7S",
            "state": "CONNECTED",
            "peer": "W7PEER",
            "session_id": 1,
            "last_disconnect_reason": null,
            "tx_gear": "G4",
            "tx_bps": 3600,
            "narrow_only": false,
            "narrow_locked": false,
            "unattended": false,
            "regulatory_blocks": 0,
            "channel_busy": false,
            "ignore_busy": false,
            "session_carrier_hz": 1500.0,
            "narrow_slots_hz": [600.0, 1150.0, 1700.0, 2250.0],
            "monitor_dgrams": true,
            "dial_freq_hz": 14_115_000.0,
            "cat_live": true,
            "rx_snr_db": 16.0,
            "rx_evm_db": -18.0,
            "tx_check": { "state": "OK", "reports": 1, "best_evm_db": -22.0 },
            "rx_cfo_hz": 0.0,
            "hum_freq_hz": 0.0,
            "delay_spread_ms": 0.0,
            "doppler_coherence": 1.0,
            "tx_queue_bytes": 0,
            "pending_dgrams": 0,
            "pending_beacons": 0,
            "heard_count": 1,
            "in_flight_seq": null,
            "in_flight_rv": null,
            "frames_tx": 1,
            "frames_rx": 1,
            "harq_repairs_tx": 0,
            "harq_repairs_rx": 0,
            "bytes_tx_app": 0,
            "bytes_rx_app": 0,
            "bytes_tx_wire": 0,
            "id_due_in_sec": 500.0,
            "qsy_auto_bands": []
        }))
        .unwrap();
        ctrl.state.lock().unwrap().link_status = Some(ls);

        assert!(matches!(
            execute_input_line("/qsy-peer", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/qsy-peer +5 999", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        match execute_input_line("/qsy-peer +5 12", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("14.1200 MHz"), "got: {n}"),
            other => panic!("expected Notice with 14.1200 MHz, got {other:?}"),
        }
        match execute_input_line("/qsy-peer 40m", &ctrl, 1500.0) {
            CommandOutcome::Error(e) => {
                assert!(e.contains("Cross-band") && e.contains("--confirm"), "got: {e}");
            }
            other => panic!("expected cross-band confirmation error, got {other:?}"),
        }
        assert!(matches!(
            execute_input_line("/qsy-peer 40m --confirm", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        match execute_input_line("/qsy-peer 80m n --confirm", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("[500 Hz]"), "got: {n}"),
            other => panic!("expected narrow Notice for '/qsy-peer 80m n --confirm', got {other:?}"),
        }
        assert!(matches!(
            execute_input_line("/qsy-accept", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/qsy-decline", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/qsy-cancel", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
    }

    #[test]
    fn cq_uses_narrow_gear_when_live_session_narrow_only_is_active_issue_70() {
        let cfg = ohf_app::ClientConfig {
            callsign: "M9IAN".into(),
            narrow_only: false, // Setup permanent narrow lock is OFF
            initial_gear: "G2".into(),
            ..Default::default()
        };
        let ctrl = Arc::new(AppController::new(cfg, Arc::new(|| {})));

        // Simulate daemon switched to live narrow_only via a 500 Hz preset (`40m n`)
        let ls: ohf_proto::LinkStatus = serde_json::from_value(serde_json::json!({
            "callsign": "M9IAN",
            "state": "IDLE",
            "peer": null,
            "session_id": 0,
            "tx_gear": "N1",
            "tx_bps": 240,
            "narrow_only": true,
            "narrow_locked": false,
            "unattended": false,
            "regulatory_blocks": 0,
            "channel_busy": false,
            "ignore_busy": false,
            "session_carrier_hz": 1500.0,
            "narrow_slots_hz": [],
            "monitor_dgrams": false,
            "dial_freq_hz": 7_044_000.0,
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
        ctrl.state.lock().unwrap().link_status = Some(ls);

        match execute_input_line("/cq", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => {
                assert!(n.contains("(N1)"), "expected /cq to use narrow gear N1, got: {n}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }

        // Off-center 500 Hz slot (e.g. S2 @ 1150 Hz) must also use rugged N1 even in Wide mode.
        ctrl.state.lock().unwrap().link_status = None;
        match execute_input_line("/cq", &ctrl, 1150.0) {
            CommandOutcome::Notice(n) => {
                assert!(
                    n.contains("(N1)") && n.contains("1150 Hz"),
                    "expected /cq on narrow slot 1150 Hz to use N1, got: {n}"
                );
            }
            other => panic!("expected Notice, got {other:?}"),
        }
    }

    #[test]
    fn cq_uses_rapid_qso_cq_default_and_cqmsg_and_fileabort_commands() {
        let prof = format!("test-tui-cqmsg-{}", std::process::id());
        let cfg_path = ohf_app::ClientConfig::config_path_for(Some(&prof));
        let _ = std::fs::remove_file(&cfg_path);

        let cfg = ohf_app::ClientConfig {
            callsign: "NT7S".into(),
            grid: "CN85kc".into(),
            ..Default::default()
        };
        let ctrl = Arc::new(AppController::with_profile(
            cfg,
            Some(prof.clone()),
            Arc::new(|| {}),
        ));

        // Default /cq uses CQ DE {CALL} {GRID} (never CQ POTA)
        match execute_input_line("/cq", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => {
                assert!(n.contains("CQ DE NT7S CN85kc"), "got: {n}");
                assert!(!n.contains("POTA"), "default CQ must not say POTA: {n}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }

        // /cqmsg updates template and /cq immediately picks it up
        match execute_input_line("/cqmsg CQ POTA US-1234 DE {CALL} {GRID}", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => {
                assert!(n.contains("CQ POTA US-1234 DE NT7S CN85kc"), "got: {n}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }
        match execute_input_line("/cq", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => {
                assert!(n.contains("CQ POTA US-1234 DE NT7S CN85kc"), "got: {n}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }
        // /cqmsg default restores default
        assert!(matches!(
            execute_input_line("/cqmsg default", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert_eq!(
            ctrl.state.lock().unwrap().config.rapid_qso_cq,
            ohf_app::DEFAULT_RAPID_QSO_CQ
        );

        // /fileabort validates args and picks active transfer direction automatically
        assert!(matches!(
            execute_input_line("/fileabort bogus", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        match execute_input_line("/fileabort", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("No active file transfer"), "got: {n}"),
            other => panic!("expected Notice, got {other:?}"),
        }
        ctrl.state.lock().unwrap().transfers.push(ohf_app::FileTransferItem {
            id: 1,
            dir: TransferDir::Incoming,
            name: "in.bin".into(),
            size: 1000,
            bytes_done: 200,
            peer: "K5PO".into(),
            sha256: String::new(),
            sha_ok: None,
            path: None,
            done: false,
            error: None,
            started_utc: chrono::Utc::now(),
            completed_utc: None,
        });
        match execute_input_line("/fileabort", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("incoming (RX)"), "got: {n}"),
            other => panic!("expected Notice, got {other:?}"),
        }

        // /ohfd backoff, drive, pwr, and abort commands
        ctrl.state.lock().unwrap().config.pwr_dbm = 50; // 100 W
        match execute_input_line("/ohfd backoff 13", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => {
                assert!(n.contains("-13 dB") && n.contains("5 W"), "got: {n}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }
        match execute_input_line("/ohfd drive -10DB", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => {
                assert!(n.contains("-10 dB") && n.contains("10 W"), "got: {n}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }
        match execute_input_line("/ohfd drive 0", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => {
                assert!(n.contains(" 0 dB") && !n.contains("-0 dB"), "got: {n}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }
        assert!(
            !ctrl.state.lock().unwrap().config.ohfd_tx_backoff_db.is_sign_negative(),
            "drive 0 must not store -0.0"
        );
        let _ = execute_input_line("/ohfd drive -10", &ctrl, 1500.0);
        assert!(matches!(
            execute_input_line("/ohfd backoff 45", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        match execute_input_line("/ohfd pwr 37", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("37 dBm (5 W)"), "got: {n}"),
            other => panic!("expected Notice, got {other:?}"),
        }
        assert_eq!(
            ctrl.state.lock().unwrap().config.effective_ohfd_tx_power_dbm(),
            Some(37)
        );
        match execute_input_line("/ohfd pwr na", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("N/A"), "got: {n}"),
            other => panic!("expected Notice, got {other:?}"),
        }
        assert_eq!(
            ctrl.state.lock().unwrap().config.effective_ohfd_tx_power_dbm(),
            None
        );
        match execute_input_line("/ohfd pwr auto", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("40 dBm (10 W)"), "got: {n}"),
            other => panic!("expected Notice, got {other:?}"),
        }
        match execute_input_line("/ohfd abort", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("abort"), "got: {n}"),
            other => panic!("expected Notice, got {other:?}"),
        }

        // /ohfd repeat argument validation + offline safety refusal + stop
        assert!(matches!(
            execute_input_line("/ohfd repeat gap=5", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/ohfd repeat jitter=999", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/ohfd repeat step=-9", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/ohfd repeat offset=95", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/ohfd repeat 30 offset=70", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/ohfd repeat 60 gaap=60", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/ohfd repeat count=0", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));

        // /ohfd hop TX confirmation gate, text, tier, and periods subcommands
        assert!(matches!(
            execute_input_line("/ohfd hop tx on", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(
            matches!(
                execute_input_line("/ohfd hop start", &ctrl, 1500.0),
                CommandOutcome::Error(ref e) if e.contains("start confirm")
            ),
            "/ohfd hop start with TX enabled must require explicit confirm"
        );
        assert!(matches!(
            execute_input_line("/ohfd hop tier 60", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert_eq!(ctrl.state.lock().unwrap().config.ohfd_hop.tx_tier, "OHFD60");
        assert!(matches!(
            execute_input_line("/ohfd hop text short POTA CN85", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        {
            let h = &ctrl.state.lock().unwrap().config.ohfd_hop;
            assert!(h.tx_is_short_text);
            assert_eq!(h.tx_text, "POTA CN85");
        }
        assert!(matches!(
            execute_input_line("/ohfd hop periods 20m sr,dy,ss,nt", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        {
            let b20 = ctrl
                .state
                .lock()
                .unwrap()
                .config
                .ohfd_hop
                .bands
                .iter()
                .find(|b| b.band == "20m")
                .cloned()
                .unwrap();
            assert!(b20.sunrise && b20.day && b20.sunset && b20.night);
        }
        assert!(matches!(
            execute_input_line("/ohfd repeat gap=120sss", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/ohfd repeat step=---3", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/ohfd repeat 30 stop", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        match execute_input_line(
            "/ohfd repeat 60-120 gap=2m jitter=15 offset=spread step=-3 count=6",
            &ctrl,
            1500.0,
        ) {
            CommandOutcome::Error(e) => {
                assert!(e.contains("offline"), "expected offline refusal, got: {e}");
            }
            other => panic!("expected offline Error, got {other:?}"),
        }
        match execute_input_line("/ohfd repeat stop", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("Stopped"), "got: {n}"),
            other => panic!("expected Notice, got {other:?}"),
        }

        let _ = std::fs::remove_file(&cfg_path);
    }

    #[test]
    fn pota_fast_qso_slash_commands_configure_state_and_validate() {
        let cfg = ClientConfig {
            callsign: "NT7S".into(),
            grid: "CN85".into(),
            ..Default::default()
        };
        let ctrl = Arc::new(AppController::new(cfg, Arc::new(|| {})));

        assert!(matches!(
            execute_input_line("/pota us-1234", &ctrl, 1150.0),
            CommandOutcome::Notice(s) if s.contains("US-1234")
        ));
        {
            let st = ctrl.state.lock().unwrap();
            assert_eq!(st.config.pota_qso.mode, ohf_app::FieldQsoMode::Pota);
            assert_eq!(st.config.pota_qso.my_ref, "US-1234");
        }

        assert!(matches!(
            execute_input_line("/role hunter", &ctrl, 1150.0),
            CommandOutcome::Notice(s) if s.contains("Hunter")
        ));
        assert!(matches!(
            execute_input_line("/role bogus", &ctrl, 1150.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/qgear n0", &ctrl, 1150.0),
            CommandOutcome::Notice(s) if s.contains("N0")
        ));
        assert!(matches!(
            execute_input_line("/qgear bad", &ctrl, 1150.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/qack on 3", &ctrl, 1150.0),
            CommandOutcome::Notice(s) if s.contains("3")
        ));
        assert!(matches!(
            execute_input_line("/qack on 9", &ctrl, 1150.0),
            CommandOutcome::Error(_)
        ));
        ctrl.state.lock().unwrap().pota_qso.active = Some(ohf_app::ActiveFastQso {
            submit_id: 1,
            peer_call: "W1AW".into(),
            carrier_hz: 1150.0,
            gear: "N1".into(),
            stage: "EXCH".into(),
            tx_seq: Some(42),
            submit_epoch: 1,
            ack_requested: true,
            max_retries: 2,
            phase: ohf_app::FastQsoAckPhase::WaitingAck {
                seq: 42,
                attempt: 1,
                max_attempts: 3,
            },
            rst_sent: "+10".into(),
            rst_rcvd: String::new(),
            their_grid: "FN31".into(),
            their_sig: String::new(),
            their_sig_info: String::new(),
            tu_prev_call: None,
            auto_logged: false,
            started_utc: chrono::Utc::now(),
        });
        // Grok PR #185 Medium: /qack clear must NOT drop an in-flight WaitingAck without canceling it.
        assert!(matches!(
            execute_input_line("/qack clear", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("W1AW") && s.contains("/cancel")
        ));
        assert!(
            ctrl.state.lock().unwrap().pota_qso.active.is_some(),
            "/qack clear must preserve in-flight WaitingAck until canceled or finished"
        );
        assert!(matches!(
            execute_input_line("/cancel 42", &ctrl, 1150.0),
            CommandOutcome::Notice(s) if s.contains("42")
        ));
        assert!(matches!(
            execute_input_line("/qack clear", &ctrl, 1150.0),
            CommandOutcome::Notice(s) if s.contains("Cleared")
        ));
        assert!(
            ctrl.state.lock().unwrap().pota_qso.active.is_none(),
            "/qack clear must clear terminal/canceled pota_qso.active"
        );
        assert!(matches!(
            execute_input_line("/dismiss w1aw", &ctrl, 1150.0),
            CommandOutcome::Notice(s) if s.contains("Dismissed W1AW")
        ));
        assert!(matches!(
            execute_input_line("/autolog off", &ctrl, 1150.0),
            CommandOutcome::Notice(s) if s.contains("disabled")
        ));
        assert!(matches!(
            execute_input_line("/autolog undo", &ctrl, 1150.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/pota status", &ctrl, 1150.0),
            CommandOutcome::Notice(s) if s.contains("US-1234") && s.contains("N0")
        ));
        assert!(matches!(
            execute_input_line("/sota w7o/wv-001", &ctrl, 1150.0),
            CommandOutcome::Notice(s) if s.contains("W7O/WV-001")
        ));
        // Grok PR #176 P2-2 & P2-5: /spot requires explicit confirm, and /spot confirm refuses
        // unencodable SOTA slash ref W7O/WV-001 rather than silently dropping it.
        assert!(matches!(
            execute_input_line("/spot", &ctrl, 1150.0),
            CommandOutcome::Notice(s) if s.contains("/spot confirm")
        ));
        assert!(matches!(
            execute_input_line("/spot confirm", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("W7O/WV-001")
        ));

        // Grok PR #176 P2-7: TUI /log copies heard Fast-QSO peer SIG / SIG_INFO into QsoLogEntry.
        {
            let tmp_adif = std::env::temp_dir().join(format!(
                "ohf_tui_log_sig_{}.adi",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&tmp_adif);
            let mut st = ctrl.state.lock().unwrap();
            st.config.adif_log_path = tmp_adif.to_string_lossy().into_owned();
            st.config.pota_qso.mode = ohf_app::FieldQsoMode::Pota;
            st.config.pota_qso.my_ref = "US-1234".into();
            st.pota_qso.upsert_pileup(ohf_app::PileupEntry {
                call: "K7HUNT".into(),
                carrier_hz: 1150.0,
                snr_db: 8.0,
                their_snr_db: Some(6),
                grid: "CN85".into(),
                sig: "POTA".into(),
                sig_info: "US-5678".into(),
                stage: "CALL".into(),
                rec_gear: "N1".into(),
                last_heard: Utc::now(),
                addressed_to_us: true,
                is_dupe: false,
                message_preview: String::new(),
            });
        }
        assert!(matches!(
            execute_input_line("/log K7HUNT", &ctrl, 1150.0),
            CommandOutcome::Notice(s) if s.contains("K7HUNT")
        ));
        {
            let st = ctrl.state.lock().unwrap();
            let logged = st.qso_log.last().expect("logged K7HUNT");
            assert_eq!(logged.sig, "POTA");
            assert_eq!(logged.sig_info, "US-5678");
            assert_eq!(logged.my_sig, "POTA");
            assert_eq!(logged.my_sig_info, "US-1234");
            let _ = std::fs::remove_file(&st.config.adif_log_path);
        }

        assert!(matches!(
            execute_input_line("/contest 2a-or", &ctrl, 1150.0),
            CommandOutcome::Notice(s) if s.contains("Contest")
        ));
        assert_eq!(
            ctrl.state.lock().unwrap().config.pota_qso.mode,
            ohf_app::FieldQsoMode::Contest
        );
        assert!(matches!(
            execute_input_line("/pota off", &ctrl, 1150.0),
            CommandOutcome::Notice(s) if s.contains("Casual")
        ));
        // Grok PR #176 N-P3-1: /work in default Casual mode (Quick-ACK OFF) must not claim Quick-ACK.
        assert!(matches!(
            execute_input_line("/work W1AW", &ctrl, 1500.0),
            CommandOutcome::Notice(s) if s.contains("Sent EXCH to W1AW") && !s.contains("Quick-ACK")
        ));

        // Issue #181 review: Field /autocq refuses Hunter role; /work enforces cooldowns & in-flight guard.
        {
            let mut st = ctrl.state.lock().unwrap();
            st.pota_qso.active = None;
            st.config.pota_qso.mode = ohf_app::FieldQsoMode::Pota;
            st.config.pota_qso.role = ohf_app::FieldQsoRole::Hunter;
            st.pota_qso.hunter_standby_peer = "K7ACT".into();
            st.pota_qso.hunter_standby_until =
                Some(std::time::Instant::now() + std::time::Duration::from_secs(40));
        }
        assert!(matches!(
            execute_input_line("/autocq start 30 10", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("Activator")
        ));
        assert!(matches!(
            execute_input_line("/autocq start 30 10 hello", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("Activator")
        ));
        assert!(matches!(
            execute_input_line("/work K7ACT", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("pileup queue")
        ));
        {
            let mut st = ctrl.state.lock().unwrap();
            st.config.pota_qso.role = ohf_app::FieldQsoRole::Activator;
            st.config.pota_qso.quick_ack_enabled = false;
            st.pota_qso.clear_hunter_standby();
            st.pota_qso.activator_cooldown_until =
                Some(std::time::Instant::now() + std::time::Duration::from_secs(15));
        }
        assert!(matches!(
            execute_input_line("/work K7HUNT", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("RR73")
        ));
        {
            let mut st = ctrl.state.lock().unwrap();
            st.pota_qso.activator_cooldown_until = None;
            st.config.pota_qso.quick_ack_enabled = true;
            st.pota_qso.active = Some(ohf_app::ActiveFastQso {
                submit_id: 99,
                peer_call: "K7HUNT".into(),
                carrier_hz: 1150.0,
                gear: "N2".into(),
                stage: "EXCH".into(),
                tx_seq: Some(77),
                submit_epoch: 1,
                ack_requested: true,
                max_retries: 2,
                phase: ohf_app::FastQsoAckPhase::WaitingAck {
                    seq: 77,
                    attempt: 1,
                    max_attempts: 3,
                },
                rst_sent: "+10".into(),
                rst_rcvd: String::new(),
                their_grid: String::new(),
                their_sig: String::new(),
                their_sig_info: String::new(),
                tu_prev_call: None,
                auto_logged: false,
                started_utc: Utc::now(),
            });
        }
        assert!(matches!(
            execute_input_line("/work K7HUNT", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("already in progress")
        ));
        // Grok PR #185 High #1 (rounds 1 & 2) & Medium: while K7HUNT is WaitingAck,
        // /cq, /cq hello, /autocq (Field and custom), /tunext, /rr73, /work <other>, and
        // /qack clear MUST all refuse rather than abandoning the in-flight Chase wait.
        assert!(matches!(
            execute_input_line("/cq", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT")
        ));
        assert!(matches!(
            execute_input_line("/cq hello", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT")
        ));
        assert!(matches!(
            execute_input_line("/autocq start 30 10", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT")
        ));
        assert!(matches!(
            execute_input_line("/autocq start 30 10 hello", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT")
        ));
        assert!(matches!(
            execute_input_line("/tunext", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT")
        ));
        assert!(matches!(
            execute_input_line("/rr73 K7HUNT", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT")
        ));
        assert!(matches!(
            execute_input_line("/work K7OTHER", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT")
        ));
        assert!(matches!(
            execute_input_line("/spot confirm", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT")
        ));
        assert!(matches!(
            execute_input_line("/beacon", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT")
        ));
        assert!(matches!(
            execute_input_line("/id", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT")
        ));
        assert!(matches!(
            execute_input_line("/ohfd tx OHFD30", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT")
        ));
        assert!(matches!(
            execute_input_line("/say #PNWNET hi", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT")
        ));
        assert!(matches!(
            execute_input_line("/ptt-test 500", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT")
        ));
        assert!(matches!(
            execute_input_line("/bulletin send #PNWNET test | hello", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT")
        ));
        assert!(matches!(
            execute_input_line("/qsy-accept", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT")
        ));
        assert!(matches!(
            execute_input_line("/qack clear", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT") && s.contains("/cancel")
        ));
        // /cq MUST still be refused after /qack clear until /cancel aborts the burst!
        assert!(matches!(
            execute_input_line("/cq", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("K7HUNT")
        ));
        // Canceling seq 77 unlocks /qack clear cleanly.
        assert!(matches!(
            execute_input_line("/cancel 77", &ctrl, 1150.0),
            CommandOutcome::Notice(s) if s.contains("77")
        ));
        assert!(matches!(
            execute_input_line("/qack clear", &ctrl, 1150.0),
            CommandOutcome::Notice(s) if s.contains("Cleared")
        ));

        // Grok PR #185 Medium #1: Classic 3-turn Hunter /work refuses while awaiting RR73 and
        // preserves hunter_awaiting_rr73_for.
        {
            let mut st = ctrl.state.lock().unwrap();
            st.pota_qso.active = None;
            st.config.pota_qso.role = ohf_app::FieldQsoRole::Hunter;
            st.config.pota_qso.quick_ack_enabled = false;
            st.pota_qso.hunter_awaiting_rr73_for = "K7ACT".into();
        }
        assert!(matches!(
            execute_input_line("/work K7ACT", &ctrl, 1150.0),
            CommandOutcome::Error(s) if s.contains("/rr73")
        ));
        assert_eq!(
            ctrl.state.lock().unwrap().pota_qso.hunter_awaiting_rr73_for,
            "K7ACT"
        );
    }
}
