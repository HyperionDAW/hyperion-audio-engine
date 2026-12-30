//! An ARA document controller and the host interfaces it calls back into (public ARA SDK
//! `ARAInterface.h`, ARA 2.0 final): audio access, archiving, content access, model update and
//! playback control.
//!
//! Every call into the plug-in runs inside the crash shield; a fault marks the document dead and
//! later calls fail without touching plug-in code. The callbacks never unwind into the plug-in.
//! Model graph objects (musical contexts, audio sources, regions) are in the `model` module.

use std::any::Any;
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::addr_of;
use std::sync::{Arc, Mutex, MutexGuard};

use super::{AraFactoryError, AraFactoryInfo, HOST_API_GENERATION, RawFactory, read_factory};

type Ref = *mut c_void;

mod binding;
mod content;
mod model;

pub use binding::{AraBindingId, AraRenderer, AraRoles};
pub use content::{
    AraAnalysisProgress, AraAnalysisState, AraBarSignature, AraChord, AraContent, AraContentChange,
    AraContentGrade, AraContentRange, AraContentRead, AraContentTarget, AraContentType,
    AraContentUpdateFlags, AraKeySignature, AraNote, AraTempoEntry, AraTimelineError, AraTuning,
    MAX_CONTENT_EVENTS, MAX_PENDING_NOTICES, validate_timeline,
};
pub use model::{
    AraAudioModification, AraAudioSourceInfo, AraColor, AraMusicalContext, AraObjectId,
    AraObjectKind, AraPlaybackRegion, AraRegionSequence, transformation,
};

// ---------------------------------------------------------------------------------------------
// C layout (ARAInterface.h)
// ---------------------------------------------------------------------------------------------

/// `ARAAudioAccessControllerInterface`.
#[repr(C)]
struct AudioAccessInterface {
    struct_size: usize,
    create_audio_reader_for_source: unsafe extern "C" fn(Ref, Ref, i32) -> Ref,
    read_audio_samples: unsafe extern "C" fn(Ref, Ref, i64, i64, *const *mut c_void) -> i32,
    destroy_audio_reader: unsafe extern "C" fn(Ref, Ref),
}

/// `ARAArchivingControllerInterface`.
#[repr(C)]
struct ArchivingInterface {
    struct_size: usize,
    get_archive_size: unsafe extern "C" fn(Ref, Ref) -> usize,
    read_bytes_from_archive: unsafe extern "C" fn(Ref, Ref, usize, usize, *mut u8) -> i32,
    write_bytes_to_archive: unsafe extern "C" fn(Ref, Ref, usize, usize, *const u8) -> i32,
    notify_document_archiving_progress: unsafe extern "C" fn(Ref, f32),
    notify_document_unarchiving_progress: unsafe extern "C" fn(Ref, f32),
    get_document_archive_id: unsafe extern "C" fn(Ref, Ref) -> *const c_char,
}

/// `ARAContentAccessControllerInterface`.
#[repr(C)]
struct ContentAccessInterface {
    struct_size: usize,
    is_musical_context_content_available: unsafe extern "C" fn(Ref, Ref, i32) -> i32,
    get_musical_context_content_grade: unsafe extern "C" fn(Ref, Ref, i32) -> i32,
    create_musical_context_content_reader:
        unsafe extern "C" fn(Ref, Ref, i32, *const c_void) -> Ref,
    is_audio_source_content_available: unsafe extern "C" fn(Ref, Ref, i32) -> i32,
    get_audio_source_content_grade: unsafe extern "C" fn(Ref, Ref, i32) -> i32,
    create_audio_source_content_reader: unsafe extern "C" fn(Ref, Ref, i32, *const c_void) -> Ref,
    get_content_reader_event_count: unsafe extern "C" fn(Ref, Ref) -> i32,
    get_content_reader_data_for_event: unsafe extern "C" fn(Ref, Ref, i32) -> *const c_void,
    destroy_content_reader: unsafe extern "C" fn(Ref, Ref),
}

/// `ARAModelUpdateControllerInterface` (2.3 final: with `notifyDocumentDataChanged`).
#[repr(C)]
struct ModelUpdateInterface {
    struct_size: usize,
    notify_audio_source_analysis_progress: unsafe extern "C" fn(Ref, Ref, i32, f32),
    notify_audio_source_content_changed: unsafe extern "C" fn(Ref, Ref, *const c_void, i32),
    notify_audio_modification_content_changed: unsafe extern "C" fn(Ref, Ref, *const c_void, i32),
    notify_playback_region_content_changed: unsafe extern "C" fn(Ref, Ref, *const c_void, i32),
    notify_document_data_changed: unsafe extern "C" fn(Ref),
}

/// `ARAPlaybackControllerInterface`.
#[repr(C)]
struct PlaybackInterface {
    struct_size: usize,
    request_start_playback: unsafe extern "C" fn(Ref),
    request_stop_playback: unsafe extern "C" fn(Ref),
    request_set_playback_position: unsafe extern "C" fn(Ref, f64),
    request_set_cycle_range: unsafe extern "C" fn(Ref, f64, f64),
    request_enable_cycle: unsafe extern "C" fn(Ref, i32),
}

/// `ARADocumentControllerHostInstance`.
#[repr(C)]
struct HostInstance {
    struct_size: usize,
    audio_access_ref: Ref,
    audio_access: *const AudioAccessInterface,
    archiving_ref: Ref,
    archiving: *const ArchivingInterface,
    content_access_ref: Ref,
    content_access: *const ContentAccessInterface,
    model_update_ref: Ref,
    model_update: *const ModelUpdateInterface,
    playback_ref: Ref,
    playback: *const PlaybackInterface,
}

/// `ARADocumentProperties`.
#[repr(C)]
struct DocumentProperties {
    struct_size: usize,
    name: *const c_char,
}

/// `ARAInterfaceConfiguration`. Packed like every SDK record (1 byte on x86, natural on ARM): the
/// assert slot pointer sits right after the 4-byte generation (offset 12 on x86-64).
#[cfg_attr(any(target_arch = "x86", target_arch = "x86_64"), repr(C, packed))]
#[cfg_attr(not(any(target_arch = "x86", target_arch = "x86_64")), repr(C))]
struct InterfaceConfiguration {
    struct_size: usize,
    desired_api_generation: i32,
    assert_function_address: *const AssertFunction,
}

type AssertFunction = unsafe extern "C" fn(i32, *const c_void, *const c_char);

/// `ARADocumentControllerInstance`.
#[repr(C)]
struct ControllerInstance {
    struct_size: usize,
    controller_ref: Ref,
    interface: *const ControllerInterface,
}

/// `ARADocumentControllerInterface` up to `storeObjectsToArchive` (the 2.0 final calls the host
/// needs here; the model graph calls in between are typed in the `model` module).
#[repr(C)]
struct ControllerInterface {
    struct_size: usize,
    destroy_document_controller: Option<unsafe extern "C" fn(Ref)>,
    get_factory: Option<unsafe extern "C" fn(Ref) -> *const RawFactory>,
    begin_editing: Option<unsafe extern "C" fn(Ref)>,
    end_editing: Option<unsafe extern "C" fn(Ref)>,
    notify_model_updates: Option<unsafe extern "C" fn(Ref)>,
    begin_restoring_document_from_archive: *const c_void,
    end_restoring_document_from_archive: *const c_void,
    store_document_to_archive: *const c_void,
    update_document_properties: Option<unsafe extern "C" fn(Ref, *const DocumentProperties)>,
    /// `createMusicalContext` … `getPlaybackRegionHeadAndTailTime` (36 calls).
    model_graph: [*const c_void; 36],
    restore_objects_from_archive: Option<unsafe extern "C" fn(Ref, Ref, *const c_void) -> i32>,
    store_objects_to_archive: Option<unsafe extern "C" fn(Ref, Ref, *const c_void) -> i32>,
}

/// The smallest controller interface this host binds (through `storeObjectsToArchive`).
const CONTROLLER_INTERFACE_MIN_SIZE: usize = size_of::<ControllerInterface>();

// ---------------------------------------------------------------------------------------------
// Host side
// ---------------------------------------------------------------------------------------------

/// The samples of one audio source, read by the plug-in from any thread (it must not block on
/// the engine; reads come from decoded file data).
pub trait AraAudioSource: Send + Sync {
    /// Channel count.
    fn channels(&self) -> usize;
    /// Fills each channel slice (all of one length) with samples from `position`; `false` when
    /// the range is outside the source.
    fn read(&self, position: i64, out: &mut [&mut [f32]]) -> bool;

    /// A reader of this source was created (`reader` is the document-wide reader id; `wide`:
    /// the plug-in asked for 64-bit samples). Called before the first read of that reader.
    /// A source that serves its samples from elsewhere (the sandbox's streamed sources) tells
    /// its owner; the default does nothing.
    fn reader_opened(&self, _reader: usize, _wide: bool) {}

    /// The reader `reader` was destroyed; no read of it follows.
    fn reader_closed(&self, _reader: usize) {}

    /// [`Self::read`] on behalf of `reader`; the default ignores the reader.
    fn read_for(&self, _reader: usize, position: i64, out: &mut [&mut [f32]]) -> bool {
        self.read(position, out)
    }
}

