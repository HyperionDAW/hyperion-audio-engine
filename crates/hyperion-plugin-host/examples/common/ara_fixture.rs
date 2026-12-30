//! ARA 2 document controller and plug-in extension instance shared by the test fixtures
//! (`hyperion_test_vst3_ara`, `hyperion_test_clap`): the model graph, archiving, renderers and
//! editor view, written from the public ARA SDK headers (`ARAInterface.h`) independently of the
//! host's own copy. Each fixture supplies its `ARA_FACTORY` record and its own binding entry
//! (VST3 `IPlugInEntryPoint2`, CLAP `org.ara-audio.ara.pluginextension/2`).

#![allow(
    clippy::cast_possible_truncation,
    clippy::unnecessary_cast,
    reason = "test fixture: ARA sizes and enum constants are small"
)]

use std::ffi::{c_char, c_void};

/// `ARAFactory` (ARA 2.0 final layout; 1-byte packing on x86, natural on ARM).
#[cfg_attr(any(target_arch = "x86", target_arch = "x86_64"), repr(C, packed))]
#[cfg_attr(not(any(target_arch = "x86", target_arch = "x86_64")), repr(C))]
pub(crate) struct AraFactory {
    pub(crate) struct_size: usize,
    pub(crate) lowest_supported_api_generation: i32,
    pub(crate) highest_supported_api_generation: i32,
    pub(crate) factory_id: *const c_char,
    pub(crate) initialize_ara_with_configuration: Option<unsafe extern "C" fn(*const c_void)>,
    pub(crate) uninitialize_ara: Option<unsafe extern "C" fn()>,
    pub(crate) plug_in_name: *const c_char,
    pub(crate) manufacturer_name: *const c_char,
    pub(crate) information_url: *const c_char,
    pub(crate) version: *const c_char,
    pub(crate) create_document_controller_with_document: Option<
        unsafe extern "C" fn(
            *const HostInstance,
            *const DocumentProperties,
        ) -> *const ControllerInstance,
    >,
    pub(crate) document_archive_id: *const c_char,
    pub(crate) compatible_document_archive_ids_count: usize,
    pub(crate) compatible_document_archive_ids: *const *const c_char,
    pub(crate) analyzeable_content_types_count: usize,
    pub(crate) analyzeable_content_types: *const i32,
    pub(crate) supported_playback_transformation_flags: i32,
    pub(crate) supports_storing_audio_file_chunks: i32,
}

/// Static data holding raw pointers to other statics.
pub(crate) struct Shared<T>(pub(crate) T);
// SAFETY: the wrapped data is immutable and only points at other immutable statics.
unsafe impl<T> Sync for Shared<T> {}

// ---------------------------------------------------------------------------------------------
// Document controller (ARAInterface.h, 2.0 final): enough to exercise the host interfaces.
// The document name round-trips through the archive as `HYPERION-ARA-DOC:<name>`.
// ---------------------------------------------------------------------------------------------

/// Archive payload prefix.
const ARCHIVE_PREFIX: &[u8] = b"HYPERION-ARA-DOC:";

/// `ARAArchivingControllerInterface` (the calls the fixture uses, in SDK order).
#[repr(C)]
struct HostArchiving {
    struct_size: usize,
    get_archive_size: unsafe extern "C" fn(*mut c_void, *mut c_void) -> usize,
    read_bytes: unsafe extern "C" fn(*mut c_void, *mut c_void, usize, usize, *mut u8) -> i32,
    write_bytes: unsafe extern "C" fn(*mut c_void, *mut c_void, usize, usize, *const u8) -> i32,
    archiving_progress: unsafe extern "C" fn(*mut c_void, f32),
    unarchiving_progress: unsafe extern "C" fn(*mut c_void, f32),
    get_document_archive_id: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const c_char,
}

/// `ARAAudioAccessControllerInterface`.
#[repr(C)]
struct HostAudioAccess {
    struct_size: usize,
    create_reader: unsafe extern "C" fn(*mut c_void, *mut c_void, i32) -> *mut c_void,
    read_samples:
        unsafe extern "C" fn(*mut c_void, *mut c_void, i64, i64, *const *mut c_void) -> i32,
    destroy_reader: unsafe extern "C" fn(*mut c_void, *mut c_void),
}

/// `ARAContentAccessControllerInterface` (the musical context calls and the readers).
#[repr(C)]
struct HostContentAccess {
    struct_size: usize,
    musical_context_available: unsafe extern "C" fn(*mut c_void, *mut c_void, i32) -> i32,
    musical_context_grade: unsafe extern "C" fn(*mut c_void, *mut c_void, i32) -> i32,
    musical_context_reader:
        unsafe extern "C" fn(*mut c_void, *mut c_void, i32, *const ContentRange) -> *mut c_void,
    source_available: *const c_void,
    source_grade: *const c_void,
    source_reader: *const c_void,
    reader_count: unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32,
    reader_data: unsafe extern "C" fn(*mut c_void, *mut c_void, i32) -> *const c_void,
    reader_destroy: unsafe extern "C" fn(*mut c_void, *mut c_void),
}

/// `ARAModelUpdateControllerInterface`.
#[repr(C)]
struct HostModelUpdate {
    struct_size: usize,
    analysis_progress: unsafe extern "C" fn(*mut c_void, *mut c_void, i32, f32),
    source_changed: unsafe extern "C" fn(*mut c_void, *mut c_void, *const ContentRange, i32),
    modification_changed: unsafe extern "C" fn(*mut c_void, *mut c_void, *const ContentRange, i32),
    region_changed: unsafe extern "C" fn(*mut c_void, *mut c_void, *const ContentRange, i32),
    document_data_changed: unsafe extern "C" fn(*mut c_void),
}

/// `ARAContentTimeRange`.
#[repr(C)]
struct ContentRange {
    start: f64,
    duration: f64,
}

/// A content change to announce at the next `notifyModelUpdates`, set by the document name
/// `ctl:emit <src|mod|reg> <host ref> <flags> [<start> <duration>]` (the fixture's control path
/// for tests; ARA only lets a plug-in notify inside that call).
struct Emit {
    kind: Kind,
    host: usize,
    flags: i32,
    range: Option<ContentRange>,
}

/// An analysis progress to report at the next `notifyModelUpdates`, set by
/// `ctl:progress <source host ref> <state> <value>`.
struct Progress {
    host: usize,
    state: i32,
    value: f32,
}

/// Reads to make when sample access is turned on, set by the document name
/// `ctl:read <start> <frames> <threads> <reads> <wide> <channels>`: each of `threads` threads
/// creates its own reader and does `reads` sequential reads of `frames` frames, thread `i`
/// starting at `start + i * frames * reads`.
#[derive(Clone, Copy)]
struct ReadPlan {
    start: i64,
    frames: usize,
    threads: usize,
    reads: usize,
    wide: bool,
    channels: usize,
}

/// `ARAPlaybackControllerInterface` (start only).
#[repr(C)]
struct HostPlayback {
    struct_size: usize,
    request_start_playback: unsafe extern "C" fn(*mut c_void),
}

/// `ARADocumentControllerHostInstance`.
#[repr(C)]
pub(crate) struct HostInstance {
    struct_size: usize,
    audio_access_ref: *mut c_void,
    audio_access: *const HostAudioAccess,
    archiving_ref: *mut c_void,
    archiving: *const HostArchiving,
    content_access_ref: *mut c_void,
    content_access: *const HostContentAccess,
    model_update_ref: *mut c_void,
    model_update: *const HostModelUpdate,
    playback_ref: *mut c_void,
    playback: *const HostPlayback,
}

/// `ARADocumentProperties`.
#[repr(C)]
pub(crate) struct DocumentProperties {
    struct_size: usize,
    name: *const c_char,
}

pub(crate) type Ref = *mut c_void;

/// `ARADocumentControllerInterface` through `storeObjectsToArchive`.
#[repr(C)]
struct ControllerInterface {
    struct_size: usize,
    destroy: unsafe extern "C" fn(Ref),
    get_factory: unsafe extern "C" fn(Ref) -> *const AraFactory,
    begin_editing: unsafe extern "C" fn(Ref),
    end_editing: unsafe extern "C" fn(Ref),
    notify_model_updates: unsafe extern "C" fn(Ref),
    deprecated: [*const c_void; 3],
    update_document_properties: unsafe extern "C" fn(Ref, *const DocumentProperties),
    model_graph: ModelGraph,
    restore_objects: unsafe extern "C" fn(Ref, Ref, *const c_void) -> i32,
    store_objects: unsafe extern "C" fn(Ref, Ref, *const c_void) -> i32,
}

/// `ARADocumentControllerInstance`.
#[repr(C)]
pub(crate) struct ControllerInstance {
    struct_size: usize,
    controller_ref: Ref,
    interface: *const ControllerInterface,
}

struct Document {
    host: HostInstance,
    name: Vec<u8>,
    instance: ControllerInstance,
    /// Live model objects.
    objects: Vec<Obj>,
    /// Next plug-in object ref.
    next: usize,
    /// One line per model call, stored after the name (see `doc_store`).
    log: Vec<String>,
    /// Plug-in refs added to a renderer of a bound instance (once per renderer).
    rendered: Vec<usize>,
    /// Content changes announced at the next `notifyModelUpdates`.
    emits: Vec<Emit>,
    progress: Vec<Progress>,
    /// What turning sample access on reads (default: 4 frames of the first channel).
    read_plan: Option<ReadPlan>,
}

