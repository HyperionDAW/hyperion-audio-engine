//! Sandbox process side: one plugin instance per process, driven by control frames on
//! stdin/stdout and by the shared-memory block protocol on an RT-promoted audio thread.
//!
//! The processor is prepared and released on the main (control) thread, which created it.
//! The audio thread owns it only between `Prepare` and `Release`.
//!
//! The main thread is also the plugin's UI thread: a reader thread turns control frames into a
//! queue and signals an event, and the main thread waits for that event and for window messages
//! together, so an open editor (a child of an application window) keeps painting and answering
//! cross-process `SendMessage` calls between requests. Main-thread work the plugin asks for runs
//! at [`PluginController::next_idle_deadline`] without waiting for the application's `Idle`.

use std::cell::RefCell;
use std::io::Write;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hyperion_core::{
    AudioBuffer, AudioView, AudioViewMut, Event, EventBuffer, ParamId, PrepareInfo, ProcessContext,
    Processor,
};
use hyperion_rt::thread::{PromoteOptions, spawn_rt};

use super::pump::{self, Messages};
use super::shm::{Layout, Region, WinEvent, encode_tail};
use super::stream_client::{Bridge, StreamSource};
use super::wire::{
    AraReply, AraRequest, AraSamples, AraWireError, EditorInfo, EditorSteps, Opened,
    PROTOCOL_VERSION, Reply, Request, WireEvent, read_frame, too_large, write_frame,
};
use crate::ara::{
    AraAudioSource, AraBindingId, AraDocument, AraDocumentError, AraObjectId, AraRoles,
};
use crate::{
    ClapFormat, HostEvent, InstantiateConfig, ParentWindow, PluginController, PluginEditor,
    PluginError, PluginFormat, PluginFormatKind, PluginInstance, PluginState, Vst3Format,
};

/// Command-line flag selecting sandbox mode.
pub const SANDBOX_FLAG: &str = "--plugin-sandbox";

/// Environment variable with the application's process id. The sandbox process ends shortly
/// after that process does: the kill-on-exit job is the first line, this one also holds where
/// the job could not be made or joined (an application started inside a restrictive job).
pub const PARENT_ENV: &str = "HYPERION_SANDBOX_PARENT";
/// Test switch read by the application: when set (non-empty), sandbox processes start outside
/// the kill-on-exit job, as on a machine where it cannot be made or joined.
pub const NO_JOB_ENV: &str = "HYPERION_SANDBOX_NO_JOB";
/// Exit code of a sandbox process that ended because the application did.
const PARENT_GONE_EXIT: i32 = 5;
/// Time a sandbox process whose application ended gives its own teardown (the closed pipe
/// starts it) before it ends itself.
const PARENT_GRACE: Duration = Duration::from_secs(2);

/// Ends this process [`PARENT_GRACE`] after the application named by [`PARENT_ENV`] ends (at
/// once when it is already gone). A process that may not open the application (access denied)
/// keeps running without the watch: the job and the closed pipe still end it.
fn watch_parent() {
    use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, GetLastError};
    use windows_sys::Win32::System::Threading::{
        INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    let Some(pid) = std::env::var(PARENT_ENV)
        .ok()
        .and_then(|p| p.parse::<u32>().ok())
    else {
        return;
    };
    // SAFETY: plain Win32 calls; the handle stays open for the watching thread's life.
    let parent = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if parent.is_null() {
        // SAFETY: reads this thread's last error.
        if unsafe { GetLastError() } == ERROR_INVALID_PARAMETER {
            std::process::exit(PARENT_GONE_EXIT);
        }
        return;
    }
    // A handle is not `Send`; its value is.
    let parent = parent as usize;
    let _ = std::thread::Builder::new()
        .name("sandbox-parent-watch".to_owned())
        .spawn(move || {
            // SAFETY: the handle opened above, never closed.
            unsafe {
                WaitForSingleObject(parent as windows_sys::Win32::Foundation::HANDLE, INFINITE)
            };
            std::thread::sleep(PARENT_GRACE);
            std::process::exit(PARENT_GONE_EXIT);
        });
}

/// How long the sandbox process gives its teardown once it stopped serving (a plug-in that
/// hangs while it is released); then it ends itself with [`TEARDOWN_EXIT`].
const TEARDOWN_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);
/// Exit code of a sandbox process whose teardown outlived [`TEARDOWN_LIMIT`].
const TEARDOWN_EXIT: i32 = 4;

/// A second handle to the reply pipe for [`Reply::Progress`] frames. Written only on the main
/// thread while it handles `Open`, when the serving loop is not writing.
static PROGRESS_PIPE: Mutex<Option<std::fs::File>> = Mutex::new(None);

/// When the worker took the `Open` request being handled ([`Reply::Progress`] times).
static OPEN_TAKEN: Mutex<Option<Instant>> = Mutex::new(None);

/// Tells the application which load step the worker starts (the step observer during `Open`).
fn report_step(step: &'static str) {
    let at = OPEN_TAKEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .map_or(0, |taken| {
            u64::try_from(taken.elapsed().as_micros()).unwrap_or(u64::MAX)
        });
    let mut pipe = PROGRESS_PIPE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(pipe) = pipe.as_mut() {
        let _ = write_frame(pipe, &Reply::Progress(step.to_owned(), at).encode());
    }
}

/// Sends the plug-in's editor open steps ahead of the answer to `EditorOpen` (main thread,
/// while the serving loop waits for that answer).
fn report_editor_steps(report: &crate::EditorOpenReport) {
    let us = |d: Duration| u64::try_from(d.as_micros()).unwrap_or(u64::MAX);
    let steps = EditorSteps {
        create_us: us(report.create),
        attach_us: us(report.attach),
        first_size_us: us(report.first_size),
        failed: report.error.as_ref().map(|(step, _)| step.code()),
    };
    let mut pipe = PROGRESS_PIPE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(pipe) = pipe.as_mut() {
        let _ = write_frame(pipe, &Reply::EditorSteps(steps).encode());
    }
}

/// Reports the load steps of this thread to the application until dropped.
struct ReportSteps;

impl ReportSteps {
    fn start(taken: Instant) -> Self {
        *OPEN_TAKEN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(taken);
        crate::load_timing::set_step_observer(Some(report_step));
        Self
    }
}

impl Drop for ReportSteps {
    fn drop(&mut self) {
        crate::load_timing::set_step_observer(None);
    }
}

/// Shared-memory link of the sandbox side.
struct Link {
    region: Region,
    request: WinEvent,
    done: WinEvent,
}