/// What the plug-in told or asked the host through its controller interfaces.
#[derive(Debug, Clone, PartialEq)]
pub enum AraHostEvent {
    /// Analysis progress of an audio source (`state`: 0 started, 1 updated, 2 completed).
    AnalysisProgress {
        /// The audio source host ref.
        audio_source: usize,
        /// 0 started, 1 updated, 2 completed.
        state: i32,
        /// Progress, 0..=1.
        value: f32,
    },
    /// The analysed content of an audio source changed.
    AudioSourceContentChanged {
        /// The audio source host ref.
        audio_source: usize,
        /// `ARAContentUpdateFlags`.
        flags: i32,
    },
    /// The content of an audio modification changed.
    AudioModificationContentChanged {
        /// The audio modification host ref.
        audio_modification: usize,
        /// `ARAContentUpdateFlags`.
        flags: i32,
    },
    /// The content of a playback region changed.
    PlaybackRegionContentChanged {
        /// The playback region host ref.
        playback_region: usize,
        /// `ARAContentUpdateFlags`.
        flags: i32,
    },
    /// Private document data changed (the project needs saving).
    DocumentDataChanged,
    /// Archiving progress, 0..=1.
    ArchivingProgress(f32),
    /// Unarchiving progress, 0..=1.
    UnarchivingProgress(f32),
    /// The plug-in asks the transport to start.
    StartPlayback,
    /// The plug-in asks the transport to stop.
    StopPlayback,
    /// The plug-in asks for a playhead position in seconds.
    SetPlaybackPosition(f64),
    /// The plug-in asks for a cycle range in seconds.
    SetCycleRange {
        /// Start in seconds.
        start: f64,
        /// Length in seconds.
        duration: f64,
    },
    /// The plug-in asks to turn the cycle on or off.
    EnableCycle(bool),
    /// A failed assertion the plug-in reported about a host call.
    Assert {
        /// `ARAAssertCategory`.
        category: i32,
        /// The plug-in's text.
        diagnosis: String,
    },
}

struct Reader {
    source: Arc<dyn AraAudioSource>,
    f64: bool,
}

/// An archive being read during `restoreObjectsFromArchive`.
struct ArchiveReader<'a> {
    data: &'a [u8],
    archive_id: &'a CStr,
}

/// An archive being written during `storeObjectsToArchive`.
struct ArchiveWriter {
    data: Mutex<Vec<u8>>,
}

/// State behind every host ref of one document controller.
#[derive(Default)]
struct HostState {
    sources: Mutex<HashMap<usize, Arc<dyn AraAudioSource>>>,
    readers: Mutex<HashMap<usize, Reader>>,
    next_reader: Mutex<usize>,
    events: Mutex<Vec<AraHostEvent>>,
    /// Content changes the plug-in announced, for `take_content_changes`.
    changes: Mutex<Vec<content::RawNotice>>,
    /// Analysis progress, for `take_analysis_progress`.
    progress: Mutex<Vec<content::RawNotice>>,
    /// The tempo map and bar signatures the host offers per musical context (host ref).
    timelines: Mutex<HashMap<usize, Timeline>>,
    /// Open musical-context content readers (the events are host-owned until destroyed).
    content_readers: Mutex<HashMap<usize, Box<ContentReader>>>,
    next_content_reader: Mutex<usize>,
}

/// The musical context content the host offers.
#[derive(Clone, Default)]
struct Timeline {
    tempo: Vec<AraTempoEntry>,
    bars: Vec<AraBarSignature>,
}

/// `ARAContentTempoEntry`.
#[repr(C)]
#[derive(Clone, Copy)]
struct RawTempoEntry {
    time_position: f64,
    quarter_position: f64,
}

/// `ARAContentBarSignature`.
#[repr(C)]
#[derive(Clone, Copy)]
struct RawBarSignature {
    numerator: i32,
    denominator: i32,
    position: f64,
}

