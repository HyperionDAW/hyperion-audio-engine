//! Loopback latency measurement: the round trip of the running device from output to input.
//!
//! The user connects an output to an input (a cable, or a microphone near the speaker) and
//! starts a measure from the control thread ([`EngineHandle::start_loopback`]). The engine then
//! fades its normal output out, plays [`CLICKS`] short clicks on every output channel and
//! records the first input channel, sample for sample on the same clock as the clicks. When
//! the recording is long enough the probe goes back to the control thread, which looks for
//! each click in the recording and reports the median delay
//! ([`EngineHandle::poll_loopback`]). The normal output fades back in.
//!
//! Real-time side: the probe (click and capture buffers) is allocated on the control thread,
//! comes in through the command queue and leaves through the return queue, also when the
//! measure is refused, interrupted or cancelled; the audio thread only copies samples and
//! never frees it. Nothing starts a measure but that explicit call.
//!
//! The clicks are a fixed, moderate [`CLICK_PEAK`] (-12 dBFS). A measure that finds too few
//! clicks, clicks that disagree, or a silent input ends in a typed [`LoopbackError`] and gives
//! no latency.
//!
//! [`EngineHandle::start_loopback`]: crate::EngineHandle::start_loopback
//! [`EngineHandle::poll_loopback`]: crate::EngineHandle::poll_loopback

use core::fmt;

use hyperion_core::{AudioView, AudioViewMut};

/// Peak of a click: -12 dBFS (linear 0.25).
pub const CLICK_PEAK: f32 = 0.25;
/// Clicks per measure.
pub const CLICKS: usize = 4;
/// Seconds from the start of the measure to the first click.
const FIRST_CLICK_SECONDS: f64 = 0.25;
/// Seconds between two clicks.
const CLICK_SPACING_SECONDS: f64 = 0.35;
/// Seconds the recording goes on after the last click starts.
const TAIL_SECONDS: f64 = 0.6;
/// A click is looked for this long after it was played.
const SEARCH_SECONDS: f64 = 0.3;
/// Pitch of a click: a few cycles of a sine under a Hann window.
const CLICK_HZ: f64 = 2_000.0;
/// Length of a click.
const CLICK_SECONDS: f64 = 0.002;
/// A click is never shorter than this many samples.
const CLICK_MIN_FRAMES: usize = 16;
/// Clicks that must be found.
const MIN_FOUND: usize = 3;
/// Every found click lies this close to the median delay.
const SPREAD_SECONDS: f64 = 0.002;
/// A position counts as an echo of the click when the squared correlation is at least this
/// share of the window's energy times the click's energy.
const MATCH_SHARE: f64 = 0.05;
/// An input that never reaches this level (-80 dBFS) heard nothing.
const SILENT_INPUT: f32 = 1.0e-4;
/// Seconds the normal output takes to fade out at the start and back in at the end.
pub const MUTE_RAMP_SECONDS: f64 = 0.01;

/// Why a measure gave no latency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopbackError {
    /// A measure is already running.
    AlreadyRunning,
    /// The transport plays (or counts in): stop it first. Also ends a running measure.
    TransportRunning,
    /// Something records: a measure would put clicks into it. Also ends a running measure.
    Recording,
    /// The device has no input channel to record.
    NoInput,
    /// The measure was cancelled ([`EngineHandle::cancel_loopback`]).
    ///
    /// [`EngineHandle::cancel_loopback`]: crate::EngineHandle::cancel_loopback
    Cancelled,
    /// The command queue was full; nothing was started.
    QueueFull,
    /// The input stayed silent: nothing is connected, or the input is off.
    InputSilent,
    /// Fewer than three of the clicks came back (`found` did).
    NoEcho {
        /// Clicks found.
        found: u8,
    },
    /// The clicks came back at different times (more than 2 ms apart from their median).
    Scattered,
}

