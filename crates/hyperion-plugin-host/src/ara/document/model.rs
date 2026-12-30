//! ARA model graph: musical contexts, region sequences, audio sources, audio modifications and playback regions of one document.
//!
//! The host keeps every object it created under an [`AraObjectId`] that is also the host ref it
//! hands to the plug-in (audio readers look the source up by it). The graph rules of the SDK are
//! checked here before the plug-in sees a call: edits only inside an editing cycle, parents and
//! links must be live objects of the right kind, and an object still referred to cannot be
//! destroyed. Source: public ARA SDK headers (`ARAInterface.h`, Apache-2.0).

use super::{
    AraAudioSource, AraBarSignature, AraContentUpdateFlags, AraDocument, AraDocumentError,
    AraTempoEntry, CString, Ref, Timeline, c_char, c_void, lock, validate_timeline,
};
use std::collections::BTreeMap;
use std::sync::Arc;

/// A host-side model object (also the host ref the plug-in gets for it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AraObjectId(pub usize);

/// An object colour (`ARAColor`, 0..1 per channel).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AraColor {
    /// Red.
    pub r: f32,
    /// Green.
    pub g: f32,
    /// Blue.
    pub b: f32,
}

/// A musical context (the song timeline: tempo and signatures come through content access).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AraMusicalContext {
    /// Shown name.
    pub name: String,
    /// Order among musical contexts.
    pub order_index: i32,
    /// Colour, if the host has one.
    pub color: Option<AraColor>,
}

/// A region sequence (a track) in a musical context.
#[derive(Clone, Debug, PartialEq)]
pub struct AraRegionSequence {
    /// Shown name.
    pub name: String,
    /// Order among region sequences (track order).
    pub order_index: i32,
    /// The musical context it plays in.
    pub musical_context: AraObjectId,
    /// Colour, if the host has one.
    pub color: Option<AraColor>,
}

/// An audio source (one audio file or recording).
#[derive(Clone, Debug, PartialEq)]
pub struct AraAudioSourceInfo {
    /// Shown name (`None`: the plug-in may make one up).
    pub name: Option<String>,
    /// Id unique among the document's audio sources, stable across save and load.
    pub persistent_id: String,
    /// Frames per channel.
    pub sample_count: i64,
    /// Sample rate in Hz.
    pub sample_rate: f64,
    /// Channel count.
    pub channel_count: u16,
    /// Whether the material is worth reading as 64-bit samples.
    pub merits_64_bit_samples: bool,
}

/// An audio modification (the plug-in's edits of one audio source).
#[derive(Clone, Debug, PartialEq)]
pub struct AraAudioModification {
    /// Shown name.
    pub name: Option<String>,
    /// Id unique among the document's audio modifications, stable across save and load.
    pub persistent_id: String,
}

/// `ARAPlaybackTransformationFlags`.
pub mod transformation {
    /// No time stretch, no content based fades.
    pub const NO_CHANGES: u32 = 0;
    /// The region may be time stretched.
    pub const TIMESTRETCH: u32 = 1 << 0;
    /// The stretch follows the tempo map.
    pub const TIMESTRETCH_REFLECTING_TEMPO: u32 = 1 << 1;
    /// Content based fade at the tail.
    pub const CONTENT_BASED_FADE_AT_TAIL: u32 = 1 << 2;
    /// Content based fade at the head.
    pub const CONTENT_BASED_FADE_AT_HEAD: u32 = 1 << 3;
}

/// A playback region (a clip: part of a modification placed on the timeline).
#[derive(Clone, Debug, PartialEq)]
pub struct AraPlaybackRegion {
    /// [`transformation`] flags.
    pub transformation_flags: u32,
    /// Start in the modification, seconds.
    pub start_in_modification: f64,
    /// Length in the modification, seconds.
    pub duration_in_modification: f64,
    /// Start on the timeline, seconds.
    pub start_in_playback: f64,
    /// Length on the timeline, seconds.
    pub duration_in_playback: f64,
    /// The region sequence (track) it sits in.
    pub region_sequence: AraObjectId,
    /// Shown name.
    pub name: Option<String>,
    /// Colour, if the host has one.
    pub color: Option<AraColor>,
}

/// The kind of a model object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AraObjectKind {
    /// [`AraMusicalContext`].
    MusicalContext,
    /// [`AraRegionSequence`].
    RegionSequence,
    /// [`AraAudioSourceInfo`].
    AudioSource,
    /// [`AraAudioModification`].
    AudioModification,
    /// [`AraPlaybackRegion`].
    PlaybackRegion,
}

#[derive(Debug)]
struct Object {
    kind: AraObjectKind,
    /// The plug-in's ref for it.
    plugin: Ref,
    /// Objects this one refers to (parent first).
    links: Vec<AraObjectId>,
    /// Persistent id (sources and modifications).
    persistent_id: Option<String>,
    /// Audio sources: whether sample access is on.
    samples_access: bool,
    /// Sources and modifications: deactivated for the undo history.
    deactivated: bool,
}

/// The model objects of one document.
#[derive(Debug, Default)]
pub(super) struct ModelGraph {
    objects: BTreeMap<usize, Object>,
    next: usize,
    pub(super) editing: bool,
}

// SDK records (packed to 1 byte on x86, natural on ARM) ----------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct RawColor {
    r: f32,
    g: f32,
    b: f32,
}