/// A copy of the events of one content type, taken when the reader was made; the plug-in's
/// event pointers stay valid until `destroyContentReader` (the vectors never change).
enum ContentReader {
    Tempo(Vec<RawTempoEntry>),
    Bars(Vec<RawBarSignature>),
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Runs a callback body; a panic gives `default` instead of unwinding into the plug-in.
fn callback<R>(default: R, f: impl FnOnce() -> R) -> R {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(default)
}

/// The host state behind a controller host ref.
///
/// # Safety
/// `r` must be a host ref this module handed out (a live `HostState`) or null.
unsafe fn state<'a>(r: Ref) -> Option<&'a HostState> {
    // SAFETY: per the contract, non-null refs point at a `HostState` boxed by `AraDocument`,
    // which outlives its controller.
    unsafe { r.cast::<HostState>().as_ref() }
}

fn push(r: Ref, event: AraHostEvent) {
    // SAFETY: every controller host ref is the document's `HostState`.
    if let Some(s) = unsafe { state(r) } {
        lock(&s.events).push(event);
    }
}

// Audio access ---------------------------------------------------------------------------------

unsafe extern "C" fn create_audio_reader(ctrl: Ref, source: Ref, use_f64: i32) -> Ref {
    callback(std::ptr::null_mut(), || {
        // SAFETY: `ctrl` is the host ref given to the plug-in.
        let Some(s) = (unsafe { state(ctrl) }) else {
            return std::ptr::null_mut();
        };
        let Some(source) = lock(&s.sources).get(&(source as usize)).cloned() else {
            return std::ptr::null_mut();
        };
        let mut next = lock(&s.next_reader);
        *next += 1;
        let id = *next;
        drop(next);
        source.reader_opened(id, use_f64 != 0);
        lock(&s.readers).insert(
            id,
            Reader {
                source,
                f64: use_f64 != 0,
            },
        );
        id as Ref
    })
}

/// Most frames one `readAudioSamples` call may ask for. The host sizes a scratch block from the
/// plug-in's count, and a failed allocation aborts the process (no unwind to catch), so a wrong
/// or hostile count is refused instead. 2^20 frames is about 22 s at 48 kHz, far above the
/// blocks analysis plug-ins read (thousands of frames), and 4 MiB per channel at most.
pub const MAX_READ_FRAMES: usize = 1 << 20;

/// Largest document archive a plug-in may write (bytes). Each write grows one buffer to the
/// plug-in's `position + length`; a wrong or hostile value would abort the process on
/// allocation, so writes past this size are refused. 256 MiB is far above real ARA archives
/// (analysis data, typically kilobytes to tens of MiB) and still fits in memory beside a project.
pub const MAX_ARCHIVE_BYTES: usize = 256 << 20;

unsafe extern "C" fn read_audio_samples(
    ctrl: Ref,
    reader: Ref,
    position: i64,
    frames: i64,
    buffers: *const *mut c_void,
) -> i32 {
    callback(0, || {
        // SAFETY: `ctrl` is the host ref given to the plug-in.
        let Some(s) = (unsafe { state(ctrl) }) else {
            return 0;
        };
        let Some((source, wide)) = lock(&s.readers)
            .get(&(reader as usize))
            .map(|r| (r.source.clone(), r.f64))
        else {
            return 0;
        };
        let (Ok(n), false) = (usize::try_from(frames), buffers.is_null()) else {
            return 0;
        };
        if n > MAX_READ_FRAMES {
            return 0;
        }
        let channels = source.channels();
        let mut scratch = vec![vec![0.0f32; n]; channels];
        let ok = {
            let mut views: Vec<&mut [f32]> = scratch.iter_mut().map(Vec::as_mut_slice).collect();
            source.read_for(reader as usize, position, &mut views)
        };
        for (c, data) in scratch.iter().enumerate() {
            // SAFETY: the plug-in passes one buffer per channel of the source, each holding
            // `frames` samples of the width it asked for when it created the reader.
            unsafe {
                let out = *buffers.add(c);
                if out.is_null() {
                    return 0;
                }
                if wide {
                    let out = std::slice::from_raw_parts_mut(out.cast::<f64>(), n);
                    for (o, &v) in out.iter_mut().zip(data) {
                        *o = if ok { f64::from(v) } else { 0.0 };
                    }
                } else {
                    let out = std::slice::from_raw_parts_mut(out.cast::<f32>(), n);
                    for (o, &v) in out.iter_mut().zip(data) {
                        *o = if ok { v } else { 0.0 };
                    }
                }
            }
        }
        i32::from(ok)
    })
}

unsafe extern "C" fn destroy_audio_reader(ctrl: Ref, reader: Ref) {
    callback((), || {
        // SAFETY: `ctrl` is the host ref given to the plug-in.
        if let Some(s) = unsafe { state(ctrl) } {
            let removed = lock(&s.readers).remove(&(reader as usize));
            if let Some(removed) = removed {
                removed.source.reader_closed(reader as usize);
            }
        }
    });
}

static AUDIO_ACCESS: AudioAccessInterface = AudioAccessInterface {
    struct_size: size_of::<AudioAccessInterface>(),
    create_audio_reader_for_source: create_audio_reader,
    read_audio_samples,
    destroy_audio_reader,
};

// Archiving ------------------------------------------------------------------------------------

unsafe extern "C" fn get_archive_size(_: Ref, reader: Ref) -> usize {
    callback(0, || {
        // SAFETY: reader refs are `ArchiveReader`s alive for the restore call that passed them.
        unsafe { reader.cast::<ArchiveReader<'_>>().as_ref() }.map_or(0, |r| r.data.len())
    })
}

unsafe extern "C" fn read_bytes_from_archive(
    _: Ref,
    reader: Ref,
    position: usize,
    length: usize,
    buffer: *mut u8,
) -> i32 {
    callback(0, || {
        // SAFETY: as in `get_archive_size`.
        let Some(r) = (unsafe { reader.cast::<ArchiveReader<'_>>().as_ref() }) else {
            return 0;
        };
        let Some(bytes) = position
            .checked_add(length)
            .and_then(|end| r.data.get(position..end))
        else {
            return 0;
        };
        if buffer.is_null() {
            return 0;
        }
        // SAFETY: the plug-in's buffer holds `length` bytes; `bytes` has that length.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, length) };
        1
    })
}

unsafe extern "C" fn write_bytes_to_archive(
    _: Ref,
    writer: Ref,
    position: usize,
    length: usize,
    buffer: *const u8,
) -> i32 {
    callback(0, || {
        // SAFETY: writer refs are `ArchiveWriter`s alive for the store call that passed them.
        let Some(w) = (unsafe { writer.cast::<ArchiveWriter>().as_ref() }) else {
            return 0;
        };
        let Some(end) = position
            .checked_add(length)
            .filter(|&end| end <= MAX_ARCHIVE_BYTES)
        else {
            return 0;
        };
        if length == 0 {
            return 1;
        }
        if buffer.is_null() {
            return 0;
        }
        let mut data = lock(&w.data);
        if data.len() < end {
            data.resize(end, 0);
        }
        // SAFETY: the plug-in's buffer holds `length` bytes; the target range was sized above.
        unsafe { std::ptr::copy_nonoverlapping(buffer, data[position..end].as_mut_ptr(), length) };
        1
    })
}

unsafe extern "C" fn archiving_progress(ctrl: Ref, value: f32) {
    callback((), || push(ctrl, AraHostEvent::ArchivingProgress(value)));
}

unsafe extern "C" fn unarchiving_progress(ctrl: Ref, value: f32) {
    callback((), || push(ctrl, AraHostEvent::UnarchivingProgress(value)));
}

unsafe extern "C" fn get_document_archive_id(_: Ref, reader: Ref) -> *const c_char {
    callback(std::ptr::null(), || {
        // SAFETY: as in `get_archive_size`.
        unsafe { reader.cast::<ArchiveReader<'_>>().as_ref() }
            .map_or(std::ptr::null(), |r| r.archive_id.as_ptr())
    })
}

static ARCHIVING: ArchivingInterface = ArchivingInterface {
    struct_size: size_of::<ArchivingInterface>(),
    get_archive_size,
    read_bytes_from_archive,
    write_bytes_to_archive,
    notify_document_archiving_progress: archiving_progress,
    notify_document_unarchiving_progress: unarchiving_progress,
    get_document_archive_id,
};

// Content access: the host offers the musical context's tempo map and bar signatures (set with
// `AraDocument::set_musical_context_timeline`); audio sources have no host content.

/// `kARAContentGradeApproved`: the host's own data is what the user made.
const GRADE_APPROVED: i32 = 3;

/// The timeline of musical context `ctx` if it has content of `content_type`.
fn timeline_has(s: &HostState, ctx: Ref, content_type: i32) -> bool {
    let timelines = lock(&s.timelines);
    let Some(t) = timelines.get(&(ctx as usize)) else {
        return false;
    };
    match content_type {
        20 => !t.tempo.is_empty(),
        21 => !t.bars.is_empty() && !t.tempo.is_empty(),
        _ => false,
    }
}

unsafe extern "C" fn musical_context_available(c: Ref, ctx: Ref, content_type: i32) -> i32 {
    callback(0, || {
        // SAFETY: `c` is the host ref given to the plug-in.
        unsafe { state(c) }.map_or(0, |s| i32::from(timeline_has(s, ctx, content_type)))
    })
}

unsafe extern "C" fn musical_context_grade(c: Ref, ctx: Ref, content_type: i32) -> i32 {
    callback(0, || {
        // SAFETY: as above.
        unsafe { state(c) }.map_or(0, |s| {
            if timeline_has(s, ctx, content_type) {
                GRADE_APPROVED
            } else {
                0
            }
        })
    })
}

/// Reads everything of the type (the range is a hint a reader may ignore).
unsafe extern "C" fn create_musical_context_reader(
    c: Ref,
    ctx: Ref,
    content_type: i32,
    _range: *const c_void,
) -> Ref {
    callback(std::ptr::null_mut(), || {
        // SAFETY: as above.
        let Some(s) = (unsafe { state(c) }) else {
            return std::ptr::null_mut();
        };
        if !timeline_has(s, ctx, content_type) {
            return std::ptr::null_mut();
        }
        let reader = {
            let timelines = lock(&s.timelines);
            let Some(t) = timelines.get(&(ctx as usize)) else {
                return std::ptr::null_mut();
            };
            if content_type == 20 {
                ContentReader::Tempo(
                    t.tempo
                        .iter()
                        .map(|e| RawTempoEntry {
                            time_position: e.time_position,
                            quarter_position: e.quarter_position,
                        })
                        .collect(),
                )
            } else {
                ContentReader::Bars(
                    t.bars
                        .iter()
                        .map(|b| RawBarSignature {
                            numerator: b.numerator,
                            denominator: b.denominator,
                            position: b.position,
                        })
                        .collect(),
                )
            }
        };
        let mut next = lock(&s.next_content_reader);
        *next += 1;
        let id = *next;
        drop(next);
        lock(&s.content_readers).insert(id, Box::new(reader));
        id as Ref
    })
}

unsafe extern "C" fn no_content(_: Ref, _: Ref, _: i32) -> i32 {
    0
}
unsafe extern "C" fn no_reader(_: Ref, _: Ref, _: i32, _: *const c_void) -> Ref {
    std::ptr::null_mut()
}

unsafe extern "C" fn content_event_count(c: Ref, reader: Ref) -> i32 {
    callback(0, || {
        // SAFETY: as above.
        let Some(s) = (unsafe { state(c) }) else {
            return 0;
        };
        let readers = lock(&s.content_readers);
        let n = match readers.get(&(reader as usize)).map(|r| &**r) {
            Some(ContentReader::Tempo(v)) => v.len(),
            Some(ContentReader::Bars(v)) => v.len(),
            None => 0,
        };
        i32::try_from(n).unwrap_or(0)
    })
}

unsafe extern "C" fn content_event_data(c: Ref, reader: Ref, index: i32) -> *const c_void {
    callback(std::ptr::null(), || {
        // SAFETY: as above.
        let Some(s) = (unsafe { state(c) }) else {
            return std::ptr::null();
        };
        let readers = lock(&s.content_readers);
        let Ok(i) = usize::try_from(index) else {
            return std::ptr::null();
        };
        // The event vectors are boxed with their reader and never change, so the pointer stays
        // valid after the lock is released, until `destroyContentReader`.
        match readers.get(&(reader as usize)).map(|r| &**r) {
            Some(ContentReader::Tempo(v)) => v.get(i).map(std::ptr::from_ref).map(<*const _>::cast),
            Some(ContentReader::Bars(v)) => v.get(i).map(std::ptr::from_ref).map(<*const _>::cast),
            None => None,
        }
        .unwrap_or(std::ptr::null())
    })
}

unsafe extern "C" fn content_destroy_reader(c: Ref, reader: Ref) {
    callback((), || {
        // SAFETY: as above.
        if let Some(s) = unsafe { state(c) } {
            lock(&s.content_readers).remove(&(reader as usize));
        }
    });
}

static CONTENT_ACCESS: ContentAccessInterface = ContentAccessInterface {
    struct_size: size_of::<ContentAccessInterface>(),
    is_musical_context_content_available: musical_context_available,
    get_musical_context_content_grade: musical_context_grade,
    create_musical_context_content_reader: create_musical_context_reader,
    is_audio_source_content_available: no_content,
    get_audio_source_content_grade: no_content,
    create_audio_source_content_reader: no_reader,
    get_content_reader_event_count: content_event_count,
    get_content_reader_data_for_event: content_event_data,
    destroy_content_reader: content_destroy_reader,
};

// Model update ---------------------------------------------------------------------------------

/// `ARAContentTimeRange`.
#[repr(C)]
struct ContentTimeRange {
    start: f64,
    duration: f64,
}

/// Queues a notice for polling (the oldest go when the queue is full).
fn queue(list: &Mutex<Vec<content::RawNotice>>, notice: content::RawNotice) {
    let mut list = lock(list);
    if list.len() >= content::MAX_PENDING_NOTICES {
        list.remove(0);
    }
    list.push(notice);
}

/// Records a content change of `kind` (`range` null: the whole object).
fn record_change(ctrl: Ref, kind: AraObjectKind, host: Ref, range: *const c_void, flags: i32) {
    // SAFETY: a non-null range is the plug-in's `ARAContentTimeRange`, valid for this call.
    let range = unsafe { range.cast::<ContentTimeRange>().as_ref() }
        .filter(|r| r.start.is_finite() && r.duration.is_finite() && r.duration >= 0.0)
        .map(|r| AraContentRange {
            start: r.start,
            duration: r.duration,
        });
    // SAFETY: every controller host ref is the document's `HostState`.
    if let Some(s) = unsafe { state(ctrl) } {
        queue(
            &s.changes,
            content::RawNotice::Content {
                kind,
                host: host as usize,
                range,
                flags,
            },
        );
    }
}

unsafe extern "C" fn analysis_progress(ctrl: Ref, source: Ref, progress_state: i32, value: f32) {
    callback((), || {
        // SAFETY: every controller host ref is the document's `HostState`.
        if let Some(s) = unsafe { state(ctrl) } {
            queue(
                &s.progress,
                content::RawNotice::Progress {
                    host: source as usize,
                    state: progress_state,
                    value,
                },
            );
        }
        push(
            ctrl,
            AraHostEvent::AnalysisProgress {
                audio_source: source as usize,
                state: progress_state,
                value,
            },
        );
    });
}
unsafe extern "C" fn source_changed(ctrl: Ref, source: Ref, range: *const c_void, flags: i32) {
    callback((), || {
        record_change(ctrl, AraObjectKind::AudioSource, source, range, flags);
        push(
            ctrl,
            AraHostEvent::AudioSourceContentChanged {
                audio_source: source as usize,
                flags,
            },
        );
    });
}
unsafe extern "C" fn modification_changed(ctrl: Ref, m: Ref, range: *const c_void, flags: i32) {
    callback((), || {
        record_change(ctrl, AraObjectKind::AudioModification, m, range, flags);
        let audio_modification = m as usize;
        push(
            ctrl,
            AraHostEvent::AudioModificationContentChanged {
                audio_modification,
                flags,
            },
        );
    });
}
unsafe extern "C" fn region_changed(ctrl: Ref, region: Ref, range: *const c_void, flags: i32) {
    callback((), || {
        record_change(ctrl, AraObjectKind::PlaybackRegion, region, range, flags);
        let playback_region = region as usize;
        push(
            ctrl,
            AraHostEvent::PlaybackRegionContentChanged {
                playback_region,
                flags,
            },
        );
    });
}
unsafe extern "C" fn document_data_changed(ctrl: Ref) {
    callback((), || push(ctrl, AraHostEvent::DocumentDataChanged));
}

static MODEL_UPDATE: ModelUpdateInterface = ModelUpdateInterface {
    struct_size: size_of::<ModelUpdateInterface>(),
    notify_audio_source_analysis_progress: analysis_progress,
    notify_audio_source_content_changed: source_changed,
    notify_audio_modification_content_changed: modification_changed,
    notify_playback_region_content_changed: region_changed,
    notify_document_data_changed: document_data_changed,
};

// Playback control -----------------------------------------------------------------------------

unsafe extern "C" fn start_playback(ctrl: Ref) {
    callback((), || push(ctrl, AraHostEvent::StartPlayback));
}
unsafe extern "C" fn stop_playback(ctrl: Ref) {
    callback((), || push(ctrl, AraHostEvent::StopPlayback));
}
unsafe extern "C" fn set_position(ctrl: Ref, t: f64) {
    callback((), || push(ctrl, AraHostEvent::SetPlaybackPosition(t)));
}
unsafe extern "C" fn set_cycle(ctrl: Ref, start: f64, duration: f64) {
    callback((), || {
        push(ctrl, AraHostEvent::SetCycleRange { start, duration })
    });
}
unsafe extern "C" fn enable_cycle(ctrl: Ref, on: i32) {
    callback((), || push(ctrl, AraHostEvent::EnableCycle(on != 0)));
}

static PLAYBACK: PlaybackInterface = PlaybackInterface {
    struct_size: size_of::<PlaybackInterface>(),
    request_start_playback: start_playback,
    request_stop_playback: stop_playback,
    request_set_playback_position: set_position,
    request_set_cycle_range: set_cycle,
    request_enable_cycle: enable_cycle,
};

// ARA initialization ---------------------------------------------------------------------------

/// Failed assertions reported by plug-ins (no document ref is passed, so they are collected
/// process-wide and handed to the next document that asks).
static ASSERTS: Mutex<Vec<AraHostEvent>> = Mutex::new(Vec::new());

unsafe extern "C" fn host_assert(category: i32, _: *const c_void, diagnosis: *const c_char) {
    callback((), || {
        let diagnosis = if diagnosis.is_null() {
            String::new()
        } else {
            // SAFETY: the plug-in passes a NUL-terminated text or null.
            unsafe { CStr::from_ptr(diagnosis) }
                .to_string_lossy()
                .into_owned()
        };
        lock(&ASSERTS).push(AraHostEvent::Assert {
            category,
            diagnosis,
        });
    });
}

/// One initialized factory: how many live documents use it, and its own assert function slot.
///
/// The SDK lets a plug-in read and replace the function in the slot it is given, from any of its
/// threads. Each factory gets its own slot, so one plug-in's write never races another plug-in's
/// read; the host itself never reads or writes the slot after creating it. The slot is boxed
/// (stable address) and dropped only after the factory's `uninitializeARA` returned.
struct FactoryUse {
    key: usize,
    uses: usize,
    _assert_slot: Box<std::cell::UnsafeCell<AssertFunction>>,
}

/// Initialized factories (ARA is initialized once per factory).
static INITIALIZED: Mutex<Vec<FactoryUse>> = Mutex::new(Vec::new());

// ---------------------------------------------------------------------------------------------
// Document
// ---------------------------------------------------------------------------------------------

/// Why a document controller could not be created or used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AraDocumentError {
    /// The factory record cannot be used.
    Factory(AraFactoryError),
    /// The factory does not support the host's API generation.
    Generation,
    /// The factory has no `initializeARAWithConfiguration` / `createDocumentControllerWithDocument`.
    MissingEntry(&'static str),
    /// The plug-in returned no controller or a broken one.
    BadController(String),
    /// Plug-in code faulted; the document is unusable.
    Crashed(String),
    /// A call reported failure.
    Failed(&'static str),
    /// A model graph edit outside `begin_editing` / `end_editing`.
    NotEditing,
    /// No live model object of the needed kind has this id.
    UnknownObject(AraObjectId),
    /// The object is still referred to by another one.
    InUse(AraObjectId),
    /// A value the SDK does not allow.
    BadValue(&'static str),
    /// The archive was written with a document archive id the factory neither writes nor reads
    /// (its own `documentArchiveID` or one of its `compatibleDocumentArchiveIDs`).
    ForeignArchive(String),
    /// The archive was written by another plug-in factory (`factoryID`) than this document's.
    ForeignFactory(String),
    /// The archive envelope has a version this host does not know.
    ArchiveVersion(i32),
    /// The plug-in has no content of this type for the object (`is*ContentAvailable` said no).
    ContentUnavailable(AraContentType),
}

impl std::fmt::Display for AraDocumentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Factory(e) => write!(f, "ARA factory: {e}"),
            Self::Generation => write!(f, "the ARA factory does not support ARA 2.0"),
            Self::MissingEntry(what) => write!(f, "the ARA factory has no {what}"),
            Self::BadController(why) => write!(f, "broken ARA document controller: {why}"),
            Self::Crashed(why) => write!(f, "ARA plug-in crashed: {why}"),
            Self::Failed(what) => write!(f, "ARA {what} failed"),
            Self::NotEditing => write!(f, "ARA model edit outside an editing cycle"),
            Self::UnknownObject(id) => write!(f, "no ARA model object {}", id.0),
            Self::InUse(id) => write!(f, "ARA model object {} is still in use", id.0),
            Self::BadValue(what) => write!(f, "ARA: {what}"),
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

impl std::error::Error for AraDocumentError {}

/// An archive of a document's state, as the plug-in wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AraArchive {
    /// The plug-in's document archive id (which format the bytes are in).
    pub archive_id: String,
    /// The bytes.
    pub data: Vec<u8>,
}

/// Version of the host-side archive envelope ([`AraArchiveBytes`]) this build writes.
pub const ARCHIVE_VERSION: i32 = 1;

/// A document (or part of one) archived by the plug-in, as the project file keeps it.
///
/// `data` is exactly the bytes the plug-in wrote through the host's archive writer (nothing is
/// added, so the plug-in reads them back as it wrote them); `archive_version` is the host's own
/// envelope version ([`ARCHIVE_VERSION`], 1 for now) and tells how to read this record, not the
/// plug-in's format. `factory_id` is the plug-in's ARA `factoryID` (what the project format's
/// `AraArchive::factory_id` holds); `archive_id` is the `documentArchiveID` the bytes were
/// written with (the format of `data`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AraArchiveBytes {
    /// The ARA `factoryID` of the plug-in factory that wrote `data`.
    pub factory_id: String,
    /// The `documentArchiveID` the plug-in wrote `data` with. Empty (a project file that saved
    /// none) means the factory's own `documentArchiveID` on restore.
    pub archive_id: String,
    /// The host's envelope version ([`ARCHIVE_VERSION`]).
    pub archive_version: i32,
    /// The plug-in's archive bytes.
    pub data: Vec<u8>,
}

/// Which objects a partial archive stores (`ARAStoreObjectsFilter`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AraStoreFilter {
    /// Include the plug-in's private document state.
    pub document_data: bool,
    /// Audio sources (live [`AraObjectId`]s) to store.
    pub audio_sources: Vec<AraObjectId>,
    /// Audio modifications (live [`AraObjectId`]s) to store.
    pub audio_modifications: Vec<AraObjectId>,
}

/// An archived persistent id and the id of the object it is restored into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AraIdMap {
    /// The object's persistent id in the archive.
    pub archive_id: String,
    /// The persistent id of the object in the current graph (the same id when unchanged).
    pub current_id: String,
}

impl AraIdMap {
    /// An object whose persistent id is the same in the archive and the graph.
    #[must_use]
    pub fn same(id: &str) -> Self {
        Self {
            archive_id: id.to_owned(),
            current_id: id.to_owned(),
        }
    }
}

/// Which archived objects a partial restore applies (`ARARestoreObjectsFilter`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AraRestoreFilter {
    /// Restore the plug-in's private document state.
    pub document_data: bool,
    /// Archived audio sources to restore (by persistent id).
    pub audio_sources: Vec<AraIdMap>,
    /// Archived audio modifications to restore (by persistent id).
    pub audio_modifications: Vec<AraIdMap>,
}

/// `ARAStoreObjectsFilter` (packed like every SDK record).
#[cfg_attr(any(target_arch = "x86", target_arch = "x86_64"), repr(C, packed))]
#[cfg_attr(not(any(target_arch = "x86", target_arch = "x86_64")), repr(C))]
struct StoreFilterRecord {
    struct_size: usize,
    document_data: i32,
    source_count: usize,
    sources: *const Ref,
    modification_count: usize,
    modifications: *const Ref,
}

/// `ARARestoreObjectsFilter` (packed like every SDK record).
#[cfg_attr(any(target_arch = "x86", target_arch = "x86_64"), repr(C, packed))]
#[cfg_attr(not(any(target_arch = "x86", target_arch = "x86_64")), repr(C))]
struct RestoreFilterRecord {
    struct_size: usize,
    document_data: i32,
    source_count: usize,
    source_archive_ids: *const *const c_char,
    source_current_ids: *const *const c_char,
    modification_count: usize,
    modification_archive_ids: *const *const c_char,
    modification_current_ids: *const *const c_char,
}

/// A live ARA document controller of one plug-in factory.
///
/// Not `Send` and not `Sync` (it holds the plug-in's raw controller pointers): it lives on the
/// thread that created it, which is the ARA "document controller thread" (the main thread in the
/// app). Audio reads by the plug-in may come from any of its threads; they only touch the
/// `Mutex`-guarded host state.
pub struct AraDocument {
    factory: *const RawFactory,
    info: AraFactoryInfo,
    controller: Ref,
    interface: *const ControllerInterface,
    host: Box<HostState>,
    /// Always there while the document lives (an option so that [`Drop`] can leave it to a
    /// controller that stays).
    host_instance: Option<Box<HostInstance>>,
    dead: bool,
    /// Keeps the plug-in module loaded while the controller lives.
    _module: Arc<dyn Any + Send + Sync>,
    model: model::ModelGraph,
    /// Plug-in instances bound to this document.
    bindings: Vec<binding::Bound>,
    next_binding: usize,
}

impl std::fmt::Debug for AraDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AraDocument")
            .field("factory", &self.info.factory_id)
            .finish()
    }
}

