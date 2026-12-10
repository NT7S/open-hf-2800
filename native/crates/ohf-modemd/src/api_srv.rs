//! Layer 2 Control & Events JSON-lines TCP server (`:7350`).
//!
//! Direct Rust port of `modem/open_hf_l2/api_server.py`, maintaining 100% IPC parity with
//! `ohf-gui`, `ohf-app`, and Phase 3 CLI/script clients.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use ohf_l2::{AutoFileReceiver, FileRxEvent, OpenHFLinkEngine, FILE_STREAM_ID};
use ohf_proto::{GearId, LinkStatus};
use ohf_rig::{format_busy_levels, list_serial_ports, parse_freq_input_hz, probe_audio_devices};
use serde_json::{json, Map as JsonMap, Value as JsonValue};

use crate::telemetry_srv::OhftTelemetryServer;

struct ClientEntry {
    id: u64,
    writer: TcpStream,
}

pub type ShutdownCb = Arc<dyn Fn(&str) + Send + Sync>;

struct ApiInner {
    engine: Arc<OpenHFLinkEngine>,
    telemetry: Option<Arc<OhftTelemetryServer>>,
    on_shutdown: Option<ShutdownCb>,
    file_receiver: Option<Mutex<AutoFileReceiver>>,
    running: AtomicBool,
    next_client_id: AtomicU64,
    clients: Mutex<Vec<ClientEntry>>,
    cal_owner_id: Mutex<Option<u64>>,
    status_cache: Mutex<(Option<String>, Instant)>,
    busy_watch: Mutex<(Option<bool>, Instant)>,
}

impl ApiInner {
    fn broadcast(&self, msg: &JsonValue) {
        let Ok(mut raw) = serde_json::to_string(msg) else {
            return;
        };
        raw.push('\n');
        let bytes = raw.as_bytes();
        let mut clients = self.clients.lock().unwrap();
        clients.retain_mut(|c| c.writer.write_all(bytes).is_ok());
    }

    fn status_to_event(st: &LinkStatus) -> JsonValue {
        let mut obj = serde_json::to_value(st)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        obj.insert("event".into(), json!("LINK_STATUS"));
        JsonValue::Object(obj)
    }

    fn status_change_fingerprint(st: &LinkStatus) -> String {
        let pending_key: Vec<(String, u16, String, Option<i64>, i64)> = st
            .tx_pending
            .iter()
            .map(|i| {
                (
                    i.kind.clone(),
                    i.seq,
                    i.state.clone(),
                    i.expires_in_sec.map(|v| v as i64),
                    if i.state == "waiting" {
                        i.held_sec as i64
                    } else {
                        0
                    },
                )
            })
            .collect();
        let hist_tail: Vec<(u16, &str, &str)> = st
            .tx_history
            .iter()
            .rev()
            .take(3)
            .map(|h| (h.seq, h.state.as_str(), h.utc.as_str()))
            .collect();
        format!(
            "{:?}|{}|{}|{}|{}|{:?}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{:?}|{:?}|{}|{:?}|{:?}|{}|{}|{:?}|{}|{}|{}|{}|{}|{}|{:?}|{:?}|{:?}|{:?}",
            st.dial_freq_hz,
            st.channel_busy,
            st.ignore_busy,
            st.monitor_dgrams,
            st.state,
            st.peer,
            st.tx_gear,
            st.tx_bps,
            st.frames_tx,
            st.frames_rx,
            st.pending_dgrams,
            st.pending_beacons,
            st.tx_queue_bytes,
            st.heard_count,
            st.regulatory_blocks,
            st.narrow_only,
            st.narrow_locked,
            st.beacon_enabled,
            st.tx_check.state,
            st.tx_check.reports,
            st.cat_live,
            st.cat_rig_model,
            st.tx_waiting_busy,
            st.tx_waiting_sec.map(|v| v as i64),
            pending_key,
            st.tx_hold,
            st.calibrating_tx,
            st.tx_gain,
            st.cw_id_enabled,
            st.cw_id_tx_count,
            st.rx_audio_drops,
            st.rx_scans_shed,
            st.rx_scans_shed_recent > 0,
            st.rx_queue_depth >= 8,
            hist_tail,
            st.busy_sensitivity,
            st.busy_threshold_offset_db,
            st.tx_expire_sec,
        )
    }

    fn broadcast_status(&self, status: Option<LinkStatus>) {
        let st = status.unwrap_or_else(|| self.engine.get_status());
        let key = Self::status_change_fingerprint(&st);
        {
            let mut cache = self.status_cache.lock().unwrap();
            *cache = (Some(key), Instant::now());
        }
        self.broadcast(&Self::status_to_event(&st));
    }

