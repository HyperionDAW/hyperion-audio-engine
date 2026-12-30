//! Off-thread compilation of MIDI clips into sorted timeline sample events.

use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;

use super::articulation::{ArticulationAction, ArticulationDesc};
use super::expression::{NoteExpressionDesc, ScheduledExpression};
use crate::fade::FadeCurve;
use crate::tempo::TempoMap;

/// One note of a MIDI clip (project data).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MidiNoteDesc {
    /// Start in quarter-note beats relative to the clip start (may be negative; clipped).
    pub start_beats: f64,
    /// Length in quarter-note beats (negative counts as 0).
    pub length_beats: f64,
    /// Key 0..=127. Other values make the note invalid.
    pub key: u8,
    /// Velocity 0..=127 before clip gain/fades (larger values are clamped after scaling).
    pub velocity: u8,
    /// MIDI channel as stored in the project file, 1..=16. Other values make the note invalid.
    pub channel: u8,
    /// Chance `0.0..=1.0` that the note plays (see [`CompileOptions`]).
    pub probability: f32,
    /// The note carries per-note expression on an MPE member channel. Only decides whether the
    /// MPE zone configuration is sent and whether the note's entry in
    /// [`MidiClipDesc::expressions`] plays.
    pub expressive: bool,
    /// Index of the note's articulation in [`MidiClipDesc::articulations`]; `None` (or an index
    /// past the end) plays the note without one.
    pub articulation: Option<u16>,
    /// Legato link as in 1.x: the note continues the voice an earlier note
    /// started on this key. It sends no note-on of its own (only when playback starts inside
    /// it, then on this key), plays its pitch as a bend of [`MidiNoteDesc::voice_offset`]
    /// semitones from that key, and its release ends the voice. Such a note is never left out
    /// by its probability or a zero velocity, so the voice always ends.
    pub voice_key: Option<u8>,
    /// Semitones from [`MidiNoteDesc::voice_key`] to the note's own key, added to its pitch
    /// expression.
    pub voice_offset: f32,
    /// The voice goes on in a later note: no note-off at the end,
    /// unless no scheduled note takes the voice over.
    pub holds_voice: bool,
    /// Portamento time in beats (legacy R3 classic fallback): CC 5 with the time (seconds x
    /// 127 at the note's tempo) and CC 65 on are sent ahead of the onset, CC 65 off behind the
    /// release. `None` sends neither.
    pub portamento_beats: Option<f64>,
}

impl Default for MidiNoteDesc {
    /// The 1.x defaults: key 60, velocity 100, channel 1, one beat at the clip start.
    fn default() -> Self {
        Self {
            start_beats: 0.0,
            length_beats: 1.0,
            key: 60,
            velocity: 100,
            channel: 1,
            probability: 1.0,
            expressive: false,
            articulation: None,
            voice_key: None,
            voice_offset: 0.0,
            holds_voice: false,
            portamento_beats: None,
        }
    }
}

/// One MIDI clip on the timeline (project data).
#[derive(Debug, Clone, PartialEq)]
pub struct MidiClipDesc {
    /// Stable clip id; seeds the probability roll.
    pub id: u64,
    /// Clip start in quarter-note beats on the timeline.
    pub start_beats: f64,
    /// Clip length in quarter-note beats (negative counts as 0).
    pub length_beats: f64,
    /// A muted clip is left out of the compiled set entirely.
    pub muted: bool,
    /// Clip volume applied to onset velocities, clamped to `0.0..=4.0` (non-finite = 1).
    pub gain: f32,
    /// Effective fade-in length in beats; it scales the velocity of notes starting inside the fade.
    pub fade_in_beats: f64,
    /// Effective fade-out length in beats, as [`MidiClipDesc::fade_in_beats`].
    pub fade_out_beats: f64,
    /// Shape of the fade-in (legacy clip fade shape/curve); `None` falls back to
    /// [`CompileOptions::fade_gain`], then linear.
    pub fade_in_curve: Option<FadeCurve>,
    /// Shape of the fade-out, as [`MidiClipDesc::fade_in_curve`].
    pub fade_out_curve: Option<FadeCurve>,
    /// Notes in edit order (order breaks ties between events at the same sample).
    pub notes: Vec<MidiNoteDesc>,
    /// Per-note MPE expression (static offsets, curves, glide, vibrato) of the notes flagged
    /// [`MidiNoteDesc::expressive`]: seeded in front of the note-on, evaluated every
    /// [`EXPRESSION_STEP_SAMPLES`](super::EXPRESSION_STEP_SAMPLES) samples while the note
    /// sounds and reset behind the note-off. An expressive note without an entry only counts
    /// for the zone configuration.
    pub expressions: Vec<NoteExpressionDesc>,
    /// The track's expression-map articulations the notes refer to
    /// ([`MidiNoteDesc::articulation`]): what is sent before each such note and how the note
    /// itself changes (see [`ArticulationDesc`]).
    pub articulations: Vec<ArticulationDesc>,
}

