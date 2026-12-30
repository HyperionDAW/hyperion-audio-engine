//! Automation writing of one track: the [`LaneWriter`]s of its fader and pan lane and of the
//! insert parameter lanes it may write, run once per segment while the transport rolls.
//!
//! The control of a fader or pan lane is the track's fader or pan value: a lane that is read
//! moves it (the fader follows the automation, as in the legacy mixer), a lane inside a write
//! pass takes it. The control of a parameter lane is the parameter's shadow value
//! ([`crate::plan::modulate`]): the plan cannot read a plug-in back, so the control side reports
//! user moves ([`Command::SetParameterBase`](crate::protocol::Command::SetParameterBase)) and names
//! the parameter in [`ModulationDesc::bases`](crate::modulation::ModulationDesc::bases), whose
//! parameter index makes the lane's touch key
//! ([`parameter_key`](crate::automation_modes::parameter_key)). Every step is logged for the
//! control side ([`crate::automation_write`]).
//!
//! The host's own lanes are written the same way (legacy ids -100..=-103, keyed
//! `parameter_key(position, id)`): the slot mix and switch lanes ([`super::slot_auto`]) and
//! the instrument's host volume and pitch lanes (position 0 for the track's instrument, the
//! slot's position for an instrument further down the chain), whose control is the
//! instrument's host setting
//! ([`TrackChange::InstrumentHost`](super::TrackChange::InstrumentHost)) in the lane encoding
//! ([`lane_from_volume`], [`lane_from_pitch`]).

use super::graph::PlanShared;
use super::host_levels::{
    InstrumentHost, lane_from_pitch, lane_from_volume, pitch_from_lane, volume_from_lane,
};
use super::{ParamLane, TrackNode};
use crate::automation::{AutomationLane, PARAM_INSTRUMENT_PITCH, PARAM_INSTRUMENT_VOLUME};
use crate::automation_modes::{
    AutomationMode, LaneStep, LaneWriter, PAN_KEY, VOLUME_KEY, parameter_key, send_key,
};
use crate::automation_write::{AutomationWrite, LaneWrite, LaneWriteOp};
use crate::mixer::smooth::StereoFader;
use crate::session::TrackId;

/// Which lanes are inside a write pass: the control's value plays instead of the lane.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Writing {
    pub(crate) volume: bool,
    pub(crate) pan: bool,
}

/// Spare writable lanes of a track whose mode writes ([`LaneWriteRt::touch_spare`]).
pub(crate) const SPARE_LANES: usize = 4;

/// A writable lane for a plug-in parameter the track has no lane of yet: bound to the
/// parameter on its first touch, it records the first pass. It plays nothing (the parameter
/// already sounds as the user moves it); the control side creates the project lane from the
/// logged steps, and the next plan has a lane of its own for it.
struct Spare {
    /// The parameter's touch key ([`parameter_key`]), `None` while free.
    key: Option<i32>,
    /// The parameter's value as the control side last reported it.
    live: f32,
    writer: LaneWriter,
    /// Reserved when the plan is built ([`AutomationLane::with_realtime_capacity`]).
    lane: AutomationLane,
}

impl Spare {
    fn new() -> Self {
        Self {
            key: None,
            live: 0.0,
            writer: LaneWriter::new(),
            lane: AutomationLane::with_realtime_capacity(),
        }
    }
}

/// The level lane of one of the track's sends ([`send_key`]): its pass on the plan's own copy
/// of the lane. The control is the send knob: its live level
/// ([`TrackChange::SendGain`](super::TrackChange::SendGain)) once moved, otherwise the value
/// the lane last played (the knob follows the automation, as the fader does).
pub(crate) struct SendWrite {
    /// The send's key ([`send_key`] of the destination).
    key: i32,
    /// Index of the send among the plan's live sends ([`PlanShared::send_gain`]).
    live: usize,
    /// The route's stored level, the control until a live change or a lane sets it.
    stored: f32,
    control: f32,
    /// The live level as last seen (bits; NaN before a live change).
    seen: u32,
    writer: LaneWriter,
    /// Reserved when the plan is built.
    lane: AutomationLane,
}

