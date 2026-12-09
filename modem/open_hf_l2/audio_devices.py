"""Audio device lists with identifiers that stay the same across reboots and USB changes.

Both device listings the GUI can use (``ohf-daemon --list-devices-json`` before the
modem starts, and the ``LIST_AUDIO`` API command once it runs) go through here, so
the picker always gets the same stable ``id``.
"""

from __future__ import annotations

from typing import Any


def stable_audio_ids(devs: Any, hostapis: list[str]) -> list[str]:
    """Device identifiers that survive reboots, USB changes and PortAudio rebuilds.

    Returns ``"<name>, <host API>"`` for each device. python-sounddevice treats that
    exact string as a unique match even when the same name appears under MME,
    DirectSound and WASAPI. Falls back to the numeric index only when two devices
    share both name and host API.
    """
    full: list[str] = []
    for idx, d in enumerate(devs):
        h = int(d.get("hostapi", -1))
        api = hostapis[h] if 0 <= h < len(hostapis) else ""
        name = str(d.get("name", f"dev-{idx}"))
        full.append(f"{name}, {api}" if api else name)
    return [s if full.count(s) == 1 else str(i) for i, s in enumerate(full)]


def _direction_ids(indices: list[int], devs: Any, hostapis: list[str]) -> dict[int, str]:
    pairs: dict[int, str] = {}
    counts: dict[str, int] = {}
    for idx in indices:
        d = devs[idx]
        h = int(d.get("hostapi", -1))
        api = hostapis[h] if 0 <= h < len(hostapis) else ""
        name = str(d.get("name", f"dev-{idx}"))
        cand = f"{name}, {api}" if api else name
        pairs[idx] = cand
        counts[cand] = counts.get(cand, 0) + 1
    return {idx: (cand if counts[cand] == 1 else str(idx)) for idx, cand in pairs.items()}


def audio_device_lists(devs: Any, hostapis: list[str], default_in: int | None, default_out: int | None) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    devs_list = list(devs)
    in_idxs = [idx for idx, d in enumerate(devs_list) if int(d.get("max_input_channels", 0)) > 0]
    out_idxs = [idx for idx, d in enumerate(devs_list) if int(d.get("max_output_channels", 0)) > 0]
    in_ids = _direction_ids(in_idxs, devs_list, hostapis)
    out_ids = _direction_ids(out_idxs, devs_list, hostapis)
    inputs: list[dict[str, Any]] = []
    outputs: list[dict[str, Any]] = []
    for idx, d in enumerate(devs_list):
        h = int(d.get("hostapi", -1))
        base = {
            "name": str(d.get("name", f"dev-{idx}")),
            "hostapi": hostapis[h] if 0 <= h < len(hostapis) else None,
            "index": idx,
            "sample_rates": [int(d.get("default_samplerate", 48000))],
        }
        if idx in in_ids:
            inputs.append({**base, "id": in_ids[idx], "is_default": idx == default_in})
        if idx in out_ids:
            outputs.append({**base, "id": out_ids[idx], "is_default": idx == default_out})
    return inputs, outputs


def probe_audio_devices() -> tuple[list[dict[str, Any]], list[dict[str, Any]], str | None]:
    """Query PortAudio. Returns (inputs, outputs, error); error is None on success."""
    try:
        import sounddevice as sd

        devs = sd.query_devices()
        hostapis = [str(h.get("name", "")) for h in sd.query_hostapis()]
        try:
            default_in, default_out = sd.default.device
        except Exception:
            default_in, default_out = (-1, -1)
        inputs, outputs = audio_device_lists(devs, hostapis, default_in, default_out)
        return inputs, outputs, None
    except Exception as exc:
        return [], [], f"{type(exc).__name__}: {exc}"


def list_audio_devices() -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Query PortAudio; empty lists (and a message on stderr) if sounddevice is unavailable or fails."""
    inputs, outputs, err = probe_audio_devices()
    if err is not None:
        import sys

        print(f"[ohf-daemon] Audio device probe failed: {err}", file=sys.stderr, flush=True)
    return inputs, outputs
