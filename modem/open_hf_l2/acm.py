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
            "G1H": 1.5,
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
            "G1H": 3.2,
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
            "G1": 4,
            "G1H": 5,
            "G2": 6,
            "G3": 8,
            "G4": 9,
            "G5": 9,
            "G6": 10,
            "G7": 10,
        }.get(self.gear_id, self.max_subframes)


# Legacy 9-rung Wide ACM ladder (v0.4..v0.6.2, no G1H) used when talking to peers that
# do not advertise FLAG_WIDE_G1H (0x01).
GEAR_LADDER_LEGACY: tuple[GearProfile, ...] = (
    GearProfile("G0", True,   80,   -10.0, -99.0,   48, 1),
    GearProfile("N1", True,  240,    -2.8,  -1.3,  128, 2),  # narrow-ladder N1 (+5.0/+6.5 dB) less 7.8 dB
    GearProfile("G1", False, 600,    -2.0,   0.0,  128, 2),
    GearProfile("G2", False, 1800,    4.5,   6.5,  256, 4),
    GearProfile("G3", False, 3600,   10.0,  12.0,  448, 4),
    GearProfile("G4", False, 5400,   13.2,  14.6,  640, 5),
    GearProfile("G5", False, 6750,   17.2,  18.8,  832, 5),
    GearProfile("G6", False, 9000,   21.5,  23.0,  960, 5),
    GearProfile("G7", False, 10500,  24.0,  25.5, 1080, 6),
)
GEAR_INDEX_LEGACY = {g.gear_id: i for i, g in enumerate(GEAR_LADDER_LEGACY)}

# Full 10-rung Wide ACM ladder (v0.7+, unlocked when both peers negotiate FLAG_WIDE_G1H):
# adds G1H (2400 Bd QPSK R=1/3, 1,200 bps) dead center between G1 (600 bps) and G2 (1,800 bps).
GEAR_LADDER: tuple[GearProfile, ...] = (
    GearProfile("G0",  True,    80,  -10.0, -99.0,   48, 1),
    GearProfile("N1",  True,   240,   -2.8,  -1.3,  128, 2),  # narrow-ladder N1 (+5.0/+6.5 dB) less 7.8 dB
    GearProfile("G1",  False,  600,   -2.0,   0.0,  128, 2),
    GearProfile("G1H", False, 1200,    2.0,   4.8,  192, 3),
    GearProfile("G2",  False, 1800,    4.5,   6.5,  256, 4),
    GearProfile("G3",  False, 3600,   10.0,  12.0,  448, 4),
    GearProfile("G4",  False, 5400,   13.2,  14.6,  640, 5),
    GearProfile("G5",  False, 6750,   17.2,  18.8,  832, 5),
    GearProfile("G6",  False, 9000,   21.5,  23.0,  960, 5),
    GearProfile("G7",  False, 10500,  24.0,  25.5, 1080, 6),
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
    GearProfile("N1H", True,  450,  6.8,   7.6, 164, 5),
    GearProfile("N2H", True,  762, 11.4,  12.2, 240, 6),
    GearProfile("N4",  True, 1000, 15.2,  16.0, 320, 6),
    GearProfile("N5",  True, 1500, 20.5,  21.5, 480, 6),
)
NARROW_GEAR_INDEX = {g.gear_id: i for i, g in enumerate(NARROW_GEAR_LADDER)}
NARROW_V2_EXT_GEARS: frozenset[str] = frozenset({"N0", "N1H", "N2H", "N4", "N5"})
ALL_GEARS_BY_ID: dict[str, GearProfile] = {
    g.gear_id: g for g in (*GEAR_LADDER, *NARROW_GEAR_LADDER_LEGACY, *NARROW_GEAR_LADDER)
}


