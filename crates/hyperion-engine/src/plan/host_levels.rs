//! The host's own controls around a plug-in slot: input and output trim with level matching
//! on every slot, and volume and pitch on an instrument.
//!
//! Matches HyperION 1.x behaviour. Around the
//! plug-in the order is: pitch (the instrument's MIDI is transposed), input trim, the plug-in,
//! output trim (with the matched gain), instrument volume.
//!
//! * **Trim**: ±24 dB in front of and behind the plug-in. Gains approach their target with a
//!   10 ms time constant, evaluated once per block and ramped across it; at 0 dB the audio is
//!   untouched.
//! * **Match** (effects only): the output is brought to the level the plug-in was fed. The
//!   mean energy of the block in front of the input trim and behind the plug-in are smoothed
//!   over 0.4 s; after 0.1 s of signal the compensation is `sqrt(source / processed)` within
//!   ±24 dB, before that the last learned value. The output trim stays an offset on top, and
//!   the output gain then moves with a 50 ms time constant.
//! * **Volume**: −60..=+12 dB behind the instrument (below −60: silence), 10 ms.
//! * **Pitch**: ±24 semitones on the notes going into the instrument. A note-off follows the
//!   key its note-on was sent with, so changing the pitch while a note sounds ends the right
//!   key; a note shifted out of 0..=127 is dropped together with its note-off.

use hyperion_core::{AudioViewMut, Event, EventBody, EventBuffer};

/// Largest trim in dB (either way).
pub const MAX_TRIM_DB: f32 = 24.0;
/// Instrument volume range in dB; below the minimum the instrument is silent.
pub const MIN_VOLUME_DB: f32 = -60.0;
/// Largest instrument volume in dB.
pub const MAX_VOLUME_DB: f32 = 12.0;
/// Largest instrument pitch shift in semitones (either way).
pub const MAX_PITCH: i32 = 24;

/// Trim and level matching of one slot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostLevels {
    /// Trim in front of the plug-in, dB (±24).
    pub input_db: f32,
    /// Trim behind the plug-in, dB (±24).
    pub output_db: f32,
    /// Level matching (ignored on an instrument).
    pub match_output: bool,
    /// The matched gain to start from, dB (the value the project saved).
    pub compensation_db: f32,
}

impl Default for HostLevels {
    fn default() -> Self {
        Self {
            input_db: 0.0,
            output_db: 0.0,
            match_output: false,
            compensation_db: 0.0,
        }
    }
}

/// Volume and pitch of an instrument.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct InstrumentHost {
    /// Volume behind the instrument, dB (`-60..=12`; lower is silence).
    pub volume_db: f32,
    /// Pitch shift of the notes going in, semitones (±24).
    pub pitch: i32,
}

/// Instrument volume in dB of an automation lane value `0..=1` (legacy lane encoding): 0 is
/// silence, everything else maps linearly onto `-60..=12` dB.
#[must_use]
pub fn volume_from_lane(value: f32) -> f32 {
    if value > 0.0005 {
        MIN_VOLUME_DB + value.min(1.0) * (MAX_VOLUME_DB - MIN_VOLUME_DB)
    } else {
        -100.0
    }
}

/// Instrument pitch in semitones of an automation lane value `0..=1`: `-24..=24`, rounded to
/// whole semitones.
#[must_use]
pub fn pitch_from_lane(value: f32) -> i32 {
    if value.is_nan() {
        return 0;
    }
    #[allow(clippy::cast_possible_truncation, reason = "a value within 0..=48")]
    let steps = (value.clamp(0.0, 1.0) * (MAX_PITCH * 2) as f32).round() as i32;
    (steps - MAX_PITCH).clamp(-MAX_PITCH, MAX_PITCH)
}

/// Automation lane value `0..=1` of an instrument volume in dB, the inverse of
/// [`volume_from_lane`]: below `-60` dB (silence) it is 0, a volume within range stays above
/// the value that reads back as silence. NaN counts as 0 dB.
#[must_use]
pub fn lane_from_volume(db: f32) -> f32 {
    let db = if db.is_nan() { 0.0 } else { db };
    if db < MIN_VOLUME_DB {
        0.0
    } else {
        ((db - MIN_VOLUME_DB) / (MAX_VOLUME_DB - MIN_VOLUME_DB)).clamp(0.000_6, 1.0)
    }
}

