//! The session-level ARA entry the application calls (host side): one
//! [`AraSession`] per hosted ARA plug-in slot. It owns the document and the bound instance
//! handle, in process ([`AraDocument`]) or in the sandbox (`SandboxAra`) behind one type,
//! and turns clip edits into ARA editing cycles keyed by the project's persistent ids.
//!
//! # Model
//! One musical context per session, one region sequence per project track that has a clip in
//! it ([`AraSequenceSpec::key`]), and per clip an audio source, an audio modification and a
//! playback region keyed by the three ids the project format keeps for the clip
//! ([`AraClipIds`]). Clips of one file share the source, clips that share a modification id share the modification; each
//! playback region is its own (a copied clip's region id is `<id>:<clip id>`). A region goes
//! with its clip; a modification or source goes into the undo history (deactivated, its
//! plug-in data kept) when the last clip that uses it goes, and comes back when a clip with its
//! id is added again (an undo). All times are seconds (ARA's unit): the caller
//! converts the project's beats with its tempo map.
//!
//! # Threads and the audio path
//! Main thread only: the session is neither `Send` nor `Sync`. Nothing here runs on, or waits
//! for, the audio thread. The one coupling is the SDK's rule that an instance's playback
//! renderer does not change while it renders (is prepared for processing): adding and removing
//! clips is refused with [`AraSessionError::Rendering`] until the owner has released the
//! processor (the plug-in pool's restart path does that with plan swaps). Moving and trimming a
//! clip is a model update and is allowed while it renders.

use std::collections::HashMap;
use std::sync::Arc;

use super::{
    AraArchiveBytes, AraAudioModification, AraAudioSource, AraAudioSourceInfo, AraBarSignature,
    AraBindingId, AraContentChange, AraContentGrade, AraContentRange, AraContentRead,
    AraContentTarget, AraContentType, AraDocument, AraDocumentError, AraMusicalContext,
    AraObjectId, AraPlaybackRegion, AraRegionSequence, AraRenderer, AraRoles, AraTempoEntry,
    AraTimelineError, validate_timeline,
};
use crate::hosting::{Hosting, HostingDecision, SandboxSetup};
use crate::{InstantiateConfig, PluginDescriptor, PluginError, PluginFormatKind, PluginInstance};

#[cfg(all(windows, feature = "sandbox"))]
use crate::sandbox::SandboxAra;
#[cfg(all(windows, feature = "sandbox"))]
use crate::sandbox::wire::AraWireError;

/// Why a session call failed.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum AraSessionError {
    /// The plug-in could not be opened (module, instance or sandbox).
    Open(String),
    /// The module has no ARA factory.
    NoAraFactory,
    /// The in-process document refused or failed.
    Document(AraDocumentError),
    /// The sandboxed document refused or failed.
    #[cfg(all(windows, feature = "sandbox"))]
    Sandbox(AraWireError),
    /// The instance renders; the playback renderer cannot change until it is released.
    Rendering,
    /// No clip with this playback region id.
    UnknownClip(String),
    /// A clip with this playback region id exists.
    DuplicateClip(String),
    /// The audio source id is new to the session and the clip brought no samples.
    MissingSource(String),
    /// An id is used for two different things (a modification id under two sources).
    Mismatch(String),
    /// [`AraSession::restore`] needs an empty session.
    NotEmpty,
    /// The session was closed.
    Closed,
    /// A tempo map or bar signature list the plug-in cannot be given (nothing changed).
    Timeline(AraTimelineError),
}

impl std::fmt::Display for AraSessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Open(why) => write!(f, "ARA plug-in did not open: {why}"),
            Self::NoAraFactory => f.write_str("the module has no ARA factory"),
            Self::Document(e) => write!(f, "ARA document: {e}"),
            #[cfg(all(windows, feature = "sandbox"))]
            Self::Sandbox(e) => write!(f, "ARA document (sandbox): {e}"),
            Self::Rendering => f.write_str("the instance renders: release it first"),
            Self::UnknownClip(id) => write!(f, "no ARA clip with playback region id {id}"),
            Self::DuplicateClip(id) => write!(f, "ARA clip {id} exists"),
            Self::MissingSource(id) => write!(f, "audio source {id} is new and has no samples"),
            Self::Mismatch(what) => write!(f, "ARA id conflict: {what}"),
            Self::NotEmpty => f.write_str("the session already holds clips"),
            Self::Closed => f.write_str("the session is closed"),
            Self::Timeline(e) => write!(f, "ARA timeline: {e}"),
        }
    }
}

impl std::error::Error for AraSessionError {}

impl From<AraDocumentError> for AraSessionError {
    fn from(e: AraDocumentError) -> Self {
        Self::Document(e)
    }
}

#[cfg(all(windows, feature = "sandbox"))]
impl From<AraWireError> for AraSessionError {
    fn from(e: AraWireError) -> Self {
        Self::Sandbox(e)
    }
}

impl AraSessionError {
    /// The content type of a "content not available" answer (the plug-in has none of it), in
    /// process or sandboxed.
    #[must_use]
    pub fn content_unavailable(&self) -> Option<AraContentType> {
        match self {
            Self::Document(AraDocumentError::ContentUnavailable(t)) => Some(*t),
            #[cfg(all(windows, feature = "sandbox"))]
            Self::Sandbox(AraWireError::ContentUnavailable(t)) => Some(*t),
            _ => None,
        }
    }
}

type Res<T> = Result<T, AraSessionError>;

/// How a session opens its plug-in.
#[derive(Debug, Clone)]
pub struct AraSessionOpen {
    /// The ARA document's name (the project's name).
    pub document_name: String,
    /// The roles the instance is bound with (fixed for its life).
    pub roles: AraRoles,
}

impl AraSessionOpen {
    /// Playback renderer and editor view, the roles of a slot that plays and shows its editor.
    #[must_use]
    pub fn new(document_name: &str) -> Self {
        Self {
            document_name: document_name.to_owned(),
            roles: AraRoles(AraRoles::PLAYBACK_RENDERER.0 | AraRoles::EDITOR_VIEW.0),
        }
    }
}

/// The ids the project format keeps for one audio clip and one ARA instance (`AraRegion`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AraClipIds {
    /// Audio source persistent id (one per audio file).
    pub audio_source_id: String,
    /// Audio modification persistent id.
    pub audio_modification_id: String,
    /// Playback region id, unique per clip (`<id>:<clip id>` for a copy).
    pub playback_region_id: String,
}

/// The region sequence (track) a clip sits in.
#[derive(Debug, Clone, PartialEq)]
pub struct AraSequenceSpec {
    /// The project's track id; the session's key of the sequence.
    pub key: u64,
    /// Shown name (the track name).
    pub name: String,
    /// Order among the sequences (the track order).
    pub order_index: i32,
}

/// A clip's times in seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AraClipTiming {
    /// Start in the modification (the source's time) the clip plays from.
    pub start_in_modification: f64,
    /// Length of that part.
    pub duration_in_modification: f64,
    /// Start on the song timeline.
    pub start_in_playback: f64,
    /// Length on the song timeline.
    pub duration_in_playback: f64,
}

/// Where and how a clip plays.
#[derive(Debug, Clone, PartialEq)]
pub struct AraClipPlacement {
    /// The track.
    pub sequence: AraSequenceSpec,
    /// The times.
    pub timing: AraClipTiming,
    /// Shown name.
    pub name: Option<String>,
    /// [`transformation`](super::transformation) flags.
    pub transformation_flags: u32,
}

/// The audio file behind a clip.
#[derive(Clone)]
pub struct AraClipSource {
    /// Shown name.
    pub name: Option<String>,
    /// Frames per channel.
    pub sample_count: i64,
    /// Sample rate in Hz.
    pub sample_rate: f64,
    /// Channel count (1 to 64 for a sandboxed plug-in).
    pub channel_count: u16,
    /// Whether the material is worth reading as 64-bit samples.
    pub merits_64_bit_samples: bool,
    /// The decoded samples. Read from the plug-in's threads in process; served to the sandbox
    /// through the sample bridge on a thread of the application when sandboxed. Must not block
    /// on the engine.
    pub samples: Arc<dyn AraAudioSource>,
}

impl std::fmt::Debug for AraClipSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AraClipSource")
            .field("sample_count", &self.sample_count)
            .field("channel_count", &self.channel_count)
            .finish_non_exhaustive()
    }
}

