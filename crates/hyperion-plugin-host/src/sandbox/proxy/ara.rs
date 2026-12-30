//! The application side of the ARA document in the sandbox: a typed handle that mirrors the in-process [`crate::ara::AraDocument`] calls on
//! the document the sandbox process holds for its one instance.
//!
//! Main thread only (the handle is neither `Send` nor `Sync`, as the in-process document is
//! not). Nothing here touches the audio path: every call is one control message, and the
//! processor half of the instance is not involved.

use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use super::stream::{AraSampleProvider, SampleBridge};
use super::{KillCause, Reply, Request, SandboxedFormat, Shared, halves};
use crate::ara::{
    ARCHIVE_VERSION, AraAnalysisProgress, AraArchiveBytes, AraAudioModification,
    AraAudioSourceInfo, AraBarSignature, AraContentChange, AraContentGrade, AraContentRange,
    AraContentRead, AraContentTarget, AraContentType, AraMusicalContext, AraObjectId,
    AraPlaybackRegion, AraRegionSequence, AraRenderer, AraRestoreFilter, AraRoles, AraStoreFilter,
    AraTempoEntry,
};
use crate::sandbox::wire::{AraReply, AraRequest, AraSamples, AraWireError};
use crate::{InstantiateConfig, PluginDescriptor, PluginError, PluginInstance};

/// What an ARA instance's start needs beyond a plain one, and the typed error it fails with.
#[derive(Debug)]
pub(super) struct AraStart {
    pub(super) name: String,
    pub(super) roles: AraRoles,
    pub(super) error: Option<AraWireError>,
}

impl SandboxedFormat {
    /// [`PluginFormat::instantiate`](crate::PluginFormat::instantiate) for an ARA plug-in bound
    /// to a document called `document_name` with `roles`, the sandbox counterpart of
    /// `Vst3Format::instantiate_ara` and `ClapFormat::instantiate_ara`. The sandbox process
    /// makes the document on the module's ARA factory, then opens the plug-in and binds it
    /// right after it is created and initialized, before it is set up (`bind_vst3` for VST3,
    /// `bind_clap` for CLAP, in the worker). The returned handle drives the document; the
    /// instance's playback renderer does not change while it is prepared for processing.
    /// Main thread.
    ///
    /// # Errors
    /// The error kind of the document when it or the bind refuses (a module without an ARA
    /// factory is [`AraWireError::NoFactory`], unknown role bits [`AraWireError::BadValue`]),
    /// otherwise [`AraWireError::Plugin`] with the reason the sandbox did not open.
    pub fn instantiate_ara(
        &self,
        descriptor: &PluginDescriptor,
        config: &InstantiateConfig,
        document_name: &str,
        roles: AraRoles,
    ) -> Result<(PluginInstance, SandboxAra), AraWireError> {
        if descriptor.format != self.kind {
            return Err(AraWireError::Plugin(PluginError::Unsupported.to_string()));
        }
        let mut start = AraStart {
            name: document_name.to_owned(),
            roles,
            error: None,
        };
        let shared = Shared::start(&self.config, descriptor, config, None, Some(&mut start))
            .map(Arc::new)
            .map_err(|e| start.error.take().unwrap_or_else(|| plugin_error(&e)))?;
        let (processor, controller) = halves(Arc::clone(&shared));
        Ok((
            PluginInstance {
                processor: Box::new(processor),
                controller: Box::new(controller),
            },
            SandboxAra {
                shared,
                roles,
                bridge: None,
                streams: HashMap::new(),
                sample_timeout: DEFAULT_SAMPLE_TIMEOUT,
                _main_thread: PhantomData,
            },
        ))
    }
}

fn millis(d: Duration) -> u32 {
    u32::try_from(d.as_millis()).unwrap_or(u32::MAX)
}

fn plugin_error(e: &PluginError) -> AraWireError {
    AraWireError::Plugin(e.to_string())
}

/// Default time one streamed read may take in the sandbox before the plug-in's call fails
/// ([`SandboxAra::set_sample_read_timeout`]).
const DEFAULT_SAMPLE_TIMEOUT: Duration = Duration::from_secs(5);

