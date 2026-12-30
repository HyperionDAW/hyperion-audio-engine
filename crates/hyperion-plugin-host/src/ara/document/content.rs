//! ARA content readers (host side): notes, tempo entries, bar signatures,
//! the static tuning, key signatures and sheet chords of an audio source, an audio modification or a playback
//! region, read from the plug-in's document controller (`ARAInterface.h`, content reader calls:
//! `is…ContentAvailable`, `get…ContentGrade`, `create…ContentReader`, `getContentReaderEventCount`,
//! `getContentReaderDataForEvent`, `destroyContentReader`).
//!
//! The plug-in owns the event records, so every record is copied into an owned Rust struct (names
//! included) before the reader is destroyed. No plug-in type or pointer leaves this module.
//! Units follow the SDK: times are seconds, `position` fields are quarter notes.

use super::{AraDocument, AraDocumentError, AraObjectId, AraObjectKind, CStr, Ref, c_char, c_void};

/// The most events one reader may report. A plug-in that claims more is treated as broken
/// (the count is read from foreign code, so it cannot be trusted with an allocation).
pub const MAX_CONTENT_EVENTS: usize = 1_000_000;

/// `ARAContentType`: what a content reader returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AraContentType {
    /// `kARAContentTypeNotes` (10): [`AraNote`].
    Notes,
    /// `kARAContentTypeTempoEntries` (20): [`AraTempoEntry`].
    TempoEntries,
    /// `kARAContentTypeBarSignatures` (21): [`AraBarSignature`].
    BarSignatures,
    /// `kARAContentTypeStaticTuning` (31, ARA 2.0): one [`AraTuning`].
    StaticTuning,
    /// `kARAContentTypeKeySignatures` (42): [`AraKeySignature`].
    KeySignatures,
    /// `kARAContentTypeSheetChords` (45): [`AraChord`].
    SheetChords,
}

impl AraContentType {
    /// The SDK's `ARAContentType` value.
    #[must_use]
    pub fn raw(self) -> i32 {
        match self {
            Self::Notes => 10,
            Self::TempoEntries => 20,
            Self::BarSignatures => 21,
            Self::StaticTuning => 31,
            Self::KeySignatures => 42,
            Self::SheetChords => 45,
        }
    }

    /// The type of an SDK `ARAContentType` value; `None` for one this host does not read.
    /// (`kARAContentTypeBeatmarkers`, 11, is commented out in the SDK, "postponed until needed",
    /// so no plug-in can answer it.)
    #[must_use]
    pub fn from_raw(raw: i32) -> Option<Self> {
        Some(match raw {
            10 => Self::Notes,
            20 => Self::TempoEntries,
            21 => Self::BarSignatures,
            31 => Self::StaticTuning,
            42 => Self::KeySignatures,
            45 => Self::SheetChords,
            _ => return None,
        })
    }
}

/// `ARAContentGrade`: how good the plug-in's information is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AraContentGrade {
    /// `kARAContentGradeInitial` (0): the plug-in's default, nothing analysed.
    Initial,
    /// `kARAContentGradeDetected` (1): found by the plug-in's analysis.
    Detected,
    /// `kARAContentGradeAdjusted` (2): edited by the user.
    Adjusted,
    /// `kARAContentGradeApproved` (3): confirmed by the user.
    Approved,
}

impl AraContentGrade {
    /// The SDK's `ARAContentGrade` value.
    #[must_use]
    pub fn raw(self) -> i32 {
        self as i32
    }

    /// The grade of an SDK value; `None` outside 0..=3.
    #[must_use]
    pub fn from_raw(raw: i32) -> Option<Self> {
        Some(match raw {
            0 => Self::Initial,
            1 => Self::Detected,
            2 => Self::Adjusted,
            3 => Self::Approved,
            _ => return None,
        })
    }
}

/// `ARAContentTimeRange`: an optimization hint to a reader. Events at `start` are in, events at
/// `start + duration` are out; the plug-in may return events outside it, so check positions.
/// Seconds; for a playback region the range is in playback time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AraContentRange {
    /// Start in seconds.
    pub start: f64,
    /// Length in seconds (not negative).
    pub duration: f64,
}

/// `ARAContentUpdateFlags`: which abstractions of the content a change leaves alone. The SDK
/// sets a bit for each scope that **remains unchanged**; no bit set (0) means everything
/// changed. The accessors answer the other way round, "does this change touch ...".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct AraContentUpdateFlags(i32);

