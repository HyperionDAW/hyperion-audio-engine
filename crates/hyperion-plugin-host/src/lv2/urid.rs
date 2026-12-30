//! URI to integer mapping for LV2 plug-ins: the `urid:map` and `urid:unmap` host features.
//!
//! One [`UridMap`] serves every LV2 instance of the process, so an id means the same URI in each
//! of them (state and atom buffers may cross instances). Ids start at 1; 0 is never handed out
//! (the LV2 "no id" value). Plug-ins map URIs while they are created and on their own threads,
//! never on the audio thread through this host, so a mutex guards the table.
//!
//! [`UridFeatures`] owns the two C structures a plug-in receives and the feature records that
//! point at them; it must outlive every instance created with them.

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::Feature;

/// Feature URI of `urid:map`.
pub const URID_MAP: &CStr = c"http://lv2plug.in/ns/ext/urid#map";
/// Feature URI of `urid:unmap`.
pub const URID_UNMAP: &CStr = c"http://lv2plug.in/ns/ext/urid#unmap";

#[derive(Debug, Default)]
struct Table {
    ids: HashMap<CString, u32>,
    /// `uris[id - 1]`; a `CString` keeps its bytes in place when the vector grows, so the
    /// pointers `unmap` returned stay valid while the map lives.
    uris: Vec<CString>,
}

/// The process's URI to id table.
#[derive(Debug, Default)]
pub struct UridMap {
    table: Mutex<Table>,
}

impl UridMap {
    /// An empty map.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The id of `uri`, adding it when it is new. 0 only when the table is full.
    pub fn map(&self, uri: &CStr) -> u32 {
        let mut table = self.table();
        if let Some(&id) = table.ids.get(uri) {
            return id;
        }
        let Ok(id) = u32::try_from(table.uris.len() + 1) else {
            return 0;
        };
        table.uris.push(uri.to_owned());
        table.ids.insert(uri.to_owned(), id);
        id
    }

    /// [`UridMap::map`] for a Rust string; 0 for one with an interior NUL.
    pub fn map_str(&self, uri: &str) -> u32 {
        CString::new(uri).map_or(0, |uri| self.map(&uri))
    }

    /// The URI of `id`, if it was handed out.
    #[must_use]
    pub fn unmap(&self, id: u32) -> Option<String> {
        let index = usize::try_from(id).ok()?.checked_sub(1)?;
        self.table()
            .uris
            .get(index)
            .map(|uri| uri.to_string_lossy().into_owned())
    }

    /// The URI of `id` as a pointer that stays valid while this map lives (null for an unknown
    /// id): the `urid:unmap` answer.
    fn unmap_raw(&self, id: u32) -> *const c_char {
        let Some(index) = usize::try_from(id).ok().and_then(|i| i.checked_sub(1)) else {
            return core::ptr::null();
        };
        self.table()
            .uris
            .get(index)
            .map_or(core::ptr::null(), |uri| uri.as_ptr())
    }

    /// How many URIs are mapped.
    #[must_use]
    pub fn len(&self) -> usize {
        self.table().uris.len()
    }