/// The ARA document of one sandboxed instance, driven by messages. It keeps the sandbox
/// process alive like the instance's halves do: drop it with them.
pub struct SandboxAra {
    shared: Arc<Shared>,
    roles: AraRoles,
    /// The sample bridge, made with the first streamed source.
    bridge: Option<SampleBridge>,
    /// Source object -> stream of its provider.
    streams: HashMap<usize, u32>,
    sample_timeout: Duration,
    /// Main thread only.
    _main_thread: PhantomData<*const ()>,
}

impl std::fmt::Debug for SandboxAra {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxAra")
            .field("roles", &self.roles)
            .finish_non_exhaustive()
    }
}

impl SandboxAra {
    fn send(&self, request: AraRequest) -> Result<AraReply, AraWireError> {
        match self.shared.call(&Request::Ara(request)) {
            Ok(Reply::Ara(reply)) => Ok(reply),
            Ok(Reply::AraErr(e)) => Err(e),
            Ok(_) => Err(AraWireError::Plugin("unexpected reply".to_owned())),
            Err(e) => Err(plugin_error(&e)),
        }
    }

    fn done(&self, request: AraRequest) -> Result<(), AraWireError> {
        match self.send(request)? {
            AraReply::Done => Ok(()),
            _ => Err(AraWireError::Plugin("unexpected reply".to_owned())),
        }
    }

    fn object(&self, request: AraRequest) -> Result<AraObjectId, AraWireError> {
        match self.send(request)? {
            AraReply::Object(id) => Ok(AraObjectId(id)),
            _ => Err(AraWireError::Plugin("unexpected reply".to_owned())),
        }
    }

    fn flag(&self, request: AraRequest) -> Result<bool, AraWireError> {
        match self.send(request)? {
            AraReply::Flag(flag) => Ok(flag),
            _ => Err(AraWireError::Plugin("unexpected reply".to_owned())),
        }
    }

    /// Process id of the sandbox.
    #[must_use]
    pub fn process_id(&self) -> u32 {
        self.shared.pid
    }

    /// Kills the sandbox process (tests: a harness ends its own workers).
    pub fn kill_process(&self) {
        self.shared.kill(KillCause::Requested, None);
    }

    /// The roles the instance was bound with.
    #[must_use]
    pub fn roles(&self) -> AraRoles {
        self.roles
    }

    /// `AraDocument::begin_editing`.
    pub fn begin_editing(&mut self) -> Result<(), AraWireError> {
        self.done(AraRequest::BeginEditing)
    }

    /// `AraDocument::end_editing`.
    pub fn end_editing(&mut self) -> Result<(), AraWireError> {
        self.done(AraRequest::EndEditing)
    }

    /// `AraDocument::notify_model_updates`.
    pub fn notify_model_updates(&mut self) -> Result<(), AraWireError> {
        self.done(AraRequest::NotifyModelUpdates)
    }

    /// `AraDocument::create_musical_context`.
    pub fn create_musical_context(
        &mut self,
        context: &AraMusicalContext,
    ) -> Result<AraObjectId, AraWireError> {
        self.object(AraRequest::CreateMusicalContext(context.clone()))
    }

    /// `AraDocument::create_region_sequence`.
    pub fn create_region_sequence(
        &mut self,
        sequence: &AraRegionSequence,
    ) -> Result<AraObjectId, AraWireError> {
        self.object(AraRequest::CreateRegionSequence(sequence.clone()))
    }

    /// `AraDocument::create_audio_source`, with the samples the plug-in reads sent whole (the
    /// sandbox cannot read them back from the application).
    pub fn create_audio_source(
        &mut self,
        info: &AraAudioSourceInfo,
        samples: AraSamples,
    ) -> Result<AraObjectId, AraWireError> {
        if matches!(samples, AraSamples::Streamed { .. }) {
            return Err(AraWireError::BadValue(
                "streamed sources are made with create_audio_source_streamed".to_owned(),
            ));
        }
        self.object(AraRequest::CreateAudioSource {
            info: info.clone(),
            samples,
        })
    }

