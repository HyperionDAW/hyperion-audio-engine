//! User-facing device notices. The English text doubles as the log text and as the fallback of
//! the localisation key, exactly as legacy did; the application translates through
//! [`Notice::key`] and [`Notice::args`].

use core::fmt;

/// A non-modal message about the audio device, shown once per occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Notice {
    /// Duplex open failed; playback runs output-only.
    InputUnavailable {
        /// The duplex error (trimmed).
        error: String,
    },
    /// The chosen driver type failed; another type is in use.
    DriverFallback {
        /// The original error (trimmed).
        error: String,
        /// Device-type name now in use.
        driver: String,
        /// Device name now in use.
        device: String,
    },
    /// The watchdog reopened an interrupted device.
    Reconnected,
    /// An interrupted device came back on its own.
    Resumed,
    /// The device was interrupted while recording; the reconnect waits for the end of the take.
    RecordingPostponed,
    /// A reconnect failed; retries continue in the background.
    Busy,
    /// The device could not keep up at its buffer size; the manager reopened it with a larger
    /// one. The saved setup keeps the requested size.
    BufferIncreased {
        /// Previous buffer size in frames.
        from: u32,
        /// New buffer size in frames.
        to: u32,
        /// Why (English, for example "the device clock stalled 3 times in 2 s").
        reason: String,
    },
    /// The device opened at another buffer size than the one asked for, because the driver
    /// does not offer it (a driver may offer only what its own control panel allows). The saved
    /// setup takes the size in use; [`crate::DeviceManager::buffer_fallback`] keeps the facts.
    BufferNotOffered {
        /// Requested buffer size in frames.
        requested: u32,
        /// Buffer size in use, in frames.
        opened: u32,
        /// The sizes the driver offers, as text ("512", "64-2048"; empty: not reported).
        offered: String,
    },
    /// A driver crashed or never came back while it was opening, in this run or the last one.
    /// Another device plays; the saved choice stays, and the driver opens again when the user
    /// picks it (see [`crate::open_marker`]).
    DriverSkipped {
        /// The driver that is left alone.
        driver: String,
        /// Device-type name now in use.
        used: String,
    },
}

impl Notice {
    /// Localisation key.
    pub const fn key(&self) -> &'static str {
        match self {
            Self::InputUnavailable { .. } => "audio.device.input_unavailable",
            Self::DriverFallback { .. } => "audio.device.driver_fallback",
            Self::Reconnected => "audio.device.reconnected",
            Self::Resumed => "audio.device.resumed",
            Self::RecordingPostponed => "audio.device.recording_postponed",
            Self::Busy => "audio.device.busy",
            Self::BufferIncreased { .. } => "audio.device.buffer_increased",
            Self::BufferNotOffered { .. } => "audio.device.buffer_not_offered",
            Self::DriverSkipped { .. } => "audio.device.driver_skipped",
        }
    }

    /// English template with `{name}` placeholders (the localisation fallback).
    pub const fn template(&self) -> &'static str {
        match self {
            Self::InputUnavailable { .. } => {
                "Audio input could not be opened ({error}). Playback uses output only; choose an \
                 input in Audio Settings to record."
            }
            Self::DriverFallback { .. } => {
                "The default audio driver could not start ({error}). HyperION is using {driver}: \
                 {device}."
            }
            Self::Reconnected => {
                "The audio device was interrupted by another application. HyperION reconnected it."
            }
            Self::Resumed => {
                "The audio device was interrupted by another application. Audio has resumed."
            }
            Self::RecordingPostponed => {
                "The audio device was interrupted during recording. HyperION will reconnect it \
                 when recording stops."
            }
            Self::Busy => {
                "The audio device is in use by another application. HyperION will reconnect \
                 automatically when it is free."
            }
            Self::BufferIncreased { .. } => {
                "The audio device could not keep up at {from} samples ({reason}). HyperION \
                 increased the buffer to {to} samples."
            }
            Self::BufferNotOffered { .. } => {
                "The audio device does not offer a buffer of {requested} samples (it offers \
                 {offered}). HyperION is using {opened} samples; the driver's control panel may \
                 allow other sizes."
            }
            Self::DriverSkipped { .. } => {
                "The audio driver {driver} stopped working while it was opening. HyperION is \
                 using {used} instead. To try {driver} again, choose it in Audio Settings."
            }
        }
    }

    /// Placeholder values for [`Notice::template`].
    pub fn args(&self) -> Vec<(&'static str, String)> {
        match self {
            Self::InputUnavailable { error } => vec![("error", error.clone())],
            Self::DriverFallback {
                error,
                driver,
                device,
            } => vec![
                ("error", error.clone()),
                ("driver", driver.clone()),
                ("device", device.clone()),
            ],
            Self::Reconnected | Self::Resumed | Self::RecordingPostponed | Self::Busy => Vec::new(),
            Self::BufferIncreased { from, to, reason } => vec![
                ("from", from.to_string()),
                ("to", to.to_string()),
                ("reason", reason.clone()),
            ],
            Self::BufferNotOffered {
                requested,
                opened,
                offered,
            } => vec![
                ("requested", requested.to_string()),
                ("opened", opened.to_string()),
                ("offered", offered.clone()),
            ],
            Self::DriverSkipped { driver, used } => {
                vec![("driver", driver.clone()), ("used", used.clone())]
            }
        }
    }

    /// Fills `template` (a translation of [`Notice::template`]) with [`Notice::args`].
    pub fn fill(&self, template: &str) -> String {
        let mut text = template.to_owned();
        for (name, value) in self.args() {
            text = text.replace(&format!("{{{name}}}"), &value);
        }
        text
    }

    /// The English text.
    pub fn english(&self) -> String {
        self.fill(self.template())
    }
}

