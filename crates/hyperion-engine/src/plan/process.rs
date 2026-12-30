//! Real-time processing of one compiled track ([`TrackUnit`]): one call per transport segment,
//! made by the track's graph node.

use core::sync::atomic::Ordering;

use hyperion_core::{
    AudioView, AudioViewMut, Event, EventBody, EventBuffer, ProcessContext, ProcessStatus,
};

use super::aux_tap::bus_views;
use super::cross::{PatternRun, linked_patterns};
use super::graph::PlanShared;
use super::pattern_fx::{PatternInserts, Timeline};
use super::{
    CONTAINMENT_LIMIT, ClipChainRt, INSERT_FADE_FRAMES, InsertGuard, LIVE_EVENT_PORT, MAX_VCA_GAIN,
    MeterBank, MidiClipChainRt, PARAM_EVENT_GRID, ParamLane, TrackNode, TrackState, TrackUnit,
};
use crate::automation::{Fill, fill_sample_beats};
use crate::clip::{
    ClipPlayback, ClipReader, ClipRenderer, ClipShaping, RenderStatus, source_window_warped,
};
use crate::console::InputLevel;
use crate::mixer::dry_mix::DryMix;
use crate::mixer::law::{ControlSignal, apply_volume_pan, mono_sum};
use crate::mixer::meter::{DEFAULT_PEAK_RELEASE_SECONDS, RmsMeter, release_per_sample};
use crate::mixer::smooth::LinearSmoother;
use crate::session::IdleSkip;
use crate::tempo::TempoMap;
use crate::volume_gate::GateTime;

/// How far ahead of a streamed clip's start its reader is told where the clip will read: the
/// disk thread then has that long to load the audio.
const CLIP_LOOKAHEAD_SECONDS: f64 = 0.5;

/// Folds a sidechain key wider than the slot's mono key bus into `fold` as the average of its
/// channels and returns the folded view (1.x: a right-only
/// stereo key of 0.4 reaches a mono key bus as 0.2). `fold` holds a block (prepared when the
/// plan is built); a longer key is cut to it. Real-time safe: no allocation.
pub(super) fn fold_key<'a>(
    fold: &'a mut hyperion_core::AudioBuffer,
    key: &AudioView<'_>,
) -> AudioView<'a> {
    let frames = key.frames().min(fold.capacity());
    fold.set_frames(frames);
    let channels = key.num_channels();
    let out = fold.channel_mut(0);
    out.copy_from_slice(&key.channel(0)[..frames]);
    for c in 1..channels {
        for (o, s) in out.iter_mut().zip(key.channel(c)) {
            *o += *s;
        }
    }
    #[allow(clippy::cast_precision_loss, reason = "a channel count")]
    let scale = 1.0 / channels as f32;
    for o in out.iter_mut() {
        *o *= scale;
    }
    fold.view()
}

/// Renders one clip through its own effect chain and adds the result to `main`: the clip
/// alone into the chain's buffer, input gain, the chain's processors, output gain, the mix
/// against the dry clip. The processors see exactly the clip's
/// frames of the block, so the clip's part does not depend on where block boundaries fall.
///
/// For `tail` frames after the clip's end the chain keeps processing silence, so a reverb or
/// a delay plays out; what it produces in a block joins the track only when its peak is above
/// [`CLIP_CHAIN_TAIL_THRESHOLD`]. Real-time safe.
#[allow(clippy::too_many_arguments, reason = "the block context of one clip")]
fn render_through_chain(
    chain: &mut ClipChainRt,
    renderer: &mut ClipRenderer,
    playback: &ClipPlayback,
    reader: &mut dyn ClipReader,
    start: i64,
    tail: i64,
    shaping: Option<ClipShaping<'_>>,
    main: &mut AudioViewMut<'_>,
    locate: bool,
    automation: Option<ChainAutomation<'_>>,
    transport: &hyperion_core::TransportInfo,
    events_out: &mut EventBuffer,
    meters: &MeterBank,
    dropped: &mut u64,
) -> RenderStatus {
    let n = main.frames().min(chain.wet.capacity());
    chain.wet.set_frames(n);
    chain.wet.clear();
    let status = if playback.end() > start {
        let mut wet = chain.wet.view_mut();
        renderer.render_modulated(playback, reader, start, &mut wet, shaping)
    } else {
        // Only the tail is left of this clip.
        RenderStatus::default()
    };
    let to_frame = |position: i64| {
        usize::try_from(position.saturating_sub(start).max(0))
            .unwrap_or(usize::MAX)
            .min(n)
    };
    // The clip's frames inside this block, then the frames of its tail.
    let (first, last) = (to_frame(playback.start), to_frame(playback.end()));
    let tail_end = to_frame(playback.end().saturating_add(tail));
    if last > first {
        let at = automation.map(|a| a.after(first));
        *dropped += run_chain(
            chain, first, last, locate, at, transport, events_out, meters,
        );
        chain_output(chain, first, last, main, false);
    }
    if tail_end > last {
        // A locate into the tail resets the chain like one into the clip.
        let reset = locate && last <= first;
        let at = automation.map(|a| ChainAutomation {
            discontinuity: a.discontinuity && last <= first,
            ..a.after(last)
        });
        *dropped += run_chain(
            chain, last, tail_end, reset, at, transport, events_out, meters,
        );
        let peak = (0..chain.wet.num_channels())
            .filter_map(|ch| chain.wet.channel(ch).get(last..tail_end))
            .flatten()
            .fold(0.0f32, |peak, s| peak.max(s.abs()));
        if peak > CLIP_CHAIN_TAIL_THRESHOLD {
            chain_output(chain, last, tail_end, main, false);
        }
    }
    status
}

/// Peak above which a block of an audio clip chain's tail is added to the track (1.x: "roughly -80
/// dB").
const CLIP_CHAIN_TAIL_THRESHOLD: f32 = 1.0e-4;

/// What a clip chain needs to play its slots' automation in one run (legacy clip
/// automation: the lanes are read at the timeline beat, like the track's).
#[derive(Clone, Copy)]
pub(super) struct ChainAutomation<'a> {
    /// Timeline sample of the run's first frame.
    pub(super) position: i64,
    /// The run follows a discontinuity: every lane sends its value at the first frame.
    pub(super) discontinuity: bool,
    pub(super) tempo: &'a TempoMap,
}

impl ChainAutomation<'_> {
    /// The same automation `frames` later in the timeline (no discontinuity there).
    fn after(self, frames: usize) -> Self {
        Self {
            position: self
                .position
                .saturating_add(i64::try_from(frames).unwrap_or(i64::MAX)),
            discontinuity: false,
            ..self
        }
    }
}

