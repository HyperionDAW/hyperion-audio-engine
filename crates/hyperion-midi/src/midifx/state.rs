//! Chain state as the legacy `MidiFx` XML element (the layout 1.x projects store).
//!
//! ```xml
//! <MidiFx track="12">
//!   <Unit slot="0" type="Arpeggiator" enabled="1" p0="0.0" p1="3.0" ... p6="0.0"/>
//!   <Unit slot="2" type="HyperArp" enabled="1" state="123.xyz..."/>
//! </MidiFx>
//! ```
//!
//! * One `Unit` per non-empty slot, attributes in this order: `slot` (int), `type`
//!   ([`UnitType::name`]), `enabled` (`1`/`0`), `p0..p{n-1}` for the type's parameters
//!   (legacy number text, e.g. `7.0`), and for hosted units `state` (the plug-in state in
//!   legacy base64 block text) when not empty.
//! * Reading is as lenient as the legacy loader: values are read with the legacy text-to-number
//!   coercions, missing parameters take their default, unknown types and out-of-range slots are
//!   skipped, parameters are limited to their range.
//! * The project writer adds a `track` attribute to the root and stores the
//!   single-line text ([`MidiFxChain::render`]) in the `midiFxChains` array.

use hyperion_compat::base64;
use hyperion_compat::numtext;
use hyperion_compat::var::Datum;
use hyperion_compat::xml::{XmlError, XmlStyle, XmlTag};

use super::MAX_UNITS;
use super::chain::MidiFxChain;
use super::processor::{HostedCommand, SlotSettings};
use super::spec::{NUM_PARAMS, UnitType, param_specs};

/// Root tag of the chain state.
pub const STATE_TAG: &str = "MidiFx";
const UNIT_TAG: &str = "Unit";

fn var_bool(text: &str) -> bool {
    Datum::String(text.to_owned()).to_bool()
}

/// One saved unit of a chain, independent of where it was read from: a `Unit` element, or a
/// project snapshot's MIDI FX record.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UnitRecord<'a> {
    /// Slot, `0..MAX_UNITS`; others are skipped.
    pub slot: usize,
    /// Type name as saved ([`UnitType::name`]); unknown names are skipped, never misread.
    pub type_name: &'a str,
    /// Switched on.
    pub enabled: bool,
    /// Saved parameters `(index, value)`; missing indices keep the unit's default, NaN values
    /// are ignored, the rest is limited to the parameter's range.
    pub params: &'a [(usize, f32)],
    /// Hosted unit state (legacy base64 block text), if saved.
    pub state_base64: Option<&'a str>,
}

impl MidiFxChain {
    /// The chain as a `MidiFx` element, in the layout 1.x projects store.
    #[must_use]
    pub fn to_xml(&self) -> XmlTag {
        let mut root = XmlTag::new(STATE_TAG);
        for (slot, s) in self.current.slots.iter().enumerate() {
            if s.kind == UnitType::None {
                continue;
            }
            let mut unit = XmlTag::new(UNIT_TAG);
            unit.put_int_attr("slot", slot as i64);
            unit.put_attr("type", s.kind.name());
            unit.put_attr("enabled", if s.enabled { "1" } else { "0" });
            for p in 0..s.kind.param_count().min(NUM_PARAMS) {
                let text = Datum::Double(f64::from(s.params[p])).to_text_1x();
                unit.put_attr(&format!("p{p}"), text);
            }
            if s.kind.is_hosted() {
                let state = match &self.controls[slot] {
                    Some(control) => control.state(),
                    None => self.pending_state[slot].clone(),
                };
                if !state.is_empty() {
                    unit.put_attr("state", base64::encode(&state));
                }
            }
            root.push_tag(unit);
        }
        root
    }

    /// [`to_xml`](Self::to_xml) as single-line text with the XML header, the form the
    /// legacy project stores (one line, no indentation).
    #[must_use]
    pub fn to_xml_string(&self) -> String {
        self.to_xml().render(&XmlStyle::new().one_line())
    }

    /// Restores the chain from a `MidiFx` element as 1.x projects store it. The root tag is
    /// not checked; only `Unit` children are read (see [`load_units`](Self::load_units)).
    pub fn from_xml(&mut self, tree: &XmlTag) {
        struct Owned {
            slot: usize,
            type_name: String,
            enabled: bool,
            params: Vec<(usize, f32)>,
            state: Option<String>,
        }
        let units: Vec<Owned> = tree
            .tags()
            .filter(|e| e.is_named(UNIT_TAG))
            .filter_map(|unit| {
                let slot = usize::try_from(unit.attr_int("slot", -1)).ok()?;
                let type_name = unit.attr_or_empty("type").to_owned();
                let count = UnitType::from_name(&type_name).map_or(0, UnitType::param_count);
                let params = (0..count.min(NUM_PARAMS))
                    .filter_map(|p| {
                        let text = unit.attribute(&format!("p{p}"))?;
                        #[allow(clippy::cast_possible_truncation, reason = "legacy reads a float")]
                        let value = numtext::leading_f64(text) as f32;
                        Some((p, value))
                    })
                    .collect();
                Some(Owned {
                    slot,
                    type_name,
                    enabled: unit.attribute("enabled").is_none_or(var_bool),
                    params,
                    state: unit.attribute("state").map(str::to_owned),
                })
            })
            .collect();
        self.load_units(units.iter().map(|u| UnitRecord {
            slot: u.slot,
            type_name: &u.type_name,
            enabled: u.enabled,
            params: &u.params,
            state_base64: u.state.as_deref(),
        }));
    }

