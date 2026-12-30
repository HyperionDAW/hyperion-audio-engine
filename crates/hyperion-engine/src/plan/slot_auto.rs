//! Automation of an insert slot's mix and switch (legacy lane parameters -100 and -101).
//!
//! Legacy reads both lanes once per block while the transport plays or renders offline
//! (behaviour reference only): the value
//! of the mix lane becomes the slot's amount, the switch lane switches the slot on at 0.5 or
//! more, and what a lane set last stays when the transport stops.
//!
//! Deliberate differences, all on the side of the mix staying intact:
//!
//! * A change is cross-faded over the segment (the slot's dry path ramps it); legacy steps.
//! * Both lanes are read where the audio that leaves the slot sits on the timeline (the
//!   insert's latency behind the audio that enters it), so the change lands on the audio the
//!   lane points at. A slot that comes back on is fed for its latency first and heard after.
//! * A slot with a switch lane keeps its latency in the plan whether it is on or off, and the
//!   signal that passes a switched-off slot is delayed by that latency. Legacy drops the
//!   latency of a slot its lane switched off some time later, from the message thread, which
//!   moves the track against the rest of the mix in the middle of playback.
//! * The processor of a slot that comes back on is reset first, so it does not play the tail
//!   it held when it was switched off.
//! * The lanes work on instrument tracks too (legacy reads them on audio tracks and buses
//!   only; its instrument tracks hand the lane index to the plug-in as a parameter).
//!
//! A track whose automation mode writes writes both lanes like its fader lanes
//! ([`super::lane_write`]): the control of the mix lane is the slot's mix
//! ([`TrackChange::InsertMix`](super::TrackChange::InsertMix)), the control of the switch lane
//! is the switch ([`TrackChange::InsertBypass`](super::TrackChange::InsertBypass) switches an
//! automated slot like its lane does, so a lane that is read takes it over again while the
//! transport rolls). Both are written where the audio that leaves the slot sits, so the lane
//! plays back what was heard. A lane inside a write pass is not read.

use super::lane_write::LaneWriteRt;
use crate::automation::{AutomationLane, PARAM_SLOT_ENABLED, PARAM_SLOT_MIX};
use crate::automation_modes::{LaneWriter, parameter_key};
use crate::mixer::dry_mix::sanitize_mix;
use crate::session::{InsertSlotLanesDesc, TrackId};

/// Switch lane values at or above this switch the slot on.
pub(crate) const SWITCH_ON: f32 = 0.5;

/// The mix and switch lanes of one compiled insert slot, with the switch state.
pub(crate) struct SlotAutomation {
    mix: Option<AutomationLane>,
    switch: Option<AutomationLane>,
    /// Write passes and touch keys of the lanes, for a track that may write them.
    mix_write: Option<SlotLaneWrite>,
    switch_write: Option<SlotLaneWrite>,
    /// The switch for the audio that leaves the slot, as its lane last set it (the insert's
    /// own switch before that).
    on: bool,
    /// The switch for the audio that enters the slot.
    fed: bool,
    /// The processor sat out the last block.
    idle: bool,
    /// Frames the processor ran since it last sat out.
    warm: u32,
}

/// The write pass of one slot lane and its touch key.
#[derive(Debug, Clone, Copy)]
struct SlotLaneWrite {
    key: i32,
    writer: LaneWriter,
}

impl SlotLaneWrite {
    /// Steps the pass of `lane` with the control (its value and read-back,
    /// [`LaneWriteRt::step_lane`]); whether the lane is read.
    #[allow(clippy::too_many_arguments, reason = "the segment and the lane")]
    fn step(
        &mut self,
        write: &mut LaneWriteRt,
        track: TrackId,
        lane: &mut AutomationLane,
        beat: f64,
        bpm: f64,
        frames: u32,
        control: (f32, fn(f32) -> f32),
    ) -> bool {
        write.step_lane(
            track,
            self.key,
            &mut self.writer,
            lane,
            beat,
            bpm,
            frames,
            control,
        );
        !self.writer.is_writing()
    }
}

/// What a switch holds after taking a lane value: on or off.
fn switch_read_back(value: f32) -> f32 {
    if value >= SWITCH_ON { 1.0 } else { 0.0 }
}

