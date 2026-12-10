"""open-hf-2800 Phase 3 — Layer 2 IR-HARQ, ACM, Link API & Profile 1 Clients."""

import os as _os


def _cap_native_math_threads() -> None:
    """#36: pin OpenBLAS/OpenMP/MKL to one thread before NumPy loads its BLAS.

    Every daemon BLAS/LAPACK call is tiny (<= 96x96 TV-MMSE blocks), so a multi-threaded
    OpenBLAS only adds spin-waiting worker threads: on a 2-core/4-thread laptop one faded
    Wide decode burned ~2x its CPU time plus ~100 ms of idle spin, starving the real-time
    RX scanner thread. `OHF_BLAS_THREADS` overrides; explicit *_NUM_THREADS always win.
    This only has an effect if it runs before the first `import numpy` in the process.
    """
    n = (_os.environ.get("OHF_BLAS_THREADS") or "1").strip() or "1"
    for var in ("OPENBLAS_NUM_THREADS", "OMP_NUM_THREADS", "MKL_NUM_THREADS"):
        _os.environ.setdefault(var, n)


_cap_native_math_threads()

from .callsign import CallsignAddress, StationIDTracker, pack_callsign_6b, pack_callsign_8b, unpack_callsign_6b, unpack_callsign_8b
from .cbor_codec import cbor_dumps, cbor_loads, compress_payload, decompress_payload
from .frames import (
    FrameType,
    L2Frame,
    StreamID,
    SubFrame,
    pack_l2_frame,
    unpack_l2_frame,
    unpack_partial_data_burst,
)
from .qso import (
    QsoMessage,
    append_adif_log,
    format_adif_record,
    format_aprs_tnc2,
    format_qso_human,
    gear_1cw_user_bytes,
    pack_qso_cbor,
    unpack_qso_cbor,
)

__all__ = [
    "CallsignAddress",
    "StationIDTracker",
    "pack_callsign_6b",
    "unpack_callsign_6b",
    "pack_callsign_8b",
    "unpack_callsign_8b",
    "cbor_dumps",
    "cbor_loads",
    "compress_payload",
    "decompress_payload",
    "FrameType",
    "L2Frame",
    "SubFrame",
    "StreamID",
    "pack_l2_frame",
    "unpack_l2_frame",
    "unpack_partial_data_burst",
    "QsoMessage",
    "pack_qso_cbor",
    "unpack_qso_cbor",
    "format_qso_human",
    "format_adif_record",
    "append_adif_log",
    "format_aprs_tnc2",
    "gear_1cw_user_bytes",
]