struct AudioThread {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<Box<dyn Processor>>,
}

struct Host {
    /// Declared first: dropped before the controller it belongs to.
    editor: Option<Box<dyn PluginEditor>>,
    controller: Option<Box<dyn PluginController>>,
    processor: Option<Box<dyn Processor>>,
    format: PluginFormatKind,
    params: Vec<ParamId>,
    events: Rc<RefCell<Vec<HostEvent>>>,
    link: Option<Arc<Link>>,
    audio: Option<AudioThread>,
    prepare: Option<PrepareInfo>,
    crash_reported: bool,
    /// Wakes the main loop (control frames, the plugin's idle requests).
    wake: Arc<WinEvent>,
    /// The ARA document and the instance's binding (protocol 23). Declared last: the instance
    /// goes before the document it is bound to.
    ara: Option<AraState>,
}

/// The ARA document of the sandbox and the binding of its instance.
struct AraState {
    doc: AraDocument,
    binding: Option<AraBindingId>,
    /// The sample bridge to the application, once attached (streamed audio sources).
    bridge: Option<Arc<Bridge>>,
}

fn format_of(kind: PluginFormatKind) -> Option<Box<dyn PluginFormat>> {
    match kind {
        PluginFormatKind::Vst3 => Some(Box::new(Vst3Format::new())),
        PluginFormatKind::Clap => Some(Box::new(ClapFormat::new())),
        _ => None,
    }
}

impl Host {
    fn new(wake: Arc<WinEvent>) -> Self {
        Self {
            editor: None,
            controller: None,
            processor: None,
            format: PluginFormatKind::Vst3,
            params: Vec::new(),
            events: Rc::default(),
            link: None,
            audio: None,
            prepare: None,
            crash_reported: false,
            wake,
            ara: None,
        }
    }

    fn editor(&mut self) -> Result<&mut Box<dyn PluginEditor>, PluginError> {
        self.editor
            .as_mut()
            .ok_or_else(|| PluginError::InvalidState("no editor open".to_owned()))
    }

    fn editor_info(editor: &dyn PluginEditor) -> Reply {
        Reply::Editor(EditorInfo {
            size: editor.size(),
            native_size: editor.native_size(),
            can_resize: editor.can_resize(),
        })
    }

    /// Dispatches this thread's window messages (the editor's), inside the crash shield while the
    /// plugin is healthy. After a fault they are still dispatched, unshielded, so the application's
    /// cross-process `SendMessage` calls never block on this process: a second fault ends the
    /// process, which the application handles like any sandbox crash.
    fn pump_messages(&mut self) {
        match &mut self.controller {
            Some(controller) if !controller.is_crashed() => {
                let _ = controller.run_shielded(&mut pump::dispatch_all);
            }
            _ => pump::dispatch_all(),
        }
    }

    /// Runs the plugin's main-thread work when it is due; returns the next due time.
    fn idle_if_due(&mut self) -> Option<Instant> {
        let controller = self.controller.as_mut()?;
        if controller.is_crashed() {
            return None;
        }
        if controller
            .next_idle_deadline()
            .is_some_and(|due| due <= Instant::now())
        {
            controller.idle();
            // The proxy folds the events it receives; the worker's own notices are not used.
            controller.drain_param_notices(&mut |_| {});
            self.publish();
        }
        self.controller.as_ref()?.next_idle_deadline()
    }

    fn controller(&mut self) -> Result<&mut Box<dyn PluginController>, PluginError> {
        self.controller
            .as_mut()
            .ok_or_else(|| PluginError::InvalidState("no plugin instance".to_owned()))
    }

    /// Publishes the controller's parameter values and latency in shared memory.
    fn publish(&self) {
        let (Some(link), Some(controller)) = (&self.link, &self.controller) else {
            return;
        };
        for (slot, id) in link.region.params().iter().zip(&self.params) {
            slot.store(controller.param_value(*id).to_bits(), Ordering::Relaxed);
        }
        let header = link.region.header();
        header
            .latency
            .store(controller.latency_frames(), Ordering::Relaxed);
        header
            .dropped
            .store(controller.dropped_event_count(), Ordering::Relaxed);
    }

    fn stop_audio(&mut self) {
        if let Some(audio) = self.audio.take() {
            audio.stop.store(true, Ordering::Release);
            if let Some(link) = &self.link {
                link.request.set();
            }
            if let Ok(processor) = audio.handle.join() {
                self.processor = Some(processor);
            }
            // A block asked for just before the stop was not taken: the next audio thread must
            // not find it and answer it as a block of its own.
            if let Some(link) = &self.link {
                let header = link.region.header();
                let asked = header.request_seq.load(Ordering::Acquire);
                header.done_seq.store(asked, Ordering::Release);
            }
        }
    }

    fn start_audio(&mut self) -> Result<(), PluginError> {
        let link = self
            .link
            .clone()
            .ok_or_else(|| PluginError::InvalidState("no shared memory attached".to_owned()))?;
        let processor = self
            .processor
            .take()
            .ok_or_else(|| PluginError::InvalidState("no processor".to_owned()))?;
        let layout = self
            .prepare
            .as_ref()
            .map(|p| p.layout.clone())
            .unwrap_or_default();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = spawn_rt(
            "hyperion sandbox audio",
            PromoteOptions::default(),
            move |_| audio_loop(processor, &link, &layout, &flag),
        )
        .map_err(|e| PluginError::Rejected(format!("audio thread: {e}")))?;
        self.audio = Some(AudioThread { stop, handle });
        Ok(())
    }

    /// Takes the opened instance: wires its handlers and keeps its halves.
    fn adopt(&mut self, mut instance: PluginInstance, format: PluginFormatKind) -> Reply {
        if crate::load_timing::enabled() {
            // Developer measurement (HYPERION_LOAD_TIMING): the open's steps, on stderr.
            #[allow(clippy::print_stderr, reason = "opt-in developer timing")]
            {
                eprintln!(
                    "sandbox open pid {}: {}",
                    std::process::id(),
                    crate::load_timing::format(&crate::load_timing::take())
                );
            }
        }
        let events = Rc::clone(&self.events);
        instance
            .controller
            .set_host_event_handler(Box::new(move |e| events.borrow_mut().push(e)));
        let wake = Arc::clone(&self.wake);
        instance
            .controller
            .set_idle_waker(Arc::new(move || wake.set()));
        let opened = Opened {
            descriptor: instance.controller.descriptor().clone(),
            params: instance.controller.params().to_vec(),
            latency: instance.controller.latency_frames(),
            mpe: instance.controller.mpe_profile(),
            outputs: instance.controller.output_buses(),
        };
        self.params = opened.params.iter().map(|p| p.id).collect();
        self.format = format;
        self.processor = Some(instance.processor);
        self.controller = Some(instance.controller);
        Reply::Opened(Box::new(opened))
    }