/// Runs frames `first..last` of `chain.wet` through the chain: input gain, a copy of the dry
/// signal when the chain blends, then the processors. With `automation` (the transport
/// rolls) each automated slot gets its lanes' parameter events for the run. Real-time safe.
#[allow(
    clippy::too_many_arguments,
    reason = "the block context of one chain run"
)]
pub(super) fn run_chain(
    chain: &mut ClipChainRt,
    first: usize,
    last: usize,
    locate: bool,
    automation: Option<ChainAutomation<'_>>,
    transport: &hyperion_core::TransportInfo,
    events_out: &mut EventBuffer,
    meters: &MeterBank,
) -> u64 {
    let mut dropped = 0u64;
    let channels = chain.wet.num_channels();
    #[allow(clippy::cast_possible_truncation, reason = "at most the block size")]
    let frames = (last - first) as u32;
    // Timeline sample of the audio that enters the slot about to run: each slot's latency
    // moves it back (the chain's latency is not compensated).
    let mut entering = automation.map(|a| a.position);
    if (chain.input_gain - 1.0).abs() > 0.001 {
        for ch in 0..channels {
            if let Some(samples) = chain.wet.channel_mut(ch).get_mut(first..last) {
                for s in samples {
                    *s *= chain.input_gain;
                }
            }
        }
    }
    if chain.mix < 0.999 {
        chain.dry.set_frames(chain.wet.frames());
        for ch in 0..channels.min(chain.dry.num_channels()) {
            if let (Some(dry), Some(wet)) = (
                chain.dry.channel_mut(ch).get_mut(first..last),
                chain.wet.channel(ch).get(first..last),
            ) {
                dry.copy_from_slice(wet);
            }
        }
        // The chain's output is late by its latency: the dry copy waits as long.
        if let Some(delay) = chain.dry_delay.as_mut() {
            if locate {
                delay.reset();
            }
            delay.process(&mut chain.dry, first, last);
        }
    }
    for slot in &mut chain.slots {
        // Out of the path while the control side works on it (`ClipInsertSuspend`): the first
        // run without it fades from its last output to the signal that passes it by.
        if slot.suspended {
            if core::mem::take(&mut slot.suspend_fade) {
                let mut whole = chain.wet.view_mut();
                let mut passing = whole.slice_mut(first..last);
                fade_to_bypass(&slot.guard, &mut passing);
                // The dry path stops with the slot: nothing old comes back later.
                if let Some(dry) = slot.dry.as_mut() {
                    dry.reset();
                }
            }
            continue;
        }
        if slot.bypass {
            continue;
        }
        let Some(processor) = slot.processor.as_mut() else {
            continue;
        };
        let here = entering;
        let leaving = here.map(|p| p.saturating_sub(i64::from(slot.latency)));
        entering = leaving;
        if locate {
            processor.reset();
            if let Some(dry) = slot.dry.as_mut() {
                dry.reset();
            }
            if let Some(fallback) = slot.fallback.as_mut() {
                fallback.reset();
            }
        }
        // Automated slot mix and switch, as on a track's insert (`slot_auto`): the lanes'
        // values where this run starts, for the audio that leaves the slot.
        let mut switched_on = true;
        if let Some(auto) = slot.auto.as_mut() {
            if let (Some(at), Some(here), Some(leaving)) = (automation, here, leaving)
                && let Some(mix) = auto.read(
                    at.tempo.samples_to_beats(here),
                    at.tempo.samples_to_beats(leaving),
                )
            {
                slot.mix = mix;
            }
            // Switched off and faded out: the audio passes the slot, late by its latency, and
            // the processor rests.
            if !auto.runs()
                && let Some(dry) = slot.dry.as_mut()
                && dry.is_dry()
            {
                let mut whole = chain.wet.view_mut();
                let mut passing = whole.slice_mut(first..last);
                dry.capture(&passing);
                dry.mix(&mut passing, Some(0.0));
                auto.rest();
                continue;
            }
            let (rested, wet) = auto.run(frames, slot.latency);
            if rested {
                // Back on: what the slot held when it was switched off is not played.
                processor.reset();
            }
            switched_on = wet;
        }
        chain.params.clear();
        if let Some(at) = automation
            && !slot.param_lanes.is_empty()
        {
            param_events(
                &mut slot.param_lanes,
                at.position,
                at.discontinuity || locate,
                last - first,
                at.tempo,
                |_| false,
                &mut chain.params,
                &mut dropped,
            );
        }
        events_out.clear();
        let mut whole = chain.wet.view_mut();
        let mut wet = whole.slice_mut(first..last);
        // Back from a suspension (`ClipInsertSuspend`): the start of what enters the slot is
        // kept (on the stack) to cross-fade from it into the slot's output.
        let resume = core::mem::take(&mut slot.suspend_fade);
        let mut entered = [[0.0f32; INSERT_FADE_FRAMES]; RESUME_CHANNELS];
        if resume {
            keep_entering(&wet, &mut entered);
        }
        // The slot's own mix: what enters the slot is kept for the blend behind it.
        if let Some(dry) = slot.dry.as_mut() {
            dry.capture(&wet);
        }
        if slot.guard.faulted
            && let Some(fallback) = slot.fallback.as_mut()
        {
            fallback.capture(&wet);
        }
        // Host levels around a plug-in slot, as on a track's insert: input trim in front, matched
        // gain and output trim
        // behind, both inside the slot's own mix.
        if let Some(levels) = slot.levels.as_mut() {
            levels.before(&mut wet, false);
        }
        // A pattern chain slot's sidechain key, mixed from its sources in front of the chain.
        let key_view: [AudioView<'_>; 1];
        let aux: &[AudioView<'_>] = match slot.key.as_deref() {
            Some(key) if slot.aux_inputs > 0 && key.ready && key.buffer.frames() >= last => {
                key_view = [key.buffer.view().slice(first..last)];
                // The key level the editor shows (one atomic raise per block).
                let peak = (0..2)
                    .flat_map(|ch| key_view[0].channel(ch).iter())
                    .fold(0.0f32, |acc, s| acc.max(s.abs()));
                meters.raise_insert_key_peak(slot.status, peak);
                &key_view
            }
            _ => &[],
        };
        // A slot hears one auxiliary input here, its key (built above as a one-view array), so
        // replacing the slice with the folded key drops no other view.
        debug_assert!(aux.len() <= 1, "a pattern chain slot hears only its key");
        let folded: [AudioView<'_>; 1];
        let aux: &[AudioView<'_>] = match (aux.first(), slot.key_fold.as_mut()) {
            (Some(key), Some(fold)) if key.num_channels() > 1 => {
                folded = [fold_key(fold, key)];
                &folded
            }
            _ => aux,
        };
        let mut inner = ProcessContext {
            frames,
            main: wet.reborrow(),
            aux_inputs: aux,
            aux_outputs: &mut [],
            events_in: chain.params.as_slice(),
            events_out: &mut *events_out,
            sysex_in: &[],
            transport,
        };
        let began = std::time::Instant::now();
        let failed = processor.process(&mut inner) == ProcessStatus::Error;
        meters.note_insert_time(slot.status, began.elapsed(), frames, transport.sample_rate);
        if failed {
            meters.insert_failed(slot.status);
        }
        let was_faulted = slot.guard.faulted;
        let keeps_failing = failed && was_faulted;
        guard_insert(&mut slot.guard, failed, &mut wet);
        if let Some(levels) = slot.levels.as_mut() {
            levels.after(&mut wet);
            meters.store_insert_match(slot.status, levels.matched_db());
        }
        // A failed block blends the click guard's fade at the slot's mix. A slot its lane
        // switched off fades to the dry signal, and so does one that keeps failing.
        if let Some(dry) = slot.dry.as_mut() {
            let mix = if switched_on { slot.mix } else { 0.0 };
            dry.mix(&mut wet, Some(fault_mix(keeps_failing, mix)));
        } else if let Some(fallback) = slot.fallback.as_mut() {
            fall_back(fallback, failed, was_faulted, &mut wet);
        }
        if resume {
            resume_from(&entered, &mut wet);
        }
    }
    dropped
}

/// Channels a resumed insert cross-fades: a track's signal path (`graph::track_layout`) and a
/// clip chain (`ClipChainRt::wet`) are stereo, so every channel of either is kept (pinned by
/// `plan::tests::insert_signal_paths_fit_the_resume_cross_fade`).
pub(super) const RESUME_CHANNELS: usize = 2;

/// The first [`INSERT_FADE_FRAMES`] frames of what enters an insert (a track's, or a clip
/// chain's slot) that comes back from a suspension, for [`resume_from`]. The signal path is
/// at most [`RESUME_CHANNELS`] wide. Real-time safe.
pub(super) fn keep_entering(
    wet: &AudioViewMut<'_>,
    kept: &mut [[f32; INSERT_FADE_FRAMES]; RESUME_CHANNELS],
) {
    debug_assert!(
        wet.num_channels() <= RESUME_CHANNELS,
        "insert signal paths are at most stereo"
    );
    for (ch, kept) in kept.iter_mut().enumerate() {
        if ch < wet.num_channels() {
            for (k, s) in kept.iter_mut().zip(wet.channel(ch)) {
                *k = *s;
            }
        }
    }
}

/// The first run of an insert back from a suspension: a cross-fade from the signal that
/// passed it by (`kept`) to the insert's output over [`INSERT_FADE_FRAMES`] frames.
/// Real-time safe.
pub(super) fn resume_from(
    kept: &[[f32; INSERT_FADE_FRAMES]; RESUME_CHANNELS],
    wet: &mut AudioViewMut<'_>,
) {
    let fade = wet.frames().min(INSERT_FADE_FRAMES);
    if fade == 0 {
        return;
    }
    #[allow(clippy::cast_precision_loss, reason = "at most 96 frames")]
    let step = 1.0 / fade as f32;
    for (samples, kept) in wet.channels_mut().zip(kept) {
        for (i, (s, k)) in samples.iter_mut().zip(kept).take(fade).enumerate() {
            #[allow(clippy::cast_precision_loss, reason = "at most 96 frames")]
            let gain = (i + 1) as f32 * step;
            *s = *s * gain + *k * (1.0 - gain);
        }
    }
}

/// Writes frames `first..last` of the chain's result (output gain, mix against the dry signal)
/// to `main`: added to what is there, or in its place with `replace`. Real-time safe.
fn chain_output(
    chain: &ClipChainRt,
    first: usize,
    last: usize,
    main: &mut AudioViewMut<'_>,
    replace: bool,
) {
    let channels = chain.wet.num_channels();
    let blend = chain.mix < 0.999;
    let (wet_gain, dry_gain) = if blend {
        (chain.output_gain * chain.mix, 1.0 - chain.mix)
    } else {
        (chain.output_gain, 0.0)
    };
    for ch in 0..main.num_channels() {
        let source = ch.min(channels.saturating_sub(1));
        let Some(wet) = chain.wet.channel(source).get(first..last) else {
            continue;
        };
        let Some(out) = main.channel_mut(ch).get_mut(first..last) else {
            continue;
        };
        if replace {
            out.fill(0.0);
        }
        if blend {
            let dry_channel = source.min(chain.dry.num_channels().saturating_sub(1));
            let Some(dry) = chain.dry.channel(dry_channel).get(first..last) else {
                continue;
            };
            for ((y, w), d) in out.iter_mut().zip(wet).zip(dry) {
                *y += *w * wet_gain + *d * dry_gain;
            }
        } else {
            for (y, w) in out.iter_mut().zip(wet) {
                *y += *w * wet_gain;
            }
        }
    }
}

/// Runs the effect chains of the track's MIDI clips over `main` (the instrument's output),
/// whose first frame is timeline sample `position`. Every chain whose clip covers a frame
/// processes it, in clip order; a frame no chained clip covers goes through the chain of the
/// clip that ended last, for `tail` frames after that end. The block is cut at clip and tail
/// boundaries, so the result does not depend on where block boundaries fall. Real-time safe.
#[allow(clippy::too_many_arguments, reason = "the block context of the chains")]
fn run_midi_chains(
    chains: &mut [MidiClipChainRt],
    tail: i64,
    position: i64,
    main: &mut AudioViewMut<'_>,
    automation: Option<ChainAutomation<'_>>,
    transport: &hyperion_core::TransportInfo,
    events_out: &mut EventBuffer,
    meters: &MeterBank,
) -> u64 {
    let mut dropped = 0u64;
    let frames = main.frames();
    let block_end = position.saturating_add(i64::try_from(frames).unwrap_or(i64::MAX));
    let mut cursor = position;
    while cursor < block_end {
        let at = cursor;
        let mut next = block_end;
        let mut any_active = false;
        let mut trailing: Option<(usize, i64)> = None;
        for (i, c) in chains.iter().enumerate() {
            for boundary in [c.start, c.end, c.end.saturating_add(tail)] {
                if boundary > at && boundary < next {
                    next = boundary;
                }
            }
            if c.start <= at && at < c.end {
                any_active = true;
            } else if c.end <= at
                && at - c.end < tail
                && trailing.is_none_or(|(_, end)| c.end > end)
            {
                trailing = Some((i, c.end));
            }
        }
        cursor = next;
        let to_frame =
            |sample: i64| usize::try_from(sample - position).map_or(frames, |f| f.min(frames));
        let (first, last) = (to_frame(at), to_frame(next));
        if last <= first {
            continue;
        }
        for (i, c) in chains.iter_mut().enumerate() {
            let runs = if any_active {
                c.start <= at && at < c.end
            } else {
                trailing.is_some_and(|(t, _)| t == i)
            };
            let chain = &mut c.chain;
            if !runs || last > chain.wet.capacity() {
                continue;
            }
            chain.wet.set_frames(frames.min(chain.wet.capacity()));
            let source = main.as_view();
            for ch in 0..chain.wet.num_channels() {
                let from = ch.min(source.num_channels().saturating_sub(1));
                if let (Some(src), Some(dst)) = (
                    source.get_channel(from).and_then(|s| s.get(first..last)),
                    chain.wet.channel_mut(ch).get_mut(first..last),
                ) {
                    dst.copy_from_slice(src);
                }
            }
            let at = automation.map(|a| ChainAutomation {
                discontinuity: a.discontinuity && first == 0,
                ..a.after(first)
            });
            dropped += run_chain(chain, first, last, false, at, transport, events_out, meters);
            chain_output(chain, first, last, main, true);
        }
    }
    dropped
}

/// Replaces non-finite samples with 0 and clamps the rest to `±CONTAINMENT_LIMIT`.
fn contain(view: &mut AudioViewMut<'_>) {
    for samples in view.channels_mut() {
        for s in samples.iter_mut() {
            *s = if s.is_finite() {
                s.clamp(-CONTAINMENT_LIMIT, CONTAINMENT_LIMIT)
            } else {
                0.0
            };
        }
    }
}

/// Applies the insert click guard to the block an insert just produced (see
/// [`InsertGuard`]): a failed block becomes a ramp from the insert's last output to zero, the
/// first good block after a failure fades in.
fn guard_insert(guard: &mut InsertGuard, failed: bool, main: &mut AudioViewMut<'_>) {
    let frames = main.frames();
    if frames == 0 {
        return;
    }
    let fade = frames.min(INSERT_FADE_FRAMES);
    #[allow(clippy::cast_precision_loss, reason = "at most 96 frames")]
    let step = 1.0 / fade as f32;
    for (ch, samples) in main.channels_mut().enumerate() {
        let slot = ch.min(1);
        if failed {
            // Whatever the failing processor left behind is replaced: ramp, then silence.
            let start = guard.last.get(slot).copied().unwrap_or(0.0);
            for (i, s) in samples.iter_mut().enumerate() {
                #[allow(clippy::cast_precision_loss, reason = "at most 96 frames")]
                let position = (i + 1) as f32 * step;
                *s = if i < fade {
                    start * (1.0 - position)
                } else {
                    0.0
                };
            }
        } else if guard.failed {
            for (i, s) in samples.iter_mut().take(fade).enumerate() {
                #[allow(clippy::cast_precision_loss, reason = "at most 96 frames")]
                let gain = i as f32 * step;
                *s *= gain;
            }
        }
    }
    if failed {
        guard.last = [0.0; 2];
    } else {
        for (ch, samples) in main.channels_mut().enumerate().take(2) {
            if let (Some(slot), Some(s)) = (guard.last.get_mut(ch), samples.last()) {
                *slot = *s;
            }
        }
    }
    guard.failed = failed;
    guard.faulted = failed;
}

/// The mix a slot's dry path blends at: `mix` after a good block and in the first failed block
/// (the click guard fades the slot's output out, under the dry share the slot was already
/// playing: at mix 0 the failure does not touch the dry signal, 1.x "failure dry recovery" at
/// any MIX), fully dry while the slot keeps failing (the dry signal fades in across that
/// block).
fn fault_mix(keeps_failing: bool, mix: f32) -> f32 {
    if keeps_failing { 0.0 } else { mix }
}

/// Hops of 100 ms the short-term meter keeps measuring after the last read (5 s).
const SHORT_TERM_LISTEN_HOPS: u64 = 50;

/// Feeds the track's short-term loudness while a reader asks for it, and publishes it. An
/// idle meter costs one relaxed load; when the reads stop it is reset and reads `None`.
fn feed_short_term(state: &mut TrackState, meters: &MeterBank, index: usize, view: &AudioView<'_>) {
    if meters.take_short_term_wanted(index) {
        state.short_term_listen = u64::from(state.short_term.hop_frames()) * SHORT_TERM_LISTEN_HOPS;
    }
    if state.short_term_listen == 0 {
        return;
    }
    state.short_term.process(view);
    state.short_term_listen = state.short_term_listen.saturating_sub(view.frames() as u64);
    if state.short_term_listen == 0 {
        state.short_term.reset();
        meters.store_short_term(index, None);
    } else {
        meters.store_short_term(index, state.short_term.lufs());
    }
}

/// Writes the track's samples into its tap while a reader asks for them (5 s after the
/// last read, like the short-term meter). An idle tap costs one relaxed load.
fn feed_tap(state: &mut TrackState, meters: &MeterBank, index: usize, view: &AudioView<'_>) {
    let Some(tap) = meters.tap(index) else {
        return;
    };
    if tap.take_request() {
        state.tap_listen = u64::from(state.short_term.hop_frames()) * SHORT_TERM_LISTEN_HOPS;
    }
    if state.tap_listen == 0 {
        return;
    }
    tap.push(view);
    state.tap_listen = state.tap_listen.saturating_sub(view.frames() as u64);
}

/// Feeds one block to the left and right RMS meters (a mono view feeds both, a view without
/// channels leaves them) and returns their levels.
fn feed_rms(meters: &mut [RmsMeter; 2], view: &AudioView<'_>) -> [f32; 2] {
    let [left, right] = meters;
    match view.num_channels() {
        0 => {}
        1 => {
            left.process(view.channel(0));
            right.process(view.channel(0));
        }
        _ => {
            left.process(view.channel(0));
            right.process(view.channel(1));
        }
    }
    [left.level(), right.level()]
}

/// Scales `main` by what one automated VCA's lane filled: per frame when it varies, by one
/// gain when it holds still (unity leaves it untouched).
fn apply_vca_lane(fill: Fill, values: &[f32], main: &mut AudioViewMut<'_>) {
    let clamp = |g: f32| {
        if g.is_nan() {
            1.0
        } else {
            g.clamp(0.0, MAX_VCA_GAIN)
        }
    };
    match fill {
        Fill::Empty => {}
        Fill::Constant(g) => {
            let g = clamp(g);
            if g.to_bits() != 1.0_f32.to_bits() {
                for channel in main.channels_mut() {
                    for s in channel {
                        *s *= g;
                    }
                }
            }
        }
        Fill::Varying => {
            for channel in main.channels_mut() {
                for (s, g) in channel.iter_mut().zip(values) {
                    *s *= clamp(*g);
                }
            }
        }
    }
}

/// Scales `main` by the smoothed VCA gain; a steady unity gain leaves it untouched.
fn apply_vca(gain: &mut LinearSmoother, main: &mut AudioViewMut<'_>) {
    let frames = main.frames();
    if gain.is_steady() {
        let g = gain.goal();
        if g.to_bits() == 1.0_f32.to_bits() {
            return;
        }
        for channel in main.channels_mut() {
            for s in channel {
                *s *= g;
            }
        }
        return;
    }
    // Every channel runs the same ramp: a copy per channel, then the smoother moves on.
    for channel in main.channels_mut() {
        let mut ramp = gain.clone();
        for s in channel {
            *s *= ramp.tick();
        }
    }
    gain.advance(frames);
}

/// The fallback of a failing effect slot without a dry path (legacy: a faulted plug-in's slot
/// is passed so the audio keeps playing). The first failed block is the click guard's fade to
/// silence and starts the path over, empty; from the next block on, the input captured in
/// front of the slot (delayed by its latency) fades in across a block, once the delay line is
/// full, and stays. The first block that works again crosses back from that input to the
/// plug-in's output. Real-time safe.
fn fall_back(path: &mut DryMix, failed: bool, was_faulted: bool, main: &mut AudioViewMut<'_>) {
    match (failed, was_faulted) {
        // Until the delay line is full the delayed input is still the silence it was reset
        // to: stay on the (silenced) slot output and keep feeding it, then fade across one
        // block once the input comes out from the block's first frame.
        (true, true) => path.mix(main, Some(if path.is_primed() { 0.0 } else { 1.0 })),
        (true, false) => {
            path.reset();
            path.restart_from(1.0);
        }
        (false, true) => path.mix(main, Some(1.0)),
        (false, false) => {}
    }
}

/// `true` when no sample of `view` is above [`IdleSkip::QUIET_PEAK`] (a sample that is not
/// a number is not quiet).
fn quiet_view(view: &AudioView<'_>) -> bool {
    (0..view.num_channels()).all(|ch| {
        view.channel(ch)
            .iter()
            .all(|s| s.abs() <= IdleSkip::QUIET_PEAK)
    })
}

/// The first block of a suspended insert: a fade from the insert's last output to the signal
/// that passes it by (silence behind an instrument), over [`INSERT_FADE_FRAMES`] frames.
fn fade_to_bypass(guard: &InsertGuard, main: &mut AudioViewMut<'_>) {
    let fade = main.frames().min(INSERT_FADE_FRAMES);
    if fade == 0 {
        return;
    }
    #[allow(clippy::cast_precision_loss, reason = "at most 96 frames")]
    let step = 1.0 / fade as f32;
    for (ch, samples) in main.channels_mut().enumerate() {
        let start = guard.last.get(ch.min(1)).copied().unwrap_or(0.0);
        for (i, s) in samples.iter_mut().take(fade).enumerate() {
            #[allow(clippy::cast_precision_loss, reason = "at most 96 frames")]
            let gain = (i + 1) as f32 * step;
            *s = *s * gain + start * (1.0 - gain);
        }
    }
}

/// Copies `events` into `out` (emptied first). Real-time safe.
fn copy_events(events: &[Event], out: &mut EventBuffer) {
    out.clear();
    for event in events {
        let _ = out.push(*event);
    }
}

/// Copies `events` into `out` (emptied first) with live events no longer marked: every event
/// gets port 0, as an insert that does not adapt MPE hears it. Real-time safe.
fn unmark_live(events: &[Event], out: &mut EventBuffer) {
    out.clear();
    for event in events {
        let _ = out.push(Event { port: 0, ..*event });
    }
}

/// Pushes one parameter event at timeline `position` unless the value did not change
/// (`force` sends anyway). A full buffer forgets the last value so it is sent again later.
fn emit_param(
    lane: &mut ParamLane,
    position: i64,
    segment_start: i64,
    tempo: &TempoMap,
    force: bool,
    out: &mut EventBuffer,
    dropped: &mut u64,
) {
    let Some(value) = lane.lane.value_at(tempo.samples_to_beats(position)) else {
        return;
    };
    // A stepped parameter gets its lane on the steps.
    let value = crate::automation::snap_to_steps(value, lane.steps);
    if !force
        && lane
            .last
            .is_some_and(|last| last.to_bits() == value.to_bits())
    {
        return;
    }
    let event = Event {
        frame: u32::try_from(position - segment_start).unwrap_or(0),
        port: 0,
        body: EventBody::Param {
            id: lane.param,
            value: f64::from(value),
        },
    };
    let sent = out.push(event).is_ok();
    if !sent {
        *dropped += 1;
    }
    lane.last = sent.then_some(value);
}

/// Appends parameter events for a rolling segment starting at timeline sample `start`: the
/// value at the segment start after a discontinuity (or when nothing was sent yet), then the
/// value at every position of the absolute timeline grid where it changed.
/// Lanes `skip` picks (modulated parameters, lanes inside a write pass) send nothing.
#[allow(
    clippy::too_many_arguments,
    reason = "one call site, all segment state"
)]
fn param_events(
    lanes: &mut [ParamLane],
    start: i64,
    discontinuity: bool,
    frames: usize,
    tempo: &TempoMap,
    skip: impl Fn(&ParamLane) -> bool,
    out: &mut EventBuffer,
    dropped: &mut u64,
) {
    let end = start.saturating_add(i64::try_from(frames).unwrap_or(i64::MAX));
    for lane in lanes {
        if skip(lane) {
            continue;
        }
        let mut grid = start.div_euclid(PARAM_EVENT_GRID) * PARAM_EVENT_GRID;
        if discontinuity || lane.last.is_none() {
            emit_param(lane, start, start, tempo, true, out, dropped);
            grid += PARAM_EVENT_GRID;
        } else if grid < start {
            grid += PARAM_EVENT_GRID;
        }
        while grid < end {
            emit_param(lane, grid, start, tempo, false, out, dropped);
            grid += PARAM_EVENT_GRID;
        }
    }
}

