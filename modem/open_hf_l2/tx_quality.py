"""Transmitter cleanliness check from the EVM that peers report on our bursts (docs/13-spectrum-results.md).

Distortion that splatters outside the 2.8 kHz channel also adds error inside it, which the receiving modem measures as
EVM and sends back in every SACK. Noise, fading and the receiver's own limits only make EVM worse, so a good report
proves the transmitter is clean, while a poor one proves nothing.

Bench and model results: splatter (dBc per adjacent 2.8 kHz channel) = EVM - offset, where the offset was 9 dB on an
IC-7300 and 5.5 to 7.7 dB in distortion models (deep clipping gives the smallest). With the 5.5 dB worst case, a report
of -26 dB or better means splatter of -31.5 dBc or better, which keeps G1-G7 inside 2,800 Hz with margin.
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
import math
import threading
from typing import Any

CLEAN_EVM_DB = -26.0
"""A peer-reported EVM this good or better confirms the transmitter is clean, on any radio."""

POOR_EVM_DB = -20.0
"""If no report has ever been better than this, the transmitter may be too distorted (or every link was weak)."""

MIN_REPORTS_FOR_HINT = 10
"""Strong-path reports needed before suggesting the operator check drive level, so weak links don't raise a false alarm."""

STRONG_SNR_FOR_HINT_DB = 20.0
"""Minimum peer-reported SNR (dB) before a poor-EVM report counts toward the distortion warning."""

MIN_SNR_EVM_DIVERGENCE_DB = 3.5
"""Minimum (snr_db + evm_db) divergence (dB) on a strong report before attributing poor EVM to TX distortion."""

# EVM is only comparable across the wide 2400 Bd gears; the narrow gears' figures differ and their 500 Hz limit
# needs its own calibration.
WIDE_GEARS = frozenset({"G1", "G2", "G3", "G4", "G5", "G6", "G7"})


@dataclass
class _Best:
    evm_db: float
    peer: str | None
    gear_id: str
    utc: str


class TxQualityMonitor:
    """Tracks the best EVM peers have reported for our wide-gear bursts. Thread-safe."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._best: _Best | None = None
        self._reports = 0
        self._strong_reports = 0

    def record(
        self,
        evm_db: float | None,
        gear_id: str,
        peer: str | None = None,
        snr_db: float | None = None,
    ) -> bool:
        """Add one peer report for a burst we sent in `gear_id`. Returns True if this report first confirms the TX."""
        if evm_db is None or gear_id not in WIDE_GEARS:
            return False
        evm = float(evm_db)
        # SACKs carry EVM in 0.5 dB steps clamped to -64..+63.5 dB; 0 or above means "not measured"
        if not -64.0 < evm < 0.0:
            return False
        if snr_db is None:
            counts_as_strong = False
        else:
            snr = float(snr_db)
            counts_as_strong = (
                math.isfinite(snr)
                and snr >= STRONG_SNR_FOR_HINT_DB
                and (snr + evm) >= MIN_SNR_EVM_DIVERGENCE_DB
            )
        with self._lock:
            was_confirmed = self._best is not None and self._best.evm_db <= CLEAN_EVM_DB
            self._reports += 1
            if counts_as_strong:
                self._strong_reports += 1
            if self._best is None or evm < self._best.evm_db:
                utc = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
                self._best = _Best(evm, peer, gear_id, utc)
            return not was_confirmed and self._best.evm_db <= CLEAN_EVM_DB

    def status(self) -> dict[str, Any]:
        """State for get_status(): 'confirmed', 'not_confirmed' or 'no_reports', with the best report and a hint."""
        with self._lock:
            best, n, n_strong = self._best, self._reports, self._strong_reports
        if best is None:
            return {
                "state": "no_reports",
                "reports": 0,
                "strong_reports": 0,
                "best_evm_db": None,
                "poor_suspected": False,
                "hint": None,
            }
        confirmed = best.evm_db <= CLEAN_EVM_DB
        poor_suspected = (not confirmed) and (n_strong >= MIN_REPORTS_FOR_HINT) and (best.evm_db > POOR_EVM_DB)
        out: dict[str, Any] = {
            "state": "confirmed" if confirmed else "not_confirmed",
            "reports": n,
            "strong_reports": n_strong,
            "best_evm_db": round(best.evm_db, 1),
            "best_peer": best.peer,
            "best_gear": best.gear_id,
            "best_utc": best.utc,
            "poor_suspected": poor_suspected,
            "hint": None,
        }
        if not confirmed:
            if poor_suspected:
                out["hint"] = (
                    f"No peer has measured your signal better than {POOR_EVM_DB:.0f} dB EVM despite strong SNR "
                    f"(>= {STRONG_SNR_FOR_HINT_DB:.0f} dB). Your transmitter may be distorting: lower the radio's "
                    "drive (USB MOD level) or check for RF feedback."
                )
            else:
                out["hint"] = (
                    f"Not yet confirmed (needs a peer report of {CLEAN_EVM_DB:.0f} dB EVM or better). Work a strong "
                    "station, or receive your own signal into a dummy load on a second receiver."
                )
        return out
