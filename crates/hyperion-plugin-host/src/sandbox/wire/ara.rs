//! ARA document messages of the sandbox protocol (since protocol 23; content readers and archive
//! messages since protocol 24).
//!
//! The ARA document controller must live in the process of the plug-in it controls, so for a
//! sandboxed instance the document lives in the sandbox process and the application drives it
//! with these messages. Objects cross as the document's own [`AraObjectId`] numbers; no plug-in
//! pointer ever crosses. Errors keep the kinds of [`AraDocumentError`].
//!
//! One sandbox process serves one instance, so there is one document and at most one binding:
//! `AraCreateDocument` makes the document, `AraOpen` opens the instance bound to it (the SDK
//! binds right after the plug-in object is created, before it is set up for processing), and
//! the remaining messages name no binding.
//!
//! Audio sources cannot be read back from the application while the plug-in reads them (the
//! control pipe carries one request at a time and has no channel from the sandbox to the
//! application), so a small source's samples cross whole with its creation
//! ([`AraSamples::Silence`], [`AraSamples::Interleaved`]); a large one is streamed on request
//! from the application over the sample bridge ([`AraSamples::Streamed`],
//! [`super::bridge`]).

use super::{PluginFormatKind, Reader, WireError, Writer, format_code, format_from};
use crate::ara::{
    AraAnalysisProgress, AraAnalysisState, AraArchiveBytes, AraAudioModification,
    AraAudioSourceInfo, AraBarSignature, AraChord, AraColor, AraContent, AraContentChange,
    AraContentGrade, AraContentRange, AraContentRead, AraContentTarget, AraContentType,
    AraContentUpdateFlags, AraDocumentError, AraIdMap, AraKeySignature, AraMusicalContext, AraNote,
    AraObjectId, AraPlaybackRegion, AraRegionSequence, AraRenderer, AraRestoreFilter,
    AraStoreFilter, AraTempoEntry, AraTuning,
};
use std::path::PathBuf;

/// The error kinds of [`AraDocumentError`] with owned texts, plus the failures that are not
/// the document's: a sandbox that is gone or refuses ([`Self::Plugin`]), a message that needs a
/// document that was not made ([`Self::NoDocument`]) and a module without an ARA factory
/// ([`Self::NoFactory`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AraWireError {
    /// [`AraDocumentError::Factory`] (the factory error's text).
    Factory(String),
    /// [`AraDocumentError::Generation`].
    Generation,
    /// [`AraDocumentError::MissingEntry`].
    MissingEntry(String),
    /// [`AraDocumentError::BadController`].
    BadController(String),
    /// [`AraDocumentError::Crashed`].
    Crashed(String),
    /// [`AraDocumentError::Failed`].
    Failed(String),
    /// [`AraDocumentError::NotEditing`].
    NotEditing,
    /// [`AraDocumentError::UnknownObject`].
    UnknownObject(usize),
    /// [`AraDocumentError::InUse`].
    InUse(usize),
    /// [`AraDocumentError::BadValue`].
    BadValue(String),
    /// The sandbox has no document (`AraCreateDocument` did not run, or it was destroyed).
    NoDocument,
    /// The module has no ARA factory for this plug-in.
    NoFactory,
    /// The call itself failed (sandbox crashed, call timed out, plug-in could not be opened).
    Plugin(String),
    /// [`AraDocumentError::ForeignArchive`]: the archive id.
    ForeignArchive(String),
    /// [`AraDocumentError::ForeignFactory`]: the archive's factory id.
    ForeignFactory(String),
    /// [`AraDocumentError::ArchiveVersion`]: the envelope version.
    ArchiveVersion(i32),
    /// [`AraDocumentError::ContentUnavailable`]: the content type.
    ContentUnavailable(AraContentType),
}

impl AraWireError {
    /// Whether this is [`AraDocumentError::BadValue`].
    #[must_use]
    pub fn is_bad_value(&self) -> bool {
        matches!(self, Self::BadValue(_))
    }
}

impl From<&AraDocumentError> for AraWireError {
    fn from(e: &AraDocumentError) -> Self {
        match e {
            AraDocumentError::Factory(f) => Self::Factory(f.to_string()),
            AraDocumentError::Generation => Self::Generation,
            AraDocumentError::MissingEntry(w) => Self::MissingEntry((*w).to_owned()),
            AraDocumentError::BadController(w) => Self::BadController(w.clone()),
            AraDocumentError::Crashed(w) => Self::Crashed(w.clone()),
            AraDocumentError::Failed(w) => Self::Failed((*w).to_owned()),
            AraDocumentError::NotEditing => Self::NotEditing,
            AraDocumentError::UnknownObject(id) => Self::UnknownObject(id.0),
            AraDocumentError::InUse(id) => Self::InUse(id.0),
            AraDocumentError::BadValue(w) => Self::BadValue((*w).to_owned()),
            AraDocumentError::ForeignArchive(id) => Self::ForeignArchive(id.clone()),
            AraDocumentError::ForeignFactory(id) => Self::ForeignFactory(id.clone()),
            AraDocumentError::ArchiveVersion(v) => Self::ArchiveVersion(*v),
            AraDocumentError::ContentUnavailable(t) => Self::ContentUnavailable(*t),
        }
    }
}

