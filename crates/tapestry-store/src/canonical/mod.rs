//! Canonical JSON: the same value always gives the same bytes.
//!
//! The format is RFC 8785 (JCS) with indentation added and number types kept:
//!
//! - **Keys** are sorted by code point, with 2-space indentation, one member
//!   per line, and exactly one final newline.
//! - **Integers** are limited to the range -2^63 to 2^64-1.
//! - **Floats** are finite and written in the shortest round-trip form; -0.0
//!   is written `0.0`. A float always contains `.` or `e`, so it parses back
//!   as a float.
//!
//! [`from_slice`] accepts any RFC 8259 JSON except duplicate keys,
//! out-of-range numbers and lone surrogates. [`is_canonical`] checks that
//! bytes are exactly what [`to_vec`] would write.

mod parse;
#[cfg(feature = "serde")]
mod ser;

use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Write as _;

pub use parse::from_slice;

/// A JSON value whose numbers are already valid for canonical output.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// `null`.
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// An integer from -2^63 to 2^64-1.
    Int(Int),
    /// A finite float.
    Float(Finite),
    /// A string.
    String(String),
    /// An array.
    Array(Vec<Value>),
    /// An object. Keys are kept sorted by code point.
    Object(BTreeMap<String, Value>),
}

/// An integer in the canonical range: -2^63 to 2^64-1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Int(i128);

impl Int {
    /// The lowest allowed value, -2^63.
    pub const LOWEST: i128 = i64::MIN as i128;
    /// The highest allowed value, 2^64-1.
    pub const HIGHEST: i128 = u64::MAX as i128;

    /// Returns `None` if `v` is out of range.
    pub fn new(v: i128) -> Option<Self> {
        (Self::LOWEST..=Self::HIGHEST)
            .contains(&v)
            .then_some(Self(v))
    }

    /// The value.
    pub fn get(self) -> i128 {
        self.0
    }

    /// The value as a `u64`, if it fits.
    pub fn as_u64(self) -> Option<u64> {
        u64::try_from(self.0).ok()
    }

    /// The value as an `i64`, if it fits.
    pub fn as_i64(self) -> Option<i64> {
        i64::try_from(self.0).ok()
    }
}

impl From<u64> for Int {
    fn from(v: u64) -> Self {
        Self(i128::from(v))
    }
}

impl From<i64> for Int {
    fn from(v: i64) -> Self {
        Self(i128::from(v))
    }
}

impl From<u32> for Int {
    fn from(v: u32) -> Self {
        Self(i128::from(v))
    }
}

impl From<i32> for Int {
    fn from(v: i32) -> Self {
        Self(i128::from(v))
    }
}

/// An `f64` that is never NaN or infinite. -0.0 is normalised to 0.0.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Finite(f64);

impl Finite {
    /// Returns `None` for NaN and the infinities.
    pub fn new(x: f64) -> Option<Self> {
        if !x.is_finite() {
            return None;
        }
        Some(Self(if x == 0.0 { 0.0 } else { x }))
    }

    /// The value.
    pub fn get(self) -> f64 {
        self.0
    }
}

/// An error building a canonical value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CanonError {
    /// A float was NaN or infinite.
    NonFinite,
    /// An integer was outside -2^63 to 2^64-1.
    IntOutOfRange,
    /// An error reported by a `serde` implementation, or a value with no
    /// canonical form, such as a map key that is not a string.
    Serde(String),
}

impl fmt::Display for CanonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonFinite => write!(f, "NaN and infinity have no canonical JSON form"),
            Self::IntOutOfRange => write!(f, "integer outside -2^63..=2^64-1"),
            Self::Serde(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for CanonError {}

/// An error parsing JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// The input is not valid JSON, or not valid UTF-8.
    Syntax {
        /// The byte offset where parsing failed.
        offset: usize,
    },
    /// An object has the same key twice.
    DuplicateKey(String),
    /// An integer is outside -2^63 to 2^64-1.
    IntOutOfRange,
    /// A float overflows to infinity.
    FloatOutOfRange,
    /// A `\u` escape names half of a surrogate pair.
    LoneSurrogate,
    /// Arrays and objects are nested more than 256 deep.
    TooDeep,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax { offset } => write!(f, "JSON syntax error at byte {offset}"),
            Self::DuplicateKey(k) => write!(f, "duplicate key {k:?}"),
            Self::IntOutOfRange => write!(f, "integer outside -2^63..=2^64-1"),
            Self::FloatOutOfRange => write!(f, "float out of range"),
            Self::LoneSurrogate => write!(f, "lone UTF-16 surrogate"),
            Self::TooDeep => write!(f, "nesting too deep"),
        }
    }
}

impl std::error::Error for ParseError {}

