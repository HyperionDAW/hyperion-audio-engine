//! The worker side of the measurement: loads each preset, plays a few notes and writes what
//! they sound like to a journal the application reads while it grows.
//!
//! The journal is a text file with one line per step, each ended by a line feed:
//!
//! ```text
//! program <index> <name>     one of the plug-in's programs, when the input asks for them
//! ready                      the plug-in is loaded
//! failed <reason>            the plug-in cannot be measured at all
//! begin <index>              playing sound <index> of the input file
//! done <index> <ms> <xml>    its outcome
//! ```
//!
//! After a preset that broke the instance or left a window open the worker ends with
//! [`EXIT_RESTART`]; the application starts a new one for the rest.

use std::fs::File;
use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use hyperion_compat::{XmlStyle, XmlTag};
use hyperion_core::{Event, EventBody};
use hyperion_dsp::played_note::{Meter, Note};

use super::clock::StepClock;
use super::plan::{Part, Preset, Strike, strikes};
use super::{Measured, Outcome, Reason, parse_outcome, process, put_outcome};
use crate::generator::render::{
    ALL_SOUND_OFF, MAX_CHANNELS, PRESET_GONE, PROBE_BLOCK, ProbeClock, SAMPLE_RATE,
    SoundInstrument, restore_sound, settle,
};
use crate::generator::worker::MAX_PROGRAMS;
use crate::generator::{EXIT_FAILED, HostedInstrument, Sound, catalogue};
use crate::legacy::known_plugins::atomic_replace_text;

/// Frames of a second.
pub(super) const SECOND: usize = 44_100;
/// Frames of one 4/4 bar at the transport's 120 BPM: every note starts on a bar line and has
/// the whole bar.
pub const BAR_FRAMES: usize = 2 * SECOND;
/// Frames of one block, 10 ms: note starts, note ends and bar lines all fall on its first frame.
const BLOCK: usize = SECOND / 100;
/// The worker ends with this code when the rest needs a new process.
pub(super) const EXIT_RESTART: i32 = 45;

/// A note this far down (40 dB) does not disturb the next one.
const FADED: f32 = 0.01;
/// The blocks that tell how loud a tail is: more than half a period of the lowest key.
const TAIL: usize = 3 * BLOCK;
/// A sample above this is damaged audio, not a loud preset (+40 dB).
const LARGEST_SAMPLE: f32 = 100.0;
/// Longest part of a wait after which the clock is asked again.
const SETTLE_STEP: Duration = Duration::from_millis(100);
/// Name of the outcome element of a journal line.
const OUTCOME_TAG: &str = "OUTCOME";
/// Attribute of the input's root: write the programs of the plug-in, too.
const LIST: &str = "listPrograms";
/// Attribute of a sound of the input whose name tells no role.
const ANY_ROLE: &str = "anyRole";

/// How long the plug-in may finish loading before it is played.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayTiming {
    /// After a preset was selected.
    pub settle: Duration,
    /// Before a silent preset is played once more (sample libraries load late).
    pub late: Duration,
    /// How long a window from the start (a splash screen) may stay.
    pub splash: Duration,
}

impl Default for PlayTiming {
    fn default() -> Self {
        Self {
            settle: Duration::from_millis(150),
            late: Duration::from_millis(2000),
            splash: Duration::from_millis(3000),
        }
    }
}

/// One line of the journal.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Line {
    Program(i32, String),
    Ready,
    Failed(Reason),
    Begin(usize),
    Done(usize, u32, Outcome),
}

impl Line {
    fn render(&self) -> String {
        match self {
            Self::Program(index, name) => format!("program {index} {name}\n"),
            Self::Ready => "ready\n".to_owned(),
            Self::Failed(reason) => format!("failed {}\n", reason.as_str()),
            Self::Begin(index) => format!("begin {index}\n"),
            Self::Done(index, ms, outcome) => {
                let mut tag = XmlTag::new(OUTCOME_TAG);
                put_outcome(&mut tag, outcome);
                let xml = tag.render(&XmlStyle::new().one_line().no_declaration());
                format!("done {index} {ms} {}\n", xml.trim())
            }
        }
    }

