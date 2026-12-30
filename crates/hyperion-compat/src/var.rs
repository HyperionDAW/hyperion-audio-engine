//! The dynamic value tree of older project files.
//!
//! [`Datum`] keeps the type distinctions that are observable in older files: `int` (32 bit),
//! `int64`, `double`, `bool`, string, array and ordered object; a missing property reads as
//! [`Datum::Nil`], which coerces to 0 / 0.0 / false / "" (this is how "unconditional reads" of
//! absent keys behave in the older loader).
//!
//! Conversions give what older versions read from the same file:
//! * `to_i32`: a double is cut toward zero, and one outside the range gives `i32::MIN` (what
//!   the x86 conversion yields); int64 keeps its low bits; bool is 0/1; a string gives its
//!   leading decimal integer (C `atoi`);
//! * `to_i64`: the same in 64 bit (C `_atoi64` for strings);
//! * `to_f64`: integers convert, strings use [`crate::numtext::scan_f64`];
//! * `to_bool`: numbers are `!= 0`, strings are true when their leading integer is not 0 or
//!   the trimmed text is `true` or `yes` (any case), nil, unset and arrays are false, objects are true;
//! * [`Datum::to_text_1x`]: integers in decimal, doubles as [`crate::number::spell_f64`]
//!   with no fixed precision, bools as `1`/`0`, nil as empty; an unset value and an array give
//!   the words `undefined` and `[Array]`, the texts older versions showed for them (pinned by the
//!   tests). No older file stores these two texts; they only matter where older versions compared
//!   values as text.
//!
//! Object property order is preserved and setting an existing property keeps its position,
//! which also makes the last of repeated JSON keys win.

use indexmap::IndexMap;

use crate::{number, numtext};

/// One value of an older project tree.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Datum {
    /// No value: JSON `null`, and what a missing member reads as.
    #[default]
    Nil,
    /// A value that was never set. The parser never makes one; as text it reads `undefined`.
    Unset,
    /// 32-bit integer.
    Int(i32),
    /// 64-bit integer (used when a parsed integer does not fit 32 bits).
    Long(i64),
    /// Double precision number.
    Double(f64),
    /// Boolean.
    Bool(bool),
    /// UTF-8 text.
    String(String),
    /// Array.
    Array(Vec<Datum>),
    /// Object with ordered properties.
    Object(Object),
}

static NIL: Datum = Datum::Nil;

/// An ordered property bag (a JSON object that keeps key order).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Object {
    properties: IndexMap<String, Datum>,
}

impl Object {
    /// An object without properties.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets a property: replaces an existing value in place or appends a new property.
    pub fn set(&mut self, name: impl Into<String>, value: impl Into<Datum>) -> &mut Self {
        self.properties.insert(name.into(), value.into());
        self
    }

    /// The property, or `None` when absent.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Datum> {
        self.properties.get(name)
    }

    /// The property for in-place modification, or `None` when absent.
    pub fn get_mut(&mut self, name: &str) -> Option<&mut Datum> {
        self.properties.get_mut(name)
    }

    /// Property values in order, for in-place modification.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut Datum> {
        self.properties.values_mut()
    }

    /// The member called `name`, or [`Datum::Nil`] when there is none.
    #[must_use]
    pub fn member(&self, name: &str) -> &Datum {
        self.properties.get(name).unwrap_or(&NIL)
    }

    /// Whether a member called `name` exists.
    #[must_use]
    pub fn has(&self, name: &str) -> bool {
        self.properties.contains_key(name)
    }

    /// Inserts or replaces a property so that it ends up at `index` (clamped to the end).
    /// Used to undo the removal of a property at its original position.
    pub fn set_at(&mut self, index: usize, name: impl Into<String>, value: impl Into<Datum>) {
        let index = index.min(self.properties.len());
        self.properties
            .shift_insert(index, name.into(), value.into());
    }

    /// Position of a property in the order, if present.
    #[must_use]
    pub fn index_of(&self, name: &str) -> Option<usize> {
        self.properties.get_index_of(name)
    }

    /// Removes a property, keeping the order of the others.
    pub fn remove(&mut self, name: &str) -> Option<Datum> {
        self.properties.shift_remove(name)
    }

    /// Number of properties.
    #[must_use]
    pub fn len(&self) -> usize {
        self.properties.len()
    }

    /// Whether there are no properties.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.properties.is_empty()
    }

    /// Properties in order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Datum)> {
        self.properties.iter().map(|(k, v)| (k.as_str(), v))
    }
}

