"""Half-duplex Layer 2 ARQ / IR-HARQ / ACM / Multiplexed Stream Engine for open-hf-2800 Phase 3.

Implements the complete Layer 2 Link Convergence Layer specified in docs/06-upper-layers-and-networking.md:
  - 1-RTT session setup (`CONNECT` <-> `CONN_ACK`) & graceful `DISCONNECT` with EOT § 97.119 ID
  - Type-II IR-HARQ (`RV0 -> RV1 (50% parity) -> RV2 (50% parity) -> RV3 (Chase)`)
  - Closed-loop ACM (`G0..G7`) driven by peer SNR/EVM telemetry & HARQ repair rate
  - Multiplexed cleartext reliable streams with strict priority (`URGENT` interactive chat preempts bulk files!)
  - Resumable byte offsets (`STREAM_RESUME`) + optional per-stream open `zstd`/`zlib` compression
  - Best-effort FEC-only datagrams (`DGRAM`: CQ, beacons, telemetry, zero ARQ turnaround)
  - Mandatory central 47 CFR § 97.119 Station ID enforcement (periodic <= 540 s + EOT)
  - Live `LINK_STATUS` telemetry push to upper-layer clients
"""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import datetime, timezone
import random
import threading
import time
from typing import Any, Callable
import numpy as np

from open_hf_bench.audio_io import USB_CARRIER_HZ
from open_hf_bench.framing import BeaconCaps, BeaconInfo

from .acm import ACMController, GEAR_LADDER, recommend_narrow_gear_for_snr
from .callsign import CallsignAddress, StationIDTracker
from .cbor_codec import COMP_NONE, cbor_loads, compress_payload, decompress_payload, has_zstd, supported_comp_names
from .frames import FrameType, L2Frame, StreamID, make_flags, pack_l2_frame, unpack_l2_frame
from .phy_bridge import HARQPhyModem, HARQRxResult
from .rig_io import BaseRigBackend, RxBurstPacket
from .telemetry import FieldTrialLogger


@dataclass
class PendingDatagram:
    """Queued connectionless FEC-only datagram with optional Chase RV, slot carrier, and LBT backoff."""

    frame: L2Frame
    gear_id: str
    rv: int = 0
    carrier_hz: float = USB_CARRIER_HZ
    ready_at: float = 0.0


@dataclass
class PendingBeacon:
    """Queued L1 Header-Only Micro-Beacon."""

    grid: str
    pwr_dbm: int = 37
    caps: int = 0
    seq_num: int = 0
    narrow_mode: bool = True
    carrier_hz: float = USB_CARRIER_HZ


@dataclass
class HeardStation:
    """Passive link/propagation cache entry updated on every decoded burst."""

    callsign: str
    last_seen_utc: str
    last_seen_mono: float
    snr_db: float
    evm_db: float
    cfo_hz: float
    carrier_hz: float
    rf_freq_hz: float | None
    gear_id: str
    rec_wide_gear: str
    rec_narrow_gear: str
    delay_spread_ms: float = 0.0
    doppler_coherence: float = 0.0
    grid: str = ""
    pwr_dbm: int | None = None
    caps: int = 0
    last_ftype: str = ""
    last_dst: str = ""
    rx_count: int = 1

    def to_dict(self) -> dict[str, Any]:
        return {
            "callsign": self.callsign,
            "last_seen_utc": self.last_seen_utc,
            "age_sec": round(max(0.0, time.monotonic() - self.last_seen_mono), 1),
            "snr_db": round(self.snr_db, 2),
            "evm_db": round(self.evm_db, 2),
            "cfo_hz": round(self.cfo_hz, 2),
            "carrier_hz": round(self.carrier_hz, 1),
            "rf_freq_hz": round(self.rf_freq_hz, 1) if self.rf_freq_hz is not None else None,
            "gear": self.gear_id,
            "rec_wide_gear": self.rec_wide_gear,
            "rec_narrow_gear": self.rec_narrow_gear,
            "delay_spread_ms": round(self.delay_spread_ms, 3),
            "coherence": round(self.doppler_coherence, 3),
            "grid": self.grid,
            "pwr_dbm": self.pwr_dbm,
            "caps": self.caps,
            "last_ftype": self.last_ftype,
            "last_dst": self.last_dst,
            "rx_count": self.rx_count,
        }


@dataclass
class PendingStreamChunk:
    """One stream segment queued or in-flight waiting for ARQ/HARQ ACK."""

    stream_id: int
    offset: int
    raw_len: int
    wire_bytes: bytes
    comp_alg: int
    urgent: bool = False
    fin: bool = False


@dataclass
class InFlightFrame:
    """Active stop-and-wait ARQ frame supporting RV0..RV3 IR-HARQ repair bursts."""

    seq: int
    frame: L2Frame
    wire_bytes: bytes
    gear_id: str
    rv: int = 0
    attempts: int = 0
    last_tx_time: float = 0.0
    raw_payload_len: int = 0
    nack_ready: bool = False


@dataclass
class StreamState:
    """Per-stream resumable byte-offset state."""

    stream_id: int
    name: str = ""
    compressible: bool = True
    urgent: bool = False
    tx_offset: int = 0
    tx_acked_offset: int = 0
    rx_offset: int = 0
    rx_closed: bool = False
    tx_closed: bool = False
    tx_buf: bytearray = field(default_factory=bytearray)
    # Out-of-order RX buffer (offset -> raw_bytes)
    rx_ooo: dict[int, bytes] = field(default_factory=dict)


