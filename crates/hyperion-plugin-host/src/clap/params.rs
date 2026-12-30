//! CLAP parameters: reading `clap_plugin_params`, the host-side lookup table and the legacy
//! normalized <-> plain mapping.
//!
//! CLAP parameter values are plain values in `min..=max`. The host works with normalized values
//! (`0..=1`) as in 1.x: `plain = min + clamp(n) * (max - min)`, rounded for
//! stepped parameters; `n = clamp((plain - min) / (max - min))`, 0 for an empty or non-finite
//! range. The parameter id string of the legacy host is the decimal CLAP id.

use std::sync::Arc;

use clack_extensions::params::{ParamInfoBuffer, ParamInfoFlags, PluginParams};
use clack_host::prelude::PluginMainThreadHandle;
use hyperion_core::{ParamFlags, ParamId, ParamInfo, ParamRange};

use crate::reported;

/// What the audio half needs to know about one parameter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ParamSlot {
    /// CLAP parameter id.
    pub id: u32,
    /// Plain minimum.
    pub min: f64,
    /// Plain maximum.
    pub max: f64,
    /// Values are integers.
    pub stepped: bool,
    /// The plugin's cookie for fast lookup (an opaque pointer value, 0 for none).
    pub cookie: usize,
}

impl ParamSlot {
    /// Normalized -> plain.
    pub(crate) fn to_plain(self, normalized: f64) -> f64 {
        let n = if normalized.is_finite() {
            normalized.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let range = self.max - self.min;
        let plain = if range.is_finite() && range > 0.0 {
            self.min + n * range
        } else {
            self.min
        };
        if self.stepped { plain.round() } else { plain }
    }

    /// Plain -> normalized.
    pub(crate) fn to_normalized(self, plain: f64) -> f64 {
        let range = self.max - self.min;
        if !(range.is_finite() && range > 0.0) || !plain.is_finite() {
            return 0.0;
        }
        ((plain - self.min) / range).clamp(0.0, 1.0)
    }
}

/// Parameters sorted by id for lookups on the audio thread (shared, immutable).
#[derive(Debug, Clone, Default)]
pub(crate) struct ParamTable {
    slots: Arc<[ParamSlot]>,
}

impl ParamTable {
    /// Builds a table; duplicate ids keep their first entry.
    pub(crate) fn new(mut slots: Vec<ParamSlot>) -> Self {
        slots.sort_by_key(|s| s.id);
        slots.dedup_by_key(|s| s.id);
        Self {
            slots: slots.into(),
        }
    }

    /// Slot of parameter `id` (binary search; real-time safe).
    pub(crate) fn find(&self, id: u32) -> Option<&ParamSlot> {
        self.slots
            .binary_search_by_key(&id, |s| s.id)
            .ok()
            .and_then(|i| self.slots.get(i))
    }

    /// Every slot, sorted by id.
    #[cfg(test)]
    pub(crate) fn slots(&self) -> &[ParamSlot] {
        &self.slots
    }

    /// Number of parameters.
    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }
}

/// The parameter list of an instance.
#[derive(Debug, Clone, Default)]
pub(crate) struct ParamList {
    /// Core metadata, in plugin order.
    pub infos: Vec<ParamInfo>,
    /// Lookup table.
    pub table: ParamTable,
    /// First parameter flagged as bypass.
    pub bypass: Option<u32>,
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

/// Reads every parameter (main thread).
pub(crate) fn read(params: &PluginParams, plugin: &PluginMainThreadHandle<'_>) -> ParamList {
    let count = params.count(plugin).min(reported::MAX_PARAMS);
    let mut list = ParamList::default();
    let mut slots = Vec::with_capacity(reported::reserve_for(count));
    let mut buffer = ParamInfoBuffer::new();
    for index in 0..count {
        let Some(info) = params.get_info(plugin, index, &mut buffer) else {
            continue;
        };
        let id = info.id.get();
        let stepped = info.flags.contains(ParamInfoFlags::IS_STEPPED);
        let slot = ParamSlot {
            id,
            min: info.min_value,
            max: info.max_value,
            stepped,
            cookie: info.cookie.as_raw() as usize,
        };
        let mut flags = ParamFlags::NONE;
        if info.flags.contains(ParamInfoFlags::IS_AUTOMATABLE) {
            flags |= ParamFlags::AUTOMATABLE;
        }
        if info.flags.contains(ParamInfoFlags::IS_READONLY) {
            flags |= ParamFlags::READ_ONLY;
        }
        if info.flags.contains(ParamInfoFlags::IS_HIDDEN) {
            flags |= ParamFlags::HIDDEN;
        }
        if info.flags.contains(ParamInfoFlags::IS_ENUM) {
            flags |= ParamFlags::LIST;
        }
        if info.flags.contains(ParamInfoFlags::IS_BYPASS) {
            flags |= ParamFlags::BYPASS;
            list.bypass.get_or_insert(id);
        }
        let range = if stepped {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "stepped CLAP ranges are small integers; out-of-range values saturate"
            )]
            let (min, max) = (info.min_value.round() as i32, info.max_value.round() as i32);
            ParamRange::Stepped { min, max }
        } else {
            ParamRange::Linear {
                min: info.min_value,
                max: info.max_value,
            }
        };
        list.infos.push(ParamInfo {
            id: ParamId(id),
            name: text(info.name),
            short_name: String::new(),
            unit: String::new(),
            group: text(info.module),
            range,
            default_normalized: slot.to_normalized(info.default_value),
            flags,
        });
        slots.push(slot);
    }
    list.table = ParamTable::new(slots);
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_mapping() {
        let lin = ParamSlot {
            id: 1,
            min: -12.0,
            max: 12.0,
            stepped: false,
            cookie: 0,
        };
        assert!((lin.to_plain(0.25) - -6.0).abs() < 1e-12);
        assert!((lin.to_normalized(6.0) - 0.75).abs() < 1e-12);
        assert!((lin.to_plain(7.0) - 12.0).abs() < 1e-12, "clamped");
        assert!((lin.to_plain(f64::NAN) - -12.0).abs() < 1e-12);
        assert!(lin.to_normalized(f64::INFINITY).abs() < 1e-12);

        let stepped = ParamSlot {
            id: 2,
            min: 0.0,
            max: 3.0,
            stepped: true,
            cookie: 0,
        };
        assert!((stepped.to_plain(0.6) - 2.0).abs() < 1e-12);

        let empty = ParamSlot {
            id: 3,
            min: 1.0,
            max: 1.0,
            stepped: false,
            cookie: 0,
        };
        assert!(empty.to_normalized(1.0).abs() < 1e-12);
        assert!((empty.to_plain(0.5) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn table_lookup() {
        let slot = |id| ParamSlot {
            id,
            min: 0.0,
            max: 1.0,
            stepped: false,
            cookie: 0,
        };
        let table = ParamTable::new(vec![slot(9), slot(2), slot(9), slot(5)]);
        assert_eq!(table.len(), 3);
        assert_eq!(table.find(5).map(|s| s.id), Some(5));
        assert!(table.find(4).is_none());
        assert_eq!(
            table.slots().iter().map(|s| s.id).collect::<Vec<_>>(),
            [2, 5, 9]
        );
    }
}
