//! Generator sounds: third-party instrument presets catalogued for the song generator.
//!
//! The song generator can replace its factory instruments and drum samples with sounds of
//! installed VST3/CLAP instruments. A [`Sound`] is a plug-in plus either one of its host programs
//! (VST3 unit programs, CLAP presets) or a complete saved state, tagged with a [`Role`] (kick,
//! bass, pad...) taken from the preset name ([`classify`]). Drum sounds also carry a short
//! rendered preview WAV.
//!
//! Vendor code only runs in a child process, the generator sound worker
//! (`--generator-sound-worker`, [`worker::run_worker`]), so a crashing or hanging instrument
//! cannot take the application down. The worker has these modes:
//! - discovery (default): lists the plug-in's programs, keeps those whose name has a role and
//!   renders previews of up to 24 drum sounds; the result is the plug-in's catalogue file;
//! - `--capture`: keeps a saved state as a sound (rendering a preview for a drum);
//! - `--verify-audio`: plays the sound and reports whether it is audible, with the state the
//!   instrument has after playing (some instruments only load their samples then);
//! - `--measure`: plays every sound of the input and reports how it sounds ([`measure`]).
//!
//! The application side ([`child`]) writes the input file, starts the worker with the legacy
//! deadlines and reads the result; verification results are cached ([`child::verify_in_child`]).
//! Catalogue files ([`catalogue`]) keep the legacy layout, so catalogues written by the legacy
//! application are read as they are.
//!
//! Choosing among the catalogued sounds (ranking, drum sample choice, the dedicated single
//! instrument table and its "silent default" and "register miss" records) belongs to the song
//! generator, not to plug-in hosting.

pub mod catalogue;
pub mod child;
mod hosted;
pub mod measure;
pub mod render;
mod wav;
pub mod worker;

use std::path::PathBuf;

pub use hosted::HostedInstrument;

use crate::legacy::CatalogueEntry;

/// Command-line flag of the generator sound worker.
pub const WORKER_FLAG: &str = "--generator-sound-worker";
/// Worker mode: play the sound and report whether it is audible.
pub const VERIFY_AUDIO_FLAG: &str = "--verify-audio";
/// Worker mode: keep a saved state as a sound.
pub const CAPTURE_FLAG: &str = "--capture";
/// Worker mode: write every program name ([`crate::legacy::programs`]).
pub const PROGRAMS_FLAG: &str = "--programs";
/// Worker mode: play every sound and report how it sounds ([`measure`]).
pub const MEASURE_FLAG: &str = "--measure";
/// Worker exit code for every failure (`0` is success).
pub const EXIT_FAILED: i32 = 44;

/// What a sound is used for in the generator. The names are the legacy file values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// Kick drum.
    Kick,
    /// Snare drum.
    Snare,
    /// Clap.
    Clap,
    /// Hi-hat.
    Hat,
    /// Other percussion.
    Perc,
    /// 808 bass.
    Bass808,
    /// Bass.
    Bass,
    /// Lead.
    Lead,
    /// Keys (pianos, organs, guitars).
    Keys,
    /// Pad.
    Pad,
    /// Arpeggio.
    Arp,
    /// Vocal or choir.
    Vocal,
    /// Effects (risers, impacts).
    Fx,
}

impl Role {
    /// Every role, in the legacy order.
    pub const ALL: [Self; 13] = [
        Self::Kick,
        Self::Snare,
        Self::Clap,
        Self::Hat,
        Self::Perc,
        Self::Bass808,
        Self::Bass,
        Self::Lead,
        Self::Keys,
        Self::Pad,
        Self::Arp,
        Self::Vocal,
        Self::Fx,
    ];

    /// The name stored in catalogue files.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kick => "Kick",
            Self::Snare => "Snare",
            Self::Clap => "Clap",
            Self::Hat => "Hat",
            Self::Perc => "Perc",
            Self::Bass808 => "808",
            Self::Bass => "Bass",
            Self::Lead => "Lead",
            Self::Keys => "Keys",
            Self::Pad => "Pad",
            Self::Arp => "Arp",
            Self::Vocal => "Vocal",
            Self::Fx => "FX",
        }
    }

    /// The role stored as `name` (exact, case-sensitive like the legacy reader).
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == name)
    }

    /// Drum roles are one-shots with a rendered preview.
    pub fn is_drum(self) -> bool {
        matches!(
            self,
            Self::Kick | Self::Snare | Self::Clap | Self::Hat | Self::Perc
        )
    }
}

