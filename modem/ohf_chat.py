#!/usr/bin/env python3
"""Direct script wrapper for `ohf-chat` (open-hf-2800 Profile 1 Interactive HF Chat)."""

from pathlib import Path
import sys

_THIS_DIR = Path(__file__).resolve().parent
if str(_THIS_DIR) not in sys.path:
    sys.path.insert(0, str(_THIS_DIR))

from open_hf_l2.cli import cli_chat as main  # noqa: E402


if __name__ == "__main__":
    raise SystemExit(main())
