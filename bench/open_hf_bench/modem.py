"""End-to-end blind TX/RX UW-SC-FDE bench loopback modem (48 kHz USB-DATA WAV & .cf32 I/Q)."""

from __future__ import annotations

from dataclasses import dataclass
import math
from pathlib import Path
import sys
import numpy as np

_REPO_ROOT = Path(__file__).resolve().parents[2]
_SIM_DIR = _REPO_ROOT / "sim"
if str(_SIM_DIR) not in sys.path:
    sys.path.insert(0, str(_SIM_DIR))

from open_hf_sim.blanker import apply_pre_acq_qrn_blanker, apply_qrn_blanker
from open_hf_sim.config import BlankerConfig, GearSpec, SimConfig
from open_hf_sim.constellations import (
    demap_hard,
    demap_llr,
    demap_llr_max_log_apriori,
    get_constellation,
    map_bits,
    soft_symbols_from_llrs,
)
from open_hf_sim.fec import get_ldpc_code
from open_hf_sim.filters import SpectralMetrics, measure_spectrum_and_acpr, rrc_upsample_filter
from open_hf_sim.l1_tables import IR_EXT_BITS, INTERLEAVER_TAG_HEADER, closed_form_interleaver, lfsr_filler_bits
from open_hf_sim.pa import measure_papr
from open_hf_sim.waveforms.uw_sc_fde import UWSCFDEWaveform, _uw_toeplitz_matrix, zadoff_chu_sequence

from .audio_io import (
    AUDIO_FS_HZ,
    BASEBAND_FS_HZ,
    USB_CARRIER_HZ,
    baseband_to_usb_audio,
    resample_fractional_sro,
    usb_audio_to_baseband,
)
from .framing import (
    BeaconInfo,
    BurstHeader,
    bits_to_bytes,
    bytes_to_bits,
    pack_header,
    pack_payload_with_crc32,
    unpack_header,
    unpack_payload_with_crc32,
)
from .sync import (
    SyncAcquisition,
    TrackingEstimate,
    _fast_matched_filter_bb,
    acquire_preamble,
    get_preamble_symbols,
    refine_earliest_path_from_uws,
    track_fine_cfo_and_sro_from_uws,
)

H_PROFILE_BINS = 16


def _wiener_temporal_weights(
    u_indices: list[int],
    t_query: float,
    coh: float,
    noise_ratio: float,
) -> tuple[np.ndarray, float]:
    """Exact ITU-R F.1487 Gaussian-Doppler Wiener temporal filter (matches Rust equalizer.rs)."""
    m = len(u_indices)
    if m == 0:
        return np.zeros(0, dtype=np.float64), 1.0
    if m == 1:
        return np.ones(1, dtype=np.float64), 1.0
    rho = float(np.clip(coh, 0.05, 0.9999))
    nr = float(np.clip(noise_ratio, 1e-5, 2.0))
    u_arr = np.asarray(u_indices, dtype=np.float64)
    dt_q = t_query - u_arr
    r = np.power(rho, dt_q * dt_q)
    dt = u_arr[:, None] - u_arr[None, :]
    a = np.power(rho, dt * dt)
    a[np.arange(m), np.arange(m)] += nr
    w = np.linalg.solve(a, r)
    pred_var = float(np.clip(1.0 - float(np.dot(r, w)), 1e-6, 1.0))
    w_sum = float(np.sum(w))
    if coh >= 0.985 and abs(w_sum) > 0.25:
        w = w / w_sum
    return w, pred_var


def _wiener_uw_window(k: int, n_blocks: int, max_taps: int) -> list[int]:
    """Select `m` contiguous UW indices in `0..=n_blocks` centered on block `k` (matches Rust)."""
    n_uws = n_blocks + 1
    m = min(max(1, min(6, max_taps)), n_uws)
    half = m // 2
    if k + 1 < half:
        lo = 0
    elif k + 1 - half + m > n_uws:
        lo = n_uws - m
    else:
        lo = k + 1 - half
    return list(range(lo, lo + m))


def _sparse_uw_toeplitz(
    n_uw: int,
    l_pre: int,
    l_post: int,
    lags: list[int],
    zc_root: int = 5,
) -> tuple[np.ndarray, int]:
    """Build sparse UW Toeplitz matrix for `lags` over strictly ISI-free rows `[l_post .. n_uw - l_pre)`."""
    uw = zadoff_chu_sequence(n_uw, root=zc_root)
    n_start = l_post
    n_obs = max(0, n_uw - l_pre - l_post)
    rows = n_start + np.arange(n_obs, dtype=np.int64)
    u = np.column_stack([uw[rows - int(lag)] for lag in lags]).astype(np.complex128)
    return u, n_start


def _detect_wide_extended_echo(
    rx_syms: np.ndarray,
    n_blocks: int,
    n_data: int,
    n_uw: int,
    l_pre: int,
    l_post: int,
    h_ls_all: np.ndarray,
    pdp: np.ndarray,
    zc_root: int = 5,
) -> tuple[int, int, list[int]] | None:
    """Detect unmodeled wide-mode causal long-path echoes (+12..+16 sym = 5.0..6.67 ms; matches Rust)."""
    if n_data <= 48 or n_uw != 32 or l_post != 11 or n_blocks == 0:
        return None
    n_block = n_data + n_uw
    n_taps = l_pre + l_post + 1
    p_main = float(np.max(pdp)) if len(pdp) else 0.0
    if p_main <= 1e-12:
        return None
    uw = zadoff_chu_sequence(n_uw, root=zc_root)
    n_uws = n_blocks + 1
    row_hi = n_uw - 2  # l_pre_ext = 2

    # Precompute 15-tap UW convolution matrix on rows 0..row_hi
    u_full = np.zeros((row_hi, n_taps), dtype=np.complex128)
    for row in range(row_hi):
        for t in range(n_taps):
            src = row - (t - l_pre)
            if 0 <= src < n_uw:
                u_full[row, t] = uw[src]

    # Collect per-UW residuals on rows 0..row_hi
    res_all = np.empty((n_uws, row_hi), dtype=np.complex128)
    for k in range(n_uws):
        base = k * n_block
        res_all[k] = rx_syms[base : base + row_hi] - u_full @ h_ls_all[k]

    best_lag = 0
    best_pwr = 0.0
    for lag in range(12, 17):
        if row_hi <= lag + 4:
            continue
        length = float(row_hi - lag)
        u_seg = uw[0 : row_hi - lag]
        dots = res_all[:, lag:row_hi] @ np.conj(u_seg)
        mean_p = float(np.mean((dots.real ** 2 + dots.imag ** 2) / (length * length)))
        if mean_p > best_pwr:
            best_pwr = mean_p
            best_lag = lag

    if best_lag == 0 or best_pwr < 0.08 * p_main:
        return None

    l_pre_ext = 2
    l_post_ext = min(best_lag + 1, 16)
    lags = list(range(-2, 4))
    late_lo = max(4, best_lag - 2)
    late_hi = min(l_post_ext, best_lag + 1)
    lags.extend(range(late_lo, late_hi + 1))

    u_sp, n_start_ext = _sparse_uw_toeplitz(n_uw, l_pre_ext, l_post_ext, lags, zc_root=zc_root)
    n_obs_ext, n_cols = u_sp.shape
    if n_obs_ext <= n_cols + 1:
        return None
    uh_sp = u_sp.conj().T
    pinv_sp = np.linalg.solve(uh_sp @ u_sp + 1e-4 * np.eye(n_cols, dtype=np.complex128), uh_sp)

    res_old = float(np.sum(np.abs(res_all[:, n_start_ext : n_start_ext + n_obs_ext]) ** 2))
    res_new = 0.0
    for k in range(n_uws):
        base = k * n_block
        y_obs = rx_syms[base + n_start_ext : base + n_start_ext + n_obs_ext]
        hk_sp = pinv_sp @ y_obs
        r_sp = y_obs - u_sp @ hk_sp
        res_new += float(np.sum(r_sp.real ** 2 + r_sp.imag ** 2))

    if res_new < 0.65 * res_old:
        return l_pre_ext, l_post_ext, lags
    return None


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


@dataclass
class TxResult:
    """Transmitted burst baseband & 48 kHz USB audio artifacts + spectral compliance metrics."""

    header: BurstHeader
    baseband_iq: np.ndarray  # Complex128 at 19.2 kHz (unit steady-state RMS)
    usb_audio: np.ndarray  # Float64 mono at 48 kHz centered at 1500 Hz
    fs_bb: float
    fs_audio: float
    duration_sec: float
    papr_999_db: float
    spectrum: SpectralMetrics


@dataclass
class RxResult:
    """Blind receiver output with full link & bench RF diagnostics."""

    detected: bool
    header_ok: bool
    payload_ok: bool
    header: BurstHeader | None
    payload: bytes
    sync: SyncAcquisition
    tracking: TrackingEstimate | None
    total_cfo_hz: float
    sro_ppm: float
    est_snr_db: float
    evm_db: float
    blanked_fraction: float
    eq_symbols: np.ndarray  # Equalized payload constellation points for plotting
    ch_freqs_hz: np.ndarray  # Baseband frequency grid of estimated H(f)
    ch_H_mean: np.ndarray  # Mean estimated H(f) across payload blocks (captures SSB filter + multipath!)
    rx_spectrum: SpectralMetrics
    hum_freq_hz: float = 0.0  # Detected mains fundamental (50 or 60 Hz) if blind UW hum cancellation fired
    hum_gain_db: float = 0.0  # UW residual reduction (dB) from blind multiplicative hum cancellation


def _deterministic_interleaver(n_bits: int, tag: int = 0) -> tuple[np.ndarray, np.ndarray]:
    """Closed-form integer coprime affine interleaver (L1 Wire v2, Issue #9: zero RNG)."""
    return closed_form_interleaver(n_bits, tag=tag)


def payload_n_data_for_gear(gear_id: str, base_n_data: int) -> int:
    """Payload data symbols/block for a gear (matches Rust `ohf_phy::payload_geom`)."""
    g = gear_id.strip().upper()
    if g == "N0":
        return 32
    if g == "N2H":
        return 40
    if g in ("N1H", "N4", "N5"):
        return 48
    return int(base_n_data)


def expected_payload_blocks(gear: GearSpec, payload_len: int, rv: int, n_data: int) -> int:
    """Number of payload blocks the encoder emits for (gear, payload_len, rv) at n_data symbols/block."""
    ldpc = get_ldpc_code(gear.code_rate)
    n_cw = max(1, int(math.ceil(((int(payload_len) + 4) * 8) / float(ldpc.k_bits))))
    bits_per_cw = ldpc.n_bits if rv in (0, 3) else IR_EXT_BITS
    m = get_constellation(gear.modulation).bits_per_symbol
    syms = int(math.ceil(n_cw * bits_per_cw / float(m)))
    eff_n_data = payload_n_data_for_gear(gear.gear_id, n_data)
    return max(1, int(math.ceil(syms / float(eff_n_data))))


def header_is_consistent(hdr: BurstHeader, gear: GearSpec | None, rx_narrow: bool, n_data: int) -> bool:
    """Reject CRC-valid but self-inconsistent payload headers (gear/mode mismatch, or n_payload_blocks
    disagreeing with payload_len), which would otherwise index past the equalized LLR buffer."""
    if hdr.is_beacon or hdr.n_payload_blocks == 0:
        return True
    if gear is None or not 0 <= int(hdr.rv) <= 3:
        return False
    if bool(gear.narrow_mode) != bool(rx_narrow) or bool(hdr.narrow_mode) != bool(rx_narrow):
        return False
    return int(hdr.n_payload_blocks) == expected_payload_blocks(gear, hdr.payload_len, int(hdr.rv), n_data)


def _sample_symbols_fractional(
    mf_bb: np.ndarray,
    start_sample: float,
    n_symbols: int,
    sps: int,
) -> np.ndarray:
    """Sample matched-filtered 19.2 kHz baseband at exact fractional symbol instants via linear/cubic interp."""
    t = start_sample + np.arange(n_symbols, dtype=np.float64) * float(sps)
    k0 = np.floor(t).astype(np.int64)
    frac = t - k0
    n = len(mf_bb)
    # 4-point cubic Catmull-Rom interpolation for accurate sub-sample phase extraction
    km1 = np.clip(k0 - 1, 0, n - 1)
    k0c = np.clip(k0, 0, n - 1)
    kp1 = np.clip(k0 + 1, 0, n - 1)
    kp2 = np.clip(k0 + 2, 0, n - 1)

    p0 = mf_bb[km1]
    p1 = mf_bb[k0c]
    p2 = mf_bb[kp1]
    p3 = mf_bb[kp2]
    f = frac
    f2 = f * f
    f3 = f2 * f
    return 0.5 * (
        (2.0 * p1)
        + (-p0 + p2) * f
        + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * f2
        + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * f3
    )