impl std::fmt::Display for AraWireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Factory(e) => write!(f, "ARA factory: {e}"),
            Self::Generation => write!(f, "the ARA factory does not support ARA 2.0"),
            Self::MissingEntry(what) => write!(f, "the ARA factory has no {what}"),
            Self::BadController(why) => write!(f, "broken ARA document controller: {why}"),
            Self::Crashed(why) => write!(f, "ARA plug-in crashed: {why}"),
            Self::Failed(what) => write!(f, "ARA {what} failed"),
            Self::NotEditing => write!(f, "ARA model edit outside an editing cycle"),
            Self::UnknownObject(id) => write!(f, "no ARA model object {id}"),
            Self::InUse(id) => write!(f, "ARA model object {id} is still in use"),
            Self::BadValue(what) => write!(f, "ARA: {what}"),
            Self::NoDocument => write!(f, "the sandbox has no ARA document"),
            Self::NoFactory => write!(f, "the plug-in has no ARA factory"),
            Self::Plugin(why) => write!(f, "sandbox: {why}"),
            Self::ForeignArchive(id) => {
                write!(f, "ARA archive id {id:?} is not one of the plug-in's")
            }
            Self::ForeignFactory(id) => {
                write!(f, "ARA archive of factory {id:?}, not this plug-in's")
            }
            Self::ArchiveVersion(v) => write!(f, "unknown ARA archive envelope version {v}"),
            Self::ContentUnavailable(t) => write!(f, "ARA content {t:?} is not available"),
        }
    }
}

impl std::error::Error for AraWireError {}

/// The samples of an audio source created in the sandbox.
#[derive(Debug, Clone, PartialEq)]
pub enum AraSamples {
    /// Silence on every channel, for any position from 0.
    Silence {
        /// Channel count.
        channels: u16,
    },
    /// Interleaved samples (`frames * channels` values).
    Interleaved {
        /// Channel count.
        channels: u16,
        /// The samples.
        data: Vec<f32>,
    },
    /// Samples the application serves on request ([`super::bridge`]): every read of the
    /// source goes to the provider registered under `stream`.
    Streamed {
        /// Channel count.
        channels: u16,
        /// The stream id the application registered its provider under.
        stream: u32,
    },
}

/// What a document message asks of the sandbox.
#[derive(Debug, Clone, PartialEq)]
pub enum AraRequest {
    /// Makes the document on the ARA factory of the module (and class) the instance will open.
    CreateDocument {
        /// Format of the module.
        format: PluginFormatKind,
        /// Module path.
        path: PathBuf,
        /// Class id (the CLAP plug-in id picks the factory).
        id: String,
        /// Document name.
        name: String,
    },
    /// `AraDocument::begin_editing`.
    BeginEditing,
    /// `AraDocument::end_editing`.
    EndEditing,
    /// `AraDocument::notify_model_updates`.
    NotifyModelUpdates,
    /// `AraDocument::create_musical_context`.
    CreateMusicalContext(AraMusicalContext),
    /// `AraDocument::create_region_sequence`.
    CreateRegionSequence(AraRegionSequence),
    /// `AraDocument::create_audio_source` with a reader made from `samples`.
    CreateAudioSource {
        /// The source's properties.
        info: AraAudioSourceInfo,
        /// Its samples.
        samples: AraSamples,
    },
    /// `AraDocument::enable_audio_source_samples_access`.
    EnableSamplesAccess {
        /// The audio source.
        source: usize,
        /// On or off.
        enable: bool,
    },
    /// `AraDocument::create_audio_modification`.
    CreateAudioModification {
        /// The audio source.
        source: usize,
        /// The modification's properties.
        modification: AraAudioModification,
    },
    /// `AraDocument::create_playback_region`.
    CreatePlaybackRegion {
        /// The audio modification.
        modification: usize,
        /// The region's properties.
        region: AraPlaybackRegion,
    },
    /// `AraDocument::destroy_object`.
    DestroyObject(usize),
    /// `AraDocument::add_to_renderer` on the instance's binding.
    AddToRenderer(AraRenderer, usize),
    /// `AraDocument::remove_from_renderer`.
    RemoveFromRenderer(AraRenderer, usize),
    /// `AraDocument::binding_renders`; replies [`AraReply::Flag`].
    BindingRenders,
    /// `AraDocument::notify_selection`.
    NotifySelection {
        /// Selected playback regions.
        regions: Vec<usize>,
        /// Selected region sequences.
        sequences: Vec<usize>,
        /// Selected time range (start, duration) in seconds.
        time_range: Option<(f64, f64)>,
    },
    /// `AraDocument::notify_hidden_sequences`.
    NotifyHiddenSequences(Vec<usize>),
    /// `AraDocument::unbind`; replies [`AraReply::Flag`] (`true`: the plug-in object is gone).
    Unbind,
    /// `AraDocument::store` (no filter) or `AraDocument::store_archive_partial`; replies
    /// [`AraReply::Archive`] with the plug-in's archive id and bytes.
    Store {
        /// The objects to store; `None` stores the whole document.
        filter: Option<AraStoreFilter>,
    },
    /// `AraDocument::restore_archive` / `AraDocument::restore_archive_partial`.
    Restore {
        /// The archive (envelope version, archive id and bytes).
        archive: AraArchiveBytes,
        /// The objects to restore; `None` restores everything.
        filter: Option<AraRestoreFilter>,
    },
    /// Drops the document (after taking everything back from the renderers).
    DestroyDocument,
    /// `AraDocument::content_available`; replies [`AraReply::Flag`].
    ContentAvailable {
        /// What to ask about.
        target: AraContentTarget,
        /// The content type.
        content_type: AraContentType,
    },
    /// `AraDocument::content_grade`; replies [`AraReply::Grade`].
    ContentGrade {
        /// What to ask about.
        target: AraContentTarget,
        /// The content type.
        content_type: AraContentType,
    },
    /// `AraDocument::read_content`; replies [`AraReply::Content`].
    ReadContent {
        /// What to read.
        target: AraContentTarget,
        /// The content type.
        content_type: AraContentType,
        /// Time range hint.
        range: Option<AraContentRange>,
    },
    /// Opens the sample bridge: the sandbox's ends of the two pipes (handle values in the
    /// sandbox, duplicated by the application) and the read timeout. Sent once, before the
    /// first [`AraSamples::Streamed`] source.
    AttachSampleBridge {
        /// The sandbox's write end (requests to the application).
        requests: u64,
        /// The sandbox's read end (answers from the application).
        replies: u64,
        /// Timeout of one bridge read in milliseconds.
        timeout_ms: u32,
    },
    /// Changes the bridge read timeout (milliseconds).
    SetSampleTimeout(u32),
    /// `AraDocument::rename`.
    Rename(String),
    /// `AraDocument::take_content_changes`: drains the changes the plug-in announced since the
    /// last drain; replies [`AraReply::ContentChanges`].
    TakeContentChanges,
    /// `AraDocument::take_analysis_progress`; replies [`AraReply::AnalysisProgress`].
    TakeAnalysisProgress,
    /// `AraDocument::update_playback_region` (a clip moved or trimmed).
    UpdatePlaybackRegion {
        /// The playback region.
        id: usize,
        /// Its new properties.
        region: AraPlaybackRegion,
    },
    /// `AraDocument::update_region_sequence`.
    UpdateRegionSequence {
        /// The region sequence.
        id: usize,
        /// Its new properties.
        sequence: AraRegionSequence,
    },
    /// `AraDocument::set_musical_context_timeline`: the tempo map and bar signatures the host
    /// offers for a musical context, then `updateMusicalContextContent`.
    SetTimeline {
        /// The musical context.
        context: usize,
        /// Tempo entries.
        tempo: Vec<AraTempoEntry>,
        /// Bar signatures.
        bars: Vec<AraBarSignature>,
    },
    /// `AraDocument::clone_audio_modification`; replies [`AraReply::Object`].
    CloneAudioModification {
        /// The modification to copy.
        from: usize,
        /// The new modification's properties.
        modification: AraAudioModification,
    },
    /// `AraDocument::deactivate_for_undo`.
    DeactivateForUndo {
        /// The audio source or modification.
        id: usize,
        /// Deactivate (`true`) or reactivate.
        deactivate: bool,
    },
    /// `AraDocument::request_audio_source_analysis`.
    RequestAnalysis {
        /// The audio source.
        source: usize,
        /// The content types to analyse.
        types: Vec<AraContentType>,
    },
    /// `AraDocument::audio_source_analysis_incomplete`; replies [`AraReply::Flag`].
    AnalysisIncomplete {
        /// The audio source.
        source: usize,
        /// The content type.
        content_type: AraContentType,
    },
}