static CONTROLLER: Shared<ControllerInterface> = Shared(ControllerInterface {
    struct_size: size_of::<ControllerInterface>(),
    destroy: doc_destroy,
    get_factory: doc_get_factory,
    begin_editing: doc_begin_editing,
    end_editing: doc_end_editing,
    notify_model_updates: doc_notify_model_updates,
    deprecated: [std::ptr::null(); 3],
    update_document_properties: doc_update_properties,
    model_graph: MODEL_GRAPH,
    restore_objects: doc_restore,
    store_objects: doc_store,
});

/// How often ARA is initialized (must be 0 or 1).
static INITIALIZED: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// `ARAInterfaceConfiguration` (packed like every SDK record).
#[cfg_attr(any(target_arch = "x86", target_arch = "x86_64"), repr(C, packed))]
#[cfg_attr(not(any(target_arch = "x86", target_arch = "x86_64")), repr(C))]
struct InterfaceConfiguration {
    struct_size: usize,
    desired_api_generation: i32,
    assert_function_address: *const AssertFunction,
}

type AssertFunction = unsafe extern "C" fn(i32, *const c_void, *const c_char);

/// The host's assert slot from the configuration (read on every assert, per the SDK).
static ASSERT_SLOT: std::sync::atomic::AtomicPtr<AssertFunction> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Reports a broken host call through the host's assert function.
pub(crate) fn fixture_assert(diagnosis: &str) {
    let slot = ASSERT_SLOT.load(std::sync::atomic::Ordering::SeqCst);
    if slot.is_null() {
        return;
    }
    let text = std::ffi::CString::new(diagnosis).unwrap_or_default();
    // SAFETY: the host keeps the slot alive while ARA is initialized; it holds a function.
    unsafe { (*slot)(0, std::ptr::null(), text.as_ptr()) };
}

pub(crate) unsafe extern "C" fn initialize_ara(config: *const c_void) {
    INITIALIZED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let config = config.cast::<InterfaceConfiguration>();
    // SAFETY: the host passes a complete configuration; fields are read unaligned (packed).
    let slot = unsafe {
        let size = std::ptr::addr_of!((*config).struct_size).read_unaligned();
        if size < size_of::<InterfaceConfiguration>() {
            std::ptr::null()
        } else {
            std::ptr::addr_of!((*config).assert_function_address).read_unaligned()
        }
    };
    ASSERT_SLOT.store(slot.cast_mut(), std::sync::atomic::Ordering::SeqCst);
}

pub(crate) unsafe extern "C" fn uninitialize_ara() {
    INITIALIZED.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) unsafe extern "C" fn create_document_controller(
    host: *const HostInstance,
    properties: *const DocumentProperties,
) -> *const ControllerInstance {
    if host.is_null()
        || properties.is_null()
        || INITIALIZED.load(std::sync::atomic::Ordering::SeqCst) != 1
    {
        return std::ptr::null();
    }
    // SAFETY: the host passes complete records that outlive the call; the host instance lives
    // until the controller is destroyed (SDK rule), so it is copied here.
    let (host, name) = unsafe {
        let h = &*host;
        let name = std::ffi::CStr::from_ptr((*properties).name)
            .to_bytes()
            .to_vec();
        (
            HostInstance {
                struct_size: h.struct_size,
                audio_access_ref: h.audio_access_ref,
                audio_access: h.audio_access,
                archiving_ref: h.archiving_ref,
                archiving: h.archiving,
                content_access_ref: h.content_access_ref,
                content_access: h.content_access,
                model_update_ref: h.model_update_ref,
                model_update: h.model_update,
                playback_ref: h.playback_ref,
                playback: h.playback,
            },
            name,
        )
    };
    let doc = Box::into_raw(Box::new(Document {
        host,
        name,
        instance: ControllerInstance {
            struct_size: size_of::<ControllerInstance>(),
            controller_ref: std::ptr::null_mut(),
            interface: &raw const CONTROLLER.0,
        },
        objects: Vec::new(),
        next: 0x1000,
        log: Vec::new(),
        rendered: Vec::new(),
        emits: Vec::new(),
        progress: Vec::new(),
        read_plan: None,
    }));
    // SAFETY: `doc` was just allocated; the controller ref is the document itself.
    unsafe {
        (*doc).instance.controller_ref = doc.cast();
        &raw const (*doc).instance
    }
}

/// The document behind a controller ref.
///
/// # Safety
/// `r` must be a controller ref from `create_document_controller` not yet destroyed.
unsafe fn doc<'a>(r: Ref) -> &'a mut Document {
    // SAFETY: per the contract.
    unsafe { &mut *r.cast::<Document>() }
}

unsafe extern "C" fn doc_destroy(r: Ref) {
    // SAFETY: the host destroys each controller once.
    let d = unsafe { Box::from_raw(r.cast::<Document>()) };
    if !d.objects.is_empty() {
        fixture_assert(&format!(
            "{} model objects left at destroy",
            d.objects.len()
        ));
    }
}

unsafe extern "C" fn doc_get_factory(_: Ref) -> *const AraFactory {
    &raw const crate::ARA_FACTORY.0
}

unsafe extern "C" fn doc_begin_editing(_: Ref) {}

/// Ending an edit tells the host the document data changed and asks it to start playback.
unsafe extern "C" fn doc_end_editing(r: Ref) {
    // SAFETY: a live controller; the host interfaces live while it does.
    unsafe {
        let h = &doc(r).host;
        ((*h.model_update).document_data_changed)(h.model_update_ref);
        ((*h.playback).request_start_playback)(h.playback_ref);
    }
}

/// Announces the content changes the document name asked for, then reports a finished analysis
/// (of no particular source).
unsafe extern "C" fn doc_notify_model_updates(r: Ref) {
    // SAFETY: as above.
    unsafe {
        let emits = std::mem::take(&mut doc(r).emits);
        let progress = std::mem::take(&mut doc(r).progress);
        let h = &doc(r).host;
        for e in &emits {
            let range = e
                .range
                .as_ref()
                .map_or(std::ptr::null(), std::ptr::from_ref);
            let f = match e.kind {
                Kind::Source => (*h.model_update).source_changed,
                Kind::Modification => (*h.model_update).modification_changed,
                _ => (*h.model_update).region_changed,
            };
            f(h.model_update_ref, e.host as Ref, range, e.flags);
        }
        for p in &progress {
            ((*h.model_update).analysis_progress)(
                h.model_update_ref,
                p.host as Ref,
                p.state,
                p.value,
            );
        }
        ((*h.model_update).analysis_progress)(h.model_update_ref, std::ptr::null_mut(), 2, 1.0);
    }
}

unsafe extern "C" fn doc_update_properties(r: Ref, properties: *const DocumentProperties) {
    // SAFETY: a live controller and a complete properties record.
    unsafe {
        doc(r).name = std::ffi::CStr::from_ptr((*properties).name)
            .to_bytes()
            .to_vec()
    };
    // SAFETY: as above.
    if unsafe { doc(r) }.name == b"assert-me" {
        fixture_assert("assert-me");
    }
    // SAFETY: as above.
    let d = unsafe { doc(r) };
    if let Ok(name) = String::from_utf8(d.name.clone())
        && let Some(command) = name.strip_prefix("ctl:")
    {
        d.control(command);
    }
}