impl Default for MidiClipDesc {
    /// The 1.x defaults: four beats at the origin, unity gain, no fades, no notes.
    fn default() -> Self {
        Self {
            id: 0,
            start_beats: 0.0,
            length_beats: 4.0,
            muted: false,
            gain: 1.0,
            fade_in_beats: 0.0,
            fade_out_beats: 0.0,
            fade_in_curve: None,
            fade_out_curve: None,
            notes: Vec::new(),
            expressions: Vec::new(),
            articulations: Vec::new(),
        }
    }
}

/// Which clip fade a fade-gain query is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FadeEdge {
    /// Fade-in at the clip start; progress 0 = clip start, 1 = end of the fade.
    In,
    /// Fade-out at the clip end; progress 0 = start of the fade, 1 = clip end.
    Out,
}

/// Fade gain callback: `(clip index in the input slice, edge, progress 0..=1) -> gain`.
///
/// The 1.x fade-in and fade-out curves for the clip's own fade shape and curve.
pub type FadeGainFn<'a> = &'a dyn Fn(usize, FadeEdge, f32) -> f32;

/// Options for [`compile_with`].
#[derive(Clone, Copy)]
pub struct CompileOptions<'a> {
    /// Apply [`MidiNoteDesc::probability`]. `true` by default; `false` reproduces the legacy
    /// engine, which stores probability but always plays the note.
    ///
    /// The roll is a pure function of `probability_seed`, the clip id, the note's clip-relative
    /// start beat, key and channel (SplitMix64 hash, no time-based RNG): offline and live renders
    /// of the same project make the same choice, edits to other notes do not re-roll a note,
    /// and copies of a clip (new id) roll independently. A note is decided once per compile, so
    /// looped passes repeat the same choice.
    pub honour_probability: bool,
    /// Seed of the probability roll (0 by default).
    pub probability_seed: u64,
    /// Identity of the clip content. The player sends CC 120/123 only when this changes; a
    /// recompile of the same content (tempo map or sample-rate change) passes the previous
    /// set's [`CompiledMidiClips::content_revision`] so playback only re-chases. `None` = new
    /// content (a fresh revision).
    pub content_revision: Option<u64>,
    /// Fade shape callback for clips without their own curve ([`MidiClipDesc::fade_in_curve`]);
    /// `None` = linear (`t` for fade-in, `1 - t` for fade-out).
    pub fade_gain: Option<FadeGainFn<'a>>,
}

impl Default for CompileOptions<'_> {
    fn default() -> Self {
        Self {
            honour_probability: true,
            probability_seed: 0,
            content_revision: None,
            fade_gain: None,
        }
    }
}

impl fmt::Debug for CompileOptions<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompileOptions")
            .field("honour_probability", &self.honour_probability)
            .field("probability_seed", &self.probability_seed)
            .field("content_revision", &self.content_revision)
            .field("fade_gain", &self.fade_gain.map(|_| "custom"))
            .finish()
    }
}

/// A compiled note: absolute timeline sample span and final onset data.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScheduledNote {
    /// Onset timeline sample.
    pub start: i64,
    /// Release timeline sample (`> start`).
    pub end: i64,
    /// MIDI channel 0..=15 (project channel - 1).
    pub channel: u8,
    /// Key 0..=127.
    pub key: u8,
    /// Normalized onset velocity (`scaled / 127`, never 0).
    pub velocity: f32,
}

/// A release entry, sorted by `sample`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Release {
    pub(super) sample: i64,
    pub(super) channel: u8,
    pub(super) key: u8,
    /// CC 65 off follows the note-off.
    pub(super) portamento: bool,
}