/// What a successful document message answers.
#[derive(Debug, Clone, PartialEq)]
pub enum AraReply {
    /// Done.
    Done,
    /// The id of the object made.
    Object(usize),
    /// A yes or no.
    Flag(bool),
    /// An archive (factory id, archive id and bytes).
    Archive(String, String, Vec<u8>),
    /// A content grade.
    Grade(AraContentGrade),
    /// Content events with their grade.
    Content(AraContentRead),
    /// Content changes, oldest first.
    ContentChanges(Vec<AraContentChange>),
    /// Analysis progress notices, oldest first.
    AnalysisProgress(Vec<AraAnalysisProgress>),
}

fn put_range(w: &mut Writer, range: Option<AraContentRange>) {
    match range {
        Some(range) => {
            w.u8(1).f64(range.start).f64(range.duration);
        }
        None => {
            w.u8(0);
        }
    }
}

fn put_change(w: &mut Writer, c: &AraContentChange) {
    put_target(w, c.target);
    put_range(w, c.range);
    w.u32(word_of(c.flags.raw()));
}

fn get_change(r: &mut Reader<'_>) -> Result<AraContentChange, WireError> {
    let target = get_target(r)?;
    let range = match r.u8()? {
        0 => None,
        1 => Some(AraContentRange {
            start: r.f64()?,
            duration: r.f64()?,
        }),
        _ => return Err(WireError),
    };
    Ok(AraContentChange {
        target,
        range,
        flags: AraContentUpdateFlags::from_raw(i32_of(r.u32()?)),
    })
}

fn put_color(w: &mut Writer, color: Option<AraColor>) {
    match color {
        Some(c) => {
            w.u8(1)
                .u32(c.r.to_bits())
                .u32(c.g.to_bits())
                .u32(c.b.to_bits());
        }
        None => {
            w.u8(0);
        }
    }
}

fn get_color(r: &mut Reader<'_>) -> Result<Option<AraColor>, WireError> {
    Ok(match r.u8()? {
        0 => None,
        1 => Some(AraColor {
            r: f32::from_bits(r.u32()?),
            g: f32::from_bits(r.u32()?),
            b: f32::from_bits(r.u32()?),
        }),
        _ => return Err(WireError),
    })
}

fn put_opt_str(w: &mut Writer, text: Option<&str>) {
    match text {
        Some(t) => {
            w.u8(1).str(t);
        }
        None => {
            w.u8(0);
        }
    }
}

fn get_opt_str(r: &mut Reader<'_>) -> Result<Option<String>, WireError> {
    Ok(match r.u8()? {
        0 => None,
        1 => Some(r.str()?),
        _ => return Err(WireError),
    })
}

fn put_maps(w: &mut Writer, maps: &[AraIdMap]) {
    w.len(maps.len());
    for m in maps {
        w.str(&m.archive_id).str(&m.current_id);
    }
}