    /// `Open` for an instance bound to the document, with `roles`: the plug-in is bound right
    /// after it is created and initialized, before it is set up (`instantiate_ara`).
    fn open_ara(
        &mut self,
        format: PluginFormatKind,
        path: &std::path::Path,
        id: &str,
        config: &InstantiateConfig,
        roles: AraRoles,
    ) -> Result<Reply, PluginError> {
        if self.controller.is_some() {
            return Ok(Reply::AraErr(AraWireError::BadValue(
                "the sandbox instance is already open".to_owned(),
            )));
        }
        let Some(state) = self.ara.as_mut() else {
            return Ok(Reply::AraErr(AraWireError::NoDocument));
        };
        if let Err(e) = AraDocument::check_roles(roles) {
            return Ok(Reply::AraErr(AraWireError::from(&e)));
        }
        let _report = ReportSteps::start(Instant::now());
        let (instance, binding) = match format {
            PluginFormatKind::Vst3 => {
                let vst3 = Vst3Format::new();
                let descriptor = vst3
                    .scan(path)?
                    .into_iter()
                    .find(|d| d.id == id)
                    .ok_or_else(|| PluginError::NotFound(id.to_owned()))?;
                vst3.instantiate_ara(&descriptor, config, &mut state.doc, roles)?
            }
            PluginFormatKind::Clap => {
                let clap = ClapFormat::new();
                let descriptor = clap
                    .scan(path)?
                    .into_iter()
                    .find(|d| d.id == id)
                    .ok_or_else(|| PluginError::NotFound(id.to_owned()))?;
                clap.instantiate_ara(&descriptor, config, &mut state.doc, roles)?
            }
            _ => return Err(PluginError::Unsupported),
        };
        state.binding = Some(binding);
        Ok(self.adopt(instance, format))
    }

    fn handle_ara(&mut self, request: AraRequest) -> Reply {
        match self.try_ara(request) {
            Ok(reply) => Reply::Ara(reply),
            Err(e) => Reply::AraErr(e),
        }
    }

