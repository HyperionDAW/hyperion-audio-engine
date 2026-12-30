//! ARA plug-in instance binding: a plug-in instance bound to a document controller with roles (playback renderer, editor renderer, editor view), and the
//! renderer and view calls the host makes on it.
//!
//! The document keeps one reference on each bound plug-in object and checks every call before
//! the plug-in sees it: the role must be assigned, the region or sequence must be a live model
//! object of this document, an add must not repeat and a remove must match an add. A playback
//! region or region sequence still added to a renderer cannot be destroyed. When the document
//! goes it first takes every region and sequence back from the renderers and drops its
//! references; a plug-in object still alive then (its owner kept it past the document) leaves
//! the controller undestroyed, since the SDK destroys plug-in instances before their controller.
//! While an instance renders (between its activation and deactivation) its playback renderer
//! does not change: adds, removes and an unbind that would remove are refused.
//! VST3 binds through `IPlugInEntryPoint2`, CLAP through the plug-in extension
//! `org.ara-audio.ara.pluginextension/2`.
//! Source: public ARA SDK headers (`ARAInterface.h`, `ARAVST3.h`, `ARACLAP.h`, Apache-2.0).

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap_sys::plugin::clap_plugin;
use vst3::Steinberg::TUID;

use super::{AraDocument, AraDocumentError, AraObjectId, AraObjectKind, Ref, c_void};

/// Roles of a bound plug-in instance (`ARAPlugInInstanceRoleFlags`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AraRoles(pub i32);

impl AraRoles {
    /// `kARAPlaybackRendererRole`: renders the regions added to it.
    pub const PLAYBACK_RENDERER: Self = Self(1);
    /// `kARAEditorRendererRole`: previews (auditions) edits of the regions added to it.
    pub const EDITOR_RENDERER: Self = Self(2);
    /// `kARAEditorViewRole`: the instance's editor shows the document.
    pub const EDITOR_VIEW: Self = Self(4);
    /// Every role.
    pub const ALL: Self = Self(7);

    /// Whether every role of `other` is in `self`.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// A plug-in instance bound to an [`AraDocument`] (valid for that document only).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AraBindingId(pub usize);

/// Which renderer a region or sequence is added to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AraRenderer {
    /// The playback renderer role.
    Playback,
    /// The editor renderer role.
    Editor,
}

// ---------------------------------------------------------------------------------------------
// C layout (ARAInterface.h)
// ---------------------------------------------------------------------------------------------

type RegionFn = unsafe extern "C" fn(Ref, Ref);

/// `ARAPlugInExtensionInstance`.
#[repr(C)]
pub(crate) struct RawExtensionInstance {
    struct_size: usize,
    playback_renderer_ref: Ref,
    playback_renderer: *const PlaybackRendererInterface,
    editor_renderer_ref: Ref,
    editor_renderer: *const EditorRendererInterface,
    editor_view_ref: Ref,
    editor_view: *const EditorViewInterface,
}

/// `ARAPlaybackRendererInterface`.
#[repr(C)]
struct PlaybackRendererInterface {
    struct_size: usize,
    add_playback_region: Option<RegionFn>,
    remove_playback_region: Option<RegionFn>,
}

/// `ARAEditorRendererInterface`.
#[repr(C)]
struct EditorRendererInterface {
    struct_size: usize,
    add_playback_region: Option<RegionFn>,
    remove_playback_region: Option<RegionFn>,
    add_region_sequence: Option<RegionFn>,
    remove_region_sequence: Option<RegionFn>,
}

/// `ARAEditorViewInterface`.
#[repr(C)]
struct EditorViewInterface {
    struct_size: usize,
    notify_selection: Option<unsafe extern "C" fn(Ref, *const RawViewSelection)>,
    notify_hide_region_sequences: Option<unsafe extern "C" fn(Ref, usize, *const Ref)>,
}

/// `ARAContentTimeRange`.
#[repr(C)]
struct RawTimeRange {
    start: f64,
    duration: f64,
}

/// `ARAViewSelection`.
#[repr(C)]
struct RawViewSelection {
    struct_size: usize,
    playback_region_refs_count: usize,
    playback_region_refs: *const Ref,
    region_sequence_refs_count: usize,
    region_sequence_refs: *const Ref,
    time_range: *const RawTimeRange,
}

