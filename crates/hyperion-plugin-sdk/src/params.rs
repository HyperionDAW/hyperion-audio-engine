//! The owned parameter table: what a plug-in declares, how plain values map to the normalized
//! `0..=1` values hosts automate, and the stable ids hosts save.

use std::fmt;

/// The stable id of a parameter key: 32-bit FNV-1a of the UTF-8 key, top bit cleared (VST3
/// reserves ids with the top bit set for hosts).
#[must_use]
pub const fn stable_id(key: &str) -> u32 {
    let bytes = key.as_bytes();
    let mut hash: u32 = 0x811C_9DC5;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u32;
        hash = hash.wrapping_mul(0x0100_0193);
        i += 1;
    }
    hash & 0x7FFF_FFFF
}

/// How a parameter maps its plain value.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum ParamKind {
    /// A continuous range `min..=max`. `skew` shapes the normalized curve: the plain value is
    /// `min + (max - min) * n^skew` (1 is linear, above 1 gives the low end more travel).
    Continuous {
        /// The lowest plain value.
        min: f64,
        /// The highest plain value.
        max: f64,
        /// The curve exponent (> 0).
        skew: f64,
    },
    /// Whole numbers `min..=max`.
    Stepped {
        /// The lowest value.
        min: i32,
        /// The highest value.
        max: i32,
    },
    /// Off (0) or on (1).
    Toggle,
    /// One of the named choices; the plain value is the index.
    Choice(&'static [&'static str]),
}

/// Parameter flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ParamFlags(u8);

impl ParamFlags {
    /// The host may automate the parameter.
    pub const AUTOMATABLE: Self = Self(1);
    /// The host shows the value but does not set it. This version has no way to report a changing
    /// value from [`crate::Plugin::process`].
    pub const READ_ONLY: Self = Self(2);
    /// Not shown in generic editors.
    pub const HIDDEN: Self = Self(4);
    /// The bypass switch (one per plug-in; the wrapper adds it).
    pub const BYPASS: Self = Self(8);

    /// Whether every flag of `other` is set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// The union of both flag sets.
    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// These flags without `other`.
    #[must_use]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

/// One parameter declaration.
///
/// ```
/// use hyperion_plugin_sdk::ParamInfo;
///
/// let cutoff = ParamInfo::continuous("cutoff", "Cutoff", 20.0, 20_000.0, 1_000.0)
///     .unit("Hz")
///     .skew(3.0)
///     .decimals(0);
/// assert_eq!(cutoff.format(440.0), "440 Hz");
/// assert_eq!(cutoff.parse("440 Hz"), Some(440.0));
/// ```
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ParamInfo {
    /// The stable key (`"gain"`): its hash is the id hosts save; never rename it.
    pub key: &'static str,
    /// The display name.
    pub name: &'static str,
    /// A short name for narrow displays (empty: the name).
    pub short_name: &'static str,
    /// The unit shown after the value (`"dB"`).
    pub unit: &'static str,
    /// The value mapping.
    pub kind: ParamKind,
    /// The default plain value.
    pub default: f64,
    /// Digits after the point when a continuous value is shown.
    pub decimals: u8,
    /// Flags.
    pub flags: ParamFlags,
    /// An explicit id instead of the key hash (for ports of plug-ins with saved automation).
    pub id: Option<u32>,
}

impl ParamInfo {
    fn base(key: &'static str, name: &'static str, kind: ParamKind, default: f64) -> Self {
        Self {
            key,
            name,
            short_name: "",
            unit: "",
            kind,
            default,
            decimals: 2,
            flags: ParamFlags::AUTOMATABLE,
            id: None,
        }
    }

    /// A linear continuous parameter.
    #[must_use]
    pub fn continuous(
        key: &'static str,
        name: &'static str,
        min: f64,
        max: f64,
        default: f64,
    ) -> Self {
        Self::base(
            key,
            name,
            ParamKind::Continuous {
                min,
                max,
                skew: 1.0,
            },
            default,
        )
    }

    /// A whole-number parameter.
    #[must_use]
    pub fn stepped(
        key: &'static str,
        name: &'static str,
        min: i32,
        max: i32,
        default: i32,
    ) -> Self {
        Self::base(
            key,
            name,
            ParamKind::Stepped { min, max },
            f64::from(default),
        )
    }

    /// An on/off parameter.
    #[must_use]
    pub fn toggle(key: &'static str, name: &'static str, default: bool) -> Self {
        Self::base(
            key,
            name,
            ParamKind::Toggle,
            if default { 1.0 } else { 0.0 },
        )
    }

    /// A list parameter.
    #[must_use]
    pub fn choice(
        key: &'static str,
        name: &'static str,
        choices: &'static [&'static str],
        default: usize,
    ) -> Self {
        Self::base(key, name, ParamKind::Choice(choices), default as f64)
    }