impl Document {
    /// A test control command carried by the document name (see [`Emit`], [`ReadPlan`]).
    fn control(&mut self, command: &str) {
        let words: Vec<&str> = command.split_whitespace().collect();
        let num = |i: usize| words.get(i).and_then(|w| w.parse::<i64>().ok());
        let float = |i: usize| words.get(i).and_then(|w| w.parse::<f64>().ok());
        match words.first().copied() {
            Some("emit") => {
                let kind = match words.get(1).copied() {
                    Some("src") => Kind::Source,
                    Some("mod") => Kind::Modification,
                    _ => Kind::Region,
                };
                let range = match (float(4), float(5)) {
                    (Some(start), Some(duration)) => Some(ContentRange { start, duration }),
                    _ => None,
                };
                self.emits.push(Emit {
                    kind,
                    host: num(2).unwrap_or(0) as usize,
                    flags: num(3).unwrap_or(0) as i32,
                    range,
                });
            }
            Some("progress") => {
                self.progress.push(Progress {
                    host: num(1).unwrap_or(0) as usize,
                    state: num(2).unwrap_or(0) as i32,
                    value: float(3).unwrap_or(0.0) as f32,
                });
            }
            Some("read") => {
                self.read_plan = Some(ReadPlan {
                    start: num(1).unwrap_or(0),
                    frames: num(2).unwrap_or(0) as usize,
                    threads: num(3).unwrap_or(1) as usize,
                    reads: num(4).unwrap_or(1) as usize,
                    wide: num(5).unwrap_or(0) != 0,
                    channels: num(6).unwrap_or(1) as usize,
                });
            }
            _ => self.fail("unknown control command"),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Model graph (ARAInterface.h). Every call is checked against the SDK rules and logged
// as one line; a broken call is reported through the host's assert function.
// ---------------------------------------------------------------------------------------------

/// Object kinds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Context,
    Sequence,
    Source,
    Modification,
    Region,
}

impl Kind {
    fn tag(self) -> &'static str {
        match self {
            Self::Context => "ctx",
            Self::Sequence => "seq",
            Self::Source => "src",
            Self::Modification => "mod",
            Self::Region => "reg",
        }
    }
}

/// A live model object.
struct Obj {
    r: usize,
    kind: Kind,
    host: usize,
    links: Vec<usize>,
}

#[repr(C)]
struct Color {
    r: f32,
    g: f32,
    b: f32,
}

macro_rules! sdk_record {
    ($name:ident { $($f:ident: $t:ty,)* }) => {
        #[cfg_attr(any(target_arch = "x86", target_arch = "x86_64"), repr(C, packed))]
        #[cfg_attr(not(any(target_arch = "x86", target_arch = "x86_64")), repr(C))]
        struct $name { $($f: $t,)* }
    };
}

sdk_record!(ContextProps { struct_size: usize, name: *const c_char, order: i32, color: *const Color, });
sdk_record!(SequenceProps { struct_size: usize, name: *const c_char, order: i32, context: Ref, color: *const Color, });
sdk_record!(SourceProps {
    struct_size: usize,
    name: *const c_char,
    persistent_id: *const c_char,
    sample_count: i64,
    sample_rate: f64,
    channel_count: i32,
    merits_64_bit: i32,
    arrangement_type: i32,
    arrangement: *const c_void,
});
// Content readers (`ARAContentReader*`): deterministic content, see `events_of`.
sdk_record!(Range {
    start: f64,
    duration: f64,
});
sdk_record!(NoteRec {
    frequency: f32,
    pitch: i32,
    volume: f32,
    start: f64,
    attack: f64,
    note: f64,
    signal: f64,
});
sdk_record!(TempoRec {
    time: f64,
    quarter: f64,
});
sdk_record!(BarRec {
    numerator: i32,
    denominator: i32,
    position: f64,
});
sdk_record!(TuningRec { concert_pitch: f32, root: i32, tunings: [f32; 12], name: *const c_char, });
sdk_record!(KeyRec { root: i32, intervals: [u8; 12], name: *const c_char, position: f64, });
sdk_record!(ChordRec { root: i32, bass: i32, intervals: [u8; 12], name: *const c_char, position: f64, });

sdk_record!(ModificationProps { struct_size: usize, name: *const c_char, persistent_id: *const c_char, });
sdk_record!(RegionProps {
    struct_size: usize,
    flags: u32,
    start_in_modification: f64,
    duration_in_modification: f64,
    start_in_playback: f64,
    duration_in_playback: f64,
    context: Ref,
    sequence: Ref,
    name: *const c_char,
    color: *const Color,
});

type CreateFn = unsafe extern "C" fn(Ref, Ref, *const c_void) -> Ref;
type CreateChildFn = unsafe extern "C" fn(Ref, Ref, Ref, *const c_void) -> Ref;
type UpdateFn = unsafe extern "C" fn(Ref, Ref, *const c_void);
type DestroyFn = unsafe extern "C" fn(Ref, Ref);

/// The 36 calls from `createMusicalContext` to `getPlaybackRegionHeadAndTailTime`.
#[repr(C)]
struct ModelGraph {
    create_context: CreateFn,
    update_context: UpdateFn,
    update_context_content: unsafe extern "C" fn(Ref, Ref, *const ContentRange, i32),
    destroy_context: DestroyFn,
    create_source: CreateFn,
    update_source: UpdateFn,
    update_source_content: *const c_void,
    enable_samples_access: unsafe extern "C" fn(Ref, Ref, i32),
    deactivate_source: unsafe extern "C" fn(Ref, Ref, i32),
    destroy_source: DestroyFn,
    create_modification: CreateChildFn,
    clone_modification: CreateChildFn,
    update_modification: UpdateFn,
    deactivate_modification: unsafe extern "C" fn(Ref, Ref, i32),
    destroy_modification: DestroyFn,
    create_region: CreateChildFn,
    update_region: UpdateFn,
    destroy_region: DestroyFn,
    source_available: unsafe extern "C" fn(Ref, Ref, i32) -> i32,
    source_analysis_incomplete: unsafe extern "C" fn(Ref, Ref, i32) -> i32,
    source_request_analysis: unsafe extern "C" fn(Ref, Ref, usize, *const i32),
    source_grade: unsafe extern "C" fn(Ref, Ref, i32) -> i32,
    source_reader: unsafe extern "C" fn(Ref, Ref, i32, *const Range) -> Ref,
    modification_available: unsafe extern "C" fn(Ref, Ref, i32) -> i32,
    modification_grade: unsafe extern "C" fn(Ref, Ref, i32) -> i32,
    modification_reader: unsafe extern "C" fn(Ref, Ref, i32, *const Range) -> Ref,
    region_available: unsafe extern "C" fn(Ref, Ref, i32) -> i32,
    region_grade: unsafe extern "C" fn(Ref, Ref, i32) -> i32,
    region_reader: unsafe extern "C" fn(Ref, Ref, i32, *const Range) -> Ref,
    reader_count: unsafe extern "C" fn(Ref, Ref) -> i32,
    reader_data: unsafe extern "C" fn(Ref, Ref, i32) -> *const c_void,
    reader_destroy: unsafe extern "C" fn(Ref, Ref),
    create_sequence: CreateFn,
    update_sequence: UpdateFn,
    destroy_sequence: DestroyFn,
    head_and_tail: *const c_void,
}

const _: () = assert!(size_of::<ModelGraph>() == 36 * size_of::<usize>());

const MODEL_GRAPH: ModelGraph = ModelGraph {
    create_context: mg_create_context,
    update_context: mg_update_context,
    update_context_content: mg_update_context_content,
    destroy_context: mg_destroy_context,
    create_source: mg_create_source,
    update_source: mg_update_source,
    update_source_content: std::ptr::null(),
    enable_samples_access: mg_enable_samples_access,
    deactivate_source: mg_deactivate_source,
    destroy_source: mg_destroy_source,
    create_modification: mg_create_modification,
    clone_modification: mg_clone_modification,
    update_modification: mg_update_modification,
    deactivate_modification: mg_deactivate_modification,
    destroy_modification: mg_destroy_modification,
    create_region: mg_create_region,
    update_region: mg_update_region,
    destroy_region: mg_destroy_region,
    source_available: ct_source_available,
    source_analysis_incomplete: ct_analysis_incomplete,
    source_request_analysis: ct_request_analysis,
    source_grade: ct_source_grade,
    source_reader: ct_source_reader,
    modification_available: ct_modification_available,
    modification_grade: ct_modification_grade,
    modification_reader: ct_modification_reader,
    region_available: ct_region_available,
    region_grade: ct_region_grade,
    region_reader: ct_region_reader,
    reader_count: ct_count,
    reader_data: ct_data,
    reader_destroy: ct_destroy,
    create_sequence: mg_create_sequence,
    update_sequence: mg_update_sequence,
    destroy_sequence: mg_destroy_sequence,
    head_and_tail: std::ptr::null(),
};

/// Text of a C string pointer (`-` for null).
///
/// # Safety
/// `p` must be null or a NUL-terminated text alive for the call.
unsafe fn text(p: *const c_char) -> String {
    if p.is_null() {
        "-".into()
    } else {
        // SAFETY: per the contract.
        unsafe { std::ffi::CStr::from_ptr(p) }
            .to_string_lossy()
            .into_owned()
    }
}

impl Document {
    fn find(&self, r: Ref, kind: Kind) -> Option<usize> {
        self.objects
            .iter()
            .position(|o| o.r == r as usize && o.kind == kind)
    }

    /// Host ref of a live object of `kind`, or logs and asserts a broken ref.
    fn host_of(&mut self, r: Ref, kind: Kind, what: &str) -> Option<usize> {
        match self.find(r, kind) {
            Some(i) => Some(self.objects[i].host),
            None => {
                self.fail(&format!("{what}: not a live {}", kind.tag()));
                None
            }
        }
    }

    fn fail(&mut self, why: &str) {
        self.log.push(format!("ERR {why}"));
        fixture_assert(why);
    }

    fn add(&mut self, kind: Kind, host: Ref, links: Vec<usize>, line: String) -> Ref {
        self.next += 1;
        let r = self.next;
        self.objects.push(Obj {
            r,
            kind,
            host: host as usize,
            links,
        });
        self.log.push(line);
        r as Ref
    }

    fn destroy(&mut self, r: Ref, kind: Kind) {
        let Some(i) = self.find(r, kind) else {
            self.fail(&format!("destroy: not a live {}", kind.tag()));
            return;
        };
        if self.rendered.contains(&(r as usize)) {
            self.fail(&format!("destroy: {} still in a renderer", kind.tag()));
        }
        if self.objects.iter().any(|o| o.links.contains(&(r as usize))) {
            self.fail(&format!("destroy: {} still referred to", kind.tag()));
        }
        let o = self.objects.remove(i);
        self.log.push(format!("{}- h{}", kind.tag(), o.host));
    }

