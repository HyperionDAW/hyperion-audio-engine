//! Reference A/B in the monitor path (Advanced Mixer).
//!
//! A finished song (the reference, B) can be heard instead of the mix (A) at the Control Room
//! input: behind the master gain, mute, balance, loop bridge, the master loudness meter and
//! the master peaks, in front of the Main and Phones routes. A Phones cue mix is never
//! replaced. Nothing behind that point feeds a recorder, a track, a send or a meter of the
//! mix, so the reference never reaches a rendered file; an engine in
//! [`ProcessMode::Offline`](hyperion_core::ProcessMode::Offline) refuses it outright.
//!
//! * The control side decodes and resamples the song to the engine rate (the engine does no
//!   file I/O), measures its integrated loudness, and sends a [`ReferenceVoice`] with
//!   [`EngineHandle::set_reference`](crate::EngineHandle::set_reference). A voice longer
//!   than [`MAX_REFERENCE_SECONDS`] or at another rate than the engine's is refused
//!   ([`ReferenceError`]); a replaced or removed voice goes back through the garbage queue.
//! * [`ReferenceShared`] (atomics, any thread) holds what the user switches: A or B, the
//!   reference gain (the loudness match, [`match_gain_db`]), the start offset and an
//!   optional loop. The audio thread publishes the reference's own peak and short-term
//!   loudness there.
//! * B follows the transport: while it rolls the reference plays at `song position − start
//!   offset` (wrapped into the loop when one is set); on Stop it fades out over
//!   [`REFERENCE_SWITCH_SECONDS`], with no tail. A switch between A and B cross-fades over
//!   the same time; both keep running, so a switch lands on the same bar.

use core::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;

use hyperion_core::AudioBuffer;
use hyperion_rt::AtomicF32;

use crate::audition::AuditionSource;
use crate::mixer::short_term::ShortTermLoudness;

/// The longest reference the engine takes, in seconds (about 330 MB of stereo `f32` at
/// 48 kHz).
pub const MAX_REFERENCE_SECONDS: f64 = 900.0;
/// Time an A/B switch, a Stop or a Play takes to fade, in seconds.
pub const REFERENCE_SWITCH_SECONDS: f64 = 0.010;
/// Time the reference gain takes to follow a change, in seconds (to about 99 %).
pub const REFERENCE_GAIN_SECONDS: f64 = 0.050;
/// The reference gain stays within this many dB of 0.
pub const REFERENCE_GAIN_DB_LIMIT: f32 = 24.0;
/// Loudness readings at or below this many LUFS count as unmeasured.
const UNMEASURED_LUFS: f32 = -70.0;

/// Why a reference was refused.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ReferenceError {
    /// Longer than [`MAX_REFERENCE_SECONDS`].
    TooLong {
        /// Its length in seconds.
        seconds: f64,
    },
    /// Its sample rate is not the engine's: resample it to `engine` first.
    RateMismatch {
        /// The audio's rate.
        source: f64,
        /// The engine's rate.
        engine: f64,
    },
}

impl core::fmt::Display for ReferenceError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TooLong { seconds } => write!(
                f,
                "the reference is {:.0} minutes long; at most {:.0} minutes can be loaded",
                seconds / 60.0,
                MAX_REFERENCE_SECONDS / 60.0
            ),
            Self::RateMismatch { source, engine } => write!(
                f,
                "the reference is at {source} Hz, the engine runs at {engine} Hz"
            ),
        }
    }
}

impl std::error::Error for ReferenceError {}

/// Why [`EngineHandle::set_reference`](crate::EngineHandle::set_reference) sent nothing.
#[derive(Debug)]
pub enum SetReferenceError {
    /// The reference was refused before sending.
    Refused(ReferenceError),
    /// The command queue is full.
    Queue(crate::protocol::SendError),
}

impl core::fmt::Display for SetReferenceError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Refused(error) => error.fmt(f),
            Self::Queue(_) => f.write_str("the engine's command queue is full"),
        }
    }
}