    /// Parses a complete line without its line feed.
    pub(super) fn parse(line: &str) -> Option<Self> {
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        match word {
            "program" => {
                let (index, name) = rest.split_once(' ')?;
                Some(Self::Program(index.parse().ok()?, name.to_owned()))
            }
            "ready" => Some(Self::Ready),
            "failed" => Reason::from_name(rest).map(Self::Failed),
            "begin" => rest.parse().ok().map(Self::Begin),
            "done" => {
                let mut parts = rest.splitn(3, ' ');
                let index = parts.next()?.parse().ok()?;
                let ms = parts.next()?.parse().ok()?;
                let tag = XmlTag::parse(parts.next()?).ok()?;
                Some(Self::Done(index, ms, parse_outcome(&tag)?))
            }
            _ => None,
        }
    }
}

/// Writes the journal; a line is on its way to the application before the next step starts.
#[derive(Debug)]
struct Journal(File);

impl Journal {
    fn create(path: &Path) -> Option<Self> {
        File::create(path).ok().map(Self)
    }

    fn put(&mut self, line: &Line) -> bool {
        self.0.write_all(line.render().as_bytes()).is_ok()
    }

    fn put_programs(&mut self, instrument: &dyn SoundInstrument) -> bool {
        let mut text = String::new();
        for index in 0..instrument.program_count().min(MAX_PROGRAMS) {
            let name = instrument.program_name(index);
            let name = name.trim();
            // A name of several lines could not be told from the next line.
            if let (Ok(index), false) = (i32::try_from(index), name.contains(['\n', '\r'])) {
                text.push_str(&Line::Program(index, name.to_owned()).render());
            }
        }
        self.0.write_all(text.as_bytes()).is_ok()
    }
}

/// Writes the input of a worker: a catalogue file whose sounds may have no role. `list` asks
/// for the programs of the plug-in.
pub(super) fn write_input(path: &Path, presets: &[Preset], list: bool) -> std::io::Result<()> {
    let sounds: Vec<Sound> = presets.iter().map(|p| p.sound.clone()).collect();
    let mut root = catalogue::to_xml(&sounds, None);
    if list {
        root.put_int_attr(LIST, 1);
    }
    let tags = root.tags_mut().filter(|t| t.is_named(catalogue::SOUND_TAG));
    for (tag, preset) in tags.zip(presets) {
        if preset.role.is_none() {
            tag.put_int_attr(ANY_ROLE, 1);
        }
    }
    atomic_replace_text(path, &root.render(&XmlStyle::new()), false)
}

/// What [`write_input`] wrote.
pub(super) fn read_input(path: &Path) -> Option<(Vec<Preset>, bool)> {
    let root = XmlTag::parse(&std::fs::read_to_string(path).ok()?).ok()?;
    let presets = root
        .tags()
        .filter(|t| t.is_named(catalogue::SOUND_TAG))
        .map(|tag| {
            let mut preset = Preset::from(catalogue::parse_sound(tag, Path::new(""))?);
            if tag.attr_flag(ANY_ROLE, false) {
                preset.role = None;
            }
            Some(preset)
        })
        .collect::<Option<_>>()?;
    Some((presets, root.attr_flag(LIST, false)))
}

/// The `--measure` mode: measures every preset of the file `input` (all of one plug-in) and
/// writes the journal to `output`. Returns the exit code.
pub(crate) fn run_worker(input: &Path, output: &Path) -> i32 {
    crate::scan::bound::watch_parent(EXIT_FAILED);
    process::lower_own_priority();
    let (Some((presets, list)), Some(mut journal)) = (read_input(input), Journal::create(output))
    else {
        return EXIT_FAILED;
    };
    let Some(first) = presets.first() else {
        return EXIT_FAILED;
    };
    let plugin = &first.sound.plugin;
    let Ok(mut instrument) = HostedInstrument::open(plugin, SAMPLE_RATE, PROBE_BLOCK) else {
        journal.put(&Line::Failed(Reason::LoadFailed));
        return EXIT_FAILED;
    };
    run(
        &mut instrument,
        &presets,
        list,
        &mut journal,
        &PlayTiming::default(),
        &process::own_window_visible,
    )
}

