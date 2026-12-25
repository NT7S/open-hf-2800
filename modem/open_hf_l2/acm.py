"""Closed-Loop Adaptive Coding & Modulation (ACM) controller for open-hf-2800 gears G0..G7.

Maps live receiver SNR/EVM measurements + recent HARQ RV/ACK outcomes to the highest
sustainable gear with asymmetric hysteresis (fast downshift on fades/HARQ failures,
conservative upshift requiring sustained SNR margin to prevent gear-hunting).
"""

from __future__ import annotations

from collections import deque
from dataclasses import dataclass
import math


@dataclass(frozen=True)
class GearProfile:
    """Operational ACM thresholds, PHY rates, and burst-aggregation limits for each open-hf-2800 gear."""

    gear_id: str
    narrow_mode: bool
    net_bps: int
    min_snr_db: float  # Target RV0 decode threshold on real HF/SSB channel
    upshift_snr_db: float  # Required EWMA SNR to step UP into this gear (+hysteresis)
    max_chunk_bytes: int  # Target L2 single-subframe payload size (bytes)
    max_subframes: int = 1  # Max independently CRC-32-checked subframes per DATA_BURST (#11; ~3.5-5.5s wide, ~17.5-19.3s narrow)

    def steady_min_snr_db(self) -> float:
        """Keep-gear hysteresis floor on proven steady (non-fading AWGN/groundwave) wide channels (matches Rust)."""
        if self.narrow_mode:
            return self.min_snr_db
        return {
            "G2": 4.5,
            "G3": 9.5,
            "G4": 13.0,
            "G5": 15.8,
            "G6": 20.2,
            "G7": 23.2,
        }.get(self.gear_id, self.min_snr_db)

    def steady_upshift_snr_db(self) -> float:
        """Upshift threshold on proven steady (non-fading AWGN/groundwave) wide channels (matches Rust)."""
        if self.narrow_mode:
            return self.upshift_snr_db
        return {
            "G2": 5.5,
            "G3": 10.5,
            "G4": 13.8,
            "G5": 16.6,
            "G6": 21.0,
            "G7": 24.0,
        }.get(self.gear_id, self.upshift_snr_db)

    def steady_max_subframes(self) -> int:
        """Max subframes per DATA_BURST on proven steady wide links (~7.8-9.5 s air time, matches Rust)."""
        if self.narrow_mode:
            return self.max_subframes
        return {
            "G2": 6,
            "G3": 8,
            "G4": 9,
            "G5": 9,
            "G6": 10,
            "G7": 10,
        }.get(self.gear_id, self.max_subframes)


# Calibrated from Phase 1 Monte Carlo (Watterson + PA) and Phase 2 real IC-7300 -> IC-705 bench!
# Includes 500 Hz N1 (240 bps) between G0 (80 bps) and G1 (600 bps) to bridge the 9x weak-skywave cliff.
# Wide sessions keep short G0 (48 B) and N1 (96 B) survival bridges so brief fades recover fast;
# dedicated 500 Hz narrow sessions use NARROW_GEAR_LADDER's larger multi-subframe bursts below.
GEAR_LADDER: tuple[GearProfile, ...] = (
    GearProfile("G0", True,   80,   -10.0, -99.0,   48, 1),
    GearProfile("N1", True,  240,    -2.8,  -1.3,   96, 1),  # narrow-ladder N1 (+5.0/+6.5 dB) less 7.8 dB
    GearProfile("G1", False, 600,    -2.0,   0.0,  128, 2),
    GearProfile("G2", False, 1800,    4.5,   6.5,  256, 4),
    GearProfile("G3", False, 3600,   10.0,  12.0,  448, 4),
    GearProfile("G4", False, 5400,   14.5,  16.5,  640, 5),
    GearProfile("G5", False, 6750,   18.5,  20.5,  832, 5),
    GearProfile("G6", False, 9000,   21.5,  23.0,  960, 5),
    GearProfile("G7", False, 10500,  24.0,  25.5, 1080, 6),
)
GEAR_INDEX = {g.gear_id: i for i, g in enumerate(GEAR_LADDER)}