fn signal<'a>(fill: Option<Fill>, fallback: f32, values: &'a [f32]) -> ControlSignal<'a> {
    match fill {
        None | Some(Fill::Empty) => ControlSignal::Constant(fallback),
        Some(Fill::Constant(v)) => ControlSignal::Constant(v),
        Some(Fill::Varying) => ControlSignal::PerFrame(values),
    }
}

/// The value a filled lane holds at the start of the segment.
fn lane_base(fill: Option<Fill>, fallback: f32, values: &[f32]) -> f32 {
    match fill {
        None | Some(Fill::Empty) => fallback,
        Some(Fill::Constant(v)) => v,
        Some(Fill::Varying) => values.first().copied().unwrap_or(fallback),
    }
}

/// Applies `shape` to what a lane filled (or to `fallback` where it filled nothing).
fn reshape(
    fill: Option<Fill>,
    fallback: f32,
    values: &mut [f32],
    shape: impl Fn(f32) -> f32,
) -> Fill {
    match fill {
        None | Some(Fill::Empty) => Fill::Constant(shape(fallback)),
        Some(Fill::Constant(v)) => Fill::Constant(shape(v)),
        Some(Fill::Varying) => {
            for value in values {
                *value = shape(*value);
            }
            Fill::Varying
        }
    }
}