/// Automation lane value `0..=1` of an instrument pitch in semitones, the inverse of
/// [`pitch_from_lane`].
#[must_use]
pub fn lane_from_pitch(pitch: i32) -> f32 {
    #[allow(clippy::cast_precision_loss, reason = "a value within 0..=48")]
    let steps = (pitch.clamp(-MAX_PITCH, MAX_PITCH) + MAX_PITCH) as f32;
    #[allow(clippy::cast_precision_loss, reason = "48")]
    let range = (MAX_PITCH * 2) as f32;
    steps / range
}

fn safe_trim(db: f32) -> f32 {
    if db.is_finite() {
        db.clamp(-MAX_TRIM_DB, MAX_TRIM_DB)
    } else {
        0.0
    }
}

#[allow(clippy::float_cmp, reason = "exactly 0 dB is the untouched path")]
fn trim_gain(db: f32) -> f32 {
    let db = safe_trim(db);
    if db == 0.0 {
        1.0
    } else {
        10.0f32.powf(db * 0.05)
    }
}

#[allow(clippy::float_cmp, reason = "exactly 0 dB is the untouched path")]
fn volume_gain(db: f32) -> f32 {
    if db.is_nan() {
        1.0
    } else if db < MIN_VOLUME_DB {
        0.0
    } else if db == 0.0 {
        1.0
    } else {
        10.0f32.powf(db.min(MAX_VOLUME_DB) * 0.05)
    }
}

/// Where a gain is after a block of `frames`: an exponential approach with time constant
/// `seconds`, snapped onto the target when it is there.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "block lengths and gains"
)]
fn approach(from: f32, to: f32, frames: usize, sample_rate: f64, seconds: f64) -> f32 {
    let factor = (-(frames as f64) / (sample_rate * seconds)).exp();
    let next = (f64::from(to) + f64::from(from - to) * factor) as f32;
    if (next - to).abs() < 1.0e-6 { to } else { next }
}

/// Multiplies the block by a gain moving linearly from `from` to `to`.
#[allow(
    clippy::float_cmp,
    reason = "unity on both ends leaves the audio untouched"
)]
fn ramp(audio: &mut AudioViewMut<'_>, from: f32, to: f32) {
    if from == 1.0 && to == 1.0 {
        return;
    }
    let frames = audio.frames();
    if frames == 0 {
        return;
    }
    #[allow(clippy::cast_precision_loss, reason = "block lengths")]
    let step = (to - from) / frames as f32;
    for ch in 0..audio.num_channels() {
        for (i, s) in audio.channel_mut(ch).iter_mut().enumerate() {
            #[allow(clippy::cast_precision_loss, reason = "block lengths")]
            let gain = from + step * i as f32;
            *s *= gain;
        }
    }
}

/// Mean energy per sample of the block (non-finite samples do not count).
fn energy(audio: &AudioViewMut<'_>) -> f64 {
    let (channels, frames) = (audio.num_channels(), audio.frames());
    if channels == 0 || frames == 0 {
        return 0.0;
    }
    let mut sum = 0.0f64;
    for ch in 0..channels {
        for s in audio.channel(ch) {
            let value = f64::from(*s);
            if value.is_finite() {
                sum += value * value;
            }
        }
    }
    #[allow(clippy::cast_precision_loss, reason = "block sizes")]
    let count = (channels * frames) as f64;
    sum / count
}

/// Audio-thread state of a slot's trim and matching.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HostLevelsRt {
    settings: HostLevels,
    input_gain: f32,
    output_gain: f32,
    source_energy: f64,
    processed_energy: f64,
    block_energy: f64,
    observed: u64,
    /// The matched gain in dB (what the project stores and the UI shows).
    matched_db: f32,
    active: bool,
    matching: bool,
    sample_rate: f64,
}

impl HostLevelsRt {
    pub(crate) fn new(settings: HostLevels, sample_rate: f64) -> Self {
        let matched_db = if settings.match_output {
            safe_trim(settings.compensation_db)
        } else {
            0.0
        };
        Self {
            settings,
            input_gain: trim_gain(settings.input_db),
            output_gain: trim_gain(settings.output_db) * trim_gain(matched_db),
            source_energy: 0.0,
            processed_energy: 0.0,
            block_energy: 0.0,
            observed: 0,
            matched_db,
            active: false,
            matching: false,
            sample_rate: if sample_rate.is_finite() && sample_rate > 1.0 {
                sample_rate
            } else {
                44_100.0
            },
        }
    }