impl SendWrite {
    /// The send of the track to `destination`, live send `live` of the plan, its stored level
    /// `stored` and its project lane (`None`: an empty one, the first pass creates it).
    /// `None` for a destination past the key range. Allocates (reserves the lane).
    pub(crate) fn new(
        destination: TrackId,
        live: usize,
        stored: f32,
        lane: Option<AutomationLane>,
    ) -> Option<Self> {
        let key = send_key(destination.0)?;
        let mut lane = lane.unwrap_or_default();
        lane.reserve_realtime();
        Some(Self {
            key,
            live,
            stored,
            control: stored,
            seen: f32::NAN.to_bits(),
            writer: LaneWriter::new(),
            lane,
        })
    }
}

/// Write state of a track whose automation mode writes.
pub(crate) struct LaneWriteRt {
    mode: AutomationMode,
    sample_rate: f64,
    link: Option<AutomationWrite>,
    volume: LaneWriter,
    pan: LaneWriter,
    /// Passes of the instrument's host volume and pitch lanes.
    host_volume: LaneWriter,
    host_pitch: LaneWriter,
    /// Stepped since the last stop.
    armed: bool,
    /// The segment starts after a locate ([`LaneStep::jumped`]).
    jumped: bool,
    /// Lanes for parameters touched without a lane of their own, [`SPARE_LANES`] of them.
    spares: Vec<Spare>,
    /// The level lanes of the track's sends.
    sends: Vec<SendWrite>,
    /// The key last refused a spare ([`LaneWriteOp::Unwritten`] is logged once per key).
    refused: Option<i32>,
    /// Steps of this segment, handed to the log after the graph ran. Room for every lane of
    /// the track.
    pending: Vec<LaneWrite>,
}

impl LaneWriteRt {
    /// The write state of a track in `mode` with `lanes` writable lanes besides its fader and
    /// pan lane (parameter, slot and host lanes); `None` for the modes that do not write.
    /// Allocates the spare lanes.
    pub(crate) fn new(
        mode: AutomationMode,
        link: Option<&AutomationWrite>,
        sample_rate: f64,
        lanes: usize,
    ) -> Option<Self> {
        mode.writes().then(|| Self {
            mode,
            sample_rate,
            link: link.cloned(),
            volume: LaneWriter::new(),
            pan: LaneWriter::new(),
            host_volume: LaneWriter::new(),
            host_pitch: LaneWriter::new(),
            armed: false,
            jumped: false,
            spares: (0..SPARE_LANES).map(|_| Spare::new()).collect(),
            sends: Vec::new(),
            refused: None,
            // A step per lane and spare, and a refusal.
            pending: Vec::with_capacity(2 + lanes + SPARE_LANES + 1),
        })
    }

    /// The write state with the level lanes of the track's sends. Allocates (room in the log
    /// for a step of each).
    pub(crate) fn with_sends(mut self, sends: Vec<SendWrite>) -> Self {
        self.pending = Vec::with_capacity(self.pending.capacity() + sends.len());
        self.sends = sends;
        self
    }

