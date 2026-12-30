//! The `options:options` host feature: block sizes and sample rate an LV2 plug-in reads while it
//! is created (`buf-size` and `parameters` URIs).
//!
//! [`OptionsFeature`] owns the option records and the values they point at; it must outlive
//! every instance created with it. Ids come from the process's [`UridMap`].

use std::ffi::{CStr, c_void};

use super::Feature;
use super::urid::UridMap;

/// Feature URI of `options:options`.
pub const OPTIONS: &CStr = c"http://lv2plug.in/ns/ext/options#options";
/// `bufsz:maxBlockLength`.
pub const MAX_BLOCK_LENGTH: &str = "http://lv2plug.in/ns/ext/buf-size#maxBlockLength";
/// `bufsz:minBlockLength`.
pub const MIN_BLOCK_LENGTH: &str = "http://lv2plug.in/ns/ext/buf-size#minBlockLength";
/// `bufsz:nominalBlockLength`.
pub const NOMINAL_BLOCK_LENGTH: &str = "http://lv2plug.in/ns/ext/buf-size#nominalBlockLength";
/// `bufsz:sequenceSize`.
pub const SEQUENCE_SIZE: &str = "http://lv2plug.in/ns/ext/buf-size#sequenceSize";
/// `param:sampleRate`.
pub const SAMPLE_RATE: &str = "http://lv2plug.in/ns/ext/parameters#sampleRate";
/// `atom:Int`.
pub const ATOM_INT: &str = "http://lv2plug.in/ns/ext/atom#Int";
/// `atom:Float`.
pub const ATOM_FLOAT: &str = "http://lv2plug.in/ns/ext/atom#Float";

/// `LV2_Options_Option`; a record with key 0 ends the list.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct RawOption {
    /// `LV2_OPTIONS_INSTANCE` (0): options of the instance itself.
    context: u32,
    subject: u32,
    key: u32,
    size: u32,
    kind: u32,
    value: *const c_void,
}

/// The values the records point at, kept in one place so their addresses do not move.
#[derive(Debug)]
#[repr(C)]
struct Values {
    max_block: i32,
    min_block: i32,
    nominal_block: i32,
    sequence_size: i32,
    sample_rate: f32,
}

/// The `options:options` feature for one instance configuration.
#[derive(Debug)]
pub struct OptionsFeature {
    values: Box<Values>,
    records: Box<[RawOption; 6]>,
}

// SAFETY: the records only point into `values`, owned by this value and never written after
// construction.
unsafe impl Send for OptionsFeature {}
// SAFETY: see `Send`.
unsafe impl Sync for OptionsFeature {}

impl OptionsFeature {
    /// Options for blocks of up to `max_block` frames (no lower bound below 1), atom buffers of
    /// `sequence_size` bytes and `sample_rate`.
    #[must_use]
    pub fn new(map: &UridMap, max_block: u32, sequence_size: u32, sample_rate: f64) -> Self {
        let as_i32 = |n: u32| i32::try_from(n).unwrap_or(i32::MAX);
        #[allow(
            clippy::cast_possible_truncation,
            reason = "sample rates fit an f32, as the option type requires"
        )]
        let values = Box::new(Values {
            max_block: as_i32(max_block.max(1)),
            min_block: 1,
            nominal_block: as_i32(max_block.max(1)),
            sequence_size: as_i32(sequence_size),
            sample_rate: sample_rate as f32,
        });
        let int = map.map_str(ATOM_INT);
        let float = map.map_str(ATOM_FLOAT);
        let record = |key: &str, kind: u32, value: *const c_void| RawOption {
            context: 0,
            subject: 0,
            key: map.map_str(key),
            size: 4,
            kind,
            value,
        };
        let records = Box::new([
            record(MAX_BLOCK_LENGTH, int, (&raw const values.max_block).cast()),
            record(MIN_BLOCK_LENGTH, int, (&raw const values.min_block).cast()),
            record(
                NOMINAL_BLOCK_LENGTH,
                int,
                (&raw const values.nominal_block).cast(),
            ),
            record(SEQUENCE_SIZE, int, (&raw const values.sequence_size).cast()),
            record(SAMPLE_RATE, float, (&raw const values.sample_rate).cast()),
            RawOption {
                context: 0,
                subject: 0,
                key: 0,
                size: 0,
                kind: 0,
                value: core::ptr::null(),
            },
        ]);
        Self { values, records }
    }

    /// The feature record; valid while `self` lives.
    #[must_use]
    pub fn feature(&self) -> Feature {
        Feature {
            uri: OPTIONS.as_ptr(),
            data: self.records.as_ptr().cast_mut().cast(),
        }
    }

    /// The largest block the options announce.
    #[must_use]
    pub fn max_block(&self) -> u32 {
        u32::try_from(self.values.max_block).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_carry_mapped_keys_and_end_with_a_zero_key() {
        let map = UridMap::new();
        let options = OptionsFeature::new(&map, 512, 8192, 48_000.0);
        assert_eq!(options.max_block(), 512);
        let feature = options.feature();
        // SAFETY: the record list lives in `options` and ends with a zero key; the values
        // point into `options` as well, with the sizes and types recorded.
        unsafe {
            assert_eq!(CStr::from_ptr(feature.uri), OPTIONS);
            let records = feature.data.cast::<RawOption>();
            let mut seen = Vec::new();
            let mut i = 0;
            while (*records.add(i)).key != 0 {
                let r = *records.add(i);
                assert_eq!(r.size, 4);
                let key = map.unmap(r.key).unwrap();
                if r.kind == map.map_str(ATOM_FLOAT) {
                    seen.push((key, f64::from(*r.value.cast::<f32>())));
                } else {
                    assert_eq!(r.kind, map.map_str(ATOM_INT));
                    seen.push((key, f64::from(*r.value.cast::<i32>())));
                }
                i += 1;
            }
            assert_eq!(
                seen,
                vec![
                    (MAX_BLOCK_LENGTH.to_owned(), 512.0),
                    (MIN_BLOCK_LENGTH.to_owned(), 1.0),
                    (NOMINAL_BLOCK_LENGTH.to_owned(), 512.0),
                    (SEQUENCE_SIZE.to_owned(), 8192.0),
                    (SAMPLE_RATE.to_owned(), 48_000.0),
                ]
            );
        }
    }
}
