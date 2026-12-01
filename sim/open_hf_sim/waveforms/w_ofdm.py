"""Windowed CP-OFDM (QAM + comb pilots + 1-tap MMSE EQ) benchmark waveform."""

from __future__ import annotations

from functools import lru_cache
import math
import numpy as np

from ..blanker import apply_qrn_blanker
from ..channels import apply_watterson_channel, generate_noise, pep_noise_variance_per_sample
from ..config import BlankerConfig, ChannelConfig, GearSpec, PAConfig, QRNConfig, SimConfig
from ..constellations import demap_hard, demap_llr, get_constellation, map_bits
from ..fec import get_ldpc_code
from ..pa import PACalibration, rapp_sspa
from .base import BurstMetrics, WaveformBase


@lru_cache(maxsize=16)
def _rc_lowpass_taps(fs_hz: float, cutoff_hz: float, n_taps: int = 97, beta: float = 5.5) -> np.ndarray:
    """Linear-phase Kaiser-windowed sinc lowpass filter (flat passband, >58 dB stopband, sharp transition)."""
    n = np.arange(n_taps, dtype=np.float64) - (n_taps - 1) / 2.0
    fc = cutoff_hz / fs_hz
    h = 2.0 * fc * np.sinc(2.0 * fc * n) * np.kaiser(n_taps, beta)
    h /= np.sum(h)
    return h


@lru_cache(maxsize=8)
def _ofdm_wiener_covariances(
    active_bins: tuple[int, ...],
    pilot_local_idx: tuple[int, ...],
    n_fft: int,
    fs_hz: float,
    tau_pre_ms: float = 0.25,
    tau_max_ms: float = 4.25,
) -> tuple[np.ndarray, np.ndarray]:
    """Exact Wiener/LMMSE frequency-domain covariance matrices (R_pil_pil, R_all_pil).

    Assumes uniform causal power-delay profile on [-tau_pre, tau_max]:
      R(df) = exp(-j * pi * df * (tau_max - tau_pre)) * sinc(df * (tau_max + tau_pre))
    """
    df_bin = fs_hz / float(n_fft)
    k_all = np.array(active_bins, dtype=np.float64) * df_bin
    k_pil = k_all[list(pilot_local_idx)]
    t_pre = tau_pre_ms * 1e-3
    t_max = tau_max_ms * 1e-3
    span = t_max + t_pre
    mid = 0.5 * (t_max - t_pre)

    def cov_mat(f1: np.ndarray, f2: np.ndarray) -> np.ndarray:
        diff = f1[:, None] - f2[None, :]
        return np.exp(-2j * np.pi * diff * mid) * np.sinc(diff * span)

    return cov_mat(k_pil, k_pil), cov_mat(k_all, k_pil)