/// A clip to add.
#[derive(Debug, Clone)]
pub struct AraClipAdd {
    /// The persistent ids.
    pub ids: AraClipIds,
    /// The samples; `None` when an earlier clip of the session has this source id.
    pub source: Option<AraClipSource>,
    /// Where it plays.
    pub placement: AraClipPlacement,
}

/// The session's document, for callers that need the whole host API (content readers).
/// Edits made through it bypass the session's bookkeeping: read with it, edit through the
/// session.
#[derive(Debug)]
pub enum AraBackend<'a> {
    /// The document in this process.
    InProcess(&'a mut AraDocument),
    /// The document in the sandbox worker.
    #[cfg(all(windows, feature = "sandbox"))]
    Sandboxed(&'a mut SandboxAra),
}

// ---------------------------------------------------------------------------------------------
// The two backends behind one trait
// ---------------------------------------------------------------------------------------------

struct Local {
    doc: AraDocument,
    binding: AraBindingId,
}

trait Ops {
    fn begin_editing(&mut self) -> Res<()>;
    fn end_editing(&mut self) -> Res<()>;
    fn notify_model_updates(&mut self) -> Res<()>;
    fn rename(&mut self, name: &str) -> Res<()>;
    fn create_musical_context(&mut self, c: &AraMusicalContext) -> Res<AraObjectId>;
    fn create_region_sequence(&mut self, s: &AraRegionSequence) -> Res<AraObjectId>;
    fn update_region_sequence(&mut self, id: AraObjectId, s: &AraRegionSequence) -> Res<()>;
    fn create_audio_source(
        &mut self,
        info: &AraAudioSourceInfo,
        samples: Arc<dyn AraAudioSource>,
    ) -> Res<AraObjectId>;
    fn enable_samples(&mut self, id: AraObjectId) -> Res<()>;
    fn create_audio_modification(
        &mut self,
        source: AraObjectId,
        m: &AraAudioModification,
    ) -> Res<AraObjectId>;
    fn create_playback_region(
        &mut self,
        modification: AraObjectId,
        r: &AraPlaybackRegion,
    ) -> Res<AraObjectId>;
    fn update_playback_region(&mut self, id: AraObjectId, r: &AraPlaybackRegion) -> Res<()>;
    fn set_timeline(
        &mut self,
        context: AraObjectId,
        tempo: &[AraTempoEntry],
        bars: &[AraBarSignature],
    ) -> Res<()>;
    fn destroy_object(&mut self, id: AraObjectId) -> Res<()>;
    fn deactivate(&mut self, id: AraObjectId, deactivate: bool) -> Res<()>;
    fn clone_modification(
        &mut self,
        from: AraObjectId,
        m: &AraAudioModification,
    ) -> Res<AraObjectId>;
    fn request_analysis(&mut self, source: AraObjectId, types: &[AraContentType]) -> Res<()>;
    fn analysis_incomplete(&mut self, source: AraObjectId, c: AraContentType) -> Res<bool>;
    fn add_to_renderer(&mut self, renderer: AraRenderer, id: AraObjectId) -> Res<()>;
    fn remove_from_renderer(&mut self, renderer: AraRenderer, id: AraObjectId) -> Res<()>;
    fn renders(&mut self) -> Res<bool>;
    fn notify_selection(
        &mut self,
        regions: &[AraObjectId],
        sequences: &[AraObjectId],
        range: Option<(f64, f64)>,
    ) -> Res<()>;
    fn notify_hidden_sequences(&mut self, sequences: &[AraObjectId]) -> Res<()>;
    fn store_archive(&mut self) -> Res<AraArchiveBytes>;
    fn restore_archive(&mut self, archive: &AraArchiveBytes) -> Res<()>;
    fn take_content_changes(&mut self) -> Res<Vec<AraContentChange>>;
    fn take_analysis_progress(&mut self) -> Res<Vec<super::AraAnalysisProgress>>;
    fn content_available(&mut self, t: AraContentTarget, c: AraContentType) -> Res<bool>;
    fn content_grade(&mut self, t: AraContentTarget, c: AraContentType) -> Res<AraContentGrade>;
    fn read_content(
        &mut self,
        t: AraContentTarget,
        c: AraContentType,
        range: Option<AraContentRange>,
    ) -> Res<AraContentRead>;
    fn unbind(&mut self) -> Res<()>;
}

impl Ops for Local {
    fn begin_editing(&mut self) -> Res<()> {
        Ok(self.doc.begin_editing()?)
    }
    fn end_editing(&mut self) -> Res<()> {
        Ok(self.doc.end_editing()?)
    }
    fn notify_model_updates(&mut self) -> Res<()> {
        Ok(self.doc.notify_model_updates()?)
    }
    fn rename(&mut self, name: &str) -> Res<()> {
        Ok(self.doc.rename(name)?)
    }
    fn create_musical_context(&mut self, c: &AraMusicalContext) -> Res<AraObjectId> {
        Ok(self.doc.create_musical_context(c)?)
    }
    fn create_region_sequence(&mut self, s: &AraRegionSequence) -> Res<AraObjectId> {
        Ok(self.doc.create_region_sequence(s)?)
    }
    fn update_region_sequence(&mut self, id: AraObjectId, s: &AraRegionSequence) -> Res<()> {
        Ok(self.doc.update_region_sequence(id, s)?)
    }
    fn create_audio_source(
        &mut self,
        info: &AraAudioSourceInfo,
        samples: Arc<dyn AraAudioSource>,
    ) -> Res<AraObjectId> {
        Ok(self.doc.create_audio_source(info, samples)?)
    }
    fn enable_samples(&mut self, id: AraObjectId) -> Res<()> {
        Ok(self.doc.enable_audio_source_samples_access(id, true)?)
    }
    fn create_audio_modification(
        &mut self,
        source: AraObjectId,
        m: &AraAudioModification,
    ) -> Res<AraObjectId> {
        Ok(self.doc.create_audio_modification(source, m)?)
    }
    fn create_playback_region(
        &mut self,
        modification: AraObjectId,
        r: &AraPlaybackRegion,
    ) -> Res<AraObjectId> {
        Ok(self.doc.create_playback_region(modification, r)?)
    }
    fn update_playback_region(&mut self, id: AraObjectId, r: &AraPlaybackRegion) -> Res<()> {
        Ok(self.doc.update_playback_region(id, r)?)
    }
    fn set_timeline(
        &mut self,
        context: AraObjectId,
        tempo: &[AraTempoEntry],
        bars: &[AraBarSignature],
    ) -> Res<()> {
        Ok(self
            .doc
            .set_musical_context_timeline(context, tempo, bars)?)
    }
    fn destroy_object(&mut self, id: AraObjectId) -> Res<()> {
        Ok(self.doc.destroy_object(id)?)
    }
    fn deactivate(&mut self, id: AraObjectId, deactivate: bool) -> Res<()> {
        Ok(self.doc.deactivate_for_undo(id, deactivate)?)
    }
    fn clone_modification(
        &mut self,
        from: AraObjectId,
        m: &AraAudioModification,
    ) -> Res<AraObjectId> {
        Ok(self.doc.clone_audio_modification(from, m)?)
    }
    fn request_analysis(&mut self, source: AraObjectId, types: &[AraContentType]) -> Res<()> {
        Ok(self.doc.request_audio_source_analysis(source, types)?)
    }
    fn analysis_incomplete(&mut self, source: AraObjectId, c: AraContentType) -> Res<bool> {
        Ok(self.doc.audio_source_analysis_incomplete(source, c)?)
    }
    fn add_to_renderer(&mut self, renderer: AraRenderer, id: AraObjectId) -> Res<()> {
        Ok(self.doc.add_to_renderer(self.binding, renderer, id)?)
    }
    fn remove_from_renderer(&mut self, renderer: AraRenderer, id: AraObjectId) -> Res<()> {
        Ok(self.doc.remove_from_renderer(self.binding, renderer, id)?)
    }
    fn renders(&mut self) -> Res<bool> {
        Ok(self.doc.binding_renders(self.binding))
    }
    fn notify_selection(
        &mut self,
        regions: &[AraObjectId],
        sequences: &[AraObjectId],
        range: Option<(f64, f64)>,
    ) -> Res<()> {
        Ok(self
            .doc
            .notify_selection(self.binding, regions, sequences, range)?)
    }
    fn notify_hidden_sequences(&mut self, sequences: &[AraObjectId]) -> Res<()> {
        Ok(self.doc.notify_hidden_sequences(self.binding, sequences)?)
    }
    fn store_archive(&mut self) -> Res<AraArchiveBytes> {
        Ok(self.doc.store_archive()?)
    }
    fn restore_archive(&mut self, archive: &AraArchiveBytes) -> Res<()> {
        Ok(self.doc.restore_archive(archive)?)
    }
    fn take_content_changes(&mut self) -> Res<Vec<AraContentChange>> {
        Ok(self.doc.take_content_changes())
    }
    fn take_analysis_progress(&mut self) -> Res<Vec<super::AraAnalysisProgress>> {
        Ok(self.doc.take_analysis_progress())
    }
    fn content_available(&mut self, t: AraContentTarget, c: AraContentType) -> Res<bool> {
        Ok(self.doc.content_available(t, c)?)
    }
    fn content_grade(&mut self, t: AraContentTarget, c: AraContentType) -> Res<AraContentGrade> {
        Ok(self.doc.content_grade(t, c)?)
    }
    fn read_content(
        &mut self,
        t: AraContentTarget,
        c: AraContentType,
        range: Option<AraContentRange>,
    ) -> Res<AraContentRead> {
        Ok(self.doc.read_content(t, c, range)?)
    }
    fn unbind(&mut self) -> Res<()> {
        self.doc.unbind(self.binding)?;
        Ok(())
    }
}

#[cfg(all(windows, feature = "sandbox"))]
impl Ops for SandboxAra {
    fn begin_editing(&mut self) -> Res<()> {
        Ok(SandboxAra::begin_editing(self)?)
    }
    fn end_editing(&mut self) -> Res<()> {
        Ok(SandboxAra::end_editing(self)?)
    }
    fn notify_model_updates(&mut self) -> Res<()> {
        Ok(SandboxAra::notify_model_updates(self)?)
    }
    fn rename(&mut self, name: &str) -> Res<()> {
        Ok(SandboxAra::rename(self, name)?)
    }
    fn create_musical_context(&mut self, c: &AraMusicalContext) -> Res<AraObjectId> {
        Ok(SandboxAra::create_musical_context(self, c)?)
    }
    fn create_region_sequence(&mut self, s: &AraRegionSequence) -> Res<AraObjectId> {
        Ok(SandboxAra::create_region_sequence(self, s)?)
    }
    fn update_region_sequence(&mut self, id: AraObjectId, s: &AraRegionSequence) -> Res<()> {
        Ok(SandboxAra::update_region_sequence(self, id, s)?)
    }
    fn create_audio_source(
        &mut self,
        info: &AraAudioSourceInfo,
        samples: Arc<dyn AraAudioSource>,
    ) -> Res<AraObjectId> {
        Ok(self.create_audio_source_streamed(info, Box::new(Served(samples)))?)
    }
    fn enable_samples(&mut self, id: AraObjectId) -> Res<()> {
        Ok(self.enable_audio_source_samples_access(id, true)?)
    }
    fn create_audio_modification(
        &mut self,
        source: AraObjectId,
        m: &AraAudioModification,
    ) -> Res<AraObjectId> {
        Ok(SandboxAra::create_audio_modification(self, source, m)?)
    }
    fn create_playback_region(
        &mut self,
        modification: AraObjectId,
        r: &AraPlaybackRegion,
    ) -> Res<AraObjectId> {
        Ok(SandboxAra::create_playback_region(self, modification, r)?)
    }
    fn update_playback_region(&mut self, id: AraObjectId, r: &AraPlaybackRegion) -> Res<()> {
        Ok(SandboxAra::update_playback_region(self, id, r)?)
    }
    fn set_timeline(
        &mut self,
        context: AraObjectId,
        tempo: &[AraTempoEntry],
        bars: &[AraBarSignature],
    ) -> Res<()> {
        Ok(SandboxAra::set_musical_context_timeline(
            self, context, tempo, bars,
        )?)
    }
    fn destroy_object(&mut self, id: AraObjectId) -> Res<()> {
        Ok(SandboxAra::destroy_object(self, id)?)
    }
    fn deactivate(&mut self, id: AraObjectId, deactivate: bool) -> Res<()> {
        Ok(SandboxAra::deactivate_for_undo(self, id, deactivate)?)
    }
    fn clone_modification(
        &mut self,
        from: AraObjectId,
        m: &AraAudioModification,
    ) -> Res<AraObjectId> {
        Ok(SandboxAra::clone_audio_modification(self, from, m)?)
    }
    fn request_analysis(&mut self, source: AraObjectId, types: &[AraContentType]) -> Res<()> {
        Ok(SandboxAra::request_audio_source_analysis(
            self, source, types,
        )?)
    }
    fn analysis_incomplete(&mut self, source: AraObjectId, c: AraContentType) -> Res<bool> {
        Ok(SandboxAra::audio_source_analysis_incomplete(
            self, source, c,
        )?)
    }
    fn add_to_renderer(&mut self, renderer: AraRenderer, id: AraObjectId) -> Res<()> {
        Ok(SandboxAra::add_to_renderer(self, renderer, id)?)
    }
    fn remove_from_renderer(&mut self, renderer: AraRenderer, id: AraObjectId) -> Res<()> {
        Ok(SandboxAra::remove_from_renderer(self, renderer, id)?)
    }
    fn renders(&mut self) -> Res<bool> {
        Ok(self.binding_renders()?)
    }
    fn notify_selection(
        &mut self,
        regions: &[AraObjectId],
        sequences: &[AraObjectId],
        range: Option<(f64, f64)>,
    ) -> Res<()> {
        Ok(SandboxAra::notify_selection(
            self, regions, sequences, range,
        )?)
    }
    fn notify_hidden_sequences(&mut self, sequences: &[AraObjectId]) -> Res<()> {
        Ok(SandboxAra::notify_hidden_sequences(self, sequences)?)
    }
    fn store_archive(&mut self) -> Res<AraArchiveBytes> {
        Ok(SandboxAra::store_archive(self)?)
    }
    fn restore_archive(&mut self, archive: &AraArchiveBytes) -> Res<()> {
        Ok(SandboxAra::restore_archive(self, archive)?)
    }
    fn take_content_changes(&mut self) -> Res<Vec<AraContentChange>> {
        Ok(SandboxAra::take_content_changes(self)?)
    }
    fn take_analysis_progress(&mut self) -> Res<Vec<super::AraAnalysisProgress>> {
        Ok(SandboxAra::take_analysis_progress(self)?)
    }
    fn content_available(&mut self, t: AraContentTarget, c: AraContentType) -> Res<bool> {
        Ok(SandboxAra::content_available(self, t, c)?)
    }
    fn content_grade(&mut self, t: AraContentTarget, c: AraContentType) -> Res<AraContentGrade> {
        Ok(SandboxAra::content_grade(self, t, c)?)
    }
    fn read_content(
        &mut self,
        t: AraContentTarget,
        c: AraContentType,
        range: Option<AraContentRange>,
    ) -> Res<AraContentRead> {
        Ok(SandboxAra::read_content(self, t, c, range)?)
    }
    fn unbind(&mut self) -> Res<()> {
        SandboxAra::unbind(self)?;
        Ok(())
    }
}

/// An [`AraAudioSource`] served to the sandbox through the sample bridge.
#[cfg(all(windows, feature = "sandbox"))]
struct Served(Arc<dyn AraAudioSource>);

#[cfg(all(windows, feature = "sandbox"))]
impl crate::sandbox::AraSampleProvider for Served {
    fn read(
        &mut self,
        reader: u64,
        start_sample: i64,
        out: &mut [&mut [f32]],
    ) -> Result<(), crate::sandbox::AraSampleError> {
        let reader = usize::try_from(reader).unwrap_or(usize::MAX);
        if self.0.read_for(reader, start_sample, out) {
            Ok(())
        } else {
            Err("the source cannot deliver this range".into())
        }
    }

    fn reader_opened(&mut self, reader: u64, wide: bool) {
        self.0
            .reader_opened(usize::try_from(reader).unwrap_or(usize::MAX), wide);
    }

    fn reader_closed(&mut self, reader: u64) {
        self.0
            .reader_closed(usize::try_from(reader).unwrap_or(usize::MAX));
    }
}

enum Inner {
    Local(Box<Local>),
    #[cfg(all(windows, feature = "sandbox"))]
    Sandbox(Box<SandboxAra>),
}

impl Inner {
    fn ops(&mut self) -> &mut dyn Ops {
        match self {
            Self::Local(l) => &mut **l,
            #[cfg(all(windows, feature = "sandbox"))]
            Self::Sandbox(s) => &mut **s,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The session
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct SeqEntry {
    id: AraObjectId,
    name: String,
    order_index: i32,
    /// Added to the editor renderer (only with that role).
    in_editor: bool,
}

#[derive(Debug, Clone)]
struct ClipEntry {
    region: AraObjectId,
    source: String,
    modification: String,
    placement: AraClipPlacement,
    in_playback: bool,
    in_editor: bool,
}

/// What a failed edit made, to take back inside the same editing cycle.
enum Made {
    Sequence(u64),
    Source(String),
    Modification(String),
    Clip(String),
    /// Taken back out of the undo history (reactivated).
    SourceBack(String),
    /// Taken back out of the undo history (reactivated).
    ModificationBack(String),
}

/// How many audio modifications the undo history keeps at most; the oldest beyond this are
/// destroyed (their plug-in data with them).
pub const ARA_UNDO_HISTORY_LIMIT: usize = 256;

/// The ARA document of one hosted ARA plug-in slot, with its bound instance.
///
/// Main thread only (see the module docs). Close it with [`Self::close`] before the plug-in
/// instance is dropped; a session dropped without that closes as well as it can.
pub struct AraSession {
    inner: Option<Inner>,
    roles: AraRoles,
    context: AraObjectId,
    sequences: HashMap<u64, SeqEntry>,
    sources: HashMap<String, AraObjectId>,
    /// Modification id -> (object, source id).
    modifications: HashMap<String, (AraObjectId, String)>,
    clips: HashMap<String, ClipEntry>,
    /// Sources no clip uses, deactivated for the undo history (id -> object).
    parked_sources: HashMap<String, AraObjectId>,
    /// Modifications no clip uses, deactivated for the undo history (id -> object, source id).
    parked_modifications: HashMap<String, (AraObjectId, String)>,
    /// Parked modification ids, oldest first.
    parked_order: Vec<String>,
    /// The last tempo map and bar signatures given to the plug-in.
    timeline: Option<(Vec<AraTempoEntry>, Vec<AraBarSignature>)>,
}

impl std::fmt::Debug for AraSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AraSession")
            .field("roles", &self.roles)
            .field("clips", &self.clips.len())
            .field("open", &self.inner.is_some())
            .finish_non_exhaustive()
    }
}

impl AraSession {
    /// Opens the ARA plug-in `descriptor` for one slot, where `decision` says (the way the
    /// plug-in pool decides: [`HostingPolicy::decide`](crate::hosting::HostingPolicy::decide)).
    /// Returns the session and the plug-in instance (processor for the engine, controller for
    /// state and editor). The instance is bound before it is set up, so it can be prepared for
    /// processing right away.
    ///
    /// # Errors
    /// [`AraSessionError::NoAraFactory`] for a module without ARA, [`AraSessionError::Open`]
    /// when the plug-in or the sandbox does not open (also a sandboxed decision without a worker
    /// or in a build without the sandbox), the document's errors otherwise.
    pub fn open(
        descriptor: &PluginDescriptor,
        config: &InstantiateConfig,
        decision: &HostingDecision,
        setup: &SandboxSetup,
        open: &AraSessionOpen,
    ) -> Res<(Self, PluginInstance)> {
        match decision.hosting {
            Hosting::InProcess => Self::open_in_process(descriptor, config, open),
            Hosting::Sandboxed => Self::open_sandboxed(descriptor, config, decision, setup, open),
        }
    }

    fn open_in_process(
        descriptor: &PluginDescriptor,
        config: &InstantiateConfig,
        open: &AraSessionOpen,
    ) -> Res<(Self, PluginInstance)> {
        let name = open.document_name.as_str();
        let (doc, instance, binding) = match descriptor.format {
            PluginFormatKind::Vst3 => {
                let format = crate::Vst3Format::new();
                let mut doc = format
                    .ara_document(&descriptor.path, name)
                    .map_err(|e| AraSessionError::Open(e.to_string()))?
                    .ok_or(AraSessionError::NoAraFactory)?;
                let (instance, binding) = format
                    .instantiate_ara(descriptor, config, &mut doc, open.roles)
                    .map_err(|e| AraSessionError::Open(e.to_string()))?;
                (doc, instance, binding)
            }
            PluginFormatKind::Clap => {
                let format = crate::ClapFormat::new();
                let mut doc = format
                    .ara_document(&descriptor.path, Some(&descriptor.id), name)
                    .map_err(|e| AraSessionError::Open(e.to_string()))?
                    .ok_or(AraSessionError::NoAraFactory)?;
                let (instance, binding) = format
                    .instantiate_ara(descriptor, config, &mut doc, open.roles)
                    .map_err(|e| AraSessionError::Open(e.to_string()))?;
                (doc, instance, binding)
            }
            _ => {
                return Err(AraSessionError::Open(PluginError::Unsupported.to_string()));
            }
        };
        let session = Self::from_document(doc, binding, open.roles)?;
        Ok((session, instance))
    }

    #[cfg(all(windows, feature = "sandbox"))]
    fn open_sandboxed(
        descriptor: &PluginDescriptor,
        config: &InstantiateConfig,
        decision: &HostingDecision,
        setup: &SandboxSetup,
        open: &AraSessionOpen,
    ) -> Res<(Self, PluginInstance)> {
        let sandbox = crate::hosting::sandbox_config(setup, decision.one_block)
            .map_err(|e| AraSessionError::Open(e.to_string()))?;
        let (instance, ara) = crate::sandbox::SandboxedFormat::new(descriptor.format, sandbox)
            .instantiate_ara(descriptor, config, &open.document_name, open.roles)?;
        Ok((Self::from_sandbox(ara)?, instance))
    }

    #[cfg(not(all(windows, feature = "sandbox")))]
    fn open_sandboxed(
        _descriptor: &PluginDescriptor,
        _config: &InstantiateConfig,
        _decision: &HostingDecision,
        _setup: &SandboxSetup,
        _open: &AraSessionOpen,
    ) -> Res<(Self, PluginInstance)> {
        Err(AraSessionError::Open(PluginError::Unsupported.to_string()))
    }

    /// A session over an in-process document and the binding `Vst3Format::instantiate_ara` or
    /// `ClapFormat::instantiate_ara` returned for it (for callers that make those themselves).
    /// Makes the session's musical context.
    ///
    /// # Errors
    /// The document's errors.
    pub fn from_document(doc: AraDocument, binding: AraBindingId, roles: AraRoles) -> Res<Self> {
        Self::start(Inner::Local(Box::new(Local { doc, binding })), roles)
    }

    /// A session over the sandbox handle `SandboxedFormat::instantiate_ara` returned.
    ///
    /// # Errors
    /// The document's errors.
    #[cfg(all(windows, feature = "sandbox"))]
    pub fn from_sandbox(ara: SandboxAra) -> Res<Self> {
        let roles = ara.roles();
        Self::start(Inner::Sandbox(Box::new(ara)), roles)
    }

    fn start(mut inner: Inner, roles: AraRoles) -> Res<Self> {
        let ops = inner.ops();
        ops.begin_editing()?;
        let made = ops.create_musical_context(&AraMusicalContext {
            name: "Song".to_owned(),
            order_index: 0,
            color: None,
        });
        let ended = ops.end_editing();
        let context = made?;
        ended?;
        Ok(Self {
            inner: Some(inner),
            roles,
            context,
            sequences: HashMap::new(),
            sources: HashMap::new(),
            parked_sources: HashMap::new(),
            parked_modifications: HashMap::new(),
            parked_order: Vec::new(),
            modifications: HashMap::new(),
            clips: HashMap::new(),
            timeline: None,
        })
    }

    fn ops(&mut self) -> Res<&mut dyn Ops> {
        self.inner
            .as_mut()
            .map(Inner::ops)
            .ok_or(AraSessionError::Closed)
    }

    /// The roles the instance is bound with.
    #[must_use]
    pub fn roles(&self) -> AraRoles {
        self.roles
    }

    /// Whether the document runs in the sandbox.
    #[must_use]
    pub fn is_sandboxed(&self) -> bool {
        match &self.inner {
            #[cfg(all(windows, feature = "sandbox"))]
            Some(Inner::Sandbox(_)) => true,
            _ => false,
        }
    }

    /// Whether the instance has the editor view role (the plug-in's own editor shows the
    /// document and follows [`Self::set_selection`]). The window is opened through the
    /// instance's controller like any plug-in editor; nothing else is needed from the session.
    #[must_use]
    pub fn has_editor_view(&self) -> bool {
        self.roles.contains(AraRoles::EDITOR_VIEW)
    }

    /// Whether the session is open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.inner.is_some()
    }

    /// Whether the instance renders now (is prepared for processing): adding and removing
    /// clips is refused meanwhile.
    ///
    /// # Errors
    /// [`AraSessionError::Closed`] or the sandbox's failure.
    pub fn renders(&mut self) -> Res<bool> {
        self.ops()?.renders()
    }

    /// The playback region ids of the session's clips (unordered).
    pub fn clip_ids(&self) -> impl Iterator<Item = &str> {
        self.clips.keys().map(String::as_str)
    }

    /// The live object of a clip's playback region.
    #[must_use]
    pub fn region_object(&self, playback_region_id: &str) -> Option<AraObjectId> {
        self.clips.get(playback_region_id).map(|c| c.region)
    }

    /// The live object of an audio source.
    #[must_use]
    pub fn source_object(&self, audio_source_id: &str) -> Option<AraObjectId> {
        self.sources.get(audio_source_id).copied()
    }

    /// The live object of an audio modification.
    #[must_use]
    pub fn modification_object(&self, audio_modification_id: &str) -> Option<AraObjectId> {
        self.modifications.get(audio_modification_id).map(|m| m.0)
    }

    /// The live object of the region sequence of project track `key`.
    #[must_use]
    pub fn sequence_object(&self, key: u64) -> Option<AraObjectId> {
        self.sequences.get(&key).map(|s| s.id)
    }

    /// The document itself, for the content readers (see [`AraBackend`]).
    pub fn backend_mut(&mut self) -> Option<AraBackend<'_>> {
        match self.inner.as_mut()? {
            Inner::Local(l) => Some(AraBackend::InProcess(&mut l.doc)),
            #[cfg(all(windows, feature = "sandbox"))]
            Inner::Sandbox(s) => Some(AraBackend::Sandboxed(s)),
        }
    }

    // Clip edits -----------------------------------------------------------------------------

    fn check_playback_change(&mut self) -> Res<()> {
        if self.roles.contains(AraRoles::PLAYBACK_RENDERER) && self.ops()?.renders()? {
            return Err(AraSessionError::Rendering);
        }
        Ok(())
    }

    /// Adds a clip: one editing cycle that makes what is new of its sequence, audio source,
    /// audio modification and playback region, then adds the region to the playback renderer
    /// (and the editor renderer, when the instance has that role).
    ///
    /// # Errors
    /// [`AraSessionError::Rendering`] while the instance renders (nothing changed),
    /// [`AraSessionError::DuplicateClip`], [`AraSessionError::MissingSource`],
    /// [`AraSessionError::Mismatch`], and the document's errors. A failed add leaves the
    /// session as it was.
    ///
    /// A source or modification id that went into the undo history when its last clip was
    /// removed is taken back (reactivated, source first), so the plug-in's edits on it return
    /// with an undo of the removal.
    pub fn add_clip(&mut self, clip: AraClipAdd) -> Res<()> {
        self.add_clip_with(clip, None)
    }

    /// Adds a clip whose modification id is new as a copy of the live modification
    /// `from_modification` of the same audio source (`cloneAudioModification`): the plug-in
    /// copies its edits, later edits of either stay apart (a "make unique" duplicate). A clip
    /// that shares the modification id of another needs no clone: use [`Self::add_clip`].
    ///
    /// # Errors
    /// Those of [`Self::add_clip`]; [`AraSessionError::Mismatch`] when the clip's modification
    /// id is not new, or `from_modification` is not a live modification of the clip's source.
    pub fn add_clip_cloned(&mut self, clip: AraClipAdd, from_modification: &str) -> Res<()> {
        self.add_clip_with(clip, Some(from_modification))
    }

    fn add_clip_with(&mut self, clip: AraClipAdd, clone_from: Option<&str>) -> Res<()> {
        self.check_playback_change()?;
        self.ops()?.begin_editing()?;
        let mut made = Vec::new();
        let built = self.build_clip(&clip, clone_from, &mut made);
        if built.is_err() {
            self.take_back(made);
        }
        let ended = self.ops()?.end_editing();
        built?;
        ended?;
        self.render_clip(&clip.ids.playback_region_id)
    }

    /// Makes what the clip needs inside the open editing cycle and records it.
    fn build_clip(
        &mut self,
        clip: &AraClipAdd,
        clone_from: Option<&str>,
        made: &mut Vec<Made>,
    ) -> Res<()> {
        let ids = &clip.ids;
        let place = &clip.placement;
        if self.clips.contains_key(&ids.playback_region_id) {
            return Err(AraSessionError::DuplicateClip(
                ids.playback_region_id.clone(),
            ));
        }
        let clone_from = match clone_from {
            None => None,
            Some(from) => {
                let new_id = &ids.audio_modification_id;
                if self.modifications.contains_key(new_id)
                    || self.parked_modifications.contains_key(new_id)
                {
                    return Err(AraSessionError::Mismatch(format!(
                        "modification {new_id} exists; a clone needs a new id"
                    )));
                }
                match self.modifications.get(from) {
                    Some((object, owner)) if *owner == ids.audio_source_id => Some(*object),
                    _ => {
                        return Err(AraSessionError::Mismatch(format!(
                            "{from} is not a live modification of audio source {}",
                            ids.audio_source_id
                        )));
                    }
                }
            }
        };
        // Sequence: made, or updated when the track's name or order changed.
        let spec = &place.sequence;
        let seq = AraRegionSequence {
            name: spec.name.clone(),
            order_index: spec.order_index,
            musical_context: self.context,
            color: None,
        };
        match self.sequences.get(&spec.key).cloned() {
            Some(old) => {
                if old.name != spec.name || old.order_index != spec.order_index {
                    self.ops()?.update_region_sequence(old.id, &seq)?;
                    if let Some(e) = self.sequences.get_mut(&spec.key) {
                        e.name.clone_from(&spec.name);
                        e.order_index = spec.order_index;
                    }
                }
            }
            None => {
                let id = self.ops()?.create_region_sequence(&seq)?;
                self.sequences.insert(
                    spec.key,
                    SeqEntry {
                        id,
                        name: spec.name.clone(),
                        order_index: spec.order_index,
                        in_editor: false,
                    },
                );
                made.push(Made::Sequence(spec.key));
            }
        }
        // Audio source.
        // From the undo history: the source comes back before its modification.
        if let Some(id) = self.parked_sources.get(&ids.audio_source_id).copied() {
            self.ops()?.deactivate(id, false)?;
            self.parked_sources.remove(&ids.audio_source_id);
            self.sources.insert(ids.audio_source_id.clone(), id);
            made.push(Made::SourceBack(ids.audio_source_id.clone()));
        }
        let source = match self.sources.get(&ids.audio_source_id) {
            Some(id) => *id,
            None => {
                let given = clip
                    .source
                    .as_ref()
                    .ok_or_else(|| AraSessionError::MissingSource(ids.audio_source_id.clone()))?;
                let info = AraAudioSourceInfo {
                    name: given.name.clone(),
                    persistent_id: ids.audio_source_id.clone(),
                    sample_count: given.sample_count,
                    sample_rate: given.sample_rate,
                    channel_count: given.channel_count,
                    merits_64_bit_samples: given.merits_64_bit_samples,
                };
                let id = self
                    .ops()?
                    .create_audio_source(&info, Arc::clone(&given.samples))?;
                self.sources.insert(ids.audio_source_id.clone(), id);
                made.push(Made::Source(ids.audio_source_id.clone()));
                self.ops()?.enable_samples(id)?;
                id
            }
        };
        // Audio modification.
        if let Some((id, owner)) = self
            .parked_modifications
            .get(&ids.audio_modification_id)
            .cloned()
        {
            if owner != ids.audio_source_id {
                return Err(AraSessionError::Mismatch(format!(
                    "modification {} belongs to another audio source",
                    ids.audio_modification_id
                )));
            }
            self.ops()?.deactivate(id, false)?;
            self.unpark_modification(&ids.audio_modification_id);
            self.modifications
                .insert(ids.audio_modification_id.clone(), (id, owner));
            made.push(Made::ModificationBack(ids.audio_modification_id.clone()));
        }
        let modification = match self.modifications.get(&ids.audio_modification_id) {
            Some((id, owner)) if *owner == ids.audio_source_id => *id,
            Some(_) => {
                return Err(AraSessionError::Mismatch(format!(
                    "modification {} belongs to another audio source",
                    ids.audio_modification_id
                )));
            }
            None => {
                let new = AraAudioModification {
                    name: None,
                    persistent_id: ids.audio_modification_id.clone(),
                };
                let id = match clone_from {
                    Some(from) => self.ops()?.clone_modification(from, &new)?,
                    None => self.ops()?.create_audio_modification(source, &new)?,
                };
                self.modifications.insert(
                    ids.audio_modification_id.clone(),
                    (id, ids.audio_source_id.clone()),
                );
                made.push(Made::Modification(ids.audio_modification_id.clone()));
                id
            }
        };
        // Playback region.
        let sequence = self.sequences[&spec.key].id;
        let region = self
            .ops()?
            .create_playback_region(modification, &region_props(place, sequence))?;
        self.clips.insert(
            ids.playback_region_id.clone(),
            ClipEntry {
                region,
                source: ids.audio_source_id.clone(),
                modification: ids.audio_modification_id.clone(),
                placement: place.clone(),
                in_playback: false,
                in_editor: false,
            },
        );
        made.push(Made::Clip(ids.playback_region_id.clone()));
        Ok(())
    }

    /// Destroys what a failed edit made, newest first (inside the open cycle).
    fn take_back(&mut self, made: Vec<Made>) {
        for item in made.into_iter().rev() {
            let id = match item {
                Made::Clip(k) => self.clips.remove(&k).map(|c| c.region),
                Made::Modification(k) => self.modifications.remove(&k).map(|m| m.0),
                Made::Source(k) => self.sources.remove(&k),
                Made::Sequence(k) => self.sequences.remove(&k).map(|s| s.id),
                Made::ModificationBack(k) => {
                    if let Some((id, owner)) = self.modifications.remove(&k) {
                        // Best effort: a failed park destroys the object itself.
                        let _ = self.park_modification(k, id, owner);
                    }
                    None
                }
                Made::SourceBack(k) => {
                    if let Some(id) = self.sources.remove(&k) {
                        let _ = self.park_source(k, id);
                    }
                    None
                }
            };
            if let (Some(id), Ok(ops)) = (id, self.ops()) {
                let _ = ops.destroy_object(id);
            }
        }
    }

    /// Adds a made clip's region to the renderers its roles name; a failure removes the clip.
    fn render_clip(&mut self, key: &str) -> Res<()> {
        let Some(region) = self.clips.get(key).map(|c| c.region) else {
            return Err(AraSessionError::UnknownClip(key.to_owned()));
        };
        let roles = self.roles;
        let mut result = Ok(());
        if roles.contains(AraRoles::PLAYBACK_RENDERER) {
            result = self.ops()?.add_to_renderer(AraRenderer::Playback, region);
            if result.is_ok()
                && let Some(c) = self.clips.get_mut(key)
            {
                c.in_playback = true;
            }
        }
        if result.is_ok() && roles.contains(AraRoles::EDITOR_RENDERER) {
            result = self.sync_editor_sequences();
            if result.is_ok() {
                result = self.ops()?.add_to_renderer(AraRenderer::Editor, region);
            }
            if result.is_ok()
                && let Some(c) = self.clips.get_mut(key)
            {
                c.in_editor = true;
            }
        }
        if let Err(e) = result {
            let _ = self.remove_clip(key);
            return Err(e);
        }
        Ok(())
    }

    /// Adds every region sequence the editor renderer does not hold yet (the editor renderer
    /// takes the sequences as well as the regions, so that auditioning in the plug-in's editor
    /// sees the tracks). Does nothing without the editor renderer role.
    fn sync_editor_sequences(&mut self) -> Res<()> {
        if !self.roles.contains(AraRoles::EDITOR_RENDERER) {
            return Ok(());
        }
        let mut pending: Vec<(u64, AraObjectId)> = self
            .sequences
            .iter()
            .filter(|(_, e)| !e.in_editor)
            .map(|(k, e)| (*k, e.id))
            .collect();
        pending.sort_unstable_by_key(|(k, _)| *k);
        for (key, id) in pending {
            self.ops()?.add_to_renderer(AraRenderer::Editor, id)?;
            if let Some(e) = self.sequences.get_mut(&key) {
                e.in_editor = true;
            }
        }
        Ok(())
    }

    /// Moves a clip on the timeline (and into another track when `sequence` names one).
    /// A model update: allowed while the instance renders.
    ///
    /// # Errors
    /// [`AraSessionError::UnknownClip`] and the document's errors.
    pub fn move_clip(
        &mut self,
        playback_region_id: &str,
        start_in_playback: f64,
        sequence: Option<AraSequenceSpec>,
    ) -> Res<()> {
        let mut placement = self.placement(playback_region_id)?;
        placement.timing.start_in_playback = start_in_playback;
        if let Some(s) = sequence {
            placement.sequence = s;
        }
        self.update_clip(playback_region_id, placement)
    }

    /// Trims a clip: the part of the source it plays and where and how long it plays.
    /// A model update: allowed while the instance renders.
    ///
    /// # Errors
    /// [`AraSessionError::UnknownClip`] and the document's errors.
    pub fn trim_clip(&mut self, playback_region_id: &str, timing: AraClipTiming) -> Res<()> {
        let mut placement = self.placement(playback_region_id)?;
        placement.timing = timing;
        self.update_clip(playback_region_id, placement)
    }

    fn placement(&self, key: &str) -> Res<AraClipPlacement> {
        self.clips
            .get(key)
            .map(|c| c.placement.clone())
            .ok_or_else(|| AraSessionError::UnknownClip(key.to_owned()))
    }

    fn update_clip(&mut self, key: &str, placement: AraClipPlacement) -> Res<()> {
        self.ops()?.begin_editing()?;
        let mut made = Vec::new();
        let done = self.update_in_cycle(key, &placement, &mut made);
        if done.is_err() {
            self.take_back(made);
        }
        let ended = self.ops()?.end_editing();
        done?;
        ended?;
        self.sync_editor_sequences()
    }

    fn update_in_cycle(
        &mut self,
        key: &str,
        placement: &AraClipPlacement,
        made: &mut Vec<Made>,
    ) -> Res<()> {
        let spec = &placement.sequence;
        let old_key = self.placement(key)?.sequence.key;
        let seq = AraRegionSequence {
            name: spec.name.clone(),
            order_index: spec.order_index,
            musical_context: self.context,
            color: None,
        };
        match self.sequences.get(&spec.key).cloned() {
            Some(old) => {
                if old.name != spec.name || old.order_index != spec.order_index {
                    self.ops()?.update_region_sequence(old.id, &seq)?;
                    if let Some(e) = self.sequences.get_mut(&spec.key) {
                        e.name.clone_from(&spec.name);
                        e.order_index = spec.order_index;
                    }
                }
            }
            None => {
                let id = self.ops()?.create_region_sequence(&seq)?;
                self.sequences.insert(
                    spec.key,
                    SeqEntry {
                        id,
                        name: spec.name.clone(),
                        order_index: spec.order_index,
                        in_editor: false,
                    },
                );
                made.push(Made::Sequence(spec.key));
            }
        }
        let region = self.clips[key].region;
        let sequence = self.sequences[&spec.key].id;
        self.ops()?
            .update_playback_region(region, &region_props(placement, sequence))?;
        if let Some(c) = self.clips.get_mut(key) {
            c.placement = placement.clone();
        }
        if old_key != spec.key {
            self.drop_unused()?;
        }
        Ok(())
    }

    /// Removes a clip: takes its region out of the renderers, then one editing cycle destroys
    /// the region and whatever of its modification, source and sequence no other clip uses.
    ///
    /// # Errors
    /// [`AraSessionError::Rendering`] while the instance renders (nothing changed),
    /// [`AraSessionError::UnknownClip`] and the document's errors.
    pub fn remove_clip(&mut self, playback_region_id: &str) -> Res<()> {
        let Some(clip) = self.clips.get(playback_region_id).cloned() else {
            return Err(AraSessionError::UnknownClip(playback_region_id.to_owned()));
        };
        if clip.in_playback {
            self.check_playback_change()?;
            self.ops()?
                .remove_from_renderer(AraRenderer::Playback, clip.region)?;
        }
        if clip.in_editor {
            self.ops()?
                .remove_from_renderer(AraRenderer::Editor, clip.region)?;
        }
        self.clips.remove(playback_region_id);
        self.ops()?.begin_editing()?;
        let mut first = self.ops()?.destroy_object(clip.region).err();
        if let Err(e) = self.drop_unused()
            && first.is_none()
        {
            first = Some(e);
        }
        let ended = self.ops()?.end_editing();
        match first {
            Some(e) => Err(e),
            None => ended,
        }
    }

    /// Destroys the modifications, sources and sequences no clip uses (inside a cycle).
    fn drop_unused(&mut self) -> Res<()> {
        let used_mods: Vec<&str> = self
            .clips
            .values()
            .map(|c| c.modification.as_str())
            .collect();
        let unused_mods: Vec<String> = self
            .modifications
            .keys()
            .filter(|k| !used_mods.contains(&k.as_str()))
            .cloned()
            .collect();
        let used_sources: Vec<&str> = self.clips.values().map(|c| c.source.as_str()).collect();
        let unused_sources: Vec<String> = self
            .sources
            .keys()
            .filter(|k| !used_sources.contains(&k.as_str()))
            .cloned()
            .collect();
        let used_seqs: Vec<u64> = self
            .clips
            .values()
            .map(|c| c.placement.sequence.key)
            .collect();
        let unused_seqs: Vec<u64> = self
            .sequences
            .keys()
            .filter(|k| !used_seqs.contains(k))
            .copied()
            .collect();
        let mut first = None;
        let mut note = |r: Res<()>| {
            if let Err(e) = r
                && first.is_none()
            {
                first = Some(e);
            }
        };
        // Modifications and sources keep the plug-in's edits: they go into the undo history
        // (modifications first, the SDK's order) instead of being destroyed.
        for k in unused_mods {
            if let Some((id, owner)) = self.modifications.remove(&k) {
                note(self.park_modification(k, id, owner));
            }
        }
        for k in unused_sources {
            if let Some(id) = self.sources.remove(&k) {
                note(self.park_source(k, id));
            }
        }
        note(self.trim_undo_history(ARA_UNDO_HISTORY_LIMIT));
        for k in unused_seqs {
            if let Some(s) = self.sequences.remove(&k) {
                if s.in_editor {
                    note(self.ops()?.remove_from_renderer(AraRenderer::Editor, s.id));
                }
                note(self.ops()?.destroy_object(s.id));
            }
        }
        first.map_or(Ok(()), Err)
    }

    // Undo history -------------------------------------------------------------------------------

    /// Deactivates an unused modification into the undo history (inside a cycle). When the
    /// plug-in refuses, the modification is destroyed as before.
    fn park_modification(&mut self, key: String, id: AraObjectId, owner: String) -> Res<()> {
        match self.ops()?.deactivate(id, true) {
            Ok(()) => {
                self.parked_order.push(key.clone());
                self.parked_modifications.insert(key, (id, owner));
                Ok(())
            }
            Err(e) => {
                let _ = self.ops()?.destroy_object(id);
                Err(e)
            }
        }
    }

    /// Deactivates an unused source into the undo history (inside a cycle; its modifications
    /// are parked already). When the plug-in refuses, it is destroyed with its parked
    /// modifications.
    fn park_source(&mut self, key: String, id: AraObjectId) -> Res<()> {
        match self.ops()?.deactivate(id, true) {
            Ok(()) => {
                self.parked_sources.insert(key, id);
                Ok(())
            }
            Err(e) => {
                let children: Vec<String> = self
                    .parked_modifications
                    .iter()
                    .filter(|(_, (_, owner))| *owner == key)
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in children {
                    if let Some((m, _)) = self.unpark_modification(&k) {
                        let _ = self.ops()?.destroy_object(m);
                    }
                }
                let _ = self.ops()?.destroy_object(id);
                Err(e)
            }
        }
    }

    fn unpark_modification(&mut self, key: &str) -> Option<(AraObjectId, String)> {
        self.parked_order.retain(|k| k != key);
        self.parked_modifications.remove(key)
    }

    /// Destroys the oldest parked modifications beyond `keep`, and a parked source once none
    /// of its modifications is left (inside a cycle).
    fn trim_undo_history(&mut self, keep: usize) -> Res<()> {
        let mut first = None;
        while self.parked_order.len() > keep {
            let key = self.parked_order[0].clone();
            let Some((id, owner)) = self.unpark_modification(&key) else {
                continue;
            };
            if let Err(e) = self.ops()?.destroy_object(id)
                && first.is_none()
            {
                first = Some(e);
            }
            let orphan = !self.sources.contains_key(&owner)
                && !self.parked_modifications.values().any(|(_, o)| *o == owner);
            if orphan
                && let Some(source) = self.parked_sources.remove(&owner)
                && let Err(e) = self.ops()?.destroy_object(source)
                && first.is_none()
            {
                first = Some(e);
            }
        }
        if keep == 0 {
            // Sources parked without any modification left (all evicted earlier).
            let sources: Vec<AraObjectId> = self.parked_sources.drain().map(|(_, id)| id).collect();
            for id in sources {
                if let Err(e) = self.ops()?.destroy_object(id)
                    && first.is_none()
                {
                    first = Some(e);
                }
            }
        }
        first.map_or(Ok(()), Err)
    }

    /// What the undo history holds: (audio sources, audio modifications) that no clip uses and
    /// that wait, deactivated, for an undo to bring their clips back.
    pub fn undo_history(&self) -> (usize, usize) {
        (self.parked_sources.len(), self.parked_modifications.len())
    }

    /// Whether the audio modification `id` waits in the undo history.
    pub fn in_undo_history(&self, audio_modification_id: &str) -> bool {
        self.parked_modifications
            .contains_key(audio_modification_id)
    }

    /// Destroys everything in the undo history (one editing cycle): call when the
    /// application's undo history is cleared. Parked objects are also archived by
    /// [`Self::save`]; a restore ignores archived states that have no object.
    ///
    /// # Errors
    /// The document's errors (the session forgets the objects anyway).
    pub fn purge_undo_history(&mut self) -> Res<()> {
        if self.parked_order.is_empty() && self.parked_sources.is_empty() {
            return Ok(());
        }
        self.ops()?.begin_editing()?;
        let purged = self.trim_undo_history(0);
        let ended = self.ops()?.end_editing();
        purged?;
        ended
    }

    // Selection --------------------------------------------------------------------------------

    /// Tells the editor view what the user selected: clips (by playback region id), tracks (by
    /// key) and a time range (start, duration in seconds). Needs the editor view role.
    ///
    /// # Errors
    /// [`AraSessionError::UnknownClip`] and the document's errors (a binding without the role).
    pub fn set_selection(
        &mut self,
        clips: &[&str],
        sequences: &[u64],
        time_range: Option<(f64, f64)>,
    ) -> Res<()> {
        let regions = clips
            .iter()
            .map(|k| {
                self.region_object(k)
                    .ok_or_else(|| AraSessionError::UnknownClip((*k).to_owned()))
            })
            .collect::<Res<Vec<_>>>()?;
        let sequences: Vec<AraObjectId> = sequences
            .iter()
            .filter_map(|k| self.sequence_object(*k))
            .collect();
        self.ops()?
            .notify_selection(&regions, &sequences, time_range)
    }

    /// Tells the editor view which tracks are hidden in the arrangement.
    ///
    /// # Errors
    /// The document's errors.
    pub fn set_hidden_sequences(&mut self, sequences: &[u64]) -> Res<()> {
        let ids: Vec<AraObjectId> = sequences
            .iter()
            .filter_map(|k| self.sequence_object(*k))
            .collect();
        self.ops()?.notify_hidden_sequences(&ids)
    }

    // Project file -------------------------------------------------------------------------------

    /// The document archive for the project file: `factory_id`, `archive_id`, the host's
    /// envelope `archive_version` and the plug-in's bytes (the
    /// project format's `AraArchive`). Refused by the document while an editing cycle is open,
    /// which never lasts beyond a session call.
    ///
    /// # Errors
    /// The document's errors.
    pub fn save(&mut self) -> Res<AraArchiveBytes> {
        self.ops()?.store_archive()
    }

    /// Opens a project: makes every clip of `clips` (the project's `ara_regions` joined with its
    /// audio clips) in one editing cycle, restores `archive` into that graph in the same cycle,
    /// then adds the regions to the renderers. `archive` is `None` for a slot that has none
    /// saved. The clips keep the ids they were saved with, so the plug-in finds its data again.
    ///
    /// # Errors
    /// [`AraSessionError::NotEmpty`] when the session holds clips, [`AraSessionError::Rendering`],
    /// the document's archive refusals (foreign factory, foreign archive id, unknown envelope
    /// version) and the other errors of [`Self::add_clip`]. A failed restore leaves the session
    /// empty.
    pub fn restore(
        &mut self,
        archive: Option<&AraArchiveBytes>,
        clips: Vec<AraClipAdd>,
    ) -> Res<()> {
        if !self.clips.is_empty() {
            return Err(AraSessionError::NotEmpty);
        }
        self.check_playback_change()?;
        // The restored graph is the project's: nothing of an earlier undo history stays.
        self.purge_undo_history()?;
        self.ops()?.begin_editing()?;
        let mut made = Vec::new();
        let mut result = Ok(());
        for clip in &clips {
            result = self.build_clip(clip, None, &mut made);
            if result.is_err() {
                break;
            }
        }
        if result.is_ok()
            && let Some(archive) = archive
        {
            result = self.ops()?.restore_archive(archive);
        }
        if result.is_ok()
            && let Some((tempo, bars)) = self.timeline.clone()
        {
            // The plug-in reads the host's timeline again after it restored its data.
            let context = self.context;
            result = self.ops()?.set_timeline(context, &tempo, &bars);
        }
        if result.is_err() {
            self.take_back(made);
        }
        let ended = self.ops()?.end_editing();
        result?;
        ended?;
        for clip in &clips {
            self.render_clip(&clip.ids.playback_region_id)?;
        }
        Ok(())
    }

    // Timeline -----------------------------------------------------------------------------------

    /// Gives the plug-in the song's tempo map and bar signatures (the host's content of the
    /// musical context: it reads them through its content access interface, tempo entries and
    /// bar signatures) and tells it they changed, in one editing cycle. Replaces what was set
    /// before; two empty lists take the content away. Allowed while the instance renders (a
    /// model update). The session keeps the last timeline and announces it again after
    /// [`Self::restore`].
    ///
    /// `tempo`: sync points (seconds, quarter notes), strictly increasing in both, at least two
    /// when not empty (the tempo between two is the slope; the first and last extend outwards).
    /// `bars`: signature changes with a positive numerator, a power-of-two denominator and a
    /// strictly increasing position in quarter notes; the first one is bar 1. Bars need a tempo
    /// map.
    ///
    /// # Errors
    /// [`AraSessionError::Timeline`] for a list that breaks those rules (nothing changed), the
    /// document's errors otherwise (the previous timeline stays).
    pub fn set_timeline(&mut self, tempo: &[AraTempoEntry], bars: &[AraBarSignature]) -> Res<()> {
        validate_timeline(tempo, bars).map_err(AraSessionError::Timeline)?;
        let context = self.context;
        self.ops()?.begin_editing()?;
        let set = self.ops()?.set_timeline(context, tempo, bars);
        let ended = self.ops()?.end_editing();
        set?;
        ended?;
        self.timeline = Some((tempo.to_vec(), bars.to_vec()));
        Ok(())
    }

    /// The last timeline given with [`Self::set_timeline`] (tempo entries, bar signatures).
    #[must_use]
    pub fn timeline(&self) -> Option<(&[AraTempoEntry], &[AraBarSignature])> {
        self.timeline
            .as_ref()
            .map(|(t, b)| (t.as_slice(), b.as_slice()))
    }

    // Content ------------------------------------------------------------------------------------

    /// Renames the document (the project was renamed).
    ///
    /// # Errors
    /// The document's errors.
    pub fn rename_document(&mut self, name: &str) -> Res<()> {
        self.ops()?.rename(name)
    }

    /// Asks the plug-in to announce its model updates and returns the content changes it
    /// announced since the last call (oldest first). Call from the main thread's idle tick,
    /// never inside a session edit.
    ///
    /// # Errors
    /// The document's errors.
    pub fn poll_content_changes(&mut self) -> Res<Vec<AraContentChange>> {
        let ops = self.ops()?;
        ops.notify_model_updates()?;
        ops.take_content_changes()
    }

    /// The analysis progress the plug-in reported since the last call.
    ///
    /// # Errors
    /// The document's errors.
    pub fn poll_analysis_progress(&mut self) -> Res<Vec<super::AraAnalysisProgress>> {
        self.ops()?.take_analysis_progress()
    }

    /// `AraDocument::content_available`.
    ///
    /// # Errors
    /// The document's errors.
    pub fn content_available(
        &mut self,
        target: AraContentTarget,
        content_type: AraContentType,
    ) -> Res<bool> {
        self.ops()?.content_available(target, content_type)
    }

    /// `AraDocument::content_grade`.
    ///
    /// # Errors
    /// The document's errors.
    pub fn content_grade(
        &mut self,
        target: AraContentTarget,
        content_type: AraContentType,
    ) -> Res<AraContentGrade> {
        self.ops()?.content_grade(target, content_type)
    }

    /// Asks the plug-in to analyse `source` for `types` (`requestAudioSourceContentAnalysis`).
    /// `types` must be a non-empty subset of the factory's analyzeable content types.
    ///
    /// # Errors
    /// The document's errors (an empty list, a type the plug-in cannot analyse, an unknown or
    /// deactivated source).
    pub fn request_analysis(&mut self, source: AraObjectId, types: &[AraContentType]) -> Res<()> {
        self.ops()?.request_analysis(source, types)
    }

    /// Whether the plug-in's analysis of `source` for `content_type` is still incomplete
    /// (`isAudioSourceContentAnalysisIncomplete`).
    ///
    /// # Errors
    /// The document's errors.
    pub fn analysis_incomplete(
        &mut self,
        source: AraObjectId,
        content_type: AraContentType,
    ) -> Res<bool> {
        self.ops()?.analysis_incomplete(source, content_type)
    }

    /// `AraDocument::read_content`.
    ///
    /// # Errors
    /// The document's errors; [`AraSessionError::content_unavailable`] says "none of this type".
    pub fn read_content(
        &mut self,
        target: AraContentTarget,
        content_type: AraContentType,
        range: Option<AraContentRange>,
    ) -> Res<AraContentRead> {
        self.ops()?.read_content(target, content_type, range)
    }

    // Close --------------------------------------------------------------------------------------

    /// Closes the session in the SDK's order: every region out of the renderers, the instance
    /// unbound, then the document destroyed with its model. The plug-in instance itself stays
    /// with its owner (drop it after this call). Idempotent.
    ///
    /// # Errors
    /// [`AraSessionError::Rendering`] while the instance renders with clips in its playback
    /// renderer (the session stays open: release the instance and call again). The document's
    /// errors otherwise; the session is closed anyway.
    pub fn close(&mut self) -> Res<()> {
        if self.inner.is_none() {
            return Ok(());
        }
        if self.clips.values().any(|c| c.in_playback) {
            self.check_playback_change()?;
        }
        let mut first = None;
        let mut note = |r: Res<()>| {
            if let Err(e) = r
                && first.is_none()
            {
                first = Some(e);
            }
        };
        let regions: Vec<(AraObjectId, bool, bool)> = self
            .clips
            .values()
            .map(|c| (c.region, c.in_playback, c.in_editor))
            .collect();
        let sequences: Vec<AraObjectId> = self
            .sequences
            .values()
            .filter(|e| e.in_editor)
            .map(|e| e.id)
            .collect();
        if let Some(inner) = self.inner.as_mut() {
            let ops = inner.ops();
            for id in sequences {
                note(ops.remove_from_renderer(AraRenderer::Editor, id));
            }
            for (region, playback, editor) in regions {
                if playback {
                    note(ops.remove_from_renderer(AraRenderer::Playback, region));
                }
                if editor {
                    note(ops.remove_from_renderer(AraRenderer::Editor, region));
                }
            }
            note(ops.unbind());
        }
        self.clips.clear();
        self.sequences.clear();
        self.sources.clear();
        self.modifications.clear();
        self.parked_sources.clear();
        self.parked_modifications.clear();
        self.parked_order.clear();
        // Destroy: the document drops its model (children first) and its controller; the
        // sandbox is told to do the same.
        match self.inner.take() {
            Some(Inner::Local(local)) => drop(local),
            #[cfg(all(windows, feature = "sandbox"))]
            Some(Inner::Sandbox(mut ara)) => {
                note(ara.destroy_document().map_err(AraSessionError::from));
            }
            None => {}
        }
        first.map_or(Ok(()), Err)
    }
}

impl Drop for AraSession {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn region_props(place: &AraClipPlacement, sequence: AraObjectId) -> AraPlaybackRegion {
    AraPlaybackRegion {
        transformation_flags: place.transformation_flags,
        start_in_modification: place.timing.start_in_modification,
        duration_in_modification: place.timing.duration_in_modification,
        start_in_playback: place.timing.start_in_playback,
        duration_in_playback: place.timing.duration_in_playback,
        region_sequence: sequence,
        name: place.name.clone(),
        color: None,
    }
}
