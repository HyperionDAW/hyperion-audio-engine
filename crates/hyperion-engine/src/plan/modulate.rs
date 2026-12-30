//! Modulation inside the plan: the sources ([`crate::modulation`]) move the track faders and
//! insert parameters.
//!
//! Tracks run concurrently, so the running state is split. The plan keeps the state the
//! producers publish into (envelope followers, note envelopes); every track with a modulated
//! control keeps its own state, whose sources are refreshed from the plan's before each segment.
//! A track only notes its level and its notes while it runs; the plan publishes them after the
//! graph ran, so a follower hears the segment before, whatever the order of the tracks.
//!
//! Insert parameters: the plan cannot read a parameter back, so a track keeps a
//! shadow value per modulated parameter, started from the base the control side gives
//! ([`ParameterBaseDesc`](crate::modulation::ParameterBaseDesc)) and moved by the engine only:
//! the base is put back at the start of a segment, the parameter's lane and remote controller
//! move it, base + modulation goes to the insert as one `Param` event at the start of the
//! segment, and a user move reported by the control side
//! ([`Command::SetParameterBase`](crate::protocol::Command::SetParameterBase)) becomes the
//! base. Nothing the plug-in reports back is compared with what was sent, so a stepped
//! parameter never drags its base. Every control publishes what it does to the plan's
//! [`ModulationMonitor`].
//!
//! A "segment" here is one cell of the modulation grid while the transport rolls: the engine
//! cuts rolling segments on the timeline grid ([`crate::transport::MODULATION_GRID`]) and the
//! plan evaluates modulation once per cell, so playback at any block size and the export play
//! the same samples.
//!
//! A parameter the control side names without modulating it keeps a shadow too: the value a
//! written parameter lane takes ([`super::lane_write`]); the engine sends it nothing.

use std::sync::Arc;

use hyperion_core::{AudioViewMut, Event, EventBody, EventBuffer, ParamId};

use crate::console::ConsoleDesc;
use crate::modulation::{
    AdsrTrigger, ExternalReader, ModClock, ModulationDesc, ModulationMonitor, ModulationPlan,
    ModulationState, ParameterAccess, SourceKind, TargetDesc, TargetKind,
};
use crate::session::TrackId;
use crate::tempo::TempoMap;

/// Note messages one track keeps per segment for its note envelopes.
const NOTE_CAPACITY: usize = 128;

/// The plan's side: the compiled modulation and the state its producers write.
pub(crate) struct PlanModulation {
    plan: Arc<ModulationPlan>,
    /// The plan `plan` was compiled against.
    previous: Option<Arc<ModulationPlan>>,
    state: ModulationState,
    /// What the controls do, for the control side.
    monitor: Arc<ModulationMonitor>,
    /// A clock that never stops, in seconds.
    now: f64,
    sample_rate: f64,
    /// Where the external sources read their values.
    external: ExternalReader,
}

impl PlanModulation {
    /// `None` when `plan` modulates nothing, puts no parameter back and `named` (the control
    /// side named parameters) is `false`.
    pub(crate) fn new(
        plan: Arc<ModulationPlan>,
        previous: Option<Arc<ModulationPlan>>,
        sample_rate: f64,
        named: bool,
    ) -> Option<Self> {
        if plan.is_empty() && plan.removed().is_empty() && !named {
            return None;
        }
        let mut state = ModulationState::new();
        state.reset(&plan);
        let monitor = Arc::new(ModulationMonitor::new(Arc::clone(&plan)));
        Some(Self {
            plan,
            previous,
            state,
            monitor,
            now: 0.0,
            sample_rate,
            external: ExternalReader::default(),
        })
    }

    /// Sets where the external sources read their values each segment.
    pub(crate) fn set_external(&mut self, external: ExternalReader) {
        self.external = external;
    }

    /// Reads the external sources' values (from the reader, when there is one). Real-time
    /// safe.
    pub(crate) fn pull_external(&mut self) {
        if let Some(values) = self.external.values() {
            self.state.pull_external(&self.plan, values, self.now);
        }
    }

    /// The compiled modulation.
    pub(crate) fn plan(&self) -> &Arc<ModulationPlan> {
        &self.plan
    }