impl fmt::Display for LoopbackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("a latency measure is already running"),
            Self::TransportRunning => f.write_str("the transport is running"),
            Self::Recording => f.write_str("a recording is running"),
            Self::NoInput => f.write_str("the device has no input"),
            Self::Cancelled => f.write_str("the measure was cancelled"),
            Self::QueueFull => f.write_str("the engine's command queue is full"),
            Self::InputSilent => f.write_str("the input stayed silent"),
            Self::NoEcho { found } => write!(f, "only {found} of {CLICKS} clicks came back"),
            Self::Scattered => f.write_str("the clicks came back at different times"),
        }
    }
}

impl std::error::Error for LoopbackError {}

/// A finished measure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopbackMeasure {
    /// Round trip from output to input, in frames (the median over the found clicks).
    pub round_trip_frames: u32,
    /// Clicks found (at least three of [`CLICKS`]).
    pub found: u8,
}

/// Where a measure stands, for [`EngineHandle::poll_loopback`].
///
/// [`EngineHandle::poll_loopback`]: crate::EngineHandle::poll_loopback
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopbackPoll {
    /// No measure was started (or its result was already taken).
    Idle,
    /// Running on the audio thread.
    Measuring,
    /// Done; handed out once.
    Finished(Result<LoopbackMeasure, LoopbackError>),
}

/// The audio-thread half of one measure: the click, where each one starts and the recording.
/// Built on the control thread ([`LoopbackProbe::new`]); see the module documentation.
pub struct LoopbackProbe {
    click: Vec<f32>,
    starts: [usize; CLICKS],
    capture: Vec<f32>,
    written: usize,
    ended: Option<LoopbackError>,
}

impl fmt::Debug for LoopbackProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoopbackProbe")
            .field("frames", &self.capture.len())
            .field("written", &self.written)
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

impl LoopbackProbe {
    /// A probe for a device running at `sample_rate`. Allocates the click and about two
    /// seconds of recording (control thread).
    #[must_use]
    pub fn new(sample_rate: f64) -> Box<Self> {
        let rate = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        let frames = |seconds: f64| {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a few seconds at a positive sample rate"
            )]
            let n = (seconds * rate).round() as usize;
            n
        };
        let length = frames(CLICK_SECONDS).max(CLICK_MIN_FRAMES);
        #[allow(clippy::cast_precision_loss, reason = "a few hundred samples")]
        let click = (0..length)
            .map(|i| {
                let t = i as f64;
                let window = 0.5 - 0.5 * (core::f64::consts::TAU * t / (length - 1) as f64).cos();
                let tone = (core::f64::consts::TAU * CLICK_HZ * t / rate).sin();
                #[allow(clippy::cast_possible_truncation, reason = "audio sample")]
                let s = (window * tone) as f32 * CLICK_PEAK;
                s
            })
            .collect();
        #[allow(clippy::cast_precision_loss, reason = "a click index")]
        let starts = core::array::from_fn(|k| {
            frames(FIRST_CLICK_SECONDS + CLICK_SPACING_SECONDS * k as f64)
        });
        let total = starts[CLICKS - 1] + frames(TAIL_SECONDS);
        Box::new(Self {
            click,
            starts,
            capture: vec![0.0; total],
            written: 0,
            ended: None,
        })
    }

    /// Frames the measure records.
    #[must_use]
    pub fn frames(&self) -> usize {
        self.capture.len()
    }

    /// Done: recorded to the end, or ended early ([`end`](Self::end)).
    pub(crate) fn is_done(&self) -> bool {
        self.ended.is_some() || self.written >= self.capture.len()
    }

    /// Ends the measure early with `reason` (the first reason stays). Real-time safe.
    pub(crate) fn end(&mut self, reason: LoopbackError) {
        if self.ended.is_none() && self.written < self.capture.len() {
            self.ended = Some(reason);
        }
    }

    /// Adds the clicks due in the next `frames` frames to every channel of `output` and
    /// records the first channel of `input`. Real-time safe: copies samples only.
    pub(crate) fn process(
        &mut self,
        input: &AudioView<'_>,
        output: &mut AudioViewMut<'_>,
        frames: usize,
    ) {
        if self.is_done() {
            return;
        }
        if input.num_channels() == 0 {
            self.end(LoopbackError::NoInput);
            return;
        }
        let n = frames.min(self.capture.len() - self.written);
        let start = self.written;
        if let Some(dst) = self.capture.get_mut(start..start + n) {
            let src = input.channel(0);
            for (d, s) in dst.iter_mut().zip(src.iter().take(n)) {
                *d = *s;
            }
        }
        for samples in output.channels_mut() {
            for &at in &self.starts {
                // The part of this click that falls into the block.
                let from = at.max(start);
                let to = (at + self.click.len()).min(start + n);
                for frame in from..to {
                    if let (Some(y), Some(c)) =
                        (samples.get_mut(frame - start), self.click.get(frame - at))
                    {
                        *y += *c;
                    }
                }
            }
        }
        self.written += n;
    }

    /// The measure's result (control thread).
    pub(crate) fn result(&self) -> Result<LoopbackMeasure, LoopbackError> {
        if let Some(reason) = self.ended {
            return Err(reason);
        }
        analyse(
            &self.capture,
            &self.starts,
            &self.click,
            self.spread_frames(),
        )
    }

    fn spread_frames(&self) -> usize {
        // The click spacing in frames over the spacing in seconds gives back the rate.
        let spacing = self.starts[1] - self.starts[0];
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "a few milliseconds of frames"
        )]
        let spread = (spacing as f64 / CLICK_SPACING_SECONDS * SPREAD_SECONDS).round() as usize;
        spread
    }
}

