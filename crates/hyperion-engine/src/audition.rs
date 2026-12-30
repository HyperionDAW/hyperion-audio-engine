//! Preview voice ("audition"): plays one decoded sound on top of the mix, independent of the
//! transport, for browsers that let the user listen to a file before placing it.
//!
//! The control side decodes the file (the engine does no file I/O), wraps the audio in an
//! [`AuditionSource`] and sends an [`AuditionVoice`] with
//! [`EngineHandle::start_audition`](crate::EngineHandle::start_audition). The audio thread only
//! reads the buffer: no allocation, no lock. A replaced or finished voice travels back through
//! the garbage queue, so the buffer is never freed on the audio thread.
//!
//! The voice is added to the first two master channels in front of the master gain, so the
//! master fader scales it and the master and output meters show it; the programme loudness does not
//! hear it. It is not part of the session: it sounds while the transport is stopped, is not
//! recorded, not seen by a track meter and not delay-compensated.
//!
//! Edges (legacy browser preview): every voice
//! fades in over 6 ms (at least 16 frames, at most 20 ms) and fades out over the last 50 ms
//! before its end, whether that is the end of the sound or the time limit. A voice that is
//! stopped or replaced leaves with the short [`AUDITION_FADE_FRAMES`] fade instead.
//!
//! Playback speed is a plain resampling ratio (tape style: speed and pitch move together).
//! A tempo-synced preview that keeps its pitch is a voice with
//! [`AuditionVoice::pitch_locked`]: its tempo is set apart from the speed and the sound is
//! rebuilt from aligned grains (`hyperion_dsp::wsola`, the stretcher of the arrangement's
//! clips: evaluated per output sample from plain state, without allocation).

use core::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use hyperion_dsp::wsola::{
    AlignState, LoopReverse, StretchAlgorithm, StretchSource, WsolaConfig, read_stretched,
};

use crate::clip::{ClipModState, ClipModulation, ClipModulationRt, pan_balance};
use crate::pattern::LfoTarget;

/// The sample editor's sound settings on its preview (legacy editor audition): the clip's
/// envelope, LFO and filter with the arrangement's own math ([`ClipModulationRt::apply`]),
/// after the clip's balance pan ([`pan_balance`]). The clock is output time from the start
/// of the voice. A pitch LFO moves the read speed by `2^value` (legacy: the source speed is
/// integrated, the LFO's clock stays in output time); the arrangement ignores it.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AuditionShaping {
    /// Envelope, LFO and filter.
    pub modulation: ClipModulation,
    /// Balance pan `-1..=1`.
    pub pan: f32,
}

/// Length of the fade-out when a voice is stopped or replaced, in output frames.
pub const AUDITION_FADE_FRAMES: u32 = 96;
/// Fade-in of every voice, in seconds of output (legacy: 6 ms, at least
/// [`AUDITION_FADE_IN_MIN_FRAMES`] frames and at most [`AUDITION_FADE_IN_MAX_SECONDS`]).
pub const AUDITION_FADE_IN_SECONDS: f64 = 0.006;
/// Shortest fade-in, in output frames.
pub const AUDITION_FADE_IN_MIN_FRAMES: f64 = 16.0;
/// Longest fade-in, in seconds of output.
pub const AUDITION_FADE_IN_MAX_SECONDS: f64 = 0.02;
/// Fade-out before the end of the sound or the time limit, in seconds of output (legacy 50 ms).
pub const AUDITION_END_FADE_SECONDS: f64 = 0.05;

/// Decoded audio of a preview: one `Vec` per channel, equal lengths; or a stream that a
/// producer thread fills while it plays ([`AuditionSource::streaming`]).
#[derive(Debug, Clone, PartialEq)]
pub struct AuditionSource {
    channels: Arc<Vec<Vec<f32>>>,
    frames: usize,
    sample_rate: f64,
    stream: Option<Arc<StreamRing>>,
}

/// Length of the fade when a stream runs dry and when it recovers, in output frames.
pub const AUDITION_UNDERRUN_FADE_FRAMES: u32 = 64;

/// Single-producer single-consumer ring of stereo frames between a producer thread and the
/// audio thread. Samples are `f32` bits in atomics, so neither side needs `unsafe` or a lock:
/// the producer stores samples, then publishes them with a release store of `write`; the audio
/// thread acquires `write`, reads, and hands frames back with a release store of `read`.
pub(crate) struct StreamRing {
    /// Interleaved left/right `f32` bits, `2 * capacity` slots.
    slots: Box<[AtomicU32]>,
    capacity: u64,
    /// Frames written so far (monotonic).
    write: AtomicU64,
    /// Frames the reader no longer needs (monotonic, never above `write`).
    read: AtomicU64,
    /// The producer wrote its last frame.
    finished: AtomicBool,
    /// The voice ended (played out, stopped, replaced or dropped): the producer can stop.
    closed: AtomicBool,
    /// A voice took the stream (only one may read it).
    claimed: AtomicBool,
}

impl fmt::Debug for StreamRing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamRing")
            .field("capacity", &self.capacity)
            .field("write", &self.write.load(Ordering::Relaxed))
            .field("read", &self.read.load(Ordering::Relaxed))
            .field("finished", &self.finished.load(Ordering::Relaxed))
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish()
    }
}

impl PartialEq for StreamRing {
    /// The same ring (a stream equals only itself).
    fn eq(&self, other: &Self) -> bool {
        core::ptr::eq(self, other)
    }
}

impl StreamRing {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the slot index is below 2 * capacity, which fits usize"
    )]
    fn slot(&self, frame: u64, channel: usize) -> f32 {
        let index = (frame % self.capacity) as usize * 2 + channel;
        self.slots
            .get(index)
            .map_or(0.0, |s| f32::from_bits(s.load(Ordering::Relaxed)))
    }
}

/// The producer's end of a streaming preview ([`AuditionSource::streaming`]). Feed it from a
/// worker thread (never the UI or audio thread); [`finish`](Self::finish) it after the last
/// frame. Dropping it finishes the stream.
#[derive(Debug)]
pub struct AuditionStreamWriter {
    ring: Arc<StreamRing>,
    sample_rate: f64,
}

impl AuditionStreamWriter {
    /// Appends stereo frames (`right` empty: mono, `left` on both channels; otherwise the
    /// shorter slice sets the count). Writes as many as fit and returns that number; the rest
    /// waits for the reader ([`free_frames`](Self::free_frames)). Nothing is written after
    /// [`finish`](Self::finish) or once the voice has ended ([`is_closed`](Self::is_closed)).
    pub fn write(&mut self, left: &[f32], right: &[f32]) -> usize {
        let ring = &*self.ring;
        if ring.finished.load(Ordering::Relaxed) || ring.closed.load(Ordering::Relaxed) {
            return 0;
        }
        let frames = if right.is_empty() {
            left.len()
        } else {
            left.len().min(right.len())
        };
        let count = frames.min(self.free_frames());
        let start = ring.write.load(Ordering::Relaxed);
        for i in 0..count {
            let (l, r) = (
                left.get(i).copied().unwrap_or(0.0),
                right.get(i).or(left.get(i)).copied().unwrap_or(0.0),
            );
            let frame = start + i as u64;
            #[allow(
                clippy::cast_possible_truncation,
                reason = "the slot index is below 2 * capacity, which fits usize"
            )]
            let index = (frame % ring.capacity) as usize * 2;
            if let Some(slot) = ring.slots.get(index) {
                slot.store(l.to_bits(), Ordering::Relaxed);
            }
            if let Some(slot) = ring.slots.get(index + 1) {
                slot.store(r.to_bits(), Ordering::Relaxed);
            }
        }
        ring.write.store(start + count as u64, Ordering::Release);
        count
    }

    /// Frames that fit now.
    #[must_use]
    pub fn free_frames(&self) -> usize {
        let ring = &*self.ring;
        let used = ring.write.load(Ordering::Relaxed) - ring.read.load(Ordering::Acquire);
        usize::try_from(ring.capacity.saturating_sub(used)).unwrap_or(usize::MAX)
    }

    /// Frames written and not yet played (what the reader still has to go).
    #[must_use]
    pub fn buffered_frames(&self) -> usize {
        let ring = &*self.ring;
        let used = ring.write.load(Ordering::Relaxed) - ring.read.load(Ordering::Acquire);
        usize::try_from(used).unwrap_or(usize::MAX)
    }

    /// Frames written so far.
    #[must_use]
    pub fn written_frames(&self) -> u64 {
        self.ring.write.load(Ordering::Relaxed)
    }

    /// Marks the end: the voice plays what was written (with the 50 ms end fade, shorter when
    /// less is left) and finishes.
    pub fn finish(&mut self) {
        self.ring.finished.store(true, Ordering::Release);
    }

    /// True once the voice has ended (played out, stopped, replaced, or never started): stop
    /// producing.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.ring.closed.load(Ordering::Acquire)
    }

    /// Sample rate of the stream.
    #[must_use]
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }
}

