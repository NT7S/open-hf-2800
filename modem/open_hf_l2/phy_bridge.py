"""IR-HARQ PHY bridge extending Phase 2 BenchModem with RV0..RV3 TX/RX & soft-LLR combining.

- RV0 bursts are 100% wire-identical to Phase 2 BenchModem bursts (`flags.rv == 0`).
- RV1 and RV2 bursts transmit ONLY the 288-bit/CW incremental parity bits (`50%` airtime!).
- RV3 bursts transmit a differently-interleaved Chase refresh of RV0 (`576` bits/CW).
- Short control frames (SACK, CONNECT, CONN_ACK, ID_FRAME) automatically use rugged low-latency
  gears (G1 Wide 600 bps or G0 Narrow 100 bps) for fast T/R turnaround.
"""

from __future__ import annotations

import copy
from dataclasses import dataclass
import math
from pathlib import Path
import sys
import time
from typing import Any

import numpy as np

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "sim", _REPO_ROOT / "bench"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_sim.blanker import apply_qrn_blanker  # noqa: E402
from open_hf_sim.config import BlankerConfig, SimConfig  # noqa: E402
from open_hf_sim.constellations import get_constellation, map_bits  # noqa: E402
from open_hf_sim.fec import get_ldpc_code  # noqa: E402
from open_hf_sim.filters import measure_spectrum_and_acpr, rrc_upsample_filter  # noqa: E402
from open_hf_sim.l1_tables import INTERLEAVER_TAG_HEADER, closed_form_interleaver, lfsr_filler_bits  # noqa: E402
from open_hf_sim.pa import measure_papr  # noqa: E402
from open_hf_sim.waveforms.uw_sc_fde import zadoff_chu_sequence  # noqa: E402

from open_hf_bench.audio_io import (  # noqa: E402
    AUDIO_FS_HZ,
    BASEBAND_FS_HZ,
    USB_CARRIER_HZ,
    baseband_to_usb_audio,
    resample_fractional_sro,
    usb_audio_to_baseband,
)
from open_hf_bench.framing import (  # noqa: E402
    BurstHeader,
    bits_to_bytes,
    bytes_to_bits,
    pack_header,
    pack_payload_with_crc32,
    unpack_header,
    unpack_payload_with_crc32,
)
from open_hf_bench.modem import BenchModem, TxResult, _sample_symbols_fractional, header_is_consistent  # noqa: E402
from open_hf_bench.sync import (  # noqa: E402
    SyncAcquisition,
    TrackingEstimate,
    _fast_matched_filter_bb,
    acquire_preamble,
    get_preamble_symbols,
    refine_earliest_path_from_uws,
    track_fine_cfo_and_sro_from_uws,
)

from .harq import HARQSoftEntry, get_ir_harq_codec


@dataclass
class HARQRxResult:
    """Blind receiver result with HARQ soft-combining telemetry."""

    detected: bool
    header_ok: bool
    payload_ok: bool
    header: BurstHeader | None
    payload: bytes
    rv: int
    harq_combined: bool
    harq_rv_count: int
    next_rv_needed: int
    total_cfo_hz: float
    sro_ppm: float
    est_snr_db: float
    evm_db: float
    hum_freq_hz: float = 0.0
    hum_gain_db: float = 0.0
    delay_spread_ms: float = 0.0
    doppler_coherence: float = 0.0
    est_doppler_hz: float = 0.0
    ch_h_profile_db: list[float] | None = None
    est_noise_var: float = 0.0
    blanked_fraction: float = 0.0
    carrier_hz: float = USB_CARRIER_HZ
    sync: SyncAcquisition | None = None
    tracking: TrackingEstimate | None = None
    raw_decoded_bytes: bytes = b""  # Exposed on outer CRC-32 failure so DATA_BURST can salvage intact subframes (#11)
    eq_symbols: np.ndarray | None = None  # Equalized payload symbols for OHFT constellation telemetry


H_PROFILE_BINS = 16