fn shielded<R>(f: impl FnMut() -> R) -> Result<R, AraDocumentError> {
    crate::shield::call(f).map_err(|fault| AraDocumentError::Crashed(fault.to_string()))
}

impl AraDocument {
    /// Initializes ARA for `factory` (once per factory) and creates a document controller with
    /// a document called `name`.
    ///
    /// # Safety
    /// `factory` must be the ARA factory record of a plug-in module that `module` keeps loaded
    /// (the record and its functions live as long as the module, per the SDK).
    pub unsafe fn create(
        factory: *const RawFactory,
        module: Arc<dyn Any + Send + Sync>,
        name: &str,
    ) -> Result<Self, AraDocumentError> {
        // SAFETY: per the contract, `factory` is a live record; `read_factory` reads only the
        // size it states.
        let info = unsafe { read_factory(factory) }.map_err(AraDocumentError::Factory)?;
        if !info.supports_host_generation() {
            return Err(AraDocumentError::Generation);
        }
        // SAFETY: both fields lie inside the minimum record size that `read_factory` checked;
        // the record may be packed, so they are read unaligned.
        let (initialize, create) = unsafe {
            (
                addr_of!((*factory).initialize).read_unaligned(),
                addr_of!((*factory).create_document_controller).read_unaligned(),
            )
        };
        let initialize = initialize.ok_or(AraDocumentError::MissingEntry(
            "initializeARAWithConfiguration",
        ))?;
        let create = create.ok_or(AraDocumentError::MissingEntry(
            "createDocumentControllerWithDocument",
        ))?;

        let key = factory as usize;
        {
            let mut live = lock(&INITIALIZED);
            if let Some(entry) = live.iter_mut().find(|u| u.key == key) {
                entry.uses += 1;
            } else {
                let assert_slot =
                    Box::new(std::cell::UnsafeCell::new(host_assert as AssertFunction));
                let config = InterfaceConfiguration {
                    struct_size: size_of::<InterfaceConfiguration>(),
                    desired_api_generation: HOST_API_GENERATION.raw(),
                    assert_function_address: assert_slot.get(),
                };
                // SAFETY: `initialize` comes from the live factory and gets a complete
                // configuration that outlives the call; the assert slot lives until after
                // `uninitializeARA` (see `FactoryUse`).
                if let Err(e) = shielded(|| unsafe { initialize((&raw const config).cast()) }) {
                    // The plug-in may have kept the slot's address.
                    std::mem::forget(assert_slot);
                    return Err(e);
                }
                live.push(FactoryUse {
                    key,
                    uses: 1,
                    _assert_slot: assert_slot,
                });
            }
        }

        let host = Box::new(HostState::default());
        let host_ref = (&raw const *host).cast_mut().cast::<c_void>();
        let host_instance = Box::new(HostInstance {
            struct_size: size_of::<HostInstance>(),
            audio_access_ref: host_ref,
            audio_access: &raw const AUDIO_ACCESS,
            archiving_ref: host_ref,
            archiving: &raw const ARCHIVING,
            content_access_ref: host_ref,
            content_access: &raw const CONTENT_ACCESS,
            model_update_ref: host_ref,
            model_update: &raw const MODEL_UPDATE,
            playback_ref: host_ref,
            playback: &raw const PLAYBACK,
        });
        let name = CString::new(name.replace('\0', " ")).unwrap_or_default();
        let properties = DocumentProperties {
            struct_size: size_of::<DocumentProperties>(),
            name: name.as_ptr(),
        };
        let created = shielded(|| {
            // SAFETY: the host instance and properties are complete and outlive the call (the
            // host instance lives as long as the returned document).
            unsafe {
                create(
                    (&raw const *host_instance).cast(),
                    (&raw const properties).cast(),
                )
            }
        });
        let instance = match created {
            Ok(p) => p.cast::<ControllerInstance>(),
            Err(e) => {
                // The plug-in stopped half way and may use the host's records from a thread of
                // its own: they stay, with its module and its ARA set-up.
                leave_to_plugin(host, Some(host_instance), module);
                return Err(e);
            }
        };
        // SAFETY: a non-null instance is the plug-in's controller record; its stated sizes are
        // checked before any later field is used.
        let checked = unsafe { check_instance(instance) };
        let (controller, interface) = match checked {
            Ok(v) => v,
            Err(e) => {
                if instance.is_null() {
                    release_factory(factory);
                } else {
                    // There is a controller, but none that can be destroyed.
                    leave_to_plugin(host, Some(host_instance), module);
                }
                return Err(e);
            }
        };
        Ok(Self {
            factory,
            info,
            controller,
            interface,
            host,
            host_instance: Some(host_instance),
            dead: false,
            _module: module,
            model: model::ModelGraph::default(),
            bindings: Vec::new(),
            next_binding: 0,
        })
    }