impl fmt::Display for Notice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.english())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_texts_match_legacy() {
        assert_eq!(
            Notice::InputUnavailable {
                error: "48000 Hz runs on only one of the two devices".into()
            }
            .english(),
            "Audio input could not be opened (48000 Hz runs on only one of the two devices). \
             Playback uses output only; choose an input in Audio Settings to record."
        );
        assert_eq!(
            Notice::DriverFallback {
                error: "Device busy".into(),
                driver: "JACK".into(),
                device: "Studio Box A".into()
            }
            .english(),
            "The default audio driver could not start (Device busy). HyperION is using JACK: \
             Studio Box A."
        );
        assert_eq!(
            Notice::Reconnected.english(),
            "The audio device was interrupted by another application. HyperION reconnected it."
        );
        assert_eq!(
            Notice::Resumed.english(),
            "The audio device was interrupted by another application. Audio has resumed."
        );
        assert_eq!(
            Notice::RecordingPostponed.english(),
            "The audio device was interrupted during recording. HyperION will reconnect it when \
             recording stops."
        );
        assert_eq!(
            Notice::Busy.english(),
            "The audio device is in use by another application. HyperION will reconnect \
             automatically when it is free."
        );
        assert_eq!(Notice::Busy.key(), "audio.device.busy");
        assert_eq!(
            Notice::InputUnavailable {
                error: String::new()
            }
            .key(),
            "audio.device.input_unavailable"
        );
    }

    #[test]
    fn translations_are_filled_with_the_same_arguments() {
        let notice = Notice::DriverFallback {
            error: "e".into(),
            driver: "d".into(),
            device: "x".into(),
        };
        assert_eq!(notice.fill("{driver}/{device} ({error})"), "d/x (e)");
        let increased = Notice::BufferIncreased {
            from: 441,
            to: 882,
            reason: "the device clock stalled 3 times in 2 s".into(),
        };
        assert_eq!(increased.key(), "audio.device.buffer_increased");
        let not_offered = Notice::BufferNotOffered {
            requested: 256,
            opened: 512,
            offered: "512".into(),
        };
        assert_eq!(not_offered.key(), "audio.device.buffer_not_offered");
        let skipped = Notice::DriverSkipped {
            driver: "Generic Low Latency Jack Driver".into(),
            used: "Windows Audio".into(),
        };
        assert_eq!(skipped.key(), "audio.device.driver_skipped");
        assert_eq!(
            skipped.english(),
            "The audio driver Generic Low Latency Jack Driver stopped working while it was \
             opening. HyperION is using Windows Audio instead. To try Generic Low Latency Jack \
             Driver again, choose it in Audio Settings."
        );
        assert_eq!(
            not_offered.english(),
            "The audio device does not offer a buffer of 256 samples (it offers 512). HyperION \
             is using 512 samples; the driver's control panel may allow other sizes."
        );
        assert_eq!(
            increased.english(),
            "The audio device could not keep up at 441 samples (the device clock stalled 3 times \
             in 2 s). HyperION increased the buffer to 882 samples."
        );
    }
}