/// Plays `presets` on `instrument` and writes the journal. `window_open` tells whether the
/// plug-in shows a window. Returns the exit code of the worker.
fn run(
    instrument: &mut dyn SoundInstrument,
    presets: &[Preset],
    list: bool,
    journal: &mut Journal,
    timing: &PlayTiming,
    window_open: &dyn Fn() -> bool,
) -> i32 {
    let failed = |journal: &mut Journal, reason| {
        journal.put(&Line::Failed(reason));
        EXIT_FAILED
    };
    let Some(mut meter) = Meter::new(SAMPLE_RATE).filter(|_| usable(instrument)) else {
        return failed(journal, Reason::Unsupported);
    };
    if instrument.prepare(SAMPLE_RATE, PROBE_BLOCK).is_err() {
        return failed(journal, Reason::LoadFailed);
    }
    settle(instrument, timing.settle);
    let begun = Instant::now();
    while window_open() {
        if begun.elapsed() >= timing.splash {
            return failed(journal, Reason::WindowOpened);
        }
        settle(instrument, Duration::from_millis(50));
    }
    if list && !journal.put_programs(instrument) {
        return EXIT_FAILED;
    }
    if !journal.put(&Line::Ready) {
        return EXIT_FAILED;
    }
    for (index, preset) in presets.iter().enumerate() {
        if !journal.put(&Line::Begin(index)) {
            return EXIT_FAILED;
        }
        let begun = Instant::now();
        let mut outcome = play_preset(instrument, preset, timing, &mut meter);
        if window_open() {
            outcome = Outcome::NotMeasurable(Reason::WindowOpened);
        }
        let ms = u32::try_from(begun.elapsed().as_millis()).unwrap_or(u32::MAX);
        let broken = matches!(
            outcome,
            Outcome::NotMeasurable(Reason::Crashed | Reason::Refused | Reason::WindowOpened)
        );
        if !journal.put(&Line::Done(index, ms, outcome)) {
            return EXIT_FAILED;
        }
        if broken {
            return EXIT_RESTART;
        }
    }
    instrument.release();
    0
}

/// Measures `presets` on an instrument in this process, without a worker (tools and tests).
pub fn play_sounds(
    instrument: &mut dyn SoundInstrument,
    presets: &[Preset],
    timing: &PlayTiming,
) -> Vec<Outcome> {
    let Some(mut meter) = Meter::new(SAMPLE_RATE).filter(|_| usable(instrument)) else {
        return vec![Outcome::NotMeasurable(Reason::Unsupported); presets.len()];
    };
    if instrument.prepare(SAMPLE_RATE, PROBE_BLOCK).is_err() {
        return vec![Outcome::NotMeasurable(Reason::LoadFailed); presets.len()];
    }
    let outcomes = presets
        .iter()
        .map(|p| play_preset(instrument, p, timing, &mut meter))
        .collect();
    instrument.release();
    outcomes
}

fn usable(instrument: &dyn SoundInstrument) -> bool {
    let outputs = instrument.output_channels();
    instrument.accepts_notes()
        && instrument.main_channels() > 0
        && outputs.max(instrument.input_channels()) <= MAX_CHANNELS
}

/// A note of [`play_notes`], in frames at 44.1 kHz.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlayedNote {
    /// When the key goes down.
    pub start: usize,
    /// How long it is held.
    pub length: usize,
    /// MIDI key.
    pub key: u8,
    /// How hard it is played, 0..1.
    pub velocity: f32,
}