impl std::error::Error for SetReferenceError {}

/// A decoded reference song at the engine's rate.
#[derive(Debug)]
pub struct ReferenceVoice {
    source: Arc<AuditionSource>,
}

impl ReferenceVoice {
    /// A reference over `source` for an engine running at `engine_rate`.
    ///
    /// # Errors
    /// The audio is longer than [`MAX_REFERENCE_SECONDS`] or not at `engine_rate`.
    pub fn new(source: Arc<AuditionSource>, engine_rate: f64) -> Result<Self, ReferenceError> {
        if (source.sample_rate() - engine_rate).abs() > 1.0e-6 {
            return Err(ReferenceError::RateMismatch {
                source: source.sample_rate(),
                engine: engine_rate,
            });
        }
        #[allow(clippy::cast_precision_loss, reason = "a length in seconds")]
        let seconds = source.frames() as f64 / source.sample_rate();
        if seconds > MAX_REFERENCE_SECONDS {
            return Err(ReferenceError::TooLong { seconds });
        }
        Ok(Self { source })
    }

    /// The audio's sample rate.
    #[must_use]
    pub fn sample_rate(&self) -> f64 {
        self.source.sample_rate()
    }

    /// Frames per channel.
    #[must_use]
    pub fn frames(&self) -> usize {
        self.source.frames()
    }
}

/// The reference gain that brings a reference measured at `reference_lufs` to the mix's
/// `mix_lufs`, clamped to ±[`REFERENCE_GAIN_DB_LIMIT`]; `None` while either is unmeasured
/// (missing, not finite or at or below −70 LUFS).
#[must_use]
pub fn match_gain_db(mix_lufs: Option<f32>, reference_lufs: Option<f32>) -> Option<f32> {
    let measured = |l: Option<f32>| l.filter(|l| l.is_finite() && *l > UNMEASURED_LUFS);
    let (mix, reference) = (measured(mix_lufs)?, measured(reference_lufs)?);
    Some((mix - reference).clamp(-REFERENCE_GAIN_DB_LIMIT, REFERENCE_GAIN_DB_LIMIT))
}

/// What is heard at the monitor outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReferenceListen {
    /// The mix (A).
    #[default]
    Mix,
    /// The reference (B).
    Reference,
}

/// The reference settings and readings shared with the audio thread.
#[derive(Debug)]
pub struct ReferenceShared {
    listen: AtomicBool,
    gain_db: AtomicF32,
    start_offset: AtomicI64,
    loop_start: AtomicI64,
    loop_end: AtomicI64,
    loaded: AtomicBool,
    peak: [AtomicF32; 2],
    short_term: AtomicF32,
}

impl Default for ReferenceShared {
    fn default() -> Self {
        Self {
            listen: AtomicBool::new(false),
            gain_db: AtomicF32::new(0.0),
            start_offset: AtomicI64::new(0),
            loop_start: AtomicI64::new(0),
            loop_end: AtomicI64::new(0),
            loaded: AtomicBool::new(false),
            peak: [AtomicF32::new(0.0), AtomicF32::new(0.0)],
            short_term: AtomicF32::new(f32::NAN),
        }
    }
}

impl ReferenceShared {
    /// Switches between the mix and the reference; heard from the next block. Without a
    /// reference loaded the mix is heard either way. Any thread.
    pub fn set_listen(&self, listen: ReferenceListen) {
        self.listen
            .store(listen == ReferenceListen::Reference, Ordering::Relaxed);
    }

    /// What was asked to be heard.
    pub fn listen(&self) -> ReferenceListen {
        if self.listen.load(Ordering::Relaxed) {
            ReferenceListen::Reference
        } else {
            ReferenceListen::Mix
        }
    }