    fn try_ara(&mut self, request: AraRequest) -> Result<AraReply, AraWireError> {
        let doc = |e: AraDocumentError| AraWireError::from(&e);
        let object = |id: AraObjectId| AraReply::Object(id.0);
        let ids = |ids: Vec<usize>| ids.into_iter().map(AraObjectId).collect::<Vec<_>>();
        match request {
            AraRequest::CreateDocument {
                format,
                path,
                id,
                name,
            } => {
                if self.ara.is_some() {
                    return Err(AraWireError::BadValue(
                        "the sandbox already has a document".to_owned(),
                    ));
                }
                let made = match format {
                    PluginFormatKind::Vst3 => Vst3Format::new().ara_document(&path, &name),
                    PluginFormatKind::Clap => {
                        ClapFormat::new().ara_document(&path, Some(&id), &name)
                    }
                    _ => Err(PluginError::Unsupported),
                };
                let document = made
                    .map_err(|e| AraWireError::Plugin(e.to_string()))?
                    .ok_or(AraWireError::NoFactory)?;
                self.ara = Some(AraState {
                    doc: document,
                    binding: None,
                    bridge: None,
                });
                return Ok(AraReply::Done);
            }
            AraRequest::DestroyDocument => {
                self.ara.take().ok_or(AraWireError::NoDocument)?;
                return Ok(AraReply::Done);
            }
            _ => {}
        }
        let state = self.ara.as_mut().ok_or(AraWireError::NoDocument)?;
        let binding = state.binding;
        let bound = || {
            binding.ok_or_else(|| AraWireError::BadValue("no plug-in instance is bound".to_owned()))
        };
        let d = &mut state.doc;
        Ok(match request {
            AraRequest::BeginEditing => {
                d.begin_editing().map_err(doc)?;
                AraReply::Done
            }
            AraRequest::EndEditing => {
                d.end_editing().map_err(doc)?;
                AraReply::Done
            }
            AraRequest::NotifyModelUpdates => {
                d.notify_model_updates().map_err(doc)?;
                AraReply::Done
            }
            AraRequest::CreateMusicalContext(c) => {
                object(d.create_musical_context(&c).map_err(doc)?)
            }
            AraRequest::CreateRegionSequence(s) => {
                object(d.create_region_sequence(&s).map_err(doc)?)
            }
            AraRequest::CreateAudioSource { info, samples } => {
                let source: Arc<dyn AraAudioSource> = match samples {
                    AraSamples::Streamed { channels, stream } => {
                        let bridge = state.bridge.clone().ok_or_else(|| {
                            AraWireError::BadValue("no sample bridge is attached".to_owned())
                        })?;
                        Arc::new(StreamSource {
                            bridge,
                            stream,
                            channels: usize::from(channels),
                        })
                    }
                    samples => Arc::new(WireSource::new(samples)?),
                };
                object(d.create_audio_source(&info, source).map_err(doc)?)
            }
            AraRequest::AttachSampleBridge {
                requests,
                replies,
                timeout_ms,
            } => {
                if state.bridge.is_some() {
                    return Err(AraWireError::BadValue(
                        "the sample bridge is already attached".to_owned(),
                    ));
                }
                // SAFETY: the application duplicated these two pipe ends into this process for
                // this message and keeps no other reference to them.
                let bridge = unsafe { Bridge::attach(requests, replies, timeout_ms) }
                    .map_err(|e| AraWireError::Plugin(format!("sample bridge: {e}")))?;
                state.bridge = Some(bridge);
                AraReply::Done
            }
            AraRequest::SetSampleTimeout(ms) => {
                if let Some(bridge) = &state.bridge {
                    bridge.set_timeout(ms);
                }
                AraReply::Done
            }
            AraRequest::TakeContentChanges => AraReply::ContentChanges(d.take_content_changes()),
            AraRequest::TakeAnalysisProgress => {
                AraReply::AnalysisProgress(d.take_analysis_progress())
            }
            AraRequest::Rename(name) => {
                d.rename(&name).map_err(doc)?;
                AraReply::Done
            }
            AraRequest::EnableSamplesAccess { source, enable } => {
                d.enable_audio_source_samples_access(AraObjectId(source), enable)
                    .map_err(doc)?;
                AraReply::Done
            }
            AraRequest::CreateAudioModification {
                source,
                modification,
            } => object(
                d.create_audio_modification(AraObjectId(source), &modification)
                    .map_err(doc)?,
            ),
            AraRequest::CreatePlaybackRegion {
                modification,
                region,
            } => object(
                d.create_playback_region(AraObjectId(modification), &region)
                    .map_err(doc)?,
            ),
            AraRequest::UpdatePlaybackRegion { id, region } => {
                d.update_playback_region(AraObjectId(id), &region)
                    .map_err(doc)?;
                AraReply::Done
            }
            AraRequest::UpdateRegionSequence { id, sequence } => {
                d.update_region_sequence(AraObjectId(id), &sequence)
                    .map_err(doc)?;
                AraReply::Done
            }
            AraRequest::SetTimeline {
                context,
                tempo,
                bars,
            } => {
                d.set_musical_context_timeline(AraObjectId(context), &tempo, &bars)
                    .map_err(doc)?;
                AraReply::Done
            }
            AraRequest::CloneAudioModification { from, modification } => object(
                d.clone_audio_modification(AraObjectId(from), &modification)
                    .map_err(doc)?,
            ),
            AraRequest::DeactivateForUndo { id, deactivate } => {
                d.deactivate_for_undo(AraObjectId(id), deactivate)
                    .map_err(doc)?;
                AraReply::Done
            }
            AraRequest::RequestAnalysis { source, types } => {
                d.request_audio_source_analysis(AraObjectId(source), &types)
                    .map_err(doc)?;
                AraReply::Done
            }
            AraRequest::AnalysisIncomplete {
                source,
                content_type,
            } => AraReply::Flag(
                d.audio_source_analysis_incomplete(AraObjectId(source), content_type)
                    .map_err(doc)?,
            ),
            AraRequest::DestroyObject(id) => {
                d.destroy_object(AraObjectId(id)).map_err(doc)?;
                AraReply::Done
            }
            AraRequest::AddToRenderer(renderer, id) => {
                d.add_to_renderer(bound()?, renderer, AraObjectId(id))
                    .map_err(doc)?;
                AraReply::Done
            }
            AraRequest::RemoveFromRenderer(renderer, id) => {
                d.remove_from_renderer(bound()?, renderer, AraObjectId(id))
                    .map_err(doc)?;
                AraReply::Done
            }
            AraRequest::BindingRenders => {
                AraReply::Flag(binding.is_some_and(|b| d.binding_renders(b)))
            }
            AraRequest::NotifySelection {
                regions,
                sequences,
                time_range,
            } => {
                d.notify_selection(bound()?, &ids(regions), &ids(sequences), time_range)
                    .map_err(doc)?;
                AraReply::Done
            }
            AraRequest::NotifyHiddenSequences(sequences) => {
                d.notify_hidden_sequences(bound()?, &ids(sequences))
                    .map_err(doc)?;
                AraReply::Done
            }
            AraRequest::Unbind => {
                let gone = d.unbind(bound()?).map_err(doc)?;
                state.binding = None;
                AraReply::Flag(gone)
            }
            AraRequest::Store { filter } => {
                let archive = match filter {
                    Some(f) => d.store_archive_partial(&f),
                    None => d.store_archive(),
                }
                .map_err(doc)?;
                AraReply::Archive(archive.factory_id, archive.archive_id, archive.data)
            }
            AraRequest::Restore { archive, filter } => {
                match filter {
                    Some(f) => d.restore_archive_partial(&archive, &f),
                    None => d.restore_archive(&archive),
                }
                .map_err(doc)?;
                AraReply::Done
            }
            AraRequest::ContentAvailable {
                target,
                content_type,
            } => AraReply::Flag(d.content_available(target, content_type).map_err(doc)?),
            AraRequest::ContentGrade {
                target,
                content_type,
            } => AraReply::Grade(d.content_grade(target, content_type).map_err(doc)?),
            AraRequest::ReadContent {
                target,
                content_type,
                range,
            } => AraReply::Content(d.read_content(target, content_type, range).map_err(doc)?),
            AraRequest::CreateDocument { .. } | AraRequest::DestroyDocument => {
                return Err(AraWireError::BadValue("not a document message".to_owned()));
            }
        })
    }

    fn handle(&mut self, request: Request) -> Reply {
        match self.try_handle(request) {
            Ok(reply) => reply,
            Err(e) => Reply::Err(e),
        }
    }

