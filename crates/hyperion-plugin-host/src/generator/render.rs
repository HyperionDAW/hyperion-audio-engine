//! Playing a sound in the worker: restoring it, rendering a drum preview and probing whether it
//! is audible.
//!
//! The functions work on any [`SoundInstrument`]; the worker uses [`super::HostedInstrument`]
//! (a hosted plug-in), the tests a small synthetic instrument. Everything here runs on the
//! worker's main thread with an unattached instance, never on an audio thread.

use std::path::Path;
use std::time::{Duration, Instant};

use hyperion_core::{Event, EventBody, SampleTime, TimeSignature, TransportInfo};

use super::Sound;

/// Sample rate of previews and probes.
pub const SAMPLE_RATE: f64 = 44_100.0;
/// Longest a controller is given to settle.
pub const MAX_SETTLE: Duration = Duration::from_millis(5000);
/// A sound is audible when a sample reaches this level.
pub const AUDIBLE_PEAK: f32 = 0.001;
/// Note velocity of previews and probes (MIDI 110).
pub const VELOCITY: f32 = 110.0 / 127.0;
/// Most channels an instance may have.
pub const MAX_CHANNELS: usize = 64;

/// Drum preview: block size, length (3 s), note-off position (0.25 s).
pub const DRUM_BLOCK: u32 = 256;
/// Frames rendered for a drum preview.
pub const DRUM_FRAMES: usize = 132_300;
/// Frame of the drum preview's note-off.
pub const DRUM_NOTE_OFF: usize = 11_025;
/// Preview content starts this many frames before the first sound.
const DRUM_PRE_ROLL: usize = 16;
/// And ends this many frames after the last sound.
const DRUM_TAIL: usize = 512;
/// Preview peaks above this are scaled down to it.
const DRUM_MAX_PEAK: f32 = 0.95;
/// The first and last sound are the samples above this level.
const DRUM_ACTIVITY: f32 = 0.0001;

/// Probe: block size, frames per note (4 s), default notes around the sound's own.
pub const PROBE_BLOCK: u32 = 512;
/// Frames played per probed note.
pub const PROBE_NOTE_FRAMES: usize = 4 * 44_100;
/// Low and high register of a probe without required notes.
pub const PROBE_REGISTERS: [u8; 2] = [36, 72];
/// MIDI controller "All Sound Off".
pub(super) const ALL_SOUND_OFF: u8 = 120;

/// The instance the worker plays. Programs are the host programs (VST3 unit programs, CLAP
/// presets); states are legacy project slot blobs.
pub trait SoundInstrument {
    /// Number of host programs.
    fn program_count(&self) -> usize;
    /// Name of program `index`.
    fn program_name(&self, index: usize) -> String;
    /// Selects program `index`.
    ///
    /// # Errors
    /// The plug-in refused or crashed.
    fn select_program(&mut self, index: usize) -> Result<(), String>;
    /// Loads a complete state.
    ///
    /// # Errors
    /// The plug-in refused or crashed.
    fn load_state(&mut self, state: &[u8]) -> Result<(), String>;
    /// Saves the complete state.
    ///
    /// # Errors
    /// The plug-in refused or crashed.
    fn save_state(&mut self) -> Result<Vec<u8>, String>;
    /// Whether the instrument takes notes.
    fn accepts_notes(&self) -> bool;
    /// Input channels over all buses.
    fn input_channels(&self) -> usize;
    /// Output channels over all buses ([`SoundInstrument::output`] indices).
    fn output_channels(&self) -> usize;
    /// Channels of the main output; they come first.
    fn main_channels(&self) -> usize {
        self.output_channels()
    }
    /// Frames the output comes after its events.
    fn latency_frames(&self) -> usize {
        0
    }
    /// Prepares offline processing.
    ///
    /// # Errors
    /// The plug-in refused or crashed.
    fn prepare(&mut self, sample_rate: f64, max_block: u32) -> Result<(), String>;
    /// Processes one block of silence plus `events`.
    ///
    /// # Errors
    /// The plug-in failed or crashed.
    fn process(
        &mut self,
        frames: u32,
        events: &[Event],
        transport: &TransportInfo,
    ) -> Result<(), String>;
    /// Output channel `channel` of the last block (`frames` samples).
    fn output(&self, channel: usize) -> &[f32];
    /// Ends processing.
    fn release(&mut self);
    /// Lets the controller finish work (main-thread callbacks, loading).
    fn idle(&mut self) {}
}