# Legacy 4-rung 500 Hz Narrowband ACM ladder (G0, N1..N3) used when talking to v0.5/v0.6 peers
# that do not advertise FLAG_NARROW_V2 (0x20).
NARROW_GEAR_LADDER_LEGACY: tuple[GearProfile, ...] = (
    GearProfile("G0", True,  80,  0.0, -99.0,  96, 1),
    GearProfile("N1", True, 240,  5.0,   6.5, 128, 3),
    GearProfile("N2", True, 480, 10.0,  11.5, 160, 5),
    GearProfile("N3", True, 720, 14.0,  15.5, 224, 6),
)
NARROW_GEAR_INDEX_LEGACY = {g.gear_id: i for i, g in enumerate(NARROW_GEAR_LADDER_LEGACY)}

# Full 7-rung OHF500 Phase B Narrowband ladder (G0, N0, N1, N1H, N2H, N4, N5), unlocked when
# both stations negotiate FLAG_NARROW_V2 (0x20). Strictly monotonic in SNR and PHY rate
# (80 -> 178 -> 240 -> 450 -> 762 -> 1000 -> 1500 bps) with every burst <= 19.4 s air time.
NARROW_GEAR_LADDER: tuple[GearProfile, ...] = (
    GearProfile("G0",  True,   80, -2.0, -99.0, 112, 1),
    GearProfile("N0",  True,  178,  1.5,   2.5, 152, 2),
    GearProfile("N1",  True,  240,  4.0,   5.0, 136, 3),
    GearProfile("N1H", True,  450,  7.0,   7.8, 164, 5),
    GearProfile("N2H", True,  762, 11.4,  12.2, 240, 6),
    GearProfile("N4",  True, 1000, 15.2,  16.0, 320, 6),
    GearProfile("N5",  True, 1500, 20.5,  21.5, 480, 6),
)
NARROW_GEAR_INDEX = {g.gear_id: i for i, g in enumerate(NARROW_GEAR_LADDER)}
NARROW_V2_EXT_GEARS: frozenset[str] = frozenset({"N0", "N1H", "N2H", "N4", "N5"})
ALL_GEARS_BY_ID: dict[str, GearProfile] = {
    g.gear_id: g for g in (*GEAR_LADDER, *NARROW_GEAR_LADDER_LEGACY, *NARROW_GEAR_LADDER)
}


def _effective_acm_snr(snr_db: float, evm_db: float | None, delay_spread_ms: float = 0.0) -> float:
    """Effective SNR combining UW snr_db with a fading-aware post-EQ EVM guard (matches Rust)."""
    eff_snr = float(snr_db)
    if evm_db is not None and evm_db < -1.0:
        evm_margin = 7.5 if float(delay_spread_ms) >= 0.15 else 4.0
        eff_snr = min(eff_snr, -float(evm_db) + evm_margin)
    return eff_snr


def recommend_narrow_gear_for_snr(
    snr_db: float,
    evm_db: float | None = None,
    delay_spread_ms: float = 0.0,
    extended_narrow: bool = False,
) -> str:
    """Recommend best 500 Hz Narrow gear (legacy G0..N3, or Phase B G0..N5 when extended_narrow=True)."""
    eff_snr = _effective_acm_snr(snr_db, evm_db, delay_spread_ms)
    ladder = NARROW_GEAR_LADDER if extended_narrow else NARROW_GEAR_LADDER_LEGACY
    best = ladder[0].gear_id
    for gp in ladder:
        if eff_snr >= gp.upshift_snr_db:
            best = gp.gear_id
    return best