/// One rolling segment of a slot whose first frame enters the slot at `entering` beats and
/// leaves it at `leaving` beats.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SlotSegment {
    pub(crate) entering: f64,
    pub(crate) leaving: f64,
    /// Tempo where the audio leaves the slot.
    pub(crate) bpm: f64,
    pub(crate) frames: u32,
}

impl SlotAutomation {
    /// The automation of a slot whose insert is switched `on` in the session, or `None` when
    /// `desc` has no lane with points. `with_mix` is false for a slot without a dry signal
    /// (the instrument of an instrument track): its mix lane is left out. `write_slot` is the
    /// slot's position on a track whose mode writes: its lanes are kept without points too,
    /// with room for them, and their touch keys are the position's
    /// ([`parameter_key`] with `-100` and `-101`).
    pub(crate) fn new(
        desc: Option<&InsertSlotLanesDesc>,
        on: bool,
        with_mix: bool,
        write_slot: Option<i32>,
    ) -> Option<Self> {
        let desc = desc?;
        let lane = |lane: &Option<AutomationLane>| match write_slot {
            Some(_) => lane.clone().map(|mut lane| {
                lane.reserve_realtime();
                lane
            }),
            None => lane.as_ref().filter(|l| !l.is_empty()).cloned(),
        };
        let mix = if with_mix { lane(&desc.mix) } else { None };
        let switch = lane(&desc.enabled);
        let write = |lane: &Option<AutomationLane>, parameter: i32| {
            lane.as_ref().and(write_slot).map(|slot| SlotLaneWrite {
                key: parameter_key(slot, parameter),
                writer: LaneWriter::new(),
            })
        };
        (mix.is_some() || switch.is_some()).then_some(Self {
            mix_write: write(&mix, PARAM_SLOT_MIX),
            switch_write: write(&switch, PARAM_SLOT_ENABLED),
            mix,
            switch,
            on,
            fed: on,
            idle: false,
            warm: u32::MAX,
        })
    }

    /// Whether the slot has a switch lane.
    pub(crate) fn has_switch(&self) -> bool {
        self.switch.is_some()
    }

    /// How many of the lanes the track may write.
    pub(crate) fn writable_lanes(&self) -> usize {
        usize::from(self.mix_write.is_some()) + usize::from(self.switch_write.is_some())
    }

    /// Switches the slot from the control side (the user's switch of an automated slot), for
    /// the audio that enters it and the audio that leaves it. Real-time safe.
    pub(crate) fn set_switch(&mut self, on: bool) {
        self.on = on;
        self.fed = on;
    }

    /// One rolling segment: a track that writes (`write`) steps the write passes of its lanes
    /// with the switch and the slot's `mix`, then the lanes outside a pass are read
    /// ([`Self::read`]). Returns the automated mix. Real-time safe.
    pub(crate) fn step(
        &mut self,
        write: Option<&mut LaneWriteRt>,
        track: TrackId,
        segment: SlotSegment,
        mix: f32,
    ) -> Option<f32> {
        if let Some(write) = write {
            let SlotSegment {
                leaving,
                bpm,
                frames,
                ..
            } = segment;
            if let (Some(pass), Some(lane)) = (self.switch_write.as_mut(), self.switch.as_mut()) {
                let live = if self.on { 1.0 } else { 0.0 };
                let control = (live, switch_read_back as fn(f32) -> f32);
                if !pass.step(write, track, lane, leaving, bpm, frames, control) {
                    // Inside the pass the switch is the control's for the audio on both sides.
                    self.fed = self.on;
                }
            }
            if let (Some(pass), Some(lane)) = (self.mix_write.as_mut(), self.mix.as_mut()) {
                let control = (mix, sanitize_mix as fn(f32) -> f32);
                pass.step(write, track, lane, leaving, bpm, frames, control);
            }
        }
        self.read(segment.entering, segment.leaving)
    }

    /// Ends the open write passes of the lanes (the transport stopped), handing each lane's
    /// touch key to `stopped`. Real-time safe.
    pub(crate) fn stop_writing(&mut self, mut stopped: impl FnMut(i32)) {
        for (pass, lane) in [
            (self.mix_write.as_mut(), self.mix.as_mut()),
            (self.switch_write.as_mut(), self.switch.as_mut()),
        ] {
            if let (Some(pass), Some(lane)) = (pass, lane) {
                pass.writer.stop(lane);
                stopped(pass.key);
            }
        }
    }