impl AraContentUpdateFlags {
    /// No flag: everything changed (`kARAContentUpdateEverythingChanged`).
    pub const EVERYTHING_CHANGED: Self = Self(0);
    /// `kARAContentUpdateSignalScopeRemainsUnchanged`.
    pub const SIGNAL_UNCHANGED: i32 = 1 << 0;
    /// `kARAContentUpdateNoteScopeRemainsUnchanged`.
    pub const NOTES_UNCHANGED: i32 = 1 << 1;
    /// `kARAContentUpdateTimingScopeRemainsUnchanged` (tempo, bar signatures).
    pub const TIMING_UNCHANGED: i32 = 1 << 2;
    /// `kARAContentUpdateTuningScopeRemainsUnchanged`.
    pub const TUNING_UNCHANGED: i32 = 1 << 3;
    /// `kARAContentUpdateHarmonicScopeRemainsUnchanged` (key signatures, chords).
    pub const HARMONIC_UNCHANGED: i32 = 1 << 4;
    const KNOWN: i32 = 0b1_1111;

    /// From the SDK's value; bits the SDK does not define are dropped.
    #[must_use]
    pub fn from_raw(raw: i32) -> Self {
        Self(raw & Self::KNOWN)
    }

    /// The SDK's value.
    #[must_use]
    pub fn raw(self) -> i32 {
        self.0
    }

    /// Every scope changed (no "unchanged" bit).
    #[must_use]
    pub fn everything_changed(self) -> bool {
        self.0 == 0
    }

    /// The signal (sample values, head and tail times) changed.
    #[must_use]
    pub fn signal_changed(self) -> bool {
        self.0 & Self::SIGNAL_UNCHANGED == 0
    }

    /// Notes (and beat markers) changed: [`AraContentType::Notes`].
    #[must_use]
    pub fn notes_changed(self) -> bool {
        self.0 & Self::NOTES_UNCHANGED == 0
    }

    /// Tempo entries changed: [`AraContentType::TempoEntries`] (the timing scope).
    #[must_use]
    pub fn tempo_changed(self) -> bool {
        self.0 & Self::TIMING_UNCHANGED == 0
    }

    /// Bar signatures changed: [`AraContentType::BarSignatures`] (the timing scope).
    #[must_use]
    pub fn bar_signatures_changed(self) -> bool {
        self.0 & Self::TIMING_UNCHANGED == 0
    }

    /// Tuning changed: [`AraContentType::StaticTuning`] (the tuning scope).
    #[must_use]
    pub fn tuning_changed(self) -> bool {
        self.0 & Self::TUNING_UNCHANGED == 0
    }

    /// Key signatures changed: [`AraContentType::KeySignatures`] (the harmonic scope).
    #[must_use]
    pub fn key_signatures_changed(self) -> bool {
        self.0 & Self::HARMONIC_UNCHANGED == 0
    }

    /// Chords changed: [`AraContentType::SheetChords`] (the harmonic scope).
    #[must_use]
    pub fn chords_changed(self) -> bool {
        self.0 & Self::HARMONIC_UNCHANGED == 0
    }

    /// Whether content of `content_type` needs to be read again after this change.
    #[must_use]
    pub fn affects(self, content_type: AraContentType) -> bool {
        match content_type {
            AraContentType::Notes => self.notes_changed(),
            AraContentType::TempoEntries => self.tempo_changed(),
            AraContentType::BarSignatures => self.bar_signatures_changed(),
            AraContentType::StaticTuning => self.tuning_changed(),
            AraContentType::KeySignatures => self.key_signatures_changed(),
            AraContentType::SheetChords => self.chords_changed(),
        }
    }
}

/// A content change the plug-in announced (`notifyAudioSourceContentChanged`,
/// `notifyAudioModificationContentChanged`, `notifyPlaybackRegionContentChanged`), taken with
/// [`AraDocument::take_content_changes`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AraContentChange {
    /// The object whose content changed.
    pub target: AraContentTarget,
    /// The part that changed (seconds; playback time for a region); `None`: all of it.
    pub range: Option<AraContentRange>,
    /// Which scopes the change leaves alone.
    pub flags: AraContentUpdateFlags,
}

/// `ARAAnalysisProgressState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AraAnalysisState {
    /// `kARAAnalysisProgressStarted` (0).
    Started,
    /// `kARAAnalysisProgressUpdated` (1).
    Updated,
    /// `kARAAnalysisProgressCompleted` (2), also after a cancelled analysis.
    Completed,
}

impl AraAnalysisState {
    /// The SDK's value.
    #[must_use]
    pub fn raw(self) -> i32 {
        match self {
            Self::Started => 0,
            Self::Updated => 1,
            Self::Completed => 2,
        }
    }