    /// The factory record of the plug-in.
    pub fn factory(&self) -> &AraFactoryInfo {
        &self.info
    }

    /// Everything the plug-in reported since the last call (oldest first), with any failed
    /// assertions it raised.
    pub fn take_events(&self) -> Vec<AraHostEvent> {
        let mut events = std::mem::take(&mut *lock(&self.host.events));
        events.append(&mut lock(&ASSERTS));
        events
    }

    fn interface(&self) -> Result<&ControllerInterface, AraDocumentError> {
        if self.dead {
            return Err(AraDocumentError::Crashed("an earlier call faulted".into()));
        }
        // SAFETY: checked in `check_instance`; the plug-in keeps it alive until destroy.
        Ok(unsafe { &*self.interface })
    }

    fn call<R>(&mut self, f: impl FnMut() -> R) -> Result<R, AraDocumentError> {
        let r = shielded(f);
        if r.is_err() {
            self.dead = true;
        }
        r
    }

    /// Opens an editing cycle (model graph changes go between this and [`Self::end_editing`]).
    pub fn begin_editing(&mut self) -> Result<(), AraDocumentError> {
        let f = self
            .interface()?
            .begin_editing
            .ok_or(AraDocumentError::MissingEntry("beginEditing"))?;
        let c = self.controller;
        // SAFETY: a required call of the live controller.
        self.call(|| unsafe { f(c) })?;
        self.model.editing = true;
        Ok(())
    }

    /// Closes the editing cycle.
    pub fn end_editing(&mut self) -> Result<(), AraDocumentError> {
        let f = self
            .interface()?
            .end_editing
            .ok_or(AraDocumentError::MissingEntry("endEditing"))?;
        let c = self.controller;
        // SAFETY: as in `begin_editing`.
        let r = self.call(|| unsafe { f(c) });
        self.model.editing = false;
        r
    }

    /// Lets the plug-in send pending model update notifications now.
    pub fn notify_model_updates(&mut self) -> Result<(), AraDocumentError> {
        let f = self
            .interface()?
            .notify_model_updates
            .ok_or(AraDocumentError::MissingEntry("notifyModelUpdates"))?;
        let c = self.controller;
        // SAFETY: as in `begin_editing`.
        self.call(|| unsafe { f(c) })
    }

    /// Renames the document (in its own editing cycle).
    pub fn rename(&mut self, name: &str) -> Result<(), AraDocumentError> {
        let f = self
            .interface()?
            .update_document_properties
            .ok_or(AraDocumentError::MissingEntry("updateDocumentProperties"))?;
        let name = CString::new(name.replace('\0', " ")).unwrap_or_default();
        let properties = DocumentProperties {
            struct_size: size_of::<DocumentProperties>(),
            name: name.as_ptr(),
        };
        self.begin_editing()?;
        let c = self.controller;
        // SAFETY: inside an editing cycle; the properties outlive the call.
        self.call(|| unsafe { f(c, &raw const properties) })?;
        self.end_editing()
    }

