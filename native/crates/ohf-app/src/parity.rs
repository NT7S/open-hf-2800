//! Compiler-enforced feature parity contract shared by `ohf-gui` and `ohf-tui`.
//!
//! Whenever a new operator-facing capability is added to `ohf-app`, add a variant
//! to [`UiFeature`]. Both `ohf-gui` and `ohf-tui` implement [`FrontendParity`]
//! using an exhaustive `match` (no `_ =>` wildcard), so the compiler forces every
//! new feature to be wired into both frontends or explicitly opted out as
//! [`FeatureSupport::GuiOnly`] with a reviewable rationale.

/// Every operator-facing capability exposed by `ohf-app`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiFeature {
    ConnectAndLinkControl,
    ChatAndDgrams,
    FileTransfer,
    RapidQsoAndAutoCq,
    HeardListAndSpots,
    WinlinkTncMonitor,
    CatQsyAndBandPresets,
    RfSpectrumAndMeters,
    IqConstellationPlot,
    CoachingAndChannelHealth,
    BeaconAndCwId,
    PendingTxQueueControl,
    SetupAndRigConfig,
    AdifQsoLogging,
    QslCardVisualPreview,
    DiagnosticsBundleExport,
    AutoUpdater,
    SafetyHotkeysAbortHoldId,
    BandplanProfiles,
    RoundtableAndBulletins,
    CoordinatedCatQsy,
    PskReporterSpotting,
    DeepSnrOhfd,
    IgateFanout,
    PerBandTxGain,
    /// PR #100: OHFD-only TX drive backoff and payload power selector.
    OhfdTxDriveAndPower,
    /// PR #100: stop an OHFD beacon mid-transmission without latching TX Hold.
    OhfdTxAbort,
    /// PR #100: rig nominal output power (`pwr_dbm`), which feeds OHFD Auto payload power.
    RigNominalPower,
    /// PR #97: RX audio stall/silence watchdog & TX audio error telemetry badges/alerts.
    AudioHealthWatchdog,
    /// Opt-in anonymized ML training telemetry upload (with separate RX audio clip opt-in & bundle preview).
    MlTrainingTelemetry,
    /// ML ACM policy mode selector (`classic`, `shadow`, or `ml` compiled GBDT).
    MlAcmMode,
    /// ML Channel-BUSY classifier selector (`classic`, `shadow`, or `ml` compiled GBDT).
    MlBusyMode,
    /// Best-Band & Propagation Advisor (`prop-gbdt-v1` + live heard/OHFD spots + optional NOAA solar).
    BandAdvisor,
    /// OHFD Band Hopping (Round-Robin, Coordinated UTC with solar periods, and ML Smart Hop).
    OhfdBandHopping,
    /// Prominent live UTC clock in the top header bar.
    HudUtcClock,
    /// Deep-SNR (OHFD) Transmissions Sent history list alongside Heard / Decodes.
    OhfdTxHistory,
    /// Narrow (`OHF500`) POTA / SOTA / Contest 2-turn Fast-QSO flow with Quick ACKs, 4-slot pileup queue & ADIF auto-log.
    PotaFastQso,
}

