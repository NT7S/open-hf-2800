"""Regression tests: CRC-valid but self-inconsistent L1 headers must be rejected, not crash the decoder.

A header whose payload_len needs more payload blocks than n_payload_blocks used to make both
BenchModem.decode_baseband and HARQPhyModem.decode_harq_baseband index past the equalized LLR
buffer (IndexError). Mirrors the Rust `ohf-phy` fix and its `inconsistent_header_is_rejected_without_panic` test.
"""

from __future__ import annotations

from contextlib import contextmanager
import dataclasses
from pathlib import Path
import sys

import numpy as np

_MODEM_DIR = Path(__file__).resolve().parents[1]
_REPO_ROOT = _MODEM_DIR.parent
for _p in (_REPO_ROOT / "sim", _REPO_ROOT / "bench", _MODEM_DIR):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

import open_hf_bench.modem as bench_modem  # noqa: E402
import open_hf_l2.phy_bridge as phy_bridge  # noqa: E402
from open_hf_bench.framing import pack_header as _real_pack_header  # noqa: E402
from open_hf_bench.modem import BenchModem, expected_payload_blocks, payload_n_data_for_gear  # noqa: E402
from open_hf_l2.phy_bridge import HARQPhyModem  # noqa: E402

MSG = b"CQ CQ DE NT7S OPEN-HF-2800 L1 V2 GOLDEN VECTOR 73"
BAD_PAYLOAD_LEN = 2000


def _pad(bb: np.ndarray) -> np.ndarray:
    z = np.zeros(2400, dtype=np.complex128)
    return np.concatenate([z, bb, z])


@contextmanager
def _header_payload_len_override(payload_len: int):
    """Make both encoders pack headers claiming `payload_len` (CRC-24Q stays valid)."""

    def bad_pack_header(hdr):
        return _real_pack_header(dataclasses.replace(hdr, payload_len=payload_len))

    # RV0 encodes through BenchModem.encode_burst, RV1..3 through HARQPhyModem's own encoder.
    saved = (bench_modem.pack_header, phy_bridge.pack_header)
    bench_modem.pack_header = bad_pack_header
    phy_bridge.pack_header = bad_pack_header
    try:
        yield
    finally:
        bench_modem.pack_header, phy_bridge.pack_header = saved


def _tampered_burst(rv: int) -> np.ndarray:
    with _header_payload_len_override(BAD_PAYLOAD_LEN):
        tx = HARQPhyModem().encode_harq_burst(MSG, gear_id="G4", callsign="NT7S-7", seq_num=42, rv=rv)
    return _pad(tx.baseband_iq)


def test_harq_phy_rejects_inconsistent_header() -> None:
    for rv in (0, 1):
        phy = HARQPhyModem()
        res = phy.decode_harq_baseband(_tampered_burst(rv), mode="wide")
        assert res.detected, rv
        assert not res.header_ok and not res.payload_ok and res.header is None, rv
        assert not phy._soft_buf, "malformed header must not touch the HARQ soft buffer"
    print("[PASS] test_harq_phy_rejects_inconsistent_header")


def test_bench_rejects_inconsistent_header() -> None:
    res = BenchModem().decode_baseband(_tampered_burst(rv=0), mode="wide")
    assert res.detected
    assert not res.header_ok and not res.payload_ok and res.header is None
    print("[PASS] test_bench_rejects_inconsistent_header")


def test_bench_reports_rv1_header_without_crashing() -> None:
    tx = HARQPhyModem().encode_harq_burst(MSG, gear_id="G4", callsign="NT7S-7", seq_num=42, rv=1)
    res = BenchModem().decode_baseband(_pad(tx.baseband_iq), mode="wide")
    assert res.header_ok and res.header is not None and res.header.rv == 1
    assert not res.payload_ok
    print("[PASS] test_bench_reports_rv1_header_without_crashing")


def test_honest_bursts_still_decode() -> None:
    tx = HARQPhyModem().encode_harq_burst(MSG, gear_id="G4", callsign="NT7S-7", seq_num=42, rv=0)
    assert BenchModem().decode_baseband(_pad(tx.baseband_iq), mode="wide").payload == MSG
    res = HARQPhyModem().decode_harq_baseband(_pad(tx.baseband_iq), mode="wide")
    assert res.payload_ok and res.payload == MSG
    print("[PASS] test_honest_bursts_still_decode")


def test_expected_payload_blocks_matches_encoder() -> None:
    phy = HARQPhyModem()
    for gid in ("G0", "G1", "G2", "G3", "G4", "G5", "G6", "G7", "N1", "N2", "N3", "N0", "N1H", "N2H", "N4", "N5"):
        gear = phy.gears[gid]
        base_n_data = phy.bench._mode_geom(gear.narrow_mode)[3]
        n_data = payload_n_data_for_gear(gid, base_n_data)
        for plen in (0, 1, 49, 300):
            for rv in range(4):
                try:
                    tx = phy.encode_harq_burst(bytes(plen), gear_id=gid, callsign="NT7S-1", seq_num=1, rv=rv)
                except ValueError:
                    continue  # payload too large for this gear
                assert tx.header.n_payload_blocks == expected_payload_blocks(gear, plen, rv, n_data), (gid, plen, rv)
    print("[PASS] test_expected_payload_blocks_matches_encoder")


if __name__ == "__main__":
    test_expected_payload_blocks_matches_encoder()
    test_honest_bursts_still_decode()
    test_harq_phy_rejects_inconsistent_header()
    test_bench_rejects_inconsistent_header()
    test_bench_reports_rv1_header_without_crashing()
    print("\nALL HEADER CONSISTENCY TESTS PASSED.")
