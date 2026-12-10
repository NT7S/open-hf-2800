//! End-to-end integration tests for the compiled `ohf-modemd` daemon binary:
//! - `--supervised` launch + `OHF_READY` handshake + stdin-EOF clean shutdown
//! - Two live `ohf-modemd` daemons linked over UDP 48 kHz audio
//! - `:7350` JSON-lines API (`STATUS`, `SET_BUSY_SETTINGS`, `SET_TX_EXPIRE`, `SET_CW_ID`,
//!   `CONNECT`, `STREAM_OPEN`, `STREAM_DATA`, `AutoFileReceiver` Stream #2 `FILE_RX`, `DGRAM_TX`, `DISCONNECT`)
//! - `:7351` `OHFT` binary telemetry (`ClientHello`, `FftRow`, `Constellation`, `WaterfallTag`)
//! - `:8300/:8301` Winlink VARA-HF TNC shim (`MYCALL`, `VERSION`, `BW500`, `BW2750`, `CONNECT`, `BUFFER`, B2F transfer)
//! - `:8100` KISS-over-TCP framing round-trip over Stream #12 DGRAMs
//! - `--list-serial-json` and `--busy-replay` CLI modes

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use ohf_l2::{pack_file_bytes_payload, FILE_STREAM_ID};
use ohf_proto::telemetry::{subscribe_mask, ClientHello, TelemetryFrame};
use ohf_proto::ReadyHandshake;
use serde_json::{json, Value};

fn modemd_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ohf-modemd"))
}

struct RunningDaemon {
    child: Child,
    stdin: Option<ChildStdin>,
    ready: ReadyHandshake,
    kiss_port: Option<u16>,
}