/// Smallest record sizes the host uses (every function it calls lies inside).
const INSTANCE_MIN: usize = size_of::<RawExtensionInstance>();
const PLAYBACK_MIN: usize = size_of::<PlaybackRendererInterface>();
const EDITOR_MIN: usize = size_of::<EditorRendererInterface>();
const VIEW_MIN: usize = size_of::<EditorViewInterface>();

/// One reference on a plug-in COM object (`FUnknown`), released once.
struct ComRef(*mut c_void);

impl ComRef {
    /// Releases the reference; returns the count left (0: the object is gone).
    fn release(&mut self) -> Result<u32, AraDocumentError> {
        let p = std::mem::replace(&mut self.0, core::ptr::null_mut());
        if p.is_null() {
            return Ok(0);
        }
        // SAFETY: `p` is a live COM object this ref counted once (see `bind_vst3`); slot 2 of
        // its vtable is `release`.
        super::shielded(|| unsafe {
            let vtbl = *p.cast::<*const unsafe extern "system" fn(*mut c_void) -> u32>();
            (*vtbl.add(2))(p)
        })
    }
}

/// What keeps a bound plug-in instance alive.
enum Keep {
    /// A counted reference on the VST3 plug-in object.
    Com(ComRef),
    /// The host's own owner of the instance (CLAP: the instance core).
    Owner(Arc<dyn Any>),
}

impl Keep {
    /// Lets go; returns whether the instance is gone.
    fn release(self) -> Result<bool, AraDocumentError> {
        match self {
            Self::Com(mut c) => Ok(c.release()? == 0),
            Self::Owner(owner) => Ok(Arc::strong_count(&owner) == 1),
        }
    }
}

/// `clap_ara_plugin_extension_t` (ARACLAP.h, ARA_API releases/2.3.0): `get_factory`, then
/// `bind_to_document_controller(plugin, documentControllerRef, knownRoles, assignedRoles)`; the
/// role flags are `ARA_32_BIT_ENUM` (`int32_t`), `CLAP_ABI` is the C convention.
#[repr(C)]
#[derive(Clone, Copy)]
struct ClapPluginExtension {
    get_factory:
        Option<unsafe extern "C" fn(*const clap_plugin) -> *const super::super::RawFactory>,
    bind_to_document_controller: Option<
        unsafe extern "C" fn(*const clap_plugin, Ref, i32, i32) -> *const RawExtensionInstance,
    >,
}

/// The CLAP plug-in extension id (ARACLAP.h).
const CLAP_PLUGIN_EXTENSION_ID: &std::ffi::CStr = c"org.ara-audio.ara.pluginextension/2";
/// The draft id ARACLAP.h keeps for compatibility (`CLAP_EXT_ARA_PLUGINEXTENSION_COMPAT`).
const CLAP_PLUGIN_EXTENSION_ID_COMPAT: &std::ffi::CStr =
    c"org.ara-audio.ara.pluginextension.draft/2";

/// A bound plug-in instance.
pub(super) struct Bound {
    id: usize,
    assigned: AraRoles,
    playback: Option<(Ref, *const PlaybackRendererInterface)>,
    editor: Option<(Ref, *const EditorRendererInterface)>,
    view: Option<(Ref, *const EditorViewInterface)>,
    /// Added to the playback renderer / the editor renderer (regions and sequences).
    pub(super) in_playback: Vec<AraObjectId>,
    pub(super) in_editor: Vec<AraObjectId>,
    object: Option<Keep>,
    /// Set while the instance renders (activated); `None` when the host cannot tell.
    rendering: Option<Arc<AtomicBool>>,
}

/// `IPlugInEntryPoint2` (ARAVST3.h): `FUnknown`, then `bindToDocumentControllerWithRoles`.
type BindWithRolesFn = unsafe extern "system" fn(*mut c_void, Ref, i32, i32) -> *const c_void;
/// `IPlugInEntryPoint`: `FUnknown`, `getFactory`, `bindToDocumentController`.
type GetFactoryFn = unsafe extern "system" fn(*mut c_void) -> *const c_void;
type QueryFn = unsafe extern "system" fn(*mut c_void, *const TUID, *mut *mut c_void) -> i32;