    /// What the controls do (base and value in use), lock-free.
    pub(crate) fn monitor(&self) -> &Arc<ModulationMonitor> {
        &self.monitor
    }

    /// This plan was compiled against the one `old` runs: sources and controls carry over.
    pub(crate) fn continues(&self, old: &Self) -> bool {
        self.previous
            .as_ref()
            .is_some_and(|previous| Arc::ptr_eq(previous, &old.plan))
    }

    /// Takes over from the plan that ran so far. Real-time safe.
    pub(crate) fn adopt(&mut self, old: &Self) {
        self.now = old.now;
        if self.continues(old) {
            self.state.adopt(&self.plan, &old.state);
            self.monitor.adopt(&old.monitor);
        }
    }

    /// The clock of a segment that starts at timeline sample `start`.
    #[allow(clippy::cast_precision_loss, reason = "a timeline position in seconds")]
    pub(crate) fn clock(&self, rolling: bool, start: i64, tempo: &TempoMap) -> ModClock {
        ModClock {
            running: rolling,
            beat: tempo.samples_to_beats(start),
            seconds: start as f64 / self.sample_rate.max(1.0),
            bpm: tempo.bpm_at_sample(start),
            now: self.now,
        }
    }

    /// Hands the sources and the clock of the coming segment to a track. Real-time safe.
    pub(crate) fn begin(&self, track: &mut TrackMod, clock: ModClock) {
        if track.modulated() {
            track.state.copy_sources_from(&self.state);
        }
        track.clock = clock;
        track.peak = 0.0;
        track.note_count = 0;
    }

    /// Publishes every source's value at `clock` (the one the tracks get) to the monitor.
    /// Real-time safe: one atomic store per source.
    pub(crate) fn publish_sources(&self, clock: &ModClock) {
        for index in 0..self.plan.source_count() {
            self.monitor
                .publish_source(index, self.state.source_value(&self.plan, index, clock));
        }
    }

    /// Publishes what a track noted in the segment of `frames` frames. Real-time safe.
    pub(crate) fn publish(&mut self, track: &TrackMod, frames: usize) {
        let seconds = self.seconds(frames);
        if track.follows {
            self.state
                .publish_level(&self.plan, track.track, track.peak, seconds, self.now);
        }
        if track.gates {
            let notes = track.notes.get(..track.note_count).unwrap_or(&[]);
            self.state.publish_notes(
                &self.plan,
                track.track,
                notes.iter().map(<[u8; 3]>::as_slice),
                seconds,
                self.now,
            );
        }
    }

    /// Moves a macro knob without a new plan. Real-time safe.
    pub(crate) fn set_macro(&mut self, source_id: u32, value: f32) {
        self.state.set_macro(&self.plan, source_id, value);
    }

    /// Publishes the value of the external sources with `key`. Real-time safe.
    pub(crate) fn publish_external(&mut self, key: u64, value: f32) {
        self.state
            .publish_external(&self.plan, key, value, self.now);
    }

    /// Moves the free clock over a segment. Real-time safe.
    pub(crate) fn advance(&mut self, frames: usize) {
        self.now += self.seconds(frames);
    }

    #[allow(clippy::cast_precision_loss, reason = "a block length in seconds")]
    fn seconds(&self, frames: usize) -> f64 {
        frames as f64 / self.sample_rate.max(1.0)
    }
}

/// One modulated insert parameter of a track: its event id and its value as far as the engine
/// knows it.
#[derive(Debug, Clone, Copy)]
struct ParamShadow {
    slot: i32,
    parameter: i32,
    id: ParamId,
    /// The parameter's value: the base between segments, base + modulation after the slot ran.
    value: f32,
    /// What the insert got last; `None` sends the value again.
    sent: Option<f32>,
    /// Modulated (else only a written lane's control: never sent).
    modulated: bool,
}

/// A parameter whose modulation was removed: its base goes back to the insert once.
#[derive(Debug, Clone, Copy)]
struct Restore {
    slot: i32,
    id: ParamId,
    value: f32,
}

/// [`ParameterAccess`] over the shadows of a track, or of one insert slot of it.
struct Shadows<'a> {
    params: &'a mut [ParamShadow],
    /// Only this slot (`None`: every slot).
    slot: Option<i32>,
}