    /// From the SDK's value.
    #[must_use]
    pub fn from_raw(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Started),
            1 => Some(Self::Updated),
            2 => Some(Self::Completed),
            _ => None,
        }
    }
}

/// Analysis progress of an audio source (`notifyAudioSourceAnalysisProgress`), taken with
/// [`AraDocument::take_analysis_progress`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AraAnalysisProgress {
    /// The audio source.
    pub audio_source: AraObjectId,
    /// Where the analysis is.
    pub state: AraAnalysisState,
    /// Progress, 0 to 1.
    pub value: f32,
}

/// What a plug-in callback stored (host refs, not yet checked against the model).
#[derive(Clone, Copy, Debug)]
pub(super) enum RawNotice {
    Content {
        kind: AraObjectKind,
        host: usize,
        range: Option<AraContentRange>,
        flags: i32,
    },
    Progress {
        host: usize,
        state: i32,
        value: f32,
    },
}

/// Most notices kept between two polls; when more arrive the oldest go (a plug-in that
/// reports faster than the host polls loses only history, the newest state stays).
pub const MAX_PENDING_NOTICES: usize = 4096;

impl AraDocument {
    /// The content changes the plug-in announced since the last call (oldest first). The plug-in
    /// only announces inside [`AraDocument::notify_model_updates`] and on the thread that called
    /// it (the main thread), the host only records them there, and the application polls with
    /// this call. A change for an object that is gone by now is dropped. At most
    /// [`MAX_PENDING_NOTICES`] changes are kept between two calls.
    #[must_use]
    pub fn take_content_changes(&self) -> Vec<AraContentChange> {
        let notices = std::mem::take(&mut *super::lock(&self.host.changes));
        notices
            .into_iter()
            .filter_map(|n| match n {
                RawNotice::Content {
                    kind,
                    host,
                    range,
                    flags,
                } => {
                    let id = AraObjectId(host);
                    (self.object_kind(id) == Some(kind)).then(|| AraContentChange {
                        target: match kind {
                            AraObjectKind::AudioSource => AraContentTarget::AudioSource(id),
                            AraObjectKind::AudioModification => {
                                AraContentTarget::AudioModification(id)
                            }
                            _ => AraContentTarget::PlaybackRegion(id),
                        },
                        range,
                        flags: AraContentUpdateFlags::from_raw(flags),
                    })
                }
                RawNotice::Progress { .. } => None,
            })
            .collect()
    }

    /// The analysis progress notices since the last call (oldest first), for audio sources that
    /// still exist; same rules as [`Self::take_content_changes`].
    #[must_use]
    pub fn take_analysis_progress(&self) -> Vec<AraAnalysisProgress> {
        let notices = std::mem::take(&mut *super::lock(&self.host.progress));
        notices
            .into_iter()
            .filter_map(|n| match n {
                RawNotice::Progress { host, state, value } => {
                    let id = AraObjectId(host);
                    (self.object_kind(id) == Some(AraObjectKind::AudioSource) && !value.is_nan())
                        .then(|| {
                            Some(AraAnalysisProgress {
                                audio_source: id,
                                state: AraAnalysisState::from_raw(state)?,
                                value: value.clamp(0.0, 1.0),
                            })
                        })
                        .flatten()
                }
                RawNotice::Content { .. } => None,
            })
            .collect()
    }
}

/// What content is read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AraContentTarget {
    /// A live audio source (original, untransformed content).
    AudioSource(AraObjectId),
    /// A live audio modification (original, untransformed content).
    AudioModification(AraObjectId),
    /// A live playback region (transformed content, in playback time).
    PlaybackRegion(AraObjectId),
}

impl AraContentTarget {
    /// The object the content belongs to.
    #[must_use]
    pub fn id(self) -> AraObjectId {
        match self {
            Self::AudioSource(id) | Self::AudioModification(id) | Self::PlaybackRegion(id) => id,
        }
    }

    fn kind(self) -> AraObjectKind {
        match self {
            Self::AudioSource(_) => AraObjectKind::AudioSource,
            Self::AudioModification(_) => AraObjectKind::AudioModification,
            Self::PlaybackRegion(_) => AraObjectKind::PlaybackRegion,
        }
    }

    /// Indexes of `is…Available`, `get…Grade` and `create…Reader` in `model_graph`.
    fn slots(self) -> (usize, usize, usize) {
        match self {
            Self::AudioSource(_) => (at::SOURCE_AVAILABLE, at::SOURCE_GRADE, at::SOURCE_READER),
            Self::AudioModification(_) => (
                at::MODIFICATION_AVAILABLE,
                at::MODIFICATION_GRADE,
                at::MODIFICATION_READER,
            ),
            Self::PlaybackRegion(_) => (at::REGION_AVAILABLE, at::REGION_GRADE, at::REGION_READER),
        }
    }
}