    fn try_handle(&mut self, request: Request) -> Result<Reply, PluginError> {
        match request {
            Request::Open {
                version,
                format,
                path,
                id,
                sample_rate,
                max_block_frames,
                all_output_buses,
            } => {
                let taken = Instant::now();
                if version != PROTOCOL_VERSION {
                    return Err(PluginError::Rejected(format!(
                        "sandbox protocol {version}, expected {PROTOCOL_VERSION}"
                    )));
                }
                let plugin_format = format_of(format).ok_or(PluginError::Unsupported)?;
                // A worker killed in the middle of the open still told which step it was in.
                let _report = ReportSteps::start(taken);
                let config = InstantiateConfig {
                    sample_rate,
                    max_block_frames,
                    layout: None,
                    all_output_buses,
                };
                // An entry the application could not resolve without loading the module.
                let legacy = crate::hosting::parse_legacy_open_id(&id, &path);
                let instance = if format == PluginFormatKind::Vst3 {
                    let vst3 = Vst3Format::new();
                    // One load of the module for the class lookup and the creation: a module
                    // dropped in between runs its exit function and loads (and initialises)
                    // again, which made a slow loader miss the open deadline (two
                    // entry calls and an exit of many seconds each).
                    let _module = legacy.is_some().then(|| vst3.module(&path)).transpose()?;
                    let id = match &legacy {
                        Some(entry) => {
                            let _step = crate::load_timing::step("worker resolve class");
                            vst3.legacy_class_id(entry)?
                        }
                        None => id,
                    };
                    // One creation of the class: it describes itself as a scan would.
                    let _step = crate::load_timing::step("worker instantiate class");
                    vst3.instantiate_class(&path, &id, &config)?
                } else if let Some(entry) = &legacy {
                    let step = crate::load_timing::step("worker resolve plugin");
                    let descriptor = ClapFormat::new().unopened_descriptor_for_legacy(entry)?;
                    drop(step);
                    let _step = crate::load_timing::step("worker instantiate");
                    plugin_format.instantiate(&descriptor, &config)?
                } else {
                    let step = crate::load_timing::step("worker scan");
                    let descriptor = plugin_format
                        .scan(&path)?
                        .into_iter()
                        .find(|d| d.id == id)
                        .ok_or_else(|| PluginError::NotFound(id.clone()))?;
                    drop(step);
                    let _step = crate::load_timing::step("worker instantiate");
                    plugin_format.instantiate(&descriptor, &config)?
                };
                Ok(self.adopt(instance, format))
            }
            Request::AraOpen {
                version,
                format,
                path,
                id,
                sample_rate,
                max_block_frames,
                all_output_buses,
                roles,
            } => {
                if version != PROTOCOL_VERSION {
                    return Err(PluginError::Rejected(format!(
                        "sandbox protocol {version}, expected {PROTOCOL_VERSION}"
                    )));
                }
                let config = InstantiateConfig {
                    sample_rate,
                    max_block_frames,
                    layout: None,
                    all_output_buses,
                };
                self.open_ara(format, &path, &id, &config, AraRoles(roles))
            }
            Request::Ara(request) => Ok(self.handle_ara(request)),
            Request::Attach {
                mapping,
                request,
                done,
                layout,
            } => {
                if self.audio.is_some() {
                    return Err(PluginError::InvalidState("attach while running".to_owned()));
                }
                let io = |e: std::io::Error| PluginError::Rejected(format!("attach: {e}"));
                self.link = Some(Arc::new(Link {
                    region: Region::open(mapping, layout).map_err(io)?,
                    request: WinEvent::from_raw(request).map_err(io)?,
                    done: WinEvent::from_raw(done).map_err(io)?,
                }));
                self.publish();
                Ok(Reply::Ok)
            }
            Request::Prepare {
                sample_rate,
                max_block_frames,
                mode,
            } => {
                self.stop_audio();
                let layout = self.controller()?.descriptor().layout.clone();
                let region_frames = self
                    .link
                    .as_ref()
                    .map_or(0, |l| l.region.layout().max_frames);
                if max_block_frames > region_frames {
                    return Err(PluginError::Rejected(
                        "block larger than the shared region".to_owned(),
                    ));
                }
                let info = PrepareInfo {
                    sample_rate,
                    max_block_frames,
                    mode,
                    layout,
                };
                let processor = self
                    .processor
                    .as_mut()
                    .ok_or_else(|| PluginError::InvalidState("no processor".to_owned()))?;
                processor
                    .prepare(&info)
                    .map_err(|e| PluginError::Rejected(e.to_string()))?;
                // The host reads the tail right after this reply (its idle rule): publish it
                // before the processor moves to the audio thread.
                let tail = encode_tail(processor.tail());
                if let Some(link) = &self.link {
                    link.region
                        .header()
                        .plugin_tail
                        .store(tail, Ordering::Relaxed);
                }
                self.prepare = Some(info);
                self.start_audio()?;
                self.publish();
                Ok(Reply::Ok)
            }
            Request::Release => {
                self.stop_audio();
                if let Some(processor) = &mut self.processor {
                    processor.release();
                }
                self.prepare = None;
                Ok(Reply::Ok)
            }
            Request::SaveState => Ok(Reply::State(self.controller()?.save_state()?.data)),
            Request::LoadState(data) => {
                let format = self.format;
                self.controller()?
                    .load_state(&PluginState { format, data })?;
                self.publish();
                Ok(Reply::Ok)
            }
            Request::SetParam(id, value) => {
                self.controller()?.set_param_value(id, value)?;
                self.publish();
                Ok(Reply::Ok)
            }
            Request::FormatParam(id, value) => {
                Ok(Reply::Text(self.controller()?.format_param(id, value)))
            }
            // The plug-in's own check (it hands edits waiting for room to its queue first);
            // the processor here runs only in the blocks the host's engine asks for.
            Request::HostEditsInFlight => {
                Ok(Reply::Handled(self.controller()?.host_edits_in_flight()))
            }
            Request::ParseParam(id, text) => {
                Ok(Reply::Value(self.controller()?.parse_param(id, &text)))
            }
            Request::Params => {
                let params = self.controller()?.params().to_vec();
                // The value mirror follows the new order (as far as it has slots).
                self.params = params.iter().map(|p| p.id).collect();
                self.publish();
                Ok(Reply::Params(params))
            }
            Request::Idle => {
                let controller = self.controller()?;
                controller.idle();
                controller.drain_param_notices(&mut |_| {});
                let crashed = controller.is_crashed();
                let latency = controller.latency_frames();
                // The application's engine reads the proxy's flag; this one is cleared here.
                let wake = controller
                    .editor_wake()
                    .is_some_and(|flag| flag.swap(false, Ordering::Relaxed));
                let mut events: Vec<HostEvent> = self.events.borrow_mut().drain(..).collect();
                if crashed && !self.crash_reported {
                    self.crash_reported = true;
                    events.push(HostEvent::Crashed { restartable: true });
                }
                self.publish();
                Ok(Reply::Events(events, latency, wake))
            }
            Request::Shutdown => {
                self.editor = None;
                Ok(Reply::Ok)
            }
            Request::EditorOpen { parent, scale } => {
                self.editor = None;
                let hwnd = isize::try_from(parent)
                    .map_err(|_| PluginError::Rejected("bad parent window".to_owned()))?;
                let controller = self.controller()?;
                let opened = controller.open_editor_scaled(ParentWindow::Win32 { hwnd }, scale);
                if let Some(report) = controller.last_editor_open() {
                    report_editor_steps(&report);
                }
                let editor = opened?;
                let reply = Self::editor_info(editor.as_ref());
                self.editor = Some(editor);
                Ok(reply)
            }
            Request::EditorSetSize(width, height) => {
                let editor = self.editor()?;
                editor.set_size(width, height);
                Ok(Self::editor_info(editor.as_ref()))
            }
            Request::EditorSetScale(scale) => {
                let editor = self.editor()?;
                editor.set_scale(scale);
                Ok(Self::editor_info(editor.as_ref()))
            }
            Request::EditorSetFocus(focused) => {
                self.editor()?.set_focus(focused);
                Ok(Reply::Ok)
            }
            Request::EditorWheel(distance) => Ok(Reply::Handled(self.editor()?.wheel(distance))),
            Request::EditorKey(key) => Ok(Reply::Key(self.editor()?.offer_key(key))),
            Request::EditorClose => {
                self.editor = None;
                Ok(Reply::Ok)
            }
            Request::Programs => {
                let controller = self.controller()?;
                let current = controller
                    .current_program()
                    .and_then(|c| u32::try_from(c).ok());
                Ok(Reply::Programs(controller.programs(), current))
            }
            Request::SetProgram(index) => {
                let index = usize::try_from(index)
                    .map_err(|_| PluginError::Rejected(format!("no program {index}")))?;
                let state = self.controller()?.set_program(index)?;
                self.publish();
                Ok(Reply::State(state.data))
            }
            Request::LoadStateChecked(data) => {
                let format = self.format;
                self.controller()?
                    .load_state_checked(&PluginState { format, data })?;
                self.publish();
                Ok(Reply::Ok)
            }
            Request::LoadPresetFile(path) => {
                let state = self.controller()?.load_preset_file(&path)?;
                self.publish();
                Ok(Reply::State(state.data))
            }
        }
    }
}