    /// Stores the whole document (`storeObjectsToArchive` without a filter).
    pub fn store(&mut self) -> Result<AraArchive, AraDocumentError> {
        self.store_with(None)
    }

    /// Restores a stored document (`restoreObjectsFromArchive` without a filter, in its own
    /// editing cycle unless one is open).
    ///
    /// # Errors
    /// [`AraDocumentError::ForeignArchive`] when the archive id is not the factory's
    /// `documentArchiveID` or one of its `compatibleDocumentArchiveIDs`.
    pub fn restore(&mut self, archive: &AraArchive) -> Result<(), AraDocumentError> {
        self.restore_with(&archive.archive_id, &archive.data, None)
    }

    /// Archives the whole document for the project file: the plug-in's bytes in an
    /// [`AraArchiveBytes`] envelope (version [`ARCHIVE_VERSION`]). Deterministic: the same
    /// document state gives the same bytes. Not while an editing cycle is open.
    ///
    /// # Errors
    /// [`AraDocumentError::BadValue`] during an editing cycle; [`AraDocumentError::Failed`] when
    /// the plug-in reports failure; [`AraDocumentError::Crashed`] when it faults.
    pub fn store_archive(&mut self) -> Result<AraArchiveBytes, AraDocumentError> {
        self.envelope(None)
    }

    /// Archives only the audio sources and modifications `filter` names (partial persistence,
    /// `ARAStoreObjectsFilter`); the objects must be live audio sources or modifications.
    ///
    /// # Errors
    /// As [`Self::store_archive`], and [`AraDocumentError::UnknownObject`] or
    /// [`AraDocumentError::BadValue`] for an id that is not a live object of its kind.
    pub fn store_archive_partial(
        &mut self,
        filter: &AraStoreFilter,
    ) -> Result<AraArchiveBytes, AraDocumentError> {
        self.envelope(Some(filter))
    }

    /// Restores an archive made by [`Self::store_archive`] into this document. The graph must
    /// hold objects with the archived persistent ids (create them with the same ids, in or
    /// before this call's editing cycle); the call runs inside `beginEditing` / `endEditing`
    /// (its own cycle, or the open one). States of archived objects the graph lacks are ignored
    /// by the plug-in, as the SDK says.
    ///
    /// # Errors
    /// [`AraDocumentError::ArchiveVersion`] for an unknown envelope version,
    /// [`AraDocumentError::ForeignFactory`] for another factory's archive,
    /// [`AraDocumentError::ForeignArchive`] for an archive id the factory neither writes nor
    /// reads; otherwise as [`Self::restore`].
    pub fn restore_archive(&mut self, archive: &AraArchiveBytes) -> Result<(), AraDocumentError> {
        self.restore_envelope(archive, None)
    }

    /// Restores only the archived objects `filter` names, mapping archived persistent ids to the
    /// ids in the current graph (`ARARestoreObjectsFilter`).
    ///
    /// # Errors
    /// As [`Self::restore_archive`].
    pub fn restore_archive_partial(
        &mut self,
        archive: &AraArchiveBytes,
        filter: &AraRestoreFilter,
    ) -> Result<(), AraDocumentError> {
        self.restore_envelope(archive, Some(filter))
    }

    fn envelope(
        &mut self,
        filter: Option<&AraStoreFilter>,
    ) -> Result<AraArchiveBytes, AraDocumentError> {
        let archive = self.store_with(filter)?;
        Ok(AraArchiveBytes {
            factory_id: self.info.factory_id.clone(),
            archive_id: archive.archive_id,
            archive_version: ARCHIVE_VERSION,
            data: archive.data,
        })
    }

    fn restore_envelope(
        &mut self,
        archive: &AraArchiveBytes,
        filter: Option<&AraRestoreFilter>,
    ) -> Result<(), AraDocumentError> {
        if archive.archive_version != ARCHIVE_VERSION {
            return Err(AraDocumentError::ArchiveVersion(archive.archive_version));
        }
        if archive.factory_id != self.info.factory_id {
            return Err(AraDocumentError::ForeignFactory(archive.factory_id.clone()));
        }
        let archive_id = if archive.archive_id.is_empty() {
            self.info.document_archive_id.clone()
        } else {
            archive.archive_id.clone()
        };
        self.restore_with(&archive_id, &archive.data, filter)
    }

    /// The plug-in refs of live objects of `kind` (the filter's object lists).
    fn plugin_refs(
        &self,
        ids: &[AraObjectId],
        kind: AraObjectKind,
    ) -> Result<Vec<Ref>, AraDocumentError> {
        ids.iter()
            .map(|&id| match self.object_kind(id) {
                None => Err(AraDocumentError::UnknownObject(id)),
                Some(k) if k != kind => Err(AraDocumentError::BadValue(
                    "an archive filter lists an object of the wrong kind",
                )),
                Some(_) => self
                    .plugin_ref(id)
                    .map(|r| r as Ref)
                    .ok_or(AraDocumentError::UnknownObject(id)),
            })
            .collect()
    }

    fn store_with(
        &mut self,
        filter: Option<&AraStoreFilter>,
    ) -> Result<AraArchive, AraDocumentError> {
        let f = self
            .interface()?
            .store_objects_to_archive
            .ok_or(AraDocumentError::MissingEntry("storeObjectsToArchive"))?;
        if self.model.editing {
            return Err(AraDocumentError::BadValue(
                "an archive cannot be stored during an editing cycle",
            ));
        }
        let sources = match filter {
            Some(f) => self.plugin_refs(&f.audio_sources, AraObjectKind::AudioSource)?,
            None => Vec::new(),
        };
        let modifications = match filter {
            Some(f) => {
                self.plugin_refs(&f.audio_modifications, AraObjectKind::AudioModification)?
            }
            None => Vec::new(),
        };
        let record = filter.map(|f| StoreFilterRecord {
            struct_size: size_of::<StoreFilterRecord>(),
            document_data: i32::from(f.document_data),
            source_count: sources.len(),
            sources: if sources.is_empty() {
                std::ptr::null()
            } else {
                sources.as_ptr()
            },
            modification_count: modifications.len(),
            modifications: if modifications.is_empty() {
                std::ptr::null()
            } else {
                modifications.as_ptr()
            },
        });
        let record_ptr = record.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
        let writer = ArchiveWriter {
            data: Mutex::new(Vec::new()),
        };
        let w = (&raw const writer).cast_mut().cast::<c_void>();
        let c = self.controller;
        // SAFETY: the writer, the filter record and the ref lists it points to outlive the call;
        // a null filter stores everything.
        let ok = self.call(|| unsafe { f(c, w, record_ptr.cast()) })?;
        if ok == 0 {
            return Err(AraDocumentError::Failed("storeObjectsToArchive"));
        }
        let data = writer
            .data
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(AraArchive {
            archive_id: self.info.document_archive_id.clone(),
            data,
        })
    }

    fn restore_with(
        &mut self,
        archive_id: &str,
        data: &[u8],
        filter: Option<&AraRestoreFilter>,
    ) -> Result<(), AraDocumentError> {
        let f = self
            .interface()?
            .restore_objects_from_archive
            .ok_or(AraDocumentError::MissingEntry("restoreObjectsFromArchive"))?;
        if archive_id != self.info.document_archive_id
            && !self
                .info
                .compatible_archive_ids
                .iter()
                .any(|c| c == archive_id)
        {
            return Err(AraDocumentError::ForeignArchive(archive_id.to_owned()));
        }
        let id = CString::new(archive_id.replace('\0', " ")).unwrap_or_default();
        let reader = ArchiveReader {
            data,
            archive_id: &id,
        };
        let r = (&raw const reader).cast_mut().cast::<c_void>();
        let ids = |maps: &[AraIdMap], pick: fn(&AraIdMap) -> &str| -> Vec<CString> {
            maps.iter()
                .map(|m| CString::new(pick(m).replace('\0', " ")).unwrap_or_default())
                .collect()
        };
        let pointers =
            |list: &[CString]| -> Vec<*const c_char> { list.iter().map(|c| c.as_ptr()).collect() };
        let (source_archive, source_current, mod_archive, mod_current) = match filter {
            Some(f) => (
                ids(&f.audio_sources, |m| &m.archive_id),
                ids(&f.audio_sources, |m| &m.current_id),
                ids(&f.audio_modifications, |m| &m.archive_id),
                ids(&f.audio_modifications, |m| &m.current_id),
            ),
            None => Default::default(),
        };
        let (sa, sc) = (pointers(&source_archive), pointers(&source_current));
        let (ma, mc) = (pointers(&mod_archive), pointers(&mod_current));
        let list = |v: &Vec<*const c_char>| {
            if v.is_empty() {
                std::ptr::null()
            } else {
                v.as_ptr()
            }
        };
        let record = filter.map(|f| RestoreFilterRecord {
            struct_size: size_of::<RestoreFilterRecord>(),
            document_data: i32::from(f.document_data),
            source_count: sa.len(),
            source_archive_ids: list(&sa),
            source_current_ids: list(&sc),
            modification_count: ma.len(),
            modification_archive_ids: list(&ma),
            modification_current_ids: list(&mc),
        });
        let record_ptr = record.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
        // An open editing cycle is the host's rebuild session: the restore belongs inside it.
        let own_cycle = !self.model.editing;
        if own_cycle {
            self.begin_editing()?;
        }
        let c = self.controller;
        // SAFETY: the reader, the filter record and the id lists (and the strings they point to)
        // outlive the call; a null filter restores everything.
        let ok = self.call(|| unsafe { f(c, r, record_ptr.cast()) });
        if own_cycle {
            let ended = self.end_editing();
            if ok.is_ok() {
                ended?;
            }
        }
        if ok? == 0 {
            return Err(AraDocumentError::Failed("restoreObjectsFromArchive"));
        }
        Ok(())
    }
}