    fn size_ok(&mut self, size: usize, want: usize, what: &str) -> bool {
        if size < want {
            self.fail(&format!("{what}: record size {size} < {want}"));
            return false;
        }
        true
    }
}

macro_rules! read {
    ($p:expr, $f:ident) => {
        std::ptr::addr_of!((*$p).$f).read_unaligned()
    };
}

sdk_record!(StoreFilter {
    struct_size: usize,
    document_data: i32,
    source_count: usize,
    sources: *const Ref,
    modification_count: usize,
    modifications: *const Ref,
});
sdk_record!(RestoreFilter {
    struct_size: usize,
    document_data: i32,
    source_count: usize,
    source_archive_ids: *const *const c_char,
    source_current_ids: *const *const c_char,
    modification_count: usize,
    modification_archive_ids: *const *const c_char,
    modification_current_ids: *const *const c_char,
});

/// The objects with persistent ids that a list of log or archive lines leaves alive, as
/// `(kind, host ref if the line names one, persistent id)`. Understands the model call lines
/// (`src+ h1 name pid n.. r.. ch.. w..`, `mod+ h2 of=h1 name pid`, `~` and `-`) and the partial
/// archive lines (`src pid`, `mod pid`).
fn replay<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<(Kind, Option<usize>, String)> {
    let mut live: Vec<(Kind, Option<usize>, String)> = Vec::new();
    for line in lines {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let host = tokens
            .get(1)
            .and_then(|t| t.strip_prefix('h'))
            .and_then(|t| t.parse::<usize>().ok());
        let (kind, op) = match tokens.first().copied() {
            Some("src+") => (Kind::Source, '+'),
            Some("src~") => (Kind::Source, '~'),
            Some("src-") => (Kind::Source, '-'),
            Some("mod+") => (Kind::Modification, '+'),
            Some("mod~") => (Kind::Modification, '~'),
            Some("mod-") => (Kind::Modification, '-'),
            Some("src") if tokens.len() == 2 => (Kind::Source, 'p'),
            Some("mod") if tokens.len() == 2 => (Kind::Modification, 'p'),
            _ => continue,
        };
        let pid = match (kind, op) {
            (_, '-') => String::new(),
            (_, 'p') => tokens[1].to_owned(),
            (Kind::Source, _) if tokens.len() >= 6 => tokens[tokens.len() - 5].to_owned(),
            (Kind::Modification, _) => tokens.last().copied().unwrap_or_default().to_owned(),
            _ => continue,
        };
        match op {
            '-' => live.retain(|(k, h, _)| !(*k == kind && *h == host)),
            '~' => {
                if let Some(e) = live.iter_mut().find(|(k, h, _)| *k == kind && *h == host) {
                    e.2 = pid;
                }
            }
            _ => live.push((kind, if op == 'p' { None } else { host }, pid)),
        }
    }
    live
}

/// Archive and current ids a restore filter lists, for sources and modifications.
type IdMaps = [(Vec<String>, Vec<String>); 2];

/// The persistent ids of the live sources and modifications.
fn graph_pids(d: &Document) -> Vec<(Kind, String)> {
    replay(d.log.iter().map(String::as_str))
        .into_iter()
        .filter(|(k, h, _)| d.objects.iter().any(|o| o.kind == *k && Some(o.host) == *h))
        .map(|(k, _, pid)| (k, pid))
        .collect()
}

/// Writes the prefix and the name in two chunks (the second at its offset). With a filter the
/// body is the name (empty unless the filter asks for document data) and one `src <pid>` or
/// `mod <pid>` line per listed object; without one it is the name and the call log.
unsafe extern "C" fn doc_store(r: Ref, writer: Ref, filter: *const c_void) -> i32 {
    // SAFETY: a live controller; the writer is valid for this call; a non-null filter is the
    // host's complete record with the ref lists it states.
    unsafe {
        let d = doc(r);
        let a = &*d.host.archiving;
        let ctrl = d.host.archiving_ref;
        let n = ARCHIVE_PREFIX.len();
        let mut body;
        if filter.is_null() {
            body = d.name.clone();
            for line in &d.log {
                body.push(b'\n');
                body.extend_from_slice(line.as_bytes());
            }
        } else {
            let f = filter.cast::<StoreFilter>();
            if read!(f, struct_size) < size_of::<StoreFilter>() {
                d.fail("store filter too small");
                return 0;
            }
            body = if read!(f, document_data) != 0 {
                d.name.clone()
            } else {
                Vec::new()
            };
            let pids = graph_pids_by_ref(d);
            let lists = [
                (Kind::Source, read!(f, source_count), read!(f, sources)),
                (
                    Kind::Modification,
                    read!(f, modification_count),
                    read!(f, modifications),
                ),
            ];
            for (kind, count, refs) in lists {
                for i in 0..count {
                    let object = *refs.add(i);
                    match pids
                        .iter()
                        .find(|(k, o, _)| *k == kind && *o == object as usize)
                    {
                        Some((_, _, pid)) => {
                            body.extend_from_slice(format!("\n{} {pid}", kind.tag()).as_bytes());
                        }
                        None => d.fail("store filter: not a live object of its kind"),
                    }
                }
            }
        }
        let ok = (a.write_bytes)(ctrl, writer, n, body.len(), body.as_ptr()) != 0
            && (a.write_bytes)(ctrl, writer, 0, n, ARCHIVE_PREFIX.as_ptr()) != 0;
        (a.archiving_progress)(ctrl, 1.0);
        i32::from(ok)
    }
}

/// `(kind, plug-in ref, persistent id)` of the live sources and modifications.
fn graph_pids_by_ref(d: &Document) -> Vec<(Kind, usize, String)> {
    let by_host = graph_pids_hosts(d);
    d.objects
        .iter()
        .filter_map(|o| {
            by_host
                .iter()
                .find(|(k, h, _)| *k == o.kind && *h == o.host)
                .map(|(k, _, pid)| (*k, o.r, pid.clone()))
        })
        .collect()
}

fn graph_pids_hosts(d: &Document) -> Vec<(Kind, usize, String)> {
    replay(d.log.iter().map(String::as_str))
        .into_iter()
        .filter_map(|(k, h, pid)| h.map(|h| (k, h, pid)))
        .collect()
}

/// Reads the archive back; refuses a foreign archive id or payload. The name comes back unless a
/// filter leaves out the document data; every archived source and modification the filter lets
/// through (its persistent id mapped to the current one) that the graph holds is noted in the
/// call log as `restored <kind> <archive id> <current id>`.
unsafe extern "C" fn doc_restore(r: Ref, reader: Ref, filter: *const c_void) -> i32 {
    // SAFETY: a live controller; the reader is valid for this call; a non-null filter is the
    // host's complete record with the id lists it states.
    unsafe {
        let d = doc(r);
        let a = &*d.host.archiving;
        let ctrl = d.host.archiving_ref;
        let id = (a.get_document_archive_id)(ctrl, reader);
        let known = [
            c"org.hyperion.test.ara.archive.2",
            c"org.hyperion.test.ara.archive.1",
            c"org.hyperion.test.clap.ara.archive",
        ];
        if id.is_null() || !known.contains(&std::ffi::CStr::from_ptr(id)) {
            return 0;
        }
        let size = (a.get_archive_size)(ctrl, reader);
        let mut data = vec![0u8; size];
        if (a.read_bytes)(ctrl, reader, 0, size, data.as_mut_ptr()) == 0 {
            return 0;
        }
        (a.unarchiving_progress)(ctrl, 1.0);
        let Some(body) = data.strip_prefix(ARCHIVE_PREFIX) else {
            return 0;
        };
        let text_body = String::from_utf8_lossy(body).into_owned();
        let mut lines = text_body.lines();
        let archived_name = lines.next().unwrap_or_default().as_bytes().to_vec();
        let archived = replay(lines);
        let ids = |p: *const *const c_char, n: usize| -> Vec<String> {
            if p.is_null() {
                Vec::new()
            } else {
                (0..n).map(|i| text(*p.add(i))).collect()
            }
        };
        let (take_name, maps): (bool, Option<IdMaps>) = if filter.is_null() {
            (true, None)
        } else {
            let f = filter.cast::<RestoreFilter>();
            if read!(f, struct_size) < size_of::<RestoreFilter>() {
                d.fail("restore filter too small");
                return 0;
            }
            let (sn, mn) = (read!(f, source_count), read!(f, modification_count));
            let sa = ids(read!(f, source_archive_ids), sn);
            let sc = match read!(f, source_current_ids) {
                p if p.is_null() => sa.clone(),
                p => ids(p, sn),
            };
            let ma = ids(read!(f, modification_archive_ids), mn);
            let mc = match read!(f, modification_current_ids) {
                p if p.is_null() => ma.clone(),
                p => ids(p, mn),
            };
            (read!(f, document_data) != 0, Some([(sa, sc), (ma, mc)]))
        };
        if take_name {
            d.name = archived_name;
        }
        let graph = graph_pids(d);
        for (kind, _, pid) in archived {
            let current = match &maps {
                None => Some(pid.clone()),
                Some(m) => {
                    let (from, to) = &m[usize::from(kind == Kind::Modification)];
                    from.iter().position(|f| *f == pid).map(|i| to[i].clone())
                }
            };
            if let Some(current) = current
                && graph.iter().any(|(k, g)| *k == kind && *g == current)
            {
                d.log
                    .push(format!("restored {} {pid} {current}", kind.tag()));
            }
        }
        1
    }
}

/// # Safety
/// `p` is the host's complete context record.
unsafe fn context_line(
    d: &mut Document,
    tag: &str,
    host: usize,
    p: *const ContextProps,
) -> Option<String> {
    // SAFETY: per the contract; packed fields are read unaligned.
    unsafe {
        if !d.size_ok(read!(p, struct_size), size_of::<ContextProps>(), tag) {
            return None;
        }
        Some(format!(
            "{tag} h{host} {} o{} c{}",
            text(read!(p, name)),
            read!(p, order),
            u8::from(!read!(p, color).is_null())
        ))
    }
}

unsafe extern "C" fn mg_create_context(c: Ref, host: Ref, p: *const c_void) -> Ref {
    // SAFETY: a live controller; the record is complete for the call.
    unsafe {
        let d = doc(c);
        match context_line(d, "ctx+", host as usize, p.cast()) {
            Some(line) => d.add(Kind::Context, host, Vec::new(), line),
            None => std::ptr::null_mut(),
        }
    }
}

unsafe extern "C" fn mg_update_context(c: Ref, r: Ref, p: *const c_void) {
    // SAFETY: as above.
    unsafe {
        let d = doc(c);
        if let Some(h) = d.host_of(r, Kind::Context, "ctx~")
            && let Some(line) = context_line(d, "ctx~", h, p.cast())
        {
            d.log.push(line);
        }
    }
}

/// The host changed the musical context's content: reads the tempo entries and bar signatures
/// back through the host's content reader and logs what arrived (`ctx-content h<host> f<flags>
/// tempo[t:q;..] bars[n/d@p;..]`, `-` for a type the host does not offer).
unsafe extern "C" fn mg_update_context_content(
    c: Ref,
    r: Ref,
    range: *const ContentRange,
    flags: i32,
) {
    // SAFETY: a live controller; the host content interface lives while it does; every pointer
    // the host's reader returns is valid until the reader is destroyed.
    unsafe {
        let d = doc(c);
        let Some(host) = d.host_of(r, Kind::Context, "ctx-content") else {
            return;
        };
        let (access, access_ref) = (&*d.host.content_access, d.host.content_access_ref);
        let mut parts = Vec::new();
        for (ty, name) in [(20, "tempo"), (21, "bars")] {
            let ctx = host as Ref;
            if (access.musical_context_available)(access_ref, ctx, ty) == 0 {
                parts.push(format!("{name}[-]"));
                continue;
            }
            let grade = (access.musical_context_grade)(access_ref, ctx, ty);
            let reader = (access.musical_context_reader)(access_ref, ctx, ty, std::ptr::null());
            if reader.is_null() {
                d.fail("host reader for available musical context content is null");
                continue;
            }
            let mut items = Vec::new();
            for i in 0..(access.reader_count)(access_ref, reader) {
                let p = (access.reader_data)(access_ref, reader, i);
                if p.is_null() {
                    d.fail("host reader event is null");
                } else if ty == 20 {
                    let e = p.cast::<TempoRec>();
                    items.push(format!("{}:{}", read!(e, time), read!(e, quarter)));
                } else {
                    let e = p.cast::<BarRec>();
                    items.push(format!(
                        "{}/{}@{}",
                        read!(e, numerator),
                        read!(e, denominator),
                        read!(e, position)
                    ));
                }
            }
            (access.reader_destroy)(access_ref, reader);
            parts.push(format!("{name}g{grade}[{}]", items.join(";")));
        }
        let range = if range.is_null() { "all" } else { "range" };
        d.log.push(format!(
            "ctx-content h{host} f{flags} {range} {}",
            parts.join(" ")
        ));
    }
}

unsafe extern "C" fn mg_destroy_context(c: Ref, r: Ref) {
    // SAFETY: a live controller.
    unsafe { doc(c) }.destroy(r, Kind::Context);
}

/// # Safety
/// `p` is the host's complete sequence record.
unsafe fn sequence_line(
    d: &mut Document,
    tag: &str,
    host: usize,
    p: *const SequenceProps,
) -> Option<(String, usize)> {
    // SAFETY: per the contract.
    unsafe {
        if !d.size_ok(read!(p, struct_size), size_of::<SequenceProps>(), tag) {
            return None;
        }
        let ctx = read!(p, context);
        let ctx_host = d.host_of(ctx, Kind::Context, tag)?;
        Some((
            format!(
                "{tag} h{host} {} o{} in=h{ctx_host} c{}",
                text(read!(p, name)),
                read!(p, order),
                u8::from(!read!(p, color).is_null())
            ),
            ctx as usize,
        ))
    }
}

unsafe extern "C" fn mg_create_sequence(c: Ref, host: Ref, p: *const c_void) -> Ref {
    // SAFETY: as above.
    unsafe {
        let d = doc(c);
        match sequence_line(d, "seq+", host as usize, p.cast()) {
            Some((line, ctx)) => d.add(Kind::Sequence, host, vec![ctx], line),
            None => std::ptr::null_mut(),
        }
    }
}

unsafe extern "C" fn mg_update_sequence(c: Ref, r: Ref, p: *const c_void) {
    // SAFETY: as above.
    unsafe {
        let d = doc(c);
        if let Some(h) = d.host_of(r, Kind::Sequence, "seq~")
            && let Some((line, ctx)) = sequence_line(d, "seq~", h, p.cast())
        {
            d.log.push(line);
            if let Some(i) = d.find(r, Kind::Sequence) {
                d.objects[i].links = vec![ctx];
            }
        }
    }
}

unsafe extern "C" fn mg_destroy_sequence(c: Ref, r: Ref) {
    // SAFETY: a live controller.
    unsafe { doc(c) }.destroy(r, Kind::Sequence);
}

/// # Safety
/// `p` is the host's complete source record.
unsafe fn source_line(
    d: &mut Document,
    tag: &str,
    host: usize,
    p: *const SourceProps,
) -> Option<String> {
    // SAFETY: per the contract.
    unsafe {
        if !d.size_ok(read!(p, struct_size), size_of::<SourceProps>(), tag) {
            return None;
        }
        Some(format!(
            "{tag} h{host} {} {} n{} r{} ch{} w{}",
            text(read!(p, name)),
            text(read!(p, persistent_id)),
            read!(p, sample_count),
            read!(p, sample_rate),
            read!(p, channel_count),
            read!(p, merits_64_bit)
        ))
    }
}

unsafe extern "C" fn mg_create_source(c: Ref, host: Ref, p: *const c_void) -> Ref {
    // SAFETY: as above.
    unsafe {
        let d = doc(c);
        match source_line(d, "src+", host as usize, p.cast()) {
            Some(line) => d.add(Kind::Source, host, Vec::new(), line),
            None => std::ptr::null_mut(),
        }
    }
}

unsafe extern "C" fn mg_update_source(c: Ref, r: Ref, p: *const c_void) {
    // SAFETY: as above.
    unsafe {
        let d = doc(c);
        if let Some(h) = d.host_of(r, Kind::Source, "src~")
            && let Some(line) = source_line(d, "src~", h, p.cast())
        {
            d.log.push(line);
        }
    }
}

/// Turning access on reads the first 4 frames of every channel back through the host.
unsafe extern "C" fn mg_enable_samples_access(c: Ref, r: Ref, enable: i32) {
    // SAFETY: a live controller; the host audio access interface lives while it does.
    unsafe {
        let d = doc(c);
        let Some(h) = d.host_of(r, Kind::Source, "src access") else {
            return;
        };
        if enable == 0 {
            d.log.push(format!("src off h{h}"));
            return;
        }
        let a = &*d.host.audio_access;
        let ctrl = d.host.audio_access_ref;
        if let Some(plan) = d.read_plan {
            let lines = run_read_plan(a, ctrl as usize, h, plan);
            d.log.extend(lines);
            return;
        }
        let reader = (a.create_reader)(ctrl, h as Ref, 0);
        if reader.is_null() {
            d.fail("src access: no reader");
            return;
        }
        let mut chans = [[0.0f32; 4]; 2];
        let bufs = [
            chans[0].as_mut_ptr().cast::<c_void>(),
            chans[1].as_mut_ptr().cast(),
        ];
        let ok = (a.read_samples)(ctrl, reader, 0, 4, bufs.as_ptr());
        (a.destroy_reader)(ctrl, reader);
        d.log.push(format!("src on h{h} ok{ok} {:?}", chans[0]));
    }
}

/// Runs a [`ReadPlan`]: one thread per reader, the plug-in's own threads in a real plug-in.
/// Returns one line per thread: `src read h<host> t<i> ok<0|1> sum<f64> first<v> last<v>`
/// (`ok` is 1 only when every read succeeded; the sum covers every sample read).
///
/// # Safety
/// `a` and `ctrl` are the host's audio access interface and ref, live for the call.
unsafe fn run_read_plan(a: &HostAudioAccess, ctrl: usize, h: usize, plan: ReadPlan) -> Vec<String> {
    let (create, read, destroy) = (a.create_reader, a.read_samples, a.destroy_reader);
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..plan.threads)
            .map(|i| {
                scope.spawn(move || {
                    let ctrl = ctrl as Ref;
                    // SAFETY: the host interface outlives the call (the scope joins).
                    let reader = unsafe { create(ctrl, h as Ref, i32::from(plan.wide)) };
                    if reader.is_null() {
                        return format!("src read h{h} t{i} noreader");
                    }
                    let (mut ok, mut sum) = (true, 0.0f64);
                    let (mut first, mut last) = (0.0f64, 0.0f64);
                    let mut wide = vec![vec![0.0f64; plan.frames]; plan.channels];
                    let mut narrow = vec![vec![0.0f32; plan.frames]; plan.channels];
                    for k in 0..plan.reads {
                        let start = plan.start + ((i * plan.reads + k) * plan.frames) as i64;
                        let bufs: Vec<*mut c_void> = if plan.wide {
                            wide.iter_mut().map(|c| c.as_mut_ptr().cast()).collect()
                        } else {
                            narrow.iter_mut().map(|c| c.as_mut_ptr().cast()).collect()
                        };
                        // SAFETY: one buffer per channel, each `frames` samples of the width
                        // the reader was created with.
                        let r =
                            unsafe { read(ctrl, reader, start, plan.frames as i64, bufs.as_ptr()) };
                        ok &= r != 0;
                        for c in 0..plan.channels {
                            for f in 0..plan.frames {
                                let v = if plan.wide {
                                    wide[c][f]
                                } else {
                                    f64::from(narrow[c][f])
                                };
                                sum += v;
                                if k == 0 && c == 0 && f == 0 {
                                    first = v;
                                }
                                last = v;
                            }
                        }
                    }
                    // SAFETY: as above.
                    unsafe { destroy(ctrl, reader) };
                    format!(
                        "src read h{h} t{i} ok{} sum{sum} first{first} last{last}",
                        u8::from(ok)
                    )
                })
            })
            .collect();
        threads
            .into_iter()
            .map(|t| t.join().unwrap_or_else(|_| "src read panicked".to_owned()))
            .collect()
    })
}