/// What [`compile_with`] did with the input notes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompileStats {
    /// Notes in the compiled set.
    pub scheduled: usize,
    /// Clips skipped because they are muted.
    pub muted_clips: usize,
    /// Notes outside their clip or of zero length in samples (`end <= start`).
    pub culled: usize,
    /// Notes whose velocity became 0 after clip gain/fades.
    pub silent: usize,
    /// Notes left out by the probability roll.
    pub probability_dropped: usize,
    /// Notes with a key above 127, a channel outside 1..=16 or non-finite positions (including
    /// every note of a clip with a non-finite position).
    pub invalid: usize,
    /// Scheduled notes that send articulation actions before their onset.
    pub articulated: usize,
    /// Scheduled notes that continue or hold a legato voice.
    pub legato_links: usize,
}

/// Immutable compiled MIDI clip set. Built off the audio thread; read by [`MidiClipPlayer`].
///
/// [`MidiClipPlayer`]: super::MidiClipPlayer
#[derive(Debug, Clone)]
pub struct CompiledMidiClips {
    generation: u64,
    content_revision: u64,
    /// Notes sorted by (start, clip index, note index).
    notes: Vec<ScheduledNote>,
    /// Releases sorted by (end, clip index, note index).
    releases: Vec<Release>,
    /// Expression of each note ([`NO_EXPRESSION`] for none), parallel to `notes`.
    note_links: Vec<u32>,
    /// Expression of each release's note, parallel to `releases`.
    release_links: Vec<u32>,
    expressions: Vec<ScheduledExpression>,
    /// How each note starts, parallel to `notes`.
    note_onsets: Vec<Onset>,
    /// Articulation actions of all clips, each articulation's run stored once per clip.
    actions: Vec<ArticulationAction>,
    /// Max-end segment tree over `notes` (1-based heap layout, `2 * leaves` entries).
    max_end: Vec<i64>,
    leaves: usize,
    uses_mpe: bool,
    stats: CompileStats,
}

/// A note's articulation actions: `len` entries of [`CompiledMidiClips`]' actions from `start`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ActionRange {
    start: u32,
    len: u32,
}

/// How a compiled note starts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Onset {
    /// Its articulation actions.
    actions: ActionRange,
    /// It continues a legato voice: no note-on unless chased.
    pub(super) continues: bool,
    /// It keeps its voice for a later note: no release if that note is there (used while
    /// compiling).
    holds: bool,
    /// CC 5 value of its portamento, sent with CC 65 on ahead of a scheduled onset.
    pub(super) portamento: Option<u8>,
}

/// Link value of a note without expression.
const NO_EXPRESSION: u32 = u32::MAX;

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
}

impl Default for CompiledMidiClips {
    /// An empty set with a fresh identity.
    fn default() -> Self {
        let generation = next_generation();
        Self::from_parts(
            generation,
            generation,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            false,
            CompileStats::default(),
        )
    }
}

