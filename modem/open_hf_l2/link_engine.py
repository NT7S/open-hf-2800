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
import threading
import time
from typing import Any, Callable
import numpy as np

from .acm import ACMController, GEAR_LADDER
from .callsign import CallsignAddress, StationIDTracker
from .cbor_codec import COMP_NONE, compress_payload, decompress_payload, has_zstd, supported_comp_names
from .frames import FrameType, L2Frame, make_flags, pack_l2_frame, unpack_l2_frame
from .phy_bridge import HARQPhyModem, HARQRxResult
from .rig_io import BaseRigBackend, RxBurstPacket
from .telemetry import FieldTrialLogger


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
    ) -> None:
        self.local_addr = CallsignAddress.parse(callsign)
        self.backend = backend
        self.phy = phy or HARQPhyModem()
        self.logger = logger
        self.capabilities: list[str] = list(capabilities) if capabilities is not None else ["chat", "file"]
        self.peer_capabilities: list[str] = []
        self.acm = ACMController(initial_gear=initial_gear, min_gear=min_gear, max_gear=max_gear)
        self.control_gear = control_gear
        self.ack_timeout_sec = float(ack_timeout_sec)
        self.max_harq_attempts = int(max_harq_attempts)
        self.max_link_timeouts = max(1, int(max_link_timeouts))
        self.id_tracker = StationIDTracker(self.local_addr.format(), max_interval_sec=id_interval_sec)

        self._lock = threading.RLock()
        self.state: str = "IDLE"  # IDLE, CONNECTING, CONNECTED, DISCONNECTING
        self.peer_addr: CallsignAddress | None = None
        self.peer_supports_zstd: bool = False  # Negotiated in CONNECT / CONN_ACK for Python 3.10-3.14 interop
        self._next_seq: int = 1
        self._in_flight: InFlightFrame | None = None
        self._consecutive_link_timeouts: int = 0
        self._streams: dict[int, StreamState] = {}
        self._rx_delivered_seqs: set[int] = set()
        self._pending_control_tx: list[tuple[L2Frame, str]] = []
        self._pending_dgrams_tx: list[tuple[L2Frame, str]] = []

        # Telemetry counters
        self.last_rx_snr_db: float | None = None
        self.last_rx_evm_db: float | None = None
        self.last_rx_cfo_hz: float = 0.0
        self.last_hum_freq_hz: float = 0.0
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
        self.on_state_change: Callable[[str, str | None], None] | None = None
        self.on_status_update: Callable[[dict[str, Any]], None] | None = None
        self.on_stream_resume_req: Callable[[int, int], None] | None = None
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
            self.state = "CONNECTING"
            self._rx_delivered_seqs.clear()
            self._in_flight = None
            self._consecutive_link_timeouts = 0
            if initial_gear:
                self.acm = ACMController(initial_gear=initial_gear, min_gear=GEAR_LADDER[self.acm.min_idx].gear_id, max_gear=GEAR_LADDER[self.acm.max_idx].gear_id)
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
            self._pending_control_tx.append((frame, self.control_gear))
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
            self._pending_control_tx.append((frame, self.control_gear))

    def send_datagram(self, dst_callsign: str, payload: bytes, gear_id: str | None = None, stream_id: int = 0) -> None:
        """Send a best-effort FEC-only datagram (CQ, beacon, APRS/telemetry, Codec2 — zero ARQ)."""
        with self._lock:
            dst = CallsignAddress.parse(dst_callsign)
            frame = L2Frame(
                ftype=FrameType.DGRAM,
                src=self.local_addr,
                dst=dst,
                seq=self._alloc_seq(),
                stream_id=stream_id,
                flags=make_flags(eot_id=True),
                payload=payload,
            )
            g = gear_id or self.control_gear
            self._pending_dgrams_tx.append((frame, g))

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
            self._pending_control_tx.append((frame, self.control_gear))

    def get_status(self) -> dict[str, Any]:
        with self._lock:
            tx_q_bytes = sum(len(s.tx_buf) for s in self._streams.values())
            g = self.acm.current_gear
            return {
                "callsign": self.local_addr.format(),
                "state": self.state,
                "peer": self.peer_addr.format() if self.peer_addr else None,
                "tx_gear": g.gear_id,
                "tx_bps": g.net_bps,
                "rx_snr_db": round(self.last_rx_snr_db, 2) if self.last_rx_snr_db is not None else None,
                "rx_evm_db": round(self.last_rx_evm_db, 2) if self.last_rx_evm_db is not None else None,
                "rx_cfo_hz": round(self.last_rx_cfo_hz, 2),
                "hum_freq_hz": round(self.last_hum_freq_hz, 2),
                "tx_queue_bytes": tx_q_bytes,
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
                "capabilities": list(self.capabilities),
                "peer_capabilities": list(self.peer_capabilities),
                "id_count": self.id_tracker.id_count,
                "id_due_in_sec": round(self.id_tracker.seconds_until_id_due(), 1),
            }

    def is_tx_idle(self) -> bool:
        with self._lock:
            return (
                self._in_flight is None
                and not self._pending_control_tx
                and not self._pending_dgrams_tx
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
    ) -> None:
        tx_res = self.phy.encode_harq_burst(
            payload=wire_bytes,
            gear_id=gear_id,
            callsign=self.local_addr.callsign,
            seq_num=seq_num,
            rv=rv,
        )
        self.frames_tx += 1
        self.bytes_tx_wire += len(wire_bytes)
        if rv > 0:
            self.harq_repairs_tx += 1
        self.id_tracker.record_tx(included_explicit_id=explicit_id)
        self._trace(f"[TX] {label} seq={seq_num} gear={gear_id} rv={rv} ({len(wire_bytes)} B, {tx_res.duration_sec:.2f}s)")
        if self.logger is not None:
            self.logger.log_event(
                "tx",
                ftype=label,
                seq=seq_num,
                gear=gear_id,
                rv=rv,
                wire_bytes=len(wire_bytes),
                dur_sec=round(tx_res.duration_sec, 3),
                obw99_hz=round(tx_res.spectrum.obw_99_hz, 1),
                papr_db=round(tx_res.papr_999_db, 2),
            )
        self.backend.transmit(tx_res.baseband_iq, tx_res.usb_audio)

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
            ctrl_item: tuple[L2Frame, str] | None = None
            with self._lock:
                if self._pending_control_tx:
                    ctrl_item = self._pending_control_tx.pop(0)
            if ctrl_item is not None:
                frm, g = ctrl_item
                is_id = frm.ftype in (FrameType.ID_FRAME, FrameType.DISCONNECT, FrameType.CONNECT, FrameType.CONN_ACK)
                self._transmit_wire(pack_l2_frame(frm), gear_id=g, seq_num=frm.seq, rv=0, explicit_id=is_id, label=frm.ftype.name)
                if frm.ftype == FrameType.DISCONNECT:
                    with self._lock:
                        self.state = "IDLE"
                        self.peer_addr = None
                        self._emit_state()
                return

            # 4. Drain best-effort FEC-only datagrams (when no ARQ frame is actively waiting)
            dgram_item: tuple[L2Frame, str] | None = None
            with self._lock:
                if self._in_flight is None and self._pending_dgrams_tx:
                    dgram_item = self._pending_dgrams_tx.pop(0)
            if dgram_item is not None:
                frm, g = dgram_item
                self._transmit_wire(pack_l2_frame(frm), gear_id=g, seq_num=frm.seq, rv=0, explicit_id=True, label="DGRAM")
                return

            # 5. Schedule next reliable DATA frame or retransmit/timeout active in-flight frame
            # Hold off TX if an incoming RF burst (e.g. peer SACK/CONN_ACK) is actively arriving!
            if self.backend.is_rx_active():
                return

            to_tx: tuple[bytes, str, int, int, bool, str] | None = None
            now = time.monotonic()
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

    def _send_sack(self, dst: CallsignAddress, ack_seq: int, ok: bool, next_rv: int, rx_res: HARQRxResult) -> None:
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
            self._pending_control_tx.append((sack, ack_gear))

    def _handle_rx_packet(self, pkt: RxBurstPacket) -> None:
        if pkt.is_baseband:
            rx = self.phy.decode_harq_baseband(pkt.samples, mode="auto")
            rx_peak = float(np.max(np.abs(pkt.samples))) if len(pkt.samples) else 0.0
            rx_rms = float(np.sqrt(np.mean(np.abs(pkt.samples) ** 2))) if len(pkt.samples) else 0.0
        else:
            rx = self.phy.decode_harq_usb_audio(pkt.samples, fs_audio=pkt.fs_hz, mode="auto")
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
            if rx.hum_freq_hz > 0.0:
                self.last_hum_freq_hz = rx.hum_freq_hz
            if rx.harq_combined and rx.payload_ok:
                self.harq_repairs_rx += 1

        # Case A: Header decoded cleanly, but Payload CRC-32 FAILED -> Type-II IR-HARQ NACK!
        if not rx.payload_ok:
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
            f"({rx.header.gear_id} seq={frame.seq} rv={rx.rv}{comb_s}) | "
            f"SNR={rx.est_snr_db:+.1f}dB EVM={rx.evm_db:.1f}dB CFO={rx.total_cfo_hz:+.1f}Hz peak={rx_peak:.3f}{hum_s}"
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
                gear=rx.header.gear_id,
                seq=frame.seq,
                rv=rx.rv,
                harq_rvs=rx.harq_rv_count,
                payload_bytes=len(rx.payload),
                snr_db=round(rx.est_snr_db, 2),
                evm_db=round(rx.evm_db, 2),
                cfo_hz=round(rx.total_cfo_hz, 2),
                sro_ppm=round(rx.sro_ppm, 1),
                hum_hz=round(rx.hum_freq_hz, 2),
                hum_gain_db=round(rx.hum_gain_db, 2),
                rx_peak=round(rx_peak, 4),
                rx_rms=round(rx_rms, 4),
            )

        # Filter addressing: accept frames addressed to us or broadcast CQ
        addressed_to_us = (frame.dst.callsign == self.local_addr.callsign and frame.dst.ssid == self.local_addr.ssid)
        if not addressed_to_us and not frame.dst.broadcast:
            return

        with self._lock:
            self.frames_rx += 1
            if self.peer_addr is not None and frame.src.callsign == self.peer_addr.callsign:
                self._consecutive_link_timeouts = 0

        if frame.ftype == FrameType.DGRAM:
            if self.on_dgram_rx is not None:
                self.on_dgram_rx(frame.src, frame.stream_id, frame.payload, rx.est_snr_db)
            if self.on_status_update is not None:
                self.on_status_update(self.get_status())
            return

        if frame.ftype == FrameType.ID_FRAME:
            if self.on_status_update is not None:
                self.on_status_update(self.get_status())
            return

        if frame.ftype == FrameType.CONNECT:
            with self._lock:
                self.peer_addr = frame.src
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
                self._pending_control_tx.append((reply, self.control_gear))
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