impl core::fmt::Display for Role {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Words of names that are no single sound.
const COLLECTIONS: [&str; 6] = ["kit", "loop", "seq", "sequence", "demo", "init"];

/// `name` in lower case with `_-./()[]` as spaces.
fn plain(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .map(|c| if "_-./()[]".contains(c) { ' ' } else { c })
        .collect()
}

/// Whether the name says it is a kit, a loop, a sequence, a demo or an init patch.
pub(crate) fn is_collection(name: &str) -> bool {
    plain(name)
        .split_whitespace()
        .any(|word| COLLECTIONS.contains(&word))
}

/// The role a preset name suggests, `None` when it suggests none (such presets are not
/// catalogued). Whole words only, after lower-casing and turning `_-./()[]` into spaces.
/// Kits, loops, sequences, demos and init patches are never single sounds.
pub fn classify(name: &str) -> Option<Role> {
    let text = plain(name);
    let words: Vec<&str> = text.split_whitespace().collect();
    let has = |tokens: &[&str]| tokens.iter().any(|t| words.contains(t));

    if has(&COLLECTIONS) {
        return None;
    }
    let ordered: [(&[&str], Role); 7] = [
        (&["kick", "bd"], Role::Kick),
        (&["snare", "sd"], Role::Snare),
        (&["clap", "claps"], Role::Clap),
        (&["hat", "hihat", "hh", "hats"], Role::Hat),
        (
            &[
                "perc",
                "percussion",
                "rim",
                "shaker",
                "tom",
                "conga",
                "tumba",
                "quinto",
                "bongo",
                "ride",
                "cymbal",
                "crash",
            ],
            Role::Perc,
        ),
        // A pitched cowbell is melodic, even on an "808 Cowbell" patch.
        (&["cowbell"], Role::Lead),
        // A sub pad or a drone is a pad, not a bass.
        (&["pad", "pads", "drone", "atmosphere"], Role::Pad),
    ];
    if let Some((_, role)) = ordered.iter().find(|(tokens, _)| has(tokens)) {
        return Some(*role);
    }
    if has(&["808", "sub"]) {
        return Some(Role::Bass808);
    }
    if has(&["bass", "bs", "contrabass"]) {
        return Some(Role::Bass);
    }
    if has(&[
        "strings",
        "ensemble",
        "orchestra",
        "orchestral",
        "choir",
        "violas",
        "cellos",
        "violins",
    ]) {
        return Some(if has(&["choir"]) {
            Role::Vocal
        } else {
            Role::Pad
        });
    }
    let later: [(&[&str], Role); 6] = [
        (&["arp", "arpeggio"], Role::Arp),
        (
            &["piano", "keys", "ep", "organ", "rhodes", "chord"],
            Role::Keys,
        ),
        (&["lead", "ld", "pluck", "bell"], Role::Lead),
        // Solo orchestral and world instruments carry melodies.
        (
            &[
                "violin",
                "viola",
                "cello",
                "brass",
                "horn",
                "horns",
                "trumpet",
                "trombone",
                "flute",
                "clarinet",
                "oboe",
                "sax",
                "saxophone",
                "saz",
                "baglama",
                "oud",
                "ud",
                "ney",
                "kanun",
                "qanun",
                "sitar",
                "duduk",
                "kalimba",
                "marimba",
                "harp",
                "celesta",
                "glockenspiel",
                "xylophone",
            ],
            Role::Lead,
        ),
        (&["guitar", "strummed", "strum"], Role::Keys),
        (&["vocal", "vox", "choir"], Role::Vocal),
    ];
    if let Some((_, role)) = later.iter().find(|(tokens, _)| has(tokens)) {
        return Some(*role);
    }
    has(&["fx", "impact", "riser", "sweep"]).then_some(Role::Fx)
}

/// One catalogued sound.
#[derive(Debug, Clone, PartialEq)]
pub struct Sound {
    /// The instrument (its 1.x catalogue entry).
    pub plugin: CatalogueEntry,
    /// Preset name (program name, or the name the user gave a saved state).
    pub name: String,
    /// What the generator uses it for.
    pub role: Role,
    /// Genre tag (free text, may be empty).
    pub genre: String,
    /// Host program index, `-1` for a saved state.
    pub program: i32,
    /// The note that triggers it (drums) or its reference note.
    pub note: u8,
    /// MIDI channel for auditioning, `1..=16`.
    pub audition_channel: u8,
    /// Complete plug-in state (legacy project slot blob); empty for a program.
    pub state: Vec<u8>,
    /// Rendered drum preview next to the catalogue file.
    pub preview: Option<PathBuf>,
    /// Notes that must all sound in a verification (at most 3); empty: any of a low, the
    /// sound's and a high note.
    pub audition_notes: Vec<u8>,
}

impl Sound {
    /// A sound of `plugin` with the legacy defaults (no program, note 60, channel 1).
    pub fn new(plugin: CatalogueEntry, name: impl Into<String>, role: Role) -> Self {
        Self {
            plugin,
            name: name.into(),
            role,
            genre: String::new(),
            program: -1,
            note: 60,
            audition_channel: 1,
            state: Vec::new(),
            preview: None,
            audition_notes: Vec::new(),
        }
    }

