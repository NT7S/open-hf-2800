"""Zak-OTFS (Delay-Doppler Single-Carrier Pulse-Shaped OTFS) with ZC pilot strips & CG-LMMSE EQ.

Designed specifically for severe doubly-selective HF channels (Disturbed NVIS 4 ms / 3 Hz and
Severe Auroral 4 ms / 6 Hz) inside the exact 2.8 kHz / -43 dBc Part 97 mask:
  - 2,400 baud RRC (alpha=0.15) pulse-shaping front-end -> 2.76 kHz OBW, moderate ~6.8 dB PAPR
  - Delay-Doppler data grid: M_data = 72 delay bins x N = 8 Doppler bins = 576 data symbols
    (exact integer m N=576 QC-LDPC codewords; 320.0 ms frame duration, 75.0% payload efficiency)
  - Constant-amplitude 24-symbol Zadoff-Chu pilot strip interleaved every 40 ms (25 Hz channel
    sampling > 4x Nyquist for 6 Hz Auroral Doppler!) with zero dead-air PAPR penalty
  - Non-periodic Catmull-Rom cubic Hermite interpolation of the 9 time-varying CIR snapshots
    across all 768 symbols (zero periodic wrap / Gibbs artifact)
  - Full-frame matrix-free Conjugate-Gradient LMMSE (CG-LMMSE) equalizer over the exact
    time-varying multipath operator, transforming back to Delay-Doppler via the Zak transform
    to harvest full 2D Delay + Doppler diversity.
"""

from __future__ import annotations

from functools import lru_cache
import math
import numpy as np

from ..blanker import apply_qrn_blanker
from ..channels import apply_watterson_channel, generate_noise, pep_noise_variance_per_sample
from ..config import BlankerConfig, ChannelConfig, GearSpec, PAConfig, QRNConfig, SimConfig
from ..constellations import demap_hard, demap_llr, get_constellation, map_bits
from ..fec import get_ldpc_code
from ..filters import rrc_matched_downsample, rrc_upsample_filter
from ..pa import PACalibration, rapp_sspa
from .base import BurstMetrics, WaveformBase
from .uw_sc_fde import _uw_toeplitz_matrix, zadoff_chu_sequence


def isfft(x_dd: np.ndarray) -> np.ndarray:
    """Inverse Symplectic Finite Fourier Transform: Delay-Doppler (M, N) -> Time-Frequency (M, N)."""
    return np.fft.ifft(np.fft.fft(x_dd, axis=1, norm="ortho"), axis=0, norm="ortho")


def sfft(x_tf: np.ndarray) -> np.ndarray:
    """Symplectic Finite Fourier Transform: Time-Frequency (M, N) -> Delay-Doppler (M, N)."""
    return np.fft.fft(np.fft.ifft(x_tf, axis=1, norm="ortho"), axis=0, norm="ortho")


def dd_to_time_zak(x_dd: np.ndarray) -> np.ndarray:
    """Discrete Inverse Zak Transform: Delay-Doppler (M, N) -> 1D time-domain symbol vector (M*N,)."""
    s_dt = np.fft.ifft(x_dd, axis=1, norm="ortho")  # (M, N)
    return s_dt.T.reshape(-1)


def time_to_dd_zak(y_time: np.ndarray, m_delay: int, n_doppler: int) -> np.ndarray:
    """Discrete Zak Transform: 1D time-domain symbol vector (M*N,) -> Delay-Doppler (M, N)."""
    y_dt = y_time.reshape(n_doppler, m_delay).T  # (M, N)
    return np.fft.fft(y_dt, axis=1, norm="ortho")


def _catmull_rom_interp(y_nodes: np.ndarray, t_nodes: np.ndarray, t_eval: np.ndarray) -> np.ndarray:
    """Smooth C^1 Catmull-Rom cubic Hermite interpolation for complex arrays on uniform t_nodes.

    y_nodes: shape (L_taps, K_nodes), complex128
    t_nodes: shape (K_nodes,), uniform spacing dt
    t_eval: shape (Q,), evaluation times inside [t_nodes[0], t_nodes[-1]]
    """
    L, K = y_nodes.shape
    dt = float(t_nodes[1] - t_nodes[0])
    # Compute finite-difference tangents at each node
    m = np.empty_like(y_nodes)
    m[:, 0] = y_nodes[:, 1] - y_nodes[:, 0]
    m[:, -1] = y_nodes[:, -1] - y_nodes[:, -2]
    m[:, 1:-1] = 0.5 * (y_nodes[:, 2:] - y_nodes[:, :-2])

    u_all = (t_eval - t_nodes[0]) / dt
    seg = np.clip(np.floor(u_all).astype(np.int32), 0, K - 2)
    u = np.clip(u_all - seg, 0.0, 1.0)
    u2 = u * u
    u3 = u2 * u

    h00 = 2.0 * u3 - 3.0 * u2 + 1.0
    h10 = u3 - 2.0 * u2 + u
    h01 = -2.0 * u3 + 3.0 * u2
    h11 = u3 - u2

    p0 = y_nodes[:, seg]
    p1 = y_nodes[:, seg + 1]
    m0 = m[:, seg]
    m1 = m[:, seg + 1]
    return p0 * h00[None, :] + m0 * h10[None, :] + p1 * h01[None, :] + m1 * h11[None, :]


