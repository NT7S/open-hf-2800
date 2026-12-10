//! Optional KISS-over-TCP (default port `:8100`) TNC server bridging AX.25 / APRS / BPQ32
//! frames over `StreamId::Kiss` (`12`) FEC-only datagrams.
//!
//! Direct Rust port of `modem/open_hf_l2/kiss_tnc.py`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ohf_l2::OpenHFLinkEngine;
use ohf_proto::{GearId, StreamId};

pub const FEND: u8 = 0xC0;
pub const FESC: u8 = 0xDB;
pub const TFEND: u8 = 0xDC;
pub const TFESC: u8 = 0xDD;
pub const KISS_CMD_DATA: u8 = 0x00;
pub const KISS_CMD_RETURN: u8 = 0xFF;
pub const MAX_KISS_FRAME_BYTES: usize = 2048;

pub fn kiss_encode(payload: &[u8], port: u8, cmd: u8) -> Vec<u8> {
    let type_byte = ((port & 0x0F) << 4) | (cmd & 0x0F);
    let mut out = Vec::with_capacity(payload.len() + 8);
    out.push(FEND);
    out.push(type_byte);
    for &b in payload {
        if b == FEND {
            out.push(FESC);
            out.push(TFEND);
        } else if b == FESC {
            out.push(FESC);
            out.push(TFESC);
        } else {
            out.push(b);
        }
    }
    out.push(FEND);
    out
}

pub fn kiss_decode_stream(buf: &mut Vec<u8>) -> Vec<(u8, u8, Vec<u8>)> {
    let mut frames = Vec::new();
    loop {
        let Some(start) = buf.iter().position(|&b| b == FEND) else {
            buf.clear();
            break;
        };
        if start > 0 {
            buf.drain(..start);
        }
        let mut pos = 0usize;
        while pos < buf.len() && buf[pos] == FEND {
            pos += 1;
        }
        if pos >= buf.len() {
            if buf.len() > 1 {
                let drain = buf.len() - 1;
                buf.drain(..drain);
            }
            break;
        }
        let Some(rel_end) = buf[pos..].iter().position(|&b| b == FEND) else {
            if pos > 1 {
                buf.drain(..pos - 1);
            }
            if buf.len() > MAX_KISS_FRAME_BYTES * 2 {
                buf.clear();
            }
            break;
        };
        let end = pos + rel_end;
        let raw: Vec<u8> = buf[pos..end].to_vec();
        buf.drain(..end);

        if raw.is_empty() {
            continue;
        }
        let type_byte = raw[0];
        if type_byte == KISS_CMD_RETURN {
            frames.push((0, KISS_CMD_RETURN, Vec::new()));
            continue;
        }
        let port = (type_byte >> 4) & 0x0F;
        let cmd = type_byte & 0x0F;
        let mut payload = Vec::with_capacity(raw.len());
        let mut i = 1usize;
        while i < raw.len() {
            let b = raw[i];
            if b == FESC && (i + 1) < raw.len() {
                match raw[i + 1] {
                    TFEND => payload.push(FEND),
                    TFESC => payload.push(FESC),
                    other => payload.push(other),
                }
                i += 2;
            } else {
                payload.push(b);
                i += 1;
            }
        }
        if payload.len() <= MAX_KISS_FRAME_BYTES {
            frames.push((port, cmd, payload));
        }
    }
    frames
}

pub struct KissTncServer {
    bound_port: u16,
    running: Arc<AtomicBool>,
    clients: Arc<Mutex<Vec<TcpStream>>>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
}

