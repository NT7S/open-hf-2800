"""PyInstaller entrypoint for the bundled Windows `ohf-daemon.exe`."""

from __future__ import annotations

import multiprocessing
import os
import sys

# #36: cap OpenBLAS/OpenMP/MKL worker threads before anything can import NumPy. The daemon's
# matrices are tiny, and spinning BLAS workers starve the RX scanner on 2-core Windows laptops.
# (open_hf_l2/__init__.py applies the same defaults; this keeps the frozen exe explicit.)
for _var in ("OPENBLAS_NUM_THREADS", "OMP_NUM_THREADS", "MKL_NUM_THREADS"):
    os.environ.setdefault(_var, (os.environ.get("OHF_BLAS_THREADS") or "1").strip() or "1")


def main() -> int:
    multiprocessing.freeze_support()

    # Upstream help/log output includes UTF-8 symbols (e.g. section sign, em-dash).
    # Reconfigure stdio so redirected pipes and non-UTF-8 Windows consoles never fail.
    for stream in (sys.stdout, sys.stderr):
        if stream is not None and hasattr(stream, "reconfigure"):
            try:
                stream.reconfigure(encoding="utf-8", errors="replace")
            except Exception:
                pass

    from open_hf_l2.cli import cli_daemon

    return cli_daemon()


if __name__ == "__main__":
    raise SystemExit(main())