fn get_maps(r: &mut Reader<'_>) -> Result<Vec<AraIdMap>, WireError> {
    let n = r.len()?;
    // Bounded by the frame: every entry takes bytes that `take` checks.
    let mut maps = Vec::with_capacity(n.min(1 << 16));
    for _ in 0..n {
        maps.push(AraIdMap {
            archive_id: r.str()?,
            current_id: r.str()?,
        });
    }
    Ok(maps)
}

fn put_ids(w: &mut Writer, ids: &[usize]) {
    w.len(ids.len());
    for id in ids {
        w.u64(*id as u64);
    }
}

fn get_ids(r: &mut Reader<'_>) -> Result<Vec<usize>, WireError> {
    let n = r.len()?;
    let mut ids = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        ids.push(usize::try_from(r.u64()?).map_err(|_| WireError)?);
    }
    Ok(ids)
}

fn get_id(r: &mut Reader<'_>) -> Result<usize, WireError> {
    usize::try_from(r.u64()?).map_err(|_| WireError)
}

fn put_target(w: &mut Writer, target: AraContentTarget) {
    let (code, id) = match target {
        AraContentTarget::AudioSource(id) => (0, id),
        AraContentTarget::AudioModification(id) => (1, id),
        AraContentTarget::PlaybackRegion(id) => (2, id),
    };
    w.u8(code).u64(id.0 as u64);
}

fn get_target(r: &mut Reader<'_>) -> Result<AraContentTarget, WireError> {
    let code = r.u8()?;
    let id = AraObjectId(get_id(r)?);
    Ok(match code {
        0 => AraContentTarget::AudioSource(id),
        1 => AraContentTarget::AudioModification(id),
        2 => AraContentTarget::PlaybackRegion(id),
        _ => return Err(WireError),
    })
}

fn get_content_type(r: &mut Reader<'_>) -> Result<AraContentType, WireError> {
    AraContentType::from_raw(i32_of(r.u32()?)).ok_or(WireError)
}

fn put_f32(w: &mut Writer, v: f32) {
    w.u32(v.to_bits());
}

fn get_f32(r: &mut Reader<'_>) -> Result<f32, WireError> {
    Ok(f32::from_bits(r.u32()?))
}

fn put_intervals(w: &mut Writer, intervals: &[u8; 12]) {
    for v in intervals {
        w.u8(*v);
    }
}

fn get_intervals(r: &mut Reader<'_>) -> Result<[u8; 12], WireError> {
    let mut out = [0; 12];
    for v in &mut out {
        *v = r.u8()?;
    }
    Ok(out)
}

fn put_content(w: &mut Writer, read: &AraContentRead) {
    w.u32(word_of(read.grade.raw()))
        .u32(word_of(read.content.content_type().raw()))
        .len(read.content.len());
    match &read.content {
        AraContent::Notes(v) => {
            for n in v {
                match n.frequency {
                    Some(f) => {
                        w.u8(1);
                        put_f32(w, f);
                    }
                    None => {
                        w.u8(0);
                    }
                }
                match n.pitch_number {
                    Some(p) => {
                        w.u8(1).u32(word_of(p));
                    }
                    None => {
                        w.u8(0);
                    }
                }
                put_f32(w, n.volume);
                w.f64(n.start_position)
                    .f64(n.attack_duration)
                    .f64(n.note_duration)
                    .f64(n.signal_duration);
            }
        }
        AraContent::TempoEntries(v) => {
            for t in v {
                w.f64(t.time_position).f64(t.quarter_position);
            }
        }
        AraContent::BarSignatures(v) => {
            for b in v {
                w.u32(word_of(b.numerator))
                    .u32(word_of(b.denominator))
                    .f64(b.position);
            }
        }
        AraContent::Tuning(v) => {
            for t in v {
                put_f32(w, t.concert_pitch);
                w.u32(word_of(t.root));
                for &c in &t.cents {
                    put_f32(w, c);
                }
                put_opt_str(w, t.name.as_deref());
            }
        }
        AraContent::KeySignatures(v) => {
            for k in v {
                w.u32(word_of(k.root));
                put_intervals(w, &k.intervals);
                put_opt_str(w, k.name.as_deref());
                w.f64(k.position);
            }
        }
        AraContent::Chords(v) => {
            for c in v {
                w.u32(word_of(c.root)).u32(word_of(c.bass));
                put_intervals(w, &c.intervals);
                put_opt_str(w, c.name.as_deref());
                w.f64(c.position);
            }
        }
    }
}