unsafe extern "C" fn mg_destroy_source(c: Ref, r: Ref) {
    // SAFETY: a live controller.
    unsafe { doc(c) }.destroy(r, Kind::Source);
}

/// # Safety
/// `p` is the host's complete modification record.
unsafe fn modification_line(
    d: &mut Document,
    tag: &str,
    host: usize,
    of: usize,
    p: *const ModificationProps,
) -> Option<String> {
    // SAFETY: per the contract.
    unsafe {
        if !d.size_ok(read!(p, struct_size), size_of::<ModificationProps>(), tag) {
            return None;
        }
        Some(format!(
            "{tag} h{host} of=h{of} {} {}",
            text(read!(p, name)),
            text(read!(p, persistent_id))
        ))
    }
}

unsafe extern "C" fn mg_create_modification(c: Ref, src: Ref, host: Ref, p: *const c_void) -> Ref {
    // SAFETY: as above.
    unsafe {
        let d = doc(c);
        let Some(of) = d.host_of(src, Kind::Source, "mod+") else {
            return std::ptr::null_mut();
        };
        match modification_line(d, "mod+", host as usize, of, p.cast()) {
            Some(line) => d.add(Kind::Modification, host, vec![src as usize], line),
            None => std::ptr::null_mut(),
        }
    }
}

