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
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) => {
                                if !closed_c.swap(true, Ordering::SeqCst) {
                                    on_dc("Daemon closed control connection".into());
                                }
                                break;
                            }
                            Ok(_) => {
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                                    if val.get("ok").is_some() {
                                        if let Ok(resp) = serde_json::from_value::<ControlResp>(val) {
                                            let _ = resp_tx.send(resp);
                                        }
                                    } else if let Ok(ev) = serde_json::from_value::<ServerEvent>(val)
                                    {
                                        on_ev(ev);
                                    }
                                }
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
        line.push('\n');
        {
            let mut w = self.writer.lock().map_err(|_| ClientError::Disconnected)?;
            w.write_all(line.as_bytes())?;
            w.flush()?;
        }
        let rx = self.resp_rx.lock().map_err(|_| ClientError::Disconnected)?;
        rx.recv_timeout(Duration::from_secs(4))
            .map_err(|_| ClientError::Timeout)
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