    /// Takes over the passes of the same track in the plan that ran so far (the parameter
    /// lanes carry their writers with their insert). A spare inside a write pass goes on,
    /// unless this plan has a lane of its own for the parameter (`has_lane` of its key); the
    /// others are free again. Real-time safe: swaps the reserved lanes.
    pub(crate) fn adopt(&mut self, old: &mut Self, has_lane: impl Fn(i32) -> bool) {
        self.volume = old.volume;
        self.pan = old.pan;
        self.host_volume = old.host_volume;
        self.host_pitch = old.host_pitch;
        self.armed = old.armed;
        let mut free = self.spares.iter_mut();
        for spare in &mut old.spares {
            let Some(key) = spare.key else {
                continue;
            };
            if !spare.writer.is_writing() || has_lane(key) {
                continue;
            }
            let Some(new) = free.next() else {
                break;
            };
            new.key = Some(key);
            new.live = spare.live;
            new.writer = spare.writer;
            core::mem::swap(&mut new.lane, &mut spare.lane);
        }
        // A send keeps its knob value while the plan stores the same level; a pass in
        // progress goes on on the lane it wrote. A new stored level is the project's newer
        // word (a knob moved while stopped is committed into it, and the old plan never
        // stepped to see the live move): the knob starts there.
        for send in &mut self.sends {
            let Some(old) = old.sends.iter_mut().find(|o| o.key == send.key) else {
                continue;
            };
            if old.writer.is_writing() || old.stored.to_bits() == send.stored.to_bits() {
                send.control = old.control;
            }
            if old.writer.is_writing() {
                send.writer = old.writer;
                core::mem::swap(&mut send.lane, &mut old.lane);
            }
        }
        self.pending.clear();
        for write in &old.pending {
            self.log(*write);
        }
    }

    /// A user move of insert `slot`'s parameter `parameter` (engine position, as
    /// [`parameter_key`]) to `value` that no lane of the plan takes: a spare bound to the
    /// parameter takes the value; a touched parameter without one binds a free spare, its
    /// pass starting at `value`. With every spare bound the move is not written and
    /// [`LaneWriteOp::Unwritten`] is logged once for the key. Returns whether a spare took the
    /// value. Real-time safe: no allocation (the spares were reserved with the plan).
    pub(crate) fn touch_spare(
        &mut self,
        track: TrackId,
        slot: i32,
        parameter: i32,
        value: f32,
    ) -> bool {
        if !value.is_finite() || slot < 0 {
            return false;
        }
        let value = value.clamp(0.0, 1.0);
        let key = parameter_key(slot, parameter);
        if let Some(spare) = self.spares.iter_mut().find(|s| s.key == Some(key)) {
            spare.live = value;
            return true;
        }
        let touched = self
            .link
            .as_ref()
            .is_some_and(|link| link.is_touched(track, key));
        if !touched {
            return false;
        }
        if let Some(spare) = self.spares.iter_mut().find(|s| s.key.is_none()) {
            spare.key = Some(key);
            spare.live = value;
            spare.writer = LaneWriter::new();
            spare.lane.clear();
            return true;
        }
        if self.refused != Some(key) {
            self.refused = Some(key);
            self.log(LaneWrite {
                track,
                key,
                op: LaneWriteOp::Unwritten,
            });
        }
        false
    }

    /// Whether the segment that comes starts after a locate. Real-time safe.
    pub(crate) fn set_jumped(&mut self, jumped: bool) {
        self.jumped = jumped;
    }

    /// Frees every spare without logging (a new project: its passes are not the new
    /// project's). Real-time safe.
    pub(crate) fn forget_spares(&mut self) {
        for spare in &mut self.spares {
            spare.key = None;
            spare.writer = LaneWriter::new();
        }
        self.refused = None;
    }

    /// One rolling segment of the bound spares. Real-time safe.
    fn step_spares(&mut self, track: TrackId, beat: f64, bpm: f64, frames: u32) {
        // Moved out and back: an empty `Vec` takes nothing.
        let mut spares = core::mem::take(&mut self.spares);
        for spare in &mut spares {
            if let Some(key) = spare.key {
                let _ = self.step_lane(
                    track,
                    key,
                    &mut spare.writer,
                    &mut spare.lane,
                    beat,
                    bpm,
                    frames,
                    (spare.live, identity),
                );
            }
        }
        self.spares = spares;
    }