fn get_content(r: &mut Reader<'_>) -> Result<AraContentRead, WireError> {
    let grade = AraContentGrade::from_raw(i32_of(r.u32()?)).ok_or(WireError)?;
    let content_type = get_content_type(r)?;
    let n = r.len()?;
    // Bounded by the frame, which every read below checks.
    let cap = n.min(1 << 16);
    let content = match content_type {
        AraContentType::Notes => {
            let mut v = Vec::with_capacity(cap);
            for _ in 0..n {
                let frequency = match r.u8()? {
                    0 => None,
                    1 => Some(get_f32(r)?),
                    _ => return Err(WireError),
                };
                let pitch_number = match r.u8()? {
                    0 => None,
                    1 => Some(i32_of(r.u32()?)),
                    _ => return Err(WireError),
                };
                v.push(AraNote {
                    frequency,
                    pitch_number,
                    volume: get_f32(r)?,
                    start_position: r.f64()?,
                    attack_duration: r.f64()?,
                    note_duration: r.f64()?,
                    signal_duration: r.f64()?,
                });
            }
            AraContent::Notes(v)
        }
        AraContentType::TempoEntries => {
            let mut v = Vec::with_capacity(cap);
            for _ in 0..n {
                v.push(AraTempoEntry {
                    time_position: r.f64()?,
                    quarter_position: r.f64()?,
                });
            }
            AraContent::TempoEntries(v)
        }
        AraContentType::BarSignatures => {
            let mut v = Vec::with_capacity(cap);
            for _ in 0..n {
                v.push(AraBarSignature {
                    numerator: i32_of(r.u32()?),
                    denominator: i32_of(r.u32()?),
                    position: r.f64()?,
                });
            }
            AraContent::BarSignatures(v)
        }
        AraContentType::StaticTuning => {
            let mut v = Vec::with_capacity(cap);
            for _ in 0..n {
                let concert_pitch = get_f32(r)?;
                let root = i32_of(r.u32()?);
                let mut cents = [0.0; 12];
                for c in &mut cents {
                    *c = get_f32(r)?;
                }
                v.push(AraTuning {
                    concert_pitch,
                    root,
                    cents,
                    name: get_opt_str(r)?,
                });
            }
            AraContent::Tuning(v)
        }
        AraContentType::KeySignatures => {
            let mut v = Vec::with_capacity(cap);
            for _ in 0..n {
                v.push(AraKeySignature {
                    root: i32_of(r.u32()?),
                    intervals: get_intervals(r)?,
                    name: get_opt_str(r)?,
                    position: r.f64()?,
                });
            }
            AraContent::KeySignatures(v)
        }
        AraContentType::SheetChords => {
            let mut v = Vec::with_capacity(cap);
            for _ in 0..n {
                v.push(AraChord {
                    root: i32_of(r.u32()?),
                    bass: i32_of(r.u32()?),
                    intervals: get_intervals(r)?,
                    name: get_opt_str(r)?,
                    position: r.f64()?,
                });
            }
            AraContent::Chords(v)
        }
    };
    Ok(AraContentRead { grade, content })
}

fn renderer_code(renderer: AraRenderer) -> u8 {
    match renderer {
        AraRenderer::Playback => 0,
        AraRenderer::Editor => 1,
    }
}

fn renderer_from(code: u8) -> Result<AraRenderer, WireError> {
    match code {
        0 => Ok(AraRenderer::Playback),
        1 => Ok(AraRenderer::Editor),
        _ => Err(WireError),
    }
}

