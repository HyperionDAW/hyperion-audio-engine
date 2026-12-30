//! How the presets of installed instruments sound: measured by playing them, not guessed from
//! their names.
//!
//! [`measure_catalogue`] plays every sound of one catalogue file ([`super::catalogue`]) in a
//! worker process (`--generator-sound-worker --measure`) and keeps the result
//! next to the catalogue ([`Measurements`]). It is a long background job: the caller runs it on
//! its own thread, after the sound scan, and stops it through `stop` while the application
//! plays, records or exports; everything measured until then stays, and the next call goes on
//! with the rest.
//!
//! - Every note goes through the meter that also measured the stock sounds
//!   ([`hyperion_dsp::played_note`]), so the numbers can be compared. No audio is kept.
//! - The plug-in as it opens comes first, then the presets with a role, then those whose name
//!   tells none ([`MOST_PRESETS`] at most).
//! - The plug-in runs offline in its own process at a low priority. It is a fresh instance: a
//!   running instance and its settings are never touched, and no state is saved.
//! - On Windows the process lives on a desktop of its own that is never shown, so no window of
//!   the plug-in can appear in front of the user.
//! - The time limits only count while the process could run: on a computer that is fully busy
//!   a low priority gets next to no time, which says nothing about the plug-in.
//! - A preset that crashes the plug-in, hangs, opens a window (a licence question), gives no
//!   sound or damaged audio is recorded as not measurable ([`Reason`]) and the job goes on with
//!   the next one in a new process where needed. A plug-in that fails again and again is given
//!   up ([`Measurements::gave_up`]); [`try_failed_again`] opens all of this again.
//! - The file names the plug-in's build; another version of the plug-in, of the measurement
//!   ([`VERSION`]) or of the meter is measured again.

mod clock;
mod plan;
mod player;
mod process;
mod run;

use std::io;
use std::path::{Path, PathBuf};

use hyperion_compat::number::printf_g6;
use hyperion_compat::{XmlStyle, XmlTag};

use hyperion_dsp::played_note::{self, Note};
pub use plan::{CHORD, DRUM_KEY, MOST_PRESETS, Preset};
pub(super) use player::run_worker;
pub use player::{BAR_FRAMES, PlayTiming, PlayedNote, play_notes, play_sounds};
pub use run::{Limits, MeasureRun, MeasureStatus, measure_catalogue, pending, try_failed_again};

use super::worker::sha256_hex;
use super::{Role, Sound};
use crate::legacy::CatalogueEntry;
use crate::legacy::known_plugins::atomic_replace_text;

/// Version of the measurement; files of another version are measured again.
pub const VERSION: i32 = 1;
/// Folder of the measurements inside the catalogue folder (the catalogue readers only look at
/// files directly in their folder, so older versions of the application ignore it).
pub const FOLDER: &str = "Measurements";
/// Root element.
const ROOT_TAG: &str = "SOUND_MEASUREMENTS";
/// One preset.
const PRESET_TAG: &str = "MEASURED";
/// One played note of a preset.
const NOTE_TAG: &str = "NOTE";
/// The softly played note.
const SOFT_TAG: &str = "SOFT";
/// A program whose name tells no role.
const PROGRAM_TAG: &str = "PROGRAM";

/// Why a preset could not be measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reason {
    /// The plug-in did not load.
    LoadFailed,
    /// The plug-in takes no notes or has no usable audio output.
    Unsupported,
    /// The plug-in no longer has the preset.
    PresetGone,
    /// The plug-in refused the preset.
    Refused,
    /// The plug-in crashed.
    Crashed,
    /// The plug-in did not answer in time.
    TimedOut,
    /// The plug-in opened a window (a licence question, a missing library).
    WindowOpened,
    /// No note was heard.
    Silent,
    /// The audio had impossible values.
    BadAudio,
    /// The rest was not tried: the plug-in failed too often.
    GaveUp,
}