    fn log_busy_snapshot(
        &self,
        busy: bool,
        levels: &ohf_l2::BusyLevelsSnapshot,
        reason: &str,
        period: Option<JsonValue>,
    ) {
        let mut fields = JsonMap::new();
        fields.insert("reason".into(), json!(reason));
        fields.insert("channel_busy".into(), json!(busy));
        fields.insert("ignore_busy".into(), json!(self.engine.is_ignore_busy()));
        for (k, v) in &levels.fields {
            fields.insert(k.clone(), v.clone());
        }
        if let Some(p) = period {
            fields.insert("period".into(), p);
        }
        self.engine.log_event("busy_snapshot", fields);
    }

    fn watch_busy(&self) {
        let backend = self.engine.backend();
        let busy = backend.is_channel_busy();
        let mut bw = self.busy_watch.lock().unwrap();
        let prev = bw.0;
        let last_snap = bw.1;
        bw.0 = Some(busy);
        let periodic_due = last_snap.elapsed() >= Duration::from_secs(30);
        if periodic_due {
            bw.1 = Instant::now();
        }
        drop(bw);

        if let Some(p) = prev {
            if p != busy {
                let levels = backend.busy_levels();
                let label = if busy { "BUSY" } else { "clear" };
                self.engine.trace_line(&format!(
                    "[BUSY] Channel {label}{}",
                    format_busy_levels(&levels)
                ));
                self.log_busy_snapshot(busy, &levels, "busy_change", None);
            }
        }
        if periodic_due {
            let levels = backend.busy_levels();
            let period = backend.take_busy_period_stats();
            self.log_busy_snapshot(busy, &levels, "periodic", period);
        }
    }

    fn emit_file_rx_events(&self, events: Vec<FileRxEvent>) {
        for ev in events {
            match ev.phase.as_str() {
                "start" => {
                    println!(
                        "[ohf-daemon] Incoming file: {} ({} B)...",
                        ev.name,
                        ev.size.unwrap_or(0)
                    );
                }
                "error" => {
                    println!(
                        "[ohf-daemon] File RX error: {}",
                        ev.error.as_deref().unwrap_or("unknown error")
                    );
                }
                "complete" => {
                    let tag = if ev.sha_ok.unwrap_or(false) {
                        "PASS"
                    } else {
                        "FAIL"
                    };
                    println!(
                        "[ohf-daemon] Saved {} ({} B, SHA-256 {tag})",
                        ev.path.as_deref().unwrap_or("?"),
                        ev.size.unwrap_or(0)
                    );
                    let mut fields = JsonMap::new();
                    fields.insert("name".into(), json!(ev.name));
                    fields.insert("size".into(), json!(ev.size));
                    fields.insert("sha_ok".into(), json!(ev.sha_ok));
                    fields.insert("sha256".into(), json!(ev.sha256));
                    self.engine.log_event("file_rx_complete", fields);
                }
                _ => {}
            }
            let msg = json!({
                "event": "FILE_RX",
                "phase": ev.phase,
                "name": ev.name,
                "size": ev.size,
                "sha256": ev.sha256,
                "bytes_rx": ev.bytes_rx,
                "pct": ev.pct,
                "path": ev.path,
                "sha_ok": ev.sha_ok,
                "snr_db": ev.snr_db,
                "peer": ev.peer,
                "error": ev.error,
            });
            self.broadcast(&msg);
        }
    }

    fn handle_cmd(&self, line: &str, client_id: u64) -> JsonValue {
        let req: JsonValue = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return json!({"ok": false, "error": e.to_string()}),
        };
        let cmd = req
            .get("cmd")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        // Boolean fields: missing/null -> default, true/false or 0/1 accepted, anything else is an error (never
        // silently the default: for SET_IGNORE_BUSY that would turn the busy override on). Same rule as Python's
        // `_req_bool` in api_server.py.
        macro_rules! req_opt_bool {
            ($key:literal) => {
                match parse_opt_bool(&req, $key) {
                    Ok(v) => v,
                    Err(e) => return json!({"ok": false, "cmd": cmd, "error": e}),
                }
            };
        }
        macro_rules! req_bool {
            ($key:literal, $default:expr) => {
                req_opt_bool!($key).unwrap_or($default)
            };
        }

