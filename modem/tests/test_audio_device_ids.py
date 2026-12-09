"""Both device lists the GUI uses must hand it stable "name, host API" ids, never bare indices.

fix2 only changed `ohf-daemon --list-devices-json`; once the modem was running, the GUI's
Refresh Devices (and the refresh after connecting) asked the LIST_AUDIO API command, which
still returned `id = "<index>"`. Picking a device then saved a number.
"""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

_ROOT = Path(__file__).resolve().parents[2]
for _p in (_ROOT / "modem", _ROOT / "bench", _ROOT / "sim", Path(__file__).resolve().parent):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

import types

import pytest

from fake_sd import DEVICES, HOSTAPIS  # noqa: E402
from open_hf_l2.api_server import L2ApiClient, L2ApiServer  # noqa: E402
from open_hf_l2.audio_devices import audio_device_lists  # noqa: E402
from open_hf_l2.link_engine import OpenHFLinkEngine  # noqa: E402
from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub  # noqa: E402

cp = Path(__file__).resolve().parent / "fake_sd.py"


@pytest.fixture()
def fake_sounddevice(monkeypatch: pytest.MonkeyPatch) -> None:
    sd = types.ModuleType("sounddevice")
    devs = [
        {"name": n, "hostapi": h, "max_input_channels": i, "max_output_channels": o, "default_samplerate": 48000.0}
        for n, h, i, o in DEVICES
    ]
    sd.query_devices = lambda *_a, **_k: devs
    sd.query_hostapis = lambda *_a, **_k: HOSTAPIS
    sd.default = types.SimpleNamespace(device=(1, 6))
    monkeypatch.setitem(sys.modules, "sounddevice", sd)


def _assert_stable(entries: list[dict], direction: str) -> None:
    assert entries, f"no {direction} devices listed"
    for e in entries:
        assert e["hostapi"], e
        assert e["id"] == f"{e['name']}, {e['hostapi']}", f"{direction} id is not stable: {e}"
        assert isinstance(e["index"], int)


def test_list_devices_json_uses_stable_ids() -> None:
    code = (
        "import sys; sys.path[:0] = %r\n"
        "from fake_sd import install; install()\n"
        "from open_hf_l2.cli import cli_daemon as main\n"
        "sys.argv = ['ohf-daemon', '--list-devices-json']\n"
        "sys.exit(main())\n"
    ) % [str(_ROOT / "modem"), str(_ROOT / "bench"), str(_ROOT / "sim"), str(Path(__file__).resolve().parent)]
    out = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=60)
    assert out.returncode == 0, out.stderr
    data = json.loads(out.stdout.strip().splitlines()[-1])
    _assert_stable(data["inputs"], "input")
    _assert_stable(data["outputs"], "output")


def test_list_audio_api_uses_stable_ids(fake_sounddevice: None) -> None:
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=20.0), seed=5)
    eng = OpenHFLinkEngine("N0CALL", hub.register("N0CALL"), initial_gear="G4")
    api = L2ApiServer(eng, host="127.0.0.1", port=0)
    api.start()
    try:
        resp = L2ApiClient("127.0.0.1", api.bound_port).send_cmd({"cmd": "LIST_AUDIO"})
    finally:
        api.stop()
    assert resp["ok"], resp
    _assert_stable(resp["inputs"], "input")
    _assert_stable(resp["outputs"], "output")
    rx1 = [e for e in resp["inputs"] if e["name"].startswith("DAX Audio RX 1") and e["hostapi"] == "Windows WASAPI"]
    assert rx1 and rx1[0]["id"] == "DAX Audio RX 1 (FlexRadio DAX Audio), Windows WASAPI"


def test_split_in_out_same_name_stay_stable_while_same_dir_duplicates_keep_index() -> None:
    devs = [
        # Separate input and output endpoints sharing (name, hostapi): unique per direction -> stable IDs.
        {"name": "USB Audio CODEC", "hostapi": 0, "max_input_channels": 2, "max_output_channels": 0, "default_samplerate": 48000.0},
        {"name": "USB Audio CODEC", "hostapi": 0, "max_input_channels": 0, "max_output_channels": 2, "default_samplerate": 48000.0},
        # Two identical USB capture devices on WASAPI: ambiguous by name -> keep global PortAudio indices 2 and 3.
        {"name": "Microphone (USB Audio CODEC)", "hostapi": 1, "max_input_channels": 2, "max_output_channels": 0, "default_samplerate": 48000.0},
        {"name": "Microphone (USB Audio CODEC)", "hostapi": 1, "max_input_channels": 2, "max_output_channels": 0, "default_samplerate": 48000.0},
    ]
    ins, outs = audio_device_lists(devs, ["MME", "Windows WASAPI"], default_in=0, default_out=1)
    assert ins[0]["id"] == "USB Audio CODEC, MME"
    assert outs[0]["id"] == "USB Audio CODEC, MME"
    assert [ins[1]["id"], ins[2]["id"]] == ["2", "3"]
    assert [ins[1]["index"], ins[2]["index"]] == [2, 3]


def test_list_audio_api_surfaces_probe_errors(monkeypatch: pytest.MonkeyPatch) -> None:
    sd = types.ModuleType("sounddevice")

    def boom(*_a, **_k):
        raise OSError("PortAudio not initialized: Error querying host API")

    sd.query_devices = boom
    sd.query_hostapis = boom
    monkeypatch.setitem(sys.modules, "sounddevice", sd)
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=20.0), seed=5)
    eng = OpenHFLinkEngine("N0CALL", hub.register("N0CALL"), initial_gear="G4")
    api = L2ApiServer(eng, host="127.0.0.1", port=0)
    api.start()
    try:
        resp = L2ApiClient("127.0.0.1", api.bound_port).send_cmd({"cmd": "LIST_AUDIO"})
    finally:
        api.stop()
    assert resp["ok"] is False, resp
    assert "PortAudio not initialized" in resp["error"]
    assert resp["inputs"] == [] and resp["outputs"] == []