/// Asks COM object `object` for interface `iid` (a counted reference, or null).
///
/// # Safety
/// `object` must be a live COM object (`FUnknown` vtable first).
unsafe fn query(object: *mut c_void, iid: &TUID) -> Result<*mut c_void, AraDocumentError> {
    let mut out: *mut c_void = core::ptr::null_mut();
    // SAFETY: per the contract; slot 0 is `queryInterface`.
    let r = super::shielded(|| unsafe {
        let vtbl = *object.cast::<*const QueryFn>();
        (*vtbl)(object, iid, &raw mut out)
    })?;
    Ok(if r == 0 { out } else { core::ptr::null_mut() })
}

impl AraDocument {
    fn bound(&self, binding: AraBindingId) -> Result<&Bound, AraDocumentError> {
        self.bindings
            .iter()
            .find(|b| b.id == binding.0)
            .ok_or(AraDocumentError::BadValue("not a binding of this document"))
    }

    fn bound_mut(&mut self, binding: AraBindingId) -> Result<&mut Bound, AraDocumentError> {
        self.bindings
            .iter_mut()
            .find(|b| b.id == binding.0)
            .ok_or(AraDocumentError::BadValue("not a binding of this document"))
    }

    /// Whether a live binding still has `id` in one of its renderers.
    pub(super) fn rendered(&self, id: AraObjectId) -> bool {
        self.bindings
            .iter()
            .any(|b| b.in_playback.contains(&id) || b.in_editor.contains(&id))
    }

    /// The roles assigned to `binding` (None when it is not bound to this document).
    pub fn binding_roles(&self, binding: AraBindingId) -> Option<AraRoles> {
        self.bound(binding).ok().map(|b| b.assigned)
    }

    /// How many plug-in instances are bound.
    pub fn binding_count(&self) -> usize {
        self.bindings.len()
    }

    /// Binds the VST3 plug-in object `component` (its `IComponent`, created and initialized,
    /// not yet set up for processing) to this document with `assigned` roles, through its
    /// `IPlugInEntryPoint2`. The plug-in must come from the module of this document's factory:
    /// when it also offers `IPlugInEntryPoint`, its factory must be this one.
    ///
    /// # Safety
    /// `component` must be a live VST3 plug-in object for the duration of the call; the document
    /// keeps its own reference on it until [`Self::unbind`] or the document's drop.
    pub unsafe fn bind_vst3(
        &mut self,
        component: *mut c_void,
        assigned: AraRoles,
    ) -> Result<AraBindingId, AraDocumentError> {
        // SAFETY: per the contract.
        unsafe { self.bind_vst3_watched(component, assigned, None) }
    }

    /// [`Self::bind_vst3`] with the instance's activation flag: while it is set the playback
    /// renderer does not change.
    ///
    /// # Safety
    /// As [`Self::bind_vst3`].
    pub(crate) unsafe fn bind_vst3_watched(
        &mut self,
        component: *mut c_void,
        assigned: AraRoles,
        rendering: Option<Arc<AtomicBool>>,
    ) -> Result<AraBindingId, AraDocumentError> {
        if component.is_null() {
            return Err(AraDocumentError::BadValue("no plug-in object"));
        }
        Self::check_roles(assigned)?;
        self.interface()?;
        let iid = |[a, b, c, d]: [u32; 4]| -> TUID { vst3::uid(a, b, c, d) };
        // SAFETY: per the contract, `component` is a live COM object.
        let first = unsafe { query(component, &iid(super::super::VST3_ENTRY_POINT_IID)) }?;
        if !first.is_null() {
            let mut first_ref = ComRef(first);
            // SAFETY: a counted `IPlugInEntryPoint`; slot 3 is `getFactory`.
            let theirs = super::shielded(|| unsafe {
                let vtbl = *first.cast::<*const GetFactoryFn>();
                (*vtbl.add(3))(first)
            });
            first_ref.release()?;
            if theirs?.cast::<super::super::RawFactory>() != self.factory {
                return Err(AraDocumentError::BadValue(
                    "the plug-in belongs to another ARA factory",
                ));
            }
        }
        // SAFETY: as above.
        let entry = unsafe { query(component, &iid(super::super::VST3_ENTRY_POINT2_IID)) }?;
        if entry.is_null() {
            return Err(AraDocumentError::MissingEntry("IPlugInEntryPoint2"));
        }
        let mut entry_ref = ComRef(entry);
        let c = self.controller;
        // SAFETY: a counted `IPlugInEntryPoint2`; slot 3 is `bindToDocumentControllerWithRoles`.
        // The host knows every role.
        let raw = self.call(|| unsafe {
            let vtbl = *entry.cast::<*const BindWithRolesFn>();
            (*vtbl.add(3))(entry, c, AraRoles::ALL.0, assigned.0)
        });
        entry_ref.release()?;
        let raw = raw?;
        // SAFETY: what the plug-in returned for this call; checked before use.
        let bound = unsafe { read_instance(raw.cast(), assigned) }?;
        // The document's own reference: the plug-in object stays until it is unbound.
        // SAFETY: `component` is live; slot 1 of its vtable is `addRef`.
        super::shielded(|| unsafe {
            let vtbl = *component.cast::<*const unsafe extern "system" fn(*mut c_void) -> u32>();
            (*vtbl.add(1))(component)
        })?;
        Ok(self.push_binding(Bound {
            object: Some(Keep::Com(ComRef(component))),
            rendering,
            ..bound
        }))
    }