    /// One rolling segment of the send level lanes: a send inside a write pass plays its
    /// control (published in `shared` for its routes), a lane that is read moves the control.
    /// Real-time safe.
    fn step_sends(
        &mut self,
        track: TrackId,
        shared: &PlanShared,
        beat: f64,
        bpm: f64,
        frames: u32,
    ) {
        let mut sends = core::mem::take(&mut self.sends);
        for send in &mut sends {
            let live = shared.send_gain(send.live);
            let seen = live.map_or(f32::NAN.to_bits(), f32::to_bits);
            if seen != send.seen {
                // The knob moved.
                send.seen = seen;
                send.control = live.unwrap_or(send.stored);
            }
            let mut writer = send.writer;
            if let Some(value) = self.step_lane(
                track,
                send.key,
                &mut writer,
                &mut send.lane,
                beat,
                bpm,
                frames,
                (send.control, identity),
            ) {
                send.control = value;
            }
            send.writer = writer;
            shared.set_send_write(send.live, writer.is_writing().then_some(send.control));
        }
        self.sends = sends;
    }

    /// Keeps one step for the log; a step past the room reserved for the track's lanes is
    /// lost (one step per lane and segment never is). Real-time safe.
    fn log(&mut self, write: LaneWrite) {
        if self.pending.len() < self.pending.capacity() {
            self.pending.push(write);
        }
    }

    fn lane_step(&self, track: TrackId, key: i32, beat: f64, bpm: f64, frames: u32) -> LaneStep {
        LaneStep {
            mode: self.mode,
            touched: self
                .link
                .as_ref()
                .is_some_and(|link| link.is_touched(track, key)),
            beat,
            frames,
            sample_rate: self.sample_rate,
            bpm,
            jumped: self.jumped,
        }
    }

    /// One rolling segment of a parameter lane the track may write (`key`: its touch key),
    /// before the insert runs; `live` is the parameter's value as the engine knows it. Returns
    /// the lane value the parameter takes when the lane is read, `None` inside a write pass
    /// (the lane takes `live`, and plays nothing: [`ParamLane::writer`] says so). Real-time
    /// safe.
    #[allow(clippy::too_many_arguments, reason = "the segment and the lane")]
    pub(crate) fn step_parameter(
        &mut self,
        track: TrackId,
        key: i32,
        lane: &mut ParamLane,
        beat: f64,
        bpm: f64,
        frames: u32,
        live: f32,
    ) -> Option<f32> {
        self.step_lane(
            track,
            key,
            &mut lane.writer,
            &mut lane.lane,
            beat,
            bpm,
            frames,
            (live, identity),
        )
    }

    /// One rolling segment of a lane the track may write, its pass in `writer`. `control` is
    /// the control's value and what the control reads back after it took a lane value (a
    /// switch reads 0 or 1, a pitch whole semitones): a read-back that differs from the value
    /// the control holds later would count as a user move and open a pass. Returns the lane
    /// value the control takes when the lane is read, `None` inside a write pass. Real-time
    /// safe.
    #[allow(clippy::too_many_arguments, reason = "the segment and the lane")]
    pub(crate) fn step_lane(
        &mut self,
        track: TrackId,
        key: i32,
        writer: &mut LaneWriter,
        lane: &mut AutomationLane,
        beat: f64,
        bpm: f64,
        frames: u32,
        control: (f32, fn(f32) -> f32),
    ) -> Option<f32> {
        let (live, read_back) = control;
        self.armed = true;
        let step = self.lane_step(track, key, beat, bpm, frames);
        self.log(log(track, key, step, live));
        run(writer, lane, &step, live, read_back)
    }

    /// One rolling segment of the instrument's host volume and pitch lanes from `beat`: a lane
    /// inside a write pass takes the host setting in `settings`, a lane that is read sets it.
    /// Real-time safe.
    #[allow(clippy::too_many_arguments, reason = "the segment and the lanes")]
    pub(crate) fn step_host(
        &mut self,
        track: TrackId,
        volume: Option<&mut AutomationLane>,
        pitch: Option<&mut AutomationLane>,
        beat: f64,
        bpm: f64,
        frames: u32,
        settings: &mut InstrumentHost,
    ) {
        let mut writers = (self.host_volume, self.host_pitch);
        self.step_host_at(
            track,
            0,
            (&mut writers.0, &mut writers.1),
            (volume, pitch),
            (beat, bpm, frames),
            settings,
        );
        (self.host_volume, self.host_pitch) = writers;
    }