    /// [`Self::create_audio_source`] for a source whose samples `provider` serves while the
    /// plug-in reads them, instead of a copy sent with the creation (use it for sources too
    /// large to copy; small ones stay inline). The provider moves to a thread of the
    /// application and gets the plug-in's reads in chunks (see the sandbox audio note);
    /// `info.channel_count` is the channel count and `info.sample_count` bounds the reads. A read
    /// that gets no answer within [`Self::set_sample_read_timeout`], whose provider fails, or that
    /// meets a closed bridge, fails in the plug-in (`readAudioSamples` returns false and the
    /// buffers are zero).
    ///
    /// # Errors
    /// [`AraWireError::BadValue`] for a channel count the bridge does not carry (0 or more than
    /// 64) or a negative sample count; the document's errors otherwise.
    pub fn create_audio_source_streamed(
        &mut self,
        info: &AraAudioSourceInfo,
        provider: Box<dyn AraSampleProvider>,
    ) -> Result<AraObjectId, AraWireError> {
        let bad = |what: &str| AraWireError::BadValue(what.to_owned());
        if info.sample_count < 0 {
            return Err(bad("audio source sample count is negative"));
        }
        let io = |e: std::io::Error| AraWireError::Plugin(format!("sample bridge: {e}"));
        if self.bridge.is_none() {
            let (bridge, requests, replies) =
                SampleBridge::open(self.shared.process).map_err(io)?;
            self.done(AraRequest::AttachSampleBridge {
                requests,
                replies,
                timeout_ms: millis(self.sample_timeout),
            })?;
            self.bridge = Some(bridge);
        }
        let bridge = self
            .bridge
            .as_mut()
            .ok_or_else(|| bad("no sample bridge"))?;
        let stream = bridge
            .register(provider, info.channel_count, info.sample_count)
            .map_err(|_| bad("audio source channel count is not 1 to 64"))?;
        let made = self.object(AraRequest::CreateAudioSource {
            info: info.clone(),
            samples: AraSamples::Streamed {
                channels: info.channel_count,
                stream,
            },
        });
        match made {
            Ok(id) => {
                self.streams.insert(id.0, stream);
                Ok(id)
            }
            Err(e) => {
                if let Some(bridge) = self.bridge.as_mut() {
                    bridge.unregister(stream);
                }
                Err(e)
            }
        }
    }

    /// Sets how long one chunk read of a streamed source may take in the sandbox before the
    /// plug-in's `readAudioSamples` fails (default 5 s, at most about 49 days). Applies to
    /// reads that start after the call.
    pub fn set_sample_read_timeout(&mut self, timeout: Duration) -> Result<(), AraWireError> {
        self.sample_timeout = timeout;
        if self.bridge.is_some() {
            self.done(AraRequest::SetSampleTimeout(millis(timeout)))?;
        }
        Ok(())
    }

    /// `AraDocument::take_content_changes`. The plug-in announces content changes only inside
    /// `notify_model_updates`, in the sandbox, where they are queued; this request drains that
    /// queue and copies the changes across (oldest first, at most
    /// [`crate::ara::MAX_PENDING_NOTICES`] kept between two calls).
    pub fn take_content_changes(&mut self) -> Result<Vec<AraContentChange>, AraWireError> {
        match self.send(AraRequest::TakeContentChanges)? {
            AraReply::ContentChanges(list) => Ok(list),
            _ => Err(AraWireError::Plugin("unexpected reply".to_owned())),
        }
    }

    /// `AraDocument::take_analysis_progress`, drained the same way as
    /// [`Self::take_content_changes`].
    pub fn take_analysis_progress(&mut self) -> Result<Vec<AraAnalysisProgress>, AraWireError> {
        match self.send(AraRequest::TakeAnalysisProgress)? {
            AraReply::AnalysisProgress(list) => Ok(list),
            _ => Err(AraWireError::Plugin("unexpected reply".to_owned())),
        }
    }

    /// `AraDocument::rename`.
    pub fn rename(&mut self, name: &str) -> Result<(), AraWireError> {
        self.done(AraRequest::Rename(name.to_owned()))
    }

    /// `AraDocument::enable_audio_source_samples_access`.
    pub fn enable_audio_source_samples_access(
        &mut self,
        source: AraObjectId,
        enable: bool,
    ) -> Result<(), AraWireError> {
        self.done(AraRequest::EnableSamplesAccess {
            source: source.0,
            enable,
        })
    }

    /// `AraDocument::create_audio_modification`.
    pub fn create_audio_modification(
        &mut self,
        source: AraObjectId,
        modification: &AraAudioModification,
    ) -> Result<AraObjectId, AraWireError> {
        self.object(AraRequest::CreateAudioModification {
            source: source.0,
            modification: modification.clone(),
        })
    }

