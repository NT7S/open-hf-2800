//! Opt-in Closed-Loop RF Spot-ACK Gateway (`ohfd.org` `/api/v1/ack/claim` -> `OHFD30` Schema 7.0 TX).
//!
//! Strictly OFF by default. Requires:
//! - explicit operator opt-in (`--ohfd-ack-gateway` or `ohfd_ack_gateway = true`),
//! - `--directory-url` set (refuses public `ohfd.org` under simulated `--backend udp`),
//! - `OHF_DIRECTORY_TOKEN` env var (8..=128 chars; never logged),
//! - attended operation (refused with `--unattended`),
//! - live/known dial frequency tuned to a canonical OHFD Narrow calling frequency.
//!
//! Safety & regulatory guardrails:
//! - Always identifies with this station's own callsign (`<= 8` base chars, §97.119).
//! - Checks `check_ohfd_tx_allowed` BEFORE claiming an ACK, before audio synthesis, AND again
//!   immediately BEFORE keying (closing synthesis TOCTOU races).
//! - Re-verifies dial band matches `ack.band` right before keying (QSY safety).
//! - Enforces a rolling hourly TX cap (`1..=30`, default `12`) and inter-TX cooldown (`10..=300 s`,
//!   default `30 s`, applied whenever `tx_fn` was invoked including aborts/failures) to protect PA thermals.
//! - Releases leased ACKs cleanly via `/api/v1/ack/complete` if TX is skipped/aborted/failed
//!   (skipping the blocking HTTP complete during daemon shutdown so PTT unkey / teardown never stalls).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ohf_igate::{
    claim_spot_ack, complete_spot_ack, is_public_directory_url, validate_directory_base_url,
    CurlHttpPostTransport, HttpPostTransport,
};
use ohf_phy::{OhfdControlPayload, OhfdFrame, OhfdPayload, OhfdTier};
use ohf_proto::pskreporter::{extract_base_call, is_valid_callsign, normalize_grid};
use ohf_proto::ServerEvent;

use crate::api_srv::{OhfdAbortFn, OhfdTxFn};
use crate::ohfd::{ohfd_payload_to_json, OhfdService};

pub const DEFAULT_ACK_GATEWAY_MAX_PER_HOUR: u32 = 12;
pub const MIN_ACK_GATEWAY_MAX_PER_HOUR: u32 = 1;
pub const MAX_ACK_GATEWAY_MAX_PER_HOUR: u32 = 30;
pub const DEFAULT_ACK_GATEWAY_COOLDOWN_SEC: u64 = 30;
pub const DEFAULT_ACK_GATEWAY_POLL_SEC: u64 = 10;
const CURL_TIMEOUT_SEC: u32 = 12;
const OHFD_MAX_BASE_CALL_CHARS: usize = 8;

/// Callback returning `Some((canonical_band, dial_freq_hz))` iff OHFD RX is enabled AND the rig
/// is currently tuned to a canonical OHFD Narrow calling frequency.
pub type GatewayDialBandFn = Arc<dyn Fn() -> Option<(String, f64)> + Send + Sync>;
/// Callback returning the station's current legal callsign (`engine.local_callsign()`).
pub type GatewayCallsignFn = Arc<dyn Fn() -> String + Send + Sync>;
/// Callback evaluating `engine.check_ohfd_tx_allowed(carrier_hz)`.
pub type GatewayCheckTxFn = Arc<dyn Fn(f64) -> Result<(), String> + Send + Sync>;

pub struct OhfdAckGatewayConfig {
    pub base_url: String,
    pub token: String,
    pub grid: String,
    pub power_dbm: Option<i8>,
    pub max_per_hour: u32,
    pub min_cooldown: Duration,
    pub poll_interval: Duration,
    pub tx_backoff_db: f64,
    pub simulated_udp_block: bool,
}

impl Default for OhfdAckGatewayConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            token: String::new(),
            grid: String::new(),
            power_dbm: None,
            max_per_hour: DEFAULT_ACK_GATEWAY_MAX_PER_HOUR,
            min_cooldown: Duration::from_secs(DEFAULT_ACK_GATEWAY_COOLDOWN_SEC),
            poll_interval: Duration::from_secs(DEFAULT_ACK_GATEWAY_POLL_SEC),
            tx_backoff_db: 0.0,
            simulated_udp_block: false,
        }
    }
}

