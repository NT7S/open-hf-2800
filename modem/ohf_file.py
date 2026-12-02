#!/usr/bin/env python3
"""Direct script wrapper for `ohf-file` (open-hf-2800 Profile 1 Resumable File Transfer)."""

from pathlib import Path
import sys

_THIS_DIR = Path(__file__).resolve().parent
if str(_THIS_DIR) not in sys.path:
    sys.path.insert(0, str(_THIS_DIR))

from open_hf_l2.cli import cli_file as main, pack_file_stream_payload, unpack_file_stream_payload  # noqa: E402

__all__ = ["main", "pack_file_stream_payload", "unpack_file_stream_payload"]


if __name__ == "__main__":
    raise SystemExit(main())