    /// Sets the unit text.
    #[must_use]
    pub fn unit(mut self, unit: &'static str) -> Self {
        self.unit = unit;
        self
    }

    /// Sets the short name.
    #[must_use]
    pub fn short_name(mut self, short_name: &'static str) -> Self {
        self.short_name = short_name;
        self
    }

    /// Sets the shown decimals of a continuous value.
    #[must_use]
    pub fn decimals(mut self, decimals: u8) -> Self {
        self.decimals = decimals;
        self
    }

    /// Sets the curve exponent of a continuous parameter (ignored for other kinds).
    #[must_use]
    pub fn skew(mut self, skew: f64) -> Self {
        if let ParamKind::Continuous { min, max, .. } = self.kind {
            self.kind = ParamKind::Continuous { min, max, skew };
        }
        self
    }

    /// Uses `id` instead of the key hash.
    #[must_use]
    pub fn id(mut self, id: u32) -> Self {
        self.id = Some(id);
        self
    }

    /// Adds flags.
    #[must_use]
    pub fn flags(mut self, flags: ParamFlags) -> Self {
        self.flags = self.flags.with(flags);
        self
    }

    /// Makes the parameter not automatable.
    #[must_use]
    pub fn not_automatable(mut self) -> Self {
        self.flags = self.flags.without(ParamFlags::AUTOMATABLE);
        self
    }

    /// The id hosts see.
    #[must_use]
    pub fn param_id(&self) -> u32 {
        self.id.unwrap_or_else(|| stable_id(self.key))
    }

    /// The number of steps for hosts (0: continuous).
    #[must_use]
    pub fn step_count(&self) -> i32 {
        match self.kind {
            ParamKind::Continuous { .. } => 0,
            ParamKind::Stepped { min, max } => max.saturating_sub(min).max(1),
            ParamKind::Toggle => 1,
            ParamKind::Choice(c) => {
                i32::try_from(c.len().saturating_sub(1).max(1)).unwrap_or(i32::MAX)
            }
        }
    }

    /// Whether the range is usable: finite limits, the higher one above the lower one, a positive
    /// curve, at least one choice.
    pub(crate) fn has_valid_range(&self) -> bool {
        match self.kind {
            ParamKind::Continuous { min, max, skew } => {
                min.is_finite() && max.is_finite() && min < max && skew.is_finite() && skew > 0.0
            }
            ParamKind::Stepped { min, max } => min < max,
            ParamKind::Toggle => true,
            ParamKind::Choice(c) => !c.is_empty(),
        }
    }

    /// Whether the default lies inside the range.
    pub(crate) fn has_valid_default(&self) -> bool {
        let (min, max) = self.range();
        (min..=max).contains(&self.default)
    }

    fn range(&self) -> (f64, f64) {
        match self.kind {
            ParamKind::Continuous { min, max, .. } => (min, max),
            ParamKind::Stepped { min, max } => (f64::from(min), f64::from(max)),
            ParamKind::Toggle => (0.0, 1.0),
            ParamKind::Choice(c) => (0.0, c.len().saturating_sub(1) as f64),
        }
    }

    /// The plain value of a normalized one (clamped to `0..=1`; stepped kinds round).
    #[must_use]
    pub fn to_plain(&self, normalized: f64) -> f64 {
        let n = if normalized.is_nan() {
            0.0
        } else {
            normalized.clamp(0.0, 1.0)
        };
        let (min, max) = self.range();
        match self.kind {
            ParamKind::Continuous { skew, .. } => {
                let shaped = if skew > 0.0 && (skew - 1.0).abs() > f64::EPSILON {
                    n.powf(skew)
                } else {
                    n
                };
                min + (max - min) * shaped
            }
            _ => (min + (max - min) * n).round(),
        }
    }

    /// The normalized value of a plain one (clamped to the range).
    #[must_use]
    pub fn to_normalized(&self, plain: f64) -> f64 {
        let (min, max) = self.range();
        if max.partial_cmp(&min) != Some(std::cmp::Ordering::Greater) || plain.is_nan() {
            return 0.0;
        }
        let plain = plain.clamp(min, max);
        let plain = match self.kind {
            ParamKind::Continuous { .. } => plain,
            _ => plain.round(),
        };
        let n = (plain - min) / (max - min);
        match self.kind {
            ParamKind::Continuous { skew, .. }
                if skew > 0.0 && (skew - 1.0).abs() > f64::EPSILON =>
            {
                n.powf(1.0 / skew)
            }
            _ => n,
        }
    }