/// One note (`ARAContentNote`). Times are seconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AraNote {
    /// Average frequency in Hz; `None` for a note without a defined pitch (percussive).
    pub frequency: Option<f32>,
    /// MIDI note number (69 is A4, 440 Hz); `None` for a note without a defined pitch.
    pub pitch_number: Option<i32>,
    /// Level, 0.0 (weak) to 1.0 (strong), perceptually scaled.
    pub volume: f32,
    /// Start of the note ("note on") in seconds, relative to the start of the song (playback
    /// region) or of the audio source / modification.
    pub start_position: f64,
    /// Quantization anchor, seconds after `start_position`.
    pub attack_duration: f64,
    /// Release point ("note off"), seconds after `start_position`.
    pub note_duration: f64,
    /// End of the whole sound, seconds after `start_position`.
    pub signal_duration: f64,
}

/// One tempo sync point (`ARAContentTempoEntry`). The tempo between two entries is
/// `(q2 - q1) / (t2 - t1) * 60` bpm; the first and last tempo extend outwards.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AraTempoEntry {
    /// Time in seconds.
    pub time_position: f64,
    /// The same moment in quarter notes.
    pub quarter_position: f64,
}

/// One bar signature change (`ARAContentBarSignature`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AraBarSignature {
    /// Beats per bar.
    pub numerator: i32,
    /// Beat unit (4 is a quarter note).
    pub denominator: i32,
    /// Start in quarter notes.
    pub position: f64,
}

/// Why a tempo map and bar signature list cannot go to a plug-in (see [`validate_timeline`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AraTimelineError {
    /// A non-empty tempo map needs at least two entries (a tempo is the slope between two).
    TooFewTempoEntries,
    /// Tempo entries must increase strictly in both time and quarter position.
    TempoNotIncreasing,
    /// A time or position is NaN or infinite.
    NotFinite,
    /// Bar signatures need a tempo map.
    BarsWithoutTempo,
    /// A numerator is zero or negative.
    BadNumerator,
    /// A denominator is not a positive power of two.
    BadDenominator,
    /// Bar signatures must increase strictly in position.
    BarsNotIncreasing,
    /// More entries than [`MAX_CONTENT_EVENTS`].
    TooMany,
}

impl AraTimelineError {
    /// A short sentence.
    #[must_use]
    pub fn what(self) -> &'static str {
        match self {
            Self::TooFewTempoEntries => "a tempo map needs at least two entries",
            Self::TempoNotIncreasing => {
                "tempo entries must increase in both time and quarter position"
            }
            Self::NotFinite => "a timeline value is not finite",
            Self::BarsWithoutTempo => "bar signatures need a tempo map",
            Self::BadNumerator => "a bar signature numerator must be positive",
            Self::BadDenominator => "a bar signature denominator must be a power of two",
            Self::BarsNotIncreasing => "bar signatures must increase in position",
            Self::TooMany => "too many timeline entries",
        }
    }
}

impl std::fmt::Display for AraTimelineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.what())
    }
}

impl std::error::Error for AraTimelineError {}

/// Checks a timeline before it goes to a plug-in: tempo entries strictly increasing in time and
/// quarter (at least two when there are any), bar signatures with a positive numerator, a
/// power-of-two denominator and strictly increasing positions (and a tempo map to relate to).
///
/// # Errors
/// The first rule that fails.
pub fn validate_timeline(
    tempo: &[AraTempoEntry],
    bars: &[AraBarSignature],
) -> Result<(), AraTimelineError> {
    if tempo.len() > MAX_CONTENT_EVENTS || bars.len() > MAX_CONTENT_EVENTS {
        return Err(AraTimelineError::TooMany);
    }
    if !tempo.is_empty() && tempo.len() < 2 {
        return Err(AraTimelineError::TooFewTempoEntries);
    }
    if tempo
        .iter()
        .any(|t| !t.time_position.is_finite() || !t.quarter_position.is_finite())
        || bars.iter().any(|b| !b.position.is_finite())
    {
        return Err(AraTimelineError::NotFinite);
    }
    if tempo.windows(2).any(|w| {
        w[1].time_position <= w[0].time_position || w[1].quarter_position <= w[0].quarter_position
    }) {
        return Err(AraTimelineError::TempoNotIncreasing);
    }
    if !bars.is_empty() && tempo.is_empty() {
        return Err(AraTimelineError::BarsWithoutTempo);
    }
    if bars.iter().any(|b| b.numerator <= 0) {
        return Err(AraTimelineError::BadNumerator);
    }
    if bars
        .iter()
        .any(|b| b.denominator <= 0 || b.denominator & (b.denominator - 1) != 0)
    {
        return Err(AraTimelineError::BadDenominator);
    }
    if bars.windows(2).any(|w| w[1].position <= w[0].position) {
        return Err(AraTimelineError::BarsNotIncreasing);
    }
    Ok(())
}

