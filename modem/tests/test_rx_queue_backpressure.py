"""Regression tests for Issue #36/#35: fast preamble acquisition, MultiSlot scheduling,
SoundDeviceBackend RX queue backpressure/drop telemetry, and scale-invariant SNR floor.
"""

from __future__ import annotations

from pathlib import Path
import queue
import sys
import time
import types
import unittest
import numpy as np

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "modem", _REPO_ROOT / "bench", _REPO_ROOT / "sim"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_l2.phy_bridge import HARQPhyModem  # noqa: E402
from open_hf_l2.rig_io import AUDIO_FS_HZ, MultiSlotBurstDetector, SoundDeviceBackend, StreamingBurstDetector  # noqa: E402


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

    def test_throttled_cpu_realtime_queue_no_drops(self) -> None:
        """Issue #36/#35 regression: even at 6x CPU slowdown, MultiSlot RX stays real-time with 0 drops."""
        rng = np.random.default_rng(202)
        modem = HARQPhyModem()
        tx_w = modem.encode_harq_burst(b"CQ CQ OPEN-HF-2800 EM13pb" + b"X" * 22, gear_id="G2", callsign="K5CG", seq_num=2778)
        sig_w = _shift_ssb(np.clip(tx_w.usb_audio * 4.0, -1.0, 1.0) * 0.05, 15.5)

        # Warm caches before timed simulation
        warm = MultiSlotBurstDetector(fs_audio=AUDIO_FS_HZ, narrow_slots_hz=(600.0, 1150.0, 1700.0, 2250.0))
        warm_noise = rng.normal(0, 0.0015, int(AUDIO_FS_HZ))
        for i in range(0, len(warm_noise), 2400):
            warm.push(warm_noise[i : i + 2400])

        dur_s = 20.0
        stream = rng.normal(0, 0.0015, int(dur_s * AUDIO_FS_HZ))
        burst_times = (10.0, 12.5, 15.0)
        for bt in burst_times:
            i0 = int(bt * AUDIO_FS_HZ)
            stream[i0 : i0 + len(sig_w)] += sig_w

        det = MultiSlotBurstDetector(fs_audio=AUDIO_FS_HZ, narrow_slots_hz=(600.0, 1150.0, 1700.0, 2250.0))
        raw_q: queue.Queue[np.ndarray] = queue.Queue(maxsize=256)
        n_blocks = len(stream) // 2400
        produced = 0
        sim_time = 0.0
        drops = 0
        max_q = 0
        pkts = []
        slowdown_x = 6.0  # Matches dual-core Intel HD 620 laptop from #36

        while produced < n_blocks or not raw_q.empty():
            while produced < n_blocks and produced * 0.05 <= sim_time + 1e-9:
                blk = stream[produced * 2400 : (produced + 1) * 2400]
                try:
                    raw_q.put_nowait(blk)
                except queue.Full:
                    drops += 1
                produced += 1
            if raw_q.empty():
                if produced < n_blocks:
                    sim_time = produced * 0.05
                    continue
                break
            blk = raw_q.get_nowait()
            q_depth = raw_q.qsize()
            if q_depth > max_q:
                max_q = q_depth
            shed = q_depth >= 12
            t0 = time.perf_counter()
            out = det.push(blk, skip_idle_scan=shed)
            sim_time += (time.perf_counter() - t0) * slowdown_x
            pkts.extend(out)

        dec_ok = sum(
            1
            for p in pkts
            if HARQPhyModem().decode_harq_usb_audio(p.samples, fs_audio=p.fs_hz, mode=p.mode_hint, carrier_hz=p.carrier_hz).payload_ok
        )
        self.assertEqual(drops, 0, f"RX queue dropped {drops} blocks under 6x slowdown (max_q={max_q})")
        self.assertLess(max_q, 32, f"RX queue backlog grew too large under 6x slowdown: {max_q}/256")
        self.assertEqual(dec_ok, len(burst_times), f"Expected {len(burst_times)} decoded bursts, got {dec_ok}")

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
            backend._audio_callback(np.zeros((2400, 1), dtype=np.float32), 2400, None, None)
            backend._raw_rx_q = orig_q

            self.assertEqual(backend.rx_queue_drops, 1)
            self.assertTrue(any(k == "rx_queue_overflow" for k, _ in warnings))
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