    pub(crate) fn check_roles(assigned: AraRoles) -> Result<(), AraDocumentError> {
        if assigned.0 & !AraRoles::ALL.0 != 0 {
            return Err(AraDocumentError::BadValue("unknown ARA role"));
        }
        Ok(())
    }

    fn push_binding(&mut self, bound: Bound) -> AraBindingId {
        self.next_binding += 1;
        let id = self.next_binding;
        self.bindings.push(Bound { id, ..bound });
        AraBindingId(id)
    }

    /// Binds the CLAP plug-in `plugin` (a `clap_plugin`, initialized, not yet activated) to this
    /// document with `assigned` roles through its ARA plug-in extension. The extension's factory
    /// must be this document's. The document holds `owner` (what keeps the instance alive) until
    /// [`Self::unbind`] or its drop; `rendering` is set while the instance is activated.
    ///
    /// # Safety
    /// `plugin` must be a live, initialized `clap_plugin` that `owner` keeps alive, used on its
    /// main thread.
    pub(crate) unsafe fn bind_clap(
        &mut self,
        plugin: *const clap_plugin,
        assigned: AraRoles,
        owner: Arc<dyn Any>,
        rendering: Option<Arc<AtomicBool>>,
    ) -> Result<AraBindingId, AraDocumentError> {
        if plugin.is_null() {
            return Err(AraDocumentError::BadValue("no plug-in object"));
        }
        Self::check_roles(assigned)?;
        self.interface()?;
        // SAFETY: per the contract `plugin` is a live `clap_plugin`.
        let get = unsafe { (*plugin).get_extension }
            .ok_or(AraDocumentError::MissingEntry("clap_plugin.get_extension"))?;
        // SAFETY: the plug-in's own function, called with itself and a NUL-terminated id.
        let mut ext =
            super::shielded(|| unsafe { get(plugin, CLAP_PLUGIN_EXTENSION_ID.as_ptr()) })?;
        if ext.is_null() {
            // ARACLAP.h: the draft id names the same struct ("100% compatible").
            // SAFETY: as above.
            ext = super::shielded(|| unsafe {
                get(plugin, CLAP_PLUGIN_EXTENSION_ID_COMPAT.as_ptr())
            })?;
        }
        if ext.is_null() {
            return Err(AraDocumentError::MissingEntry(
                "org.ara-audio.ara.pluginextension/2",
            ));
        }
        // SAFETY: a non-null extension the plug-in returned for this id lives as long as it.
        let ext = unsafe { ext.cast::<ClapPluginExtension>().read() };
        let (Some(get_factory), Some(bind)) = (ext.get_factory, ext.bind_to_document_controller)
        else {
            return Err(AraDocumentError::MissingEntry(
                "ARA plug-in extension function",
            ));
        };
        // SAFETY: as above.
        let theirs = super::shielded(|| unsafe { get_factory(plugin) })?;
        if theirs != self.factory {
            return Err(AraDocumentError::BadValue(
                "the plug-in belongs to another ARA factory",
            ));
        }
        let c = self.controller;
        // SAFETY: the extension's bind call on its own plug-in; the host knows every role.
        let raw = self.call(|| unsafe { bind(plugin, c, AraRoles::ALL.0, assigned.0) })?;
        // SAFETY: what the plug-in returned for this call; checked before use.
        let bound = unsafe { read_instance(raw, assigned) }?;
        Ok(self.push_binding(Bound {
            object: Some(Keep::Owner(owner)),
            rendering,
            ..bound
        }))
    }