impl Reason {
    const ALL: [Self; 10] = [
        Self::LoadFailed,
        Self::Unsupported,
        Self::PresetGone,
        Self::Refused,
        Self::Crashed,
        Self::TimedOut,
        Self::WindowOpened,
        Self::Silent,
        Self::BadAudio,
        Self::GaveUp,
    ];

    /// The name stored in files.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LoadFailed => "load-failed",
            Self::Unsupported => "unsupported",
            Self::PresetGone => "preset-gone",
            Self::Refused => "refused",
            Self::Crashed => "crashed",
            Self::TimedOut => "timed-out",
            Self::WindowOpened => "window-opened",
            Self::Silent => "silent",
            Self::BadAudio => "bad-audio",
            Self::GaveUp => "gave-up",
        }
    }

    /// Parses [`Reason::as_str`].
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == name)
    }
}

/// How a preset sounds. `None` for a note that was not heard.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Measured {
    /// The keys it played, in that order, and what was heard. A drum plays its own note but is
    /// measured against [`DRUM_KEY`].
    pub notes: Vec<(u8, Option<Note>)>,
    /// The softly played note (velocity 45 instead of 90).
    pub soft: Option<Note>,
    /// The weakest key of [`CHORD`] against its strongest; `None` when no chord was played or
    /// heard.
    pub chord: Option<f32>,
}

impl Measured {
    /// Whether any note was heard.
    pub fn is_heard(&self) -> bool {
        self.soft.is_some() || self.notes.iter().any(|(_, note)| note.is_some())
    }
}

/// What measuring a preset gave.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// At least one note was heard.
    Measured(Measured),
    /// The preset cannot be judged by its sound.
    NotMeasurable(Reason),
}

/// The result of one preset.
#[derive(Debug, Clone, PartialEq)]
pub struct Measurement {
    /// Preset name.
    pub name: String,
    /// Host program index, `-1` for a saved state.
    pub program: i32,
    /// Fingerprint of a saved state; empty for a program.
    pub state: String,
    /// The role it was played for; `None` when its name tells none.
    pub role: Option<Role>,
    /// What was found.
    pub outcome: Outcome,
    /// How long it took, in milliseconds.
    pub time_ms: u32,
}

impl Measurement {
    /// The result of `preset`.
    pub fn new(preset: &Preset, outcome: Outcome, time_ms: u32) -> Self {
        Self {
            name: preset.sound.name.clone(),
            program: preset.sound.program,
            state: fingerprint(&preset.sound),
            role: preset.role,
            outcome,
            time_ms,
        }
    }

    /// How it sounds; `None` when it is not measurable.
    pub fn measured(&self) -> Option<&Measured> {
        match &self.outcome {
            Outcome::Measured(measured) => Some(measured),
            Outcome::NotMeasurable(_) => None,
        }
    }

    /// Whether this is the result of `sound` (same program, name and saved state).
    pub fn is_of(&self, sound: &Sound) -> bool {
        self.program == sound.program && self.name == sound.name && self.state == fingerprint(sound)
    }
}

fn fingerprint(sound: &Sound) -> String {
    if sound.state.is_empty() {
        String::new()
    } else {
        sha256_hex(&sound.state)[..16].to_owned()
    }
}

/// The measurements of one catalogue file.
#[derive(Debug, Clone, PartialEq)]
pub struct Measurements {
    /// The plug-in build they belong to.
    pub plugin: CatalogueEntry,
    /// One entry per preset tried so far.
    pub entries: Vec<Measurement>,
    /// The programs whose name tells no role and that are measured too (index and name); `None`
    /// until the plug-in was asked for them.
    pub programs: Option<Vec<(i32, String)>>,
    /// Why the presets without an entry are left alone.
    pub gave_up: Option<Reason>,
}

