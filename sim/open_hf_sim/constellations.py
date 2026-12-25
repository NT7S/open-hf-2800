"""Constellations (pi/2-BPSK, PSK, DVB-S2-style APSK, Gray QAM) and soft LLR demapping."""

from __future__ import annotations

from dataclasses import dataclass
from functools import lru_cache
import numpy as np


@dataclass(frozen=True)
class Constellation:
    """Unit-average-energy complex constellation with bit labeling."""

    name: str
    bits_per_symbol: int
    points: np.ndarray  # shape (M,), complex128, mean(|p|^2) == 1.0
    bit_labels: np.ndarray  # shape (M, m), uint8 in {0, 1}
    pi2_rotate: bool = False  # True for pi/2-BPSK

    @property
    def order(self) -> int:
        return int(self.points.shape[0])

    @property
    def peak_to_avg_power_db(self) -> float:
        p_peak = float(np.max(np.abs(self.points) ** 2))
        p_avg = float(np.mean(np.abs(self.points) ** 2))
        return 10.0 * np.log10(p_peak / p_avg)


def _gray_code(n: int) -> np.ndarray:
    idx = np.arange(n, dtype=np.int32)
    return idx ^ (idx >> 1)


def _int_to_bits(vals: np.ndarray, width: int) -> np.ndarray:
    shifts = np.arange(width - 1, -1, -1, dtype=np.int32)
    return ((vals[:, None] >> shifts[None, :]) & 1).astype(np.uint8)


def _optimize_quadrant_labels(pts_q0: np.ndarray, n_bits: int, seed: int = 17) -> np.ndarray:
    """Deterministic greedy pairwise swap to minimize nearest-neighbor Hamming distance."""
    m = len(pts_q0)
    # Build initial labeling sorted by (radius, angle) with Gray code
    order = np.lexsort((np.angle(pts_q0), np.round(np.abs(pts_q0), 6)))
    labels = np.empty(m, dtype=np.int32)
    gray = _gray_code(m)
    labels[order] = gray

    # Distance weights emphasizing closest neighbors
    d2 = np.abs(pts_q0[:, None] - pts_q0[None, :]) ** 2
    np.fill_diagonal(d2, np.inf)
    d2_min = float(np.min(d2))
    # Exponential kernel emphasizing nearest and second-nearest neighbors
    w = np.exp(-d2 / (1.5 * d2_min))
    np.fill_diagonal(w, 0.0)

    # Precompute popcount table
    popcnt = np.array([bin(i).count("1") for i in range(1 << n_bits)], dtype=np.float64)

    def cost(lbl: np.ndarray) -> float:
        hd = popcnt[lbl[:, None] ^ lbl[None, :]]
        return float(np.sum(w * hd))

    # Deterministic hill climbing (2-opt swaps)
    improved = True
    passes = 0
    while improved and passes < 8:
        improved = False
        passes += 1
        for i in range(m):
            for j in range(i + 1, m):
                li, lj = labels[i], labels[j]
                # Delta cost for swapping i and j
                hd_old = popcnt[li ^ labels] * w[i] + popcnt[lj ^ labels] * w[j]
                hd_new = popcnt[lj ^ labels] * w[i] + popcnt[li ^ labels] * w[j]
                # Exclude self-pair (i,j) which has symmetric Hamming distance
                delta = float(np.sum(hd_new - hd_old)) - (
                    (popcnt[lj ^ li] - popcnt[li ^ li]) * w[i, i]
                    + (popcnt[li ^ lj] - popcnt[lj ^ lj]) * w[j, j]
                )
                # Simpler exact check on affected rows/cols:
                if delta < -1e-12:
                    labels[i], labels[j] = lj, li
                    improved = True
    return labels