        match cmd.as_str() {
            "STATUS" => {
                let mut obj = serde_json::to_value(self.engine.get_status())
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                obj.insert("ok".into(), json!(true));
                obj.insert("event".into(), json!("LINK_STATUS"));
                JsonValue::Object(obj)
            }
            "CONNECT" => {
                let Some(peer) = req.get("peer").and_then(JsonValue::as_str) else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing 'peer'"});
                };
                let gear = req
                    .get("gear")
                    .and_then(JsonValue::as_str)
                    .and_then(GearId::from_str_id);
                let carrier_hz = req.get("carrier_hz").and_then(JsonValue::as_f64);
                match self.engine.connect(peer, gear, carrier_hz) {
                    Ok(()) => json!({"ok": true, "cmd": cmd}),
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e.to_string()}),
                }
            }
            "DISCONNECT" => {
                self.engine.disconnect();
                json!({"ok": true, "cmd": cmd})
            }
            "ABORT" => {
                self.engine.abort();
                self.broadcast_status(None);
                json!({"ok": true, "cmd": cmd})
            }
            "SET_CW_ID" => {
                let enabled = req_bool!("enabled", true);
                let applied = self.engine.set_cw_id_enabled(enabled);
                self.broadcast_status(None);
                json!({"ok": true, "cmd": cmd, "cw_id_enabled": applied})
            }
            "STREAM_OPEN" => {
                let stream_id = req
                    .get("stream_id")
                    .and_then(JsonValue::as_u64)
                    .unwrap_or(1) as u8;
                let name = req.get("name").and_then(JsonValue::as_str).unwrap_or("");
                let compressible = req_bool!("compressible", true);
                let urgent = req_bool!("urgent", false);
                let resume_offset = req
                    .get("resume_offset")
                    .and_then(JsonValue::as_u64)
                    .unwrap_or(0);
                self.engine
                    .open_stream(stream_id, name, compressible, urgent, resume_offset);
                json!({"ok": true, "cmd": cmd})
            }
            "STREAM_DATA" => {
                let Some(b64) = req.get("data_b64").and_then(JsonValue::as_str) else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing 'data_b64'"});
                };
                let raw = match B64.decode(b64) {
                    Ok(v) => v,
                    Err(e) => return json!({"ok": false, "cmd": cmd, "error": e.to_string()}),
                };
                let stream_id = req
                    .get("stream_id")
                    .and_then(JsonValue::as_u64)
                    .unwrap_or(1) as u8;
                let fin = req_bool!("fin", false);
                let urgent = req_opt_bool!("urgent");
                let compressible = req_opt_bool!("compressible");
                match self
                    .engine
                    .send_stream_data(stream_id, &raw, fin, urgent, compressible)
                {
                    Ok(q_len) => json!({"ok": true, "cmd": cmd, "tx_buf_bytes": q_len}),
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e.to_string()}),
                }
            }
            "STREAM_RESUME" => {
                let stream_id = req
                    .get("stream_id")
                    .and_then(JsonValue::as_u64)
                    .unwrap_or(1) as u8;
                let rx_offset = req
                    .get("rx_offset")
                    .and_then(JsonValue::as_u64)
                    .unwrap_or(0);
                self.engine.request_stream_resume(stream_id, rx_offset);
                json!({"ok": true, "cmd": cmd})
            }
            "DGRAM_TX" => {
                let Some(b64) = req.get("data_b64").and_then(JsonValue::as_str) else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing 'data_b64'"});
                };
                let raw = match B64.decode(b64) {
                    Ok(v) => v,
                    Err(e) => return json!({"ok": false, "cmd": cmd, "error": e.to_string()}),
                };
                let dst = req.get("dst").and_then(JsonValue::as_str).unwrap_or("CQ");
                let gear = req
                    .get("gear")
                    .and_then(JsonValue::as_str)
                    .and_then(GearId::from_str_id);
                let stream_id = req
                    .get("stream_id")
                    .and_then(JsonValue::as_u64)
                    .unwrap_or(0) as u8;
                let seq = req
                    .get("seq")
                    .and_then(JsonValue::as_u64)
                    .map(|v| v as u16);
                let rv = req.get("rv").and_then(JsonValue::as_u64).unwrap_or(0) as u8;
                let ack_req = req_bool!("ack_req", false);
                let carrier_hz = req.get("carrier_hz").and_then(JsonValue::as_f64);
                let backoff_ms = req
                    .get("backoff_ms")
                    .and_then(JsonValue::as_f64)
                    .unwrap_or(0.0);
                match self.engine.send_datagram(
                    dst, &raw, gear, stream_id, seq, rv, ack_req, carrier_hz, backoff_ms,
                ) {
                    Ok(assigned_seq) => json!({"ok": true, "cmd": cmd, "seq": assigned_seq}),
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e.to_string()}),
                }
            }
            "DGRAM_CANCEL" => {
                let n = self.engine.cancel_pending_dgrams();
                json!({"ok": true, "cmd": cmd, "cancelled": n})
            }
            "SET_MONITOR" => {
                let enabled = req_bool!("enabled", true);
                self.engine.set_monitor_dgrams(enabled);
                json!({"ok": true, "cmd": cmd, "monitor_dgrams": enabled})
            }
            "SET_TX_HOLD" => {
                let enabled = req_bool!("enabled", true);
                let hold = self.engine.set_tx_hold(enabled);
                self.broadcast_status(None);
                json!({"ok": true, "cmd": cmd, "tx_hold": hold})
            }
            "TX_CANCEL" => {
                let seq = req
                    .get("seq")
                    .and_then(JsonValue::as_u64)
                    .map(|v| v as u16);
                let kind = req.get("kind").and_then(JsonValue::as_str);
                let n = self.engine.cancel_pending_tx(seq, kind);
                self.broadcast_status(None);
                json!({"ok": true, "cmd": cmd, "cancelled": n})
            }
            "SET_BUSY_SETTINGS" => {
                let sens = req.get("sensitivity").and_then(JsonValue::as_str);
                let extra = req.get("extra_offset_db").and_then(JsonValue::as_f64);
                let res = self.engine.set_busy_settings(sens, extra, "api");
                let (cur_preset, cur_offset) = self.engine.busy_settings();
                self.broadcast_status(None);
                let mut obj = JsonMap::new();
                obj.insert("cmd".into(), json!(cmd));
                obj.insert("busy_sensitivity".into(), json!(cur_preset));
                obj.insert("busy_threshold_offset_db".into(), json!(cur_offset));
                match res {
                    Ok(_) => {
                        obj.insert("ok".into(), json!(true));
                    }
                    Err(e) => {
                        obj.insert("ok".into(), json!(false));
                        obj.insert("error".into(), json!(e));
                    }
                }
                JsonValue::Object(obj)
            }
            "SET_TX_EXPIRE" => {
                let secs = req.get("tx_expire_sec").and_then(JsonValue::as_f64);
                let applied = self.engine.set_tx_expire(secs, "api");
                self.broadcast_status(None);
                json!({"ok": true, "cmd": cmd, "tx_expire_sec": applied})
            }
            "SET_IGNORE_BUSY" => {
                let enabled = req_bool!("enabled", true);
                let ok = self.engine.set_ignore_busy(enabled);
                self.broadcast_status(None);
                let mut obj = JsonMap::new();
                obj.insert("ok".into(), json!(ok));
                obj.insert("cmd".into(), json!(cmd));
                obj.insert("ignore_busy".into(), json!(self.engine.is_ignore_busy()));
                if !ok {
                    obj.insert(
                        "error".into(),
                        json!("Busy override is not available in --unattended mode"),
                    );
                }
                JsonValue::Object(obj)
            }
            "GET_HEARD" => {
                let max_age = req.get("max_age_sec").and_then(JsonValue::as_f64);
                json!({"ok": true, "cmd": cmd, "heard": self.engine.get_heard(max_age)})
            }
            "BEACON_TX" => {
                let grid = req.get("grid").and_then(JsonValue::as_str);
                let pwr_dbm = req
                    .get("pwr_dbm")
                    .and_then(JsonValue::as_u64)
                    .map(|v| v as u8);
                let caps = req.get("caps").and_then(JsonValue::as_u64).map(|v| v as u8);
                let narrow = req_opt_bool!("narrow");
                let carrier_hz = req.get("carrier_hz").and_then(JsonValue::as_f64);
                let bseq = self
                    .engine
                    .send_beacon_now(grid, pwr_dbm, caps, narrow, carrier_hz);
                json!({"ok": true, "cmd": cmd, "beacon_seq": bseq})
            }
            "BEACON_CONFIG" => {
                let grid = req.get("grid").and_then(JsonValue::as_str).unwrap_or("");
                let pwr_dbm = req
                    .get("pwr_dbm")
                    .and_then(JsonValue::as_u64)
                    .unwrap_or(37) as u8;
                let interval_sec = req
                    .get("interval_sec")
                    .and_then(JsonValue::as_f64)
                    .unwrap_or(0.0);
                let caps = req.get("caps").and_then(JsonValue::as_u64).unwrap_or(0) as u8;
                let narrow = req_bool!("narrow", true);
                let carrier_hz = req
                    .get("carrier_hz")
                    .and_then(JsonValue::as_f64)
                    .unwrap_or(1500.0);
                let cfg = self.engine.configure_beacon(
                    grid,
                    pwr_dbm,
                    interval_sec,
                    caps,
                    narrow,
                    carrier_hz,
                );
                self.broadcast_status(None);
                json!({
                    "ok": true,
                    "cmd": cmd,
                    "config": {
                        "enabled": cfg.enabled,
                        "grid": cfg.grid,
                        "pwr_dbm": cfg.pwr_dbm,
                        "caps": cfg.caps,
                        "interval_sec": cfg.interval_sec,
                        "narrow": cfg.narrow_mode,
                        "carrier_hz": cfg.carrier_hz,
                    }
                })
            }
            "SET_FREQ" | "QSY" => {
                let raw_hz = req.get("freq_hz").and_then(JsonValue::as_f64);
                let raw_mhz = req.get("freq_mhz").and_then(JsonValue::as_f64);
                let raw_txt = req.get("freq").and_then(JsonValue::as_str);
                if cmd == "SET_FREQ" && raw_hz.is_none() && raw_mhz.is_none() && raw_txt.is_none() {
                    self.engine.backend().set_manual_freq_hz(None);
                    let st = self.engine.get_status();
                    let dial = st.dial_freq_hz;
                    self.broadcast_status(Some(st));
                    return json!({"ok": true, "cmd": cmd, "freq_hz": dial, "source": "cleared"});
                }
                let f_hz = if let Some(hz) = raw_hz {
                    hz
                } else if let Some(mhz) = raw_mhz {
                    mhz * 1e6
                } else if let Some(txt) = raw_txt {
                    match parse_freq_input_hz(txt) {
                        Ok(hz) => hz,
                        Err(e) => return json!({"ok": false, "cmd": cmd, "error": e}),
                    }
                } else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing freq_hz, freq_mhz, or freq"});
                };
                let (ok, detail, actual_hz) = self.engine.set_dial_freq_hz(f_hz);
                let st = self.engine.get_status();
                self.broadcast_status(Some(st));
                if ok {
                    json!({"ok": true, "cmd": cmd, "freq_hz": actual_hz, "source": detail})
                } else {
                    json!({"ok": false, "cmd": cmd, "error": detail, "freq_hz": actual_hz})
                }
            }
            "ID_NOW" => {
                let text = req.get("text").and_then(JsonValue::as_str).unwrap_or("");
                let cw = req_bool!("cw", false);
                if cw {
                    self.engine.send_cw_id_now(text);
                } else {
                    self.engine.send_station_id(text);
                }
                json!({"ok": true, "cmd": cmd})
            }
            "LIST_AUDIO" => match probe_audio_devices() {
                Ok((inputs, outputs)) => {
                    json!({"ok": true, "cmd": cmd, "inputs": inputs, "outputs": outputs})
                }
                Err(e) => json!({
                    "ok": false,
                    "cmd": cmd,
                    "error": format!("Audio device probe failed: {e}"),
                    "inputs": [],
                    "outputs": [],
                }),
            },
            "LIST_SERIAL" => {
                let ports = list_serial_ports();
                json!({"ok": true, "cmd": cmd, "ports": ports})
            }
            "SET_WATERFALL_FPS" => {
                let fps = req.get("fps").and_then(JsonValue::as_u64).unwrap_or(60) as u16;
                let applied = match &self.telemetry {
                    Some(t) => t.set_fps(fps),
                    None => fps.clamp(15, 240),
                };
                json!({"ok": true, "cmd": cmd, "fps": applied})
            }
            "PTT_TEST" => {
                if self.engine.is_unattended() {
                    return json!({"ok": false, "cmd": cmd, "error": "PTT_TEST is disabled in --unattended mode"});
                }
                if self.engine.is_tx_hold() {
                    return json!({"ok": false, "cmd": cmd, "error": "PTT_TEST is blocked while TX Hold is enabled"});
                }
                if self.engine.backend().is_tx_active() {
                    return json!({"ok": false, "cmd": cmd, "error": "Transmitter is already active"});
                }
                let dur_ms = req
                    .get("duration_ms")
                    .and_then(JsonValue::as_u64)
                    .unwrap_or(500)
                    .clamp(100, 1000) as u16;
                let ok = self.engine.backend().test_ptt(dur_ms);
                if ok {
                    json!({"ok": true, "cmd": cmd, "duration_ms": dur_ms})
                } else {
                    json!({
                        "ok": false,
                        "cmd": cmd,
                        "duration_ms": dur_ms,
                        "error": "PTT driver did not acknowledge key-up (check CAT/CI-V baud, address, or serial port)"
                    })
                }
            }
            "SET_TX_GAIN" => {
                let Some(gain) = req.get("gain").and_then(JsonValue::as_f64) else {
                    return json!({"ok": false, "cmd": cmd, "error": "SET_TX_GAIN requires 'gain'"});
                };
                let applied = self.engine.set_tx_gain(gain);
                self.broadcast_status(None);
                let rounded = (applied * 1000.0).round() / 1000.0;
                json!({"ok": true, "cmd": cmd, "gain": rounded})
            }
            "CALIBRATE_TX" => {
                if self.engine.is_unattended() {
                    return json!({"ok": false, "cmd": cmd, "error": "CALIBRATE_TX is disabled in --unattended mode"});
                }
                let mode = req
                    .get("mode")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("burst_g4")
                    .to_ascii_lowercase();
                if mode == "stop" {
                    *self.cal_owner_id.lock().unwrap() = None;
                    self.engine.stop_calibrate_tx();
                    self.broadcast_status(None);
                    return json!({"ok": true, "cmd": cmd, "mode": "stop"});
                }
                let dur = req.get("duration_sec").and_then(JsonValue::as_f64);
                let gain = req.get("gain").and_then(JsonValue::as_f64);
                match self.engine.start_calibrate_tx(&mode, dur, gain) {
                    Ok(info) => {
                        *self.cal_owner_id.lock().unwrap() = Some(client_id);
                        let mut obj = info.as_object().cloned().unwrap_or_default();
                        obj.insert("ok".into(), json!(true));
                        obj.insert("cmd".into(), json!(cmd));
                        JsonValue::Object(obj)
                    }
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e}),
                }
            }
            "SHUTDOWN" => {
                if let Some(ref cb) = self.on_shutdown {
                    let cb_c = Arc::clone(cb);
                    let _ = thread::spawn(move || cb_c("shutdown command"));
                }
                json!({"ok": true, "cmd": cmd})
            }
            _ => json!({"ok": false, "error": format!("Unknown cmd: {cmd}")}),
        }
    }
}