impl Value {
    /// Builds an object from key and value pairs. A later duplicate key
    /// replaces an earlier one.
    pub fn object<K: Into<String>, I: IntoIterator<Item = (K, Value)>>(entries: I) -> Value {
        Value::Object(entries.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }

    /// A float value, or `None` for NaN and the infinities.
    pub fn float(x: f64) -> Option<Value> {
        Finite::new(x).map(Value::Float)
    }

    /// An integer value, or `None` if out of range.
    pub fn int(v: i128) -> Option<Value> {
        Int::new(v).map(Value::Int)
    }

    /// The member `key` of an object.
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Object(m) => m.get(key),
            _ => None,
        }
    }

    /// The string, if this is a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    /// The integer as a `u64`, if this is an integer that fits.
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Value::Int(i) => i.as_u64(),
            _ => None,
        }
    }

    /// The integer as an `i64`, if this is an integer that fits.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(i) => i.as_i64(),
            _ => None,
        }
    }

    /// The float, if this is a float.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Float(f) => Some(f.get()),
            _ => None,
        }
    }

    /// The boolean, if this is a boolean.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// The elements, if this is an array.
    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }

    /// The members, if this is an object.
    pub fn as_object(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Value::Object(m) => Some(m),
            _ => None,
        }
    }

    /// Whether this is `null`.
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Value::Bool(v)
    }
}

impl From<u64> for Value {
    fn from(v: u64) -> Self {
        Value::Int(Int::from(v))
    }
}

impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Value::Int(Int::from(v))
    }
}

impl From<u32> for Value {
    fn from(v: u32) -> Self {
        Value::Int(Int::from(v))
    }
}

impl From<i32> for Value {
    fn from(v: i32) -> Self {
        Value::Int(Int::from(v))
    }
}

impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Value::String(v.to_owned())
    }
}

impl From<String> for Value {
    fn from(v: String) -> Self {
        Value::String(v)
    }
}

impl From<Vec<Value>> for Value {
    fn from(v: Vec<Value>) -> Self {
        Value::Array(v)
    }
}

impl From<BTreeMap<String, Value>> for Value {
    fn from(v: BTreeMap<String, Value>) -> Self {
        Value::Object(v)
    }
}

impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(v: Option<T>) -> Self {
        v.map_or(Value::Null, Into::into)
    }
}

/// Writes `v` as canonical JSON text, ending in one newline.
pub fn to_string(v: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, v, 0);
    out.push('\n');
    out
}

/// Writes `v` as canonical JSON bytes, ending in one newline.
pub fn to_vec(v: &Value) -> Vec<u8> {
    to_string(v).into_bytes()
}

/// Whether `bytes` is exactly the canonical encoding of the value it holds.
pub fn is_canonical(bytes: &[u8]) -> bool {
    match from_slice(bytes) {
        Ok(v) => to_vec(&v) == bytes,
        Err(_) => false,
    }
}

/// Converts a `serde` value to a canonical [`Value`]. NaN and infinite
/// floats are refused, and map keys must be strings, integers or booleans.
#[cfg(feature = "serde")]
pub fn to_value<T: serde::Serialize + ?Sized>(v: &T) -> Result<Value, CanonError> {
    ser::to_value(v)
}

/// Writes a `serde` value as canonical JSON bytes.
#[cfg(feature = "serde")]
pub fn to_vec_serde<T: serde::Serialize + ?Sized>(v: &T) -> Result<Vec<u8>, CanonError> {
    Ok(to_vec(&ser::to_value(v)?))
}

/// Reads a `serde` value from JSON. The input is first checked with
/// [`from_slice`], so duplicate keys and out-of-range numbers are refused.
#[cfg(feature = "serde")]
pub fn from_slice_serde<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, CanonError> {
    from_slice(bytes).map_err(|e| CanonError::Serde(e.to_string()))?;
    serde_json::from_slice(bytes).map_err(|e| CanonError::Serde(e.to_string()))
}

fn write_indent(out: &mut String, level: usize) {
    for _ in 0..level {
        out.push_str("  ");
    }
}

fn write_value(out: &mut String, v: &Value, level: usize) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Int(i) => {
            let _ = write!(out, "{}", i.get());
        }
        Value::Float(f) => out.push_str(&format_float(f.get())),
        Value::String(s) => write_string(out, s),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                write_indent(out, level + 1);
                write_value(out, item, level + 1);
                if i + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            write_indent(out, level);
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            let n = map.len();
            for (i, (k, item)) in map.iter().enumerate() {
                write_indent(out, level + 1);
                write_string(out, k);
                out.push_str(": ");
                write_value(out, item, level + 1);
                if i + 1 < n {
                    out.push(',');
                }
                out.push('\n');
            }
            write_indent(out, level);
            out.push('}');
        }
    }
}

