"""Regression tests for Issue #36/#35: fast preamble acquisition, MultiSlot scheduling,
SoundDeviceBackend RX queue backpressure/drop telemetry, and scale-invariant SNR floor.
"""

from __future__ import annotations

import os
from pathlib import Path
import queue
import sys
import threading
import types
import unittest
from unittest import mock
import numpy as np

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "modem", _REPO_ROOT / "bench", _REPO_ROOT / "sim"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_l2 import rig_io  # noqa: E402
from open_hf_l2.phy_bridge import HARQPhyModem  # noqa: E402
from open_hf_l2.rig_io import AUDIO_FS_HZ, MultiSlotBurstDetector, SoundDeviceBackend, StreamingBurstDetector  # noqa: E402

_SLOTS = (600.0, 1150.0, 1700.0, 2250.0)

# Deterministic RX CPU cost model (#36). Per-operation cost in ms on the reference desktop where the #36
# branch was profiled; the simulated clock advances by cost * slowdown, never by wall-clock time, so the
# result is identical on fast CI runners, slow laptops and loaded VMs. Field reports implied the #35/#36
# machines run the scanner ~2.5-3x slower than the reference.
_REF_COST_MS = {
    "push": 0.85,  # per 50 ms block: append, busy detector, 6 detector buffers (all idle scans shed)
    "wide_scan": 9.3,  # acquire_preamble(narrow_mode=False) over the 0.75 s tail
    "narrow_scan": 17.3,  # acquire_preamble(narrow_mode=True) over 1.55 s incl. pass-2 segmented fallback
    "baseband_per_sec": 2.2,  # usb_audio_to_baseband per second of 48 kHz input
    "decode_wide": 15.0,  # G2 decode, charged to the same core (worst case: single-vCPU VM, #35)
    "decode_narrow": 79.0,  # N1 decode
}


def _simulate_realtime_rx(
    stream: np.ndarray,
    slowdown_x: float,
    scan_interval_sec: float = 0.25,
    stalls: tuple[tuple[float, float], ...] = (),
) -> tuple[int, int, int, list]:
    """Replay `stream` through MultiSlot RX as SoundDeviceBackend would, on a simulated CPU `slowdown_x` slower.

    Returns (dropped_blocks, max_backlog_blocks, shed_blocks, packets). The 256-block queue and shed threshold
    are the backend's own; detector decisions are the real code, only time is simulated. `stalls` lists
    (start_sec, length_sec) windows where the RX thread gets no CPU at all (AV scan, driver hiccup, GC).
    """
    pending_stalls = sorted(stalls)
    det = MultiSlotBurstDetector(fs_audio=AUDIO_FS_HZ, narrow_slots_hz=_SLOTS, scan_interval_sec=scan_interval_sec)
    cost_ms = [0.0]
    real_acq = rig_io.acquire_preamble
    real_bb = rig_io.usb_audio_to_baseband

    def _acq(*args, **kwargs):
        cost_ms[0] += _REF_COST_MS["narrow_scan" if kwargs.get("narrow_mode") else "wide_scan"]
        return real_acq(*args, **kwargs)

    def _bb(audio, *args, **kwargs):
        cost_ms[0] += _REF_COST_MS["baseband_per_sec"] * len(audio) / AUDIO_FS_HZ
        return real_bb(audio, *args, **kwargs)

    blk_n = int(0.05 * AUDIO_FS_HZ)
    raw_q: queue.Queue[np.ndarray] = queue.Queue(maxsize=256)
    n_blocks = len(stream) // blk_n
    produced = 0
    sim_time = 0.0
    drops = max_q = shed_n = 0
    pkts: list = []
    with mock.patch.object(rig_io, "acquire_preamble", _acq), mock.patch.object(rig_io, "usb_audio_to_baseband", _bb):
        while produced < n_blocks or not raw_q.empty():
            while produced < n_blocks and produced * 0.05 <= sim_time + 1e-9:
                try:
                    raw_q.put_nowait(stream[produced * blk_n : (produced + 1) * blk_n])
                except queue.Full:
                    drops += 1
                produced += 1
            if raw_q.empty():
                if produced < n_blocks:
                    sim_time = produced * 0.05
                    continue
                break
            blk = raw_q.get_nowait()
            depth = raw_q.qsize()
            max_q = max(max_q, depth)
            shed = depth >= rig_io._RX_SHED_BLOCKS_SOUNDDEVICE
            shed_n += int(shed)
            cost_ms[0] = _REF_COST_MS["push"]
            out = det.push(blk, skip_idle_scan=shed)
            for p in out:
                cost_ms[0] += _REF_COST_MS["decode_narrow" if p.mode_hint == "narrow" else "decode_wide"]
            sim_time += cost_ms[0] * slowdown_x / 1000.0
            while pending_stalls and pending_stalls[0][0] <= sim_time:
                sim_time = max(sim_time, pending_stalls[0][0]) + pending_stalls.pop(0)[1]
            pkts.extend(out)
    return drops, max_q, shed_n, pkts


def _count_decoded(pkts: list) -> int:
    return sum(
        1
        for p in pkts
        if HARQPhyModem().decode_harq_usb_audio(p.samples, fs_audio=p.fs_hz, mode=p.mode_hint, carrier_hz=p.carrier_hz).payload_ok
    )