impl CompiledMidiClips {
    #[allow(
        clippy::too_many_arguments,
        reason = "the parts of one compiled set, built in one place"
    )]
    fn from_parts(
        generation: u64,
        content_revision: u64,
        linked_notes: Vec<(ScheduledNote, u32, Onset)>,
        linked_releases: Vec<(Release, u32)>,
        expressions: Vec<ScheduledExpression>,
        actions: Vec<ArticulationAction>,
        uses_mpe: bool,
        stats: CompileStats,
    ) -> Self {
        let mut notes = Vec::with_capacity(linked_notes.len());
        let mut note_links = Vec::with_capacity(linked_notes.len());
        let mut note_onsets = Vec::with_capacity(linked_notes.len());
        for (note, link, onset) in linked_notes {
            notes.push(note);
            note_links.push(link);
            note_onsets.push(onset);
        }
        let (releases, release_links): (Vec<_>, Vec<_>) = linked_releases.into_iter().unzip();
        let leaves = notes.len().next_power_of_two();
        let mut max_end = vec![i64::MIN; 2 * leaves];
        if let Some(leaf_slots) = max_end.get_mut(leaves..) {
            for (slot, note) in leaf_slots.iter_mut().zip(&notes) {
                *slot = note.end;
            }
        }
        for node in (1..leaves).rev() {
            let left = max_end.get(2 * node).copied().unwrap_or(i64::MIN);
            let right = max_end.get(2 * node + 1).copied().unwrap_or(i64::MIN);
            if let Some(slot) = max_end.get_mut(node) {
                *slot = left.max(right);
            }
        }
        Self {
            generation,
            content_revision,
            notes,
            releases,
            note_links,
            release_links,
            expressions,
            note_onsets,
            actions,
            max_end,
            leaves,
            uses_mpe,
            stats,
        }
    }

    /// Unique identity of this compiled set (changes on every compile).
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Identity of the clip content (see [`CompileOptions::content_revision`]).
    pub fn content_revision(&self) -> u64 {
        self.content_revision
    }

    /// Number of scheduled notes.
    pub fn len(&self) -> usize {
        self.notes.len()
    }

    /// `true` when no note is scheduled.
    pub fn is_empty(&self) -> bool {
        self.notes.is_empty()
    }

    /// Scheduled notes sorted by onset (ties: clip order, then note order).
    pub fn notes(&self) -> &[ScheduledNote] {
        &self.notes
    }

    /// `true` when the MPE zone configuration is sent on discontinuities.
    pub fn uses_mpe(&self) -> bool {
        self.uses_mpe
    }

    /// What the compile step did with the input.
    pub fn stats(&self) -> CompileStats {
        self.stats
    }

    pub(super) fn note(&self, index: usize) -> Option<&ScheduledNote> {
        self.notes.get(index)
    }

    pub(super) fn release(&self, index: usize) -> Option<&Release> {
        self.releases.get(index)
    }

    /// Expression index of note `index`, if it has one.
    pub(super) fn note_expression(&self, index: usize) -> Option<u32> {
        self.note_links
            .get(index)
            .copied()
            .filter(|link| *link != NO_EXPRESSION)
    }

    /// Expression index of the note release `index` ends, if it has one.
    pub(super) fn release_expression(&self, index: usize) -> Option<u32> {
        self.release_links
            .get(index)
            .copied()
            .filter(|link| *link != NO_EXPRESSION)
    }

    /// The compiled expression `index`.
    pub(super) fn expression(&self, index: u32) -> Option<&ScheduledExpression> {
        self.expressions.get(index as usize)
    }

    /// The articulation actions sent before note `index` (empty for none).
    pub(super) fn note_actions(&self, index: usize) -> &[ArticulationAction] {
        let Some(onset) = self.note_onsets.get(index) else {
            return &[];
        };
        let start = onset.actions.start as usize;
        self.actions
            .get(start..start.saturating_add(onset.actions.len as usize))
            .unwrap_or(&[])
    }

    /// How note `index` starts.
    pub(super) fn note_onset(&self, index: usize) -> Onset {
        self.note_onsets.get(index).copied().unwrap_or_default()
    }

    /// Some note continues or holds a legato voice.
    pub(super) fn has_links(&self) -> bool {
        self.stats.legato_links > 0
    }

    /// Some note has an expression.
    pub(super) fn has_expressions(&self) -> bool {
        !self.expressions.is_empty()
    }

    /// Index of the first note starting at or after `sample`.
    pub(super) fn first_note_at_or_after(&self, sample: i64) -> usize {
        self.notes.partition_point(|n| n.start < sample)
    }

    /// Index of the first release at or after `sample`, searching from `from`.
    pub(super) fn first_release_at_or_after(&self, from: usize, sample: i64) -> usize {
        from + self
            .releases
            .get(from..)
            .map_or(0, |rest| rest.partition_point(|r| r.sample < sample))
    }

    /// Calls `f` in onset order for every note with index `< limit` that still sounds at
    /// `sample` (`end > sample`). Real-time safe: `O((k + 1) log n)` for `k` reported notes,
    /// recursion depth `log2(n) + 1`.
    #[cfg(test)]
    pub(super) fn for_each_sounding(
        &self,
        limit: usize,
        sample: i64,
        f: &mut impl FnMut(&ScheduledNote),
    ) {
        self.visit(1, 0, self.leaves, limit, sample, &mut |_, note| f(note));
    }

    /// [`for_each_sounding`](Self::for_each_sounding) with the note's index.
    pub(super) fn for_each_sounding_indexed(
        &self,
        limit: usize,
        sample: i64,
        f: &mut impl FnMut(usize, &ScheduledNote),
    ) {
        self.visit(1, 0, self.leaves, limit, sample, f);
    }

    fn visit(
        &self,
        node: usize,
        lo: usize,
        hi: usize,
        limit: usize,
        sample: i64,
        f: &mut impl FnMut(usize, &ScheduledNote),
    ) {
        if lo >= limit || hi <= lo {
            return;
        }
        let Some(&max_end) = self.max_end.get(node) else {
            return;
        };
        if max_end <= sample {
            return;
        }
        if hi - lo == 1 {
            if let Some(note) = self.notes.get(lo) {
                f(lo, note);
            }
            return;
        }
        let mid = lo + (hi - lo) / 2;
        self.visit(2 * node, lo, mid, limit, sample, f);
        self.visit(2 * node + 1, mid, hi, limit, sample, f);
    }
}