/// Strict boolean request field: `Ok(None)` if missing or null, `Ok(Some(_))` for `true`/`false` or `0`/`1`,
/// otherwise an error message naming the field.
pub fn parse_opt_bool(req: &JsonValue, key: &str) -> Result<Option<bool>, String> {
    match req.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Bool(b)) => Ok(Some(*b)),
        Some(JsonValue::Number(n)) if n.as_u64() == Some(0) => Ok(Some(false)),
        Some(JsonValue::Number(n)) if n.as_u64() == Some(1) => Ok(Some(true)),
        Some(other) => Err(format!("'{key}' must be a boolean (true/false), got {other}")),
    }
}

/// Longest accepted API command line. Clients send a whole file as one base64 `STREAM_DATA` line, so this must
/// cover a 16 MiB file (`MAX_FILE_SIZE_BYTES`, ~22.4 MB as base64 + JSON); shared with Python `MAX_API_LINE_BYTES`.
pub const MAX_API_LINE_BYTES: usize = 32 * 1024 * 1024;

pub struct L2ApiServer {
    inner: Arc<ApiInner>,
    bound_port: u16,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
    poll_thread: Mutex<Option<JoinHandle<()>>>,
}

impl L2ApiServer {
    pub fn start(
        engine: Arc<OpenHFLinkEngine>,
        host: &str,
        port: u16,
        rx_dir: Option<PathBuf>,
        telemetry: Option<Arc<OhftTelemetryServer>>,
        on_shutdown: Option<ShutdownCb>,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind((host, port))?;
        let bound_port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;

        let file_receiver = rx_dir.and_then(|d| match AutoFileReceiver::new(d) {
            Ok(fr) => Some(Mutex::new(fr)),
            Err(e) => {
                eprintln!("[ohf-modemd] Failed to initialize auto-receive inbox: {e}");
                None
            }
        });
        let inner = Arc::new(ApiInner {
            engine: Arc::clone(&engine),
            telemetry,
            on_shutdown,
            file_receiver,
            running: AtomicBool::new(true),
            next_client_id: AtomicU64::new(1),
            clients: Mutex::new(Vec::new()),
            cal_owner_id: Mutex::new(None),
            status_cache: Mutex::new((None, Instant::now() - Duration::from_secs(10))),
            busy_watch: Mutex::new((None, Instant::now())),
        });

        // Chain engine callbacks into API broadcasts
        {
            let i_stream = Arc::clone(&inner);
            let i_dgram = Arc::clone(&inner);
            let i_ack = Arc::clone(&inner);
            let i_bcn = Arc::clone(&inner);
            let i_spot = Arc::clone(&inner);
            let i_state = Arc::clone(&inner);
            let i_status = Arc::clone(&inner);
            let i_resume = Arc::clone(&inner);

            engine.update_callbacks(|cbs| {
                let prev_stream = cbs.on_stream_data.take();
                cbs.on_stream_data = Some(Arc::new(move |stream_id, offset, data, fin| {
                    i_stream.broadcast(&json!({
                        "event": "STREAM_DATA",
                        "stream_id": stream_id,
                        "offset": offset,
                        "data_b64": B64.encode(&data),
                        "fin": fin,
                    }));
                    if stream_id == FILE_STREAM_ID {
                        if let Some(ref fr_m) = i_stream.file_receiver {
                            let peer = i_stream.engine.peer_callsign();
                            let snr = i_stream.engine.last_rx_snr_db();
                            let (events, _completed) = fr_m.lock().unwrap().feed_chunk(
                                offset as usize,
                                &data,
                                fin,
                                snr.map(|v| v as f32),
                                peer.as_deref(),
                            );
                            i_stream.emit_file_rx_events(events);
                        }
                    }
                    if let Some(ref p) = prev_stream {
                        p(stream_id, offset, data, fin);
                    }
                }));

                let prev_dgram = cbs.on_dgram_rx_meta.take();
                cbs.on_dgram_rx_meta = Some(Arc::new(move |meta| {
                    i_dgram.broadcast(&json!({
                        "event": "DGRAM_RX",
                        "src": meta.src,
                        "dst": meta.dst,
                        "addressed_to_us": meta.addressed_to_us,
                        "broadcast": meta.broadcast,
                        "stream_id": meta.stream_id,
                        "seq": meta.seq,
                        "gear": meta.gear.as_str(),
                        "rv": meta.rv,
                        "harq_combined": meta.harq_combined,
                        "ack_req": meta.ack_req,
                        "snr_db": meta.snr_db,
                        "evm_db": meta.evm_db,
                        "cfo_hz": meta.cfo_hz,
                        "carrier_hz": meta.carrier_hz,
                        "rf_freq_hz": meta.rf_freq_hz,
                        "delay_spread_ms": meta.delay_spread_ms,
                        "coherence": meta.coherence,
                        "ts_utc": meta.ts_utc,
                        "data_b64": B64.encode(&meta.payload),
                    }));
                    if let Some(ref p) = prev_dgram {
                        p(meta);
                    }
                }));

                let prev_ack = cbs.on_dgram_ack.take();
                cbs.on_dgram_ack = Some(Arc::new(move |ack| {
                    i_ack.broadcast(&json!({
                        "event": "DGRAM_ACK",
                        "src": ack.src,
                        "ack_seq": ack.ack_seq,
                        "seq": ack.ack_seq,
                        "ok": ack.ok,
                        "snr_db": ack.snr_db,
                        "evm_db": ack.evm_db,
                        "rec_gear": ack.rec_gear,
                    }));
                    if let Some(ref p) = prev_ack {
                        p(ack);
                    }
                }));

                let prev_bcn = cbs.on_beacon_rx.take();
                cbs.on_beacon_rx = Some(Arc::new(move |bcn| {
                    let mut obj = bcn.spot.as_object().cloned().unwrap_or_default();
                    obj.insert("event".into(), json!("BEACON_RX"));
                    obj.insert("beacon_seq".into(), json!(bcn.beacon_seq));
                    obj.insert("caps_names".into(), json!(bcn.caps_names));
                    if let Some(g) = obj.get("tx_grid").cloned() {
                        obj.entry("grid").or_insert(g);
                    }
                    if let Some(p) = obj.get("tx_pwr_dbm").cloned() {
                        obj.entry("pwr_dbm").or_insert(p);
                    }
                    i_bcn.broadcast(&JsonValue::Object(obj));
                    if let Some(ref p) = prev_bcn {
                        p(bcn);
                    }
                }));

                let prev_spot = cbs.on_spot_rx.take();
                cbs.on_spot_rx = Some(Arc::new(move |spot| {
                    let mut obj = spot.as_object().cloned().unwrap_or_default();
                    obj.insert("event".into(), json!("SPOT_RX"));
                    i_spot.broadcast(&JsonValue::Object(obj));
                    if let Some(ref p) = prev_spot {
                        p(spot);
                    }
                }));

                let prev_state = cbs.on_state_change.take();
                cbs.on_state_change = Some(Arc::new(move |state, peer| {
                    i_state.broadcast(&json!({
                        "event": "STATE",
                        "state": state,
                        "peer": peer,
                    }));
                    if state == "CONNECTED" {
                        if let Some(ref fr_m) = i_state.file_receiver {
                            let fr = fr_m.lock().unwrap();
                            if fr.can_resume_from(peer) {
                                let partial = fr.partial_bytes();
                                drop(fr);
                                i_state
                                    .engine
                                    .request_stream_resume(FILE_STREAM_ID, partial as u64);
                            }
                        }
                    }
                    if let Some(ref p) = prev_state {
                        p(state, peer);
                    }
                }));

                let prev_status = cbs.on_status_update.take();
                cbs.on_status_update = Some(Arc::new(move |status| {
                    i_status.broadcast_status(Some(status.clone()));
                    if let Some(ref p) = prev_status {
                        p(status);
                    }
                }));

                let prev_resume = cbs.on_stream_resume_req.take();
                cbs.on_stream_resume_req = Some(Arc::new(move |stream_id, rx_offset| {
                    i_resume.broadcast(&json!({
                        "event": "STREAM_RESUME_REQ",
                        "stream_id": stream_id,
                        "rx_offset": rx_offset,
                    }));
                    if let Some(ref p) = prev_resume {
                        p(stream_id, rx_offset);
                    }
                }));
            });
        }

        let inner_acc = Arc::clone(&inner);
        let accept_thread = thread::Builder::new()
            .name("ohf-api-accept".into())
            .spawn(move || Self::accept_loop(listener, inner_acc))?;

        let inner_poll = Arc::clone(&inner);
        let poll_thread = thread::Builder::new()
            .name("ohf-api-status".into())
            .spawn(move || Self::status_poll_loop(inner_poll))?;

        Ok(Self {
            inner,
            bound_port,
            accept_thread: Mutex::new(Some(accept_thread)),
            poll_thread: Mutex::new(Some(poll_thread)),
        })
    }