def _effective_acm_snr(
    snr_db: float,
    evm_db: float | None,
    delay_spread_ms: float = 0.0,
    doppler_coherence: float = 1.0,
) -> float:
    """Effective SNR combining UW snr_db with a fading-aware post-EQ EVM guard (matches Rust)."""
    eff_snr = float(snr_db)
    if evm_db is not None and evm_db < -1.0:
        fading_or_mp = float(delay_spread_ms) >= 0.15 or (0.0 < float(doppler_coherence) < 0.992)
        evm_margin = 9.0 if fading_or_mp else 4.0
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
        self.extended_wide = bool(
            (not self.narrow_only)
            and ("G1H" in (initial_gear, min_gear, max_gear))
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
            self.ladder = GEAR_LADDER if self.extended_wide else GEAR_LADDER_LEGACY
            self.index_map = GEAR_INDEX if self.extended_wide else GEAR_INDEX_LEGACY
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
        self.consecutive_lower_recs: int = 0
        self._recent_rx_snrs: deque[float] = deque(maxlen=6)
        self._last_rx_snr_db: float | None = None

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

    def set_extended_wide(self, enabled: bool) -> None:
        """Switch a wide controller between legacy 9-rung and v0.7 10-rung (with G1H) ladders (matches Rust)."""
        en = bool(enabled)
        if self.narrow_only or self.extended_wide == en:
            return
        old_ladder = self.ladder
        cur_g = old_ladder[self.current_idx].gear_id
        min_g = old_ladder[self.min_idx].gear_id

        self.extended_wide = en
        self.ladder = GEAR_LADDER if en else GEAR_LADDER_LEGACY
        self.index_map = GEAR_INDEX if en else GEAR_INDEX_LEGACY

        def _find_or_below(g: str) -> int:
            if g in self.index_map:
                return self.index_map[g]
            target_snr = ALL_GEARS_BY_ID[g].min_snr_db if g in ALL_GEARS_BY_ID else float("-inf")
            for i in range(len(self.ladder) - 1, -1, -1):
                if self.ladder[i].min_snr_db <= target_snr:
                    return i
            return 0

        self.min_idx = _find_or_below(min_g)
        self.max_idx = max(self.min_idx, _find_or_below(self._configured_max_gear))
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
        self.consecutive_lower_recs = 0
        self._recent_rx_snrs.clear()
        self._last_rx_snr_db = None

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
        if self.snr_ewma_db is None:
            return False
        if self.snr_ewma_db <= 5.0:
            if len(self._recent_rx_snrs) < 2:
                return False
            if self.evm_ewma_db is not None and (not math.isfinite(self.evm_ewma_db) or self.evm_ewma_db > 1.0):
                return False
            std = self.outbound_snr_std()
            return std is not None and std <= 1.25
        if self.evm_ewma_db is None:
            return False
        if not math.isfinite(self.evm_ewma_db) or self.evm_ewma_db >= -1.0 or (self.snr_ewma_db + self.evm_ewma_db) > 2.2:
            return False
        if len(self._recent_rx_snrs) < 2 and (self.snr_ewma_db + self.evm_ewma_db) > 1.2:
            return False
        std = self.outbound_snr_std()
        return std is None or std <= 1.25

    def effective_max_subframes(self, has_retries: bool = False) -> int:
        """Adaptive DATA_BURST subframe cap for the current gear (matches Rust)."""
        gp = self.current_gear
        if self.narrow_only or has_retries:
            return gp.max_subframes
        if self.is_outbound_steady():
            if self.snr_ewma_db is not None and self.snr_ewma_db < gp.steady_min_snr_db() + 0.5:
                return gp.max_subframes
            steady = gp.steady_max_subframes()
            if self.clean_rv0_streak == 1:
                return min(steady, gp.max_subframes + 3)
            return steady
        if self.clean_rv0_streak >= 1 and self.snr_ewma_db is not None and self.snr_ewma_db >= gp.min_snr_db + 1.0:
            if gp.gear_id == "G2":
                fading_cap = gp.max_subframes + 1
            elif gp.gear_id in ("G3", "G4", "G5"):
                fading_cap = gp.max_subframes + 2
            else:
                fading_cap = gp.max_subframes
            if self.clean_rv0_streak == 1:
                return min(fading_cap, gp.max_subframes + 1)
            return fading_cap
        return gp.max_subframes

    def recommend_gear_for_snr(
        self,
        snr_db: float,
        evm_db: float | None = None,
        delay_spread_ms: float = 0.0,
        doppler_coherence: float = 1.0,
        steady_channel: bool = False,
    ) -> str:
        """Compute receiver-side recommended TX gear given SNR, EVM, delay spread, and Doppler coherence."""
        eff_snr = _effective_acm_snr(snr_db, evm_db, delay_spread_ms, doppler_coherence)
        use_steady = bool(steady_channel) and not self.narrow_only
        best = self.min_idx
        for idx in range(self.min_idx, self.max_idx + 1):
            gp = self.ladder[idx]
            thresh = gp.steady_upshift_snr_db() if use_steady else gp.upshift_snr_db
            if eff_snr >= thresh:
                if use_steady:
                    evm_floor = 21.0 if gp.gear_id == "G6" else (23.8 if gp.gear_id == "G7" else gp.min_snr_db)
                else:
                    evm_floor = gp.min_snr_db
                if gp.gear_id in ("G6", "G7") and evm_db is not None and float(evm_db) < -1.0 and -float(evm_db) < evm_floor:
                    continue
                best = idx
        if not self.narrow_only and float(snr_db) >= 8.0 and float(doppler_coherence) > 0.0:
            coh = float(doppler_coherence)
            if coh < 0.50:
                dop_cap = self.index_map.get("G2", self.max_idx)
            elif coh < 0.85:
                if eff_snr >= 13.5 and float(snr_db) >= 14.0:
                    dop_cap = self.index_map.get("G3", self.max_idx)
                else:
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
        strong_mid_margin = 1.5 if rx_evm_db is not None else 0.0
        strong_mid = (
            target_idx <= g5_idx
            and rx_snr_db is not None
            and float(rx_snr_db) >= self.ladder[target_idx].upshift_snr_db + strong_mid_margin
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
            if target_idx == g6_idx:
                g6_proven = rx_evm_db is not None and float(rx_evm_db) <= -18.5
                if not g6_proven:
                    target_idx = min(g5_idx, self.max_idx)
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

    def observe_reverse_channel(
        self,
        rx_snr_db: float | None = None,
        rx_evm_db: float | None = None,
    ) -> None:
        """Observe reverse-path SNR/EVM telemetry from a peer NACK of our own control SACK
        (`sack_reverse` with `ok=False`) without penalizing `consecutive_failures` or dropping
        the outbound DATA gear straight toward G0 (matches Rust `observe_reverse_channel`)."""
        if rx_snr_db is not None:
            snr_f = float(rx_snr_db)
            if math.isfinite(snr_f):
                self._recent_rx_snrs.append(snr_f)
                self._last_rx_snr_db = snr_f
                if self.snr_ewma_db is None:
                    self.snr_ewma_db = snr_f
                else:
                    alpha = 0.65 if snr_f <= self.snr_ewma_db - 4.0 else self.ewma_alpha
                    self.snr_ewma_db = (1.0 - alpha) * self.snr_ewma_db + alpha * snr_f
        if rx_evm_db is not None and math.isfinite(float(rx_evm_db)) and float(rx_evm_db) < 0.0:
            if self.evm_ewma_db is None:
                self.evm_ewma_db = float(rx_evm_db)
            else:
                self.evm_ewma_db = (1.0 - self.ewma_alpha) * self.evm_ewma_db + self.ewma_alpha * float(rx_evm_db)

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
        prev_inst_snr = self._last_rx_snr_db
        if rx_snr_db is not None:
            snr_f = float(rx_snr_db)
            if math.isfinite(snr_f):
                self._recent_rx_snrs.append(snr_f)
                self._last_rx_snr_db = snr_f
            if self.snr_ewma_db is None:
                self.snr_ewma_db = snr_f
            else:
                fast_up = acked and rv_used == 0 and snr_f >= self.snr_ewma_db + 4.0
                fast_down = snr_f <= self.snr_ewma_db - 4.0
                alpha = 0.65 if (fast_up or fast_down) else self.ewma_alpha
                self.snr_ewma_db = (1.0 - alpha) * self.snr_ewma_db + alpha * snr_f
        if rx_evm_db is not None and rx_evm_db < 0.0:
            if self.evm_ewma_db is None:
                self.evm_ewma_db = float(rx_evm_db)
            else:
                self.evm_ewma_db = (1.0 - self.ewma_alpha) * self.evm_ewma_db + self.ewma_alpha * float(rx_evm_db)

        if not acked:
            self.consecutive_rv0_acks = 0
            self.clean_rv0_streak = 0
            self.consecutive_lower_recs = 0
            self.consecutive_failures += 1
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
            self.consecutive_lower_recs = 0
            self.current_idx = max(self.min_idx, self.current_idx - 1)
            return self.current_gear.gear_id

        if rv_used == 1:
            # Needed 1 IR repair: hold gear steady unless peer recommends lower because SNR is
            # below floor or a flat PA/EVM ceiling is hit (matches Rust).
            self.consecutive_rv0_acks = 0
            self.clean_rv0_streak = 0
            self.consecutive_lower_recs = 0
            if peer_recommended_gear is not None and rx_snr_db is not None and peer_recommended_gear in self.index_map:
                p_idx = self.index_map[peer_recommended_gear]
                cur_min = self.ladder[self.current_idx].min_snr_db
                snr_f = float(rx_snr_db)
                below_floor = snr_f < cur_min - 1.0
                pa_capped = (
                    rx_evm_db is not None
                    and math.isfinite(float(rx_evm_db))
                    and float(rx_evm_db) < -1.0
                    and -float(rx_evm_db) < cur_min + 1.5
                    and (snr_f + float(rx_evm_db)) > 4.0
                )
                if p_idx < self.current_idx and (below_floor or pa_capped):
                    self.current_idx = max(self.min_idx, self.current_idx - 1)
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
            self.consecutive_lower_recs += 1
            cur_min_snr = (
                self.ladder[self.current_idx].steady_min_snr_db()
                if self.is_outbound_steady()
                else self.ladder[self.current_idx].min_snr_db
            )
            deep_drop = (self.current_idx - target_idx) >= 2
            below_floor = self.snr_ewma_db is None or self.snr_ewma_db < cur_min_snr
            falling_flank_drop = (
                not self.narrow_only
                and rx_snr_db is not None
                and prev_inst_snr is not None
                and float(rx_snr_db) <= prev_inst_snr - 3.0
                and float(rx_snr_db) < cur_min_snr + 1.5
            )
            persistent_evm_drop = (
                self.consecutive_lower_recs >= 2
                and rx_evm_db is not None
                and math.isfinite(float(rx_evm_db))
                and float(rx_evm_db) < -1.0
                and -float(rx_evm_db) < cur_min_snr + 2.0
            )
            if is_initial_feedback or deep_drop or below_floor or falling_flank_drop or persistent_evm_drop:
                self.current_idx = target_idx
                self.consecutive_lower_recs = 0
            self.consecutive_rv0_acks = 0
        elif target_idx > self.current_idx:
            self.consecutive_lower_recs = 0
            if self.narrow_only:
                if is_initial_feedback and rx_snr_db is not None:
                    if self.extended_narrow:
                        n2h_idx = self.index_map.get("N2H", target_idx)
                        high_apsk_ok = (
                            rx_evm_db is not None
                            and math.isfinite(float(rx_evm_db))
                            and float(rx_evm_db) <= -18.0
                            and (float(rx_snr_db) + float(rx_evm_db)) <= 3.0
                        )
                        if target_idx > n2h_idx and not high_apsk_ok:
                            self.current_idx = max(self.current_idx, n2h_idx)
                        else:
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
                g1_idx = self.index_map.get("G1")
                n1_idx = self.index_map.get("N1")
                g0_skip_n1 = (
                    self.ladder[self.current_idx].gear_id == "G0"
                    and g1_idx is not None
                    and target_idx >= g1_idx
                    and self.consecutive_rv0_acks >= 1
                    and rx_snr_db is not None
                    and float(rx_snr_db) >= 0.0
                )
                g0_fast_n1 = (
                    not is_initial_feedback
                    and self.ladder[self.current_idx].gear_id == "G0"
                    and n1_idx is not None
                    and target_idx >= n1_idx
                    and self.consecutive_rv0_acks >= 1
                    and rx_snr_db is not None
                    and float(rx_snr_db) >= -2.8
                )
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
                next_fading_up = (
                    self.ladder[self.current_idx + 1].upshift_snr_db
                    if self.current_idx + 1 < len(self.ladder)
                    else None
                )
                rising_qsb_step = (
                    not is_initial_feedback
                    and self.consecutive_rv0_acks >= 1
                    and next_fading_up is not None
                    and rx_snr_db is not None
                    and prev_inst_snr is not None
                    and float(rx_snr_db) >= prev_inst_snr + 2.5
                    and float(rx_snr_db) >= next_fading_up + 0.5
                )
                proven_fading_step = (
                    not is_initial_feedback
                    and self.consecutive_rv0_acks >= 1
                    and next_fading_up is not None
                    and (
                        (
                            self.clean_rv0_streak >= 3
                            and self.snr_ewma_db is not None
                            and self.snr_ewma_db >= next_fading_up + 0.8
                            and rx_snr_db is not None
                            and float(rx_snr_db) >= next_fading_up + 0.5
                        )
                        or (
                            self.clean_rv0_streak == 1
                            and target_idx >= self.current_idx + 2
                            and self.snr_ewma_db is not None
                            and self.snr_ewma_db >= next_fading_up + 3.5
                            and rx_snr_db is not None
                            and float(rx_snr_db) >= next_fading_up + 3.0
                        )
                    )
                )
                if g0_skip_n1:
                    assert g1_idx is not None
                    self.current_idx = min(target_idx, g1_idx)
                    self.consecutive_rv0_acks = 0
                elif g0_fast_n1:
                    assert n1_idx is not None
                    self.current_idx = min(target_idx, n1_idx)
                    self.consecutive_rv0_acks = 0
                elif fast_survival_escape:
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
                    step = 2 if (target_idx - self.current_idx >= 2 and self.snr_ewma_db is not None and self.current_idx + 2 < len(self.ladder) and self.snr_ewma_db >= self.ladder[self.current_idx + 2].upshift_snr_db + 2.0) else 1
                    self.current_idx = min(target_idx, self.current_idx + step)
                    self.consecutive_rv0_acks = 0
                elif rising_qsb_step or proven_fading_step:
                    self.current_idx = min(target_idx, self.current_idx + 1)
                    self.consecutive_rv0_acks = 0
        else:
            self.consecutive_lower_recs = 0

        return self.current_gear.gear_id