/// Status codes in the header (`Header::result`).
pub(crate) mod status {
    use hyperion_core::ProcessStatus;

    pub const CONTINUE: u32 = 0;
    pub const SLEEP: u32 = 1;
    pub const TAIL: u32 = 2;
    pub const ERROR: u32 = 3;

    /// Code and tail frames of `s`.
    pub fn encode(s: ProcessStatus) -> (u32, u32) {
        match s {
            ProcessStatus::Continue => (CONTINUE, 0),
            ProcessStatus::Sleep => (SLEEP, 0),
            ProcessStatus::Tail { remaining } => (TAIL, remaining),
            _ => (ERROR, 0),
        }
    }

    /// The status of `code`.
    pub fn decode(code: u32, tail: u32) -> ProcessStatus {
        match code {
            CONTINUE => ProcessStatus::Continue,
            SLEEP => ProcessStatus::Sleep,
            TAIL => ProcessStatus::Tail { remaining: tail },
            _ => ProcessStatus::Error,
        }
    }
}

/// The sandbox audio thread: waits for requests, processes blocks, returns the processor when
/// stopped.
fn audio_loop(
    mut processor: Box<dyn Processor>,
    link: &Link,
    layout: &hyperion_core::BusLayout,
    stop: &AtomicBool,
) -> Box<dyn Processor> {
    let region = &link.region;
    let geometry: Layout = region.layout();
    let max_frames = usize::try_from(geometry.max_frames).unwrap_or(0);
    let capacity = usize::try_from(geometry.event_capacity).unwrap_or(0);
    let channels: Vec<*mut f32> = (0..usize::try_from(geometry.channels).unwrap_or(0))
        .map(|c| region.channel(c))
        .collect();
    // Side buses live in the region after the main channels (protocol 5). A channel the
    // application did not size gets private memory: silent input, discarded output.
    let mut spare: Vec<AudioBuffer> = Vec::new();
    let aux_in_ptrs = side_channels(
        region,
        layout.aux_inputs(),
        |i| geometry.aux_in_channel(i),
        usize::try_from(geometry.aux_in).unwrap_or(0),
        max_frames,
        &mut spare,
    );
    let aux_out_ptrs = side_channels(
        region,
        layout.aux_outputs(),
        |i| geometry.aux_out_channel(i),
        usize::try_from(geometry.aux_out).unwrap_or(0),
        max_frames,
        &mut spare,
    );
    let mut aux_in_views: Vec<AudioView<'_>> = Vec::with_capacity(aux_in_ptrs.len());
    let mut aux_out_views: Vec<AudioViewMut<'_>> = Vec::with_capacity(aux_out_ptrs.len());
    let mut events_in: Vec<Event> = Vec::with_capacity(capacity);
    let mut events_out = EventBuffer::with_capacity(capacity);
    let header = region.header();
    // Start from the last answered block: a request sent before this thread got here is pending.
    let mut seen = header.done_seq.load(Ordering::Acquire);
    #[cfg(feature = "sandbox-m2")]
    let mut prewake = super::m2::PreWake::from_env();
    while !stop.load(Ordering::Acquire) {
        #[cfg(feature = "sandbox-m2")]
        match prewake.as_mut() {
            Some(prewake) => prewake.wait(&link.request, &header.request_seq, seen, stop),
            None => {
                link.request.wait(20);
            }
        }
        #[cfg(not(feature = "sandbox-m2"))]
        link.request.wait(20);
        header.heartbeat.fetch_add(1, Ordering::Relaxed);
        let seq = header.request_seq.load(Ordering::Acquire);
        if seq == seen || stop.load(Ordering::Acquire) {
            continue;
        }
        seen = seq;
        #[cfg(feature = "sandbox-timing")]
        header.stamp_woke.store(
            hyperion_rt::clock::HostTime::now().as_nanos(),
            Ordering::Relaxed,
        );
        #[cfg(feature = "sandbox-m2")]
        if let Some(prewake) = prewake.as_mut() {
            prewake.arrived(hyperion_rt::clock::HostTime::now().as_nanos());
        }
        let frames = usize::try_from(header.frames.load(Ordering::Relaxed))
            .unwrap_or(0)
            .min(max_frames);
        // SAFETY: the application wrote the transport before publishing `request_seq`.
        let transport = unsafe { region.transport().read() }.decode();
        events_in.clear();
        let n = usize::try_from(header.events_in.load(Ordering::Relaxed))
            .unwrap_or(0)
            .min(capacity);
        for i in 0..n {
            // SAFETY: `i < capacity`, inside the input area written by the application.
            let wire = unsafe { region.events_in().add(i).read() };
            if let Some(event) = wire.decode() {
                events_in.push(event);
            }
        }
        events_out.clear();
        // Fresh silence in private side channels (a plugin may have written into them).
        for buffer in &mut spare {
            buffer.clear();
        }
        aux_in_views.clear();
        // SAFETY: the pointer tables cover the buffers above (`max_frames >= frames` each), which
        // live until the end of this function and are only accessed through these views.
        aux_in_views.extend(
            aux_in_ptrs
                .iter()
                .map(|p| unsafe { AudioView::from_raw_parts(p, 0, frames) }),
        );
        aux_out_views.clear();
        // SAFETY: as above; the output channels are distinct from the inputs and from `main`.
        aux_out_views.extend(
            aux_out_ptrs
                .iter()
                .map(|p| unsafe { AudioViewMut::from_raw_parts(p, 0, frames) }),
        );
        // SAFETY: the channel pointers cover `max_frames >= frames` samples each, do not overlap,
        // and the application does not touch them until `done_seq` is published.
        let main = unsafe { AudioViewMut::from_raw_parts(&channels, 0, frames) };
        let mut ctx = ProcessContext {
            frames: u32::try_from(frames).unwrap_or(0),
            main,
            aux_inputs: &aux_in_views,
            aux_outputs: &mut aux_out_views,
            events_in: &events_in,
            events_out: &mut events_out,
            sysex_in: &[],
            transport: &transport,
        };
        if header.reset.swap(0, Ordering::AcqRel) != 0 {
            processor.reset();
        }
        #[cfg(feature = "sandbox-timing")]
        header.stamp_start.store(
            hyperion_rt::clock::HostTime::now().as_nanos(),
            Ordering::Relaxed,
        );
        let result = processor.process(&mut ctx);
        #[cfg(feature = "sandbox-timing")]
        header.stamp_end.store(
            hyperion_rt::clock::HostTime::now().as_nanos(),
            Ordering::Relaxed,
        );
        let mut written = 0usize;
        for event in events_out.as_slice().iter().take(capacity) {
            if let Some(wire) = WireEvent::encode(event) {
                // SAFETY: `written < capacity`, inside the output area.
                unsafe { region.events_out().add(written).write(wire) };
                written += 1;
            }
        }
        let (code, tail) = status::encode(result);
        header.result.store(code, Ordering::Relaxed);
        header.tail.store(tail, Ordering::Relaxed);
        header
            .plugin_tail
            .store(encode_tail(processor.tail()), Ordering::Relaxed);
        header
            .events_out
            .store(u32::try_from(written).unwrap_or(0), Ordering::Relaxed);
        header.done_seq.store(seq, Ordering::Release);
        link.done.set();
    }
    processor
}