    pub fn bound_port(&self) -> u16 {
        self.bound_port
    }

    fn accept_loop(listener: TcpListener, inner: Arc<ApiInner>) {
        while inner.running.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let cid = inner.next_client_id.fetch_add(1, Ordering::Relaxed);
                    // Push initial LINK_STATUS snapshot on connect
                    let snap = ApiInner::status_to_event(&inner.engine.get_status());
                    if let Ok(mut line) = serde_json::to_string(&snap) {
                        line.push('\n');
                        let _ = stream.write_all(line.as_bytes());
                    }
                    if let Ok(writer) = stream.try_clone() {
                        inner
                            .clients
                            .lock()
                            .unwrap()
                            .push(ClientEntry { id: cid, writer });
                    }
                    let inner_c = Arc::clone(&inner);
                    let _ = thread::Builder::new()
                        .name("ohf-api-client".into())
                        .spawn(move || Self::client_loop(stream, cid, inner_c));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
    }

    fn client_loop(mut stream: TcpStream, client_id: u64, inner: Arc<ApiInner>) {
        let mut buf: Vec<u8> = Vec::new();
        // Bytes of `buf` already searched for '\n': only new data is scanned, so a long STREAM_DATA line (a whole
        // file as base64) costs O(n), not O(n^2) rescans per read.
        let mut scanned = 0usize;
        let mut tmp = vec![0u8; 64 * 1024];
        'conn: while inner.running.load(Ordering::Relaxed) {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    while let Some(rel) = buf[scanned..].iter().position(|&b| b == b'\n') {
                        let idx = scanned + rel;
                        let line = String::from_utf8_lossy(&buf[..idx]).trim().to_owned();
                        buf.drain(..=idx);
                        scanned = 0;
                        if line.is_empty() {
                            continue;
                        }
                        let resp = inner.handle_cmd(&line, client_id);
                        if let Ok(mut raw) = serde_json::to_string(&resp) {
                            raw.push('\n');
                            if stream.write_all(raw.as_bytes()).is_err() {
                                break 'conn;
                            }
                        }
                    }
                    scanned = buf.len();
                    if buf.len() > MAX_API_LINE_BYTES {
                        // No newline within the cap: refuse rather than buffer without bound, then hang up
                        // (the stream cannot be resynchronised mid-line).
                        let err = json!({
                            "ok": false,
                            "error": format!("Command line exceeds {MAX_API_LINE_BYTES}-byte limit; closing connection"),
                        });
                        let _ = stream.write_all(format!("{err}\n").as_bytes());
                        break;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }

        let stop_cal = {
            let mut clients = inner.clients.lock().unwrap();
            clients.retain(|c| c.id != client_id);
            let mut cal_owner = inner.cal_owner_id.lock().unwrap();
            if *cal_owner == Some(client_id) || clients.is_empty() {
                if *cal_owner == Some(client_id) {
                    *cal_owner = None;
                }
                true
            } else {
                false
            }
        };
        if stop_cal && inner.engine.is_calibrating_tx() {
            inner.engine.stop_calibrate_tx();
        }
    }

    fn status_poll_loop(inner: Arc<ApiInner>) {
        let mut last_poll = Instant::now() - Duration::from_secs(2);
        let mut last_busy = Instant::now() - Duration::from_secs(1);
        while inner.running.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(250));
            if !inner.running.load(Ordering::Relaxed) {
                break;
            }
            if last_busy.elapsed() >= Duration::from_millis(500) {
                last_busy = Instant::now();
                inner.watch_busy();
            }
            if last_poll.elapsed() < Duration::from_secs(1) {
                continue;
            }
            if inner.clients.lock().unwrap().is_empty() {
                continue;
            }
            last_poll = Instant::now();
            let st = inner.engine.get_status();
            let key = ApiInner::status_change_fingerprint(&st);
            let should_send = {
                let cache = inner.status_cache.lock().unwrap();
                cache.0.as_deref() != Some(key.as_str())
                    || cache.1.elapsed() >= Duration::from_secs(2)
            };
            if should_send {
                inner.broadcast_status(Some(st));
            }
        }
    }

    pub fn stop(&self) {
        self.inner.running.store(false, Ordering::SeqCst);
        self.inner.clients.lock().unwrap().clear();
        if let Some(h) = self.accept_thread.lock().unwrap().take() {
            let _ = h.join();
        }
        if let Some(h) = self.poll_thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}

impl Drop for L2ApiServer {
    fn drop(&mut self) {
        self.stop();
    }
}