impl AraRequest {
    pub(super) fn put(&self, w: &mut Writer) {
        match self {
            Self::CreateDocument {
                format,
                path,
                id,
                name,
            } => {
                w.u8(1)
                    .u8(format_code(*format))
                    .str(&path.to_string_lossy())
                    .str(id)
                    .str(name);
            }
            Self::BeginEditing => {
                w.u8(2);
            }
            Self::EndEditing => {
                w.u8(3);
            }
            Self::NotifyModelUpdates => {
                w.u8(4);
            }
            Self::CreateMusicalContext(c) => {
                w.u8(5).str(&c.name).u32(word_of(c.order_index));
                put_color(w, c.color);
            }
            Self::CreateRegionSequence(s) => {
                w.u8(6)
                    .str(&s.name)
                    .u32(word_of(s.order_index))
                    .u64(s.musical_context.0 as u64);
                put_color(w, s.color);
            }
            Self::CreateAudioSource { info, samples } => {
                w.u8(7);
                put_opt_str(w, info.name.as_deref());
                w.str(&info.persistent_id)
                    .u64(u64::from_le_bytes(info.sample_count.to_le_bytes()))
                    .f64(info.sample_rate)
                    .u32(u32::from(info.channel_count))
                    .u8(u8::from(info.merits_64_bit_samples));
                match samples {
                    AraSamples::Silence { channels } => {
                        w.u8(0).u32(u32::from(*channels));
                    }
                    AraSamples::Interleaved { channels, data } => {
                        w.u8(1).u32(u32::from(*channels)).len(data.len());
                        for s in data {
                            w.u32(s.to_bits());
                        }
                    }
                    AraSamples::Streamed { channels, stream } => {
                        w.u8(2).u32(u32::from(*channels)).u32(*stream);
                    }
                }
            }
            Self::EnableSamplesAccess { source, enable } => {
                w.u8(8).u64(*source as u64).u8(u8::from(*enable));
            }
            Self::CreateAudioModification {
                source,
                modification,
            } => {
                w.u8(9).u64(*source as u64);
                put_opt_str(w, modification.name.as_deref());
                w.str(&modification.persistent_id);
            }
            Self::CreatePlaybackRegion {
                modification,
                region,
            } => {
                w.u8(10)
                    .u64(*modification as u64)
                    .u32(region.transformation_flags)
                    .f64(region.start_in_modification)
                    .f64(region.duration_in_modification)
                    .f64(region.start_in_playback)
                    .f64(region.duration_in_playback)
                    .u64(region.region_sequence.0 as u64);
                put_opt_str(w, region.name.as_deref());
                put_color(w, region.color);
            }
            Self::DestroyObject(id) => {
                w.u8(11).u64(*id as u64);
            }
            Self::AddToRenderer(renderer, id) => {
                w.u8(12).u8(renderer_code(*renderer)).u64(*id as u64);
            }
            Self::RemoveFromRenderer(renderer, id) => {
                w.u8(13).u8(renderer_code(*renderer)).u64(*id as u64);
            }
            Self::BindingRenders => {
                w.u8(14);
            }
            Self::NotifySelection {
                regions,
                sequences,
                time_range,
            } => {
                w.u8(15);
                put_ids(w, regions);
                put_ids(w, sequences);
                match time_range {
                    Some((start, duration)) => {
                        w.u8(1).f64(*start).f64(*duration);
                    }
                    None => {
                        w.u8(0);
                    }
                }
            }
            Self::NotifyHiddenSequences(ids) => {
                w.u8(16);
                put_ids(w, ids);
            }
            Self::Unbind => {
                w.u8(17);
            }
            Self::Store { filter } => {
                w.u8(18);
                match filter {
                    Some(f) => {
                        w.u8(1).u8(u8::from(f.document_data));
                        put_ids(w, &f.audio_sources.iter().map(|i| i.0).collect::<Vec<_>>());
                        put_ids(
                            w,
                            &f.audio_modifications
                                .iter()
                                .map(|i| i.0)
                                .collect::<Vec<_>>(),
                        );
                    }
                    None => {
                        w.u8(0);
                    }
                }
            }
            Self::Restore { archive, filter } => {
                w.u8(20)
                    .str(&archive.factory_id)
                    .str(&archive.archive_id)
                    .u32(word_of(archive.archive_version))
                    .bytes(&archive.data);
                match filter {
                    Some(f) => {
                        w.u8(1).u8(u8::from(f.document_data));
                        put_maps(w, &f.audio_sources);
                        put_maps(w, &f.audio_modifications);
                    }
                    None => {
                        w.u8(0);
                    }
                }
            }
            Self::DestroyDocument => {
                w.u8(19);
            }
            Self::ContentAvailable {
                target,
                content_type,
            } => {
                w.u8(21);
                put_target(w, *target);
                w.u32(word_of(content_type.raw()));
            }
            Self::ContentGrade {
                target,
                content_type,
            } => {
                w.u8(22);
                put_target(w, *target);
                w.u32(word_of(content_type.raw()));
            }
            Self::ReadContent {
                target,
                content_type,
                range,
            } => {
                w.u8(23);
                put_target(w, *target);
                w.u32(word_of(content_type.raw()));
                match range {
                    Some(range) => {
                        w.u8(1).f64(range.start).f64(range.duration);
                    }
                    None => {
                        w.u8(0);
                    }
                }
            }
            Self::AttachSampleBridge {
                requests,
                replies,
                timeout_ms,
            } => {
                w.u8(24).u64(*requests).u64(*replies).u32(*timeout_ms);
            }
            Self::SetSampleTimeout(ms) => {
                w.u8(25).u32(*ms);
            }
            Self::Rename(name) => {
                w.u8(26).str(name);
            }
            Self::TakeContentChanges => {
                w.u8(27);
            }
            Self::TakeAnalysisProgress => {
                w.u8(28);
            }
            Self::UpdatePlaybackRegion { id, region } => {
                w.u8(29)
                    .u64(*id as u64)
                    .u32(region.transformation_flags)
                    .f64(region.start_in_modification)
                    .f64(region.duration_in_modification)
                    .f64(region.start_in_playback)
                    .f64(region.duration_in_playback)
                    .u64(region.region_sequence.0 as u64);
                put_opt_str(w, region.name.as_deref());
                put_color(w, region.color);
            }
            Self::UpdateRegionSequence { id, sequence } => {
                w.u8(30)
                    .u64(*id as u64)
                    .str(&sequence.name)
                    .u32(word_of(sequence.order_index))
                    .u64(sequence.musical_context.0 as u64);
                put_color(w, sequence.color);
            }
            Self::SetTimeline {
                context,
                tempo,
                bars,
            } => {
                w.u8(31).u64(*context as u64).len(tempo.len());
                for t in tempo {
                    w.f64(t.time_position).f64(t.quarter_position);
                }
                w.len(bars.len());
                for b in bars {
                    w.u32(word_of(b.numerator))
                        .u32(word_of(b.denominator))
                        .f64(b.position);
                }
            }
            Self::CloneAudioModification { from, modification } => {
                w.u8(32).u64(*from as u64);
                put_opt_str(w, modification.name.as_deref());
                w.str(&modification.persistent_id);
            }
            Self::DeactivateForUndo { id, deactivate } => {
                w.u8(33).u64(*id as u64).u8(u8::from(*deactivate));
            }
            Self::RequestAnalysis { source, types } => {
                w.u8(34).u64(*source as u64).len(types.len());
                for t in types {
                    w.u32(word_of(t.raw()));
                }
            }
            Self::AnalysisIncomplete {
                source,
                content_type,
            } => {
                w.u8(35)
                    .u64(*source as u64)
                    .u32(word_of(content_type.raw()));
            }
        }
    }

