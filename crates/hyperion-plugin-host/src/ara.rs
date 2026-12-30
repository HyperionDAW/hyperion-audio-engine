//! ARA 2 (Audio Random Access) plug-in discovery: which installed plug-ins offer ARA and what
//! their ARA factory says about itself.
//!
//! Written from the public ARA SDK API headers (Celemony `ARA_API`, Apache-2.0:
//! `ARAInterface.h`, `ARAVST3.h`, `ARACLAP.h`) and the SDK's API documentation. 1.x never
//! hosted ARA (its catalogue field `hasARAExtension` is always written as `false`), so nothing
//! here follows 1.x behaviour; the catalogue flag is now filled from the scan.
//!
//! What this file covers:
//! - the identifiers a host looks for: the VST3 class category of the ARA main factory and the
//!   interface ids of `IMainFactory`, `IPlugInEntryPoint` and `IPlugInEntryPoint2`; the CLAP
//!   factory id and plug-in features;
//! - the in-memory layout of the SDK's `ARAFactory` record and a checked reader that copies it
//!   into [`AraFactoryInfo`].
//!
//! The document controller, the model graph, the audio source readers and the binding to a
//! plug-in instance are in [`document`]; [`session`] drives them for a project.

pub mod document;
pub mod session;

pub use document::{
    ARCHIVE_VERSION, AraAnalysisProgress, AraAnalysisState, AraArchive, AraArchiveBytes,
    AraAudioModification, AraAudioSource, AraAudioSourceInfo, AraBarSignature, AraBindingId,
    AraChord, AraColor, AraContent, AraContentChange, AraContentGrade, AraContentRange,
    AraContentRead, AraContentTarget, AraContentType, AraContentUpdateFlags, AraDocument,
    AraDocumentError, AraHostEvent, AraIdMap, AraKeySignature, AraMusicalContext, AraNote,
    AraObjectId, AraObjectKind, AraPlaybackRegion, AraRegionSequence, AraRenderer,
    AraRestoreFilter, AraRoles, AraStoreFilter, AraTempoEntry, AraTimelineError, AraTuning,
    MAX_CONTENT_EVENTS, MAX_PENDING_NOTICES, transformation, validate_timeline,
};
pub use session::{
    AraBackend, AraClipAdd, AraClipIds, AraClipPlacement, AraClipSource, AraClipTiming,
    AraSequenceSpec, AraSession, AraSessionError, AraSessionOpen,
};

use std::ffi::{CStr, c_char, c_void};

/// VST3 class category of an ARA main factory (`kARAMainFactoryClass`). A module that lists a
/// class with this category offers ARA for its audio processor classes.
pub const VST3_MAIN_FACTORY_CLASS: &str = "ARA Main Factory Class";

/// Interface id of the VST3 `ARA::IMainFactory` (four 32-bit words as the SDK declares them).
pub const VST3_MAIN_FACTORY_IID: [u32; 4] = [0xDB2A_1669, 0xFAFD_42A5, 0xA82F_864F, 0x7B68_72EA];
/// Interface id of the VST3 `ARA::IPlugInEntryPoint` (on the audio processor class).
pub const VST3_ENTRY_POINT_IID: [u32; 4] = [0x1281_4E54, 0xA1CE_4076, 0x82B9_6813, 0x1695_0BD6];
/// Interface id of the VST3 `ARA::IPlugInEntryPoint2` (ARA 2 binding with instance roles).
pub const VST3_ENTRY_POINT2_IID: [u32; 4] = [0xCD9A_5913, 0xC9EB_46D7, 0x96CA_53AD, 0xD1DB_89F5];

/// CLAP factory id of the ARA factory (`CLAP_EXT_ARA_FACTORY`).
pub const CLAP_FACTORY_ID: &str = "org.ara-audio.ara.factory/2";
/// CLAP factory id used by plug-ins built against the draft CLAP binding.
pub const CLAP_FACTORY_ID_DRAFT: &str = "org.ara-audio.ara.factory.draft/2";
/// CLAP plug-in feature: the plug-in can be used with or without ARA.
pub const CLAP_FEATURE_SUPPORTED: &str = "ara:supported";
/// CLAP plug-in feature: the plug-in only works when bound to an ARA document.
pub const CLAP_FEATURE_REQUIRED: &str = "ara:required";