/// Finds each click of `click` (played at `starts`) in `capture` and returns the median delay.
fn analyse(
    capture: &[f32],
    starts: &[usize],
    click: &[f32],
    spread: usize,
) -> Result<LoopbackMeasure, LoopbackError> {
    let loudest = capture.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    if loudest < SILENT_INPUT {
        return Err(LoopbackError::InputSilent);
    }
    let click_energy: f64 = click.iter().map(|c| f64::from(*c) * f64::from(*c)).sum();
    let len = click.len();
    let search = if starts.len() > 1 {
        // The search window in frames, from the spacing as in `spread_frames`.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "a fraction of a second of frames"
        )]
        let s = ((starts[1] - starts[0]) as f64 / CLICK_SPACING_SECONDS * SEARCH_SECONDS) as usize;
        s
    } else {
        0
    };
    let mut delays = [0usize; CLICKS];
    let mut found = 0usize;
    for &at in starts.iter().take(CLICKS) {
        let Some(window) = capture.get(at..) else {
            continue;
        };
        if window.len() < len {
            continue;
        }
        // Energy of the sliding window, updated sample by sample.
        let mut energy: f64 = window[..len]
            .iter()
            .map(|s| f64::from(*s) * f64::from(*s))
            .sum();
        let mut best: Option<(usize, f64)> = None;
        for lag in 0..=search {
            if lag + len > window.len() {
                break;
            }
            if lag > 0 {
                let out = f64::from(window[lag - 1]);
                let inn = f64::from(window[lag + len - 1]);
                energy = (energy - out * out + inn * inn).max(0.0);
            }
            let dot: f64 = window[lag..lag + len]
                .iter()
                .zip(click)
                .map(|(s, c)| f64::from(*s) * f64::from(*c))
                .sum();
            let squared = dot * dot;
            if energy > 0.0
                && squared >= MATCH_SHARE * energy * click_energy
                && best.is_none_or(|(_, b)| squared > b)
            {
                best = Some((lag, squared));
            }
        }
        if let Some((lag, _)) = best {
            delays[found] = lag;
            found += 1;
        }
    }
    let found_u8 = u8::try_from(found).unwrap_or(u8::MAX);
    if found < MIN_FOUND {
        return Err(LoopbackError::NoEcho { found: found_u8 });
    }
    let delays = &mut delays[..found];
    delays.sort_unstable();
    let median = if found % 2 == 1 {
        delays[found / 2]
    } else {
        (delays[found / 2 - 1] + delays[found / 2]).div_ceil(2)
    };
    if delays.iter().any(|d| d.abs_diff(median) > spread) {
        return Err(LoopbackError::Scattered);
    }
    Ok(LoopbackMeasure {
        round_trip_frames: u32::try_from(median).unwrap_or(u32::MAX),
        found: found_u8,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 48_000.0;

    /// The probe's output fed back into its input `delay` frames later, at `gain`, with the
    /// clicks listed in `drop` missing and `jitter[k]` extra frames on click `k`.
    fn echo(
        delay: usize,
        gain: f32,
        drop: &[usize],
        jitter: [usize; CLICKS],
    ) -> Box<LoopbackProbe> {
        let mut probe = LoopbackProbe::new(RATE);
        let frames = probe.frames();
        for (k, &at) in probe.starts.clone().iter().enumerate() {
            if drop.contains(&k) {
                continue;
            }
            for (i, c) in probe.click.clone().iter().enumerate() {
                if let Some(s) = probe.capture.get_mut(at + delay + jitter[k] + i) {
                    *s += c * gain;
                }
            }
        }
        probe.written = frames;
        probe
    }

    #[test]
    fn the_click_is_moderate_and_the_probe_about_two_seconds() {
        let probe = LoopbackProbe::new(RATE);
        let peak = probe.click.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak <= CLICK_PEAK && peak > CLICK_PEAK * 0.9, "{peak}");
        assert_eq!(probe.click.len(), 96);
        assert_eq!(probe.starts, [12_000, 28_800, 45_600, 62_400]);
        assert_eq!(probe.frames(), 62_400 + 28_800);
        assert_eq!(probe.spread_frames(), 96);
        // At a low rate the click keeps its minimum length.
        assert_eq!(LoopbackProbe::new(4_000.0).click.len(), 16);
    }

    #[test]
    fn the_median_delay_of_the_found_clicks_is_the_round_trip() {
        let got = echo(1234, 0.3, &[], [0; CLICKS]).result();
        assert_eq!(
            got,
            Ok(LoopbackMeasure {
                round_trip_frames: 1234,
                found: 4
            })
        );
        // Three clicks are enough, and a little noise in the delays is fine.
        let got = echo(500, 0.05, &[2], [0, 10, 0, 30]).result().unwrap();
        assert_eq!((got.round_trip_frames, got.found), (510, 3));
        // A polarity-inverted echo is found at the same place.
        let got = echo(777, -0.2, &[], [0; CLICKS]).result().unwrap();
        assert_eq!(got.round_trip_frames, 777);
    }

    #[test]
    fn a_failed_measure_is_a_typed_error() {
        assert_eq!(
            echo(100, 0.0, &[], [0; CLICKS]).result(),
            Err(LoopbackError::InputSilent)
        );
        assert_eq!(
            echo(100, 0.3, &[0, 3], [0; CLICKS]).result(),
            Err(LoopbackError::NoEcho { found: 2 })
        );
        // Beyond the search window nothing comes back.
        assert_eq!(
            echo(15_000, 0.3, &[], [0; CLICKS]).result(),
            Err(LoopbackError::NoEcho { found: 0 })
        );
        assert_eq!(
            echo(100, 0.3, &[], [0, 0, 400, 400]).result(),
            Err(LoopbackError::Scattered)
        );
        let mut probe = LoopbackProbe::new(RATE);
        probe.end(LoopbackError::Cancelled);
        probe.end(LoopbackError::Recording);
        assert!(probe.is_done());
        assert_eq!(probe.result(), Err(LoopbackError::Cancelled));
    }
}
