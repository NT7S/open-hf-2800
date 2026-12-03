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
from .regulatory import (
    TxPolicyDecision,
    evaluate_tx_policy,
    in_acds_narrow_subband,
    in_acds_wide_subband,
    is_narrow_gear,
)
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


# A 500 Hz burst measures ~7.8 dB more SNR than a wide one at the same signal level (400 vs 2400 baud), so
# narrow readings must not be compared with wide thresholds. Measured on the simulator's AWGN channel:
NARROW_SNR_OFFSET_DB = 7.8
NARROW_EST_SNR_FOR_G1_DB = 10.0  # below this reading on a narrow burst, the peer cannot reliably decode G1
NARROW_EST_SNR_FOR_N1_DB = 6.0  # below this reading on a narrow burst, the peer cannot reliably decode N1

# Another station calling while our session peer has been silent this long triggers a liveness probe (#3)
PEER_SILENT_PROBE_SEC = 30.0
PEER_PROBE_ATTEMPTS = 3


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
    raw_data: bytes = b""
    was_fin: bool = False
    nack_ready: bool = False
    peer_has_rv0: bool = False
    had_harq_nack: bool = False
    created_time: float = 0.0
    blocked_until: float = 0.0
    blocked_since: float = 0.0
    is_probe: bool = False  # empty DATA frame checking whether a silent session peer is still there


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
        narrow_locked: bool | None = None,
        unattended: bool = False,
        monitor_dgrams: bool = False,
        ignore_busy: bool = False,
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
        self._base_narrow_only: bool = bool(narrow_only)
        self._session_forced_narrow: bool = False
        # Passing narrow_only=True at construction locks <=500 Hz as a hard ceiling clients cannot widen
        self.narrow_locked: bool = bool(narrow_only) if narrow_locked is None else bool(narrow_locked)
        self.unattended: bool = bool(unattended)
        # Operator override of the busy detector: attended use only
        self.ignore_busy: bool = bool(ignore_busy) and not self.unattended
        self.regulatory_blocks: int = 0
        self._last_interrogation_mono: float = -1e9
        self._last_peer_rx_mono: float = 0.0
        self._busy_tx_wait_since: float = 0.0
        self._id_retry_after: float = 0.0
        self._init_initial_gear: str = initial_gear
        self._init_min_gear: str = min_gear
        self._init_max_gear: str = max_gear
        self._init_control_gear: str = control_gear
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
        self.session_carrier_hz: float = USB_CARRIER_HZ
        self._last_connect_seq: int | None = None
        self.accept_inbound_connects: bool = True
        self.peer_supports_zstd: bool = False  # Negotiated in CONNECT / CONN_ACK for Python 3.10-3.14 interop
        # Random start: a restarted station must not reuse its old CONNECT seq and look like a duplicate (#2)
        self._next_seq: int = random.randint(1, 0xFFFF)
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

    def _reset_session_state(self, *, keep_queued: bool = False) -> None:
        """Reset per-session ARQ, dedup, HARQ soft buffers, and stream offsets (#2).

        Stream settings (name, priority, compression) belong to the local application and always survive.
        `keep_queued` also keeps bytes the application queued before calling `connect()`.
        """
        old_peer = self.peer_addr
        self._in_flight = None
        self._rx_delivered_seqs.clear()
        self._consecutive_link_timeouts = 0
        self._busy_tx_wait_since = 0.0
        self.peer_capabilities = []
        self.peer_supports_zstd = False
        self._last_connect_seq = None
        if old_peer is not None:
            self.phy.clear_peer_entries(old_peer.callsign)
        for st in self._streams.values():
            st.tx_offset = 0
            st.tx_acked_offset = 0
            st.rx_offset = 0
            st.rx_closed = False
            st.rx_ooo.clear()
            if not keep_queued:
                st.tx_buf.clear()
            if not st.tx_buf:
                st.tx_closed = False

    def connect(self, peer_callsign: str, initial_gear: str | None = None, carrier_hz: float | None = None) -> None:
        with self._lock:
            self._restore_base_narrow_mode()
            # Data queued while IDLE is meant for this peer; data left from another session is not
            self._reset_session_state(keep_queued=self.peer_addr is None)
            self.peer_addr = CallsignAddress.parse(peer_callsign)
            self.connect_originator = "local"
            self.session_carrier_hz = float(carrier_hz) if carrier_hz is not None else USB_CARRIER_HZ
            # If explicitly connecting on an off-center 500 Hz slot, force 500 Hz narrow mode for this session (#6)
            if abs(self.session_carrier_hz - USB_CARRIER_HZ) > 50.0 and not self.narrow_only:
                self._session_forced_narrow = True
                self.narrow_only = True
                self.acm = ACMController(initial_gear="N1", min_gear="G0", max_gear="N3", narrow_only=True)
                self.control_gear = "N1"
            self.state = "CONNECTING"
            self._last_peer_rx_mono = time.monotonic()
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
                flags=make_flags(eot_id=True, narrow=self.narrow_only),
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
            self._pending_control_tx.clear()
            self._reset_session_state()
            self.state = "IDLE"
            self.peer_addr = None
            self.connect_originator = ""
            self.session_carrier_hz = USB_CARRIER_HZ
            self._restore_base_narrow_mode()
            self._emit_state()

    def set_narrow_only(self, enabled: bool) -> bool:
        """Switch ACM between 500 Hz Narrowband ladder (G0, N1..N3) and Wideband ladder (G0..G7).

        Returns False and refuses to widen if `--narrow-only` is locked or if `--unattended` is
        outside a 47 CFR § 97.221(b) ACDS wide subband.
        """
        with self._lock:
            want_narrow = bool(enabled)
            if not want_narrow:
                if self.narrow_locked:
                    self.regulatory_blocks += 1
                    self._trace("[REGULATORY] Wide mode refused: --narrow-only ceiling is locked (<=500 Hz).")
                    return False
                if self.unattended:
                    dial_hz = self.backend.get_dial_freq_hz()
                    if not self.backend.has_live_cat_freq() or dial_hz is None or not in_acds_wide_subband(dial_hz):
                        self.regulatory_blocks += 1
                        self._trace(
                            "[REGULATORY] Wide mode refused in --unattended mode: "
                            "live CAT frequency is unknown or outside § 97.221(b) ACDS wide subbands."
                        )
                        return False
            self.narrow_only = want_narrow
            self._base_narrow_only = want_narrow
            self._session_forced_narrow = False
            if self.narrow_only:
                self.acm = ACMController(initial_gear="N1", min_gear="G0", max_gear="N3", narrow_only=True)
                self.control_gear = "N1"
            else:
                self.acm = ACMController(initial_gear="G2", min_gear="G0", max_gear="G7", narrow_only=False)
                self.control_gear = "G1"
            return True

    def _restore_base_narrow_mode(self) -> None:
        """Restore operator's base narrow/wide setting when leaving a temporarily narrow-forced unattended session."""
        if self._session_forced_narrow:
            self._session_forced_narrow = False
            self.narrow_only = self._base_narrow_only
            self.acm = ACMController(
                initial_gear=self._init_initial_gear,
                min_gear=self._init_min_gear,
                max_gear=self._init_max_gear,
                narrow_only=self.narrow_only,
            )
            self.control_gear = (
                "N1" if (self.narrow_only and self._init_control_gear not in ("G0", "N1", "N2", "N3")) else self._init_control_gear
            )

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
            self._pending_control_tx.append((frame, self.control_gear, self.session_carrier_hz))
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
            dec = evaluate_tx_policy(
                unattended=self.unattended,
                narrow_locked=self.narrow_locked,
                dial_hz=self.backend.get_dial_freq_hz(),
                has_live_cat=self.backend.has_live_cat_freq(),
                gear_id=self.acm.current_gear.gear_id,
                carrier_hz=USB_CARRIER_HZ,
                tx_kind="data",
                stream_id=int(stream_id),
                is_interrogation_reply=(self.connect_originator == "remote"),
            )
            if not dec.allowed and int(stream_id) == int(StreamID.VOICE):
                self.regulatory_blocks += 1
                self._trace(f"[REGULATORY] {dec.reason}")
                raise ValueError(dec.reason)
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
            self._pending_control_tx.append((frame, self.control_gear, self.session_carrier_hz))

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
            g = (gear_id or self.control_gear).upper()
            c_hz = float(carrier_hz) if carrier_hz is not None else USB_CARRIER_HZ
            dec = evaluate_tx_policy(
                unattended=self.unattended,
                narrow_locked=self.narrow_locked,
                dial_hz=self.backend.get_dial_freq_hz(),
                has_live_cat=self.backend.has_live_cat_freq(),
                gear_id=g,
                carrier_hz=c_hz,
                tx_kind="dgram",
                stream_id=int(stream_id),
                is_interrogation_reply=False,
            )
            if not dec.allowed and (int(stream_id) == int(StreamID.VOICE) or self.narrow_locked):
                self.regulatory_blocks += 1
                self._trace(f"[REGULATORY] {dec.reason}")
                raise ValueError(dec.reason)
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

    def set_ignore_busy(self, enabled: bool) -> bool:
        """Let the operator transmit although the busy detector reports activity (e.g. heavy local noise).

        Returns False and stays off in `--unattended` mode, where no operator is there to listen first.
        """
        with self._lock:
            if enabled and self.unattended:
                self._trace("[BUSY] Override refused: not available in --unattended mode.")
                return False
            if bool(enabled) != self.ignore_busy:
                self.ignore_busy = bool(enabled)
                self._trace(f"[BUSY] Operator override {'ON: listen before transmitting!' if enabled else 'OFF'}")
            return True

    def is_tx_held(self) -> bool:
        """True if listen-before-talk is holding back transmissions right now."""
        if self.ignore_busy:
            return self.backend.is_burst_active()
        return self.backend.is_rx_active()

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
            self._pending_control_tx.append((frame, self.control_gear, self.session_carrier_hz))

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
                "narrow_locked": self.narrow_locked,
                "unattended": self.unattended,
                "regulatory_blocks": self.regulatory_blocks,
                "channel_busy": self.backend.is_channel_busy(),
                "ignore_busy": self.ignore_busy,
                "session_carrier_hz": round(self.session_carrier_hz, 1),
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

    def _set_in_flight(
        self,
        frame: L2Frame,
        gear_id: str,
        raw_payload_len: int = 0,
        raw_data: bytes = b"",
        was_fin: bool = False,
    ) -> None:
        wire = pack_l2_frame(frame)
        now = time.monotonic()
        self._in_flight = InFlightFrame(
            seq=frame.seq,
            frame=frame,
            wire_bytes=wire,
            gear_id=gear_id,
            rv=0,
            attempts=0,
            last_tx_time=0.0,
            raw_payload_len=raw_payload_len,
            raw_data=raw_data,
            was_fin=was_fin,
            created_time=now,
        )

    def _emit_state(self) -> None:
        if self.on_state_change is not None:
            self.on_state_change(self.state, self.peer_addr.format() if self.peer_addr else None)
        if self.on_status_update is not None:
            self.on_status_update(self.get_status())

    def _trace(self, msg: str) -> None:
        if self.on_trace is not None:
            self.on_trace(msg)

    def _check_tx_allowed(
        self,
        *,
        tx_kind: str,
        gear_id: str,
        carrier_hz: float,
        stream_id: int | None = None,
        is_interrogation_reply: bool = False,
    ) -> TxPolicyDecision:
        dec = evaluate_tx_policy(
            unattended=self.unattended,
            narrow_locked=self.narrow_locked,
            dial_hz=self.backend.get_dial_freq_hz(),
            has_live_cat=self.backend.has_live_cat_freq(),
            gear_id=gear_id,
            carrier_hz=carrier_hz,
            tx_kind=tx_kind,
            stream_id=stream_id,
            is_interrogation_reply=is_interrogation_reply,
        )
        if not dec.allowed:
            with self._lock:
                self.regulatory_blocks += 1
            self._trace(f"[REGULATORY] {dec.reason}")
            if self.logger is not None:
                self.logger.log_event(
                    "regulatory_block",
                    tx_kind=tx_kind,
                    gear=gear_id,
                    carrier_hz=round(carrier_hz, 1),
                    dial_freq_hz=self.backend.get_dial_freq_hz(),
                    reason=dec.reason,
                )
        return dec

    def _transmit_wire(
        self,
        wire_bytes: bytes,
        gear_id: str,
        seq_num: int,
        rv: int = 0,
        explicit_id: bool = False,
        label: str = "FRAME",
        carrier_hz: float = USB_CARRIER_HZ,
        stream_id: int | None = None,
    ) -> bool:
        lbl = label.upper()
        tx_kind = lbl.lower()
        if lbl in ("CONN_ACK", "SACK"):
            is_reply = True
        elif lbl in ("DATA", "DISCONNECT", "STREAM_RESUME"):
            is_reply = self.connect_originator == "remote"
        elif lbl == "ID_FRAME":
            is_reply = (self.connect_originator == "remote") or ((time.monotonic() - self._last_interrogation_mono) <= 600.0)
        else:
            is_reply = False
        # Inspect L2 header stream_id if not explicitly passed
        eff_stream_id = stream_id
        if eff_stream_id is None and len(wire_bytes) >= 4 and lbl in ("DATA", "DGRAM"):
            eff_stream_id = int(wire_bytes[3])
        dec = self._check_tx_allowed(
            tx_kind=tx_kind,
            gear_id=gear_id,
            carrier_hz=carrier_hz,
            stream_id=eff_stream_id,
            is_interrogation_reply=is_reply,
        )
        if not dec.allowed:
            return False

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
        return True

    def _transmit_beacon(self, bcn: PendingBeacon) -> bool:
        bcn_gear = "G0" if bcn.narrow_mode else "G1"
        dec = self._check_tx_allowed(
            tx_kind="beacon",
            gear_id=bcn_gear,
            carrier_hz=bcn.carrier_hz,
            is_interrogation_reply=False,
        )
        if not dec.allowed:
            return False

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
        return True

    def _pick_next_data_frame(self) -> tuple[L2Frame, str, bytes, bool] | None:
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
        return frame, gear.gear_id, raw_chunk, fin

    def _rechunk_in_flight_for_current_gear(self, inf: InFlightFrame) -> InFlightFrame | None:
        """Push unacked DATA bytes back to the stream head and re-chunk to fit the downshifted gear (#4)."""
        st = self._streams.get(inf.frame.stream_id)
        if st is None or not inf.raw_data:
            return None
        st.tx_buf[0:0] = inf.raw_data
        st.tx_offset = inf.frame.stream_offset
        self.bytes_tx_app = max(0, self.bytes_tx_app - len(inf.raw_data))
        if inf.was_fin:
            st.tx_closed = True
        self._in_flight = None
        nxt = self._pick_next_data_frame()
        if nxt is None:
            return None
        frm, g, raw_chunk, was_fin = nxt
        self._set_in_flight(frm, gear_id=g, raw_payload_len=len(raw_chunk), raw_data=raw_chunk, was_fin=was_fin)
        return self._in_flight

    def _probe_silent_peer(self) -> None:
        """Check a long-silent session peer with an empty DATA frame: a live peer SACKs it, a dead one frees us (#3)."""
        if self.state != "CONNECTED" or self.peer_addr is None or self._in_flight is not None:
            return  # an unanswered frame already in flight has the dead-peer watchdog running
        if (time.monotonic() - self._last_peer_rx_mono) < PEER_SILENT_PROBE_SEC:
            return
        if any(len(s.tx_buf) > 0 for s in self._streams.values()):
            return  # queued data is about to test the link anyway
        frame = L2Frame(
            ftype=FrameType.DATA,
            src=self.local_addr,
            dst=self.peer_addr,
            seq=self._alloc_seq(),
            stream_id=int(StreamID.RAW_CQ),
            flags=make_flags(),
        )
        self._set_in_flight(frame, gear_id=self.control_gear)
        assert self._in_flight is not None
        self._in_flight.is_probe = True
        self._trace(f"[L2] {self.peer_addr.format()} silent — probing before accepting other callers")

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

            # 2. Enforce § 97.119 periodic 10-minute ID timer (with backoff if regulatory-blocked)
            now = time.monotonic()
            with self._lock:
                if (
                    self.id_tracker.id_due_periodic()
                    and now >= self._id_retry_after
                    and not any(f.ftype == FrameType.ID_FRAME for f, _, _ in self._pending_control_tx)
                ):
                    self.send_station_id()

            # 3. Drain immediate control frames (SACK, CONN_ACK, STREAM_RESUME, ID_FRAME, DISCONNECT)
            ctrl_item: tuple[L2Frame, str, float] | None = None
            with self._lock:
                if self._pending_control_tx:
                    ctrl_item = self._pending_control_tx.pop(0)
            if ctrl_item is not None:
                frm, g, c_hz = ctrl_item
                is_id = frm.ftype in (FrameType.ID_FRAME, FrameType.DISCONNECT, FrameType.CONNECT, FrameType.CONN_ACK)
                sent_ctrl = self._transmit_wire(
                    pack_l2_frame(frm),
                    gear_id=g,
                    seq_num=frm.seq,
                    rv=0,
                    explicit_id=is_id,
                    label=frm.ftype.name,
                    carrier_hz=c_hz,
                )
                if not sent_ctrl and frm.ftype == FrameType.ID_FRAME:
                    # Avoid 20 Hz retry spam when CAT is offline and ID_FRAME is due
                    with self._lock:
                        self._id_retry_after = time.monotonic() + 5.0
                if frm.ftype == FrameType.DISCONNECT:
                    with self._lock:
                        if self.state == "DISCONNECTING":
                            self._reset_session_state()
                            self.state = "IDLE"
                            self.peer_addr = None
                            self.connect_originator = ""
                            self.session_carrier_hz = USB_CARRIER_HZ
                            self._restore_base_narrow_mode()
                            self._emit_state()
                return

            # 3b. Dead-peer watchdog MUST advance even while channel is continuously busy (#5),
            # starting ONLY when we actually have data waiting to transmit (never dropping healthy idle sessions!).
            now = time.monotonic()
            with self._lock:
                wants_tx = self.state in ("CONNECTING", "CONNECTED") and (
                    (self._in_flight is not None and not self._in_flight.is_probe)
                    or any(len(s.tx_buf) > 0 for s in self._streams.values())
                )
                if wants_tx and self.is_tx_held():
                    if self._busy_tx_wait_since <= 0.0:
                        self._busy_tx_wait_since = now
                    busy_dead_sec = max(self.max_link_timeouts * self.ack_timeout_sec * 2.0, self.ack_timeout_sec * 3.0)
                    if (now - self._busy_tx_wait_since) >= busy_dead_sec:
                        peer_s = self.peer_addr.format() if self.peer_addr else "peer"
                        self._trace(
                            f"[WATCHDOG] Peer {peer_s} unreachable while channel busy for {now - self._busy_tx_wait_since:.1f}s — auto-disconnecting to IDLE"
                        )
                        if self.logger is not None:
                            self.logger.log_event(
                                "dead_peer_busy_timeout",
                                peer=peer_s,
                                silent_sec=round(now - self._busy_tx_wait_since, 2),
                            )
                        self._reset_session_state()
                        self.state = "IDLE"
                        self.peer_addr = None
                        self.connect_originator = ""
                        self.session_carrier_hz = USB_CARRIER_HZ
                        self._restore_base_narrow_mode()
                        self._emit_state()
                        return
                else:
                    self._busy_tx_wait_since = 0.0

            # Listen-Before-Talk (LBT): hold off datagrams, beacons, and DATA while channel is busy!
            if self.is_tx_held():
                return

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
                    and not self.backend.is_rx_active()  # scheduled beacons never use the operator's busy override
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
            to_tx: tuple[bytes, str, int, int, bool, str, float] | None = None
            with self._lock:
                if self._in_flight is None:
                    nxt = self._pick_next_data_frame()
                    if nxt is not None:
                        frm, g, raw_chunk, was_fin = nxt
                        self._set_in_flight(frm, gear_id=g, raw_payload_len=len(raw_chunk), raw_data=raw_chunk, was_fin=was_fin)
                if self._in_flight is not None:
                    inf = self._in_flight
                    if inf.blocked_until > 0.0 and now < inf.blocked_until:
                        pass
                    elif inf.attempts == 0 or inf.nack_ready or (now - inf.last_tx_time) >= self.ack_timeout_sec:
                        probe_limit = min(PEER_PROBE_ATTEMPTS, self.max_harq_attempts)
                        probe_failed = inf.is_probe and inf.attempts >= probe_limit
                        if probe_failed or inf.attempts >= self.max_harq_attempts:
                            self._consecutive_link_timeouts += 1
                            min_gear_id = self.acm.ladder[self.acm.min_idx].gear_id
                            at_survival_floor = (inf.frame.ftype != FrameType.DATA) or (inf.gear_id == min_gear_id)
                            if probe_failed or (at_survival_floor and self._consecutive_link_timeouts >= self.max_link_timeouts):
                                # Dead-peer watchdog: only give up after probing the most robust survival gear (#4)!
                                peer_s = self.peer_addr.format() if self.peer_addr else "peer"
                                self._trace(
                                    f"[WATCHDOG] Peer {peer_s} unresponsive after {self._consecutive_link_timeouts} cycles (tried {inf.gear_id}) — auto-disconnecting to IDLE"
                                )
                                if self.logger is not None:
                                    self.logger.log_event(
                                        "dead_peer_timeout",
                                        peer=peer_s,
                                        cycles=self._consecutive_link_timeouts,
                                        last_gear=inf.gear_id,
                                    )
                                self._reset_session_state()
                                self.state = "IDLE"
                                self.peer_addr = None
                                self.connect_originator = ""
                                self.session_carrier_hz = USB_CARRIER_HZ
                                self._restore_base_narrow_mode()
                                self._emit_state()
                                return
                            # Exhausted HARQ attempts: step down ACM, re-chunk DATA to fit new gear, and retry fresh RV0 (#4)
                            new_gear = self.acm.update_from_feedback(acked=False)
                            if inf.frame.ftype == FrameType.DATA:
                                rechunked = self._rechunk_in_flight_for_current_gear(inf)
                                if rechunked is not None:
                                    inf = rechunked
                                else:
                                    inf.gear_id = new_gear
                                    inf.rv = 0
                                    inf.attempts = 0
                                    inf.nack_ready = False
                                    inf.peer_has_rv0 = False
                                    inf.had_harq_nack = False
                                    inf.frame.seq = self._alloc_seq()
                                    inf.seq = inf.frame.seq
                                    inf.wire_bytes = pack_l2_frame(inf.frame)
                            else:
                                # Control frame (e.g. CONNECT): drop to survival min_gear on final attempt if needed
                                inf.gear_id = min_gear_id if self._consecutive_link_timeouts >= (self.max_link_timeouts - 1) else self.control_gear
                                inf.rv = 0
                                inf.attempts = 0
                                inf.nack_ready = False
                                inf.peer_has_rv0 = False
                                inf.had_harq_nack = False
                                inf.frame.seq = self._alloc_seq()
                                inf.seq = inf.frame.seq
                                inf.wire_bytes = pack_l2_frame(inf.frame)
                        elif inf.nack_ready:
                            # Explicit HARQ NACK already set exact requested inf.rv (0..3, honoring next_rv=0 per #1)!
                            inf.nack_ready = False
                        elif inf.attempts > 0 and inf.frame.ftype == FrameType.DATA:
                            # Timeout without SACK (#1): if peer has not confirmed RV0 via NACK, send self-decodable
                            # RV3/RV0 instead of parity-only RV1 (fixes both lost RV0 and lost SACK in 1 retry!).
                            if not inf.peer_has_rv0:
                                inf.rv = 3 if inf.rv == 0 else 0
                            else:
                                inf.rv = 3 if inf.rv >= 2 else (inf.rv + 1)
                        if inf.is_probe and inf.attempts == probe_limit - 1:
                            # Last probe goes out at the most robust gear, so a faded peer is not mistaken for a dead one
                            inf.gear_id = self.acm.ladder[self.acm.min_idx].gear_id
                            inf.rv = 0
                        inf.attempts += 1
                        inf.last_tx_time = now
                        is_id = inf.frame.ftype in (FrameType.CONNECT, FrameType.DISCONNECT, FrameType.ID_FRAME)
                        to_tx = (
                            inf.wire_bytes,
                            inf.gear_id,
                            inf.seq,
                            inf.rv,
                            is_id,
                            inf.frame.ftype.name,
                            self.session_carrier_hz,
                        )

            if to_tx is not None:
                sent = self._transmit_wire(*to_tx)
                # Stamp post-TX time so ack_timeout measures pure peer turnaround (not our own TX duration!)
                with self._lock:
                    if not sent and self._in_flight is not None and self._in_flight.seq == to_tx[2]:
                        inf = self._in_flight
                        if inf.frame.ftype == FrameType.CONNECT:
                            # Unsolicited CONNECT blocked by regulatory policy — return cleanly to IDLE
                            self._reset_session_state()
                            self.state = "IDLE"
                            self.peer_addr = None
                            self.connect_originator = ""
                            self.session_carrier_hz = USB_CARRIER_HZ
                            self._restore_base_narrow_mode()
                            self._emit_state()
                        else:
                            # DATA blocked (e.g., temporary CAT dropout): KEEP queued and retry without losing bytes!
                            now_b = time.monotonic()
                            inf.attempts = max(0, inf.attempts - 1)
                            if inf.blocked_since <= 0.0:
                                inf.blocked_since = now_b
                            inf.blocked_until = now_b + 0.5
                            max_block_sec = max(self.max_link_timeouts * self.ack_timeout_sec * 2.0, 15.0)
                            if (now_b - inf.blocked_since) >= max_block_sec:
                                peer_s = self.peer_addr.format() if self.peer_addr else "peer"
                                self._trace(
                                    f"[REGULATORY] Session with {peer_s} aborted: TX remained blocked for {now_b - inf.blocked_since:.1f}s"
                                )
                                self._reset_session_state()
                                self.state = "IDLE"
                                self.peer_addr = None
                                self.connect_originator = ""
                                self.session_carrier_hz = USB_CARRIER_HZ
                                self._restore_base_narrow_mode()
                                self._emit_state()
                    elif self._in_flight is not None and self._in_flight.seq == to_tx[2]:
                        self._in_flight.blocked_until = 0.0
                        self._in_flight.blocked_since = 0.0
                        self._in_flight.last_tx_time = time.monotonic()

    def _reply_and_rec_gear(self, rx_res: HARQRxResult, use_narrow: bool, wide_reply: str) -> tuple[str, str]:
        """Pick (gear for our reply, TX gear to recommend to the peer) from how well we heard the peer's burst."""
        est, evm = rx_res.est_snr_db, rx_res.evm_db
        heard_narrow = rx_res.header is not None and rx_res.header.narrow_mode
        if use_narrow:
            if not heard_narrow:  # wide CONNECT to a narrow station: our narrow reply will arrive stronger
                est, evm = est + NARROW_SNR_OFFSET_DB, evm - NARROW_SNR_OFFSET_DB
            if est < NARROW_EST_SNR_FOR_N1_DB:
                return "G0", "G0"
            return "N1", recommend_narrow_gear_for_snr(est, evm)
        if heard_narrow:
            # G0 inside a wide session: the peer is in a deep fade until the narrow reading says G1 would work (#4)
            if est < NARROW_EST_SNR_FOR_G1_DB:
                return "G0", "G0"
            est, evm = est - NARROW_SNR_OFFSET_DB, evm + NARROW_SNR_OFFSET_DB
        return wide_reply, self.acm.recommend_gear_for_snr(est, evm)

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
        # A compact 25-byte SACK fits in a single G2 codeword (0.6 s) when a wide burst arrives at +8 dB or better
        fast_ok = (
            rx_res.est_snr_db >= 8.0
            and self.acm.max_idx >= 2
            and not (rx_res.header is not None and rx_res.header.narrow_mode)
        )
        ack_gear, rec_gear = self._reply_and_rec_gear(rx_res, use_narrow, "G2" if fast_ok else self.control_gear)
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
            rx = self.phy.decode_harq_baseband(pkt.samples, mode=pkt.mode_hint, carrier_hz=pkt.carrier_hz)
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
            # Only NACK frames from our actively connected peer (never random CQ/beacons or idle leftovers)
            with self._lock:
                peer = self.peer_addr if self.state == "CONNECTED" else None
                reply_slot = self.session_carrier_hz
            if peer is not None and rx.header.callsign == peer.callsign:
                self._send_sack(
                    peer,
                    ack_seq=rx.header.seq_num,
                    ok=False,
                    next_rv=rx.next_rv_needed,
                    rx_res=rx,
                    carrier_hz=reply_slot,
                )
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
                self._last_interrogation_mono = time.monotonic()
                force_n = rx.header.narrow_mode or self.narrow_only or self.narrow_locked
                if self.unattended:
                    dial_hz = self.backend.get_dial_freq_hz()
                    if not self.backend.has_live_cat_freq() or dial_hz is None:
                        force_n = True
                    elif not in_acds_wide_subband(dial_hz, pkt.carrier_hz, "G2"):
                        force_n = True
                self._send_sack(
                    frame.src,
                    ack_seq=frame.seq,
                    ok=True,
                    next_rv=0,
                    rx_res=rx,
                    reply_narrow=force_n,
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
            is_from_peer = self.peer_addr is not None and frame.src == self.peer_addr
            if is_from_peer:
                self._consecutive_link_timeouts = 0
                self._last_peer_rx_mono = time.monotonic()
                self._busy_tx_wait_since = 0.0
        if is_from_peer:
            # Skip busy hang timer when the signal just heard was our own session peer (#5)
            self.backend.notify_peer_frame_decoded()

        if frame.ftype == FrameType.ID_FRAME:
            if self.on_status_update is not None:
                self.on_status_update(self.get_status())
            return

        if frame.ftype == FrameType.CONNECT:
            if not addressed_to_us:
                return
            with self._lock:
                if not self.accept_inbound_connects:
                    return
                # Issue #3: Never let a third station hijack an active CONNECTING / CONNECTED session!
                if self.state in ("CONNECTED", "CONNECTING") and self.peer_addr is not None and frame.src != self.peer_addr:
                    self._trace(
                        f"[L2] Ignored CONNECT from {frame.src.format()}: already {self.state} with {self.peer_addr.format()}"
                    )
                    # ...but a lost DISCONNECT or crashed peer must not lock everyone else out
                    self._probe_silent_peer()
                    return

                # Bind connected narrow session to the slot where CONNECT arrived (#6); wide always uses 1500 Hz
                rx_slot_hz = float(pkt.carrier_hz) if rx.header.narrow_mode else USB_CARRIER_HZ
                is_dup_connect = (
                    self.state == "CONNECTED"
                    and self.peer_addr is not None
                    and frame.src == self.peer_addr
                    and self._last_connect_seq == frame.seq
                )

                # In --unattended mode, verify live CAT frequency and recalculate § 97.221(b) vs § 97.221(c)(2) on EVERY call
                if not is_dup_connect:
                    self._restore_base_narrow_mode()
                if self.unattended:
                    dial_hz = self.backend.get_dial_freq_hz()
                    if not self.backend.has_live_cat_freq() or dial_hz is None or dial_hz <= 0:
                        self.regulatory_blocks += 1
                        self._trace(
                            "[REGULATORY] Inbound CONNECT ignored in --unattended mode: "
                            "live CAT dial frequency is unknown or stale."
                        )
                        return
                    allow_wide = (
                        not self.narrow_locked
                        and not self._base_narrow_only
                        and not rx.header.narrow_mode
                        and in_acds_wide_subband(dial_hz, rx_slot_hz, "G1")
                    )
                    if not allow_wide:
                        if not in_acds_narrow_subband(dial_hz, rx_slot_hz, "N1"):
                            self.regulatory_blocks += 1
                            self._trace(
                                f"[REGULATORY] Inbound CONNECT ignored at {dial_hz / 1e6:.4f} MHz in --unattended mode: "
                                "outside US HF RTTY/data subbands authorized under § 97.221."
                            )
                            return
                        # Outside § 97.221(b): temporarily force 500 Hz narrow for this session (never sticks after QSY!)
                        self._session_forced_narrow = True
                        self.narrow_only = True
                        self.acm = ACMController(initial_gear="N1", min_gear="G0", max_gear="N3", narrow_only=True)
                        self.control_gear = "N1"
                elif self.narrow_only or self.narrow_locked or frame.is_narrow or (rx.header.narrow_mode and abs(rx_slot_hz - USB_CARRIER_HZ) > 50.0):
                    # If caller requested 500 Hz narrow (FLAG_NARROW or off-center slot), keep this session narrow!
                    if not self.narrow_only:
                        self._session_forced_narrow = True
                        self.narrow_only = True
                        self.acm = ACMController(initial_gear="N1", min_gear="G0", max_gear="N3", narrow_only=True)
                        self.control_gear = "N1"

                if not is_dup_connect:
                    # Issue #2: Reset all stream offsets/state cleanly at every new session start!
                    self._reset_session_state()
                self.backend.notify_peer_frame_decoded()
                self._last_interrogation_mono = time.monotonic()
                self._last_peer_rx_mono = self._last_interrogation_mono
                self.peer_addr = frame.src
                self.connect_originator = "remote"
                self.session_carrier_hz = rx_slot_hz
                self._last_connect_seq = frame.seq
                self.state = "CONNECTED"
                peer_comp = frame.meta.get("comp", ["zlib"])
                self.peer_supports_zstd = isinstance(peer_comp, list) and ("zstd" in peer_comp)
                p_caps = frame.meta.get("caps", [])
                self.peer_capabilities = [str(c) for c in p_caps] if isinstance(p_caps, list) else []
                reply_gear, rec_gear = self._reply_and_rec_gear(rx, self.narrow_only, self.control_gear)
                self.acm.update_from_feedback(peer_recommended_gear=rec_gear, acked=True, rv_used=0)
                reply = L2Frame(
                    ftype=FrameType.CONN_ACK,
                    src=self.local_addr,
                    dst=frame.src,
                    seq=self._alloc_seq(),
                    flags=make_flags(eot_id=True, narrow=self.narrow_only),
                    meta={
                        "ack_seq": frame.seq,
                        "snr": round(float(rx.est_snr_db), 2),
                        "evm": round(float(rx.evm_db), 2),
                        "rec_gear": rec_gear,
                        "comp": supported_comp_names(),
                        "caps": list(self.capabilities),
                    },
                )
                self._pending_control_tx.append((reply, reply_gear, self.session_carrier_hz))
                self._emit_state()
            return

        if frame.ftype == FrameType.CONN_ACK:
            if not addressed_to_us:
                return
            with self._lock:
                if (
                    self.state == "CONNECTING"
                    and self.peer_addr is not None
                    and frame.src == self.peer_addr
                    and self._in_flight is not None
                    and frame.meta.get("ack_seq") == self._in_flight.seq
                ):
                    self._in_flight = None
                    self.state = "CONNECTED"
                    if frame.is_narrow and not self.narrow_only:
                        # Responder requires 500 Hz narrow (e.g. --narrow-only or §97.221(c)(2) gateway): lock this session narrow
                        self._session_forced_narrow = True
                        self.narrow_only = True
                        self.acm = ACMController(initial_gear="N1", min_gear="G0", max_gear="N3", narrow_only=True)
                        self.control_gear = "N1"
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
            if not addressed_to_us:
                return
            with self._lock:
                # Issue #3: Ignore DISCONNECT from any third station (or while IDLE)
                if self.state == "IDLE" or self.peer_addr is None or frame.src != self.peer_addr:
                    self._trace(f"[L2] Ignored DISCONNECT from {frame.src.format()} (not active peer)")
                    return
                if self.id_tracker.id_due_eot():
                    self.send_station_id(f"DE {self.local_addr.format()} 73")
                self._reset_session_state()
                self.state = "IDLE"
                self.peer_addr = None
                self.connect_originator = ""
                self.session_carrier_hz = USB_CARRIER_HZ
                self._restore_base_narrow_mode()
                self._emit_state()
            return

        if frame.ftype == FrameType.STREAM_RESUME:
            if not addressed_to_us:
                return
            rx_off = int(frame.meta.get("rx_offset", 0))
            with self._lock:
                if self.state != "CONNECTED" or self.peer_addr is None or frame.src != self.peer_addr:
                    return
                st = self.open_stream(frame.stream_id)
                st.tx_offset = rx_off
                st.tx_acked_offset = rx_off
                st.tx_buf.clear()
                reply_slot = self.session_carrier_hz
            if self.on_stream_resume_req is not None:
                self.on_stream_resume_req(frame.stream_id, rx_off)
            self._send_sack(frame.src, ack_seq=frame.seq, ok=True, next_rv=0, rx_res=rx, carrier_hz=reply_slot)
            return

        if frame.ftype == FrameType.SACK:
            if not addressed_to_us:
                return
            ack_seq = int(frame.meta.get("ack_seq", -1))
            ok = bool(frame.meta.get("ok", False))
            next_rv = int(frame.meta.get("next_rv", 0))
            peer_snr = frame.meta.get("snr")
            peer_evm = frame.meta.get("evm")
            rec_gear = frame.meta.get("rec_gear")
            dgram_ack_evt: dict[str, Any] | None = None
            with self._lock:
                inf = self._in_flight
                if inf is not None and inf.seq == ack_seq and self.peer_addr is not None and frame.src == self.peer_addr:
                    if ok:
                        # If a single lost burst/SACK forced a self-decodable RV3 retry (with zero NACKs),
                        # treat as RV1-equivalent hold rather than falsely stepping down ACM at high SNR (#1).
                        rv_used = 1 if (inf.attempts > 1 and not inf.had_harq_nack and inf.rv == 3) else inf.rv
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
                        # Type-II IR-HARQ repair requested! Honor exact requested RV0..RV3 (#1: do NOT clamp next_rv=0 to 1!)
                        inf.rv = max(0, min(3, next_rv))
                        inf.peer_has_rv0 = inf.rv >= 1
                        inf.had_harq_nack = True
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
            if not addressed_to_us:
                return
            with self._lock:
                # Issue #3: Ignore DATA from any station other than the active session peer
                if self.state != "CONNECTED" or self.peer_addr is None or frame.src != self.peer_addr:
                    return
                reply_slot = self.session_carrier_hz
            # Always ACK valid DATA frames (even duplicates if our previous SACK was lost!)
            self._send_sack(frame.src, ack_seq=frame.seq, ok=True, next_rv=0, rx_res=rx, carrier_hz=reply_slot)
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

                # Never let an incoming frame overwrite the local application's stream settings
                st = self._streams.get(frame.stream_id) or self.open_stream(frame.stream_id, urgent=frame.is_urgent)
                off = frame.stream_offset
                if st.rx_closed and off == 0:
                    # Fresh transfer starting on a previously completed stream (e.g. second file on Stream #2)
                    st.rx_offset = 0
                    st.rx_closed = False
                    st.rx_ooo.clear()
                # A re-chunked retry (#4) can start inside data we already have: keep only its new part
                # (or just its FIN, when every byte already arrived in an earlier frame without one).
                skip = st.rx_offset - off
                if 0 < skip < len(raw_data) or (skip == len(raw_data) > 0 and frame.is_fin and not st.rx_closed):
                    raw_data = raw_data[skip:]
                    off = st.rx_offset
                if off >= st.rx_offset and (raw_data or frame.is_fin):  # empty frames without FIN are liveness probes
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