    /// The seed of a discovery run (legacy: name "Discovery", role Lead, program 0).
    pub fn discovery_seed(plugin: CatalogueEntry) -> Self {
        let mut seed = Self::new(plugin, "Discovery", Role::Lead);
        seed.program = 0;
        seed
    }
}

/// The note that triggers a program sound. Only one vendor's drum library labels its key in the
/// preset name (`"... (C1)"`, `"(F#1)"`; C3 = MIDI 60); every other sound keeps its note.
pub fn program_trigger_note(sound: &Sound) -> u8 {
    let plugin = &sound.plugin;
    if !plugin.vendor.to_lowercase().contains("waves")
        || !plugin.name.to_lowercase().contains("codex")
        || !sound.role.is_drum()
    {
        return sound.note;
    }
    let after = sound
        .name
        .rfind('(')
        .map_or(sound.name.as_str(), |i| &sound.name[i + 1..]);
    let label = after
        .find(')')
        .map_or(after, |i| &after[..i])
        .trim()
        .to_uppercase();
    let chars: Vec<char> = label.chars().collect();
    if !(2..=3).contains(&chars.len()) {
        return sound.note;
    }
    let letter = match chars[0] {
        'C' => 0,
        'D' => 2,
        'E' => 4,
        'F' => 5,
        'G' => 7,
        'A' => 9,
        'B' => 11,
        _ => return sound.note,
    };
    let (accidental, digit_at) = match chars[1] {
        '#' => (1, 2),
        'B' => (-1, 2),
        _ => (0, 1),
    };
    if chars.len() != digit_at + 1 {
        return sound.note;
    }
    let Some(octave) = chars[digit_at].to_digit(10).filter(|d| *d <= 8) else {
        return sound.note;
    };
    let octave = i32::try_from(octave).unwrap_or(0);
    let note = ((octave + 2) * 12 + letter + accidental).clamp(0, 127);
    u8::try_from(note).unwrap_or(sound.note)
}

/// Whether a preview name from a 1.x catalogue can be used as a file next to the catalogue: the
/// shared 1.x file-name rule (`hyperion_compat::text::legal_file_name_1x`, the names 1.x itself
/// wrote) leaves it unchanged, so it has no path separator and is not cut, and it is not a
/// folder reference (`.`, `..`).
pub fn is_legal_file_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && hyperion_compat::text::legal_file_name_1x(name) == name
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(manufacturer: &str, name: &str) -> CatalogueEntry {
        CatalogueEntry {
            name: name.to_owned(),
            vendor: manufacturer.to_owned(),
            instrument: true,
            ..CatalogueEntry::default()
        }
    }

    #[test]
    fn roles_round_trip_their_names() {
        for role in Role::ALL {
            assert_eq!(Role::from_name(role.as_str()), Some(role));
        }
        assert_eq!(Role::from_name("kick"), None, "case-sensitive");
        assert_eq!(Role::Bass808.as_str(), "808");
        assert!(Role::Perc.is_drum() && !Role::Bass808.is_drum());
    }

    #[test]
    fn classify_follows_the_legacy_word_rules() {
        let cases = [
            ("Kick Punchy", Some(Role::Kick)),
            ("BD_Deep", Some(Role::Kick)),
            ("Snare-Tight", Some(Role::Snare)),
            ("Clap (Room)", Some(Role::Clap)),
            ("Closed HH", Some(Role::Hat)),
            ("Rim Shot", Some(Role::Perc)),
            ("808 Cowbell", Some(Role::Lead)),
            ("Sub Pad", Some(Role::Pad)),
            ("808 Long", Some(Role::Bass808)),
            ("Sub Drop", Some(Role::Bass808)),
            ("Deep Bass", Some(Role::Bass)),
            ("Choir Strings", Some(Role::Vocal)),
            ("Warm Strings", Some(Role::Pad)),
            ("Arp Pulse", Some(Role::Arp)),
            ("Grand Piano", Some(Role::Keys)),
            ("Bell Lead", Some(Role::Lead)),
            ("Solo Oud", Some(Role::Lead)),
            ("Strummed Guitar", Some(Role::Keys)),
            ("Vox Chop", Some(Role::Vocal)),
            ("Impact Hit", Some(Role::Fx)),
            ("Drum Kit Kick", None),
            ("Init", None),
            ("Bright", None),
            ("Kickstart", None),
            ("", None),
        ];
        for (name, role) in cases {
            assert_eq!(classify(name), role, "{name}");
        }
    }