    /// Adds `id` (a playback region, or for the editor renderer also a region sequence) to the
    /// renderer of `binding`.
    pub fn add_to_renderer(
        &mut self,
        binding: AraBindingId,
        renderer: AraRenderer,
        id: AraObjectId,
    ) -> Result<(), AraDocumentError> {
        self.renderer_call(binding, renderer, id, true, false)
    }

    /// Takes `id` back from the renderer of `binding`.
    pub fn remove_from_renderer(
        &mut self,
        binding: AraBindingId,
        renderer: AraRenderer,
        id: AraObjectId,
    ) -> Result<(), AraDocumentError> {
        self.renderer_call(binding, renderer, id, false, false)
    }

    /// Whether the instance of `binding` renders now (`false` when the host cannot tell).
    pub fn binding_renders(&self, binding: AraBindingId) -> bool {
        self.bound(binding).is_ok_and(Bound::renders)
    }

    /// `forced`: also while the instance renders (the document's drop).
    fn renderer_call(
        &mut self,
        binding: AraBindingId,
        renderer: AraRenderer,
        id: AraObjectId,
        add: bool,
        forced: bool,
    ) -> Result<(), AraDocumentError> {
        self.interface()?;
        let kind = self
            .object_kind(id)
            .ok_or(AraDocumentError::UnknownObject(id))?;
        let target = self
            .plugin_ref(id)
            .ok_or(AraDocumentError::UnknownObject(id))? as Ref;
        let b = self.bound(binding)?;
        let (r, f) = match (renderer, kind) {
            (AraRenderer::Playback, AraObjectKind::PlaybackRegion) => {
                let (r, i) = b.playback.ok_or(AraDocumentError::BadValue(
                    "playback renderer role not assigned",
                ))?;
                // SAFETY: checked in `read_instance`; the plug-in keeps it while bound.
                let i = unsafe { &*i };
                (
                    r,
                    if add {
                        i.add_playback_region
                    } else {
                        i.remove_playback_region
                    },
                )
            }
            (
                AraRenderer::Editor,
                AraObjectKind::PlaybackRegion | AraObjectKind::RegionSequence,
            ) => {
                let (r, i) = b.editor.ok_or(AraDocumentError::BadValue(
                    "editor renderer role not assigned",
                ))?;
                // SAFETY: as above.
                let i = unsafe { &*i };
                let region = kind == AraObjectKind::PlaybackRegion;
                (
                    r,
                    match (region, add) {
                        (true, true) => i.add_playback_region,
                        (true, false) => i.remove_playback_region,
                        (false, true) => i.add_region_sequence,
                        (false, false) => i.remove_region_sequence,
                    },
                )
            }
            _ => {
                return Err(AraDocumentError::BadValue(
                    "a renderer takes playback regions (and the editor renderer sequences)",
                ));
            }
        };
        if renderer == AraRenderer::Playback && !forced && b.renders() {
            return Err(AraDocumentError::BadValue(
                "the playback renderer does not change while it renders",
            ));
        }
        let list = match renderer {
            AraRenderer::Playback => &b.in_playback,
            AraRenderer::Editor => &b.in_editor,
        };
        match (add, list.contains(&id)) {
            (true, true) => {
                return Err(AraDocumentError::BadValue("already added to the renderer"));
            }
            (false, false) => return Err(AraDocumentError::BadValue("not added to the renderer")),
            _ => {}
        }
        let f = f.ok_or(AraDocumentError::MissingEntry("renderer function"))?;
        // SAFETY: a checked renderer slot of a bound instance; `target` is a live object of the
        // kind the slot takes.
        self.call(|| unsafe { f(r, target) })?;
        let b = self.bound_mut(binding)?;
        let list = match renderer {
            AraRenderer::Playback => &mut b.in_playback,
            AraRenderer::Editor => &mut b.in_editor,
        };
        if add {
            list.push(id);
        } else {
            list.retain(|x| *x != id);
        }
        Ok(())
    }