    /// `AraDocument::create_playback_region`.
    pub fn create_playback_region(
        &mut self,
        modification: AraObjectId,
        region: &AraPlaybackRegion,
    ) -> Result<AraObjectId, AraWireError> {
        self.object(AraRequest::CreatePlaybackRegion {
            modification: modification.0,
            region: region.clone(),
        })
    }

    /// `AraDocument::update_playback_region`.
    pub fn update_playback_region(
        &mut self,
        id: AraObjectId,
        region: &AraPlaybackRegion,
    ) -> Result<(), AraWireError> {
        self.done(AraRequest::UpdatePlaybackRegion {
            id: id.0,
            region: region.clone(),
        })
    }

    /// `AraDocument::update_region_sequence`.
    pub fn update_region_sequence(
        &mut self,
        id: AraObjectId,
        sequence: &AraRegionSequence,
    ) -> Result<(), AraWireError> {
        self.done(AraRequest::UpdateRegionSequence {
            id: id.0,
            sequence: sequence.clone(),
        })
    }

    /// `AraDocument::set_musical_context_timeline` (inside an editing cycle).
    pub fn set_musical_context_timeline(
        &mut self,
        context: AraObjectId,
        tempo: &[AraTempoEntry],
        bars: &[AraBarSignature],
    ) -> Result<(), AraWireError> {
        self.done(AraRequest::SetTimeline {
            context: context.0,
            tempo: tempo.to_vec(),
            bars: bars.to_vec(),
        })
    }

    /// `AraDocument::clone_audio_modification` (inside an editing cycle).
    pub fn clone_audio_modification(
        &mut self,
        from: AraObjectId,
        modification: &AraAudioModification,
    ) -> Result<AraObjectId, AraWireError> {
        self.object(AraRequest::CloneAudioModification {
            from: from.0,
            modification: modification.clone(),
        })
    }

    /// `AraDocument::deactivate_for_undo` (inside an editing cycle).
    pub fn deactivate_for_undo(
        &mut self,
        id: AraObjectId,
        deactivate: bool,
    ) -> Result<(), AraWireError> {
        self.done(AraRequest::DeactivateForUndo {
            id: id.0,
            deactivate,
        })
    }

    /// `AraDocument::request_audio_source_analysis`.
    pub fn request_audio_source_analysis(
        &mut self,
        source: AraObjectId,
        types: &[AraContentType],
    ) -> Result<(), AraWireError> {
        self.done(AraRequest::RequestAnalysis {
            source: source.0,
            types: types.to_vec(),
        })
    }

    /// `AraDocument::audio_source_analysis_incomplete`.
    pub fn audio_source_analysis_incomplete(
        &mut self,
        source: AraObjectId,
        content_type: AraContentType,
    ) -> Result<bool, AraWireError> {
        self.flag(AraRequest::AnalysisIncomplete {
            source: source.0,
            content_type,
        })
    }

    /// `AraDocument::destroy_object`.
    pub fn destroy_object(&mut self, id: AraObjectId) -> Result<(), AraWireError> {
        self.done(AraRequest::DestroyObject(id.0))?;
        if let Some(stream) = self.streams.remove(&id.0)
            && let Some(bridge) = self.bridge.as_mut()
        {
            bridge.unregister(stream);
        }
        Ok(())
    }

    /// `AraDocument::add_to_renderer` on the instance's binding.
    pub fn add_to_renderer(
        &mut self,
        renderer: AraRenderer,
        id: AraObjectId,
    ) -> Result<(), AraWireError> {
        self.done(AraRequest::AddToRenderer(renderer, id.0))
    }

    /// `AraDocument::remove_from_renderer` on the instance's binding.
    pub fn remove_from_renderer(
        &mut self,
        renderer: AraRenderer,
        id: AraObjectId,
    ) -> Result<(), AraWireError> {
        self.done(AraRequest::RemoveFromRenderer(renderer, id.0))
    }

    /// `AraDocument::binding_renders`: whether the instance in the sandbox is prepared for
    /// processing (`false` once unbound or when the sandbox cannot tell).
    pub fn binding_renders(&self) -> Result<bool, AraWireError> {
        self.flag(AraRequest::BindingRenders)
    }

    /// `AraDocument::notify_selection`.
    pub fn notify_selection(
        &mut self,
        regions: &[AraObjectId],
        sequences: &[AraObjectId],
        time_range: Option<(f64, f64)>,
    ) -> Result<(), AraWireError> {
        self.done(AraRequest::NotifySelection {
            regions: regions.iter().map(|id| id.0).collect(),
            sequences: sequences.iter().map(|id| id.0).collect(),
            time_range,
        })
    }