/// The measurement file of the catalogue file `catalogue`.
pub fn file_of(catalogue: &Path) -> PathBuf {
    let folder = catalogue.parent().unwrap_or(Path::new("")).join(FOLDER);
    match catalogue.file_name() {
        Some(name) => folder.join(name),
        None => folder,
    }
}

impl Measurements {
    /// No results yet.
    pub fn new(plugin: CatalogueEntry) -> Self {
        Self {
            plugin,
            entries: Vec::new(),
            programs: None,
            gave_up: None,
        }
    }

    /// The measurements of `catalogue` when they are of this build of `plugin` and of this
    /// [`VERSION`]; `None` when there are none.
    pub fn read(catalogue: &Path, plugin: &CatalogueEntry) -> Option<Self> {
        let text = std::fs::read_to_string(file_of(catalogue)).ok()?;
        Self::parse(&text).filter(|m| m.belongs_to(plugin))
    }

    /// The result of `sound`; `None` when it was not tried yet.
    pub fn of(&self, sound: &Sound) -> Option<&Measurement> {
        self.entries.iter().find(|m| m.is_of(sound))
    }

    /// The result of the plug-in as it opens.
    pub fn default_state(&self) -> Option<&Measurement> {
        self.of(&Preset::default_state(&self.plugin).sound)
    }

    fn belongs_to(&self, plugin: &CatalogueEntry) -> bool {
        same_build(&self.plugin, plugin)
    }

    fn parse(text: &str) -> Option<Self> {
        let root = XmlTag::parse(text).ok()?;
        if !root.is_named(ROOT_TAG)
            || root.attr_int("version", 0) != VERSION
            || root.attr_or_empty("meter") != played_note::VERSION.to_string()
        {
            return None;
        }
        let plugin = CatalogueEntry::from_xml(root.first_tag("PLUGIN")?)?;
        let entries = root
            .tags()
            .filter(|t| t.is_named(PRESET_TAG))
            .filter_map(parse_preset)
            .collect();
        let programs = root.attr_flag("listed", false).then(|| {
            root.tags()
                .filter(|t| t.is_named(PROGRAM_TAG))
                .map(|t| (t.attr_int("index", -1), t.attr_or_empty("name").to_owned()))
                .collect()
        });
        let gave_up = Some(root.attr_or_empty("gaveUp"))
            .filter(|r| !r.is_empty())
            .map(reason);
        Some(Self {
            plugin,
            entries,
            programs,
            gave_up,
        })
    }

    /// Writes the file of `catalogue` in one step.
    ///
    /// # Errors
    /// The file could not be written.
    pub fn write(&self, catalogue: &Path) -> io::Result<()> {
        let mut root = XmlTag::new(ROOT_TAG);
        root.put_int_attr("version", i64::from(VERSION))
            .put_int_attr("meter", i64::from(played_note::VERSION));
        if let Some(reason) = self.gave_up {
            root.put_attr("gaveUp", reason.as_str());
        }
        if self.programs.is_some() {
            root.put_int_attr("listed", 1);
        }
        root.push_tag(self.plugin.to_xml());
        for (index, name) in self.programs.iter().flatten() {
            root.push_tag(XmlTag::new(PROGRAM_TAG))
                .put_int_attr("index", i64::from(*index))
                .put_attr("name", name.as_str());
        }
        for entry in &self.entries {
            root.push_tag(preset_xml(entry));
        }
        atomic_replace_text(&file_of(catalogue), &root.render(&XmlStyle::new()), false)
    }
}

/// Same plug-in, same version, same file.
fn same_build(a: &CatalogueEntry, b: &CatalogueEntry) -> bool {
    a.slot_identifier() == b.slot_identifier()
        && a.version == b.version
        && a.file_time_ms == b.file_time_ms
}