    /// The reference gain in dB (the loudness match), clamped to ±[`REFERENCE_GAIN_DB_LIMIT`];
    /// a value that is not finite is 0. It applies to the reference only. Any thread.
    pub fn set_gain_db(&self, gain_db: f32) {
        let gain_db = if gain_db.is_finite() {
            gain_db.clamp(-REFERENCE_GAIN_DB_LIMIT, REFERENCE_GAIN_DB_LIMIT)
        } else {
            0.0
        };
        self.gain_db.store(gain_db, Ordering::Relaxed);
    }

    /// The reference gain in dB.
    pub fn gain_db(&self) -> f32 {
        self.gain_db.load(Ordering::Relaxed)
    }

    /// The song position (engine samples) where the reference's first frame plays; negative
    /// starts it before the song. Any thread.
    pub fn set_start_offset(&self, samples: i64) {
        self.start_offset.store(samples, Ordering::Relaxed);
    }

    /// The start offset in samples.
    pub fn start_offset(&self) -> i64 {
        self.start_offset.load(Ordering::Relaxed)
    }

    /// Loops the reference frames `start..end` (`None`, or an empty range: no loop). Any
    /// thread.
    pub fn set_loop(&self, range: Option<(i64, i64)>) {
        let (start, end) = range
            .filter(|(start, end)| *start >= 0 && end > start)
            .unwrap_or((0, 0));
        // The end goes to 0 in between: no loop while the start changes. A reader that already
        // took the old start can still pair it with the new end; it plays one block from
        // there and is right again in the next.
        self.loop_end.store(0, Ordering::Relaxed);
        self.loop_start.store(start, Ordering::Relaxed);
        self.loop_end.store(end, Ordering::Relaxed);
    }

    /// The loop range in reference frames.
    pub fn loop_range(&self) -> Option<(i64, i64)> {
        let (start, end) = (
            self.loop_start.load(Ordering::Relaxed),
            self.loop_end.load(Ordering::Relaxed),
        );
        (start >= 0 && end > start).then_some((start, end))
    }

    /// Published by the audio thread: a reference is loaded.
    pub fn loaded(&self) -> bool {
        self.loaded.load(Ordering::Relaxed)
    }

    /// The highest sample (L, R, linear, after the reference gain) since the last call, then
    /// starts again from 0. Any thread.
    pub fn take_peak(&self) -> [f32; 2] {
        [
            self.peak[0].swap(0.0, Ordering::Relaxed),
            self.peak[1].swap(0.0, Ordering::Relaxed),
        ]
    }

    /// The reference's short-term (3 s) loudness after its gain, `None` before 3 s of it
    /// played and for silence.
    pub fn short_term_lufs(&self) -> Option<f32> {
        Some(self.short_term.load(Ordering::Relaxed)).filter(|l| l.is_finite())
    }
}

/// Linear gain of a level in dB.
fn gain_from_db(db: f32) -> f32 {
    10.0f32.powf(db * 0.05)
}

/// The audio thread's side.
#[derive(Debug)]
pub(crate) struct ReferenceRt {
    voice: Option<Box<ReferenceVoice>>,
    sample_rate: f64,
    /// 0: the mix is heard, 1: the reference.
    mix: f32,
    /// 0: the reference is silent (stopped), 1: it plays.
    play: f32,
    /// Current reference gain (linear).
    gain: f32,
    /// Fade step per sample of [`Self::mix`] and [`Self::play`].
    switch_step: f32,
    /// One-pole coefficient of the gain.
    gain_coefficient: f32,
    /// The reference frame the next sample reads.
    cursor: i64,
    /// The reference signal of the current block, after its gain (the meter's input).
    scratch: AudioBuffer,
    /// Frames of the current block written to the scratch.
    filled: usize,
    meter: ShortTermLoudness,
}

