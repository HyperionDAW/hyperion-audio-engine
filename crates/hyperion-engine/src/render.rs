//! Offline render (bounce/export): runs the same [`Engine::run_device_block`] the device callback
//! runs, in [`ProcessMode::Offline`], as fast as the machine allows.
//!
//! The render owns a private engine: it installs the plan, locates to the start, plays and pulls
//! blocks until the end of the range, handing every block to a sink (a file writer, a buffer).
//! Progress and cancellation go through a shared [`RenderProgress`] that another thread may
//! watch. Output that contains a non-finite sample fails the render instead of writing garbage.
//! Before every block the render waits until streamed clip sources have buffered what the block
//! reads ([`SessionPlan::wait_for_sources`]), so streamed and resident media render the same.
//! The plan's output is late by its plug-in delay compensation
//! ([`SessionPlan::latency_frames`]): the render runs that many frames longer and drops the
//! lead-in, so the file starts at `start` and inserts with latency do not shift it.
//!
//! Every per-sample value in the engine is a function of the absolute timeline position, so the
//! result does not depend on [`RenderOptions::block_frames`] (bit-identical for any block size)
//! and two renders of the same plan are bit-identical.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, ProcessMode};

use crate::engine::{Engine, EngineConfig, EngineHandle};
use crate::plan::SessionPlan;
use crate::protocol::Command;
use crate::session::InsertId;
use crate::transport::{PlayMode, TransportCommand};

/// What to render.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderOptions {
    /// First timeline sample (inclusive).
    pub start: i64,
    /// Last timeline sample (exclusive).
    pub end: i64,
    /// Block size used to drive the engine (clamped to the plan's maximum).
    pub block_frames: u32,
    /// Output channels handed to the sink (stereo master; a mono sink gets `(L + R) / 2`).
    pub channels: usize,
    /// Master output gain (linear); ignored when the plan's render target taps a track before
    /// the master (see [`SessionPlan::set_render_target`]).
    pub master_gain: f32,
    /// Include the metronome.
    pub metronome: bool,
    /// Accent bar starts in the metronome (default `true`); `false` in free time (a project
    /// without a meter), so an export clicks like playback
    /// ([`Command::SetMetronomeAccent`]).
    pub metronome_accent_bars: bool,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            start: 0,
            end: 0,
            block_frames: 512,
            channels: 2,
            master_gain: 1.0,
            metronome: false,
            metronome_accent_bars: true,
        }
    }
}

/// Shared progress and cancellation of a render.
#[derive(Debug, Default)]
pub struct RenderProgress {
    done: AtomicU64,
    total: AtomicU64,
    cancel: AtomicBool,
}

impl RenderProgress {
    /// Fresh progress (nothing done, not cancelled).
    pub fn new() -> Self {
        Self::default()
    }

    /// Asks the render to stop after the current block.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    /// `true` once [`RenderProgress::cancel`] was called.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    /// Frames rendered so far.
    pub fn frames_done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    /// Frames to render in total.
    pub fn total_frames(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// Completed fraction in `0..=1`.
    #[allow(clippy::cast_precision_loss, reason = "display value")]
    pub fn fraction(&self) -> f64 {
        let total = self.total_frames();
        if total == 0 {
            return 0.0;
        }
        (self.frames_done() as f64 / total as f64).min(1.0)
    }
}

/// Why a render stopped early.
#[derive(Debug)]
pub enum RenderError<E> {
    /// `end <= start`.
    InvalidRange,
    /// The plan does not fit the render engine (should not happen: the engine is configured
    /// from the plan).
    Rejected,
    /// [`RenderProgress::cancel`] was called.
    Cancelled {
        /// Frames delivered to the sink before stopping.
        frames_done: u64,
    },
    /// The output contained NaN or infinity at this frame (relative to `start`).
    NonFinite {
        /// Frame index from the render start.
        frame: u64,
    },
    /// The sink failed.
    Sink(E),
    /// An instrument or effect's own content (a sample bank, impulse responses) failed to
    /// load, or was still loading after [`CONTENT_WAIT_TIMEOUT`]: nothing was rendered, so no
    /// silent file is written. The caller names the plug-in from its track and insert. A
    /// render cancelled while it waits ends with [`Cancelled`](Self::Cancelled).
    ContentNotReady {
        /// The track of the processor.
        track: crate::session::TrackId,
        /// Its insert (slot, clip or pattern chain slot, or pattern lane instrument).
        insert: InsertId,
        /// `true`: the load failed; `false`: still loading.
        failed: bool,
    },
}

impl<E: core::fmt::Display> core::fmt::Display for RenderError<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidRange => f.write_str("empty render range"),
            Self::Rejected => f.write_str("the session plan does not fit the render engine"),
            Self::Cancelled { frames_done } => {
                write!(f, "render cancelled after {frames_done} frames")
            }
            Self::NonFinite { frame } => write!(f, "non-finite output at frame {frame}"),
            Self::Sink(e) => write!(f, "render sink failed: {e}"),
            Self::ContentNotReady {
                track,
                insert,
                failed,
            } => {
                let what = if *failed {
                    "failed to load its content"
                } else {
                    "was still loading its content"
                };
                write!(
                    f,
                    "the plug-in in insert {} of track {} {what}; nothing was rendered",
                    insert.0, track.0
                )
            }
        }
    }
}

