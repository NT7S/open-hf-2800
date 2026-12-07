#!/usr/bin/env python3
"""Direct script wrapper for `ohf-daemon` (open-hf-2800 Phase 3 Live Layer 2 Modem Daemon)."""

from pathlib import Path
import sys

_THIS_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _THIS_DIR.parent
for _p in (_THIS_DIR, _REPO_ROOT / "bench", _REPO_ROOT / "sim"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_l2.cli import cli_daemon as main  # noqa: E402


if __name__ == "__main__":
    raise SystemExit(main())
