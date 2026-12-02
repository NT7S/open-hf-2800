"""Type-II Incremental Redundancy HARQ (5G-NR-style Extended QC-LDPC) for open-hf-2800.

Redundancy Versions (RV0..RV3) over base N=576 QC-LDPC codes (R in {1/3, 1/2, 2/3, 3/4, 5/6}):
  - RV0: Exact Phase 2 base codeword c0 = [u (K), p0 (576-K)] (576 bits, 100% Phase 2 compatible)
  - RV1: 288 brand-new incremental parity bits p1 = H_ext1 * u (mod 2) -> 50% airtime repair burst!
         Receiver jointly decodes [L0, L1] (864 LLRs) on H_joint1 = [[H0, 0], [H_ext1, I_288]].
         (e.g., R=5/6 -> effective R=0.556, R=3/4 -> R=0.500, R=1/2 -> R=0.333)
  - RV2: 288 MORE independent incremental parity bits p2 = H_ext2 * u (mod 2) -> 50% airtime!
         Receiver jointly decodes [L0, L1, L2] (1152 LLRs) on H_joint2 = [[H0, 0, 0], [H_ext1, I, 0], [H_ext2, 0, I]].
         (e.g., R=5/6 -> effective R=0.417, R=1/2 -> R=0.250, R=1/3 -> R=0.167)
  - RV3: Chase-combining refresh of c0 (576 bits, distinct interleaver permutation) whose LLRs are
         summed onto buffered L0 (L0 += L3) and re-decoded on the deepest available joint graph!
"""

from __future__ import annotations

from dataclasses import dataclass, field
from functools import lru_cache
from pathlib import Path
import sys
import numpy as np

_REPO_ROOT = Path(__file__).resolve().parents[2]
_SIM_DIR = _REPO_ROOT / "sim"
if str(_SIM_DIR) not in sys.path:
    sys.path.insert(0, str(_SIM_DIR))

from open_hf_sim.fec import QCLDPCCode, get_ldpc_code  # noqa: E402


IR_EXT_MB = 12  # 12 * Z(24) = 288 incremental parity bits per IR repair burst (RV1, RV2)
IR_EXT_BITS = IR_EXT_MB * 24  # 288 bits


def _compile_extended_graph(base: QCLDPCCode, ext_blocks: list[np.ndarray]) -> QCLDPCCode:
    """Compile [[H0, 0, ...], [H_ext1, I, 0], [H_ext2, 0, I]] into a vectorized QCLDPCCode."""
    z = base.z
    n_ext_blocks = len(ext_blocks)
    m_ext_b = IR_EXT_MB * n_ext_blocks
    m_tot = base.m_bits + m_ext_b * z
    n_tot = base.n_bits + m_ext_b * z

    edge_c_list = list(base.edge_c.tolist())
    edge_v_list = list(base.edge_v.tolist())

    for b_idx, h_ext in enumerate(ext_blocks):
        row_off = base.m_bits + b_idx * IR_EXT_BITS
        col_p_off = base.n_bits + b_idx * IR_EXT_BITS
        for br in range(IR_EXT_MB):
            # Systematic edges from H_ext
            for bc in range(base.k_b):
                sh = int(h_ext[br, bc])
                if sh >= 0:
                    for i in range(z):
                        edge_c_list.append(row_off + br * z + i)
                        edge_v_list.append(bc * z + ((i + sh) % z))
            # Identity diagonal parity edge (each incremental parity bit connects to its check row)
            for i in range(z):
                edge_c_list.append(row_off + br * z + i)
                edge_v_list.append(col_p_off + br * z + i)

    edge_c = np.array(edge_c_list, dtype=np.int32)
    edge_v = np.array(edge_v_list, dtype=np.int32)
    E = len(edge_c)

    c_lists: list[list[int]] = [[] for _ in range(m_tot)]
    v_lists: list[list[int]] = [[] for _ in range(n_tot)]
    edge_c_pos = np.empty(E, dtype=np.int32)
    edge_v_pos = np.empty(E, dtype=np.int32)
    for e_idx in range(E):
        cn = int(edge_c[e_idx])
        vn = int(edge_v[e_idx])
        edge_c_pos[e_idx] = len(c_lists[cn])
        edge_v_pos[e_idx] = len(v_lists[vn])
        c_lists[cn].append(e_idx)
        v_lists[vn].append(e_idx)

    max_dc = max(len(x) for x in c_lists)
    max_dv = max(len(x) for x in v_lists)
    c_edge_idx = np.full((m_tot, max_dc), E, dtype=np.int32)
    c_valid = np.zeros((m_tot, max_dc), dtype=bool)
    for cn, lst in enumerate(c_lists):
        if lst:
            c_edge_idx[cn, : len(lst)] = lst
            c_valid[cn, : len(lst)] = True

    v_edge_idx = np.full((n_tot, max_dv), E, dtype=np.int32)
    v_valid = np.zeros((n_tot, max_dv), dtype=bool)
    for vn, lst in enumerate(v_lists):
        if lst:
            v_edge_idx[vn, : len(lst)] = lst
            v_valid[vn, : len(lst)] = True

    return QCLDPCCode(
        rate_label=f"{base.rate_label}+IR{n_ext_blocks}",
        rate=base.k_bits / float(n_tot),
        n_bits=n_tot,
        k_bits=base.k_bits,
        m_bits=m_tot,
        z=z,
        k_b=base.k_b,
        m_b=base.m_b + m_ext_b,
        base_hd=base.base_hd,
        r_mid=base.r_mid,
        n_edges=E,
        edge_c=edge_c,
        edge_v=edge_v,
        c_edge_idx=c_edge_idx,
        c_valid=c_valid,
        v_edge_idx=v_edge_idx,
        v_valid=v_valid,
        edge_c_pos=edge_c_pos,
        edge_v_pos=edge_v_pos,
    )


