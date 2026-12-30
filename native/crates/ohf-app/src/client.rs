//! Dual-socket network client for `:7350` JSON-lines API and `:7351` `OHFT` binary telemetry.

use std::io::{BufRead, BufReader, BufWriter, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use ohf_proto::{
    subscribe_mask, ClientHello, ControlCmd, ControlResp, ServerEvent, TelemetryFrame,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("connection failed to {0}: {1}")]
    Connect(String, std::io::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("command response timed out")]
    Timeout,
    #[error("client disconnected")]
    Disconnected,
}

pub struct OhfConnection {
    cmd_lock: Mutex<()>,
    writer: Mutex<BufWriter<TcpStream>>,
    resp_rx: Mutex<mpsc::Receiver<ControlResp>>,
    closed: Arc<AtomicBool>,
}

fn connect_with_timeout(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, ClientError> {
    let target = format!("{host}:{port}");
    let addrs: Vec<SocketAddr> = target
        .to_socket_addrs()
        .map_err(|e| ClientError::Connect(target.clone(), e))?
        .collect();
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(ClientError::Connect(
        target,
        last_err.unwrap_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "no resolved addresses")
        }),
    ))
}

impl OhfConnection {
    pub fn connect(
        host: &str,
        api_port: u16,
        telemetry_port: u16,
        requested_fps: u16,
        on_event: Arc<dyn Fn(ServerEvent) + Send + Sync>,
        on_telemetry: Arc<dyn Fn(TelemetryFrame) + Send + Sync>,
        on_disconnect: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, ClientError> {
        let api_stream = connect_with_timeout(host, api_port, Duration::from_secs(3))?;
        let api_read = api_stream.try_clone()?;
        let _ = api_read.set_read_timeout(Some(Duration::from_millis(250)));

        let (resp_tx, resp_rx) = mpsc::channel::<ControlResp>();
        let closed = Arc::new(AtomicBool::new(false));

        // API reader thread
        {
            let closed_c = Arc::clone(&closed);
            let on_ev = Arc::clone(&on_event);
            let on_dc = Arc::clone(&on_disconnect);
            thread::Builder::new()
                .name("ohf-api-rx".into())
                .spawn(move || {
                    let mut reader = BufReader::new(api_read);
                    let mut line = String::new();
                    while !closed_c.load(Ordering::Relaxed) {
                        match reader.read_line(&mut line) {
                            Ok(0) => {
                                if !closed_c.swap(true, Ordering::SeqCst) {
                                    on_dc("Daemon closed control connection".into());
                                }
                                break;
                            }
                            Ok(_) => {
                                let trimmed = line.trim();
                                if !trimmed.is_empty() {
                                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                                        // `ServerEvent` frames always carry `"event"` (notably `DGRAM_ACK`
                                        // carries BOTH `"event": "DGRAM_ACK"` and `"ok": true|false`).
                                        // The sole `ControlResp` carrying `"event"` is the synchronous
                                        // `STATUS` reply (`"ok": true` + `"event": "LINK_STATUS"`),
                                        // whereas unsolicited `LINK_STATUS` broadcasts omit `"ok"`.
                                        let is_status_reply = val
                                            .get("event")
                                            .and_then(|v| v.as_str())
                                            == Some("LINK_STATUS");
                                        if val.get("ok").is_some()
                                            && (val.get("event").is_none() || is_status_reply)
                                        {
                                            match serde_json::from_value::<ControlResp>(val) {
                                                Ok(resp) => {
                                                    let _ = resp_tx.send(resp);
                                                }
                                                Err(e) => {
                                                    eprintln!("[ohf-client] Failed to parse ControlResp: {e}");
                                                }
                                            }
                                        } else {
                                            let ev_name = val
                                                .get("event")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("?")
                                                .to_owned();
                                            match serde_json::from_value::<ServerEvent>(val) {
                                                Ok(ev) => on_ev(ev),
                                                Err(e) => {
                                                    eprintln!(
                                                        "[ohf-client] Dropped ServerEvent ({ev_name}): {e}"
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                                line.clear();
                            }
                            Err(e)
                                if e.kind() == std::io::ErrorKind::WouldBlock
                                    || e.kind() == std::io::ErrorKind::TimedOut =>
                            {
                                continue;
                            }
                            Err(e) => {
                                if !closed_c.swap(true, Ordering::SeqCst) {
                                    on_dc(format!("API read error: {e}"));
                                }
                                break;
                            }
                        }
                    }
                })
                .ok();
        }

        // Binary OHFT telemetry reader thread (optional if telemetry_port > 0)
        if telemetry_port > 0 {
            if let Ok(mut tel_stream) =
                connect_with_timeout(host, telemetry_port, Duration::from_secs(2))
            {
                let hello = TelemetryFrame::ClientHello(ClientHello {
                    requested_fps,
                    subscribe_mask: subscribe_mask::ALL,
                });
                let _ = hello.write_to(&mut tel_stream, 1, 0);
                let _ = tel_stream.set_read_timeout(Some(Duration::from_millis(250)));

                let closed_c = Arc::clone(&closed);
                let on_tel = Arc::clone(&on_telemetry);
                thread::Builder::new()
                    .name("ohf-ohft-rx".into())
                    .spawn(move || {
                        let mut reader = BufReader::new(tel_stream);
                        while !closed_c.load(Ordering::Relaxed) {
                            match TelemetryFrame::read_from(&mut reader) {
                                Ok((_seq, _flags, frame)) => {
                                    on_tel(frame);
                                }
                                Err(ohf_proto::TelemetryError::Io(ref e))
                                    if e.kind() == std::io::ErrorKind::WouldBlock
                                        || e.kind() == std::io::ErrorKind::TimedOut =>
                                {
                                    continue;
                                }
                                Err(_) => {
                                    break;
                                }
                            }
                        }
                    })
                    .ok();
            }
        }

        Ok(Self {
            cmd_lock: Mutex::new(()),
            writer: Mutex::new(BufWriter::new(api_stream)),
            resp_rx: Mutex::new(resp_rx),
            closed,
        })
    }

    pub fn send_cmd(&self, cmd: &ControlCmd) -> Result<ControlResp, ClientError> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(ClientError::Disconnected);
        }
        let mut line = serde_json::to_string(cmd)?;
        let expected_cmd = serde_json::from_str::<serde_json::Value>(&line)
            .ok()
            .and_then(|v| v.get("cmd").and_then(|c| c.as_str()).map(str::to_owned));
        line.push('\n');
        let _cmd_guard = self.cmd_lock.lock().map_err(|_| ClientError::Disconnected)?;
        if self.closed.load(Ordering::Relaxed) {
            return Err(ClientError::Disconnected);
        }
        let rx = self.resp_rx.lock().map_err(|_| ClientError::Disconnected)?;
        // Drain any late response left behind by an earlier timed-out command.
        while rx.try_recv().is_ok() {}
        {
            let mut w = self.writer.lock().map_err(|_| ClientError::Disconnected)?;
            w.write_all(line.as_bytes())?;
            w.flush()?;
        }
        // A slow reply to an earlier, timed-out command can still arrive while we wait. Skip replies
        // whose `cmd` names a different command; replies without `cmd` can't be told apart and are taken.
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let resp = rx.recv_timeout(left).map_err(|_| ClientError::Timeout)?;
            if response_matches(expected_cmd.as_deref(), &resp) {
                return Ok(resp);
            }
        }
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(w) = self.writer.lock() {
            let _ = w.get_ref().shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for OhfConnection {
    fn drop(&mut self) {
        self.close();
    }
}

fn response_matches(expected_cmd: Option<&str>, resp: &ControlResp) -> bool {
    match (expected_cmd, resp.cmd.as_deref()) {
        (Some(want), Some(got)) => want.eq_ignore_ascii_case(got),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn concurrent_send_cmd_never_swaps_responses() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let srv = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = BufWriter::new(stream);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let v: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                let seq = v.get("seq").and_then(|s| s.as_u64()).unwrap_or(0);
                // Small jitter to encourage interleaving if caller fails to serialize.
                thread::sleep(Duration::from_millis((seq % 5) + 1));
                let resp = serde_json::json!({ "ok": true, "cmd": "DGRAM_TX", "seq": seq });
                writeln!(writer, "{resp}").unwrap();
                writer.flush().unwrap();
                line.clear();
            }
        });

        let conn = Arc::new(
            OhfConnection::connect(
                "127.0.0.1",
                port,
                0,
                30,
                Arc::new(|_| {}),
                Arc::new(|_| {}),
                Arc::new(|_| {}),
            )
            .unwrap(),
        );

        let mut handles = Vec::new();
        for i in 1u16..=8 {
            let c = Arc::clone(&conn);
            handles.push(thread::spawn(move || {
                for round in 0u16..4 {
                    let expected = i * 100 + round;
                    let cmd = ControlCmd::DgramTx {
                        dst: "CQ".into(),
                        data_b64: "aGVsbG8=".into(),
                        gear: None,
                        stream_id: 0,
                        seq: Some(expected),
                        rv: 0,
                        ack_req: false,
                        carrier_hz: None,
                        backoff_ms: 0.0,
                        max_retries: None,
                        retry_timeout_sec: None,
                    };
                    let resp = c.send_cmd(&cmd).unwrap();
                    let got = resp.extra.get("seq").and_then(|v| v.as_u64()).unwrap() as u16;
                    assert_eq!(got, expected);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        conn.close();
        srv.join().unwrap();
    }

    #[test]
    fn stale_reply_for_other_command_is_skipped() {
        let mk = |cmd: Option<&str>| ControlResp {
            ok: true,
            cmd: cmd.map(str::to_owned),
            error: None,
            extra: Default::default(),
        };
        assert!(!response_matches(Some("DGRAM_TX"), &mk(Some("SET_TX_HOLD"))));
        assert!(response_matches(Some("DGRAM_TX"), &mk(Some("DGRAM_TX"))));
        assert!(response_matches(Some("DGRAM_TX"), &mk(None)));
        assert!(response_matches(None, &mk(Some("X"))));
    }

    #[test]
    fn dgram_ack_events_with_ok_field_route_to_on_event_not_control_resp() {
        // Real-bench regression (v0.7.1-beta.1): `DGRAM_ACK` carries both `"event":"DGRAM_ACK"`
        // and `"ok": true|false`. The TCP reader MUST dispatch it to `on_event`, never `resp_tx`.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let srv = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = BufWriter::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) > 0 {
                // Push BOTH ok:true and ok:false DGRAM_ACK events right before the DGRAM_TX reply!
                writeln!(
                    writer,
                    r#"{{"event":"DGRAM_ACK","src":"W1AW","ack_seq":42,"ok":true,"snr_db":14.5,"evm_db":-12.0,"rec_gear":"N2"}}"#
                )
                .unwrap();
                writeln!(
                    writer,
                    r#"{{"event":"DGRAM_ACK","src":"W1AW","ack_seq":43,"ok":false,"snr_db":null,"evm_db":null,"rec_gear":null}}"#
                )
                .unwrap();
                writeln!(writer, r#"{{"ok":true,"cmd":"DGRAM_TX","seq":42}}"#).unwrap();
                writer.flush().unwrap();
            }
            thread::sleep(Duration::from_millis(50));
        });

        let got_events = Arc::new(Mutex::new(Vec::<ServerEvent>::new()));
        let ev_c = Arc::clone(&got_events);
        let conn = OhfConnection::connect(
            "127.0.0.1",
            port,
            0,
            30,
            Arc::new(move |ev| {
                ev_c.lock().unwrap().push(ev);
            }),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        )
        .unwrap();

        let resp = conn
            .send_cmd(&ControlCmd::DgramTx {
                dst: "W1AW".into(),
                data_b64: "QQ==".into(),
                gear: Some("N2".into()),
                stream_id: 10,
                seq: None,
                rv: 0,
                ack_req: true,
                carrier_hz: Some(1150.0),
                backoff_ms: 0.0,
                max_retries: Some(2),
                retry_timeout_sec: Some(9.5),
            })
            .unwrap();
        assert!(resp.ok);
        assert_eq!(resp.cmd.as_deref(), Some("DGRAM_TX"));
        assert_eq!(resp.extra.get("seq").and_then(|v| v.as_u64()), Some(42));

        let evs = got_events.lock().unwrap();
        assert_eq!(evs.len(), 2, "both ok:true and ok:false DGRAM_ACK must reach on_event: {evs:?}");
        assert!(matches!(
            &evs[0],
            ServerEvent::DgramAck { src, seq: 42, ok: true, rec_gear: Some(g), .. }
            if src == "W1AW" && g == "N2"
        ));
        assert!(matches!(
            &evs[1],
            ServerEvent::DgramAck { src, seq: 43, ok: false, .. }
            if src == "W1AW"
        ));

        conn.close();
        srv.join().unwrap();
    }

    #[test]
    fn status_reply_routes_to_control_resp_while_unsolicited_link_status_routes_to_on_event() {
        // PR #179 review P1-1: `STATUS` replies include BOTH `"ok": true` and `"event": "LINK_STATUS"`,
        // whereas unsolicited `LINK_STATUS` broadcasts omit `"ok"`. Also exercises a JSON line split
        // across the 250 ms socket read timeout (P3-9).
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let srv = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = BufWriter::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) > 0 {
                let mut st = crate::tests::blank_link_status();
                st.callsign = "NT7S".into();
                let mut bcast = serde_json::to_value(&st).unwrap();
                bcast
                    .as_object_mut()
                    .unwrap()
                    .insert("event".into(), serde_json::json!("LINK_STATUS"));
                let bcast_str = serde_json::to_string(&bcast).unwrap();
                let split_at = bcast_str.len() / 2;

                // 1. Unsolicited LINK_STATUS broadcast (no `"ok"`) split across a >250ms pause.
                write!(writer, "{}", &bcast_str[..split_at]).unwrap();
                writer.flush().unwrap();
                thread::sleep(Duration::from_millis(320));
                writeln!(writer, "{}", &bcast_str[split_at..]).unwrap();

                // 2. Synchronous STATUS reply carrying BOTH `"ok": true` and `"event": "LINK_STATUS"`.
                let mut reply = bcast;
                reply
                    .as_object_mut()
                    .unwrap()
                    .insert("ok".into(), serde_json::json!(true));
                writeln!(writer, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
                writer.flush().unwrap();
            }
            thread::sleep(Duration::from_millis(50));
        });

        let got_events = Arc::new(Mutex::new(Vec::<ServerEvent>::new()));
        let ev_c = Arc::clone(&got_events);
        let conn = OhfConnection::connect(
            "127.0.0.1",
            port,
            0,
            30,
            Arc::new(move |ev| {
                ev_c.lock().unwrap().push(ev);
            }),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        )
        .unwrap();

        let resp = conn.send_cmd(&ControlCmd::Status).unwrap();
        assert!(resp.ok);
        assert_eq!(
            resp.extra.get("event").and_then(|v| v.as_str()),
            Some("LINK_STATUS")
        );
        assert_eq!(
            resp.extra.get("callsign").and_then(|v| v.as_str()),
            Some("NT7S")
        );

        let evs = got_events.lock().unwrap();
        assert_eq!(
            evs.len(),
            1,
            "unsolicited LINK_STATUS broadcast must reach on_event even when split across timeout: {evs:?}"
        );
        assert!(matches!(&evs[0], ServerEvent::LinkStatus(_)));

        conn.close();
        srv.join().unwrap();
    }
}