    /// Restores the chain from saved unit records (the rules 1.x applied when loading): unknown
    /// types and out-of-range slots are skipped, parameters are written over the unit's
    /// defaults, a hosted unit is built and given its state (a hosted plug-in that stays in its
    /// slot is kept, so its editor stays open), and slots no record mentions are emptied but
    /// keep their parameters. Releases every sounding note. Control thread.
    pub fn load_units<'a>(&mut self, units: impl IntoIterator<Item = UnitRecord<'a>>) {
        let old_ids: [u32; MAX_UNITS] = self.current.slots.map(|s| s.hosted);
        let mut keep: [Option<(u32, std::sync::Arc<dyn super::HostedControl>)>; MAX_UNITS] =
            std::array::from_fn(|i| {
                let s = self.current.slots[i];
                if s.kind.is_hosted() && s.hosted != 0 {
                    self.controls[i].clone().map(|c| (s.hosted, c))
                } else {
                    None
                }
            });
        let mut slots = [SlotSettings::EMPTY; MAX_UNITS];
        let mut controls: [Option<std::sync::Arc<dyn super::HostedControl>>; MAX_UNITS] =
            std::array::from_fn(|_| None);
        let mut pending: [Vec<u8>; MAX_UNITS] = std::array::from_fn(|_| Vec::new());
        let mut installed = Vec::new();
        // Parameters of slots the tree does not mention stay as they were (legacy: only the
        // type was cleared).
        for (slot, s) in slots.iter_mut().enumerate() {
            s.params = self.current.slots[slot].params;
            s.enabled = self.current.slots[slot].enabled;
        }

        for unit in units {
            let slot = unit.slot;
            if slot >= MAX_UNITS {
                continue;
            }
            let Some(kind) = UnitType::from_name(unit.type_name) else {
                continue; // unknown future unit: skipped, never misread
            };
            let enabled = unit.enabled;
            if kind.is_hosted() {
                let state = unit
                    .state_base64
                    .and_then(|text| base64::decode(text).ok())
                    .unwrap_or_default();
                let plugin = match keep[slot].take() {
                    Some(kept) => Some(kept),
                    None => self.make_hosted(kind).map(|made| {
                        let id = self.allocate_id();
                        installed.push(id);
                        self.send(HostedCommand::Install {
                            id,
                            unit: made.unit,
                        });
                        (id, made.control)
                    }),
                };
                let entry = &mut slots[slot];
                entry.kind = kind;
                entry.enabled = enabled;
                match plugin {
                    Some((id, control)) => {
                        if !state.is_empty() {
                            control.set_state(&state);
                        }
                        entry.hosted = id;
                        controls[slot] = Some(control);
                        pending[slot] = Vec::new();
                    }
                    None => {
                        entry.hosted = 0;
                        controls[slot] = None;
                        pending[slot] = state;
                    }
                }
                continue;
            }
            let specs = param_specs(kind);
            let mut params = [0.0f32; NUM_PARAMS];
            for (p, spec) in specs.iter().enumerate() {
                params[p] = spec.default_value;
            }
            let count = kind.param_count().min(specs.len());
            for &(p, value) in unit.params {
                if p < count && !value.is_nan() {
                    params[p] = specs[p].clamp(value);
                }
            }
            slots[slot] = SlotSettings {
                kind,
                enabled,
                params,
                hosted: 0,
            };
            controls[slot] = None;
            pending[slot] = Vec::new();
        }

        let revision = self.current.revision;
        self.current.slots = slots;
        self.current.revision = revision;
        self.controls = controls;
        self.pending_state = pending;
        self.bump_and_publish();
        for id in old_ids.into_iter().chain(installed) {
            self.retire(id);
        }
    }

    /// Parses `text` and restores the chain from it ([`from_xml`](Self::from_xml)). On a parse
    /// error the chain is left unchanged.
    ///
    /// # Errors
    /// The XML reader's error for text that is not XML.
    pub fn from_xml_str(&mut self, text: &str) -> Result<(), XmlError> {
        let tree = XmlTag::parse(text)?;
        self.from_xml(&tree);
        Ok(())
    }
}