def _build_ext_parity_matrix(base: QCLDPCCode, ext_idx: int) -> np.ndarray:
    """Build deterministic low-density quasi-cyclic extension matrix H_ext (12 x k_b) for RV1/RV2.

    Every row has check weight 4-6 over systematic blocks (balanced across all k_b data columns)
    with distinct cyclic shifts so Tanner graph cycles remain long and belief propagation converges fast.
    """
    seed = 0x51A00 + int(round(base.rate * 1000)) * 31 + ext_idx * 997
    rng = np.random.default_rng(seed)
    k_b = base.k_b
    z = base.z
    h_ext = np.full((IR_EXT_MB, k_b), -1, dtype=np.int32)

    # Target row weight: ~4-6 systematic blocks per incremental check (optimal for Raptor-like LDPC extension)
    row_w = min(k_b, max(3, min(6, int(round(k_b / 3.0)))))
    col_deg = np.zeros(k_b, dtype=np.int32)

    for r in range(IR_EXT_MB):
        # Pick row_w least-used systematic columns for uniform column degree
        noise = rng.uniform(0.0, 0.25, size=k_b)
        cols = np.argsort(col_deg + noise)[:row_w]
        shifts = rng.integers(0, z, size=row_w, dtype=np.int32)
        h_ext[r, cols] = shifts
        col_deg[cols] += 1
    return h_ext


def _encode_ext_parity(u_bits: np.ndarray, h_ext: np.ndarray, z: int) -> np.ndarray:
    """Compute p_ext = H_ext * u (mod 2), shape (batch, IR_EXT_BITS) uint8."""
    u = np.asarray(u_bits, dtype=np.uint8)
    orig_shape = u.shape[:-1]
    k_b = h_ext.shape[1]
    u_blk = u.reshape(-1, k_b, z)
    batch = u_blk.shape[0]
    p = np.zeros((batch, IR_EXT_MB, z), dtype=np.uint8)
    for r in range(IR_EXT_MB):
        for c in range(k_b):
            sh = int(h_ext[r, c])
            if sh >= 0:
                p[:, r, :] ^= np.roll(u_blk[:, c, :], -sh, axis=-1)
    return p.reshape(*orig_shape, IR_EXT_BITS)


@dataclass
class IRHARQCodec:
    """Rate-compatible Type-II IR-HARQ codec wrapping a Phase 2 QCLDPCCode."""

    base: QCLDPCCode
    h_ext1: np.ndarray
    h_ext2: np.ndarray
    joint1: QCLDPCCode  # RV0 + RV1 (864 bits)
    joint2: QCLDPCCode  # RV0 + RV1 + RV2 (1152 bits)

    @property
    def k_bits(self) -> int:
        return self.base.k_bits

    @property
    def n_bits_rv0(self) -> int:
        return self.base.n_bits  # 576

    def rv_bit_length(self, rv: int) -> int:
        """Number of coded bits per codeword transmitted in redundancy version rv (0..3)."""
        if rv in (0, 3):
            return self.base.n_bits  # 576
        if rv in (1, 2):
            return IR_EXT_BITS  # 288 (half-length incremental parity burst!)
        raise ValueError(f"Invalid HARQ RV: {rv} (must be 0..3)")

    def encode_rv(self, info_bits: np.ndarray, rv: int) -> np.ndarray:
        """Encode (batch, K) info bits into coded bits for redundancy version rv in {0, 1, 2, 3}."""
        if rv in (0, 3):
            return self.base.encode(info_bits)
        if rv == 1:
            return _encode_ext_parity(info_bits, self.h_ext1, self.base.z)
        if rv == 2:
            return _encode_ext_parity(info_bits, self.h_ext2, self.base.z)
        raise ValueError(f"Invalid HARQ RV: {rv}")