    /// Tells the editor view of `binding` what the host selected: playback regions, region
    /// sequences and an optional time range (start, duration in seconds).
    pub fn notify_selection(
        &mut self,
        binding: AraBindingId,
        regions: &[AraObjectId],
        sequences: &[AraObjectId],
        time_range: Option<(f64, f64)>,
    ) -> Result<(), AraDocumentError> {
        self.interface()?;
        let regions = self.refs_of(regions, AraObjectKind::PlaybackRegion)?;
        let sequences = self.refs_of(sequences, AraObjectKind::RegionSequence)?;
        if let Some((start, duration)) = time_range
            && (!start.is_finite() || !duration.is_finite() || duration < 0.0)
        {
            return Err(AraDocumentError::BadValue("bad selection time range"));
        }
        let (r, i) = self.view_of(binding)?;
        let f = i
            .notify_selection
            .ok_or(AraDocumentError::MissingEntry("notifySelection"))?;
        let range = time_range.map(|(start, duration)| RawTimeRange { start, duration });
        let selection = RawViewSelection {
            struct_size: size_of::<RawViewSelection>(),
            playback_region_refs_count: regions.len(),
            playback_region_refs: regions.as_ptr(),
            region_sequence_refs_count: sequences.len(),
            region_sequence_refs: sequences.as_ptr(),
            time_range: range
                .as_ref()
                .map_or(core::ptr::null(), core::ptr::from_ref),
        };
        // SAFETY: a checked view slot; the selection and its arrays outlive the call.
        self.call(|| unsafe { f(r, &raw const selection) })
    }

    /// Tells the editor view of `binding` which region sequences the host hides.
    pub fn notify_hidden_sequences(
        &mut self,
        binding: AraBindingId,
        sequences: &[AraObjectId],
    ) -> Result<(), AraDocumentError> {
        self.interface()?;
        let sequences = self.refs_of(sequences, AraObjectKind::RegionSequence)?;
        let (r, i) = self.view_of(binding)?;
        let f = i
            .notify_hide_region_sequences
            .ok_or(AraDocumentError::MissingEntry("notifyHideRegionSequences"))?;
        // SAFETY: a checked view slot; the array outlives the call.
        self.call(|| unsafe { f(r, sequences.len(), sequences.as_ptr()) })
    }

    fn view_of(
        &self,
        binding: AraBindingId,
    ) -> Result<(Ref, &EditorViewInterface), AraDocumentError> {
        let (r, i) = self
            .bound(binding)?
            .view
            .ok_or(AraDocumentError::BadValue("editor view role not assigned"))?;
        // SAFETY: checked in `read_instance`; the plug-in keeps it while bound.
        Ok((r, unsafe { &*i }))
    }

    fn refs_of(
        &self,
        ids: &[AraObjectId],
        kind: AraObjectKind,
    ) -> Result<Vec<Ref>, AraDocumentError> {
        ids.iter()
            .map(|id| match self.object_kind(*id) {
                Some(k) if k == kind => self
                    .plugin_ref(*id)
                    .map(|r| r as Ref)
                    .ok_or(AraDocumentError::UnknownObject(*id)),
                _ => Err(AraDocumentError::UnknownObject(*id)),
            })
            .collect()
    }

    /// Takes every region and sequence back from the renderers of `binding` and drops the
    /// document's reference on its plug-in object. Returns whether the object is gone (its
    /// owner dropped it before). Refused while the instance renders with regions in its
    /// playback renderer.
    pub fn unbind(&mut self, binding: AraBindingId) -> Result<bool, AraDocumentError> {
        self.unbind_with(binding, false)
    }

    fn unbind_with(
        &mut self,
        binding: AraBindingId,
        forced: bool,
    ) -> Result<bool, AraDocumentError> {
        let b = self.bound(binding)?;
        if !forced && b.renders() && !b.in_playback.is_empty() {
            return Err(AraDocumentError::BadValue(
                "the playback renderer does not change while it renders",
            ));
        }
        let taken: Vec<(AraRenderer, AraObjectId)> = b
            .in_playback
            .iter()
            .map(|id| (AraRenderer::Playback, *id))
            .chain(b.in_editor.iter().map(|id| (AraRenderer::Editor, *id)))
            .collect();
        let mut first_error = None;
        for (renderer, id) in taken {
            if let Err(e) = self.renderer_call(binding, renderer, id, false, forced) {
                first_error.get_or_insert(e);
            }
        }
        let Some(at) = self.bindings.iter().position(|b| b.id == binding.0) else {
            return Err(AraDocumentError::BadValue("not a binding of this document"));
        };
        let b = self.bindings.remove(at);
        let gone = b.object.map_or(Ok(true), Keep::release)?;
        match first_error {
            Some(e) => Err(e),
            None => Ok(gone),
        }
    }