class WindowedOFDMWaveform(WaveformBase):
    """Windowed CP-OFDM (WOLA) with QAM constellations, comb pilots, and 1-tap MMSE equalization."""

    name = "Windowed OFDM (QAM + 1-Tap MMSE)"
    short_name = "W-OFDM"

    N_FFT = 512  # df = 19200 / 512 = 37.5 Hz, Tu = 26.67 ms
    N_CP = 192  # 10.0 ms cyclic prefix (absorbs TX filter half-span + WOLA + 4 ms NVIS multipath)
    N_CP_NARROW = 288  # 15.0 ms CP for narrow mode to absorb sharper 193-tap narrowband TX filter cleanly
    N_WIN = 32  # 1.67 ms raised-cosine WOLA overlap-add taper
    TX_FIR_HALF_WIDE = 48  # 97-tap Kaiser TX subband filter (2.5 ms half-span)
    TX_FIR_HALF_NARROW = 96  # 193-tap Kaiser narrow TX filter (5.0 ms half-span)

    # Wide: 60 active bins [-30..-1, +1..+30] -> +-1125 Hz (flat inside 1310 Hz Kaiser passband; 2.25 kHz active < 2.8 kHz)
    # 16 symmetric comb pilots (max spacing 4 bins = 150 Hz -> 6.67 ms unambiguous delay >> 4 ms NVIS) + 44 data bins
    WIDE_ACTIVE_BINS = tuple(list(range(-30, 0)) + list(range(1, 31)))
    WIDE_PILOT_LOCAL = (0, 4, 8, 12, 16, 20, 24, 28, 31, 35, 39, 43, 47, 51, 55, 59)

    # Narrow (< 500 Hz): 8 active bins [-4..-1, +1..+4] -> +-150 Hz (300 Hz active inside 500 Hz mask)
    # 3 pilots (spacing <= 150 Hz) + 5 data bins
    NARROW_ACTIVE_BINS = tuple(list(range(-4, 0)) + list(range(1, 5)))
    NARROW_PILOT_LOCAL = (0, 4, 7)

    def default_gears(self) -> list[GearSpec]:
        return [
            GearSpec("G0", "Narrow 488Hz BPSK R1/3", "bpsk", 1.0 / 3.0, narrow_mode=True),
            GearSpec("G1", "Wide 2.74kHz BPSK R1/3", "bpsk", 1.0 / 3.0, narrow_mode=False),
            GearSpec("G2", "Wide 2.74kHz QPSK R1/2", "qpsk", 1.0 / 2.0, narrow_mode=False),
            GearSpec("G3", "Wide 2.74kHz 8-PSK R2/3", "8psk", 2.0 / 3.0, narrow_mode=False),
            GearSpec("G4", "Wide 2.74kHz 16-QAM R3/4", "16qam", 3.0 / 4.0, narrow_mode=False),
            GearSpec("G5", "Wide 2.74kHz 32-QAM R3/4", "32qam", 3.0 / 4.0, narrow_mode=False),
            GearSpec("G6", "Wide 2.74kHz 64-QAM R5/6", "64qam", 5.0 / 6.0, narrow_mode=False),
            GearSpec("G7", "Wide 2.74kHz 128-QAM R5/6", "128qam", 5.0 / 6.0, narrow_mode=False),
        ]

    def _mode_bins(self, gear: GearSpec) -> tuple[tuple[int, ...], tuple[int, ...], np.ndarray, np.ndarray]:
        if gear.narrow_mode:
            active = self.NARROW_ACTIVE_BINS
            pil_local = self.NARROW_PILOT_LOCAL
        else:
            active = self.WIDE_ACTIVE_BINS
            pil_local = self.WIDE_PILOT_LOCAL
        n_act = len(active)
        pil_mask = np.zeros(n_act, dtype=bool)
        pil_mask[list(pil_local)] = True
        data_local = np.where(~pil_mask)[0]
        fft_bins = np.array([b % self.N_FFT for b in active], dtype=np.int32)
        return active, pil_local, data_local, fft_bins

    def steady_state_info_bps(self, gear: GearSpec) -> float:
        _, _, data_local, _ = self._mode_bins(gear)
        const = get_constellation(gear.modulation)
        ldpc = get_ldpc_code(gear.code_rate)
        n_cp = self.N_CP_NARROW if gear.narrow_mode else self.N_CP
        t_sym = (self.N_FFT + n_cp) / self.sim_cfg.fs_hz
        return (len(data_local) / t_sym) * const.bits_per_symbol * ldpc.rate

    def _pilot_symbols(self, n_pilots: int) -> np.ndarray:
        """Deterministic constant-modulus QPSK/ZC pilot sequence (unit power)."""
        n = np.arange(n_pilots, dtype=np.float64)
        return np.exp(-1j * np.pi * 3.0 * (n ** 2) / float(n_pilots))

    def _modulate_ofdm_symbols(
        self,
        data_grid: np.ndarray,
        active: tuple[int, ...],
        pil_local: tuple[int, ...],
        data_local: np.ndarray,
        fft_bins: np.ndarray,
    ) -> np.ndarray:
        """Synthesize unit-RMS time-domain WOLA-windowed CP-OFDM waveform.

        data_grid: shape (n_ofdm_syms, n_data_tones) with unit-energy constellation points.
        """
        n_syms = data_grid.shape[0]
        n_act = len(active)
        pil_vals = self._pilot_symbols(len(pil_local))

        # Assemble FFT grid
        X = np.zeros((n_syms, self.N_FFT), dtype=np.complex128)
        act_grid = np.empty((n_syms, n_act), dtype=np.complex128)
        act_grid[:, data_local] = data_grid
        act_grid[:, list(pil_local)] = pil_vals[None, :]
        X[:, fft_bins] = act_grid

        # Normalize IFFT so steady-state time-domain variance E[|x[n]|^2] == 1.0:
        # numpy ifft(X) has variance (1/N_FFT^2) * sum E[|X_k|^2] = n_act / N_FFT^2
        scale = float(self.N_FFT) / math.sqrt(float(n_act))
        time_core = np.fft.ifft(X, axis=1) * scale  # (n_syms, N_FFT)

        narrow = len(active) <= 16
        n_cp = self.N_CP_NARROW if narrow else self.N_CP
        fir_half = self.TX_FIR_HALF_NARROW if narrow else self.TX_FIR_HALF_WIDE

        # Build CP + core + postfix (N_WIN) for raised-cosine WOLA overlap-add
        cp = time_core[:, -n_cp:]
        post = time_core[:, : self.N_WIN]
        sym_ext = np.concatenate([cp, time_core, post], axis=1)  # (n_syms, N_FFT + n_cp + N_WIN)

        # Raised-cosine edge window
        rc_rise = 0.5 * (1.0 - np.cos(np.pi * (np.arange(self.N_WIN) + 0.5) / float(self.N_WIN)))
        rc_fall = rc_rise[::-1]
        sym_ext[:, : self.N_WIN] *= rc_rise[None, :]
        sym_ext[:, -self.N_WIN :] *= rc_fall[None, :]

        # Overlap-add with stride = N_FFT + n_cp
        stride = self.N_FFT + n_cp
        out_len = n_syms * stride + self.N_WIN
        out = np.zeros(out_len, dtype=np.complex128)
        for s_idx in range(n_syms):
            st = s_idx * stride
            out[st : st + stride + self.N_WIN] += sym_ext[s_idx]

        # Filtered-OFDM (F-OFDM) linear-phase Kaiser TX subband shaping filter (flat passband, <-58 dBc skirts)
        cutoff = 185.0 if narrow else 1310.0
        n_taps = 2 * fir_half + 1
        h_tx = _rc_lowpass_taps(self.sim_cfg.fs_hz, cutoff, n_taps=n_taps, beta=5.5)
        out = np.convolve(out, h_tx, mode="same")
        # Re-normalize steady-state RMS to 1.0
        rms = math.sqrt(float(np.mean(out.real ** 2 + out.imag ** 2)))
        if rms > 1e-12:
            out /= rms
        return out

    def generate_calibration_waveform(self, gear: GearSpec, rng: np.random.Generator) -> np.ndarray:
        active, pil_local, data_local, fft_bins = self._mode_bins(gear)
        const = get_constellation(gear.modulation)
        n_cp = self.N_CP_NARROW if gear.narrow_mode else self.N_CP
        stride = self.N_FFT + n_cp
        n_syms = max(120, int(math.ceil(80000 / stride)))
        bits = rng.integers(0, 2, size=n_syms * len(data_local) * const.bits_per_symbol, dtype=np.uint8)
        grid = map_bits(bits, const).reshape(n_syms, len(data_local))
        tx = self._modulate_ofdm_symbols(grid, active, pil_local, data_local, fft_bins)
        # Trim first & last symbol edge
        steady = tx[stride:-stride]
        steady /= np.sqrt(float(np.mean(steady.real ** 2 + steady.imag ** 2)))
        return steady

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
        active, pil_local, data_local, fft_bins = self._mode_bins(gear)
        const = get_constellation(gear.modulation)
        ldpc = get_ldpc_code(gear.code_rate)
        n_act = len(active)
        n_data_tones = len(data_local)
        m = const.bits_per_symbol

        # Match burst duration to UW-SC-FDE (~320-350 ms wide -> 9-10 OFDM symbols, narrow -> ~2.0 s)
        target_syms = 64 if gear.narrow_mode else 10
        n_cw = max(1, (target_syms * n_data_tones * m) // ldpc.n_bits)
        total_coded_bits = n_cw * ldpc.n_bits
        pad_mod_bits = (-total_coded_bits) % m
        total_data_syms = (total_coded_bits + pad_mod_bits) // m
        n_ofdm_syms = int(math.ceil(total_data_syms / float(n_data_tones)))
        grid_slots = n_ofdm_syms * n_data_tones

        # 1. Info bits -> QC-LDPC encode -> interleave across time & frequency
        info_bits = rng.integers(0, 2, size=(n_cw, ldpc.k_bits), dtype=np.uint8)
        coded_bits_cw = ldpc.encode(info_bits)
        flat_coded = coded_bits_cw.reshape(-1)
        interleaver = rng.permutation(total_coded_bits)
        inv_interleaver = np.empty_like(interleaver)
        inv_interleaver[interleaver] = np.arange(total_coded_bits)
        tx_interleaved = flat_coded[interleaver]

        if pad_mod_bits > 0:
            tx_bits_sym = np.concatenate([tx_interleaved, np.zeros(pad_mod_bits, dtype=np.uint8)])
        else:
            tx_bits_sym = tx_interleaved

        data_syms = map_bits(tx_bits_sym, const)
        if grid_slots > total_data_syms:
            pad_bits = rng.integers(0, 2, size=(grid_slots - total_data_syms) * m, dtype=np.uint8)
            pad_syms = map_bits(pad_bits, const)
            grid_flat = np.concatenate([data_syms, pad_syms])
        else:
            grid_flat = data_syms
        data_grid = grid_flat.reshape(n_ofdm_syms, n_data_tones)

        # 2. Modulate WOLA-OFDM & pass through calibrated Rapp SSPA
        tx_bb = self._modulate_ofdm_symbols(data_grid, active, pil_local, data_local, fft_bins)
        tx_pa = rapp_sspa(tx_bb, pa, pa_cal.ibo_db)

        # 3. ITU-R F.1487 Watterson fading channel
        ch_out = apply_watterson_channel(tx_pa, fs_hz=self.sim_cfg.fs_hz, channel=channel, rng=rng)

        # 4. PEP-referenced thermal + Middleton Class A QRN at fs_hz
        sigma2_samp = pep_noise_variance_per_sample(
            snr_pep_db=snr_pep_db,
            fs_hz=self.sim_cfg.fs_hz,
            ref_noise_bw_hz=self.sim_cfg.ref_noise_bw_hz,
            a_sat=pa.a_sat,
        )
        noise, sigma2_floor_samp = generate_noise(len(ch_out.y), sigma2_samp, qrn, rng)
        rx_rf = ch_out.y + noise

        # 5. Pre-FFT QRN blanking (Tier 2 pre-filter vs Tier 1 post-IF-filter vs disabled)
        blanked_frac = 0.0
        if blanker.enabled and blanker.stage == "pre_filter":
            rx_rf, blanked_frac = apply_qrn_blanker(rx_rf, blanker)
        elif blanker.enabled and blanker.stage == "post_filter":
            # Model Tier 1 SSB IF filter ringing before audio-rate blanking
            # Use 65-tap linear-phase IF filter (3.4 ms total impulse response, matching SSB IF ringing)
            cutoff = 230.0 if gear.narrow_mode else 1420.0
            h_if = _rc_lowpass_taps(self.sim_cfg.fs_hz, cutoff, n_taps=65)
            rx_rf = np.convolve(rx_rf, h_if, mode="same")
            rx_rf, blanked_frac = apply_qrn_blanker(rx_rf, blanker)

        # 6. CP removal & 512-pt FFT per OFDM symbol
        n_cp = self.N_CP_NARROW if gear.narrow_mode else self.N_CP
        shift = self.TX_FIR_HALF_NARROW if gear.narrow_mode else self.TX_FIR_HALF_WIDE
        stride = self.N_FFT + n_cp
        rx_fft_scale = math.sqrt(float(n_act)) / float(self.N_FFT)
        phase_comp = np.exp(+2j * np.pi * np.array(active, dtype=np.float64) * shift / float(self.N_FFT))
        Y_act = np.empty((n_ofdm_syms, n_act), dtype=np.complex128)
        for s_idx in range(n_ofdm_syms):
            st = s_idx * stride + n_cp - shift
            seg = rx_rf[st : st + self.N_FFT]
            spec = np.fft.fft(seg) * rx_fft_scale
            Y_act[s_idx] = spec[fft_bins] * phase_comp

        # Effective per-subcarrier noise variance after FFT scaling:
        # Var(fft(w)[k]) = N_FFT * sigma2_samp -> multiplied by rx_fft_scale^2 = (n_act / N_FFT) * sigma2_samp
        if qrn.enabled and blanker.enabled and blanker.stage == "pre_filter" and blanked_frac > 0.0:
            tone_noise_var = (float(n_act) / float(self.N_FFT)) * sigma2_floor_samp
        else:
            tone_noise_var = (float(n_act) / float(self.N_FFT)) * sigma2_samp

        tx_pwr_norm = 10.0 ** (-pa_cal.obo_db / 10.0)
        pa_dist_var = tx_pwr_norm * (10.0 ** (pa_cal.pa_evm_db / 10.0))
        eq_noise_var = tone_noise_var + pa_dist_var

        # 7. Exact Wiener/LMMSE frequency-domain channel interpolation from comb pilots
        pil_vals = self._pilot_symbols(len(pil_local))
        H_pil = Y_act[:, list(pil_local)] / pil_vals[None, :]  # (n_ofdm_syms, n_pil)
        R_pp, R_ap = _ofdm_wiener_covariances(
            active_bins=active,
            pilot_local_idx=pil_local,
            n_fft=self.N_FFT,
            fs_hz=self.sim_cfg.fs_hz,
            tau_pre_ms=0.25,
            tau_max_ms=4.25,
        )
        n_pil = len(pil_local)
        # Regularization = noise_var / signal_power (exact Wiener LMMSE)
        reg = float(np.clip(eq_noise_var / max(tx_pwr_norm, 1e-6), 1e-5, 2.0))
        interp_mat = np.linalg.solve(R_pp + reg * np.eye(n_pil, dtype=np.complex128), R_ap.conj().T).conj().T
        H_est = (interp_mat @ H_pil.T).T  # (n_ofdm_syms, n_act)

        # Mild temporal smoothing across adjacent symbols when Doppler is low/moderate?
        # Keep per-symbol independent pilot interpolation so fast NVIS Doppler (3 Hz) is tracked cleanly!
        # (At 35 ms/sym and 3 Hz Doppler, 1 symbol is ~10% of coherence time.)

        # 8. Unbiased 1-tap MMSE equalization per data subcarrier
        Y_data = Y_act[:, data_local]
        H_data = H_est[:, data_local]
        H_abs2 = H_data.real ** 2 + H_data.imag ** 2
        # Unbiased 1-tap EQ: x_hat = Y_data * conj(H_data) / (|H_data|^2 + eps)
        # Note: for 1-tap per-subcarrier equalization of AWGN+fading, unbiased ZF/MMSE yields exact
        # post-EQ symbol noise variance = eq_noise_var / |H_data|^2!
        # Using regularized denominator avoids dividing by zero on exact notch nulls.
        denom = np.maximum(H_abs2, 1e-8)
        x_hat_grid = (Y_data * np.conj(H_data)) / denom
        post_var_grid = eq_noise_var / denom

        eq_syms = x_hat_grid.reshape(-1)[:total_data_syms]
        eq_vars = post_var_grid.reshape(-1)[:total_data_syms]

        # 9. Uncoded BER, soft LLR demapping (per-subcarrier SNR weighted!), and QC-LDPC decode
        hard_bits = demap_hard(eq_syms, const)[:total_coded_bits]
        uncoded_bit_errors = int(np.sum(hard_bits != tx_interleaved))

        llrs_interleaved = demap_llr(
            eq_syms,
            noise_var=eq_vars,
            const=const,
            method="max_log",
            llr_clip=blanker.llr_clip,
        )[:total_coded_bits]
        llrs_cw = llrs_interleaved[inv_interleaver].reshape(n_cw, ldpc.n_bits)
        info_hat, _, _, _ = ldpc.decode(
            llrs_cw,
            max_iter=self.sim_cfg.ldpc_max_iter,
            llr_clip=blanker.llr_clip,
        )

        coded_bit_errors = int(np.sum(info_hat != info_bits))
        block_errors = int(np.sum(np.any(info_hat != info_bits, axis=1)))

        return BurstMetrics(
            n_info_bits=n_cw * ldpc.k_bits,
            n_coded_bits=total_coded_bits,
            n_codewords=n_cw,
            uncoded_bit_errors=uncoded_bit_errors,
            coded_bit_errors=coded_bit_errors,
            block_errors=block_errors,
            turbo_pass0_bit_errors=uncoded_bit_errors,
            turbo_final_bit_errors=uncoded_bit_errors,
            blanked_fraction=blanked_frac,
        )