impl<E: core::fmt::Debug + core::fmt::Display> std::error::Error for RenderError<E> {}

/// Result of a finished render.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderStats {
    /// Frames delivered.
    pub frames: u64,
    /// Peak per channel (first two channels).
    pub peak: [f32; 2],
    /// Wall-clock time spent.
    pub elapsed: Duration,
    /// Audio duration divided by wall-clock time (> 1 means faster than real time).
    pub realtime_factor: f64,
    /// Clip-blocks whose streamed source was still not buffered after
    /// [`SOURCE_WAIT_TIMEOUT`]; they rendered silence where data was missing (0 for a clean
    /// render).
    pub source_timeouts: u64,
    /// Inserts that returned [`ProcessStatus::Error`](hyperion_core::ProcessStatus::Error)
    /// during the render, with the number of blocks that failed (their output was silent
    /// there). Whether that invalidates the bounce is the caller's call.
    pub failed_inserts: Vec<(InsertId, u64)>,
    /// Automation parameter events dropped because a track's event buffer was full.
    pub param_events_dropped: u64,
    /// A processor whose content was still loading (or had failed) when a render with
    /// [`ContentWait::render_unready`] started anyway: its track, insert and state. `None`
    /// when every processor was ready.
    pub unready_content: Option<(
        crate::session::TrackId,
        InsertId,
        hyperion_core::ContentState,
    )>,
}

/// When a render that runs past its range stops (a track freeze: the range ends with the
/// track's content, the tail of its inserts follows).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RenderTail {
    /// A block whose peak is below this counts as quiet.
    pub threshold: f32,
    /// The render stops once this many frames in a row were quiet (whole blocks; quiet frames
    /// at the end of the range count).
    pub quiet_frames: u64,
    /// The most frames rendered past the end of the range.
    pub max_frames: u64,
}

impl RenderTail {
    /// The legacy freeze rule: until the output stayed below 1e-4 for two seconds, at most
    /// thirty seconds.
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "sample rate to frames"
    )]
    pub fn freeze(sample_rate: f64) -> Self {
        let second = sample_rate.max(1.0);
        Self {
            threshold: 1.0e-4,
            quiet_frames: (2.0 * second) as u64,
            max_frames: (30.0 * second) as u64,
        }
    }
}

/// How long offline render waits, per clip and block, for a streamed source to buffer the
/// frames the block reads before rendering it anyway.
pub const SOURCE_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long an offline render waits, before its first block, for every processor's own
/// content ([`hyperion_core::Processor::content_state`]) before it fails with
/// [`RenderError::ContentNotReady`].
pub const CONTENT_WAIT_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a preview render (clip waveform, clip preview) waits for processors' own content
/// before it renders what is there ([`ContentWait::PREVIEW`]).
pub const PREVIEW_CONTENT_WAIT: Duration = Duration::from_secs(1);