    /// Unbinds every instance (at the document's drop). Returns whether every plug-in object is
    /// gone.
    pub(super) fn unbind_all(&mut self) -> bool {
        let ids: Vec<AraBindingId> = self.bindings.iter().map(|b| AraBindingId(b.id)).collect();
        let mut all_gone = true;
        for id in ids {
            all_gone &= self.unbind_with(id, true).unwrap_or(false);
        }
        all_gone
    }
}

/// Reads and checks the plug-in's `ARAPlugInExtensionInstance`: every assigned role needs its
/// interface, and every interface record must hold the functions the host calls.
///
/// # Safety
/// `raw` is null or what `bindToDocumentControllerWithRoles` returned (valid while bound).
unsafe fn read_instance(
    raw: *const RawExtensionInstance,
    assigned: AraRoles,
) -> Result<Bound, AraDocumentError> {
    let bad = |why: &str| AraDocumentError::BadController(format!("plug-in extension: {why}"));
    if raw.is_null() {
        return Err(AraDocumentError::Failed(
            "bindToDocumentControllerWithRoles",
        ));
    }
    // SAFETY: per the contract; the size field comes first.
    let size = unsafe { core::ptr::addr_of!((*raw).struct_size).read_unaligned() };
    if size < INSTANCE_MIN {
        return Err(bad("instance record too small"));
    }
    // SAFETY: the record holds every field (size checked).
    let i = unsafe { raw.read_unaligned() };
    let checked = |r: Ref, p: *const c_void, min: usize, role: AraRoles, name: &str| {
        if !assigned.contains(role) {
            return Ok(None);
        }
        if p.is_null() {
            return Err(bad(&format!("no {name} for an assigned role")));
        }
        // SAFETY: a record the plug-in returned; its size field comes first.
        let size = unsafe { p.cast::<usize>().read_unaligned() };
        if size < min {
            return Err(bad(&format!("{name} record too small")));
        }
        Ok(Some((r, p)))
    };
    let playback = checked(
        i.playback_renderer_ref,
        i.playback_renderer.cast(),
        PLAYBACK_MIN,
        AraRoles::PLAYBACK_RENDERER,
        "playback renderer",
    )?;
    let editor = checked(
        i.editor_renderer_ref,
        i.editor_renderer.cast(),
        EDITOR_MIN,
        AraRoles::EDITOR_RENDERER,
        "editor renderer",
    )?;
    let view = checked(
        i.editor_view_ref,
        i.editor_view.cast(),
        VIEW_MIN,
        AraRoles::EDITOR_VIEW,
        "editor view",
    )?;
    Ok(Bound {
        id: 0,
        assigned,
        playback: playback.map(|(r, p)| (r, p.cast())),
        editor: editor.map(|(r, p)| (r, p.cast())),
        view: view.map(|(r, p)| (r, p.cast())),
        in_playback: Vec::new(),
        in_editor: Vec::new(),
        object: None,
        rendering: None,
    })
}

impl Bound {
    fn renders(&self) -> bool {
        self.rendering
            .as_ref()
            .is_some_and(|r| r.load(Ordering::Acquire))
    }
}

#[cfg(test)]
mod abi_tests {
    use super::*;
    use core::mem::{offset_of, size_of};

    /// Pins the layout to ARACLAP.h (ARA_API releases/2.3.0): two function pointers in
    /// declaration order, and the released and draft extension ids.
    #[test]
    fn clap_plugin_extension_matches_araclap_h() {
        let ptr = size_of::<usize>();
        assert_eq!(size_of::<ClapPluginExtension>(), 2 * ptr);
        assert_eq!(offset_of!(ClapPluginExtension, get_factory), 0);
        assert_eq!(
            offset_of!(ClapPluginExtension, bind_to_document_controller),
            ptr
        );
        assert_eq!(
            CLAP_PLUGIN_EXTENSION_ID.to_bytes(),
            b"org.ara-audio.ara.pluginextension/2"
        );
        assert_eq!(
            CLAP_PLUGIN_EXTENSION_ID_COMPAT.to_bytes(),
            b"org.ara-audio.ara.pluginextension.draft/2"
        );
        // ARAPlugInInstanceRoleFlags is ARA_32_BIT_ENUM; the document controller ref a pointer.
        assert_eq!(size_of::<Ref>(), ptr);
    }
}