    pub(super) fn get(r: &mut Reader<'_>) -> Result<Self, WireError> {
        Ok(match r.u8()? {
            1 => Self::CreateDocument {
                format: format_from(r.u8()?),
                path: PathBuf::from(r.str()?),
                id: r.str()?,
                name: r.str()?,
            },
            2 => Self::BeginEditing,
            3 => Self::EndEditing,
            4 => Self::NotifyModelUpdates,
            5 => Self::CreateMusicalContext(AraMusicalContext {
                name: r.str()?,
                order_index: i32_of(r.u32()?),
                color: get_color(r)?,
            }),
            6 => Self::CreateRegionSequence(AraRegionSequence {
                name: r.str()?,
                order_index: i32_of(r.u32()?),
                musical_context: AraObjectId(get_id(r)?),
                color: get_color(r)?,
            }),
            7 => {
                let info = AraAudioSourceInfo {
                    name: get_opt_str(r)?,
                    persistent_id: r.str()?,
                    sample_count: i64::from_le_bytes(r.u64()?.to_le_bytes()),
                    sample_rate: r.f64()?,
                    channel_count: u16::try_from(r.u32()?).map_err(|_| WireError)?,
                    merits_64_bit_samples: r.u8()? != 0,
                };
                let samples = match r.u8()? {
                    0 => AraSamples::Silence {
                        channels: u16::try_from(r.u32()?).map_err(|_| WireError)?,
                    },
                    1 => {
                        let channels = u16::try_from(r.u32()?).map_err(|_| WireError)?;
                        let n = r.len()?;
                        // Bounded by the frame, which `take` checks per read below.
                        let mut data = Vec::with_capacity(n.min(1 << 20));
                        for _ in 0..n {
                            data.push(f32::from_bits(r.u32()?));
                        }
                        AraSamples::Interleaved { channels, data }
                    }
                    2 => AraSamples::Streamed {
                        channels: u16::try_from(r.u32()?).map_err(|_| WireError)?,
                        stream: r.u32()?,
                    },
                    _ => return Err(WireError),
                };
                Self::CreateAudioSource { info, samples }
            }
            8 => Self::EnableSamplesAccess {
                source: get_id(r)?,
                enable: r.u8()? != 0,
            },
            9 => Self::CreateAudioModification {
                source: get_id(r)?,
                modification: AraAudioModification {
                    name: get_opt_str(r)?,
                    persistent_id: r.str()?,
                },
            },
            10 => Self::CreatePlaybackRegion {
                modification: get_id(r)?,
                region: AraPlaybackRegion {
                    transformation_flags: r.u32()?,
                    start_in_modification: r.f64()?,
                    duration_in_modification: r.f64()?,
                    start_in_playback: r.f64()?,
                    duration_in_playback: r.f64()?,
                    region_sequence: AraObjectId(get_id(r)?),
                    name: get_opt_str(r)?,
                    color: get_color(r)?,
                },
            },
            11 => Self::DestroyObject(get_id(r)?),
            12 => Self::AddToRenderer(renderer_from(r.u8()?)?, get_id(r)?),
            13 => Self::RemoveFromRenderer(renderer_from(r.u8()?)?, get_id(r)?),
            14 => Self::BindingRenders,
            15 => Self::NotifySelection {
                regions: get_ids(r)?,
                sequences: get_ids(r)?,
                time_range: match r.u8()? {
                    0 => None,
                    1 => Some((r.f64()?, r.f64()?)),
                    _ => return Err(WireError),
                },
            },
            16 => Self::NotifyHiddenSequences(get_ids(r)?),
            17 => Self::Unbind,
            18 => Self::Store {
                filter: match r.u8()? {
                    0 => None,
                    1 => Some(AraStoreFilter {
                        document_data: r.u8()? != 0,
                        audio_sources: get_ids(r)?.into_iter().map(AraObjectId).collect(),
                        audio_modifications: get_ids(r)?.into_iter().map(AraObjectId).collect(),
                    }),
                    _ => return Err(WireError),
                },
            },
            20 => Self::Restore {
                archive: AraArchiveBytes {
                    factory_id: r.str()?,
                    archive_id: r.str()?,
                    archive_version: i32_of(r.u32()?),
                    data: r.bytes()?,
                },
                filter: match r.u8()? {
                    0 => None,
                    1 => Some(AraRestoreFilter {
                        document_data: r.u8()? != 0,
                        audio_sources: get_maps(r)?,
                        audio_modifications: get_maps(r)?,
                    }),
                    _ => return Err(WireError),
                },
            },
            19 => Self::DestroyDocument,
            21 => Self::ContentAvailable {
                target: get_target(r)?,
                content_type: get_content_type(r)?,
            },
            22 => Self::ContentGrade {
                target: get_target(r)?,
                content_type: get_content_type(r)?,
            },
            23 => Self::ReadContent {
                target: get_target(r)?,
                content_type: get_content_type(r)?,
                range: match r.u8()? {
                    0 => None,
                    1 => Some(AraContentRange {
                        start: r.f64()?,
                        duration: r.f64()?,
                    }),
                    _ => return Err(WireError),
                },
            },
            24 => Self::AttachSampleBridge {
                requests: r.u64()?,
                replies: r.u64()?,
                timeout_ms: r.u32()?,
            },
            25 => Self::SetSampleTimeout(r.u32()?),
            26 => Self::Rename(r.str()?),
            27 => Self::TakeContentChanges,
            28 => Self::TakeAnalysisProgress,
            29 => Self::UpdatePlaybackRegion {
                id: get_id(r)?,
                region: AraPlaybackRegion {
                    transformation_flags: r.u32()?,
                    start_in_modification: r.f64()?,
                    duration_in_modification: r.f64()?,
                    start_in_playback: r.f64()?,
                    duration_in_playback: r.f64()?,
                    region_sequence: AraObjectId(get_id(r)?),
                    name: get_opt_str(r)?,
                    color: get_color(r)?,
                },
            },
            30 => Self::UpdateRegionSequence {
                id: get_id(r)?,
                sequence: AraRegionSequence {
                    name: r.str()?,
                    order_index: i32_of(r.u32()?),
                    musical_context: AraObjectId(get_id(r)?),
                    color: get_color(r)?,
                },
            },
            31 => {
                let context = get_id(r)?;
                let n = r.len()?;
                let mut tempo = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    tempo.push(AraTempoEntry {
                        time_position: r.f64()?,
                        quarter_position: r.f64()?,
                    });
                }
                let n = r.len()?;
                let mut bars = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    bars.push(AraBarSignature {
                        numerator: i32_of(r.u32()?),
                        denominator: i32_of(r.u32()?),
                        position: r.f64()?,
                    });
                }
                Self::SetTimeline {
                    context,
                    tempo,
                    bars,
                }
            }
            32 => Self::CloneAudioModification {
                from: get_id(r)?,
                modification: AraAudioModification {
                    name: get_opt_str(r)?,
                    persistent_id: r.str()?,
                },
            },
            33 => Self::DeactivateForUndo {
                id: get_id(r)?,
                deactivate: r.u8()? != 0,
            },
            34 => {
                let source = get_id(r)?;
                let n = r.len()?;
                let mut types = Vec::with_capacity(n.min(64));
                for _ in 0..n {
                    types.push(get_content_type(r)?);
                }
                Self::RequestAnalysis { source, types }
            }
            35 => Self::AnalysisIncomplete {
                source: get_id(r)?,
                content_type: get_content_type(r)?,
            },
            _ => return Err(WireError),
        })
    }
}