def _shift_ssb(audio: np.ndarray, cfo_hz: float, fs: float = AUDIO_FS_HZ) -> np.ndarray:
    n = len(audio)
    s = np.fft.fft(audio)
    h = np.zeros(n, dtype=np.float64)
    h[0] = 1.0
    h[1 : (n + 1) // 2] = 2.0
    if n % 2 == 0:
        h[n // 2] = 1.0
    analytic = np.fft.ifft(s * h)
    t = np.arange(n, dtype=np.float64) / fs
    return np.real(analytic * np.exp(2j * np.pi * cfo_hz * t))


class TestRxQueueAndScannerFixes(unittest.TestCase):
    def test_multislot_wide_and_narrow_staggered_coverage(self) -> None:
        """Staggered MultiSlotBurstDetector catches both wide (+15.5 Hz CFO) and all 5 narrow slots."""
        rng = np.random.default_rng(101)
        modem = HARQPhyModem()

        # Wide G2 burst with +15.5 Hz CFO and heavy ALC compression (matching #36 K5CG->K5MMI)
        tx_w = modem.encode_harq_burst(b"CQ CQ OPEN-HF-2800 EM13pb" + b"X" * 22, gear_id="G2", callsign="K5CG", seq_num=2778)
        clipped = np.clip(tx_w.usb_audio * 4.0, -1.0, 1.0) * 0.05
        sig_w = _shift_ssb(clipped, 15.5)
        for lead_sec in (0.55, 0.72, 1.08, 1.33):
            det = MultiSlotBurstDetector(fs_audio=AUDIO_FS_HZ, narrow_slots_hz=(600.0, 1150.0, 1700.0, 2250.0))
            lead = int(lead_sec * AUDIO_FS_HZ)
            tail = int(1.5 * AUDIO_FS_HZ)
            stream = np.concatenate([np.zeros(lead), sig_w, np.zeros(tail)]) + rng.normal(0, 0.0015, lead + len(sig_w) + tail)
            pkts = []
            for i in range(0, len(stream), 2400):
                pkts.extend(det.push(stream[i : i + 2400]))
            decoded = [
                HARQPhyModem().decode_harq_usb_audio(p.samples, fs_audio=p.fs_hz, mode=p.mode_hint, carrier_hz=p.carrier_hz)
                for p in pkts
            ]
            self.assertTrue(any(r.payload_ok for r in decoded), f"Wide G2 missed at lead_sec={lead_sec}")

        # Narrow N1 across all 5 active narrow slots (4 configured + 1500 Hz anchor)
        for slot_hz in (600.0, 1150.0, 1700.0, 2250.0, 1500.0):
            tx_n = modem.encode_harq_burst(b"CQ NARROW SLOT", gear_id="N1", callsign="K5MMI", seq_num=42, carrier_hz=slot_hz)
            det = MultiSlotBurstDetector(fs_audio=AUDIO_FS_HZ, narrow_slots_hz=(600.0, 1150.0, 1700.0, 2250.0))
            lead = int(rng.uniform(0.6, 1.6) * AUDIO_FS_HZ)
            tail = int(2.2 * AUDIO_FS_HZ)
            sig_n = _shift_ssb(tx_n.usb_audio * 0.05, 18.0)
            stream = np.concatenate([np.zeros(lead), sig_n, np.zeros(tail)]) + rng.normal(0, 0.0015, lead + len(sig_n) + tail)
            pkts = []
            for i in range(0, len(stream), 2400):
                pkts.extend(det.push(stream[i : i + 2400]))
            decoded = [
                HARQPhyModem().decode_harq_usb_audio(p.samples, fs_audio=p.fs_hz, mode=p.mode_hint, carrier_hz=p.carrier_hz)
                for p in pkts
            ]
            self.assertTrue(any(r.payload_ok for r in decoded), f"Narrow N1 missed on slot {slot_hz} Hz")

    @classmethod
    def _wide_narrow_traffic(cls) -> tuple[np.ndarray, int]:
        """24 s of noise carrying 3 clipped Wide G2 bursts (+15.5 Hz CFO, #36) and 2 Narrow N1 bursts."""
        if not hasattr(cls, "_traffic"):
            rng = np.random.default_rng(202)
            modem = HARQPhyModem()
            tx_w = modem.encode_harq_burst(b"CQ CQ OPEN-HF-2800 EM13pb" + b"X" * 22, gear_id="G2", callsign="K5CG", seq_num=2778)
            sig_w = _shift_ssb(np.clip(tx_w.usb_audio * 4.0, -1.0, 1.0) * 0.05, 15.5)
            tx_n = modem.encode_harq_burst(b"CQ NARROW SLOT", gear_id="N1", callsign="K5MMI", seq_num=42, carrier_hz=1150.0)
            sig_n = _shift_ssb(tx_n.usb_audio * 0.05, 18.0)
            stream = rng.normal(0, 0.0015, int(24.0 * AUDIO_FS_HZ))
            bursts = [(6.0, sig_w), (8.5, sig_w), (11.0, sig_w), (14.0, sig_n), (19.0, sig_n)]
            for t0, sig in bursts:
                i0 = int(t0 * AUDIO_FS_HZ)
                stream[i0 : i0 + len(sig)] += sig
            cls._traffic = (stream, len(bursts))
        return cls._traffic

    def test_throttled_cpu_realtime_queue_no_drops(self) -> None:
        """Issue #36/#35 regression: at the field machines' ~3x slowdown RX keeps up without shedding; at 6x
        backpressure engages (decode + scan spikes) but no audio is dropped and at most one burst is lost.

        Deterministic: costs come from _REF_COST_MS, not wall-clock timing, so this cannot flake on slow CI.
        """
        stream, n_bursts = self._wide_narrow_traffic()
        for slowdown_x, max_backlog, min_ok in ((3.0, rig_io._RX_SHED_BLOCKS_SOUNDDEVICE, n_bursts), (6.0, 32, n_bursts - 1)):
            drops, max_q, _shed, pkts = _simulate_realtime_rx(stream, slowdown_x)
            self.assertEqual(drops, 0, f"RX queue dropped {drops} blocks at {slowdown_x}x (max_q={max_q})")
            self.assertLess(max_q, max_backlog, f"RX backlog too large at {slowdown_x}x: {max_q}/256")
            self.assertGreaterEqual(_count_decoded(pkts), min_ok, f"bursts lost at {slowdown_x}x")

    def test_cpu_overload_and_stalls_never_drop_audio(self) -> None:
        """Backpressure invariants (#36): far beyond real time (16x) and through repeated 0.8 s CPU stalls (AV scan,
        driver hiccup) at the field machines' 3x slowdown, the RX queue stays bounded with zero audio loss.

        Burst recovery under sustained overload is chaotic for any shed policy (audio scrolls past unscanned while
        the backlog drains), so only progress is asserted at 16x; the stall case must recover nearly every burst.
        """
        stream, n_bursts = self._wide_narrow_traffic()
        drops, max_q, shed_n, pkts = _simulate_realtime_rx(stream, 16.0)
        self.assertEqual(drops, 0, f"audio dropped under 16x overload (max_q={max_q})")
        self.assertGreater(shed_n, 0, "16x overload never engaged backpressure; the cost model is too light")
        self.assertLess(max_q, 64, f"backpressure failed to bound the RX backlog: {max_q}/256")
        self.assertGreaterEqual(_count_decoded(pkts), 1, "RX made no progress under overload")

        stalls = tuple((t0 + 0.3, 0.8) for t0 in range(4, 23, 2))
        drops, max_q, shed_n, pkts = _simulate_realtime_rx(stream, 3.0, stalls=stalls)
        self.assertEqual(drops, 0, f"audio dropped through CPU stalls (max_q={max_q})")
        self.assertGreater(shed_n, 0)
        self.assertLess(max_q, 64)
        self.assertGreaterEqual(_count_decoded(pkts), n_bursts - 1, "bursts lost after short CPU stalls")

    def test_narrow_stagger_clamped_to_scan_interval(self) -> None:
        """Staggered narrow scans (every 2nd tick) must never exceed the ~0.83 s narrow coverage window."""
        for interval, expect_every in ((0.25, 2), (0.35, 2), (0.40, 1), (0.50, 1)):
            d = StreamingBurstDetector(fs_audio=AUDIO_FS_HZ, scan_interval_sec=interval, check_narrow_every=2)
            self.assertEqual(d.check_narrow_every, expect_every, f"scan_interval_sec={interval}")
            ms = MultiSlotBurstDetector(fs_audio=AUDIO_FS_HZ, narrow_slots_hz=_SLOTS, scan_interval_sec=interval)
            for nd in ms._detectors:
                if nd.enable_narrow:
                    self.assertLessEqual(nd.check_narrow_every * interval, 0.75 + 1e-9)
                    self.assertLess(nd._scan_count, nd.check_narrow_every)

        # Functional: at a 0.5 s scan interval every narrow burst phase must still be caught.
        modem = HARQPhyModem()
        tx_n = modem.encode_harq_burst(b"CQ NARROW SLOT", gear_id="N1", callsign="K5MMI", seq_num=43, carrier_hz=1150.0)
        sig_n = _shift_ssb(tx_n.usb_audio * 0.05, -12.0)
        rng = np.random.default_rng(404)
        for lead_sec in np.arange(0.60, 1.65, 0.15):
            det = MultiSlotBurstDetector(fs_audio=AUDIO_FS_HZ, narrow_slots_hz=_SLOTS, scan_interval_sec=0.5)
            lead = int(lead_sec * AUDIO_FS_HZ)
            tail = int(2.2 * AUDIO_FS_HZ)
            stream = np.concatenate([np.zeros(lead), sig_n, np.zeros(tail)]) + rng.normal(0, 0.0015, lead + len(sig_n) + tail)
            pkts = []
            for i in range(0, len(stream), 2400):
                pkts.extend(det.push(stream[i : i + 2400]))
            self.assertGreaterEqual(_count_decoded(pkts), 1, f"narrow N1 missed at scan_interval 0.5 s, lead={lead_sec:.2f}s")

    def test_sounddevice_queue_drop_warning_and_backpressure_shed(self) -> None:
        """SoundDeviceBackend logs rx_queue_overflow when full and sheds idle scans under backlog."""
        orig_sd = sys.modules.get("sounddevice")
        fake = types.ModuleType("sounddevice")

        class _FakeInputStream:
            def __init__(self, **kwargs):
                self.cb = kwargs["callback"]

            def start(self) -> None:
                pass

            def stop(self) -> None:
                pass

            def close(self) -> None:
                pass

        fake.InputStream = _FakeInputStream  # type: ignore[attr-defined]
        fake.stop = lambda: None  # type: ignore[attr-defined]
        sys.modules["sounddevice"] = fake
        backend = None
        try:
            backend = SoundDeviceBackend(input_device=None, output_device=None)
            warnings: list[tuple[str, dict]] = []
            backend.on_audio_warning = lambda kind, info: warnings.append((kind, info))

            # Pause consumer by replacing _raw_rx_q with a tiny full queue to test drop accounting
            tiny_q: queue.Queue[np.ndarray] = queue.Queue(maxsize=1)
            tiny_q.put_nowait(np.zeros(2400, dtype=np.float64))
            orig_q = backend._raw_rx_q
            backend._raw_rx_q = tiny_q
            cb_thread_warnings: list[str] = []
            backend.on_audio_warning = lambda kind, info: (
                warnings.append((kind, info)),
                cb_thread_warnings.append(kind) if threading.current_thread() is cb_thread else None,
            )
            cb_thread = threading.current_thread()
            backend._audio_callback(np.zeros((2400, 1), dtype=np.float32), 2400, None, None)
            backend._raw_rx_q = orig_q

            self.assertEqual(backend.rx_queue_drops, 1)
            # The real-time callback only counts; it must not call the (lock + file I/O) warning sink itself.
            self.assertEqual(cb_thread_warnings, [], "audio callback invoked on_audio_warning directly")
            cb_thread = None
            backend._report_rx_health_events()  # what the RX worker thread does every loop
            self.assertTrue(any(k == "rx_queue_overflow" for k, _ in warnings))
            n_warn = len(warnings)
            backend._report_rx_health_events()  # nothing new -> nothing re-emitted
            self.assertEqual(len(warnings), n_warn)
            health = backend.rx_health()
            self.assertEqual(health["rx_audio_drops"], 1)
            self.assertIn("rx_queue_depth", health)
            self.assertIn("rx_scans_shed", health)

            # Verify OpenHFLinkEngine.get_status() propagates rx_health fields for the GUI HUD
            from open_hf_l2.link_engine import OpenHFLinkEngine

            eng = OpenHFLinkEngine("NT7S", backend)
            st = eng.get_status()
            self.assertEqual(st["rx_audio_drops"], 1)
            self.assertIn("rx_queue_depth", st)
            self.assertIn("rx_scans_shed", st)

            # Verify skip_idle_scan=True still preserves active burst capture without dropping samples
            det = StreamingBurstDetector(fs_audio=AUDIO_FS_HZ)
            modem = HARQPhyModem()
            tx = modem.encode_harq_burst(b"ACTIVE BURST TEST", gear_id="G2", callsign="NT7S", seq_num=7)
            stream = np.concatenate([np.zeros(24000), tx.usb_audio * 0.05, np.zeros(48000)])
            pkts = []
            for i in range(0, len(stream), 2400):
                # Once active, force skip_idle_scan=True on every chunk to prove active capture completes!
                pkts.extend(det.push(stream[i : i + 2400], skip_idle_scan=det._active))
            self.assertEqual(len(pkts), 1)
            rx = HARQPhyModem().decode_harq_usb_audio(pkts[0].samples, fs_audio=pkts[0].fs_hz)
            self.assertTrue(rx.payload_ok)
        finally:
            if backend is not None:
                backend.close()
            if orig_sd is None:
                sys.modules.pop("sounddevice", None)
            else:
                sys.modules["sounddevice"] = orig_sd

    @unittest.skipUnless(sys.platform.startswith("linux"), "PipeWire backend and FIONREAD backlog are Linux-only")
    def test_pipewire_backlog_sheds_and_reports_health(self) -> None:
        """PipeWireCivBackend scans inline in its parecord reader: a backed-up pipe must shed idle scans, and
        rx_health()/warnings must report the shedding (this backend used to report all zeros, #36)."""
        read_fd, write_fd = os.pipe()
        block_bytes = int(0.05 * AUDIO_FS_HZ) * 2
        cap = rig_io._pipe_capacity_bytes(types.SimpleNamespace(fileno=lambda: read_fd))
        fill_bytes = cap if cap > 0 else 13 * block_bytes
        n_blocks = fill_bytes // block_bytes
        os.write(write_fd, np.zeros(fill_bytes // 2, dtype="<i2").tobytes())  # a completely full capture pipe
        os.close(write_fd)
        fake_proc = types.SimpleNamespace(stdout=os.fdopen(read_fd, "rb", buffering=0), poll=lambda: 0)

        be = rig_io.PipeWireCivBackend.__new__(rig_io.PipeWireCivBackend)  # no parecord needed
        be.source_name = "test"
        be._closed = False
        be._tx_active = threading.Event()
        be._detector = StreamingBurstDetector(fs_audio=AUDIO_FS_HZ)
        be.on_audio_tap = None
        be._level_lock = threading.Lock()
        be._recent_peaks, be._recent_rms = [], []
        be._rx_q = queue.Queue(maxsize=32)
        be._rec_proc = None
        be.on_audio_warning = None
        be._init_rx_health()
        events: list[str] = []
        be.on_audio_warning = lambda kind, info: events.append(kind)
        shed_flags: list[bool] = []
        depths: list[int] = []
        real_note = be._note_rx_backlog
        be._note_rx_backlog = lambda depth, at: (depths.append(depth), real_note(depth, at))[1]
        real_push = be._detector.push
        be._detector.push = lambda chunk, skip_idle_scan=False: (shed_flags.append(skip_idle_scan), real_push(chunk))[1]

        with mock.patch.object(rig_io.subprocess, "Popen", lambda *a, **k: fake_proc):
            be._rx_capture_loop()  # reads every queued block, then exits on EOF
        fake_proc.stdout.close()

        self.assertEqual(len(shed_flags), n_blocks)
        self.assertTrue(shed_flags[0], "a backed-up parecord pipe did not shed idle scans")
        self.assertFalse(shed_flags[-1], "scans still shed after the backlog drained")
        self.assertEqual(max(depths), n_blocks, "full pipe backlog not reported at full depth")
        health = be.rx_health()
        self.assertGreater(health["rx_scans_shed"], 0)
        self.assertEqual(health["rx_scans_shed_recent"], health["rx_scans_shed"])
        self.assertEqual(health["rx_audio_drops"], 0, "a backed-up pipe is latency, not proven audio loss")
        self.assertIn("rx_scans_shed", events)

    def test_rx_scans_shed_recent_window_clears_after_30s(self) -> None:
        """HUD CPU-load counter must clear after 30 s of healthy RX while cumulative rx_scans_shed stays intact."""
        be = rig_io.SoundDeviceBackend.__new__(rig_io.SoundDeviceBackend)
        be._init_rx_health()
        clock = [100.0]
        with mock.patch.object(rig_io.time, "monotonic", lambda: clock[0]):
            self.assertTrue(be._note_rx_backlog(14, 12))
            clock[0] = 105.0
            self.assertTrue(be._note_rx_backlog(15, 12))
            self.assertFalse(be._note_rx_backlog(0, 12))
            h1 = be.rx_health()
            self.assertEqual(h1["rx_scans_shed"], 2)
            self.assertEqual(h1["rx_scans_shed_recent"], 2)

            # 31 s after first shed, 26 s after second: only the second remains in the 30 s window.
            clock[0] = 131.0
            h2 = be.rx_health()
            self.assertEqual(h2["rx_scans_shed"], 2)
            self.assertEqual(h2["rx_scans_shed_recent"], 1)

            # >30 s after both sheds: recent window clears to 0 while cumulative session total remains 2.
            clock[0] = 136.0
            h3 = be.rx_health()
            self.assertEqual(h3["rx_scans_shed"], 2)
            self.assertEqual(h3["rx_scans_shed_recent"], 0)

    def test_ohft_60hz_deadline_pacing_no_backlog_on_coarse_windows_timer(self) -> None:
        """At 60 Hz, coarse 15.625 ms Windows timer sleeps must not oversleep past 50 ms or back up _pending."""
        from open_hf_l2 import telemetry_stream as ts

        srv = ts.OhftTelemetryServer(port=0, fps=60)
        srv._t0_mono = 0.0
        srv._last_audio_mono = 0.0
        srv._running = True
        srv._subs.append(types.SimpleNamespace(closed=False, subscribe_mask=ts.SUB_FFT_ROW))
        emitted: list[int] = []
        srv._emit_fft_row = lambda ring, rms, pk, is_tx: emitted.append(len(srv._pending))  # type: ignore[method-assign]

        # Simulate Windows 15.625 ms timer quantization where any wait(t) sleeps ceil(t / 15.625ms) * 15.625ms
        # unless woken early by a newly arriving 50 ms audio block.
        sim_t = [0.0]
        waits: list[float] = []
        blk = np.zeros(2400, dtype=np.float32)

        def fake_wait(timeout: float | None = None) -> bool:
            t = 0.0 if timeout is None else float(timeout)
            waits.append(t)
            # Coarse 15.625 ms OS timer tick (what broke fixed time.sleep(0.0167) -> 31.25 ms x 2 = 62.5 ms!)
            tick = 0.015625
            actual = (int(t / tick) + 1) * tick
            sim_t[0] += actual
            return False

        srv._pending_ev.wait = fake_wait  # type: ignore[method-assign]
        with mock.patch.object(ts.time, "monotonic", lambda: sim_t[0]):
            for blk_idx in range(10):
                t_start = sim_t[0]
                srv._running = True
                srv.push_audio(blk, is_tx=False)
                # Run one block iteration of _fft_loop logic (stop when the 3 rows for this 50 ms block emit)
                orig_emit = srv._emit_fft_row
                rows_this_blk = [0]

                def _count_emit(ring, rms, pk, is_tx):
                    rows_this_blk[0] += 1
                    orig_emit(ring, rms, pk, is_tx)
                    if rows_this_blk[0] >= 3:
                        srv._running = False

                srv._emit_fft_row = _count_emit  # type: ignore[method-assign]
                srv._fft_loop()
                srv._emit_fft_row = orig_emit  # type: ignore[method-assign]
                elapsed = sim_t[0] - t_start
                self.assertEqual(rows_this_blk[0], 3, "60 Hz must emit 3 FFT rows per 50 ms block")
                self.assertLessEqual(
                    elapsed,
                    0.050,
                    f"block {blk_idx} took {elapsed*1000:.1f} ms > 50 ms on coarse 15.6 ms timer (would pile up _pending!)",
                )
        self.assertEqual(len(srv._pending), 0)
        self.assertEqual(len(emitted), 30)

    def test_sounddevice_transmit_output_stream_and_watchdog_never_deadlocks(self) -> None:
        """Issue #38: SoundDeviceBackend.transmit() uses an explicit OutputStream, never calls cross-thread
        sd.stop()/stream.abort() from the PTT watchdog, and always clears _tx_active so RX/waterfall recover."""
        import time as _t

        cross_thread_calls: list[str] = []
        tx_tid: list[int] = []
        rendered: list[np.ndarray] = []

        class _FakeCallbackStop(Exception):
            pass

        class _FakeOutStream:
            def __init__(self, *, callback, finished_callback=None, blocksize=1024, **_kw):
                self.callback = callback
                self.finished_callback = finished_callback
                self.blocksize = blocksize
                self._stop = threading.Event()
                self._th: threading.Thread | None = None
                self.stopped = False
                self.aborted = False
                self.closed = False

            def start(self) -> None:
                def _run() -> None:
                    while not self._stop.is_set():
                        buf = np.zeros((self.blocksize, 1), dtype=np.float32)
                        try:
                            self.callback(buf, self.blocksize, None, None)
                        except _FakeCallbackStop:
                            rendered.append(buf[:, 0].copy())
                            break
                        rendered.append(buf[:, 0].copy())
                        _t.sleep(0.005)
                    if self.finished_callback is not None:
                        self.finished_callback()

                self._th = threading.Thread(target=_run, daemon=True)
                self._th.start()

            def stop(self) -> None:
                if tx_tid and threading.get_ident() != tx_tid[0]:
                    cross_thread_calls.append("stream.stop")
                self.stopped = True
                self._stop.set()

            def abort(self) -> None:
                if tx_tid and threading.get_ident() != tx_tid[0]:
                    cross_thread_calls.append("stream.abort")
                self.aborted = True
                self._stop.set()

            def close(self) -> None:
                self.closed = True
                self._stop.set()
                if self._th is not None:
                    self._th.join(timeout=1.0)

        class _FakeSD:
            CallbackStop = _FakeCallbackStop
            OutputStream = _FakeOutStream

            def stop(self) -> None:
                cross_thread_calls.append("sd.stop")

        class _RecPtt(rig_io.BasePttDriver):
            def __init__(self) -> None:
                self.events: list[bool] = []

            def set_ptt(self, on: bool) -> bool:
                self.events.append(bool(on))
                return True

        # 1. Normal completion through OutputStream
        be = rig_io.SoundDeviceBackend.__new__(rig_io.SoundDeviceBackend)
        be._sd = _FakeSD()
        be.output_device = None
        be._out_stream = None
        be._tx_active = threading.Event()
        be._tx_abort = threading.Event()
        be._tx_lock = threading.Lock()
        be._closed = False
        be._raw_rx_q = queue.Queue(maxsize=16)
        be._detector = types.SimpleNamespace(reset=lambda: None)
        be.on_audio_tap = None
        be.tx_gain = 0.5
        be.ptt_lead_ms = 0.0
        be.ptt_tail_ms = 0.0
        raw_ptt = _RecPtt()
        be.ptt = rig_io.PttWatchdog(raw_ptt, max_tx_sec=5.0, on_timeout=lambda: be._tx_abort.set())
        tx_tid[:] = [threading.get_ident()]
        try:
            be.transmit(np.zeros(100, dtype=np.complex64), np.full(2400, 0.4, dtype=np.float32))
            self.assertFalse(be.is_tx_active())
            self.assertFalse(be.was_tx_aborted())
            self.assertEqual(raw_ptt.events, [True, False])
            self.assertEqual(cross_thread_calls, [])
            self.assertGreater(len(rendered), 0)
        finally:
            be.ptt.close()

        # 2. Watchdog trip mid-TX (simulated 2.0 s burst under 0.12 s watchdog): must wake immediately,
        # never call cross-thread sd.stop()/stream.abort(), unkey PTT, and clear _tx_active!
        raw_ptt2 = _RecPtt()

        def _wd_cb() -> None:
            be._tx_abort.set()
            if getattr(be, "_out_stream", None) is None:
                be._sd.stop()

        be.ptt = rig_io.PttWatchdog(raw_ptt2, max_tx_sec=0.12, on_timeout=_wd_cb)
        done = threading.Event()

        def _run_long_tx() -> None:
            tx_tid[:] = [threading.get_ident()]
            be.transmit(np.zeros(100, dtype=np.complex64), np.full(int(2.0 * AUDIO_FS_HZ), 0.2, dtype=np.float32))
            done.set()

        th = threading.Thread(target=_run_long_tx, daemon=True)
        t0 = _t.monotonic()
        th.start()
        try:
            self.assertTrue(done.wait(timeout=2.0), "transmit() hung after PttWatchdog fired (#38)")
            self.assertLess(_t.monotonic() - t0, 1.0, "transmit() did not abort promptly on watchdog trip")
            self.assertFalse(be.is_tx_active(), "_tx_active stayed stuck True (would freeze RX/waterfall)")
            self.assertTrue(be.was_tx_aborted())
            self.assertEqual(raw_ptt2.events[-1], False)
            self.assertEqual(cross_thread_calls, [], f"unsafe cross-thread PortAudio calls: {cross_thread_calls}")
        finally:
            be.ptt.close()

    def test_g0_connect_burst_fits_inside_default_ptt_watchdog(self) -> None:
        """Issue #38: a full-metadata G0 CONNECT burst + lead/tail padding must stay well under default PttWatchdog."""
        from open_hf_l2.callsign import CallsignAddress
        from open_hf_l2.cbor_codec import supported_comp_names
        from open_hf_l2.frames import FrameType, L2Frame, make_flags, pack_l2_frame

        frame = L2Frame(
            ftype=FrameType.CONNECT,
            src=CallsignAddress.parse("K5CG"),
            dst=CallsignAddress.parse("K5MMI"),
            seq=1,
            session_id=8187,
            flags=make_flags(eot_id=True),
            meta={
                "gear": "G2",
                "proto": "ohf2800-l2-v3.2",
                "comp": supported_comp_names(),
                "caps": ["chat", "file", "qso", "winlink", "kiss"],
            },
        )
        tx = HARQPhyModem().encode_harq_burst(pack_l2_frame(frame), gear_id="G0", callsign="K5CG", seq_num=1)
        default_tot = rig_io.PttWatchdog(rig_io.VoxPtt()).max_tx_sec
        self.assertLess(
            tx.duration_sec + 0.60,
            default_tot - 5.0,
            f"G0 CONNECT ({tx.duration_sec:.2f}s + 0.60s pad) too close to default PttWatchdog ({default_tot:.1f}s)",
        )

    def test_asymmetric_path_sack_respects_acm_and_nack_feedback(self) -> None:
        """Issue #39: on asymmetric HF paths (+11 dB RX, +4 dB return), SACK must not stay stuck at G2."""
        from open_hf_l2.callsign import CallsignAddress
        from open_hf_l2.frames import FrameType, L2Frame, pack_l2_frame
        from open_hf_l2.link_engine import OpenHFLinkEngine
        from open_hf_l2.rig_io import BaseRigBackend, RxBurstPacket

        class _DummyBackend(BaseRigBackend):
            def transmit(self, baseband_iq, usb_audio) -> None:
                pass

            def receive(self, timeout_sec: float = 0.05):
                return None

        eng = OpenHFLinkEngine("K5MMI", _DummyBackend(), initial_gear="G2", min_gear="G0", max_gear="G7")
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("K5CG")
        eng.session_id = 0x2B1F

        # Strong clean incoming burst (+13 dB) while our own TX ACM is still G2 -> fast G2 SACK is allowed
        rx_loud = types.SimpleNamespace(
            est_snr_db=13.0,
            evm_db=-12.0,
            doppler_coherence=0.95,
            delay_spread_ms=0.2,
            header=types.SimpleNamespace(narrow_mode=False),
        )
        eng._send_sack(eng.peer_addr, ack_seq=10, ok=True, next_rv=0, rx_res=rx_loud, session_id=eng.session_id)
        self.assertEqual(eng._pending_control_tx[-1].gear_id, "G2")
        eng._pending_control_tx.clear()

        # Peer NACKs that G2 SACK (not in _in_flight!) reporting +4.0 dB / rec_gear=G1 on the return path.
        nack = L2Frame(
            ftype=FrameType.SACK,
            src=CallsignAddress.parse("K5CG"),
            dst=CallsignAddress.parse("K5MMI"),
            seq=99,
            session_id=eng.session_id,
            meta={"ack_seq": 10, "ok": False, "next_rv": 1, "snr": 4.0, "evm": -0.5, "rec_gear": "G1"},
        )
        rx_nack = types.SimpleNamespace(
            detected=True,
            header_ok=True,
            payload_ok=True,
            payload=pack_l2_frame(nack),
            est_snr_db=10.5,
            evm_db=-8.0,
            delay_spread_ms=0.1,
            doppler_coherence=0.95,
            total_cfo_hz=0.0,
            hum_freq_hz=0.0,
            hum_gain_db=0.0,
            sro_ppm=0.0,
            rv=0,
            harq_combined=False,
            harq_rvs_used=1,
            header=types.SimpleNamespace(
                narrow_mode=False,
                is_beacon=False,
                beacon=None,
                gear_id="G1",
                callsign="K5CG",
                seq_num=99,
                rv=0,
            ),
        )
        pkt = RxBurstPacket(samples=np.zeros(480, dtype=np.float64), is_baseband=False, fs_hz=AUDIO_FS_HZ, timestamp=0.0)
        with mock.patch.object(eng.phy, "decode_harq_usb_audio", return_value=rx_nack):
            eng._handle_rx_packet(pkt)

        # Failed control SACK must block further G2 SACK upgrades (so the next SACK even at +13 dB
        # uses rugged G1!) without slamming outbound DATA gear down to G0/G1.
        self.assertIsNotNone(eng._sack_upgrade_blocked_mono)
        self.assertEqual(eng.acm.current_gear.gear_id, "G2")
        eng._send_sack(eng.peer_addr, ack_seq=11, ok=True, next_rv=0, rx_res=rx_loud, session_id=eng.session_id)
        self.assertEqual(eng._pending_control_tx[-1].gear_id, "G1")

    def test_idle_replies_disconnect_to_recently_disconnected_stale_data(self) -> None:
        """Issue #39: if our DISCONNECT collided in half-duplex, re-reply DISCONNECT to stale DATA from that session."""
        from open_hf_l2.callsign import CallsignAddress
        from open_hf_l2.frames import FrameType, L2Frame, pack_l2_frame
        from open_hf_l2.link_engine import OpenHFLinkEngine
        from open_hf_l2.rig_io import BaseRigBackend, RxBurstPacket

        class _DummyBackend(BaseRigBackend):
            def transmit(self, baseband_iq, usb_audio) -> None:
                pass

            def receive(self, timeout_sec: float = 0.05):
                return None

        eng = OpenHFLinkEngine("K5MMI", _DummyBackend(), initial_gear="G2", min_gear="G0", max_gear="G7")
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("K5CG")
        eng.session_id = 0x2B1F
        eng.disconnect()
        # Simulate DISCONNECT sent and link now IDLE
        eng._pending_control_tx.clear()
        eng.state = "IDLE"
        eng.peer_addr = None
        eng.session_id = 0

        def _deliver_data(src_call: str, sid: int, seq: int) -> None:
            frm = L2Frame(
                ftype=FrameType.DATA,
                src=CallsignAddress.parse(src_call),
                dst=CallsignAddress.parse("K5MMI"),
                seq=seq,
                session_id=sid,
                stream_id=1,
                stream_offset=0,
                payload=b"hello again",
            )
            rx_obj = types.SimpleNamespace(
                detected=True,
                header_ok=True,
                payload_ok=True,
                payload=pack_l2_frame(frm),
                est_snr_db=14.0,
                evm_db=-12.0,
                delay_spread_ms=0.0,
                doppler_coherence=0.98,
                total_cfo_hz=0.0,
                hum_freq_hz=0.0,
                hum_gain_db=0.0,
                sro_ppm=0.0,
                rv=0,
                harq_combined=False,
                harq_rvs_used=1,
                header=types.SimpleNamespace(
                    narrow_mode=False,
                    is_beacon=False,
                    beacon=None,
                    gear_id="G1",
                    callsign=src_call,
                    seq_num=seq,
                    rv=0,
                ),
            )
            pkt = RxBurstPacket(samples=np.zeros(480, dtype=np.float64), is_baseband=False, fs_hz=AUDIO_FS_HZ, timestamp=0.0)
            with mock.patch.object(eng.phy, "decode_harq_usb_audio", return_value=rx_obj):
                eng._handle_rx_packet(pkt)

        # Unrelated station or wrong session_id -> silently ignored (Issue #3 isolation preserved)
        _deliver_data("W1AW", 0x2B1F, 1)
        _deliver_data("K5CG", 0x9999, 2)
        self.assertEqual(len(eng._pending_control_tx), 0)

        # Matching recently disconnected (K5CG, 0x2B1F) -> queues one DISCONNECT re-reply
        _deliver_data("K5CG", 0x2B1F, 3)
        self.assertEqual(len(eng._pending_control_tx), 1)
        self.assertEqual(eng._pending_control_tx[0].frame.ftype, FrameType.DISCONNECT)
        self.assertEqual(eng._pending_control_tx[0].frame.session_id, 0x2B1F)

        # Immediate duplicate within 6 s cooldown -> rate-limited (no second DISCONNECT queued)
        _deliver_data("K5CG", 0x2B1F, 4)
        self.assertEqual(len(eng._pending_control_tx), 1)

    def test_low_amplitude_snr_scale_invariance(self) -> None:
        """Quiet USB audio (-75 dBFS at 20 dB SNR) must report true SNR, not collapse to +0.0 dB."""
        rng = np.random.default_rng(303)
        modem = HARQPhyModem()
        tx = modem.encode_harq_burst(b"QUIET USB AUDIO" * 5, gear_id="G4", callsign="K5CG", seq_num=9)
        sig = tx.usb_audio * (10.0 ** (-75.0 / 20.0))
        n_std = float(np.sqrt(np.mean(sig ** 2))) * (10.0 ** (-20.0 / 20.0))
        seg = rng.normal(0.0, n_std, len(sig) + 48000)
        seg[24000 : 24000 + len(sig)] += sig
        rx = HARQPhyModem().decode_harq_usb_audio(seg, fs_audio=48000)
        self.assertTrue(rx.payload_ok)
        self.assertGreater(rx.est_snr_db, 20.0, f"Low-level SNR collapsed: {rx.est_snr_db:.1f} dB")
        self.assertLess(rx.evm_db, -20.0, f"Low-level EVM degraded: {rx.evm_db:.1f} dB")


if __name__ == "__main__":
    unittest.main(verbosity=2)