def _build_quadrant_apsk(
    name: str,
    bits_per_symbol: int,
    ring_counts: tuple[int, ...],
    ring_radii: tuple[float, ...],
    phase_offsets: tuple[float, ...] | None = None,
) -> Constellation:
    """Build quadrant-symmetric concentric APSK with Gray quadrant bits + optimized intra-quadrant bits."""
    # Each ring count must be divisible by 4 for exact 4-fold symmetry
    q0_points: list[complex] = []
    for r_idx, (cnt, rad) in enumerate(zip(ring_counts, ring_radii)):
        assert cnt % 4 == 0, f"Ring count {cnt} must be divisible by 4"
        per_q = cnt // 4
        if phase_offsets is not None:
            off = phase_offsets[r_idx]
        else:
            off = (np.pi / 2.0) / (2.0 * per_q)
        for k in range(per_q):
            ang = off + k * (np.pi / 2.0) / per_q
            q0_points.append(rad * np.exp(1j * ang))

    pts_q0 = np.array(q0_points, dtype=np.complex128)
    intra_bits = bits_per_symbol - 2
    q0_lbl = _optimize_quadrant_labels(pts_q0, intra_bits)

    # Mirror into 4 quadrants so reflections across I and Q axes change only 1 quadrant bit (exact Gray!)
    # Q0 (+I,+Q): qbits = 00 -> z
    # Q1 (-I,+Q): qbits = 01 -> -conj(z)  (reflect across Q axis)
    # Q2 (-I,-Q): qbits = 11 -> -z        (reflect across both)
    # Q3 (+I,-Q): qbits = 10 -> conj(z)   (reflect across I axis)
    q_transforms = [
        (0b00, pts_q0),
        (0b01, -np.conj(pts_q0)),
        (0b11, -pts_q0),
        (0b10, np.conj(pts_q0)),
    ]

    M = 1 << bits_per_symbol
    points = np.empty(M, dtype=np.complex128)
    for qbits, qpts in q_transforms:
        idx = (qbits << intra_bits) | q0_lbl
        points[idx] = qpts

    # Normalize to exact unit average energy
    points /= np.sqrt(np.mean(np.abs(points) ** 2))
    bit_labels = _int_to_bits(np.arange(M, dtype=np.int32), bits_per_symbol)
    return Constellation(name=name, bits_per_symbol=bits_per_symbol, points=points, bit_labels=bit_labels)


def _build_square_qam(name: str, bits_per_symbol: int) -> Constellation:
    """Exact Gray-labeled square QAM (M = 4, 16, 64)."""
    assert bits_per_symbol % 2 == 0
    half = bits_per_symbol // 2
    side = 1 << half
    levels = np.arange(-(side - 1), side, 2, dtype=np.float64)
    gray = _gray_code(side)
    M = 1 << bits_per_symbol
    points = np.empty(M, dtype=np.complex128)
    for i_idx in range(side):
        for q_idx in range(side):
            sym_idx = (int(gray[i_idx]) << half) | int(gray[q_idx])
            points[sym_idx] = levels[i_idx] + 1j * levels[q_idx]
    points /= np.sqrt(np.mean(np.abs(points) ** 2))
    bit_labels = _int_to_bits(np.arange(M, dtype=np.int32), bits_per_symbol)
    return Constellation(name=name, bits_per_symbol=bits_per_symbol, points=points, bit_labels=bit_labels)


def _build_cross_qam(name: str, bits_per_symbol: int) -> Constellation:
    """Quadrant-symmetric cross-QAM (32-QAM: 6x6 minus 4 corners; 128-QAM: 12x12 minus 16 corners)."""
    assert bits_per_symbol in (5, 7)
    if bits_per_symbol == 5:
        # Q0 of 6x6 minus corner (5,5): 9 - 1 = 8 points
        coords = [(i, q) for i in (1, 3, 5) for q in (1, 3, 5) if not (i == 5 and q == 5)]
    else:
        # Q0 of 12x12 minus 2x2 corner {(9,9),(9,11),(11,9),(11,11)}: 36 - 4 = 32 points
        coords = [
            (i, q)
            for i in (1, 3, 5, 7, 9, 11)
            for q in (1, 3, 5, 7, 9, 11)
            if not (i >= 9 and q >= 9)
        ]

    pts_q0 = np.array([complex(i, q) for i, q in coords], dtype=np.complex128)
    intra_bits = bits_per_symbol - 2
    q0_lbl = _optimize_quadrant_labels(pts_q0, intra_bits)

    q_transforms = [
        (0b00, pts_q0),
        (0b01, -np.conj(pts_q0)),
        (0b11, -pts_q0),
        (0b10, np.conj(pts_q0)),
    ]
    M = 1 << bits_per_symbol
    points = np.empty(M, dtype=np.complex128)
    for qbits, qpts in q_transforms:
        idx = (qbits << intra_bits) | q0_lbl
        points[idx] = qpts

    points /= np.sqrt(np.mean(np.abs(points) ** 2))
    bit_labels = _int_to_bits(np.arange(M, dtype=np.int32), bits_per_symbol)
    return Constellation(name=name, bits_per_symbol=bits_per_symbol, points=points, bit_labels=bit_labels)