class BenchModem:
    """Self-synchronizing UW-SC-FDE TX/RX bench loopback modem."""

    RRC_SPAN_SYM = 24
    ZC_ROOT = 5

    def __init__(self, sim_cfg: SimConfig | None = None) -> None:
        self.sim_cfg = sim_cfg or SimConfig()
        self.wf = UWSCFDEWaveform(self.sim_cfg)
        self.gears = {g.gear_id: g for g in self.wf.all_gears()}

    def _mode_geom(self, narrow_mode: bool) -> tuple[float, float, int, int, int, int, int, int]:
        """Return (baud, alpha, sps, n_data, n_uw, hdr_blocks, l_pre, l_post).

        - Narrow mode (L1 v2, #10): 400 Bd, n_data=24, n_uw=16 (100 ms/block, hdr_blocks=24),
          l_pre=2, l_post=3 (6 taps = -5.0..+7.5 ms, 5 DOF in UW noise estimation).
        - Wide mode: 2400 Bd, n_data=96, n_uw=32 (53.3 ms/block, hdr_blocks=6),
          l_pre=3, l_post=11 (15 taps, 18 ISI-free UW obs for DSP SSB pre-ringing + 4.58 ms multipath).
        """
        if narrow_mode:
            baud, alpha, n_data, n_uw, hdr_blk, l_pre, l_post = 400.0, 0.18, 24, 16, 24, 2, 3
        else:
            baud, alpha, n_data, n_uw, hdr_blk, l_pre, l_post = 2400.0, 0.15, 96, 32, 6, 3, 11
        sps = int(round(self.sim_cfg.fs_hz / baud))
        return baud, alpha, sps, n_data, n_uw, hdr_blk, l_pre, l_post

    def encode_burst(
        self,
        payload: bytes,
        gear_id: str = "G4",
        callsign: str = "NT7S",
        seq_num: int = 0,
        carrier_hz: float = USB_CARRIER_HZ,
        peak_dbfs: float = -1.5,
    ) -> TxResult:
        """Encode arbitrary payload bytes into a complete self-syncing UW-SC-FDE burst (L1 Wire v2)."""
        gear = self.gears[gear_id.upper()]
        narrow = gear.narrow_mode
        baud, alpha, sps, n_data, n_uw, hdr_blk, _, _ = self._mode_geom(narrow)
        pay_n_data = payload_n_data_for_gear(gear.gear_id, n_data)
        const_hdr = get_constellation("pi2_bpsk")
        ldpc_hdr = get_ldpc_code("1/4")
        const_pay = get_constellation(gear.modulation)
        ldpc_pay = get_ldpc_code(gear.code_rate)

        # 1. Pack payload + CRC-32 into integer number of QC-LDPC codewords & payload blocks
        pay_crc = pack_payload_with_crc32(payload)
        pay_info_bits = bytes_to_bits(pay_crc)
        n_cw_pay = max(1, int(math.ceil(len(pay_info_bits) / float(ldpc_pay.k_bits))))
        pad_info = n_cw_pay * ldpc_pay.k_bits - len(pay_info_bits)
        if pad_info > 0:
            pay_info_bits = np.concatenate([pay_info_bits, np.zeros(pad_info, dtype=np.uint8)])

        pay_coded = ldpc_pay.encode(pay_info_bits.reshape(n_cw_pay, ldpc_pay.k_bits)).reshape(-1)
        total_coded_bits = len(pay_coded)
        m_pay = const_pay.bits_per_symbol
        syms_needed = int(math.ceil(total_coded_bits / float(m_pay)))
        n_pay_blocks = max(1, int(math.ceil(syms_needed / float(pay_n_data))))
        if n_pay_blocks > 255:
            raise ValueError(
                f"Payload ({len(payload)} B) requires {n_pay_blocks} blocks in {gear.gear_id} (header max is 255); "
                "split chunk to fit gear.max_chunk_bytes."
            )
        slot_bits = n_pay_blocks * pay_n_data * m_pay

        perm_pay, _ = _deterministic_interleaver(total_coded_bits, tag=1)  # RV0 tag = 1
        pay_interleaved = pay_coded[perm_pay]
        if slot_bits > total_coded_bits:
            filler = lfsr_filler_bits(slot_bits - total_coded_bits, rv=0)
            pay_tx_bits = np.concatenate([pay_interleaved, filler])
        else:
            pay_tx_bits = pay_interleaved
        pay_syms = map_bits(pay_tx_bits, const_pay)

        # 2. Pack rugged 18-byte (144-bit) L1 v2 header (R=1/4 QC-LDPC + CRC-24Q + § 97.119 callsign)
        hdr = BurstHeader(
            gear_id=gear.gear_id,
            narrow_mode=narrow,
            n_payload_blocks=n_pay_blocks,
            payload_len=len(payload),
            callsign=callsign,
            seq_num=seq_num,
        )
        hdr_bits = bytes_to_bits(pack_header(hdr))
        assert len(hdr_bits) == ldpc_hdr.k_bits == 144
        hdr_coded = ldpc_hdr.encode(hdr_bits)  # 576 bits
        perm_hdr, _ = _deterministic_interleaver(len(hdr_coded), tag=INTERLEAVER_TAG_HEADER)
        hdr_syms = map_bits(hdr_coded[perm_hdr], const_hdr)
        assert len(hdr_syms) == hdr_blk * n_data

        # 3. Assemble full symbol stream:
        #    [Async ZC Preamble (256)] + [UW] + [Header Blocks w/ UWs] + [Payload Blocks w/ UWs]
        pre = get_preamble_symbols(narrow)
        uw = zadoff_chu_sequence(n_uw, root=self.ZC_ROOT)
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

        # 4. RRC pulse-shaping at 19.2 kHz baseband -> unit steady-state RMS
        tx_bb = rrc_upsample_filter(stream, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM)
        trim = self.RRC_SPAN_SYM * sps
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
        """Encode a Header-Only Micro-Beacon (n_payload_blocks=0: 3.04 s Narrow R=1/4 / 0.44 s Wide)."""
        baud, alpha, sps, n_data, n_uw, hdr_blk, _, _ = self._mode_geom(narrow_mode)
        const_hdr = get_constellation("pi2_bpsk")
        ldpc_hdr = get_ldpc_code("1/4")

        binfo = BeaconInfo(grid=grid, pwr_dbm=pwr_dbm, caps=caps, beacon_seq=seq_num & 0xFF)
        hdr = BurstHeader(
            gear_id="G0" if narrow_mode else "G1",
            narrow_mode=narrow_mode,
            n_payload_blocks=0,
            payload_len=0,
            callsign=callsign,
            seq_num=binfo.beacon_seq,
            rv=0,
            is_beacon=True,
            beacon=binfo,
        )
        hdr_bits = bytes_to_bits(pack_header(hdr))
        hdr_coded = ldpc_hdr.encode(hdr_bits)
        perm_hdr, _ = _deterministic_interleaver(len(hdr_coded), tag=INTERLEAVER_TAG_HEADER)
        hdr_syms = map_bits(hdr_coded[perm_hdr], const_hdr)

        pre = get_preamble_symbols(narrow_mode)
        uw = zadoff_chu_sequence(n_uw, root=self.ZC_ROOT)
        blocks = hdr_syms.reshape(hdr_blk, n_data)
        uw_rep = np.broadcast_to(uw[None, :], (hdr_blk, n_uw))
        framed = np.concatenate([uw, np.concatenate([blocks, uw_rep], axis=1).reshape(-1)])
        stream = np.concatenate([pre, framed])

        tx_bb = rrc_upsample_filter(stream, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM)
        trim = self.RRC_SPAN_SYM * sps
        steady = tx_bb[trim:-trim]
        rms = math.sqrt(float(np.mean(steady.real ** 2 + steady.imag ** 2)))
        tx_bb = tx_bb / max(rms, 1e-12)

        papr_999, _ = measure_papr(tx_bb[trim:-trim])
        mask_bw = 500.0 if narrow_mode else self.sim_cfg.mask_bw_hz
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

    def measure_uw_channel_metrics(
        self,
        rx_syms: np.ndarray,
        n_blocks: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        l_post: int,
        baud: float,
    ) -> tuple[float, float]:
        """Compute (rms_delay_spread_ms, doppler_coherence) from UW CIR taps for propagation reporting."""
        n_block = n_data + n_uw
        if n_blocks < 1 or len(rx_syms) < n_uw + n_blocks * n_block:
            return 0.0, 0.0
        U, n_start = _uw_toeplitz_matrix(n_uw, l_pre, l_post, root=self.ZC_ROOT)
        n_obs, n_taps = U.shape
        Uh = U.conj().T
        pinv_ls = np.linalg.solve(Uh @ U + 1e-4 * np.eye(n_taps, dtype=np.complex128), Uh)

        h_arr = np.empty((n_blocks + 1, n_taps), dtype=np.complex128)
        resid_pwrs: list[float] = []
        for k in range(n_blocks + 1):
            off = k * n_block
            y_obs = rx_syms[off + n_start : off + n_start + n_obs]
            hk = pinv_ls @ y_obs
            h_arr[k] = hk
            res = y_obs - U @ hk
            dof = max(n_obs - n_taps, 1)
            resid_pwrs.append(float(np.sum(res.real ** 2 + res.imag ** 2)) / float(dof))

        est_noise_var = max(float(np.median(resid_pwrs)), 1e-8)

        # Average power delay profile (thresholded against noise floor so AWGN reports ~0.0 ms)
        pdp = np.mean(h_arr.real ** 2 + h_arr.imag ** 2, axis=0)

        # If a wide-mode long-path echo (+12..+16 sym = 5.0..6.67 ms) is present beyond l_post=11,
        # measure RMS delay spread and Doppler coherence on the sparse extended CIR (matches Rust).
        ext = _detect_wide_extended_echo(
            rx_syms, n_blocks, n_data, n_uw, l_pre, l_post, h_arr, pdp, zc_root=self.ZC_ROOT
        )
        if ext is not None:
            eff_l_pre, eff_l_post, sp_lags = ext
            u_sp, n_start_e = _sparse_uw_toeplitz(n_uw, eff_l_pre, eff_l_post, sp_lags, zc_root=self.ZC_ROOT)
            eff_n_obs, n_cols = u_sp.shape
            uh_sp = u_sp.conj().T
            pinv_sp = np.linalg.solve(uh_sp @ u_sp + 1e-4 * np.eye(n_cols, dtype=np.complex128), uh_sp)
            eff_n_taps = eff_l_pre + eff_l_post + 1
            eff_h_arr = np.zeros((n_blocks + 1, eff_n_taps), dtype=np.complex128)
            eff_pdp = np.zeros(eff_n_taps, dtype=np.float64)
            res_e: list[float] = []
            dof_e = max(eff_n_obs - n_cols, 1)
            inv_k = 1.0 / float(n_blocks + 1)
            for k in range(n_blocks + 1):
                off = k * n_block + n_start_e
                y_obs = rx_syms[off : off + eff_n_obs]
                hk = pinv_sp @ y_obs
                r_sp = y_obs - u_sp @ hk
                res_e.append(float(np.sum(r_sp.real ** 2 + r_sp.imag ** 2)) / float(dof_e))
                for c, lag in enumerate(sp_lags):
                    t = lag + eff_l_pre
                    eff_h_arr[k, t] = hk[c]
                    eff_pdp[t] += float(hk[c].real ** 2 + hk[c].imag ** 2) * inv_k
            est_noise_var = max(float(np.median(res_e)), 1e-8)
            eff_tr_gains = np.zeros(eff_n_taps, dtype=np.float64)
            for c, lag in enumerate(sp_lags):
                t = lag + eff_l_pre
                eff_tr_gains[t] = float(np.sum(pinv_sp[c].real ** 2 + pinv_sp[c].imag ** 2))
        else:
            eff_l_pre, eff_l_post, eff_n_taps, eff_n_obs = l_pre, l_post, n_taps, n_obs
            eff_h_arr, eff_pdp = h_arr, pdp
            eff_tr_gains = np.sum(pinv_ls.real ** 2 + pinv_ls.imag ** 2, axis=1)

        p_max = float(np.max(eff_pdp))
        thresh = max(0.05 * p_max, 3.0 * est_noise_var / float(max(eff_n_obs, 1)))
        active = eff_pdp >= thresh
        if not np.any(active) and eff_n_taps > 0:
            active[int(np.argmax(eff_pdp))] = True

        # Active-tap LS-noise-debiased adjacent-UW temporal coherence (matches ohf-phy::equalizer).
        if n_blocks >= 2:
            h_act = eff_h_arr[:, active]
            num_mean = max(0.0, float(np.real(np.sum(np.conj(h_act[:-1]) * h_act[1:])))) / float(n_blocks)
            p_tot = 0.5 * float(
                np.mean(
                    np.sum(h_act[:-1].real ** 2 + h_act[:-1].imag ** 2, axis=1)
                    + np.sum(h_act[1:].real ** 2 + h_act[1:].imag ** 2, axis=1)
                )
            )
            tr_active = float(np.sum(eff_tr_gains[active]))
            den_deb = max(p_tot - est_noise_var * tr_active, 0.15 * p_tot, 1e-12)
            coh = float(np.clip(num_mean / den_deb, 0.0, 1.0))
        else:
            coh = 1.0

        p_clean = np.where(eff_pdp >= thresh, eff_pdp, 0.0)
        p_sum = float(np.sum(p_clean))
        if p_sum <= 1e-12:
            return 0.0, coh
        lags_ms = (np.arange(-eff_l_pre, eff_l_post + 1, dtype=np.float64) / float(baud)) * 1000.0
        tau_mean = float(np.sum(p_clean * lags_ms)) / p_sum
        tau_var = float(np.sum(p_clean * ((lags_ms - tau_mean) ** 2))) / p_sum
        return float(math.sqrt(max(tau_var, 0.0))), coh

    def _cancel_uw_mains_hum(
        self,
        rx_syms: np.ndarray,
        n_blocks: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        l_post: int,
        baud: float,
    ) -> tuple[np.ndarray, float, float]:
        """Blindly detect and cancel multiplicative 50/60 Hz mains PSU hum (AM+PM ripple) using ONLY the UWs.

        On real bench/shack linear 13.8 V supplies or LO/PA rails, full-wave rectifier ripple
        (100/120 Hz + harmonics) can induce 3-5 deg PM + 1% AM sidebands (-27 dBc), which is
        harmless to QPSK/16-APSK but pushes dense 128-APSK outer rings across decision boundaries.
        Uses strictly the known ISI-free UW samples with an F-test gate (F >= 8.0, coh >= 0.94,
        >= 0.8 dB UW residual reduction) so it never fires on clean AWGN or fast Watterson fading.
        """
        n_block = n_data + n_uw
        if n_blocks < 4 or len(rx_syms) < n_uw + n_blocks * n_block:
            return rx_syms, 0.0, 0.0

        U, n_start = _uw_toeplitz_matrix(n_uw, l_pre, l_post, root=self.ZC_ROOT)
        n_obs, n_taps = U.shape
        Uh = U.conj().T
        pinv_ls = np.linalg.solve(Uh @ U + 1e-4 * np.eye(n_taps, dtype=np.complex128), Uh)

        obs_list: list[np.ndarray] = []
        t_list: list[np.ndarray] = []
        h_arr = np.empty((n_blocks + 1, n_taps), dtype=np.complex128)
        for k in range(n_blocks + 1):
            off = k * n_block
            y_k = rx_syms[off + n_start : off + n_start + n_obs]
            h_arr[k] = pinv_ls @ y_k
            obs_list.append(y_k)
            t_list.append((off + n_start + np.arange(n_obs, dtype=np.float64)) / baud)

        num_c = float(np.real(np.sum(np.conj(h_arr[:-1]) * h_arr[1:])))
        den_c = max(float(np.sum(np.abs(h_arr[:-1]) * np.abs(h_arr[1:]))), 1e-12)
        coh = max(0.0, num_c / den_c)
        if coh < 0.94:
            return rx_syms, 0.0, 0.0

        n_uws = n_blocks + 1
        y_all = np.concatenate(obs_list)
        t_all = np.concatenate(t_list)
        use_local_cir = coh < 0.998 and n_uws >= 6

        def _build_yhat(h_per_uw: np.ndarray) -> np.ndarray:
            if use_local_cir:
                parts = []
                for k in range(n_uws):
                    lo = max(0, k - 2)
                    hi = min(n_uws, k + 3)
                    parts.append(U @ np.mean(h_per_uw[lo:hi], axis=0))
                return np.concatenate(parts)
            return np.tile(U @ np.mean(h_per_uw, axis=0), n_uws)

        yhat_all = _build_yhat(h_arr)
        resid0 = y_all - yhat_all
        y_norm = max(float(np.vdot(yhat_all, yhat_all).real), 1e-12)

        # Search 60 Hz (Americas) and 50 Hz (Europe/Asia) mains fundamentals (+-0.4 Hz) via 2x full-wave line
        best_f0 = 60.0
        best_score = -1.0
        for f_nom in (60.0, 50.0):
            if 2.0 * (f_nom + 0.4) >= 0.45 * baud:
                continue
            for f0 in np.linspace(f_nom - 0.4, f_nom + 0.4, 33):
                e_p = yhat_all * np.exp(+2j * np.pi * 2.0 * f0 * t_all)
                e_m = yhat_all * np.exp(-2j * np.pi * 2.0 * f0 * t_all)
                score = (abs(np.vdot(e_p, resid0)) ** 2 + abs(np.vdot(e_m, resid0)) ** 2) / y_norm
                if score > best_score:
                    best_score = score
                    best_f0 = float(f0)

        if best_score < 0.0:
            return rx_syms, 0.0, 0.0

        harm_freqs = [m * best_f0 for m in (-4, -3, -2, -1, 1, 2, 3, 4) if abs(m * best_f0) < 0.45 * baud]
        n_h = len(harm_freqs)
        if n_h == 0 or len(y_all) < 4 * (n_taps + n_h):
            return rx_syms, 0.0, 0.0

        # Alternating LS jointly refines CIR (static or 5-UW moving average) and multiplicative hum harmonics
        g_uw = np.ones_like(y_all)
        c_hum = np.zeros(n_h, dtype=np.complex128)
        for _ in range(3):
            y_corr = (y_all / g_uw).reshape(n_uws, n_obs)
            if use_local_cir:
                h_corr = (pinv_ls @ y_corr.T).T
                yhat_all = _build_yhat(h_corr)
            else:
                h_mean = pinv_ls @ np.mean(y_corr, axis=0)
                yhat_all = np.tile(U @ h_mean, n_uws)
            r_now = y_all - yhat_all
            B = np.column_stack([yhat_all * np.exp(2j * np.pi * fh * t_all) for fh in harm_freqs])
            c_hum, _, _, _ = np.linalg.lstsq(B, r_now, rcond=None)
            g_uw = 1.0 + sum(ch * np.exp(2j * np.pi * fh * t_all) for ch, fh in zip(c_hum, harm_freqs))

        p_before = float(np.sum(resid0.real ** 2 + resid0.imag ** 2))
        r_after = y_all - g_uw * yhat_all
        p_after = float(np.sum(r_after.real ** 2 + r_after.imag ** 2))
        eff_cir_params = min(n_taps * ((n_uws + 4) // 5), len(y_all) // 2) if use_local_cir else n_taps
        dof_den = max(len(y_all) - eff_cir_params - n_h, 1)
        f_stat = ((p_before - p_after) / float(n_h)) / max(p_after / float(dof_den), 1e-12)
        gain_db = 10.0 * math.log10(max(p_before, 1e-12) / max(p_after, 1e-12))

        g_finite = bool(np.all(np.isfinite(g_uw)) and np.all(np.abs(g_uw) >= 0.25))
        max_mod = float(np.max(np.abs(g_uw - 1.0))) if g_finite else float("inf")
        if not (g_finite and f_stat >= 8.0 and gain_db >= 0.8 and max_mod <= 0.35):
            return rx_syms, 0.0, 0.0

        t_full = np.arange(len(rx_syms), dtype=np.float64) / baud
        g_full = np.ones(len(rx_syms), dtype=np.complex128)
        for ch, fh in zip(c_hum, harm_freqs):
            g_full += ch * np.exp(2j * np.pi * fh * t_full)
        return rx_syms / g_full, best_f0, gain_db

    def _subtract_single_cw_tone(
        self,
        rx_syms: np.ndarray,
        omega_init: float,
    ) -> tuple[np.ndarray, float]:
        """Coherent frequency-refined additive CW/carrier subtraction (zero ISI, matches Rust hum.rs)."""
        cur = np.asarray(rx_syms, dtype=np.complex128)
        n = len(cur)
        if n < 32:
            return cur.copy(), float(omega_init)

        span = (2.0 * math.pi) / 128.0
        seg_len = min(64, n)
        n_segs = max(1, n // seg_len)
        seg_mat = cur[: n_segs * seg_len].reshape(n_segs, seg_len)
        idx_s = np.arange(seg_len, dtype=np.float64)

        best_omega = float(omega_init)
        best_score = -1.0
        for step in range(17):
            cand = float(omega_init) + (float(step) - 8.0) * (span / 8.0)
            osc = np.exp(-1j * cand * idx_s)
            acc = seg_mat @ osc
            score = float(np.sum(acc.real ** 2 + acc.imag ** 2))
            if score > best_score:
                best_score = score
                best_omega = cand

        idx_n = np.arange(n, dtype=np.float64)
        mix_down = np.exp(-1j * best_omega * idx_n)
        z = cur * mix_down
        mean_z = complex(np.mean(z))
        tot_pwr = float(np.mean(z.real ** 2 + z.imag ** 2))

        z_segs = z[: n_segs * seg_len].reshape(n_segs, seg_len)
        bmeans = np.mean(z_segs, axis=1)
        blk_pwr = float(np.mean(bmeans.real ** 2 + bmeans.imag ** 2))

        out = cur.copy()
        if abs(mean_z) ** 2 >= 0.75 * max(blk_pwr, 1e-18):
            out -= mean_z * np.conj(mix_down)
            return out, best_omega

        half_w = min(32, (n - 1) // 2)
        win_len = 2 * half_w + 1
        m_arr = np.arange(win_len, dtype=np.float64)
        win = 0.5 * (1.0 - np.cos(2.0 * math.pi * (m_arr + 1.0) / float(win_len + 1)))
        win_sum = max(float(np.sum(win)), 1e-12)
        win_sq_sum = float(np.sum(win * win))
        win /= win_sum
        enbw_ratio = win_sq_sum / max(win_sum * win_sum, 1e-18)

        # Zero-phase Hann lowpass envelope with exact edge-weight normalization (matches Rust)
        num_env = np.convolve(z, win, mode="same")
        den_env = np.maximum(np.convolve(np.ones(n, dtype=np.float64), win, mode="same"), 1e-12)
        env = num_env / den_env
        env_pwr = float(np.mean(env.real ** 2 + env.imag ** 2))
        p_bg = max(tot_pwr - env_pwr, 0.05 * tot_pwr, 1e-18) * enbw_ratio
        p_i = env.real ** 2 + env.imag ** 2
        gain = np.where(p_i > 1e-18, np.clip((p_i - 2.0 * p_bg) / np.maximum(p_i, 1e-18), 0.0, 1.0), 0.0)
        out -= (env * gain) * np.conj(mix_down)
        return out, best_omega

    def _apply_narrowband_notches(
        self,
        rx_syms: np.ndarray,
        omegas: list[float],
    ) -> np.ndarray:
        """Remove CW/carrier tones at `omegas` (rad/sym) via coherent additive subtraction (matches Rust)."""
        cur = np.array(rx_syms, dtype=np.complex128, copy=True)
        for omega0 in omegas:
            cur, _ = self._subtract_single_cw_tone(cur, omega0)
        return cur

    def _suppress_narrowband_qrm_with_omegas(
        self,
        rx_syms: np.ndarray,
        narrow_mode: bool = False,
    ) -> tuple[np.ndarray, list[float]]:
        """Spectral-outlier-gated narrowband CW/carrier QRM notcher returning `(filtered_syms, notch_omegas)`."""
        n_fft = 128
        hop = 64
        global_ratio_thresh = 5.0
        local_ratio_thresh = 4.0
        max_notches = 2

        if narrow_mode or len(rx_syms) < n_fft * 4:
            return rx_syms, []

        hann = 0.5 * (1.0 - np.cos(2.0 * np.pi * np.arange(n_fft, dtype=np.float64) / float(n_fft)))
        cur = np.array(rx_syms, dtype=np.complex128, copy=True)
        omegas: list[float] = []

        for _ in range(max_notches):
            psd = np.zeros(n_fft, dtype=np.float64)
            n_seg = 0
            for off in range(0, len(cur) - n_fft + 1, hop):
                spec = np.fft.fft(cur[off : off + n_fft] * hann)
                psd += spec.real ** 2 + spec.imag ** 2
                n_seg += 1
            if n_seg == 0:
                break

            global_med = max(float(np.median(psd)), 1e-18)
            best_bin = 0
            best_local = 0.0
            offsets = np.array([-3, -2, 2, 3], dtype=np.int64)
            for b in range(n_fft):
                if float(psd[b]) / global_med < global_ratio_thresh:
                    continue
                collar = psd[(b + offsets) % n_fft]
                l_med = max(float(np.median(collar)), 1e-18)
                l_ratio = float(psd[b]) / l_med
                if l_ratio > best_local:
                    best_local = l_ratio
                    best_bin = b
            if best_local < local_ratio_thresh:
                break

            ym = math.log(max(float(psd[(best_bin - 1) % n_fft]), 1e-30))
            y0 = math.log(max(float(psd[best_bin]), 1e-30))
            yp = math.log(max(float(psd[(best_bin + 1) % n_fft]), 1e-30))
            denom = ym - 2.0 * y0 + yp
            delta = max(-0.5, min(0.5, 0.5 * (ym - yp) / denom)) if abs(denom) > 1e-12 else 0.0
            omega0 = 2.0 * math.pi * ((best_bin + delta) / float(n_fft))
            cur, omega_ref = self._subtract_single_cw_tone(cur, omega0)
            omegas.append(omega_ref)

        return cur, omegas

    def _suppress_narrowband_qrm(
        self,
        rx_syms: np.ndarray,
        narrow_mode: bool = False,
    ) -> tuple[np.ndarray, int]:
        """Spectral-outlier-gated narrowband CW/carrier QRM notcher for wide 2400-baud streams (matches Rust).

        Can falsely fire on low-entropy payloads (no TX scrambler); `HARQPhyModem.decode_harq_baseband`
        retries un-notched whenever a notched decode fails.
        """
        cur, omegas = self._suppress_narrowband_qrm_with_omegas(rx_syms, narrow_mode=narrow_mode)
        self._last_notch_omegas: list[float] = list(omegas)
        return cur, len(omegas)

    def _estimate_uw_cirs(
        self,
        rx_syms: np.ndarray,
        n_blocks: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        l_post: int,
    ) -> tuple[np.ndarray, np.ndarray, float, float, float, int, int]:
        """Blind 2-pass LMMSE CIR estimation at each UW + coherence and noise-variance measurement."""
        n_block = n_data + n_uw
        U, n_start = _uw_toeplitz_matrix(n_uw, l_pre, l_post, root=self.ZC_ROOT)
        n_obs, n_taps = U.shape
        Uh = U.conj().T

        pinv_ls = np.linalg.solve(Uh @ U + 1e-4 * np.eye(n_taps, dtype=np.complex128), Uh)
        h_ls_all = np.empty((n_blocks + 1, n_taps), dtype=np.complex128)
        resid_pwrs: list[float] = []
        sig_pwrs: list[float] = []
        pdp = np.zeros(n_taps, dtype=np.float64)
        dof = max(n_obs - n_taps, 1)
        for k in range(n_blocks + 1):
            off = k * n_block
            y_obs = rx_syms[off + n_start : off + n_start + n_obs]
            hk = pinv_ls @ y_obs
            h_ls_all[k] = hk
            res = y_obs - U @ hk
            resid_pwrs.append(float(np.sum(res.real ** 2 + res.imag ** 2)) / float(dof))
            hk_p = hk.real ** 2 + hk.imag ** 2
            sig_pwrs.append(float(np.sum(hk_p)))
            pdp += hk_p
        pdp /= float(n_blocks + 1)

        # Residual-detected sparse extended-lag CIR for wide-mode long-path echoes (+12..+16 sym = 5.0..6.67 ms)
        ext = _detect_wide_extended_echo(
            rx_syms, n_blocks, n_data, n_uw, l_pre, l_post, h_ls_all, pdp, zc_root=self.ZC_ROOT
        )
        if ext is not None:
            eff_l_pre, eff_l_post, sp_lags = ext
            u_sp, eff_n_start = _sparse_uw_toeplitz(n_uw, eff_l_pre, eff_l_post, sp_lags, zc_root=self.ZC_ROOT)
            eff_n_obs, n_cols = u_sp.shape
            uh_sp = u_sp.conj().T
            gram0_sp = uh_sp @ u_sp
            pinv_ls_sp = np.linalg.solve(gram0_sp + 1e-4 * np.eye(n_cols, dtype=np.complex128), uh_sp)
            eff_n_taps = eff_l_pre + eff_l_post + 1
            h_ls_all = np.zeros((n_blocks + 1, eff_n_taps), dtype=np.complex128)
            pdp_sp = np.zeros(n_cols, dtype=np.float64)
            pdp = np.zeros(eff_n_taps, dtype=np.float64)
            resid_pwrs = []
            sig_pwrs = []
            dof_e = max(eff_n_obs - n_cols, 1)
            inv_k = 1.0 / float(n_blocks + 1)
            for k in range(n_blocks + 1):
                off = k * n_block + eff_n_start
                y_obs = rx_syms[off : off + eff_n_obs]
                hk = pinv_ls_sp @ y_obs
                res = y_obs - u_sp @ hk
                resid_pwrs.append(float(np.sum(res.real ** 2 + res.imag ** 2)) / float(dof_e))
                hk_p = hk.real ** 2 + hk.imag ** 2
                sig_pwrs.append(float(np.sum(hk_p)))
                pdp_sp += hk_p * inv_k
                for c, lag in enumerate(sp_lags):
                    t = lag + eff_l_pre
                    h_ls_all[k, t] = hk[c]
                    pdp[t] += float(hk_p[c]) * inv_k

            est_sig_raw = max(float(np.median(sig_pwrs)), 1e-18)
            est_noise_var = max(float(np.median(resid_pwrs)), est_sig_raw * 1e-6, 1e-18)
            tg_sp = np.sum(pinv_ls_sp.real ** 2 + pinv_ls_sp.imag ** 2, axis=1)
            tap_noise_gain = np.zeros(eff_n_taps, dtype=np.float64)
            for c, lag in enumerate(sp_lags):
                tap_noise_gain[lag + eff_l_pre] = float(tg_sp[c])
            total_noise_gain = float(np.sum(tg_sp))
            est_sig_pwr = max(est_sig_raw - est_noise_var * total_noise_gain, 0.05 * est_sig_raw, 1e-18)
            est_snr_db = 10.0 * math.log10(est_sig_raw / est_noise_var)

            tap_fl_e = max(est_sig_pwr * 1e-4, 1e-18)
            main_fl_e = max(est_sig_pwr / float(n_cols), 1e-18)
            tap_pdp = np.zeros(eff_n_taps, dtype=np.float64)
            regs_sp = np.empty(n_cols, dtype=np.float64)
            for c, lag in enumerate(sp_lags):
                prior = max(float(pdp_sp[c]) - est_noise_var * float(tg_sp[c]), tap_fl_e)
                if lag == 0:
                    prior = max(prior, main_fl_e)
                regs_sp[c] = float(np.clip(est_noise_var / prior, 1e-6, 1e4))
                tap_pdp[lag + eff_l_pre] = prior
            pinv_eb_sp = np.linalg.solve(gram0_sp + np.diag(regs_sp.astype(np.complex128)), uh_sp)
            h_uws = np.zeros((n_blocks + 1, eff_n_taps), dtype=np.complex128)
            for k in range(n_blocks + 1):
                off = k * n_block + eff_n_start
                y_obs = rx_syms[off : off + eff_n_obs]
                hk = pinv_eb_sp @ y_obs
                for c, lag in enumerate(sp_lags):
                    h_uws[k, lag + eff_l_pre] = hk[c]
        else:
            eff_l_pre, eff_l_post, eff_n_taps, eff_n_start, eff_n_obs = l_pre, l_post, n_taps, n_start, n_obs
            est_sig_raw = max(float(np.median(sig_pwrs)), 1e-18)
            est_noise_var = max(float(np.median(resid_pwrs)), est_sig_raw * 1e-6, 1e-18)
            tap_noise_gain = np.sum(pinv_ls.real ** 2 + pinv_ls.imag ** 2, axis=1)
            total_noise_gain = float(np.sum(tap_noise_gain))
            est_sig_pwr = max(
                est_sig_raw - est_noise_var * total_noise_gain,
                0.05 * est_sig_raw,
                1e-18,
            )
            if n_data <= 48:
                est_snr_db = 10.0 * math.log10(est_sig_pwr / est_noise_var)
                tap_floor = max(est_sig_pwr * 1e-3, 1e-18)
                reg_max = 1e3
            else:
                est_snr_db = 10.0 * math.log10(est_sig_raw / est_noise_var)
                tap_floor = max(est_sig_pwr * 1e-5, 1e-18)
                reg_max = 1e4
            tap_pdp = np.maximum(pdp - est_noise_var * tap_noise_gain, tap_floor)
            tap_pdp[l_pre] = max(float(tap_pdp[l_pre]), max(est_sig_pwr / float(n_taps), 1e-18))
            regs = np.clip(est_noise_var / tap_pdp, 1e-6, reg_max)
            pinv_lmmse = np.linalg.solve(Uh @ U + np.diag(regs.astype(np.complex128)), Uh)

            h_uws = np.empty((n_blocks + 1, n_taps), dtype=np.complex128)
            for k in range(n_blocks + 1):
                off = k * n_block
                y_obs = rx_syms[off + n_start : off + n_start + n_obs]
                h_uws[k] = pinv_lmmse @ y_obs

        # Active-tap LS-noise-debiased adjacent-UW coherence (matches Rust `estimate_uw_cirs`).
        p_max = float(np.max(pdp)) if eff_n_taps > 0 else 0.0
        act_thresh = max(0.05 * p_max, 3.0 * est_noise_var / float(max(eff_n_obs, 1)))
        active = pdp >= act_thresh
        if eff_n_taps > 0 and not np.any(active):
            active[int(np.argmax(pdp))] = True
        if n_blocks >= 2:
            a = h_ls_all[:-1, active]
            b = h_ls_all[1:, active]
            num_mean = max(0.0, float(np.real(np.sum(np.conj(a) * b)))) / float(n_blocks)
            p_tot = float(np.sum(0.5 * (a.real ** 2 + a.imag ** 2 + b.real ** 2 + b.imag ** 2))) / float(n_blocks)
            tr_active = float(np.sum(tap_noise_gain[active]))
            den_deb = max(p_tot - est_noise_var * tr_active, 0.15 * p_tot, 1e-12)
            coh = float(np.clip(num_mean / den_deb, 0.0, 1.0))
        else:
            coh = 0.0

        # Un-shrunk passband profile from LS CIR (matches Rust `UwCirEstimate::ch_h_profile_db`).
        lags = np.arange(-eff_l_pre, eff_l_post + 1, dtype=np.int32)
        if coh > 0.96:
            h_ls_mean = np.mean(h_ls_all, axis=0)
            h_circ_ls = np.zeros(n_block, dtype=np.complex128)
            for i_t, lag in enumerate(lags):
                h_circ_ls[lag % n_block] = h_ls_mean[i_t]
            self._last_ls_h_profile_db = summarize_h_profile_db(np.fft.fft(h_circ_ls)[None, :])
        else:
            hf_ls_all = np.empty((n_blocks + 1, n_block), dtype=np.complex128)
            for k in range(n_blocks + 1):
                h_circ_ls = np.zeros(n_block, dtype=np.complex128)
                for i_t, lag in enumerate(lags):
                    h_circ_ls[lag % n_block] = h_ls_all[k, i_t]
                hf_ls_all[k] = np.fft.fft(h_circ_ls)
            self._last_ls_h_profile_db = summarize_h_profile_db(hf_ls_all)

        active_ng = max(float(np.sum(tap_noise_gain[active])), total_noise_gain / float(max(eff_n_taps, 1)))
        uw_noise_ratio = float(np.clip(est_noise_var * active_ng / max(est_sig_pwr, 1e-18), 1e-5, 2.0))
        self._last_cir_meta = {
            "l_pre": eff_l_pre,
            "l_post": eff_l_post,
            "tap_pdp": tap_pdp,
            "uw_noise_ratio": uw_noise_ratio,
        }

        # ITU-R F.1487 Gaussian-Doppler Wiener temporal FIR smoother for per-block FFT-FDE H_blocks
        H_blocks = np.empty((n_blocks, n_block), dtype=np.complex128)
        wiener_taps = 6 if coh >= 0.998 else 4
        for k in range(n_blocks):
            u_win = _wiener_uw_window(k, n_blocks, wiener_taps)
            w_mid, _ = _wiener_temporal_weights(u_win, float(k) + 0.5, coh, uw_noise_ratio)
            h_mid = w_mid @ h_uws[u_win]
            h_circ = np.zeros(n_block, dtype=np.complex128)
            for i_t, lag in enumerate(lags):
                h_circ[lag % n_block] = h_mid[i_t]
            H_blocks[k] = np.fft.fft(h_circ)

        return h_uws, H_blocks, est_noise_var, est_snr_db, coh, eff_n_start, eff_n_obs

    def _assemble_tv_block_from_h_row(
        self,
        rx_syms: np.ndarray,
        uw: np.ndarray,
        h_row: np.ndarray,
        k: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        y_rel_lo: int,
    ) -> tuple[np.ndarray, np.ndarray]:
        n_block = n_data + n_uw
        n_y, n_taps = h_row.shape
        lags = np.arange(-l_pre, n_taps - l_pre, dtype=np.int32)
        H_mat = np.zeros((n_y, n_data), dtype=np.complex128)
        uw_contrib = np.zeros(n_y, dtype=np.complex128)
        for row_i in range(n_y):
            r = y_rel_lo + row_i
            for i_t, lag in enumerate(lags):
                src = r - int(lag)
                hv = h_row[row_i, i_t]
                if 0 <= src < n_uw:
                    uw_contrib[row_i] += hv * uw[src]
                elif n_uw <= src < n_uw + n_data:
                    H_mat[row_i, src - n_uw] += hv
                elif n_uw + n_data <= src < n_uw + n_data + n_uw:
                    uw_contrib[row_i] += hv * uw[src - (n_uw + n_data)]
        base_off = k * n_block
        y_clean = rx_syms[base_off + y_rel_lo : base_off + y_rel_lo + n_y] - uw_contrib
        return H_mat, y_clean

    def _build_tv_mmse_blocks(
        self,
        rx_syms: np.ndarray,
        h_uws: np.ndarray,
        n_blocks: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        l_post: int,
        coh: float,
        n_start: int,
        n_obs: int,
        est_snr_db: float = 20.0,
        uw_noise_ratio: float = 1e-3,
    ) -> tuple[np.ndarray, np.ndarray]:
        """Build per-block time-varying banded channel matrices H_tv using Gaussian-Doppler Wiener interpolation."""
        n_block = n_data + n_uw
        n_taps = h_uws.shape[1]
        uw = zadoff_chu_sequence(n_uw, root=self.ZC_ROOT)
        uw_center = n_start + 0.5 * (n_obs - 1)
        y_rel_lo = n_uw - l_pre
        y_rel_hi = n_uw + n_data + l_post
        n_y = y_rel_hi - y_rel_lo
        t_pos = (y_rel_lo + np.arange(n_y, dtype=np.float64) - uw_center) / float(n_block)
        wiener_taps = 6 if coh >= 0.9985 else 4

        H_list = np.empty((n_blocks, n_y, n_data), dtype=np.complex128)
        y_clean_list = np.empty((n_blocks, n_y), dtype=np.complex128)
        for k in range(n_blocks):
            u_win = _wiener_uw_window(k, n_blocks, wiener_taps)
            h_win = h_uws[u_win]
            h_row = np.empty((n_y, n_taps), dtype=np.complex128)
            for row_i in range(n_y):
                w, _ = _wiener_temporal_weights(u_win, float(k) + float(t_pos[row_i]), coh, uw_noise_ratio)
                h_row[row_i] = w @ h_win
            H_mat, y_clean = self._assemble_tv_block_from_h_row(rx_syms, uw, h_row, k, n_data, n_uw, l_pre, y_rel_lo)
            H_list[k] = H_mat
            y_clean_list[k] = y_clean
        return H_list, y_clean_list

    def _refine_tv_block_dd_cir(
        self,
        rx_syms: np.ndarray,
        uw: np.ndarray,
        h_uws: np.ndarray,
        tap_pdp: np.ndarray,
        est_noise_var: float,
        coh: float,
        uw_noise_ratio: float,
        n_start: int,
        n_obs: int,
        k: int,
        n_blocks: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        l_post: int,
        sbar: np.ndarray,
        v_slice: np.ndarray,
    ) -> tuple[np.ndarray, np.ndarray] | None:
        """MAP-anchored mid-block Decision-Directed CIR refinement for fast-Doppler turbo passes (matches Rust)."""
        if float(np.mean(v_slice)) > 0.65 or len(tap_pdp) != h_uws.shape[1]:
            return None
        n_taps = h_uws.shape[1]
        n_block = n_data + n_uw
        max_p = float(np.max(tap_pdp)) if n_taps else 0.0
        if max_p <= 1e-12:
            return None
        active_taps = [t for t in range(n_taps) if float(tap_pdp[t]) >= 0.03 * max_p]
        n_act = len(active_taps)
        if n_act == 0 or n_act > 12:
            return None

        u_win = _wiener_uw_window(k, n_blocks, 4)
        w_mid, pred_var_norm = _wiener_temporal_weights(u_win, float(k) + 0.5, coh, uw_noise_ratio)
        h_prior = w_mid @ h_uws[u_win]

        d_lo = n_data // 4
        d_hi = (3 * n_data) // 4
        if d_hi <= d_lo + n_act + 2:
            return None

        base_off = k * n_block
        g_mat = np.zeros((n_act, n_act), dtype=np.complex128)
        rhs = np.zeros(n_act, dtype=np.complex128)
        a_row = np.zeros(n_act, dtype=np.complex128)

        for d in range(d_lo, d_hi):
            r_sym = n_uw + d
            y_obs = rx_syms[base_off + n_uw + d]
            pred_all = 0j
            var_sym_noise = float(est_noise_var)
            for t in range(n_taps):
                src = r_sym - (t - l_pre)
                if 0 <= src < n_uw:
                    xs, xv = uw[src], 0.0
                elif n_uw <= src < n_uw + n_data:
                    di = src - n_uw
                    xs, xv = sbar[di], float(v_slice[di])
                elif n_uw + n_data <= src < n_uw + n_data + n_uw:
                    xs, xv = uw[src - (n_uw + n_data)], 0.0
                else:
                    xs, xv = 0j, 1.0
                pred_all += h_prior[t] * xs
                var_sym_noise += float(tap_pdp[t]) * xv
            for a_i, t in enumerate(active_taps):
                src = r_sym - (t - l_pre)
                if 0 <= src < n_uw:
                    a_row[a_i] = uw[src]
                elif n_uw <= src < n_uw + n_data:
                    a_row[a_i] = sbar[src - n_uw]
                elif n_uw + n_data <= src < n_uw + n_data + n_uw:
                    a_row[a_i] = uw[src - (n_uw + n_data)]
                else:
                    a_row[a_i] = 0j
            resid = y_obs - pred_all
            inv_v = 1.0 / max(var_sym_noise, 1e-9)
            ac = np.conj(a_row) * inv_v
            rhs += ac * resid
            g_mat += np.outer(ac, a_row)

        for i, t in enumerate(active_taps):
            p_var = max(pred_var_norm * float(tap_pdp[t]), 1e-9)
            g_mat[i, i] += 1.0 / p_var
        delta_h = np.linalg.solve(g_mat, rhs)
        h_mid_dd = h_prior.copy()
        for i, t in enumerate(active_taps):
            if math.isfinite(delta_h[i].real) and math.isfinite(delta_h[i].imag):
                h_mid_dd[t] += delta_h[i]

        uw_center = n_start + 0.5 * (n_obs - 1)
        y_rel_lo = n_uw - l_pre
        y_rel_hi = n_uw + n_data + l_post
        n_y = y_rel_hi - y_rel_lo
        t_arr = np.clip((y_rel_lo + np.arange(n_y, dtype=np.float64) - uw_center) / float(n_block), 0.0, 1.0)
        l0 = (1.0 - t_arr) * (1.0 - 2.0 * t_arr)
        lm = 4.0 * t_arr * (1.0 - t_arr)
        l1 = t_arr * (2.0 * t_arr - 1.0)
        h_row = l0[:, None] * h_uws[k][None, :] + lm[:, None] * h_mid_dd[None, :] + l1[:, None] * h_uws[k + 1][None, :]
        return self._assemble_tv_block_from_h_row(rx_syms, uw, h_row, k, n_data, n_uw, l_pre, y_rel_lo)

    def estimate_preamble_wide_cir(
        self,
        pre_rx_syms: np.ndarray,
        pay_rx_syms: np.ndarray,
        n_blocks: int,
        n_data: int,
        n_uw: int,
        l_pre_uw: int,
        l_post_uw: int,
    ) -> tuple[np.ndarray, np.ndarray, float, float, float, int, int] | None:
        """25-tap (-8..+16) Empirical-Bayes preamble CIR + scalar UW gain/phase tracking (matches Rust)."""
        pre = get_preamble_symbols(False)
        if len(pre_rx_syms) < len(pre) or n_data <= 48 or n_blocks == 0:
            return None
        n_block = n_data + n_uw
        if len(pay_rx_syms) < n_uw + n_blocks * n_block:
            return None
        l_pre, l_post = 8, 16
        lags = np.arange(-l_pre, l_post + 1, dtype=np.int32)
        n_taps = len(lags)
        row_lo = l_post
        row_hi = len(pre) - l_pre
        if row_hi <= row_lo + n_taps:
            return None
        rows = np.arange(row_lo, row_hi)
        A = np.column_stack([pre[rows - lag] for lag in lags])
        y_pre = pre_rx_syms[rows]
        Ah = A.conj().T
        gram0 = Ah @ A
        gram_ls = gram0 + 1e-4 * np.eye(n_taps, dtype=np.complex128)
        hp_ls = np.linalg.solve(gram_ls, Ah @ y_pre)
        pred_pre = A @ hp_ls
        dof = max(len(rows) - n_taps, 1)
        res2 = float(np.sum(np.abs(y_pre - pred_pre) ** 2))
        sig_p = float(np.sum(np.abs(hp_ls) ** 2))
        if not math.isfinite(sig_p) or sig_p <= 1e-18:
            return None
        nv_pre = max(res2 / float(dof), sig_p * 1e-6, 1e-18)

        gram_inv_diag = np.maximum(np.real(np.diag(np.linalg.inv(gram_ls))), 0.0)
        tap_floor = max(sig_p * 1e-5, 1e-18)
        priors = np.maximum(np.abs(hp_ls) ** 2 - nv_pre * gram_inv_diag, tap_floor)
        regs = np.clip(nv_pre / priors, 1e-4, 1e4)
        ahy = Ah @ y_pre
        hp = np.linalg.solve(gram0 + np.diag(regs.astype(np.complex128)), ahy)

        uw = zadoff_chu_sequence(n_uw, root=self.ZC_ROOT)
        i0 = min(14, n_uw)
        i1 = min(29, n_uw)
        r0 = min(l_post, n_uw)
        r1 = max(0, n_uw - l_pre)
        if i1 <= i0 + 4 or r1 <= r0 + 4:
            return None

        def _fit_uw(h_vec: np.ndarray) -> tuple[np.ndarray, np.ndarray, float] | None:
            uw_hat = np.zeros(n_uw, dtype=np.complex128)
            for idx_u in range(n_uw):
                s = 0j
                for lag, hv in zip(lags, h_vec):
                    j = idx_u - int(lag)
                    if 0 <= j < n_uw:
                        s += hv * uw[j]
                uw_hat[idx_u] = s
            u_ref = uw_hat[i0:i1]
            u_res = uw_hat[r0:r1]
            denom = float(np.vdot(u_ref, u_ref).real)
            if not math.isfinite(denom) or denom <= 1e-18:
                return None
            gk_v = np.empty(n_blocks + 1, dtype=np.complex128)
            res_v = np.empty(n_blocks + 1, dtype=np.float64)
            for k in range(n_blocks + 1):
                off = k * n_block
                y_u = pay_rx_syms[off + i0 : off + i1]
                gk = complex(np.vdot(u_ref, y_u)) / denom
                gk_v[k] = gk
                y_r = pay_rx_syms[off + r0 : off + r1]
                res_v[k] = float(np.mean(np.abs(y_r - gk * u_res) ** 2))
            gc = 1.0
            if n_blocks >= 1:
                num_c = float(np.real(np.sum(np.conj(gk_v[:-1]) * gk_v[1:])))
                den_c = max(float(np.sum(np.abs(gk_v[:-1]) * np.abs(gk_v[1:]))), 1e-12)
                gc = max(0.0, num_c / den_c)
            return gk_v, res_v, gc

        fit0 = _fit_uw(hp)
        if fit0 is None:
            return None
        g_k, uw_res2, g_coh = fit0
        if g_coh < 0.95:
            return None

        n_r = r1 - r0
        coh_long = 1.0
        if n_blocks >= 6:
            thirds = [np.zeros(n_r, dtype=np.complex128) for _ in range(3)]
            counts = [0, 0, 0]
            for k in range(n_blocks + 1):
                gk = g_k[k]
                g2 = float(abs(gk) ** 2)
                if g2 <= 1e-12:
                    continue
                b = min(2, (k * 3) // (n_blocks + 1))
                off = k * n_block
                thirds[b] += pay_rx_syms[off + r0 : off + r1] * (np.conj(gk) / g2)
                counts[b] += 1
            if all(c > 0 for c in counts):
                for b in range(3):
                    thirds[b] /= float(counts[b])
                def _pcoh(x: np.ndarray, y: np.ndarray) -> float:
                    den = max(math.sqrt(float(np.vdot(x, x).real * np.vdot(y, y).real)), 1e-12)
                    return float(np.clip(float(np.vdot(x, y).real) / den, 0.0, 1.0))
                coh_long = min(_pcoh(thirds[0], thirds[2]), _pcoh(thirds[0], thirds[1]), _pcoh(thirds[1], thirds[2]))
                if coh_long < 0.85:
                    return None

        mean_g2_init = float(np.mean(np.abs(g_k) ** 2))
        if not math.isfinite(mean_g2_init) or mean_g2_init <= 1e-18:
            return None
        nv_uw_init = max(float(np.median(uw_res2)), 1e-18)
        if n_blocks >= 4 and g_coh >= 0.985 and coh_long >= 0.96 and nv_uw_init <= max(nv_pre * mean_g2_init, 1e-18) * 3.5:
            ur_mat = np.zeros((n_r, n_taps), dtype=np.complex128)
            for r in range(n_r):
                idx_u = r0 + r
                for t_i, lag in enumerate(lags):
                    src = idx_u - int(lag)
                    if 0 <= src < n_uw:
                        ur_mat[r, t_i] = uw[src]
            ur_h = ur_mat.conj().T
            w_uw = float(np.clip(nv_pre / nv_uw_init, 0.1, 4.0))
            sum_g2 = float(np.sum(np.abs(g_k) ** 2))
            sum_y = np.zeros(n_r, dtype=np.complex128)
            for k in range(n_blocks + 1):
                off = k * n_block
                sum_y += pay_rx_syms[off + r0 : off + r1] * np.conj(g_k[k])
            ur_gram = ur_h @ ur_mat
            gram_j = gram0 + (w_uw * sum_g2) * ur_gram
            ahy_j = ahy + w_uw * (ur_h @ sum_y)
            gram_j_ls = gram_j + 1e-4 * np.eye(n_taps, dtype=np.complex128)
            hp_j_ls = np.linalg.solve(gram_j_ls, ahy_j)
            sig_j = float(np.sum(np.abs(hp_j_ls) ** 2))
            if math.isfinite(sig_j) and sig_j > 1e-18:
                # Exact weighted-LS sandwich covariance (matches Rust `estimate_preamble_wide_cir`)
                gj_inv_mat = np.linalg.inv(gram_j_ls)
                noise_mid = nv_pre * gram0 + (w_uw * w_uw * nv_uw_init * sum_g2) * ur_gram
                tap_nv = np.maximum(np.real(np.sum((gj_inv_mat @ noise_mid) * gj_inv_mat.T, axis=1)), 0.0)
                tf_j = max(sig_j * 1e-5, 1e-18)
                pr_j = np.maximum(np.abs(hp_j_ls) ** 2 - tap_nv, tf_j)
                reg_j = np.clip(nv_pre / pr_j, 1e-4, 1e4)
                hp_j = np.linalg.solve(gram_j + np.diag(reg_j.astype(np.complex128)), ahy_j)
                fit_j = _fit_uw(hp_j)
                if fit_j is not None and fit_j[2] >= 0.95:
                    hp = hp_j
                    g_k, uw_res2, g_coh = fit_j

        mean_g2 = float(np.mean(np.abs(g_k) ** 2))
        if not math.isfinite(mean_g2) or mean_g2 <= 1e-18:
            return None
        nv_uw = max(float(np.median(uw_res2)), nv_pre * mean_g2 * 0.25, 1e-18)
        h_circ = np.zeros(n_block, dtype=np.complex128)
        for lag, hv in zip(lags, hp):
            h_circ[int(lag) % n_block] = hv
        h_one = np.fft.fft(h_circ)
        H_blocks = np.empty((n_blocks, n_block), dtype=np.complex128)
        for k in range(n_blocks):
            if g_coh >= 0.995:
                lo = max(0, k - 4)
                hi = min(n_blocks + 1, k + 6)
                g_avg = complex(np.mean(g_k[lo:hi]))
            else:
                g_avg = 0.5 * (complex(g_k[k]) + complex(g_k[k + 1]))
            H_blocks[k] = h_one * g_avg

        est_sig = max(float(np.sum(np.abs(hp) ** 2)) * mean_g2, 1e-18)
        est_snr_db = 10.0 * math.log10(est_sig / nv_uw)
        n_uw_taps = l_pre_uw + l_post_uw + 1
        h_uws_dummy = np.zeros((n_blocks + 1, n_uw_taps), dtype=np.complex128)
        return h_uws_dummy, H_blocks, nv_uw, est_snr_db, 0.999, l_post_uw, max(0, n_uw - l_pre_uw - l_post_uw)

    def equalize_blocks_to_llrs(
        self,
        rx_syms: np.ndarray,
        n_blocks: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        l_post: int,
        const_name: str,
        llr_clip: float = 20.0,
        cir: tuple[np.ndarray, np.ndarray, float, float, float, int, int] | None = None,
    ) -> tuple[np.ndarray, np.ndarray, np.ndarray, float, float, float]:
        """1-pass adaptive equalizer (TV-MMSE on narrow/fading channels, FFT-FDE on static wide) -> bit LLRs."""
        n_block = n_data + n_uw
        const = get_constellation(const_name)
        if cir is not None:
            h_uws, H_blocks, est_noise_var, est_snr_db, coh, n_start, n_obs = cir
            eff_l_pre, eff_l_post = l_pre, l_post
            uw_noise_ratio = 1e-4
        else:
            h_uws, H_blocks, est_noise_var, est_snr_db, coh, n_start, n_obs = self._estimate_uw_cirs(
                rx_syms, n_blocks, n_data, n_uw, l_pre, l_post
            )
            meta = getattr(self, "_last_cir_meta", {})
            eff_l_pre = int(meta.get("l_pre", l_pre))
            eff_l_post = int(meta.get("l_post", l_post))
            uw_noise_ratio = float(meta.get("uw_noise_ratio", 1e-3))
        use_tv = (n_data <= 48) or (coh <= 0.992 and est_snr_db >= 4.0)
        if use_tv:
            H_list, y_clean_list = self._build_tv_mmse_blocks(
                rx_syms, h_uws, n_blocks, n_data, n_uw, eff_l_pre, eff_l_post, coh, n_start, n_obs,
                est_snr_db=est_snr_db, uw_noise_ratio=uw_noise_ratio,
            )
            eq_data_2d = np.empty((n_blocks, n_data), dtype=np.complex128)
            eq_var_2d = np.empty((n_blocks, n_data), dtype=np.float64)
            I_d = np.eye(n_data, dtype=np.complex128)
            for k in range(n_blocks):
                H = H_list[k]
                Hh = H.conj().T
                A_inv = np.linalg.inv(Hh @ H + est_noise_var * I_d)
                x_mmse = A_inv @ (Hh @ y_clean_list[k])
                diag_inv = np.maximum(np.real(np.diag(A_inv)), 1e-12)
                bias = np.clip(1.0 - est_noise_var * diag_inv, 1e-6, 1.0 - 1e-9)
                eq_data_2d[k] = x_mmse / bias
                eq_var_2d[k] = np.maximum((1.0 - bias) / bias, 1e-6)
            eq_data = eq_data_2d.reshape(-1)
            eq_var = eq_var_2d.reshape(-1)
        else:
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

    def _equalize_and_decode_blocks(
        self,
        rx_syms: np.ndarray,
        n_blocks: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        l_post: int,
        const_name: str,
        code_rate: float | str,
        n_cw: int,
        interleaver_tag: int,
        turbo_passes: int = 3,
        llr_clip: float = 20.0,
        cir: tuple[np.ndarray, np.ndarray, float, float, float, int, int] | None = None,
    ) -> tuple[np.ndarray, np.ndarray, np.ndarray, np.ndarray, float, float]:
        """Blind UW-based LMMSE CIR estimation + Iterative Turbo TV-MMSE/FDE + QC-LDPC decode (#10).

        Uses exact time-varying cubic/linear banded MMSE + Wang-Poor Turbo-MMSE Soft-IC on narrow
        or fading channels (coh <= 0.96), and fast FFT Turbo-FDE on static wide channels (coh > 0.96).
        """
        n_block = n_data + n_uw
        const = get_constellation(const_name)
        ldpc = get_ldpc_code(code_rate)
        uw = zadoff_chu_sequence(n_uw, root=self.ZC_ROOT)
        if cir is not None:
            h_uws, H_blocks, est_noise_var, est_snr_db, coh, n_start, n_obs = cir
            eff_l_pre, eff_l_post = l_pre, l_post
            tap_pdp = np.zeros(0, dtype=np.float64)
            uw_noise_ratio = 1e-4
        else:
            h_uws, H_blocks, est_noise_var, est_snr_db, coh, n_start, n_obs = self._estimate_uw_cirs(
                rx_syms, n_blocks, n_data, n_uw, l_pre, l_post
            )
            meta = getattr(self, "_last_cir_meta", {})
            eff_l_pre = int(meta.get("l_pre", l_pre))
            eff_l_post = int(meta.get("l_post", l_post))
            tap_pdp = np.asarray(meta.get("tap_pdp", np.zeros(0, dtype=np.float64)), dtype=np.float64)
            uw_noise_ratio = float(meta.get("uw_noise_ratio", 1e-3))

        total_coded_bits = n_cw * ldpc.n_bits
        perm, inv_perm = _deterministic_interleaver(total_coded_bits, tag=interleaver_tag)
        slot_bits = n_blocks * n_data * const.bits_per_symbol

        use_tv = (n_data <= 48) or (coh <= 0.992 and est_snr_db >= 4.0)
        eq_data = np.zeros(n_blocks * n_data, dtype=np.complex128)
        info_hat = np.zeros((n_cw, ldpc.k_bits), dtype=np.uint8)
        converged = np.zeros(n_cw, dtype=bool)
        ldpc_iters = max(40, self.sim_cfg.ldpc_max_iter)

        filler_bits = (
            lfsr_filler_bits(slot_bits - total_coded_bits, rv=interleaver_tag - 1)
            if (slot_bits > total_coded_bits and 1 <= interleaver_tag <= 4)
            else np.zeros(0, dtype=np.uint8)
        )

        def _build_feedback(coded_hat_2d: np.ndarray, ext_cw_2d: np.ndarray, conv_arr: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
            # Hard-pilot converged LDPC codewords (+-20.0) and known deterministic filler bits
            ext_cw_flat = 0.85 * ext_cw_2d.copy()
            ap_cw_flat = np.clip(0.75 * ext_cw_2d, -12.0, 12.0)
            for cw_i in range(n_cw):
                if conv_arr[cw_i]:
                    hard_llr = np.where(coded_hat_2d[cw_i] == 0, 20.0, -20.0)
                    ext_cw_flat[cw_i] = hard_llr
                    ap_cw_flat[cw_i] = np.clip(hard_llr, -12.0, 12.0)
            ext_ic = np.zeros(slot_bits, dtype=np.float64)
            ap_full = np.zeros(slot_bits, dtype=np.float64)
            ext_ic[:total_coded_bits] = ext_cw_flat.reshape(-1)[perm]
            ap_full[:total_coded_bits] = ap_cw_flat.reshape(-1)[perm]
            if len(filler_bits) > 0:
                f_llr = np.where(filler_bits == 0, 20.0, -20.0)
                ext_ic[total_coded_bits : total_coded_bits + len(filler_bits)] = f_llr
                ap_full[total_coded_bits : total_coded_bits + len(filler_bits)] = np.clip(f_llr, -12.0, 12.0)
            return ext_ic, ap_full

        apriori_llrs: np.ndarray | None = None

        if use_tv:
            H_list, y_clean_list = self._build_tv_mmse_blocks(
                rx_syms, h_uws, n_blocks, n_data, n_uw, eff_l_pre, eff_l_post, coh, n_start, n_obs,
                est_snr_db=est_snr_db, uw_noise_ratio=uw_noise_ratio,
            )
            n_y = H_list.shape[1]
            soft_mean_tv = np.zeros((n_blocks, n_data), dtype=np.complex128)
            soft_var_tv = np.ones((n_blocks, n_data), dtype=np.float64)
            eq_data_2d = np.zeros((n_blocks, n_data), dtype=np.complex128)
            eq_var_2d = np.ones((n_blocks, n_data), dtype=np.float64)
            I_d = np.eye(n_data, dtype=np.complex128)
            I_y = np.eye(n_y, dtype=np.complex128)
            allow_dd_cir = coh < 0.93 and n_data >= 48 and est_snr_db >= 8.0 and len(tap_pdp) == h_uws.shape[1]

            passes = max(1, turbo_passes)
            for p_idx in range(passes):
                if p_idx >= 1 and allow_dd_cir:
                    for k in range(n_blocks):
                        refined = self._refine_tv_block_dd_cir(
                            rx_syms, uw, h_uws, tap_pdp, est_noise_var, coh, uw_noise_ratio,
                            n_start, n_obs, k, n_blocks, n_data, n_uw, eff_l_pre, eff_l_post,
                            soft_mean_tv[k], soft_var_tv[k],
                        )
                        if refined is not None:
                            H_list[k], y_clean_list[k] = refined
                for k in range(n_blocks):
                    H = H_list[k]
                    Hh = H.conj().T
                    yc = y_clean_list[k]
                    if p_idx == 0:
                        A_inv = np.linalg.inv(Hh @ H + est_noise_var * I_d)
                        x_mmse = A_inv @ (Hh @ yc)
                        diag_inv = np.maximum(np.real(np.diag(A_inv)), 1e-12)
                        bias = np.clip(1.0 - est_noise_var * diag_inv, 1e-6, 1.0 - 1e-9)
                        eq_data_2d[k] = x_mmse / bias
                        eq_var_2d[k] = np.maximum((1.0 - bias) / bias, 1e-6)
                    else:
                        v = np.maximum(soft_var_tv[k], 1e-5)
                        sbar = soft_mean_tv[k]
                        resid = yc - H @ sbar
                        C_y = (H * v[None, :]) @ Hh + est_noise_var * I_y
                        C_inv_H = np.linalg.solve(C_y, H)
                        C_inv_r = np.linalg.solve(C_y, resid)
                        beta = np.maximum(np.real(np.sum(np.conj(H) * C_inv_H, axis=0)), 1e-6)
                        num = np.sum(np.conj(H) * C_inv_r[:, None], axis=0)
                        eq_data_2d[k] = sbar + num / beta
                        eq_var_2d[k] = np.maximum((1.0 / beta) - v, 1e-5)

                eq_data = eq_data_2d.reshape(-1)
                if p_idx >= 1 and const.bits_per_symbol >= 3 and apriori_llrs is not None and len(apriori_llrs) == slot_bits:
                    llrs_all = demap_llr_max_log_apriori(
                        eq_data, noise_var=eq_var_2d.reshape(-1), apriori_llrs=apriori_llrs, const=const, llr_clip=llr_clip
                    )
                else:
                    llrs_all = demap_llr(eq_data, noise_var=eq_var_2d.reshape(-1), const=const, method="max_log", llr_clip=llr_clip)
                llrs_cw = llrs_all[:total_coded_bits][inv_perm].reshape(n_cw, ldpc.n_bits)
                info_hat, coded_hat, ext_cw, converged = ldpc.decode(llrs_cw, max_iter=ldpc_iters, llr_clip=llr_clip)
                if np.all(converged) or p_idx + 1 == passes:
                    break
                ext_full, apriori_llrs = _build_feedback(coded_hat, ext_cw, converged)
                s_m, s_v = soft_symbols_from_llrs(ext_full, const)
                soft_mean_tv = s_m.reshape(n_blocks, n_data)
                soft_var_tv = s_v.reshape(n_blocks, n_data)
        else:
            rx_blocks = rx_syms[n_uw : n_uw + n_blocks * n_block].reshape(n_blocks, n_block)
            Y_blocks = np.fft.fft(rx_blocks, axis=1)
            soft_mean = np.zeros((n_blocks, n_block), dtype=np.complex128)
            soft_mean[:, n_data:] = uw[None, :]
            soft_var = np.ones((n_blocks, n_block), dtype=np.float64)
            soft_var[:, n_data:] = 0.0
            H_abs2 = H_blocks.real ** 2 + H_blocks.imag ** 2

            passes = max(1, turbo_passes)
            for p_idx in range(passes):
                if p_idx == 0:
                    W = np.conj(H_blocks) / (H_abs2 + est_noise_var)
                    alpha_eq = np.maximum(np.mean(np.real(W * H_blocks), axis=1, keepdims=True), 1e-6)
                    x_hat = np.fft.ifft(W * Y_blocks, axis=1) / alpha_eq
                    post_var = np.maximum((1.0 - alpha_eq) / alpha_eq, 1e-6)
                else:
                    v_bar = np.maximum(np.mean(soft_var, axis=1, keepdims=True), 1e-4)
                    W_ic = np.conj(H_blocks) / (v_bar * H_abs2 + est_noise_var)
                    beta = np.maximum(np.mean(np.real(W_ic * H_blocks), axis=1, keepdims=True), 1e-6)
                    S_bar = np.fft.fft(soft_mean, axis=1)
                    resid_f = Y_blocks - H_blocks * S_bar
                    x_hat = (np.fft.ifft(W_ic * resid_f, axis=1) / beta) + soft_mean
                    post_var = np.maximum((1.0 / beta) - v_bar, 1e-5)

                eq_data = x_hat[:, :n_data].reshape(-1)
                eq_var = np.broadcast_to(post_var, (n_blocks, n_data)).reshape(-1)
                if p_idx >= 1 and const.bits_per_symbol >= 3 and apriori_llrs is not None and len(apriori_llrs) == slot_bits:
                    llrs_all = demap_llr_max_log_apriori(
                        eq_data, noise_var=eq_var, apriori_llrs=apriori_llrs, const=const, llr_clip=llr_clip
                    )
                else:
                    llrs_all = demap_llr(eq_data, noise_var=eq_var, const=const, method="max_log", llr_clip=llr_clip)
                llrs_cw = llrs_all[:total_coded_bits][inv_perm].reshape(n_cw, ldpc.n_bits)
                info_hat, coded_hat, ext_cw, converged = ldpc.decode(llrs_cw, max_iter=ldpc_iters, llr_clip=llr_clip)
                if np.all(converged) or p_idx + 1 == passes:
                    break
                ext_full, apriori_llrs = _build_feedback(coded_hat, ext_cw, converged)
                s_m, s_v = soft_symbols_from_llrs(ext_full, const)
                soft_mean[:, :n_data] = s_m.reshape(n_blocks, n_data)
                soft_var[:, :n_data] = s_v.reshape(n_blocks, n_data)

        hard_b = demap_hard(eq_data, const)
        ideal_s = map_bits(hard_b, const)
        err_pwr = float(np.mean(np.abs(eq_data - ideal_s) ** 2))
        evm_db = 10.0 * math.log10(max(err_pwr, 1e-12))
        return info_hat.reshape(-1), eq_data, H_blocks, converged, est_snr_db, evm_db

    def decode_baseband(
        self,
        rx_bb: np.ndarray,
        mode: str = "auto",
        max_cfo_hz: float = 250.0,
        blanker: BlankerConfig | None = None,
        turbo_passes: int = 3,
    ) -> RxResult:
        """Completely blind async receiver operating on complex baseband at 19.2 kHz."""
        sig = np.asarray(rx_bb, dtype=np.complex128)
        blk_cfg = blanker if blanker is not None else BlankerConfig(enabled=True, stage="pre_filter", adaptive_kurtosis=True)
        rx_spec = measure_spectrum_and_acpr(sig, fs_hz=self.sim_cfg.fs_hz, mask_bw_hz=self.sim_cfg.mask_bw_hz)

        # 1. Asynchronous preamble acquisition directly on raw capture (never run a global-median
        # QRN blanker across seconds of leading/trailing silence, or the burst itself looks like a
        # high-kurtosis impulse and gets clipped!). Pre-FFT blanking runs on the active burst below.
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

        blanked_frac = 0.0
        if not sync.detected:
            return RxResult(
                detected=False,
                header_ok=False,
                payload_ok=False,
                header=None,
                payload=b"",
                sync=sync,
                tracking=None,
                total_cfo_hz=sync.cfo_hz,
                sro_ppm=0.0,
                est_snr_db=-30.0,
                evm_db=0.0,
                blanked_fraction=0.0,
                eq_symbols=np.zeros(0, dtype=np.complex128),
                ch_freqs_hz=np.zeros(0),
                ch_H_mean=np.zeros(0, dtype=np.complex128),
                rx_spectrum=rx_spec,
            )

        narrow = sync.narrow_mode
        baud, alpha, sps, n_data, n_uw, hdr_blk, l_pre, l_post = self._mode_geom(narrow)
        n_block = n_data + n_uw

        # Apply kurtosis-gated pre-FFT QRN blanker strictly over the active header window first
        # (and later over the exact known active burst window once the header gives n_payload_blocks)
        sig_clean = sig.copy()
        hdr_lo = max(0, int(math.floor(sync.payload_start_sample_bb)) - 2 * sps)
        hdr_hi = min(len(sig_clean), int(math.ceil(sync.payload_start_sample_bb + (n_uw + hdr_blk * n_block + 4) * sps)))
        if hdr_hi > hdr_lo + 64:
            sig_clean[hdr_lo:hdr_hi], blanked_frac = apply_qrn_blanker(sig[hdr_lo:hdr_hi], blk_cfg)

        # 3. Strip coarse CFO from baseband capture & re-center onto earliest UW multipath arrival (#10)
        t_all = np.arange(len(sig_clean), dtype=np.float64) / self.sim_cfg.fs_hz
        bb_c1 = sig_clean * np.exp(-2j * np.pi * sync.cfo_hz * t_all)
        mf_c1 = _fast_matched_filter_bb(bb_c1, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM)
        hdr_start_bb = refine_earliest_path_from_uws(
            mf_c1, sync.payload_start_sample_bb, hdr_blk, n_data, n_uw, sps, l_pre, l_post, self.ZC_ROOT
        )

        # 4. Header-stage fine CFO tracking across the header UWs (coherence-gated against NVIS Doppler)
        trk_hdr = track_fine_cfo_and_sro_from_uws(
            rx_bb_derot=bb_c1,
            payload_start_sample=hdr_start_bb,
            n_total_blocks=hdr_blk,
            n_data=n_data,
            n_uw=n_uw,
            baud=baud,
            alpha=alpha,
            fs_hz=self.sim_cfg.fs_hz,
            zc_root=self.ZC_ROOT,
        )
        hdr_fine_cfo = trk_hdr.fine_cfo_hz if (trk_hdr.uw_coherence >= 0.70 or abs(trk_hdr.fine_cfo_hz) < 1.2) else 0.0
        cfo_so_far = sync.cfo_hz + hdr_fine_cfo
        bb_c2 = sig_clean * np.exp(-2j * np.pi * cfo_so_far * t_all)

        # 5. Decode rugged L1 v2 Header Block (pi/2-BPSK R=1/4, 144 bits + CRC-24Q)
        mf_hdr = _fast_matched_filter_bb(bb_c2, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM)
        n_hdr_syms = n_uw + hdr_blk * n_block
        hdr_rx_syms = _sample_symbols_fractional(mf_hdr, hdr_start_bb, n_hdr_syms, sps)

        hdr_info_bits, eq_hdr, H_hdr, _, est_snr_hdr, evm_hdr = self._equalize_and_decode_blocks(
            rx_syms=hdr_rx_syms,
            n_blocks=hdr_blk,
            n_data=n_data,
            n_uw=n_uw,
            l_pre=l_pre,
            l_post=l_post,
            const_name="pi2_bpsk",
            code_rate="1/4",
            n_cw=1,
            interleaver_tag=INTERLEAVER_TAG_HEADER,
            turbo_passes=2,
            llr_clip=blk_cfg.llr_clip,
        )
        hdr_bytes = bits_to_bytes(hdr_info_bits)
        hdr, hdr_ok = unpack_header(hdr_bytes)
        if hdr_ok and hdr is not None and not header_is_consistent(hdr, self.gears.get(hdr.gear_id), narrow, n_data):
            hdr_ok = False
        if not hdr_ok or hdr is None:
            ch_f = np.fft.fftshift(np.fft.fftfreq(n_block, d=1.0 / baud))
            return RxResult(
                detected=True,
                header_ok=False,
                payload_ok=False,
                header=None,
                payload=b"",
                sync=sync,
                tracking=trk_hdr,
                total_cfo_hz=cfo_so_far,
                sro_ppm=trk_hdr.sro_ppm,
                est_snr_db=est_snr_hdr,
                evm_db=0.0,
                blanked_fraction=blanked_frac,
                eq_symbols=np.zeros(0, dtype=np.complex128),
                ch_freqs_hz=ch_f,
                ch_H_mean=np.fft.fftshift(np.mean(H_hdr, axis=0)),
                rx_spectrum=rx_spec,
            )

        # Header-Only Micro-Beacon (n_payload_blocks == 0): header carries full 48-bit beacon payload!
        if hdr.is_beacon or hdr.n_payload_blocks == 0:
            ch_f = np.fft.fftshift(np.fft.fftfreq(n_block, d=1.0 / baud))
            return RxResult(
                detected=True,
                header_ok=True,
                payload_ok=True,
                header=hdr,
                payload=b"",
                sync=sync,
                tracking=trk_hdr,
                total_cfo_hz=cfo_so_far,
                sro_ppm=trk_hdr.sro_ppm,
                est_snr_db=est_snr_hdr,
                evm_db=evm_hdr,
                blanked_fraction=blanked_frac,
                eq_symbols=eq_hdr,
                ch_freqs_hz=ch_f,
                ch_H_mean=np.fft.fftshift(np.mean(H_hdr, axis=0)),
                rx_spectrum=rx_spec,
            )

        # RV1/RV2 carry only incremental parity: the RV0-only bench decoder cannot decode them alone
        # (and would index past the LLR buffer); HARQPhyModem soft-combines them instead.
        if hdr.rv in (1, 2):
            ch_f = np.fft.fftshift(np.fft.fftfreq(n_block, d=1.0 / baud))
            return RxResult(
                detected=True,
                header_ok=True,
                payload_ok=False,
                header=hdr,
                payload=b"",
                sync=sync,
                tracking=trk_hdr,
                total_cfo_hz=cfo_so_far,
                sro_ppm=trk_hdr.sro_ppm,
                est_snr_db=est_snr_hdr,
                evm_db=evm_hdr,
                blanked_fraction=blanked_frac,
                eq_symbols=eq_hdr,
                ch_freqs_hz=ch_f,
                ch_H_mean=np.fft.fftshift(np.mean(H_hdr, axis=0)),
                rx_spectrum=rx_spec,
            )

        # 6. Now that we know the exact active burst length, apply kurtosis-gated QRN blanking
        # strictly across the active burst samples (zero silence dilution!) and run full-burst CFO/SRO tracking.
        pay_n_data = payload_n_data_for_gear(hdr.gear_id, n_data) if narrow else n_data
        pay_n_block = pay_n_data + n_uw
        split_geom = pay_n_data != n_data
        n_total_blocks = hdr_blk + hdr.n_payload_blocks
        burst_syms = hdr_blk * n_block + hdr.n_payload_blocks * pay_n_block
        burst_lo = max(0, int(math.floor(hdr_start_bb)) - 4 * sps)
        burst_hi = min(len(sig), int(math.ceil(hdr_start_bb + (n_uw + burst_syms + 4) * sps)))
        sig_clean = sig.copy()
        if burst_hi > burst_lo + 64:
            sig_clean[burst_lo:burst_hi], blanked_frac = apply_qrn_blanker(sig[burst_lo:burst_hi], blk_cfg)
        bb_c2 = sig_clean * np.exp(-2j * np.pi * cfo_so_far * t_all)
        mf_full_pre = _fast_matched_filter_bb(bb_c2, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM)
        if split_geom:
            trk_origin_guess = hdr_start_bb + float(hdr_blk * n_block * sps)
            trk_pay_origin = refine_earliest_path_from_uws(
                mf_full_pre, trk_origin_guess, hdr.n_payload_blocks, pay_n_data, n_uw, sps, l_pre, l_post, self.ZC_ROOT
            )
            pay_origin = trk_pay_origin - float(hdr_blk * n_block * sps)
            trk_n_blocks = hdr.n_payload_blocks
            trk_n_data = pay_n_data
        else:
            pay_origin = refine_earliest_path_from_uws(
                mf_full_pre, hdr_start_bb, n_total_blocks, n_data, n_uw, sps, l_pre, l_post, self.ZC_ROOT
            )
            trk_pay_origin = pay_origin
            trk_n_blocks = n_total_blocks
            trk_n_data = n_data

        trk_full = track_fine_cfo_and_sro_from_uws(
            rx_bb_derot=bb_c2,
            payload_start_sample=trk_pay_origin,
            n_total_blocks=trk_n_blocks,
            n_data=trk_n_data,
            n_uw=n_uw,
            baud=baud,
            alpha=alpha,
            fs_hz=self.sim_cfg.fs_hz,
            zc_root=self.ZC_ROOT,
        )
        full_fine_cfo = trk_full.fine_cfo_hz if (trk_full.uw_coherence >= 0.70 or abs(trk_full.fine_cfo_hz) < 1.0) else 0.0
        total_cfo = cfo_so_far + full_fine_cfo
        sro_ppm = trk_full.sro_ppm

        # Re-derotate full capture with exact total CFO
        bb_final = sig_clean * np.exp(-2j * np.pi * total_cfo * t_all)
        # Compensate soundcard SRO only when total burst timing drift exceeds ~0.04 symbols
        # and channel coherence is high enough that peak shifts reflect true clock SRO (not multipath fading)
        est_drift_syms = abs(sro_ppm) * 1e-6 * float(burst_syms)
        sro_pre_params: tuple[float, float] | None = None
        if est_drift_syms > 0.04 and abs(sro_ppm) > 2.0 and trk_full.uw_coherence >= 0.65:
            # Slice starting slightly before payload_start_sample_bb so fractional anchor stays exact
            pre_pad = min(int(math.floor(pay_origin)), 256)
            anchor = int(math.floor(pay_origin)) - pre_pad
            sub = bb_final[anchor:]
            rate_ratio = 1.0 + sro_ppm * 1e-6  # Undo fast RX clock by sampling at k*(1+sro)
            sub_corr = resample_fractional_sro(sub, rate_ratio=rate_ratio)
            # Local offset of payload_start inside sub_corr:
            local_start = (pay_origin - anchor) / rate_ratio
            local_trk_start = local_start + (float(hdr_blk * n_block * sps) if split_geom else 0.0)
            # Re-measure residual fine CFO after SRO correction (tiny <0.1 Hz)
            trk_post = track_fine_cfo_and_sro_from_uws(
                rx_bb_derot=sub_corr,
                payload_start_sample=local_trk_start,
                n_total_blocks=trk_n_blocks,
                n_data=trk_n_data,
                n_uw=n_uw,
                baud=baud,
                alpha=alpha,
                fs_hz=self.sim_cfg.fs_hz,
                zc_root=self.ZC_ROOT,
            )
            total_cfo += trk_post.fine_cfo_hz
            t_sub = np.arange(len(sub_corr), dtype=np.float64) / self.sim_cfg.fs_hz
            sub_corr = sub_corr * np.exp(-2j * np.pi * trk_post.fine_cfo_hz * t_sub)
            mf_final = _fast_matched_filter_bb(sub_corr, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM)
            start_final = local_start
            sro_pre_params = (rate_ratio, float(trk_post.fine_cfo_hz))
        else:
            mf_final = _fast_matched_filter_bb(bb_final, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM)
            start_final = pay_origin

        # 7. Extract full burst symbol stream (header + payload UWs) so blind UW-only mains-hum
        # cancellation uses all available UWs, then slice payload blocks starting at hdr_blk * n_block.
        gear = self.gears[hdr.gear_id]
        ldpc_pay = get_ldpc_code(gear.code_rate)
        n_cw_pay = max(1, int(math.ceil(((hdr.payload_len + 4) * 8) / float(ldpc_pay.k_bits))))
        total_coded_bits = n_cw_pay * ldpc_pay.n_bits

        n_all_syms = n_uw + burst_syms
        all_rx_syms_raw = _sample_symbols_fractional(mf_final, start_final, n_all_syms, sps)
        all_rx_syms_notched, n_notches = self._suppress_narrowband_qrm(all_rx_syms_raw, narrow_mode=narrow)
        notch_omegas: list[float] = list(getattr(self, "_last_notch_omegas", [])) if n_notches > 0 else []
        if split_geom:
            pay_rx_syms, hum_freq_hz, hum_gain_db = self._cancel_uw_mains_hum(
                rx_syms=all_rx_syms_notched[hdr_blk * n_block :],
                n_blocks=hdr.n_payload_blocks,
                n_data=pay_n_data,
                n_uw=n_uw,
                l_pre=l_pre,
                l_post=l_post,
                baud=baud,
            )
        else:
            all_rx_syms, hum_freq_hz, hum_gain_db = self._cancel_uw_mains_hum(
                rx_syms=all_rx_syms_notched,
                n_blocks=n_total_blocks,
                n_data=n_data,
                n_uw=n_uw,
                l_pre=l_pre,
                l_post=l_post,
                baud=baud,
            )
            pay_rx_syms = all_rx_syms[hdr_blk * n_block :]

        pay_info_bits, eq_syms, H_pay, _, est_snr_db, evm_db = self._equalize_and_decode_blocks(
            rx_syms=pay_rx_syms,
            n_blocks=hdr.n_payload_blocks,
            n_data=pay_n_data,
            n_uw=n_uw,
            l_pre=l_pre,
            l_post=l_post,
            const_name=gear.modulation,
            code_rate=gear.code_rate,
            n_cw=n_cw_pay,
            interleaver_tag=1,
            turbo_passes=turbo_passes,
            llr_clip=blk_cfg.llr_clip,
        )

        raw_pay_bytes = bits_to_bytes(pay_info_bits)
        payload, pay_ok = unpack_payload_with_crc32(raw_pay_bytes, hdr.payload_len)

        # If the CW notcher fired and decode failed, retry the un-notched stream (low-entropy payload guard,
        # matching Rust ohf-phy and HARQPhyModem).
        if n_notches > 0 and not pay_ok:
            if split_geom:
                pay_raw_h, hum_f_raw, hum_g_raw = self._cancel_uw_mains_hum(
                    rx_syms=all_rx_syms_raw[hdr_blk * n_block :],
                    n_blocks=hdr.n_payload_blocks,
                    n_data=pay_n_data,
                    n_uw=n_uw,
                    l_pre=l_pre,
                    l_post=l_post,
                    baud=baud,
                )
                all_raw_h = all_rx_syms_raw
            else:
                all_raw_h, hum_f_raw, hum_g_raw = self._cancel_uw_mains_hum(
                    rx_syms=all_rx_syms_raw,
                    n_blocks=n_total_blocks,
                    n_data=n_data,
                    n_uw=n_uw,
                    l_pre=l_pre,
                    l_post=l_post,
                    baud=baud,
                )
                pay_raw_h = all_raw_h[hdr_blk * n_block :]
            raw_bits, raw_eq, raw_hb, _, raw_snr, raw_evm = self._equalize_and_decode_blocks(
                rx_syms=pay_raw_h,
                n_blocks=hdr.n_payload_blocks,
                n_data=pay_n_data,
                n_uw=n_uw,
                l_pre=l_pre,
                l_post=l_post,
                const_name=gear.modulation,
                code_rate=gear.code_rate,
                n_cw=n_cw_pay,
                interleaver_tag=1,
                turbo_passes=turbo_passes,
                llr_clip=blk_cfg.llr_clip,
            )
            raw_cand_pay, raw_cand_ok = unpack_payload_with_crc32(bits_to_bytes(raw_bits), hdr.payload_len)
            if raw_cand_ok:
                payload, pay_ok = raw_cand_pay, True
                eq_syms, H_pay, est_snr_db, evm_db = raw_eq, raw_hb, raw_snr, raw_evm
                pay_rx_syms = pay_raw_h
                all_rx_syms = all_raw_h
                hum_freq_hz, hum_gain_db = hum_f_raw, hum_g_raw
                notch_omegas = []

        # 25-tap preamble-aided wide CIR fallback (`PRE25+g_k`), matching HARQPhyModem / Rust ohf-phy.
        if not narrow and (not pay_ok or (evm_db + est_snr_db) > 2.5):
            if notch_omegas:
                _, dop_coh = self.measure_uw_channel_metrics(
                    all_rx_syms, n_total_blocks, n_data, n_uw, l_pre, l_post, baud
                )
                eff_coh = max(trk_full.uw_coherence, dop_coh)
            else:
                eff_coh = trk_full.uw_coherence
            if eff_coh >= 0.96:
                pre_len = len(get_preamble_symbols(False))
                pre_span_i = pre_len * sps
                pre_span = float(pre_span_i)
                pre_syms: np.ndarray | None = None
                if start_final >= pre_span:
                    pre_syms = _sample_symbols_fractional(mf_final, start_final - pre_span, pre_len, sps)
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
                                pre_bb, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM
                            )
                            pre_syms = _sample_symbols_fractional(mf_pre, local_pay - pre_span, pre_len, sps)
                if pre_syms is not None and notch_omegas:
                    pre_syms = self._apply_narrowband_notches(pre_syms, notch_omegas)
                if pre_syms is not None:
                    cir_pre = self.estimate_preamble_wide_cir(
                        pre_syms, pay_rx_syms, hdr.n_payload_blocks, n_data, n_uw, l_pre, l_post
                    )
                    if cir_pre is not None:
                        alt_bits, alt_eq, alt_hb, _, alt_snr, alt_evm = self._equalize_and_decode_blocks(
                            rx_syms=pay_rx_syms,
                            n_blocks=hdr.n_payload_blocks,
                            n_data=n_data,
                            n_uw=n_uw,
                            l_pre=l_pre,
                            l_post=l_post,
                            const_name=gear.modulation,
                            code_rate=gear.code_rate,
                            n_cw=n_cw_pay,
                            interleaver_tag=1,
                            turbo_passes=turbo_passes,
                            llr_clip=blk_cfg.llr_clip,
                            cir=cir_pre,
                        )
                        alt_pay, alt_ok = unpack_payload_with_crc32(bits_to_bytes(alt_bits), hdr.payload_len)
                        h_prof_uw = summarize_h_profile_db(H_pay)
                        has_both_edges = len(h_prof_uw) >= 4 and (-h_prof_uw[0] >= 3.0) and (-h_prof_uw[-1] >= 3.0)
                        if (alt_ok and not pay_ok) or (
                            alt_ok and pay_ok and has_both_edges and eff_coh >= 0.985 and alt_evm < evm_db - 1.5
                        ):
                            eq_syms, H_pay, est_snr_db, evm_db = alt_eq, alt_hb, alt_snr, alt_evm
                            payload, pay_ok = alt_pay, True

        ch_freqs = np.fft.fftshift(np.fft.fftfreq(pay_n_block, d=1.0 / baud))
        ch_H_mean = np.fft.fftshift(np.mean(H_pay, axis=0))

        return RxResult(
            detected=True,
            header_ok=True,
            payload_ok=pay_ok,
            header=hdr,
            payload=payload,
            sync=sync,
            tracking=trk_full,
            total_cfo_hz=total_cfo,
            sro_ppm=sro_ppm,
            est_snr_db=est_snr_db,
            evm_db=evm_db,
            blanked_fraction=blanked_frac,
            eq_symbols=eq_syms,
            ch_freqs_hz=ch_freqs,
            ch_H_mean=ch_H_mean,
            rx_spectrum=rx_spec,
            hum_freq_hz=hum_freq_hz,
            hum_gain_db=hum_gain_db,
        )

    def decode_usb_audio(
        self,
        audio: np.ndarray,
        fs_audio: float = AUDIO_FS_HZ,
        carrier_hz: float = USB_CARRIER_HZ,
        mode: str = "auto",
        max_cfo_hz: float = 250.0,
        blanker: BlankerConfig | None = None,
        turbo_passes: int = 3,
    ) -> RxResult:
        """Downconvert real USB-DATA audio (any fs_audio >= 8 kHz) -> 19.2 kHz baseband and blindly decode."""
        bb = usb_audio_to_baseband(audio, fs_audio=fs_audio, fs_bb=BASEBAND_FS_HZ, carrier_hz=carrier_hz)
        return self.decode_baseband(bb, mode=mode, max_cfo_hz=max_cfo_hz, blanker=blanker, turbo_passes=turbo_passes)