    /// `AraDocument::notify_hidden_sequences`.
    pub fn notify_hidden_sequences(
        &mut self,
        sequences: &[AraObjectId],
    ) -> Result<(), AraWireError> {
        self.done(AraRequest::NotifyHiddenSequences(
            sequences.iter().map(|id| id.0).collect(),
        ))
    }

    /// `AraDocument::unbind`: takes everything back from the renderers and drops the
    /// document's reference on the plug-in object. `true` when the object is gone. Refused
    /// while the instance renders with regions in its playback renderer.
    pub fn unbind(&mut self) -> Result<bool, AraWireError> {
        self.flag(AraRequest::Unbind)
    }

    /// `AraDocument::store`: the plug-in's document archive as `(archive id, bytes)`.
    pub fn store(&mut self) -> Result<(String, Vec<u8>), AraWireError> {
        self.archive(None).map(|a| (a.archive_id, a.data))
    }

    /// `AraDocument::store_archive`: the whole document as the envelope the project file keeps.
    pub fn store_archive(&mut self) -> Result<AraArchiveBytes, AraWireError> {
        self.archive(None)
    }

    /// `AraDocument::store_archive_partial`.
    pub fn store_archive_partial(
        &mut self,
        filter: &AraStoreFilter,
    ) -> Result<AraArchiveBytes, AraWireError> {
        self.archive(Some(filter.clone()))
    }

    /// `AraDocument::restore_archive`: the persistent ids of the archived objects must exist in
    /// the sandbox's graph (see that method).
    pub fn restore_archive(&mut self, archive: &AraArchiveBytes) -> Result<(), AraWireError> {
        self.done(AraRequest::Restore {
            archive: archive.clone(),
            filter: None,
        })
    }

    /// `AraDocument::restore_archive_partial`.
    pub fn restore_archive_partial(
        &mut self,
        archive: &AraArchiveBytes,
        filter: &AraRestoreFilter,
    ) -> Result<(), AraWireError> {
        self.done(AraRequest::Restore {
            archive: archive.clone(),
            filter: Some(filter.clone()),
        })
    }

    fn archive(&mut self, filter: Option<AraStoreFilter>) -> Result<AraArchiveBytes, AraWireError> {
        match self.send(AraRequest::Store { filter })? {
            AraReply::Archive(factory_id, archive_id, data) => Ok(AraArchiveBytes {
                factory_id,
                archive_id,
                archive_version: ARCHIVE_VERSION,
                data,
            }),
            _ => Err(AraWireError::Plugin("unexpected reply".to_owned())),
        }
    }

    /// `AraDocument::content_available`.
    pub fn content_available(
        &mut self,
        target: AraContentTarget,
        content_type: AraContentType,
    ) -> Result<bool, AraWireError> {
        self.flag(AraRequest::ContentAvailable {
            target,
            content_type,
        })
    }

    /// `AraDocument::content_grade`.
    pub fn content_grade(
        &mut self,
        target: AraContentTarget,
        content_type: AraContentType,
    ) -> Result<AraContentGrade, AraWireError> {
        match self.send(AraRequest::ContentGrade {
            target,
            content_type,
        })? {
            AraReply::Grade(grade) => Ok(grade),
            _ => Err(AraWireError::Plugin("unexpected reply".to_owned())),
        }
    }

    /// `AraDocument::read_content`: the events are read inside the sandbox and copied across
    /// whole; a type the plug-in has no content for fails with
    /// [`AraWireError::ContentUnavailable`].
    pub fn read_content(
        &mut self,
        target: AraContentTarget,
        content_type: AraContentType,
        range: Option<AraContentRange>,
    ) -> Result<AraContentRead, AraWireError> {
        match self.send(AraRequest::ReadContent {
            target,
            content_type,
            range,
        })? {
            AraReply::Content(read) => Ok(read),
            _ => Err(AraWireError::Plugin("unexpected reply".to_owned())),
        }
    }

    /// Drops the sandbox's document (after taking everything back from the renderers).
    pub fn destroy_document(&mut self) -> Result<(), AraWireError> {
        self.done(AraRequest::DestroyDocument)
    }
}