    /// One rolling segment of an instrument further down the chain, at chain position
    /// `position`: its host volume and pitch lanes as [`step_host`](Self::step_host) runs the
    /// first instrument's, with the slot's own writers. Real-time safe.
    pub(crate) fn step_slot_host(
        &mut self,
        track: TrackId,
        later: &mut super::SlotInstrumentRt,
        beat: f64,
        bpm: f64,
        frames: u32,
    ) {
        let Some(position) = later.writes_at else {
            return;
        };
        let Some(host) = later.host.as_mut() else {
            return;
        };
        let mut settings = host.settings();
        self.step_host_at(
            track,
            position,
            (&mut later.volume_writer, &mut later.pitch_writer),
            (later.volume_lane.as_mut(), later.pitch_lane.as_mut()),
            (beat, bpm, frames),
            &mut settings,
        );
        host.set(settings);
    }

    fn step_host_at(
        &mut self,
        track: TrackId,
        position: i32,
        writers: (&mut LaneWriter, &mut LaneWriter),
        lanes: (Option<&mut AutomationLane>, Option<&mut AutomationLane>),
        segment: (f64, f64, u32),
        settings: &mut InstrumentHost,
    ) {
        let (beat, bpm, frames) = segment;
        if let Some(lane) = lanes.0 {
            let control = (
                lane_from_volume(settings.volume_db),
                (|v| lane_from_volume(volume_from_lane(v))) as fn(f32) -> f32,
            );
            let key = parameter_key(position, PARAM_INSTRUMENT_VOLUME);
            if let Some(value) =
                self.step_lane(track, key, writers.0, lane, beat, bpm, frames, control)
            {
                settings.volume_db = volume_from_lane(value);
            }
        }
        if let Some(lane) = lanes.1 {
            let control = (
                lane_from_pitch(settings.pitch),
                (|v| lane_from_pitch(pitch_from_lane(v))) as fn(f32) -> f32,
            );
            let key = parameter_key(position, PARAM_INSTRUMENT_PITCH);
            if let Some(value) =
                self.step_lane(track, key, writers.1, lane, beat, bpm, frames, control)
            {
                settings.pitch = pitch_from_lane(value);
            }
        }
    }