/// Checks a controller instance record and its interface.
///
/// # Safety
/// `instance` must be null or the plug-in's live `ARADocumentControllerInstance`.
unsafe fn check_instance(
    instance: *const ControllerInstance,
) -> Result<(Ref, *const ControllerInterface), AraDocumentError> {
    let bad = |why: &str| Err(AraDocumentError::BadController(why.into()));
    if instance.is_null() {
        return bad("no controller");
    }
    // SAFETY: per the contract; the size field is read first and bounds the rest.
    let size = unsafe { addr_of!((*instance).struct_size).read_unaligned() };
    if size < size_of::<ControllerInstance>() {
        return bad("instance record too small");
    }
    // SAFETY: the record is at least our size (checked above).
    let (controller, interface) = unsafe { ((*instance).controller_ref, (*instance).interface) };
    if interface.is_null() {
        return bad("no interface");
    }
    // SAFETY: a non-null interface pointer of a live controller; its size field comes first.
    let isize = unsafe { addr_of!((*interface).struct_size).read() };
    if isize < CONTROLLER_INTERFACE_MIN_SIZE {
        return bad("interface older than ARA 2.0 final");
    }
    // SAFETY: the interface is at least our size (checked above).
    let i = unsafe { &*interface };
    if i.destroy_document_controller.is_none()
        || i.begin_editing.is_none()
        || i.end_editing.is_none()
    {
        return bad("required calls missing");
    }
    Ok((controller, interface))
}

/// Leaks what a controller that was not destroyed may still use: the host's state and interface
/// record (it holds both addresses, and may read audio or report from a thread of its own at any
/// time) and its module.
fn leave_to_plugin(
    host: Box<HostState>,
    instance: Option<Box<HostInstance>>,
    module: Arc<dyn Any + Send + Sync>,
) {
    std::mem::forget((host, instance, module));
}

/// Drops one use of `factory`; the last use uninitializes ARA for it.
fn release_factory(factory: *const RawFactory) {
    let key = factory as usize;
    let mut live = lock(&INITIALIZED);
    let Some(i) = live.iter().position(|u| u.key == key) else {
        return;
    };
    live[i].uses -= 1;
    if live[i].uses > 0 {
        return;
    }
    // Kept until the end of this function: the plug-in may still use its assert slot while it
    // uninitializes.
    let _gone = live.remove(i);
    // SAFETY: the field lies inside the minimum record size; the module is still loaded (the
    // caller holds it).
    let uninitialize = unsafe { addr_of!((*factory).uninitialize).read_unaligned() };
    if let Some(f) = uninitialize {
        // SAFETY: the plug-in's own uninitialize call, after its last controller is gone.
        let _ = shielded(|| unsafe { f() });
    }
}

impl Drop for AraDocument {
    fn drop(&mut self) {
        // Renderers give their regions back and the document drops its plug-in references. A
        // plug-in object still alive (its owner kept it) must go before the controller: the
        // controller and the factory are then left alone (leaked) rather than destroyed under it.
        let instances_gone = self.dead || self.unbind_all();
        if !instances_gone {
            self.dead = true;
        }
        if !self.dead {
            // The SDK wants an empty graph before the controller goes; a failure here marks
            // the document dead (no further plug-in calls).
            let _ = self.destroy_all_objects();
        }
        if !self.dead {
            // SAFETY: checked in `check_instance`; destroyed exactly once.
            if let Some(f) = unsafe { (*self.interface).destroy_document_controller } {
                let c = self.controller;
                // SAFETY: the controller is live and destroyed exactly once.
                if shielded(|| unsafe { f(c) }).is_err() {
                    self.dead = true;
                }
            }
        }
        if self.dead {
            // The controller is still there and keeps calling the host.
            leave_to_plugin(
                std::mem::take(&mut self.host),
                self.host_instance.take(),
                Arc::clone(&self._module),
            );
        } else {
            release_factory(self.factory);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_flags_read_as_what_changed() {
        let all = AraContentUpdateFlags::from_raw(0);
        assert!(all.everything_changed() && all.notes_changed() && all.signal_changed());
        // Only the harmonic scope changed.
        let f = AraContentUpdateFlags::from_raw(0b0_1111);
        assert!(f.key_signatures_changed() && f.chords_changed());
        assert!(!f.notes_changed() && !f.tempo_changed() && !f.bar_signatures_changed());
        assert!(!f.signal_changed() && !f.tuning_changed());
        assert!(f.affects(AraContentType::SheetChords) && !f.affects(AraContentType::TempoEntries));
        // Undefined bits are dropped.
        assert_eq!(AraContentUpdateFlags::from_raw(-1).raw(), 0b1_1111);
    }

    #[test]
    fn analysis_states_round_trip() {
        for s in [
            AraAnalysisState::Started,
            AraAnalysisState::Updated,
            AraAnalysisState::Completed,
        ] {
            assert_eq!(AraAnalysisState::from_raw(s.raw()), Some(s));
        }
        assert_eq!(AraAnalysisState::from_raw(3), None);
    }

    struct Ramp;
    impl AraAudioSource for Ramp {
        fn channels(&self) -> usize {
            2
        }
        fn read(&self, position: i64, out: &mut [&mut [f32]]) -> bool {
            if position < 0 {
                return false;
            }
            for (c, ch) in out.iter_mut().enumerate() {
                for (i, s) in ch.iter_mut().enumerate() {
                    *s = (position as f32 + i as f32) * if c == 0 { 1.0 } else { -1.0 };
                }
            }
            true
        }
    }

    unsafe extern "C" fn initialize(_: *const c_void) {}
    unsafe extern "C" fn ignore(_: Ref) {}

    fn fault() {
        // SAFETY: deliberately unreadable; every caller is inside the shield.
        unsafe { std::hint::black_box(std::ptr::without_provenance::<u8>(16)).read_volatile() };
    }

    unsafe extern "C" fn faulting_destroy(_: Ref) {
        fault();
    }

    unsafe extern "C" fn faulting_create(_: *const c_void, _: *const c_void) -> *const c_void {
        fault();
        std::ptr::null()
    }

    /// A controller record without its interface: it exists, but nothing can destroy it.
    unsafe extern "C" fn unusable_create(_: *const c_void, _: *const c_void) -> *const c_void {
        std::ptr::from_ref(Box::leak(Box::new(ControllerInstance {
            struct_size: size_of::<ControllerInstance>(),
            controller_ref: 1 as Ref,
            interface: std::ptr::null(),
        })))
        .cast()
    }

    /// A working controller whose destroy call faults.
    unsafe extern "C" fn clinging_create(_: *const c_void, _: *const c_void) -> *const c_void {
        let interface = Box::leak(Box::new(ControllerInterface {
            struct_size: size_of::<ControllerInterface>(),
            destroy_document_controller: Some(faulting_destroy),
            get_factory: None,
            begin_editing: Some(ignore),
            end_editing: Some(ignore),
            notify_model_updates: None,
            begin_restoring_document_from_archive: std::ptr::null(),
            end_restoring_document_from_archive: std::ptr::null(),
            store_document_to_archive: std::ptr::null(),
            update_document_properties: None,
            model_graph: [std::ptr::null(); 36],
            restore_objects_from_archive: None,
            store_objects_to_archive: None,
        }));
        std::ptr::from_ref(Box::leak(Box::new(ControllerInstance {
            struct_size: size_of::<ControllerInstance>(),
            controller_ref: 1 as Ref,
            interface,
        })))
        .cast()
    }

    unsafe extern "C" fn no_create(_: *const c_void, _: *const c_void) -> *const c_void {
        std::ptr::null()
    }

    type CreateController = unsafe extern "C" fn(*const c_void, *const c_void) -> *const c_void;

    fn factory(create: CreateController) -> *const RawFactory {
        Box::leak(Box::new(RawFactory {
            struct_size: size_of::<RawFactory>(),
            lowest_generation: 3,
            highest_generation: 6,
            factory_id: c"org.example.ara.cling".as_ptr(),
            initialize: Some(initialize),
            uninitialize: None,
            plug_in_name: c"Cling".as_ptr(),
            vendor: c"Example".as_ptr(),
            information_url: std::ptr::null(),
            version: c"1".as_ptr(),
            create_document_controller: Some(create),
            document_archive_id: c"org.example.ara.cling.1".as_ptr(),
            compatible_archive_ids_count: 0,
            compatible_archive_ids: std::ptr::null(),
            analyzeable_content_types_count: 0,
            analyzeable_content_types: std::ptr::null(),
            playback_transforms: 0,
            supports_audio_file_chunks: 0,
        }))
    }

    /// A controller that was made but cannot be destroyed keeps what it was given: the host's
    /// records (told here by an audio source in them) and its module.
    #[test]
    fn a_controller_that_stays_keeps_the_host_records_and_its_module() {
        assert!(std::hint::black_box(crate::shield::PROTECTED));
        for (create, stays) in [
            (faulting_create as CreateController, true),
            (unusable_create, true),
            (no_create, false),
        ] {
            let module: Arc<dyn Any + Send + Sync> = Arc::new(());
            // SAFETY: a complete, leaked factory record of this test.
            let made = unsafe { AraDocument::create(factory(create), Arc::clone(&module), "d") };
            assert!(made.is_err());
            assert_eq!(Arc::strong_count(&module), 1 + usize::from(stays));
        }

        let module: Arc<dyn Any + Send + Sync> = Arc::new(());
        // SAFETY: as above.
        let doc =
            unsafe { AraDocument::create(factory(clinging_create), Arc::clone(&module), "d") }
                .unwrap();
        let source: Arc<dyn AraAudioSource> = Arc::new(Ramp);
        lock(&doc.host.sources).insert(7, Arc::clone(&source));
        drop(doc);
        assert_eq!(Arc::strong_count(&module), 2, "the module stays loaded");
        assert_eq!(Arc::strong_count(&source), 2, "the host's records stay");
    }

    fn host() -> Box<HostState> {
        Box::new(HostState::default())
    }

    #[test]
    fn host_interfaces_have_the_sdk_layout() {
        let p = size_of::<usize>();
        assert_eq!(size_of::<AudioAccessInterface>(), 4 * p);
        assert_eq!(size_of::<ArchivingInterface>(), 7 * p);
        assert_eq!(size_of::<ContentAccessInterface>(), 10 * p);
        assert_eq!(size_of::<ModelUpdateInterface>(), 6 * p);
        assert_eq!(size_of::<PlaybackInterface>(), 6 * p);
        assert_eq!(size_of::<HostInstance>(), 11 * p);
        assert_eq!(size_of::<ControllerInstance>(), 3 * p);
        #[cfg(target_arch = "x86_64")]
        {
            assert_eq!(size_of::<InterfaceConfiguration>(), 20);
            assert_eq!(
                std::mem::offset_of!(InterfaceConfiguration, assert_function_address),
                12
            );
        }
        #[cfg(target_arch = "aarch64")]
        assert_eq!(size_of::<InterfaceConfiguration>(), 24);
        // structSize + 47 calls through storeObjectsToArchive.
        assert_eq!(size_of::<ControllerInterface>(), 48 * p);
        assert_eq!(
            std::mem::offset_of!(ControllerInterface, restore_objects_from_archive),
            46 * p
        );
    }

    #[test]
    #[allow(
        clippy::float_cmp,
        reason = "exact sample values are copied, not computed"
    )]
    fn the_plug_in_reads_samples_of_a_registered_source_in_both_widths() {
        let h = host();
        let r = (&raw const *h).cast_mut().cast::<c_void>();
        lock(&h.sources).insert(7, Arc::new(Ramp));
        // SAFETY: `r` is a live HostState; buffers below hold 4 samples per channel.
        unsafe {
            assert!(
                create_audio_reader(r, 99 as Ref, 0).is_null(),
                "unknown source"
            );
            let reader = create_audio_reader(r, 7 as Ref, 0);
            assert!(!reader.is_null());
            let (mut a, mut b) = ([0.0f32; 4], [0.0f32; 4]);
            let bufs = [a.as_mut_ptr().cast::<c_void>(), b.as_mut_ptr().cast()];
            assert_eq!(read_audio_samples(r, reader, 10, 4, bufs.as_ptr()), 1);
            assert_eq!(a, [10.0, 11.0, 12.0, 13.0]);
            assert_eq!(b, [-10.0, -11.0, -12.0, -13.0]);
            assert_eq!(read_audio_samples(r, reader, -1, 4, bufs.as_ptr()), 0);
            assert_eq!(a, [0.0; 4], "a failed read leaves silence");
            destroy_audio_reader(r, reader);
            assert_eq!(
                read_audio_samples(r, reader, 0, 4, bufs.as_ptr()),
                0,
                "destroyed"
            );

            let wide = create_audio_reader(r, 7 as Ref, 1);
            let (mut a, mut b) = ([0.0f64; 2], [0.0f64; 2]);
            let bufs = [a.as_mut_ptr().cast::<c_void>(), b.as_mut_ptr().cast()];
            assert_eq!(read_audio_samples(r, wide, 1, 2, bufs.as_ptr()), 1);
            assert_eq!((a, b), ([1.0, 2.0], [-1.0, -2.0]));
        }
    }