impl ReferenceRt {
    /// A side for a stream at `sample_rate` with blocks of at most `max_block` frames.
    /// Allocates.
    pub(crate) fn new(sample_rate: f64, max_block: usize) -> Self {
        let rate = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        #[allow(clippy::cast_possible_truncation, reason = "a step in 0..=1")]
        let switch_step = (1.0 / (rate * REFERENCE_SWITCH_SECONDS).max(1.0)) as f32;
        // exp(-1 / (tau * rate)) with tau a fifth of the gain time: 99 % after it.
        #[allow(clippy::cast_possible_truncation, reason = "a coefficient in 0..1")]
        let gain_coefficient = (-5.0 / (rate * REFERENCE_GAIN_SECONDS)).exp() as f32;
        let block = max_block.max(1);
        Self {
            voice: None,
            sample_rate: rate,
            mix: 0.0,
            play: 0.0,
            gain: 1.0,
            switch_step,
            gain_coefficient,
            cursor: 0,
            scratch: AudioBuffer::new(2, block),
            filled: 0,
            meter: ShortTermLoudness::new(rate),
        }
    }

    /// Takes `voice` (or none) and returns the voice it replaces, or `voice` itself when it
    /// is at another rate than the stream's (refused). A new reference fades in. Real-time
    /// safe.
    pub(crate) fn replace(
        &mut self,
        shared: &ReferenceShared,
        voice: Option<Box<ReferenceVoice>>,
    ) -> Option<Box<ReferenceVoice>> {
        if let Some(new) = voice.as_ref()
            && (new.sample_rate() - self.sample_rate).abs() > 1.0e-6
        {
            return voice;
        }
        self.play = 0.0;
        self.meter.reset();
        shared.short_term.store(f32::NAN, Ordering::Relaxed);
        shared.loaded.store(voice.is_some(), Ordering::Relaxed);
        core::mem::replace(&mut self.voice, voice)
    }

    /// Something to do this block: a reference is loaded or the mix still fades back in.
    pub(crate) fn active(&self) -> bool {
        self.voice.is_some() || self.mix > 0.0
    }

    /// One segment of the block, in place on the master's first two channels: `start` is the
    /// segment's song position, `offset` its first frame in the block. Real-time safe.
    pub(crate) fn segment(
        &mut self,
        shared: &ReferenceShared,
        left: &mut [f32],
        right: &mut [f32],
        offset: usize,
        start: i64,
        rolling: bool,
    ) {
        let frames = left.len().min(right.len());
        let mix_target = if self.voice.is_some() && shared.listen.load(Ordering::Relaxed) {
            1.0
        } else {
            0.0
        };
        let play_target = if rolling { 1.0 } else { 0.0 };
        let gain_target = gain_from_db(shared.gain_db.load(Ordering::Relaxed));
        let loop_range = shared.loop_range();
        if rolling {
            self.cursor = start.saturating_sub(shared.start_offset.load(Ordering::Relaxed));
        }
        let step = self.switch_step;
        let toward = |value: f32, target: f32| {
            if value < target {
                (value + step).min(target)
            } else {
                (value - step).max(target)
            }
        };
        let voice = self.voice.as_deref();
        for i in 0..frames {
            self.mix = toward(self.mix, mix_target);
            self.play = toward(self.play, play_target);
            self.gain = gain_target + (self.gain - gain_target) * self.gain_coefficient;
            let (mut l, mut r) = (0.0, 0.0);
            if let Some(voice) = voice
                && self.play > 0.0
                && let Some(frame) = wrap(self.cursor, loop_range)
                && let Ok(index) = usize::try_from(frame)
                && index < voice.source.frames()
            {
                #[allow(clippy::cast_precision_loss, reason = "a frame index")]
                let at = index as f64;
                let level = self.gain * self.play;
                l = voice.source.sample(0, at) * level;
                r = voice.source.sample(1, at) * level;
            }
            self.cursor = self.cursor.saturating_add(1);
            if let Some(s) = self.scratch.channel_mut(0).get_mut(offset + i) {
                *s = l;
            }
            if let Some(s) = self.scratch.channel_mut(1).get_mut(offset + i) {
                *s = r;
            }
            let m = self.mix;
            left[i] = left[i] * (1.0 - m) + l * m;
            right[i] = right[i] * (1.0 - m) + r * m;
        }
        self.filled = self.filled.max(offset + frames);
    }