/// How an offline render of a plan waits, before its first block, for every processor's own
/// content ([`hyperion_core::Processor::content_state`]); set per plan with
/// [`SessionPlan::set_content_wait`](crate::plan::SessionPlan::set_content_wait).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentWait {
    /// The longest wait.
    pub timeout: Duration,
    /// What a processor still loading after `timeout`, or failed, does: `false` stops the
    /// render with [`RenderError::ContentNotReady`] (an export never writes a silent file);
    /// `true` renders what is there, silent where the content is missing, and reports it in
    /// [`RenderStats::unready_content`] (a preview shows what it can).
    pub render_unready: bool,
}

impl ContentWait {
    /// Export, bounce, freeze, stems: up to [`CONTENT_WAIT_TIMEOUT`], then fail.
    pub const EXPORT: Self = Self {
        timeout: CONTENT_WAIT_TIMEOUT,
        render_unready: false,
    };
    /// Previews: up to [`PREVIEW_CONTENT_WAIT`], then render what is there.
    pub const PREVIEW: Self = Self {
        timeout: PREVIEW_CONTENT_WAIT,
        render_unready: true,
    };
}

impl Default for ContentWait {
    fn default() -> Self {
        Self::EXPORT
    }
}

/// The host's pass between offline blocks ([`set_offline_block_hook`]).
static OFFLINE_BLOCK_HOOK: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Sets, once per process, a function every offline render calls on its own thread after each
/// block it processed (lead-in blocks too), before the next block. The host passes its
/// control-thread pass here, for example the pass of plugins that apply some parameters off the
/// audio thread: in real time that pass runs on the clock while playback runs at the same pace;
/// an offline render runs faster than the clock, so without this those parameters would follow
/// the render late or not at all. Only offline renders call it (never the real-time engine);
/// it may allocate and lock. Returns `false` when a hook was already set (that one stays).
pub fn set_offline_block_hook(hook: fn()) -> bool {
    OFFLINE_BLOCK_HOOK.set(hook).is_ok()
}