/// Plays `notes` on `sound` and returns `frames` frames of the main output, left and right,
/// without the plug-in's latency. The music starts on a bar line at 120 BPM. This is how the
/// measurement plays; the instrument is prepared for it and released after it.
///
/// A sound that is the plug-in as it opens ([`Preset::default_state`]) needs an instrument that
/// played nothing else before. Outside a worker the presets of a CLAP plug-in are only known a
/// while after it was opened for the first time ([`crate::clap::set_blocking_preset_discovery`]).
///
/// # Errors
/// Why the notes could not be played; silence is no error.
pub fn play_notes(
    instrument: &mut dyn SoundInstrument,
    sound: &Sound,
    notes: &[PlayedNote],
    frames: usize,
    timing: &PlayTiming,
) -> Result<[Vec<f32>; 2], Reason> {
    if !usable(instrument) {
        return Err(Reason::Unsupported);
    }
    if instrument.prepare(SAMPLE_RATE, PROBE_BLOCK).is_err() {
        return Err(Reason::LoadFailed);
    }
    let played = restore(instrument, sound).and_then(|()| {
        settle(instrument, timing.settle);
        let mut tape = Tape::new(instrument, sound);
        tape.fade()?;
        let start = tape.len();
        tape.play(frames, notes)?;
        tape.catch_up()?;
        let [left, right] = tape.cut(start, frames);
        Ok([left.to_vec(), right.to_vec()])
    });
    instrument.release();
    played
}

fn restore(instrument: &mut dyn SoundInstrument, sound: &Sound) -> Result<(), Reason> {
    restore_sound(instrument, sound).map_err(|error| {
        if error == PRESET_GONE {
            Reason::PresetGone
        } else {
            Reason::Refused
        }
    })
}

fn play_preset(
    instrument: &mut dyn SoundInstrument,
    preset: &Preset,
    timing: &PlayTiming,
    meter: &mut Meter,
) -> Outcome {
    if let Err(reason) = restore(instrument, &preset.sound) {
        return Outcome::NotMeasurable(reason);
    }
    let strikes = strikes(preset);
    for wait in [None, Some(timing.late)] {
        match wait {
            None => settle(instrument, timing.settle),
            Some(late) => settle_late(instrument, late),
        }
        match play_strikes(instrument, &preset.sound, &strikes, meter) {
            Ok(measured) if measured.is_heard() => return Outcome::Measured(measured),
            Ok(_) => {}
            Err(reason) => return Outcome::NotMeasurable(reason),
        }
    }
    Outcome::NotMeasurable(Reason::Silent)
}

/// Gives the plug-in `time` to finish loading. On a busy computer its own threads load more
/// slowly, so there it is longer.
fn settle_late(instrument: &mut dyn SoundInstrument, time: Duration) {
    let mut clock = StepClock::new();
    loop {
        settle(instrument, time.min(SETTLE_STEP));
        if clock.is_over(time, process::own_usage) {
            break;
        }
    }
}

/// Plays one bar per strike and measures each.
fn play_strikes(
    instrument: &mut dyn SoundInstrument,
    sound: &Sound,
    strikes: &[Strike],
    meter: &mut Meter,
) -> Result<Measured, Reason> {
    let mut tape = Tape::new(instrument, sound);
    // The rest of the preset before; also the time a program change may need in the audio.
    tape.fade()?;
    let mut starts = Vec::with_capacity(strikes.len());
    for strike in strikes {
        if starts.last().is_some_and(|&start| !tape.has_faded(start)) {
            tape.fade()?;
        }
        starts.push(tape.len());
        let notes: Vec<PlayedNote> = strike.notes(0).collect();
        tape.play(BAR_FRAMES, &notes)?;
    }
    tape.catch_up()?;
    let mut measured = Measured::default();
    for (strike, start) in strikes.iter().zip(starts) {
        let [left, right] = tape.cut(start, BAR_FRAMES);
        let mut note =
            || -> Option<Note> { meter.note(left, right, strike.as_key, strike.as_held) };
        match strike.part {
            Part::Note => measured.notes.push((strike.keys[0], note())),
            Part::Soft => measured.soft = note(),
            Part::Chord => {
                measured.chord = meter.chord(left, right, &strike.keys, strike.as_held);
            }
        }
    }
    Ok(measured)
}

