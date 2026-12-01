"""2x2 Dual-Polarization HF MIMO UW-SC-FDE (Tier 2 Direct-Sampling SDR extension).

Exploits ionospheric O-mode / X-mode polarization separation inside the exact same 2.8 kHz
Part 97 bandwidth and total 100 W station PEP ceiling (50 W PEP per TX polarization):
  - Two independent 2,400 baud RRC (alpha=0.15) streams with orthogonal cyclically shifted
    40-symbol Zadoff-Chu Unique Words (88 data + 40 UW = 128-pt radix-2 FFT block)
  - Joint 2-stream blind LMMSE CIR estimation from the 28 ISI-free UW samples per RX antenna
  - Kronecker-correlated 2x2 ITU-R F.1487 Watterson channel (default polarization correlation rho=0.25)
  - Vectorized 2x2 Frequency-Domain MMSE + Iterative Soft-IC Turbo-FDE + N=576 QC-LDPC
"""

from __future__ import annotations

from dataclasses import replace
from functools import lru_cache
import math
import numpy as np

from ..blanker import apply_qrn_blanker
from ..channels import apply_watterson_channel, generate_noise, pep_noise_variance_per_sample
from ..config import BlankerConfig, ChannelConfig, GearSpec, PAConfig, QRNConfig, SimConfig
from ..constellations import demap_hard, demap_llr, get_constellation, map_bits, soft_symbols_from_llrs
from ..fec import get_ldpc_code
from ..filters import rrc_matched_downsample, rrc_upsample_filter
from ..pa import PACalibration, rapp_sspa
from .base import BurstMetrics, WaveformBase
from .uw_sc_fde import zadoff_chu_sequence