impl Shadows<'_> {
    fn find(&mut self, slot: i32, parameter: i32) -> Option<&mut ParamShadow> {
        if self.slot.is_some_and(|only| only != slot) {
            return None;
        }
        self.params
            .iter_mut()
            .find(|p| p.slot == slot && p.parameter == parameter)
    }
}

impl ParameterAccess for Shadows<'_> {
    fn read(&mut self, slot: i32, parameter: i32) -> Option<f32> {
        self.find(slot, parameter).map(|p| p.value)
    }

    fn write(&mut self, slot: i32, parameter: i32, value: f32) -> f32 {
        if let Some(param) = self.find(slot, parameter) {
            param.value = value;
        }
        value
    }
}

/// A normalized parameter value; `None` when not finite.
fn unit(value: f32) -> Option<f32> {
    value.is_finite().then(|| value.clamp(0.0, 1.0))
}

/// A track's side: its modulated controls and what it publishes.
pub(crate) struct TrackMod {
    plan: Arc<ModulationPlan>,
    state: ModulationState,
    monitor: Arc<ModulationMonitor>,
    clock: ModClock,
    track: i64,
    /// The fader or the pan is modulated.
    fader: bool,
    /// A number of the console strip is modulated.
    console: bool,
    /// The insert parameters the control side named: the modulated ones and the controls of
    /// written lanes.
    params: Box<[ParamShadow]>,
    /// Parameters the previous plan modulated, waiting to get their base back.
    restores: Vec<Restore>,
    /// An envelope follower listens to this track.
    follows: bool,
    /// A note envelope is gated by this track.
    gates: bool,
    peak: f32,
    notes: Box<[[u8; 3]; NOTE_CAPACITY]>,
    note_count: usize,
}

impl TrackMod {
    /// The modulation of `track`; `None` when nothing modulates it, nothing listens to it, no
    /// parameter of it is named and none gets a base back. A parameter target without a base
    /// in [`ModulationDesc::bases`] is not applied.
    pub(crate) fn new(
        modulation: &PlanModulation,
        desc: &ModulationDesc,
        track: TrackId,
    ) -> Option<Self> {
        let plan = modulation.plan();
        let id = crate::automation_write::touch_track(track);
        let fader = plan
            .targets()
            .any(|t| t.track == id && matches!(t.kind, TargetKind::Volume | TargetKind::Pan));
        let console = plan
            .targets()
            .any(|t| t.track == id && matches!(t.kind, TargetKind::Console(_)));
        let mut params: Vec<ParamShadow> = Vec::new();
        for base in desc.bases.iter().filter(|b| b.track == id) {
            let Some(value) = unit(base.value) else {
                continue;
            };
            if params
                .iter()
                .any(|p| p.slot == base.slot && p.parameter == base.parameter)
            {
                continue;
            }
            let target = TargetDesc {
                track: id,
                kind: TargetKind::Parameter {
                    slot: base.slot,
                    parameter: base.parameter,
                },
            };
            params.push(ParamShadow {
                slot: base.slot,
                parameter: base.parameter,
                id: base.id,
                value,
                sent: None,
                modulated: plan.target_index(target).is_some(),
            });
        }
        let params = params.into_boxed_slice();
        let restoring = plan
            .removed()
            .iter()
            .filter(|r| {
                r.target.track == id && matches!(r.target.kind, TargetKind::Parameter { .. })
            })
            .count();
        let follows = desc
            .sources
            .iter()
            .any(|s| matches!(s.kind, SourceKind::EnvelopeFollower { track, .. } if track == id));
        let gates = desc.sources.iter().any(|s| {
            matches!(
                s.kind,
                SourceKind::Adsr { trigger: AdsrTrigger::Notes { track }, .. } if track == id
            )
        });
        (fader || console || follows || gates || !params.is_empty() || restoring > 0).then(|| {
            Self {
                plan: Arc::clone(plan),
                state: ModulationState::new(),
                monitor: Arc::clone(modulation.monitor()),
                clock: ModClock {
                    running: false,
                    beat: 0.0,
                    seconds: 0.0,
                    bpm: 120.0,
                    now: 0.0,
                },
                track: id,
                fader,
                console,
                params,
                restores: Vec::with_capacity(restoring),
                follows,
                gates,
                peak: 0.0,
                notes: Box::new([[0; 3]; NOTE_CAPACITY]),
                note_count: 0,
            }
        })
    }

