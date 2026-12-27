"""UW-SC-FDE waveform: Zadoff-Chu Unique Word, APSK, LMMSE CIR estimation, and Iterative Turbo-FDE."""

from __future__ import annotations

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


@lru_cache(maxsize=8)
def zadoff_chu_sequence(length: int, root: int = 5) -> np.ndarray:
    """Unit-amplitude CAZAC Zadoff-Chu sequence of even or odd length."""
    n = np.arange(length, dtype=np.float64)
    if length % 2 == 0:
        return np.exp(-1j * np.pi * root * (n ** 2) / float(length))
    return np.exp(-1j * np.pi * root * n * (n + 1.0) / float(length))


@lru_cache(maxsize=16)
def _uw_toeplitz_matrix(uw_len: int, l_pre: int, l_post: int, root: int = 5) -> tuple[np.ndarray, int]:
    """Build ISI-free Toeplitz convolution matrix U for lags [-l_pre .. l_post].

    For received UW samples y[n] = sum_{k=-l_pre}^{l_post} h[k] * u[n - k]:
    ISI-free range inside the UW is n in [l_post .. uw_len - 1 - l_pre].
    """
    u = zadoff_chu_sequence(uw_len, root=root)
    lags = np.arange(-l_pre, l_post + 1, dtype=np.int32)
    n_start = l_post
    n_end = uw_len - l_pre  # exclusive
    n_obs = n_end - n_start
    n_taps = len(lags)
    assert n_obs >= n_taps, f"Not enough ISI-free UW samples ({n_obs}) for {n_taps} taps"

    U = np.empty((n_obs, n_taps), dtype=np.complex128)
    for row, n in enumerate(range(n_start, n_end)):
        for col, lag in enumerate(lags):
            U[row, col] = u[n - lag]
    return U, n_start