/// The periodic 12-tone tuning (`ARAContentTuning`, ARA 2.0). The SDK defines one overall
/// tuning, so a read holds one of these.
#[derive(Clone, Debug, PartialEq)]
pub struct AraTuning {
    /// Concert pitch A in hertz (the SDK default is 440).
    pub concert_pitch: f32,
    /// Root key of [`Self::cents`] as a circle-of-fifths index: 0 is C, 1 is G, -1 is F, ...
    pub root: i32,
    /// Offset of each pitch class from equal temperament, in cents; entry 0 is the root, then
    /// chromatically up. All zero is equal temperament.
    pub cents: [f32; 12],
    /// The plug-in's name for it, if it gave one.
    pub name: Option<String>,
}

impl AraTuning {
    /// Whether every pitch class is in equal temperament (the concert pitch may still differ).
    #[must_use]
    pub fn is_equal_temperament(&self) -> bool {
        // +0.0 or -0.0, without a float comparison.
        self.cents.iter().all(|c| c.to_bits() & 0x7fff_ffff == 0)
    }
}

/// One key signature change (`ARAContentKeySignature`).
#[derive(Clone, Debug, PartialEq)]
pub struct AraKeySignature {
    /// Root key as a circle-of-fifths index: 0 is C, 1 is G, -1 is F, 2 is D, ...
    pub root: i32,
    /// Scale: entry `i` is non-zero (the SDK writes `0xFF`) when the pitch class `i` semitones
    /// above the root is in the scale, `0` when it is not. Major is
    /// `FF 00 FF 00 FF FF 00 FF 00 FF 00 FF`.
    pub intervals: [u8; 12],
    /// The plug-in's own name for it (flat and sharp are U+266D and U+266F), if it gave one.
    pub name: Option<String>,
    /// Start in quarter notes.
    pub position: f64,
}

impl AraKeySignature {
    /// [`Self::intervals`] as a bit set: bit `i` is set when interval `i` is used.
    #[must_use]
    pub fn interval_mask(&self) -> u16 {
        interval_mask(&self.intervals)
    }
}

/// One sheet chord (`ARAContentChord`).
#[derive(Clone, Debug, PartialEq)]
pub struct AraChord {
    /// Root as a circle-of-fifths index (0 is C, 1 is G, -1 is F). C/E has root 0.
    pub root: i32,
    /// Bass note as a circle-of-fifths index; usually the root (C/E has bass 4).
    pub bass: i32,
    /// Chord intervals: entry `i` is non-zero when the pitch class `i` semitones above the root
    /// is part of the chord; the value is the plug-in's markup (`FF`, or the chord degree such
    /// as 1, 3, 5, 7, 9, 0D). All zero is an "undefined chord" (a gap in the progression).
    pub intervals: [u8; 12],
    /// The plug-in's name for it (U+266D flat, U+266F sharp, U+2206 major 7, `-` minor,
    /// U+00F8 half-diminished, U+00B0 diminished, `+` augmented), if it gave one.
    pub name: Option<String>,
    /// Start in quarter notes.
    pub position: f64,
}

impl AraChord {
    /// [`Self::intervals`] as a bit set: bit `i` is set when interval `i` is used.
    #[must_use]
    pub fn interval_mask(&self) -> u16 {
        interval_mask(&self.intervals)
    }

    /// Whether every interval is unused (a gap marker, not a chord).
    #[must_use]
    pub fn is_undefined(&self) -> bool {
        self.interval_mask() == 0
    }
}

fn interval_mask(intervals: &[u8; 12]) -> u16 {
    intervals
        .iter()
        .enumerate()
        .fold(0, |m, (i, &v)| if v == 0 { m } else { m | (1 << i) })
}

/// The events of one content reader, by type.
#[derive(Clone, Debug, PartialEq)]
pub enum AraContent {
    /// [`AraContentType::Notes`].
    Notes(Vec<AraNote>),
    /// [`AraContentType::TempoEntries`] (sorted by time).
    TempoEntries(Vec<AraTempoEntry>),
    /// [`AraContentType::BarSignatures`].
    BarSignatures(Vec<AraBarSignature>),
    /// [`AraContentType::StaticTuning`] (one entry from a plug-in that follows the SDK).
    Tuning(Vec<AraTuning>),
    /// [`AraContentType::KeySignatures`].
    KeySignatures(Vec<AraKeySignature>),
    /// [`AraContentType::SheetChords`].
    Chords(Vec<AraChord>),
}

