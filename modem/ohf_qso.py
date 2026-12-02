#!/usr/bin/env python3
"""Direct script wrapper for `ohf-qso` (open-hf-2800 Async Rapid QSO / POTA / SOTA / Contest Client)."""

from pathlib import Path
import sys

_THIS_DIR = Path(__file__).resolve().parent
if str(_THIS_DIR) not in sys.path:
    sys.path.insert(0, str(_THIS_DIR))

from open_hf_l2.qso_cli import cli_qso as main  # noqa: E402


if __name__ == "__main__":
    raise SystemExit(main())