/// Whether a track is heard, and how much of it ([`TrackNode::hearing`]).
pub(crate) struct Hearing {
    /// Mute and solo let the track through.
    pub(crate) audible: bool,
    /// Another track's solo dims it.
    pub(crate) dimmed: bool,
    /// The gain mute, solo and dim leave of the track.
    pub(crate) gain: f32,
}

impl TrackNode {
    /// Whether mute and solo let the track be heard; `any_solo`: a track is soloed. Real-time
    /// safe.
    pub(crate) fn hearing(&self, any_solo: bool) -> Hearing {
        // Another track's solo keeps this source track out; with dim-solo it plays on, lower.
        let soloed_out = !self.ignore_solo
            && any_solo
            && self.kind.is_source()
            && !(self.solo || self.solo_safe);
        let dimmed = soloed_out && self.solo_dim > 0.0;
        let audible = if self.deactivated {
            // A deactivated track's stand-in: nothing reaches its fader.
            false
        } else if self.ignore_solo {
            // Stem and freeze renders replace solo; the frozen track ignores its mute.
            self.forced || !self.mute
        } else {
            !self.mute && (!soloed_out || dimmed)
        };
        let gain = match (audible, dimmed) {
            (false, _) => 0.0,
            (true, true) => self.solo_dim,
            (true, false) => 1.0,
        };
        Hearing {
            audible,
            dimmed,
            gain,
        }
    }
}