/// Message shown when a program sound's preset is gone.
pub const PRESET_GONE: &str = "Preset is no longer available; refresh Generator Sounds.";
/// Message shown when a saved state is refused.
pub const STATE_REFUSED: &str = "Could not restore the saved instrument sound.";

/// Puts `sound` on the instance: its state, or its program when the program still has the
/// sound's name. A raw instrument picked by name (program 0 named like the plug-in) keeps its
/// default state.
///
/// # Errors
/// [`PRESET_GONE`] or [`STATE_REFUSED`].
pub fn restore_sound(instrument: &mut dyn SoundInstrument, sound: &Sound) -> Result<(), String> {
    if !sound.state.is_empty() {
        return instrument
            .load_state(&sound.state)
            .map_err(|_| STATE_REFUSED.to_owned());
    }
    let name = sound.name.trim();
    if sound.program == 0 && name.to_lowercase() == sound.plugin.name.trim().to_lowercase() {
        return Ok(());
    }
    let index = usize::try_from(sound.program).ok();
    match index {
        Some(i) if i < instrument.program_count() && instrument.program_name(i).trim() == name => {
            instrument
                .select_program(i)
                .map_err(|_| STATE_REFUSED.to_owned())
        }
        _ => Err(PRESET_GONE.to_owned()),
    }
}

/// The instance's complete state, `None` when it is empty or cannot be saved.
pub fn capture_state(instrument: &mut dyn SoundInstrument) -> Option<Vec<u8>> {
    instrument.save_state().ok().filter(|s| !s.is_empty())
}