@lru_cache(maxsize=32)
def get_constellation(name: str) -> Constellation:
    """Return a cached, unit-average-power Constellation by canonical name."""
    key = name.lower().strip()
    if key == "bpsk":
        pts = np.array([1.0 + 0.0j, -1.0 + 0.0j], dtype=np.complex128)
        return Constellation("bpsk", 1, pts, np.array([[0], [1]], dtype=np.uint8), pi2_rotate=False)

    if key in ("pi2_bpsk", "pi/2-bpsk", "pi2-bpsk"):
        pts = np.array([1.0 + 0.0j, -1.0 + 0.0j], dtype=np.complex128)
        return Constellation("pi2_bpsk", 1, pts, np.array([[0], [1]], dtype=np.uint8), pi2_rotate=True)

    if key == "qpsk":
        return _build_square_qam("qpsk", 2)

    if key == "8psk":
        gray = _gray_code(8)
        pts = np.empty(8, dtype=np.complex128)
        for k in range(8):
            pts[gray[k]] = np.exp(1j * (2.0 * np.pi * k / 8.0 + np.pi / 8.0))
        return Constellation("8psk", 3, pts, _int_to_bits(np.arange(8, dtype=np.int32), 3))

    if key == "16apsk":
        # DVB-S2 4+12 rings (gamma = 2.85, optimal around R=3/4)
        return _build_quadrant_apsk("16apsk", 4, (4, 12), (1.0, 2.85))

    if key == "32apsk":
        # DVB-S2 4+12+16 rings (gamma1 = 2.72, gamma2 = 4.87)
        return _build_quadrant_apsk("32apsk", 5, (4, 12, 16), (1.0, 2.72, 4.87))

    if key == "64apsk":
        # Concentric 4+12+20+28 rings (uniformly spaced radial density)
        return _build_quadrant_apsk("64apsk", 6, (4, 12, 20, 28), (1.0, 2.65, 4.35, 6.10))

    if key == "128apsk":
        # Concentric 8+16+24+32+48 rings (32 pts/quadrant)
        return _build_quadrant_apsk("128apsk", 7, (8, 16, 24, 32, 48), (1.0, 2.15, 3.35, 4.65, 6.20))

    if key == "16qam":
        return _build_square_qam("16qam", 4)

    if key == "32qam":
        return _build_cross_qam("32qam", 5)

    if key == "64qam":
        return _build_square_qam("64qam", 6)

    if key == "128qam":
        return _build_cross_qam("128qam", 7)

    raise ValueError(f"Unknown constellation: {name!r}")


def map_bits(bits: np.ndarray, const: Constellation, start_index: int = 0) -> np.ndarray:
    """Map binary array of length (..., N_sym * m) to complex symbols."""
    m = const.bits_per_symbol
    bits_arr = np.asarray(bits, dtype=np.uint8)
    orig_shape = bits_arr.shape[:-1]
    n_bits = bits_arr.shape[-1]
    assert n_bits % m == 0, f"Bit length {n_bits} not divisible by m={m}"
    n_sym = n_bits // m
    grouped = bits_arr.reshape(*orig_shape, n_sym, m)
    weights = (1 << np.arange(m - 1, -1, -1, dtype=np.int32))
    idx = np.sum(grouped * weights, axis=-1)
    syms = const.points[idx].copy()
    if const.pi2_rotate:
        # Rotate odd symbol indices by +pi/2 (j) to avoid origin zero crossings
        phase_idx = (np.arange(n_sym) + start_index) & 1
        rot = np.where(phase_idx == 1, 1j, 1.0 + 0.0j)
        syms = syms * rot
    return syms


def demap_hard(symbols: np.ndarray, const: Constellation, start_index: int = 0) -> np.ndarray:
    """Hard-decision nearest-neighbor demapper returning uint8 bits."""
    syms = np.asarray(symbols, dtype=np.complex128)
    if const.pi2_rotate:
        n_sym = syms.shape[-1]
        phase_idx = (np.arange(n_sym) + start_index) & 1
        derot = np.where(phase_idx == 1, -1j, 1.0 + 0.0j)
        syms = syms * derot
    orig_shape = syms.shape[:-1]
    flat = syms.reshape(-1)
    d2 = np.abs(flat[:, None] - const.points[None, :]) ** 2
    idx = np.argmin(d2, axis=1)
    bits = const.bit_labels[idx]
    return bits.reshape(*orig_shape, syms.shape[-1] * const.bits_per_symbol)