macro_rules! sdk_record {
    ($(#[$m:meta])* struct $name:ident { $($f:ident: $t:ty,)* }) => {
        $(#[$m])*
        #[cfg_attr(any(target_arch = "x86", target_arch = "x86_64"), repr(C, packed))]
        #[cfg_attr(not(any(target_arch = "x86", target_arch = "x86_64")), repr(C))]
        struct $name { $($f: $t,)* }
    };
}

sdk_record! {
    /// `ARAMusicalContextProperties`.
    struct MusicalContextProperties {
        struct_size: usize,
        name: *const c_char,
        order_index: i32,
        color: *const RawColor,
    }
}

sdk_record! {
    /// `ARARegionSequenceProperties`.
    struct RegionSequenceProperties {
        struct_size: usize,
        name: *const c_char,
        order_index: i32,
        musical_context: Ref,
        color: *const RawColor,
    }
}

sdk_record! {
    /// `ARAAudioSourceProperties` (no channel arrangement: type 0, null).
    struct AudioSourceProperties {
        struct_size: usize,
        name: *const c_char,
        persistent_id: *const c_char,
        sample_count: i64,
        sample_rate: f64,
        channel_count: i32,
        merits_64_bit_samples: i32,
        channel_arrangement_data_type: i32,
        channel_arrangement: *const c_void,
    }
}

sdk_record! {
    /// `ARAAudioModificationProperties`.
    struct AudioModificationProperties {
        struct_size: usize,
        name: *const c_char,
        persistent_id: *const c_char,
    }
}

sdk_record! {
    /// `ARAPlaybackRegionProperties`.
    struct PlaybackRegionProperties {
        struct_size: usize,
        transformation_flags: u32,
        start_in_modification: f64,
        duration_in_modification: f64,
        start_in_playback: f64,
        duration_in_playback: f64,
        musical_context: Ref,
        region_sequence: Ref,
        name: *const c_char,
        color: *const RawColor,
    }
}

/// Indexes into `ControllerInterface::model_graph` (SDK order from `createMusicalContext`).
mod at {
    pub const CREATE_MUSICAL_CONTEXT: usize = 0;
    pub const UPDATE_MUSICAL_CONTEXT: usize = 1;
    pub const UPDATE_MUSICAL_CONTEXT_CONTENT: usize = 2;
    pub const DESTROY_MUSICAL_CONTEXT: usize = 3;
    pub const CREATE_AUDIO_SOURCE: usize = 4;
    pub const UPDATE_AUDIO_SOURCE: usize = 5;
    pub const ENABLE_SAMPLES_ACCESS: usize = 7;
    pub const DEACTIVATE_AUDIO_SOURCE: usize = 8;
    pub const DESTROY_AUDIO_SOURCE: usize = 9;
    pub const CREATE_AUDIO_MODIFICATION: usize = 10;
    pub const CLONE_AUDIO_MODIFICATION: usize = 11;
    pub const UPDATE_AUDIO_MODIFICATION: usize = 12;
    pub const DEACTIVATE_AUDIO_MODIFICATION: usize = 13;
    pub const DESTROY_AUDIO_MODIFICATION: usize = 14;
    pub const CREATE_PLAYBACK_REGION: usize = 15;
    pub const UPDATE_PLAYBACK_REGION: usize = 16;
    pub const DESTROY_PLAYBACK_REGION: usize = 17;
    pub const SOURCE_ANALYSIS_INCOMPLETE: usize = 19;
    pub const REQUEST_SOURCE_ANALYSIS: usize = 20;
    pub const CREATE_REGION_SEQUENCE: usize = 32;
    pub const UPDATE_REGION_SEQUENCE: usize = 33;
    pub const DESTROY_REGION_SEQUENCE: usize = 34;
}

type CreateFn = unsafe extern "C" fn(Ref, Ref, *const c_void) -> Ref;
type CreateChildFn = unsafe extern "C" fn(Ref, Ref, Ref, *const c_void) -> Ref;
type UpdateFn = unsafe extern "C" fn(Ref, Ref, *const c_void);
type DestroyFn = unsafe extern "C" fn(Ref, Ref);
type ContentUpdateFn = unsafe extern "C" fn(Ref, Ref, *const c_void, i32);
type EnableFn = unsafe extern "C" fn(Ref, Ref, i32);
type IncompleteFn = unsafe extern "C" fn(Ref, Ref, i32) -> i32;
type RequestAnalysisFn = unsafe extern "C" fn(Ref, Ref, usize, *const i32);

/// Text for the plug-in: NUL bytes become spaces.
fn text(s: &str) -> CString {
    CString::new(s.replace('\0', " ")).unwrap_or_default()
}

fn opt_text(s: Option<&str>) -> Option<CString> {
    s.map(text)
}

fn ptr(s: Option<&CString>) -> *const c_char {
    s.map_or(std::ptr::null(), |s| s.as_ptr())
}

fn raw_color(c: Option<AraColor>) -> Option<RawColor> {
    c.map(|c| RawColor {
        r: c.r,
        g: c.g,
        b: c.b,
    })
}

fn color_ptr(c: Option<&RawColor>) -> *const RawColor {
    c.map_or(std::ptr::null(), std::ptr::from_ref)
}

fn bad(what: &'static str) -> AraDocumentError {
    AraDocumentError::BadValue(what)
}

fn check_source(info: &AraAudioSourceInfo) -> Result<(), AraDocumentError> {
    if info.persistent_id.is_empty() {
        return Err(bad("audio source persistent id is empty"));
    }
    if info.sample_count < 0 {
        return Err(bad("audio source sample count is negative"));
    }
    if !(info.sample_rate.is_finite() && info.sample_rate > 0.0) {
        return Err(bad("audio source sample rate is not positive"));
    }
    if info.channel_count == 0 {
        return Err(bad("audio source has no channels"));
    }
    Ok(())
}

fn check_region(region: &AraPlaybackRegion) -> Result<(), AraDocumentError> {
    let times = [
        region.start_in_modification,
        region.duration_in_modification,
        region.start_in_playback,
        region.duration_in_playback,
    ];
    if times.iter().any(|t| !t.is_finite()) {
        return Err(bad("playback region time is not finite"));
    }
    if region.duration_in_modification < 0.0 || region.duration_in_playback < 0.0 {
        return Err(bad("playback region duration is negative"));
    }
    Ok(())
}

impl ModelGraph {
    fn get(&self, id: AraObjectId, kind: AraObjectKind) -> Result<&Object, AraDocumentError> {
        self.objects
            .get(&id.0)
            .filter(|o| o.kind == kind)
            .ok_or(AraDocumentError::UnknownObject(id))
    }

    fn referred(&self, id: AraObjectId) -> bool {
        self.objects.values().any(|o| o.links.contains(&id))
    }

    fn persistent_id_taken(&self, kind: AraObjectKind, pid: &str, except: Option<usize>) -> bool {
        self.objects.iter().any(|(k, o)| {
            o.kind == kind && Some(*k) != except && o.persistent_id.as_deref() == Some(pid)
        })
    }

    /// Destroy order for teardown: children before parents.
    fn teardown_order(&self) -> Vec<(usize, AraObjectKind)> {
        use AraObjectKind as K;
        let mut out = Vec::new();
        for kind in [
            K::PlaybackRegion,
            K::AudioModification,
            K::AudioSource,
            K::RegionSequence,
            K::MusicalContext,
        ] {
            out.extend(
                self.objects
                    .iter()
                    .rev()
                    .filter(|(_, o)| o.kind == kind)
                    .map(|(k, _)| (*k, kind)),
            );
        }
        out
    }
}

impl AraDocument {
    /// The plug-in's model function at `index`.
    pub(super) fn model_fn(
        &self,
        index: usize,
        name: &'static str,
    ) -> Result<*const c_void, AraDocumentError> {
        let p = self.interface()?.model_graph[index];
        if p.is_null() {
            return Err(AraDocumentError::MissingEntry(name));
        }
        Ok(p)
    }

    fn require_editing(&self) -> Result<(), AraDocumentError> {
        if self.model.editing {
            Ok(())
        } else {
            Err(AraDocumentError::NotEditing)
        }
    }

    fn insert(
        &mut self,
        kind: AraObjectKind,
        links: Vec<AraObjectId>,
        persistent_id: Option<String>,
    ) -> AraObjectId {
        self.model.next += 1;
        let id = self.model.next;
        self.model.objects.insert(
            id,
            Object {
                kind,
                plugin: std::ptr::null_mut(),
                links,
                persistent_id,
                samples_access: false,
                deactivated: false,
            },
        );
        AraObjectId(id)
    }

    /// Runs a plug-in create call for the object `id` already reserved; drops it on failure.
    fn finish_create(
        &mut self,
        id: AraObjectId,
        what: &'static str,
        created: Result<Ref, AraDocumentError>,
    ) -> Result<AraObjectId, AraDocumentError> {
        match created {
            Ok(r) if !r.is_null() => {
                if let Some(o) = self.model.objects.get_mut(&id.0) {
                    o.plugin = r;
                }
                Ok(id)
            }
            Ok(_) => {
                self.model.objects.remove(&id.0);
                Err(AraDocumentError::Failed(what))
            }
            Err(e) => {
                self.model.objects.remove(&id.0);
                Err(e)
            }
        }
    }

    /// Fails when the live object `id` is deactivated for the undo history (its properties,
    /// content and new children are off limits until it is reactivated).
    fn require_active(&self, id: AraObjectId) -> Result<(), AraDocumentError> {
        match self.model.objects.get(&id.0) {
            Some(o) if o.deactivated => Err(bad("the object is deactivated for the undo history")),
            Some(_) => Ok(()),
            None => Err(AraDocumentError::UnknownObject(id)),
        }
    }

    /// Whether a live audio source or modification is deactivated for the undo history.
    pub fn is_deactivated(&self, id: AraObjectId) -> Option<bool> {
        self.model.objects.get(&id.0).map(|o| o.deactivated)
    }

    /// The plug-in's ref of a live object of `kind`.
    pub(super) fn live_ref(
        &self,
        id: AraObjectId,
        kind: AraObjectKind,
    ) -> Result<Ref, AraDocumentError> {
        Ok(self.model.get(id, kind)?.plugin)
    }

    /// The plug-in's ref of a live object (for binding playback regions to a plug-in instance).
    pub fn plugin_ref(&self, id: AraObjectId) -> Option<usize> {
        self.model.objects.get(&id.0).map(|o| o.plugin as usize)
    }

    /// The kind of a live object.
    pub fn object_kind(&self, id: AraObjectId) -> Option<AraObjectKind> {
        self.model.objects.get(&id.0).map(|o| o.kind)
    }

    /// How many model objects are live.
    pub fn object_count(&self) -> usize {
        self.model.objects.len()
    }

    /// Whether an editing cycle is open.
    pub fn is_editing(&self) -> bool {
        self.model.editing
    }

    // Musical contexts --------------------------------------------------------------------------

    /// Creates a musical context (inside an editing cycle).
    pub fn create_musical_context(
        &mut self,
        context: &AraMusicalContext,
    ) -> Result<AraObjectId, AraDocumentError> {
        self.require_editing()?;
        let f = self.model_fn(at::CREATE_MUSICAL_CONTEXT, "createMusicalContext")?;
        let id = self.insert(AraObjectKind::MusicalContext, Vec::new(), None);
        let (name, color) = (text(&context.name), raw_color(context.color));
        let props = MusicalContextProperties {
            struct_size: size_of::<MusicalContextProperties>(),
            name: name.as_ptr(),
            order_index: context.order_index,
            color: color_ptr(color.as_ref()),
        };
        let c = self.controller;
        let host = id.0 as Ref;
        // SAFETY: a non-null slot of the checked interface holds the SDK's createMusicalContext;
        // the properties and the texts they point at outlive the call.
        let created = self.call(|| unsafe {
            std::mem::transmute::<*const c_void, CreateFn>(f)(c, host, (&raw const props).cast())
        });
        self.finish_create(id, "createMusicalContext", created)
    }

    /// Updates a musical context's properties (inside an editing cycle).
    pub fn update_musical_context(
        &mut self,
        id: AraObjectId,
        context: &AraMusicalContext,
    ) -> Result<(), AraDocumentError> {
        self.require_editing()?;
        let target = self.model.get(id, AraObjectKind::MusicalContext)?.plugin;
        let f = self.model_fn(at::UPDATE_MUSICAL_CONTEXT, "updateMusicalContextProperties")?;
        let (name, color) = (text(&context.name), raw_color(context.color));
        let props = MusicalContextProperties {
            struct_size: size_of::<MusicalContextProperties>(),
            name: name.as_ptr(),
            order_index: context.order_index,
            color: color_ptr(color.as_ref()),
        };
        self.update(f, target, (&raw const props).cast())
    }

    /// Sets the tempo map and bar signatures the host offers for a musical context (through the
    /// content access interface, kinds [`super::AraContentType::TempoEntries`] and
    /// [`super::AraContentType::BarSignatures`]) and tells the plug-in that this content changed
    /// (`updateMusicalContextContent`, whole range, only the timing scope changed). Inside an
    /// editing cycle. Empty lists take the content away. On a failure the previous timeline
    /// stays.
    ///
    /// # Errors
    /// [`AraDocumentError::BadValue`] for a timeline [`validate_timeline`] refuses, the usual
    /// model errors, and the plug-in's.
    pub fn set_musical_context_timeline(
        &mut self,
        id: AraObjectId,
        tempo: &[AraTempoEntry],
        bars: &[AraBarSignature],
    ) -> Result<(), AraDocumentError> {
        self.require_editing()?;
        validate_timeline(tempo, bars).map_err(|e| AraDocumentError::BadValue(e.what()))?;
        let target = self.model.get(id, AraObjectKind::MusicalContext)?.plugin;
        let f = self.model_fn(
            at::UPDATE_MUSICAL_CONTEXT_CONTENT,
            "updateMusicalContextContent",
        )?;
        let new = Timeline {
            tempo: tempo.to_vec(),
            bars: bars.to_vec(),
        };
        let old = {
            let mut timelines = lock(&self.host.timelines);
            if new.tempo.is_empty() && new.bars.is_empty() {
                timelines.remove(&id.0)
            } else {
                timelines.insert(id.0, new)
            }
        };
        let flags = AraContentUpdateFlags::SIGNAL_UNCHANGED
            | AraContentUpdateFlags::NOTES_UNCHANGED
            | AraContentUpdateFlags::TUNING_UNCHANGED
            | AraContentUpdateFlags::HARMONIC_UNCHANGED;
        let c = self.controller;
        // SAFETY: a non-null slot of the checked interface holds the SDK's
        // updateMusicalContextContent; `target` is the plug-in's live musical context; a null
        // range means the whole content.
        let done = self.call(|| unsafe {
            std::mem::transmute::<*const c_void, ContentUpdateFn>(f)(
                c,
                target,
                std::ptr::null(),
                flags,
            )
        });
        if done.is_err() {
            let mut timelines = lock(&self.host.timelines);
            match old {
                Some(t) => timelines.insert(id.0, t),
                None => timelines.remove(&id.0),
            };
        }
        done
    }

    // Region sequences --------------------------------------------------------------------------

    fn region_sequence_props(
        &self,
        seq: &AraRegionSequence,
    ) -> Result<(CString, Option<RawColor>, Ref), AraDocumentError> {
        let ctx = self
            .model
            .get(seq.musical_context, AraObjectKind::MusicalContext)?
            .plugin;
        Ok((text(&seq.name), raw_color(seq.color), ctx))
    }

    /// Creates a region sequence in a live musical context (inside an editing cycle).
    pub fn create_region_sequence(
        &mut self,
        seq: &AraRegionSequence,
    ) -> Result<AraObjectId, AraDocumentError> {
        self.require_editing()?;
        let (name, color, ctx) = self.region_sequence_props(seq)?;
        let f = self.model_fn(at::CREATE_REGION_SEQUENCE, "createRegionSequence")?;
        let id = self.insert(
            AraObjectKind::RegionSequence,
            vec![seq.musical_context],
            None,
        );
        let props = RegionSequenceProperties {
            struct_size: size_of::<RegionSequenceProperties>(),
            name: name.as_ptr(),
            order_index: seq.order_index,
            musical_context: ctx,
            color: color_ptr(color.as_ref()),
        };
        let c = self.controller;
        let host = id.0 as Ref;
        // SAFETY: as in `create_musical_context`.
        let created = self.call(|| unsafe {
            std::mem::transmute::<*const c_void, CreateFn>(f)(c, host, (&raw const props).cast())
        });
        self.finish_create(id, "createRegionSequence", created)
    }

    /// Updates a region sequence (it may move to another musical context).
    pub fn update_region_sequence(
        &mut self,
        id: AraObjectId,
        seq: &AraRegionSequence,
    ) -> Result<(), AraDocumentError> {
        self.require_editing()?;
        let target = self.model.get(id, AraObjectKind::RegionSequence)?.plugin;
        let (name, color, ctx) = self.region_sequence_props(seq)?;
        let f = self.model_fn(at::UPDATE_REGION_SEQUENCE, "updateRegionSequenceProperties")?;
        let props = RegionSequenceProperties {
            struct_size: size_of::<RegionSequenceProperties>(),
            name: name.as_ptr(),
            order_index: seq.order_index,
            musical_context: ctx,
            color: color_ptr(color.as_ref()),
        };
        self.update(f, target, (&raw const props).cast())?;
        if let Some(o) = self.model.objects.get_mut(&id.0) {
            o.links = vec![seq.musical_context];
        }
        Ok(())
    }

    // Audio sources -----------------------------------------------------------------------------

    fn audio_source_props(
        info: &AraAudioSourceInfo,
        name: Option<&CString>,
        pid: &CString,
    ) -> AudioSourceProperties {
        AudioSourceProperties {
            struct_size: size_of::<AudioSourceProperties>(),
            name: ptr(name),
            persistent_id: pid.as_ptr(),
            sample_count: info.sample_count,
            sample_rate: info.sample_rate,
            channel_count: i32::from(info.channel_count),
            merits_64_bit_samples: i32::from(info.merits_64_bit_samples),
            channel_arrangement_data_type: 0,
            channel_arrangement: std::ptr::null(),
        }
    }

    /// Creates an audio source whose samples the plug-in reads from `source` (inside an editing
    /// cycle). Sample access starts disabled; see [`Self::enable_audio_source_samples_access`].
    pub fn create_audio_source(
        &mut self,
        info: &AraAudioSourceInfo,
        source: Arc<dyn AraAudioSource>,
    ) -> Result<AraObjectId, AraDocumentError> {
        self.require_editing()?;
        check_source(info)?;
        if source.channels() != usize::from(info.channel_count) {
            return Err(bad("audio source channel count differs from its reader"));
        }
        if self
            .model
            .persistent_id_taken(AraObjectKind::AudioSource, &info.persistent_id, None)
        {
            return Err(bad("audio source persistent id is already used"));
        }
        let f = self.model_fn(at::CREATE_AUDIO_SOURCE, "createAudioSource")?;
        let id = self.insert(
            AraObjectKind::AudioSource,
            Vec::new(),
            Some(info.persistent_id.clone()),
        );
        lock(&self.host.sources).insert(id.0, source);
        let (name, pid) = (opt_text(info.name.as_deref()), text(&info.persistent_id));
        let props = Self::audio_source_props(info, name.as_ref(), &pid);
        let c = self.controller;
        let host = id.0 as Ref;
        // SAFETY: as in `create_musical_context`.
        let created = self.call(|| unsafe {
            std::mem::transmute::<*const c_void, CreateFn>(f)(c, host, (&raw const props).cast())
        });
        let r = self.finish_create(id, "createAudioSource", created);
        if r.is_err() {
            lock(&self.host.sources).remove(&(id.0));
        }
        r
    }

    /// Updates an audio source's properties. The SDK allows a new sample count, rate or channel
    /// count only while sample access is off.
    pub fn update_audio_source(
        &mut self,
        id: AraObjectId,
        info: &AraAudioSourceInfo,
    ) -> Result<(), AraDocumentError> {
        self.require_editing()?;
        check_source(info)?;
        let o = self.model.get(id, AraObjectKind::AudioSource)?;
        let (target, access) = (o.plugin, o.samples_access);
        self.require_active(id)?;
        if self.model.persistent_id_taken(
            AraObjectKind::AudioSource,
            &info.persistent_id,
            Some(id.0),
        ) {
            return Err(bad("audio source persistent id is already used"));
        }
        // The reader stays the one the source was made with, and it fills one buffer per channel
        // of its own: a count that differs from it would make the plug-in pass too few.
        let reader_channels = lock(&self.host.sources).get(&(id.0)).map(|s| s.channels());
        if reader_channels != Some(usize::from(info.channel_count)) {
            return Err(bad(if access {
                "audio format change while sample access is on"
            } else {
                "audio source channel count differs from its reader"
            }));
        }
        let f = self.model_fn(at::UPDATE_AUDIO_SOURCE, "updateAudioSourceProperties")?;
        let (name, pid) = (opt_text(info.name.as_deref()), text(&info.persistent_id));
        let props = Self::audio_source_props(info, name.as_ref(), &pid);
        self.update(f, target, (&raw const props).cast())?;
        if let Some(o) = self.model.objects.get_mut(&id.0) {
            o.persistent_id = Some(info.persistent_id.clone());
        }
        Ok(())
    }

    /// Lets the plug-in read the source's samples (or stops it). Allowed outside editing.
    pub fn enable_audio_source_samples_access(
        &mut self,
        id: AraObjectId,
        enable: bool,
    ) -> Result<(), AraDocumentError> {
        let target = self.model.get(id, AraObjectKind::AudioSource)?.plugin;
        let f = self.model_fn(at::ENABLE_SAMPLES_ACCESS, "enableAudioSourceSamplesAccess")?;
        let c = self.controller;
        // SAFETY: a non-null slot of the checked interface; `target` is a live plug-in object.
        self.call(|| unsafe {
            std::mem::transmute::<*const c_void, EnableFn>(f)(c, target, i32::from(enable));
        })?;
        if let Some(o) = self.model.objects.get_mut(&id.0) {
            o.samples_access = enable;
        }
        Ok(())
    }

    // Audio modifications -----------------------------------------------------------------------

    /// Creates an audio modification of a live audio source (inside an editing cycle).
    pub fn create_audio_modification(
        &mut self,
        source: AraObjectId,
        modification: &AraAudioModification,
    ) -> Result<AraObjectId, AraDocumentError> {
        self.require_editing()?;
        if modification.persistent_id.is_empty() {
            return Err(bad("audio modification persistent id is empty"));
        }
        let parent = self.model.get(source, AraObjectKind::AudioSource)?.plugin;
        self.require_active(source)?;
        if self.model.persistent_id_taken(
            AraObjectKind::AudioModification,
            &modification.persistent_id,
            None,
        ) {
            return Err(bad("audio modification persistent id is already used"));
        }
        let f = self.model_fn(at::CREATE_AUDIO_MODIFICATION, "createAudioModification")?;
        let id = self.insert(
            AraObjectKind::AudioModification,
            vec![source],
            Some(modification.persistent_id.clone()),
        );
        let (name, pid) = (
            opt_text(modification.name.as_deref()),
            text(&modification.persistent_id),
        );
        let props = AudioModificationProperties {
            struct_size: size_of::<AudioModificationProperties>(),
            name: ptr(name.as_ref()),
            persistent_id: pid.as_ptr(),
        };
        let c = self.controller;
        let host = id.0 as Ref;
        // SAFETY: as in `create_musical_context`; `parent` is a live plug-in audio source.
        let created = self.call(|| unsafe {
            std::mem::transmute::<*const c_void, CreateChildFn>(f)(
                c,
                parent,
                host,
                (&raw const props).cast(),
            )
        });
        self.finish_create(id, "createAudioModification", created)
    }

    /// Updates an audio modification's name or persistent id (inside an editing cycle).
    pub fn update_audio_modification(
        &mut self,
        id: AraObjectId,
        modification: &AraAudioModification,
    ) -> Result<(), AraDocumentError> {
        self.require_editing()?;
        if modification.persistent_id.is_empty() {
            return Err(bad("audio modification persistent id is empty"));
        }
        let target = self.model.get(id, AraObjectKind::AudioModification)?.plugin;
        self.require_active(id)?;
        if self.model.persistent_id_taken(
            AraObjectKind::AudioModification,
            &modification.persistent_id,
            Some(id.0),
        ) {
            return Err(bad("audio modification persistent id is already used"));
        }
        let f = self.model_fn(
            at::UPDATE_AUDIO_MODIFICATION,
            "updateAudioModificationProperties",
        )?;
        let (name, pid) = (
            opt_text(modification.name.as_deref()),
            text(&modification.persistent_id),
        );
        let props = AudioModificationProperties {
            struct_size: size_of::<AudioModificationProperties>(),
            name: ptr(name.as_ref()),
            persistent_id: pid.as_ptr(),
        };
        self.update(f, target, (&raw const props).cast())?;
        if let Some(o) = self.model.objects.get_mut(&id.0) {
            o.persistent_id = Some(modification.persistent_id.clone());
        }
        Ok(())
    }

    /// Creates a new audio modification of the same audio source that starts as a copy of the
    /// plug-in's edits in `from` (`cloneAudioModification`, inside an editing cycle): an
    /// independent variation, not an alias.
    pub fn clone_audio_modification(
        &mut self,
        from: AraObjectId,
        modification: &AraAudioModification,
    ) -> Result<AraObjectId, AraDocumentError> {
        self.require_editing()?;
        if modification.persistent_id.is_empty() {
            return Err(bad("audio modification persistent id is empty"));
        }
        let o = self.model.get(from, AraObjectKind::AudioModification)?;
        let (original, source) = (o.plugin, o.links.first().copied());
        let source = source.ok_or(AraDocumentError::UnknownObject(from))?;
        self.require_active(from)?;
        if self.model.persistent_id_taken(
            AraObjectKind::AudioModification,
            &modification.persistent_id,
            None,
        ) {
            return Err(bad("audio modification persistent id is already used"));
        }
        let f = self.model_fn(at::CLONE_AUDIO_MODIFICATION, "cloneAudioModification")?;
        let id = self.insert(
            AraObjectKind::AudioModification,
            vec![source],
            Some(modification.persistent_id.clone()),
        );
        let (name, pid) = (
            opt_text(modification.name.as_deref()),
            text(&modification.persistent_id),
        );
        let props = AudioModificationProperties {
            struct_size: size_of::<AudioModificationProperties>(),
            name: ptr(name.as_ref()),
            persistent_id: pid.as_ptr(),
        };
        let c = self.controller;
        let host = id.0 as Ref;
        // SAFETY: a non-null slot of the checked interface with the SDK signature of
        // `cloneAudioModification` (same shape as `createAudioModification`); `original` is a
        // live plug-in modification; `props` and its strings outlive the call.
        let created = self.call(|| unsafe {
            std::mem::transmute::<*const c_void, CreateChildFn>(f)(
                c,
                original,
                host,
                (&raw const props).cast(),
            )
        });
        self.finish_create(id, "cloneAudioModification", created)
    }

    /// Deactivates an audio source or modification for the undo history, or reactivates it
    /// (`deactivate…ForUndoHistory`, inside an editing cycle). The SDK order is checked first:
    /// a modification is deactivated only without playback regions, and a source only after all
    /// its modifications; reactivation goes the other way (source first). A deactivated object
    /// refuses property updates, content reads and new children.
    pub fn deactivate_for_undo(
        &mut self,
        id: AraObjectId,
        deactivate: bool,
    ) -> Result<(), AraDocumentError> {
        self.require_editing()?;
        let o = self
            .model
            .objects
            .get(&id.0)
            .ok_or(AraDocumentError::UnknownObject(id))?;
        let (kind, target, parent) = (o.kind, o.plugin, o.links.first().copied());
        let (index, name) = match kind {
            AraObjectKind::AudioSource => {
                if deactivate {
                    let active_child = self.model.objects.iter().any(|(_, m)| {
                        m.kind == AraObjectKind::AudioModification
                            && m.links.first() == Some(&id)
                            && !m.deactivated
                    });
                    if active_child {
                        return Err(bad(
                            "deactivate the audio source's modifications before the source",
                        ));
                    }
                }
                (
                    at::DEACTIVATE_AUDIO_SOURCE,
                    "deactivateAudioSourceForUndoHistory",
                )
            }
            AraObjectKind::AudioModification => {
                if deactivate && self.model.referred(id) {
                    return Err(AraDocumentError::InUse(id));
                }
                if !deactivate && let Some(source) = parent {
                    self.require_active(source)?;
                }
                (
                    at::DEACTIVATE_AUDIO_MODIFICATION,
                    "deactivateAudioModificationForUndoHistory",
                )
            }
            _ => {
                return Err(bad(
                    "only audio sources and modifications can be deactivated",
                ));
            }
        };
        let f = self.model_fn(index, name)?;
        let c = self.controller;
        // SAFETY: a non-null slot of the checked interface with the SDK signature
        // `(controller, object, ARABool)`; `target` is a live plug-in object of that kind.
        self.call(|| unsafe {
            std::mem::transmute::<*const c_void, EnableFn>(f)(c, target, i32::from(deactivate));
        })?;
        if let Some(o) = self.model.objects.get_mut(&id.0) {
            o.deactivated = deactivate;
        }
        Ok(())
    }

    // Analysis ----------------------------------------------------------------------------------

    /// Asks the plug-in to analyse `types` of an audio source now
    /// (`requestAudioSourceContentAnalysis`; the plug-in may otherwise postpone analysis). The
    /// types must be a non-empty subset of the factory's analyzeable content types. Allowed
    /// inside and outside an editing cycle; completion comes as a content change.
    pub fn request_audio_source_analysis(
        &mut self,
        source: AraObjectId,
        types: &[super::AraContentType],
    ) -> Result<(), AraDocumentError> {
        if types.is_empty() {
            return Err(bad("an analysis request lists no content type"));
        }
        let raw: Vec<i32> = types.iter().map(|t| t.raw()).collect();
        if raw.iter().any(|r| {
            !self
                .info
                .analyzeable_content
                .contains(&crate::ara::ContentType::from_raw(*r))
        }) {
            return Err(bad(
                "an analysis request lists a content type the plug-in does not analyse",
            ));
        }
        let target = self.model.get(source, AraObjectKind::AudioSource)?.plugin;
        self.require_active(source)?;
        let f = self.model_fn(
            at::REQUEST_SOURCE_ANALYSIS,
            "requestAudioSourceContentAnalysis",
        )?;
        let c = self.controller;
        // SAFETY: a non-null slot of the checked interface with the SDK signature; `target` is
        // a live plug-in audio source; `raw` outlives the call (the plug-in must not keep it).
        self.call(|| unsafe {
            std::mem::transmute::<*const c_void, RequestAnalysisFn>(f)(
                c,
                target,
                raw.len(),
                raw.as_ptr(),
            );
        })
    }

    /// Whether an analysis of `content_type` for an audio source is still outstanding
    /// (`isAudioSourceContentAnalysisIncomplete`).
    pub fn audio_source_analysis_incomplete(
        &mut self,
        source: AraObjectId,
        content_type: super::AraContentType,
    ) -> Result<bool, AraDocumentError> {
        let target = self.model.get(source, AraObjectKind::AudioSource)?.plugin;
        self.require_active(source)?;
        let f = self.model_fn(
            at::SOURCE_ANALYSIS_INCOMPLETE,
            "isAudioSourceContentAnalysisIncomplete",
        )?;
        let c = self.controller;
        // SAFETY: a non-null slot of the checked interface with the SDK signature; `target` is
        // a live plug-in audio source.
        let yes = self.call(|| unsafe {
            std::mem::transmute::<*const c_void, IncompleteFn>(f)(c, target, content_type.raw())
        })?;
        Ok(yes != 0)
    }

    // Playback regions --------------------------------------------------------------------------

    /// The region's properties record parts: name, colour, sequence ref and its context ref.
    fn region_parts(
        &self,
        region: &AraPlaybackRegion,
    ) -> Result<(Option<CString>, Option<RawColor>, Ref, Ref), AraDocumentError> {
        check_region(region)?;
        let seq = self
            .model
            .get(region.region_sequence, AraObjectKind::RegionSequence)?;
        let ctx = seq
            .links
            .first()
            .and_then(|c| self.model.objects.get(&c.0))
            .map_or(std::ptr::null_mut(), |o| o.plugin);
        Ok((
            opt_text(region.name.as_deref()),
            raw_color(region.color),
            seq.plugin,
            ctx,
        ))
    }

    fn region_props(
        region: &AraPlaybackRegion,
        name: Option<&CString>,
        color: Option<&RawColor>,
        seq: Ref,
        ctx: Ref,
    ) -> PlaybackRegionProperties {
        PlaybackRegionProperties {
            struct_size: size_of::<PlaybackRegionProperties>(),
            transformation_flags: region.transformation_flags,
            start_in_modification: region.start_in_modification,
            duration_in_modification: region.duration_in_modification,
            start_in_playback: region.start_in_playback,
            duration_in_playback: region.duration_in_playback,
            // Deprecated since 2.0 draft, still filled for older plug-ins: the sequence's context.
            musical_context: ctx,
            region_sequence: seq,
            name: ptr(name),
            color: color_ptr(color),
        }
    }

    /// Creates a playback region of a live audio modification in a live region sequence (inside
    /// an editing cycle).
    pub fn create_playback_region(
        &mut self,
        modification: AraObjectId,
        region: &AraPlaybackRegion,
    ) -> Result<AraObjectId, AraDocumentError> {
        self.require_editing()?;
        let parent = self
            .model
            .get(modification, AraObjectKind::AudioModification)?
            .plugin;
        self.require_active(modification)?;
        let (name, color, seq, ctx) = self.region_parts(region)?;
        let f = self.model_fn(at::CREATE_PLAYBACK_REGION, "createPlaybackRegion")?;
        let id = self.insert(
            AraObjectKind::PlaybackRegion,
            vec![modification, region.region_sequence],
            None,
        );
        let props = Self::region_props(region, name.as_ref(), color.as_ref(), seq, ctx);
        let c = self.controller;
        let host = id.0 as Ref;
        // SAFETY: as in `create_audio_modification`.
        let created = self.call(|| unsafe {
            std::mem::transmute::<*const c_void, CreateChildFn>(f)(
                c,
                parent,
                host,
                (&raw const props).cast(),
            )
        });
        self.finish_create(id, "createPlaybackRegion", created)
    }

    /// Updates a playback region (times, flags, name, colour, or its region sequence).
    pub fn update_playback_region(
        &mut self,
        id: AraObjectId,
        region: &AraPlaybackRegion,
    ) -> Result<(), AraDocumentError> {
        self.require_editing()?;
        let o = self.model.get(id, AraObjectKind::PlaybackRegion)?;
        let (target, modification) = (o.plugin, o.links[0]);
        let (name, color, seq, ctx) = self.region_parts(region)?;
        let f = self.model_fn(at::UPDATE_PLAYBACK_REGION, "updatePlaybackRegionProperties")?;
        let props = Self::region_props(region, name.as_ref(), color.as_ref(), seq, ctx);
        self.update(f, target, (&raw const props).cast())?;
        if let Some(o) = self.model.objects.get_mut(&id.0) {
            o.links = vec![modification, region.region_sequence];
        }
        Ok(())
    }

    // Shared --------------------------------------------------------------------------------------

    fn update(
        &mut self,
        f: *const c_void,
        target: Ref,
        props: *const c_void,
    ) -> Result<(), AraDocumentError> {
        let c = self.controller;
        // SAFETY: `f` is a non-null update slot of the checked interface; `target` is a live
        // plug-in object of the matching kind; the record outlives the call.
        self.call(|| unsafe { std::mem::transmute::<*const c_void, UpdateFn>(f)(c, target, props) })
    }

    /// Destroys a model object that nothing refers to any more (inside an editing cycle).
    pub fn destroy_object(&mut self, id: AraObjectId) -> Result<(), AraDocumentError> {
        self.require_editing()?;
        let kind = self
            .model
            .objects
            .get(&id.0)
            .map(|o| o.kind)
            .ok_or(AraDocumentError::UnknownObject(id))?;
        if self.model.referred(id) || self.rendered(id) {
            return Err(AraDocumentError::InUse(id));
        }
        self.destroy_unchecked(id.0, kind)
    }

    fn destroy_unchecked(
        &mut self,
        id: usize,
        kind: AraObjectKind,
    ) -> Result<(), AraDocumentError> {
        use AraObjectKind as K;
        let (index, name) = match kind {
            K::MusicalContext => (at::DESTROY_MUSICAL_CONTEXT, "destroyMusicalContext"),
            K::RegionSequence => (at::DESTROY_REGION_SEQUENCE, "destroyRegionSequence"),
            K::AudioSource => (at::DESTROY_AUDIO_SOURCE, "destroyAudioSource"),
            K::AudioModification => (at::DESTROY_AUDIO_MODIFICATION, "destroyAudioModification"),
            K::PlaybackRegion => (at::DESTROY_PLAYBACK_REGION, "destroyPlaybackRegion"),
        };
        let Some(o) = self.model.objects.get(&id) else {
            return Ok(());
        };
        let (target, access) = (o.plugin, o.samples_access);
        if kind == K::AudioSource && access {
            // The SDK wants sample access off before the source goes.
            self.enable_audio_source_samples_access(AraObjectId(id), false)?;
        }
        let f = self.model_fn(index, name)?;
        let c = self.controller;
        // SAFETY: a non-null destroy slot of the checked interface; `target` is a live plug-in
        // object of the matching kind that nothing refers to, destroyed once.
        self.call(|| unsafe { std::mem::transmute::<*const c_void, DestroyFn>(f)(c, target) })?;
        self.model.objects.remove(&id);
        if kind == K::AudioSource {
            lock(&self.host.sources).remove(&id);
        }
        Ok(())
    }

    /// Destroys every model object, children first, in one editing cycle (the SDK requires an
    /// empty graph before the controller is destroyed). Errors stop the teardown.
    pub(super) fn destroy_all_objects(&mut self) -> Result<(), AraDocumentError> {
        if self.model.objects.is_empty() {
            return Ok(());
        }
        let opened = !self.model.editing;
        if opened {
            self.begin_editing()?;
        }
        for (id, kind) in self.model.teardown_order() {
            self.destroy_unchecked(id, kind)?;
        }
        if opened {
            self.end_editing()?;
        }
        Ok(())
    }
}