/// [`compile_with`] with default options (probability honoured with seed 0, linear fades).
///
/// Allocates; call off the audio thread.
pub fn compile(map: &TempoMap, clips: &[MidiClipDesc]) -> CompiledMidiClips {
    compile_with(map, clips, &CompileOptions::default())
}

/// Compiles `clips` against `map` into sorted timeline sample events.
///
/// Allocates; call off the audio thread.
pub fn compile_with(
    map: &TempoMap,
    clips: &[MidiClipDesc],
    options: &CompileOptions<'_>,
) -> CompiledMidiClips {
    let mut stats = CompileStats::default();
    let mut uses_mpe = false;
    let capacity = clips
        .iter()
        .filter(|c| !c.muted)
        .map(|c| c.notes.len())
        .sum();
    // Pushed in (clip, note) order; stable sorts keep that order for equal samples.
    let mut notes: Vec<(ScheduledNote, u32, Onset)> = Vec::with_capacity(capacity);
    let mut expressions: Vec<ScheduledExpression> = Vec::new();
    let mut actions: Vec<ArticulationAction> = Vec::new();
    // The action run of each articulation of the current clip, stored on first use.
    let mut runs: Vec<Option<ActionRange>> = Vec::new();

    for (clip_index, clip) in clips.iter().enumerate() {
        if clip.muted {
            stats.muted_clips += 1;
            continue;
        }
        if !(clip.start_beats.is_finite() && clip.length_beats.is_finite()) {
            stats.invalid += clip.notes.len();
            continue;
        }
        let clip_length = clip.length_beats.max(0.0);
        let clip_start = map.beats_to_samples(clip.start_beats);
        let clip_end = map.beats_to_samples(clip.start_beats + clip_length);

        // The expression entry of each note, by note index.
        let mut entries: Vec<Option<&NoteExpressionDesc>> = vec![None; clip.notes.len()];
        for entry in &clip.expressions {
            if let Some(slot) = entries.get_mut(entry.note) {
                *slot = Some(entry);
            }
        }

        runs.clear();
        runs.resize(clip.articulations.len(), None);

        for (note_index, note) in clip.notes.iter().enumerate() {
            if note.key > 127
                || note.voice_key.is_some_and(|k| k > 127)
                || !(1..=16).contains(&note.channel)
                || !(note.start_beats.is_finite() && note.length_beats.is_finite())
            {
                stats.invalid += 1;
                continue;
            }
            // Decided over all notes of the clip.
            if note.expressive && note.channel >= 2 && note.channel != 10 {
                uses_mpe = true;
            }

            let articulation = note.articulation.and_then(|index| {
                clip.articulations
                    .get(usize::from(index))
                    .map(|a| (usize::from(index), a))
            });
            let (channel, articulation_scale) = match articulation {
                Some((_, a)) => (a.channel_for(note.channel), a.velocity_scale()),
                None => (note.channel, 1.0),
            };
            let continues = note.voice_key.is_some();
            let linked = continues || note.holds_voice;

            let note_start_beats = clip.start_beats + note.start_beats;
            let note_end_beats = note_start_beats + note.length_beats.max(0.0);
            let start = map.beats_to_samples(note_start_beats).max(clip_start);
            let end = map.beats_to_samples(note_end_beats).min(clip_end);
            if end <= start {
                stats.culled += 1;
                continue;
            }

            let mut velocity = scaled_velocity(
                note.velocity,
                velocity_scale(clip_index, clip, note, options),
                articulation_scale,
            );
            if velocity == 0 {
                if !continues {
                    stats.silent += 1;
                    continue;
                }
                // A continuation must still end its voice; chased, it starts at 1.
                velocity = 1;
            }

            if options.honour_probability
                && !continues
                && !probability_keeps(options.probability_seed, clip.id, note)
            {
                stats.probability_dropped += 1;
                continue;
            }

            let entry = entries
                .get(note_index)
                .copied()
                .flatten()
                .filter(|_| note.expressive);
            let seconds_per_beat = map.beats_to_seconds(note_start_beats + 1.0)
                - map.beats_to_seconds(note_start_beats);
            let link = match (entry, u32::try_from(expressions.len())) {
                (Some(entry), Ok(link)) if link != NO_EXPRESSION => {
                    expressions.push(ScheduledExpression::new(
                        entry.clone(),
                        (start, end),
                        // The channel the note plays on (after an articulation's remap), so
                        // the expression reaches its voice; the key only seeds the
                        // humanising (legacy: the note's own key).
                        channel - 1,
                        note.key,
                        note.start_beats,
                        note.length_beats,
                        seconds_per_beat,
                        if continues { note.voice_offset } else { 0.0 },
                    ));
                    link
                }
                _ => NO_EXPRESSION,
            };
            let range = match articulation {
                Some((index, a)) => match runs.get_mut(index) {
                    Some(Some(range)) => *range,
                    Some(slot) => {
                        let range = ActionRange {
                            start: u32::try_from(actions.len()).unwrap_or(u32::MAX),
                            len: u32::try_from(a.actions.len()).unwrap_or(0),
                        };
                        actions.extend_from_slice(&a.actions);
                        *slot = Some(range);
                        range
                    }
                    None => ActionRange::default(),
                },
                None => ActionRange::default(),
            };
            if range.len > 0 {
                stats.articulated += 1;
            }
            if linked {
                stats.legato_links += 1;
            }
            notes.push((
                ScheduledNote {
                    start,
                    end,
                    channel: channel - 1,
                    key: note.voice_key.unwrap_or(note.key),
                    velocity: f32::from(velocity) / 127.0,
                },
                link,
                Onset {
                    actions: range,
                    continues,
                    holds: note.holds_voice,
                    portamento: note
                        .portamento_beats
                        .map(|beats| portamento_value(beats, seconds_per_beat)),
                },
            ));
        }
    }

    // A note that hands its voice on is ended by the last note of the chain. Without a later note
    // that takes the voice over it ends by itself.
    let handed_on = handed_on(&notes);
    let mut releases: Vec<(Release, u32)> = notes
        .iter()
        .enumerate()
        .filter(|(index, _)| !handed_on.get(*index).is_some_and(|held| *held))
        .map(|(_, (n, link, onset))| {
            (
                Release {
                    sample: n.end,
                    channel: n.channel,
                    key: n.key,
                    portamento: onset.portamento.is_some(),
                },
                *link,
            )
        })
        .collect();
    notes.sort_by_key(|(n, _, _)| n.start);
    releases.sort_by_key(|(r, _)| r.sample);
    stats.scheduled = notes.len();

    let generation = next_generation();
    let content_revision = options.content_revision.unwrap_or(generation);
    CompiledMidiClips::from_parts(
        generation,
        content_revision,
        notes,
        releases,
        expressions,
        actions,
        uses_mpe,
        stats,
    )
}

