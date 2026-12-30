//! Which presets of a plug-in are measured, in which order, and the notes each of them plays.

use std::path::Path;

use super::player::{BAR_FRAMES, PlayedNote, SECOND};
use crate::generator::{Role, Sound, catalogue, classify, is_collection};
use crate::legacy::CatalogueEntry;

/// Most presets measured per plug-in; a longer list is measured evenly spread.
pub const MOST_PRESETS: usize = 500;

/// Held length of a note, 1.2 s.
const HELD: usize = 12 * SECOND / 10;
/// Held length of a drum hit.
const HIT: usize = SECOND / 4;
const NORMAL: f32 = 90.0 / 127.0;
const SOFT: f32 = 45.0 / 127.0;
const HARD: f32 = 110.0 / 127.0;
/// The chord every melodic preset plays.
pub const CHORD: [u8; 3] = [57, 60, 64];
/// Every drum is measured against this key, so that drums can be compared.
pub const DRUM_KEY: u8 = 36;

/// A preset to measure.
#[derive(Debug, Clone, PartialEq)]
pub struct Preset {
    /// Its program or saved state. The role in here only counts when `role` has one.
    pub sound: Sound,
    /// What it is; `None` when its name does not tell.
    pub role: Option<Role>,
}

impl From<Sound> for Preset {
    fn from(sound: Sound) -> Self {
        Self {
            role: Some(sound.role),
            sound,
        }
    }
}

impl Preset {
    /// Program `program` of `plugin`; its role comes from its name.
    pub fn program(plugin: &CatalogueEntry, name: &str, program: i32) -> Self {
        let role = classify(name);
        let mut sound = Sound::new(plugin.clone(), name, role.unwrap_or(Role::Lead));
        sound.program = program;
        Self { sound, role }
    }

    /// `plugin` as it opens (program 0 named like the plug-in, see
    /// [`crate::generator::render::restore_sound`]). The name of a plug-in tells no role: a
    /// "CLAP Synth" is no hand clap.
    pub fn default_state(plugin: &CatalogueEntry) -> Self {
        Self {
            role: None,
            ..Self::program(plugin, &plugin.name, 0)
        }
    }
}

/// What a strike tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Part {
    /// A note at the normal velocity.
    Note,
    /// The note played softly.
    Soft,
    /// Whether the preset plays chords.
    Chord,
}

/// One bar of a preset's audition.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Strike {
    pub(super) part: Part,
    pub(super) keys: Vec<u8>,
    pub(super) velocity: f32,
    /// Frames until the keys go up.
    pub(super) held: usize,
    /// The key and the held seconds the meter is told.
    pub(super) as_key: u8,
    pub(super) as_held: f64,
}

impl Strike {
    /// Its notes, starting at frame `at`.
    pub(super) fn notes(&self, at: usize) -> impl Iterator<Item = PlayedNote> + '_ {
        self.keys.iter().map(move |&key| PlayedNote {
            start: at,
            length: self.held,
            key,
            velocity: self.velocity,
        })
    }
}

/// How a preset is played.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    Drum,
    Low,
    Melodic,
    Effect,
    Unknown,
}

fn way(role: Option<Role>) -> Way {
    match role {
        Some(role) if role.is_drum() => Way::Drum,
        Some(Role::Bass | Role::Bass808) => Way::Low,
        Some(Role::Fx) => Way::Effect,
        Some(_) => Way::Melodic,
        None => Way::Unknown,
    }
}

/// Whether what was measured as `then` also tells what a preset of role `now` is asked.
pub(super) fn covers(then: Option<Role>, now: Option<Role>) -> bool {
    let (then, now) = (way(then), way(now));
    then == now || (then == Way::Unknown && now == Way::Melodic)
}

/// The notes of `preset`, one bar each. The low ones come last: a low key can be a key switch
/// that changes the sound.
#[allow(clippy::cast_precision_loss, reason = "frames of one bar")]
pub(super) fn strikes(preset: &Preset) -> Vec<Strike> {
    let strike = |part, keys: &[u8], velocity| Strike {
        part,
        keys: keys.to_vec(),
        velocity,
        held: HELD,
        as_key: keys[0],
        as_held: HELD as f64 / SECOND as f64,
    };
    let note = |key: u8| strike(Part::Note, &[key], NORMAL);
    let soft = |key: u8| strike(Part::Soft, &[key], SOFT);
    let way = way(preset.role);
    match way {
        Way::Drum => vec![Strike {
            held: HIT,
            as_key: DRUM_KEY,
            as_held: BAR_FRAMES as f64 / SECOND as f64,
            ..strike(Part::Note, &[preset.sound.note], HARD)
        }],
        Way::Low => vec![note(36), note(48), soft(36), note(28)],
        Way::Effect => vec![note(60)],
        Way::Melodic | Way::Unknown => {
            let mut all = vec![
                note(60),
                note(72),
                note(84),
                soft(60),
                strike(Part::Chord, &CHORD, NORMAL),
                note(48),
            ];
            if way == Way::Unknown {
                all.push(note(36));
            }
            all
        }
    }
}

/// The presets of a catalogue file, in the order they are measured: the plug-in as it opens,
/// the presets with a role, the effects. `None` when the file names no instrument.
pub(super) fn presets(file: &Path) -> Option<Presets> {
    let scanned = catalogue::scanned_plugin(file).filter(|p| p.instrument);
    let mut sounds = catalogue::read(file);
    let plugin = scanned
        .clone()
        .or_else(|| sounds.first().map(|s| s.plugin.clone()))?;
    sounds.retain(|s| super::same_build(&s.plugin, &plugin));
    let mut list: Vec<Preset> = sounds
        .into_iter()
        .map(|mut sound| {
            sound.preview = None;
            Preset::from(sound)
        })
        .collect();
    let mut open = None;
    if scanned.is_some() {
        let start = Preset::default_state(&plugin);
        // A catalogue that lists it knows its role better.
        open = Some(match list.iter().position(|p| same(p, &start)) {
            Some(at) => list.remove(at),
            None => start,
        });
    }
    let mut list = spread(list, MOST_PRESETS);
    list.sort_by_key(|p| p.role == Some(Role::Fx));
    if let Some(start) = open {
        list.insert(0, start);
    }
    Some(Presets {
        plugin,
        list,
        scanned: scanned.is_some(),
    })
}

