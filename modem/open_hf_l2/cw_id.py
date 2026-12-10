"""Raised-cosine audio Morse (CW) Station ID generator (47 CFR § 97.119(b)(1)).

Generates clean, key-click-free 48 kHz mono audio Morse code at <= 20 WPM
(default 18 WPM, 750 Hz tone) so stations can transmit an audible CW ID at
the end of a QSO (disconnect) or on 10-minute periodic § 97.119 expiry.
"""

from __future__ import annotations

import numpy as np

# International Morse Code table (ITU-R M.1677-1) covering callsigns, portable
# indicators ('/'), and common amateur prosigns/text.
MORSE_TABLE: dict[str, str] = {
    "A": ".-",
    "B": "-...",
    "C": "-.-.",
    "D": "-..",
    "E": ".",
    "F": "..-.",
    "G": "--.",
    "H": "....",
    "I": "..",
    "J": ".---",
    "K": "-.-",
    "L": ".-..",
    "M": "--",
    "N": "-.",
    "O": "---",
    "P": ".--.",
    "Q": "--.-",
    "R": ".-.",
    "S": "...",
    "T": "-",
    "U": "..-",
    "V": "...-",
    "W": ".--",
    "X": "-..-",
    "Y": "-.--",
    "Z": "--..",
    "0": "-----",
    "1": ".----",
    "2": "..---",
    "3": "...--",
    "4": "....-",
    "5": ".....",
    "6": "-....",
    "7": "--...",
    "8": "---..",
    "9": "----.",
    "/": "-..-.",
    "-": "-....-",
}

CW_ID_DEFAULT_WPM: float = 18.0
CW_ID_MIN_WPM: float = 5.0
CW_ID_MAX_WPM: float = 20.0  # 47 CFR § 97.119(b)(1) maximum CW ID speed
CW_ID_DEFAULT_TONE_HZ: float = 750.0
CW_ID_DEFAULT_AMPLITUDE: float = 0.35


def cw_callsign_text(callsign: str, prefix: str = "DE") -> str:
    """Format a legal CW station ID string, stripping any numeric `-SSID` suffix.

    Example: ``'NT7S-1'`` -> ``'DE NT7S'``.
    """
    raw = str(callsign or "").strip().upper()
    if "-" in raw:
        base, suffix = raw.rsplit("-", 1)
        if suffix.isdigit() and base:
            raw = base
    cleaned = "".join(ch for ch in raw if ch in MORSE_TABLE)
    if not cleaned:
        raise ValueError(f"Cannot build CW ID from callsign {callsign!r}")
    pfx = "".join(ch for ch in str(prefix or "").strip().upper() if ch in MORSE_TABLE or ch == " ").strip()
    return f"{pfx} {cleaned}" if pfx else cleaned


def generate_cw_audio(
    text: str,
    *,
    fs_hz: float = 48000.0,
    tone_hz: float = CW_ID_DEFAULT_TONE_HZ,
    wpm: float = CW_ID_DEFAULT_WPM,
    amplitude: float = CW_ID_DEFAULT_AMPLITUDE,
    rise_ms: float = 6.0,
    lead_ms: float = 40.0,
    tail_ms: float = 40.0,
) -> np.ndarray:
    """Synthesize a key-click-free raised-cosine CW audio waveform (float64 mono).

    Uses standard PARIS timing (`dot = 1.2 / wpm` seconds) with speed clamped to
    ``[5, 20]`` WPM to comply with 47 CFR § 97.119(b)(1).
    """
    fs = float(fs_hz)
    if fs <= 0.0:
        raise ValueError("fs_hz must be positive")
    tone = float(np.clip(float(tone_hz), 300.0, 2400.0))
    speed = float(np.clip(float(wpm), CW_ID_MIN_WPM, CW_ID_MAX_WPM))
    amp = float(np.clip(float(amplitude), 0.05, 0.90))

    dot_sec = 1.2 / speed
    dot_n = max(1, int(round(dot_sec * fs)))
    dash_n = 3 * dot_n
    intra_gap_n = dot_n
    char_gap_n = 3 * dot_n
    word_gap_n = 7 * dot_n
    rise_n = max(1, min(dot_n // 2, int(round((max(1.0, float(rise_ms)) / 1000.0) * fs))))
    lead_n = max(0, int(round((max(0.0, float(lead_ms)) / 1000.0) * fs)))
    tail_n = max(0, int(round((max(0.0, float(tail_ms)) / 1000.0) * fs)))

    ramp_up = 0.5 * (1.0 - np.cos(np.pi * np.arange(rise_n, dtype=np.float64) / float(rise_n)))
    ramp_dn = ramp_up[::-1]

    def _element_env(length_n: int) -> np.ndarray:
        env = np.ones(length_n, dtype=np.float64)
        r = min(rise_n, length_n // 2)
        if r > 0:
            env[:r] = ramp_up[:r]
            env[-r:] = ramp_dn[-r:]
        return env

    dot_env = _element_env(dot_n)
    dash_env = _element_env(dash_n)
    intra_zeros = np.zeros(intra_gap_n, dtype=np.float64)
    char_zeros = np.zeros(char_gap_n, dtype=np.float64)
    word_zeros = np.zeros(word_gap_n, dtype=np.float64)

    words = [w for w in str(text or "").strip().upper().split() if w]
    segs: list[np.ndarray] = []
    if lead_n > 0:
        segs.append(np.zeros(lead_n, dtype=np.float64))

    emitted_any_word = False
    for word in words:
        chars = [MORSE_TABLE[ch] for ch in word if ch in MORSE_TABLE]
        if not chars:
            continue
        if emitted_any_word:
            segs.append(word_zeros)
        emitted_any_word = True
        for ci, code in enumerate(chars):
            if ci > 0:
                segs.append(char_zeros)
            for ei, sym in enumerate(code):
                if ei > 0:
                    segs.append(intra_zeros)
                segs.append(dot_env if sym == "." else dash_env)

    if not emitted_any_word:
        raise ValueError(f"CW text {text!r} contains no valid Morse characters")

    if tail_n > 0:
        segs.append(np.zeros(tail_n, dtype=np.float64))

    envelope = np.concatenate(segs)
    t = np.arange(len(envelope), dtype=np.float64) / fs
    return (amp * envelope * np.sin(2.0 * np.pi * tone * t)).astype(np.float64)