impl KissTncServer {
    pub fn start(
        engine: Arc<OpenHFLinkEngine>,
        host: &str,
        port: u16,
    ) -> std::io::Result<Self> {
        engine.add_capability("kiss");
        let listener = TcpListener::bind((host, port))?;
        let bound_port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;

        let running = Arc::new(AtomicBool::new(true));
        let clients: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));

        let clients_cb = Arc::clone(&clients);
        engine.update_callbacks(|cbs| {
            let prev = cbs.on_dgram_rx_meta.take();
            cbs.on_dgram_rx_meta = Some(Arc::new(move |meta| {
                if meta.stream_id == StreamId::Kiss as u8 && !meta.payload.is_empty() {
                    Self::broadcast_kiss(&clients_cb, &meta.payload);
                }
                if let Some(ref p) = prev {
                    p(meta);
                }
            }));
        });

        let running_acc = Arc::clone(&running);
        let clients_acc = Arc::clone(&clients);
        let accept_thread = thread::Builder::new()
            .name("ohf-kiss-accept".into())
            .spawn(move || {
                while running_acc.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                            if let Ok(writer) = stream.try_clone() {
                                clients_acc.lock().unwrap().push(writer);
                            }
                            let eng_c = Arc::clone(&engine);
                            let run_c = Arc::clone(&running_acc);
                            let _ = thread::Builder::new()
                                .name("ohf-kiss-client".into())
                                .spawn(move || Self::client_loop(stream, eng_c, run_c));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(50));
                        }
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            bound_port,
            running,
            clients,
            accept_thread: Mutex::new(Some(accept_thread)),
        })
    }

    pub fn bound_port(&self) -> u16 {
        self.bound_port
    }

    fn broadcast_kiss(clients: &Mutex<Vec<TcpStream>>, payload: &[u8]) {
        let frame = kiss_encode(payload, 0, KISS_CMD_DATA);
        let mut guard = clients.lock().unwrap();
        guard.retain_mut(|s| s.write_all(&frame).is_ok());
    }

    fn client_loop(mut stream: TcpStream, engine: Arc<OpenHFLinkEngine>, running: Arc<AtomicBool>) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        while running.load(Ordering::Relaxed) {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    for (_port, cmd, payload) in kiss_decode_stream(&mut buf) {
                        if cmd == KISS_CMD_DATA && !payload.is_empty() {
                            let tx_gear = if engine.is_narrow_only() {
                                GearId::N1
                            } else {
                                engine.current_tx_gear()
                            };
                            let _ = engine.send_datagram(
                                "CQ",
                                &payload,
                                Some(tx_gear),
                                StreamId::Kiss as u8,
                                None,
                                0,
                                false,
                                None,
                                0.0,
                            );
                        }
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
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
        self.clients.lock().unwrap().clear();
        if let Some(h) = self.accept_thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}

impl Drop for KissTncServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kiss_encode_decode_roundtrip_with_escapes_and_port_cmd() {
        let payload = vec![0x00, FEND, 0x41, FESC, TFEND, TFESC, FEND, FESC, 0xFF];
        let wire = kiss_encode(&payload, 3, 2);
        assert_eq!(wire.first().copied(), Some(FEND));
        assert_eq!(wire.last().copied(), Some(FEND));
        // Neither FEND nor raw unescaped FESC may appear unescaped inside the body
        assert!(!wire[1..wire.len() - 1].contains(&FEND));

        let mut buf = wire;
        let frames = kiss_decode_stream(&mut buf);
        assert_eq!(frames, vec![(3, 2, payload)]);
        // Trailing closing FEND remains as potential next-frame delimiter
        assert_eq!(buf, vec![FEND]);
    }

    #[test]
    fn kiss_decode_stream_handles_split_chunks_and_fesc_at_boundaries() {
        let p1 = vec![0x11, FEND, FESC, 0x22];
        let p2 = vec![0x33, FESC, FEND, 0x44];
        let mut wire = Vec::new();
        // Leading noise before first FEND + repeated FENDs
        wire.extend_from_slice(&[0xAA, 0xBB, FEND, FEND]);
        wire.extend_from_slice(&kiss_encode(&p1, 0, KISS_CMD_DATA));
        // KISS_CMD_RETURN (0xFF) frame
        wire.extend_from_slice(&[FEND, KISS_CMD_RETURN, FEND]);
        // Second frame with FESC split across byte-by-byte delivery
        wire.extend_from_slice(&kiss_encode(&p2, 5, 1));
        // Frame with dangling FESC right before closing FEND, plus unknown escape (FESC + 0x55 -> 0x55)
        wire.extend_from_slice(&[FEND, 0x00, FESC, 0x55, FESC, FEND]);

        let mut buf = Vec::new();
        let mut out = Vec::new();
        for &byte in &wire {
            buf.push(byte);
            out.extend(kiss_decode_stream(&mut buf));
        }

        assert_eq!(
            out,
            vec![
                (0, KISS_CMD_DATA, p1),
                (0, KISS_CMD_RETURN, Vec::new()),
                (5, 1, p2),
                (0, KISS_CMD_DATA, vec![0x55, FESC]),
            ]
        );
    }

    #[test]
    fn kiss_decode_stream_drops_oversized_frames_and_bounds_incomplete_buffer() {
        // Exact limit accepted
        let exact = vec![0x42; MAX_KISS_FRAME_BYTES];
        let mut buf = kiss_encode(&exact, 0, KISS_CMD_DATA);
        let frames = kiss_decode_stream(&mut buf);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].2.len(), MAX_KISS_FRAME_BYTES);

        // One byte over limit silently dropped
        let over = vec![0x42; MAX_KISS_FRAME_BYTES + 1];
        let mut buf = kiss_encode(&over, 0, KISS_CMD_DATA);
        assert!(kiss_decode_stream(&mut buf).is_empty());

        // Unterminated flood over 2 * MAX_KISS_FRAME_BYTES clears buffer so later valid frames still decode
        let mut flood = vec![FEND, 0x00];
        flood.resize(MAX_KISS_FRAME_BYTES * 2 + 16, 0x55);
        assert!(kiss_decode_stream(&mut flood).is_empty());
        assert!(flood.is_empty(), "oversized incomplete buffer must be cleared");

        flood.extend_from_slice(&kiss_encode(b"OK", 1, KISS_CMD_DATA));
        assert_eq!(kiss_decode_stream(&mut flood), vec![(1, KISS_CMD_DATA, b"OK".to_vec())]);
    }
}