    /// New settings from the control side (the gains glide there).
    pub(crate) fn set(&mut self, settings: HostLevels) {
        if settings.match_output && !self.settings.match_output {
            self.matched_db = safe_trim(settings.compensation_db);
        }
        self.settings = settings;
    }

    /// Takes over the running gains and the learned match of the slot's previous plan.
    pub(crate) fn carry_from(&mut self, old: &Self) {
        let settings = self.settings;
        *self = *old;
        self.settings = settings;
    }

    /// The matched gain in dB.
    pub(crate) fn matched_db(&self) -> f32 {
        self.matched_db
    }

    /// In front of the plug-in: measures the source for matching and applies the input trim.
    #[allow(
        clippy::float_cmp,
        reason = "exact unity and 0 dB select the untouched path"
    )]
    pub(crate) fn before(&mut self, audio: &mut AudioViewMut<'_>, instrument: bool) {
        let s = self.settings;
        self.matching = s.match_output && !instrument && audio.num_channels() > 0;
        self.active = self.matching
            || s.input_db != 0.0
            || s.output_db != 0.0
            || self.input_gain != 1.0
            || self.output_gain != 1.0;
        if !self.active || audio.frames() == 0 {
            return;
        }
        self.block_energy = if self.matching { energy(audio) } else { 0.0 };
        let target = if audio.num_channels() > 0 {
            trim_gain(s.input_db)
        } else {
            1.0
        };
        let next = approach(
            self.input_gain,
            target,
            audio.frames(),
            self.sample_rate,
            0.010,
        );
        ramp(audio, self.input_gain, next);
        self.input_gain = next;
    }

    /// Behind the plug-in: the matched gain and the output trim.
    pub(crate) fn after(&mut self, audio: &mut AudioViewMut<'_>) {
        let frames = audio.frames();
        if !self.active || frames == 0 || audio.num_channels() == 0 {
            return;
        }
        let mut compensation = 1.0f32;
        if self.matching {
            #[allow(clippy::cast_precision_loss, reason = "block lengths")]
            let coefficient = (-(frames as f64) / (self.sample_rate * 0.4)).exp();
            self.source_energy =
                coefficient * self.source_energy + (1.0 - coefficient) * self.block_energy;
            self.processed_energy =
                coefficient * self.processed_energy + (1.0 - coefficient) * energy(audio);
            self.observed = (self.observed + frames as u64).min(1_000_000_000);
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a tenth of a second in frames"
            )]
            let enough = self.observed >= (self.sample_rate * 0.1) as u64;
            compensation =
                if enough && self.source_energy > 1.0e-10 && self.processed_energy > 1.0e-10 {
                    #[allow(clippy::cast_possible_truncation, reason = "a gain within ±24 dB")]
                    let gain = (self.source_energy / self.processed_energy)
                        .sqrt()
                        .clamp(0.063_095_734_448, 15.848_931_925)
                        as f32;
                    gain
                } else {
                    trim_gain(self.matched_db)
                };
        } else {
            self.source_energy = 0.0;
            self.processed_energy = 0.0;
            self.observed = 0;
        }
        self.matched_db = 20.0 * compensation.log10();
        // The output trim stays an offset on top of the matched gain.
        let target = trim_gain(self.settings.output_db) * compensation;
        let seconds = if self.matching { 0.05 } else { 0.010 };
        let next = approach(self.output_gain, target, frames, self.sample_rate, seconds);
        ramp(audio, self.output_gain, next);
        self.output_gain = next;
    }
}

/// A key of the pitch table: nothing held.
const FREE: i8 = -1;
/// A key whose shifted note fell out of range and was dropped.
const DROPPED: i8 = -2;

/// Audio-thread state of an instrument's volume and pitch.
pub(crate) struct InstrumentHostRt {
    settings: InstrumentHost,
    gain: f32,
    /// Per (channel, key as played): the key the instrument got, [`FREE`] or [`DROPPED`].
    held: [i8; 16 * 128],
    /// Held notes that sound on another key than played (or were dropped).
    shifted: u32,
    sample_rate: f64,
}