/// Per note, whether a later note takes its voice over: one that continues a voice on the same
/// channel and key, each taking the voice that was held last. A continuation can be missing
/// (trimmed off with the clip's end, invalid) or play on another channel (an articulation).
fn handed_on(notes: &[(ScheduledNote, u32, Onset)]) -> Vec<bool> {
    let mut handed = vec![false; notes.len()];
    if !notes.iter().any(|(_, _, onset)| onset.holds) {
        return handed;
    }
    let mut order: Vec<usize> = (0..notes.len()).collect();
    order.sort_by_key(|&i| notes[i].0.start);
    // Held voices still waiting for the note that takes them over, by channel and key.
    let mut waiting: HashMap<(u8, u8), Vec<usize>> = HashMap::new();
    for i in order {
        let (note, _, onset) = &notes[i];
        let voices = waiting.entry((note.channel, note.key)).or_default();
        if onset.continues
            && let Some(held) = voices.pop()
        {
            handed[held] = true;
        }
        if onset.holds {
            voices.push(i);
        }
    }
    handed
}

/// The CC 5 value of a portamento of `beats` (seconds x 127,
/// rounded, 0..=127).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "rounded and clamped to 0..=127 first; NaN saturates to 0"
)]
fn portamento_value(beats: f64, seconds_per_beat: f64) -> u8 {
    ((beats.max(0.0) * seconds_per_beat * 127.0) + 0.5)
        .floor()
        .clamp(0.0, 127.0) as u8
}