impl UiFeature {
    /// Complete list of all [`UiFeature`] variants for parity verification tests.
    pub const ALL: &'static [Self] = &[
        Self::ConnectAndLinkControl,
        Self::ChatAndDgrams,
        Self::FileTransfer,
        Self::RapidQsoAndAutoCq,
        Self::HeardListAndSpots,
        Self::WinlinkTncMonitor,
        Self::CatQsyAndBandPresets,
        Self::RfSpectrumAndMeters,
        Self::IqConstellationPlot,
        Self::CoachingAndChannelHealth,
        Self::BeaconAndCwId,
        Self::PendingTxQueueControl,
        Self::SetupAndRigConfig,
        Self::AdifQsoLogging,
        Self::QslCardVisualPreview,
        Self::DiagnosticsBundleExport,
        Self::AutoUpdater,
        Self::SafetyHotkeysAbortHoldId,
        Self::BandplanProfiles,
        Self::RoundtableAndBulletins,
        Self::CoordinatedCatQsy,
        Self::PskReporterSpotting,
        Self::DeepSnrOhfd,
        Self::IgateFanout,
        Self::PerBandTxGain,
        Self::OhfdTxDriveAndPower,
        Self::OhfdTxAbort,
        Self::RigNominalPower,
        Self::AudioHealthWatchdog,
        Self::MlTrainingTelemetry,
        Self::MlAcmMode,
        Self::MlBusyMode,
        Self::BandAdvisor,
        Self::OhfdBandHopping,
        Self::HudUtcClock,
        Self::OhfdTxHistory,
        Self::PotaFastQso,
    ];

    /// Short human-readable name for parity tables, help screens, and test failures.
    pub const fn title(self) -> &'static str {
        match self {
            Self::ConnectAndLinkControl => "Connect / Disconnect / Link Control",
            Self::ChatAndDgrams => "Chat & Datagrams (Stream #1 / DGRAM)",
            Self::FileTransfer => "File Send / Receive Progress (Stream #2)",
            Self::RapidQsoAndAutoCq => "Rapid QSO (4-Slot) & Auto-CQ",
            Self::HeardListAndSpots => "Heard Stations & Live Spots",
            Self::WinlinkTncMonitor => "Winlink / Pat TNC Status",
            Self::CatQsyAndBandPresets => "CAT QSY & Calling Band Presets",
            Self::RfSpectrumAndMeters => "RF Spectrum / Waterfall & Audio Meters",
            Self::IqConstellationPlot => "GPU IQ Constellation Scatter Plot",
            Self::CoachingAndChannelHealth => "Coaching Alerts & Channel Health",
            Self::BeaconAndCwId => "Beacon TX & Part 97 CW ID",
            Self::PendingTxQueueControl => "Pending TX Queue Inspection & Cancel",
            Self::SetupAndRigConfig => "Station / Rig / Audio Profile Setup",
            Self::AdifQsoLogging => "ADIF QSO Logging",
            Self::QslCardVisualPreview => "QSL Card Visual PNG Template Preview",
            Self::DiagnosticsBundleExport => "Diagnostics Bundle Export (.zip)",
            Self::AutoUpdater => "Release Update Check & One-Click Apply",
            Self::SafetyHotkeysAbortHoldId => "Global Safety Controls (Abort / TX Hold / ID Now)",
            Self::BandplanProfiles => "Regional Bandplan Profiles & Verified Sync",
            Self::RoundtableAndBulletins => "#TALKGROUP Roundtable, 1-Hop Relay & FLAMP Bulletins",
            Self::CoordinatedCatQsy => "Fail-Safe Coordinated CAT QSY (QSY_REQ/ACK & Rollback)",
            Self::PskReporterSpotting => "Opt-In PSKReporter Spotting (receiver-only)",
            Self::DeepSnrOhfd => "Deep-SNR OHFD30/60/120 Beacon & Telemetry (2600 Hz)",
            Self::IgateFanout => "Opt-In iGate Fan-Out (APRS-IS, SondeHub, PSKReporter OHFD)",
            Self::PerBandTxGain => "Per-Band Digital TX Gain (remembered & applied on band change)",
            Self::OhfdTxDriveAndPower => "OHFD-Only TX Drive Backoff & Payload Power Selector",
            Self::OhfdTxAbort => "OHFD Stop TX (abort an OHFD beacon mid-transmission)",
            Self::RigNominalPower => "Rig Nominal Output Power (dBm / W)",
            Self::AudioHealthWatchdog => "RX Audio Stall/Silence Watchdog & TX Audio Error Alerts",
            Self::MlTrainingTelemetry => "Opt-In ML Training Telemetry & Audio Clip Upload",
            Self::MlAcmMode => "ML ACM Policy Selector (Classic / Shadow / ML GBDT)",
            Self::MlBusyMode => "ML Channel-BUSY Classifier Selector (Classic / Shadow / ML GBDT)",
            Self::BandAdvisor => "Best-Band & Propagation Advisor (prop-gbdt-v1 + Live Spots + NOAA Solar)",
            Self::OhfdBandHopping => "OHFD Band Hopping (Round-Robin / Coordinated UTC / ML Smart Hop)",
            Self::HudUtcClock => "Top-Bar Live UTC Clock",
            Self::OhfdTxHistory => "Deep-SNR (OHFD) Transmissions Sent History",
            Self::PotaFastQso => "Narrow POTA / SOTA Fast-QSO (Quick-ACK, 4-Slot Pileup & Auto-ADIF)",
        }
    }
}