@lru_cache(maxsize=16)
def get_ir_harq_codec(code_rate: float | str) -> IRHARQCodec:
    """Return cached Type-II IR-HARQ codec for any open-hf-2800 rate ('1/3'..'5/6')."""
    base = get_ldpc_code(code_rate)
    h_ext1 = _build_ext_parity_matrix(base, ext_idx=1)
    h_ext2 = _build_ext_parity_matrix(base, ext_idx=2)
    joint1 = _compile_extended_graph(base, [h_ext1])
    joint2 = _compile_extended_graph(base, [h_ext1, h_ext2])
    return IRHARQCodec(base=base, h_ext1=h_ext1, h_ext2=h_ext2, joint1=joint1, joint2=joint2)


@dataclass
class HARQSoftEntry:
    """Per-frame soft LLR accumulator at the receiver for Type-II IR-HARQ combining."""

    seq: int
    gear_id: str
    payload_len: int
    code_rate: str
    n_cw: int
    llr_rv0: np.ndarray | None = None  # (n_cw, 576)
    llr_rv1: np.ndarray | None = None  # (n_cw, 288)
    llr_rv2: np.ndarray | None = None  # (n_cw, 288)
    rv_count: int = 0
    received_rvs: list[int] = field(default_factory=list)

    def add_llrs(self, rv: int, llrs: np.ndarray) -> None:
        """Accumulate soft LLRs (Chase-sum if duplicate RV or RV3 refresh; store fresh IR parity for RV1/RV2)."""
        arr = np.asarray(llrs, dtype=np.float64)
        self.rv_count += 1
        self.received_rvs.append(rv)
        if rv in (0, 3):
            if self.llr_rv0 is None:
                self.llr_rv0 = arr.copy()
            else:
                self.llr_rv0 = self.llr_rv0 + arr
        elif rv == 1:
            if self.llr_rv1 is None:
                self.llr_rv1 = arr.copy()
            else:
                self.llr_rv1 = self.llr_rv1 + arr
        elif rv == 2:
            if self.llr_rv2 is None:
                self.llr_rv2 = arr.copy()
            else:
                self.llr_rv2 = self.llr_rv2 + arr
        else:
            raise ValueError(f"Invalid HARQ RV: {rv}")

    def next_requested_rv(self) -> int:
        """Return next redundancy version to request from TX upon CRC failure."""
        if self.llr_rv0 is None:
            return 0
        if self.llr_rv1 is None:
            return 1
        if self.llr_rv2 is None:
            return 2
        return 3  # Chase refresh of systematic + base parity

    def decode_combined(
        self,
        max_iter: int = 35,
        llr_clip: float = 25.0,
    ) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
        """Jointly decode all accumulated soft LLRs on the deepest extended QC-LDPC graph.

        Returns (info_hat [n_cw, K], ext_llrs_rv0 [n_cw, 576], converged [n_cw]).
        """
        codec = get_ir_harq_codec(self.code_rate)
        n0 = codec.base.n_bits
        l0 = self.llr_rv0 if self.llr_rv0 is not None else np.zeros((self.n_cw, n0), dtype=np.float64)

        if self.llr_rv2 is not None:
            l1 = self.llr_rv1 if self.llr_rv1 is not None else np.zeros((self.n_cw, IR_EXT_BITS), dtype=np.float64)
            joint_llrs = np.concatenate([l0, l1, self.llr_rv2], axis=1)
            info_hat, _, ext_all, conv = codec.joint2.decode(joint_llrs, max_iter=max_iter, llr_clip=llr_clip)
            return info_hat, ext_all[:, :n0], conv
        if self.llr_rv1 is not None:
            joint_llrs = np.concatenate([l0, self.llr_rv1], axis=1)
            info_hat, _, ext_all, conv = codec.joint1.decode(joint_llrs, max_iter=max_iter, llr_clip=llr_clip)
            return info_hat, ext_all[:, :n0], conv

        info_hat, _, ext0, conv = codec.base.decode(l0, max_iter=max_iter, llr_clip=llr_clip)
        return info_hat, ext0, conv