    /// End of the block: publishes the reference's peak and short-term loudness. Real-time
    /// safe.
    pub(crate) fn finish(&mut self, shared: &ReferenceShared) {
        let filled = core::mem::take(&mut self.filled);
        if self.voice.is_none() {
            return;
        }
        let view = self.scratch.view();
        let view = view.slice(0..filled.min(view.frames()));
        for (ch, cell) in shared.peak.iter().enumerate() {
            let peak = view.channel(ch).iter().fold(0.0f32, |p, s| p.max(s.abs()));
            if peak > 0.0 {
                cell.fetch_max(peak, Ordering::Relaxed);
            }
        }
        self.meter.process(&view);
        shared
            .short_term
            .store(self.meter.lufs().unwrap_or(f32::NAN), Ordering::Relaxed);
    }
}

/// The reference frame `frame` plays, wrapped into `loop_range` once it passed the loop's
/// start; `None` before the reference's start.
fn wrap(frame: i64, loop_range: Option<(i64, i64)>) -> Option<i64> {
    if frame < 0 {
        return None;
    }
    Some(match loop_range {
        Some((start, end)) if frame >= end => start + (frame - start).rem_euclid(end - start),
        _ => frame,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48_000.0;

    fn voice(frames: usize, level: f32) -> Box<ReferenceVoice> {
        let source = AuditionSource::new(vec![vec![level; frames]; 2], SR).unwrap();
        Box::new(ReferenceVoice::new(Arc::new(source), SR).unwrap())
    }

    #[test]
    fn a_reference_that_is_too_long_or_at_another_rate_is_refused() {
        let long = AuditionSource::new(vec![vec![0.0; 1000]], 1.0).unwrap();
        assert!(matches!(
            ReferenceVoice::new(Arc::new(long), 1.0),
            Err(ReferenceError::TooLong { .. })
        ));
        let other = Arc::new(AuditionSource::new(vec![vec![0.0; 10]], 44_100.0).unwrap());
        assert_eq!(
            ReferenceVoice::new(other, SR).unwrap_err(),
            ReferenceError::RateMismatch {
                source: 44_100.0,
                engine: SR
            }
        );
    }

    #[test]
    fn the_match_gain_is_clamped_and_needs_both_readings() {
        assert_eq!(match_gain_db(Some(-14.0), Some(-9.0)), Some(-5.0));
        assert_eq!(match_gain_db(Some(-10.0), Some(-60.0)), Some(24.0));
        assert_eq!(match_gain_db(None, Some(-9.0)), None);
        assert_eq!(match_gain_db(Some(-14.0), Some(-80.0)), None);
        assert_eq!(match_gain_db(Some(f32::NAN), Some(-9.0)), None);
    }

    #[test]
    fn loops_wrap_after_their_end_and_nothing_plays_before_the_start() {
        assert_eq!(wrap(-1, None), None);
        assert_eq!(wrap(5, Some((10, 20))), Some(5));
        assert_eq!(wrap(20, Some((10, 20))), Some(10));
        assert_eq!(wrap(35, Some((10, 20))), Some(15));
        let shared = ReferenceShared::default();
        shared.set_loop(Some((30, 10)));
        assert_eq!(shared.loop_range(), None);
        shared.set_loop(Some((10, 30)));
        assert_eq!(shared.loop_range(), Some((10, 30)));
    }

    #[test]
    fn a_voice_at_another_rate_comes_back_and_nothing_is_loaded() {
        let shared = ReferenceShared::default();
        let mut rt = ReferenceRt::new(44_100.0, 64);
        let refused = rt.replace(&shared, Some(voice(100, 0.5)));
        assert!(refused.is_some());
        assert!(!shared.loaded() && !rt.active());
    }

    /// Runs `blocks` blocks of 64 frames of a 0.25 mix; the last left sample.
    fn run(rt: &mut ReferenceRt, shared: &ReferenceShared, blocks: usize, rolling: bool) -> f32 {
        let mut last = 0.0;
        for block in 0..blocks {
            let (mut left, mut right) = ([0.25f32; 64], [0.25f32; 64]);
            #[allow(clippy::cast_possible_wrap, reason = "test")]
            let start = (block * 64) as i64;
            rt.segment(shared, &mut left, &mut right, 0, start, rolling);
            rt.finish(shared);
            last = left[63];
        }
        last
    }

    #[test]
    fn b_plays_while_rolling_and_stop_fades_it_out_within_the_switch_time() {
        let shared = ReferenceShared::default();
        let mut rt = ReferenceRt::new(SR, 64);
        assert!(rt.replace(&shared, Some(voice(48_000, 0.5))).is_none());
        shared.set_listen(ReferenceListen::Reference);
        assert!((run(&mut rt, &shared, 20, true) - 0.5).abs() < 1.0e-4);
        // Stop: silent after 10 ms (480 frames), falling smoothly before.
        let mut previous = 0.5f32;
        let mut largest = 0.0f32;
        for _ in 0..10 {
            let (mut left, mut right) = ([0.25f32; 64], [0.25f32; 64]);
            rt.segment(&shared, &mut left, &mut right, 0, 0, false);
            rt.finish(&shared);
            for s in left {
                largest = largest.max((s - previous).abs());
                previous = s;
            }
        }
        assert!(previous.abs() < f32::EPSILON, "{previous}");
        assert!(largest < 0.002, "{largest}");
        // A: the mix again.
        shared.set_listen(ReferenceListen::Mix);
        assert!((run(&mut rt, &shared, 20, false) - 0.25).abs() < 1.0e-6);
    }

    #[test]
    fn removing_the_reference_brings_the_mix_back_even_while_b_is_selected() {
        let shared = ReferenceShared::default();
        let mut rt = ReferenceRt::new(SR, 64);
        rt.replace(&shared, Some(voice(48_000, 0.5)));
        shared.set_listen(ReferenceListen::Reference);
        run(&mut rt, &shared, 20, true);
        assert!(rt.replace(&shared, None).is_some());
        assert!(!shared.loaded());
        assert!((run(&mut rt, &shared, 20, true) - 0.25).abs() < 1.0e-6);
        assert!(!rt.active());
    }

    /// Cost of one 256-frame block with a reference loaded and B heard (read, gain, cross-fade
    /// state, peak, short-term loudness). Run with
    /// `cargo test -p hyperion-engine --release --lib -- --ignored measure_reference_cost --nocapture`.
    #[test]
    #[ignore = "measurement"]
    fn measure_reference_cost() {
        let shared = ReferenceShared::default();
        let mut rt = ReferenceRt::new(SR, 256);
        rt.replace(&shared, Some(voice(48_000 * 60, 0.5)));
        shared.set_listen(ReferenceListen::Reference);
        let blocks = 20_000;
        let mut best = f64::MAX;
        for _ in 0..5 {
            let start = std::time::Instant::now();
            for block in 0..blocks {
                let (mut left, mut right) = ([0.25f32; 256], [0.25f32; 256]);
                #[allow(clippy::cast_possible_wrap, reason = "measurement")]
                let at = ((block * 256) % (48_000 * 50)) as i64;
                rt.segment(&shared, &mut left, &mut right, 0, at, true);
                rt.finish(&shared);
                core::hint::black_box(&left);
            }
            #[allow(clippy::cast_precision_loss, reason = "measurement")]
            let per_block = start.elapsed().as_secs_f64() * 1.0e6 / blocks as f64;
            best = best.min(per_block);
        }
        println!("256-frame stereo block with the reference heard: {best:.2} us");
    }
}