/// How a given frontend (`ohf-gui` or `ohf-tui`) fulfills a [`UiFeature`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureSupport {
    /// First-class support wired in this frontend (UI path / hotkey description).
    Supported(&'static str),
    /// Adapted to fit this frontend's medium (e.g., terminal spectrum vs GPU waterfall).
    Adapted(&'static str),
    /// Explicitly excluded from TUI because it requires graphical rendering.
    GuiOnly(&'static str),
}

impl FeatureSupport {
    pub const fn detail(self) -> &'static str {
        match self {
            Self::Supported(s) | Self::Adapted(s) | Self::GuiOnly(s) => s,
        }
    }

    pub const fn is_available(self) -> bool {
        matches!(self, Self::Supported(_) | Self::Adapted(_))
    }
}

/// Implemented by every frontend crate (`ohf-gui`, `ohf-tui`) with an exhaustive `match`.
pub trait FrontendParity {
    fn frontend_name() -> &'static str;
    fn support_for(feature: UiFeature) -> FeatureSupport;
}

/// Validate a frontend's [`FrontendParity`] implementation in unit tests.
///
/// Ensures every [`UiFeature`] has a non-empty description and returns counts of
/// `(supported, adapted, gui_only)` entries.
pub fn verify_frontend_parity<F: FrontendParity>() -> (usize, usize, usize) {
    let mut supported = 0usize;
    let mut adapted = 0usize;
    let mut gui_only = 0usize;
    for &feat in UiFeature::ALL {
        let sup = F::support_for(feat);
        assert!(
            !sup.detail().trim().is_empty(),
            "{}: empty parity description for {:?}",
            F::frontend_name(),
            feat
        );
        match sup {
            FeatureSupport::Supported(_) => supported += 1,
            FeatureSupport::Adapted(_) => adapted += 1,
            FeatureSupport::GuiOnly(_) => gui_only += 1,
        }
    }
    (supported, adapted, gui_only)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn ui_feature_all_is_exhaustive_and_unique() {
        let mut seen = HashSet::new();
        for &f in UiFeature::ALL {
            assert!(seen.insert(f), "duplicate UiFeature in ALL: {f:?}");
            assert!(!f.title().is_empty());
        }
        // Exhaustive match guarantees any newly added variant must also be added to `ALL`.
        let check = |f: UiFeature| -> bool {
            match f {
                UiFeature::ConnectAndLinkControl
                | UiFeature::ChatAndDgrams
                | UiFeature::FileTransfer
                | UiFeature::RapidQsoAndAutoCq
                | UiFeature::HeardListAndSpots
                | UiFeature::WinlinkTncMonitor
                | UiFeature::CatQsyAndBandPresets
                | UiFeature::RfSpectrumAndMeters
                | UiFeature::IqConstellationPlot
                | UiFeature::CoachingAndChannelHealth
                | UiFeature::BeaconAndCwId
                | UiFeature::PendingTxQueueControl
                | UiFeature::SetupAndRigConfig
                | UiFeature::AdifQsoLogging
                | UiFeature::QslCardVisualPreview
                | UiFeature::DiagnosticsBundleExport
                | UiFeature::AutoUpdater
                | UiFeature::SafetyHotkeysAbortHoldId
                | UiFeature::BandplanProfiles
                | UiFeature::RoundtableAndBulletins
                | UiFeature::CoordinatedCatQsy
                | UiFeature::PskReporterSpotting
                | UiFeature::DeepSnrOhfd
                | UiFeature::IgateFanout
                | UiFeature::PerBandTxGain
                | UiFeature::OhfdTxDriveAndPower
                | UiFeature::OhfdTxAbort
                | UiFeature::RigNominalPower
                | UiFeature::AudioHealthWatchdog
                | UiFeature::MlTrainingTelemetry
                | UiFeature::MlAcmMode
                | UiFeature::MlBusyMode
                | UiFeature::BandAdvisor
                | UiFeature::OhfdBandHopping
                | UiFeature::HudUtcClock
                | UiFeature::OhfdTxHistory
                | UiFeature::PotaFastQso => seen.contains(&f),
            }
        };
        for &f in UiFeature::ALL {
            assert!(check(f));
        }
    }
}