    /// The display text of a plain value (with the unit).
    #[must_use]
    pub fn format(&self, plain: f64) -> String {
        let text = match self.kind {
            ParamKind::Continuous { .. } => format!("{plain:.*}", usize::from(self.decimals)),
            ParamKind::Stepped { .. } => format!("{}", plain.round()),
            ParamKind::Toggle => (if plain >= 0.5 { "On" } else { "Off" }).to_owned(),
            ParamKind::Choice(c) => c
                .iter()
                .enumerate()
                .find(|(i, _)| (*i as f64 - plain).abs() < 0.5)
                .map_or("", |(_, name)| *name)
                .to_owned(),
        };
        if self.unit.is_empty() || matches!(self.kind, ParamKind::Toggle | ParamKind::Choice(_)) {
            text
        } else {
            format!("{text} {}", self.unit)
        }
    }

    /// The plain value of display text: a number (an optional unit after it), `On`/`Off` for a
    /// toggle, a choice name or index. `None` when the text is not a value.
    #[must_use]
    pub fn parse(&self, text: &str) -> Option<f64> {
        let text = text.trim();
        let number = || {
            let bare = text.strip_suffix(self.unit).unwrap_or(text).trim();
            bare.parse::<f64>().ok().filter(|v| v.is_finite())
        };
        let (min, max) = self.range();
        // Not `f64::clamp`: that panics for a range declared the wrong way round.
        let limit = |v: f64| v.max(min).min(max);
        match self.kind {
            ParamKind::Toggle => match text.to_ascii_lowercase().as_str() {
                "on" | "1" | "true" | "yes" => Some(1.0),
                "off" | "0" | "false" | "no" => Some(0.0),
                _ => None,
            },
            ParamKind::Choice(c) => c
                .iter()
                .position(|name| name.eq_ignore_ascii_case(text))
                .map(|i| i as f64)
                .or_else(|| number().map(|v| limit(v.round()))),
            ParamKind::Stepped { .. } => number().map(|v| limit(v.round())),
            ParamKind::Continuous { .. } => number().map(limit),
        }
    }
}

/// Why a parameter list is not a valid table.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParamTableError {
    /// Two parameters share a key.
    DuplicateKey(&'static str),
    /// Two parameters share an id (a hash collision or a repeated explicit id).
    DuplicateId {
        /// The first key.
        first: &'static str,
        /// The second key.
        second: &'static str,
        /// The shared id.
        id: u32,
    },
    /// An id is in a reserved range (the MIDI mapping range or the VST3 top bit).
    ReservedId(&'static str),
    /// More than one parameter has the bypass flag.
    SeveralBypass,
}

impl fmt::Display for ParamTableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateKey(k) => write!(f, "parameter key {k:?} is used twice"),
            Self::DuplicateId { first, second, id } => {
                write!(f, "parameters {first:?} and {second:?} share id {id}")
            }
            Self::ReservedId(k) => write!(
                f,
                "parameter {k:?} has a reserved id (0x7FFF_0000 and up: MIDI mapping, top bit: VST3)"
            ),
            Self::SeveralBypass => write!(f, "more than one bypass parameter"),
        }
    }
}

impl std::error::Error for ParamTableError {}

/// The checked parameter list of a plug-in, with id lookups.
#[derive(Debug, Clone, PartialEq)]
pub struct ParamTable {
    params: Vec<ParamInfo>,
    ids: Vec<u32>,
}

impl ParamTable {
    /// Checks `params`: unique keys, unique ids, no reserved ids, at most one bypass.
    ///
    /// # Errors
    /// The first problem found.
    pub fn new(params: Vec<ParamInfo>) -> Result<Self, ParamTableError> {
        let ids: Vec<u32> = params.iter().map(ParamInfo::param_id).collect();
        for (i, p) in params.iter().enumerate() {
            if p.param_id() >= crate::events::MIDI_BASE {
                return Err(ParamTableError::ReservedId(p.key));
            }
            for (j, q) in params.iter().enumerate().take(i) {
                if p.key == q.key {
                    return Err(ParamTableError::DuplicateKey(p.key));
                }
                if ids[i] == ids[j] {
                    return Err(ParamTableError::DuplicateId {
                        first: q.key,
                        second: p.key,
                        id: ids[i],
                    });
                }
            }
        }
        if params
            .iter()
            .filter(|p| p.flags.contains(ParamFlags::BYPASS))
            .count()
            > 1
        {
            return Err(ParamTableError::SeveralBypass);
        }
        Ok(Self { params, ids })
    }

    /// The number of parameters.
    #[must_use]
    pub fn len(&self) -> usize {
        self.params.len()
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.params.is_empty()
    }