fn preset_xml(entry: &Measurement) -> XmlTag {
    let mut tag = XmlTag::new(PRESET_TAG);
    tag.put_attr("name", entry.name.as_str())
        .put_int_attr("program", i64::from(entry.program));
    if let Some(role) = entry.role {
        tag.put_attr("role", role.as_str());
    }
    if !entry.state.is_empty() {
        tag.put_attr("state", entry.state.as_str());
    }
    tag.put_int_attr("time", i64::from(entry.time_ms));
    put_outcome(&mut tag, &entry.outcome);
    tag
}

fn parse_preset(tag: &XmlTag) -> Option<Measurement> {
    Some(Measurement {
        name: tag.attr_or_empty("name").to_owned(),
        program: tag.attr_int("program", -1),
        state: tag.attr_or_empty("state").to_owned(),
        role: Role::from_name(tag.attr_or_empty("role")),
        outcome: parse_outcome(tag)?,
        time_ms: u32::try_from(tag.attr_int("time", 0)).unwrap_or(0),
    })
}

/// Puts the outcome on `tag`: `failed="<reason>"`, or one [`NOTE_TAG`] per note with the
/// numbers of [`Note::numbers`] (none when it was not heard), the soft one and the chord.
fn put_outcome(tag: &mut XmlTag, outcome: &Outcome) {
    let measured = match outcome {
        Outcome::NotMeasurable(reason) => {
            tag.put_attr("failed", reason.as_str());
            return;
        }
        Outcome::Measured(measured) => measured,
    };
    if let Some(chord) = measured.chord {
        tag.put_attr("chord", printf_g6(f64::from(chord)));
    }
    for (key, heard) in &measured.notes {
        let note = tag.push_tag(XmlTag::new(NOTE_TAG));
        note.put_int_attr("note", i64::from(*key));
        if let Some(heard) = heard {
            note.put_attr("sound", heard.numbers());
        }
    }
    if let Some(soft) = measured.soft {
        tag.push_tag(XmlTag::new(SOFT_TAG))
            .put_attr("sound", soft.numbers());
    }
}

/// `None` when a number is unreadable: the preset is measured again.
fn parse_outcome(tag: &XmlTag) -> Option<Outcome> {
    let failed = tag.attr_or_empty("failed");
    if !failed.is_empty() {
        return Some(Outcome::NotMeasurable(reason(failed)));
    }
    let mut measured = Measured::default();
    let chord = tag.attr_or_empty("chord");
    if !chord.is_empty() {
        measured.chord = Some(chord.parse().ok().filter(|v: &f32| v.is_finite())?);
    }
    for note in tag.tags() {
        let sound = note.attr_or_empty("sound");
        let heard = if sound.is_empty() {
            None
        } else {
            Some(Note::read(sound)?)
        };
        if note.is_named(NOTE_TAG) {
            let key = u8::try_from(note.attr_int("note", -1)).ok()?;
            measured.notes.push((key, heard));
        } else if note.is_named(SOFT_TAG) {
            measured.soft = heard;
        }
    }
    measured.is_heard().then_some(Outcome::Measured(measured))
}