class OpenHFLinkEngine:
    """Full Layer 2 half-duplex HF link engine binding HARQPhyModem + RigBackend + Upper-Layer API."""

    def __init__(
        self,
        callsign: str,
        backend: BaseRigBackend,
        initial_gear: str = "G2",
        min_gear: str = "G0",
        max_gear: str = "G7",
        control_gear: str = "G1",
        ack_timeout_sec: float = 4.0,
        max_harq_attempts: int = 5,
        max_link_timeouts: int = 3,
        id_interval_sec: float = 540.0,
        phy: HARQPhyModem | None = None,
        logger: FieldTrialLogger | None = None,
        capabilities: list[str] | None = None,
        narrow_only: bool = False,
        monitor_dgrams: bool = False,
        auto_ack_anycast_dgrams: bool = False,
        dgram_dedup_ttl_sec: float = 120.0,
    ) -> None:
        self.local_addr = CallsignAddress.parse(callsign)
        self.backend = backend
        self.phy = phy or HARQPhyModem()
        self.logger = logger
        self.capabilities: list[str] = list(capabilities) if capabilities is not None else ["chat", "file", "qso"]
        self.peer_capabilities: list[str] = []
        self.narrow_only = bool(narrow_only)
        self.acm = ACMController(
            initial_gear=initial_gear,
            min_gear=min_gear,
            max_gear=max_gear,
            narrow_only=self.narrow_only,
        )
        self.control_gear = "N1" if (self.narrow_only and control_gear not in ("G0", "N1", "N2", "N3")) else control_gear
        self.ack_timeout_sec = float(ack_timeout_sec)
        self.max_harq_attempts = int(max_harq_attempts)
        self.max_link_timeouts = max(1, int(max_link_timeouts))
        self.id_tracker = StationIDTracker(self.local_addr.format(), max_interval_sec=id_interval_sec)
        self.monitor_dgrams = bool(monitor_dgrams)
        self.auto_ack_anycast_dgrams = bool(auto_ack_anycast_dgrams)
        self.dgram_dedup_ttl_sec = float(dgram_dedup_ttl_sec)

        self._lock = threading.RLock()
        self.state: str = "IDLE"  # IDLE, CONNECTING, CONNECTED, DISCONNECTING
        self.peer_addr: CallsignAddress | None = None
        self.connect_originator: str = ""  # 'local' or 'remote'
        self.accept_inbound_connects: bool = True
        self.peer_supports_zstd: bool = False  # Negotiated in CONNECT / CONN_ACK for Python 3.10-3.14 interop
        self._next_seq: int = 1
        self._beacon_seq: int = 0
        self._in_flight: InFlightFrame | None = None
        self._consecutive_link_timeouts: int = 0
        self._streams: dict[int, StreamState] = {}
        self._rx_delivered_seqs: set[int] = set()
        self._pending_control_tx: list[tuple[L2Frame, str, float]] = []
        self._pending_dgrams_tx: list[PendingDatagram] = []
        self._pending_beacons_tx: list[PendingBeacon] = []
        self._recent_ack_req_dgrams: dict[int, float] = {}  # seq -> tx_mono
        self._rx_dgram_dedup: dict[tuple[str, int], float] = {}  # (src, seq) -> rx_mono
        self._heard: dict[str, HeardStation] = {}

        # Optional periodic LBT-gated micro-beacon configuration
        self._beacon_cfg: dict[str, Any] = {
            "enabled": False,
            "grid": "",
            "pwr_dbm": 37,
            "caps": int(BeaconCaps.NONE),
            "interval_sec": 0.0,
            "narrow_mode": True,
            "carrier_hz": USB_CARRIER_HZ,
            "next_tx_mono": 0.0,
        }

        # Telemetry counters
        self.last_rx_snr_db: float | None = None
        self.last_rx_evm_db: float | None = None
        self.last_rx_cfo_hz: float = 0.0
        self.last_hum_freq_hz: float = 0.0
        self.last_delay_spread_ms: float = 0.0
        self.last_doppler_coherence: float = 0.0
        self.frames_tx: int = 0
        self.frames_rx: int = 0
        self.harq_repairs_tx: int = 0
        self.harq_repairs_rx: int = 0
        self.bytes_tx_app: int = 0
        self.bytes_rx_app: int = 0
        self.bytes_tx_wire: int = 0

        # Upper-layer event callbacks
        self.on_stream_data: Callable[[int, int, bytes, bool], None] | None = None
        self.on_dgram_rx: Callable[[CallsignAddress, int, bytes, float], None] | None = None
        self.on_dgram_rx_meta: Callable[[dict[str, Any]], None] | None = None
        self.on_dgram_ack: Callable[[dict[str, Any]], None] | None = None
        self.on_beacon_rx: Callable[[dict[str, Any]], None] | None = None
        self.on_spot_rx: Callable[[dict[str, Any]], None] | None = None
        self.on_state_change: Callable[[str, str | None], None] | None = None
        self.on_status_update: Callable[[dict[str, Any]], None] | None = None
        self.on_stream_resume_req: Callable[[int, int], None] | None = None
        self.on_ptt_change: Callable[[bool], None] | None = None
        self.on_trace: Callable[[str], None] | None = None

        self._running = False
        self._thread: threading.Thread | None = None

    # ------------------------------------------------------------------
    # Lifecycle
    # ------------------------------------------------------------------

    def start(self) -> None:
        if self._running:
            return
        self._running = True
        self._thread = threading.Thread(target=self._run_loop, name=f"ohf-l2-{self.local_addr.format()}", daemon=True)
        self._thread.start()

    def stop(self) -> None:
        self._running = False
        if self._thread is not None:
            self._thread.join(timeout=2.0)
            self._thread = None

    # ------------------------------------------------------------------
    # Upper-Layer Primitives (L2 Link API surface)
    # ------------------------------------------------------------------

    def connect(self, peer_callsign: str, initial_gear: str | None = None) -> None:
        with self._lock:
            self.peer_addr = CallsignAddress.parse(peer_callsign)
            self.connect_originator = "local"
            self.state = "CONNECTING"
            self._rx_delivered_seqs.clear()
            self._in_flight = None
            self._consecutive_link_timeouts = 0
            if initial_gear:
                self.acm = ACMController(
                    initial_gear=initial_gear,
                    min_gear=self.acm.ladder[self.acm.min_idx].gear_id,
                    max_gear=self.acm.ladder[self.acm.max_idx].gear_id,
                    narrow_only=self.narrow_only,
                )
            seq = self._alloc_seq()
            frame = L2Frame(
                ftype=FrameType.CONNECT,
                src=self.local_addr,
                dst=self.peer_addr,
                seq=seq,
                flags=make_flags(eot_id=True),
                meta={
                    "gear": self.acm.current_gear.gear_id,
                    "proto": "ohf2800-l2-v3",
                    "comp": supported_comp_names(),
                    "caps": list(self.capabilities),
                },
            )
            self._set_in_flight(frame, gear_id=self.control_gear)
            self._emit_state()

    def abort(self) -> None:
        """Immediately abort any active link/TX queue and return to IDLE (used by TNC ABORT)."""
        with self._lock:
            self._in_flight = None
            self._pending_control_tx.clear()
            for st in self._streams.values():
                st.tx_buf.clear()
            self.state = "IDLE"
            self.peer_addr = None
            self.connect_originator = ""
            self._emit_state()

    def set_narrow_only(self, enabled: bool) -> None:
        """Switch ACM between 500 Hz Narrowband ladder (G0, N1..N3) and Wideband ladder (G0..G7)."""
        with self._lock:
            self.narrow_only = bool(enabled)
            if self.narrow_only:
                self.acm = ACMController(initial_gear="N1", min_gear="G0", max_gear="N3", narrow_only=True)
                self.control_gear = "N1"
            else:
                self.acm = ACMController(initial_gear="G2", min_gear="G0", max_gear="G7", narrow_only=False)
                self.control_gear = "G1"

    def stream_tx_unacked_bytes(self, stream_id: int) -> int:
        """Return total untransmitted + currently in-flight un-ACKed app bytes on a stream."""
        with self._lock:
            st = self._streams.get(stream_id)
            queued = len(st.tx_buf) if st is not None else 0
            inflight = 0
            if (
                self._in_flight is not None
                and self._in_flight.frame.ftype == FrameType.DATA
                and self._in_flight.frame.stream_id == stream_id
            ):
                inflight = self._in_flight.raw_payload_len
            return queued + inflight

    def disconnect(self) -> None:
        with self._lock:
            if self.peer_addr is None:
                self.state = "IDLE"
                return
            self.state = "DISCONNECTING"
            seq = self._alloc_seq()
            frame = L2Frame(
                ftype=FrameType.DISCONNECT,
                src=self.local_addr,
                dst=self.peer_addr,
                seq=seq,
                flags=make_flags(eot_id=True),
                meta={"id": f"DE {self.local_addr.format()} SK"},
            )
            self._pending_control_tx.append((frame, self.control_gear, USB_CARRIER_HZ))
            self._in_flight = None

    def open_stream(
        self,
        stream_id: int,
        name: str = "",
        compressible: bool = True,
        urgent: bool = False,
        resume_offset: int = 0,
    ) -> StreamState:
        with self._lock:
            st = self._streams.get(stream_id)
            if st is None:
                st = StreamState(
                    stream_id=stream_id,
                    name=name,
                    compressible=compressible,
                    urgent=urgent,
                    tx_offset=resume_offset,
                    tx_acked_offset=resume_offset,
                    rx_offset=resume_offset,
                )
                self._streams[stream_id] = st
            else:
                st.name = name or st.name
                st.compressible = compressible
                st.urgent = urgent
                if resume_offset > 0:
                    st.tx_offset = resume_offset
                    st.tx_acked_offset = resume_offset
                    st.tx_closed = False
                elif st.tx_closed and len(st.tx_buf) == 0:
                    # Allow clean back-to-back transfers on the same stream_id (e.g. multiple files on Stream #2)
                    st.tx_offset = 0
                    st.tx_acked_offset = 0
                    st.tx_closed = False
            return st

    def send_stream_data(
        self,
        stream_id: int,
        data: bytes,
        fin: bool = False,
        urgent: bool | None = None,
        compressible: bool | None = None,
    ) -> int:
        """Enqueue cleartext application bytes onto a multiplexed reliable stream."""
        with self._lock:
            st = self._streams.get(stream_id)
            if st is None:
                st = self.open_stream(
                    stream_id,
                    compressible=True if compressible is None else compressible,
                    urgent=False if urgent is None else urgent,
                )
            if urgent is not None:
                st.urgent = urgent
            if compressible is not None:
                st.compressible = compressible
            st.tx_buf.extend(data)
            if fin:
                st.tx_closed = True
            return len(st.tx_buf)

    def request_stream_resume(self, stream_id: int, rx_offset: int) -> None:
        """Notify peer of already-received byte offset so transfer resumes cleanly at `rx_offset`."""
        with self._lock:
            if self.peer_addr is None:
                return
            st = self.open_stream(stream_id)
            st.rx_offset = rx_offset
            frame = L2Frame(
                ftype=FrameType.STREAM_RESUME,
                src=self.local_addr,
                dst=self.peer_addr,
                seq=self._alloc_seq(),
                stream_id=stream_id,
                meta={"rx_offset": int(rx_offset)},
            )
            self._pending_control_tx.append((frame, self.control_gear, USB_CARRIER_HZ))

    def send_datagram(
        self,
        dst_callsign: str,
        payload: bytes,
        gear_id: str | None = None,
        stream_id: int = 0,
        seq: int | None = None,
        rv: int = 0,
        ack_req: bool = False,
        carrier_hz: float | None = None,
        backoff_ms: float = 0.0,
    ) -> int:
        """Send a connectionless FEC-only datagram (CQ, QSO, APRS, telemetry, Codec2).

        Supports:
          - Connectionless Chase HARQ repeat: pass previous `seq` with `rv=3` (+3 dB soft combine)
          - Stateless 1-shot ACK: set `ack_req=True` (peer/iGate replies with compact 25B SACK)
          - Multi-slot 500 Hz TX: set `carrier_hz` (e.g. 600, 1150, 1700, 2250 Hz)
          - Pileup contention jitter: set `backoff_ms` > 0 (delays TX by `backoff_ms` ms)
        Returns the 16-bit sequence number assigned to the datagram.
        """
        with self._lock:
            dst = CallsignAddress.parse(dst_callsign)
            use_seq = int(seq) & 0xFFFF if seq is not None else self._alloc_seq()
            use_rv = max(0, min(3, int(rv)))
            frame = L2Frame(
                ftype=FrameType.DGRAM,
                src=self.local_addr,
                dst=dst,
                seq=use_seq,
                stream_id=stream_id,
                flags=make_flags(eot_id=True, ack_req=ack_req, rv=use_rv),
                payload=payload,
            )
            g = (gear_id or self.control_gear).upper()
            c_hz = float(carrier_hz) if carrier_hz is not None else USB_CARRIER_HZ
            ready_at = time.monotonic() + max(0.0, float(backoff_ms)) / 1000.0
            self._pending_dgrams_tx.append(PendingDatagram(frame=frame, gear_id=g, rv=use_rv, carrier_hz=c_hz, ready_at=ready_at))
            if ack_req:
                self._recent_ack_req_dgrams[use_seq] = time.monotonic()
            return use_seq

    def cancel_pending_dgrams(self) -> int:
        """Immediately cancel all queued (not-yet-transmitted) datagrams (e.g. Escape key in QSO/contest)."""
        with self._lock:
            n = len(self._pending_dgrams_tx)
            self._pending_dgrams_tx.clear()
            return n

    def set_monitor_dgrams(self, enabled: bool) -> None:
        """Enable/disable promiscuous forwarding of overheard DGRAMs addressed to other stations."""
        with self._lock:
            self.monitor_dgrams = bool(enabled)

    def configure_beacon(
        self,
        grid: str = "",
        pwr_dbm: int = 37,
        interval_sec: float = 0.0,
        caps: int = 0,
        narrow_mode: bool = True,
        carrier_hz: float = USB_CARRIER_HZ,
    ) -> dict[str, Any]:
        """Configure optional LBT-gated periodic Header-Only Micro-Beacons (interval_sec <= 0 disables)."""
        with self._lock:
            iv = max(0.0, float(interval_sec))
            self._beacon_cfg.update(
                {
                    "enabled": iv > 0.0,
                    "grid": grid.strip(),
                    "pwr_dbm": max(0, min(63, int(pwr_dbm))),
                    "caps": int(caps) & 0xFF,
                    "interval_sec": iv,
                    "narrow_mode": bool(narrow_mode),
                    "carrier_hz": float(carrier_hz),
                    "next_tx_mono": time.monotonic() + iv * random.uniform(0.9, 1.1) if iv > 0.0 else 0.0,
                }
            )
            return dict(self._beacon_cfg)

    def send_beacon_now(
        self,
        grid: str | None = None,
        pwr_dbm: int | None = None,
        caps: int | None = None,
        narrow_mode: bool | None = None,
        carrier_hz: float | None = None,
    ) -> int:
        """Queue an immediate L1 Header-Only Micro-Beacon (2.60 s Narrow G0 / 0.44 s Wide)."""
        with self._lock:
            self._beacon_seq = (self._beacon_seq + 1) & 0xFF
            bseq = self._beacon_seq
            self._pending_beacons_tx.append(
                PendingBeacon(
                    grid=(grid if grid is not None else str(self._beacon_cfg.get("grid", ""))).strip(),
                    pwr_dbm=max(0, min(63, int(pwr_dbm if pwr_dbm is not None else self._beacon_cfg.get("pwr_dbm", 37)))),
                    caps=(int(caps) if caps is not None else int(self._beacon_cfg.get("caps", 0))) & 0xFF,
                    seq_num=bseq,
                    narrow_mode=bool(narrow_mode if narrow_mode is not None else self._beacon_cfg.get("narrow_mode", True)),
                    carrier_hz=float(carrier_hz if carrier_hz is not None else self._beacon_cfg.get("carrier_hz", USB_CARRIER_HZ)),
                )
            )
            return bseq

    def get_heard(self, max_age_sec: float | None = None) -> list[dict[str, Any]]:
        """Return passive Heard List sorted by most recently heard."""
        now = time.monotonic()
        with self._lock:
            items = list(self._heard.values())
        if max_age_sec is not None:
            items = [h for h in items if (now - h.last_seen_mono) <= max_age_sec]
        items.sort(key=lambda h: h.last_seen_mono, reverse=True)
        return [h.to_dict() for h in items]

    def send_station_id(self, text: str = "") -> None:
        """Queue an explicit 47 CFR § 97.119 cleartext ID_FRAME."""
        with self._lock:
            dst = self.peer_addr or CallsignAddress.parse("CQ")
            frame = L2Frame(
                ftype=FrameType.ID_FRAME,
                src=self.local_addr,
                dst=dst,
                seq=self._alloc_seq(),
                flags=make_flags(eot_id=True),
                meta={"id": text or f"DE {self.local_addr.format()} OPEN-HF-2800"},
            )
            self._pending_control_tx.append((frame, self.control_gear, USB_CARRIER_HZ))

    def get_status(self) -> dict[str, Any]:
        dial_hz = self.backend.get_dial_freq_hz()
        with self._lock:
            tx_q_bytes = sum(len(s.tx_buf) for s in self._streams.values())
            g = self.acm.current_gear
            return {
                "callsign": self.local_addr.format(),
                "state": self.state,
                "peer": self.peer_addr.format() if self.peer_addr else None,
                "tx_gear": g.gear_id,
                "tx_bps": g.net_bps,
                "narrow_only": self.narrow_only,
                "narrow_slots_hz": self.backend.get_narrow_slots_hz(),
                "monitor_dgrams": self.monitor_dgrams,
                "dial_freq_hz": round(dial_hz, 1) if dial_hz is not None else None,
                "rx_snr_db": round(self.last_rx_snr_db, 2) if self.last_rx_snr_db is not None else None,
                "rx_evm_db": round(self.last_rx_evm_db, 2) if self.last_rx_evm_db is not None else None,
                "rx_cfo_hz": round(self.last_rx_cfo_hz, 2),
                "hum_freq_hz": round(self.last_hum_freq_hz, 2),
                "delay_spread_ms": round(self.last_delay_spread_ms, 3),
                "doppler_coherence": round(self.last_doppler_coherence, 3),
                "tx_queue_bytes": tx_q_bytes,
                "pending_dgrams": len(self._pending_dgrams_tx),
                "pending_beacons": len(self._pending_beacons_tx),
                "heard_count": len(self._heard),
                "in_flight_seq": self._in_flight.seq if self._in_flight else None,
                "in_flight_rv": self._in_flight.rv if self._in_flight else None,
                "frames_tx": self.frames_tx,
                "frames_rx": self.frames_rx,
                "harq_repairs_tx": self.harq_repairs_tx,
                "harq_repairs_rx": self.harq_repairs_rx,
                "bytes_tx_app": self.bytes_tx_app,
                "bytes_rx_app": self.bytes_rx_app,
                "bytes_tx_wire": self.bytes_tx_wire,
                "stream_tx_acked": {str(sid): s.tx_acked_offset for sid, s in self._streams.items()},
                "stream_tx_queued": {str(sid): len(s.tx_buf) for sid, s in self._streams.items()},
                "stream_tx_unacked": {str(sid): self.stream_tx_unacked_bytes(sid) for sid in self._streams},
                "capabilities": list(self.capabilities),
                "peer_capabilities": list(self.peer_capabilities),
                "beacon_enabled": bool(self._beacon_cfg.get("enabled", False)),
                "beacon_grid": str(self._beacon_cfg.get("grid", "")),
                "beacon_interval_sec": float(self._beacon_cfg.get("interval_sec", 0.0)),
                "id_count": self.id_tracker.id_count,
                "id_due_in_sec": round(self.id_tracker.seconds_until_id_due(), 1),
            }

    def is_tx_idle(self) -> bool:
        with self._lock:
            return (
                self._in_flight is None
                and not self._pending_control_tx
                and not self._pending_dgrams_tx
                and not self._pending_beacons_tx
                and all(len(s.tx_buf) == 0 for s in self._streams.values())
            )

    # ------------------------------------------------------------------
    # Internal Event Loop & Protocol Machine
    # ------------------------------------------------------------------

    def _alloc_seq(self) -> int:
        s = self._next_seq
        self._next_seq = (self._next_seq + 1) & 0xFFFF
        if self._next_seq == 0:
            self._next_seq = 1
        return s

    def _set_in_flight(self, frame: L2Frame, gear_id: str, raw_payload_len: int = 0) -> None:
        wire = pack_l2_frame(frame)
        self._in_flight = InFlightFrame(
            seq=frame.seq,
            frame=frame,
            wire_bytes=wire,
            gear_id=gear_id,
            rv=0,
            attempts=0,
            last_tx_time=0.0,
            raw_payload_len=raw_payload_len,
        )

    def _emit_state(self) -> None:
        if self.on_state_change is not None:
            self.on_state_change(self.state, self.peer_addr.format() if self.peer_addr else None)
        if self.on_status_update is not None:
            self.on_status_update(self.get_status())

    def _trace(self, msg: str) -> None:
        if self.on_trace is not None:
            self.on_trace(msg)

    def _transmit_wire(
        self,
        wire_bytes: bytes,
        gear_id: str,
        seq_num: int,
        rv: int = 0,
        explicit_id: bool = False,
        label: str = "FRAME",
        carrier_hz: float = USB_CARRIER_HZ,
    ) -> None:
        tx_res = self.phy.encode_harq_burst(
            payload=wire_bytes,
            gear_id=gear_id,
            callsign=self.local_addr.callsign,
            seq_num=seq_num,
            rv=rv,
            carrier_hz=carrier_hz,
        )
        self.frames_tx += 1
        self.bytes_tx_wire += len(wire_bytes)
        if rv > 0:
            self.harq_repairs_tx += 1
        self.id_tracker.record_tx(included_explicit_id=explicit_id)
        slot_s = f" @{carrier_hz:.0f}Hz" if abs(carrier_hz - USB_CARRIER_HZ) > 1.0 else ""
        self._trace(f"[TX] {label} seq={seq_num} gear={gear_id} rv={rv}{slot_s} ({len(wire_bytes)} B, {tx_res.duration_sec:.2f}s)")
        if self.logger is not None:
            self.logger.log_event(
                "tx",
                ftype=label,
                seq=seq_num,
                gear=gear_id,
                rv=rv,
                carrier_hz=round(carrier_hz, 1),
                wire_bytes=len(wire_bytes),
                dur_sec=round(tx_res.duration_sec, 3),
                obw99_hz=round(tx_res.spectrum.obw_99_hz, 1),
                papr_db=round(tx_res.papr_999_db, 2),
            )
        if self.on_ptt_change is not None:
            self.on_ptt_change(True)
        try:
            self.backend.transmit(tx_res.baseband_iq, tx_res.usb_audio)
        finally:
            if self.on_ptt_change is not None:
                self.on_ptt_change(False)

    def _transmit_beacon(self, bcn: PendingBeacon) -> None:
        tx_res = self.phy.encode_beacon(
            callsign=self.local_addr.callsign,
            grid=bcn.grid,
            pwr_dbm=bcn.pwr_dbm,
            caps=bcn.caps,
            seq_num=bcn.seq_num,
            narrow_mode=bcn.narrow_mode,
            carrier_hz=bcn.carrier_hz,
        )
        self.frames_tx += 1
        self.id_tracker.record_tx(included_explicit_id=True)
        mode_s = "G0/500Hz" if bcn.narrow_mode else "G1/Wide"
        self._trace(
            f"[TX] BEACON seq={bcn.seq_num} {mode_s} @{bcn.carrier_hz:.0f}Hz grid={bcn.grid or '-'} pwr={bcn.pwr_dbm}dBm ({tx_res.duration_sec:.2f}s)"
        )
        if self.logger is not None:
            self.logger.log_event(
                "tx",
                ftype="BEACON",
                seq=bcn.seq_num,
                gear=tx_res.header.gear_id,
                carrier_hz=round(bcn.carrier_hz, 1),
                grid=bcn.grid,
                pwr_dbm=bcn.pwr_dbm,
                caps=bcn.caps,
                dur_sec=round(tx_res.duration_sec, 3),
                obw99_hz=round(tx_res.spectrum.obw_99_hz, 1),
            )
        if self.on_ptt_change is not None:
            self.on_ptt_change(True)
        try:
            self.backend.transmit(tx_res.baseband_iq, tx_res.usb_audio)
        finally:
            if self.on_ptt_change is not None:
                self.on_ptt_change(False)

    def _pick_next_data_frame(self) -> tuple[L2Frame, str, int] | None:
        """Priority scheduler: URGENT interactive streams (e.g., chat) always preempt bulk streams."""
        if self.state != "CONNECTED" or self.peer_addr is None:
            return None
        candidates = [s for s in self._streams.values() if len(s.tx_buf) > 0]
        if not candidates:
            return None
        # Strict priority: urgent first, then lowest stream_id
        candidates.sort(key=lambda s: (0 if s.urgent else 1, s.stream_id))
        st = candidates[0]
        gear = self.acm.current_gear
        max_raw = gear.max_chunk_bytes
        raw_chunk = bytes(st.tx_buf[:max_raw])
        del st.tx_buf[: len(raw_chunk)]
        fin = st.tx_closed and len(st.tx_buf) == 0

        if st.compressible:
            comp_bytes, alg = compress_payload(raw_chunk, prefer_zstd=(has_zstd() and self.peer_supports_zstd))
        else:
            comp_bytes, alg = raw_chunk, COMP_NONE

        offset = st.tx_offset
        st.tx_offset += len(raw_chunk)
        self.bytes_tx_app += len(raw_chunk)

        frame = L2Frame(
            ftype=FrameType.DATA,
            src=self.local_addr,
            dst=self.peer_addr,
            seq=self._alloc_seq(),
            stream_id=st.stream_id,
            flags=make_flags(comp_alg=alg, fin=fin, urgent=st.urgent),
            stream_offset=offset,
            payload=comp_bytes,
        )
        return frame, gear.gear_id, len(raw_chunk)

    def _run_loop(self) -> None:
        while self._running:
            try:
                self._run_tick()
            except Exception as exc:
                self._trace(f"[ERR] L2 loop exception (recovered): {exc}")
                time.sleep(0.05)

    def _run_tick(self) -> None:
            # 1. Process any incoming RF bursts first (half-duplex courtesy + fast SACK handling)
            pkt = self.backend.receive(timeout_sec=0.05)
            if pkt is not None:
                self._handle_rx_packet(pkt)

            # 2. Enforce § 97.119 periodic 10-minute ID timer
            with self._lock:
                if self.id_tracker.id_due_periodic():
                    self.send_station_id()

            # 3. Drain immediate control frames (SACK, CONN_ACK, STREAM_RESUME, ID_FRAME, DISCONNECT)
            ctrl_item: tuple[L2Frame, str, float] | None = None
            with self._lock:
                if self._pending_control_tx:
                    ctrl_item = self._pending_control_tx.pop(0)
            if ctrl_item is not None:
                frm, g, c_hz = ctrl_item
                is_id = frm.ftype in (FrameType.ID_FRAME, FrameType.DISCONNECT, FrameType.CONNECT, FrameType.CONN_ACK)
                self._transmit_wire(
                    pack_l2_frame(frm),
                    gear_id=g,
                    seq_num=frm.seq,
                    rv=0,
                    explicit_id=is_id,
                    label=frm.ftype.name,
                    carrier_hz=c_hz,
                )
                if frm.ftype == FrameType.DISCONNECT:
                    with self._lock:
                        self.state = "IDLE"
                        self.peer_addr = None
                        self._emit_state()
                return

            # Listen-Before-Talk (LBT): hold off datagrams, beacons, and DATA while an incoming RF burst is arriving!
            if self.backend.is_rx_active():
                return

            now = time.monotonic()

            # 4. Drain connectionless FEC-only datagrams (with LBT + optional contention backoff + Chase RV)
            dgram_item: PendingDatagram | None = None
            with self._lock:
                if self._in_flight is None and self._pending_dgrams_tx:
                    if now >= self._pending_dgrams_tx[0].ready_at:
                        dgram_item = self._pending_dgrams_tx.pop(0)
            if dgram_item is not None:
                self._transmit_wire(
                    pack_l2_frame(dgram_item.frame),
                    gear_id=dgram_item.gear_id,
                    seq_num=dgram_item.frame.seq,
                    rv=dgram_item.rv,
                    explicit_id=True,
                    label="DGRAM",
                    carrier_hz=dgram_item.carrier_hz,
                )
                return

            # 4b. Drain queued or scheduled periodic L1 Header-Only Micro-Beacons (LBT-safe, IDLE-only for periodic)
            beacon_item: PendingBeacon | None = None
            with self._lock:
                if self._in_flight is None and self._pending_beacons_tx:
                    beacon_item = self._pending_beacons_tx.pop(0)
                elif (
                    self.state == "IDLE"
                    and self._in_flight is None
                    and self._beacon_cfg.get("enabled", False)
                    and now >= float(self._beacon_cfg.get("next_tx_mono", 0.0))
                ):
                    iv = float(self._beacon_cfg["interval_sec"])
                    self._beacon_cfg["next_tx_mono"] = now + iv * random.uniform(0.9, 1.1)
                    self._beacon_seq = (self._beacon_seq + 1) & 0xFF
                    beacon_item = PendingBeacon(
                        grid=str(self._beacon_cfg.get("grid", "")),
                        pwr_dbm=int(self._beacon_cfg.get("pwr_dbm", 37)),
                        caps=int(self._beacon_cfg.get("caps", 0)),
                        seq_num=self._beacon_seq,
                        narrow_mode=bool(self._beacon_cfg.get("narrow_mode", True)),
                        carrier_hz=float(self._beacon_cfg.get("carrier_hz", USB_CARRIER_HZ)),
                    )
            if beacon_item is not None:
                self._transmit_beacon(beacon_item)
                return

            # 5. Schedule next reliable DATA frame or retransmit/timeout active in-flight frame
            to_tx: tuple[bytes, str, int, int, bool, str] | None = None
            with self._lock:
                if self._in_flight is None:
                    nxt = self._pick_next_data_frame()
                    if nxt is not None:
                        frm, g, raw_len = nxt
                        self._set_in_flight(frm, gear_id=g, raw_payload_len=raw_len)
                if self._in_flight is not None:
                    inf = self._in_flight
                    if inf.attempts == 0 or inf.nack_ready or (now - inf.last_tx_time) >= self.ack_timeout_sec:
                        if inf.attempts >= self.max_harq_attempts:
                            self._consecutive_link_timeouts += 1
                            if self._consecutive_link_timeouts >= self.max_link_timeouts:
                                # Dead-peer watchdog: stop retrying into an empty band and drop cleanly to IDLE!
                                peer_s = self.peer_addr.format() if self.peer_addr else "peer"
                                self._trace(
                                    f"[WATCHDOG] Peer {peer_s} unresponsive after {self._consecutive_link_timeouts} cycles — auto-disconnecting to IDLE"
                                )
                                if self.logger is not None:
                                    self.logger.log_event(
                                        "dead_peer_timeout",
                                        peer=peer_s,
                                        cycles=self._consecutive_link_timeouts,
                                    )
                                self._in_flight = None
                                self._consecutive_link_timeouts = 0
                                for st_q in self._streams.values():
                                    st_q.tx_buf.clear()
                                self.state = "IDLE"
                                self.peer_addr = None
                                self._emit_state()
                                return
                            # Exhausted HARQ attempts: step down ACM and retry fresh RV0 at lower gear
                            new_gear = self.acm.update_from_feedback(acked=False)
                            inf.gear_id = new_gear if inf.frame.ftype == FrameType.DATA else self.control_gear
                            inf.rv = 0
                            inf.attempts = 0
                            inf.nack_ready = False
                            # Allocate fresh seq so receiver clears stale soft buffer for old gear
                            inf.frame.seq = self._alloc_seq()
                            inf.seq = inf.frame.seq
                            inf.wire_bytes = pack_l2_frame(inf.frame)
                        elif inf.nack_ready:
                            # Explicit HARQ NACK already set the exact requested inf.rv (e.g. RV1)!
                            inf.nack_ready = False
                        elif inf.attempts > 0 and inf.frame.ftype == FrameType.DATA:
                            # Timeout without SACK: advance RV on DATA frames
                            inf.rv = min(3, inf.rv + 1)
                        inf.attempts += 1
                        inf.last_tx_time = now
                        is_id = inf.frame.ftype in (FrameType.CONNECT, FrameType.DISCONNECT, FrameType.ID_FRAME)
                        to_tx = (inf.wire_bytes, inf.gear_id, inf.seq, inf.rv, is_id, inf.frame.ftype.name)

            if to_tx is not None:
                self._transmit_wire(*to_tx)
                # Stamp post-TX time so ack_timeout measures pure peer turnaround (not our own TX duration!)
                with self._lock:
                    if self._in_flight is not None and self._in_flight.seq == to_tx[2]:
                        self._in_flight.last_tx_time = time.monotonic()

    def _send_sack(
        self,
        dst: CallsignAddress,
        ack_seq: int,
        ok: bool,
        next_rv: int,
        rx_res: HARQRxResult,
        reply_narrow: bool | None = None,
        carrier_hz: float = USB_CARRIER_HZ,
    ) -> None:
        use_narrow = self.narrow_only if reply_narrow is None else bool(reply_narrow)
        if use_narrow:
            rec_gear = recommend_narrow_gear_for_snr(rx_res.est_snr_db, rx_res.evm_db)
            ack_gear = "N1" if rx_res.est_snr_db >= 0.0 else "G0"
        else:
            rec_gear = self.acm.recommend_gear_for_snr(rx_res.est_snr_db, rx_res.evm_db)
            # Compact 25-byte SACK fits in 1 single G2 codeword (0.56s!) when SNR >= +8 dB;
            # falls back to G1 (1.04s) at -3..+8 dB, and Narrow G0 below -3 dB!
            if rx_res.est_snr_db < -3.0:
                ack_gear = "G0"
            elif rx_res.est_snr_db >= 8.0 and self.acm.max_idx >= 2:
                ack_gear = "G2"
            else:
                ack_gear = self.control_gear
        sack = L2Frame(
            ftype=FrameType.SACK,
            src=self.local_addr,
            dst=dst,
            seq=self._alloc_seq(),
            flags=make_flags(narrow=use_narrow),
            meta={
                "ack_seq": int(ack_seq),
                "ok": bool(ok),
                "next_rv": int(next_rv),
                "snr": round(float(rx_res.est_snr_db), 2),
                "evm": round(float(rx_res.evm_db), 2),
                "rec_gear": rec_gear,
            },
        )
        with self._lock:
            self._pending_control_tx.append((sack, ack_gear, float(carrier_hz)))

    def _record_heard_and_spot(
        self,
        src_call: str,
        rx: HARQRxResult,
        pkt: RxBurstPacket,
        ftype_name: str,
        dst_str: str = "",
        grid: str = "",
        pwr_dbm: int | None = None,
        caps: int = 0,
        stream_id: int | None = None,
        emit_spot: bool = True,
    ) -> dict[str, Any]:
        """Update passive Heard List and optionally emit a unified propagation SPOT_RX event."""
        now_mono = time.monotonic()
        now_utc = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        dial_hz = self.backend.get_dial_freq_hz()
        carrier_hz = float(pkt.carrier_hz)
        rf_freq_hz = (dial_hz + carrier_hz + float(rx.total_cfo_hz)) if (dial_hz is not None and dial_hz > 0) else None
        rec_wide = self.acm.recommend_gear_for_snr(rx.est_snr_db, rx.evm_db) if not self.narrow_only else "G2"
        rec_narrow = recommend_narrow_gear_for_snr(rx.est_snr_db, rx.evm_db)
        gear_id = rx.header.gear_id if rx.header is not None else "G0"
        cs_key = src_call.strip().upper()

        with self._lock:
            prev = self._heard.get(cs_key)
            self._heard[cs_key] = HeardStation(
                callsign=cs_key,
                last_seen_utc=now_utc,
                last_seen_mono=now_mono,
                snr_db=float(rx.est_snr_db),
                evm_db=float(rx.evm_db),
                cfo_hz=float(rx.total_cfo_hz),
                carrier_hz=carrier_hz,
                rf_freq_hz=rf_freq_hz,
                gear_id=gear_id,
                rec_wide_gear=rec_wide,
                rec_narrow_gear=rec_narrow,
                delay_spread_ms=float(rx.delay_spread_ms),
                doppler_coherence=float(rx.doppler_coherence),
                grid=grid or (prev.grid if prev is not None else ""),
                pwr_dbm=pwr_dbm if pwr_dbm is not None else (prev.pwr_dbm if prev is not None else None),
                caps=caps if caps else (prev.caps if prev is not None else 0),
                last_ftype=ftype_name,
                last_dst=dst_str,
                rx_count=(prev.rx_count + 1) if prev is not None else 1,
            )

        spot = {
            "ts_utc": now_utc,
            "rx_call": self.local_addr.format(),
            "src": cs_key,
            "dst": dst_str,
            "ftype": ftype_name,
            "stream_id": stream_id,
            "gear": gear_id,
            "mode": "OHF500" if (rx.header is not None and rx.header.narrow_mode) else "OHF2800",
            "rf_freq_hz": round(rf_freq_hz, 1) if rf_freq_hz is not None else None,
            "dial_freq_hz": round(dial_hz, 1) if dial_hz is not None else None,
            "carrier_hz": round(carrier_hz, 1),
            "cfo_hz": round(float(rx.total_cfo_hz), 2),
            "snr_db": round(float(rx.est_snr_db), 2),
            "evm_db": round(float(rx.evm_db), 2),
            "delay_spread_ms": round(float(rx.delay_spread_ms), 3),
            "coherence": round(float(rx.doppler_coherence), 3),
            "tx_grid": grid,
            "tx_pwr_dbm": pwr_dbm,
            "caps": caps,
        }
        if emit_spot and self.on_spot_rx is not None:
            self.on_spot_rx(spot)
        return spot

    def _handle_rx_packet(self, pkt: RxBurstPacket) -> None:
        if pkt.is_baseband:
            rx = self.phy.decode_harq_baseband(pkt.samples, mode=pkt.mode_hint)
            rx.carrier_hz = float(pkt.carrier_hz)
            rx_peak = float(np.max(np.abs(pkt.samples))) if len(pkt.samples) else 0.0
            rx_rms = float(np.sqrt(np.mean(np.abs(pkt.samples) ** 2))) if len(pkt.samples) else 0.0
        else:
            rx = self.phy.decode_harq_usb_audio(
                pkt.samples,
                fs_audio=pkt.fs_hz,
                carrier_hz=pkt.carrier_hz,
                mode=pkt.mode_hint,
            )
            rx_peak = float(np.max(np.abs(pkt.samples))) if len(pkt.samples) else 0.0
            rx_rms = float(np.sqrt(np.mean(pkt.samples ** 2))) if len(pkt.samples) else 0.0

        if not rx.detected or not rx.header_ok or rx.header is None:
            if rx.detected:
                z = rx.sync.metric_z if rx.sync else 0.0
                self._trace(f"[RX] Preamble Z={z:.1f} | Hdr=FAIL | CFO={rx.total_cfo_hz:+.1f}Hz SNR={rx.est_snr_db:+.1f}dB peak={rx_peak:.3f}")
                if self.logger is not None:
                    wav_p = self.logger.maybe_save_failed_wav(pkt.samples, pkt.fs_hz, pkt.is_baseband, reason="hdrfail")
                    self.logger.log_event(
                        "rx",
                        detected=True,
                        hdr_ok=False,
                        pay_ok=False,
                        z=round(z, 1),
                        cfo_hz=round(rx.total_cfo_hz, 2),
                        snr_db=round(rx.est_snr_db, 2),
                        rx_peak=round(rx_peak, 4),
                        rx_rms=round(rx_rms, 4),
                        saved_wav=wav_p,
                    )
            return

        with self._lock:
            self.last_rx_snr_db = rx.est_snr_db
            self.last_rx_evm_db = rx.evm_db
            self.last_rx_cfo_hz = rx.total_cfo_hz
            self.last_delay_spread_ms = rx.delay_spread_ms
            self.last_doppler_coherence = rx.doppler_coherence
            if rx.hum_freq_hz > 0.0:
                self.last_hum_freq_hz = rx.hum_freq_hz
            if rx.harq_combined and rx.payload_ok:
                self.harq_repairs_rx += 1

        # Case 0: L1 Header-Only Micro-Beacon (n_payload_blocks == 0)!
        if rx.header.is_beacon and rx.header.beacon is not None:
            binfo: BeaconInfo = rx.header.beacon
            with self._lock:
                self.frames_rx += 1
            self._trace(
                f"[RX] BEACON {rx.header.callsign} ({rx.header.gear_id} @{pkt.carrier_hz:.0f}Hz seq={binfo.beacon_seq}) | "
                f"grid={binfo.grid or '-'} pwr={binfo.pwr_dbm}dBm caps={binfo.caps_names()} | "
                f"SNR={rx.est_snr_db:+.1f}dB tau={rx.delay_spread_ms:.2f}ms coh={rx.doppler_coherence:.2f}"
            )
            spot = self._record_heard_and_spot(
                src_call=rx.header.callsign,
                rx=rx,
                pkt=pkt,
                ftype_name="BEACON",
                dst_str="BEACON",
                grid=binfo.grid,
                pwr_dbm=binfo.pwr_dbm,
                caps=binfo.caps,
                stream_id=int(StreamID.TELEMETRY),
                emit_spot=True,
            )
            if self.logger is not None:
                self.logger.log_event(
                    "rx",
                    detected=True,
                    hdr_ok=True,
                    pay_ok=True,
                    ftype="BEACON",
                    src=rx.header.callsign,
                    gear=rx.header.gear_id,
                    seq=binfo.beacon_seq,
                    grid=binfo.grid,
                    pwr_dbm=binfo.pwr_dbm,
                    caps=binfo.caps,
                    snr_db=round(rx.est_snr_db, 2),
                    evm_db=round(rx.evm_db, 2),
                    delay_spread_ms=round(rx.delay_spread_ms, 3),
                    coherence=round(rx.doppler_coherence, 3),
                    cfo_hz=round(rx.total_cfo_hz, 2),
                    carrier_hz=round(pkt.carrier_hz, 1),
                )
            if self.on_beacon_rx is not None:
                self.on_beacon_rx(
                    {
                        **spot,
                        "beacon_seq": binfo.beacon_seq,
                        "caps_names": binfo.caps_names(),
                    }
                )
            if self.on_status_update is not None:
                self.on_status_update(self.get_status())
            return

        # Case A: Header decoded cleanly, but Payload CRC-32 FAILED -> update Heard List + Type-II IR-HARQ NACK!
        if not rx.payload_ok:
            self._record_heard_and_spot(
                src_call=rx.header.callsign,
                rx=rx,
                pkt=pkt,
                ftype_name="HDR_ONLY",
                emit_spot=False,
            )
            self._trace(
                f"[RX] Hdr=OK ({rx.header.callsign} {rx.header.gear_id} seq={rx.header.seq_num} rv={rx.rv}) | "
                f"Pay=CRC_FAIL -> NACK next_rv={rx.next_rv_needed} | SNR={rx.est_snr_db:+.1f}dB EVM={rx.evm_db:.1f}dB CFO={rx.total_cfo_hz:+.1f}Hz peak={rx_peak:.3f}"
            )
            if self.logger is not None:
                wav_p = self.logger.maybe_save_failed_wav(
                    pkt.samples, pkt.fs_hz, pkt.is_baseband, reason=f"crcfail_rv{rx.rv}", gear_id=rx.header.gear_id, seq=rx.header.seq_num
                )
                self.logger.log_event(
                    "rx",
                    detected=True,
                    hdr_ok=True,
                    pay_ok=False,
                    src=rx.header.callsign,
                    gear=rx.header.gear_id,
                    seq=rx.header.seq_num,
                    rv=rx.rv,
                    next_rv=rx.next_rv_needed,
                    snr_db=round(rx.est_snr_db, 2),
                    evm_db=round(rx.evm_db, 2),
                    delay_spread_ms=round(rx.delay_spread_ms, 3),
                    coherence=round(rx.doppler_coherence, 3),
                    cfo_hz=round(rx.total_cfo_hz, 2),
                    sro_ppm=round(rx.sro_ppm, 1),
                    hum_hz=round(rx.hum_freq_hz, 2),
                    hum_gain_db=round(rx.hum_gain_db, 2),
                    rx_peak=round(rx_peak, 4),
                    rx_rms=round(rx_rms, 4),
                    saved_wav=wav_p,
                )
            # Only NACK frames from our connected peer (or ignore random CQ/beacons with bad CRC)
            with self._lock:
                peer = self.peer_addr
            if peer is not None and rx.header.callsign == peer.callsign:
                self._send_sack(peer, ack_seq=rx.header.seq_num, ok=False, next_rv=rx.next_rv_needed, rx_res=rx)
            return

        # Case B: Payload CRC-32 PASSED -> unpack L2Frame
        try:
            frame = unpack_l2_frame(rx.payload)
        except Exception:
            return
        hum_s = f" Hum={rx.hum_freq_hz:.0f}Hz" if rx.hum_freq_hz > 0 else ""
        comb_s = f" HARQ({rx.harq_rv_count}RVs)" if rx.harq_combined else ""
        self._trace(
            f"[RX] {frame.ftype.name} {frame.src.format()}->{frame.dst.format()} "
            f"({rx.header.gear_id} @{pkt.carrier_hz:.0f}Hz seq={frame.seq} rv={rx.rv}{comb_s}) | "
            f"SNR={rx.est_snr_db:+.1f}dB EVM={rx.evm_db:.1f}dB tau={rx.delay_spread_ms:.2f}ms CFO={rx.total_cfo_hz:+.1f}Hz peak={rx_peak:.3f}{hum_s}"
        )
        if self.logger is not None:
            self.logger.log_event(
                "rx",
                detected=True,
                hdr_ok=True,
                pay_ok=True,
                ftype=frame.ftype.name,
                src=frame.src.format(),
                dst=frame.dst.format(),
                stream_id=frame.stream_id,
                gear=rx.header.gear_id,
                carrier_hz=round(pkt.carrier_hz, 1),
                seq=frame.seq,
                rv=rx.rv,
                harq_rvs=rx.harq_rv_count,
                payload_bytes=len(rx.payload),
                snr_db=round(rx.est_snr_db, 2),
                evm_db=round(rx.evm_db, 2),
                delay_spread_ms=round(rx.delay_spread_ms, 3),
                coherence=round(rx.doppler_coherence, 3),
                cfo_hz=round(rx.total_cfo_hz, 2),
                sro_ppm=round(rx.sro_ppm, 1),
                hum_hz=round(rx.hum_freq_hz, 2),
                hum_gain_db=round(rx.hum_gain_db, 2),
                rx_peak=round(rx_peak, 4),
                rx_rms=round(rx_rms, 4),
            )

        # Extract optional telemetry grid/power for Heard List + unified SPOT_RX
        tx_grid = ""
        tx_pwr_dbm: int | None = None
        if frame.ftype == FrameType.DGRAM and frame.stream_id == int(StreamID.TELEMETRY) and frame.payload:
            try:
                t_obj = cbor_loads(frame.payload)
                if isinstance(t_obj, dict):
                    tx_grid = str(t_obj.get("grid", "")).strip()
                    if "pwr_dbm" in t_obj:
                        tx_pwr_dbm = int(t_obj["pwr_dbm"])
            except Exception:
                pass

        spot = self._record_heard_and_spot(
            src_call=frame.src.format(),
            rx=rx,
            pkt=pkt,
            ftype_name=frame.ftype.name,
            dst_str=frame.dst.format(),
            grid=tx_grid,
            pwr_dbm=tx_pwr_dbm,
            stream_id=frame.stream_id,
            emit_spot=True,
        )

        # Filter addressing: accept frames addressed to us, broadcast/anycast, or promiscuous DGRAM monitor!
        addressed_to_us = (frame.dst.callsign == self.local_addr.callsign and frame.dst.ssid == self.local_addr.ssid)
        if frame.ftype == FrameType.DGRAM:
            if not addressed_to_us and not frame.dst.broadcast and not self.monitor_dgrams:
                return
            now_mono = time.monotonic()
            dedup_key = (frame.src.format(), frame.seq)
            with self._lock:
                self.frames_rx += 1
                # Evict stale dedup entries
                if len(self._rx_dgram_dedup) > 256:
                    cutoff = now_mono - self.dgram_dedup_ttl_sec
                    self._rx_dgram_dedup = {k: ts for k, ts in self._rx_dgram_dedup.items() if ts >= cutoff}
                prev_ts = self._rx_dgram_dedup.get(dedup_key)
                is_dup = (prev_ts is not None) and ((now_mono - prev_ts) <= self.dgram_dedup_ttl_sec)
                self._rx_dgram_dedup[dedup_key] = now_mono

            # Stateless 1-shot ACK for FLAG_ACK_REQ datagrams (re-ACK even on Chase retry duplicate!)
            if frame.is_ack_req and (addressed_to_us or (frame.dst.broadcast and self.auto_ack_anycast_dgrams)):
                self._send_sack(
                    frame.src,
                    ack_seq=frame.seq,
                    ok=True,
                    next_rv=0,
                    rx_res=rx,
                    reply_narrow=rx.header.narrow_mode,
                    carrier_hz=pkt.carrier_hz,
                )

            if not is_dup:
                if self.on_dgram_rx is not None:
                    self.on_dgram_rx(frame.src, frame.stream_id, frame.payload, rx.est_snr_db)
                if self.on_dgram_rx_meta is not None:
                    self.on_dgram_rx_meta(
                        {
                            "src": frame.src.format(),
                            "dst": frame.dst.format(),
                            "addressed_to_us": addressed_to_us,
                            "broadcast": frame.dst.broadcast,
                            "stream_id": frame.stream_id,
                            "seq": frame.seq,
                            "gear": rx.header.gear_id,
                            "rv": rx.rv,
                            "harq_combined": rx.harq_combined,
                            "ack_req": frame.is_ack_req,
                            "snr_db": round(float(rx.est_snr_db), 2),
                            "evm_db": round(float(rx.evm_db), 2),
                            "cfo_hz": round(float(rx.total_cfo_hz), 2),
                            "carrier_hz": round(float(pkt.carrier_hz), 1),
                            "rf_freq_hz": spot["rf_freq_hz"],
                            "delay_spread_ms": round(float(rx.delay_spread_ms), 3),
                            "coherence": round(float(rx.doppler_coherence), 3),
                            "ts_utc": spot["ts_utc"],
                            "payload": frame.payload,
                        }
                    )
            if self.on_status_update is not None:
                self.on_status_update(self.get_status())
            return

        if not addressed_to_us and not frame.dst.broadcast:
            return

        with self._lock:
            self.frames_rx += 1
            if self.peer_addr is not None and frame.src.callsign == self.peer_addr.callsign:
                self._consecutive_link_timeouts = 0

        if frame.ftype == FrameType.ID_FRAME:
            if self.on_status_update is not None:
                self.on_status_update(self.get_status())
            return

        if frame.ftype == FrameType.CONNECT:
            with self._lock:
                if not self.accept_inbound_connects:
                    return
                self.peer_addr = frame.src
                self.connect_originator = "remote"
                self.state = "CONNECTED"
                self._rx_delivered_seqs.clear()
                peer_comp = frame.meta.get("comp", ["zlib"])
                self.peer_supports_zstd = isinstance(peer_comp, list) and ("zstd" in peer_comp)
                p_caps = frame.meta.get("caps", [])
                self.peer_capabilities = [str(c) for c in p_caps] if isinstance(p_caps, list) else []
                rec_gear = self.acm.recommend_gear_for_snr(rx.est_snr_db, rx.evm_db)
                self.acm.update_from_feedback(rx_snr_db=rx.est_snr_db, rx_evm_db=rx.evm_db, acked=True, rv_used=0)
                reply = L2Frame(
                    ftype=FrameType.CONN_ACK,
                    src=self.local_addr,
                    dst=frame.src,
                    seq=self._alloc_seq(),
                    flags=make_flags(eot_id=True),
                    meta={
                        "ack_seq": frame.seq,
                        "snr": round(float(rx.est_snr_db), 2),
                        "evm": round(float(rx.evm_db), 2),
                        "rec_gear": rec_gear,
                        "comp": supported_comp_names(),
                        "caps": list(self.capabilities),
                    },
                )
                self._pending_control_tx.append((reply, self.control_gear, USB_CARRIER_HZ))
                self._emit_state()
            return

        if frame.ftype == FrameType.CONN_ACK:
            with self._lock:
                if self.state == "CONNECTING" and self._in_flight is not None and frame.meta.get("ack_seq") == self._in_flight.seq:
                    self._in_flight = None
                    self.state = "CONNECTED"
                    peer_comp = frame.meta.get("comp", ["zlib"])
                    self.peer_supports_zstd = isinstance(peer_comp, list) and ("zstd" in peer_comp)
                    p_caps = frame.meta.get("caps", [])
                    self.peer_capabilities = [str(c) for c in p_caps] if isinstance(p_caps, list) else []
                    self.acm.update_from_feedback(
                        rx_snr_db=frame.meta.get("snr"),
                        rx_evm_db=frame.meta.get("evm"),
                        peer_recommended_gear=frame.meta.get("rec_gear"),
                        acked=True,
                        rv_used=0,
                    )
                    # Immediately jump to peer's recommended gear on connect if SNR is clean!
                    rec = frame.meta.get("rec_gear")
                    if rec:
                        self.acm.update_from_feedback(peer_recommended_gear=rec, acked=True, rv_used=0)
                    self._emit_state()
            return

        if frame.ftype == FrameType.DISCONNECT:
            with self._lock:
                self._in_flight = None
                self.state = "IDLE"
                self.peer_addr = None
                if self.id_tracker.id_due_eot():
                    self.send_station_id(f"DE {self.local_addr.format()} 73")
                self._emit_state()
            return

        if frame.ftype == FrameType.STREAM_RESUME:
            rx_off = int(frame.meta.get("rx_offset", 0))
            with self._lock:
                st = self.open_stream(frame.stream_id)
                st.tx_offset = rx_off
                st.tx_acked_offset = rx_off
                st.tx_buf.clear()
            if self.on_stream_resume_req is not None:
                self.on_stream_resume_req(frame.stream_id, rx_off)
            self._send_sack(frame.src, ack_seq=frame.seq, ok=True, next_rv=0, rx_res=rx)
            return

        if frame.ftype == FrameType.SACK:
            ack_seq = int(frame.meta.get("ack_seq", -1))
            ok = bool(frame.meta.get("ok", False))
            next_rv = int(frame.meta.get("next_rv", 0))
            peer_snr = frame.meta.get("snr")
            peer_evm = frame.meta.get("evm")
            rec_gear = frame.meta.get("rec_gear")
            dgram_ack_evt: dict[str, Any] | None = None
            with self._lock:
                inf = self._in_flight
                if inf is not None and inf.seq == ack_seq:
                    if ok:
                        rv_used = inf.rv
                        if inf.frame.ftype == FrameType.DATA:
                            st = self._streams.get(inf.frame.stream_id)
                            if st is not None:
                                st.tx_acked_offset = max(st.tx_acked_offset, inf.frame.stream_offset + inf.raw_payload_len)
                        self._in_flight = None
                        self.acm.update_from_feedback(
                            rx_snr_db=peer_snr,
                            rx_evm_db=peer_evm,
                            peer_recommended_gear=rec_gear,
                            acked=True,
                            rv_used=rv_used,
                        )
                    else:
                        # Type-II IR-HARQ repair requested! Immediately arm exact requested RV1/RV2/RV3!
                        inf.rv = max(1, min(3, next_rv))
                        inf.nack_ready = True
                        if peer_snr is not None:
                            self.acm.update_from_feedback(rx_snr_db=peer_snr, rx_evm_db=peer_evm, acked=True, rv_used=inf.rv)
                elif ack_seq in self._recent_ack_req_dgrams:
                    # Stateless 1-shot DGRAM ACK (e.g. from an APRS iGate or QSO peer)!
                    self._recent_ack_req_dgrams.pop(ack_seq, None)
                    dgram_ack_evt = {
                        "src": frame.src.format(),
                        "ack_seq": ack_seq,
                        "ok": ok,
                        "snr_db": peer_snr,
                        "evm_db": peer_evm,
                        "rec_gear": rec_gear,
                    }
            if dgram_ack_evt is not None and self.on_dgram_ack is not None:
                self.on_dgram_ack(dgram_ack_evt)
            if self.on_status_update is not None:
                self.on_status_update(self.get_status())
            return

        if frame.ftype == FrameType.DATA:
            # Always ACK valid DATA frames (even duplicates if our previous SACK was lost!)
            self._send_sack(frame.src, ack_seq=frame.seq, ok=True, next_rv=0, rx_res=rx)
            try:
                raw_data = decompress_payload(frame.payload, frame.comp_alg)
            except Exception:
                return

            delivered: list[tuple[int, int, bytes, bool]] = []
            with self._lock:
                if frame.seq in self._rx_delivered_seqs:
                    return
                self._rx_delivered_seqs.add(frame.seq)
                if len(self._rx_delivered_seqs) > 512:
                    # Keep bounded sliding set
                    self._rx_delivered_seqs = set(list(self._rx_delivered_seqs)[-256:])

                st = self.open_stream(frame.stream_id, urgent=frame.is_urgent)
                off = frame.stream_offset
                if st.rx_closed and off == 0:
                    # Fresh transfer starting on a previously completed stream (e.g. second file on Stream #2)
                    st.rx_offset = 0
                    st.rx_closed = False
                    st.rx_ooo.clear()
                if off >= st.rx_offset:
                    st.rx_ooo[off] = raw_data
                # Deliver contiguous in-order chunks starting at st.rx_offset
                while st.rx_offset in st.rx_ooo:
                    chunk = st.rx_ooo.pop(st.rx_offset)
                    cur_off = st.rx_offset
                    st.rx_offset += len(chunk)
                    self.bytes_rx_app += len(chunk)
                    is_fin = frame.is_fin and not st.rx_ooo
                    if is_fin:
                        st.rx_closed = True
                    delivered.append((st.stream_id, cur_off, chunk, is_fin))

            for sid, off, chunk, fin in delivered:
                if self.on_stream_data is not None:
                    self.on_stream_data(sid, off, chunk, fin)
            if self.on_status_update is not None:
                self.on_status_update(self.get_status())