    /// The parameter at `index`.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&ParamInfo> {
        self.params.get(index)
    }

    /// The parameters in order.
    #[must_use]
    pub fn as_slice(&self) -> &[ParamInfo] {
        &self.params
    }

    /// The id of the parameter at `index`.
    #[must_use]
    pub fn id(&self, index: usize) -> Option<u32> {
        self.ids.get(index).copied()
    }

    /// The index of the parameter with `id`.
    #[must_use]
    pub fn index_of_id(&self, id: u32) -> Option<usize> {
        self.ids.iter().position(|&i| i == id)
    }

    /// The index of the parameter with `key`.
    #[must_use]
    pub fn index_of_key(&self, key: &str) -> Option<usize> {
        self.params.iter().position(|p| p.key == key)
    }

    /// The index of the bypass parameter.
    #[must_use]
    pub fn bypass_index(&self) -> Option<usize> {
        self.params
            .iter()
            .position(|p| p.flags.contains(ParamFlags::BYPASS))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp, reason = "exact expected values")]
    use super::*;

    #[test]
    fn stable_ids_are_fnv1a_without_the_top_bit() {
        // FNV-1a("a") = 0xE40C292C.
        assert_eq!(stable_id("a"), 0xE40C_292C & 0x7FFF_FFFF);
        assert_eq!(stable_id("gain"), stable_id("gain"));
        assert_ne!(stable_id("gain"), stable_id("mix"));
    }

    #[test]
    fn mapping_round_trips_and_clamps() {
        let p = ParamInfo::continuous("g", "Gain", -60.0, 12.0, 0.0)
            .unit("dB")
            .decimals(1);
        assert_eq!(p.to_plain(0.0), -60.0);
        assert_eq!(p.to_plain(1.0), 12.0);
        assert_eq!(p.to_plain(2.0), 12.0);
        assert_eq!(p.to_normalized(-24.0), 0.5);
        assert_eq!(p.format(-6.0), "-6.0 dB");
        assert_eq!(p.parse("-6 dB"), Some(-6.0));
        assert_eq!(p.parse("100"), Some(12.0));
        assert_eq!(p.parse("loud"), None);
        let s = ParamInfo::continuous("f", "Freq", 0.0, 100.0, 0.0).skew(2.0);
        assert!((s.to_normalized(s.to_plain(0.3)) - 0.3).abs() < 1e-12);
        assert_eq!(s.to_plain(0.5), 25.0);
    }

    #[test]
    fn a_wrong_range_does_not_panic() {
        for (min, max) in [(1.0, 0.0), (0.0, 0.0), (f64::NAN, 1.0), (0.0, f64::NAN)] {
            let p = ParamInfo::continuous("x", "X", min, max, 0.5);
            assert!(!p.has_valid_range());
            assert_eq!(p.to_normalized(0.5), 0.0);
            let _ = (p.to_plain(0.5), p.parse("0.5"), p.format(0.5));
        }
        let none = ParamInfo::choice("c", "C", &[], 0);
        assert!(!none.has_valid_range());
        assert_eq!(none.format(0.0), "");
        assert_eq!(none.parse("2"), Some(0.0));
    }

    #[test]
    fn discrete_kinds_round_and_name() {
        let t = ParamInfo::toggle("t", "On", false);
        assert_eq!(
            (t.step_count(), t.to_plain(0.6), t.format(1.0)),
            (1, 1.0, "On".to_owned())
        );
        assert_eq!(t.parse("off"), Some(0.0));
        let c = ParamInfo::choice("c", "Mode", &["Low", "Mid", "High"], 1);
        assert_eq!(c.step_count(), 2);
        assert_eq!(c.to_normalized(1.0), 0.5);
        assert_eq!(c.format(2.0), "High");
        assert_eq!(c.parse("mid"), Some(1.0));
        assert_eq!(c.parse("2"), Some(2.0));
        let s = ParamInfo::stepped("s", "Voices", 1, 8, 4);
        assert_eq!((s.step_count(), s.to_plain(0.5)), (7, 5.0));
    }

    #[test]
    fn tables_reject_duplicates_and_reserved_ids() {
        let a = || ParamInfo::toggle("a", "A", false);
        assert_eq!(
            ParamTable::new(vec![a(), a()]),
            Err(ParamTableError::DuplicateKey("a"))
        );
        let clash = ParamInfo::toggle("b", "B", false).id(stable_id("a"));
        assert!(matches!(
            ParamTable::new(vec![a(), clash]),
            Err(ParamTableError::DuplicateId { .. })
        ));
        let reserved = ParamInfo::toggle("b", "B", false).id(0x8000_0001);
        assert_eq!(
            ParamTable::new(vec![reserved]),
            Err(ParamTableError::ReservedId("b"))
        );
        let table = ParamTable::new(vec![a(), ParamInfo::toggle("b", "B", false).id(7)])
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(table.index_of_id(7), Some(1));
        assert_eq!(table.index_of_key("a"), Some(0));
    }
}