impl AraContent {
    /// The content type of these events.
    #[must_use]
    pub fn content_type(&self) -> AraContentType {
        match self {
            Self::Notes(_) => AraContentType::Notes,
            Self::TempoEntries(_) => AraContentType::TempoEntries,
            Self::BarSignatures(_) => AraContentType::BarSignatures,
            Self::Tuning(_) => AraContentType::StaticTuning,
            Self::KeySignatures(_) => AraContentType::KeySignatures,
            Self::Chords(_) => AraContentType::SheetChords,
        }
    }

    /// Event count.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Notes(v) => v.len(),
            Self::TempoEntries(v) => v.len(),
            Self::BarSignatures(v) => v.len(),
            Self::Tuning(v) => v.len(),
            Self::KeySignatures(v) => v.len(),
            Self::Chords(v) => v.len(),
        }
    }

    /// Whether there are no events.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// An empty list of `content_type`.
    #[must_use]
    pub fn empty(content_type: AraContentType) -> Self {
        match content_type {
            AraContentType::Notes => Self::Notes(Vec::new()),
            AraContentType::TempoEntries => Self::TempoEntries(Vec::new()),
            AraContentType::BarSignatures => Self::BarSignatures(Vec::new()),
            AraContentType::StaticTuning => Self::Tuning(Vec::new()),
            AraContentType::KeySignatures => Self::KeySignatures(Vec::new()),
            AraContentType::SheetChords => Self::Chords(Vec::new()),
        }
    }
}

/// A content read: the events and the grade the plug-in gave them.
#[derive(Clone, Debug, PartialEq)]
pub struct AraContentRead {
    /// Quality of the information.
    pub grade: AraContentGrade,
    /// The events (empty when the range holds none).
    pub content: AraContent,
}

// SDK records (packed to 1 byte on x86, natural on ARM) ----------------------------------------