/// How a CLAP plug-in declares ARA in its feature list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClapAraFeature {
    /// `ara:supported`: works with or without an ARA document.
    Supported,
    /// `ara:required`: only usable bound to an ARA document.
    Required,
}

/// The ARA feature a CLAP descriptor's feature list declares, `None` when it names neither.
/// `ara:required` wins when both are listed (the stricter promise).
#[must_use]
pub fn clap_ara_feature<S: AsRef<str>>(features: &[S]) -> Option<ClapAraFeature> {
    let has = |id: &str| features.iter().any(|f| f.as_ref().eq_ignore_ascii_case(id));
    if has(CLAP_FEATURE_REQUIRED) {
        Some(ClapAraFeature::Required)
    } else if has(CLAP_FEATURE_SUPPORTED) {
        Some(ClapAraFeature::Supported)
    } else {
        None
    }
}

/// ARA API generations (`ARAAPIGeneration`), in the SDK's numbering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ApiGeneration {
    /// 1.0 draft (1).
    Ara1Draft,
    /// 1.0 final (2).
    Ara1,
    /// 2.0 draft (3).
    Ara2Draft,
    /// 2.0 final (4).
    Ara2,
    /// 2.x draft (5).
    Ara2xDraft,
    /// 2.3 final (6).
    Ara23,
    /// A value this host does not know (a newer SDK).
    Other(i32),
}

impl ApiGeneration {
    /// The generation of an SDK value.
    #[must_use]
    pub const fn from_raw(raw: i32) -> Self {
        match raw {
            1 => Self::Ara1Draft,
            2 => Self::Ara1,
            3 => Self::Ara2Draft,
            4 => Self::Ara2,
            5 => Self::Ara2xDraft,
            6 => Self::Ara23,
            other => Self::Other(other),
        }
    }

    /// The SDK value.
    #[must_use]
    pub const fn raw(self) -> i32 {
        match self {
            Self::Ara1Draft => 1,
            Self::Ara1 => 2,
            Self::Ara2Draft => 3,
            Self::Ara2 => 4,
            Self::Ara2xDraft => 5,
            Self::Ara23 => 6,
            Self::Other(raw) => raw,
        }
    }
}

/// The generation this host asks for when it initialises a factory: ARA 2.0 final, the first
/// generation with the instance roles of `IPlugInEntryPoint2` that a 2.0 host relies on.
pub const HOST_API_GENERATION: ApiGeneration = ApiGeneration::Ara2;

/// Content an ARA plug-in can analyse (`ARAContentType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentType {
    /// Notes (10).
    Notes,
    /// Beat markers (11).
    BeatMarkers,
    /// Tempo entries (20).
    TempoEntries,
    /// Bar signatures (21).
    BarSignatures,
    /// Static tuning (31).
    StaticTuning,
    /// Key signatures (42).
    KeySignatures,
    /// Sheet chords (45).
    SheetChords,
    /// A value this host does not know.
    Other(i32),
}

impl ContentType {
    /// The content type of an SDK value.
    #[must_use]
    pub const fn from_raw(raw: i32) -> Self {
        match raw {
            10 => Self::Notes,
            11 => Self::BeatMarkers,
            20 => Self::TempoEntries,
            21 => Self::BarSignatures,
            31 => Self::StaticTuning,
            42 => Self::KeySignatures,
            45 => Self::SheetChords,
            other => Self::Other(other),
        }
    }
}

/// Playback transformations a plug-in can apply (`ARAPlaybackTransformationFlags`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PlaybackTransforms(pub i32);

impl PlaybackTransforms {
    /// Time stretching.
    pub const TIMESTRETCH: i32 = 1 << 0;
    /// Time stretching that follows the song tempo.
    pub const TIMESTRETCH_REFLECTING_TEMPO: i32 = 1 << 1;
    /// Content-based fade at the tail.
    pub const FADE_AT_TAIL: i32 = 1 << 2;
    /// Content-based fade at the head.
    pub const FADE_AT_HEAD: i32 = 1 << 3;

