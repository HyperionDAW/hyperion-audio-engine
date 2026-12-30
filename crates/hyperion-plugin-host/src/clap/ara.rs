//! The ARA factory of a CLAP module (`org.ara-audio.ara.factory/2`, public ARA SDK `ARACLAP.h`).
//!
//! The module lists one ARA factory per ARA-capable plug-in, each tied to a CLAP plug-in id of
//! the same module. Reading runs plug-in code: callers stay inside the crash shield.

use std::ffi::{CStr, c_char};

use clack_host::factory::{Factory, RawFactoryPointer};
use clack_host::prelude::PluginEntry;

use crate::ara::{AraFactoryError, AraFactoryInfo, RawFactory};

/// The most factories one module may list (a guard against a garbage count).
const MAX_FACTORIES: u32 = 256;

/// `clap_ara_factory_t`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct RawClapAraFactory {
    get_factory_count: Option<unsafe extern "C" fn(*const RawClapAraFactory) -> u32>,
    get_ara_factory:
        Option<unsafe extern "C" fn(*const RawClapAraFactory, u32) -> *const RawFactory>,
    get_plugin_id: Option<unsafe extern "C" fn(*const RawClapAraFactory, u32) -> *const c_char>,
}

/// The released factory id.
#[derive(Clone, Copy)]
struct Released<'a>(RawFactoryPointer<'a, RawClapAraFactory>);

/// The draft factory id some early plug-ins still answer.
#[derive(Clone, Copy)]
struct Draft<'a>(RawFactoryPointer<'a, RawClapAraFactory>);

// SAFETY: `clap_ara_factory_t` is the type the ARA SDK ties to this id.
unsafe impl<'a> Factory<'a> for Released<'a> {
    const IDENTIFIERS: &'static [&'static CStr] = &[c"org.ara-audio.ara.factory/2"];
    type Raw = RawClapAraFactory;

    unsafe fn from_raw(raw: RawFactoryPointer<'a, Self::Raw>) -> Self {
        Self(raw)
    }
}

// SAFETY: the draft id names the same `clap_ara_factory_t` layout.
unsafe impl<'a> Factory<'a> for Draft<'a> {
    const IDENTIFIERS: &'static [&'static CStr] = &[c"org.ara-audio.ara.factory.draft/2"];
    type Raw = RawClapAraFactory;

    unsafe fn from_raw(raw: RawFactoryPointer<'a, Self::Raw>) -> Self {
        Self(raw)
    }
}

/// One ARA factory listed by a CLAP module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClapAraFactory {
    /// The CLAP plug-in id it belongs to (`None` when the module gives none).
    pub plugin_id: Option<String>,
    /// The factory record, or why it cannot be used.
    pub factory: Result<AraFactoryInfo, AraFactoryError>,
}

/// The ARA factories of `entry`; empty when the module has no ARA factory.
pub(crate) fn read_factories(entry: &PluginEntry) -> Vec<ClapAraFactory> {
    let raw = match entry.get_factory::<Released<'_>>() {
        Some(f) => f.0.as_ptr(),
        None => match entry.get_factory::<Draft<'_>>() {
            Some(f) => f.0.as_ptr(),
            None => return Vec::new(),
        },
    };
    // SAFETY: the module returned this table for the ARA factory id; it stays valid until the
    // entry's `deinit`, which cannot run while `entry` is borrowed.
    let table = unsafe { raw.read() };
    let (Some(count), Some(get)) = (table.get_factory_count, table.get_ara_factory) else {
        return Vec::new();
    };
    // SAFETY: the function comes from the module's own table and gets that table back.
    let n = unsafe { count(raw) }.min(MAX_FACTORIES);
    (0..n)
        .map(|i| {
            // SAFETY: `i` is below the module's count; the returned id is a NUL-terminated
            // string that stays valid until `deinit` (ARACLAP.h).
            let plugin_id = table.get_plugin_id.and_then(|id| unsafe {
                let p = id(raw, i);
                (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
            });
            // SAFETY: as above; a non-null record lives until `deinit` and states its own size,
            // which `read_factory` checks before reading past the minimum.
            let factory = unsafe { crate::ara::read_factory(get(raw, i)) };
            ClapAraFactory { plugin_id, factory }
        })
        .collect()
}

/// The ARA factory record of `plugin_id` in `entry` (the first one when `plugin_id` is `None`).
/// The record lives until the entry's `deinit`.
pub(crate) fn factory_record(
    entry: &PluginEntry,
    plugin_id: Option<&str>,
) -> Option<*const RawFactory> {
    let raw = match entry.get_factory::<Released<'_>>() {
        Some(f) => f.0.as_ptr(),
        None => entry.get_factory::<Draft<'_>>()?.0.as_ptr(),
    };
    // SAFETY: as in `read_factories`.
    let table = unsafe { raw.read() };
    let (count, get) = (table.get_factory_count?, table.get_ara_factory?);
    // SAFETY: the module's own functions get its own table back; indexes stay below its count.
    let n = unsafe { count(raw) }.min(MAX_FACTORIES);
    (0..n).find_map(|i| {
        let matches = plugin_id.is_none_or(|want| {
            table.get_plugin_id.is_some_and(|id| {
                // SAFETY: as in `read_factories`.
                unsafe {
                    let p = id(raw, i);
                    !p.is_null() && CStr::from_ptr(p).to_bytes() == want.as_bytes()
                }
            })
        });
        let record = if matches {
            // SAFETY: as above.
            unsafe { get(raw, i) }
        } else {
            std::ptr::null()
        };
        (!record.is_null()).then_some(record)
    })
}

#[cfg(test)]
mod abi_tests {
    use super::*;
    use core::mem::{offset_of, size_of};

    /// Pins `clap_ara_factory_t` to ARACLAP.h (ARA_API releases/2.3.0) and its two ids.
    #[test]
    fn clap_ara_factory_matches_araclap_h() {
        let ptr = size_of::<usize>();
        assert_eq!(size_of::<RawClapAraFactory>(), 3 * ptr);
        assert_eq!(offset_of!(RawClapAraFactory, get_factory_count), 0);
        assert_eq!(offset_of!(RawClapAraFactory, get_ara_factory), ptr);
        assert_eq!(offset_of!(RawClapAraFactory, get_plugin_id), 2 * ptr);
        assert_eq!(
            <Released<'_> as Factory<'_>>::IDENTIFIERS[0].to_bytes(),
            b"org.ara-audio.ara.factory/2"
        );
        assert_eq!(
            <Draft<'_> as Factory<'_>>::IDENTIFIERS[0].to_bytes(),
            b"org.ara-audio.ara.factory.draft/2"
        );
    }
}