impl TrackUnit {
    /// Processes one transport segment of this track inside its graph node: `ctx.main` holds the
    /// summed audio routes on entry and the post-fader signal on return, `ctx.aux_inputs[0]` is
    /// the sidechain (the ones behind it are keys of single inserts), `ctx.aux_outputs[0]`
    /// receives the pre-fader signal. Real-time safe.
    ///
    /// The graph delays this node's inputs by `offset_in` frames (plug-in delay compensation),
    /// so everything the track generates or automates is read that much earlier on the
    /// timeline, and what follows an insert is read earlier again by the insert's latency.
    pub(crate) fn process(&mut self, ctx: &mut ProcessContext<'_, '_>, shared: &PlanShared) {
        let Self { node: track, state } = self;
        let frames = ctx.main.frames().min(ctx.frames as usize);
        if frames == 0 {
            return;
        }
        let frames_u32 = u32::try_from(frames).unwrap_or(u32::MAX);
        let segment = shared.segment();
        let tempo = &shared.tempo;
        let rolling = segment.rolling;
        // Parameter events the buffers had no room for.
        let mut dropped = 0u64;
        // Clip chains play their slots' automation while rolling.
        let chain_automation = |position: i64| {
            rolling.then_some(ChainAutomation {
                position,
                discontinuity: segment.discontinuity,
                tempo,
            })
        };
        // The arrangement's clips play while rolling in Song mode.
        let arrangement = rolling && shared.song();
        let start = segment.start.saturating_sub(track.offset_in);
        let end = start.saturating_add(i64::try_from(frames).unwrap_or(i64::MAX));
        let Hearing {
            audible, dimmed, ..
        } = track.hearing(shared.any_solo());
        // A track another track keys from plays while it is not heard: the key is taken
        // before mute and solo, and the track is silenced after that point.
        let plays = audible || !track.key_out.is_empty();
        let mut main = ctx.main.slice_mut(0..frames);
        if !plays {
            main.clear();
        }
        // The monitored device input joins what the routes brought.
        if state.monitor_frames > 0 {
            let n = state.monitor_frames.min(frames);
            state.monitor_frames = 0;
            if plays {
                for ch in 0..main.num_channels().min(state.monitor.num_channels()) {
                    if let (Some(dst), Some(src)) = (
                        main.channel_mut(ch).get_mut(..n),
                        state.monitor.channel(ch).get(..n),
                    ) {
                        for (d, s) in dst.iter_mut().zip(src) {
                            *d += *s;
                        }
                    }
                }
            }
        }

        // An instrument whose auxiliary outputs are tapped plays even when its own track is
        // not heard (the taps leave it before the track's mute and solo).
        let generating = plays || track.aux_out.is_some();
        let aux_count = track.aux_out.as_mut().map_or(0, |aux| aux.begin(frames));

        // Audio clips.
        let mut underruns = 0u64;
        if arrangement && plays {
            for clip in &mut track.clips {
                if clip.playback.start >= end {
                    break;
                }
                // A clip with a chain is not over until its tail is.
                let chain_tail = match clip.chain {
                    Some(_) if !clip.playback.muted => track.midi_chain_tail,
                    _ => 0,
                };
                if clip.playback.end().saturating_add(chain_tail) <= start {
                    continue;
                }
                // Under a tempo map a stretched clip that follows the tempo reads by musical
                // position: the tempo where the segment
                // meets the clip sets its read ratio for the whole segment (segments are not
                // split at tempo changes; legacy holds the ratio for the block), the shift keeps
                // it on its beat.
                if let Some(start_beats) = clip.tempo_follow
                    && tempo.has_tempo_changes()
                {
                    let at = start.max(clip.playback.start);
                    let beats = tempo.samples_to_beats(at);
                    let bpm = tempo.bpm_at_beats(beats);
                    #[allow(
                        clippy::cast_possible_truncation,
                        reason = "clip offsets in frames stay far below 2^63"
                    )]
                    let musical = ((beats - start_beats) * tempo.sample_rate() * 60.0
                        / bpm.max(1.0))
                    .round() as i64;
                    clip.reader.follow_tempo(
                        bpm,
                        musical.saturating_sub(at.saturating_sub(clip.playback.start)),
                    );
                }
                let shaped =
                    clip.modulation.is_some() || clip.envelopes.is_some() || clip.pitch.is_some();
                let modulation = shaped.then_some(ClipShaping {
                    modulation: clip.modulation.as_ref(),
                    envelopes: clip.envelopes.as_ref(),
                    pitch: clip.pitch.as_ref(),
                    state: &mut clip.mod_state,
                });
                let status = match clip.chain.as_mut() {
                    Some(chain) => render_through_chain(
                        chain,
                        &mut state.renderer,
                        &clip.playback,
                        &mut *clip.reader,
                        start,
                        chain_tail,
                        modulation,
                        &mut main,
                        segment.locate,
                        chain_automation(start),
                        ctx.transport,
                        &mut state.events_out,
                        &shared.meters,
                        &mut dropped,
                    ),
                    None => state.renderer.render_modulated(
                        &clip.playback,
                        &mut *clip.reader,
                        start,
                        &mut main,
                        modulation,
                    ),
                };
                if status.underrun {
                    underruns += 1;
                }
            }
        }

        // Streamed clips are told where they will be read next, so that the disk thread has
        // their audio when they start: while rolling, the clips that begin within the
        // look-ahead (and, on a track that is not heard, the ones playing: nothing renders
        // them); while the transport stands still, the clips at and shortly behind the
        // playhead (after a locate, a new plan, before the first Play). Clips that render
        // hint themselves.
        {
            #[allow(clippy::cast_possible_truncation, reason = "half a second of frames")]
            let ahead = (tempo.sample_rate() * CLIP_LOOKAHEAD_SECONDS) as i64;
            let from = if arrangement { end } else { start };
            let horizon = end.saturating_add(ahead);
            let rendered = arrangement && plays;
            for clip in &mut track.clips {
                if clip.playback.start >= horizon {
                    break;
                }
                if clip.playback.end() <= from || (rendered && clip.playback.start < end) {
                    continue;
                }
                let at = clip.playback.start.max(from);
                let info = clip.reader.info();
                let window =
                    source_window_warped(&clip.playback, clip.pitch.as_ref(), &info, at, 1);
                if let Some((first, len)) = window {
                    let (position, rate) = if clip.playback.reversed {
                        (
                            first.saturating_add(i64::try_from(len).unwrap_or(0)),
                            -clip.playback.ratio,
                        )
                    } else {
                        (first, clip.playback.ratio)
                    };
                    clip.reader.hint(position, rate, false);
                }
            }
        }

        // Pattern clips: sampler/synth lanes add audio, plug-in lanes produce MIDI.
        state.pattern_events.clear();
        if let (Some(player), Some(set)) = (state.pattern.as_deref_mut(), state.patterns.as_deref())
        {
            player.set_scrubbing(shared.scrubbing());
            let located = core::mem::take(&mut state.patterns_located);
            if segment.locate && !located {
                track.locate_patterns();
            }
            let song = shared.song();
            let run = PatternRun {
                set,
                clips: &track.pattern_clips,
                position: (track.plays_pattern && !song).then(|| shared.pattern()),
                start,
                offset_in: track.offset_in,
                frames,
                discontinuity: segment.discontinuity,
                plays: rolling && generating,
                song,
                tempo,
                transport: ctx.transport,
            };
            let mut inserts = PatternInserts {
                chains: &mut track.pattern_chains,
                consoles: &mut track.pattern_consoles,
                events_out: &mut state.events_out,
                meters: &shared.meters,
                tempo,
                chunk: None,
                timeline: Timeline::default(),
                patterns: !linked_patterns(&state.parts),
                outside: None,
            };
            run.render(
                player,
                &mut main,
                &mut state.pattern_events,
                &mut track.lane_hosts,
                &mut inserts,
            );
            // The patterns that rendered in front of the track: their MIDI, now due here, and
            // their meters.
            let mut peaks = player.take_mixer_peaks();
            let mut energy = player.take_mixer_energy();
            for part in &mut state.parts {
                part.take_events(frames_u32, &mut state.pattern_events);
                for (sum, own) in peaks.iter_mut().zip(part.player.take_mixer_peaks()) {
                    *sum = [sum[0].max(own[0]), sum[1].max(own[1])];
                }
                for (sum, own) in energy.iter_mut().zip(part.player.take_mixer_energy()) {
                    *sum = [sum[0] + own[0], sum[1] + own[1]];
                }
            }
            // The pattern mixer meters: the block peaks behind a release that depends on the
            // time covered, not on the block size (legacy: x0.86 per block).
            let release = release_per_sample(tempo.sample_rate(), DEFAULT_PEAK_RELEASE_SECONDS)
                .powi(i32::try_from(frames).unwrap_or(i32::MAX));
            shared.meters.publish_pattern_mixer(&peaks, release);
            shared.meters.add_pattern_mixer_energy(&energy);
        }

        // MIDI clips (and pattern plug-in lanes) → events for the first insert.
        state.events.clear();
        state.player.set_scrubbing(shared.scrubbing());
        match (&track.midi, arrangement && generating) {
            // The MIDI offset: later reads an earlier place (a changed offset is a
            // jump the player sees and chases).
            (Some(midi), true) => state.player.render(
                midi,
                start.saturating_sub(track.midi_offset),
                frames_u32,
                0,
                segment.discontinuity,
                &mut state.events,
            ),
            _ => {
                if state.player.active_notes() > 0 {
                    state.player.stop(0, &mut state.events);
                }
            }
        }
        if !state.pattern_events.as_slice().is_empty() {
            for event in state.pattern_events.as_slice() {
                let _ = state.events.push(*event);
            }
            state.events.sort_by_frame();
        }

        // Live input joins behind the clip and pattern notes of its frame.
        if !state.live.as_slice().is_empty() {
            // With MPE adaptation live events are marked: a player's wheel is never rescaled.
            let port = if state.marks_live { LIVE_EVENT_PORT } else { 0 };
            for event in state.live.as_slice() {
                let _ = state.events.push(Event { port, ..*event });
            }
            state.events.sort_by_frame();
        }

        // The MIDI FX chain rewrites what goes to the instrument.
        if let Some(fx) = track
            .midi_fx
            .as_mut()
            .and_then(|fx| fx.processor.as_deref_mut())
        {
            if segment.locate {
                // Notes the chain holds do not follow a locate: an all-notes-off in front of
                // the block's events (behind them it would end the notes that start here).
                state.insert_events.clear();
                let _ = state.insert_events.push(Event::new(
                    0,
                    EventBody::ControlChange {
                        channel: 0,
                        controller: hyperion_midi::cc::ALL_NOTES_OFF,
                        value: 0,
                    },
                ));
                for event in state.events.as_slice() {
                    let _ = state.insert_events.push(*event);
                }
                core::mem::swap(&mut state.events, &mut state.insert_events);
            }
            fx.process(
                &mut state.events,
                frames,
                hyperion_midi::midifx::Position::from(ctx.transport),
            );
        }

        // Cross-track MIDI (`TrackDesc::midi_target`): what other tracks send joins this
        // track's stream behind its own MIDI FX chain, behind its own events of the same frame.
        if !track.midi_from.is_empty() && !ctx.events_in.is_empty() {
            for event in ctx.events_in {
                let _ = state.events.push(*event);
            }
            state.events.sort_by_frame();
        }
        // A track that sends its MIDI to another track plays none of it itself: every channel
        // message goes out on the route's channel; the rest (parameters, SysEx) is dropped.
        if let Some(channel) = track.midi_send {
            for event in state.events.as_slice() {
                if let Some(body) = on_channel(event.body, channel) {
                    let _ = ctx.events_out.push(Event { body, ..*event });
                }
            }
            state.events.clear();
        }

        // All notes off: in front of this segment's events, a note-off for every held note,
        // then the controllers on every channel (always room for them).
        if core::mem::take(&mut state.notes_off) {
            state.insert_events.clear();
            state.held.all_notes_off(&mut state.insert_events);
            for event in state.events.as_slice() {
                let _ = state.insert_events.push(*event);
            }
            state.events.clear();
            for event in state.insert_events.as_slice() {
                let _ = state.events.push(*event);
            }
        }
        state.held.hear(state.events.as_slice());

        // The notes of the segment gate the note envelopes that listen to this track.
        if let Some(modulation) = state.modulation.as_mut() {
            modulation.hear(state.events.as_slice());
        }

        // Remote control: controllers in the stream move parameters of the inserts.
        if let Some(remote) = state.remote.as_mut() {
            remote.listen(state.events.as_slice());
            remote.advance(frames);
        }

        // Every insert hears the track's MIDI: the ones
        // behind the first keep a copy of it, each filtered by its own input channel there.
        if track.inserts.len() > 1 {
            state.chain_events.clear();
            for event in state.events.as_slice() {
                let _ = state.chain_events.push(*event);
            }
        }

        // What the stream announces is read from all of it; the first insert then hears its
        // MIDI input channel only.
        if let Some(mpe) = state.mpe.as_mut() {
            mpe.chain.track(state.events.as_slice());
        }
        if let Some(filter) = state.midi_filter.as_mut()
            && filter.apply(state.events.as_slice(), &mut state.insert_events)
        {
            core::mem::swap(&mut state.events, &mut state.insert_events);
        }

        // MPE adaptation for an instrument that does not follow the bend range messages.
        if let Some(mpe) = state.mpe.as_mut() {
            mpe.adapt(state.events.as_slice(), &mut state.insert_events);
            core::mem::swap(&mut state.events, &mut state.insert_events);
        } else if state.marks_live {
            // Only a later insert adapts: the first one gets the live events unmarked.
            unmark_live(state.events.as_slice(), &mut state.insert_events);
            core::mem::swap(&mut state.events, &mut state.insert_events);
        }

        // The instrument's host pitch: the notes going in are transposed.
        if let Some(host) = state.instrument_host.as_mut() {
            if segment.locate {
                // The instrument is reset below; nothing is held any more.
                host.reset();
            }
            // Automated volume and pitch: the lane value at the start of the segment; a track
            // whose mode writes steps the lanes' write passes with the host setting.
            if rolling && (track.host_volume_lane.is_some() || track.host_pitch_lane.is_some()) {
                let beats = tempo.samples_to_beats(start);
                let mut settings = host.settings();
                if let Some(write) = state.lane_write.as_mut() {
                    write.step_host(
                        track.id,
                        track.host_volume_lane.as_mut(),
                        track.host_pitch_lane.as_mut(),
                        beats,
                        tempo.bpm_at_sample(start),
                        frames_u32,
                        &mut settings,
                    );
                } else {
                    if let Some(value) = track
                        .host_volume_lane
                        .as_ref()
                        .and_then(|lane| lane.value_at(beats))
                    {
                        settings.volume_db = super::volume_from_lane(value);
                    }
                    if let Some(value) = track
                        .host_pitch_lane
                        .as_ref()
                        .and_then(|lane| lane.value_at(beats))
                    {
                        settings.pitch = super::pitch_from_lane(value);
                    }
                }
                host.set(settings);
            }
            if host.transpose(state.events.as_slice(), &mut state.insert_events) {
                core::mem::swap(&mut state.events, &mut state.insert_events);
            }
        }

        // The instrument's scale, on the keys it hears.
        if let Some(tuning) = state.tuning.as_deref_mut() {
            if segment.locate {
                tuning.reset();
            }
            tuning.apply(&mut state.events, &mut state.insert_events);
        }

        // Insert chain. `position` is the timeline sample of the audio entering the insert.
        let mut position = start;
        // Modulated insert parameters start the segment from their base.
        if let Some(modulation) = state.modulation.as_mut() {
            modulation.begin_parameters();
            // Modulated console numbers for this segment; the base stays stored.
            if let Some(console) = track.console.as_mut() {
                let base = *console.base();
                let mut effective = base;
                if modulation.console(&base, &mut effective) {
                    console.modulate(&effective, frames);
                }
            }
        }
        if segment.locate {
            // Effect tails of the old position do not follow a locate.
            for chain in &mut track.midi_chains {
                for slot in &mut chain.chain.slots {
                    if let Some(processor) = slot.processor.as_mut() {
                        processor.reset();
                    }
                }
            }
        }
        // The console's input stage: in front of the chain, or on an instrument track behind
        // the instrument and its clip chains (the channel's input is the instrument's sound).
        if segment.locate
            && let Some(console) = track.console.as_mut()
        {
            console.reset();
        }
        let mut console_due = track.console.is_some()
            && track.kind == crate::session::TrackKind::Instrument
            && !track.inserts.is_empty();
        if !console_due && let Some(console) = track.console.as_mut() {
            console.input(&mut main);
        }
        // The chain's input gain and its dry copy for the chain mix.
        if let Some(levels) = track.chain_levels.as_mut() {
            levels.before(&mut main, segment.locate);
        }
        // A source track without console stages reads its input meter where the console's
        // input stage would sit: here, or behind an instrument.
        let bare_input = track.console.is_none() && track.kind.is_source();
        let mut bare_input_due = bare_input
            && track.kind == crate::session::TrackKind::Instrument
            && !track.inserts.is_empty();
        if bare_input && !bare_input_due {
            shared
                .meters
                .add_console_input(track.index, InputLevel::measure(&main));
        }
        // The insert whose MIDI output plays another track (`TrackDesc::midi_port`) went on
        // playing in this segment.
        let mut port_plays = false;
        // MIDI clip chains sit behind the instrument (the first insert).
        let mut midi_chains_due = arrangement && plays && !track.midi_chains.is_empty();
        for (i, slot) in track.inserts.iter_mut().enumerate() {
            if i > 0 && midi_chains_due {
                midi_chains_due = false;
                dropped += run_midi_chains(
                    &mut track.midi_chains,
                    track.midi_chain_tail,
                    position,
                    &mut main,
                    chain_automation(position),
                    ctx.transport,
                    &mut state.events_out,
                    &shared.meters,
                );
            }
            if i > 0 && console_due {
                console_due = false;
                if let Some(console) = track.console.as_mut() {
                    console.input(&mut main);
                }
            }
            if i > 0 && bare_input_due {
                bare_input_due = false;
                shared
                    .meters
                    .add_console_input(track.index, InputLevel::measure(&main));
            }
            if slot.suspended {
                if core::mem::take(&mut slot.suspend_fade) {
                    fade_to_bypass(&slot.guard, &mut main);
                    // The dry path stops with the insert: nothing old comes back later.
                    if let Some(dry) = slot.dry.as_mut() {
                        dry.reset();
                    }
                }
                continue;
            }
            if slot.bypass {
                continue;
            }
            let Some(processor) = slot.processor.as_mut() else {
                continue;
            };
            if segment.locate || slot.reset {
                if slot.sends_port {
                    release_port(&mut state.port_held, ctx.events_out);
                }
                // Hanging notes and tails of the old position do not follow a locate; a
                // requested reset clears them the same way.
                processor.reset();
                if let Some(dry) = slot.dry.as_mut() {
                    dry.reset();
                }
                if let Some(fallback) = slot.fallback.as_mut() {
                    fallback.reset();
                }
            }
            if core::mem::take(&mut slot.reset) {
                // What the insert played before is gone: this block fades in.
                slot.guard.failed = true;
            }
            let instrument = (i == 0 && track.kind == crate::session::TrackKind::Instrument)
                || slot.instrument.is_some();
            // Automated slot mix and switch: the lane values where this segment starts, for
            // the audio that leaves the slot (the insert's latency behind what enters it); a
            // track whose mode writes steps the lanes' write passes there.
            let mut switched_on = true;
            if let Some(auto) = slot.auto.as_mut() {
                if rolling {
                    let leaving = position.saturating_sub(i64::from(slot.latency));
                    let segment = super::slot_auto::SlotSegment {
                        entering: tempo.samples_to_beats(position),
                        leaving: tempo.samples_to_beats(leaving),
                        bpm: tempo.bpm_at_sample(leaving),
                        frames: frames_u32,
                    };
                    let mix = auto.step(state.lane_write.as_mut(), track.id, segment, slot.mix);
                    if let Some(mix) = mix {
                        slot.mix = mix;
                    }
                }
                // Switched off and faded out: the signal passes the insert, late by the
                // insert's latency, and the processor rests.
                if !auto.runs()
                    && let Some(dry) = slot.dry.as_mut()
                    && dry.is_dry()
                {
                    dry.capture(&main);
                    dry.mix(&mut main, Some(0.0));
                    auto.rest();
                    position = position.saturating_sub(i64::from(slot.latency));
                    continue;
                }
                let (rested, wet) = auto.run(frames_u32, slot.latency);
                if rested {
                    // Back on: what the insert held when it was switched off is not played.
                    processor.reset();
                }
                switched_on = wet;
            }
            let automated = rolling && !slot.param_lanes.is_empty();
            let remote = state.remote.as_mut().filter(|remote| remote.pending(i));
            // Parameters the engine keeps a value of: a modulated one's lane and
            // controller move its base and the insert gets base + modulation; a written lane
            // takes the parameter's value.
            let mut shadows = state.modulation.as_mut();
            let modulated = shadows.as_ref().is_some_and(|m| m.drives(i));
            let controlled = automated || remote.is_some() || modulated;
            // The MIDI this insert hears: the first one the prepared stream (its channel, MPE
            // adaptation, host pitch), a later one the track's stream through its own channel
            // (a later instrument then through its own MPE adaptation and host pitch).
            let heard: &[Event] = if i == 0 {
                state.events.as_slice()
            } else {
                let filtered = slot.midi_filter.as_mut().is_some_and(|filter| {
                    filter.apply(state.chain_events.as_slice(), &mut state.slot_events)
                });
                if let Some(later) = slot.instrument.as_deref_mut() {
                    if !filtered {
                        copy_events(state.chain_events.as_slice(), &mut state.slot_events);
                    }
                    if let Some(mpe) = later.mpe.as_mut() {
                        // What the stream announces is read from all of it.
                        mpe.chain.track(state.chain_events.as_slice());
                        mpe.adapt(state.slot_events.as_slice(), &mut state.slot_scratch);
                        core::mem::swap(&mut state.slot_events, &mut state.slot_scratch);
                    } else if state.marks_live {
                        unmark_live(state.slot_events.as_slice(), &mut state.slot_scratch);
                        core::mem::swap(&mut state.slot_events, &mut state.slot_scratch);
                    }
                    if segment.locate
                        && let Some(host) = later.host.as_mut()
                    {
                        // The instrument is reset below; nothing is held any more.
                        host.reset();
                    }
                    if rolling {
                        // Automated volume and pitch: the lane value at the segment start; a
                        // track whose mode writes steps the lanes' passes with the host setting.
                        let beats = tempo.samples_to_beats(start);
                        match state.lane_write.as_mut() {
                            Some(write) if later.writes_at.is_some() => write.step_slot_host(
                                track.id,
                                later,
                                beats,
                                tempo.bpm_at_sample(start),
                                frames_u32,
                            ),
                            _ => later.follow_lanes(beats),
                        }
                    }
                    if let Some(host) = later.host.as_mut()
                        && host.transpose(state.slot_events.as_slice(), &mut state.slot_scratch)
                    {
                        core::mem::swap(&mut state.slot_events, &mut state.slot_scratch);
                    }
                    if let Some(tuning) = later.tuning.as_deref_mut() {
                        if segment.locate {
                            tuning.reset();
                        }
                        tuning.apply(&mut state.slot_events, &mut state.slot_scratch);
                    }
                    state.slot_events.as_slice()
                } else if state.marks_live {
                    // Another insert adapts MPE: this one gets the live events unmarked.
                    let source = if filtered {
                        &state.slot_events
                    } else {
                        &state.chain_events
                    };
                    unmark_live(source.as_slice(), &mut state.slot_scratch);
                    core::mem::swap(&mut state.slot_events, &mut state.slot_scratch);
                    state.slot_events.as_slice()
                } else if filtered {
                    state.slot_events.as_slice()
                } else {
                    state.chain_events.as_slice()
                }
            };
            let heard: &[Event] = match slot.tuning.as_deref_mut() {
                Some(tuning) => tuning.hear(heard, segment.locate),
                None => heard,
            };
            if controlled {
                state.insert_events.clear();
                for event in heard {
                    let _ = state.insert_events.push(*event);
                }
                if automated {
                    if let Some(params) = shadows.as_deref_mut() {
                        let beat = tempo.samples_to_beats(position);
                        let bpm = tempo.bpm_at_sample(position);
                        for lane in &mut slot.param_lanes {
                            // A lane the track may write steps its writer with the parameter's
                            // value; a lane that is read gives its value at the segment start.
                            let value = match (
                                lane.key,
                                state.lane_write.as_mut(),
                                params.live(i, lane.param),
                            ) {
                                (Some(key), Some(write), Some(live)) => write.step_parameter(
                                    track.id, key, lane, beat, bpm, frames_u32, live,
                                ),
                                _ => lane.lane.value_at(beat),
                            };
                            if let Some(value) = value {
                                params.set_live(i, lane.param, value);
                            }
                        }
                    }
                    // A lane inside a write pass plays nothing; a modulated one plays through
                    // the modulation.
                    param_events(
                        &mut slot.param_lanes,
                        position,
                        segment.discontinuity,
                        frames,
                        tempo,
                        |lane| {
                            lane.writer.is_writing()
                                || shadows
                                    .as_ref()
                                    .is_some_and(|m| m.drives_param(i, lane.param))
                        },
                        &mut state.insert_events,
                        &mut dropped,
                    );
                }
                // Behind the automation of the same frame: the controller wins there.
                if let Some(remote) = remote {
                    remote.emit(i, &mut state.insert_events, &mut dropped);
                }
                if modulated && let Some(params) = shadows {
                    params.slot_events(i, &mut state.insert_events, &mut dropped);
                }
                state.insert_events.sort_by_frame();
            }
            let events: &[Event] = if controlled {
                state.insert_events.as_slice()
            } else {
                heard
            };
            state.events_out.clear();
            let aux: &[AudioView<'_>] = if slot.aux_inputs > 0 {
                ctx.aux_inputs
                    .get(slot.key_bus..=slot.key_bus)
                    .unwrap_or(&[])
            } else {
                &[]
            };
            // Latent inserts in front of the slot hold the main signal back; the key waits as
            // long, so both meet the slot at the same sample.
            let delayed: [AudioView<'_>; 1];
            let aux: &[AudioView<'_>] = match (aux.first(), slot.key_delay.as_mut()) {
                (Some(key), Some(delay)) => {
                    delayed = [delay.delay(key)];
                    &delayed
                }
                _ => aux,
            };
            // The key level the editor shows (one atomic raise per block).
            if let Some(key) = aux.first() {
                let peak = (0..key.num_channels())
                    .flat_map(|ch| key.channel(ch).iter())
                    .fold(0.0f32, |acc, s| acc.max(s.abs()));
                shared.meters.raise_insert_key_peak(slot.status, peak);
            }
            // A track insert hears one auxiliary input, its key bus (one view above), so
            // replacing the slice with the folded key drops no other view.
            debug_assert!(aux.len() <= 1, "a track insert hears only its key bus");
            let folded: [AudioView<'_>; 1];
            let aux: &[AudioView<'_>] = match (aux.first(), slot.key_fold.as_mut()) {
                (Some(key), Some(fold)) if key.num_channels() > 1 => {
                    folded = [fold_key(fold, key)];
                    &folded
                }
                _ => aux,
            };
            // Smart idle: an effect whose input stayed quiet
            // long enough is not called; the signal passes it as it is. A slot that rang on
            // behind quiet input waits for its own output to settle too ([`IdleSkip`]).
            let mut counting = false;
            // Edits queued for a hosted plug-in reach it only in a block it processes: a
            // slot left out runs this one block for them (one atomic load to ask).
            let pending = slot.idle.skips() && processor.has_pending_input();
            if slot.idle.skips() {
                let quiet =
                    events.is_empty() && quiet_view(&main.as_view()) && aux.iter().all(quiet_view);
                slot.ring.input(quiet, frames_u32);
                if quiet {
                    slot.quiet_blocks = (slot.quiet_blocks + 1).min(IdleSkip::MAX_QUIET_BLOCKS);
                    // A plug-in may lengthen its tail after the plan was built (a longer delay
                    // or decay; CLAP `tail.changed`, a VST3 restart): read it again while the
                    // tail is counted (hosted processors answer with one atomic load).
                    if !slot.asleep {
                        slot.tail = processor.tail();
                    }
                } else {
                    slot.quiet_blocks = 0;
                    slot.asleep = false;
                }
                if !slot.asleep
                    && slot
                        .idle
                        .leaves_out(slot.quiet_blocks, slot.tail, frames_u32)
                    && slot.idle.output_rests(slot.ring, tempo.sample_rate())
                {
                    // Out of a slot that rang: from its last output to the passing signal.
                    if slot.ring.rang {
                        fade_to_bypass(&slot.guard, &mut main);
                    }
                    slot.asleep = true;
                }
                if slot.asleep && !pending {
                    position = position.saturating_sub(i64::from(slot.latency));
                    continue;
                }
                counting = quiet && slot.idle.smart_idle;
            }
            // The instrument's auxiliary output buses (the first insert of a tapped track).
            let mut aux_views;
            let aux_outputs: &mut [AudioViewMut<'_>] = match track.aux_out.as_mut() {
                Some(aux_out) if i == 0 => {
                    aux_views = bus_views(&mut aux_out.scratch);
                    aux_views.get_mut(..aux_count).unwrap_or_default()
                }
                _ => &mut [],
            };
            // Back from a suspension (`InsertSuspend`): an effect keeps the start of what
            // enters it (on the stack) to cross-fade from the signal that passed it by into its
            // output; an instrument replaces its input and fades in from silence (click guard).
            let resume = core::mem::take(&mut slot.suspend_fade) && !instrument;
            let mut entered = [[0.0f32; INSERT_FADE_FRAMES]; RESUME_CHANNELS];
            if resume {
                slot.guard.failed = false;
                keep_entering(&main, &mut entered);
            }
            // Host levels around the plug-in: input trim in front, matched gain and output
            // trim behind; an instrument's host volume comes last.
            // Slot mix: the dry copy is what enters the slot, in front of the host trim.
            if let Some(dry) = slot.dry.as_mut() {
                dry.capture(&main);
            }
            if slot.guard.faulted
                && let Some(fallback) = slot.fallback.as_mut()
            {
                fallback.capture(&main);
            }
            if let Some(levels) = slot.levels.as_mut() {
                levels.before(&mut main, instrument);
            }
            let mut inner = ProcessContext {
                frames: frames_u32,
                main: main.reborrow(),
                aux_inputs: aux,
                aux_outputs,
                events_in: events,
                events_out: &mut state.events_out,
                sysex_in: &[],
                transport: ctx.transport,
            };
            let began = std::time::Instant::now();
            let failed = processor.process(&mut inner) == ProcessStatus::Error;
            shared.meters.note_insert_time(
                slot.status,
                began.elapsed(),
                frames_u32,
                ctx.transport.sample_rate,
            );
            if failed {
                shared.meters.insert_failed(slot.status);
            }
            // An instrument that keeps failing stays silent; an effect falls back to its input.
            let was_faulted = slot.guard.faulted;
            let keeps_failing = failed && was_faulted && !instrument;
            guard_insert(&mut slot.guard, failed, &mut main);
            // A MIDI effect in front of the inserts behind it (legacy: the slot processes the
            // chain's MIDI buffer in place): what it sent is what they hear. Its parameter
            // output stays with the host.
            if slot.passes_midi && !failed {
                state.chain_events.clear();
                for event in state.events_out.as_slice() {
                    if !matches!(
                        event.body,
                        EventBody::Param { .. } | EventBody::SysEx { .. }
                    ) {
                        let _ = state.chain_events.push(*event);
                    }
                }
            }
            // Its MIDI output port: another track hears the same events, on the channels the
            // plug-in chose. Its note ids mean nothing to the other track's instrument.
            if slot.sends_port && !failed && switched_on {
                port_plays = true;
                for event in state.events_out.as_slice() {
                    if let Some(event) = port_event(*event)
                        && ctx.events_out.push(event).is_ok()
                    {
                        state.port_held.hear(&[event]);
                    }
                }
            }
            if let Some(levels) = slot.levels.as_mut() {
                levels.after(&mut main);
                shared
                    .meters
                    .store_insert_match(slot.status, levels.matched_db());
            }
            // Wet/dry blend with the dry copy delayed by the insert's latency. In a failed block
            // the click guard's fade is blended at the slot's mix.
            if let Some(dry) = slot.dry.as_mut() {
                // A slot its lane switched off fades to the dry signal; an instrument has no
                // mix of its own.
                let mix = match (switched_on, instrument) {
                    (false, _) => 0.0,
                    (true, true) => 1.0,
                    (true, false) => slot.mix,
                };
                dry.mix(&mut main, Some(fault_mix(keeps_failing, mix)));
            } else if let Some(fallback) = slot.fallback.as_mut() {
                fall_back(fallback, failed, was_faulted, &mut main);
            }
            if resume {
                resume_from(&entered, &mut main);
            }
            // The slot's own output while its input is quiet: one peak scan per block, only
            // while the quiet blocks are counted.
            if counting {
                let out = main.as_view();
                let settled = (0..out.num_channels()).all(|ch| {
                    out.channel(ch)
                        .iter()
                        .all(|s| s.abs() <= IdleSkip::QUIET_OUTPUT_PEAK)
                });
                slot.ring.output(settled, frames_u32);
            }
            let host = if i == 0 {
                state.instrument_host.as_mut().filter(|_| instrument)
            } else {
                slot.instrument.as_deref_mut().and_then(|i| i.host.as_mut())
            };
            if let Some(host) = host {
                host.apply_volume(&mut main);
            }
            position = position.saturating_sub(i64::from(slot.latency));
        }
        // An insert that no longer sends (suspended, switched off, failed) lets go of what it
        // held on the other track.
        if !port_plays {
            release_port(&mut state.port_held, ctx.events_out);
        }
        if midi_chains_due {
            dropped += run_midi_chains(
                &mut track.midi_chains,
                track.midi_chain_tail,
                position,
                &mut main,
                chain_automation(position),
                ctx.transport,
                &mut state.events_out,
                &shared.meters,
            );
        }
        if console_due && let Some(console) = track.console.as_mut() {
            console.input(&mut main);
        }
        if bare_input_due {
            shared
                .meters
                .add_console_input(track.index, InputLevel::measure(&main));
        }

        // The chain's output gain and mix.
        if let Some(levels) = track.chain_levels.as_mut() {
            levels.after(&mut main);
        }
        // Track pitch bend and vibrato (legacy slot -2 lanes) on the chain's output, read
        // where that audio sits while the transport rolls; neutral otherwise.
        if let Some(pitch) = state.track_pitch.as_mut() {
            let values = match track.pitch_lanes.as_deref() {
                Some(lanes) if rolling => lanes.values_at(tempo.samples_to_beats(position)),
                _ => crate::track_pitch::NEUTRAL,
            };
            pitch.set_targets(values);
            pitch.process(&mut main);
        }
        // The console's EQ and dynamics, behind the whole chain.
        if let Some(console) = track.console.as_mut() {
            console.output(&mut main, ctx.aux_inputs.first());
            shared
                .meters
                .raise_console_reduction(track.index, console.reduction());
            shared
                .meters
                .add_console_input(track.index, console.input_level());
        }
        // The volume gate, behind the console: read where that audio sits, as the volume
        // lane is.
        if let Some(gate) = track.volume_gate.as_mut() {
            if segment.locate {
                gate.located();
            }
            gate.process(
                &mut main,
                GateTime {
                    tempo,
                    position,
                    rolling,
                },
            );
        }
        // The master bus stage's glue compressor and width, behind the console.
        if let Some(stage) = track.master_stage.as_mut() {
            if main.num_channels() >= 2 {
                let (left, right) = main.channel_pair_mut(0, 1);
                stage.pre_fader(left, right);
            } else if let Some(channel) = main.channels_mut().next() {
                stage.pre_fader_mono(channel);
            }
        }

        if let Some(aux_out) = track.aux_out.as_mut() {
            aux_out.publish(frames, segment.locate);
        }

        contain(&mut main);
        // Keys leave here, before mute and solo.
        for cell in &track.key_out {
            if let Some(mut shared) = cell.try_borrow() {
                let n = frames.min(shared.audio.capacity());
                shared.audio.set_frames(n);
                let source = main.as_view();
                let last = source.num_channels().saturating_sub(1);
                for ch in 0..shared.audio.num_channels() {
                    let src = source.get_channel(ch.min(last)).and_then(|c| c.get(..n));
                    match (shared.audio.channel_mut(ch).get_mut(..n), src) {
                        (Some(dst), Some(src)) => dst.copy_from_slice(src),
                        (Some(dst), None) => dst.fill(0.0),
                        _ => {}
                    }
                }
                shared.fresh = true;
            }
        }
        state.dim.glide(if dimmed { track.solo_dim } else { 1.0 });
        if audible {
            apply_vca(&mut state.dim, &mut main);
        } else {
            main.clear();
        }
        // The pre-fader level feeds the envelope followers that listen to this track.
        if let Some(modulation) = state.modulation.as_mut() {
            modulation.measure(&main);
        }
        if track.pre_tap
            && let Some(pre) = ctx.aux_outputs.first_mut()
        {
            let source = main.as_view();
            for (ch, dst) in pre.channels_mut().enumerate() {
                if let (Some(src), Some(dst)) = (source.get_channel(ch), dst.get_mut(..frames)) {
                    dst.copy_from_slice(src);
                }
            }
        }
        // Cue sends tapped before the fader.
        for send in state.cue.iter_mut().filter(|s| s.pre) {
            send.render(&main.as_view(), frames);
        }
        if track.mono {
            mono_sum(&mut main);
        }
        state.pre_fader_meter.process(&main.as_view());
        shared
            .meters
            .store_pre_fader(track.index, state.pre_fader_meter.levels());

        // Automation writing: a lane inside a write pass takes the fader's value and is not
        // played, a lane that is read moves the fader.
        let writing = state
            .lane_write
            .as_mut()
            .map(|write| {
                write.step(
                    track,
                    &mut state.fader,
                    shared,
                    rolling,
                    tempo.samples_to_beats(position),
                    tempo.bpm_at_sample(position),
                    frames_u32,
                )
            })
            .unwrap_or_default();
        let volume_lane = track.volume_lane.as_ref().filter(|_| !writing.volume);
        let pan_lane = track.pan_lane.as_ref().filter(|_| !writing.pan);
        if volume_lane.is_some() || pan_lane.is_some() {
            if let (Some(beats), Some(volume_values), Some(pan_values)) = (
                state.beats.get_mut(..frames),
                state.volume_values.get_mut(..frames),
                state.pan_values.get_mut(..frames),
            ) {
                if rolling {
                    fill_sample_beats(tempo, position, beats);
                } else {
                    beats.fill(tempo.samples_to_beats(position));
                }
                let mut vol_fill = volume_lane
                    .map(|lane| lane.fill(beats, &mut state.volume_cursor, volume_values));
                let mut pan_fill =
                    pan_lane.map(|lane| lane.fill(beats, &mut state.pan_cursor, pan_values));
                // Modulation sits on top of what the lanes play: a gain on the volume, an
                // offset on the pan, both from the lane value at the start of the segment.
                if let Some(modulation) = state.modulation.as_mut() {
                    let volume = lane_base(vol_fill, track.volume, volume_values);
                    let pan = lane_base(pan_fill, track.pan, pan_values);
                    if let Some((to_volume, to_pan)) = modulation.fader(volume, pan) {
                        let gain = if volume > f32::EPSILON {
                            to_volume / volume
                        } else {
                            1.0
                        };
                        let shift = to_pan - pan;
                        vol_fill = Some(reshape(vol_fill, track.volume, volume_values, |v| {
                            (v * gain).clamp(0.0, 4.0)
                        }));
                        pan_fill = Some(reshape(pan_fill, track.pan, pan_values, |p| {
                            (p + shift).clamp(-1.0, 1.0)
                        }));
                    }
                }
                apply_volume_pan(
                    &mut main,
                    signal(vol_fill, track.volume, volume_values),
                    signal(pan_fill, track.pan, pan_values),
                );
            }
        } else {
            // The stored fader stays unmodulated; the smoothed one follows the modulation.
            if let Some((volume, pan)) = state
                .modulation
                .as_mut()
                .and_then(|m| m.fader(track.volume, track.pan))
            {
                state.fader.set_volume(volume);
                state.fader.set_pan(pan);
            }
            state.fader.process(&mut main);
        }

        // The VCA faders the track is assigned to, behind its own fader.
        apply_vca(&mut state.vca, &mut main);
        if !track.vca_lanes.is_empty()
            && let (Some(beats), Some(values)) = (
                state.beats.get_mut(..frames),
                state.volume_values.get_mut(..frames),
            )
        {
            // The fader's lanes may have filled the beats already; filling again is cheap and
            // keeps this independent of them.
            if rolling {
                fill_sample_beats(tempo, position, beats);
            } else {
                beats.fill(tempo.samples_to_beats(position));
            }
            for (lane, cursor) in track.vca_lanes.iter().zip(state.vca_cursors.iter_mut()) {
                let fill = lane.fill(beats, cursor, values);
                apply_vca_lane(fill, values, &mut main);
            }
        }

        // The master stage's limiter, last before the output: the ceiling holds at any fader
        // and VCA position. Its lookahead is part of the node's latency.
        if let Some(stage) = track.master_stage.as_mut() {
            // Every channel count runs it: its lookahead is counted in the node's latency.
            if main.num_channels() >= 2 {
                let (left, right) = main.channel_pair_mut(0, 1);
                stage.post_fader(left, right);
            } else if let Some(channel) = main.channels_mut().next() {
                stage.post_fader_mono(channel);
            }
            shared
                .meters
                .raise_master_stage_reduction(stage.take_reduction_db());
        }

        // Cue sends tapped behind fader and pan.
        for send in state.cue.iter_mut().filter(|s| !s.pre) {
            send.render(&main.as_view(), frames);
        }

        state.meter.process(&main.as_view());
        let rms = feed_rms(&mut state.rms, &main.as_view());
        let vu = feed_rms(&mut state.vu, &main.as_view());
        shared
            .meters
            .store(track.index, state.meter.levels(), rms, vu);
        feed_short_term(state, &shared.meters, track.index, &main.as_view());
        feed_tap(state, &shared.meters, track.index, &main.as_view());
        if dropped > 0 {
            shared
                .meters
                .param_events_dropped
                .fetch_add(dropped, Ordering::Relaxed);
        }
        if underruns > 0 {
            shared
                .meters
                .clip_underruns
                .fetch_add(underruns, Ordering::Relaxed);
        }
    }
}