/// The main output of an instrument while its transport runs. Its length is always whole blocks,
/// between two strikes whole bars.
struct Tape<'a> {
    instrument: &'a mut dyn SoundInstrument,
    channel: u8,
    clock: ProbeClock,
    latency: usize,
    left: Vec<f32>,
    right: Vec<f32>,
}

impl<'a> Tape<'a> {
    fn new(instrument: &'a mut dyn SoundInstrument, sound: &Sound) -> Self {
        Self {
            channel: sound.audition_channel.clamp(1, 16) - 1,
            clock: ProbeClock::default(),
            // More than a bar would be a plug-in that does not know its latency.
            latency: instrument.latency_frames().min(BAR_FRAMES),
            instrument,
            left: Vec::new(),
            right: Vec::new(),
        }
    }

    fn len(&self) -> usize {
        self.left.len()
    }

    /// Plays at least `frames` frames; the notes count from here.
    fn play(&mut self, frames: usize, notes: &[PlayedNote]) -> Result<(), Reason> {
        let channel = self.channel;
        let mut events: Vec<(usize, EventBody)> = Vec::with_capacity(2 * notes.len());
        for note in notes {
            events.push((
                note.start + note.length.max(1),
                EventBody::NoteOff {
                    channel,
                    key: note.key,
                    velocity: 0.0,
                    note_id: -1,
                },
            ));
        }
        for note in notes {
            events.push((
                note.start,
                EventBody::NoteOn {
                    channel,
                    key: note.key,
                    velocity: note.velocity.clamp(0.0, 1.0),
                    note_id: -1,
                    tuning: 0.0,
                },
            ));
        }
        // Stable: a key goes up before it is played again.
        events.sort_by_key(|(at, _)| *at);
        self.run(frames.div_ceil(BLOCK), events)
    }

    /// Ends what sounds and goes on to the next bar line: a tail gets 2 s.
    fn fade(&mut self) -> Result<(), Reason> {
        let off = EventBody::ControlChange {
            channel: self.channel,
            controller: ALL_SOUND_OFF,
            value: 0,
        };
        self.run(BAR_FRAMES / BLOCK, vec![(0, off)])
    }

    /// Plays on until everything so far has come through the plug-in's latency.
    fn catch_up(&mut self) -> Result<(), Reason> {
        self.run(self.latency.div_ceil(BLOCK), Vec::new())
    }

    /// Whether the end of the tape is far under the loudest moment since `start`.
    fn has_faded(&self, start: usize) -> bool {
        let highest = |from: usize| {
            let sides = self.left[from..].iter().chain(&self.right[from..]);
            sides.fold(0.0f32, |highest, s| highest.max(s.abs()))
        };
        highest(self.len().saturating_sub(TAIL)) <= FADED * highest(start)
    }

    /// `frames` frames from `start` on as they were played, the latency taken off.
    fn cut(&self, start: usize, frames: usize) -> [&[f32]; 2] {
        let from = (start + self.latency).min(self.len());
        let to = (from + frames).min(self.len());
        [&self.left[from..to], &self.right[from..to]]
    }