/// Logs `src-undo h<host> <0|1>` (1 = deactivated for the undo history).
unsafe extern "C" fn mg_deactivate_source(c: Ref, r: Ref, deactivate: i32) {
    // SAFETY: a live controller.
    unsafe {
        let d = doc(c);
        if let Some(h) = d.host_of(r, Kind::Source, "src-undo") {
            d.log.push(format!("src-undo h{h} {deactivate}"));
        }
    }
}

/// A new modification of the cloned one's source, logged as `mod* h<host> of=h<source> ...`.
unsafe extern "C" fn mg_clone_modification(c: Ref, m: Ref, host: Ref, p: *const c_void) -> Ref {
    // SAFETY: a live controller; `p` is the host's complete modification record.
    unsafe {
        let d = doc(c);
        let Some(i) = d.find(m, Kind::Modification) else {
            d.fail("mod*: not a live mod");
            return std::ptr::null_mut();
        };
        let src = d.objects[i].links[0];
        let of = d.objects.iter().find(|o| o.r == src).map_or(0, |o| o.host);
        match modification_line(d, "mod*", host as usize, of, p.cast()) {
            Some(line) => d.add(Kind::Modification, host, vec![src], line),
            None => std::ptr::null_mut(),
        }
    }
}

/// Logs `mod-undo h<host> <0|1>`.
unsafe extern "C" fn mg_deactivate_modification(c: Ref, r: Ref, deactivate: i32) {
    // SAFETY: a live controller.
    unsafe {
        let d = doc(c);
        if let Some(h) = d.host_of(r, Kind::Modification, "mod-undo") {
            d.log.push(format!("mod-undo h{h} {deactivate}"));
        }
    }
}

/// Logs `analyze h<host> <types,...>`.
unsafe extern "C" fn ct_request_analysis(c: Ref, r: Ref, count: usize, types: *const i32) {
    // SAFETY: a live controller; `types` holds `count` entries.
    unsafe {
        let d = doc(c);
        let Some(h) = d.host_of(r, Kind::Source, "analyze") else {
            return;
        };
        if types.is_null() || count == 0 {
            d.fail("analyze: no types");
            return;
        }
        let list: Vec<String> = std::slice::from_raw_parts(types, count)
            .iter()
            .map(i32::to_string)
            .collect();
        d.log.push(format!("analyze h{h} {}", list.join(",")));
    }
}

/// 1 once an analysis of `ty` was requested for the source (it never finishes here).
unsafe extern "C" fn ct_analysis_incomplete(c: Ref, r: Ref, ty: i32) -> i32 {
    // SAFETY: a live controller.
    unsafe {
        let d = doc(c);
        let Some(h) = d.host_of(r, Kind::Source, "analysis?") else {
            return 0;
        };
        let head = format!("analyze h{h} ");
        let ty = ty.to_string();
        i32::from(d.log.iter().any(|l| {
            l.strip_prefix(&head)
                .is_some_and(|rest| rest.split(',').any(|t| t == ty))
        }))
    }
}

unsafe extern "C" fn mg_update_modification(c: Ref, r: Ref, p: *const c_void) {
    // SAFETY: as above.
    unsafe {
        let d = doc(c);
        let Some(i) = d.find(r, Kind::Modification) else {
            d.fail("mod~: not a live mod");
            return;
        };
        let (h, src) = (d.objects[i].host, d.objects[i].links[0]);
        let of = d.objects.iter().find(|o| o.r == src).map_or(0, |o| o.host);
        if let Some(line) = modification_line(d, "mod~", h, of, p.cast()) {
            d.log.push(line);
        }
    }
}

unsafe extern "C" fn mg_destroy_modification(c: Ref, r: Ref) {
    // SAFETY: a live controller.
    unsafe { doc(c) }.destroy(r, Kind::Modification);
}

/// # Safety
/// `p` is the host's complete region record.
unsafe fn region_line(
    d: &mut Document,
    tag: &str,
    host: usize,
    of: usize,
    p: *const RegionProps,
) -> Option<(String, usize)> {
    // SAFETY: per the contract.
    unsafe {
        if !d.size_ok(read!(p, struct_size), size_of::<RegionProps>(), tag) {
            return None;
        }
        let seq = read!(p, sequence);
        let seq_host = d.host_of(seq, Kind::Sequence, tag)?;
        let ctx_host = d.host_of(read!(p, context), Kind::Context, tag)?;
        let seq_ctx = d.find(seq, Kind::Sequence).map(|i| d.objects[i].links[0]);
        if seq_ctx != Some(read!(p, context) as usize) {
            d.fail(&format!("{tag}: context is not the sequence's context"));
        }
        Some((
            format!(
                "{tag} h{host} of=h{of} seq=h{seq_host} ctx=h{ctx_host} t={}+{} m={}+{} f{} {}",
                read!(p, start_in_playback),
                read!(p, duration_in_playback),
                read!(p, start_in_modification),
                read!(p, duration_in_modification),
                read!(p, flags),
                text(read!(p, name))
            ),
            seq as usize,
        ))
    }
}

unsafe extern "C" fn mg_create_region(c: Ref, m: Ref, host: Ref, p: *const c_void) -> Ref {
    // SAFETY: as above.
    unsafe {
        let d = doc(c);
        let Some(of) = d.host_of(m, Kind::Modification, "reg+") else {
            return std::ptr::null_mut();
        };
        match region_line(d, "reg+", host as usize, of, p.cast()) {
            Some((line, seq)) => d.add(Kind::Region, host, vec![m as usize, seq], line),
            None => std::ptr::null_mut(),
        }
    }
}