/// Ends the notes an insert's MIDI output port holds on its target, at frame 0.
fn release_port(held: &mut super::held_notes::HeldNotes, out: &mut EventBuffer) {
    held.release(|channel, key| {
        let _ = out.push(Event::new(
            0,
            EventBody::NoteOff {
                channel,
                key,
                velocity: 0.0,
                note_id: -1,
            },
        ));
    });
}

/// `event` of a plug-in's MIDI output as another track hears it: on its own channel, without
/// the plug-in's note id; `None` for a parameter or SysEx.
fn port_event(event: Event) -> Option<Event> {
    let mut body = event.body;
    match &mut body {
        EventBody::Param { .. } | EventBody::SysEx { .. } => return None,
        EventBody::NoteOn {
            channel, note_id, ..
        }
        | EventBody::NoteOff {
            channel, note_id, ..
        }
        | EventBody::NoteChoke {
            channel, note_id, ..
        }
        | EventBody::NoteExpression {
            channel, note_id, ..
        } => {
            *channel &= 15;
            *note_id = -1;
        }
        _ => {}
    }
    Some(Event {
        port: 0,
        body,
        ..event
    })
}

/// `body` moved to MIDI channel `channel` (0-based); `None` for an event without a channel.
fn on_channel(body: EventBody, channel: u8) -> Option<EventBody> {
    let channel = channel & 15;
    Some(match body {
        EventBody::NoteOn {
            key,
            velocity,
            note_id,
            tuning,
            ..
        } => EventBody::NoteOn {
            channel,
            key,
            velocity,
            note_id,
            tuning,
        },
        EventBody::NoteOff {
            key,
            velocity,
            note_id,
            ..
        } => EventBody::NoteOff {
            channel,
            key,
            velocity,
            note_id,
        },
        EventBody::NoteChoke { key, note_id, .. } => EventBody::NoteChoke {
            channel,
            key,
            note_id,
        },
        EventBody::NoteExpression {
            key,
            note_id,
            kind,
            value,
            ..
        } => EventBody::NoteExpression {
            channel,
            key,
            note_id,
            kind,
            value,
        },
        EventBody::PolyPressure { key, value, .. } => EventBody::PolyPressure {
            channel,
            key,
            value,
        },
        EventBody::ControlChange {
            controller, value, ..
        } => EventBody::ControlChange {
            channel,
            controller,
            value,
        },
        EventBody::ChannelPressure { value, .. } => EventBody::ChannelPressure { channel, value },
        EventBody::PitchBend { value, .. } => EventBody::PitchBend { channel, value },
        EventBody::ProgramChange { program, bank, .. } => EventBody::ProgramChange {
            channel,
            program,
            bank,
        },
        EventBody::Midi1 { mut bytes, len } if (0x80..0xF0).contains(&bytes[0]) => {
            bytes[0] = (bytes[0] & 0xF0) | channel;
            EventBody::Midi1 { bytes, len }
        }
        _ => return None,
    })
}
