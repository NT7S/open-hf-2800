"""IR-HARQ PHY bridge extending Phase 2 BenchModem with RV0..RV3 TX/RX & soft-LLR combining.

- RV0 bursts are 100% wire-identical to Phase 2 BenchModem bursts (`flags.rv == 0`).
- RV1 and RV2 bursts transmit ONLY the 288-bit/CW incremental parity bits (`50%` airtime!).
- RV3 bursts transmit a differently-interleaved Chase refresh of RV0 (`576` bits/CW).
- Short control frames (SACK, CONNECT, CONN_ACK, ID_FRAME) automatically use rugged low-latency
  gears (G1 Wide 600 bps or G0 Narrow 100 bps) for fast T/R turnaround.
"""

from __future__ import annotations

from dataclasses import dataclass
import math
from pathlib import Path
import sys
import numpy as np

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "sim", _REPO_ROOT / "bench"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_sim.blanker import apply_qrn_blanker  # noqa: E402
from open_hf_sim.config import BlankerConfig, SimConfig  # noqa: E402
from open_hf_sim.constellations import demap_hard, demap_llr, get_constellation, map_bits, soft_symbols_from_llrs  # noqa: E402
from open_hf_sim.filters import measure_spectrum_and_acpr, rrc_upsample_filter  # noqa: E402
from open_hf_sim.pa import measure_papr  # noqa: E402
from open_hf_sim.waveforms.uw_sc_fde import _uw_toeplitz_matrix, zadoff_chu_sequence  # noqa: E402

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
from open_hf_bench.modem import BenchModem, TxResult, _deterministic_interleaver, _sample_symbols_fractional  # noqa: E402
from open_hf_bench.sync import (  # noqa: E402
    SyncAcquisition,
    TrackingEstimate,
    _fast_matched_filter_bb,
    acquire_preamble,
    get_preamble_symbols,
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
    carrier_hz: float = USB_CARRIER_HZ
    sync: SyncAcquisition | None = None
    tracking: TrackingEstimate | None = None


def _interleaver_seed_for_rv(total_coded_bits: int, rv: int) -> int:
    """RV0 keeps exact Phase 2 seed `0x2801 + total_coded_bits`; RV1..RV3 get distinct permutations."""
    if rv == 0:
        return 0x2801 + total_coded_bits
    return 0x2801 + total_coded_bits + rv * 0x1337


class HARQPhyModem:
    """Phase 3 IR-HARQ-capable UW-SC-FDE physical-layer modem built on BenchModem."""

    def __init__(self, sim_cfg: SimConfig | None = None, max_harq_entries: int = 16) -> None:
        self.bench = BenchModem(sim_cfg)
        self.sim_cfg = self.bench.sim_cfg
        self.gears = self.bench.gears
        self.max_harq_entries = int(max_harq_entries)
        # Soft LLR buffer keyed by (callsign, seq_num, gear_id, payload_len)
        self._soft_buf: dict[tuple[str, int, str, int], HARQSoftEntry] = {}

    def clear_harq_entry(self, callsign: str, seq_num: int) -> None:
        keys = [k for k in self._soft_buf if k[0] == callsign and k[1] == seq_num]
        for k in keys:
            del self._soft_buf[k]

    def clear_peer_entries(self, callsign: str) -> None:
        cs = callsign.strip().upper()
        keys = [k for k in self._soft_buf if k[0].strip().upper() == cs]
        for k in keys:
            del self._soft_buf[k]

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
        ldpc_hdr = get_ir_harq_codec("1/3").base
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

        perm_pay, _ = _deterministic_interleaver(total_coded_bits, seed=_interleaver_seed_for_rv(total_coded_bits, rv))
        pay_interleaved = rv_coded[perm_pay]
        if slot_bits > total_coded_bits:
            pad_rng = np.random.default_rng(0x97307 + rv)
            filler = pad_rng.integers(0, 2, size=slot_bits - total_coded_bits, dtype=np.uint8)
            pay_tx_bits = np.concatenate([pay_interleaved, filler])
        else:
            pay_tx_bits = pay_interleaved
        pay_syms = map_bits(pay_tx_bits, const_pay)

        # 2. Pack rugged 24-byte BurstHeader carrying rv in flags bits 1..2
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
        perm_hdr, _ = _deterministic_interleaver(len(hdr_coded), seed=0x2800)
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
        """UW LMMSE CIR estimation + 1-pass LMMSE FDE -> soft bit LLRs + channel metadata."""
        n_block = n_data + n_uw
        const = get_constellation(const_name)
        U, n_start = _uw_toeplitz_matrix(n_uw, l_pre, l_post, root=self.bench.ZC_ROOT)
        n_obs, n_taps = U.shape
        Uh = U.conj().T

        pinv_ls = np.linalg.solve(Uh @ U + 1e-4 * np.eye(n_taps, dtype=np.complex128), Uh)
        resid_pwrs: list[float] = []
        sig_pwrs: list[float] = []
        for k in range(n_blocks + 1):
            off = k * n_block
            y_obs = rx_syms[off + n_start : off + n_start + n_obs]
            hk = pinv_ls @ y_obs
            res = y_obs - U @ hk
            dof = max(n_obs - n_taps, 1)
            resid_pwrs.append(float(np.sum(res.real ** 2 + res.imag ** 2)) / float(dof))
            sig_pwrs.append(float(np.sum(hk.real ** 2 + hk.imag ** 2)))

        est_noise_var = max(float(np.median(resid_pwrs)), 1e-7)
        est_sig_pwr = max(float(np.median(sig_pwrs)), 1e-7)
        est_snr_db = 10.0 * math.log10(est_sig_pwr / est_noise_var)

        tap_prior = max(est_sig_pwr / float(n_taps), 1e-6)
        reg = float(np.clip(est_noise_var / tap_prior, 1e-6, 4.0))
        pinv_lmmse = np.linalg.solve(Uh @ U + reg * np.eye(n_taps, dtype=np.complex128), Uh)

        h_uws = np.empty((n_blocks + 1, n_taps), dtype=np.complex128)
        for k in range(n_blocks + 1):
            off = k * n_block
            y_obs = rx_syms[off + n_start : off + n_start + n_obs]
            h_uws[k] = pinv_lmmse @ y_obs

        if n_blocks >= 2:
            num_c = float(np.abs(np.sum(np.conj(h_uws[:-1]) * h_uws[1:])))
            den_c = max(float(np.sum(np.abs(h_uws[:-1]) * np.abs(h_uws[1:]))), 1e-12)
            coh = num_c / den_c
        else:
            coh = 0.0

        H_blocks = np.empty((n_blocks, n_block), dtype=np.complex128)
        lags = np.arange(-l_pre, l_post + 1, dtype=np.int32)
        for k in range(n_blocks):
            if coh > 0.96:
                lo = max(0, k - 2)
                hi = min(n_blocks + 1, k + 4)
                h_mid = np.mean(h_uws[lo:hi], axis=0)
            else:
                h_mid = 0.5 * (h_uws[k] + h_uws[k + 1])
            h_circ = np.zeros(n_block, dtype=np.complex128)
            for i_t, lag in enumerate(lags):
                h_circ[lag % n_block] = h_mid[i_t]
            H_blocks[k] = np.fft.fft(h_circ)

        rx_blocks = rx_syms[n_uw : n_uw + n_blocks * n_block].reshape(n_blocks, n_block)
        Y_blocks = np.fft.fft(rx_blocks, axis=1)
        H_abs2 = H_blocks.real ** 2 + H_blocks.imag ** 2
        W = np.conj(H_blocks) / (H_abs2 + est_noise_var)
        alpha_eq = np.maximum(np.mean(np.real(W * H_blocks), axis=1, keepdims=True), 1e-6)
        x_hat = np.fft.ifft(W * Y_blocks, axis=1) / alpha_eq
        post_var = np.maximum((1.0 - alpha_eq) / alpha_eq, 1e-6)

        eq_data = x_hat[:, :n_data].reshape(-1)
        eq_var = np.broadcast_to(post_var, (n_blocks, n_data)).reshape(-1)
        llrs = demap_llr(eq_data, noise_var=eq_var, const=const, method="max_log", llr_clip=llr_clip)

        hard_b = demap_hard(eq_data, const)
        ideal_s = map_bits(hard_b, const)
        evm_db = 10.0 * math.log10(max(float(np.mean(np.abs(eq_data - ideal_s) ** 2)), 1e-12))
        return llrs, eq_data, H_blocks, est_noise_var, est_snr_db, evm_db

    def decode_harq_baseband(
        self,
        rx_bb: np.ndarray,
        mode: str = "auto",
        max_cfo_hz: float = 250.0,
        blanker: BlankerConfig | None = None,
        turbo_passes: int = 3,
    ) -> HARQRxResult:
        """Blindly acquire, equalize, soft-combine across HARQ RVs, and decode a baseband capture."""
        sig = np.asarray(rx_bb, dtype=np.complex128)
        blk_cfg = blanker if blanker is not None else BlankerConfig(enabled=True, stage="pre_filter", adaptive_kurtosis=True)

        # 1. Async ZC preamble acquisition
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
                total_cfo_hz=sync.cfo_hz, sro_ppm=0.0, est_snr_db=-30.0, evm_db=0.0, sync=sync,
            )

        narrow = sync.narrow_mode
        baud, alpha, sps, n_data, n_uw, hdr_blk, l_pre, l_post = self.bench._mode_geom(narrow)
        n_block = n_data + n_uw

        # 2. Header-window blanking + fine CFO + rugged header decode
        sig_clean = sig.copy()
        hdr_lo = max(0, int(math.floor(sync.payload_start_sample_bb)) - 2 * sps)
        hdr_hi = min(len(sig_clean), int(math.ceil(sync.payload_start_sample_bb + (n_uw + hdr_blk * n_block + 4) * sps)))
        if hdr_hi > hdr_lo + 64:
            sig_clean[hdr_lo:hdr_hi], _ = apply_qrn_blanker(sig[hdr_lo:hdr_hi], blk_cfg)

        t_all = np.arange(len(sig_clean), dtype=np.float64) / self.sim_cfg.fs_hz
        bb_c1 = sig_clean * np.exp(-2j * np.pi * sync.cfo_hz * t_all)
        trk_hdr = track_fine_cfo_and_sro_from_uws(
            bb_c1, sync.payload_start_sample_bb, hdr_blk, n_data, n_uw, baud, alpha, self.sim_cfg.fs_hz, self.bench.ZC_ROOT
        )
        cfo_so_far = sync.cfo_hz + trk_hdr.fine_cfo_hz
        bb_c2 = sig_clean * np.exp(-2j * np.pi * cfo_so_far * t_all)
        mf_hdr = _fast_matched_filter_bb(bb_c2, sps=sps, alpha=alpha, span_symbols=self.bench.RRC_SPAN_SYM)
        hdr_rx_syms = _sample_symbols_fractional(mf_hdr, sync.payload_start_sample_bb, n_uw + hdr_blk * n_block, sps)
        hdr_info_bits, _, _, _, est_snr_hdr, evm_hdr = self.bench._equalize_and_decode_blocks(
            hdr_rx_syms, hdr_blk, n_data, n_uw, l_pre, l_post, "pi2_bpsk", "1/3", 1, 0x2800, turbo_passes=2, llr_clip=blk_cfg.llr_clip
        )
        hdr, hdr_ok = unpack_header(bits_to_bytes(hdr_info_bits))
        if not hdr_ok or hdr is None:
            return HARQRxResult(
                detected=True, header_ok=False, payload_ok=False, header=None, payload=b"",
                rv=0, harq_combined=False, harq_rv_count=0, next_rv_needed=0,
                total_cfo_hz=cfo_so_far, sro_ppm=trk_hdr.sro_ppm, est_snr_db=est_snr_hdr, evm_db=0.0,
                sync=sync, tracking=trk_hdr,
            )

        # Header-Only Micro-Beacon (n_payload_blocks == 0): return immediately with UW channel quality metrics!
        if hdr.is_beacon or hdr.n_payload_blocks == 0:
            tau_rms_ms, dop_coh = self.bench.measure_uw_channel_metrics(
                hdr_rx_syms, hdr_blk, n_data, n_uw, l_pre, l_post, baud
            )
            return HARQRxResult(
                detected=True, header_ok=True, payload_ok=True, header=hdr, payload=b"",
                rv=0, harq_combined=False, harq_rv_count=1, next_rv_needed=0,
                total_cfo_hz=cfo_so_far, sro_ppm=trk_hdr.sro_ppm, est_snr_db=est_snr_hdr, evm_db=evm_hdr,
                delay_spread_ms=tau_rms_ms, doppler_coherence=dop_coh,
                sync=sync, tracking=trk_hdr,
            )

        # 3. Full active-burst blanking + CFO/SRO tracking + blind UW mains-hum cancellation
        n_total_blocks = hdr_blk + hdr.n_payload_blocks
        burst_lo = max(0, int(math.floor(sync.payload_start_sample_bb)) - 4 * sps)
        burst_hi = min(len(sig), int(math.ceil(sync.payload_start_sample_bb + (n_uw + n_total_blocks * n_block + 4) * sps)))
        sig_clean = sig.copy()
        if burst_hi > burst_lo + 64:
            sig_clean[burst_lo:burst_hi], _ = apply_qrn_blanker(sig[burst_lo:burst_hi], blk_cfg)
        bb_c2 = sig_clean * np.exp(-2j * np.pi * cfo_so_far * t_all)

        trk_full = track_fine_cfo_and_sro_from_uws(
            bb_c2, sync.payload_start_sample_bb, n_total_blocks, n_data, n_uw, baud, alpha, self.sim_cfg.fs_hz, self.bench.ZC_ROOT
        )
        total_cfo = cfo_so_far + trk_full.fine_cfo_hz
        sro_ppm = trk_full.sro_ppm
        bb_final = sig_clean * np.exp(-2j * np.pi * total_cfo * t_all)

        est_drift_syms = abs(sro_ppm) * 1e-6 * float(n_total_blocks * n_block)
        pay_origin = sync.payload_start_sample_bb
        if est_drift_syms > 0.04 and abs(sro_ppm) > 5.0:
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
        else:
            mf_final = _fast_matched_filter_bb(bb_final, sps=sps, alpha=alpha, span_symbols=self.bench.RRC_SPAN_SYM)
            start_final = pay_origin

        all_rx_syms = _sample_symbols_fractional(mf_final, start_final, n_uw + n_total_blocks * n_block, sps)
        all_rx_syms, hum_f0, hum_gain_db = self.bench._cancel_uw_mains_hum(
            all_rx_syms, n_total_blocks, n_data, n_uw, l_pre, l_post, baud
        )
        tau_rms_ms, dop_coh = self.bench.measure_uw_channel_metrics(
            all_rx_syms, n_total_blocks, n_data, n_uw, l_pre, l_post, baud
        )
        pay_rx_syms = all_rx_syms[hdr_blk * n_block :]

        # 4. Payload equalization + Type-II IR-HARQ soft-LLR combining!
        gear = self.gears[hdr.gear_id]
        harq_codec = get_ir_harq_codec(gear.code_rate)
        n_cw = max(1, int(math.ceil(((hdr.payload_len + 4) * 8) / float(harq_codec.k_bits))))
        rv = hdr.rv
        bits_per_cw = harq_codec.rv_bit_length(rv)
        total_coded_bits = n_cw * bits_per_cw
        _, inv_perm = _deterministic_interleaver(total_coded_bits, seed=_interleaver_seed_for_rv(total_coded_bits, rv))

        key = (hdr.callsign, hdr.seq_num, hdr.gear_id, hdr.payload_len)
        existing = self._soft_buf.get(key)

        # Fast path: fresh self-decodable RV0 or RV3 without prior buffer tries full 3-pass Turbo-FDE first!
        if rv in (0, 3) and existing is None:
            info_bits, _, _, _, est_snr_db, evm_db = self.bench._equalize_and_decode_blocks(
                pay_rx_syms, hdr.n_payload_blocks, n_data, n_uw, l_pre, l_post,
                gear.modulation, gear.code_rate, n_cw, _interleaver_seed_for_rv(total_coded_bits, rv),
                turbo_passes=turbo_passes, llr_clip=blk_cfg.llr_clip,
            )
            payload, pay_ok = unpack_payload_with_crc32(bits_to_bytes(info_bits), hdr.payload_len)
            if pay_ok:
                return HARQRxResult(
                    detected=True, header_ok=True, payload_ok=True, header=hdr, payload=payload,
                    rv=rv, harq_combined=False, harq_rv_count=1, next_rv_needed=0,
                    total_cfo_hz=total_cfo, sro_ppm=sro_ppm, est_snr_db=est_snr_db, evm_db=evm_db,
                    hum_freq_hz=hum_f0, hum_gain_db=hum_gain_db,
                    delay_spread_ms=tau_rms_ms, doppler_coherence=dop_coh,
                    sync=sync, tracking=trk_full,
                )

        # Extract 1-pass soft LLRs for HARQ soft-buffer combining (RV0 fail, or RV1/RV2/RV3 repair!)
        llrs_all, _, _, _, est_snr_db, evm_db = self._equalize_to_llrs(
            pay_rx_syms, hdr.n_payload_blocks, n_data, n_uw, l_pre, l_post, gear.modulation, llr_clip=blk_cfg.llr_clip
        )
        llrs_cw = llrs_all[:total_coded_bits][inv_perm].reshape(n_cw, bits_per_cw)

        if existing is None:
            if len(self._soft_buf) >= self.max_harq_entries:
                # Evict oldest buffered frame
                oldest_key = next(iter(self._soft_buf))
                del self._soft_buf[oldest_key]
            existing = HARQSoftEntry(
                seq=hdr.seq_num, gear_id=hdr.gear_id, payload_len=hdr.payload_len,
                code_rate=gear.code_rate, n_cw=n_cw,
            )
            self._soft_buf[key] = existing

        existing.add_llrs(rv, llrs_cw)
        info_hat, _, _ = existing.decode_combined(max_iter=max(35, self.sim_cfg.ldpc_max_iter), llr_clip=blk_cfg.llr_clip)
        payload, pay_ok = unpack_payload_with_crc32(bits_to_bytes(info_hat.reshape(-1)), hdr.payload_len)

        rv_count = existing.rv_count
        next_rv = existing.next_requested_rv()
        if pay_ok:
            # Free soft buffer on successful CRC-32 convergence!
            self._soft_buf.pop(key, None)

        return HARQRxResult(
            detected=True,
            header_ok=True,
            payload_ok=pay_ok,
            header=hdr,
            payload=payload if pay_ok else b"",
            rv=rv,
            harq_combined=(rv_count > 1),
            harq_rv_count=rv_count,
            next_rv_needed=0 if pay_ok else next_rv,
            total_cfo_hz=total_cfo,
            sro_ppm=sro_ppm,
            est_snr_db=est_snr_db,
            evm_db=evm_db,
            hum_freq_hz=hum_f0,
            hum_gain_db=hum_gain_db,
            delay_spread_ms=tau_rms_ms,
            doppler_coherence=dop_coh,
            sync=sync,
            tracking=trk_full,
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
        res = self.decode_harq_baseband(bb, mode=mode, max_cfo_hz=max_cfo_hz, blanker=blanker, turbo_passes=turbo_passes)
        res.carrier_hz = float(carrier_hz)
        return res