/// The reason of that name. An unknown one comes from a later version; the preset is still not
/// measurable.
fn reason(name: &str) -> Reason {
    Reason::from_name(name).unwrap_or(Reason::GaveUp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generator::Role;

    fn synth() -> CatalogueEntry {
        CatalogueEntry {
            name: "Synth".to_owned(),
            format: "VST3".to_owned(),
            version: "1.0".to_owned(),
            location: "C:\\Plugins\\Synth.vst3".to_owned(),
            instrument: true,
            file_time_ms: 1_700_000_000_000,
            ..CatalogueEntry::default()
        }
    }

    fn sound(name: &str, program: i32) -> Sound {
        let mut sound = Sound::new(synth(), name, Role::Lead);
        sound.program = program;
        sound
    }

    /// Numbers that survive their short text.
    fn note() -> Note {
        Note {
            loud: -12.5,
            early: -3.0,
            rise: 0.25,
            sway: 1.5,
            fall: 24.5,
            ring: 0.75,
            strokes: 2,
            bright: 1.25,
            noise: 0.5,
            off: -7.0,
            glide: 12.0,
            low: 0.25,
            width: -20.0,
            octaves: [0.25, 0.5, 0.0, 0.25, 0.0, 0.0, 0.0, 0.0, 0.0],
        }
    }

    #[test]
    fn measurements_round_trip_and_belong_to_one_build() {
        let dir = std::env::temp_dir().join(format!("hyperion-measure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let catalogue = dir.join("programs-1.xml");
        let mut saved = sound("Mine", -1);
        saved.state = vec![1, 2, 3];
        let measured = |notes, soft, chord| Outcome::Measured(Measured { notes, soft, chord });
        let mut all = Measurements::new(synth());
        all.entries = vec![
            Measurement::new(
                &Preset::default_state(&synth()),
                measured(
                    vec![(60, Some(note())), (72, None)],
                    Some(note()),
                    Some(0.5),
                ),
                90,
            ),
            Measurement::new(
                &sound("Lead \"One\" & Two", 0).into(),
                measured(vec![(36, None), (48, Some(note()))], None, None),
                812,
            ),
            Measurement::new(
                &sound("Quiet", 1).into(),
                Outcome::NotMeasurable(Reason::Silent),
                9,
            ),
            Measurement::new(
                &saved.clone().into(),
                measured(vec![(60, Some(note()))], None, None),
                700,
            ),
        ];
        all.write(&catalogue).unwrap();
        assert_eq!(Measurements::read(&catalogue, &synth()), Some(all.clone()));
        assert_eq!(
            all.default_state().map(|m| (m.role, m.time_ms)),
            Some((None, 90))
        );
        all.programs = Some(vec![(4, "Zeta <1>".to_owned())]);
        all.gave_up = Some(Reason::TimedOut);
        all.write(&catalogue).unwrap();
        assert_eq!(file_of(&catalogue), dir.join(FOLDER).join("programs-1.xml"));
        assert_eq!(Measurements::read(&catalogue, &synth()), Some(all.clone()));

        let read = Measurements::read(&catalogue, &synth()).unwrap();
        assert_eq!(read.of(&sound("Quiet", 1)).unwrap().measured(), None);
        assert!(read.of(&sound("Quiet", 2)).is_none(), "another program");
        assert!(read.of(&sound("Loud", 1)).is_none(), "renamed");
        assert_eq!(read.of(&saved).unwrap().time_ms, 700);
        saved.state = vec![1, 2, 4];
        assert!(read.of(&saved).is_none(), "another saved state");

        let mut updated = synth();
        updated.version = "1.1".to_owned();
        assert_eq!(Measurements::read(&catalogue, &updated), None);
        updated = synth();
        updated.file_time_ms += 1;
        assert_eq!(Measurements::read(&catalogue, &updated), None);

        let file = file_of(&catalogue);
        let text = std::fs::read_to_string(&file).unwrap();
        for (now, then) in [
            ("version=\"1\"", "version=\"0\""),
            ("meter=\"", "meter=\"9"),
        ] {
            std::fs::write(&file, text.replacen(now, then, 1)).unwrap();
            assert_eq!(Measurements::read(&catalogue, &synth()), None, "{then}");
        }
        // Numbers nobody can read: only that preset is measured again.
        std::fs::write(&file, text.replacen("sound=\"-12.5", "sound=\"loud", 1)).unwrap();
        let read = Measurements::read(&catalogue, &synth()).unwrap();
        assert_eq!(read.entries[..], all.entries[1..]);
        std::fs::write(&file, "<damaged").unwrap();
        assert_eq!(Measurements::read(&catalogue, &synth()), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reasons_keep_their_names() {
        for reason in Reason::ALL {
            assert_eq!(Reason::from_name(reason.as_str()), Some(reason));
        }
        assert_eq!(Reason::from_name("other"), None);
    }
}