/// Gives the controller time to finish loading (sample libraries complete through
/// main-thread callbacks), up to [`MAX_SETTLE`].
pub fn settle(instrument: &mut dyn SoundInstrument, time: Duration) {
    let until = Instant::now() + time.min(MAX_SETTLE);
    loop {
        instrument.idle();
        pump_messages(Duration::from_millis(5));
        if Instant::now() >= until {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Dispatches this thread's window messages for up to `budget` (Windows; elsewhere nothing).
#[cfg(target_os = "windows")]
fn pump_messages(budget: Duration) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };
    let until = Instant::now() + budget;
    // SAFETY: an all-zero MSG is a valid out buffer.
    let mut msg: MSG = unsafe { core::mem::zeroed() };
    while Instant::now() < until {
        // SAFETY: `msg` is a valid out pointer; a null window handle reads this thread's queue.
        let got = unsafe { PeekMessageW(&raw mut msg, core::ptr::null_mut(), 0, 0, PM_REMOVE) };
        if got == 0 {
            break;
        }
        // SAFETY: `msg` was filled by PeekMessageW.
        unsafe {
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn pump_messages(_budget: Duration) {}

fn note_on(frame: u32, channel: u8, key: u8) -> Event {
    Event::new(
        frame,
        EventBody::NoteOn {
            channel,
            key,
            velocity: VELOCITY,
            note_id: -1,
            tuning: 0.0,
        },
    )
}

/// A drum preview: the rendered samples of both channels and where its sound starts and ends.
#[derive(Debug, Clone, PartialEq)]
pub struct DrumPreview {
    /// Left channel, trimmed, scaled and faded.
    pub left: Vec<f32>,
    /// Right channel.
    pub right: Vec<f32>,
}

/// Renders `sound` as a one-shot (note on at 0, note off at 0.25 s, 3 s at 44.1 kHz, first
/// MIDI channel) after restoring it and letting the controller settle for `settle_time`. The result starts
/// 16 frames before the first sound and ends 512 frames after the last, peaks at most 0.95 and
/// fades in over 8 and out over up to 128 frames. A mono instrument plays on both channels.
///
/// `None` when the sound cannot be restored, the layout is unusable, any sample is not finite or
/// the sound is silent.
pub fn render_drum(
    instrument: &mut dyn SoundInstrument,
    sound: &Sound,
    settle_time: Duration,
) -> Option<DrumPreview> {
    if instrument.prepare(SAMPLE_RATE, DRUM_BLOCK).is_err() {
        return None;
    }
    let rendered = render_prepared_drum(instrument, sound, settle_time);
    instrument.release();
    let (mut left, mut right) = rendered?;

    let peak = left
        .iter()
        .chain(&right)
        .fold(0.0f32, |peak, s| peak.max(s.abs()));
    let active = |s: &f32| s.abs() > DRUM_ACTIVITY;
    let first = left
        .iter()
        .zip(&right)
        .position(|(l, r)| active(l) || active(r))?;
    let last = left
        .iter()
        .zip(&right)
        .rposition(|(l, r)| active(l) || active(r))?;
    if peak < AUDIBLE_PEAK || last <= first {
        return None;
    }
    let start = first.saturating_sub(DRUM_PRE_ROLL);
    let length = (DRUM_FRAMES - start).min(last - start + DRUM_TAIL);
    let gain = if peak > DRUM_MAX_PEAK {
        DRUM_MAX_PEAK / peak
    } else {
        1.0
    };
    let fade_out = (length / 4).min(128);
    let fade_in = fade_out.min(8);
    for channel in [&mut left, &mut right] {
        let samples = &mut channel[start..start + length];
        for s in samples.iter_mut() {
            *s *= gain;
        }
        ramp(&mut samples[..fade_in], 0.0, 1.0);
        let tail = length - fade_out;
        ramp(&mut samples[tail..], 1.0, 0.0);
    }
    Some(DrumPreview {
        left: left[start..start + length].to_vec(),
        right: right[start..start + length].to_vec(),
    })
}

/// Linear gain ramp: sample `i` of `n` gets `from + i * (to - from) / n`.
#[allow(clippy::cast_precision_loss, reason = "ramps are at most 128 frames")]
fn ramp(samples: &mut [f32], from: f32, to: f32) {
    if samples.is_empty() {
        return;
    }
    let step = (to - from) / samples.len() as f32;
    for (i, s) in samples.iter_mut().enumerate() {
        *s *= from + i as f32 * step;
    }
}

fn render_prepared_drum(
    instrument: &mut dyn SoundInstrument,
    sound: &Sound,
    settle_time: Duration,
) -> Option<(Vec<f32>, Vec<f32>)> {
    // Some instruments reset their patch while preparing: restore afterwards.
    restore_sound(instrument, sound).ok()?;
    settle(instrument, settle_time);
    let outputs = instrument.output_channels();
    let channels = instrument.input_channels().max(outputs).max(2);
    if channels > MAX_CHANNELS || outputs == 0 {
        return None;
    }
    let transport = TransportInfo {
        sample_rate: SAMPLE_RATE,
        ..TransportInfo::default()
    };
    let mut left = vec![0.0f32; DRUM_FRAMES];
    let mut right = vec![0.0f32; DRUM_FRAMES];
    let block = DRUM_BLOCK as usize;
    let mut events = Vec::with_capacity(2);
    for start in (0..DRUM_FRAMES).step_by(block) {
        let count = block.min(DRUM_FRAMES - start);
        events.clear();
        if start == 0 {
            events.push(note_on(0, 0, sound.note));
        }
        if (start..start + block).contains(&DRUM_NOTE_OFF) {
            let frame = u32::try_from(DRUM_NOTE_OFF - start).unwrap_or(0);
            events.push(Event::new(
                frame,
                EventBody::NoteOff {
                    channel: 0,
                    key: sound.note,
                    velocity: 0.0,
                    note_id: -1,
                },
            ));
        }
        instrument.process(DRUM_BLOCK, &events, &transport).ok()?;
        for (index, target) in [&mut left, &mut right].into_iter().enumerate() {
            let source = instrument.output(index.min(outputs - 1));
            for (out, &value) in target[start..start + count].iter_mut().zip(source) {
                if !value.is_finite() {
                    return None;
                }
                *out = value;
            }
        }
    }
    Some((left, right))
}

/// Renders a drum preview and writes it as a 24-bit stereo WAV file at 44.1 kHz.
pub fn render_drum_file(
    instrument: &mut dyn SoundInstrument,
    sound: &Sound,
    output: &Path,
    settle_time: Duration,
) -> bool {
    render_drum(instrument, sound, settle_time).is_some_and(|preview| {
        super::wav::write_stereo_24(output, 44_100, &preview.left, &preview.right).is_ok()
    })
}

/// What a probe found (the worker's `AUDIO_CHECK` file).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeReport {
    /// The sound is audible.
    pub audible: bool,
    /// Why not (`restore-state: ...`, `unsupported-midi-or-audio-layout`, `nonfinite-audio`,
    /// `inaudible-required-register`, `inaudible-preset`, `plugin-exception`); empty when audible.
    pub failure: String,
    /// Input channels over all buses.
    pub input_channels: usize,
    /// Output channels over all buses.
    pub output_channels: usize,
    /// The last note played, `-1` before any.
    pub last_note: i32,
    /// Frames processed.
    pub processed_frames: u64,
    /// Peak of every probed note.
    pub note_peaks: Vec<(u8, f32)>,
}

impl ProbeReport {
    fn fail(mut self, reason: impl Into<String>) -> Self {
        self.audible = false;
        self.failure = reason.into();
        self
    }
}

/// Probes whether `sound` is audible on a moving transport (120 BPM, 4/4, playing), so
/// tempo-synced and arpeggiated patches sound too. Each note gets an "All Sound Off" block
/// first (some wrappers reset every voice of a block carrying it), then four seconds from one
/// note-on at velocity 110 on the sound's audition channel.
///
/// With [`Sound::audition_notes`] every note must sound; otherwise the first audible of a low
/// note, the sound's own note and a high note passes.
pub fn probe(
    instrument: &mut dyn SoundInstrument,
    sound: &Sound,
    settle_time: Duration,
) -> ProbeReport {
    let report = ProbeReport {
        last_note: -1,
        ..ProbeReport::default()
    };
    if let Err(e) = instrument.prepare(SAMPLE_RATE, PROBE_BLOCK) {
        return report.fail(format!("plugin-exception: {e}"));
    }
    let report = probe_prepared(instrument, sound, settle_time, report);
    instrument.release();
    report
}

fn probe_prepared(
    instrument: &mut dyn SoundInstrument,
    sound: &Sound,
    settle_time: Duration,
    mut report: ProbeReport,
) -> ProbeReport {
    if let Err(e) = restore_sound(instrument, sound) {
        return report.fail(format!("restore-state: {e}"));
    }
    report.input_channels = instrument.input_channels();
    report.output_channels = instrument.output_channels();
    let channels = report.input_channels.max(report.output_channels);
    if !instrument.accepts_notes() || report.output_channels < 1 || channels > MAX_CHANNELS {
        return report.fail("unsupported-midi-or-audio-layout");
    }
    settle(instrument, settle_time);

    let required = !sound.audition_notes.is_empty();
    let notes = if required {
        sound.audition_notes.clone()
    } else {
        vec![PROBE_REGISTERS[0], sound.note, PROBE_REGISTERS[1]]
    };
    let channel = sound.audition_channel.clamp(1, 16) - 1;
    let mut clock = ProbeClock::default();
    for note in notes {
        report.last_note = i32::from(note);
        let reset = [Event::new(
            0,
            EventBody::ControlChange {
                channel,
                controller: ALL_SOUND_OFF,
                value: 0,
            },
        )];
        if instrument
            .process(PROBE_BLOCK, &reset, &clock.transport())
            .is_err()
        {
            return report.fail("plugin-exception");
        }
        clock.advance(&mut report);
        let mut peak = 0.0f32;
        let start = [note_on(0, channel, note)];
        for offset in (0..PROBE_NOTE_FRAMES).step_by(PROBE_BLOCK as usize) {
            let events: &[Event] = if offset == 0 { &start } else { &[] };
            if instrument
                .process(PROBE_BLOCK, events, &clock.transport())
                .is_err()
            {
                return report.fail("plugin-exception");
            }
            clock.advance(&mut report);
            for c in 0..report.output_channels {
                for &value in instrument.output(c) {
                    if !value.is_finite() {
                        return report.fail("nonfinite-audio");
                    }
                    peak = peak.max(value.abs());
                }
            }
        }
        report.note_peaks.push((note, peak));
        if required && peak < AUDIBLE_PEAK {
            return report.fail("inaudible-required-register");
        }
        if !required && peak >= AUDIBLE_PEAK {
            report.audible = true;
            return report;
        }
    }
    if required {
        report.audible = true;
        report
    } else {
        report.fail("inaudible-preset")
    }
}

/// The probe's moving transport.
#[derive(Default)]
pub(super) struct ProbeClock {
    samples: i64,
}

impl ProbeClock {
    #[allow(clippy::cast_precision_loss, reason = "probe positions stay small")]
    pub(super) fn transport(&self) -> TransportInfo {
        let seconds = self.samples as f64 / SAMPLE_RATE;
        TransportInfo {
            sample_rate: SAMPLE_RATE,
            playing: true,
            position: SampleTime(self.samples),
            position_beats: seconds * 2.0,
            bar_start_beats: (seconds * 0.5).floor() * 4.0,
            tempo_bpm: 120.0,
            time_signature: TimeSignature::COMMON,
            ..TransportInfo::default()
        }
    }

    /// Moves on by one block of `frames`.
    pub(super) fn step(&mut self, frames: u32) {
        self.samples += i64::from(frames);
    }

    fn advance(&mut self, report: &mut ProbeReport) {
        self.step(PROBE_BLOCK);
        report.processed_frames += u64::from(PROBE_BLOCK);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::generator::Role;
    use crate::legacy::CatalogueEntry;

    /// A synthetic instrument in the spirit of the legacy regression fixture: a key starts a
    /// falling ramp of `HIT_FRAMES` frames from 1.2 on the left, the right at a quarter.
    pub(crate) struct TestHit {
        pub programs: Vec<String>,
        pub current: usize,
        pub state: Vec<u8>,
        pub silent: bool,
        pub nan: bool,
        /// Keys at or above this are silent (register tests).
        pub highest_key: u8,
        pub outputs: usize,
        pub prepared: Option<u32>,
        left: Vec<f32>,
        right: Vec<f32>,
        playing: Option<usize>,
        pub notes_seen: Vec<(u8, u8)>,
        pub resets_seen: usize,
        pub transports: Vec<bool>,
    }

    pub(crate) const HIT_FRAMES: usize = 4000;

    impl TestHit {
        pub(crate) fn new() -> Self {
            Self {
                programs: vec!["Init".into(), "Kick Hard".into(), "Deep Bass".into()],
                current: 0,
                state: vec![7],
                silent: false,
                nan: false,
                highest_key: 128,
                outputs: 2,
                prepared: None,
                left: Vec::new(),
                right: Vec::new(),
                playing: None,
                notes_seen: Vec::new(),
                resets_seen: 0,
                transports: Vec::new(),
            }
        }
    }

    impl SoundInstrument for TestHit {
        fn program_count(&self) -> usize {
            self.programs.len()
        }
        fn program_name(&self, index: usize) -> String {
            self.programs[index].clone()
        }
        fn select_program(&mut self, index: usize) -> Result<(), String> {
            self.current = index;
            Ok(())
        }
        fn load_state(&mut self, state: &[u8]) -> Result<(), String> {
            if state == b"bad" {
                return Err("refused".into());
            }
            self.state = state.to_vec();
            Ok(())
        }
        fn save_state(&mut self) -> Result<Vec<u8>, String> {
            Ok(self.state.clone())
        }
        fn accepts_notes(&self) -> bool {
            true
        }
        fn input_channels(&self) -> usize {
            0
        }
        fn output_channels(&self) -> usize {
            self.outputs
        }
        fn prepare(&mut self, _rate: f64, max_block: u32) -> Result<(), String> {
            self.prepared = Some(max_block);
            self.left = vec![0.0; max_block as usize];
            self.right = vec![0.0; max_block as usize];
            Ok(())
        }
        #[allow(clippy::cast_precision_loss, reason = "test ramp")]
        fn process(
            &mut self,
            frames: u32,
            events: &[Event],
            transport: &TransportInfo,
        ) -> Result<(), String> {
            assert!(self.prepared.is_some_and(|max| frames <= max));
            self.transports.push(transport.playing);
            let frames = frames as usize;
            let mut events = events.iter().peekable();
            for i in 0..frames {
                while let Some(event) = events.next_if(|e| e.frame as usize == i) {
                    match event.body {
                        EventBody::NoteOn { channel, key, .. } => {
                            self.notes_seen.push((channel, key));
                            if key < self.highest_key {
                                self.playing = Some(0);
                            }
                        }
                        EventBody::ControlChange {
                            controller: 120, ..
                        } => {
                            self.resets_seen += 1;
                            self.playing = None;
                        }
                        _ => {}
                    }
                }
                let value = match self.playing {
                    Some(n) if n < HIT_FRAMES && !self.silent => {
                        self.playing = Some(n + 1);
                        if self.nan {
                            f32::NAN
                        } else {
                            1.2 * (1.0 - n as f32 / HIT_FRAMES as f32)
                        }
                    }
                    _ => 0.0,
                };
                self.left[i] = value;
                self.right[i] = value * 0.25;
            }
            Ok(())
        }
        fn output(&self, channel: usize) -> &[f32] {
            if channel == 0 {
                &self.left
            } else {
                &self.right
            }
        }
        fn release(&mut self) {
            self.prepared = None;
            self.playing = None;
        }
    }

    pub(crate) fn sound(name: &str, role: Role, program: i32) -> Sound {
        let plugin = CatalogueEntry {
            name: "Test Hit".into(),
            instrument: true,
            ..CatalogueEntry::default()
        };
        let mut sound = Sound::new(plugin, name, role);
        sound.program = program;
        sound
    }

    #[test]
    fn restore_selects_programs_by_name_and_loads_states() {
        let mut hit = TestHit::new();
        restore_sound(&mut hit, &sound("Kick Hard", Role::Kick, 1)).unwrap();
        assert_eq!(hit.current, 1);
        assert_eq!(
            restore_sound(&mut hit, &sound("Kick Soft", Role::Kick, 1)),
            Err(PRESET_GONE.to_owned()),
            "renamed preset"
        );
        assert_eq!(
            restore_sound(&mut hit, &sound("Kick Hard", Role::Kick, 9)),
            Err(PRESET_GONE.to_owned()),
            "out of range"
        );
        // A raw instrument picked by name keeps its default.
        hit.current = 2;
        restore_sound(&mut hit, &sound(" test hit ", Role::Lead, 0)).unwrap();
        assert_eq!(hit.current, 2);
        let mut saved = sound("Mine", Role::Pad, -1);
        saved.state = vec![1, 2];
        restore_sound(&mut hit, &saved).unwrap();
        assert_eq!(hit.state, [1, 2]);
        saved.state = b"bad".to_vec();
        assert_eq!(
            restore_sound(&mut hit, &saved),
            Err(STATE_REFUSED.to_owned())
        );
        assert_eq!(capture_state(&mut hit), Some(vec![1, 2]));
        hit.state.clear();
        assert_eq!(capture_state(&mut hit), None, "empty states are not kept");
    }

    #[test]
    #[allow(clippy::float_cmp, reason = "exact fixture values")]
    fn drum_preview_is_trimmed_scaled_and_faded() {
        let mut hit = TestHit::new();
        let kick = sound("Kick Hard", Role::Kick, 1);
        let preview = render_drum(&mut hit, &kick, Duration::ZERO).unwrap();
        assert_eq!(hit.prepared, None, "released");
        assert_eq!(hit.current, 1, "restored after prepare");
        assert_eq!(hit.notes_seen, [(0, 60)], "one note on channel 1");
        assert!(preview.left.len() < 10_000);
        assert_eq!(preview.left.len(), HIT_FRAMES - 1 + DRUM_TAIL);
        let peak = preview.left.iter().fold(0.0f32, |p, s| p.max(s.abs()));
        assert!(peak > 0.8 && peak <= 0.951, "{peak}");
        assert_eq!(preview.left[0], 0.0, "fade-in starts at silence");
        assert_eq!(*preview.left.last().unwrap(), 0.0);
        let ratio = preview.right[100] / preview.left[100];
        assert!((ratio - 0.25).abs() < 0.002, "{ratio}");

        hit.silent = true;
        assert!(
            render_drum(&mut hit, &kick, Duration::ZERO).is_none(),
            "silent"
        );
        hit.silent = false;
        hit.nan = true;
        assert!(
            render_drum(&mut hit, &kick, Duration::ZERO).is_none(),
            "NaN"
        );
        hit.nan = false;
        assert!(
            render_drum(&mut hit, &sound("Gone", Role::Kick, 1), Duration::ZERO).is_none(),
            "stale preset"
        );
        hit.outputs = 1;
        let mono = render_drum(&mut hit, &kick, Duration::ZERO).unwrap();
        assert_eq!(mono.left, mono.right, "mono plays on both channels");
    }

    /// A hit whose controller takes the restored state only after some idle calls (sample
    /// libraries finishing on the main thread); until then its notes are lost.
    struct LateController {
        hit: TestHit,
        idles_left: Option<u32>,
        controller_loads: u32,
    }

    /// Idle calls a restored state needs before the controller has it.
    const CONTROLLER_IDLES: u32 = 3;

    impl SoundInstrument for LateController {
        fn program_count(&self) -> usize {
            self.hit.program_count()
        }
        fn program_name(&self, index: usize) -> String {
            self.hit.program_name(index)
        }
        fn select_program(&mut self, index: usize) -> Result<(), String> {
            self.idles_left = Some(CONTROLLER_IDLES);
            self.hit.select_program(index)
        }
        fn load_state(&mut self, state: &[u8]) -> Result<(), String> {
            self.idles_left = Some(CONTROLLER_IDLES);
            self.hit.load_state(state)
        }
        fn save_state(&mut self) -> Result<Vec<u8>, String> {
            self.hit.save_state()
        }
        fn accepts_notes(&self) -> bool {
            true
        }
        fn input_channels(&self) -> usize {
            0
        }
        fn output_channels(&self) -> usize {
            self.hit.output_channels()
        }
        fn prepare(&mut self, rate: f64, max_block: u32) -> Result<(), String> {
            self.hit.prepare(rate, max_block)
        }
        fn process(
            &mut self,
            frames: u32,
            events: &[Event],
            transport: &TransportInfo,
        ) -> Result<(), String> {
            if self.idles_left.is_some() {
                // Still loading: the notes are lost, the output stays silent.
                return self.hit.process(frames, &[], transport);
            }
            self.hit.process(frames, events, transport)
        }
        fn output(&self, channel: usize) -> &[f32] {
            self.hit.output(channel)
        }
        fn release(&mut self) {
            self.hit.release();
        }
        fn idle(&mut self) {
            match self.idles_left {
                Some(1) => {
                    self.idles_left = None;
                    self.controller_loads += 1;
                }
                Some(n) => self.idles_left = Some(n - 1),
                None => {}
            }
        }
    }

    /// As 1.x: a captured drum whose controller
    /// loads its restored state late is not published from a cold render (no settle time: no
    /// file, nothing loaded), and a render that waits for it plays its single trigger.
    #[test]
    fn a_drum_whose_controller_loads_late_is_waited_for() {
        let mut late = LateController {
            hit: TestHit::new(),
            idles_left: None,
            controller_loads: 0,
        };
        let mut captured = sound("Captured", Role::Kick, -1);
        captured.state = vec![3, 4];
        let dir =
            std::env::temp_dir().join(format!("hyperion-late-controller-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cold = dir.join("controller-cold.wav");
        assert!(!render_drum_file(
            &mut late,
            &captured,
            &cold,
            Duration::ZERO
        ));
        assert!(!cold.exists(), "a not yet loaded drum is not published");
        assert_eq!(late.controller_loads, 0);
        assert!(late.hit.notes_seen.is_empty(), "its note was lost");

        let warm = dir.join("controller-ready.wav");
        assert!(render_drum_file(
            &mut late,
            &captured,
            &warm,
            Duration::from_millis(200)
        ));
        assert!(warm.exists());
        assert_eq!(late.controller_loads, 1);
        assert_eq!(
            late.hit.notes_seen,
            [(0, 60)],
            "one trigger, after the load"
        );
        assert_eq!(late.hit.state, [3, 4]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[allow(clippy::float_cmp, reason = "exact fixture values")]
    fn probe_plays_registers_until_one_sounds() {
        let mut hit = TestHit::new();
        let lead = sound("Deep Bass", Role::Bass, 2);
        let report = probe(&mut hit, &lead, Duration::ZERO);
        assert!(report.audible, "{report:?}");
        assert_eq!(report.failure, "");
        assert_eq!(report.last_note, 36);
        assert_eq!(report.note_peaks.len(), 1);
        assert_eq!(report.output_channels, 2);
        assert_eq!(hit.resets_seen, 1);
        assert!(
            hit.transports.iter().all(|playing| *playing),
            "moving transport"
        );
        let blocks = 1 + PROBE_NOTE_FRAMES.div_ceil(PROBE_BLOCK as usize);
        assert_eq!(
            report.processed_frames,
            blocks as u64 * u64::from(PROBE_BLOCK)
        );
        assert_eq!(hit.prepared, None);

        // Only low keys sound: required high notes fail with the note that failed.
        hit.highest_key = 50;
        let mut registers = lead.clone();
        registers.audition_notes = vec![42, 60];
        registers.audition_channel = 3;
        let report = probe(&mut hit, &registers, Duration::ZERO);
        assert!(!report.audible);
        assert_eq!(report.failure, "inaudible-required-register");
        assert_eq!(report.last_note, 60);
        assert_eq!(report.note_peaks.len(), 2);
        assert!(report.note_peaks[0].1 >= AUDIBLE_PEAK && report.note_peaks[1].1 == 0.0);
        assert!(hit.notes_seen.iter().rev().take(2).all(|(ch, _)| *ch == 2));
        registers.audition_notes = vec![42];
        assert!(probe(&mut hit, &registers, Duration::ZERO).audible);

        hit.silent = true;
        let report = probe(&mut hit, &lead, Duration::ZERO);
        assert_eq!(report.failure, "inaudible-preset");
        assert_eq!(report.note_peaks.len(), 3);
        hit.silent = false;
        hit.nan = true;
        assert_eq!(
            probe(&mut hit, &lead, Duration::ZERO).failure,
            "nonfinite-audio"
        );
        hit.nan = false;
        let report = probe(&mut hit, &sound("Gone", Role::Lead, 2), Duration::ZERO);
        assert!(report.failure.starts_with("restore-state: "));
        assert_eq!(report.processed_frames, 0);
        hit.outputs = 0;
        assert_eq!(
            probe(&mut hit, &lead, Duration::ZERO).failure,
            "unsupported-midi-or-audio-layout"
        );
    }
}