    /// A fader, a pan, a console number or an insert parameter of this track is modulated.
    fn modulated(&self) -> bool {
        self.fader || self.console || !self.params.is_empty()
    }

    /// The console settings of this segment over the unmodulated `base`, written to `out`;
    /// `false` when no console number is modulated. Real-time safe.
    pub(crate) fn console(&mut self, base: &ConsoleDesc, out: &mut ConsoleDesc) -> bool {
        if !self.console {
            return false;
        }
        let any = self
            .state
            .effective_console(&self.plan, self.track, &self.clock, base, out);
        if any {
            self.publish();
        }
        any
    }

    /// Takes over the running controls of the same track in the plan that ran so far; the
    /// caller checked [`PlanModulation::continues`]. A parameter that stays modulated keeps
    /// its running value (the base the control side wrote is for new targets); a parameter
    /// whose modulation was removed gets its base back on the next segment. Real-time safe.
    pub(crate) fn adopt(&mut self, old: &Self) {
        self.state.adopt(&self.plan, &old.state);
        for param in &mut *self.params {
            if let Some(running) = old.params.iter().find(|o| {
                o.slot == param.slot && o.parameter == param.parameter && o.id == param.id
            }) {
                param.value = running.value;
            }
        }
        self.restores.clear();
        for removed in self.plan.removed() {
            let TargetKind::Parameter { slot, parameter } = removed.target.kind else {
                continue;
            };
            if removed.target.track != self.track || self.restores.len() == self.restores.capacity()
            {
                continue;
            }
            let id = old
                .params
                .iter()
                .find(|o| o.slot == slot && o.parameter == parameter)
                .map(|o| o.id);
            if let (Some(id), Some(value)) = (id, old.state.base_of(removed.previous_index)) {
                self.restores.push(Restore { slot, id, value });
            }
        }
    }

    /// Notes the notes of the segment for the note envelopes this track gates. Real-time safe.
    pub(crate) fn hear(&mut self, events: &[Event]) {
        if !self.gates {
            return;
        }
        for event in events {
            let message = match event.body {
                EventBody::NoteOn { key, .. } => [0x90, key & 0x7f, 127],
                EventBody::NoteOff { key, .. } | EventBody::NoteChoke { key, .. } => {
                    [0x80, key & 0x7f, 0]
                }
                _ => continue,
            };
            let Some(slot) = self.notes.get_mut(self.note_count) else {
                return;
            };
            *slot = message;
            self.note_count += 1;
        }
    }

    /// Notes the peak of the track's pre-fader signal for the followers that listen to it.
    /// Real-time safe.
    pub(crate) fn measure(&mut self, main: &AudioViewMut<'_>) {
        if !self.follows {
            return;
        }
        let view = main.as_view();
        for ch in 0..view.num_channels() {
            if let Some(samples) = view.get_channel(ch) {
                self.peak = samples.iter().fold(self.peak, |peak, s| peak.max(s.abs()));
            }
        }
    }

    /// The fader values of this segment for the unmodulated `volume` and `pan`; `None` when
    /// the fader is not modulated. Real-time safe.
    pub(crate) fn fader(&mut self, volume: f32, pan: f32) -> Option<(f32, f32)> {
        let faders = self.fader.then(|| {
            self.state
                .effective_fader(&self.plan, self.track, &self.clock, volume, pan)
        });
        if faders.is_some() {
            self.publish();
        }
        faders
    }

    /// Start of a segment, before the inserts run: the modulated parameters go back to their
    /// base. Real-time safe.
    pub(crate) fn begin_parameters(&mut self) {
        if self.params.is_empty() {
            return;
        }
        let mut shadows = Shadows {
            params: &mut self.params,
            slot: None,
        };
        self.state.begin_block(&self.plan, self.track, &mut shadows);
    }