impl AraReply {
    pub(super) fn put(&self, w: &mut Writer) {
        match self {
            Self::Done => {
                w.u8(0);
            }
            Self::Object(id) => {
                w.u8(1).u64(*id as u64);
            }
            Self::Flag(flag) => {
                w.u8(2).u8(u8::from(*flag));
            }
            Self::Archive(factory, id, data) => {
                w.u8(3).str(factory).str(id).bytes(data);
            }
            Self::Grade(grade) => {
                w.u8(4).u32(word_of(grade.raw()));
            }
            Self::Content(read) => {
                w.u8(5);
                put_content(w, read);
            }
            Self::ContentChanges(changes) => {
                w.u8(6).len(changes.len());
                for c in changes {
                    put_change(w, c);
                }
            }
            Self::AnalysisProgress(list) => {
                w.u8(7).len(list.len());
                for p in list {
                    w.u64(p.audio_source.0 as u64).u32(word_of(p.state.raw()));
                    put_f32(w, p.value);
                }
            }
        }
    }

    pub(super) fn get(r: &mut Reader<'_>) -> Result<Self, WireError> {
        Ok(match r.u8()? {
            0 => Self::Done,
            1 => Self::Object(get_id(r)?),
            2 => Self::Flag(r.u8()? != 0),
            3 => Self::Archive(r.str()?, r.str()?, r.bytes()?),
            4 => Self::Grade(AraContentGrade::from_raw(i32_of(r.u32()?)).ok_or(WireError)?),
            5 => Self::Content(get_content(r)?),
            6 => {
                let n = r.len()?;
                // Bounded by the frame, which every read below checks.
                let mut list = Vec::with_capacity(n.min(1 << 12));
                for _ in 0..n {
                    list.push(get_change(r)?);
                }
                Self::ContentChanges(list)
            }
            7 => {
                let n = r.len()?;
                let mut list = Vec::with_capacity(n.min(1 << 12));
                for _ in 0..n {
                    let audio_source = AraObjectId(get_id(r)?);
                    let state = AraAnalysisState::from_raw(i32_of(r.u32()?)).ok_or(WireError)?;
                    list.push(AraAnalysisProgress {
                        audio_source,
                        state,
                        value: get_f32(r)?,
                    });
                }
                Self::AnalysisProgress(list)
            }
            _ => return Err(WireError),
        })
    }
}

impl AraWireError {
    pub(super) fn put(&self, w: &mut Writer) {
        match self {
            Self::Factory(t) => {
                w.u8(0).str(t);
            }
            Self::Generation => {
                w.u8(1);
            }
            Self::MissingEntry(t) => {
                w.u8(2).str(t);
            }
            Self::BadController(t) => {
                w.u8(3).str(t);
            }
            Self::Crashed(t) => {
                w.u8(4).str(t);
            }
            Self::Failed(t) => {
                w.u8(5).str(t);
            }
            Self::NotEditing => {
                w.u8(6);
            }
            Self::UnknownObject(id) => {
                w.u8(7).u64(*id as u64);
            }
            Self::InUse(id) => {
                w.u8(8).u64(*id as u64);
            }
            Self::BadValue(t) => {
                w.u8(9).str(t);
            }
            Self::NoDocument => {
                w.u8(10);
            }
            Self::NoFactory => {
                w.u8(11);
            }
            Self::Plugin(t) => {
                w.u8(12).str(t);
            }
            Self::ForeignArchive(t) => {
                w.u8(13).str(t);
            }
            Self::ForeignFactory(t) => {
                w.u8(15).str(t);
            }
            Self::ArchiveVersion(v) => {
                w.u8(14).u32(word_of(*v));
            }
            Self::ContentUnavailable(t) => {
                w.u8(16).u32(word_of(t.raw()));
            }
        }
    }

    pub(super) fn get(r: &mut Reader<'_>) -> Result<Self, WireError> {
        Ok(match r.u8()? {
            0 => Self::Factory(r.str()?),
            1 => Self::Generation,
            2 => Self::MissingEntry(r.str()?),
            3 => Self::BadController(r.str()?),
            4 => Self::Crashed(r.str()?),
            5 => Self::Failed(r.str()?),
            6 => Self::NotEditing,
            7 => Self::UnknownObject(get_id(r)?),
            8 => Self::InUse(get_id(r)?),
            9 => Self::BadValue(r.str()?),
            10 => Self::NoDocument,
            11 => Self::NoFactory,
            12 => Self::Plugin(r.str()?),
            13 => Self::ForeignArchive(r.str()?),
            14 => Self::ArchiveVersion(i32_of(r.u32()?)),
            15 => Self::ForeignFactory(r.str()?),
            16 => Self::ContentUnavailable(get_content_type(r)?),
            _ => return Err(WireError),
        })
    }
}

fn word_of(v: i32) -> u32 {
    u32::from_le_bytes(v.to_le_bytes())
}

fn i32_of(v: u32) -> i32 {
    i32::from_le_bytes(v.to_le_bytes())
}