/// Clip gain times the fade gains at the note's start.
#[allow(
    clippy::cast_possible_truncation,
    reason = "fade progress is a 0..=1 ratio; f32 precision is what the legacy fade math uses"
)]
fn velocity_scale(
    clip_index: usize,
    clip: &MidiClipDesc,
    note: &MidiNoteDesc,
    options: &CompileOptions<'_>,
) -> f32 {
    let mut scale = if clip.gain.is_finite() {
        clip.gain.clamp(0.0, 4.0)
    } else {
        1.0
    };
    let length = clip.length_beats.max(0.0);
    if length <= 0.0 {
        return scale;
    }
    let fade = |edge: FadeEdge, t: f32| match (edge, clip.fade_in_curve, clip.fade_out_curve) {
        (FadeEdge::In, Some(curve), _) => curve.fade_in(t),
        (FadeEdge::Out, _, Some(curve)) => curve.fade_out(t),
        _ => match options.fade_gain {
            Some(gain) => gain(clip_index, edge, t),
            None => match edge {
                FadeEdge::In => t,
                FadeEdge::Out => 1.0 - t,
            },
        },
    };
    let position = note.start_beats.clamp(0.0, length);
    // `f64::max` ignores NaN, so a non-finite fade length counts as no fade.
    let fade_in = clip.fade_in_beats.max(0.0).min(length);
    let fade_out = clip.fade_out_beats.max(0.0).min(length);
    if fade_in > 1.0e-6 && position < fade_in {
        scale *= fade(FadeEdge::In, (position / fade_in) as f32);
    }
    if fade_out > 1.0e-6 && position > length - fade_out {
        let t = ((position - (length - fade_out)) / fade_out) as f32;
        scale *= fade(FadeEdge::Out, t.clamp(0.0, 1.0));
    }
    scale
}

/// `round(velocity * scale * factor)` (ties to even, as the legacy rounding; multiplied in
/// that order, as legacy) clamped to 0..=127. `factor` is the articulation's velocity factor.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is rounded and clamped to 0..=127 first; NaN saturates to 0"
)]
fn scaled_velocity(velocity: u8, scale: f32, factor: f32) -> u8 {
    (f32::from(velocity) * scale * factor)
        .round_ties_even()
        .clamp(0.0, 127.0) as u8
}

/// SplitMix64 finaliser.
const fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Whether a note plays: the one rule for a note's chance ([`CompileOptions::honour_probability`]),
/// for players that do not compile their clips (the clip launcher). `clip_id` is the clip's id
/// or, for a launcher slot, the slot's.
#[must_use]
pub fn chance_keeps(seed: u64, clip_id: u64, note: &MidiNoteDesc) -> bool {
    probability_keeps(seed, clip_id, note)
}

/// Deterministic probability roll from the note's identity and position.
#[allow(
    clippy::cast_precision_loss,
    reason = "a 53-bit integer converts to f64 exactly"
)]
fn probability_keeps(seed: u64, clip_id: u64, note: &MidiNoteDesc) -> bool {
    let p = note.probability;
    if p.is_nan() || p >= 1.0 {
        return true;
    }
    if p <= 0.0 {
        return false;
    }
    // `+ 0.0` folds -0.0 into 0.0 so both spellings of the same position roll alike.
    let position = (note.start_beats + 0.0).to_bits();
    let identity = u64::from(note.key) | (u64::from(note.channel) << 8);
    let h = mix(mix(mix(mix(seed) ^ clip_id) ^ position) ^ identity);
    let unit = (h >> 11) as f64 * (1.0 / (1u64 << 53) as f64);
    unit < f64::from(p)
}