@lru_cache(maxsize=8)
def _mimo_uw_pair(uw_len: int = 40, root: int = 7) -> tuple[np.ndarray, np.ndarray]:
    """Return orthogonal cyclically shifted Zadoff-Chu UW pair (u0, u1)."""
    u0 = zadoff_chu_sequence(uw_len, root=root)
    u1 = np.roll(u0, uw_len // 2)
    return u0, u1


@lru_cache(maxsize=8)
def _mimo_joint_toeplitz(uw_len: int, l_pre: int, l_post: int, root: int = 7) -> tuple[np.ndarray, int]:
    """Build joint 2-stream ISI-free Toeplitz matrix [U0 | U1] of shape (n_obs, 2*n_taps)."""
    u0, u1 = _mimo_uw_pair(uw_len, root=root)
    lags = np.arange(-l_pre, l_post + 1, dtype=np.int32)
    n_start = l_post
    n_end = uw_len - l_pre
    n_obs = n_end - n_start
    n_taps = len(lags)
    assert n_obs >= 2 * n_taps, f"Need >= {2*n_taps} ISI-free samples, got {n_obs}"

    U0 = np.empty((n_obs, n_taps), dtype=np.complex128)
    U1 = np.empty((n_obs, n_taps), dtype=np.complex128)
    for row, n in enumerate(range(n_start, n_end)):
        for col, lag in enumerate(lags):
            U0[row, col] = u0[n - lag]
            U1[row, col] = u1[n - lag]
    return np.concatenate([U0, U1], axis=1), n_start


def _inv_2x2_batch(A: np.ndarray) -> np.ndarray:
    """Vectorized closed-form inverse of (..., 2, 2) complex Hermitian/general matrices."""
    a = A[..., 0, 0]
    b = A[..., 0, 1]
    c = A[..., 1, 0]
    d = A[..., 1, 1]
    det = a * d - b * c
    # Protect against numerical singularity
    det = np.where(np.abs(det) < 1e-12, 1e-12 + 0j, det)
    inv_det = 1.0 / det
    out = np.empty_like(A)
    out[..., 0, 0] = d * inv_det
    out[..., 0, 1] = -b * inv_det
    out[..., 1, 0] = -c * inv_det
    out[..., 1, 1] = a * inv_det
    return out


class MIMOUWSCFDEWaveform(WaveformBase):
    """2x2 Dual-Polarization HF MIMO UW-SC-FDE (Tier 2 SDR, 50 W + 50 W = 100 W total PEP)."""

    name = "2x2 Dual-Pol MIMO UW-SC-FDE"
    short_name = "2x2-MIMO"

    BAUD = 2400.0
    ALPHA = 0.15
    RRC_SPAN_SYM = 24
    N_DATA = 88
    N_UW = 40
    N_BLOCK = 128  # 53.33 ms/block, 28 ISI-free UW samples for 2x12 joint CIR taps
    BLOCKS_PER_BURST = 6  # 6 blocks = 320 ms, 1056 data symbols across 2 streams
    L_PRE = 1
    L_POST = 10  # 12 taps/stream covering up to 4.17 ms (> 4 ms NVIS)
    ZC_ROOT = 7

    def __init__(self, sim_cfg: SimConfig, pol_corr: float = 0.25) -> None:
        super().__init__(sim_cfg)
        self.pol_corr = float(pol_corr)

    def default_gears(self) -> list[GearSpec]:
        return [
            GearSpec("G1", "2x2 MIMO pi/2-BPSK R1/3", "pi2_bpsk", 1.0 / 3.0, narrow_mode=False),
            GearSpec("G2", "2x2 MIMO QPSK R1/2", "qpsk", 1.0 / 2.0, narrow_mode=False),
            GearSpec("G3", "2x2 MIMO 8-PSK R2/3", "8psk", 2.0 / 3.0, narrow_mode=False),
            GearSpec("G4", "2x2 MIMO 16-APSK R3/4", "16apsk", 3.0 / 4.0, narrow_mode=False),
            GearSpec("G5", "2x2 MIMO 32-APSK R3/4", "32apsk", 3.0 / 4.0, narrow_mode=False),
            GearSpec("G6", "2x2 MIMO 64-APSK R5/6", "64apsk", 5.0 / 6.0, narrow_mode=False),
            GearSpec("G7", "2x2 MIMO 128-APSK R5/6", "128apsk", 5.0 / 6.0, narrow_mode=False),
        ]

    def _sps(self) -> int:
        sps = int(round(self.sim_cfg.fs_hz / self.BAUD))
        assert abs(sps * self.BAUD - self.sim_cfg.fs_hz) < 1e-6
        return sps

    def steady_state_info_bps(self, gear: GearSpec) -> float:
        const = get_constellation(gear.modulation)
        ldpc = get_ldpc_code(gear.code_rate)
        # 2 spatial streams * 88/128 * 2400 baud = 3300 data sym/s inside 2.76 kHz
        return 2.0 * self.BAUD * (self.N_DATA / self.N_BLOCK) * const.bits_per_symbol * ldpc.rate

    def _frame_stream(self, data_syms: np.ndarray, uw: np.ndarray) -> np.ndarray:
        n_blocks = len(data_syms) // self.N_DATA
        blocks = data_syms.reshape(n_blocks, self.N_DATA)
        uw_rep = np.broadcast_to(uw[None, :], (n_blocks, self.N_UW))
        body = np.concatenate([blocks, uw_rep], axis=1).reshape(-1)
        return np.concatenate([uw, body])

    def generate_calibration_waveform(self, gear: GearSpec, rng: np.random.Generator) -> np.ndarray:
        """Single-chain unit-RMS waveform for Rapp PA backoff calibration (identical statistics on both chains)."""
        const = get_constellation(gear.modulation)
        sps = self._sps()
        u0, _ = _mimo_uw_pair(self.N_UW, root=self.ZC_ROOT)
        n_blocks = 76  # ~78k samples
        bits = rng.integers(0, 2, size=n_blocks * self.N_DATA * const.bits_per_symbol, dtype=np.uint8)
        syms = map_bits(bits, const)
        stream = self._frame_stream(syms, u0)
        tx = rrc_upsample_filter(stream, sps=sps, alpha=self.ALPHA, span_symbols=self.RRC_SPAN_SYM)
        trim = self.RRC_SPAN_SYM * sps
        steady = tx[trim:-trim]
        steady /= np.sqrt(float(np.mean(steady.real ** 2 + steady.imag ** 2)))
        return steady

    def _apply_2x2_watterson(
        self,
        tx0: np.ndarray,
        tx1: np.ndarray,
        channel: ChannelConfig,
        rng: np.random.Generator,
    ) -> tuple[np.ndarray, np.ndarray]:
        """Apply Kronecker-correlated 2x2 dual-pol ITU-R F.1487 Watterson channel.

        Each of the 4 entries h_{ij} has unit average path gain; Kronecker correlation rho
        models partial O/X-mode cross-polarization coupling.
        """
        if not channel.fading:
            # Clean static orthogonal 2x2 AWGN dual-pol (ideal O/X separation: identity matrix)
            return tx0.copy(), tx1.copy()

        # Symmetric square root C of [[1, rho], [rho, 1]]
        rho = self.pol_corr
        c_a = 0.5 * (math.sqrt(1.0 + rho) + math.sqrt(1.0 - rho))
        c_b = 0.5 * (math.sqrt(1.0 + rho) - math.sqrt(1.0 - rho))

        # Apply TX polarization mixing C^H to (tx0, tx1)
        s0 = c_a * tx0 + c_b * tx1
        s1 = c_b * tx0 + c_a * tx1

        # 4 independent unit-power Watterson sub-channels
        y00 = apply_watterson_channel(s0, self.sim_cfg.fs_hz, channel, rng).y
        y01 = apply_watterson_channel(s1, self.sim_cfg.fs_hz, channel, rng).y
        y10 = apply_watterson_channel(s0, self.sim_cfg.fs_hz, channel, rng).y
        y11 = apply_watterson_channel(s1, self.sim_cfg.fs_hz, channel, rng).y

        # Combine at RX with 1/sqrt(2) per subchannel? Wait: each TX chain already has 50 W PEP
        # (a_sat / sqrt(2)), so unit-gain per subchannel gives E[|y_i|^2] = 0.5*1 + 0.5*1 = 1.0 * P_avg_100W
        # per RX antenna (matching real 2-antenna orthogonal aperture).
        r0_iid = y00 + y01
        r1_iid = y10 + y11

        # Apply RX polarization correlation mixing C
        rx0 = c_a * r0_iid + c_b * r1_iid
        rx1 = c_b * r0_iid + c_a * r1_iid
        return rx0, rx1

    def _estimate_2x2_cir_from_uws(
        self,
        rx_syms: np.ndarray,  # (2, n_tx_syms)
        n_blocks: int,
        noise_var_sym: float,
        chain_tx_pwr: float,
    ) -> np.ndarray:
        """Joint 2-stream blind LMMSE CIR estimation per block -> H_blocks of shape (n_blocks, N_BLOCK, 2, 2)."""
        U_joint, n_start = _mimo_joint_toeplitz(self.N_UW, self.L_PRE, self.L_POST, root=self.ZC_ROOT)
        n_obs, two_l = U_joint.shape
        n_taps = two_l // 2
        tap_prior = max(chain_tx_pwr / float(n_taps), 1e-6)
        reg = float(np.clip(noise_var_sym / tap_prior, 1e-6, 4.0))
        Uh = U_joint.conj().T
        pinv = np.linalg.solve(Uh @ U_joint + reg * np.eye(two_l, dtype=np.complex128), Uh)

        # Estimate [h_{i,0}, h_{i,1}] at each of the (n_blocks + 1) UW positions for both RX antennas
        h_uws = np.empty((2, n_blocks + 1, 2, n_taps), dtype=np.complex128)
        for rx_i in range(2):
            for k in range(n_blocks + 1):
                off = k * self.N_BLOCK
                y_obs = rx_syms[rx_i, off + n_start : off + n_start + n_obs]
                h_cat = pinv @ y_obs
                h_uws[rx_i, k, 0] = h_cat[:n_taps]
                h_uws[rx_i, k, 1] = h_cat[n_taps:]

        H_blocks = np.empty((n_blocks, self.N_BLOCK, 2, 2), dtype=np.complex128)
        lags = np.arange(-self.L_PRE, self.L_POST + 1, dtype=np.int32)
        for k in range(n_blocks):
            for rx_i in range(2):
                for tx_j in range(2):
                    h_mid = 0.5 * (h_uws[rx_i, k, tx_j] + h_uws[rx_i, k + 1, tx_j])
                    h_circ = np.zeros(self.N_BLOCK, dtype=np.complex128)
                    for idx_tap, lag in enumerate(lags):
                        h_circ[lag % self.N_BLOCK] = h_mid[idx_tap]
                    H_blocks[k, :, rx_i, tx_j] = np.fft.fft(h_circ)

        return H_blocks

    def simulate_burst(
        self,
        gear: GearSpec,
        pa: PAConfig,
        pa_cal: PACalibration,
        channel: ChannelConfig,
        qrn: QRNConfig,
        blanker: BlankerConfig,
        snr_pep_db: float,
        rng: np.random.Generator,
        turbo_passes: int | None = None,
    ) -> BurstMetrics:
        sps = self._sps()
        const = get_constellation(gear.modulation)
        ldpc = get_ldpc_code(gear.code_rate)
        n_blocks = self.BLOCKS_PER_BURST
        n_passes = self.sim_cfg.turbo_passes if turbo_passes is None else turbo_passes
        m = const.bits_per_symbol

        total_syms = 2 * n_blocks * self.N_DATA  # 1056 data symbols across 2 streams
        total_bit_slots = total_syms * m
        n_cw = total_bit_slots // ldpc.n_bits
        total_coded_bits = n_cw * ldpc.n_bits
        pad_bits = total_bit_slots - total_coded_bits

        # 1. Info bits -> QC-LDPC encode -> interleave across both spatial streams & all 6 blocks
        info_bits = rng.integers(0, 2, size=(n_cw, ldpc.k_bits), dtype=np.uint8)
        coded_cw = ldpc.encode(info_bits)
        flat_coded = coded_cw.reshape(-1)
        interleaver = rng.permutation(total_coded_bits)
        inv_interleaver = np.empty_like(interleaver)
        inv_interleaver[interleaver] = np.arange(total_coded_bits)
        tx_interleaved = flat_coded[interleaver]

        if pad_bits > 0:
            tx_all_bits = np.concatenate([tx_interleaved, rng.integers(0, 2, size=pad_bits, dtype=np.uint8)])
        else:
            tx_all_bits = tx_interleaved

        all_syms = map_bits(tx_all_bits, const).reshape(2, n_blocks * self.N_DATA)
        u0, u1 = _mimo_uw_pair(self.N_UW, root=self.ZC_ROOT)
        stream0 = self._frame_stream(all_syms[0], u0)
        stream1 = self._frame_stream(all_syms[1], u1)
        n_tx_syms = len(stream0)

        # 2. RRC pulse shaping & 50 W + 50 W (= 100 W total station PEP) calibrated Rapp SSPAs
        tx0_bb = rrc_upsample_filter(stream0, sps=sps, alpha=self.ALPHA, span_symbols=self.RRC_SPAN_SYM)
        tx1_bb = rrc_upsample_filter(stream1, sps=sps, alpha=self.ALPHA, span_symbols=self.RRC_SPAN_SYM)
        pa_half = replace(pa, rated_pep_w=pa.rated_pep_w * 0.5, a_sat=pa.a_sat / math.sqrt(2.0))
        tx0_pa = rapp_sspa(tx0_bb, pa_half, pa_cal.ibo_db)
        tx1_pa = rapp_sspa(tx1_bb, pa_half, pa_cal.ibo_db)

        # 3. 2x2 Dual-Pol Watterson fading channel
        ch_rx0, ch_rx1 = self._apply_2x2_watterson(tx0_pa, tx1_pa, channel, rng)

        # 4. Independent PEP-referenced thermal + QRN noise on each RX polarization branch
        sigma2_samp = pep_noise_variance_per_sample(
            snr_pep_db=snr_pep_db,
            fs_hz=self.sim_cfg.fs_hz,
            ref_noise_bw_hz=self.sim_cfg.ref_noise_bw_hz,
            a_sat=pa.a_sat,
        )
        n0, floor0 = generate_noise(len(ch_rx0), sigma2_samp, qrn, rng)
        n1, floor1 = generate_noise(len(ch_rx1), sigma2_samp, qrn, rng)
        rx0_rf = ch_rx0 + n0
        rx1_rf = ch_rx1 + n1

        blanked_frac = 0.0
        if blanker.enabled and blanker.stage == "pre_filter":
            rx0_rf, bf0 = apply_qrn_blanker(rx0_rf, blanker)
            rx1_rf, bf1 = apply_qrn_blanker(rx1_rf, blanker)
            blanked_frac = 0.5 * (bf0 + bf1)

        # 5. Matched RRC filter & downsample on both RX antennas
        rx0_syms = rrc_matched_downsample(rx0_rf, n_tx_syms, sps=sps, alpha=self.ALPHA, span_symbols=self.RRC_SPAN_SYM)
        rx1_syms = rrc_matched_downsample(rx1_rf, n_tx_syms, sps=sps, alpha=self.ALPHA, span_symbols=self.RRC_SPAN_SYM)
        if blanker.enabled and blanker.stage == "post_filter":
            rx0_syms, bf0 = apply_qrn_blanker(rx0_syms, blanker)
            rx1_syms, bf1 = apply_qrn_blanker(rx1_syms, blanker)
            blanked_frac = 0.5 * (bf0 + bf1)

        rx_syms = np.stack([rx0_syms, rx1_syms], axis=0)

        if qrn.enabled and blanker.enabled and blanker.stage == "pre_filter" and blanked_frac > 0.0:
            eff_noise_var_sym = floor0 / float(sps)
        else:
            eff_noise_var_sym = sigma2_samp / float(sps)

        # Per-TX-chain average radiated power (normalized to 100 W = 1.0 -> 0.5 * 10^(-OBO/10))
        chain_tx_pwr = 0.5 * (10.0 ** (-pa_cal.obo_db / 10.0))
        pa_dist_var = 2.0 * chain_tx_pwr * (10.0 ** (pa_cal.pa_evm_db / 10.0))
        eq_noise_var = eff_noise_var_sym + pa_dist_var

        # 6. Joint 2x2 blind CIR estimation from orthogonal ZC UWs
        H_blocks = self._estimate_2x2_cir_from_uws(
            rx_syms=rx_syms,
            n_blocks=n_blocks,
            noise_var_sym=eff_noise_var_sym,
            chain_tx_pwr=chain_tx_pwr,
        )  # (n_blocks, N_BLOCK, 2, 2)

        # Extract received blocks Y: shape (n_blocks, N_BLOCK, 2)
        rx_blk0 = rx0_syms[self.N_UW : self.N_UW + n_blocks * self.N_BLOCK].reshape(n_blocks, self.N_BLOCK)
        rx_blk1 = rx1_syms[self.N_UW : self.N_UW + n_blocks * self.N_BLOCK].reshape(n_blocks, self.N_BLOCK)
        Y_blocks = np.stack([np.fft.fft(rx_blk0, axis=1), np.fft.fft(rx_blk1, axis=1)], axis=-1)  # (B, N, 2)

        # 7. Vectorized 2x2 MMSE / Iterative Soft-IC Turbo-FDE
        soft_mean = np.zeros((2, n_blocks, self.N_BLOCK), dtype=np.complex128)
        soft_mean[0, :, self.N_DATA :] = u0[None, :]
        soft_mean[1, :, self.N_DATA :] = u1[None, :]
        soft_var = np.ones((2, n_blocks, self.N_BLOCK), dtype=np.float64)
        soft_var[:, :, self.N_DATA :] = 0.0

        eye2 = np.eye(2, dtype=np.complex128)[None, None, :, :]
        H_H = np.swapaxes(np.conj(H_blocks), -1, -2)  # (B, N, 2, 2)

        pass0_unc_errs = 0
        final_unc_errs = 0
        info_hat = np.zeros_like(info_bits)

        for p_idx in range(max(1, n_passes)):
            if p_idx == 0:
                # 2x2 Linear MMSE-FDE: W = (H^H H + eq_noise_var * I)^-1 H^H
                G = H_H @ H_blocks + eq_noise_var * eye2
                W = _inv_2x2_batch(G) @ H_H  # (B, N, 2, 2)
                WH = W @ H_blocks  # (B, N, 2, 2)
                alpha0 = np.maximum(np.mean(np.real(WH[:, :, 0, 0]), axis=1, keepdims=True), 1e-6)
                alpha1 = np.maximum(np.mean(np.real(WH[:, :, 1, 1]), axis=1, keepdims=True), 1e-6)
                X_f = np.einsum("bnij,bnj->bni", W, Y_blocks)  # (B, N, 2)
                x0_hat = np.fft.ifft(X_f[:, :, 0], axis=1) / alpha0
                x1_hat = np.fft.ifft(X_f[:, :, 1], axis=1) / alpha1
                pv0 = np.maximum((1.0 - alpha0) / alpha0, 1e-6)
                pv1 = np.maximum((1.0 - alpha1) / alpha1, 1e-6)
            else:
                v0 = np.maximum(np.mean(soft_var[0], axis=1), 1e-4)  # (B,)
                v1 = np.maximum(np.mean(soft_var[1], axis=1), 1e-4)  # (B,)
                # G = H diag(v0, v1) H^H + eq_noise_var * I
                H_scaled = np.empty_like(H_blocks)
                H_scaled[:, :, :, 0] = H_blocks[:, :, :, 0] * v0[:, None, None]
                H_scaled[:, :, :, 1] = H_blocks[:, :, :, 1] * v1[:, None, None]
                G = H_scaled @ H_H + eq_noise_var * eye2
                W_ic = H_H @ _inv_2x2_batch(G)  # (B, N, 2, 2)
                WH = W_ic @ H_blocks
                b0 = np.maximum(np.mean(np.real(WH[:, :, 0, 0]), axis=1, keepdims=True), 1e-6)
                b1 = np.maximum(np.mean(np.real(WH[:, :, 1, 1]), axis=1, keepdims=True), 1e-6)

                S_bar = np.stack(
                    [np.fft.fft(soft_mean[0], axis=1), np.fft.fft(soft_mean[1], axis=1)], axis=-1
                )  # (B, N, 2)
                resid = Y_blocks - np.einsum("bnij,bnj->bni", H_blocks, S_bar)
                dX_f = np.einsum("bnij,bnj->bni", W_ic, resid)
                x0_hat = (np.fft.ifft(dX_f[:, :, 0], axis=1) / b0) + soft_mean[0]
                x1_hat = (np.fft.ifft(dX_f[:, :, 1], axis=1) / b1) + soft_mean[1]
                pv0 = np.maximum((1.0 / b0) - v0[:, None], 1e-5)
                pv1 = np.maximum((1.0 / b1) - v1[:, None], 1e-5)

            eq_syms = np.concatenate(
                [x0_hat[:, : self.N_DATA].reshape(-1), x1_hat[:, : self.N_DATA].reshape(-1)]
            )
            eq_vars = np.concatenate(
                [
                    np.broadcast_to(pv0, (n_blocks, self.N_DATA)).reshape(-1),
                    np.broadcast_to(pv1, (n_blocks, self.N_DATA)).reshape(-1),
                ]
            )

            hard_bits = demap_hard(eq_syms, const)[:total_coded_bits]
            unc_err = int(np.sum(hard_bits != tx_interleaved))
            if p_idx == 0:
                pass0_unc_errs = unc_err
            final_unc_errs = unc_err

            llrs_all = demap_llr(
                eq_syms,
                noise_var=eq_vars,
                const=const,
                method="max_log",
                llr_clip=blanker.llr_clip,
            )
            llrs_cw = llrs_all[:total_coded_bits][inv_interleaver].reshape(n_cw, ldpc.n_bits)
            info_hat, _, ext_cw, converged = ldpc.decode(
                llrs_cw,
                max_iter=self.sim_cfg.ldpc_max_iter,
                llr_clip=blanker.llr_clip,
            )

            if np.all(converged) or p_idx == n_passes - 1:
                break

            ext_flat = ext_cw.reshape(-1)[interleaver]
            if pad_bits > 0:
                ext_full = np.concatenate([ext_flat, np.zeros(pad_bits, dtype=np.float64)])
            else:
                ext_full = ext_flat
            s_m, s_v = soft_symbols_from_llrs(0.85 * ext_full, const)
            s_m = s_m.reshape(2, n_blocks, self.N_DATA)
            s_v = s_v.reshape(2, n_blocks, self.N_DATA)
            soft_mean[:, :, : self.N_DATA] = s_m
            soft_var[:, :, : self.N_DATA] = s_v

        coded_bit_errors = int(np.sum(info_hat != info_bits))
        block_errors = int(np.sum(np.any(info_hat != info_bits, axis=1)))

        return BurstMetrics(
            n_info_bits=n_cw * ldpc.k_bits,
            n_coded_bits=total_coded_bits,
            n_codewords=n_cw,
            uncoded_bit_errors=pass0_unc_errs,
            coded_bit_errors=coded_bit_errors,
            block_errors=block_errors,
            turbo_pass0_bit_errors=pass0_unc_errs,
            turbo_final_bit_errors=final_unc_errs,
            blanked_fraction=blanked_frac,
        )