    /// Reads the lanes for a segment whose first frame enters the slot at `entering` beats and
    /// leaves it at `leaving` beats (the insert's latency earlier on the timeline). The switch
    /// follows its lane; the automated mix is returned when the mix lane has a value. A lane
    /// inside a write pass is not read. Real-time safe.
    pub(crate) fn read(&mut self, entering: f64, leaving: f64) -> Option<f32> {
        let writing = |pass: Option<&SlotLaneWrite>| pass.is_some_and(|p| p.writer.is_writing());
        if !writing(self.switch_write.as_ref())
            && let Some(lane) = self.switch.as_ref()
        {
            if let Some(value) = lane.value_at(entering) {
                self.fed = value >= SWITCH_ON;
            }
            if let Some(value) = lane.value_at(leaving) {
                self.on = value >= SWITCH_ON;
            }
        }
        if writing(self.mix_write.as_ref()) {
            return None;
        }
        self.mix
            .as_ref()
            .and_then(|lane| lane.value_at(leaving))
            .map(sanitize_mix)
    }

    /// Whether the processor has work: the slot is switched on for the audio that enters it
    /// or for the audio that leaves it.
    pub(crate) fn runs(&self) -> bool {
        self.fed || self.on
    }

    /// The processor sits this block out.
    pub(crate) fn rest(&mut self) {
        self.idle = true;
    }

    /// Starts a block of `frames` frames the processor runs, in a slot with `latency` frames
    /// of latency. Returns whether the processor sat out before (it is reset first), and
    /// whether the slot's output is the insert's: switched on, and fed for long enough that
    /// what leaves it is what entered since it came back.
    pub(crate) fn run(&mut self, frames: u32, latency: u32) -> (bool, bool) {
        let rested = core::mem::take(&mut self.idle);
        if rested {
            self.warm = 0;
        }
        let wet = self.on && self.warm >= latency;
        self.warm = self.warm.saturating_add(frames);
        (rested, wet)
    }

    /// Takes over the switch state of the slot's predecessor in the plan this one replaces.
    pub(crate) fn adopt(&mut self, old: &Self) {
        if self.switch.is_some() && old.switch.is_some() {
            self.on = old.on;
            self.fed = old.fed;
        }
        // Open write passes of the same lanes go on.
        for (pass, old_pass) in [
            (self.mix_write.as_mut(), old.mix_write.as_ref()),
            (self.switch_write.as_mut(), old.switch_write.as_ref()),
        ] {
            if let (Some(pass), Some(old_pass)) = (pass, old_pass)
                && pass.key == old_pass.key
            {
                pass.writer = old_pass.writer;
            }
        }
        self.idle = old.idle;
        self.warm = old.warm;
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp, reason = "exact small test values")]
mod tests {
    use super::*;
    use crate::automation::{AutomationPoint, CurveShape};
    use crate::session::InsertId;

    fn lane(points: &[(f64, f32)]) -> AutomationLane {
        AutomationLane::from_points(points.iter().map(|(beat, value)| AutomationPoint {
            beat: *beat,
            value: *value,
            curve: 0.0,
            shape: CurveShape::Step,
        }))
    }

    fn desc(mix: Option<AutomationLane>, enabled: Option<AutomationLane>) -> InsertSlotLanesDesc {
        InsertSlotLanesDesc {
            insert: InsertId(1),
            mix,
            enabled,
        }
    }

    #[test]
    fn lanes_without_points_make_no_automation() {
        assert!(SlotAutomation::new(None, true, true, None).is_none());
        assert!(SlotAutomation::new(Some(&desc(None, None)), true, true, None).is_none());
        let empty = desc(Some(lane(&[])), Some(lane(&[])));
        assert!(SlotAutomation::new(Some(&empty), true, true, None).is_none());
        // A slot without a dry signal has no mix to automate.
        let mix_only = desc(Some(lane(&[(0.0, 0.5)])), None);
        assert!(SlotAutomation::new(Some(&mix_only), true, false, None).is_none());
        assert!(
            SlotAutomation::new(Some(&mix_only), true, true, None).is_some_and(|a| !a.has_switch())
        );
    }