def demap_llr(
    symbols: np.ndarray,
    noise_var: np.ndarray | float,
    const: Constellation,
    start_index: int = 0,
    method: str = "max_log",
    llr_clip: float = 20.0,
) -> np.ndarray:
    """Compute bit LLRs: LLR(b) = log( P(b=0|y) / P(b=1|y) ).

    Positive LLR favors bit 0, negative LLR favors bit 1.
    noise_var is the total complex noise variance E[|n|^2] = 2*sigma_1D^2.
    """
    syms = np.asarray(symbols, dtype=np.complex128)
    if const.pi2_rotate:
        n_sym = syms.shape[-1]
        phase_idx = (np.arange(n_sym) + start_index) & 1
        derot = np.where(phase_idx == 1, -1j, 1.0 + 0.0j)
        syms = syms * derot

    orig_shape = syms.shape[:-1]
    n_sym = syms.shape[-1]
    m = const.bits_per_symbol

    flat_y = syms.reshape(-1)
    nvar = np.broadcast_to(np.asarray(noise_var, dtype=np.float64), syms.shape).reshape(-1)
    nvar = np.maximum(nvar, 1e-9)

    # Fast exact path for BPSK / pi2-BPSK: LLR = 2 * Re(y) / (noise_var / 2) = 4 * Re(y) / noise_var
    # Wait: p(y|s) = (1/(pi*N0)) * exp(-|y - s|^2 / N0)
    # log p(y|+1)/p(y|-1) = (|y+1|^2 - |y-1|^2)/N0 = 4 * Re(y) / N0.
    if m == 1:
        llr = (4.0 * np.real(flat_y) / nvar).reshape(*orig_shape, n_sym)
        if llr_clip > 0:
            np.clip(llr, -llr_clip, llr_clip, out=llr)
        return llr

    # General exact log-MAP or max-log over all M points
    # Metric: -|y - s_k|^2 / nvar
    diff = flat_y[:, None] - const.points[None, :]
    metric = -(diff.real ** 2 + diff.imag ** 2) / nvar[:, None]

    llrs = np.empty((flat_y.shape[0], m), dtype=np.float64)
    for b in range(m):
        mask0 = const.bit_labels[:, b] == 0
        mask1 = ~mask0
        m0 = metric[:, mask0]
        m1 = metric[:, mask1]
        if method == "log_map":
            max0 = np.max(m0, axis=1, keepdims=True)
            max1 = np.max(m1, axis=1, keepdims=True)
            l0 = max0[:, 0] + np.log(np.sum(np.exp(m0 - max0), axis=1))
            l1 = max1[:, 0] + np.log(np.sum(np.exp(m1 - max1), axis=1))
            llrs[:, b] = l0 - l1
        else:
            llrs[:, b] = np.max(m0, axis=1) - np.max(m1, axis=1)

    if llr_clip > 0:
        np.clip(llrs, -llr_clip, llr_clip, out=llrs)
    return llrs.reshape(*orig_shape, n_sym * m)