    #[allow(clippy::cast_possible_truncation, reason = "frames of one block")]
    fn run(&mut self, blocks: usize, events: Vec<(usize, EventBody)>) -> Result<(), Reason> {
        let mut events = events.into_iter().peekable();
        let right = 1.min(self.instrument.main_channels().saturating_sub(1));
        for block in 0..blocks {
            let mut now = Vec::new();
            while let Some((at, body)) = events.next_if(|(at, _)| *at < (block + 1) * BLOCK) {
                now.push(Event::new((at - block * BLOCK) as u32, body));
            }
            self.instrument
                .process(BLOCK as u32, &now, &self.clock.transport())
                .map_err(|_| Reason::Crashed)?;
            self.clock.step(BLOCK as u32);
            let end = self.len() + BLOCK;
            for (tape, channel) in [(&mut self.left, 0), (&mut self.right, right)] {
                let output = self.instrument.output(channel);
                let output = &output[..output.len().min(BLOCK)];
                if output
                    .iter()
                    .any(|s| !s.is_finite() || s.abs() > LARGEST_SAMPLE)
                {
                    return Err(Reason::BadAudio);
                }
                tape.extend_from_slice(output);
                tape.resize(end, 0.0);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::plan::CHORD;
    use super::*;
    use crate::generator::Role;
    use crate::generator::render::tests::{TestHit, sound};
    use crate::legacy::CatalogueEntry;
    use hyperion_core::TransportInfo;

    const FAST: PlayTiming = PlayTiming {
        settle: Duration::ZERO,
        late: Duration::ZERO,
        splash: Duration::ZERO,
    };

    fn preset(name: &str, role: Role, program: i32) -> Preset {
        sound(name, role, program).into()
    }

    /// The hit, `LATE` frames late, its transport and note velocities on record.
    struct Late {
        hit: TestHit,
        held: [Vec<f32>; 2],
        strikes: Vec<(i64, f64, f32)>,
        blocks: Vec<u32>,
    }

    const LATE: usize = 700;

    impl Late {
        fn new() -> Self {
            Self {
                hit: TestHit::new(),
                held: [vec![0.0; LATE], vec![0.0; LATE]],
                strikes: Vec::new(),
                blocks: Vec::new(),
            }
        }
    }

    impl SoundInstrument for Late {
        fn program_count(&self) -> usize {
            self.hit.program_count()
        }
        fn program_name(&self, index: usize) -> String {
            self.hit.program_name(index)
        }
        fn select_program(&mut self, index: usize) -> Result<(), String> {
            self.hit.select_program(index)
        }
        fn load_state(&mut self, state: &[u8]) -> Result<(), String> {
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
            4
        }
        fn main_channels(&self) -> usize {
            1
        }
        fn latency_frames(&self) -> usize {
            LATE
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
            for event in events {
                if let EventBody::NoteOn { velocity, .. } = event.body {
                    let at = transport.position.0 + i64::from(event.frame);
                    let beat = transport.position_beats - transport.bar_start_beats;
                    self.strikes.push((at, beat, velocity));
                }
            }
            self.blocks.push(frames);
            self.hit.process(frames, events, transport)?;
            for (channel, held) in self.held.iter_mut().enumerate() {
                held.drain(..held.len() - LATE);
                held.extend_from_slice(&self.hit.output(channel)[..frames as usize]);
            }
            Ok(())
        }
        fn output(&self, channel: usize) -> &[f32] {
            // The other outputs would be louder than the main one.
            assert_eq!(channel, 0, "a mono main output is played on both sides");
            &self.held[0]
        }
        fn release(&mut self) {
            self.hit.release();
        }
    }

    fn journal(name: &str) -> (std::path::PathBuf, Journal) {
        let path = std::env::temp_dir().join(format!(
            "hyperion-measure-journal-{name}-{}",
            std::process::id()
        ));
        let journal = Journal::create(&path).unwrap();
        (path, journal)
    }

    fn lines(path: &Path) -> Vec<Line> {
        let text = std::fs::read_to_string(path).unwrap();
        let _ = std::fs::remove_file(path);
        text.lines().map(|l| Line::parse(l).unwrap()).collect()
    }

    #[test]
    fn presets_are_played_and_written_to_the_journal() {
        let mut hit = TestHit::new();
        let presets = [
            preset("Deep Bass", Role::Bass, 2),
            preset("Kick Hard", Role::Kick, 1),
            preset("Renamed", Role::Lead, 1),
        ];
        let (path, mut j) = journal("play");
        let code = run(&mut hit, &presets, true, &mut j, &FAST, &|| false);
        assert_eq!(code, 0);
        assert_eq!(hit.prepared, None, "released");
        let keys: Vec<u8> = hit.notes_seen.iter().map(|n| n.1).collect();
        assert_eq!(keys, [36, 48, 36, 28, 60], "a drum plays its own note");
        assert_eq!(hit.resets_seen, 2, "a hit is over within its bar");
        let lines = lines(&path);
        let programs = (0..).zip(["Init", "Kick Hard", "Deep Bass"]);
        for (line, (index, name)) in lines.iter().zip(programs) {
            assert_eq!(*line, Line::Program(index, name.to_owned()));
        }
        assert_eq!(lines[3], Line::Ready);
        assert_eq!(lines[4], Line::Begin(0));
        let Line::Done(0, _, Outcome::Measured(bass)) = &lines[5] else {
            panic!("{lines:?}");
        };
        let keys: Vec<u8> = bass.notes.iter().map(|n| n.0).collect();
        assert_eq!(keys, [36, 48, 28]);
        assert!(bass.notes.iter().all(|n| n.1.is_some()), "{bass:?}");
        assert!(bass.soft.is_some() && bass.chord.is_none(), "{bass:?}");
        // A ramp of 91 ms: it speaks at once, does not hold and does not ring.
        let low = bass.notes[0].1.unwrap();
        assert!(
            low.rise < 0.05 && low.fall > 24.0 && low.ring < 0.05,
            "{low:?}"
        );
        let Line::Done(1, _, Outcome::Measured(kick)) = &lines[7] else {
            panic!("{lines:?}");
        };
        assert!(matches!(kick.notes[..], [(60, Some(_))]), "{kick:?}");
        assert!(matches!(
            lines[9],
            Line::Done(2, _, Outcome::NotMeasurable(Reason::PresetGone))
        ));
        assert_eq!(lines.len(), 10);
    }

    #[test]
    fn notes_start_on_bar_lines_and_the_latency_is_taken_off() {
        let mut late = Late::new();
        let found = play_sounds(&mut late, &[preset("Deep Bass", Role::Lead, 2)], &FAST);
        assert!(matches!(&found[..], [Outcome::Measured(_)]), "{found:?}");
        let Outcome::Measured(on_time) = play_sounds(
            &mut TestHit::new(),
            &[preset("Deep Bass", Role::Lead, 2)],
            &FAST,
        )
        .remove(0) else {
            panic!("not heard");
        };
        let Outcome::Measured(measured) = &found[0] else {
            panic!("{found:?}");
        };
        for ((key, a), (_, b)) in measured.notes.iter().zip(&on_time.notes) {
            let (a, b) = (a.unwrap(), b.unwrap());
            assert!((a.rise - b.rise).abs() < 0.001, "{key}: {a:?} {b:?}");
            assert!((a.ring - b.ring).abs() < 0.001, "{key}: {a:?} {b:?}");
        }
        assert_eq!(late.strikes.len(), 5 + CHORD.len());
        for (at, beat, _) in &late.strikes {
            assert_eq!((at % 88_200, *beat), (0, 0.0));
        }
        let soft: Vec<bool> = late.strikes.iter().map(|s| s.2 < 0.5).collect();
        assert_eq!(
            soft,
            [false, false, false, true, false, false, false, false]
        );
        assert!(late.blocks.iter().all(|b| *b == 441));
    }

    #[test]
    fn notes_are_played_as_written_and_come_back_as_audio() {
        let mut late = Late::new();
        let bass = sound("Deep Bass", Role::Bass, 2);
        let note = |start| PlayedNote {
            start,
            length: 5_000,
            key: 40,
            velocity: 0.75,
        };
        let audio = play_notes(&mut late, &bass, &[note(10_000), note(100)], 20_000, &FAST);
        let [left, right] = audio.unwrap();
        assert_eq!((left.len(), &left), (20_000, &right));
        for start in [100, 10_000] {
            assert!(left[start - 1].abs() < 1e-6 && (left[start] - 1.2).abs() < 1e-6);
        }
        assert_eq!(late.strikes[0], (88_300, 0.0, 0.75), "after one bar");
        assert_eq!(late.hit.prepared, None);

        let gone = sound("Gone", Role::Bass, 2);
        let refused = play_notes(&mut late, &gone, &[], 100, &FAST);
        assert_eq!(refused, Err(Reason::PresetGone));
    }

    #[test]
    fn silence_and_damaged_audio_are_named() {
        let mut hit = TestHit::new();
        let presets = [preset("Deep Bass", Role::Bass, 2)];
        hit.silent = true;
        assert_eq!(
            play_sounds(&mut hit, &presets, &FAST),
            [Outcome::NotMeasurable(Reason::Silent)]
        );
        assert_eq!(hit.notes_seen.len(), 8, "played once more after a wait");
        hit.silent = false;
        hit.nan = true;
        assert_eq!(
            play_sounds(&mut hit, &presets, &FAST),
            [Outcome::NotMeasurable(Reason::BadAudio)]
        );
        hit.nan = false;
        hit.highest_key = 30;
        let found = play_sounds(&mut hit, &presets, &FAST);
        let Outcome::Measured(measured) = &found[0] else {
            panic!("{found:?}");
        };
        let heard: Vec<bool> = measured.notes.iter().map(|n| n.1.is_some()).collect();
        assert_eq!(heard, [false, false, true], "one key is enough");
        assert_eq!(measured.soft, None);
        hit.outputs = 0;
        assert_eq!(
            play_sounds(&mut hit, &presets, &FAST),
            [Outcome::NotMeasurable(Reason::Unsupported)]
        );
    }

    #[test]
    fn the_input_keeps_presets_without_a_role() {
        let mut plugin = CatalogueEntry {
            name: "Synth".to_owned(),
            format: "CLAP".to_owned(),
            instrument: true,
            ..CatalogueEntry::default()
        };
        plugin.location = "C:\\Synth.clap".to_owned();
        let presets = [
            Preset::default_state(&plugin),
            Preset::program(&plugin, "Warm Pad", 3),
            Preset::program(&plugin, "Zeta \"9\"", 4),
        ];
        assert_eq!(
            presets.each_ref().map(|p| p.role),
            [None, Some(Role::Pad), None]
        );
        let path =
            std::env::temp_dir().join(format!("hyperion-measure-input-{}.xml", std::process::id()));
        for list in [false, true] {
            write_input(&path, &presets, list).unwrap();
            let (read, asked) = read_input(&path).unwrap();
            assert_eq!(asked, list);
            let told = |p: &Preset| (p.role, p.sound.program, p.sound.name.clone());
            assert_eq!(
                read.iter().map(told).collect::<Vec<_>>(),
                presets.iter().map(told).collect::<Vec<_>>()
            );
            assert_eq!(read[0].sound.plugin.location, plugin.location);
        }
        std::fs::write(&path, "<damaged").unwrap();
        assert_eq!(read_input(&path), None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_window_ends_the_worker() {
        let presets = [
            preset("Deep Bass", Role::Bass, 2),
            preset("Kick Hard", Role::Kick, 1),
        ];
        let (path, mut j) = journal("splash");
        let mut hit = TestHit::new();
        assert_eq!(
            run(&mut hit, &presets, false, &mut j, &FAST, &|| true),
            EXIT_FAILED,
            "a window from the start on"
        );
        assert_eq!(lines(&path), [Line::Failed(Reason::WindowOpened)]);

        let (path, mut j) = journal("window");
        let asked = std::cell::Cell::new(0);
        let opened = || {
            asked.set(asked.get() + 1);
            asked.get() > 1
        };
        let code = run(&mut hit, &presets, false, &mut j, &FAST, &opened);
        assert_eq!(code, EXIT_RESTART);
        let lines = lines(&path);
        assert!(matches!(
            lines[2],
            Line::Done(0, _, Outcome::NotMeasurable(Reason::WindowOpened))
        ));
        assert_eq!(lines.len(), 3, "the rest needs a new process");
    }

    #[test]
    fn damaged_journal_lines_are_refused() {
        for line in [
            "",
            "done",
            "done 1",
            "done 1 2 <OUT",
            "begin x",
            "failed x",
            "program 1",
        ] {
            assert_eq!(Line::parse(line), None, "{line:?}");
        }
    }
}