impl Drop for AuditionStreamWriter {
    fn drop(&mut self) {
        self.finish();
    }
}

impl AuditionSource {
    /// A preview that a producer fills while it plays: the source to start
    /// ([`EngineHandle::start_audition`](crate::EngineHandle::start_audition), as for a buffer)
    /// and its writer. `capacity` is the ring size in frames (at least 2). The voice fades in
    /// once at its start; when the producer falls behind it fades to silence over
    /// [`AUDITION_UNDERRUN_FADE_FRAMES`] and holds its position, then fades back in when
    /// frames arrive; after [`AuditionStreamWriter::finish`] it plays the rest and ends. One
    /// voice reads a stream: a second voice started from the same source plays nothing.
    /// Regions, pitch lock and [`AuditionVoice::following`] do not apply to a stream; speed
    /// and a sample rate unlike the engine's resample it. `frames()` of a stream is 0.
    /// `None` for a bad rate or capacity. Allocates (control side).
    #[must_use]
    pub fn streaming(
        sample_rate: f64,
        capacity: usize,
    ) -> Option<(Arc<Self>, AuditionStreamWriter)> {
        if !(sample_rate.is_finite() && sample_rate > 0.0) || capacity < 2 {
            return None;
        }
        let slots: Box<[AtomicU32]> = (0..capacity.checked_mul(2)?)
            .map(|_| AtomicU32::new(0))
            .collect();
        let ring = Arc::new(StreamRing {
            slots,
            capacity: capacity as u64,
            write: AtomicU64::new(0),
            read: AtomicU64::new(0),
            finished: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            claimed: AtomicBool::new(false),
        });
        let source = Arc::new(Self {
            channels: Arc::default(),
            frames: 0,
            sample_rate,
            stream: Some(Arc::clone(&ring)),
        });
        Some((source, AuditionStreamWriter { ring, sample_rate }))
    }

    /// True for a streaming source ([`Self::streaming`]).
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        self.stream.is_some()
    }
    /// Wraps decoded audio. Channels beyond the second are ignored when playing; all channels
    /// are cut to the shortest one. `None` without channels, without frames or with a sample
    /// rate that is not a positive finite number.
    #[must_use]
    pub fn new(channels: Vec<Vec<f32>>, sample_rate: f64) -> Option<Self> {
        Self::from_shared(Arc::new(channels), sample_rate)
    }

    /// [`new`](Self::new) for audio that its owner keeps: it is shared, not copied, so a long
    /// file starts to play at once.
    #[must_use]
    pub fn from_shared(channels: Arc<Vec<Vec<f32>>>, sample_rate: f64) -> Option<Self> {
        let frames = channels.iter().map(Vec::len).min()?;
        (frames > 0 && sample_rate.is_finite() && sample_rate > 0.0).then_some(Self {
            channels,
            frames,
            sample_rate,
            stream: None,
        })
    }

    /// Frames per channel.
    #[must_use]
    pub fn frames(&self) -> usize {
        self.frames
    }

    /// Sample rate of the audio.
    #[must_use]
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Linear interpolation at a fractional frame of `channel` (the last channel for a
    /// channel index beyond the source's).
    pub(crate) fn sample(&self, channel: usize, position: f64) -> f32 {
        let Some(data) = self.channels.get(channel).or(self.channels.last()) else {
            return 0.0;
        };
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the position is non-negative and below the frame count"
        )]
        let index = position as usize;
        let a = data.get(index).copied().unwrap_or(0.0);
        let b = if index + 1 < self.frames {
            data.get(index + 1).copied().unwrap_or(0.0)
        } else {
            // Past the last frame the sound has ended.
            0.0
        };
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_precision_loss,
            reason = "a fraction between 0 and 1"
        )]
        let t = (position - index as f64) as f32;
        a + (b - a) * t
    }
}

/// How a preview is played.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AuditionParams {
    /// Linear gain (negative and non-finite values play silent).
    pub gain: f32,
    /// Stop after this many seconds of output (`None`: play to the end of the sound).
    pub max_seconds: Option<f64>,
    /// Playback speed, 1 = original. Speed and pitch move together. Clamped to 1/16..=16.
    pub speed: f64,
    /// The caller's selection generation, reported back while the voice sounds
    /// ([`EngineHandle::audition`](crate::EngineHandle::audition)).
    pub generation: u64,
}

impl Default for AuditionParams {
    fn default() -> Self {
        Self {
            gain: 1.0,
            max_seconds: None,
            speed: 1.0,
            generation: 0,
        }
    }
}

/// Gain of a browser preview before the trim and the clip's own gain (legacy 0.5).
pub const AUDITION_BROWSER_GAIN: f32 = 0.5;
/// A browser preview is trimmed so that its source peak does not exceed this level before
/// [`AUDITION_BROWSER_GAIN`] (legacy 0.62); quieter sources are not raised.
pub const AUDITION_BROWSER_PEAK: f32 = 0.62;

/// The trim of a browser preview for a source whose sample peak is `peak`: `min(1, 0.62 / peak)`,
/// and 1 for a silent or broken peak.
pub fn browser_preview_trim(peak: f32) -> f32 {
    if peak.is_finite() && peak > 0.0001 {
        (AUDITION_BROWSER_PEAK / peak).min(1.0)
    } else {
        1.0
    }
}

impl AuditionParams {
    /// The legacy browser preview level, `0.5 * trim * clip_gain`, with the trim from the
    /// source's sample peak ([`browser_preview_trim`]). The other settings are the defaults.
    pub fn browser_preview(source_peak: f32, clip_gain: f32) -> Self {
        Self {
            gain: AUDITION_BROWSER_GAIN * browser_preview_trim(source_peak) * clip_gain,
            ..Self::default()
        }
    }
}

/// The part of a source a preview plays (the spectral editor's playback): from
/// `start_seconds` to `end_seconds` (the end of the source when `None`), once or looped.
///
/// All times are on one timeline (the edited file's): the source's first frame sits at
/// `origin_seconds`, so a buffer that holds only part of the file (a preview render) is
/// placed where that part belongs, and the reported position is a file time.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PreviewRegion {
    /// Where the region begins (a loop wraps back here), in seconds of the timeline.
    pub start_seconds: f64,
    /// Where it ends or wraps (`None`: the end of the source).
    pub end_seconds: Option<f64>,
    /// Wrap from the end back to the start until stopped.
    pub looping: bool,
    /// Where the playhead starts inside the region (`None`: at its start). Out-of-region
    /// values wrap into a looping region and clamp otherwise.
    pub play_from_seconds: Option<f64>,
    /// Timeline time of the source's first frame.
    pub origin_seconds: f64,
}

/// A preview's playback state as the audio thread last published it
/// ([`EngineHandle::preview_status`](crate::EngineHandle::preview_status)).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewStatus {
    /// Generation of the latest started voice ([`AuditionParams::generation`]).
    pub generation: u64,
    /// Timeline position in seconds (the last one reached once the voice ends; 0 before
    /// any voice played).
    pub position_seconds: f64,
    /// True when nothing sounds: played out, stopped, or never started.
    pub finished: bool,
}

/// One preview voice. Built on the control side, played by the audio thread.
#[derive(Debug)]
pub struct AuditionVoice {
    source: Arc<AuditionSource>,
    gain: f32,
    generation: u64,
    /// Source frames per output frame.
    step: f64,
    /// Read position in source frames.
    position: f64,
    /// Output frames left before the time limit (`u64::MAX`: none).
    frames_left: u64,
    /// Output frames left of the stop fade-out, when one runs.
    fade_left: Option<u32>,
    /// Output frames played so far.
    played: u64,
    /// Length of the fade-in, in output frames (0: none).
    fade_in: f64,
    /// Length of the fade-out before the end, in output frames (0: none).
    end_fade: f64,
    /// Output frames the voice plays when it is not stopped (end of the sound or time limit).
    length: f64,
    finished: bool,
    /// Engine sample rate the voice was built for.
    rate: f64,
    /// Grain stretcher of a pitch-locked voice.
    stretch: Option<Stretch>,
    /// Source frame where a plain voice's region begins (a loop wraps back here).
    region_start: f64,
    /// Source frame where a plain voice ends or wraps.
    region_end: f64,
    /// Timeline seconds of the source's first frame ([`PreviewRegion::origin_seconds`]).
    origin: f64,
    /// Takes over the playhead of the voice it replaces ([`Self::following`]).
    follows: bool,
    /// Source frames a looping voice jumps back at its end (0: no loop).
    loop_length: f64,
    /// Ring of a streaming source this voice reads ([`AuditionSource::streaming`]).
    stream: Option<Arc<StreamRing>>,
    /// Underrun fade of a stream (1 = playing, 0 = silent while it runs dry).
    stream_gain: f32,
    /// Last frame read from the stream, held under the underrun fade.
    hold: [f32; 2],
    /// The stream's end has been seen and the voice's length set from it.
    end_seen: bool,
    /// The sample editor's settings on a plain voice ([`Self::shaped`]).
    shaping: Option<AuditionShaping>,
    /// Filter memory of the shaping.
    shaping_state: ClipModState,
}