/// What [`presets`] found.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Presets {
    pub(super) plugin: CatalogueEntry,
    pub(super) list: Vec<Preset>,
    /// The catalogue lists a plug-in's programs (it is not one saved sound).
    pub(super) scanned: bool,
}

fn same(a: &Preset, b: &Preset) -> bool {
    a.sound.program == b.sound.program
        && a.sound.name == b.sound.name
        && a.sound.state == b.sound.state
}

/// The programs worth measuring although their name tells no role: no kits, loops and demos,
/// and only as many as `known` presets leave room for.
pub(super) fn without_role(programs: Vec<(i32, String)>, known: usize) -> Vec<(i32, String)> {
    let mut list = programs;
    list.retain(|(_, name)| !name.is_empty() && classify(name).is_none() && !is_collection(name));
    spread(list, MOST_PRESETS.saturating_sub(known))
}

/// At most `most` of `list`, evenly spread over it.
fn spread<T>(list: Vec<T>, most: usize) -> Vec<T> {
    let count = list.len();
    if count <= most {
        return list;
    }
    list.into_iter()
        .enumerate()
        // Of every `count / most` in a row the first one.
        .filter(|(i, _)| i * most % count < most)
        .map(|(_, item)| item)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::cast_possible_truncation, reason = "0..=127")]
    fn midi(velocity: f32) -> i32 {
        (velocity * 127.0).round() as i32
    }

    fn keys(role: Option<Role>) -> Vec<(Part, Vec<u8>, i32)> {
        let mut preset = Preset::program(&CatalogueEntry::default(), "Any", 3);
        preset.role = role;
        preset.sound.note = 38;
        strikes(&preset)
            .into_iter()
            .map(|s| (s.part, s.keys, midi(s.velocity)))
            .collect()
    }

    #[test]
    fn every_role_plays_its_notes() {
        let note = |key| (Part::Note, vec![key], 90);
        let soft = |key| (Part::Soft, vec![key], 45);
        let chord = (Part::Chord, CHORD.to_vec(), 90);
        let low = [note(36), note(48), soft(36), note(28)];
        assert_eq!(keys(Some(Role::Bass)), low);
        assert_eq!(keys(Some(Role::Bass808)), low);
        let mut melodic = vec![note(60), note(72), note(84), soft(60), chord, note(48)];
        for role in [Role::Keys, Role::Pad, Role::Lead, Role::Arp, Role::Vocal] {
            assert_eq!(keys(Some(role)), melodic);
        }
        melodic.push(note(36));
        assert_eq!(keys(None), melodic);
        assert_eq!(keys(Some(Role::Fx)), [note(60)]);
        assert_eq!(keys(Some(Role::Snare)), [(Part::Note, vec![38], 110)]);
        let hit = &strikes(&Preset::from(Sound::new(
            CatalogueEntry::default(),
            "Kick",
            Role::Kick,
        )))[0];
        assert_eq!((hit.held, hit.as_key, hit.as_held), (11_025, 36, 2.0));
    }

    #[test]
    fn the_name_of_a_plug_in_tells_no_role() {
        let plugin = CatalogueEntry {
            name: "Clap Bass Machine".to_owned(),
            ..CatalogueEntry::default()
        };
        let start = Preset::default_state(&plugin);
        assert_eq!((start.role, start.sound.program), (None, 0));
        assert_eq!(start.sound.name, plugin.name);
        assert!(Preset::program(&plugin, &plugin.name, 0).role.is_some());
    }

    #[test]
    fn a_new_role_asks_again_only_when_other_notes_are_needed() {
        assert!(covers(Some(Role::Lead), Some(Role::Pad)));
        assert!(covers(None, Some(Role::Pad)));
        assert!(!covers(Some(Role::Pad), None));
        assert!(!covers(Some(Role::Bass), Some(Role::Lead)));
        assert!(!covers(None, Some(Role::Bass)));
        assert!(covers(Some(Role::Kick), Some(Role::Snare)));
    }

    #[test]
    fn long_lists_are_spread_and_collections_left_out() {
        for (count, most) in [(3, 5), (5, 5), (501, 500), (1234, 500), (16_384, 77)] {
            let kept = spread((0..count).collect(), most);
            assert_eq!(kept.len(), count.min(most), "{count} {most}");
            assert_eq!(kept[0], 0);
            let widest = kept.windows(2).map(|w| w[1] - w[0]).max().unwrap();
            assert!(widest <= count.div_ceil(most), "{count} {most}: {widest}");
        }
        assert!(spread(vec![1, 2], 0).is_empty());

        let names = [
            "Zeta",
            "Init",
            "Rock Kit 1",
            "Soft Pad",
            "",
            "Loop-4",
            "Demo",
            "Omega",
        ];
        let programs = |names: &[&str]| -> Vec<(i32, String)> {
            (0..).zip(names.iter().map(|n| (*n).to_owned())).collect()
        };
        let left = without_role(programs(&names), 10);
        assert_eq!(left, [(0, "Zeta".to_owned()), (7, "Omega".to_owned())]);
        assert_eq!(without_role(programs(&names), 499).len(), 1);
        assert_eq!(without_role(programs(&names), 600), []);
    }
}