def summarize_h_profile_db(h_blocks: np.ndarray, bins: int = H_PROFILE_BINS) -> list[float]:
    """Summarize (n_blocks, n_block) FFT channel H(f) into fftshifted normalized dB bins."""
    arr = np.asarray(h_blocks)
    if arr.ndim != 2 or arr.shape[0] == 0 or arr.shape[1] == 0 or bins <= 0:
        return []
    n_block = arr.shape[1]
    pwr = np.mean(np.abs(arr) ** 2, axis=0)
    half = n_block // 2
    shifted = np.concatenate([pwr[half:], pwr[:half]])
    out_bins = min(bins, n_block)
    db_vals = []
    for b in range(out_bins):
        lo = (b * n_block) // out_bins
        hi = min(n_block, max(lo + 1, ((b + 1) * n_block) // out_bins))
        mean_p = float(np.mean(shifted[lo:hi]))
        db_vals.append(10.0 * math.log10(max(mean_p, 1e-12)))
    med = float(np.median(db_vals))
    return [round(v - med, 1) for v in db_vals]


def doppler_hz_from_coherence(coh: float, block_dur_sec: float) -> float:
    """Estimate ITU-R F.1487 Gaussian Doppler spread f_d (Hz) from adjacent-UW coherence."""
    if not math.isfinite(coh) or not math.isfinite(block_dur_sec) or block_dur_sec <= 0.0 or coh >= 0.9999:
        return 0.0
    c = min(0.9999, max(1e-4, float(coh)))
    return math.sqrt(max(0.0, -2.0 * math.log(c))) / (math.pi * block_dur_sec)


def _interleaver_tag_for_rv(rv: int) -> int:
    """Closed-form L1 v2 interleaver tag: 0 = header, 1..4 = RV0..RV3 (zero RNG, #9)."""
    return (int(rv) & 0x03) + 1


class HARQPhyModem:
    """Phase 3 IR-HARQ-capable UW-SC-FDE physical-layer modem built on BenchModem (L1 Wire v2)."""

    HEADER_COMBINE_TTL_SEC = 25.0

    def __init__(self, sim_cfg: SimConfig | None = None, max_harq_entries: int = 16) -> None:
        self.bench = BenchModem(sim_cfg)
        self.sim_cfg = self.bench.sim_cfg
        self.gears = self.bench.gears
        self.max_harq_entries = int(max_harq_entries)
        # Soft LLR buffer keyed by (callsign, seq_num, gear_id, payload_len)
        self._soft_buf: dict[tuple[str, int, str, int], HARQSoftEntry] = {}
        # Recent failed-header soft LLR ring keyed by (narrow_mode, carrier_bin_50hz) for Chase header combining (#10)
        self._hdr_soft_buf: dict[tuple[bool, int], list[tuple[float, np.ndarray]]] = {}

    def clear_harq_entry(self, callsign: str, seq_num: int) -> None:
        keys = [k for k in self._soft_buf if k[0] == callsign and k[1] == seq_num]
        for k in keys:
            del self._soft_buf[k]

    def clear_peer_entries(self, callsign: str) -> None:
        cs = callsign.strip().upper()
        keys = [k for k in self._soft_buf if k[0].strip().upper() == cs]
        for k in keys:
            del self._soft_buf[k]

    def clear_header_soft_buffer(self) -> None:
        self._hdr_soft_buf.clear()

    def encode_beacon(
        self,
        callsign: str = "NT7S",
        grid: str = "CN85kc",
        pwr_dbm: int = 37,
        caps: int = 0,
        seq_num: int = 0,
        narrow_mode: bool = True,
        carrier_hz: float = USB_CARRIER_HZ,
        peak_dbfs: float = -1.5,
    ) -> TxResult:
        """Encode a Header-Only Micro-Beacon (2.60 s Narrow G0 / 0.44 s Wide, zero payload blocks)."""
        return self.bench.encode_beacon(
            callsign=callsign,
            grid=grid,
            pwr_dbm=pwr_dbm,
            caps=caps,
            seq_num=seq_num,
            narrow_mode=narrow_mode,
            carrier_hz=carrier_hz,
            peak_dbfs=peak_dbfs,
        )

    def encode_harq_burst(
        self,
        payload: bytes,
        gear_id: str = "G4",
        callsign: str = "NT7S",
        seq_num: int = 0,
        rv: int = 0,
        carrier_hz: float = USB_CARRIER_HZ,
        peak_dbfs: float = -1.5,
    ) -> TxResult:
        """Encode payload into a self-syncing UW-SC-FDE burst for Redundancy Version rv in {0,1,2,3}."""
        if rv == 0:
            # Fast path: 100% identical to Phase 2 BenchModem!
            return self.bench.encode_burst(
                payload=payload,
                gear_id=gear_id,
                callsign=callsign,
                seq_num=seq_num,
                carrier_hz=carrier_hz,
                peak_dbfs=peak_dbfs,
            )

        gear = self.gears[gear_id.upper()]
        narrow = gear.narrow_mode
        baud, alpha, sps, n_data, n_uw, hdr_blk, _, _ = self.bench._mode_geom(narrow)
        const_hdr = get_constellation("pi2_bpsk")
        ldpc_hdr = get_ldpc_code("1/4")
        const_pay = get_constellation(gear.modulation)
        harq_codec = get_ir_harq_codec(gear.code_rate)

        # 1. Pack payload + CRC-32 into integer QC-LDPC info blocks -> encode RV1/RV2/RV3 coded bits
        pay_crc = pack_payload_with_crc32(payload)
        pay_info_bits = bytes_to_bits(pay_crc)
        n_cw_pay = max(1, int(math.ceil(len(pay_info_bits) / float(harq_codec.k_bits))))
        pad_info = n_cw_pay * harq_codec.k_bits - len(pay_info_bits)
        if pad_info > 0:
            pay_info_bits = np.concatenate([pay_info_bits, np.zeros(pad_info, dtype=np.uint8)])

        rv_coded = harq_codec.encode_rv(pay_info_bits.reshape(n_cw_pay, harq_codec.k_bits), rv=rv).reshape(-1)
        total_coded_bits = len(rv_coded)
        m_pay = const_pay.bits_per_symbol
        syms_needed = int(math.ceil(total_coded_bits / float(m_pay)))
        n_pay_blocks = max(1, int(math.ceil(syms_needed / float(n_data))))
        if n_pay_blocks > 255:
            raise ValueError(
                f"Payload ({len(payload)} B) requires {n_pay_blocks} blocks in {gear.gear_id} (header max is 255); "
                "split chunk to fit gear.max_chunk_bytes."
            )
        slot_bits = n_pay_blocks * n_data * m_pay

        perm_pay, _ = closed_form_interleaver(total_coded_bits, tag=_interleaver_tag_for_rv(rv))
        pay_interleaved = rv_coded[perm_pay]
        if slot_bits > total_coded_bits:
            filler = lfsr_filler_bits(slot_bits - total_coded_bits, rv=rv)
            pay_tx_bits = np.concatenate([pay_interleaved, filler])
        else:
            pay_tx_bits = pay_interleaved
        pay_syms = map_bits(pay_tx_bits, const_pay)

        # 2. Pack rugged 18-byte (144-bit) L1 v2 BurstHeader carrying rv in gear_flags
        hdr = BurstHeader(
            gear_id=gear.gear_id,
            narrow_mode=narrow,
            n_payload_blocks=n_pay_blocks,
            payload_len=len(payload),
            callsign=callsign,
            seq_num=seq_num,
            rv=rv,
        )
        hdr_bits = bytes_to_bits(pack_header(hdr))
        hdr_coded = ldpc_hdr.encode(hdr_bits)
        perm_hdr, _ = closed_form_interleaver(len(hdr_coded), tag=INTERLEAVER_TAG_HEADER)
        hdr_syms = map_bits(hdr_coded[perm_hdr], const_hdr)

        # 3. Assemble symbol stream + RRC pulse-shaping
        pre = get_preamble_symbols(narrow)
        uw = zadoff_chu_sequence(n_uw, root=self.bench.ZC_ROOT)
        all_data = np.concatenate([hdr_syms, pay_syms])
        n_total_blocks = hdr_blk + n_pay_blocks
        blocks = all_data.reshape(n_total_blocks, n_data)
        uw_rep = np.broadcast_to(uw[None, :], (n_total_blocks, n_uw))
        framed = np.concatenate([uw, np.concatenate([blocks, uw_rep], axis=1).reshape(-1)])
        stream = np.concatenate([pre, framed])

        tx_bb = rrc_upsample_filter(stream, sps=sps, alpha=alpha, span_symbols=self.bench.RRC_SPAN_SYM)
        trim = self.bench.RRC_SPAN_SYM * sps
        steady = tx_bb[trim:-trim]
        rms = math.sqrt(float(np.mean(steady.real ** 2 + steady.imag ** 2)))
        tx_bb = tx_bb / max(rms, 1e-12)

        papr_999, _ = measure_papr(tx_bb[trim:-trim])
        mask_bw = 500.0 if narrow else self.sim_cfg.mask_bw_hz
        spec = measure_spectrum_and_acpr(tx_bb[trim:-trim], fs_hz=self.sim_cfg.fs_hz, mask_bw_hz=mask_bw)
        usb_audio = baseband_to_usb_audio(
            tx_bb,
            fs_bb=self.sim_cfg.fs_hz,
            fs_audio=AUDIO_FS_HZ,
            carrier_hz=carrier_hz,
            peak_dbfs=peak_dbfs,
        )
        return TxResult(
            header=hdr,
            baseband_iq=tx_bb,
            usb_audio=usb_audio,
            fs_bb=self.sim_cfg.fs_hz,
            fs_audio=AUDIO_FS_HZ,
            duration_sec=len(tx_bb) / self.sim_cfg.fs_hz,
            papr_999_db=papr_999,
            spectrum=spec,
        )

    def _equalize_to_llrs(
        self,
        rx_syms: np.ndarray,
        n_blocks: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        l_post: int,
        const_name: str,
        llr_clip: float = 20.0,
    ) -> tuple[np.ndarray, np.ndarray, np.ndarray, float, float, float]:
        """UW LMMSE CIR estimation + adaptive TV-MMSE/FDE -> soft bit LLRs + channel metadata."""
        return self.bench.equalize_blocks_to_llrs(
            rx_syms, n_blocks, n_data, n_uw, l_pre, l_post, const_name, llr_clip=llr_clip
        )

    def _decode_header_with_combining(
        self,
        hdr_rx_syms: np.ndarray,
        hdr_blk: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        l_post: int,
        narrow: bool,
        carrier_hz: float,
        llr_clip: float,
    ) -> tuple[BurstHeader | None, bool, float, float]:
        """Decode R=1/4 BurstHeader with automatic Chase LLR soft-combining across retries (#10)."""
        hdr_info_bits, _, _, _, est_snr_hdr, evm_hdr = self.bench._equalize_and_decode_blocks(
            hdr_rx_syms, hdr_blk, n_data, n_uw, l_pre, l_post, "pi2_bpsk", "1/4", 1,
            INTERLEAVER_TAG_HEADER, turbo_passes=2, llr_clip=llr_clip,
        )
        hdr, hdr_ok = unpack_header(bits_to_bytes(hdr_info_bits))
        slot_key = (bool(narrow), int(round(float(carrier_hz) / 50.0)))
        if hdr_ok and hdr is not None:
            self._hdr_soft_buf.pop(slot_key, None)
            return hdr, True, est_snr_hdr, evm_hdr

        # Fresh single-burst header failed CRC-24Q: extract soft LLRs & try Chase-combining with recent failures!
        llrs_hdr_raw, _, _, _, est_snr_hdr, evm_hdr = self._equalize_to_llrs(
            hdr_rx_syms, hdr_blk, n_data, n_uw, l_pre, l_post, "pi2_bpsk", llr_clip=llr_clip
        )
        ldpc_hdr = get_ldpc_code("1/4")
        _, inv_perm_hdr = closed_form_interleaver(ldpc_hdr.n_bits, tag=INTERLEAVER_TAG_HEADER)
        llrs_cur = llrs_hdr_raw[: ldpc_hdr.n_bits][inv_perm_hdr]

        now = time.monotonic()
        hist = [
            (ts, arr)
            for ts, arr in self._hdr_soft_buf.get(slot_key, [])
            if (now - ts) <= self.HEADER_COMBINE_TTL_SEC
        ]

        # Try combining with the most recent failed header, then cumulative sum over up to 3 recent headers
        acc = llrs_cur.copy()
        for _, prev_llrs in reversed(hist[-3:]):
            acc = acc + prev_llrs
            info_c, _, _, _ = ldpc_hdr.decode(acc[None, :], max_iter=35, llr_clip=llr_clip)
            hdr_c, ok_c = unpack_header(bits_to_bytes(info_c.reshape(-1)))
            if ok_c and hdr_c is not None:
                self._hdr_soft_buf.pop(slot_key, None)
                return hdr_c, True, est_snr_hdr, evm_hdr

        hist.append((now, llrs_cur))
        self._hdr_soft_buf[slot_key] = hist[-4:]
        return None, False, est_snr_hdr, evm_hdr

    def decode_harq_baseband(
        self,
        rx_bb: np.ndarray,
        mode: str = "auto",
        max_cfo_hz: float = 250.0,
        blanker: BlankerConfig | None = None,
        turbo_passes: int = 3,
        carrier_hz: float = USB_CARRIER_HZ,
    ) -> HARQRxResult:
        """Blindly acquire, equalize, soft-combine across HARQ RVs, and decode a baseband capture."""
        sig = np.asarray(rx_bb, dtype=np.complex128)
        blk_cfg = blanker if blanker is not None else BlankerConfig(enabled=True, stage="pre_filter", adaptive_kurtosis=True)

        # 1. Async m-sequence preamble acquisition (with 4-segment fading fallback in narrow mode)
        if mode == "wide":
            sync = acquire_preamble(sig, fs_hz=self.sim_cfg.fs_hz, narrow_mode=False, max_cfo_hz=max_cfo_hz)
        elif mode == "narrow":
            sync = acquire_preamble(sig, fs_hz=self.sim_cfg.fs_hz, narrow_mode=True, max_cfo_hz=max_cfo_hz)
        else:
            sync_w = acquire_preamble(sig, fs_hz=self.sim_cfg.fs_hz, narrow_mode=False, max_cfo_hz=max_cfo_hz)
            sync_n = acquire_preamble(sig, fs_hz=self.sim_cfg.fs_hz, narrow_mode=True, max_cfo_hz=max_cfo_hz)
            if sync_w.detected and sync_n.detected:
                sync = sync_w if sync_w.metric_z >= sync_n.metric_z else sync_n
            elif sync_w.detected:
                sync = sync_w
            elif sync_n.detected:
                sync = sync_n
            else:
                sync = sync_w if sync_w.metric_z >= sync_n.metric_z else sync_n

        if not sync.detected:
            return HARQRxResult(
                detected=False, header_ok=False, payload_ok=False, header=None, payload=b"",
                rv=0, harq_combined=False, harq_rv_count=0, next_rv_needed=0,
                total_cfo_hz=sync.cfo_hz, sro_ppm=0.0, est_snr_db=-30.0, evm_db=0.0,
                carrier_hz=float(carrier_hz), sync=sync,
            )

        narrow = sync.narrow_mode
        baud, alpha, sps, n_data, n_uw, hdr_blk, l_pre, l_post = self.bench._mode_geom(narrow)
        n_block = n_data + n_uw

        # 2. Header-window blanking + earliest-path UW re-centering + fine CFO + rugged R=1/4 header decode
        sig_clean = sig.copy()
        hdr_lo = max(0, int(math.floor(sync.payload_start_sample_bb)) - 2 * sps)
        hdr_hi = min(len(sig_clean), int(math.ceil(sync.payload_start_sample_bb + (n_uw + hdr_blk * n_block + 4) * sps)))
        hdr_blanked_frac = 0.0
        if hdr_hi > hdr_lo + 64:
            sig_clean[hdr_lo:hdr_hi], hdr_blanked_frac = apply_qrn_blanker(sig[hdr_lo:hdr_hi], blk_cfg)

        t_all = np.arange(len(sig_clean), dtype=np.float64) / self.sim_cfg.fs_hz
        bb_c1 = sig_clean * np.exp(-2j * np.pi * sync.cfo_hz * t_all)
        mf_c1 = _fast_matched_filter_bb(bb_c1, sps=sps, alpha=alpha, span_symbols=self.bench.RRC_SPAN_SYM)
        hdr_start_bb = refine_earliest_path_from_uws(
            mf_c1, sync.payload_start_sample_bb, hdr_blk, n_data, n_uw, sps, l_pre, l_post, self.bench.ZC_ROOT
        )
        trk_hdr = track_fine_cfo_and_sro_from_uws(
            bb_c1, hdr_start_bb, hdr_blk, n_data, n_uw, baud, alpha, self.sim_cfg.fs_hz, self.bench.ZC_ROOT
        )
        hdr_fine_cfo = trk_hdr.fine_cfo_hz if (trk_hdr.uw_coherence >= 0.70 or abs(trk_hdr.fine_cfo_hz) < 1.2) else 0.0
        cfo_so_far = sync.cfo_hz + hdr_fine_cfo
        bb_c2 = sig_clean * np.exp(-2j * np.pi * cfo_so_far * t_all)
        mf_hdr = _fast_matched_filter_bb(bb_c2, sps=sps, alpha=alpha, span_symbols=self.bench.RRC_SPAN_SYM)
        hdr_rx_syms = _sample_symbols_fractional(mf_hdr, hdr_start_bb, n_uw + hdr_blk * n_block, sps)
        hdr_rx_syms, _ = self.bench._suppress_narrowband_qrm(hdr_rx_syms, narrow_mode=narrow)
        hdr, hdr_ok, est_snr_hdr, evm_hdr = self._decode_header_with_combining(
            hdr_rx_syms, hdr_blk, n_data, n_uw, l_pre, l_post, narrow, carrier_hz, blk_cfg.llr_clip
        )
        if not hdr_ok or hdr is None:
            return HARQRxResult(
                detected=True, header_ok=False, payload_ok=False, header=None, payload=b"",
                rv=0, harq_combined=False, harq_rv_count=0, next_rv_needed=0,
                total_cfo_hz=cfo_so_far, sro_ppm=trk_hdr.sro_ppm, est_snr_db=est_snr_hdr, evm_db=0.0,
                carrier_hz=float(carrier_hz), sync=sync, tracking=trk_hdr,
            )

        # Header-Only Micro-Beacon (n_payload_blocks == 0): return immediately with UW channel quality metrics!
        if hdr.is_beacon or hdr.n_payload_blocks == 0:
            tau_rms_ms, dop_coh = self.bench.measure_uw_channel_metrics(
                hdr_rx_syms, hdr_blk, n_data, n_uw, l_pre, l_post, baud
            )
            _, h_blocks_hdr, noise_var_hdr, _, _, _, _ = self.bench._estimate_uw_cirs(
                hdr_rx_syms, hdr_blk, n_data, n_uw, l_pre, l_post
            )
            est_dop_hz = doppler_hz_from_coherence(dop_coh, float(n_block) / float(baud))
            return HARQRxResult(
                detected=True, header_ok=True, payload_ok=True, header=hdr, payload=b"",
                rv=0, harq_combined=False, harq_rv_count=1, next_rv_needed=0,
                total_cfo_hz=cfo_so_far, sro_ppm=trk_hdr.sro_ppm, est_snr_db=est_snr_hdr, evm_db=evm_hdr,
                delay_spread_ms=tau_rms_ms, doppler_coherence=dop_coh,
                est_doppler_hz=est_dop_hz,
                ch_h_profile_db=summarize_h_profile_db(h_blocks_hdr),
                est_noise_var=float(noise_var_hdr),
                blanked_fraction=float(hdr_blanked_frac),
                carrier_hz=float(carrier_hz), sync=sync, tracking=trk_hdr,
            )

        # Reject CRC-valid but self-inconsistent headers (gear/mode mismatch, or n_payload_blocks that
        # disagrees with payload_len): decoding them would index past the equalized LLR buffer.
        if not header_is_consistent(hdr, self.gears.get(hdr.gear_id), narrow, n_data):
            return HARQRxResult(
                detected=True, header_ok=False, payload_ok=False, header=None, payload=b"",
                rv=0, harq_combined=False, harq_rv_count=0, next_rv_needed=0,
                total_cfo_hz=cfo_so_far, sro_ppm=trk_hdr.sro_ppm, est_snr_db=est_snr_hdr, evm_db=evm_hdr,
                carrier_hz=float(carrier_hz), sync=sync, tracking=trk_hdr,
            )

        # 3. Full active-burst blanking + earliest-path alignment + CFO/SRO tracking + blind UW mains-hum cancellation
        n_total_blocks = hdr_blk + hdr.n_payload_blocks
        burst_lo = max(0, int(math.floor(hdr_start_bb)) - 4 * sps)
        burst_hi = min(len(sig), int(math.ceil(hdr_start_bb + (n_uw + n_total_blocks * n_block + 4) * sps)))
        sig_clean = sig.copy()
        burst_blanked_frac = float(hdr_blanked_frac)
        if burst_hi > burst_lo + 64:
            sig_clean[burst_lo:burst_hi], burst_blanked_frac = apply_qrn_blanker(sig[burst_lo:burst_hi], blk_cfg)
        bb_c2 = sig_clean * np.exp(-2j * np.pi * cfo_so_far * t_all)
        mf_full_pre = _fast_matched_filter_bb(bb_c2, sps=sps, alpha=alpha, span_symbols=self.bench.RRC_SPAN_SYM)
        pay_origin = refine_earliest_path_from_uws(
            mf_full_pre, hdr_start_bb, n_total_blocks, n_data, n_uw, sps, l_pre, l_post, self.bench.ZC_ROOT
        )

        trk_full = track_fine_cfo_and_sro_from_uws(
            bb_c2, pay_origin, n_total_blocks, n_data, n_uw, baud, alpha, self.sim_cfg.fs_hz, self.bench.ZC_ROOT
        )
        full_fine_cfo = trk_full.fine_cfo_hz if (trk_full.uw_coherence >= 0.70 or abs(trk_full.fine_cfo_hz) < 1.0) else 0.0
        total_cfo = cfo_so_far + full_fine_cfo
        sro_ppm = trk_full.sro_ppm
        bb_final = sig_clean * np.exp(-2j * np.pi * total_cfo * t_all)

        est_drift_syms = abs(sro_ppm) * 1e-6 * float(n_total_blocks * n_block)
        sro_pre_params: tuple[float, float] | None = None
        if est_drift_syms > 0.04 and abs(sro_ppm) > 5.0 and trk_full.uw_coherence >= 0.65:
            pre_pad = min(int(math.floor(pay_origin)), 256)
            anchor = int(math.floor(pay_origin)) - pre_pad
            rate_ratio = 1.0 + sro_ppm * 1e-6
            sub_corr = resample_fractional_sro(bb_final[anchor:], rate_ratio=rate_ratio)
            local_start = (pay_origin - anchor) / rate_ratio
            trk_post = track_fine_cfo_and_sro_from_uws(
                sub_corr, local_start, n_total_blocks, n_data, n_uw, baud, alpha, self.sim_cfg.fs_hz, self.bench.ZC_ROOT
            )
            total_cfo += trk_post.fine_cfo_hz
            t_sub = np.arange(len(sub_corr), dtype=np.float64) / self.sim_cfg.fs_hz
            sub_corr = sub_corr * np.exp(-2j * np.pi * trk_post.fine_cfo_hz * t_sub)
            mf_final = _fast_matched_filter_bb(sub_corr, sps=sps, alpha=alpha, span_symbols=self.bench.RRC_SPAN_SYM)
            start_final = local_start
            sro_pre_params = (rate_ratio, float(trk_post.fine_cfo_hz))
        else:
            mf_final = _fast_matched_filter_bb(bb_final, sps=sps, alpha=alpha, span_symbols=self.bench.RRC_SPAN_SYM)
            start_final = pay_origin

        all_rx_syms = _sample_symbols_fractional(mf_final, start_final, n_uw + n_total_blocks * n_block, sps)
        all_rx_syms_raw = all_rx_syms
        all_rx_syms_notched, n_notches = self.bench._suppress_narrowband_qrm(
            all_rx_syms_raw, narrow_mode=narrow
        )
        notch_omegas: list[float] = (
            list(getattr(self.bench, "_last_notch_omegas", [])) if n_notches > 0 else []
        )

        # The notcher can mistake a data-induced spectral line (long runs of identical payload bytes;
        # there is no TX scrambler) for CW QRM and notch the wanted signal. When it fired, also keep
        # the un-notched stream and fall back to it if the notched decode fails (matches Rust).
        def _prep_stream(syms: np.ndarray) -> dict[str, Any]:
            syms_h, hum_f0_c, hum_gain_c = self.bench._cancel_uw_mains_hum(
                syms, n_total_blocks, n_data, n_uw, l_pre, l_post, baud
            )
            tau_c, coh_c = self.bench.measure_uw_channel_metrics(
                syms_h, n_total_blocks, n_data, n_uw, l_pre, l_post, baud
            )
            return {
                "pay_rx_syms": syms_h[hdr_blk * n_block :],
                "hum_f0": hum_f0_c,
                "hum_gain_db": hum_gain_c,
                "tau_rms_ms": tau_c,
                "dop_coh": coh_c,
                "est_dop_hz": doppler_hz_from_coherence(coh_c, float(n_block) / float(baud)),
            }

        preps = [_prep_stream(all_rx_syms_notched)]
        if n_notches > 0:
            preps.append(_prep_stream(all_rx_syms_raw))

        pre_rx_cache: dict[str, np.ndarray | None] = {}

        def _get_pre_rx_syms(prep_idx: int, eff_coh: float) -> np.ndarray | None:
            if narrow or eff_coh < 0.96:
                return None
            if "raw" not in pre_rx_cache:
                pre_len = len(get_preamble_symbols(False))
                pre_span_i = pre_len * sps
                pre_span = float(pre_span_i)
                raw_pre: np.ndarray | None = None
                if start_final >= pre_span:
                    raw_pre = _sample_symbols_fractional(mf_final, start_final - pre_span, pre_len, sps)
                elif pay_origin >= pre_span:
                    origin_floor = max(0, int(math.floor(pay_origin)))
                    pad = 256
                    win_lo = max(0, origin_floor - pre_span_i - pad)
                    win_hi = min(len(bb_final), origin_floor + pad + 1)
                    if win_hi > win_lo:
                        if sro_pre_params is not None:
                            rate_ratio_p, post_cfo_p = sro_pre_params
                            pre_corr = resample_fractional_sro(bb_final[win_lo:win_hi], rate_ratio=rate_ratio_p)
                            local_pay = (pay_origin - win_lo) / rate_ratio_p
                            t_pre = np.arange(len(pre_corr), dtype=np.float64) / self.sim_cfg.fs_hz
                            pre_bb = pre_corr * np.exp(-2j * np.pi * post_cfo_p * t_pre)
                        else:
                            pre_bb = bb_final[win_lo:win_hi]
                            local_pay = pay_origin - win_lo
                        if local_pay >= pre_span:
                            mf_pre = _fast_matched_filter_bb(
                                pre_bb, sps=sps, alpha=alpha, span_symbols=self.bench.RRC_SPAN_SYM
                            )
                            raw_pre = _sample_symbols_fractional(mf_pre, local_pay - pre_span, pre_len, sps)
                pre_rx_cache["raw"] = raw_pre
            if prep_idx == 0 and notch_omegas:
                if "notched" not in pre_rx_cache:
                    raw_pre = pre_rx_cache["raw"]
                    pre_rx_cache["notched"] = (
                        self.bench._apply_narrowband_notches(raw_pre, notch_omegas)
                        if raw_pre is not None
                        else None
                    )
                return pre_rx_cache["notched"]
            return pre_rx_cache["raw"]

        # 4. Payload equalization + Type-II IR-HARQ soft-LLR combining!
        gear = self.gears[hdr.gear_id]
        harq_codec = get_ir_harq_codec(gear.code_rate)
        n_cw = max(1, int(math.ceil(((hdr.payload_len + 4) * 8) / float(harq_codec.k_bits))))
        rv = hdr.rv
        bits_per_cw = harq_codec.rv_bit_length(rv)
        total_coded_bits = n_cw * bits_per_cw
        rv_tag = _interleaver_tag_for_rv(rv)
        _, inv_perm = closed_form_interleaver(total_coded_bits, tag=rv_tag)

        key = (hdr.callsign, hdr.seq_num, hdr.gear_id, hdr.payload_len)
        existing = self._soft_buf.get(key)

        # Fast path: fresh self-decodable RV0 or RV3 without prior buffer tries full 3-pass Turbo TV-MMSE/FDE first!
        if rv in (0, 3) and existing is None:
            for prep_idx, prep in enumerate(preps):
                info_bits, eq_syms_fast, h_blocks_fast, _, est_snr_db, evm_db = self.bench._equalize_and_decode_blocks(
                    prep["pay_rx_syms"], hdr.n_payload_blocks, n_data, n_uw, l_pre, l_post,
                    gear.modulation, gear.code_rate, n_cw, rv_tag,
                    turbo_passes=turbo_passes, llr_clip=blk_cfg.llr_clip,
                )
                payload, pay_ok = unpack_payload_with_crc32(bits_to_bytes(info_bits), hdr.payload_len)
                eff_coh = max(trk_full.uw_coherence, prep["dop_coh"]) if (prep_idx == 0 and notch_omegas) else trk_full.uw_coherence
                if not pay_ok or (evm_db + est_snr_db) > 2.5:
                    pre_syms = _get_pre_rx_syms(prep_idx, eff_coh)
                    if pre_syms is not None:
                        cir_pre = self.bench.estimate_preamble_wide_cir(
                            pre_syms, prep["pay_rx_syms"], hdr.n_payload_blocks, n_data, n_uw, l_pre, l_post
                        )
                        if cir_pre is not None:
                            alt_bits, alt_eq, alt_hb, _, alt_snr, alt_evm = self.bench._equalize_and_decode_blocks(
                                prep["pay_rx_syms"], hdr.n_payload_blocks, n_data, n_uw, l_pre, l_post,
                                gear.modulation, gear.code_rate, n_cw, rv_tag,
                                turbo_passes=turbo_passes, llr_clip=blk_cfg.llr_clip, cir=cir_pre,
                            )
                            alt_pay, alt_ok = unpack_payload_with_crc32(bits_to_bytes(alt_bits), hdr.payload_len)
                            h_prof_uw = summarize_h_profile_db(h_blocks_fast)
                            has_both_edges = len(h_prof_uw) >= 4 and (-h_prof_uw[0] >= 3.0) and (-h_prof_uw[-1] >= 3.0)
                            if (alt_ok and not pay_ok) or (
                                alt_ok and pay_ok and has_both_edges and eff_coh >= 0.985 and alt_evm < evm_db - 1.5
                            ):
                                eq_syms_fast, h_blocks_fast, est_snr_db, evm_db = alt_eq, alt_hb, alt_snr, alt_evm
                                payload, pay_ok = alt_pay, True
                if pay_ok:
                    mean_h_pwr = float(np.mean(np.abs(h_blocks_fast) ** 2)) if h_blocks_fast.size else 1.0
                    est_nv_fast = mean_h_pwr / max(10.0 ** (est_snr_db / 10.0), 1e-6)
                    return HARQRxResult(
                        detected=True, header_ok=True, payload_ok=True, header=hdr, payload=payload,
                        rv=rv, harq_combined=False, harq_rv_count=1, next_rv_needed=0,
                        total_cfo_hz=total_cfo, sro_ppm=sro_ppm, est_snr_db=est_snr_db, evm_db=evm_db,
                        hum_freq_hz=prep["hum_f0"], hum_gain_db=prep["hum_gain_db"],
                        delay_spread_ms=prep["tau_rms_ms"], doppler_coherence=prep["dop_coh"],
                        est_doppler_hz=prep["est_dop_hz"],
                        ch_h_profile_db=summarize_h_profile_db(h_blocks_fast),
                        est_noise_var=est_nv_fast,
                        blanked_fraction=float(burst_blanked_frac),
                        carrier_hz=float(carrier_hz), sync=sync, tracking=trk_full,
                        eq_symbols=eq_syms_fast[:512] if eq_syms_fast is not None else None,
                    )

        # Soft-buffer HARQ combining (RV0 fail, or RV1/RV2/RV3 repair!). Each candidate stream is
        # combined into a copy of the soft entry; the first that passes CRC wins, otherwise the
        # candidate with the best post-EQ EVM is the one kept in the HARQ buffer. PRE25 is only
        # evaluated lazily when the 15-tap UW candidate fails CRC.
        base_entry = existing if existing is not None else HARQSoftEntry(
            seq=hdr.seq_num, gear_id=hdr.gear_id, payload_len=hdr.payload_len,
            code_rate=gear.code_rate, n_cw=n_cw,
        )
        chosen: dict[str, Any] | None = None
        for prep_idx, prep in enumerate(preps):
            uw_res = self._equalize_to_llrs(
                prep["pay_rx_syms"], hdr.n_payload_blocks, n_data, n_uw, l_pre, l_post, gear.modulation,
                llr_clip=blk_cfg.llr_clip,
            )
            uw_prof = summarize_h_profile_db(uw_res[2])
            uw_both_edges = len(uw_prof) >= 4 and (-uw_prof[0] >= 3.0) and (-uw_prof[-1] >= 3.0)

            eff_coh = max(trk_full.uw_coherence, prep["dop_coh"]) if (prep_idx == 0 and notch_omegas) else trk_full.uw_coherence
            def _eval_cand(res_tuple: tuple[Any, ...], is_pre: bool) -> bool:
                nonlocal chosen
                llrs_all, eq_syms_soft, h_blocks_soft, est_nv_soft, est_snr_db, evm_db = res_tuple
                llrs_cw = llrs_all[:total_coded_bits][inv_perm].reshape(n_cw, bits_per_cw)
                entry = copy.deepcopy(base_entry)
                entry.add_llrs(rv, llrs_cw)
                info_hat, _, _ = entry.decode_combined(max_iter=max(35, self.sim_cfg.ldpc_max_iter), llr_clip=blk_cfg.llr_clip)
                dec_bytes = bits_to_bytes(info_hat.reshape(-1))
                payload, pay_ok = unpack_payload_with_crc32(dec_bytes, hdr.payload_len)
                if chosen is None:
                    better = True
                elif pay_ok:
                    better = not chosen["pay_ok"]
                elif chosen["pay_ok"]:
                    better = False
                elif is_pre and not chosen["is_pre"]:
                    better = uw_both_edges and eff_coh >= 0.985 and evm_db < chosen["evm_db"] - 1.5
                else:
                    better = evm_db < chosen["evm_db"]
                if better:
                    chosen = {
                        "prep": prep, "is_pre": is_pre, "entry": entry, "payload": payload, "pay_ok": pay_ok,
                        "raw_dec_bytes": dec_bytes[: hdr.payload_len], "eq_syms": eq_syms_soft,
                        "h_blocks": h_blocks_soft, "est_nv": est_nv_soft, "est_snr_db": est_snr_db, "evm_db": evm_db,
                    }
                return pay_ok

            if _eval_cand(uw_res, False):
                break
            pre_syms = _get_pre_rx_syms(prep_idx, eff_coh)
            if pre_syms is not None:
                cir_pre = self.bench.estimate_preamble_wide_cir(
                    pre_syms, prep["pay_rx_syms"], hdr.n_payload_blocks, n_data, n_uw, l_pre, l_post
                )
                if cir_pre is not None:
                    pre_res = self.bench.equalize_blocks_to_llrs(
                        prep["pay_rx_syms"], hdr.n_payload_blocks, n_data, n_uw, l_pre, l_post, gear.modulation,
                        llr_clip=blk_cfg.llr_clip, cir=cir_pre,
                    )
                    if _eval_cand(pre_res, True):
                        break
        assert chosen is not None
        prep = chosen["prep"]
        entry = chosen["entry"]
        pay_ok = chosen["pay_ok"]
        rv_count = entry.rv_count
        next_rv = entry.next_requested_rv()
        if pay_ok:
            self._soft_buf.pop(key, None)
        else:
            if key not in self._soft_buf and len(self._soft_buf) >= self.max_harq_entries:
                oldest_key = next(iter(self._soft_buf))
                del self._soft_buf[oldest_key]
            self._soft_buf[key] = entry
        eq_syms_soft = chosen["eq_syms"]

        return HARQRxResult(
            detected=True,
            header_ok=True,
            payload_ok=pay_ok,
            header=hdr,
            payload=chosen["payload"] if pay_ok else b"",
            rv=rv,
            harq_combined=(rv_count > 1),
            harq_rv_count=rv_count,
            next_rv_needed=0 if pay_ok else next_rv,
            total_cfo_hz=total_cfo,
            sro_ppm=sro_ppm,
            est_snr_db=chosen["est_snr_db"],
            evm_db=chosen["evm_db"],
            hum_freq_hz=prep["hum_f0"],
            hum_gain_db=prep["hum_gain_db"],
            delay_spread_ms=prep["tau_rms_ms"],
            doppler_coherence=prep["dop_coh"],
            est_doppler_hz=prep["est_dop_hz"],
            ch_h_profile_db=summarize_h_profile_db(chosen["h_blocks"]),
            est_noise_var=float(chosen["est_nv"]),
            blanked_fraction=float(burst_blanked_frac),
            carrier_hz=float(carrier_hz),
            sync=sync,
            tracking=trk_full,
            raw_decoded_bytes=b"" if pay_ok else chosen["raw_dec_bytes"],
            eq_symbols=eq_syms_soft[:512] if eq_syms_soft is not None else None,
        )

    def decode_harq_usb_audio(
        self,
        audio: np.ndarray,
        fs_audio: float = AUDIO_FS_HZ,
        carrier_hz: float = USB_CARRIER_HZ,
        mode: str = "auto",
        max_cfo_hz: float = 250.0,
        blanker: BlankerConfig | None = None,
        turbo_passes: int = 3,
    ) -> HARQRxResult:
        bb = usb_audio_to_baseband(audio, fs_audio=fs_audio, fs_bb=BASEBAND_FS_HZ, carrier_hz=carrier_hz)
        res = self.decode_harq_baseband(
            bb, mode=mode, max_cfo_hz=max_cfo_hz, blanker=blanker, turbo_passes=turbo_passes, carrier_hz=carrier_hz
        )
        res.carrier_hz = float(carrier_hz)
        return res