macro_rules! sdk_record {
    ($(#[$m:meta])* struct $name:ident { $($f:ident: $t:ty,)* }) => {
        $(#[$m])*
        #[cfg_attr(any(target_arch = "x86", target_arch = "x86_64"), repr(C, packed))]
        #[cfg_attr(not(any(target_arch = "x86", target_arch = "x86_64")), repr(C))]
        #[derive(Clone, Copy)]
        struct $name { $($f: $t,)* }
    };
}

sdk_record! {
    /// `ARAContentTimeRange`.
    struct RawRange {
        start: f64,
        duration: f64,
    }
}

sdk_record! {
    /// `ARAContentNote`.
    struct RawNote {
        frequency: f32,
        pitch_number: i32,
        volume: f32,
        start_position: f64,
        attack_duration: f64,
        note_duration: f64,
        signal_duration: f64,
    }
}

sdk_record! {
    /// `ARAContentTempoEntry`.
    struct RawTempo {
        time_position: f64,
        quarter_position: f64,
    }
}

sdk_record! {
    /// `ARAContentBarSignature`.
    struct RawBar {
        numerator: i32,
        denominator: i32,
        position: f64,
    }
}

sdk_record! {
    /// `ARAContentTuning`.
    struct RawTuning {
        concert_pitch_frequency: f32,
        root: i32,
        tunings: [f32; 12],
        name: *const c_char,
    }
}

sdk_record! {
    /// `ARAContentKeySignature`.
    struct RawKey {
        root: i32,
        intervals: [u8; 12],
        name: *const c_char,
        position: f64,
    }
}

sdk_record! {
    /// `ARAContentChord`.
    struct RawChord {
        root: i32,
        bass: i32,
        intervals: [u8; 12],
        name: *const c_char,
        position: f64,
    }
}

/// `kARAInvalidPitchNumber`.
const INVALID_PITCH: i32 = i32::MIN;

/// Indexes into `ControllerInterface::model_graph`: the content reader calls start after the
/// 18 calls up to `destroyPlaybackRegion` (SDK order).
mod at {
    pub const SOURCE_AVAILABLE: usize = 18;
    pub const SOURCE_GRADE: usize = 21;
    pub const SOURCE_READER: usize = 22;
    pub const MODIFICATION_AVAILABLE: usize = 23;
    pub const MODIFICATION_GRADE: usize = 24;
    pub const MODIFICATION_READER: usize = 25;
    pub const REGION_AVAILABLE: usize = 26;
    pub const REGION_GRADE: usize = 27;
    pub const REGION_READER: usize = 28;
    pub const EVENT_COUNT: usize = 29;
    pub const EVENT_DATA: usize = 30;
    pub const DESTROY_READER: usize = 31;
}

type AvailableFn = unsafe extern "C" fn(Ref, Ref, i32) -> i32;
type GradeFn = unsafe extern "C" fn(Ref, Ref, i32) -> i32;
type CreateReaderFn = unsafe extern "C" fn(Ref, Ref, i32, *const RawRange) -> Ref;
type CountFn = unsafe extern "C" fn(Ref, Ref) -> i32;
type DataFn = unsafe extern "C" fn(Ref, Ref, i32) -> *const c_void;
type DestroyFn = unsafe extern "C" fn(Ref, Ref);

/// The calls of one read.
#[derive(Clone, Copy)]
struct ReaderCalls {
    create: CreateReaderFn,
    count: CountFn,
    data: DataFn,
    destroy: DestroyFn,
}

/// Copies a plug-in string.
///
/// # Safety
/// `p` must be null or a NUL-terminated string alive for the call.
unsafe fn copy_name(p: *const c_char) -> Option<String> {
    if p.is_null() {
        None
    } else {
        // SAFETY: per the contract.
        Some(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
    }
}

/// Appends a copy of the event record at `p` to `out`.
///
/// # Safety
/// `p` must point at the plug-in's complete record of the type `out` holds, alive for the call.
unsafe fn push_event(out: &mut AraContent, p: *const c_void) {
    // SAFETY: per the contract; records may be packed, so each is read unaligned, and the name
    // pointers of keys and chords are only followed while the plug-in still owns them.
    unsafe {
        match out {
            AraContent::Notes(v) => {
                let r = p.cast::<RawNote>().read_unaligned();
                let (frequency, pitch) = (r.frequency, r.pitch_number);
                v.push(AraNote {
                    frequency: (frequency != 0.0).then_some(frequency),
                    pitch_number: (pitch != INVALID_PITCH).then_some(pitch),
                    volume: r.volume,
                    start_position: r.start_position,
                    attack_duration: r.attack_duration,
                    note_duration: r.note_duration,
                    signal_duration: r.signal_duration,
                });
            }
            AraContent::TempoEntries(v) => {
                let r = p.cast::<RawTempo>().read_unaligned();
                v.push(AraTempoEntry {
                    time_position: r.time_position,
                    quarter_position: r.quarter_position,
                });
            }
            AraContent::BarSignatures(v) => {
                let r = p.cast::<RawBar>().read_unaligned();
                v.push(AraBarSignature {
                    numerator: r.numerator,
                    denominator: r.denominator,
                    position: r.position,
                });
            }
            AraContent::Tuning(v) => {
                let r = p.cast::<RawTuning>().read_unaligned();
                let name = r.name;
                v.push(AraTuning {
                    concert_pitch: r.concert_pitch_frequency,
                    root: r.root,
                    cents: r.tunings,
                    name: copy_name(name),
                });
            }
            AraContent::KeySignatures(v) => {
                let r = p.cast::<RawKey>().read_unaligned();
                let name = r.name;
                v.push(AraKeySignature {
                    root: r.root,
                    intervals: r.intervals,
                    name: copy_name(name),
                    position: r.position,
                });
            }
            AraContent::Chords(v) => {
                let r = p.cast::<RawChord>().read_unaligned();
                let name = r.name;
                v.push(AraChord {
                    root: r.root,
                    bass: r.bass,
                    intervals: r.intervals,
                    name: copy_name(name),
                    position: r.position,
                });
            }
        }
    }
}

/// One whole read: create, count, copy every event, destroy.
///
/// # Safety
/// `controller` and `target` must be a live plug-in controller and one of its objects of the
/// kind `calls.create` takes; `range` must be null or valid.
unsafe fn read_events(
    controller: Ref,
    calls: ReaderCalls,
    target: Ref,
    content_type: AraContentType,
    range: *const RawRange,
) -> Result<AraContent, AraDocumentError> {
    // SAFETY: per the contract; the reader is used only between its creation and destruction.
    unsafe {
        let reader = (calls.create)(controller, target, content_type.raw(), range);
        if reader.is_null() {
            return Err(AraDocumentError::Failed("createContentReader"));
        }
        let count = (calls.count)(controller, reader);
        let result = (|| {
            let count = usize::try_from(count).map_err(|_| {
                AraDocumentError::BadValue("content reader event count is negative")
            })?;
            if count > MAX_CONTENT_EVENTS {
                return Err(AraDocumentError::BadValue(
                    "content reader event count is implausibly large",
                ));
            }
            let mut out = AraContent::empty(content_type);
            for i in 0..count {
                // `count` is at most `MAX_CONTENT_EVENTS`, so the index fits.
                let p = (calls.data)(controller, reader, i32::try_from(i).unwrap_or(i32::MAX));
                if p.is_null() {
                    return Err(AraDocumentError::Failed("getContentReaderDataForEvent"));
                }
                push_event(&mut out, p);
            }
            Ok(out)
        })();
        (calls.destroy)(controller, reader);
        result
    }
}

impl AraDocument {
    fn content_target(&self, target: AraContentTarget) -> Result<Ref, AraDocumentError> {
        let r = self.live_ref(target.id(), target.kind())?;
        if self.is_deactivated(target.id()) == Some(true) {
            return Err(AraDocumentError::BadValue(
                "the object is deactivated for the undo history",
            ));
        }
        Ok(r)
    }

    /// Whether the plug-in has `content_type` for `target` (`is…ContentAvailable`).
    pub fn content_available(
        &mut self,
        target: AraContentTarget,
        content_type: AraContentType,
    ) -> Result<bool, AraDocumentError> {
        let plugin = self.content_target(target)?;
        let f = self.model_fn(target.slots().0, "isContentAvailable")?;
        let c = self.controller;
        // SAFETY: a non-null slot of the checked interface; `plugin` is a live plug-in object.
        let yes = self.call(|| unsafe {
            std::mem::transmute::<*const c_void, AvailableFn>(f)(c, plugin, content_type.raw())
        })?;
        Ok(yes != 0)
    }

    /// The quality of the plug-in's `content_type` information for `target` (`get…ContentGrade`).
    pub fn content_grade(
        &mut self,
        target: AraContentTarget,
        content_type: AraContentType,
    ) -> Result<AraContentGrade, AraDocumentError> {
        let plugin = self.content_target(target)?;
        let f = self.model_fn(target.slots().1, "getContentGrade")?;
        let c = self.controller;
        // SAFETY: a non-null slot of the checked interface; `plugin` is a live plug-in object.
        let raw = self.call(|| unsafe {
            std::mem::transmute::<*const c_void, GradeFn>(f)(c, plugin, content_type.raw())
        })?;
        AraContentGrade::from_raw(raw)
            .ok_or(AraDocumentError::BadValue("content grade is out of range"))
    }

    /// Reads `content_type` of `target`, in the SDK's order: availability, grade, reader,
    /// events, destroy. Fails with [`AraDocumentError::ContentUnavailable`] when the plug-in has
    /// no such content. Allowed inside and outside an editing cycle. `range` is a hint (see
    /// [`AraContentRange`]); events outside it may come back.
    pub fn read_content(
        &mut self,
        target: AraContentTarget,
        content_type: AraContentType,
        range: Option<AraContentRange>,
    ) -> Result<AraContentRead, AraDocumentError> {
        if let Some(r) = range
            && !(r.start.is_finite() && r.duration.is_finite() && r.duration >= 0.0)
        {
            return Err(AraDocumentError::BadValue(
                "content time range is not finite or has a negative duration",
            ));
        }
        let plugin = self.content_target(target)?;
        let create = self.model_fn(target.slots().2, "createContentReader")?;
        let count = self.model_fn(at::EVENT_COUNT, "getContentReaderEventCount")?;
        let data = self.model_fn(at::EVENT_DATA, "getContentReaderDataForEvent")?;
        let destroy = self.model_fn(at::DESTROY_READER, "destroyContentReader")?;
        // SAFETY: each slot was checked non-null and sits at the position of the SDK call whose
        // type it is read as.
        let calls = unsafe {
            ReaderCalls {
                create: std::mem::transmute::<*const c_void, CreateReaderFn>(create),
                count: std::mem::transmute::<*const c_void, CountFn>(count),
                data: std::mem::transmute::<*const c_void, DataFn>(data),
                destroy: std::mem::transmute::<*const c_void, DestroyFn>(destroy),
            }
        };
        if !self.content_available(target, content_type)? {
            return Err(AraDocumentError::ContentUnavailable(content_type));
        }
        let grade = self.content_grade(target, content_type)?;
        let raw_range = range.map(|r| RawRange {
            start: r.start,
            duration: r.duration,
        });
        let c = self.controller;
        // SAFETY: a live controller and object; the range record outlives the call and the
        // calls were checked above.
        let content = self.call(|| unsafe {
            read_events(
                c,
                calls,
                plugin,
                content_type,
                raw_range
                    .as_ref()
                    .map_or(std::ptr::null(), std::ptr::from_ref),
            )
        })??;
        Ok(AraContentRead { grade, content })
    }
}