    #[test]
    fn archive_reads_and_writes_stay_in_bounds() {
        let id = c"org.test.archive";
        let data = b"hello".to_vec();
        let reader = ArchiveReader {
            data: &data,
            archive_id: id,
        };
        let rr = (&raw const reader).cast_mut().cast::<c_void>();
        let writer = ArchiveWriter {
            data: Mutex::new(Vec::new()),
        };
        let wr = (&raw const writer).cast_mut().cast::<c_void>();
        let mut buf = [0u8; 3];
        // SAFETY: reader/writer are live; `buf` holds 3 bytes.
        unsafe {
            assert_eq!(get_archive_size(std::ptr::null_mut(), rr), 5);
            assert_eq!(
                read_bytes_from_archive(std::ptr::null_mut(), rr, 2, 3, buf.as_mut_ptr()),
                1
            );
            assert_eq!(&buf, b"llo");
            assert_eq!(
                read_bytes_from_archive(std::ptr::null_mut(), rr, 3, 3, buf.as_mut_ptr()),
                0
            );
            assert_eq!(
                read_bytes_from_archive(std::ptr::null_mut(), rr, usize::MAX, 2, buf.as_mut_ptr()),
                0
            );
            assert_eq!(
                CStr::from_ptr(get_document_archive_id(std::ptr::null_mut(), rr)),
                id
            );
            assert_eq!(
                write_bytes_to_archive(std::ptr::null_mut(), wr, 2, 2, b"cd".as_ptr()),
                1
            );
            assert_eq!(
                write_bytes_to_archive(std::ptr::null_mut(), wr, 0, 2, b"ab".as_ptr()),
                1
            );
            assert_eq!(
                write_bytes_to_archive(std::ptr::null_mut(), wr, usize::MAX, 2, b"xx".as_ptr()),
                0
            );
        }
        assert_eq!(*lock(&writer.data), b"abcd");
    }

    #[test]
    #[allow(
        clippy::float_cmp,
        reason = "untouched buffers keep their exact marker value"
    )]
    fn a_huge_frame_count_is_refused_without_allocating() {
        let h = host();
        let r = (&raw const *h).cast_mut().cast::<c_void>();
        lock(&h.sources).insert(7, Arc::new(Ramp));
        let (mut a, mut b) = ([5.0f32; 4], [5.0f32; 4]);
        let bufs = [a.as_mut_ptr().cast::<c_void>(), b.as_mut_ptr().cast()];
        let too_many = i64::try_from(MAX_READ_FRAMES + 1).unwrap_or(i64::MAX);
        // SAFETY: `r` is a live HostState; refused reads never touch the 4-sample buffers.
        unsafe {
            let reader = create_audio_reader(r, 7 as Ref, 0);
            for frames in [i64::MAX, i64::MAX / 2, 1 << 40, too_many, -1] {
                assert_eq!(
                    read_audio_samples(r, reader, 0, frames, bufs.as_ptr()),
                    0,
                    "{frames} frames"
                );
            }
        }
        assert_eq!((a, b), ([5.0; 4], [5.0; 4]));
    }

    #[test]
    fn an_archive_write_past_the_size_limit_is_refused_and_changes_nothing() {
        let writer = ArchiveWriter {
            data: Mutex::new(b"keep".to_vec()),
        };
        let wr = (&raw const writer).cast_mut().cast::<c_void>();
        // SAFETY: the writer is live; refused writes never read the 2-byte source.
        unsafe {
            for (position, length) in [
                (usize::MAX / 2, 2),
                (usize::MAX - 1, 2),
                (MAX_ARCHIVE_BYTES - 1, 2),
                (0, MAX_ARCHIVE_BYTES + 1),
            ] {
                assert_eq!(
                    write_bytes_to_archive(
                        std::ptr::null_mut(),
                        wr,
                        position,
                        length,
                        b"xx".as_ptr()
                    ),
                    0,
                    "position {position}, length {length}"
                );
            }
            // An empty write is fine but never grows the archive.
            assert_eq!(
                write_bytes_to_archive(
                    std::ptr::null_mut(),
                    wr,
                    MAX_ARCHIVE_BYTES,
                    0,
                    b"".as_ptr()
                ),
                1
            );
        }
        assert_eq!(*lock(&writer.data), b"keep");
    }

    #[test]
    fn notifications_and_playback_requests_are_queued_in_order() {
        let h = host();
        let r = (&raw const *h).cast_mut().cast::<c_void>();
        // SAFETY: `r` is a live HostState.
        unsafe {
            analysis_progress(r, 7 as Ref, 1, 0.5);
            source_changed(r, 7 as Ref, std::ptr::null(), 2);
            document_data_changed(r);
            start_playback(r);
            set_position(r, 1.5);
            set_cycle(r, 2.0, 4.0);
            enable_cycle(r, 1);
            stop_playback(r);
            archiving_progress(r, 1.0);
        }
        assert_eq!(
            *lock(&h.events),
            vec![
                AraHostEvent::AnalysisProgress {
                    audio_source: 7,
                    state: 1,
                    value: 0.5
                },
                AraHostEvent::AudioSourceContentChanged {
                    audio_source: 7,
                    flags: 2
                },
                AraHostEvent::DocumentDataChanged,
                AraHostEvent::StartPlayback,
                AraHostEvent::SetPlaybackPosition(1.5),
                AraHostEvent::SetCycleRange {
                    start: 2.0,
                    duration: 4.0
                },
                AraHostEvent::EnableCycle(true),
                AraHostEvent::StopPlayback,
                AraHostEvent::ArchivingProgress(1.0),
            ]
        );
    }
}