    /// `true` when every bit of `flag` is set.
    #[must_use]
    pub const fn has(self, flag: i32) -> bool {
        self.0 & flag == flag
    }
}

/// The SDK's `ARAFactory` record as it sits in the plug-in's memory.
///
/// The SDK packs its records to 1 byte on x86 and to 8 bytes on ARM; every field here is at most
/// 8 bytes wide, so ARM packing equals the natural C layout.
#[cfg_attr(any(target_arch = "x86", target_arch = "x86_64"), repr(C, packed))]
#[cfg_attr(not(any(target_arch = "x86", target_arch = "x86_64")), repr(C))]
#[derive(Clone, Copy, Debug)]
pub struct RawFactory {
    /// Size of the record the plug-in filled (`structSize`).
    pub struct_size: usize,
    /// Lowest supported generation.
    pub lowest_generation: i32,
    /// Highest supported generation.
    pub highest_generation: i32,
    /// Persistent id of the factory.
    pub factory_id: *const c_char,
    /// `initializeARAWithConfiguration`.
    pub initialize: Option<unsafe extern "C" fn(*const c_void)>,
    /// `uninitializeARA`.
    pub uninitialize: Option<unsafe extern "C" fn()>,
    /// Plug-in name.
    pub plug_in_name: *const c_char,
    /// Vendor name (the ARA factory's manufacturer string).
    pub vendor: *const c_char,
    /// Information URL.
    pub information_url: *const c_char,
    /// Version text.
    pub version: *const c_char,
    /// `createDocumentControllerWithDocument`.
    pub create_document_controller:
        Option<unsafe extern "C" fn(*const c_void, *const c_void) -> *const c_void>,
    /// Archive id the plug-in writes.
    pub document_archive_id: *const c_char,
    /// Number of older archive ids it still reads.
    pub compatible_archive_ids_count: usize,
    /// Older archive ids it still reads.
    pub compatible_archive_ids: *const *const c_char,
    /// Number of analysable content types.
    pub analyzeable_content_types_count: usize,
    /// Analysable content types.
    pub analyzeable_content_types: *const i32,
    /// Supported playback transformations.
    pub playback_transforms: i32,
    /// Whether it can store audio file chunks (ARA 2.0 final addition).
    pub supports_audio_file_chunks: i32,
}

/// Smallest record a plug-in may fill: up to and including the playback transformation flags
/// (the audio-file-chunk flag came later and is read only when the record is large enough).
pub const RAW_FACTORY_MIN_SIZE: usize =
    std::mem::offset_of!(RawFactory, playback_transforms) + size_of::<i32>();

/// Upper bound for list lengths read from a plug-in record; anything larger is a broken record.
const MAX_LIST: usize = 4096;

/// What an ARA factory says about itself, copied out of the plug-in's memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AraFactoryInfo {
    /// Persistent id of the factory (matches a processor class to its factory).
    pub factory_id: String,
    /// Plug-in name.
    pub plug_in_name: String,
    /// Manufacturer name.
    pub manufacturer: String,
    /// Information URL.
    pub information_url: String,
    /// Version text.
    pub version: String,
    /// Lowest supported generation.
    pub lowest_generation: ApiGeneration,
    /// Highest supported generation.
    pub highest_generation: ApiGeneration,
    /// Archive id the plug-in writes.
    pub document_archive_id: String,
    /// Older archive ids it still reads.
    pub compatible_archive_ids: Vec<String>,
    /// Content it can analyse.
    pub analyzeable_content: Vec<ContentType>,
    /// Playback transformations it supports.
    pub playback_transforms: PlaybackTransforms,
    /// Whether it can store audio file chunks.
    pub supports_audio_file_chunks: bool,
}

impl AraFactoryInfo {
    /// `true` when this host's generation ([`HOST_API_GENERATION`]) is in the factory's range.
    #[must_use]
    pub fn supports_host_generation(&self) -> bool {
        self.lowest_generation <= HOST_API_GENERATION
            && HOST_API_GENERATION <= self.highest_generation
    }
}