class ACMController:
    """Closed-loop ACM state machine with asymmetric hysteresis and HARQ feedback."""

    def __init__(
        self,
        initial_gear: str = "G2",
        min_gear: str = "G0",
        max_gear: str = "G7",
        allow_narrow_fallback: bool = True,
        narrow_only: bool = False,
        ewma_alpha: float = 0.35,
    ) -> None:
        self.narrow_only = bool(narrow_only)
        self.extended_narrow = bool(
            self.narrow_only
            and (
                initial_gear in NARROW_V2_EXT_GEARS
                or min_gear in NARROW_V2_EXT_GEARS
                or max_gear in NARROW_V2_EXT_GEARS
            )
        )
        if self.narrow_only:
            self.ladder: tuple[GearProfile, ...] = (
                NARROW_GEAR_LADDER if self.extended_narrow else NARROW_GEAR_LADDER_LEGACY
            )
            self.index_map: dict[str, int] = (
                NARROW_GEAR_INDEX if self.extended_narrow else NARROW_GEAR_INDEX_LEGACY
            )
            min_g = min_gear if min_gear in self.index_map else "G0"
            max_g = max_gear if max_gear in self.index_map else self.ladder[-1].gear_id
            init_g = initial_gear if initial_gear in self.index_map else "N1"
            self.min_idx = self.index_map[min_g]
            self.max_idx = max(self.min_idx, self.index_map[max_g])
            self.current_idx = max(self.min_idx, min(self.max_idx, self.index_map[init_g]))
        else:
            self.ladder = GEAR_LADDER
            self.index_map = GEAR_INDEX
            g1_i = self.index_map["G1"]
            g2_i = self.index_map["G2"]
            raw_min = self.index_map.get(min_gear, 0)
            self.min_idx = raw_min if allow_narrow_fallback else max(g1_i, raw_min)
            self.max_idx = max(self.min_idx, self.index_map.get(max_gear, len(self.ladder) - 1))
            self.current_idx = max(self.min_idx, min(self.max_idx, self.index_map.get(initial_gear, g2_i)))
        self._configured_max_gear: str = max_gear
        self.ewma_alpha = float(ewma_alpha)
        self.snr_ewma_db: float | None = None
        self.evm_ewma_db: float | None = None
        self.consecutive_rv0_acks: int = 0
        self.clean_rv0_streak: int = 0
        self.consecutive_failures: int = 0
        self._recent_rx_snrs: deque[float] = deque(maxlen=6)

    def set_extended_narrow(self, enabled: bool) -> None:
        """Switch a narrow_only controller between legacy 4-rung and Phase B 7-rung ladders (matches Rust)."""
        en = bool(enabled)
        if not self.narrow_only or self.extended_narrow == en:
            return
        old_ladder = self.ladder
        cur_g = old_ladder[self.current_idx].gear_id
        min_g = old_ladder[self.min_idx].gear_id
        uncapped_narrow_top = self._configured_max_gear in ("N3", "N5", "G7")

        self.extended_narrow = en
        self.ladder = NARROW_GEAR_LADDER if en else NARROW_GEAR_LADDER_LEGACY
        self.index_map = NARROW_GEAR_INDEX if en else NARROW_GEAR_INDEX_LEGACY

        def _find_or_below(g: str) -> int:
            if g in self.index_map:
                return self.index_map[g]
            # Map by robustness, not net_bps (N2H 762 bps @ 11.4 dB must not land on N3 720 bps @ 14.0 dB).
            target_snr = ALL_GEARS_BY_ID[g].min_snr_db if g in ALL_GEARS_BY_ID else float("-inf")
            for i in range(len(self.ladder) - 1, -1, -1):
                if self.ladder[i].min_snr_db <= target_snr:
                    return i
            return 0

        self.min_idx = _find_or_below(min_g)
        self.max_idx = (len(self.ladder) - 1) if uncapped_narrow_top else max(self.min_idx, _find_or_below(self._configured_max_gear))
        self.current_idx = max(self.min_idx, min(self.max_idx, _find_or_below(cur_g)))

    @property
    def current_gear(self) -> GearProfile:
        return self.ladder[self.current_idx]

    def reset_to(self, gear_id: str) -> None:
        if gear_id in self.index_map:
            self.current_idx = max(self.min_idx, min(self.max_idx, self.index_map[gear_id]))
        self.snr_ewma_db = None
        self.evm_ewma_db = None
        self.consecutive_rv0_acks = 0
        self.clean_rv0_streak = 0
        self.consecutive_failures = 0
        self._recent_rx_snrs.clear()

    def outbound_snr_std(self) -> float | None:
        """Standard deviation (dB) of recent outbound peer-reported SNR values (when >= 2 samples)."""
        n = len(self._recent_rx_snrs)
        if n < 2:
            return None
        mean = sum(self._recent_rx_snrs) / float(n)
        var = sum((v - mean) ** 2 for v in self._recent_rx_snrs) / float(n)
        return math.sqrt(var)

    def is_outbound_steady(self) -> bool:
        """True when outbound telemetry indicates a clean, low-volatility wide link (matches Rust)."""
        if self.narrow_only or self.clean_rv0_streak == 0:
            return False
        if self.snr_ewma_db is None or self.evm_ewma_db is None:
            return False
        if not math.isfinite(self.evm_ewma_db) or self.evm_ewma_db >= -1.0 or (self.snr_ewma_db + self.evm_ewma_db) > 2.2:
            return False
        std = self.outbound_snr_std()
        return std is None or std <= 1.25

    def effective_max_subframes(self, has_retries: bool = False) -> int:
        """Adaptive DATA_BURST subframe cap for the current gear (matches Rust)."""
        gp = self.current_gear
        if self.narrow_only or has_retries or not self.is_outbound_steady():
            return gp.max_subframes
        if self.snr_ewma_db is not None and self.snr_ewma_db < gp.steady_min_snr_db() + 0.5:
            return gp.max_subframes
        steady = gp.steady_max_subframes()
        if self.clean_rv0_streak == 1:
            return min(steady, gp.max_subframes + 3)
        return steady

    def recommend_gear_for_snr(
        self,
        snr_db: float,
        evm_db: float | None = None,
        delay_spread_ms: float = 0.0,
        doppler_coherence: float = 1.0,
        steady_channel: bool = False,
    ) -> str:
        """Compute receiver-side recommended TX gear given SNR, EVM, delay spread, and Doppler coherence."""
        eff_snr = _effective_acm_snr(snr_db, evm_db, delay_spread_ms)
        use_steady = bool(steady_channel) and not self.narrow_only
        best = self.min_idx
        for idx in range(self.min_idx, self.max_idx + 1):
            gp = self.ladder[idx]
            thresh = gp.steady_upshift_snr_db() if use_steady else gp.upshift_snr_db
            if eff_snr >= thresh:
                # High-order 32/64/128-APSK (G6/G7) are sensitive to TX PA/ALC peak compression even
                # when filter group delay exceeds 0.15 ms (which unlocks the +7.5 dB multipath
                # margin on G0..G5): require strong post-EQ EVM before unlocking G6/G7 (#135).
                if use_steady:
                    evm_floor = 21.0 if gp.gear_id == "G6" else (23.8 if gp.gear_id == "G7" else gp.min_snr_db)
                else:
                    evm_floor = gp.min_snr_db
                if gp.gear_id in ("G6", "G7") and evm_db is not None and float(evm_db) < -1.0 and -float(evm_db) < evm_floor:
                    continue
                best = idx
        if not self.narrow_only and float(snr_db) >= 8.0 and float(doppler_coherence) > 0.0:
            coh = float(doppler_coherence)
            if coh < 0.85:
                dop_cap = self.index_map.get("G2", self.max_idx)
            elif coh < 0.935:
                dop_cap = self.index_map.get("G3", self.max_idx)
            else:
                dop_cap = self.max_idx
            best = min(best, max(self.min_idx, min(self.max_idx, dop_cap)))
        return self.ladder[best].gear_id

    def apply_conn_ack_feedback(
        self,
        rx_snr_db: float | None = None,
        rx_evm_db: float | None = None,
        peer_recommended_gear: str | None = None,
    ) -> str:
        """Apply initial CONN_ACK feedback on session establishment (matches Rust `apply_conn_ack_feedback`)."""
        if self.narrow_only:
            return self.update_from_feedback(
                rx_snr_db=rx_snr_db,
                rx_evm_db=rx_evm_db,
                peer_recommended_gear=peer_recommended_gear,
                acked=True,
                rv_used=0,
            )
        was_initial = self.snr_ewma_db is None
        start_idx = self.current_idx
        g = self.update_from_feedback(
            rx_snr_db=rx_snr_db,
            rx_evm_db=rx_evm_db,
            peer_recommended_gear=peer_recommended_gear,
            acked=True,
            rv_used=0,
        )
        if not was_initial or peer_recommended_gear is None or peer_recommended_gear not in self.index_map:
            return g
        target_idx = max(self.min_idx, min(self.max_idx, self.index_map[peer_recommended_gear]))
        if target_idx <= self.current_idx:
            return self.current_gear.gear_id
        clean_evm = (
            rx_snr_db is not None
            and rx_evm_db is not None
            and math.isfinite(float(rx_evm_db))
            and float(rx_evm_db) < -1.0
            and (float(rx_snr_db) + float(rx_evm_db)) <= 2.5
        )
        g5_idx = self.index_map.get("G5", self.max_idx)
        g6_idx = self.index_map.get("G6", self.max_idx)
        g7_idx = self.index_map.get("G7", self.max_idx)
        strong_mid = (
            target_idx <= g5_idx
            and rx_snr_db is not None
            and float(rx_snr_db) >= self.ladder[target_idx].steady_upshift_snr_db() + 1.0
        )
        if clean_evm or strong_mid:
            if target_idx == g7_idx:
                g7_proven = (
                    rx_snr_db is not None
                    and float(rx_snr_db) >= 25.5
                    and rx_evm_db is not None
                    and float(rx_evm_db) <= -24.5
                )
                if not g7_proven:
                    target_idx = min(g6_idx, self.max_idx)
            self.current_idx = max(self.current_idx, target_idx)
            self.consecutive_rv0_acks = 0
        else:
            big_headroom = (
                target_idx >= start_idx + 2
                and self.snr_ewma_db is not None
                and start_idx + 2 < len(self.ladder)
                and self.snr_ewma_db >= self.ladder[start_idx + 2].upshift_snr_db + 2.0
            )
            step = 2 if big_headroom else 1
            self.current_idx = max(self.current_idx, min(target_idx, start_idx + step))
            self.consecutive_rv0_acks = 0
        return self.current_gear.gear_id

    def _loss_rungs(self) -> list[int]:
        """Ladder indices a run of lost bursts steps down through (wide ladder: all but the N1 bridge).

        Matches Rust `AcmController::loss_rungs`.
        """
        hi = max(self.max_idx, self.min_idx)
        return [
            i
            for i in range(self.min_idx, hi + 1)
            if self.narrow_only or self.ladder[i].gear_id != "N1" or i == self.min_idx
        ]

    def update_from_feedback(
        self,
        rx_snr_db: float | None = None,
        rx_evm_db: float | None = None,
        peer_recommended_gear: str | None = None,
        acked: bool = True,
        rv_used: int = 0,
    ) -> str:
        """Update local TX gear from peer SACK/NACK telemetry and HARQ outcome."""
        is_initial_feedback = self.snr_ewma_db is None
        if rx_snr_db is not None:
            snr_f = float(rx_snr_db)
            if math.isfinite(snr_f):
                self._recent_rx_snrs.append(snr_f)
            if self.snr_ewma_db is None:
                self.snr_ewma_db = snr_f
            else:
                alpha = 0.65 if (acked and rv_used == 0 and snr_f >= self.snr_ewma_db + 6.0) else self.ewma_alpha
                self.snr_ewma_db = (1.0 - alpha) * self.snr_ewma_db + alpha * snr_f
        if rx_evm_db is not None and rx_evm_db < 0.0:
            if self.evm_ewma_db is None:
                self.evm_ewma_db = float(rx_evm_db)
            else:
                self.evm_ewma_db = (1.0 - self.ewma_alpha) * self.evm_ewma_db + self.ewma_alpha * float(rx_evm_db)

        if not acked:
            self.consecutive_rv0_acks = 0
            self.clean_rv0_streak = 0
            self.consecutive_failures += 1
            # Aggressive fade downshift so sudden deep fades (e.g. G7 -> -5 dB) reach rugged G1/G0
            # survival gears before the dead-peer watchdog fires!
            # Step down over the loss rungs (on the wide ladder these skip the N1 bridge, so a lost
            # burst at G2 lands on G1, not narrow N1): 1st failure 1 rung (2 from 3+ above the floor),
            # 2nd failure to at most the survival rung above the floor (G1), 3rd to the floor (G0).
            rungs = self._loss_rungs()
            below = [k for k, i in enumerate(rungs) if i <= self.current_idx]
            k = below[-1] if below else 0
            if rungs[k] != self.current_idx:
                new_k = k  # between rungs (wide-ladder N1): the next rung down
            elif self.consecutive_failures == 1:
                new_k = max(0, k - (2 if k >= 3 else 1))
            elif self.consecutive_failures == 2 and k > 1:
                new_k = min(k - 1, 1)
            else:
                new_k = 0
            self.current_idx = rungs[new_k]
            return self.current_gear.gear_id

        self.consecutive_failures = 0
        if rv_used >= 2:
            # Needed RV2/RV3 repair: step down 1 gear immediately to avoid constant HARQ overhead
            self.consecutive_rv0_acks = 0
            self.clean_rv0_streak = 0
            self.current_idx = max(self.min_idx, self.current_idx - 1)
            return self.current_gear.gear_id

        if rv_used == 1:
            # Needed 1 IR repair: hold gear steady, reset upshift streak
            self.consecutive_rv0_acks = 0
            self.clean_rv0_streak = 0
            return self.current_gear.gear_id

        # Clean RV0 first-shot ACK!
        self.consecutive_rv0_acks += 1
        self.clean_rv0_streak += 1

        # Determine target index from peer recommendation or local SNR EWMA
        target_idx = self.current_idx
        if peer_recommended_gear is not None and peer_recommended_gear in self.index_map:
            target_idx = self.index_map[peer_recommended_gear]
        elif self.snr_ewma_db is not None:
            target_idx = self.index_map[self.recommend_gear_for_snr(self.snr_ewma_db, self.evm_ewma_db)]

        target_idx = max(self.min_idx, min(self.max_idx, target_idx))

        if target_idx < self.current_idx:
            # Always obey initial CONN_ACK feedback (unproven default gear), deep drops (>= 2 gears),
            # or smoothed SNR below current gear's hysteresis floor (`min_snr_db`). A 1-gear dip inside
            # `[min_snr_db, upshift_snr_db)` on a subsequent clean RV0 ACK holds steady.
            cur_min_snr = (
                self.ladder[self.current_idx].steady_min_snr_db()
                if self.is_outbound_steady()
                else self.ladder[self.current_idx].min_snr_db
            )
            deep_drop = (self.current_idx - target_idx) >= 2
            below_floor = self.snr_ewma_db is None or self.snr_ewma_db < cur_min_snr
            if is_initial_feedback or deep_drop or below_floor:
                self.current_idx = target_idx
            self.consecutive_rv0_acks = 0
        elif target_idx > self.current_idx:
            if self.narrow_only:
                if is_initial_feedback and rx_snr_db is not None:
                    if self.extended_narrow:
                        self.current_idx = target_idx
                    else:
                        jump_all = float(rx_snr_db) >= self.ladder[target_idx].upshift_snr_db + 1.5
                        self.current_idx = target_idx if jump_all else min(target_idx, self.current_idx + 1)
                    self.consecutive_rv0_acks = 0
                elif not is_initial_feedback:
                    margin2 = 0.8 if self.extended_narrow else 2.0
                    margin1 = 0.5 if self.extended_narrow else 1.5
                    jump2 = (
                        (target_idx - self.current_idx) >= 2
                        and self.snr_ewma_db is not None
                        and self.current_idx + 2 < len(self.ladder)
                        and self.snr_ewma_db >= self.ladder[self.current_idx + 2].upshift_snr_db + margin2
                    )
                    next_up = (
                        self.ladder[self.current_idx + 1].upshift_snr_db
                        if self.current_idx + 1 < len(self.ladder)
                        else None
                    )
                    peer_confirmed_step1 = (
                        self.extended_narrow
                        and self.consecutive_rv0_acks >= 1
                        and peer_recommended_gear is not None
                        and next_up is not None
                        and rx_snr_db is not None
                        and float(rx_snr_db) >= next_up
                    )
                    step1_fast = self.consecutive_rv0_acks >= 1 and (
                        peer_confirmed_step1
                        or (
                            next_up is not None
                            and self.snr_ewma_db is not None
                            and self.snr_ewma_db >= next_up + margin1
                        )
                    )
                    if jump2:
                        self.current_idx = min(target_idx, self.current_idx + 2)
                        self.consecutive_rv0_acks = 0
                    elif step1_fast or self.consecutive_rv0_acks >= 2:
                        self.current_idx = min(target_idx, self.current_idx + 1)
                        self.consecutive_rv0_acks = 0
            else:
                survival_floor = self.ladder[self.current_idx].gear_id in ("G0", "N1", "G1")
                fast_survival_escape = (
                    survival_floor
                    and self.consecutive_rv0_acks == 1
                    and (target_idx - self.current_idx) >= 2
                    and rx_snr_db is not None
                    and self.current_idx + 1 < len(self.ladder)
                    and float(rx_snr_db) >= self.ladder[self.current_idx + 1].upshift_snr_db + 3.0
                )
                steady_fast_step = (
                    not is_initial_feedback
                    and self.clean_rv0_streak >= 2
                    and self.is_outbound_steady()
                    and self.consecutive_rv0_acks >= 1
                    and self.snr_ewma_db is not None
                    and self.current_idx + 1 < len(self.ladder)
                    and self.snr_ewma_db >= self.ladder[self.current_idx + 1].steady_upshift_snr_db() + 0.8
                )
                if fast_survival_escape:
                    self.current_idx = min(target_idx, self.current_idx + 1)
                    self.consecutive_rv0_acks = 0
                elif steady_fast_step:
                    jump2 = (
                        target_idx >= self.current_idx + 2
                        and self.snr_ewma_db is not None
                        and self.current_idx + 2 < len(self.ladder)
                        and self.snr_ewma_db >= self.ladder[self.current_idx + 2].steady_upshift_snr_db() + 1.5
                    )
                    step = 2 if jump2 else 1
                    self.current_idx = min(target_idx, self.current_idx + step)
                    self.consecutive_rv0_acks = 0
                elif self.consecutive_rv0_acks >= 2:
                    # Step up conservatively (at most 1 gear per 2 clean RV0 ACKs, or +2 if strong SNR headroom >= +2 dB above +2 gear)
                    step = 2 if (target_idx - self.current_idx >= 2 and self.snr_ewma_db is not None and self.current_idx + 2 < len(self.ladder) and self.snr_ewma_db >= self.ladder[self.current_idx + 2].upshift_snr_db + 2.0) else 1
                    self.current_idx = min(target_idx, self.current_idx + step)
                    self.consecutive_rv0_acks = 0

        return self.current_gear.gear_id