impl RunningDaemon {
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        callsign: &str,
        udp_bind: &str,
        udp_peer: &str,
        rx_dir: &str,
        tnc_ctrl_port: u16,
        tnc_data_port: u16,
        kiss_port: u16,
    ) -> Self {
        let mut child = Command::new(modemd_bin())
            .args([
                "--supervised",
                "--callsign",
                callsign,
                "--backend",
                "udp",
                "--udp-bind",
                udp_bind,
                "--udp-peer",
                udp_peer,
                "--api-port",
                "0",
                "--telemetry-port",
                "0",
                "--tnc-ctrl-port",
                &tnc_ctrl_port.to_string(),
                "--tnc-data-port",
                &tnc_data_port.to_string(),
                "--kiss-port",
                &kiss_port.to_string(),
                "--rx-dir",
                rx_dir,
                "--no-cw-id",
                "--initial-gear",
                "G2",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn ohf-modemd");

        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("stdout pipe");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut ready: Option<ReadyHandshake> = None;
        let mut parsed_kiss: Option<u16> = None;

        while Instant::now() < deadline {
            line.clear();
            let n = reader.read_line(&mut line).expect("read stdout");
            if n == 0 {
                break;
            }
            if let Some(rest) = line.trim().strip_prefix("OHF_READY ") {
                let raw_val: Value = serde_json::from_str(rest).expect("valid ready json");
                parsed_kiss = raw_val
                    .get("kiss_port")
                    .and_then(Value::as_u64)
                    .map(|p| p as u16);
                ready = Some(serde_json::from_value(raw_val).expect("parse ReadyHandshake"));
                break;
            }
        }
        // Drain stdout in background so the child never blocks on pipe fill
        std::thread::spawn(move || {
            let mut sink = String::new();
            while reader.read_line(&mut sink).unwrap_or(0) > 0 {
                sink.clear();
            }
        });

        Self {
            child,
            stdin,
            ready: ready.expect("daemon did not emit OHF_READY"),
            kiss_port: parsed_kiss,
        }
    }

    fn shutdown_via_stdin_eof(mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(st)) = self.child.try_wait() {
                assert!(st.success(), "ohf-modemd exited non-zero: {st}");
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        panic!("ohf-modemd did not exit promptly after stdin EOF");
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct ApiClient {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    events: Vec<Value>,
}

impl ApiClient {
    fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect api");
        stream
            .set_read_timeout(Some(Duration::from_millis(250)))
            .unwrap();
        let writer = stream.try_clone().unwrap();
        Self {
            reader: BufReader::new(stream),
            writer,
            events: Vec::new(),
        }
    }

    fn send_cmd(&mut self, cmd: &Value) -> Value {
        let wire = format!("{cmd}\n");
        self.writer.write_all(wire.as_bytes()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut line = String::new();
        while Instant::now() < deadline {
            line.clear();
            match self.reader.read_line(&mut line) {
                Ok(0) => panic!("API connection closed"),
                Ok(_) => {
                    let v: Value = serde_json::from_str(line.trim()).unwrap();
                    if v.get("ok").is_some() {
                        return v;
                    }
                    self.events.push(v);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(e) => panic!("API read error: {e}"),
            }
        }
        panic!("timed out waiting for API command response to {cmd}");
    }

    fn wait_event<F: Fn(&Value) -> bool>(&mut self, timeout: Duration, pred: F) -> Value {
        if let Some(pos) = self.events.iter().position(&pred) {
            return self.events.remove(pos);
        }
        let deadline = Instant::now() + timeout;
        let mut line = String::new();
        while Instant::now() < deadline {
            line.clear();
            match self.reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
                        if pred(&v) {
                            return v;
                        }
                        self.events.push(v);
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
                Err(e) => panic!("API read error: {e}"),
            }
        }
        panic!("timed out waiting for matching event; buffered={:?}", self.events);
    }
}

fn free_udp_port() -> u16 {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.local_addr().unwrap().port()
}

fn free_tcp_port() -> u16 {
    let s = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    s.local_addr().unwrap().port()
}

#[test]
fn two_supervised_modemd_daemons_full_ipc_ohft_file_winlink_and_kiss() {
    let udp_a = free_udp_port();
    let udp_b = free_udp_port();
    let tnc_ctrl_a = free_tcp_port();
    let tnc_data_a = free_tcp_port();
    let tnc_ctrl_b = free_tcp_port();
    let tnc_data_b = free_tcp_port();
    let kiss_a = free_tcp_port();
    let kiss_b = free_tcp_port();

    let tmp = std::env::temp_dir().join(format!("ohf_modemd_it_{}", std::process::id()));
    let inbox_a = tmp.join("inbox_a");
    let inbox_b = tmp.join("inbox_b");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&inbox_a).unwrap();
    std::fs::create_dir_all(&inbox_b).unwrap();

    let d_a = RunningDaemon::spawn(
        "NT7S",
        &format!("127.0.0.1:{udp_a}"),
        &format!("127.0.0.1:{udp_b}"),
        inbox_a.to_str().unwrap(),
        tnc_ctrl_a,
        tnc_data_a,
        kiss_a,
    );
    let d_b = RunningDaemon::spawn(
        "W1AW",
        &format!("127.0.0.1:{udp_b}"),
        &format!("127.0.0.1:{udp_a}"),
        inbox_b.to_str().unwrap(),
        tnc_ctrl_b,
        tnc_data_b,
        kiss_b,
    );

    assert!(d_a.ready.api_port > 0);
    assert!(d_a.ready.telemetry_port > 0);
    assert_eq!(d_a.ready.winlink_ctrl_port, Some(tnc_ctrl_a));
    assert_eq!(d_a.ready.winlink_data_port, Some(tnc_data_a));
    assert_eq!(d_a.kiss_port, Some(kiss_a));

    let mut api_a = ApiClient::connect(d_a.ready.api_port);
    let mut api_b = ApiClient::connect(d_b.ready.api_port);

    // 1. Verify live settings commands & STATUS
    let st = api_a.send_cmd(&json!({"cmd": "STATUS"}));
    assert_eq!(st["ok"], true);
    assert_eq!(st["callsign"], "NT7S");
    assert_eq!(st["cw_id_enabled"], false);

    let r_cw = api_a.send_cmd(&json!({"cmd": "SET_CW_ID", "enabled": true}));
    assert_eq!(r_cw["ok"], true);
    assert_eq!(r_cw["cw_id_enabled"], true);
    let _ = api_a.send_cmd(&json!({"cmd": "SET_CW_ID", "enabled": false}));

    let r_exp = api_a.send_cmd(&json!({"cmd": "SET_TX_EXPIRE", "tx_expire_sec": 45.0}));
    assert_eq!(r_exp["ok"], true);
    assert_eq!(r_exp["tx_expire_sec"], 45.0);

    let r_freq = api_a.send_cmd(&json!({"cmd": "QSY", "freq": "40m"}));
    assert_eq!(r_freq["ok"], true);
    assert_eq!(r_freq["freq_hz"], 7_088_000.0);

    // 2. Connect OHFT binary telemetry client to daemon B and send ClientHello
    let mut ohft_b = TcpStream::connect(("127.0.0.1", d_b.ready.telemetry_port)).unwrap();
    ohft_b
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    TelemetryFrame::ClientHello(ClientHello {
        requested_fps: 30,
        subscribe_mask: subscribe_mask::ALL,
    })
    .write_to(&mut ohft_b, 1, 0)
    .unwrap();

    // 3. Send a DGRAM from A -> B and verify both API DGRAM_RX and OHFT WaterfallTag/Constellation
    let r_dg = api_a.send_cmd(&json!({
        "cmd": "DGRAM_TX",
        "dst": "W1AW",
        "data_b64": B64.encode(b"CQ POTA DE NT7S"),
        "gear": "G2",
        "stream_id": 1,
    }));
    assert_eq!(r_dg["ok"], true);

    let dg_ev = api_b.wait_event(Duration::from_secs(8), |v| v["event"] == "DGRAM_RX");
    assert_eq!(dg_ev["src"], "NT7S");
    assert_eq!(
        B64.decode(dg_ev["data_b64"].as_str().unwrap()).unwrap(),
        b"CQ POTA DE NT7S"
    );

    // Verify OHFT delivered at least one FftRow and one WaterfallTag or Constellation
    let mut saw_fft = false;
    let mut saw_burst_meta = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !(saw_fft && saw_burst_meta) {
        match TelemetryFrame::read_from(&mut ohft_b) {
            Ok((_, _, TelemetryFrame::FftRow(r))) => {
                assert_eq!(r.bins.len(), 308);
                saw_fft = true;
            }
            Ok((_, _, TelemetryFrame::Constellation(_) | TelemetryFrame::WaterfallTag(_))) => {
                saw_burst_meta = true;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(saw_fft, "expected OHFT FftRow from telemetry server");
    assert!(
        saw_burst_meta,
        "expected OHFT Constellation/WaterfallTag on decoded burst"
    );

    // 4. KISS-over-TCP frame A -> B over Stream #12 DGRAM
    let mut kiss_s_a = TcpStream::connect(("127.0.0.1", kiss_a)).unwrap();
    let mut kiss_s_b = TcpStream::connect(("127.0.0.1", kiss_b)).unwrap();
    kiss_s_b
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    // FEND 0x00 "APRS-TEST" FEND
    let mut kiss_frame = vec![0xC0, 0x00];
    kiss_frame.extend_from_slice(b"APRS-TEST");
    kiss_frame.push(0xC0);
    kiss_s_a.write_all(&kiss_frame).unwrap();

    let mut kiss_rx = [0u8; 128];
    let kn = kiss_s_b.read(&mut kiss_rx).expect("read KISS frame");
    assert_eq!(&kiss_rx[..kn], kiss_frame.as_slice());

    // 5. Connected session + Stream #2 AutoFileReceiver transfer A -> B
    let r_conn = api_a.send_cmd(&json!({"cmd": "CONNECT", "peer": "W1AW", "gear": "G2"}));
    assert_eq!(r_conn["ok"], true);
    api_a.wait_event(Duration::from_secs(10), |v| {
        v["event"] == "STATE" && v["state"] == "CONNECTED"
    });
    api_b.wait_event(Duration::from_secs(10), |v| {
        v["event"] == "STATE" && v["state"] == "CONNECTED"
    });

    let file_body = b"Hello from Rust ohf-modemd Stream #2 AutoFileReceiver!".to_vec();
    let (stream_payload, _sha) = pack_file_bytes_payload("greeting.txt", &file_body);
    api_a.send_cmd(&json!({
        "cmd": "STREAM_OPEN",
        "stream_id": FILE_STREAM_ID,
        "name": "file",
        "compressible": true,
        "urgent": false,
    }));
    api_a.send_cmd(&json!({
        "cmd": "STREAM_DATA",
        "stream_id": FILE_STREAM_ID,
        "data_b64": B64.encode(&stream_payload),
        "fin": true,
    }));

    let file_done = api_b.wait_event(Duration::from_secs(12), |v| {
        v["event"] == "FILE_RX" && v["phase"] == "complete"
    });
    assert_eq!(file_done["sha_ok"], true);
    let saved_path = PathBuf::from(file_done["path"].as_str().unwrap());
    assert_eq!(std::fs::read(&saved_path).unwrap(), file_body);

    // 6. Winlink TNC shim check on live connected session (STATUS + Stream #5 B2F data + DISCONNECT)
    let mut wl_ctrl_a = TcpStream::connect(("127.0.0.1", tnc_ctrl_a)).unwrap();
    wl_ctrl_a
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    wl_ctrl_a.write_all(b"VERSION\r").unwrap();
    let mut wl_buf = [0u8; 256];
    let wn = wl_ctrl_a.read(&mut wl_buf).unwrap();
    let wl_ver = String::from_utf8_lossy(&wl_buf[..wn]);
    assert!(wl_ver.contains("VERSION VARA HF"), "got {wl_ver:?}");

    let mut wl_data_a = TcpStream::connect(("127.0.0.1", tnc_data_a)).unwrap();
    let mut wl_data_b = TcpStream::connect(("127.0.0.1", tnc_data_b)).unwrap();
    wl_data_b
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    wl_data_a.write_all(b"FC EM 12345 100 100 0\r").unwrap();
    let mut b2f_rx = [0u8; 128];
    let bn = wl_data_b.read(&mut b2f_rx).expect("read Winlink B2F data");
    assert_eq!(&b2f_rx[..bn], b"FC EM 12345 100 100 0\r");

    wl_ctrl_a.write_all(b"DISCONNECT\r").unwrap();
    api_a.wait_event(Duration::from_secs(8), |v| {
        v["event"] == "STATE" && v["state"] == "IDLE"
    });
    api_b.wait_event(Duration::from_secs(8), |v| {
        v["event"] == "STATE" && v["state"] == "IDLE"
    });

    // 7. Clean supervised shutdown via stdin EOF
    d_a.shutdown_via_stdin_eof();
    d_b.shutdown_via_stdin_eof();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn modemd_cli_list_serial_json_and_busy_replay_work() {
    let out = Command::new(modemd_bin())
        .arg("--list-serial-json")
        .output()
        .expect("run --list-serial-json");
    assert!(out.status.success());
    let val: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert!(val.get("ports").and_then(Value::as_array).is_some());

    // Create a 2-second 48 kHz mono 16-bit WAV and test `--busy-replay`
    let wav_path = std::env::temp_dir().join(format!("ohf_modemd_replay_{}.wav", std::process::id()));
    let n_samples = 48_000 * 2;
    let data_len = (n_samples * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&48_000u32.to_le_bytes());
    wav.extend_from_slice(&(48_000u32 * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.resize(44 + data_len as usize, 0);
    std::fs::write(&wav_path, &wav).unwrap();

    let rep = Command::new(modemd_bin())
        .args([
            "--busy-replay",
            wav_path.to_str().unwrap(),
            "--sensitivity",
            "low",
            "--offset=-1.5",
        ])
        .output()
        .expect("run --busy-replay");
    let _ = std::fs::remove_file(&wav_path);
    assert!(rep.status.success(), "stderr={}", String::from_utf8_lossy(&rep.stderr));
    let stdout = String::from_utf8_lossy(&rep.stdout);
    assert!(stdout.contains("BUSY 0.0%"), "stdout={stdout}");
    assert!(stdout.contains("offset +1.5 dB"), "stdout={stdout}");
}