    /// `true` while nothing is mapped.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The process's one map, shared by every LV2 instance.
#[must_use]
pub fn process_map() -> Arc<UridMap> {
    static MAP: std::sync::OnceLock<Arc<UridMap>> = std::sync::OnceLock::new();
    Arc::clone(MAP.get_or_init(|| Arc::new(UridMap::new())))
}

/// `LV2_URID_Map`.
#[repr(C)]
#[derive(Debug)]
struct RawMap {
    handle: *mut c_void,
    map: unsafe extern "C" fn(*mut c_void, *const c_char) -> u32,
}

/// `LV2_URID_Unmap`.
#[repr(C)]
#[derive(Debug)]
struct RawUnmap {
    handle: *mut c_void,
    unmap: unsafe extern "C" fn(*mut c_void, u32) -> *const c_char,
}

unsafe extern "C" fn map_entry(handle: *mut c_void, uri: *const c_char) -> u32 {
    if handle.is_null() || uri.is_null() {
        return 0;
    }
    // SAFETY: `handle` is the `UridMap` that `UridFeatures` keeps alive while plug-ins may call
    // this; `uri` is a NUL-terminated string by the `urid:map` contract.
    let (map, uri) = unsafe { (&*handle.cast::<UridMap>(), CStr::from_ptr(uri)) };
    map.map(uri)
}

unsafe extern "C" fn unmap_entry(handle: *mut c_void, id: u32) -> *const c_char {
    if handle.is_null() {
        return core::ptr::null();
    }
    // SAFETY: as in `map_entry`.
    let map = unsafe { &*handle.cast::<UridMap>() };
    map.unmap_raw(id)
}

/// The `urid:map` and `urid:unmap` features of one [`UridMap`], ready to pass to a plug-in.
#[derive(Debug)]
pub struct UridFeatures {
    map: Arc<UridMap>,
    raw_map: Box<RawMap>,
    raw_unmap: Box<RawUnmap>,
}

// SAFETY: the raw structures only point at the `UridMap` this value owns (an `Arc`, whose
// table is behind a mutex) and at the two entry functions.
unsafe impl Send for UridFeatures {}
// SAFETY: see `Send`; nothing here is mutated after construction.
unsafe impl Sync for UridFeatures {}

impl UridFeatures {
    /// The features of `map`.
    #[must_use]
    pub fn new(map: Arc<UridMap>) -> Self {
        let handle = Arc::as_ptr(&map).cast_mut().cast::<c_void>();
        Self {
            map,
            raw_map: Box::new(RawMap {
                handle,
                map: map_entry,
            }),
            raw_unmap: Box::new(RawUnmap {
                handle,
                unmap: unmap_entry,
            }),
        }
    }

    /// The map behind the features.
    #[must_use]
    pub fn map(&self) -> &Arc<UridMap> {
        &self.map
    }

    /// The two feature records; valid while `self` lives.
    #[must_use]
    pub fn features(&self) -> [Feature; 2] {
        [
            Feature {
                uri: URID_MAP.as_ptr(),
                data: core::ptr::from_ref(&*self.raw_map).cast_mut().cast(),
            },
            Feature {
                uri: URID_UNMAP.as_ptr(),
                data: core::ptr::from_ref(&*self.raw_unmap).cast_mut().cast(),
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_start_at_one_and_are_stable() {
        let map = UridMap::new();
        let a = map.map_str("http://example.org/a");
        let b = map.map_str("http://example.org/b");
        assert_eq!((a, b), (1, 2));
        assert_eq!(map.map_str("http://example.org/a"), a);
        assert_eq!(map.unmap(b).as_deref(), Some("http://example.org/b"));
        assert_eq!(map.unmap(0), None);
        assert_eq!(map.unmap(3), None);
        assert_eq!(map.map_str("bad\0uri"), 0);
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn the_c_entry_points_reach_the_shared_map() {
        let features = UridFeatures::new(Arc::new(UridMap::new()));
        let [map, unmap] = features.features();
        // SAFETY: the feature records point at the live structures of `features`; the URIs
        // are the static feature URIs.
        unsafe {
            assert_eq!(CStr::from_ptr(map.uri), URID_MAP);
            assert_eq!(CStr::from_ptr(unmap.uri), URID_UNMAP);
            let raw_map = &*map.data.cast::<RawMap>();
            let raw_unmap = &*unmap.data.cast::<RawUnmap>();
            let id = (raw_map.map)(raw_map.handle, c"http://example.org/x".as_ptr());
            assert_eq!(id, 1);
            assert_eq!(features.map().map_str("http://example.org/x"), 1);
            let back = (raw_unmap.unmap)(raw_unmap.handle, id);
            assert_eq!(CStr::from_ptr(back), c"http://example.org/x");
            assert!((raw_unmap.unmap)(raw_unmap.handle, 9).is_null());
            assert_eq!((raw_map.map)(raw_map.handle, core::ptr::null()), 0);
        }
    }
}
