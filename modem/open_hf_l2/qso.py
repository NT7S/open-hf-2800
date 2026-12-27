"""Structured Rapid QSO (StreamID.QSO = 10), ADIF Logging, and APRS TNC2 (StreamID.APRS = 11) codecs.

Designed for POTA/SOTA activations, HF contesting, and APRS/telemetry iGates:
  - StreamID.RAW_CQ (0): Raw free-form UTF-8 text (e.g. 'CQ POTA US-1234', '599 OR', 'TU 73 🌲')
  - StreamID.QSO   (10): Compact CBOR structured QSO exchanges that stay within a single LDPC
    codeword (10..28 bytes at N1..N3 / G2..G4) and support single-burst 'TU <prev> / NOW <next>'
    pipelining plus deterministic ADIF logging.
  - StreamID.APRS  (11): Verbatim APRS TNC2 info payloads with zero CBOR wrapper tax for HF iGates.
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from .cbor_codec import cbor_dumps, cbor_loads


# Compact integer stage codes keep CBOR QSO frames tiny (often 8-18 bytes total!)
STAGE_NAME_TO_ID: dict[str, int] = {
    "CQ": 0,
    "CALL": 1,
    "EXCH": 2,
    "REXCH": 3,
    "TU": 4,
    "TUNEXT": 5,
    "AGN": 6,
    "QRL": 7,
}
STAGE_ID_TO_NAME: dict[int, str] = {v: k for k, v in STAGE_NAME_TO_ID.items()}

# Single-codeword L2 v2 (`0x32`) DGRAM user payload capacity (after 22B DGRAM header + 4B CRC-32 = 26B overhead):
#   max(0, k_bits // 8 - 26) bytes:
#     R=1/3 (k=192 -> 24B):  0 B (G0, G1 -> 2 CW fits 22 B)
#     R=1/2 (k=288 -> 36B): 10 B (N1, G2)
#     R=2/3 (k=384 -> 48B): 22 B (N2, G3)
#     R=3/4 (k=432 -> 54B): 28 B (N3, G4, G5)
#     R=5/6 (k=480 -> 60B): 34 B (G6, G7)
_GEAR_1CW_BYTES: dict[str, int] = {
    "G0": 0,
    "G1": 0,
    "G1H": 0,
    "N0": 0,
    "N1": 10,
    "N1H": 28,
    "G2": 10,
    "N2": 22,
    "N2H": 22,
    "G3": 22,
    "N3": 28,
    "N4": 22,
    "N5": 34,
    "G4": 28,
    "G5": 28,
    "G6": 34,
    "G7": 34,
}


def gear_1cw_user_bytes(gear_id: str) -> int:
    """Return max UTF-8 / binary user payload bytes fitting inside a single LDPC codeword for a DGRAM."""
    return _GEAR_1CW_BYTES.get(gear_id.upper(), 10)


@dataclass(frozen=True)
class QsoMessage:
    """Compact structured rapid QSO / POTA / SOTA / Contest message (StreamID.QSO = 10)."""

    stage: str = "CQ"          # CQ, CALL, EXCH, REXCH, TU, TUNEXT, AGN, QRL
    exchange: str = ""         # e.g. '599 OR', '599 042', 'CN85'
    tu_call: str = ""          # Optional previous callsign for single-burst 'TU <prev> / NOW <dst>'
    ref: str = ""              # Optional POTA/SOTA/contest reference (e.g. 'US-1234', 'W7O/WV-001')
    snr_db: int | None = None  # Optional integer measured SNR report in dB
    rec_gear: str = ""         # Optional recommended return gear (e.g. 'N2', 'G3')
    note: str = ""             # Optional short UTF-8 note/emoji (e.g. '73 🌲')

    def to_compact_dict(self) -> dict[str, Any]:
        st = self.stage.strip().upper()
        d: dict[str, Any] = {"m": STAGE_NAME_TO_ID.get(st, st)}
        if self.exchange:
            d["x"] = self.exchange
        if self.tu_call:
            d["u"] = self.tu_call.strip().upper()
        if self.ref:
            d["r"] = self.ref.strip().upper()
        if self.snr_db is not None:
            d["s"] = int(round(self.snr_db))
        if self.rec_gear:
            d["g"] = self.rec_gear.strip().upper()
        if self.note:
            d["n"] = self.note
        return d

    @classmethod
    def from_compact_dict(cls, d: dict[str, Any]) -> "QsoMessage":
        raw_m = d.get("m", 0)
        if isinstance(raw_m, int):
            stage = STAGE_ID_TO_NAME.get(raw_m, f"ST{raw_m}")
        else:
            stage = str(raw_m).upper()
        snr_raw = d.get("s")
        return cls(
            stage=stage,
            exchange=str(d.get("x", "")),
            tu_call=str(d.get("u", "")).upper(),
            ref=str(d.get("r", "")).upper(),
            snr_db=int(snr_raw) if snr_raw is not None else None,
            rec_gear=str(d.get("g", "")).upper(),
            note=str(d.get("n", "")),
        )


def pack_qso_cbor(msg: QsoMessage) -> bytes:
    """Serialize QsoMessage into compact CBOR bytes for StreamID.QSO (10)."""
    return cbor_dumps(msg.to_compact_dict())


def unpack_qso_cbor(raw: bytes) -> QsoMessage:
    """Deserialize compact CBOR bytes from StreamID.QSO (10) into QsoMessage."""
    obj = cbor_loads(raw)
    if not isinstance(obj, dict):
        raise ValueError("StreamID.QSO payload must decode to a CBOR map")
    return QsoMessage.from_compact_dict(obj)


def format_qso_human(msg: QsoMessage, dst: str = "") -> str:
    """Format a structured QsoMessage cleanly for human display."""
    parts: list[str] = []
    if msg.stage == "TUNEXT" and msg.tu_call:
        parts.append(f"TU {msg.tu_call} | NOW {dst}".strip())
    elif msg.stage == "CQ":
        parts.append("CQ")
    elif msg.stage == "CALL":
        parts.append("DE")
    else:
        parts.append(msg.stage)
    if msg.ref:
        parts.append(msg.ref)
    if msg.exchange:
        parts.append(msg.exchange)
    if msg.snr_db is not None:
        parts.append(f"{msg.snr_db:+d}dB")
    if msg.rec_gear:
        parts.append(f"[{msg.rec_gear}]")
    if msg.note:
        parts.append(msg.note)
    return " ".join(parts).strip()


# ----------------------------------------------------------------------
# ADIF 3.1.x Logging (POTA / SOTA / Contest / Casual)
# ----------------------------------------------------------------------

_HF_BANDS_HZ: tuple[tuple[str, float, float], ...] = (
    ("160m", 1_800_000.0, 2_000_000.0),
    ("80m", 3_500_000.0, 4_000_000.0),
    ("60m", 5_300_000.0, 5_410_000.0),
    ("40m", 7_000_000.0, 7_300_000.0),
    ("30m", 10_100_000.0, 10_150_000.0),
    ("20m", 14_000_000.0, 14_350_000.0),
    ("17m", 18_068_000.0, 18_168_000.0),
    ("15m", 21_000_000.0, 21_450_000.0),
    ("12m", 24_890_000.0, 24_990_000.0),
    ("10m", 28_000_000.0, 29_700_000.0),
    ("6m", 50_000_000.0, 54_000_000.0),
)


def freq_hz_to_band(freq_hz: float | None) -> str:
    """Map RF frequency in Hz to standard ADIF band string (e.g. '20m'), or '' if unknown."""
    if freq_hz is None or freq_hz <= 0.0:
        return ""
    for band, lo, hi in _HF_BANDS_HZ:
        if lo <= freq_hz <= hi:
            return band
    return ""


def _adif_field(tag: str, val: str) -> str:
    s = str(val)
    if not s:
        return ""
    # ADIF field length is character count in UTF-8/ASCII
    return f"<{tag.upper()}:{len(s)}>{s} "


def format_adif_record(
    call: str,
    rst_sent: str = "599",
    rst_rcvd: str = "599",
    freq_hz: float | None = None,
    submode: str = "OHF500",
    my_call: str = "",
    my_grid: str = "",
    their_grid: str = "",
    my_sig: str = "",
    my_sig_info: str = "",
    sig: str = "",
    sig_info: str = "",
    comment: str = "",
    when_utc: datetime | None = None,
) -> str:
    """Format one ADIF 3.1.x QSO record line (UTC timestamp, POTA/SOTA MY_SIG/SIG aware)."""
    dt = when_utc.astimezone(timezone.utc) if when_utc is not None else datetime.now(timezone.utc)
    parts: list[str] = [
        _adif_field("CALL", call.strip().upper()),
        _adif_field("QSO_DATE", dt.strftime("%Y%m%d")),
        _adif_field("TIME_ON", dt.strftime("%H%M%S")),
        _adif_field("MODE", "DATA"),
        _adif_field("SUBMODE", submode.upper()),
        _adif_field("RST_SENT", rst_sent),
        _adif_field("RST_RCVD", rst_rcvd),
    ]
    if freq_hz and freq_hz > 0:
        parts.append(_adif_field("FREQ", f"{freq_hz / 1e6:.6f}"))
        band = freq_hz_to_band(freq_hz)
        if band:
            parts.append(_adif_field("BAND", band))
    if my_call:
        parts.append(_adif_field("STATION_CALLSIGN", my_call.strip().upper()))
        parts.append(_adif_field("OPERATOR", my_call.strip().upper()))
    if my_grid:
        parts.append(_adif_field("MY_GRIDSQUARE", my_grid.strip()))
    if their_grid:
        parts.append(_adif_field("GRIDSQUARE", their_grid.strip()))
    if my_sig:
        parts.append(_adif_field("MY_SIG", my_sig.strip().upper()))
    if my_sig_info:
        parts.append(_adif_field("MY_SIG_INFO", my_sig_info.strip().upper()))
    if sig:
        parts.append(_adif_field("SIG", sig.strip().upper()))
    if sig_info:
        parts.append(_adif_field("SIG_INFO", sig_info.strip().upper()))
    if comment:
        parts.append(_adif_field("COMMENT", comment.strip()))
    return "".join(parts) + "<EOR>\n"


def append_adif_log(path: Path | str, record: str) -> Path:
    """Append an ADIF record to path, creating the ADIF header if the file is new."""
    p = Path(path)
    p.parent.mkdir(parents=True, exist_ok=True)
    is_new = not p.exists() or p.stat().st_size == 0
    with p.open("a", encoding="utf-8") as fp:
        if is_new:
            fp.write("Generated by open-hf-2800 ohf-qso\n<ADIF_VER:5>3.1.4 <PROGRAMID:11>open-hf-2800 <EOH>\n")
        fp.write(record)
    return p


# ----------------------------------------------------------------------
# APRS TNC2 Helper (StreamID.APRS = 11)
# ----------------------------------------------------------------------

def format_aprs_tnc2(
    src_call: str,
    info_payload: bytes | str,
    tocall: str = "APOHF1",
    igate_call: str = "",
) -> str:
    """Format a received StreamID.APRS payload as a standard APRS-IS TNC2 packet line."""
    info = info_payload.decode("utf-8", errors="replace") if isinstance(info_payload, bytes) else str(info_payload)
    info = info.replace("\r", "").replace("\n", "")
    path = f"qAR,{igate_call.strip().upper()}" if igate_call else "TCPIP*"
    return f"{src_call.strip().upper()}>{tocall.strip().upper()},{path}:{info}"
