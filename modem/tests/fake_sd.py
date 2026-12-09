"""Fake sounddevice module listing DAX devices the way Windows PortAudio does, for tests."""
import sys, types

HOSTAPIS = [{"name": "MME"}, {"name": "Windows DirectSound"}, {"name": "Windows WASAPI"}, {"name": "Windows WDM-KS"}]
# (name, hostapi, in_ch, out_ch) -- MME truncates names at 31 characters.
DEVICES = [
    ("Microsoft Sound Mapper - Input", 0, 2, 0),
    ("Microphone (HD Webcam C270)", 0, 1, 0),
    ("DAX RESERVED AUDIO 1 (FlexRadio", 0, 2, 0),
    ("DAX Audio RX 1 (FlexRadio DAX A", 0, 2, 0),
    ("DAX Audio RX 2 (FlexRadio DAX A", 0, 2, 0),
    ("DAX Audio TX (FlexRadio DAX Aud", 0, 0, 2),
    ("Speakers (Realtek Audio)", 1, 0, 2),
    ("DAX Audio TX (FlexRadio DAX Audio)", 1, 0, 2),
    ("Speakers (Realtek Audio)", 2, 0, 2),
    ("DAX Audio RX 1 (FlexRadio DAX Audio)", 2, 2, 0),
    ("DAX Audio TX (FlexRadio DAX Audio)", 2, 0, 2),
    ("Line (DAX Audio RX 1)", 3, 2, 0),
]

def install():
    sd = types.ModuleType("sounddevice")
    devs = [
        {"name": n, "hostapi": h, "max_input_channels": i, "max_output_channels": o, "default_samplerate": 48000.0}
        for n, h, i, o in DEVICES
    ]
    sd.query_devices = lambda *a, **k: devs
    sd.query_hostapis = lambda *a, **k: HOSTAPIS
    sd.default = types.SimpleNamespace(device=(1, 6))
    sys.modules["sounddevice"] = sd