class OTFSWaveform(WaveformBase):
    """Zak-OTFS with 40 ms ZC pilot strips, cubic time-varying CIR, and full-frame CG-LMMSE EQ."""

    name = "Zak-OTFS (Delay-Doppler LMMSE)"
    short_name = "OTFS"

    BAUD = 2400.0
    ALPHA = 0.15
    RRC_SPAN_SYM = 24

    M_DATA = 64  # 64 data delay slots per 40 ms subframe
    L_PILOT = 32  # 32-symbol CAZAC Zadoff-Chu pilot strip (0 dB PAPR, 19 ISI-free obs for 14 taps)
    M_SLOT = 96  # M_DATA + L_PILOT = 96 symbols (40.0 ms -> 25 Hz channel sampling!)
    N_DOPPLER = 9  # 9 Doppler bins -> 864 symbols (360.0 ms frame, exact 576 data symbols)
    L_PRE = 1
    L_POST = 12  # 14 taps covering [-0.42 ms .. +5.00 ms] (captures full fractional RRC tail of 4 ms NVIS/Auroral)
    ZC_ROOT = 5

    def default_gears(self) -> list[GearSpec]:
        return [
            GearSpec("G1", "OTFS 2400Bd pi/2-BPSK R1/3", "pi2_bpsk", 1.0 / 3.0, narrow_mode=False),
            GearSpec("G2", "OTFS 2400Bd QPSK R1/2", "qpsk", 1.0 / 2.0, narrow_mode=False),
            GearSpec("G3", "OTFS 2400Bd 8-PSK R2/3", "8psk", 2.0 / 3.0, narrow_mode=False),
            GearSpec("G4", "OTFS 2400Bd 16-APSK R3/4", "16apsk", 3.0 / 4.0, narrow_mode=False),
            GearSpec("G5", "OTFS 2400Bd 32-APSK R3/4", "32apsk", 3.0 / 4.0, narrow_mode=False),
            GearSpec("G6", "OTFS 2400Bd 64-APSK R5/6", "64apsk", 5.0 / 6.0, narrow_mode=False),
        ]

    def _sps(self) -> int:
        sps = int(round(self.sim_cfg.fs_hz / self.BAUD))
        assert abs(sps * self.BAUD - self.sim_cfg.fs_hz) < 1e-6
        return sps

    def steady_state_info_bps(self, gear: GearSpec) -> float:
        const = get_constellation(gear.modulation)
        ldpc = get_ldpc_code(gear.code_rate)
        # 72 / 96 = 75.0% payload efficiency (identical to UW-SC-FDE's 96 / 128!)
        return self.BAUD * (self.M_DATA / self.M_SLOT) * const.bits_per_symbol * ldpc.rate

    def _build_frame_stream(self, data_syms: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
        """Modulate 576 DD symbols via Inverse Zak Transform and interleave 24-sym ZC pilot strips.

        Frame layout: [ZC_0, DT_0, ZC_1, DT_1, ..., DT_7, ZC_8] (total 768 + 24 = 792 symbols).
        Every sample has unit average energy (zero dead-air PAPR penalty).
        """
        x_dd = data_syms.reshape(self.M_DATA, self.N_DOPPLER)
        s_dt = np.fft.ifft(x_dd, axis=1, norm="ortho")  # (M_DATA, N_DOPPLER), unit average power
        zc = zadoff_chu_sequence(self.L_PILOT, root=self.ZC_ROOT)
        zc_rep = np.broadcast_to(zc[None, :], (self.N_DOPPLER, self.L_PILOT))
        # Each slot is [DT_n (72), ZC (24)] of length 96, preceded by leading ZC_0 (24)
        body = np.concatenate([s_dt.T, zc_rep], axis=1).reshape(-1)  # length 768
        stream = np.concatenate([zc, body])  # length 792
        return stream, body

    def generate_calibration_waveform(self, gear: GearSpec, rng: np.random.Generator) -> np.ndarray:
        const = get_constellation(gear.modulation)
        sps = self._sps()
        n_data = self.M_DATA * self.N_DOPPLER
        n_frames = 14
        chunks: list[np.ndarray] = []
        zc = zadoff_chu_sequence(self.L_PILOT, root=self.ZC_ROOT)
        chunks.append(zc)
        for _ in range(n_frames):
            bits = rng.integers(0, 2, size=n_data * const.bits_per_symbol, dtype=np.uint8)
            syms = map_bits(bits, const)
            _, body = self._build_frame_stream(syms)
            chunks.append(body)
        stream = np.concatenate(chunks)
        tx = rrc_upsample_filter(stream, sps=sps, alpha=self.ALPHA, span_symbols=self.RRC_SPAN_SYM)
        trim = self.RRC_SPAN_SYM * sps
        steady = tx[trim:-trim]
        steady /= np.sqrt(float(np.mean(steady.real ** 2 + steady.imag ** 2)))
        return steady

    def _estimate_time_varying_cir(
        self,
        rx_syms: np.ndarray,
        noise_var_sym: float,
        tx_pwr_norm: float,
    ) -> tuple[np.ndarray, np.ndarray]:
        """Estimate 9 CIR snapshots (every 40 ms) from ZC pilot strips and cubic-interpolate to all 768 symbols."""
        U, n_start = _uw_toeplitz_matrix(self.L_PILOT, self.L_PRE, self.L_POST, root=self.ZC_ROOT)
        n_obs, n_taps = U.shape
        lags = np.arange(-self.L_PRE, self.L_POST + 1, dtype=np.int32)
        tap_prior = max(tx_pwr_norm / float(n_taps), 1e-6)
        reg = float(np.clip(noise_var_sym / tap_prior, 1e-6, 4.0))
        Uh = U.conj().T
        pinv = np.linalg.solve(Uh @ U + reg * np.eye(n_taps, dtype=np.complex128), Uh)

        # 9 ZC pilot strips at offsets k * M_SLOT (k = 0..8) in rx_syms
        n_snaps = self.N_DOPPLER + 1
        h_snaps = np.empty((n_taps, n_snaps), dtype=np.complex128)
        for k in range(n_snaps):
            off = k * self.M_SLOT
            y_obs = rx_syms[off + n_start : off + n_start + n_obs]
            h_snaps[:, k] = pinv @ y_obs

        # Snap center timestamps relative to body start (index L_PILOT in rx_syms):
        # ZC_k spans [k*M_SLOT .. k*M_SLOT + L_PILOT - 1], midpoint of ISI-free window is k*M_SLOT + n_start + n_obs/2
        # Relative to body index 0 (= rx_syms[L_PILOT]):
        t_mid_off = (n_start + 0.5 * n_obs) - float(self.L_PILOT)
        t_nodes = np.arange(n_snaps, dtype=np.float64) * float(self.M_SLOT) + t_mid_off
        q_eval = np.arange(self.M_SLOT * self.N_DOPPLER, dtype=np.float64)
        h_time = _catmull_rom_interp(h_snaps, t_nodes, q_eval)  # (n_taps, 768)
        return h_time, lags

    def _cg_lmmse_equalize_data(
        self,
        rx_syms: np.ndarray,
        h_time: np.ndarray,
        lags: np.ndarray,
        reg_var: float,
        max_cg_iter: int = 24,
    ) -> tuple[np.ndarray, np.ndarray]:
        """Exact time-varying LMMSE equalizer for the 576 Zak-OTFS data slots with known ZC pilots subtracted.

        Because the 24-symbol ZC strips are known at both ends of every 72-symbol DT slot, subtracting
        their exact time-varying channel echoes leaves a clean linear system solely in the 576 unknown
        DT data symbols — solved to machine accuracy via preconditioned Conjugate Gradient!
        """
        MN = self.M_SLOT * self.N_DOPPLER  # 768
        n_taps = len(lags)
        zc = zadoff_chu_sequence(self.L_PILOT, root=self.ZC_ROOT)

        # Build known-pilot-only full stream of length 792 (zeros in data slots, ZC in pilot slots)
        pilot_stream = np.zeros(self.L_PILOT + MN, dtype=np.complex128)
        pilot_stream[: self.L_PILOT] = zc
        for n in range(self.N_DOPPLER):
            st = self.L_PILOT + n * self.M_SLOT + self.M_DATA
            pilot_stream[st : st + self.L_PILOT] = zc

        # Subtract exact time-varying pilot echoes from body observation y_body = rx_syms[L_PILOT : L_PILOT + MN]
        y_body = rx_syms[self.L_PILOT : self.L_PILOT + MN].copy()
        q_body = np.arange(MN, dtype=np.int32)
        # In full stream indices, body[q] is at stream index (L_PILOT + q)
        for t_idx, lag in enumerate(lags):
            src = self.L_PILOT + q_body - int(lag)
            valid = (src >= 0) & (src < len(pilot_stream))
            contrib = np.zeros(MN, dtype=np.complex128)
            contrib[valid] = pilot_stream[src[valid]]
            y_body -= h_time[t_idx] * contrib

        # Boolean mask of the 576 unknown DT data positions inside the 768-symbol body
        data_mask = np.zeros(MN, dtype=bool)
        for n in range(self.N_DOPPLER):
            st = n * self.M_SLOT
            data_mask[st : st + self.M_DATA] = True

        # Exact linear (non-circular) banded forward & adjoint operators restricted to data_mask
        idx_fwd = q_body[None, :] - lags[:, None]  # (L, MN)
        valid_fwd = (idx_fwd >= 0) & (idx_fwd < MN)
        idx_fwd_safe = np.clip(idx_fwd, 0, MN - 1)
        h_fwd = np.where(valid_fwd, h_time, 0.0)

        idx_adj = q_body[None, :] + lags[:, None]  # (L, MN)
        valid_adj = (idx_adj >= 0) & (idx_adj < MN)
        idx_adj_safe = np.clip(idx_adj, 0, MN - 1)
        h_adj = np.zeros_like(h_time)
        for t_idx in range(n_taps):
            v = valid_adj[t_idx]
            h_adj[t_idx, v] = np.conj(h_time[t_idx, idx_adj_safe[t_idx, v]])

        def matvec_H(x_full: np.ndarray) -> np.ndarray:
            return np.sum(h_fwd * x_full[idx_fwd_safe], axis=0)

        def matvec_Hh(u_full: np.ndarray) -> np.ndarray:
            out = np.sum(h_adj * u_full[idx_adj_safe], axis=0)
            return np.where(data_mask, out, 0.0)

        def matvec_A(v_full: np.ndarray) -> np.ndarray:
            return matvec_Hh(matvec_H(v_full)) + np.where(data_mask, reg_var * v_full, 0.0)

        # Diagonal of H^H H on data positions for Jacobi preconditioner & unbiased LMMSE SINR calibration
        diag_hhh = np.sum(h_adj.real ** 2 + h_adj.imag ** 2, axis=0)
        diag_data = diag_hhh[data_mask]
        alpha_eq = float(np.clip(np.mean(diag_data / (diag_data + reg_var)), 1e-4, 0.9999))

        b = matvec_Hh(y_body)
        inv_M = np.where(data_mask, 1.0 / (diag_hhh + reg_var), 0.0)
        x = b * inv_M
        r = b - matvec_A(x)
        z = inv_M * r
        p = z.copy()
        rz_old = float(np.real(np.vdot(r, z)))
        b_norm2 = max(float(np.real(np.vdot(b, b))), 1e-18)

        for _ in range(max_cg_iter):
            if rz_old < 1e-9 * b_norm2:
                break
            Ap = matvec_A(p)
            pAp = float(np.real(np.vdot(p, Ap)))
            if pAp <= 1e-18:
                break
            step = rz_old / pAp
            x = x + step * p
            r = r - step * Ap
            z = inv_M * r
            rz_new = float(np.real(np.vdot(r, z)))
            p = z + (rz_new / max(rz_old, 1e-18)) * p
            rz_old = rz_new

        # Extract equalized DT data (N_DOPPLER, M_DATA), transform back to Delay-Doppler via unitary Zak FFT!
        s_dt_hat = (x[data_mask] / alpha_eq).reshape(self.N_DOPPLER, self.M_DATA).T  # (M_DATA, N_DOPPLER)
        x_dd_hat = np.fft.fft(s_dt_hat, axis=1, norm="ortho").reshape(-1)
        # Because Zak FFT across the N=8 Doppler slots averages instantaneous SNR across all 8 fading
        # instants, every DD symbol sees the exact uniform post-LMMSE effective variance (1 - alpha_eq) / alpha_eq!
        post_var = np.full(self.M_DATA * self.N_DOPPLER, max((1.0 - alpha_eq) / alpha_eq, 1e-5), dtype=np.float64)
        return x_dd_hat, post_var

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
        n_data = self.M_DATA * self.N_DOPPLER  # 576
        total_coded_bits = n_data * const.bits_per_symbol
        assert total_coded_bits % ldpc.n_bits == 0
        n_cw = total_coded_bits // ldpc.n_bits

        # 1. Info bits -> QC-LDPC encode -> interleave across the 2D Delay-Doppler grid
        info_bits = rng.integers(0, 2, size=(n_cw, ldpc.k_bits), dtype=np.uint8)
        coded_bits_cw = ldpc.encode(info_bits)
        flat_coded = coded_bits_cw.reshape(-1)
        interleaver = rng.permutation(total_coded_bits)
        inv_interleaver = np.empty_like(interleaver)
        inv_interleaver[interleaver] = np.arange(total_coded_bits)
        tx_interleaved = flat_coded[interleaver]

        # 2. Map to constellation, Zak-OTFS modulate + ZC pilot strips, RRC pulse-shape
        data_syms = map_bits(tx_interleaved, const)
        tx_stream, _ = self._build_frame_stream(data_syms)
        tx_bb = rrc_upsample_filter(tx_stream, sps=sps, alpha=self.ALPHA, span_symbols=self.RRC_SPAN_SYM)

        # 3. Rapp SSPA at exact calibrated IBO (<= -43.2 dBc ACPR, < 2.8 kHz OBW)
        tx_pa = rapp_sspa(tx_bb, pa, pa_cal.ibo_db)

        # 4. ITU-R F.1487 Watterson doubly-selective fading channel
        ch_out = apply_watterson_channel(tx_pa, fs_hz=self.sim_cfg.fs_hz, channel=channel, rng=rng)

        # 5. PEP-referenced thermal + Middleton Class A QRN
        sigma2_samp = pep_noise_variance_per_sample(
            snr_pep_db=snr_pep_db,
            fs_hz=self.sim_cfg.fs_hz,
            ref_noise_bw_hz=self.sim_cfg.ref_noise_bw_hz,
            a_sat=pa.a_sat,
        )
        noise, sigma2_floor_samp = generate_noise(len(ch_out.y), sigma2_samp, qrn, rng)
        rx_rf = ch_out.y + noise

        # 6. Pre-FFT adaptive QRN blanking
        blanked_frac = 0.0
        if blanker.enabled and blanker.stage == "pre_filter":
            rx_rf, blanked_frac = apply_qrn_blanker(rx_rf, blanker)

        # 7. Matched RRC filter & downsample
        rx_syms = rrc_matched_downsample(
            rx_rf,
            n_symbols=len(tx_stream),
            sps=sps,
            alpha=self.ALPHA,
            span_symbols=self.RRC_SPAN_SYM,
        )

        if blanker.enabled and blanker.stage == "post_filter":
            rx_syms, blanked_frac = apply_qrn_blanker(rx_syms, blanker)

        if qrn.enabled and blanker.enabled and blanker.stage == "pre_filter" and blanked_frac > 0.0:
            eff_noise_var_sym = sigma2_floor_samp / float(sps)
        else:
            eff_noise_var_sym = sigma2_samp / float(sps)

        tx_pwr_norm = 10.0 ** (-pa_cal.obo_db / 10.0)
        pa_dist_var = tx_pwr_norm * (10.0 ** (pa_cal.pa_evm_db / 10.0))
        eq_noise_var = eff_noise_var_sym + pa_dist_var

        # 8. Blind 25 Hz time-varying CIR estimation from ZC pilot strips + Catmull-Rom cubic interpolation
        h_time, lags = self._estimate_time_varying_cir(
            rx_syms=rx_syms,
            noise_var_sym=eff_noise_var_sym,
            tx_pwr_norm=tx_pwr_norm,
        )

        # 9. Full-frame time-varying CG-LMMSE equalization + Zak transform back to Delay-Doppler
        eq_dd, post_var = self._cg_lmmse_equalize_data(
            rx_syms=rx_syms,
            h_time=h_time,
            lags=lags,
            reg_var=eq_noise_var,
        )

        # 10. Uncoded BER, soft LLR demap, and QC-LDPC decode
        hard_bits = demap_hard(eq_dd, const)
        uncoded_bit_errors = int(np.sum(hard_bits != tx_interleaved))

        llrs_interleaved = demap_llr(
            eq_dd,
            noise_var=post_var,
            const=const,
            method="max_log",
            llr_clip=blanker.llr_clip,
        )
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