    /// One segment of the track starting at `beat`: its fader and pan lane while rolling;
    /// when the transport stopped, every open pass of the track (parameter lanes too) ends.
    /// Real-time safe.
    #[allow(clippy::too_many_arguments, reason = "the segment and the track")]
    pub(crate) fn step(
        &mut self,
        track: &mut TrackNode,
        fader: &mut StereoFader,
        shared: &PlanShared,
        rolling: bool,
        beat: f64,
        bpm: f64,
        frames: u32,
    ) -> Writing {
        let id = track.id;
        if !rolling {
            if self.armed {
                self.armed = false;
                for (key, writer, lane) in [
                    (VOLUME_KEY, &mut self.volume, track.volume_lane.as_mut()),
                    (PAN_KEY, &mut self.pan, track.pan_lane.as_mut()),
                ] {
                    if let Some(lane) = lane {
                        writer.stop(lane);
                        if self.pending.len() < self.pending.capacity() {
                            self.pending.push(stop(id, key));
                        }
                    }
                }
                for (key, writer, lane) in [
                    (
                        parameter_key(0, PARAM_INSTRUMENT_VOLUME),
                        &mut self.host_volume,
                        track.host_volume_lane.as_mut(),
                    ),
                    (
                        parameter_key(0, PARAM_INSTRUMENT_PITCH),
                        &mut self.host_pitch,
                        track.host_pitch_lane.as_mut(),
                    ),
                ] {
                    if let Some(lane) = lane {
                        writer.stop(lane);
                        if self.pending.len() < self.pending.capacity() {
                            self.pending.push(stop(id, key));
                        }
                    }
                }
                for slot in &mut track.inserts {
                    if let Some(later) = slot.instrument.as_deref_mut()
                        && let Some(position) = later.writes_at
                    {
                        for (id_of, writer, lane) in [
                            (
                                PARAM_INSTRUMENT_VOLUME,
                                &mut later.volume_writer,
                                later.volume_lane.as_mut(),
                            ),
                            (
                                PARAM_INSTRUMENT_PITCH,
                                &mut later.pitch_writer,
                                later.pitch_lane.as_mut(),
                            ),
                        ] {
                            if let Some(lane) = lane {
                                writer.stop(lane);
                                self.log(stop(id, parameter_key(position, id_of)));
                            }
                        }
                    }
                    for lane in &mut slot.param_lanes {
                        if let Some(key) = lane.key {
                            lane.writer.stop(&mut lane.lane);
                            self.log(stop(id, key));
                        }
                    }
                    if let Some(auto) = slot.auto.as_mut() {
                        auto.stop_writing(|key| self.log(stop(id, key)));
                    }
                }
                let mut spares = core::mem::take(&mut self.spares);
                for spare in &mut spares {
                    if let Some(key) = spare.key {
                        spare.writer.stop(&mut spare.lane);
                        self.log(stop(id, key));
                    }
                }
                self.spares = spares;
                let mut sends = core::mem::take(&mut self.sends);
                for send in &mut sends {
                    send.writer.stop(&mut send.lane);
                    self.log(stop(id, send.key));
                    shared.set_send_write(send.live, None);
                }
                self.sends = sends;
            }
            return Writing::default();
        }
        self.armed = true;
        self.step_spares(id, beat, bpm, frames);
        self.step_sends(id, shared, beat, bpm, frames);
        let volume_step = self.lane_step(id, VOLUME_KEY, beat, bpm, frames);
        let pan_step = self.lane_step(id, PAN_KEY, beat, bpm, frames);

        if let Some(lane) = track.volume_lane.as_mut() {
            let live = track.volume;
            self.log(log(id, VOLUME_KEY, volume_step, live));
            if let Some(value) = run(&mut self.volume, lane, &volume_step, live, identity) {
                track.volume = value;
                fader.set_volume(value.max(0.0));
            }
        }
        if let Some(lane) = track.pan_lane.as_mut() {
            let live = track.pan;
            self.log(log(id, PAN_KEY, pan_step, live));
            if let Some(value) = run(&mut self.pan, lane, &pan_step, live, identity) {
                track.pan = value;
                fader.set_pan(value.clamp(-1.0, 1.0));
            }
        }
        Writing {
            volume: track.volume_lane.is_some() && self.volume.is_writing(),
            pan: track.pan_lane.is_some() && self.pan.is_writing(),
        }
    }

    /// Hands the steps of the last segment to the log. Real-time safe; called by the plan
    /// after its graph ran (tracks run concurrently, the log has one writer).
    pub(crate) fn flush(&mut self) {
        if let Some(link) = self.link.as_ref() {
            link.publish(&self.pending);
        }
        self.pending.clear();
    }
}

fn log(track: TrackId, key: i32, step: LaneStep, live: f32) -> LaneWrite {
    LaneWrite {
        track,
        key,
        op: LaneWriteOp::Step { step, live },
    }
}

fn stop(track: TrackId, key: i32) -> LaneWrite {
    LaneWrite {
        track,
        key,
        op: LaneWriteOp::Stop,
    }
}

/// A control that holds the lane value it takes.
fn identity(value: f32) -> f32 {
    value
}

/// Steps `writer`; the lane value the control has to take, when the lane was read.
/// `read_back` is what the control holds after taking a lane value.
fn run(
    writer: &mut LaneWriter,
    lane: &mut AutomationLane,
    step: &LaneStep,
    live: f32,
    read_back: fn(f32) -> f32,
) -> Option<f32> {
    let mut applied = None;
    writer.step(lane, step, live, |value| {
        applied = Some(value);
        read_back(value)
    });
    applied
}