    #[test]
    fn a_track_that_writes_keeps_its_lanes_without_points_and_keys_them_by_position() {
        let empty = desc(Some(lane(&[])), Some(lane(&[])));
        let auto = SlotAutomation::new(Some(&empty), true, true, Some(2)).unwrap();
        assert!(auto.has_switch());
        assert_eq!(auto.writable_lanes(), 2);
        let mut keys = Vec::new();
        let mut auto = auto;
        auto.stop_writing(|key| keys.push(key));
        assert_eq!(
            keys,
            [
                parameter_key(2, PARAM_SLOT_MIX),
                parameter_key(2, PARAM_SLOT_ENABLED)
            ]
        );
        // Lanes the session does not have are not made up; an instrument has no mix lane.
        let switch_only = desc(None, Some(lane(&[])));
        let auto = SlotAutomation::new(Some(&switch_only), true, false, Some(0)).unwrap();
        assert_eq!(auto.writable_lanes(), 1);
        assert!(
            SlotAutomation::new(Some(&desc(Some(lane(&[])), None)), true, false, Some(0)).is_none()
        );
    }

    #[test]
    fn the_switch_follows_its_lane_at_half_and_keeps_the_last_value() {
        let lanes = desc(None, Some(lane(&[(0.0, 0.49), (1.0, 0.5), (2.0, 0.0)])));
        // The insert's own switch holds until the lane is read.
        let mut auto = SlotAutomation::new(Some(&lanes), true, true, None).unwrap();
        assert!(auto.has_switch() && auto.runs());
        assert_eq!(auto.run(64, 0), (false, true));
        assert_eq!(auto.read(0.5, 0.5), None);
        assert!(!auto.runs());
        auto.read(1.25, 1.25);
        assert_eq!(auto.run(64, 0), (false, true));
        auto.read(3.0, 3.0);
        assert!(!auto.runs());
        // A new plan takes the state over, with the rest.
        auto.rest();
        let mut next = SlotAutomation::new(Some(&lanes), true, true, None).unwrap();
        next.adopt(&auto);
        assert!(!next.runs());
        next.read(1.5, 1.5);
        assert_eq!(next.run(64, 0), (true, true));
    }

    #[test]
    fn a_latent_slot_is_fed_before_it_is_heard_and_heard_until_it_ran_out() {
        // Off, on at beat 1, off at beat 2; the slot's latency is half a beat.
        let lanes = desc(None, Some(lane(&[(0.0, 0.0), (1.0, 1.0), (2.0, 0.0)])));
        let mut auto = SlotAutomation::new(Some(&lanes), true, true, None).unwrap();
        auto.read(0.6, 0.1);
        assert!(!auto.runs());
        auto.rest();
        // The audio that enters is switched on, the audio that leaves is not yet.
        auto.read(1.1, 0.6);
        assert!(auto.runs());
        assert_eq!(auto.run(100, 150), (true, false));
        // Switched on where the audio leaves, but the processor ran 100 of its 150 frames.
        auto.read(1.6, 1.1);
        assert_eq!(auto.run(100, 150), (false, false));
        assert_eq!(auto.run(100, 150), (false, true));
        // Switched off where the audio enters: what is still inside is heard.
        auto.read(2.1, 1.6);
        assert!(auto.runs());
        assert_eq!(auto.run(100, 150), (false, true));
        auto.read(2.6, 2.1);
        assert!(!auto.runs());
    }

    #[test]
    fn the_mix_lane_is_read_where_the_audio_leaves_and_limited_like_the_slot_mix() {
        let lanes = desc(Some(lane(&[(0.0, 0.25), (1.0, 7.0), (2.0, -3.0)])), None);
        let mut auto = SlotAutomation::new(Some(&lanes), false, true, None).unwrap();
        assert_eq!(auto.read(1.5, 0.5), Some(0.25));
        assert_eq!(auto.read(9.0, 1.5), Some(1.0));
        assert_eq!(auto.read(9.0, 2.5), Some(0.0));
        // Without a switch lane the insert's own switch stays.
        assert!(!auto.runs());
    }
}