/// Renders `options.start..options.end` of `plan` and hands every block to `sink`. Compile the
/// plan with [`ProcessMode::Offline`] so processors know they are bouncing.
///
/// # Errors
/// See [`RenderError`].
pub fn render_offline<E>(
    plan: Box<SessionPlan>,
    options: &RenderOptions,
    progress: &RenderProgress,
    sink: impl FnMut(&AudioView<'_>) -> Result<(), E>,
) -> Result<RenderStats, RenderError<E>> {
    render_offline_returning(plan, options, progress, sink).0
}

/// [`render_offline`] that gives the plan back when the render is over (finished, cancelled
/// or failed), so the caller chooses where it is dropped: a plan with lent plug-in
/// processors belongs to the plug-in main thread. `None` only when the render engine refused
/// the plan ([`RenderError::Rejected`]).
pub fn render_offline_returning<E>(
    plan: Box<SessionPlan>,
    options: &RenderOptions,
    progress: &RenderProgress,
    sink: impl FnMut(&AudioView<'_>) -> Result<(), E>,
) -> (
    Result<RenderStats, RenderError<E>>,
    Option<Box<SessionPlan>>,
) {
    render_returning(plan, options, None, None, progress, sink)
}

/// [`render_offline_returning`] that goes on past `options.end` until `tail` says the output
/// has died away (track freeze, per-track stems). [`RenderStats::frames`] is what the sink
/// got; [`RenderProgress`] counts the range only.
pub fn render_offline_with_tail<E>(
    plan: Box<SessionPlan>,
    options: &RenderOptions,
    tail: &RenderTail,
    progress: &RenderProgress,
    sink: impl FnMut(&AudioView<'_>) -> Result<(), E>,
) -> (
    Result<RenderStats, RenderError<E>>,
    Option<Box<SessionPlan>>,
) {
    render_returning(plan, options, Some(tail), None, progress, sink)
}

/// [`render_offline_returning`] in Pattern mode (legacy Export "Selected Pattern"): the
/// arrangement's clips are silent and `pattern` (`0..64`) plays from its own start, through
/// the session's pattern target and the master, for `options.start..options.end` (usually
/// `0` to the pattern length plus a tail). A pattern index from
/// [`PATTERN_COUNT`](crate::pattern::PATTERN_COUNT) up is [`RenderError::InvalidRange`]; a
/// pattern without notes renders silence.
pub fn render_offline_pattern_returning<E>(
    plan: Box<SessionPlan>,
    options: &RenderOptions,
    pattern: u8,
    progress: &RenderProgress,
    sink: impl FnMut(&AudioView<'_>) -> Result<(), E>,
) -> (
    Result<RenderStats, RenderError<E>>,
    Option<Box<SessionPlan>>,
) {
    render_returning(plan, options, None, Some(pattern), progress, sink)
}

fn render_returning<E>(
    plan: Box<SessionPlan>,
    options: &RenderOptions,
    tail: Option<&RenderTail>,
    pattern: Option<u8>,
    progress: &RenderProgress,
    sink: impl FnMut(&AudioView<'_>) -> Result<(), E>,
) -> (
    Result<RenderStats, RenderError<E>>,
    Option<Box<SessionPlan>>,
) {
    if pattern.is_some_and(|p| usize::from(p) >= crate::pattern::PATTERN_COUNT) {
        return (Err(RenderError::InvalidRange), Some(plan));
    }
    if options.end <= options.start {
        return (Err(RenderError::InvalidRange), Some(plan));
    }
    let max_block = plan.config().max_block_frames.max(1);
    let config = EngineConfig {
        sample_rate: plan.config().sample_rate,
        max_block_frames: max_block,
        mode: ProcessMode::Offline,
        command_capacity: 16,
        telemetry_capacity: 16,
    };
    if !plan.is_compatible(&config) {
        return (Err(RenderError::Rejected), Some(plan));
    }
    // Every instrument's and effect's own content first: an export never starts on a sample
    // bank that is still loading (it would write silence where the instrument plays); a
    // preview waits briefly and then renders what is there.
    let wait = plan.content_wait();
    let mut unready = None;
    if let Err((track, insert, state)) =
        plan.wait_for_content(wait.timeout, &|| progress.is_cancelled())
    {
        let failed = state == hyperion_core::ContentState::Failed;
        if progress.is_cancelled() && !failed {
            return (Err(RenderError::Cancelled { frames_done: 0 }), Some(plan));
        }
        if !wait.render_unready || progress.is_cancelled() {
            let error = RenderError::ContentNotReady {
                track,
                insert,
                failed,
            };
            return (Err(error), Some(plan));
        }
        unready = Some((track, insert, state));
    }
    let generation = plan.generation();
    let (mut engine, mut handle) = Engine::new(config);
    let result = render_in(
        &mut engine,
        &mut handle,
        plan,
        options,
        tail,
        pattern,
        progress,
        sink,
    )
    .map(|stats| RenderStats {
        unready_content: unready,
        ..stats
    });
    // The plan runs in the engine once its first block was processed.
    let plan = engine.into_session();
    let plan = (plan.generation() == generation).then_some(plan);
    (result, plan)
}

/// Runs the render in `engine` (made for `plan`).
#[allow(
    clippy::too_many_arguments,
    reason = "internal; one entry for every render variant"
)]
fn render_in<E>(
    engine: &mut Engine,
    handle: &mut EngineHandle,
    mut plan: Box<SessionPlan>,
    options: &RenderOptions,
    tail: Option<&RenderTail>,
    pattern: Option<u8>,
    progress: &RenderProgress,
    mut sink: impl FnMut(&AudioView<'_>) -> Result<(), E>,
) -> Result<RenderStats, RenderError<E>> {
    let total = options
        .end
        .checked_sub(options.start)
        .and_then(|frames| u64::try_from(frames).ok())
        .ok_or(RenderError::InvalidRange)?;
    let max_block = plan.config().max_block_frames.max(1);
    let block = options.block_frames.clamp(1, max_block);
    let generation = plan.generation();
    let meters = plan.meters();
    // Frames to drop at the start: the plan's compensation latency.
    let mut lead_in = u64::from(plan.latency_frames());
    let engine_total = total + lead_in;
    let master_gain = if plan.bypasses_master() {
        1.0
    } else {
        options.master_gain
    };
    let mut source_timeouts =
        u64::from(plan.wait_for_sources(options.start, block as usize, SOURCE_WAIT_TIMEOUT));
    let commands = [
        Command::SetSession(plan),
        Command::SetMasterGain(master_gain),
        Command::SetMetronome {
            enabled: options.metronome,
            gain: 1.0,
        },
        Command::SetMetronomeAccent(options.metronome_accent_bars),
        Command::SetPlayMode(if pattern.is_some() {
            PlayMode::Pattern
        } else {
            PlayMode::Song
        }),
        Command::SetActivePattern(pattern.unwrap_or(0)),
        Command::LocatePattern(0.0),
        Command::Transport(TransportCommand::Locate(options.start)),
        Command::Transport(TransportCommand::Play),
    ];
    for command in commands {
        handle.send(command).map_err(|_| RenderError::Rejected)?;
    }

    progress.total.store(total, Ordering::Relaxed);
    progress.done.store(0, Ordering::Relaxed);
    let channels = options.channels.max(1);
    let mut out = AudioBuffer::new(channels, block as usize);
    let started = Instant::now();
    let mut peak = [0.0f32; 2];
    let mut done = 0u64;
    let mut rendered = 0u64;
    // Frames in a row, up to the last one delivered, that were quiet.
    let mut quiet = 0u64;
    loop {
        // The range first; then the tail while the output has not died away.
        let limit = if rendered < engine_total {
            engine_total
        } else {
            match tail {
                Some(tail) if quiet < tail.quiet_frames => {
                    engine_total.saturating_add(tail.max_frames)
                }
                _ => break,
            }
        };
        if rendered >= limit {
            break;
        }
        if progress.is_cancelled() {
            return Err(RenderError::Cancelled { frames_done: done });
        }
        let n = u32::try_from((limit - rendered).min(u64::from(block))).unwrap_or(block);
        if rendered > 0 {
            // The first block's sources were awaited before the plan was handed over.
            let position = engine.transport().position();
            source_timeouts += u64::from(engine.session_mut().wait_for_sources(
                position,
                n as usize,
                SOURCE_WAIT_TIMEOUT,
            ));
        }
        out.set_frames(n as usize);
        engine.run_device_block(
            n,
            AudioView::empty(),
            out.view_mut(),
            StreamTime {
                sample_position: rendered,
                host_time_ns: 0,
                discontinuity: false,
            },
        );
        if rendered == 0 && engine.session().generation() != generation {
            return Err(RenderError::Rejected);
        }
        rendered += u64::from(n);
        // The control-thread pass of the host between blocks (see `set_offline_block_hook`).
        if let Some(hook) = OFFLINE_BLOCK_HOOK.get() {
            hook();
        }
        // Drop the compensation lead-in; what remains of the block is delivered.
        let skip = usize::try_from(lead_in.min(u64::from(n))).unwrap_or(n as usize);
        lead_in -= skip as u64;
        let delivered = out.view().slice(skip..n as usize);
        if delivered.frames() == 0 {
            handle.drain_telemetry(|_| {});
            continue;
        }
        let mut block_peak = 0.0f32;
        for ch in 0..channels {
            let samples = delivered.channel(ch);
            if let Some(i) = samples.iter().position(|s| !s.is_finite()) {
                return Err(RenderError::NonFinite {
                    frame: done + i as u64,
                });
            }
            block_peak = samples.iter().fold(block_peak, |acc, s| acc.max(s.abs()));
            if let Some(p) = peak.get_mut(ch) {
                *p = samples.iter().fold(*p, |acc, s| acc.max(s.abs()));
            }
        }
        sink(&delivered).map_err(RenderError::Sink)?;
        done += delivered.frames() as u64;
        quiet = match tail {
            Some(tail) if block_peak < tail.threshold => quiet + delivered.frames() as u64,
            _ => 0,
        };
        progress.done.store(done.min(total), Ordering::Relaxed);
        handle.drain_telemetry(|_| {});
    }
    let elapsed = started.elapsed();
    #[allow(clippy::cast_precision_loss, reason = "statistics")]
    let audio_seconds = done as f64 / engine.config().sample_rate;
    Ok(RenderStats {
        frames: done,
        peak,
        elapsed,
        realtime_factor: audio_seconds / elapsed.as_secs_f64().max(1e-9),
        source_timeouts,
        failed_inserts: meters.failed_inserts(),
        param_events_dropped: meters.param_events_dropped(),
        unready_content: None,
    })
}