impl Drop for AuditionVoice {
    fn drop(&mut self) {
        if let Some(ring) = self.stream.as_ref() {
            ring.closed.store(true, Ordering::Release);
        }
    }
}

/// Grain parameters and alignment state of a pitch-locked voice.
#[derive(Debug, Clone, Copy)]
struct Stretch {
    config: WsolaConfig,
    align: AlignState,
}

impl AuditionVoice {
    /// A voice that plays `source` on an engine running at `engine_sample_rate`.
    #[must_use]
    pub fn new(
        source: Arc<AuditionSource>,
        params: &AuditionParams,
        engine_sample_rate: f64,
    ) -> Self {
        let rate = if engine_sample_rate.is_finite() && engine_sample_rate > 0.0 {
            engine_sample_rate
        } else {
            source.sample_rate
        };
        let speed = if params.speed.is_finite() {
            params.speed.clamp(1.0 / 16.0, 16.0)
        } else {
            1.0
        };
        let frames_left = params
            .max_seconds
            .filter(|s| s.is_finite() && *s >= 0.0)
            .map_or(u64::MAX, |seconds| {
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "a non-negative frame count; huge values saturate"
                )]
                let frames = (seconds * rate).round() as u64;
                frames
            });
        let step = source.sample_rate / rate * speed;
        #[allow(clippy::cast_precision_loss, reason = "frame counts far below 2^52")]
        let natural = source.frames as f64 / step;
        #[allow(clippy::cast_precision_loss, reason = "frame counts far below 2^52")]
        let length = if frames_left == u64::MAX {
            natural
        } else {
            natural.min(frames_left as f64)
        };
        let source_frames = source.frames;
        let fade_in = (AUDITION_FADE_IN_SECONDS * rate)
            .min(AUDITION_FADE_IN_MAX_SECONDS * rate)
            .max(AUDITION_FADE_IN_MIN_FRAMES);
        // A stream has no known end until its producer finishes; one voice reads it.
        let (stream, stream_taken) = match source.stream.as_ref() {
            Some(ring) => {
                let taken = ring.claimed.swap(true, Ordering::AcqRel);
                ((!taken).then(|| Arc::clone(ring)), taken)
            }
            None => (None, false),
        };
        let streaming = source.stream.is_some();
        let length = if streaming {
            if frames_left == u64::MAX {
                f64::INFINITY
            } else {
                #[allow(clippy::cast_precision_loss, reason = "frame counts far below 2^52")]
                let limit = frames_left as f64;
                limit
            }
        } else {
            length
        };
        Self {
            stream,
            stream_gain: 1.0,
            hold: [0.0; 2],
            end_seen: false,
            shaping: None,
            shaping_state: ClipModState::default(),
            step,
            played: 0,
            fade_in,
            end_fade: AUDITION_END_FADE_SECONDS * rate,
            length,
            gain: if params.gain.is_finite() {
                params.gain.max(0.0)
            } else {
                0.0
            },
            generation: params.generation,
            source,
            position: 0.0,
            frames_left,
            fade_left: None,
            finished: frames_left == 0 || stream_taken,
            rate,
            stretch: None,
            #[allow(clippy::cast_precision_loss, reason = "frame counts far below 2^52")]
            region_end: if streaming {
                f64::INFINITY
            } else {
                source_frames as f64
            },
            region_start: 0.0,
            origin: 0.0,
            follows: false,
            loop_length: 0.0,
        }
    }

    /// The same plain voice playing only `region` of its source, once or looped. A looping
    /// voice has no fade before its end (only the time limit or a stop ends it). A region
    /// shorter than one frame plays nothing. A pitch-locked voice ignores the region.
    #[must_use]
    pub fn with_region(mut self, region: &PreviewRegion) -> Self {
        if self.stretch.is_some() {
            return self;
        }
        if self.source.is_streaming() {
            // A stream plays from its first frame; only its place on the timeline applies.
            if region.origin_seconds.is_finite() {
                self.origin = region.origin_seconds;
            }
            return self;
        }
        let rate = self.source.sample_rate;
        #[allow(clippy::cast_precision_loss, reason = "frame counts far below 2^52")]
        let frames = self.source.frames as f64;
        self.origin = if region.origin_seconds.is_finite() {
            region.origin_seconds
        } else {
            0.0
        };
        let origin = self.origin;
        let start = if region.start_seconds.is_finite() {
            ((region.start_seconds - origin) * rate).clamp(0.0, frames)
        } else {
            0.0
        };
        let end = region
            .end_seconds
            .filter(|s| s.is_finite())
            .map_or(frames, |s| ((s - origin) * rate).clamp(start, frames));
        self.region_start = start;
        self.region_end = end;
        self.position = start;
        if end - start < 1.0 {
            self.finished = true;
            return self;
        }
        self.loop_length = if region.looping { end - start } else { 0.0 };
        if region.looping {
            self.end_fade = 0.0;
        }
        let head = region
            .play_from_seconds
            .filter(|s| s.is_finite())
            .map_or(start, |s| (s - origin) * rate);
        self.place_playhead(head);
        self
    }

    /// Puts the read position at `frame` of the source (wrapped into a looping region,
    /// clamped otherwise) and sets how long the voice still plays from there.
    #[allow(clippy::cast_precision_loss, reason = "frame counts far below 2^52")]
    fn place_playhead(&mut self, frame: f64) {
        let played = self.played as f64;
        let (start, end) = (self.region_start, self.region_end);
        let position = if self.loop_length > 0.0 {
            start + (frame - start).rem_euclid(self.loop_length)
        } else {
            frame.clamp(start, end)
        };
        self.position = position;
        let limit = self.frames_left as f64;
        let unlimited = self.frames_left == u64::MAX;
        self.length = if self.loop_length > 0.0 {
            if unlimited { f64::INFINITY } else { limit }
        } else {
            let natural = played + (end - position) / self.step;
            if unlimited {
                natural
            } else {
                natural.min(played + limit)
            }
        };
        if self.loop_length <= 0.0 && position >= end {
            self.finished = true;
        }
    }

    /// The same voice, marked to take over the playhead of the preview it replaces: the
    /// audio thread moves it to the replaced voice's timeline position (if that one still
    /// sounds) before it starts, and the two crossfade over [`AUDITION_FADE_FRAMES`]. This is
    /// how a view swaps the buffer under a playing preview (original, processed, delta, a
    /// rebuilt render) without a restart. A pitch-locked voice starts where it was built.
    #[must_use]
    pub fn following(mut self) -> Self {
        self.follows = true;
        self
    }

    /// True when the voice takes over the playhead of the voice it replaces.
    #[must_use]
    pub fn follows_previous(&self) -> bool {
        self.follows
    }

    /// Moves the playhead to where `previous` reads on the timeline and shortens the fade-in
    /// to the replaced voice's fade-out. Real-time safe: arithmetic only.
    pub(crate) fn continue_from(&mut self, previous: &Self) {
        if self.stretch.is_some()
            || self.finished
            || previous.is_finished()
            || self.source.is_streaming()
        {
            return;
        }
        let frame = (previous.position_seconds() - self.origin) * self.source.sample_rate;
        self.place_playhead(frame);
        self.fade_in = f64::from(AUDITION_FADE_FRAMES);
    }

    /// Read position on the timeline, in seconds (the source's own seconds plus
    /// [`PreviewRegion::origin_seconds`]).
    #[must_use]
    pub fn position_seconds(&self) -> f64 {
        self.origin + self.position / self.source.sample_rate
    }

    /// The same voice with its tempo set apart from its pitch (legacy tempo-matched,
    /// pitch-locked browser preview). `time_ratio` is how fast the sound runs through (1 = its
    /// own duration, 2 = twice as fast; clamped to 1/16..=16); the pitch stays what
    /// [`AuditionParams::speed`] makes it. The sound is rebuilt from overlapping grains whose
    /// starts are aligned to the material (`hyperion_dsp::wsola`, the arrangement's
    /// polyphonic grain size). A ratio within 0.002 of the speed needs no stretch and leaves
    /// the voice as it is.
    #[must_use]
    pub fn pitch_locked(mut self, time_ratio: f64) -> Self {
        if !time_ratio.is_finite() || self.source.is_streaming() {
            return self;
        }
        let tempo_step = self.source.sample_rate / self.rate * time_ratio.clamp(1.0 / 16.0, 16.0);
        if (tempo_step - self.step).abs() <= 0.002 {
            return self;
        }
        #[allow(clippy::cast_precision_loss, reason = "frame counts far below 2^52")]
        let natural = self.source.frames as f64 / tempo_step;
        #[allow(clippy::cast_precision_loss, reason = "frame counts far below 2^52")]
        let limit = if self.frames_left == u64::MAX {
            natural
        } else {
            self.frames_left as f64
        };
        self.length = natural.min(limit);
        self.stretch = Some(Stretch {
            config: WsolaConfig::new(
                StretchAlgorithm::Polyphonic,
                self.rate,
                self.source.sample_rate,
                self.step,
                tempo_step,
                false,
                true,
            ),
            align: AlignState::default(),
        });
        self
    }

    /// A tempo-matched preview that keeps its pitch (legacy SYNC preview with
    /// `BpmSyncPreservePitch`): the sound runs through [`AuditionParams::speed`] times as fast
    /// at its own pitch, through the grain stretcher ([`Self::pitch_locked`]). The time limit
    /// still counts output time. A speed of about 1 plays the sound as it is.
    #[must_use]
    pub fn tempo_matched(
        source: Arc<AuditionSource>,
        params: &AuditionParams,
        engine_sample_rate: f64,
    ) -> Self {
        let own_pitch = AuditionParams {
            speed: 1.0,
            ..*params
        };
        Self::new(source, &own_pitch, engine_sample_rate).pitch_locked(params.speed)
    }

    /// True for a voice that plays through the grain stretcher.
    #[must_use]
    pub fn is_pitch_locked(&self) -> bool {
        self.stretch.is_some()
    }

    /// The generation the voice was started with.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// True once the voice has played out (end of the sound, time limit, or stop).
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// The same voice with the sample editor's envelope, LFO, filter and pan
    /// ([`AuditionShaping`]). A streaming voice ignores them.
    #[must_use]
    pub fn shaped(mut self, shaping: &AuditionShaping) -> Self {
        if !self.source.is_streaming() {
            self.shaping = Some(*shaping);
        }
        self
    }

    /// Replaces the shaping of a sounding voice; the playhead, the clock and the filter
    /// memory stay (legacy live knob changes). Real-time safe.
    pub(crate) fn reshape(&mut self, shaping: &AuditionShaping) {
        if !self.source.is_streaming() {
            self.shaping = Some(*shaping);
        }
    }

    /// The shaping's view of the voice as one clip: output seconds per frame, and the
    /// region's length in output seconds (a loop has no end, so no release).
    fn shaping_rt(&self, modulation: ClipModulation) -> ClipModulationRt {
        let duration = if self.loop_length > 0.0 {
            f64::INFINITY
        } else {
            (self.region_end - self.region_start) / self.step / self.rate
        };
        ClipModulationRt {
            settings: modulation,
            seconds_per_sample: 1.0 / self.rate,
            duration,
        }
    }

    /// The same voice without the fade-in and the fade-out before its end: the sound plays at
    /// its gain from the first to the last frame (a time limit then cuts). For sources that
    /// carry their own edges, and for tests.
    #[must_use]
    pub fn without_edge_fades(mut self) -> Self {
        self.fade_in = 0.0;
        self.end_fade = 0.0;
        self
    }

    /// Gain of the fade-in and of the fade-out before the end at output frame `self.played`.
    fn edge_gain(&self) -> f32 {
        #[allow(clippy::cast_precision_loss, reason = "frame counts far below 2^52")]
        let played = self.played as f64;
        let mut gain = 1.0f64;
        if played < self.fade_in {
            gain *= played / self.fade_in;
        }
        let left = self.length - played;
        if left < self.end_fade {
            gain *= (left / self.end_fade).clamp(0.0, 1.0);
        }
        #[allow(clippy::cast_possible_truncation, reason = "a gain between 0 and 1")]
        let gain = gain as f32;
        gain
    }

    /// Starts the fade-out (no effect on a voice that already fades or has finished).
    pub(crate) fn release(&mut self) {
        if self.fade_left.is_none() && !self.finished {
            self.fade_left = Some(AUDITION_FADE_FRAMES);
        }
    }

    /// Adds the next frames of the voice to `left` and `right` (equal lengths; a mono output
    /// passes an empty `right`). Real-time safe.
    pub(crate) fn render_add(&mut self, left: &mut [f32], right: &mut [f32]) {
        if self.finished {
            return;
        }
        if self.source.is_streaming() {
            self.render_stream(left, right);
            return;
        }
        let end = self.region_end;
        let source = &*self.source;
        let source_left = source
            .channels
            .first()
            .and_then(|c| c.get(..source.frames))
            .unwrap_or(&[]);
        let source_right = source
            .channels
            .get(1)
            .and_then(|c| c.get(..source.frames))
            .unwrap_or(source_left);
        let grains = StretchSource {
            left: source_left,
            right: source_right,
            start: 0,
            end: i64::try_from(source.frames).unwrap_or(i64::MAX),
        };
        for i in 0..left.len() {
            #[allow(clippy::cast_precision_loss, reason = "frame counts far below 2^52")]
            let played = self.played as f64;
            // A looping voice wraps back into its region (also when one step spans several
            // loop lengths: a tiny loop played fast).
            if self.loop_length > 0.0 && self.stretch.is_none() && self.position >= end {
                self.position = self.region_start
                    + (self.position - self.region_start).rem_euclid(self.loop_length);
            }
            // A pitch-locked voice ends by output time, a plain one at the end of its region.
            let ended = match self.stretch {
                Some(_) => played >= self.length,
                None => self.position >= end,
            };
            if ended {
                self.finished = true;
                return;
            }
            // The time limit (the fade-out before the end has brought the level down).
            if self.frames_left == 0 {
                self.finished = true;
                return;
            }
            let fade = match self.fade_left {
                Some(0) => {
                    self.finished = true;
                    return;
                }
                Some(n) => {
                    self.fade_left = Some(n - 1);
                    #[allow(clippy::cast_precision_loss, reason = "at most 96")]
                    let gain = n as f32 / AUDITION_FADE_FRAMES as f32;
                    gain.min(1.0)
                }
                None => 1.0,
            };
            let gain = self.gain * fade * self.edge_gain();
            let [sample_left, sample_right] = match self.stretch.as_mut() {
                Some(stretch) => read_stretched(
                    &stretch.config,
                    Some(&mut stretch.align),
                    &grains,
                    &LoopReverse::default(),
                    0.0,
                    played,
                    self.step,
                    true,
                )
                .unwrap_or([0.0; 2]),
                None => [
                    source.sample(0, self.position),
                    source.sample(1, self.position),
                ],
            };
            let mut step = self.step;
            let [sample_left, sample_right] = match self.shaping {
                Some(shaping) => {
                    let rt = self.shaping_rt(shaping.modulation);
                    #[allow(clippy::cast_possible_truncation, reason = "frame counts below 2^63")]
                    let offset = self.played as i64;
                    if self.stretch.is_none() && shaping.modulation.lfo_target == LfoTarget::Pitch {
                        let lfo = shaping.modulation.lfo(played * rt.seconds_per_sample);
                        step *= f64::from(lfo).exp2();
                    }
                    let pan = pan_balance(shaping.pan);
                    [
                        rt.apply(sample_left * pan[0], offset, 0, &mut self.shaping_state),
                        rt.apply(sample_right * pan[1], offset, 1, &mut self.shaping_state),
                    ]
                }
                None => [sample_left, sample_right],
            };
            if let Some(out) = left.get_mut(i) {
                *out += sample_left * gain;
            }
            if let Some(out) = right.get_mut(i) {
                *out += sample_right * gain;
            }
            self.position += step;
            self.played += 1;
            self.frames_left = self.frames_left.saturating_sub(1);
        }
        if self.stretch.is_none() && self.loop_length <= 0.0 && self.position >= end {
            self.finished = true;
        }
    }

    /// [`render_add`](Self::render_add) of a streaming voice: reads the frames the producer
    /// has published, fades to silence (holding its position) while the stream runs dry, and
    /// ends after the last frame of a finished stream. Real-time safe: atomics only, no
    /// allocation, no lock.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "frame counts far below 2^52; the read position is non-negative"
    )]
    fn render_stream(&mut self, left: &mut [f32], right: &mut [f32]) {
        let Some(ring) = self.stream.take() else {
            // A second voice on a stream that another voice reads plays nothing.
            self.finished = true;
            return;
        };
        // The end flag first: the producer publishes its last frames before it finishes, so a
        // `write` read after a set flag holds every frame (the other order could see the flag
        // with an older count and end early).
        let done = ring.finished.load(Ordering::Acquire);
        let written = ring.write.load(Ordering::Acquire);
        if done && !self.end_seen {
            // The end is known now: the voice's length, and an end fade that fits what is left.
            self.end_seen = true;
            let played = self.played as f64;
            // The read position moved by one step per played frame from frame 0, so the
            // stream's natural length is that of a buffer of `written` frames.
            self.length = self.length.min((written as f64 / self.step).max(played));
            self.end_fade = self.end_fade.min((self.length - played).max(0.0));
        }
        let underrun_step = 1.0 / AUDITION_UNDERRUN_FADE_FRAMES as f32;
        for i in 0..left.len() {
            if self.frames_left == 0 {
                self.finished = true;
                break;
            }
            let fade = match self.fade_left {
                Some(0) => {
                    self.finished = true;
                    break;
                }
                Some(n) => {
                    self.fade_left = Some(n - 1);
                    #[allow(clippy::cast_precision_loss, reason = "at most 96")]
                    let gain = n as f32 / AUDITION_FADE_FRAMES as f32;
                    gain.min(1.0)
                }
                None => 1.0,
            };
            let floor = self.position.floor();
            let index = floor as u64;
            let frac = self.position - floor;
            let next_known = index + 1 < written;
            let ready = index < written && (frac == 0.0 || next_known || done);
            let frame = if ready {
                self.stream_gain = (self.stream_gain + underrun_step).min(1.0);
                let t = frac as f32;
                let mut out = [0.0f32; 2];
                for (channel, value) in out.iter_mut().enumerate() {
                    let a = ring.slot(index, channel);
                    let b = if next_known {
                        ring.slot(index + 1, channel)
                    } else {
                        0.0
                    };
                    *value = a + (b - a) * t;
                }
                self.hold = out;
                out
            } else if done {
                // The last frame of a finished stream has played.
                self.finished = true;
                break;
            } else {
                // Underrun: fade the last frame out and wait at this position.
                self.stream_gain = (self.stream_gain - underrun_step).max(0.0);
                self.hold
            };
            let gain = self.gain * fade * self.edge_gain() * self.stream_gain;
            if let Some(out) = left.get_mut(i) {
                *out += frame[0] * gain;
            }
            if let Some(out) = right.get_mut(i) {
                *out += frame[1] * gain;
            }
            if ready {
                self.position += self.step;
                self.played += 1;
                self.frames_left = self.frames_left.saturating_sub(1);
            }
        }
        if done && self.position >= written as f64 {
            self.finished = true;
        }
        // Frames before the read position go back to the producer.
        let consumed = (self.position.floor() as u64).min(written);
        ring.read.store(consumed, Ordering::Release);
        if self.finished {
            ring.closed.store(true, Ordering::Release);
        }
        self.stream = Some(ring);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::float_cmp, reason = "test code")]

    use super::*;

    fn ramp(frames: usize, rate: f64) -> Arc<AuditionSource> {
        #[allow(clippy::cast_precision_loss, reason = "small test values")]
        let left: Vec<f32> = (0..frames).map(|i| i as f32).collect();
        let right: Vec<f32> = left.iter().map(|s| -s).collect();
        Arc::new(AuditionSource::new(vec![left, right], rate).unwrap())
    }

    fn play(voice: &mut AuditionVoice, frames: usize) -> (Vec<f32>, Vec<f32>) {
        let (mut left, mut right) = (vec![0.0; frames], vec![0.0; frames]);
        voice.render_add(&mut left, &mut right);
        (left, right)
    }

    #[test]
    fn invalid_sources_are_refused() {
        assert!(AuditionSource::new(Vec::new(), 48_000.0).is_none());
        assert!(AuditionSource::new(vec![Vec::new()], 48_000.0).is_none());
        assert!(AuditionSource::new(vec![vec![0.0; 4]], 0.0).is_none());
        assert!(AuditionSource::new(vec![vec![0.0; 4]], f64::NAN).is_none());
        // Channels are cut to the shortest.
        let source = AuditionSource::new(vec![vec![0.0; 4], vec![0.0; 3]], 44_100.0).unwrap();
        assert_eq!(source.frames(), 3);
    }

    #[test]
    fn plays_the_sound_once_at_its_gain_and_ends() {
        let mut voice = AuditionVoice::new(
            ramp(8, 48_000.0),
            &AuditionParams {
                gain: 0.5,
                generation: 7,
                ..AuditionParams::default()
            },
            48_000.0,
        )
        .without_edge_fades();
        assert_eq!(voice.generation(), 7);
        let (left, right) = play(&mut voice, 12);
        assert_eq!(left[..8], [0.0, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5]);
        assert_eq!(right[3], -1.5);
        assert!(left[8..].iter().all(|s| *s == 0.0));
        assert!(voice.is_finished());
        // A finished voice adds nothing.
        assert!(play(&mut voice, 4).0.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn a_region_plays_its_part_once_or_loops_it() {
        // A ramp at 4 frames per second: frame i is 0.25 i seconds.
        let source = ramp(16, 4.0);
        let once = PreviewRegion {
            start_seconds: 1.0,
            end_seconds: Some(2.0),
            looping: false,
            ..PreviewRegion::default()
        };
        let mut voice = AuditionVoice::new(Arc::clone(&source), &AuditionParams::default(), 4.0)
            .without_edge_fades()
            .with_region(&once);
        assert_eq!(voice.position_seconds(), 1.0);
        let (left, _) = play(&mut voice, 6);
        assert_eq!(left, [4.0, 5.0, 6.0, 7.0, 0.0, 0.0]);
        assert!(voice.is_finished());

        let looped = PreviewRegion {
            looping: true,
            ..once
        };
        let mut voice = AuditionVoice::new(Arc::clone(&source), &AuditionParams::default(), 4.0)
            .without_edge_fades()
            .with_region(&looped);
        let (left, _) = play(&mut voice, 10);
        assert_eq!(left, [4.0, 5.0, 6.0, 7.0, 4.0, 5.0, 6.0, 7.0, 4.0, 5.0]);
        assert!(!voice.is_finished());
        assert_eq!(voice.position_seconds(), 1.5);
        // A looping voice ends when stopped.
        voice.release();
        let _ = play(&mut voice, usize::from(u8::MAX));
        assert!(voice.is_finished());

        // No end: to the end of the source; an empty region plays nothing.
        let mut voice = AuditionVoice::new(Arc::clone(&source), &AuditionParams::default(), 4.0)
            .without_edge_fades()
            .with_region(&PreviewRegion {
                start_seconds: 3.5,
                ..PreviewRegion::default()
            });
        assert_eq!(play(&mut voice, 3).0, [14.0, 15.0, 0.0]);
        let empty = AuditionVoice::new(source, &AuditionParams::default(), 4.0).with_region(
            &PreviewRegion {
                start_seconds: 2.0,
                end_seconds: Some(1.0),
                looping: true,
                ..PreviewRegion::default()
            },
        );
        assert!(empty.is_finished());
    }

    #[test]
    fn a_loop_shorter_than_one_step_keeps_wrapping() {
        // Frames 4..6 looped at 5 source frames per output frame.
        let params = AuditionParams {
            speed: 5.0,
            ..AuditionParams::default()
        };
        let mut voice = AuditionVoice::new(ramp(16, 4.0), &params, 4.0)
            .without_edge_fades()
            .with_region(&PreviewRegion {
                start_seconds: 1.0,
                end_seconds: Some(1.5),
                looping: true,
                ..PreviewRegion::default()
            });
        let (left, _) = play(&mut voice, 6);
        assert!(!voice.is_finished());
        assert!(left.iter().all(|v| (4.0..6.0).contains(v)), "{left:?}");
    }

    #[test]
    fn a_swapped_buffer_continues_at_the_playhead_on_the_file_timeline() {
        // Two buffers holding seconds 10..14 of a file, at 4 frames per second.
        let original = ramp(16, 4.0);
        let processed = Arc::new(
            AuditionSource::new(vec![(0..16u8).map(|i| -f32::from(i)).collect()], 4.0).unwrap(),
        );
        let region = PreviewRegion {
            start_seconds: 11.0,
            end_seconds: Some(13.0),
            looping: true,
            play_from_seconds: Some(12.5),
            origin_seconds: 10.0,
        };
        let mut playing =
            AuditionVoice::new(Arc::clone(&original), &AuditionParams::default(), 4.0)
                .without_edge_fades()
                .with_region(&region);
        assert_eq!(playing.position_seconds(), 12.5);
        // From the playhead to the region end, then back to its start.
        let (left, _) = play(&mut playing, 4);
        assert_eq!(left, [10.0, 11.0, 4.0, 5.0]);
        assert_eq!(playing.position_seconds(), 11.5);

        // The new buffer is built at the region start and takes over the playhead.
        let mut next = AuditionVoice::new(processed, &AuditionParams::default(), 4.0)
            .with_region(&PreviewRegion {
                play_from_seconds: None,
                ..region
            })
            .following();
        assert!(next.follows_previous());
        assert_eq!(next.position_seconds(), 11.0);
        next.continue_from(&playing);
        assert_eq!(next.position_seconds(), 11.5);
        // It fades in over the short replacement fade, reading the new buffer.
        let (left, _) = play(&mut next, 3);
        assert!(left.iter().all(|s| *s <= 0.0) && left[2] < 0.0);
        assert_eq!(next.position_seconds(), 12.25);

        // A play-from outside a plain region clamps; at its end the voice is done.
        let late = AuditionVoice::new(original, &AuditionParams::default(), 4.0).with_region(
            &PreviewRegion {
                looping: false,
                play_from_seconds: Some(20.0),
                ..region
            },
        );
        assert!(late.is_finished());
    }

    #[test]
    fn the_result_does_not_depend_on_the_block_size() {
        let source = ramp(1_000, 44_100.0);
        let params = AuditionParams {
            speed: 1.3,
            max_seconds: Some(0.01),
            ..AuditionParams::default()
        };
        let mut whole = AuditionVoice::new(Arc::clone(&source), &params, 48_000.0);
        let (expected, _) = play(&mut whole, 600);
        let mut split = AuditionVoice::new(source, &params, 48_000.0);
        let mut got = Vec::new();
        for frames in [1, 63, 200, 336] {
            got.extend(play(&mut split, frames).0);
        }
        assert_eq!(got, expected);
        // 0.01 s at 48 kHz is 480 frames, all of them inside the fade-out before the end.
        assert!(expected[479] != 0.0 && expected[480..].iter().all(|s| *s == 0.0));
        assert!(whole.is_finished());
    }

    #[test]
    fn speed_and_sample_rate_set_the_read_step() {
        // A 24 kHz source on a 48 kHz engine advances half a frame per output frame.
        let mut voice = AuditionVoice::new(ramp(8, 24_000.0), &AuditionParams::default(), 48_000.0)
            .without_edge_fades();
        assert_eq!(play(&mut voice, 4).0, [0.0, 0.5, 1.0, 1.5]);
        // Double speed reads every second frame.
        let mut fast = AuditionVoice::new(
            ramp(8, 48_000.0),
            &AuditionParams {
                speed: 2.0,
                ..AuditionParams::default()
            },
            48_000.0,
        )
        .without_edge_fades();
        assert_eq!(play(&mut fast, 4).0, [0.0, 2.0, 4.0, 6.0]);
    }

    #[test]
    fn release_fades_out_and_finishes() {
        let source = Arc::new(AuditionSource::new(vec![vec![1.0; 1_000]], 48_000.0).unwrap());
        let mut voice =
            AuditionVoice::new(source, &AuditionParams::default(), 48_000.0).without_edge_fades();
        // A mono source plays on both channels.
        let (left, right) = play(&mut voice, 10);
        assert!(left.iter().chain(&right).all(|s| *s == 1.0));
        voice.release();
        let (fade, _) = play(&mut voice, 200);
        assert!(fade[0] == 1.0 && fade[1] < 1.0);
        assert!(fade.windows(2).take(96).all(|w| w[1] <= w[0]));
        assert!(fade[96..].iter().all(|s| *s == 0.0));
        assert!(voice.is_finished());
    }

    #[test]
    fn edges_fade_like_the_legacy_preview() {
        let constant = |frames: usize, rate: f64| {
            Arc::new(AuditionSource::new(vec![vec![1.0; frames]], rate).unwrap())
        };
        let voice = |frames: usize, rate: f64, params: &AuditionParams| {
            AuditionVoice::new(constant(frames, rate), params, rate)
        };
        // One second at 48 kHz: 288 frames (6 ms) in, 2400 frames (50 ms) out.
        let mut whole = voice(48_000, 48_000.0, &AuditionParams::default());
        let (out, _) = play(&mut whole, 48_100);
        assert_eq!(out[0], 0.0);
        assert!((out[144] - 0.5).abs() < 1e-6);
        assert!(out[..288].windows(2).all(|w| w[1] > w[0]));
        assert!(out[288..=45_600].iter().all(|s| *s == 1.0));
        assert!((out[46_800] - 0.5).abs() < 1e-6);
        assert!(out[45_600..48_000].windows(2).all(|w| w[1] < w[0]));
        assert!((out[47_999] - 1.0 / 2_400.0).abs() < 1e-7);
        assert!(out[48_000..].iter().all(|s| *s == 0.0));
        assert!(whole.is_finished());

        // The time limit ends in the same 50 ms fade.
        let limited = AuditionParams {
            max_seconds: Some(0.5),
            ..AuditionParams::default()
        };
        let mut limited = voice(48_000, 48_000.0, &limited);
        let (out, _) = play(&mut limited, 24_100);
        assert_eq!(out[21_600], 1.0);
        assert!((out[22_800] - 0.5).abs() < 1e-6);
        assert!(out[24_000..].iter().all(|s| *s == 0.0));

        // Fades are measured in output time: at double speed the sound lasts half a second
        // and still fades over 288 and 2400 output frames.
        let fast = AuditionParams {
            speed: 2.0,
            ..AuditionParams::default()
        };
        let mut fast = voice(48_000, 48_000.0, &fast);
        let (out, _) = play(&mut fast, 24_000);
        assert!((out[144] - 0.5).abs() < 1e-6);
        assert_eq!(out[21_600], 1.0);
        assert!((out[22_800] - 0.5).abs() < 1e-6);

        // Fade-in limits: at least 16 frames (at 2 kHz 6 ms would be 12 frames), and a sound
        // shorter than its fades never reaches full level.
        let mut slow = voice(4_000, 2_000.0, &AuditionParams::default());
        let (out, _) = play(&mut slow, 64);
        assert!((out[8] - 0.5).abs() < 1e-6 && out[16] == 1.0);
        let mut short = voice(100, 48_000.0, &AuditionParams::default());
        let (out, _) = play(&mut short, 100);
        assert!(out.iter().all(|s| *s < 0.05));

        // A stop fade multiplies with the edges.
        let mut stopped = voice(48_000, 48_000.0, &AuditionParams::default());
        play(&mut stopped, 100);
        stopped.release();
        let (out, _) = play(&mut stopped, 200);
        assert!(out[0] > 0.0 && out[96..].iter().all(|s| *s == 0.0));
    }

    #[test]
    fn bad_parameters_are_made_safe() {
        let mut silent = AuditionVoice::new(
            ramp(8, 48_000.0),
            &AuditionParams {
                gain: f32::NAN,
                speed: f64::INFINITY,
                ..AuditionParams::default()
            },
            48_000.0,
        );
        assert!(play(&mut silent, 8).0.iter().all(|s| *s == 0.0));
        let zero = AuditionVoice::new(
            ramp(8, 48_000.0),
            &AuditionParams {
                max_seconds: Some(0.0),
                ..AuditionParams::default()
            },
            48_000.0,
        );
        assert!(zero.is_finished());
    }

    #[test]
    fn browser_preview_level_follows_the_source_peak() {
        // Quiet sources are not raised; loud ones come down to 0.62 before the half gain.
        assert!((browser_preview_trim(0.31) - 1.0).abs() < 1e-6);
        assert!((browser_preview_trim(1.24) - 0.5).abs() < 1e-6);
        assert!((browser_preview_trim(0.0) - 1.0).abs() < 1e-6);
        assert!((browser_preview_trim(f32::NAN) - 1.0).abs() < 1e-6);
        let params = AuditionParams::browser_preview(1.24, 1.5);
        assert!((params.gain - 0.375).abs() < 1e-6);
        assert_eq!(params.max_seconds, None);
        assert!((AuditionParams::browser_preview(0.1, 1.0).gain - 0.5).abs() < 1e-6);
    }

    /// A sine of `hz` lasting `seconds` at 48 kHz.
    fn tone(hz: f64, seconds: f64) -> Arc<AuditionSource> {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "small test values"
        )]
        let data: Vec<f32> = (0..(seconds * 48_000.0) as usize)
            .map(|i| (core::f64::consts::TAU * hz * i as f64 / 48_000.0).sin() as f32)
            .collect();
        Arc::new(AuditionSource::new(vec![data], 48_000.0).unwrap())
    }

    /// Plays a voice to its end in blocks of 256; returns the left channel.
    fn play_out(voice: &mut AuditionVoice) -> Vec<f32> {
        let mut out = Vec::new();
        while !voice.is_finished() && out.len() < 1_000_000 {
            let (left, _) = play(voice, 256);
            out.extend_from_slice(&left);
        }
        out
    }

    /// Upward zero crossings per second over `out[from..to]`.
    fn pitch(out: &[f32], from: usize, to: usize) -> f64 {
        let crossings = out[from..to]
            .windows(2)
            .filter(|w| w[0] <= 0.0 && w[1] > 0.0)
            .count();
        #[allow(clippy::cast_precision_loss, reason = "small test values")]
        let hz = crossings as f64 * 48_000.0 / (to - from) as f64;
        hz
    }

    #[test]
    fn a_pitch_locked_preview_changes_its_length_but_not_its_pitch() {
        let params = AuditionParams::default();
        // Half tempo: twice as long, the same 440 Hz.
        let mut slow = AuditionVoice::new(tone(440.0, 1.0), &params, 48_000.0).pitch_locked(0.5);
        assert!(slow.is_pitch_locked());
        let out = play_out(&mut slow);
        assert!((95_900..=96_300).contains(&out.len()), "{}", out.len());
        let hz = pitch(&out, 4_800, 91_200);
        assert!((hz - 440.0).abs() < 6.0, "{hz}");
        // The level stays that of the source through the grain overlaps.
        let body = &out[4_800..91_200];
        let peak = body.iter().fold(0.0f32, |a, s| a.max(s.abs()));
        assert!((0.8..=1.2).contains(&peak), "{peak}");
        let rms = (body.iter().map(|s| f64::from(s * s)).sum::<f64>() / 86_400.0).sqrt();
        assert!(
            (rms - core::f64::consts::FRAC_1_SQRT_2).abs() < 0.12,
            "{rms}"
        );

        // One and a half times the tempo: two thirds of the length, the same pitch.
        let mut fast = AuditionVoice::new(tone(440.0, 1.0), &params, 48_000.0).pitch_locked(1.5);
        let out = play_out(&mut fast);
        assert!((31_900..=32_300).contains(&out.len()), "{}", out.len());
        let hz = pitch(&out, 4_800, 28_800);
        assert!((hz - 440.0).abs() < 8.0, "{hz}");

        // Without the lock the same tempo change moves the pitch with it.
        let tape = AuditionParams {
            speed: 0.5,
            ..params
        };
        let mut plain = AuditionVoice::new(tone(440.0, 1.0), &tape, 48_000.0);
        assert!(!plain.is_pitch_locked());
        let out = play_out(&mut plain);
        assert!((pitch(&out, 4_800, 91_200) - 220.0).abs() < 3.0);
    }

    #[test]
    fn a_tempo_matched_preview_runs_at_its_speed_with_its_own_pitch() {
        // SYNC at twice the tempo: half the length, still 440 Hz, with the caller's gain and
        // generation.
        let params = AuditionParams {
            speed: 2.0,
            gain: 0.5,
            generation: 7,
            ..AuditionParams::default()
        };
        let mut voice = AuditionVoice::tempo_matched(tone(440.0, 1.0), &params, 48_000.0);
        assert!(voice.is_pitch_locked());
        assert_eq!(voice.generation(), 7);
        let out = play_out(&mut voice);
        assert!((23_900..=24_300).contains(&out.len()), "{}", out.len());
        let hz = pitch(&out, 2_400, 21_600);
        assert!((hz - 440.0).abs() < 8.0, "{hz}");
        let peak = out[2_400..21_600]
            .iter()
            .fold(0.0f32, |a, s| a.max(s.abs()));
        assert!((0.4..=0.6).contains(&peak), "{peak}");
        // The time limit counts output time, as in TAPE.
        let limited = AuditionParams {
            speed: 0.5,
            max_seconds: Some(0.25),
            ..AuditionParams::default()
        };
        let mut voice = AuditionVoice::tempo_matched(tone(440.0, 1.0), &limited, 48_000.0);
        let out = play_out(&mut voice);
        assert!((12_000..=12_256).contains(&out.len()), "{}", out.len());
        // The project tempo is the sound's own: nothing to stretch.
        let same =
            AuditionVoice::tempo_matched(tone(440.0, 1.0), &AuditionParams::default(), 48_000.0);
        assert!(!same.is_pitch_locked());
    }

    #[test]
    fn pitch_lock_keeps_the_limits_and_needs_a_real_tempo_change() {
        let params = AuditionParams {
            max_seconds: Some(0.5),
            ..AuditionParams::default()
        };
        // A ratio that is the speed, or not a number, leaves the voice plain.
        let source = tone(440.0, 1.0);
        let same = AuditionVoice::new(source.clone(), &params, 48_000.0).pitch_locked(1.001);
        assert!(!same.is_pitch_locked());
        let broken = AuditionVoice::new(source.clone(), &params, 48_000.0).pitch_locked(f64::NAN);
        assert!(!broken.is_pitch_locked());
        // The time limit counts output time; the fade before the end still closes the voice.
        let mut voice = AuditionVoice::new(source.clone(), &params, 48_000.0).pitch_locked(0.5);
        let out = play_out(&mut voice);
        assert!((24_000..=24_256).contains(&out.len()), "{}", out.len());
        assert!(out[23_990..24_000].iter().all(|s| s.abs() < 0.01));
        // A stop fades the stretched voice out in 96 frames like any other.
        let mut voice = AuditionVoice::new(source, &params, 48_000.0).pitch_locked(2.0);
        play(&mut voice, 4_800);
        voice.release();
        let (tail, _) = play(&mut voice, 256);
        assert!(voice.is_finished());
        assert!(tail[96..].iter().all(|s| *s == 0.0));
        // Speed and tempo together: an octave up at the original length.
        let up = AuditionParams {
            speed: 2.0,
            ..AuditionParams::default()
        };
        let mut voice = AuditionVoice::new(tone(220.0, 1.0), &up, 48_000.0).pitch_locked(1.0);
        let out = play_out(&mut voice);
        assert!((47_900..=48_300).contains(&out.len()), "{}", out.len());
        assert!((pitch(&out, 4_800, 43_200) - 440.0).abs() < 8.0);
    }

    /// Measures the render cost of a plain and a pitch-locked voice. Not a pass/fail test:
    /// run it in release with `--ignored --nocapture` on a quiet machine and read the lines.
    #[test]
    #[ignore = "measurement, run by hand in release"]
    #[allow(clippy::print_stderr, reason = "the measurement is the output")]
    fn preview_cost() {
        // Twenty seconds of stereo material with tone and noise, so alignment has work to do.
        let mut seed = 0x2545_f491_u32;
        #[allow(clippy::cast_precision_loss, reason = "small test values")]
        let channel = |phase: f64, seed: &mut u32| -> Vec<f32> {
            (0..960_000)
                .map(|i| {
                    *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let noise = f64::from(*seed >> 8) / f64::from(1_u32 << 24) - 0.5;
                    let t = f64::from(i) / 48_000.0;
                    #[allow(clippy::cast_possible_truncation, reason = "audio sample")]
                    let sample = (0.5 * (core::f64::consts::TAU * 220.0 * t + phase).sin()
                        + 0.3 * noise) as f32;
                    sample
                })
                .collect()
        };
        let left = channel(0.0, &mut seed);
        let right = channel(1.0, &mut seed);
        let source = Arc::new(AuditionSource::new(vec![left, right], 48_000.0).unwrap());
        let params = AuditionParams::default();
        let (mut out_left, mut out_right) = (vec![0.0f32; 512], vec![0.0f32; 512]);
        for ratio in [None, Some(0.5), Some(0.8), Some(1.25), Some(2.0)] {
            let mut best = f64::MAX;
            let mut frames = 0_u64;
            for _ in 0..5 {
                let mut voice = AuditionVoice::new(source.clone(), &params, 48_000.0);
                if let Some(ratio) = ratio {
                    voice = voice.pitch_locked(ratio);
                }
                frames = 0;
                let started = std::time::Instant::now();
                // Ten seconds of output at most, in blocks of 512.
                while !voice.is_finished() && frames < 480_000 {
                    out_left.fill(0.0);
                    out_right.fill(0.0);
                    voice.render_add(&mut out_left, &mut out_right);
                    std::hint::black_box((&out_left, &out_right));
                    frames += 512;
                }
                best = best.min(started.elapsed().as_secs_f64());
            }
            #[allow(clippy::cast_precision_loss, reason = "small test values")]
            let per_frame = best / frames as f64;
            eprintln!(
                "preview_cost ratio {ratio:?}: {:.1} ns/frame, {:.3} % of one core at 48 kHz ({frames} frames, best of 5)",
                per_frame * 1e9,
                per_frame * 48_000.0 * 100.0,
            );
        }
    }

    fn wave(frames: usize) -> (Vec<f32>, Vec<f32>) {
        #[allow(clippy::cast_precision_loss, reason = "small test values")]
        let left: Vec<f32> = (0..frames)
            .map(|i| (i as f32 * 0.031).sin() * 0.6 + (i as f32 * 0.0037).cos() * 0.2)
            .collect();
        let right: Vec<f32> = left.iter().map(|s| -0.5 * s).collect();
        (left, right)
    }

    /// Plays `voice` in blocks of `block` until it ends (at most `limit` frames).
    fn play_blocks(voice: &mut AuditionVoice, block: usize, limit: usize) -> (Vec<f32>, Vec<f32>) {
        let (mut left, mut right) = (Vec::new(), Vec::new());
        while !voice.is_finished() && left.len() < limit {
            let (l, r) = play(voice, block);
            left.extend(l);
            right.extend(r);
        }
        (left, right)
    }

    fn max_step(out: &[f32]) -> f32 {
        out.windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max)
    }

    #[test]
    fn a_stream_fed_in_uneven_chunks_plays_like_the_same_buffer() {
        for source_rate in [48_000.0, 44_100.0] {
            let frames = 20_000;
            let (l, r) = wave(frames);
            let buffer =
                Arc::new(AuditionSource::new(vec![l.clone(), r.clone()], source_rate).unwrap());
            let params = AuditionParams::default();
            let mut reference = AuditionVoice::new(buffer, &params, 48_000.0);
            let expected = play_blocks(&mut reference, 256, 100_000);

            let (source, mut writer) = AuditionSource::streaming(source_rate, 4096).unwrap();
            assert!(source.is_streaming());
            let mut voice = AuditionVoice::new(source, &params, 48_000.0);
            let chunks = [37usize, 1000, 3, 511, 2048, 1, 777];
            let (mut fed, mut k) = (0, 0);
            let (mut left, mut right) = (Vec::new(), Vec::new());
            while !voice.is_finished() && left.len() < 100_000 {
                // Fill the ring in uneven chunks (a chunk that does not fit is cut).
                while fed < frames && writer.free_frames() > 0 {
                    let n = chunks[k % chunks.len()].min(frames - fed);
                    k += 1;
                    fed += writer.write(&l[fed..fed + n], &r[fed..fed + n]);
                }
                if fed == frames {
                    writer.finish();
                }
                let (bl, br) = play(&mut voice, 256);
                left.extend(bl);
                right.extend(br);
            }
            assert_eq!(left.len(), expected.0.len(), "rate {source_rate}");
            let first = left.iter().zip(&expected.0).position(|(a, b)| a != b);
            assert_eq!(
                first,
                None,
                "rate {source_rate}: {:?}",
                first.map(|i| (left[i], expected.0[i]))
            );
            assert_eq!(right, expected.1, "rate {source_rate}");
            assert!(writer.is_closed());
            assert_eq!(writer.write(&l[..10], &r[..10]), 0);
        }
    }

    #[test]
    fn a_stream_that_runs_dry_fades_out_waits_and_fades_back_in() {
        let (source, mut writer) = AuditionSource::streaming(48_000.0, 8192).unwrap();
        let mut voice = AuditionVoice::new(source, &AuditionParams::default(), 48_000.0);
        assert_eq!(writer.write(&[0.5; 2000], &[]), 2000);
        let (dry, _) = play_blocks(&mut voice, 64, 4000);
        assert_eq!(dry.len(), 4032);
        assert!(!voice.is_finished());
        // Full level, then silence within the underrun fade; no step larger than a fade step.
        assert!((dry[1990] - 0.5).abs() < 1e-6);
        let fade = AUDITION_UNDERRUN_FADE_FRAMES as usize;
        assert!(dry[2000 + fade..].iter().all(|x| *x == 0.0));
        assert!(
            max_step(&dry[100..]) <= 0.5 / 64.0 + 1e-6,
            "{}",
            max_step(&dry)
        );
        // The playhead waits where the stream ran dry.
        assert!((voice.position_seconds() - 2000.0 / 48_000.0).abs() < 1e-12);
        assert_eq!(writer.buffered_frames(), 0);

        assert_eq!(writer.write(&[0.5; 2000], &[]), 2000);
        let (back, _) = play_blocks(&mut voice, 64, 1000);
        assert!(back[0] < 0.5 / 64.0 * 1.5);
        assert!((back[fade + 10] - 0.5).abs() < 1e-6);
        assert!(max_step(&back) <= 0.5 / 64.0 + 1e-6);
        assert!(!voice.is_finished());
    }

    #[test]
    fn a_finished_stream_plays_its_rest_with_the_end_fade_and_ends() {
        // Finished early: the full 50 ms end fade, as for a buffer.
        let (source, mut writer) = AuditionSource::streaming(48_000.0, 8192).unwrap();
        let mut voice = AuditionVoice::new(source, &AuditionParams::default(), 48_000.0);
        let half = vec![0.5f32; 6000];
        writer.write(&half, &half);
        writer.finish();
        let (out, _) = play_blocks(&mut voice, 128, 20_000);
        assert!(voice.is_finished());
        assert_eq!(
            out.iter().rposition(|x| *x != 0.0).map(|i| i + 1),
            Some(6000)
        );
        assert!((out[6000 - 2400 - 10] - 0.5).abs() < 1e-6);
        assert!((out[6000 - 1200] - 0.25).abs() < 1e-3);
        assert!(writer.is_closed());

        // Finished with less than 50 ms left: the fade fits the rest, without a jump.
        let (source, mut writer) = AuditionSource::streaming(48_000.0, 8192).unwrap();
        let mut voice = AuditionVoice::new(source, &AuditionParams::default(), 48_000.0);
        writer.write(&[0.5; 1000], &[]);
        let (head, _) = play_blocks(&mut voice, 100, 900);
        drop(writer); // dropping the writer finishes the stream
        let (tail, _) = play_blocks(&mut voice, 64, 5000);
        assert!(voice.is_finished());
        assert_eq!(tail.len(), 128);
        assert!((head[899] - 0.5).abs() < 1e-6);
        assert!(max_step(&tail) <= 0.5 / 100.0 + 1e-6);
        assert!(tail[99].abs() < 0.01 && tail[100..].iter().all(|x| *x == 0.0));
    }

    #[test]
    fn one_voice_reads_a_stream_and_a_stopped_voice_closes_it() {
        let (source, mut writer) = AuditionSource::streaming(48_000.0, 1024).unwrap();
        let mut first =
            AuditionVoice::new(Arc::clone(&source), &AuditionParams::default(), 48_000.0);
        let second = AuditionVoice::new(source, &AuditionParams::default(), 48_000.0);
        assert!(second.is_finished());
        drop(second);
        assert!(!writer.is_closed());
        writer.write(&[0.5; 1024], &[]);
        assert_eq!(writer.free_frames(), 0);
        play(&mut first, 512);
        assert_eq!(writer.free_frames(), 512);
        first.release();
        play(&mut first, 256);
        assert!(first.is_finished());
        assert!(writer.is_closed());
        assert!(AuditionSource::streaming(48_000.0, 1).is_none());
        assert!(AuditionSource::streaming(f64::NAN, 64).is_none());
    }
}