/// Channel pointers of side buses `buses`: region channel `region_index(i)` for the first
/// `available` channels (counted over all buses), private one-channel buffers pushed to `spare`
/// for the rest.
fn side_channels(
    region: &Region,
    buses: &[hyperion_core::BusInfo],
    region_index: impl Fn(usize) -> usize,
    available: usize,
    max_frames: usize,
    spare: &mut Vec<AudioBuffer>,
) -> Vec<Vec<*mut f32>> {
    let mut next = 0usize;
    buses
        .iter()
        .map(|bus| {
            (0..bus.channels())
                .map(|_| {
                    let i = next;
                    next += 1;
                    if i < available {
                        region.channel(region_index(i))
                    } else {
                        let mut buffer = AudioBuffer::new(1, max_frames);
                        let ptr = buffer.channel_ptrs()[0];
                        // The heap samples stay put when the buffer moves into `spare`.
                        spare.push(buffer);
                        ptr
                    }
                })
                .collect()
        })
        .collect()
}

/// The control pipes (requests, replies), taken out of the standard handles so that plug-in code
/// cannot touch them. Before this, the C runtime's `stdout` was the reply pipe: a plug-in that
/// printed (a shell plug-in reports a failed process start with `printf` while it lists its
/// classes) wrote into the protocol, and the application took the garbled stream for a lost
/// process. Now both pipes are private duplicates that child processes do not inherit; standard
/// output (Win32 handle and C runtime descriptor 1) goes to standard error, or to `NUL` when there
/// is none, and standard input reads `NUL`.
fn take_control_pipes() -> std::io::Result<(std::fs::File, std::fs::File)> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{
        DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    unsafe extern "C" {
        /// C runtime (UCRT): makes descriptor `to` refer to what `from` refers to.
        fn _dup2(from: i32, to: i32) -> i32;
        /// C runtime: opens a file and returns its descriptor, or -1.
        fn _open(path: *const core::ffi::c_char, flags: i32, ...) -> i32;
        /// C runtime: closes a descriptor.
        fn _close(fd: i32) -> i32;
        /// C runtime: the Win32 handle behind a descriptor, or -1.
        fn _get_osfhandle(fd: i32) -> isize;
    }
    const O_RDONLY: i32 = 0x0000;
    const O_WRONLY: i32 = 0x0001;
    let private = |handle: HANDLE| -> std::io::Result<std::fs::File> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::other("no control pipe"));
        }
        let mut copy: HANDLE = core::ptr::null_mut();
        // SAFETY: duplicates a valid handle of this process into this process, not inheritable;
        // `copy` is written by the call.
        let ok = unsafe {
            let process = GetCurrentProcess();
            DuplicateHandle(
                process,
                handle,
                process,
                &raw mut copy,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `copy` is a fresh handle owned by nobody else.
        Ok(unsafe { std::fs::File::from_raw_handle(copy.cast()) })
    };
    // SAFETY: plain queries of this process's standard handles.
    let (input, output) = unsafe {
        (
            GetStdHandle(STD_INPUT_HANDLE),
            GetStdHandle(STD_OUTPUT_HANDLE),
        )
    };
    let requests = private(input)?;
    let replies = private(output)?;
    // SAFETY: single-threaded process start (no plug-in loaded yet); the C runtime calls get
    // valid descriptors or NUL-terminated paths, and replacing descriptors 0 and 1 closes only the
    // originals of the pipes duplicated above.
    unsafe {
        if _dup2(2, 1) != 0 {
            let nul = _open(c"NUL".as_ptr(), O_WRONLY);
            if nul >= 0 {
                _dup2(nul, 1);
                _close(nul);
            }
        }
        let nul = _open(c"NUL".as_ptr(), O_RDONLY);
        if nul >= 0 {
            _dup2(nul, 0);
            _close(nul);
        }
        let error = GetStdHandle(STD_ERROR_HANDLE);
        let out = if error.is_null() || error == INVALID_HANDLE_VALUE {
            _get_osfhandle(1) as HANDLE
        } else {
            error
        };
        SetStdHandle(STD_OUTPUT_HANDLE, out);
        SetStdHandle(STD_INPUT_HANDLE, _get_osfhandle(0) as HANDLE);
    }
    Ok((requests, replies))
}

/// The control frames read so far; `None` is the end of the pipe.
type Frames = Receiver<Option<Vec<u8>>>;

/// Reads control frames on its own thread; `None` marks the end of the pipe. Every frame (and the
/// end) signals `wake`.
fn spawn_reader(
    pipe: std::fs::File,
    wake: Arc<WinEvent>,
) -> std::io::Result<(Frames, JoinHandle<()>)> {
    let (tx, rx) = channel();
    let reader = std::thread::Builder::new()
        .name("hyperion sandbox requests".to_owned())
        .spawn(move || {
            let mut input = std::io::BufReader::new(pipe);
            loop {
                let frame = read_frame(&mut input).ok().flatten();
                let end = frame.is_none();
                let sent = tx.send(frame).is_ok();
                wake.set();
                if end || !sent {
                    break;
                }
            }
        })?;
    Ok((rx, reader))
}

