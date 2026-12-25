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

from open_hf_sim.blanker import apply_pre_acq_qrn_blanker, apply_qrn_blanker  # noqa: E402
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
    SHORT_SACK_FAST_BLOCKS,
    SHORT_SACK_ROBUST_BLOCKS,
    ShortSack,
    pack_short_sack,
    unpack_header,
    unpack_payload_with_crc32,
    unpack_short_sack,
)
from open_hf_bench.modem import (  # noqa: E402
    BenchModem,
    H_PROFILE_BINS,
    TxResult,
    _sample_symbols_fractional,
    header_is_consistent,
    payload_n_data_for_gear,
    summarize_h_profile_db,
)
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
    cw_notched_bins: int = 0
    carrier_hz: float = USB_CARRIER_HZ
    sync: SyncAcquisition | None = None
    tracking: TrackingEstimate | None = None
    raw_decoded_bytes: bytes = b""  # Exposed on outer CRC-32 failure so DATA_BURST can salvage intact subframes (#11)
    eq_symbols: np.ndarray | None = None  # Equalized payload symbols for OHFT constellation telemetry
    short_sack: ShortSack | None = None  # Decoded Compact Narrow Short-SACK (1.48 s QPSK / 1.88 s BPSK)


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

    # 45 s covers 19.34 s narrow DATA_BURSTs + PTT overhead + up to 15 s narrow/responder retry timeouts.
    HEADER_COMBINE_TTL_SEC = 45.0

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
        pay_n_data = payload_n_data_for_gear(gear.gear_id, n_data)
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
        n_pay_blocks = max(1, int(math.ceil(syms_needed / float(pay_n_data))))
        if n_pay_blocks > 255:
            raise ValueError(
                f"Payload ({len(payload)} B) requires {n_pay_blocks} blocks in {gear.gear_id} (header max is 255); "
                "split chunk to fit gear.max_chunk_bytes."
            )
        slot_bits = n_pay_blocks * pay_n_data * m_pay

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
        hdr_blocks_arr = hdr_syms.reshape(hdr_blk, n_data)
        uw_hdr = np.broadcast_to(uw[None, :], (hdr_blk, n_uw))
        pay_blocks_arr = pay_syms.reshape(n_pay_blocks, pay_n_data)
        uw_pay = np.broadcast_to(uw[None, :], (n_pay_blocks, n_uw))
        framed = np.concatenate([
            uw,
            np.concatenate([hdr_blocks_arr, uw_hdr], axis=1).reshape(-1),
            np.concatenate([pay_blocks_arr, uw_pay], axis=1).reshape(-1),
        ])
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

    def encode_narrow_short_sack(
        self,
        ss: ShortSack,
        carrier_hz: float = USB_CARRIER_HZ,
        peak_dbfs: float = -1.5,
    ) -> TxResult:
        """Encode Compact Narrow Short-SACK (1.48 s QPSK or 1.88 s pi/2-BPSK, bit-exact with Rust)."""
        baud, alpha, sps, n_data, n_uw, _, _, _ = self.bench._mode_geom(True)
        raw = pack_short_sack(ss)
        info96 = bytes_to_bits(raw)
        if ss.robust_bpsk:
            rate, const_name, n_blocks = "2/3", "pi2_bpsk", SHORT_SACK_ROBUST_BLOCKS
        else:
            rate, const_name, n_blocks = "1/2", "qpsk", SHORT_SACK_FAST_BLOCKS
        ldpc = get_ldpc_code(rate)
        full_info = np.zeros(ldpc.k_bits, dtype=np.uint8)
        full_info[:96] = info96
        cw = ldpc.encode(full_info)
        tx_bits = np.concatenate([cw[:96], cw[ldpc.k_bits :]])
        perm, _ = closed_form_interleaver(len(tx_bits), tag=INTERLEAVER_TAG_HEADER)
        syms = map_bits(tx_bits[perm], get_constellation(const_name))
        assert len(syms) == n_blocks * n_data

        pre = get_preamble_symbols(True)
        uw = zadoff_chu_sequence(n_uw, root=self.bench.ZC_ROOT)
        blocks = syms.reshape(n_blocks, n_data)
        uw_rep = np.broadcast_to(uw[None, :], (n_blocks, n_uw))
        framed = np.concatenate([uw, np.concatenate([blocks, uw_rep], axis=1).reshape(-1)])
        stream = np.concatenate([pre, framed])
        tx_bb = rrc_upsample_filter(stream, sps=sps, alpha=alpha, span_symbols=self.bench.RRC_SPAN_SYM)
        trim = self.bench.RRC_SPAN_SYM * sps
        steady = tx_bb[trim:-trim]
        rms = math.sqrt(float(np.mean(steady.real ** 2 + steady.imag ** 2)))
        tx_bb = tx_bb / max(rms, 1e-12)
        papr_999, _ = measure_papr(tx_bb[trim:-trim])
        spec = measure_spectrum_and_acpr(tx_bb[trim:-trim], fs_hz=self.sim_cfg.fs_hz, mask_bw_hz=500.0)
        usb_audio = baseband_to_usb_audio(
            tx_bb,
            fs_bb=self.sim_cfg.fs_hz,
            fs_audio=AUDIO_FS_HZ,
            carrier_hz=carrier_hz,
            peak_dbfs=peak_dbfs,
        )
        syn_hdr = BurstHeader(
            gear_id="G0" if ss.robust_bpsk else "N0",
            narrow_mode=True,
            n_payload_blocks=n_blocks,
            payload_len=len(raw),
            callsign="",
            seq_num=ss.ack_seq,
            rv=0,
        )
        return TxResult(
            header=syn_hdr,
            baseband_iq=tx_bb,
            usb_audio=usb_audio,
            fs_bb=self.sim_cfg.fs_hz,
            fs_audio=AUDIO_FS_HZ,
            duration_sec=len(tx_bb) / self.sim_cfg.fs_hz,
            papr_999_db=papr_999,
            spectrum=spec,
        )

    def try_decode_narrow_short_sack_syms(
        self,
        rx_syms: np.ndarray,
        robust_bpsk: bool,
        llr_clip: float = 20.0,
    ) -> tuple[ShortSack, float, float, float] | None:
        """Attempt to decode a Compact Narrow Short-SACK from narrow symbols (matches Rust)."""
        _, _, _, n_data, n_uw, _, l_pre, l_post = self.bench._mode_geom(True)
        n_block = n_data + n_uw
        if robust_bpsk:
            rate, const_name, n_blocks = "2/3", "pi2_bpsk", SHORT_SACK_ROBUST_BLOCKS
        else:
            rate, const_name, n_blocks = "1/2", "qpsk", SHORT_SACK_FAST_BLOCKS
        need_syms = n_uw + n_blocks * n_block
        if len(rx_syms) < need_syms:
            return None
        llrs_all, _, _, est_nv, est_snr_db, evm_db = self._equalize_to_llrs(
            rx_syms[:need_syms], n_blocks, n_data, n_uw, l_pre, l_post, const_name, llr_clip=llr_clip
        )
        ldpc = get_ldpc_code(rate)
        m_bits = ldpc.n_bits - ldpc.k_bits
        tx_len = 96 + m_bits
        _, inv_perm = closed_form_interleaver(tx_len, tag=INTERLEAVER_TAG_HEADER)
        full_llr = np.full(ldpc.n_bits, 30.0, dtype=np.float64)
        full_llr[:96] = llrs_all[inv_perm[:96]]
        full_llr[ldpc.k_bits :] = llrs_all[inv_perm[96:]]
        dec_info, _, _, _ = ldpc.decode(full_llr[None, :], max_iter=50, llr_clip=llr_clip)
        raw = bits_to_bytes(dec_info.reshape(-1)[:96])
        ss = unpack_short_sack(raw)
        if ss is None or ss.robust_bpsk != robust_bpsk:
            return None
        return ss, float(est_snr_db), float(evm_db), float(est_nv)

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

        # 1. Async m-sequence preamble acquisition (with local-block-kurtosis pre-blanking rescue ONLY
        # when initial acquisition fails under severe impulsive QRN; matches Rust modem.rs).
        def _run_acq(buf: np.ndarray) -> SyncAcquisition:
            if mode == "wide":
                return acquire_preamble(buf, fs_hz=self.sim_cfg.fs_hz, narrow_mode=False, max_cfo_hz=max_cfo_hz)
            if mode == "narrow":
                return acquire_preamble(buf, fs_hz=self.sim_cfg.fs_hz, narrow_mode=True, max_cfo_hz=max_cfo_hz)
            sync_w = acquire_preamble(buf, fs_hz=self.sim_cfg.fs_hz, narrow_mode=False, max_cfo_hz=max_cfo_hz)
            sync_n = acquire_preamble(buf, fs_hz=self.sim_cfg.fs_hz, narrow_mode=True, max_cfo_hz=max_cfo_hz)
            if sync_w.detected and sync_n.detected:
                return sync_w if sync_w.metric_z >= sync_n.metric_z else sync_n
            if sync_w.detected:
                return sync_w
            if sync_n.detected:
                return sync_n
            return sync_w if sync_w.metric_z >= sync_n.metric_z else sync_n

        sync = _run_acq(sig)
        if not sync.detected and blk_cfg.enabled:
            pre_clean, fired = apply_pre_acq_qrn_blanker(sig, blk_cfg)
            if fired:
                retry_sync = _run_acq(pre_clean)
                if retry_sync.detected:
                    sync = retry_sync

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
        t_all = np.arange(len(sig), dtype=np.float64) / self.sim_cfg.fs_hz

        def _try_short_sack_decode() -> HARQRxResult | None:
            if not narrow:
                return None
            avail_samples = max(0, len(sig) - max(0, int(math.floor(sync.payload_start_sample_bb))))
            avail_syms = avail_samples // sps
            for rb in (False, True):
                n_blk = SHORT_SACK_ROBUST_BLOCKS if rb else SHORT_SACK_FAST_BLOCKS
                need_syms = n_uw + n_blk * n_block
                if avail_syms + 4 < need_syms:
                    continue
                sig_ss = sig.copy()
                lo = max(0, int(math.floor(sync.payload_start_sample_bb)) - 2 * sps)
                hi = min(len(sig_ss), int(math.ceil(sync.payload_start_sample_bb + (need_syms + 4) * sps)))
                bf = 0.0
                if hi > lo + 64:
                    sig_ss[lo:hi], bf = apply_qrn_blanker(sig[lo:hi], blk_cfg)
                bb_1 = sig_ss * np.exp(-2j * np.pi * sync.cfo_hz * t_all)
                mf_1 = _fast_matched_filter_bb(bb_1, sps=sps, alpha=alpha, span_symbols=self.bench.RRC_SPAN_SYM)
                st_ss = refine_earliest_path_from_uws(
                    mf_1, sync.payload_start_sample_bb, n_blk, n_data, n_uw, sps, l_pre, l_post, self.bench.ZC_ROOT
                )
                trk_ss = track_fine_cfo_and_sro_from_uws(
                    bb_1, st_ss, n_blk, n_data, n_uw, baud, alpha, self.sim_cfg.fs_hz, self.bench.ZC_ROOT
                )
                fine_cfo = trk_ss.fine_cfo_hz if (trk_ss.uw_coherence >= 0.70 or abs(trk_ss.fine_cfo_hz) < 1.2) else 0.0
                tot_cfo = sync.cfo_hz + fine_cfo
                bb_2 = sig_ss * np.exp(-2j * np.pi * tot_cfo * t_all)
                mf_2 = _fast_matched_filter_bb(bb_2, sps=sps, alpha=alpha, span_symbols=self.bench.RRC_SPAN_SYM)
                syms_raw = _sample_symbols_fractional(mf_2, st_ss, need_syms, sps)
                syms_n, n_notches_ss = self.bench._suppress_narrowband_qrm(syms_raw, narrow_mode=True)
                dec = self.try_decode_narrow_short_sack_syms(syms_n, rb, blk_cfg.llr_clip)
                used_syms = syms_n
                if dec is None and n_notches_ss > 0:
                    dec = self.try_decode_narrow_short_sack_syms(syms_raw, rb, blk_cfg.llr_clip)
                    used_syms = syms_raw
                if dec is not None:
                    ss, est_snr_ss, evm_ss, nvar_ss = dec
                    tau_ss, coh_ss = self.bench.measure_uw_channel_metrics(
                        used_syms, n_blk, n_data, n_uw, l_pre, l_post, baud
                    )
                    syn_hdr = BurstHeader(
                        gear_id="G0" if ss.robust_bpsk else "N0",
                        narrow_mode=True,
                        n_payload_blocks=n_blk,
                        payload_len=12,
                        callsign="",
                        seq_num=ss.ack_seq,
                        rv=0,
                    )
                    return HARQRxResult(
                        detected=True, header_ok=True, payload_ok=True, header=syn_hdr, payload=b"",
                        rv=0, harq_combined=False, harq_rv_count=1, next_rv_needed=0,
                        total_cfo_hz=tot_cfo, sro_ppm=trk_ss.sro_ppm, est_snr_db=est_snr_ss, evm_db=evm_ss,
                        delay_spread_ms=tau_ss, doppler_coherence=coh_ss,
                        est_doppler_hz=doppler_hz_from_coherence(coh_ss, float(n_block) / float(baud)),
                        est_noise_var=nvar_ss, blanked_fraction=float(bf),
                        carrier_hz=float(carrier_hz), sync=sync, tracking=trk_ss,
                        short_sack=ss,
                    )
            return None

        if narrow:
            avail_syms = max(0, len(sig) - max(0, int(math.floor(sync.payload_start_sample_bb)))) // sps
            if avail_syms + 4 < n_uw + hdr_blk * n_block:
                ss_res = _try_short_sack_decode()
                if ss_res is not None:
                    return ss_res

        # 2. Header-window blanking + earliest-path UW re-centering + fine CFO + rugged R=1/4 header decode
        sig_clean = sig.copy()
        hdr_lo = max(0, int(math.floor(sync.payload_start_sample_bb)) - 2 * sps)
        hdr_hi = min(len(sig_clean), int(math.ceil(sync.payload_start_sample_bb + (n_uw + hdr_blk * n_block + 4) * sps)))
        hdr_blanked_frac = 0.0
        if hdr_hi > hdr_lo + 64:
            sig_clean[hdr_lo:hdr_hi], hdr_blanked_frac = apply_qrn_blanker(sig[hdr_lo:hdr_hi], blk_cfg)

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
        hdr_slot_key = (bool(narrow), int(round(float(carrier_hz) / 50.0)))
        prev_hdr_soft = list(self._hdr_soft_buf[hdr_slot_key]) if (narrow and hdr_slot_key in self._hdr_soft_buf) else None
        hdr, hdr_ok, est_snr_hdr, evm_hdr = self._decode_header_with_combining(
            hdr_rx_syms, hdr_blk, n_data, n_uw, l_pre, l_post, narrow, carrier_hz, blk_cfg.llr_clip
        )
        if not hdr_ok or hdr is None:
            ss_res = _try_short_sack_decode()
            if ss_res is not None:
                if prev_hdr_soft is not None:
                    self._hdr_soft_buf[hdr_slot_key] = prev_hdr_soft
                else:
                    self._hdr_soft_buf.pop(hdr_slot_key, None)
                return ss_res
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
        pay_n_data = payload_n_data_for_gear(hdr.gear_id, n_data)
        pay_n_block = pay_n_data + n_uw
        split_pay_geom = pay_n_data != n_data
        if split_pay_geom:
            trk_origin_guess = hdr_start_bb + float(hdr_blk * n_block * sps)
            trk_blocks = int(hdr.n_payload_blocks)
            trk_n_data = pay_n_data
            trk_n_block = pay_n_block
            pay_sym_off = 0
        else:
            trk_origin_guess = hdr_start_bb
            trk_blocks = hdr_blk + hdr.n_payload_blocks
            trk_n_data = n_data
            trk_n_block = n_block
            pay_sym_off = hdr_blk * n_block

        burst_lo = max(0, int(math.floor(trk_origin_guess)) - 4 * sps)
        burst_hi = min(len(sig), int(math.ceil(trk_origin_guess + (n_uw + trk_blocks * trk_n_block + 4) * sps)))
        sig_clean = sig.copy()
        burst_blanked_frac = float(hdr_blanked_frac)
        if burst_hi > burst_lo + 64:
            sig_clean[burst_lo:burst_hi], burst_blanked_frac = apply_qrn_blanker(sig[burst_lo:burst_hi], blk_cfg)
        bb_c2 = sig_clean * np.exp(-2j * np.pi * cfo_so_far * t_all)
        mf_full_pre = _fast_matched_filter_bb(bb_c2, sps=sps, alpha=alpha, span_symbols=self.bench.RRC_SPAN_SYM)
        pay_origin = refine_earliest_path_from_uws(
            mf_full_pre, trk_origin_guess, trk_blocks, trk_n_data, n_uw, sps, l_pre, l_post, self.bench.ZC_ROOT
        )

        trk_full = track_fine_cfo_and_sro_from_uws(
            bb_c2, pay_origin, trk_blocks, trk_n_data, n_uw, baud, alpha, self.sim_cfg.fs_hz, self.bench.ZC_ROOT
        )
        full_fine_cfo = trk_full.fine_cfo_hz if (trk_full.uw_coherence >= 0.70 or abs(trk_full.fine_cfo_hz) < 1.0) else 0.0
        total_cfo = cfo_so_far + full_fine_cfo
        sro_ppm = trk_full.sro_ppm
        bb_final = sig_clean * np.exp(-2j * np.pi * total_cfo * t_all)

        est_drift_syms = abs(sro_ppm) * 1e-6 * float(trk_blocks * trk_n_block)
        sro_pre_params: tuple[float, float] | None = None
        if est_drift_syms > 0.04 and abs(sro_ppm) > 2.0 and trk_full.uw_coherence >= 0.65:
            pre_pad = min(int(math.floor(pay_origin)), 256)
            anchor = int(math.floor(pay_origin)) - pre_pad
            rate_ratio = 1.0 + sro_ppm * 1e-6
            sub_corr = resample_fractional_sro(bb_final[anchor:], rate_ratio=rate_ratio)
            local_start = (pay_origin - anchor) / rate_ratio
            trk_post = track_fine_cfo_and_sro_from_uws(
                sub_corr, local_start, trk_blocks, trk_n_data, n_uw, baud, alpha, self.sim_cfg.fs_hz, self.bench.ZC_ROOT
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

        all_rx_syms = _sample_symbols_fractional(mf_final, start_final, n_uw + trk_blocks * trk_n_block, sps)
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
        def _prep_stream(syms: np.ndarray, notched_bins: int) -> dict[str, Any]:
            syms_h, hum_f0_c, hum_gain_c = self.bench._cancel_uw_mains_hum(
                syms, trk_blocks, trk_n_data, n_uw, l_pre, l_post, baud
            )
            tau_c, coh_c = self.bench.measure_uw_channel_metrics(
                syms_h, trk_blocks, trk_n_data, n_uw, l_pre, l_post, baud
            )
            return {
                "pay_rx_syms": syms_h[pay_sym_off:],
                "hum_f0": hum_f0_c,
                "hum_gain_db": hum_gain_c,
                "tau_rms_ms": tau_c,
                "dop_coh": coh_c,
                "est_dop_hz": doppler_hz_from_coherence(coh_c, float(trk_n_block) / float(baud)),
                "cw_notched_bins": int(notched_bins),
            }

        preps = [_prep_stream(all_rx_syms_notched, n_notches)]
        if n_notches > 0:
            preps.append(_prep_stream(all_rx_syms_raw, 0))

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
        # Preserve best 3-pass turbo raw_decoded_bytes on failure for partial DATA_BURST salvage (matches Rust).
        best_turbo_fail_raw: tuple[float, bytes] | None = None
        if rv in (0, 3) and existing is None:
            for prep_idx, prep in enumerate(preps):
                info_bits, eq_syms_fast, h_blocks_fast, _, est_snr_db, evm_db = self.bench._equalize_and_decode_blocks(
                    prep["pay_rx_syms"], hdr.n_payload_blocks, pay_n_data, n_uw, l_pre, l_post,
                    gear.modulation, gear.code_rate, n_cw, rv_tag,
                    turbo_passes=turbo_passes, llr_clip=blk_cfg.llr_clip,
                )
                ch_prof_fast = getattr(self.bench, "_last_ls_h_profile_db", None) or summarize_h_profile_db(h_blocks_fast)
                raw_bytes_fast = bits_to_bytes(info_bits)
                payload, pay_ok = unpack_payload_with_crc32(raw_bytes_fast, hdr.payload_len)
                eff_coh = max(trk_full.uw_coherence, prep["dop_coh"]) if (prep_idx == 0 and notch_omegas) else trk_full.uw_coherence
                if not pay_ok or (evm_db + est_snr_db) > 2.0 or (eff_coh >= 0.985 and hdr.n_payload_blocks >= 8):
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
                            alt_raw_bytes = bits_to_bytes(alt_bits)
                            alt_pay, alt_ok = unpack_payload_with_crc32(alt_raw_bytes, hdr.payload_len)
                            if (alt_ok and not pay_ok) or (
                                alt_ok and pay_ok and eff_coh >= 0.985 and alt_evm < evm_db - 0.25
                            ):
                                eq_syms_fast, h_blocks_fast, est_snr_db, evm_db = alt_eq, alt_hb, alt_snr, alt_evm
                                ch_prof_fast = summarize_h_profile_db(alt_hb)
                                raw_bytes_fast = alt_raw_bytes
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
                        ch_h_profile_db=ch_prof_fast,
                        est_noise_var=est_nv_fast,
                        blanked_fraction=float(burst_blanked_frac),
                        cw_notched_bins=int(prep["cw_notched_bins"]),
                        carrier_hz=float(carrier_hz), sync=sync, tracking=trk_full,
                        eq_symbols=eq_syms_fast[:512] if eq_syms_fast is not None else None,
                    )
                cand_raw = raw_bytes_fast[: hdr.payload_len]
                if best_turbo_fail_raw is None or evm_db < best_turbo_fail_raw[0]:
                    best_turbo_fail_raw = (evm_db, cand_raw)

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
                prep["pay_rx_syms"], hdr.n_payload_blocks, pay_n_data, n_uw, l_pre, l_post, gear.modulation,
                llr_clip=blk_cfg.llr_clip,
            )
            uw_ls_prof = getattr(self.bench, "_last_ls_h_profile_db", None) or summarize_h_profile_db(uw_res[2])

            eff_coh = max(trk_full.uw_coherence, prep["dop_coh"]) if (prep_idx == 0 and notch_omegas) else trk_full.uw_coherence
            def _eval_cand(res_tuple: tuple[Any, ...], is_pre: bool, ch_prof: list[float]) -> bool:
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
                    better = eff_coh >= 0.985 and evm_db < chosen["evm_db"] - 0.5
                else:
                    better = evm_db < chosen["evm_db"]
                if better:
                    chosen = {
                        "prep": prep, "is_pre": is_pre, "entry": entry, "payload": payload, "pay_ok": pay_ok,
                        "raw_dec_bytes": dec_bytes[: hdr.payload_len], "eq_syms": eq_syms_soft,
                        "h_blocks": h_blocks_soft, "ch_prof": ch_prof, "est_nv": est_nv_soft, "est_snr_db": est_snr_db, "evm_db": evm_db,
                    }
                return pay_ok

            if _eval_cand(uw_res, False, uw_ls_prof):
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
                    if _eval_cand(pre_res, True, summarize_h_profile_db(pre_res[2])):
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

        final_raw_dec_bytes = (
            b""
            if pay_ok
            else (best_turbo_fail_raw[1] if (rv_count == 1 and best_turbo_fail_raw is not None) else chosen["raw_dec_bytes"])
        )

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
            ch_h_profile_db=chosen["ch_prof"],
            est_noise_var=float(chosen["est_nv"]),
            blanked_fraction=float(burst_blanked_frac),
            cw_notched_bins=int(prep["cw_notched_bins"]),
            carrier_hz=float(carrier_hz),
            sync=sync,
            tracking=trk_full,
            raw_decoded_bytes=final_raw_dec_bytes,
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