impl<'a> IntoIterator for &'a Object {
    type Item = (&'a String, &'a Datum);
    type IntoIter = indexmap::map::Iter<'a, String, Datum>;

    fn into_iter(self) -> Self::IntoIter {
        self.properties.iter()
    }
}

impl From<Object> for Datum {
    fn from(value: Object) -> Self {
        Datum::Object(value)
    }
}
impl From<i32> for Datum {
    fn from(value: i32) -> Self {
        Datum::Int(value)
    }
}
impl From<i64> for Datum {
    fn from(value: i64) -> Self {
        Datum::Long(value)
    }
}
impl From<f64> for Datum {
    fn from(value: f64) -> Self {
        Datum::Double(value)
    }
}
impl From<bool> for Datum {
    fn from(value: bool) -> Self {
        Datum::Bool(value)
    }
}
impl From<&str> for Datum {
    fn from(value: &str) -> Self {
        Datum::String(value.to_owned())
    }
}
impl From<String> for Datum {
    fn from(value: String) -> Self {
        Datum::String(value)
    }
}
impl From<Vec<Datum>> for Datum {
    fn from(value: Vec<Datum>) -> Self {
        Datum::Array(value)
    }
}

/// C cast `(int) double` as compiled for x86-64: out of range and NaN give `i32::MIN`.
fn double_to_i32(value: f64) -> i32 {
    if value.is_nan() || value >= 2_147_483_648.0 || value <= -2_147_483_649.0 {
        i32::MIN
    } else {
        // In range after truncation: the cast cannot saturate.
        #[allow(clippy::cast_possible_truncation)]
        let truncated = value as i32;
        truncated
    }
}

/// C cast `(int64) double`: out of range and NaN give `i64::MIN`.
fn double_to_i64(value: f64) -> i64 {
    if value.is_nan()
        || !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&value)
    {
        i64::MIN
    } else {
        #[allow(clippy::cast_possible_truncation)]
        let truncated = value as i64;
        truncated
    }
}

impl Datum {
    /// An empty object.
    #[must_use]
    pub fn object() -> Self {
        Datum::Object(Object::new())
    }

    /// Whether this is [`Datum::Nil`].
    #[must_use]
    pub fn is_nil(&self) -> bool {
        matches!(self, Datum::Nil)
    }
    /// Whether this holds a 32-bit integer ([`Datum::Int`]).
    #[must_use]
    pub fn is_i32(&self) -> bool {
        matches!(self, Datum::Int(_))
    }
    /// Whether this holds a 64-bit integer ([`Datum::Long`]).
    #[must_use]
    pub fn is_i64(&self) -> bool {
        matches!(self, Datum::Long(_))
    }
    /// Whether this holds a floating number ([`Datum::Double`]).
    #[must_use]
    pub fn is_f64(&self) -> bool {
        matches!(self, Datum::Double(_))
    }
    /// Whether this holds a truth value ([`Datum::Bool`]).
    #[must_use]
    pub fn is_bool(&self) -> bool {
        matches!(self, Datum::Bool(_))
    }
    /// Whether this is a string.
    #[must_use]
    pub fn is_string(&self) -> bool {
        matches!(self, Datum::String(_))
    }
    /// Whether this is an array.
    #[must_use]
    pub fn is_array(&self) -> bool {
        matches!(self, Datum::Array(_))
    }
    /// Whether this is an object.
    #[must_use]
    pub fn is_object(&self) -> bool {
        matches!(self, Datum::Object(_))
    }

    /// The object, when this is one.
    #[must_use]
    pub fn as_object(&self) -> Option<&Object> {
        match self {
            Datum::Object(o) => Some(o),
            _ => None,
        }
    }