/// Why a factory record could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AraFactoryError {
    /// The plug-in returned no record.
    Missing,
    /// The record is smaller than the SDK minimum.
    TooSmall(usize),
    /// A required text is missing.
    MissingText(&'static str),
    /// A list is longer than a sane record holds, or its pointer is missing.
    BrokenList(&'static str),
}

impl std::fmt::Display for AraFactoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => write!(f, "the plug-in returned no ARA factory"),
            Self::TooSmall(size) => write!(
                f,
                "ARA factory record of {size} bytes is smaller than the minimum of \
                 {RAW_FACTORY_MIN_SIZE}"
            ),
            Self::MissingText(what) => write!(f, "ARA factory has no {what}"),
            Self::BrokenList(what) => write!(f, "ARA factory list {what} is broken"),
        }
    }
}

impl std::error::Error for AraFactoryError {}

/// Copy of a NUL-terminated text, `None` for a null pointer.
///
/// # Safety
/// A non-null `text` must point to a NUL-terminated string that stays valid for the call.
unsafe fn text(text: *const c_char) -> Option<String> {
    (!text.is_null()).then(|| {
        // SAFETY: the caller guarantees a valid NUL-terminated string when non-null.
        unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned()
    })
}

/// Reads an ARA factory record.
///
/// # Safety
/// A non-null `raw` must point to at least as many readable bytes as the record states in its
/// first field `structSize` (only those bytes are read), whose texts
/// and lists stay valid for the call, as the SDK promises for the lifetime of the module.
pub unsafe fn read_factory(raw: *const RawFactory) -> Result<AraFactoryInfo, AraFactoryError> {
    if raw.is_null() {
        return Err(AraFactoryError::Missing);
    }
    // SAFETY: the caller guarantees `structSize` bytes readable; the first field is read
    // unaligned because the record is packed on x86.
    let size = unsafe { std::ptr::addr_of!((*raw).struct_size).read_unaligned() };
    if size < RAW_FACTORY_MIN_SIZE {
        return Err(AraFactoryError::TooSmall(size));
    }
    // Only the bytes the plug-in filled are copied (an older factory stops before the later
    // fields); the rest of the copy stays zero, so a short record reads those fields as unset.
    let filled = size.min(size_of::<RawFactory>());
    let mut copy = std::mem::MaybeUninit::<RawFactory>::zeroed();
    // SAFETY: the caller guarantees `size` readable bytes at `raw` and `filled <= size`; the
    // destination is a local record of `size_of::<RawFactory>() >= filled` bytes. Byte copies
    // need no alignment.
    unsafe {
        std::ptr::copy_nonoverlapping(raw.cast::<u8>(), copy.as_mut_ptr().cast::<u8>(), filled);
    }
    // SAFETY: every field is an integer, a raw pointer or an optional fn pointer, for which
    // all-zero bytes (from `zeroed`) or the plug-in's bytes are valid values.
    let r = unsafe { copy.assume_init() };
    let chunks = size >= size_of::<RawFactory>() && r.supports_audio_file_chunks != 0;
    let need = |p: *const c_char, what: &'static str| {
        // SAFETY: the SDK texts are NUL-terminated and live as long as the module.
        unsafe { text(p) }.ok_or(AraFactoryError::MissingText(what))
    };
    let optional = |p: *const c_char| {
        // SAFETY: as for `need`.
        unsafe { text(p) }.unwrap_or_default()
    };
    let compatible_count = r.compatible_archive_ids_count;
    let compatible_list = r.compatible_archive_ids;
    let content_count = r.analyzeable_content_types_count;
    let content_list = r.analyzeable_content_types;
    let compatible_archive_ids = list(
        compatible_list,
        compatible_count,
        "compatibleDocumentArchiveIDs",
    )?
    .iter()
    .map(|&p| need(p, "compatible archive id"))
    .collect::<Result<_, _>>()?;
    let analyzeable_content = list(content_list, content_count, "analyzeableContentTypes")?
        .iter()
        .map(|&raw| ContentType::from_raw(raw))
        .collect();
    Ok(AraFactoryInfo {
        factory_id: need(r.factory_id, "factory id")?,
        plug_in_name: need(r.plug_in_name, "plug-in name")?,
        manufacturer: optional(r.vendor),
        information_url: optional(r.information_url),
        version: optional(r.version),
        lowest_generation: ApiGeneration::from_raw(r.lowest_generation),
        highest_generation: ApiGeneration::from_raw(r.highest_generation),
        document_archive_id: need(r.document_archive_id, "document archive id")?,
        compatible_archive_ids,
        analyzeable_content,
        playback_transforms: PlaybackTransforms(r.playback_transforms),
        supports_audio_file_chunks: chunks,
    })
}