    /// The insert at `slot` has a modulated parameter or one to put back. Real-time safe.
    pub(crate) fn drives(&self, slot: usize) -> bool {
        let Ok(slot) = i32::try_from(slot) else {
            return false;
        };
        self.params.iter().any(|p| p.slot == slot && p.modulated)
            || self.restores.iter().any(|r| r.slot == slot)
    }

    /// The value the engine knows of parameter `id` of the insert at `slot`, when the control
    /// side named it. Real-time safe.
    pub(crate) fn live(&self, slot: usize, id: ParamId) -> Option<f32> {
        let slot = i32::try_from(slot).ok()?;
        self.params
            .iter()
            .find(|p| p.slot == slot && p.id == id)
            .map(|p| p.value)
    }

    /// Parameter `id` of the insert at `slot` is modulated: its lane moves the base instead of
    /// sending events. Real-time safe.
    pub(crate) fn drives_param(&self, slot: usize, id: ParamId) -> bool {
        i32::try_from(slot).is_ok_and(|slot| {
            self.params
                .iter()
                .any(|p| p.slot == slot && p.id == id && p.modulated)
        })
    }

    /// The value a lane gives a named parameter at the start of the segment. Real-time safe.
    pub(crate) fn set_live(&mut self, slot: usize, id: ParamId, value: f32) {
        let (Ok(slot), Some(value)) = (i32::try_from(slot), unit(value)) else {
            return;
        };
        if let Some(param) = self
            .params
            .iter_mut()
            .find(|p| p.slot == slot && p.id == id)
        {
            param.value = value;
        }
    }

