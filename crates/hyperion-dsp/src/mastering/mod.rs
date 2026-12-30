//! One-click mastering: measurement, planning and loudness solving for an offline master.
//!
//! Matches HyperION 1.x behaviour: the same measurements and plan as its one-click mastering.
//! Everything here is offline: it runs on a worker thread the caller owns. It starts no threads
//! of its own and checks a cancel flag between chunks.
//!
//! * [`targets`] / [`Target`]: the platform loudness targets (integrated LUFS and true-peak
//!   ceiling).
//! * [`measure()`] / [`Meter`] / [`Measurement`]: BS.1770 integrated loudness, true peak, sample
//!   peak, RMS, crest, L/R correlation and the four-band balance of the mid signal.
//! * [`plan`]: tone and dynamics corrections from a measured mix (and an optional reference),
//!   plus the drive split between input gain and limiter drive.
//! * [`solve()`] / [`MasteringChain`]: the loudness solver (secant on rendered passes, trim under
//!   the true-peak ceiling, verification) over any chain; the chain itself comes from the
//!   application.

pub mod measure;
pub mod plan;
pub mod solve;

pub use measure::{BAND_COUNT, Measurement, Meter, measure};
pub use plan::{Plan, Setting, plan_for, settings_for};
pub use solve::{BLOCK, MasteringChain, Solution, process_and_measure, solve};

/// A loudness target: integrated loudness and true-peak ceiling.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Target {
    /// Stable identifier (`"spotify"`, ...).
    pub id: &'static str,
    /// Key of the text that HyperION 1.x showed for this target. It is kept as a stable name;
    /// to show the target, use [`Target::name`].
    pub key: &'static str,
    /// English display name: what the target is for and its loudness, no company.
    pub name: &'static str,
    /// Integrated loudness target, LUFS.
    pub lufs: f32,
    /// True-peak ceiling, dBTP.
    pub ceiling_db: f32,
}

/// The loudness targets, in menu order. Most streaming and online video services normalise to
/// about -14 LUFS, the quieter ones to -16 LUFS. The -1 dBTP ceiling leaves room for lossy
/// encoding. Club / Loud is a loud master for DJ use with a -0.3 dBTP ceiling.
///
/// The ids are the 1.x ones: saved options and scripts name a target by its id, so they stay
/// although no window shows them.
pub const TARGETS: [Target; 4] = [
    Target {
        id: "spotify",
        key: "one_click_master.target.spotify",
        name: "Streaming (-14 LUFS)",
        lufs: -14.0,
        ceiling_db: -1.0,
    },
    Target {
        id: "youtube",
        key: "one_click_master.target.youtube",
        name: "Online video (-14 LUFS)",
        lufs: -14.0,
        ceiling_db: -1.0,
    },
    Target {
        id: "apple",
        key: "one_click_master.target.apple",
        name: "Quiet streaming (-16 LUFS)",
        lufs: -16.0,
        ceiling_db: -1.0,
    },
    Target {
        id: "club",
        key: "one_click_master.target.club",
        name: "Club / Loud (-9 LUFS)",
        lufs: -9.0,
        ceiling_db: -0.3,
    },
];

/// The loudness targets (see [`TARGETS`]).
#[must_use]
pub fn targets() -> &'static [Target; 4] {
    &TARGETS
}

/// Finds a target by its [`Target::id`].
#[must_use]
pub fn target(id: &str) -> Option<&'static Target> {
    TARGETS.iter().find(|t| t.id == id)
}

/// Why a mastering job stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MasteringError {
    /// The programme has no measurable loudness.
    Silent,
    /// A measurement pass failed (no audio, bad sample rate).
    Measure,
    /// The cancel flag was raised.
    Cancelled,
}

impl core::fmt::Display for MasteringError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Silent => "silent",
            Self::Measure => "measure",
            Self::Cancelled => "cancelled",
        })
    }
}

impl std::error::Error for MasteringError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_match_the_legacy_table() {
        let t = targets();
        let rows: Vec<(&str, f32, f32)> = t.iter().map(|t| (t.id, t.lufs, t.ceiling_db)).collect();
        assert_eq!(
            rows,
            [
                ("spotify", -14.0, -1.0),
                ("youtube", -14.0, -1.0),
                ("apple", -16.0, -1.0),
                ("club", -9.0, -0.3),
            ]
        );
        assert_eq!(
            target("club").map(|t| t.name),
            Some("Club / Loud (-9 LUFS)")
        );
        assert!(target("tidal").is_none());
        // What a window shows names the use and the loudness, never a company.
        for t in t {
            let shown = t.name.to_lowercase();
            for company in ["spotify", "youtube", "apple", "tidal", "amazon", "netflix"] {
                assert!(!shown.contains(company), "{}", t.name);
            }
            assert!(
                t.name.ends_with(&format!("({} LUFS)", t.lufs)),
                "{}",
                t.name
            );
        }
        assert_eq!(MasteringError::Cancelled.to_string(), "cancelled");
    }
}