    /// As 1.x: a generator reads the role of an external plug-in sound from its patch name, so a pitched
    /// cowbell, a solo cello or a brass stab is a lead, a sub pad or strings a pad, a sub glide an
    /// 808, a choir a vocal, and a kit, a loop or an unknown program has no role.
    #[test]
    fn external_patch_names_map_to_the_generator_role_the_legacy_regression_expects() {
        let cases = [
            ("Dirty Phonk Cowbell", Some(Role::Lead)),
            ("808 Cowbell", Some(Role::Lead)),
            ("Saz Taksim", Some(Role::Lead)),
            ("Solo Cello", Some(Role::Lead)),
            ("Epic Brass Stabs", Some(Role::Lead)),
            ("Deep Sub Pad", Some(Role::Pad)),
            ("Cinematic Strings", Some(Role::Pad)),
            ("808 Sub Glide", Some(Role::Bass808)),
            ("Dark Choir", Some(Role::Vocal)),
            ("TRAP_Kick_Deep", Some(Role::Kick)),
            ("808 Sub", Some(Role::Bass808)),
            ("BS Analog Bass", Some(Role::Bass)),
            ("Kick Drum Kit", None),
            ("Bass Loop", None),
            ("Unknown 004", None),
            ("PAD Air", Some(Role::Pad)),
            ("Keys Piano", Some(Role::Keys)),
            ("Electric Guitar", Some(Role::Keys)),
            ("LD Electric Guitar", Some(Role::Lead)),
            ("Picked Bass Guitar", Some(Role::Bass)),
        ];
        for (name, role) in cases {
            assert_eq!(classify(name), role, "{name}");
        }
    }

    #[test]
    fn trigger_note_reads_the_labelled_key_of_one_library() {
        let codex = plugin("Waves", "CODEX");
        let mut sound = Sound::new(codex.clone(), "Kick Hard (C1)", Role::Kick);
        assert_eq!(program_trigger_note(&sound), 36);
        sound.name = "Hat Open (F#1)".to_owned();
        assert_eq!(program_trigger_note(&sound), 42);
        sound.name = "Snare (Db2)".to_owned();
        assert_eq!(program_trigger_note(&sound), 49);
        sound.name = "Kick (C9)".to_owned();
        assert_eq!(program_trigger_note(&sound), 60, "octave out of range");
        sound.name = "Kick (H1)".to_owned();
        assert_eq!(program_trigger_note(&sound), 60);
        sound.role = Role::Lead;
        sound.name = "Lead (C1)".to_owned();
        assert_eq!(program_trigger_note(&sound), 60, "drums only");
        let other = Sound::new(plugin("Other", "CODEX"), "Kick (C1)", Role::Kick);
        assert_eq!(program_trigger_note(&other), 60, "one vendor only");
        // As 1.x: another vendor's octave convention
        // is not guessed, the sound's own note (48 there) is kept.
        let mut kick = Sound::new(
            plugin("Different vendor", "CODEX Stereo"),
            "Kick (C1)",
            Role::Kick,
        );
        kick.note = 48;
        assert_eq!(
            program_trigger_note(&kick),
            48,
            "unknown vendor keeps its note"
        );
        let mut codex = Sound::new(
            plugin("Waves", "CODEX Stereo"),
            "Punch Kick (C1)",
            Role::Kick,
        );
        codex.note = 48;
        assert_eq!(program_trigger_note(&codex), 36, "the labelled key wins");
    }

    #[test]
    fn legal_file_names_have_no_separators() {
        // The preview names the 1.x generator writes: `<catalogue stem>-<sound index>.wav` and
        // `saved-<id>.wav`.
        for name in [
            "programs-1a2b-3.wav",
            "programs-7f3e9c2a5b1d4e60-12.wav",
            "saved-1.wav",
        ] {
            assert!(is_legal_file_name(name), "{name}");
        }
        assert!(!is_legal_file_name("../escape.wav"));
        assert!(!is_legal_file_name(r"sub\escape.wav"));
        assert!(!is_legal_file_name("a:b.wav"));
        assert!(!is_legal_file_name(".."));
        assert!(!is_legal_file_name("."));
        assert!(!is_legal_file_name(""));
        // Longer than the 1.x rule keeps: it would cut the name, so it is not one 1.x wrote.
        assert!(is_legal_file_name(&format!("{}.wav", "x".repeat(124))));
        assert!(!is_legal_file_name(&format!("{}.wav", "x".repeat(125))));
    }
}