unsafe extern "C" fn mg_update_region(c: Ref, r: Ref, p: *const c_void) {
    // SAFETY: as above.
    unsafe {
        let d = doc(c);
        let Some(i) = d.find(r, Kind::Region) else {
            d.fail("reg~: not a live reg");
            return;
        };
        let (h, m) = (d.objects[i].host, d.objects[i].links[0]);
        let of = d.objects.iter().find(|o| o.r == m).map_or(0, |o| o.host);
        if let Some((line, seq)) = region_line(d, "reg~", h, of, p.cast()) {
            d.log.push(line);
            if let Some(i) = d.find(r, Kind::Region) {
                d.objects[i].links = vec![m, seq];
            }
        }
    }
}

unsafe extern "C" fn mg_destroy_region(c: Ref, r: Ref) {
    // SAFETY: a live controller.
    unsafe { doc(c) }.destroy(r, Kind::Region);
}

/// `ARAPlugInExtensionInstance`.
#[repr(C)]
pub(crate) struct ExtensionInstance {
    struct_size: usize,
    playback_ref: Ref,
    playback: *const PlaybackRenderer,
    editor_ref: Ref,
    editor: *const EditorRenderer,
    view_ref: Ref,
    view: *const EditorView,
}

type RegionCall = unsafe extern "C" fn(Ref, Ref);

#[repr(C)]
struct PlaybackRenderer {
    struct_size: usize,
    add_region: RegionCall,
    remove_region: RegionCall,
}

#[repr(C)]
struct EditorRenderer {
    struct_size: usize,
    add_region: RegionCall,
    remove_region: RegionCall,
    add_sequence: RegionCall,
    remove_sequence: RegionCall,
}

#[repr(C)]
struct ViewSelection {
    struct_size: usize,
    region_count: usize,
    regions: *const Ref,
    sequence_count: usize,
    sequences: *const Ref,
    time_range: *const [f64; 2],
}

#[repr(C)]
struct EditorView {
    struct_size: usize,
    notify_selection: unsafe extern "C" fn(Ref, *const ViewSelection),
    notify_hide: unsafe extern "C" fn(Ref, usize, *const Ref),
}

static PLAYBACK_RENDERER: PlaybackRenderer = PlaybackRenderer {
    struct_size: size_of::<PlaybackRenderer>(),
    add_region: pr_add,
    remove_region: pr_remove,
};

static EDITOR_RENDERER: EditorRenderer = EditorRenderer {
    struct_size: size_of::<EditorRenderer>(),
    add_region: er_add,
    remove_region: er_remove,
    add_sequence: es_add,
    remove_sequence: es_remove,
};

static EDITOR_VIEW: EditorView = EditorView {
    struct_size: size_of::<EditorView>(),
    notify_selection: ev_selection,
    notify_hide: ev_hide,
};

/// One binding of a plug-in instance; its address is the ref of every role interface.
pub(crate) struct Binding {
    instance: ExtensionInstance,
    controller: Ref,
    in_playback: Vec<usize>,
    in_editor: Vec<usize>,
}

/// The binding and its document behind a role ref.
///
/// # Safety
/// `r` must be a role ref of a live binding whose controller is live.
unsafe fn binding<'a>(r: Ref) -> (&'a mut Binding, &'a mut Document) {
    // SAFETY: per the contract.
    unsafe {
        let b = &mut *r.cast::<Binding>();
        let d = doc(b.controller);
        (b, d)
    }
}

/// Adds or removes `obj` (of `kind`) to one renderer list, logging `tag+`/`tag-`.
fn render(b_list: &mut Vec<usize>, d: &mut Document, obj: Ref, kind: Kind, tag: &str, add: bool) {
    let sign = if add { '+' } else { '-' };
    let Some(h) = d.host_of(obj, kind, &format!("{tag}{sign}")) else {
        return;
    };
    let at = b_list.iter().position(|x| *x == obj as usize);
    match (add, at) {
        (true, None) => {
            b_list.push(obj as usize);
            d.rendered.push(obj as usize);
        }
        (false, Some(i)) => {
            b_list.remove(i);
            if let Some(j) = d.rendered.iter().position(|x| *x == obj as usize) {
                d.rendered.remove(j);
            }
        }
        _ => {
            d.fail(&format!("{tag}{sign}: h{h} added twice or never added"));
            return;
        }
    }
    d.log.push(format!("{tag}{sign} h{h}"));
}

unsafe extern "C" fn pr_add(r: Ref, region: Ref) {
    // SAFETY: the host calls with a role ref of a live binding.
    let (b, d) = unsafe { binding(r) };
    render(&mut b.in_playback, d, region, Kind::Region, "pr", true);
}

unsafe extern "C" fn pr_remove(r: Ref, region: Ref) {
    // SAFETY: as above.
    let (b, d) = unsafe { binding(r) };
    render(&mut b.in_playback, d, region, Kind::Region, "pr", false);
}

unsafe extern "C" fn er_add(r: Ref, region: Ref) {
    // SAFETY: as above.
    let (b, d) = unsafe { binding(r) };
    render(&mut b.in_editor, d, region, Kind::Region, "er", true);
}

unsafe extern "C" fn er_remove(r: Ref, region: Ref) {
    // SAFETY: as above.
    let (b, d) = unsafe { binding(r) };
    render(&mut b.in_editor, d, region, Kind::Region, "er", false);
}

unsafe extern "C" fn es_add(r: Ref, sequence: Ref) {
    // SAFETY: as above.
    let (b, d) = unsafe { binding(r) };
    render(&mut b.in_editor, d, sequence, Kind::Sequence, "es", true);
}

unsafe extern "C" fn es_remove(r: Ref, sequence: Ref) {
    // SAFETY: as above.
    let (b, d) = unsafe { binding(r) };
    render(&mut b.in_editor, d, sequence, Kind::Sequence, "es", false);
}

/// Host refs of `count` plug-in refs of `kind`, as `h1,h2`.
///
/// # Safety
/// `refs` must point at `count` refs (or be null with `count` 0).
unsafe fn hosts(
    d: &mut Document,
    refs: *const Ref,
    count: usize,
    kind: Kind,
    what: &str,
) -> String {
    let refs = if count == 0 {
        &[][..]
    } else {
        // SAFETY: per the contract.
        unsafe { std::slice::from_raw_parts(refs, count) }
    };
    refs.iter()
        .filter_map(|r| d.host_of(*r, kind, what))
        .map(|h| format!("h{h}"))
        .collect::<Vec<_>>()
        .join(",")
}

unsafe extern "C" fn ev_selection(r: Ref, s: *const ViewSelection) {
    // SAFETY: as above; the selection is valid for this call.
    unsafe {
        let (_, d) = binding(r);
        let s = &*s;
        if !d.size_ok(s.struct_size, size_of::<ViewSelection>(), "sel") {
            return;
        }
        let regions = hosts(d, s.regions, s.region_count, Kind::Region, "sel");
        let sequences = hosts(d, s.sequences, s.sequence_count, Kind::Sequence, "sel");
        let range = if s.time_range.is_null() {
            "-".to_owned()
        } else {
            let [start, duration] = *s.time_range;
            format!("{start}+{duration}")
        };
        d.log
            .push(format!("sel r[{regions}] s[{sequences}] t{range}"));
    }
}

unsafe extern "C" fn ev_hide(r: Ref, count: usize, sequences: *const Ref) {
    // SAFETY: as above; the array is valid for this call.
    unsafe {
        let (_, d) = binding(r);
        let list = hosts(d, sequences, count, Kind::Sequence, "hide");
        d.log.push(format!("hide [{list}]"));
    }
}

/// A new binding of `controller` with `assigned` roles (`bindToDocumentControllerWithRoles`);
/// `None` (after an assert) without a controller. Its address is the ref of every role
/// interface: the caller keeps the box, unmoved, while the plug-in lives.
pub(crate) fn bind_instance(controller: Ref, known: i32, assigned: i32) -> Option<Box<Binding>> {
    if controller.is_null() {
        fixture_assert("bind: no controller");
        return None;
    }
    // SAFETY: the host binds to a live controller of this module.
    let d = unsafe { doc(controller) };
    d.log.push(format!("bind k{known} a{assigned}"));
    let mut b = Box::new(Binding {
        instance: ExtensionInstance {
            struct_size: size_of::<ExtensionInstance>(),
            playback_ref: std::ptr::null_mut(),
            playback: std::ptr::null(),
            editor_ref: std::ptr::null_mut(),
            editor: std::ptr::null(),
            view_ref: std::ptr::null_mut(),
            view: std::ptr::null(),
        },
        controller,
        in_playback: Vec::new(),
        in_editor: Vec::new(),
    });
    let me: Ref = (&raw mut *b).cast();
    let i = &mut b.instance;
    if assigned & 1 != 0 {
        (i.playback_ref, i.playback) = (me, &raw const PLAYBACK_RENDERER);
    }
    if assigned & 2 != 0 {
        (i.editor_ref, i.editor) = (me, &raw const EDITOR_RENDERER);
    }
    if assigned & 4 != 0 {
        (i.view_ref, i.view) = (me, &raw const EDITOR_VIEW);
    }
    Some(b)
}