    /// The object, mutably.
    pub fn as_object_mut(&mut self) -> Option<&mut Object> {
        match self {
            Datum::Object(o) => Some(o),
            _ => None,
        }
    }

    /// The array, when this is one.
    #[must_use]
    pub fn as_array(&self) -> Option<&[Datum]> {
        match self {
            Datum::Array(a) => Some(a),
            _ => None,
        }
    }

    /// The array, mutably.
    pub fn as_array_mut(&mut self) -> Option<&mut Vec<Datum>> {
        match self {
            Datum::Array(a) => Some(a),
            _ => None,
        }
    }

    /// The string, when this is one.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Datum::String(s) => Some(s),
            _ => None,
        }
    }

    /// The member `name` of an object; [`Datum::Nil`] when it is missing or this is no object.
    #[must_use]
    pub fn member(&self, name: &str) -> &Datum {
        match self {
            Datum::Object(o) => o.member(name),
            _ => &NIL,
        }
    }

    /// Whether this is an object with a member called `name`.
    #[must_use]
    pub fn has_member(&self, name: &str) -> bool {
        self.as_object().is_some_and(|o| o.has(name))
    }

    /// Element `index` of an array: [`Datum::Nil`] when out of range or not an array.
    #[must_use]
    pub fn at(&self, index: usize) -> &Datum {
        match self {
            Datum::Array(a) => a.get(index).unwrap_or(&NIL),
            _ => &NIL,
        }
    }

    /// The value as a 32-bit integer, the way older versions converted it.
    #[must_use]
    pub fn to_i32(&self) -> i32 {
        match self {
            Datum::Int(v) => *v,
            // `(int) int64` truncates to the low 32 bits.
            #[allow(clippy::cast_possible_truncation)]
            Datum::Long(v) => *v as i32,
            Datum::Double(v) => double_to_i32(*v),
            Datum::Bool(v) => i32::from(*v),
            Datum::String(s) => numtext::leading_i32(s),
            Datum::Nil | Datum::Unset | Datum::Array(_) | Datum::Object(_) => 0,
        }
    }

    /// The value as a 64-bit integer, the way older versions converted it.
    #[must_use]
    pub fn to_i64(&self) -> i64 {
        match self {
            Datum::Int(v) => i64::from(*v),
            Datum::Long(v) => *v,
            Datum::Double(v) => double_to_i64(*v),
            Datum::Bool(v) => i64::from(*v),
            Datum::String(s) => numtext::leading_i64(s),
            Datum::Nil | Datum::Unset | Datum::Array(_) | Datum::Object(_) => 0,
        }
    }

    /// The value as a floating number, the way older versions converted it.
    #[must_use]
    pub fn to_f64(&self) -> f64 {
        match self {
            Datum::Int(v) => f64::from(*v),
            #[allow(clippy::cast_precision_loss)]
            Datum::Long(v) => *v as f64,
            Datum::Double(v) => *v,
            Datum::Bool(v) => f64::from(u8::from(*v)),
            Datum::String(s) => numtext::leading_f64(s),
            Datum::Nil | Datum::Unset | Datum::Array(_) | Datum::Object(_) => 0.0,
        }
    }

    /// The value as a truth value, the way older versions converted it: non-zero numbers, any
    /// object, and text that starts with a non-zero integer or reads "true" or "yes" (any case) are
    /// true.
    #[must_use]
    pub fn to_bool(&self) -> bool {
        match self {
            Datum::Int(v) => *v != 0,
            Datum::Long(v) => *v != 0,
            #[allow(clippy::float_cmp)]
            Datum::Double(v) => *v != 0.0,
            Datum::Bool(v) => *v,
            Datum::String(s) => {
                let trimmed = s.trim_matches(numtext::is_whitespace);
                numtext::leading_i32(s) != 0
                    || trimmed.eq_ignore_ascii_case("true")
                    || trimmed.eq_ignore_ascii_case("yes")
            }
            Datum::Object(_) => true,
            Datum::Nil | Datum::Unset | Datum::Array(_) => false,
        }
    }

    /// The value as text, the way older versions showed and compared it (see the module notes).
    #[must_use]
    pub fn to_text_1x(&self) -> String {
        match self {
            Datum::Nil => String::new(),
            Datum::Unset => "undefined".to_owned(),
            Datum::Int(v) => v.to_string(),
            Datum::Long(v) => v.to_string(),
            Datum::Double(v) => number::spell_f64(*v, 0),
            Datum::Bool(v) => if *v { "1" } else { "0" }.to_owned(),
            Datum::String(s) => s.clone(),
            Datum::Array(_) => "[Array]".to_owned(),
            // Older versions put a pointer value in this text; it never reaches a file.
            Datum::Object(_) => "Object".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp)]

    use super::*;

    #[test]
    fn void_coerces_to_defaults() {
        let v = Datum::Nil;
        assert_eq!(v.to_i32(), 0);
        assert_eq!(v.to_i64(), 0);
        assert_eq!(v.to_f64(), 0.0);
        assert!(!v.to_bool());
        assert_eq!(v.to_text_1x(), "");
        // Properties of non-objects and missing properties are void.
        assert!(Datum::Int(3).member("x").is_nil());
        assert!(Datum::object().member("x").is_nil());
        assert!(Datum::Array(vec![]).at(2).is_nil());
    }

    #[test]
    fn number_coercions() {
        assert_eq!(Datum::Double(2.9).to_i32(), 2);
        assert_eq!(Datum::Double(-2.9).to_i32(), -2);
        assert_eq!(Datum::Double(3e10).to_i32(), i32::MIN);
        assert_eq!(Datum::Double(f64::NAN).to_i32(), i32::MIN);
        assert_eq!(Datum::Double(3e10).to_i64(), 30_000_000_000);
        assert_eq!(Datum::Double(1e30).to_i64(), i64::MIN);
        assert_eq!(Datum::Long(0x1_0000_0005).to_i32(), 5);
        assert_eq!(Datum::Bool(true).to_i32(), 1);
        assert_eq!(Datum::Bool(true).to_f64(), 1.0);
        assert_eq!(Datum::Int(7).to_f64(), 7.0);
    }

    #[test]
    fn string_coercions() {
        assert_eq!(Datum::from("12abc").to_i32(), 12);
        assert_eq!(Datum::from("  -7").to_i64(), -7);
        assert_eq!(Datum::from("1.5e1").to_f64(), 15.0);
        assert!(Datum::from("1").to_bool());
        assert!(Datum::from(" TRUE ").to_bool());
        assert!(Datum::from("yes").to_bool());
        assert!(!Datum::from("no").to_bool());
        assert!(!Datum::from("0").to_bool());
        assert!(!Datum::from("").to_bool());
    }

    #[test]
    fn to_text_1x() {
        assert_eq!(Datum::Int(-4).to_text_1x(), "-4");
        assert_eq!(Datum::Long(1 << 40).to_text_1x(), "1099511627776");
        assert_eq!(Datum::Double(0.5).to_text_1x(), "0.5");
        assert_eq!(Datum::Double(3.0).to_text_1x(), "3.0");
        assert_eq!(Datum::Bool(true).to_text_1x(), "1");
        assert_eq!(Datum::Bool(false).to_text_1x(), "0");
        assert_eq!(Datum::Unset.to_text_1x(), "undefined");
        assert_eq!(Datum::Array(vec![]).to_text_1x(), "[Array]");
    }

    #[test]
    fn object_set_keeps_position_of_existing_keys() {
        let mut o = Object::new();
        o.set("a", 1).set("b", 2).set("c", 3);
        o.set("a", 10);
        let keys: Vec<&str> = o.iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["a", "b", "c"]);
        assert_eq!(o.member("a").to_i32(), 10);
        o.remove("b");
        let keys: Vec<&str> = o.iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["a", "c"]);
        assert!(o.has("a") && !o.has("b"));
    }

    #[test]
    fn type_predicates() {
        assert!(Datum::Int(1).is_i32());
        assert!(!Datum::Int(1).is_i64());
        assert!(Datum::Long(1).is_i64());
        assert!(Datum::Double(1.0).is_f64());
        assert!(!Datum::Int(1).is_f64());
        assert!(Datum::from("x").is_string());
        assert!(Datum::object().is_object());
    }
}