/// A plug-in list as a slice (empty for a zero count).
fn list<'a, T>(
    ptr: *const T,
    count: usize,
    what: &'static str,
) -> Result<&'a [T], AraFactoryError> {
    if count == 0 {
        return Ok(&[]);
    }
    if ptr.is_null() || count > MAX_LIST {
        return Err(AraFactoryError::BrokenList(what));
    }
    // SAFETY: non-null, bounded count; the SDK keeps factory lists alive with the module.
    // Lists of pointers and of 32-bit values are naturally aligned in the plug-in's memory.
    Ok(unsafe { std::slice::from_raw_parts(ptr, count) })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Strings {
        id: &'static CStr,
        name: &'static CStr,
        archive: &'static CStr,
        old: [*const c_char; 2],
        content: [i32; 3],
    }

    fn strings() -> Strings {
        Strings {
            id: c"org.example.ara.test",
            name: c"Test ARA",
            archive: c"org.example.ara.archive.2",
            old: [
                c"org.example.ara.archive.1".as_ptr(),
                c"org.example.ara.archive.0".as_ptr(),
            ],
            content: [10, 20, 99],
        }
    }

    fn record(s: &Strings) -> RawFactory {
        RawFactory {
            struct_size: size_of::<RawFactory>(),
            lowest_generation: 3,
            highest_generation: 6,
            factory_id: s.id.as_ptr(),
            initialize: None,
            uninitialize: None,
            plug_in_name: s.name.as_ptr(),
            vendor: c"Example".as_ptr(),
            information_url: std::ptr::null(),
            version: c"2.1.0".as_ptr(),
            create_document_controller: None,
            document_archive_id: s.archive.as_ptr(),
            compatible_archive_ids_count: 2,
            compatible_archive_ids: s.old.as_ptr(),
            analyzeable_content_types_count: 3,
            analyzeable_content_types: s.content.as_ptr(),
            playback_transforms: PlaybackTransforms::TIMESTRETCH
                | PlaybackTransforms::TIMESTRETCH_REFLECTING_TEMPO,
            supports_audio_file_chunks: 1,
        }
    }

    /// The SDK record on 64-bit targets: 18 fields, 128 bytes, minimum up to the playback
    /// flags (124 bytes); the same offsets with 1-byte (x86) or natural (ARM) packing.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn factory_record_has_the_sdk_layout() {
        assert_eq!(size_of::<RawFactory>(), 128);
        assert_eq!(RAW_FACTORY_MIN_SIZE, 124);
        assert_eq!(std::mem::offset_of!(RawFactory, factory_id), 16);
        assert_eq!(std::mem::offset_of!(RawFactory, plug_in_name), 40);
        assert_eq!(std::mem::offset_of!(RawFactory, document_archive_id), 80);
        assert_eq!(
            std::mem::offset_of!(RawFactory, analyzeable_content_types),
            112
        );
    }

    #[test]
    fn a_full_record_reads_every_field() {
        let s = strings();
        let r = record(&s);
        // SAFETY: `r` and its texts and lists live on this stack frame.
        let info = unsafe { read_factory(&raw const r) }.unwrap();
        assert_eq!(info.factory_id, "org.example.ara.test");
        assert_eq!(info.plug_in_name, "Test ARA");
        assert_eq!(info.manufacturer, "Example");
        assert_eq!(info.information_url, "");
        assert_eq!(info.version, "2.1.0");
        assert_eq!(info.lowest_generation, ApiGeneration::Ara2Draft);
        assert_eq!(info.highest_generation, ApiGeneration::Ara23);
        assert!(info.supports_host_generation());
        assert_eq!(info.document_archive_id, "org.example.ara.archive.2");
        assert_eq!(
            info.compatible_archive_ids,
            ["org.example.ara.archive.1", "org.example.ara.archive.0"]
        );
        assert_eq!(
            info.analyzeable_content,
            [
                ContentType::Notes,
                ContentType::TempoEntries,
                ContentType::Other(99)
            ]
        );
        assert!(
            info.playback_transforms
                .has(PlaybackTransforms::TIMESTRETCH)
        );
        assert!(
            !info
                .playback_transforms
                .has(PlaybackTransforms::FADE_AT_HEAD)
        );
        assert!(info.supports_audio_file_chunks);
    }

    #[test]
    fn a_minimum_size_record_ignores_the_later_chunk_flag() {
        let s = strings();
        let mut r = record(&s);
        r.struct_size = RAW_FACTORY_MIN_SIZE;
        // SAFETY: as above.
        let info = unsafe { read_factory(&raw const r) }.unwrap();
        assert!(!info.supports_audio_file_chunks);
    }

    /// An older factory's record ends at the minimum size: placed at the very end of an
    /// exactly-sized allocation, it reads without touching a byte past its stated size.
    #[test]
    fn a_minimum_size_record_at_the_end_of_its_allocation_is_not_over_read() {
        let s = strings();
        let mut r = record(&s);
        r.struct_size = RAW_FACTORY_MIN_SIZE;
        r.supports_audio_file_chunks = 1;
        // SAFETY: `r` is a plain record; its first RAW_FACTORY_MIN_SIZE bytes are copied into a
        // buffer of exactly that size.
        let bytes: Box<[u8]> = unsafe {
            std::slice::from_raw_parts((&raw const r).cast::<u8>(), RAW_FACTORY_MIN_SIZE)
        }
        .into();
        assert_eq!(bytes.len(), RAW_FACTORY_MIN_SIZE);
        // SAFETY: the buffer holds `structSize` bytes; texts and lists live in `s`.
        let info = unsafe { read_factory(bytes.as_ptr().cast::<RawFactory>()) }.unwrap();
        assert_eq!(info.plug_in_name, "Test ARA");
        assert_eq!(info.analyzeable_content.len(), 3);
        assert!(
            !info.supports_audio_file_chunks,
            "the later field is not read"
        );
    }

    #[test]
    fn broken_records_are_refused() {
        let s = strings();
        let mut r = record(&s);
        r.struct_size = RAW_FACTORY_MIN_SIZE - 1;
        assert_eq!(
            // SAFETY: as above.
            unsafe { read_factory(&raw const r) },
            Err(AraFactoryError::TooSmall(RAW_FACTORY_MIN_SIZE - 1))
        );
        let mut r = record(&s);
        r.factory_id = std::ptr::null();
        assert_eq!(
            // SAFETY: as above.
            unsafe { read_factory(&raw const r) },
            Err(AraFactoryError::MissingText("factory id"))
        );
        let mut r = record(&s);
        r.analyzeable_content_types = std::ptr::null();
        assert_eq!(
            // SAFETY: as above.
            unsafe { read_factory(&raw const r) },
            Err(AraFactoryError::BrokenList("analyzeableContentTypes"))
        );
        assert_eq!(
            // SAFETY: a null record is refused before any read.
            unsafe { read_factory(std::ptr::null()) },
            Err(AraFactoryError::Missing)
        );
    }

    #[test]
    fn an_old_generation_range_is_not_usable_by_this_host() {
        let s = strings();
        let mut r = record(&s);
        r.lowest_generation = 1;
        r.highest_generation = 2;
        // SAFETY: as above.
        let info = unsafe { read_factory(&raw const r) }.unwrap();
        assert!(!info.supports_host_generation());
        assert_eq!(ApiGeneration::from_raw(7), ApiGeneration::Other(7));
        assert_eq!(ApiGeneration::Other(7).raw(), 7);
    }

    #[test]
    fn clap_features_name_ara_support() {
        assert_eq!(
            clap_ara_feature(&["audio-effect", "ara:supported"]),
            Some(ClapAraFeature::Supported)
        );
        assert_eq!(
            clap_ara_feature(&["ara:supported", "ARA:Required"]),
            Some(ClapAraFeature::Required)
        );
        assert_eq!(clap_ara_feature(&["audio-effect"]), None);
        assert_eq!(clap_ara_feature::<&str>(&[]), None);
    }
}