impl Binding {
    /// The extension instance the plug-in hands to the host.
    pub(crate) fn instance(&self) -> *const ExtensionInstance {
        &raw const self.instance
    }
}

// ---------------------------------------------------------------------------------------------
// Content readers: audio sources, modifications and regions serve fixed content.
// Sources are graded Detected, modifications Adjusted, regions Approved. Content of a region is
// the modification's moved REGION_SHIFT seconds later and has only notes and tempo entries (the
// other types are "not available" there). A source or modification with the persistent id
// `garbage-count` reports i32::MAX events, `negative-count` reports -5.
// ---------------------------------------------------------------------------------------------

/// Seconds a region's content lies after its modification's.
pub(crate) const REGION_SHIFT: f64 = 10.0;

const MAJOR: [u8; 12] = [0xFF, 0, 0xFF, 0, 0xFF, 0xFF, 0, 0xFF, 0, 0xFF, 0, 0xFF];
const MAJOR_7: [u8; 12] = [0xFF, 0, 0, 0, 0xFF, 0, 0, 0xFF, 0, 0, 0, 0xFF];
const TRIAD: [u8; 12] = [1, 0, 0, 0, 3, 0, 0, 5, 0, 0, 0, 0];
const PITCHLESS: i32 = i32::MIN;

enum Event {
    Note(NoteRec),
    Tempo(TempoRec),
    Bar(BarRec),
    Tuning(TuningRec),
    Key(KeyRec),
    Chord(ChordRec),
}

/// A content reader: owned events (and the names they point at) and the count it reports.
struct Reader {
    events: Vec<Event>,
    _names: Vec<std::ffi::CString>,
    count: i32,
}

fn content_available(kind: Kind, ty: i32) -> bool {
    match kind {
        Kind::Region => matches!(ty, 10 | 20),
        _ => matches!(ty, 10 | 20 | 21 | 31 | 42 | 45),
    }
}

fn content_grade(kind: Kind) -> i32 {
    match kind {
        Kind::Source => 1,
        Kind::Modification => 2,
        _ => 3,
    }
}

/// The fixed events of `ty`, `shift` seconds later; notes are cut to `range` (they intersect it).
unsafe fn events_of(
    ty: i32,
    shift: f64,
    range: *const Range,
) -> (Vec<Event>, Vec<std::ffi::CString>) {
    let mut names = Vec::new();
    let mut name = |s: &str| {
        let c = std::ffi::CString::new(s).unwrap_or_default();
        let p = c.as_ptr();
        names.push(c);
        p
    };
    let mut events = Vec::new();
    match ty {
        10 => {
            // (frequency, pitch, volume, start, attack, note, signal); the third has no pitch.
            let notes = [
                (440.0, 69, 0.5, 0.0, 0.01, 0.5, 0.6),
                (493.88, 71, 0.75, 0.5, 0.02, 0.4, 0.5),
                (0.0, PITCHLESS, 1.0, 1.0, 0.0, 0.1, 0.2),
            ];
            for (frequency, pitch, volume, start, attack, note, signal) in notes {
                let start: f64 = start + shift;
                if !range.is_null() {
                    // SAFETY: the host's complete range record.
                    let (from, len) = unsafe { (read!(range, start), read!(range, duration)) };
                    if start >= from + len || start + signal <= from {
                        continue;
                    }
                }
                events.push(Event::Note(NoteRec {
                    frequency,
                    pitch,
                    volume,
                    start,
                    attack,
                    note,
                    signal,
                }));
            }
        }
        20 => {
            // 120 bpm, then 60 bpm.
            for (time, quarter) in [(0.0, 0.0), (2.0, 4.0), (4.0, 6.0)] {
                events.push(Event::Tempo(TempoRec {
                    time: time + shift,
                    quarter,
                }));
            }
        }
        21 => {
            for (numerator, denominator, position) in [(4, 4, 0.0), (3, 4, 8.0)] {
                events.push(Event::Bar(BarRec {
                    numerator,
                    denominator,
                    position,
                }));
            }
        }
        // Arabian Rast on C (the SDK's example), A = 432 Hz.
        31 => events.push(Event::Tuning(TuningRec {
            concert_pitch: 432.0,
            root: 0,
            tunings: [
                0.0, 0.0, 0.0, 0.0, -50.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -50.0,
            ],
            name: name("Rast"),
        })),
        42 => events.push(Event::Key(KeyRec {
            root: 0,
            intervals: MAJOR,
            name: name("C major"),
            position: 0.0,
        })),
        45 => {
            events.push(Event::Chord(ChordRec {
                root: 0,
                bass: 0,
                intervals: MAJOR_7,
                name: name("C\u{2206}7"),
                position: 0.0,
            }));
            events.push(Event::Chord(ChordRec {
                root: -1,
                bass: -1,
                intervals: TRIAD,
                name: std::ptr::null(),
                position: 4.0,
            }));
        }
        _ => {}
    }
    (events, names)
}

/// # Safety
/// `c` is a live controller, `r` a ref of `kind`, `range` null or the host's range record.
unsafe fn make_reader(c: Ref, r: Ref, kind: Kind, ty: i32, range: *const Range) -> Ref {
    // SAFETY: per the contract.
    unsafe {
        let d = doc(c);
        if d.find(r, kind).is_none() {
            d.fail("content reader: not a live object of its kind");
            return std::ptr::null_mut();
        }
        if !content_available(kind, ty) {
            d.fail("content reader for content that is not available");
            return std::ptr::null_mut();
        }
        let shift = if kind == Kind::Region {
            REGION_SHIFT
        } else {
            0.0
        };
        let (events, names) = events_of(ty, shift, range);
        let pid = graph_pids_by_ref(d)
            .into_iter()
            .find(|(k, o, _)| *k == kind && *o == r as usize)
            .map(|(_, _, pid)| pid);
        let count = match pid.as_deref() {
            Some("garbage-count") => i32::MAX,
            Some("negative-count") => -5,
            _ => events.len() as i32,
        };
        Box::into_raw(Box::new(Reader {
            events,
            _names: names,
            count,
        }))
        .cast()
    }
}

unsafe extern "C" fn ct_source_available(_: Ref, _: Ref, ty: i32) -> i32 {
    i32::from(content_available(Kind::Source, ty))
}

unsafe extern "C" fn ct_source_grade(_: Ref, _: Ref, _: i32) -> i32 {
    content_grade(Kind::Source)
}

unsafe extern "C" fn ct_source_reader(c: Ref, r: Ref, ty: i32, range: *const Range) -> Ref {
    // SAFETY: the host passes a live controller and object.
    unsafe { make_reader(c, r, Kind::Source, ty, range) }
}

unsafe extern "C" fn ct_modification_available(_: Ref, _: Ref, ty: i32) -> i32 {
    i32::from(content_available(Kind::Modification, ty))
}

unsafe extern "C" fn ct_modification_grade(_: Ref, _: Ref, _: i32) -> i32 {
    content_grade(Kind::Modification)
}

unsafe extern "C" fn ct_modification_reader(c: Ref, r: Ref, ty: i32, range: *const Range) -> Ref {
    // SAFETY: the host passes a live controller and object.
    unsafe { make_reader(c, r, Kind::Modification, ty, range) }
}

unsafe extern "C" fn ct_region_available(_: Ref, _: Ref, ty: i32) -> i32 {
    i32::from(content_available(Kind::Region, ty))
}

unsafe extern "C" fn ct_region_grade(_: Ref, _: Ref, _: i32) -> i32 {
    content_grade(Kind::Region)
}

unsafe extern "C" fn ct_region_reader(c: Ref, r: Ref, ty: i32, range: *const Range) -> Ref {
    // SAFETY: the host passes a live controller and object.
    unsafe { make_reader(c, r, Kind::Region, ty, range) }
}

unsafe extern "C" fn ct_count(_: Ref, reader: Ref) -> i32 {
    // SAFETY: a reader made by `make_reader`, not yet destroyed.
    unsafe { &*reader.cast::<Reader>() }.count
}

unsafe extern "C" fn ct_data(_: Ref, reader: Ref, index: i32) -> *const c_void {
    // SAFETY: a reader made by `make_reader`, not yet destroyed.
    let r = unsafe { &*reader.cast::<Reader>() };
    match usize::try_from(index).ok().and_then(|i| r.events.get(i)) {
        Some(Event::Note(e)) => std::ptr::from_ref(e).cast(),
        Some(Event::Tempo(e)) => std::ptr::from_ref(e).cast(),
        Some(Event::Bar(e)) => std::ptr::from_ref(e).cast(),
        Some(Event::Tuning(e)) => std::ptr::from_ref(e).cast(),
        Some(Event::Key(e)) => std::ptr::from_ref(e).cast(),
        Some(Event::Chord(e)) => std::ptr::from_ref(e).cast(),
        None => std::ptr::null(),
    }
}

unsafe extern "C" fn ct_destroy(_: Ref, reader: Ref) {
    // SAFETY: a reader made by `make_reader`, destroyed once.
    drop(unsafe { Box::from_raw(reader.cast::<Reader>()) });
}