/// The frame of `reply`, or of the error that says it is too large to send: a plug-in state over
/// [`super::wire::MAX_FRAME`] fails its call and leaves the sandbox running.
fn encode_reply(reply: &Reply) -> Vec<u8> {
    let frame = reply.encode();
    match too_large(&frame) {
        Some(error) => Reply::Err(error).encode(),
        None => frame,
    }
}

/// Sandbox process entry point (after [`SANDBOX_FLAG`]). Returns the process exit code.
pub fn run_sandbox() -> i32 {
    watch_parent();
    // The plug-in's calls (its editor too) run on this thread, as on an application's UI
    // thread, which has OLE.
    crate::scan::init_com();
    if let Some(folder) = std::env::var_os(crate::clap::PRESET_CACHE_ENV)
        && !folder.is_empty()
    {
        crate::clap::set_preset_cache_folder(Some(folder.into()));
    }
    let (requests_pipe, mut replies) = match take_control_pipes() {
        Ok(pipes) => pipes,
        Err(_) => return 2,
    };
    *PROGRESS_PIPE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = replies.try_clone().ok();
    let Ok(wake) = WinEvent::new().map(Arc::new) else {
        return 2;
    };
    let Ok((requests, reader)) = spawn_reader(requests_pipe, Arc::clone(&wake)) else {
        return 2;
    };
    let mut host = Host::new(Arc::clone(&wake));
    // Ends with `Shutdown` or when the application closes the pipe (or it breaks).
    'serve: loop {
        loop {
            let frame = match requests.try_recv() {
                Ok(Some(frame)) => frame,
                Ok(None) | Err(TryRecvError::Disconnected) => break 'serve,
                Err(TryRecvError::Empty) => break,
            };
            let request = match Request::decode(&frame) {
                Ok(request) => request,
                Err(e) => {
                    let _ = write_frame(
                        &mut replies,
                        &Reply::Err(PluginError::Rejected(e.to_string())).encode(),
                    );
                    continue;
                }
            };
            let shutdown = request == Request::Shutdown;
            // This thread owns the editor's windows and takes no window message while it
            // handles the request: the application must not read that as a hung editor.
            if write_frame(&mut replies, &Reply::Taken.encode()).is_err() {
                break 'serve;
            }
            let reply = host.handle(request);
            if write_frame(&mut replies, &encode_reply(&reply)).is_err() || shutdown {
                break 'serve;
            }
        }
        host.pump_messages();
        let due = host.idle_if_due();
        pump::wait(wake.handle(), pump::until(due), Messages::All);
    }
    // The application is gone or done with this process: a plug-in that hangs in the teardown
    // below must not keep it alive (nothing would end it once the application's job is gone).
    std::thread::spawn(|| {
        std::thread::sleep(TEARDOWN_LIMIT);
        std::process::exit(TEARDOWN_EXIT);
    });
    host.editor = None;
    host.stop_audio();
    if let Some(processor) = &mut host.processor {
        processor.release();
    }
    let _ = replies.flush();
    crate::clap::shutdown_preset_discovery();
    // The reader may still wait for a frame that will never come.
    super::join_reader(reader);
    // The instance goes first, then the modules kept for the session run their exit functions.
    drop(host);
    crate::vst3::module::release_session_modules();
    0
}

/// The samples of an audio source whose reader the application sent whole
/// ([`AraSamples`]); the plug-in reads them from its own threads.
struct WireSource {
    channels: usize,
    /// Interleaved samples; `None`: silence.
    data: Option<Vec<f32>>,
}

impl WireSource {
    fn new(samples: AraSamples) -> Result<Self, AraWireError> {
        let bad = |what: &str| AraWireError::BadValue(what.to_owned());
        match samples {
            AraSamples::Silence { channels } => Ok(Self {
                channels: usize::from(channels),
                data: None,
            }),
            AraSamples::Streamed { .. } => Err(bad("a streamed source needs the sample bridge")),
            AraSamples::Interleaved { channels, data } => {
                let channels = usize::from(channels);
                if channels == 0 || data.len() % channels != 0 {
                    return Err(bad("audio source samples do not fill whole frames"));
                }
                Ok(Self {
                    channels,
                    data: Some(data),
                })
            }
        }
    }
}

impl AraAudioSource for WireSource {
    fn channels(&self) -> usize {
        self.channels
    }

    fn read(&self, position: i64, out: &mut [&mut [f32]]) -> bool {
        let Ok(start) = usize::try_from(position) else {
            return false;
        };
        let frames = out.first().map_or(0, |c| c.len());
        let Some(data) = &self.data else {
            out.iter_mut().for_each(|c| c.fill(0.0));
            return true;
        };
        if start
            .checked_add(frames)
            .is_none_or(|end| end * self.channels > data.len())
        {
            return false;
        }
        for (c, channel) in out.iter_mut().enumerate() {
            for (i, slot) in channel.iter_mut().enumerate() {
                *slot = data[(start + i) * self.channels + c];
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperion_core::{ProcessStatus, ProcessorError};

    struct Quiet;

    impl Processor for Quiet {
        fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
            Ok(())
        }

        fn process(&mut self, _ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
            ProcessStatus::Continue
        }
    }

    /// A block asked for that the audio thread left behind when it stopped is not one the next
    /// audio thread finds.
    #[test]
    fn a_block_asked_for_before_a_stop_is_not_answered_after_it() {
        let link = Arc::new(Link {
            region: Region::create(Layout::new(64, 2, 8, 3)).unwrap(),
            request: WinEvent::new().unwrap(),
            done: WinEvent::new().unwrap(),
        });
        let header = link.region.header();
        header.done_seq.store(4, Ordering::Release);
        header.request_seq.store(5, Ordering::Release);
        let mut host = Host::new(Arc::new(WinEvent::new().unwrap()));
        host.link = Some(Arc::clone(&link));
        host.audio = Some(AudioThread {
            stop: Arc::new(AtomicBool::new(false)),
            handle: std::thread::spawn(|| Box::new(Quiet) as Box<dyn Processor>),
        });
        host.stop_audio();
        assert!(host.processor.is_some(), "the processor came back");
        assert_eq!(header.done_seq.load(Ordering::Acquire), 5);
    }
}