class UWSCFDEWaveform(WaveformBase):
    """Unique-Word Single-Carrier Frequency-Domain Equalization with APSK and Iterative Turbo-FDE."""

    name = "UW-SC-FDE (APSK + Turbo-FDE)"
    short_name = "UW-SC-FDE"

    # Wide mode: 2400 baud, RRC alpha=0.15 -> 2.76 kHz OBW (< 2.8 kHz)
    WIDE_BAUD = 2400.0
    WIDE_ALPHA = 0.15
    WIDE_N_DATA = 96
    WIDE_N_UW = 32
    WIDE_N_BLOCK = 128
    WIDE_BLOCKS_PER_BURST = 6  # 6 * 96 = 576 data symbols -> exact m LDPC codewords per burst (320 ms)

    # Narrow / ACDS mode: 400 baud, RRC alpha=0.18 -> 472 Hz OBW (< 500 Hz, § 97.221(c)(2))
    # Wave 3 (#10): 100 ms blocks (24 data + 16 UW) cut Doppler phase error 1.6x vs v1 160 ms blocks
    NARROW_BAUD = 400.0
    NARROW_ALPHA = 0.18
    NARROW_N_DATA = 24
    NARROW_N_UW = 16
    NARROW_N_BLOCK = 40
    NARROW_BLOCKS_PER_BURST = 24  # 24 * 24 = 576 data symbols -> exact 1 LDPC codeword (2.4 s)

    RRC_SPAN_SYM = 24
    ZC_ROOT = 5

    def default_gears(self) -> list[GearSpec]:
        return [
            GearSpec("G0", "Narrow 400Bd pi/2-BPSK R1/3", "pi2_bpsk", 1.0 / 3.0, narrow_mode=True),
            GearSpec("G1", "Wide 2400Bd pi/2-BPSK R1/3", "pi2_bpsk", 1.0 / 3.0, narrow_mode=False),
            GearSpec("G1H", "Wide 2400Bd QPSK R1/3", "qpsk", 1.0 / 3.0, narrow_mode=False),
            GearSpec("G2", "Wide 2400Bd QPSK R1/2", "qpsk", 1.0 / 2.0, narrow_mode=False),
            GearSpec("G3", "Wide 2400Bd 8-PSK R2/3", "8psk", 2.0 / 3.0, narrow_mode=False),
            GearSpec("G4", "Wide 2400Bd 16-APSK R3/4", "16apsk", 3.0 / 4.0, narrow_mode=False),
            GearSpec("G5", "Wide 2400Bd 32-APSK R3/4", "32apsk", 3.0 / 4.0, narrow_mode=False),
            GearSpec("G6", "Wide 2400Bd 64-APSK R5/6", "64apsk", 5.0 / 6.0, narrow_mode=False),
            GearSpec("G7", "Wide 2400Bd 128-APSK R5/6", "128apsk", 5.0 / 6.0, narrow_mode=False),
        ]

    def narrow_high_snr_gears(self) -> list[GearSpec]:
        """High-SNR 500 Hz Narrowband gears (472 Hz OBW) for POTA/SOTA, contesting, and §97.221(c)(2) ACDS."""
        return [
            GearSpec("N0", "Narrow 400Bd QPSK R1/3 (32/16)", "qpsk", 1.0 / 3.0, narrow_mode=True),
            GearSpec("N1", "Narrow 400Bd QPSK R1/2", "qpsk", 1.0 / 2.0, narrow_mode=True),
            GearSpec("N1H", "Narrow 400Bd QPSK R3/4 (48/16)", "qpsk", 3.0 / 4.0, narrow_mode=True),
            GearSpec("N2", "Narrow 400Bd 8-PSK R2/3", "8psk", 2.0 / 3.0, narrow_mode=True),
            GearSpec("N2H", "Narrow 400Bd 16-APSK R2/3 (40/16)", "16apsk", 2.0 / 3.0, narrow_mode=True),
            GearSpec("N3", "Narrow 400Bd 16-APSK R3/4", "16apsk", 3.0 / 4.0, narrow_mode=True),
            GearSpec("N4", "Narrow 400Bd 32-APSK R2/3 (48/16)", "32apsk", 2.0 / 3.0, narrow_mode=True),
            GearSpec("N5", "Narrow 400Bd 64-APSK R5/6 (48/16)", "64apsk", 5.0 / 6.0, narrow_mode=True),
        ]

    def all_gears(self) -> list[GearSpec]:
        """Complete operational gear catalog: Wide/ACDS G0..G7 plus high-SNR 500 Hz Narrow N1..N3."""
        return self.default_gears() + self.narrow_high_snr_gears()

    def _mode_params(self, gear: GearSpec) -> tuple[float, float, int, int, int, int, int, int]:
        """Return (baud, alpha, sps, n_data, n_uw, n_blocks, l_pre, l_post)."""
        if gear.narrow_mode:
            baud = self.NARROW_BAUD
            alpha = self.NARROW_ALPHA
            n_data = self.NARROW_N_DATA
            n_uw = gear.uw_len_override or self.NARROW_N_UW
            n_blocks = self.NARROW_BLOCKS_PER_BURST
            l_pre, l_post = 2, 3  # Covers -5.0..+7.5 ms at 400 baud (6 taps, 5 DOF with n_uw=16)
        else:
            baud = self.WIDE_BAUD
            alpha = self.WIDE_ALPHA
            n_data = self.WIDE_N_DATA
            n_uw = gear.uw_len_override or self.WIDE_N_UW
            n_blocks = self.WIDE_BLOCKS_PER_BURST
            l_pre, l_post = 1, 12  # Covers up to 5.0 ms at 2400 baud
        sps = int(round(self.sim_cfg.fs_hz / baud))
        assert abs(sps * baud - self.sim_cfg.fs_hz) < 1e-6
        return baud, alpha, sps, n_data, n_uw, n_blocks, l_pre, l_post

    def steady_state_info_bps(self, gear: GearSpec) -> float:
        baud, _, _, n_data, n_uw, _, _, _ = self._mode_params(gear)
        const = get_constellation(gear.modulation)
        ldpc = get_ldpc_code(gear.code_rate)
        n_block = n_data + n_uw
        return baud * (n_data / n_block) * const.bits_per_symbol * ldpc.rate

    def _build_symbol_stream(self, data_syms: np.ndarray, n_data: int, n_uw: int) -> np.ndarray:
        """Frame data symbols as [UW, D_0, UW, D_1, ..., D_{K-1}, UW]."""
        uw = zadoff_chu_sequence(n_uw, root=self.ZC_ROOT)
        n_blocks = len(data_syms) // n_data
        blocks = data_syms.reshape(n_blocks, n_data)
        uw_rep = np.broadcast_to(uw[None, :], (n_blocks, n_uw))
        # Concatenate [D_k, UW] per block and prepend one leading UW
        body = np.concatenate([blocks, uw_rep], axis=1).reshape(-1)
        return np.concatenate([uw, body])

    def generate_calibration_waveform(self, gear: GearSpec, rng: np.random.Generator) -> np.ndarray:
        baud, alpha, sps, n_data, n_uw, _, _, _ = self._mode_params(gear)
        const = get_constellation(gear.modulation)
        # Generate >= 70,000 steady-state samples (~3.6 s) for low-variance PSD measurement
        target_syms = max(4096, int(math.ceil(72000 / sps)))
        n_blocks = max(8, target_syms // (n_data + n_uw))
        bits = rng.integers(0, 2, size=n_blocks * n_data * const.bits_per_symbol, dtype=np.uint8)
        data_syms = map_bits(bits, const)
        stream = self._build_symbol_stream(data_syms, n_data, n_uw)
        tx = rrc_upsample_filter(stream, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM)
        # Trim RRC filter ramp-up and ramp-down transients
        trim = self.RRC_SPAN_SYM * sps
        steady = tx[trim:-trim]
        steady /= np.sqrt(float(np.mean(steady.real ** 2 + steady.imag ** 2)))
        return steady

    def _estimate_cir_from_uws(
        self,
        rx_syms: np.ndarray,
        n_blocks: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        l_post: int,
        noise_var_sym: float,
        tx_pwr_norm: float,
    ) -> np.ndarray:
        """Estimate time-domain CIR per block using ISI-free regions of bounding UWs.

        Returns H_freq of shape (n_blocks, n_data + n_uw), representing the exact
        circular-convolution DFT response aligned with each block [D_k, UW].
        """
        n_block = n_data + n_uw
        U, n_start = _uw_toeplitz_matrix(n_uw, l_pre, l_post, root=self.ZC_ROOT)
        n_obs, n_taps = U.shape
        # LMMSE ridge regularization: lambda = sigma_w^2 / (tx_pwr / n_taps)
        # Mild ridge prevents low-SNR noise amplification while remaining unbiased at high SNR
        tap_prior = max(tx_pwr_norm / float(n_taps), 1e-6)
        reg = noise_var_sym / tap_prior
        # Cap ridge so high-SNR stays crisp and low-SNR stays stable
        reg = float(np.clip(reg, 1e-6, 4.0))
        Uh = U.conj().T
        pinv = np.linalg.solve(Uh @ U + reg * np.eye(n_taps, dtype=np.complex128), Uh)

        # Extract CIR at each of the (n_blocks + 1) UW positions
        h_uws = np.empty((n_blocks + 1, n_taps), dtype=np.complex128)
        for k in range(n_blocks + 1):
            uw_offset = k * n_block
            y_obs = rx_syms[uw_offset + n_start : uw_offset + n_start + n_obs]
            h_uws[k] = pinv @ y_obs

        # Interpolate CIR to midpoint of each data block: 0.5 * (h_uw[k] + h_uw[k+1])
        H_blocks = np.empty((n_blocks, n_block), dtype=np.complex128)
        lags = np.arange(-l_pre, l_post + 1, dtype=np.int32)
        for k in range(n_blocks):
            h_mid = 0.5 * (h_uws[k] + h_uws[k + 1])
            h_circ = np.zeros(n_block, dtype=np.complex128)
            for idx_tap, lag in enumerate(lags):
                h_circ[lag % n_block] = h_mid[idx_tap]
            H_blocks[k] = np.fft.fft(h_circ)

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
        baud, alpha, sps, n_data, n_uw, n_blocks, l_pre, l_post = self._mode_params(gear)
        n_block = n_data + n_uw
        const = get_constellation(gear.modulation)
        ldpc = get_ldpc_code(gear.code_rate)
        n_passes = self.sim_cfg.turbo_passes if turbo_passes is None else turbo_passes

        total_data_syms = n_blocks * n_data
        total_coded_bits = total_data_syms * const.bits_per_symbol
        assert total_coded_bits % ldpc.n_bits == 0
        n_cw = total_coded_bits // ldpc.n_bits

        # 1. Generate info bits, QC-LDPC encode, and interleave across all blocks in burst
        info_bits = rng.integers(0, 2, size=(n_cw, ldpc.k_bits), dtype=np.uint8)
        coded_bits_cw = ldpc.encode(info_bits)  # (n_cw, N)
        flat_coded = coded_bits_cw.reshape(-1)
        interleaver = rng.permutation(total_coded_bits)
        inv_interleaver = np.empty_like(interleaver)
        inv_interleaver[interleaver] = np.arange(total_coded_bits)
        tx_coded_interleaved = flat_coded[interleaver]

        # 2. Map to APSK/PSK symbols, frame with ZC Unique Words, RRC pulse-shape
        data_syms = map_bits(tx_coded_interleaved, const)
        tx_stream = self._build_symbol_stream(data_syms, n_data, n_uw)
        n_tx_syms = len(tx_stream)
        tx_bb = rrc_upsample_filter(tx_stream, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM)

        # 3. Rapp SSPA at exact calibrated IBO (meeting <= -43 dBc ACPR & 2.8 kHz mask)
        tx_pa = rapp_sspa(tx_bb, pa, pa_cal.ibo_db)

        # 4. ITU-R F.1487 Watterson fading channel (unit average power gain)
        ch_out = apply_watterson_channel(tx_pa, fs_hz=self.sim_cfg.fs_hz, channel=channel, rng=rng)

        # 5. PEP-referenced thermal + Middleton Class A impulsive QRN at fs_hz
        sigma2_samp = pep_noise_variance_per_sample(
            snr_pep_db=snr_pep_db,
            fs_hz=self.sim_cfg.fs_hz,
            ref_noise_bw_hz=self.sim_cfg.ref_noise_bw_hz,
            a_sat=pa.a_sat,
        )
        noise, sigma2_floor_samp = generate_noise(len(ch_out.y), sigma2_samp, qrn, rng)
        rx_rf = ch_out.y + noise

        # 6. Pre-FFT QRN Blanking (Tier 2 pre-filter vs Tier 1 post-IF-filter vs disabled)
        blanked_frac = 0.0
        if blanker.enabled and blanker.stage == "pre_filter":
            rx_rf, blanked_frac = apply_qrn_blanker(rx_rf, blanker)

        # 7. Matched RRC filtering & symbol-rate downsampling
        rx_syms = rrc_matched_downsample(
            rx_rf,
            n_symbols=n_tx_syms,
            sps=sps,
            alpha=alpha,
            span_symbols=self.RRC_SPAN_SYM,
        )

        if blanker.enabled and blanker.stage == "post_filter":
            rx_syms, blanked_frac = apply_qrn_blanker(rx_syms, blanker)

        # Effective symbol-rate noise variance after unit-energy matched RRC filter:
        # When QRN blanker is active, residual noise is close to the Gaussian floor;
        # without blanking under QRN, total variance includes unblanked impulses.
        if qrn.enabled and blanker.enabled and blanker.stage == "pre_filter" and blanked_frac > 0.0:
            eff_noise_var_sym = sigma2_floor_samp / float(sps)
        else:
            eff_noise_var_sym = sigma2_samp / float(sps)

        # Account for small in-band PA distortion floor in equalizer regularization
        tx_pwr_norm = 10.0 ** (-pa_cal.obo_db / 10.0)
        pa_dist_var = tx_pwr_norm * (10.0 ** (pa_cal.pa_evm_db / 10.0))
        eq_noise_var = eff_noise_var_sym + pa_dist_var

        # 8. UW-based LMMSE CIR estimation per block (zero genie cheating)
        H_blocks = self._estimate_cir_from_uws(
            rx_syms=rx_syms,
            n_blocks=n_blocks,
            n_data=n_data,
            n_uw=n_uw,
            l_pre=l_pre,
            l_post=l_post,
            noise_var_sym=eff_noise_var_sym,
            tx_pwr_norm=tx_pwr_norm,
        )

        # Extract the K received blocks [D_k, UW] (skipping leading UW of length n_uw)
        rx_blocks = rx_syms[n_uw : n_uw + n_blocks * n_block].reshape(n_blocks, n_block)
        Y_blocks = np.fft.fft(rx_blocks, axis=1)  # (n_blocks, n_block)
        uw = zadoff_chu_sequence(n_uw, root=self.ZC_ROOT)

        # 9. Iterative Turbo-FDE loop (Pass 0 = Linear MMSE-FDE; Passes 1..T-1 = Soft-IC Turbo-FDE)
        # Initialize priors: unknown data (mean=0, var=1), known UW (mean=uw, var=0)
        soft_mean = np.zeros((n_blocks, n_block), dtype=np.complex128)
        soft_mean[:, n_data:] = uw[None, :]
        soft_var = np.ones((n_blocks, n_block), dtype=np.float64)
        soft_var[:, n_data:] = 0.0

        pass0_uncoded_errs = 0
        final_uncoded_errs = 0
        info_hat = np.zeros_like(info_bits)
        converged = np.zeros(n_cw, dtype=bool)

        for p_idx in range(max(1, n_passes)):
            # Average symbol variance per block for frequency-domain MMSE-IC filter
            # Pass 0 uses standard MMSE-FDE (v_bar = 1.0 over block, or exact block mean var)
            if p_idx == 0:
                v_bar = np.ones((n_blocks, 1), dtype=np.float64)
                H_abs2 = H_blocks.real ** 2 + H_blocks.imag ** 2
                W = np.conj(H_blocks) / (H_abs2 + eq_noise_var)
                alpha_eq = np.maximum(np.mean(np.real(W * H_blocks), axis=1, keepdims=True), 1e-6)
                x_hat = np.fft.ifft(W * Y_blocks, axis=1) / alpha_eq
                # Exact unbiased MMSE post-equalization noise+ISI variance
                post_var = np.maximum((1.0 - alpha_eq) / alpha_eq, 1e-6)
            else:
                v_bar = np.maximum(np.mean(soft_var, axis=1, keepdims=True), 1e-4)
                H_abs2 = H_blocks.real ** 2 + H_blocks.imag ** 2
                W_ic = np.conj(H_blocks) / (v_bar * H_abs2 + eq_noise_var)
                beta = np.maximum(np.mean(np.real(W_ic * H_blocks), axis=1, keepdims=True), 1e-6)
                S_bar = np.fft.fft(soft_mean, axis=1)
                resid_f = Y_blocks - H_blocks * S_bar
                x_hat = (np.fft.ifft(W_ic * resid_f, axis=1) / beta) + soft_mean
                post_var = np.maximum((1.0 / beta) - v_bar, 1e-5)

            # Extract equalized data symbols & per-symbol noise variance
            eq_data = x_hat[:, :n_data].reshape(-1)
            eq_var = np.broadcast_to(post_var, (n_blocks, n_data)).reshape(-1)

            # Uncoded hard decision BER tracking
            hard_bits = demap_hard(eq_data, const)
            uncoded_err = int(np.sum(hard_bits != tx_coded_interleaved))
            if p_idx == 0:
                pass0_uncoded_errs = uncoded_err
            final_uncoded_errs = uncoded_err

            # Soft LLR demapping + de-interleaving -> QC-LDPC decoding
            llrs_interleaved = demap_llr(
                eq_data,
                noise_var=eq_var,
                const=const,
                method="max_log",
                llr_clip=blanker.llr_clip,
            )
            llrs_cw = llrs_interleaved[inv_interleaver].reshape(n_cw, ldpc.n_bits)
            info_hat, _, ext_llrs_cw, converged = ldpc.decode(
                llrs_cw,
                max_iter=self.sim_cfg.ldpc_max_iter,
                llr_clip=blanker.llr_clip,
            )

            # Stop early if all codewords converged cleanly
            if np.all(converged) or p_idx == n_passes - 1:
                break

            # Feed extrinsic LDPC LLRs back to soft-symbol generator for next Turbo-FDE pass
            ext_interleaved = ext_llrs_cw.reshape(-1)[interleaver]
            # Mild damping (0.85) guards against overconfident feedback on extreme Doppler fades
            s_mean, s_var = soft_symbols_from_llrs(0.85 * ext_interleaved, const)
            soft_mean[:, :n_data] = s_mean.reshape(n_blocks, n_data)
            soft_var[:, :n_data] = s_var.reshape(n_blocks, n_data)

        coded_bit_errors = int(np.sum(info_hat != info_bits))
        block_errors = int(np.sum(np.any(info_hat != info_bits, axis=1)))

        return BurstMetrics(
            n_info_bits=n_cw * ldpc.k_bits,
            n_coded_bits=total_coded_bits,
            n_codewords=n_cw,
            uncoded_bit_errors=pass0_uncoded_errs,
            coded_bit_errors=coded_bit_errors,
            block_errors=block_errors,
            turbo_pass0_bit_errors=pass0_uncoded_errs,
            turbo_final_bit_errors=final_uncoded_errs,
            blanked_fraction=blanked_frac,
        )