pub struct OhfdAckGateway {
    stop_flag: Arc<AtomicBool>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    done: Arc<(Mutex<bool>, Condvar)>,
    ohfd_svc: Arc<OhfdService>,
    abort_fn: OhfdAbortFn,
    handle: Mutex<Option<JoinHandle<()>>>,
}

fn valid_ohfd_gateway_call(raw: &str) -> Option<String> {
    let (full, base) = extract_base_call(raw)?;
    if !is_valid_callsign(&base) || base.len() > OHFD_MAX_BASE_CALL_CHARS {
        return None;
    }
    Some(full)
}

impl OhfdAckGateway {
    pub fn start(
        cfg: OhfdAckGatewayConfig,
        callsign_fn: GatewayCallsignFn,
        dial_band_fn: GatewayDialBandFn,
        check_tx_fn: GatewayCheckTxFn,
        ohfd_svc: Arc<OhfdService>,
        tx_fn: OhfdTxFn,
        abort_fn: OhfdAbortFn,
    ) -> Result<Self, String> {
        let ua = format!("open-hf-2800/{}", env!("CARGO_PKG_VERSION"));
        let transport = Box::new(CurlHttpPostTransport::new(&ua, CURL_TIMEOUT_SEC));
        Self::start_with_transport(
            cfg,
            callsign_fn,
            dial_band_fn,
            check_tx_fn,
            ohfd_svc,
            tx_fn,
            abort_fn,
            transport,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_with_transport(
        cfg: OhfdAckGatewayConfig,
        callsign_fn: GatewayCallsignFn,
        dial_band_fn: GatewayDialBandFn,
        check_tx_fn: GatewayCheckTxFn,
        ohfd_svc: Arc<OhfdService>,
        tx_fn: OhfdTxFn,
        abort_fn: OhfdAbortFn,
        mut transport: Box<dyn HttpPostTransport>,
        clamp_timings: bool,
    ) -> Result<Self, String> {
        let base_url = validate_directory_base_url(&cfg.base_url)?;
        if cfg.simulated_udp_block && is_public_directory_url(&base_url) {
            return Err(format!(
                "refusing live Spot-ACK gateway against public '{base_url}' under simulated --backend udp"
            ));
        }
        let token = cfg.token.trim().to_owned();
        if token.len() < 8 || token.len() > 128 {
            return Err(
                "--ohfd-ack-gateway requires OHF_DIRECTORY_TOKEN (8..=128 chars) to authenticate with the directory"
                    .to_owned(),
            );
        }
        let initial_call = callsign_fn();
        if valid_ohfd_gateway_call(&initial_call).is_none() {
            return Err(format!(
                "--ohfd-ack-gateway requires a valid station callsign (<= 8 base chars; got '{}')",
                initial_call
            ));
        }

        let norm_grid = normalize_grid(&cfg.grid);
        let grid_opt = if norm_grid.is_empty() {
            None
        } else {
            Some(norm_grid)
        };
        let max_per_hour = cfg
            .max_per_hour
            .clamp(MIN_ACK_GATEWAY_MAX_PER_HOUR, MAX_ACK_GATEWAY_MAX_PER_HOUR);
        let tx_backoff_db = if cfg.tx_backoff_db.is_finite() {
            cfg.tx_backoff_db.clamp(0.0, 30.0)
        } else {
            0.0
        };
        let poll_interval = if clamp_timings {
            cfg.poll_interval
                .clamp(Duration::from_secs(6), Duration::from_secs(120))
        } else {
            cfg.poll_interval.max(Duration::from_millis(5))
        };
        let min_cooldown = if clamp_timings {
            cfg.min_cooldown
                .clamp(Duration::from_secs(10), Duration::from_secs(300))
        } else {
            cfg.min_cooldown
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let wake = Arc::new((Mutex::new(false), Condvar::new()));
        let wake_bg = Arc::clone(&wake);
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_bg = Arc::clone(&done);
        let svc_bg = Arc::clone(&ohfd_svc);

        let handle = thread::Builder::new()
            .name("ohfd-ack-gw".into())
            .spawn(move || {
                struct DoneGuard(Arc<(Mutex<bool>, Condvar)>);
                impl Drop for DoneGuard {
                    fn drop(&mut self) {
                        let (lock, cv) = &*self.0;
                        let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
                        *finished = true;
                        cv.notify_all();
                    }
                }
                let _done_guard = DoneGuard(done_bg);

                let mut sent_times: VecDeque<Instant> = VecDeque::new();
                let mut last_tx_done: Option<Instant> = None;

                let wait_or_stop = |dur: Duration| -> bool {
                    let (lock, cv) = &*wake_bg;
                    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if *guard || stop_bg.load(Ordering::SeqCst) {
                        return true;
                    }
                    let (guard, _) = cv
                        .wait_timeout(guard, dur)
                        .unwrap_or_else(|e| e.into_inner());
                    *guard || stop_bg.load(Ordering::SeqCst)
                };

                while !stop_bg.load(Ordering::SeqCst) {
                    let now = Instant::now();
                    let hour = Duration::from_secs(3600);
                    while sent_times
                        .front()
                        .is_some_and(|t| now.saturating_duration_since(*t) >= hour)
                    {
                        sent_times.pop_front();
                    }

                    let under_hourly = (sent_times.len() as u32) < max_per_hour;
                    let cooldown_ok = last_tx_done
                        .is_none_or(|t| now.saturating_duration_since(t) >= min_cooldown);

                    if under_hourly && cooldown_ok && !svc_bg.is_tx_running() {
                        if let Some((band, _dial_hz)) = dial_band_fn() {
                            let ohfd_st = svc_bg.status();
                            if ohfd_st.enabled
                                && check_tx_fn(f64::from(ohfd_st.center_hz)).is_ok()
                            {
                                let live_call = callsign_fn();
                                if let Some(gw_call) = valid_ohfd_gateway_call(&live_call) {
                                    match claim_spot_ack(
                                        transport.as_mut(),
                                        &base_url,
                                        &gw_call,
                                        &token,
                                        &band,
                                    ) {
                                        Ok(Some(ack)) => {
                                            let (outcome, detail, tx_invoked) =
                                                transmit_claimed_ack(
                                                    &ack,
                                                    &gw_call,
                                                    grid_opt.as_deref(),
                                                    cfg.power_dbm,
                                                    tx_backoff_db,
                                                    &dial_band_fn,
                                                    &check_tx_fn,
                                                    &svc_bg,
                                                    &tx_fn,
                                                    &stop_bg,
                                                );
                                            if tx_invoked {
                                                // Enforce PA thermal cooldown after ANY RF key-up
                                                // attempt (including aborted or failed TX) (M4).
                                                last_tx_done = Some(Instant::now());
                                            }
                                            if outcome == "sent" {
                                                sent_times.push_back(Instant::now());
                                            }
                                            // Do not stall clean daemon shutdown behind a 12 s HTTP
                                            // call; the server-side 60 s lease expires automatically (H4).
                                            if !stop_bg.load(Ordering::SeqCst) {
                                                if let Err(e) = complete_spot_ack(
                                                    transport.as_mut(),
                                                    &base_url,
                                                    &gw_call,
                                                    &token,
                                                    ack.id,
                                                    outcome,
                                                    detail.as_deref(),
                                                ) {
                                                    eprintln!(
                                                        "[ohfd-ack-gw] complete_spot_ack(id={}, outcome={}) failed: {e}",
                                                        ack.id, outcome
                                                    );
                                                }
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(e) => {
                                            eprintln!("[ohfd-ack-gw] claim failed: {e}");
                                        }
                                    }
                                }
                            }
                        }
                    }

                    if wait_or_stop(poll_interval) {
                        break;
                    }
                }
            })
            .map_err(|e| format!("failed to spawn ohfd-ack-gw thread: {e}"))?;

        Ok(Self {
            stop_flag,
            wake,
            done,
            ohfd_svc,
            abort_fn,
            handle: Mutex::new(Some(handle)),
        })
    }

    /// Non-blocking stop signal: aborts any in-progress ACK transmission immediately and wakes the
    /// worker thread without blocking `engine.stop()` / PTT teardown (H4).
    pub fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if self.ohfd_svc.request_tx_abort() {
            (self.abort_fn)();
        }
        let (lock, cv) = &*self.wake;
        if let Ok(mut g) = lock.lock() {
            *g = true;
            cv.notify_all();
        }
    }

    /// Signal stop and wait up to `timeout` for the worker thread to exit cleanly.
    /// If an HTTP `curl` call is still stalled past `timeout`, detaches instead of stalling shutdown.
    pub fn stop_with_timeout(&self, timeout: Duration) {
        self.signal_stop();
        let (lock, cv) = &*self.done;
        let finished = {
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = Instant::now() + timeout;
            while !*g {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let (ng, res) = cv.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner());
                g = ng;
                if res.timed_out() {
                    break;
                }
            }
            *g
        };
        if finished {
            if let Ok(mut slot) = self.handle.lock() {
                if let Some(h) = slot.take() {
                    let _ = h.join();
                }
            }
        }
    }

    #[cfg(test)]
    pub fn stop(&self) {
        self.stop_with_timeout(Duration::from_secs(5));
    }
}

impl Drop for OhfdAckGateway {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn transmit_claimed_ack(
    ack: &ohf_igate::SpotAckItem,
    gw_call_full: &str,
    grid: Option<&str>,
    power_dbm: Option<i8>,
    tx_backoff_db: f64,
    dial_band_fn: &GatewayDialBandFn,
    check_tx_fn: &GatewayCheckTxFn,
    svc: &Arc<OhfdService>,
    tx_fn: &OhfdTxFn,
    stop_flag: &AtomicBool,
) -> (&'static str, Option<String>, bool) {
    if stop_flag.load(Ordering::SeqCst) {
        return ("skipped", Some("gateway shutting down".to_owned()), false);
    }
    // Re-verify dial band right before preparing symbols in case the rig QSY'd during the HTTP claim.
    let Some((live_band, live_dial_hz)) = dial_band_fn() else {
        return ("skipped", Some("dial left canonical OHFD frequency".to_owned()), false);
    };
    if live_band != ack.band {
        return (
            "skipped",
            Some(format!("dial QSY'd from {} to {}", ack.band, live_band)),
            false,
        );
    }

    // Parse own callsign + optional SSID (never spoofed; §97.119 station ID).
    let (base_call, ssid) = match gw_call_full.rsplit_once('-') {
        Some((b, s)) if s.parse::<u8>().is_ok_and(|n| n <= 15) => {
            (b.to_owned(), s.parse::<u8>().unwrap_or(0))
        }
        _ => (gw_call_full.to_owned(), 0),
    };
    let seq = svc.next_tx_seq();
    let frame = OhfdFrame {
        callsign: base_call,
        ssid,
        grid: grid.map(ToOwned::to_owned),
        power_dbm,
        seq,
        payload: OhfdPayload::Control(OhfdControlPayload::PageAck {
            target_call: ack.target_call.clone(),
            reason: ack.reason,
        }),
    };
    let tier = OhfdTier::Ohfd30;
    let (syms, tone0_hz, dur_sec) = match svc.prepare_tx_symbols_for_service(&frame, tier, None) {
        Ok(t) => t,
        Err(e) => {
            svc.record_error(format!("ACK gateway encode failed: {e}"));
            return ("failed", Some(e), false);
        }
    };

    let carrier_center_hz = tone0_hz + 0.5 * tier.bandwidth_hz();
    if let Err(e) = check_tx_fn(carrier_center_hz) {
        return ("skipped", Some(e), false);
    }

    let Some(abort_flag) = svc.try_begin_tx() else {
        return ("skipped", Some("another OHFD TX became active".to_owned()), false);
    };

    let tx_id = svc.next_tx_id();
    let start_utc = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let started_at = Instant::now();
    let rf_freq_hz = Some(live_dial_hz + tone0_hz);
    let full_callsign = frame.full_callsign();
    let (schema_ev, payload_ev) = ohfd_payload_to_json(&frame.payload);

    struct SlotGuard<'a> {
        svc: &'a OhfdService,
        tx_id: u64,
        start_utc: String,
        started_at: Instant,
        tier: String,
        full_callsign: String,
        grid: Option<String>,
        power_dbm: Option<i8>,
        tx_backoff_db: f32,
        seq: u8,
        schema: u8,
        payload: serde_json::Value,
        tone0_hz: f32,
        dial_freq_hz: Option<f64>,
        rf_freq_hz: Option<f64>,
        sending_emitted: bool,
        terminal_emitted: bool,
    }
    impl SlotGuard<'_> {
        fn emit(&mut self, phase: &str, completed_utc: Option<String>, dur_s: f32, reason: Option<String>) {
            if phase == "sending" {
                self.sending_emitted = true;
            } else {
                self.terminal_emitted = true;
            }
            self.svc.emit_event(ServerEvent::OhfdTx {
                tx_id: self.tx_id,
                phase: phase.to_owned(),
                ts_utc: self.start_utc.clone(),
                completed_utc,
                tier: self.tier.clone(),
                full_callsign: self.full_callsign.clone(),
                grid: self.grid.clone(),
                power_dbm: self.power_dbm,
                tx_backoff_db: self.tx_backoff_db,
                seq: self.seq,
                schema: self.schema,
                payload: self.payload.clone(),
                tone0_hz: self.tone0_hz,
                dial_freq_hz: self.dial_freq_hz,
                rf_freq_hz: self.rf_freq_hz,
                duration_sec: dur_s,
                reason,
            });
        }
    }
    impl Drop for SlotGuard<'_> {
        fn drop(&mut self) {
            if self.sending_emitted && !self.terminal_emitted {
                let now_utc = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
                self.emit(
                    "failed",
                    Some(now_utc),
                    self.started_at.elapsed().as_secs_f32(),
                    Some("OHFD ACK TX terminated unexpectedly".to_owned()),
                );
            }
            self.svc.finish_tx();
        }
    }

    let mut guard = SlotGuard {
        svc,
        tx_id,
        start_utc,
        started_at,
        tier: tier.mode_name().to_owned(),
        full_callsign,
        grid: frame.grid.clone(),
        power_dbm,
        tx_backoff_db: tx_backoff_db as f32,
        seq,
        schema: schema_ev,
        payload: payload_ev,
        tone0_hz: tone0_hz as f32,
        dial_freq_hz: Some(live_dial_hz),
        rf_freq_hz,
        sending_emitted: false,
        terminal_emitted: false,
    };

    // Synthesize audio BEFORE emitting "sending" or keying, then re-verify dial band and
    // `check_tx_fn` immediately before keying to eliminate the synthesis TOCTOU window (M4).
    let audio = OhfdService::synthesize_tx_audio(&syms, tier, tone0_hz, tx_backoff_db);
    if abort_flag.load(Ordering::SeqCst) || stop_flag.load(Ordering::SeqCst) {
        return ("skipped", Some("aborted before keying".to_owned()), false);
    }
    match dial_band_fn() {
        Some((band_now, _)) if band_now == ack.band => {}
        Some((band_now, _)) => {
            return (
                "skipped",
                Some(format!("dial QSY'd from {} to {} during synthesis", ack.band, band_now)),
                false,
            );
        }
        None => {
            return (
                "skipped",
                Some("dial left canonical OHFD frequency during synthesis".to_owned()),
                false,
            );
        }
    }
    if let Err(e) = check_tx_fn(carrier_center_hz) {
        return ("skipped", Some(e), false);
    }

    guard.emit("sending", None, dur_sec as f32, None);

    let ok = tx_fn(&audio, &abort_flag);
    let now_utc = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let elapsed = started_at.elapsed().as_secs_f32();

    if ok {
        svc.record_tx();
        guard.emit("sent", Some(now_utc), elapsed, None);
        println!(
            "[ohfd-ack-gw] Sent OHFD30 {} ACK for {} on {} ({:.1} Hz, ref={})",
            ack.reason_label,
            ack.target_call,
            ack.band,
            tone0_hz,
            ack.reference.as_deref().unwrap_or("-")
        );
        ("sent", Some(format!("tx_id={tx_id} tone0={tone0_hz:.1}Hz")), true)
    } else if abort_flag.load(Ordering::SeqCst) || stop_flag.load(Ordering::SeqCst) {
        svc.record_error("OHFD ACK TX aborted".to_owned());
        guard.emit("aborted", Some(now_utc), elapsed, Some("Aborted".to_owned()));
        ("failed", Some("aborted".to_owned()), true)
    } else {
        svc.record_error("OHFD ACK TX failed (rig busy or held)".to_owned());
        guard.emit(
            "failed",
            Some(now_utc),
            elapsed,
            Some("Rig busy, held, or no TX backend".to_owned()),
        );
        ("failed", Some("rig busy, held, or no TX backend".to_owned()), true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_phy::{decode_ohfd_baseband, OhfdRxConfig, OhfdStreamingDecimator};
    use serde_json::{json, Value};
    use std::sync::mpsc;

    fn make_test_svc(events_tx: mpsc::Sender<ServerEvent>) -> Arc<OhfdService> {
        let dir = std::env::temp_dir().join(format!(
            "ohf_ack_gw_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        Arc::new(
            OhfdService::start(
                true,
                2600.0,
                false,
                dir,
                "K7GW".to_owned(),
                "CN85kc".to_owned(),
                Arc::new(|| Some(14_085_000.0)),
                Arc::new(move |ev| {
                    let _ = events_tx.send(ev);
                }),
                None,
            )
            .unwrap(),
        )
    }

    #[test]
    fn ack_gateway_refuses_missing_token_invalid_call_overlong_call_and_public_udp() {
        let (ev_tx, _ev_rx) = mpsc::channel();
        let svc = make_test_svc(ev_tx);
        struct NoopTransport;
        impl HttpPostTransport for NoopTransport {
            fn post_json(&mut self, _u: &str, _b: &str) -> Result<(), String> {
                Ok(())
            }
        }
        let mk_gw = |cfg: OhfdAckGatewayConfig, call: &str| {
            let c = call.to_owned();
            OhfdAckGateway::start_with_transport(
                cfg,
                Arc::new(move || c.clone()),
                Arc::new(|| Some(("20m".to_owned(), 14_085_000.0))),
                Arc::new(|_| Ok(())),
                Arc::clone(&svc),
                Arc::new(|_, _| true),
                Arc::new(|| {}),
                Box::new(NoopTransport),
                false,
            )
        };

        assert!(mk_gw(
            OhfdAckGatewayConfig {
                base_url: "https://ohfd.org".into(),
                token: "short".into(),
                ..OhfdAckGatewayConfig::default()
            },
            "K7GW"
        )
        .is_err());

        assert!(mk_gw(
            OhfdAckGatewayConfig {
                base_url: "https://ohfd.org".into(),
                token: "valid-secret-token-1234".into(),
                simulated_udp_block: true,
                ..OhfdAckGatewayConfig::default()
            },
            "K7GW"
        )
        .is_err());

        for bad_call in ["N0CALL", "VE7/K7TEST"] {
            assert!(
                mk_gw(
                    OhfdAckGatewayConfig {
                        base_url: "http://127.0.0.1:8787".into(),
                        token: "valid-secret-token-1234".into(),
                        ..OhfdAckGatewayConfig::default()
                    },
                    bad_call
                )
                .is_err(),
                "must reject invalid/overlong gateway callsign {bad_call}"
            );
        }

        svc.close();
    }

    #[test]
    fn ack_gateway_claims_synthesizes_decodable_schema70_spot_ok_and_completes() {
        let (ev_tx, ev_rx) = mpsc::channel();
        let svc = make_test_svc(ev_tx);
        let (req_tx, req_rx) = mpsc::channel::<(String, Value)>();
        let (audio_tx, audio_rx) = mpsc::channel::<Vec<f64>>();

        struct ScriptedTransport {
            req_tx: mpsc::Sender<(String, Value)>,
            served_once: bool,
        }
        impl HttpPostTransport for ScriptedTransport {
            fn post_json(&mut self, url: &str, body_json: &str) -> Result<(), String> {
                let v: Value = serde_json::from_str(body_json).unwrap();
                let _ = self.req_tx.send((url.to_owned(), v));
                Ok(())
            }
            fn post_json_response(&mut self, url: &str, body_json: &str) -> Result<String, String> {
                let v: Value = serde_json::from_str(body_json).unwrap();
                let _ = self.req_tx.send((url.to_owned(), v));
                if url.ends_with("/api/v1/ack/claim") && !self.served_once {
                    self.served_once = true;
                    return Ok(json!({
                        "ok": true,
                        "ack": {
                            "id": 99,
                            "target_call": "NT7S",
                            "reason": 4,
                            "reason_label": "SPOT_OK",
                            "band": "20m",
                            "reference": "K-TEST",
                            "expires_ts": 9_999_999_999u64,
                            "lease_until_ts": 9_999_999_900u64
                        }
                    })
                    .to_string());
                }
                Ok(json!({ "ok": true, "ack": null }).to_string())
            }
        }

        let gw = OhfdAckGateway::start_with_transport(
            OhfdAckGatewayConfig {
                base_url: "http://127.0.0.1:8787".into(),
                token: "valid-secret-token-1234".into(),
                grid: "CN85kc".into(),
                power_dbm: Some(37),
                max_per_hour: 12,
                min_cooldown: Duration::from_millis(10),
                poll_interval: Duration::from_millis(15),
                tx_backoff_db: 0.0,
                simulated_udp_block: false,
            },
            Arc::new(|| "K7GW".to_owned()),
            Arc::new(|| Some(("20m".to_owned(), 14_085_000.0))),
            Arc::new(|_| Ok(())),
            Arc::clone(&svc),
            Arc::new(move |audio: &[f64], _abort: &AtomicBool| {
                let _ = audio_tx.send(audio.to_vec());
                true
            }),
            Arc::new(|| {}),
            Box::new(ScriptedTransport {
                req_tx,
                served_once: false,
            }),
            false,
        )
        .unwrap();

        let captured_audio = audio_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("gateway must transmit claimed ACK audio");

        // Wait for /api/v1/ack/complete
        let mut saw_claim = false;
        let mut saw_complete_sent = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !(saw_claim && saw_complete_sent) {
            if let Ok((url, body)) = req_rx.recv_timeout(Duration::from_millis(50)) {
                if url.ends_with("/api/v1/ack/claim") {
                    assert_eq!(body["callsign"], json!("K7GW"));
                    assert_eq!(body["band"], json!("20m"));
                    saw_claim = true;
                } else if url.ends_with("/api/v1/ack/complete") {
                    assert_eq!(body["ack_id"], json!(99));
                    assert_eq!(body["outcome"], json!("sent"));
                    saw_complete_sent = true;
                }
            }
        }
        gw.stop();
        assert!(saw_claim && saw_complete_sent);

        // Verify sending + sent ServerEvent::OhfdTx lifecycle events were emitted
        let mut phases = Vec::new();
        while let Ok(ev) = ev_rx.try_recv() {
            if let ServerEvent::OhfdTx { phase, schema, .. } = ev {
                assert_eq!(schema, 7);
                phases.push(phase);
            }
        }
        assert_eq!(phases, vec!["sending".to_owned(), "sent".to_owned()]);

        // Closed-loop RF verification: decimate & decode the exact transmitted 48 kHz audio
        // through ohf-phy to prove it is a real decodable Schema 7.0 SPOT_OK for NT7S from K7GW!
        let mut dec = OhfdStreamingDecimator::new(2600.0);
        let mut bb = Vec::new();
        bb.extend(dec.push_chunk(&vec![0.0; 48_000]));
        bb.extend(dec.push_chunk(&captured_audio));
        bb.extend(dec.push_chunk(&vec![0.0; 48_000]));
        let hits = decode_ohfd_baseband(
            &bb,
            &OhfdRxConfig {
                tiers: vec![OhfdTier::Ohfd30],
                ..OhfdRxConfig::default()
            },
        );
        assert_eq!(hits.len(), 1, "transmitted ACK audio must decode cleanly");
        assert_eq!(hits[0].frame.callsign, "K7GW");
        assert_eq!(
            hits[0].frame.payload,
            OhfdPayload::Control(OhfdControlPayload::PageAck {
                target_call: "NT7S".to_owned(),
                reason: 4,
            })
        );
        svc.close();
    }

    #[test]
    fn ack_gateway_never_polls_when_tx_blocked_or_off_canonical_freq_and_releases_on_qsy() {
        let (ev_tx, _ev_rx) = mpsc::channel();
        let svc = make_test_svc(ev_tx);
        let (req_tx, req_rx) = mpsc::channel::<(String, Value)>();
        let tx_allowed = Arc::new(AtomicBool::new(false));
        let dial_band = Arc::new(Mutex::new(Some(("20m".to_owned(), 14_085_000.0))));

        struct QsyTransport {
            req_tx: mpsc::Sender<(String, Value)>,
            dial_band: Arc<Mutex<Option<(String, f64)>>>,
            claimed_once: bool,
        }
        impl HttpPostTransport for QsyTransport {
            fn post_json(&mut self, url: &str, body_json: &str) -> Result<(), String> {
                let v: Value = serde_json::from_str(body_json).unwrap();
                let _ = self.req_tx.send((url.to_owned(), v));
                Ok(())
            }
            fn post_json_response(&mut self, url: &str, body_json: &str) -> Result<String, String> {
                let v: Value = serde_json::from_str(body_json).unwrap();
                let _ = self.req_tx.send((url.to_owned(), v));
                if url.ends_with("/api/v1/ack/claim") && !self.claimed_once {
                    self.claimed_once = true;
                    // Simulate operator QSYing to 40m right while HTTP claim was in flight!
                    *self.dial_band.lock().unwrap() = Some(("40m".to_owned(), 7_044_000.0));
                    return Ok(json!({
                        "ok": true,
                        "ack": {
                            "id": 101,
                            "target_call": "NT7S",
                            "reason": 4,
                            "reason_label": "SPOT_OK",
                            "band": "20m"
                        }
                    })
                    .to_string());
                }
                Ok(json!({ "ok": true, "ack": null }).to_string())
            }
        }

        let tx_called = Arc::new(AtomicBool::new(false));
        let tx_called_bg = Arc::clone(&tx_called);
        let tx_allowed_bg = Arc::clone(&tx_allowed);
        let dial_bg = Arc::clone(&dial_band);

        let gw = OhfdAckGateway::start_with_transport(
            OhfdAckGatewayConfig {
                base_url: "http://127.0.0.1:8787".into(),
                token: "valid-secret-token-1234".into(),
                min_cooldown: Duration::from_millis(5),
                poll_interval: Duration::from_millis(15),
                ..OhfdAckGatewayConfig::default()
            },
            Arc::new(|| "K7GW".to_owned()),
            Arc::new(move || dial_bg.lock().unwrap().clone()),
            Arc::new(move |_| {
                if tx_allowed_bg.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err("TX Hold is active".to_owned())
                }
            }),
            Arc::clone(&svc),
            Arc::new(move |_, _| {
                tx_called_bg.store(true, Ordering::SeqCst);
                true
            }),
            Arc::new(|| {}),
            Box::new(QsyTransport {
                req_tx,
                dial_band: Arc::clone(&dial_band),
                claimed_once: false,
            }),
            false,
        )
        .unwrap();

        // While TX Hold is active, gateway must NOT poll /api/v1/ack/claim at all
        assert!(
            req_rx.recv_timeout(Duration::from_millis(80)).is_err(),
            "must not poll directory while check_ohfd_tx_allowed refuses"
        );

        // Release TX Hold -> claims ACK on 20m, sees dial QSY'd to 40m -> refuses to key & calls complete(skipped)
        tx_allowed.store(true, Ordering::SeqCst);
        let mut saw_skipped = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !saw_skipped {
            if let Ok((url, body)) = req_rx.recv_timeout(Duration::from_millis(50)) {
                if url.ends_with("/api/v1/ack/complete") {
                    assert_eq!(body["ack_id"], json!(101));
                    assert_eq!(body["outcome"], json!("skipped"));
                    saw_skipped = true;
                }
            }
        }
        gw.stop();
        assert!(saw_skipped, "must release claimed ACK with outcome=skipped on QSY");
        assert!(!tx_called.load(Ordering::SeqCst), "must never key radio after QSY mismatch");
        svc.close();
    }

    #[test]
    fn ack_gateway_stop_with_timeout_does_not_block_on_stalled_transport() {
        let (ev_tx, _ev_rx) = mpsc::channel();
        let svc = make_test_svc(ev_tx);
        struct SlowTransport;
        impl HttpPostTransport for SlowTransport {
            fn post_json(&mut self, _u: &str, _b: &str) -> Result<(), String> {
                thread::sleep(Duration::from_secs(5));
                Ok(())
            }
            fn post_json_response(&mut self, _u: &str, _b: &str) -> Result<String, String> {
                thread::sleep(Duration::from_secs(5));
                Ok(json!({ "ok": true, "ack": null }).to_string())
            }
        }

        let gw = OhfdAckGateway::start_with_transport(
            OhfdAckGatewayConfig {
                base_url: "http://127.0.0.1:8787".into(),
                token: "valid-secret-token-1234".into(),
                poll_interval: Duration::from_millis(10),
                ..OhfdAckGatewayConfig::default()
            },
            Arc::new(|| "K7GW".to_owned()),
            Arc::new(|| Some(("20m".to_owned(), 14_085_000.0))),
            Arc::new(|_| Ok(())),
            Arc::clone(&svc),
            Arc::new(|_, _| true),
            Arc::new(|| {}),
            Box::new(SlowTransport),
            false,
        )
        .unwrap();

        thread::sleep(Duration::from_millis(40));
        let t0 = Instant::now();
        gw.stop_with_timeout(Duration::from_millis(150));
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "stop_with_timeout must bound shutdown wait even when HTTP transport stalls"
        );
        svc.close();
    }
}
