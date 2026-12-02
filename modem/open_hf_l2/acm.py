"""Closed-Loop Adaptive Coding & Modulation (ACM) controller for open-hf-2800 gears G0..G7.

Maps live receiver SNR/EVM measurements + recent HARQ RV/ACK outcomes to the highest
sustainable gear with asymmetric hysteresis (fast downshift on fades/HARQ failures,
conservative upshift requiring sustained SNR margin to prevent gear-hunting).
"""

from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True)
class GearProfile:
    """Operational ACM thresholds and PHY rates for each open-hf-2800 gear."""

    gear_id: str
    narrow_mode: bool
    net_bps: int
    min_snr_db: float  # Target RV0 decode threshold on real HF/SSB channel
    upshift_snr_db: float  # Required EWMA SNR to step UP into this gear (+hysteresis)
    max_chunk_bytes: int  # Target L2 DATA payload size per burst (~0.8-1.4s airtime)


# Calibrated from Phase 1 Monte Carlo (Watterson + PA) and Phase 2 real IC-7300 -> IC-705 bench!
GEAR_LADDER: tuple[GearProfile, ...] = (
    GearProfile("G0", True,  100,   -10.0, -99.0,   48),
    GearProfile("G1", False, 600,    -2.0,   0.0,  128),
    GearProfile("G2", False, 1800,    4.5,   6.5,  256),
    GearProfile("G3", False, 3600,   10.0,  12.0,  448),
    GearProfile("G4", False, 5400,   14.5,  16.5,  640),
    GearProfile("G5", False, 7500,   18.5,  20.5,  832),
    GearProfile("G6", False, 9000,   21.5,  23.0,  960),
    GearProfile("G7", False, 10500,  24.0,  25.5, 1080),
)
GEAR_INDEX = {g.gear_id: i for i, g in enumerate(GEAR_LADDER)}


class ACMController:
    """Closed-loop ACM state machine with asymmetric hysteresis and HARQ feedback."""

    def __init__(
        self,
        initial_gear: str = "G2",
        min_gear: str = "G0",
        max_gear: str = "G7",
        allow_narrow_fallback: bool = True,
        ewma_alpha: float = 0.35,
    ) -> None:
        self.min_idx = GEAR_INDEX[min_gear] if allow_narrow_fallback else max(1, GEAR_INDEX[min_gear])
        self.max_idx = GEAR_INDEX[max_gear]
        self.current_idx = max(self.min_idx, min(self.max_idx, GEAR_INDEX[initial_gear]))
        self.ewma_alpha = float(ewma_alpha)
        self.snr_ewma_db: float | None = None
        self.evm_ewma_db: float | None = None
        self.consecutive_rv0_acks: int = 0
        self.consecutive_failures: int = 0

    @property
    def current_gear(self) -> GearProfile:
        return GEAR_LADDER[self.current_idx]

    def recommend_gear_for_snr(self, snr_db: float, evm_db: float | None = None) -> str:
        """Compute receiver-side recommended TX gear given measured link SNR & EVM."""
        # Use the more conservative of blind EstSNR and -EVM (when EVM is valid < 0)
        eff_snr = float(snr_db)
        if evm_db is not None and evm_db < -1.0:
            # Post-EQ EVM captures PA nonlinearity & hum residuals that UW SNR alone may understate
            eff_snr = min(eff_snr, -float(evm_db) + 1.5)
        best = self.min_idx
        for idx in range(self.min_idx, self.max_idx + 1):
            if eff_snr >= GEAR_LADDER[idx].upshift_snr_db:
                best = idx
        return GEAR_LADDER[best].gear_id

    def update_from_feedback(
        self,
        rx_snr_db: float | None = None,
        rx_evm_db: float | None = None,
        peer_recommended_gear: str | None = None,
        acked: bool = True,
        rv_used: int = 0,
    ) -> str:
        """Update local TX gear from peer SACK/NACK telemetry and HARQ outcome."""
        if rx_snr_db is not None:
            if self.snr_ewma_db is None:
                self.snr_ewma_db = float(rx_snr_db)
            else:
                self.snr_ewma_db = (1.0 - self.ewma_alpha) * self.snr_ewma_db + self.ewma_alpha * float(rx_snr_db)
        if rx_evm_db is not None and rx_evm_db < 0.0:
            if self.evm_ewma_db is None:
                self.evm_ewma_db = float(rx_evm_db)
            else:
                self.evm_ewma_db = (1.0 - self.ewma_alpha) * self.evm_ewma_db + self.ewma_alpha * float(rx_evm_db)

        if not acked:
            self.consecutive_rv0_acks = 0
            self.consecutive_failures += 1
            # Fast downshift on complete HARQ timeout / link drop
            step = 2 if self.consecutive_failures >= 2 else 1
            self.current_idx = max(self.min_idx, self.current_idx - step)
            return self.current_gear.gear_id

        self.consecutive_failures = 0
        if rv_used >= 2:
            # Needed RV2/RV3 repair: step down 1 gear immediately to avoid constant HARQ overhead
            self.consecutive_rv0_acks = 0
            self.current_idx = max(self.min_idx, self.current_idx - 1)
            return self.current_gear.gear_id

        if rv_used == 1:
            # Needed 1 IR repair: hold gear steady, reset upshift streak
            self.consecutive_rv0_acks = 0
            return self.current_gear.gear_id

        # Clean RV0 first-shot ACK!
        self.consecutive_rv0_acks += 1

        # Determine target index from peer recommendation or local SNR EWMA
        target_idx = self.current_idx
        if peer_recommended_gear is not None and peer_recommended_gear in GEAR_INDEX:
            target_idx = GEAR_INDEX[peer_recommended_gear]
        elif self.snr_ewma_db is not None:
            target_idx = GEAR_INDEX[self.recommend_gear_for_snr(self.snr_ewma_db, self.evm_ewma_db)]

        target_idx = max(self.min_idx, min(self.max_idx, target_idx))

        if target_idx < self.current_idx:
            # Always obey peer downshift immediately
            self.current_idx = target_idx
            self.consecutive_rv0_acks = 0
        elif target_idx > self.current_idx and self.consecutive_rv0_acks >= 2:
            # Step up conservatively (at most 1 gear per 2 clean RV0 ACKs, or +2 if huge SNR headroom >= +7 dB)
            step = 2 if (target_idx - self.current_idx >= 3 and self.snr_ewma_db is not None and self.snr_ewma_db >= GEAR_LADDER[self.current_idx + 2].upshift_snr_db + 2.0) else 1
            self.current_idx = min(target_idx, self.current_idx + step)
            self.consecutive_rv0_acks = 0

        return self.current_gear.gear_id