impl core::fmt::Debug for InstrumentHostRt {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("InstrumentHostRt")
            .field("settings", &self.settings)
            .field("shifted", &self.shifted)
            .finish_non_exhaustive()
    }
}

fn slot(channel: u8, key: u8) -> usize {
    (usize::from(channel & 0x0f) << 7) | usize::from(key & 0x7f)
}

impl InstrumentHostRt {
    pub(crate) fn new(settings: InstrumentHost, sample_rate: f64) -> Self {
        Self {
            settings,
            gain: volume_gain(settings.volume_db),
            held: [FREE; 16 * 128],
            shifted: 0,
            sample_rate: if sample_rate.is_finite() && sample_rate > 1.0 {
                sample_rate
            } else {
                44_100.0
            },
        }
    }

    pub(crate) fn set(&mut self, settings: InstrumentHost) {
        self.settings = settings;
    }

    pub(crate) fn settings(&self) -> InstrumentHost {
        self.settings
    }

    /// Takes over the held notes and the running gain of the previous plan.
    pub(crate) fn carry_from(&mut self, old: &Self) {
        self.gain = old.gain;
        self.held = old.held;
        self.shifted = old.shifted;
    }

    /// Forgets the held notes (the instrument was reset).
    pub(crate) fn reset(&mut self) {
        self.held = [FREE; 16 * 128];
        self.shifted = 0;
    }

    fn release(&mut self, index: usize, played: u8) {
        if let Some(entry) = self.held.get_mut(index) {
            if *entry != i8::try_from(played).unwrap_or(FREE) && *entry != FREE {
                self.shifted = self.shifted.saturating_sub(1);
            }
            *entry = FREE;
        }
    }

    /// Writes the events the instrument should hear into `out` (emptied first): the notes of
    /// `events` shifted by the pitch. Returns `false` when nothing moves (pitch 0 and no
    /// shifted note held): `events` is then what the instrument hears and `out` is not used.
    /// Real-time safe.
    pub(crate) fn transpose(&mut self, events: &[Event], out: &mut EventBuffer) -> bool {
        let shift = self.settings.pitch.clamp(-MAX_PITCH, MAX_PITCH);
        if shift == 0 && self.shifted == 0 {
            // Unshifted notes are still tracked: a pitch change may come while they sound.
            for event in events {
                match event.body {
                    EventBody::NoteOn { channel, key, .. } => {
                        if let Some(entry) = self.held.get_mut(slot(channel, key)) {
                            *entry = i8::try_from(key & 0x7f).unwrap_or(FREE);
                        }
                    }
                    EventBody::NoteOff { channel, key, .. }
                    | EventBody::NoteChoke { channel, key, .. } => {
                        if let Some(entry) = self.held.get_mut(slot(channel, key)) {
                            *entry = FREE;
                        }
                    }
                    _ => {}
                }
            }
            return false;
        }
        out.clear();
        for event in events {
            let mut body = event.body;
            match &mut body {
                EventBody::NoteOn { channel, key, .. } => {
                    let (played, index) = (*key & 0x7f, slot(*channel, *key));
                    let target = i32::from(played) + shift;
                    let entry = self.held.get(index).copied().unwrap_or(FREE);
                    if entry >= 0 && i32::from(entry) != target {
                        // Played again after a pitch change: the old copy ends first.
                        let _ = out.push(Event {
                            body: EventBody::NoteOff {
                                channel: *channel,
                                key: entry.unsigned_abs(),
                                velocity: 0.0,
                                note_id: -1,
                            },
                            ..*event
                        });
                    }
                    if entry != FREE {
                        self.release(index, played);
                    }
                    let Ok(shifted) = u8::try_from(target).map(|k| k.min(127)) else {
                        self.mark(index, DROPPED);
                        continue;
                    };
                    if target > 127 {
                        self.mark(index, DROPPED);
                        continue;
                    }
                    if let Some(slot) = self.held.get_mut(index) {
                        *slot = i8::try_from(shifted).unwrap_or(FREE);
                    }
                    if shifted != played {
                        self.shifted += 1;
                    }
                    *key = shifted;
                }
                EventBody::NoteOff { channel, key, .. }
                | EventBody::NoteChoke { channel, key, .. } => {
                    let (played, index) = (*key & 0x7f, slot(*channel, *key));
                    let entry = self.held.get(index).copied().unwrap_or(FREE);
                    if entry == DROPPED {
                        self.release(index, played);
                        continue;
                    }
                    let target = if entry == FREE {
                        i32::from(played) + shift
                    } else {
                        self.release(index, played);
                        i32::from(entry)
                    };
                    match u8::try_from(target) {
                        Ok(shifted) if shifted <= 127 => *key = shifted,
                        _ => continue,
                    }
                }
                EventBody::PolyPressure { channel, key, .. } => {
                    let played = *key & 0x7f;
                    let entry = self.held.get(slot(*channel, *key)).copied().unwrap_or(FREE);
                    if entry == DROPPED {
                        continue;
                    }
                    let target = if entry == FREE {
                        i32::from(played) + shift
                    } else {
                        i32::from(entry)
                    };
                    match u8::try_from(target) {
                        Ok(shifted) if shifted <= 127 => *key = shifted,
                        _ => continue,
                    }
                }
                EventBody::ControlChange {
                    channel,
                    controller,
                    ..
                } if *controller == 120 || *controller == 123 => {
                    // All notes off / all sound off: the channel's notes are forgotten.
                    let base = usize::from(*channel & 0x0f) << 7;
                    for key in 0..128u8 {
                        self.release(base | usize::from(key), key);
                    }
                }
                _ => {}
            }
            let _ = out.push(Event { body, ..*event });
        }
        true
    }