def demap_llr_max_log_apriori(
    symbols: np.ndarray,
    noise_var: np.ndarray | float,
    apriori_llrs: np.ndarray,
    const: Constellation,
    start_index: int = 0,
    llr_clip: float = 20.0,
) -> np.ndarray:
    """Extrinsic max-log BICM-ID demapper using a-priori bit LLRs from the previous turbo pass.

    Incorporates sibling-bit a-priori log-probabilities into each symbol metric for `m >= 3`
    (`8-PSK` / `16..128-APSK`) and subtracts `L_a(b)` so only extrinsic information feeds the
    next LDPC pass. Falls back to `demap_llr` for `m <= 2` (matches Rust).
    """
    m = const.bits_per_symbol
    if m <= 2:
        return demap_llr(symbols, noise_var=noise_var, const=const, start_index=start_index, method="max_log", llr_clip=llr_clip)

    syms = np.asarray(symbols, dtype=np.complex128)
    orig_shape = syms.shape[:-1]
    n_sym = syms.shape[-1]
    if const.pi2_rotate:
        idx = np.arange(start_index, start_index + n_sym)
        syms = syms * np.where((idx & 1) == 1, -1j, 1.0 + 0j)
    flat_y = syms.reshape(-1)
    nvar_raw = np.broadcast_to(np.asarray(noise_var, dtype=np.float64), syms.shape).reshape(-1)
    bad_sym = (~np.isfinite(flat_y.real)) | (~np.isfinite(flat_y.imag)) | (~np.isfinite(nvar_raw))
    safe_y = np.where(bad_sym, 0.0 + 0.0j, flat_y)
    nvar = np.maximum(np.where(bad_sym, 1.0, nvar_raw), 1e-9)
    la_raw = np.asarray(apriori_llrs, dtype=np.float64).reshape(flat_y.shape[0], m)
    la = np.clip(np.where(np.isfinite(la_raw), la_raw, 0.0), -12.0, 12.0)

    # Symbol a-priori metric: sum_j (+0.5*la_j if bit_j == 0 else -0.5*la_j)
    # bit_labels is (M, m) in {0, 1}; sign is +0.5 for 0, -0.5 for 1 -> 0.5 - bit_labels
    bit_signs = 0.5 - const.bit_labels.astype(np.float64)  # (M, m)
    ap_metric = la @ bit_signs.T  # (N, M)

    diff = safe_y[:, None] - const.points[None, :]
    metric = -(diff.real ** 2 + diff.imag ** 2) / nvar[:, None] + ap_metric

    llrs = np.empty((flat_y.shape[0], m), dtype=np.float64)
    for b in range(m):
        mask0 = const.bit_labels[:, b] == 0
        mask1 = ~mask0
        llrs[:, b] = (np.max(metric[:, mask0], axis=1) - np.max(metric[:, mask1], axis=1)) - la[:, b]

    if np.any(bad_sym):
        llrs[bad_sym, :] = 0.0
    llrs = np.where(np.isfinite(llrs), llrs, 0.0)
    if llr_clip > 0:
        np.clip(llrs, -llr_clip, llr_clip, out=llrs)
    return llrs.reshape(*orig_shape, n_sym * m)


def soft_symbols_from_llrs(
    llrs: np.ndarray,
    const: Constellation,
    start_index: int = 0,
) -> tuple[np.ndarray, np.ndarray]:
    """Compute soft symbol mean E[x] and variance Var(x) from bit LLRs for Turbo-FDE.

    LLR convention: L(b) = log(P(b=0) / P(b=1)).
    """
    m = const.bits_per_symbol
    arr = np.asarray(llrs, dtype=np.float64)
    orig_shape = arr.shape[:-1]
    n_sym = arr.shape[-1] // m
    clipped = np.clip(arr.reshape(-1, m), -20.0, 20.0)

    if m == 1:
        # P(0) - P(1) = tanh(L / 2)
        mean = np.tanh(0.5 * clipped[:, 0]).astype(np.complex128)
        var = np.maximum(1.0 - np.abs(mean) ** 2, 1e-6)
    else:
        # Log-probabilities of each bit:
        # log P(b=0) = -log(1 + exp(-L)), log P(b=1) = -log(1 + exp(L))
        # Use stable log-sigmoid
        log_p0 = -np.logaddexp(0.0, -clipped)  # (N, m)
        log_p1 = -np.logaddexp(0.0, clipped)  # (N, m)
        # Symbol log prob: sum_b (mask0 * log_p0 + mask1 * log_p1)
        b_lbl = const.bit_labels.astype(np.float64)  # (M, m)
        log_ps = log_p0 @ (1.0 - b_lbl).T + log_p1 @ b_lbl.T  # (N, M)
        log_ps -= np.max(log_ps, axis=1, keepdims=True)
        ps = np.exp(log_ps)
        ps /= np.sum(ps, axis=1, keepdims=True)

        mean = ps @ const.points
        e_abs2 = ps @ (np.abs(const.points) ** 2)
        var = np.maximum(e_abs2 - np.abs(mean) ** 2, 1e-6)

    mean = mean.reshape(*orig_shape, n_sym)
    var = var.reshape(*orig_shape, n_sym)

    if const.pi2_rotate:
        phase_idx = (np.arange(n_sym) + start_index) & 1
        rot = np.where(phase_idx == 1, 1j, 1.0 + 0.0j)
        mean = mean * rot

    return mean, var