fn write_string(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Formats a finite float in the canonical form described in the module docs.
fn format_float(x: f64) -> String {
    if x == 0.0 {
        return "0.0".to_owned();
    }
    // `{:e}` prints the shortest digits that round-trip, as `d.ddde<exp>`.
    let sci = format!("{:e}", x.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((sci.as_str(), "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let n = digits.len() as i32;
    let mut s = String::with_capacity(digits.len() + 8);
    if x < 0.0 {
        s.push('-');
    }
    if (-6..=20).contains(&exp) {
        let point = exp + 1;
        if point <= 0 {
            s.push_str("0.");
            for _ in 0..(-point) {
                s.push('0');
            }
            s.push_str(&digits);
        } else if point >= n {
            s.push_str(&digits);
            for _ in 0..(point - n) {
                s.push('0');
            }
            s.push_str(".0");
        } else {
            let p = point as usize;
            s.push_str(&digits[..p]);
            s.push('.');
            s.push_str(&digits[p..]);
        }
    } else {
        s.push_str(&digits[..1]);
        if digits.len() > 1 {
            s.push('.');
            s.push_str(&digits[1..]);
        }
        let _ = write!(s, "e{exp}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(x: f64) -> String {
        format_float(x)
    }

    #[test]
    fn float_forms() {
        assert_eq!(f(0.0), "0.0");
        assert_eq!(f(3.0), "3.0");
        assert_eq!(f(0.25), "0.25");
        assert_eq!(f(-1.5), "-1.5");
        assert_eq!(f(123.0), "123.0");
        assert_eq!(f(1e-6), "0.000001");
        assert_eq!(f(1.5e-7), "1.5e-7");
        assert_eq!(f(1e21), "1e21");
        assert_eq!(f(1e20), "100000000000000000000.0");
        assert_eq!(f(0.1), "0.1");
        assert_eq!(
            Finite::new(-0.0).map(|x| f(x.get())),
            Some("0.0".to_owned())
        );
    }

    #[test]
    fn floats_round_trip_bit_for_bit() {
        for x in [
            0.1,
            1.0 / 3.0,
            5e-324,
            f64::MAX,
            f64::MIN_POSITIVE,
            1e-7,
            9.999e20,
            123456.789,
        ] {
            for v in [x, -x] {
                let text = f(v);
                let back: f64 = text.parse().unwrap();
                assert_eq!(back.to_bits(), v.to_bits(), "{text}");
                assert!(text.contains('.') || text.contains('e'), "{text}");
            }
        }
    }

    #[test]
    fn non_finite_refused() {
        assert!(Finite::new(f64::NAN).is_none());
        assert!(Finite::new(f64::INFINITY).is_none());
        assert!(Value::float(f64::NEG_INFINITY).is_none());
    }

    #[test]
    fn layout_and_key_order() {
        let v = Value::object([
            ("b", Value::from(1u64)),
            ("a", Value::Array(vec![Value::Null, Value::from(true)])),
            ("é", Value::object(Vec::<(String, Value)>::new())),
            ("Z", Value::Array(vec![])),
        ]);
        let text = to_string(&v);
        assert_eq!(
            text,
            "{\n  \"Z\": [],\n  \"a\": [\n    null,\n    true\n  ],\n  \"b\": 1,\n  \"é\": {}\n}\n"
        );
        assert!(is_canonical(text.as_bytes()));
        assert_eq!(from_slice(text.as_bytes()).unwrap(), v);
    }

    #[test]
    fn string_escapes() {
        let v = Value::from("q\"b\\n\n\u{1}/\u{7f}é");
        assert_eq!(to_string(&v), "\"q\\\"b\\\\n\\n\\u0001/\u{7f}é\"\n");
        assert_eq!(from_slice(to_string(&v).as_bytes()).unwrap(), v);
    }

    #[test]
    fn integer_range() {
        assert!(Int::new(Int::HIGHEST).is_some());
        assert!(Int::new(Int::HIGHEST + 1).is_none());
        assert!(Int::new(Int::LOWEST - 1).is_none());
        assert_eq!(
            from_slice(b"18446744073709551615").unwrap().as_u64(),
            Some(u64::MAX)
        );
        assert_eq!(
            from_slice(b"18446744073709551616"),
            Err(ParseError::IntOutOfRange)
        );
        assert_eq!(from_slice(b"-0").unwrap(), Value::from(0u64));
    }

    #[test]
    fn non_canonical_inputs_detected() {
        assert!(!is_canonical(b"{\"a\":1}"));
        assert!(!is_canonical(b"1.50\n"));
        assert!(is_canonical(b"1.5\n"));
        assert!(!is_canonical(b"1.5"));
    }
}