    fn mark(&mut self, index: usize, value: i8) {
        if let Some(slot) = self.held.get_mut(index) {
            *slot = value;
        }
        self.shifted += 1;
    }

    /// Volume behind the instrument. Real-time safe.
    #[allow(
        clippy::float_cmp,
        reason = "unity on both ends leaves the audio untouched"
    )]
    pub(crate) fn apply_volume(&mut self, audio: &mut AudioViewMut<'_>) {
        let target = volume_gain(self.settings.volume_db);
        if audio.frames() == 0 || audio.num_channels() == 0 || (self.gain == 1.0 && target == 1.0) {
            return;
        }
        let next = approach(self.gain, target, audio.frames(), self.sample_rate, 0.010);
        ramp(audio, self.gain, next);
        self.gain = next;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::float_cmp, reason = "tests")]

    use hyperion_core::AudioBuffer;

    use super::*;

    fn dc(value: f32, frames: usize) -> AudioBuffer {
        let mut buffer = AudioBuffer::new(2, frames);
        buffer.set_frames(frames);
        buffer.channel_mut(0).fill(value);
        buffer.channel_mut(1).fill(value);
        buffer
    }

    #[test]
    fn trims_scale_the_block_and_unity_leaves_it_alone() {
        let mut neutral = HostLevelsRt::new(HostLevels::default(), 48_000.0);
        let mut audio = dc(0.3, 64);
        neutral.before(&mut audio.view_mut(), false);
        neutral.after(&mut audio.view_mut());
        assert!(audio.channel(0).iter().all(|s| *s == 0.3));

        let mut trimmed = HostLevelsRt::new(
            HostLevels {
                input_db: 6.0,
                output_db: -12.0,
                ..HostLevels::default()
            },
            48_000.0,
        );
        let mut audio = dc(0.5, 64);
        trimmed.before(&mut audio.view_mut(), false);
        assert!((audio.channel(0)[63] - 0.5 * 10f32.powf(0.3)).abs() < 1e-6);
        trimmed.after(&mut audio.view_mut());
        assert!((audio.channel(1)[0] - 0.5 * 10f32.powf(0.3) * 10f32.powf(-0.6)).abs() < 1e-6);

        // A change glides: after one 64-frame block the gain is on its way, not there.
        trimmed.set(HostLevels::default());
        let mut audio = dc(1.0, 64);
        trimmed.before(&mut audio.view_mut(), false);
        let last = audio.channel(0)[63];
        assert!(last > 1.0 && last < 10f32.powf(0.3), "{last}");
    }

    #[test]
    fn matching_brings_the_output_back_to_the_input_level() {
        let mut levels = HostLevelsRt::new(
            HostLevels {
                match_output: true,
                ..HostLevels::default()
            },
            48_000.0,
        );
        // A "plug-in" that halves the level.
        let mut last = 0.0;
        for _ in 0..400 {
            let mut audio = dc(0.4, 256);
            levels.before(&mut audio.view_mut(), false);
            for ch in 0..2 {
                for s in audio.channel_mut(ch) {
                    *s *= 0.5;
                }
            }
            levels.after(&mut audio.view_mut());
            last = audio.channel(0)[255];
        }
        assert!((last - 0.4).abs() < 1e-3, "{last}");
        assert!((levels.matched_db() - 6.0206).abs() < 0.01);
        // An instrument is never matched.
        let mut audio = dc(0.4, 256);
        levels.before(&mut audio.view_mut(), true);
        assert!(!levels.matching);
    }

    fn note(on: bool, key: u8) -> Event {
        Event::new(
            0,
            if on {
                EventBody::NoteOn {
                    channel: 0,
                    key,
                    velocity: 1.0,
                    note_id: -1,
                    tuning: 0.0,
                }
            } else {
                EventBody::NoteOff {
                    channel: 0,
                    key,
                    velocity: 0.0,
                    note_id: -1,
                }
            },
        )
    }

    fn keys(events: &EventBuffer) -> Vec<(bool, u8)> {
        events
            .as_slice()
            .iter()
            .filter_map(|e| match e.body {
                EventBody::NoteOn { key, .. } => Some((true, key)),
                EventBody::NoteOff { key, .. } => Some((false, key)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_note_off_follows_the_key_its_note_on_was_sent_with() {
        let mut host = InstrumentHostRt::new(
            InstrumentHost {
                volume_db: 0.0,
                pitch: 12,
            },
            48_000.0,
        );
        let mut out = EventBuffer::with_capacity(16);
        assert!(host.transpose(&[note(true, 60)], &mut out));
        assert_eq!(keys(&out), vec![(true, 72)]);
        // The pitch goes back to 0 while the note sounds: its note-off still ends key 72.
        host.set(InstrumentHost::default());
        assert!(host.transpose(&[note(false, 60)], &mut out));
        assert_eq!(keys(&out), vec![(false, 72)]);
        // Nothing shifted is held any more: the events pass as they are.
        assert!(!host.transpose(&[note(true, 60), note(false, 60)], &mut out));

        // Out of range: the note and its note-off are dropped.
        host.set(InstrumentHost {
            volume_db: 0.0,
            pitch: 24,
        });
        assert!(host.transpose(&[note(true, 120), note(false, 120)], &mut out));
        assert!(keys(&out).is_empty());
        assert_eq!(host.shifted, 0);
    }

    #[test]
    fn lane_values_map_like_the_legacy_lanes() {
        assert_eq!(volume_from_lane(0.0), -100.0);
        assert_eq!(volume_from_lane(1.0), 12.0);
        assert!((volume_from_lane(60.0 / 72.0)).abs() < 1e-4);
        assert_eq!(pitch_from_lane(0.5), 0);
        assert_eq!(pitch_from_lane(0.0), -24);
        assert_eq!(pitch_from_lane(1.0), 24);
        assert_eq!(pitch_from_lane(31.0 / 48.0), 7);
        assert_eq!(pitch_from_lane(f32::NAN), 0);
    }

    #[test]
    fn volume_glides_and_minus_infinity_is_silence() {
        let mut host = InstrumentHostRt::new(
            InstrumentHost {
                volume_db: -6.0,
                pitch: 0,
            },
            48_000.0,
        );
        let mut audio = dc(1.0, 64);
        host.apply_volume(&mut audio.view_mut());
        assert!((audio.channel(0)[0] - 10f32.powf(-0.3)).abs() < 1e-6);
        host.set(InstrumentHost {
            volume_db: -100.0,
            pitch: 0,
        });
        for _ in 0..200 {
            let mut audio = dc(1.0, 64);
            host.apply_volume(&mut audio.view_mut());
        }
        let mut audio = dc(1.0, 64);
        host.apply_volume(&mut audio.view_mut());
        assert_eq!(audio.channel(0)[63], 0.0);
    }
}