    /// The events of the modulated parameters of the insert at `slot`, appended to `out` at
    /// the start of the segment: base + modulation where it changed, and the base of a
    /// parameter whose modulation was removed. A `Param` event already in `out` for a
    /// modulated parameter (a remote controller) moves its base; the modulated value follows
    /// it at the same frame. Call after the lanes and the controllers filled `out`, then sort
    /// it by frame. Real-time safe.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "normalized parameter values are f32 here"
    )]
    pub(crate) fn slot_events(&mut self, slot: usize, out: &mut EventBuffer, dropped: &mut u64) {
        let Ok(slot) = i32::try_from(slot) else {
            return;
        };
        for event in out.as_slice() {
            if let EventBody::Param { id, value } = event.body
                && let Some(param) = self
                    .params
                    .iter_mut()
                    .find(|p| p.slot == slot && p.id == id)
                && let Some(value) = unit(value as f32)
            {
                param.value = value;
                param.sent = None;
            }
        }
        let mut shadows = Shadows {
            params: &mut self.params,
            slot: Some(slot),
        };
        self.state
            .apply_parameters(&self.plan, self.track, &self.clock, &mut shadows);
        for param in self
            .params
            .iter_mut()
            .filter(|p| p.slot == slot && p.modulated)
        {
            if param
                .sent
                .is_some_and(|sent| sent.to_bits() == param.value.to_bits())
            {
                continue;
            }
            let event = Event::new(
                0,
                EventBody::Param {
                    id: param.id,
                    value: f64::from(param.value),
                },
            );
            if out.push(event).is_ok() {
                param.sent = Some(param.value);
            } else {
                *dropped += 1;
            }
        }
        self.restores.retain(|restore| {
            if restore.slot != slot {
                return true;
            }
            let event = Event::new(
                0,
                EventBody::Param {
                    id: restore.id,
                    value: f64::from(restore.value),
                },
            );
            let sent = out.push(event).is_ok();
            if !sent {
                *dropped += 1;
            }
            !sent
        });
        self.publish();
    }

    /// A user move of a named parameter: `value` is its base from the next segment on,
    /// whatever the last segment sent (and the value a written lane takes). `false` when the
    /// control side did not name it. Real-time safe.
    pub(crate) fn set_base(&mut self, slot: i32, parameter: i32, value: f32) -> bool {
        let Some(value) = unit(value) else {
            return false;
        };
        let Some(param) = self
            .params
            .iter_mut()
            .find(|p| p.slot == slot && p.parameter == parameter)
        else {
            return false;
        };
        param.value = value;
        let target = TargetDesc {
            track: self.track,
            kind: TargetKind::Parameter { slot, parameter },
        };
        if let Some(index) = self.plan.target_index(target) {
            self.state.set_pending_base(index, value);
        }
        true
    }

    /// Publishes what the controls of this track did to the monitor. Real-time safe.
    fn publish(&self) {
        for index in self.plan.range_for(self.track) {
            if let Some(display) = self.state.display(index) {
                self.monitor.publish(index, display);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modulation::{AssignmentDesc, SourceDesc, TargetDesc};

    const SR: f64 = 48_000.0;

    fn desc(kind: SourceKind, depth: f32) -> ModulationDesc {
        ModulationDesc {
            sources: vec![SourceDesc { id: 1, kind }],
            assignments: vec![AssignmentDesc {
                source: 1,
                target: TargetDesc {
                    track: 6,
                    kind: TargetKind::Volume,
                },
                depth,
                enabled: true,
            }],
            bases: Vec::new(),
            external: Default::default(),
        }
    }

    fn parts(desc: &ModulationDesc) -> (PlanModulation, TrackMod, TrackMod) {
        let plan = Arc::new(ModulationPlan::compile(desc, None));
        let modulation = PlanModulation::new(Arc::clone(&plan), None, SR, false).unwrap();
        let source = TrackMod::new(&modulation, desc, TrackId(5)).unwrap();
        let target = TrackMod::new(&modulation, desc, TrackId(6)).unwrap();
        (modulation, source, target)
    }

    /// One segment: the source track runs `work`, the target track reads its fader.
    fn segment(
        modulation: &mut PlanModulation,
        source: &mut TrackMod,
        target: &mut TrackMod,
        work: impl FnOnce(&mut TrackMod),
    ) -> f32 {
        let clock = modulation.clock(
            true,
            0,
            &TempoMap::constant(SR, 120.0, hyperion_core::TimeSignature::COMMON),
        );
        modulation.publish_sources(&clock);
        modulation.begin(source, clock);
        modulation.begin(target, clock);
        work(source);
        let (volume, _) = target.fader(1.0, 0.0).unwrap();
        modulation.publish(source, 256);
        modulation.publish(target, 256);
        modulation.advance(256);
        volume
    }

    /// The values that exist only on the audio side
    /// (envelope follower, note-triggered ADSR, external source) reach the monitor, read
    /// lock-free, as the tracks used them at the start of each segment.
    #[test]
    fn the_monitor_reads_the_running_source_values() {
        // Envelope follower: a 0.5 peak, fast attack, slow release.
        let follower = desc(
            SourceKind::EnvelopeFollower {
                track: 5,
                attack_ms: 0.1,
                release_ms: 5000.0,
                gain_db: 0.0,
            },
            1.0,
        );
        let (mut modulation, mut source, mut target) = parts(&follower);
        let monitor = Arc::clone(modulation.monitor());
        assert_eq!(
            monitor.source_value(1),
            None,
            "nothing before the first segment"
        );
        let mut loud = hyperion_core::AudioBuffer::new(2, 256);
        for ch in 0..2 {
            loud.channel_mut(ch).fill(0.5);
        }
        segment(&mut modulation, &mut source, &mut target, |s| {
            s.measure(&loud.view_mut());
        });
        assert_eq!(
            monitor.source_value(1),
            Some(0.0),
            "heard one segment later"
        );
        let volume = segment(&mut modulation, &mut source, &mut target, |_| {});
        let heard = monitor.source_value(1).unwrap();
        assert!((heard - 0.5).abs() < 1e-3, "{heard}");
        assert!(
            volume > 1.0,
            "the target moved by the value shown: {volume}"
        );
        segment(&mut modulation, &mut source, &mut target, |_| {});
        let released = monitor.source_value(1).unwrap();
        assert!(released < heard && released > 0.49, "{heard} -> {released}");
        assert_eq!(monitor.source_value(2), None, "no such source");

        // Note-triggered ADSR: open while the note is held.
        let adsr = desc(
            SourceKind::Adsr {
                trigger: AdsrTrigger::Notes { track: 5 },
                attack_ms: 0.0,
                decay_ms: 0.0,
                sustain: 1.0,
                release_ms: 0.0,
            },
            0.25,
        );
        let (mut modulation, mut source, mut target) = parts(&adsr);
        let monitor = Arc::clone(modulation.monitor());
        let on = [Event::new(
            0,
            EventBody::NoteOn {
                channel: 0,
                key: 60,
                velocity: 1.0,
                note_id: 1,
                tuning: 0.0,
            },
        )];
        segment(&mut modulation, &mut source, &mut target, |s| s.hear(&on));
        assert_eq!(monitor.source_value(1), Some(0.0));
        segment(&mut modulation, &mut source, &mut target, |_| {});
        assert_eq!(monitor.source_value(1), Some(1.0));

        // External (Energy Follower) value.
        let external = desc(SourceKind::External { key: 9 }, 1.0);
        let plan = Arc::new(ModulationPlan::compile(&external, None));
        let mut modulation = PlanModulation::new(plan, None, SR, false).unwrap();
        let monitor = Arc::clone(modulation.monitor());
        modulation.publish_external(9, 0.7);
        let tempo = TempoMap::constant(SR, 120.0, hyperion_core::TimeSignature::COMMON);
        modulation.publish_sources(&modulation.clock(true, 0, &tempo));
        assert_eq!(monitor.source_value(1), Some(0.7));
    }

    #[test]
    fn a_plan_without_modulation_has_no_state() {
        let empty = Arc::new(ModulationPlan::compile(&ModulationDesc::default(), None));
        assert!(PlanModulation::new(Arc::clone(&empty), None, SR, false).is_none());
    }

    #[test]
    fn the_notes_of_a_track_open_the_envelope_one_segment_later() {
        let desc = desc(
            SourceKind::Adsr {
                trigger: AdsrTrigger::Notes { track: 5 },
                attack_ms: 0.0,
                decay_ms: 0.0,
                sustain: 1.0,
                release_ms: 0.0,
            },
            0.25,
        );
        let (mut modulation, mut source, mut target) = parts(&desc);
        // A track nothing modulates and nothing listens to takes no part.
        assert!(TrackMod::new(&modulation, &desc, TrackId(7)).is_none());
        assert!(source.fader(1.0, 0.0).is_none());

        let note = |on: bool| {
            let body = if on {
                EventBody::NoteOn {
                    channel: 0,
                    key: 60,
                    velocity: 1.0,
                    note_id: 1,
                    tuning: 0.0,
                }
            } else {
                EventBody::NoteOff {
                    channel: 0,
                    key: 60,
                    velocity: 0.0,
                    note_id: 1,
                }
            };
            [Event::new(0, body)]
        };
        let quiet = segment(&mut modulation, &mut source, &mut target, |_| {});
        assert!((quiet - 1.0).abs() < 1.0e-6, "{quiet}");
        // The note is heard in this segment and moves the fader in the next.
        let same = segment(&mut modulation, &mut source, &mut target, |s| {
            s.hear(&note(true));
        });
        assert!((same - 1.0).abs() < 1.0e-6, "{same}");
        let open = segment(&mut modulation, &mut source, &mut target, |_| {});
        // A depth of 0.25 is 6 dB.
        assert!((open - 1.995).abs() < 0.01, "{open}");
        segment(&mut modulation, &mut source, &mut target, |s| {
            s.hear(&note(false));
        });
        let closed = segment(&mut modulation, &mut source, &mut target, |_| {});
        assert!((closed - 1.0).abs() < 1.0e-6, "{closed}");
    }

    #[test]
    fn a_live_macro_or_external_value_moves_its_target_without_a_new_plan() {
        // Neither source lives on a track: only the target track reads its fader.
        fn target_of(desc: &ModulationDesc) -> (PlanModulation, TrackMod) {
            let plan = Arc::new(ModulationPlan::compile(desc, None));
            let modulation = PlanModulation::new(plan, None, SR, false).unwrap();
            let target = TrackMod::new(&modulation, desc, TrackId(6)).unwrap();
            (modulation, target)
        }
        fn step(modulation: &mut PlanModulation, target: &mut TrackMod) -> f32 {
            let tempo = TempoMap::constant(SR, 120.0, hyperion_core::TimeSignature::COMMON);
            let clock = modulation.clock(true, 0, &tempo);
            modulation.begin(target, clock);
            let (volume, _) = target.fader(1.0, 0.0).unwrap();
            modulation.publish(target, 256);
            modulation.advance(256);
            volume
        }

        let (mut modulation, mut target) = target_of(&desc(SourceKind::Macro { value: 0.0 }, 1.0));
        let still = step(&mut modulation, &mut target);
        modulation.set_macro(1, 1.0);
        let moved = step(&mut modulation, &mut target);
        assert!((moved - still).abs() > 1e-3, "{still} -> {moved}");
        modulation.set_macro(2, 0.0);
        let unknown = step(&mut modulation, &mut target);
        assert!(
            (unknown - moved).abs() < 1e-6,
            "an unknown id changes nothing"
        );

        let (mut modulation, mut target) = target_of(&desc(SourceKind::External { key: 9 }, 1.0));
        let still = step(&mut modulation, &mut target);
        modulation.publish_external(8, 1.0);
        let other = step(&mut modulation, &mut target);
        assert!((other - still).abs() < 1e-6, "another key changes nothing");
        modulation.publish_external(9, 1.0);
        let moved = step(&mut modulation, &mut target);
        assert!((moved - still).abs() > 1e-3, "{still} -> {moved}");
    }

    /// A table with one published key.
    struct OneKey(u64, f32);

    impl crate::modulation::ExternalValues for OneKey {
        fn read(&self, key: u64) -> f32 {
            if key == self.0 { self.1 } else { 0.0 }
        }
    }

    #[test]
    fn an_external_source_reads_its_key_from_the_reader_each_segment() {
        let desc = desc(SourceKind::External { key: 9 }, 1.0);
        let plan = Arc::new(ModulationPlan::compile(&desc, None));
        let mut modulation = PlanModulation::new(plan, None, SR, false).unwrap();
        let mut target = TrackMod::new(&modulation, &desc, TrackId(6)).unwrap();
        let tempo = TempoMap::constant(SR, 120.0, hyperion_core::TimeSignature::COMMON);
        let mut step = |modulation: &mut PlanModulation| {
            modulation.pull_external();
            let clock = modulation.clock(true, 0, &tempo);
            modulation.begin(&mut target, clock);
            let (volume, _) = target.fader(1.0, 0.0).unwrap();
            modulation.publish(&target, 256);
            modulation.advance(256);
            volume
        };
        let still = step(&mut modulation);
        modulation.set_external(ExternalReader::new(Arc::new(OneKey(8, 1.0))));
        let other = step(&mut modulation);
        assert!((other - still).abs() < 1e-6, "another key changes nothing");
        modulation.set_external(ExternalReader::new(Arc::new(OneKey(9, 1.0))));
        let moved = step(&mut modulation);
        assert!((moved - still).abs() > 1e-3, "{still} -> {moved}");
        // Without a reader the published value stays.
        modulation.set_external(ExternalReader::default());
        let kept = step(&mut modulation);
        assert!((kept - moved).abs() < 1e-6);
    }

    #[test]
    fn a_new_plan_carries_the_sources_only_from_the_plan_it_was_compiled_against() {
        let desc = desc(SourceKind::Macro { value: 1.0 }, 0.25);
        let first = Arc::new(ModulationPlan::compile(&desc, None));
        let mut old = PlanModulation::new(Arc::clone(&first), None, SR, false).unwrap();
        old.advance(48_000);

        let second = Arc::new(ModulationPlan::compile(&desc, Some(&first)));
        let mut next =
            PlanModulation::new(Arc::clone(&second), Some(Arc::clone(&first)), SR, false).unwrap();
        assert!(next.continues(&old));
        next.adopt(&old);
        assert!((next.now - 1.0).abs() < 1.0e-9);

        // Compiled against a plan the engine never ran: the clock goes on, the state starts.
        let stray = Arc::new(ModulationPlan::compile(&desc, Some(&second)));
        let mut other = PlanModulation::new(stray, Some(second), SR, false).unwrap();
        assert!(!other.continues(&old));
        other.adopt(&old);
        assert!((other.now - 1.0).abs() < 1.0e-9);
    }
}
