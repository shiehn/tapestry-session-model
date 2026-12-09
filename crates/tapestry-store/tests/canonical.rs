//! Canonical JSON. These tests check:
//! - round trips, and that the same value always gives the same bytes;
//! - keys in code-point order;
//! - -0.0 written as `0.0`, and integers limited to 64 bits;
//! - NaN and infinity refused;
//! - a seeded property test over random values;
//! - that the manifest and canonical named files are canonical on disk.

mod common;

use common::*;
use tapestry_store::Manifest;
use tapestry_store::canonical::{self, Finite, Int, ParseError, Value};
use tapestry_store::sim::SimIo;

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }
}

const CHARS: &[char] = &[
    'a', 'Z', '0', ' ', '"', '\\', '/', '\n', '\t', '\u{0}', '\u{1f}', '\u{7f}', 'é', '\u{2028}',
    '\u{ff3a}', '🎵',
];

fn gen_string(rng: &mut Rng) -> String {
    (0..rng.below(6))
        .map(|_| CHARS[rng.below(CHARS.len() as u64) as usize])
        .collect()
}

fn gen_float(rng: &mut Rng) -> Value {
    loop {
        let x = match rng.below(3) {
            0 => f64::from_bits(rng.next_u64()),
            1 => (rng.below(2001) as f64 - 1000.0) / 8.0,
            _ => rng.below(1_000_000) as f64 * 10f64.powi(rng.below(60) as i32 - 30),
        };
        if let Some(v) = Value::float(x) {
            return v;
        }
    }
}

fn gen_int(rng: &mut Rng) -> Value {
    let raw = rng.next_u64();
    match rng.below(3) {
        0 => Value::from(raw),
        1 => Value::from(raw as i64),
        _ => Value::from(rng.below(100)),
    }
}

fn gen_value(rng: &mut Rng, depth: u32) -> Value {
    let kinds = if depth >= 3 { 5 } else { 7 };
    match rng.below(kinds) {
        0 => Value::Null,
        1 => Value::Bool(rng.below(2) == 0),
        2 => gen_int(rng),
        3 => gen_float(rng),
        4 => Value::String(gen_string(rng)),
        5 => Value::Array(
            (0..rng.below(4))
                .map(|_| gen_value(rng, depth + 1))
                .collect(),
        ),
        _ => Value::object(
            (0..rng.below(4))
                .map(|_| (gen_string(rng), gen_value(rng, depth + 1)))
                .collect::<Vec<_>>(),
        ),
    }
}

#[test]
fn random_values_round_trip_and_are_canonical() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for i in 0..2_000 {
        let v = gen_value(&mut rng, 0);
        let bytes = canonical::to_vec(&v);
        assert!(canonical::is_canonical(&bytes), "value {i}: {v:?}");
        let back = canonical::from_slice(&bytes).unwrap_or_else(|e| panic!("value {i}: {e}"));
        assert_eq!(back, v, "value {i}");
        assert_eq!(canonical::to_vec(&back), bytes, "value {i}: not stable");
    }
}

#[test]
fn random_floats_round_trip_bit_for_bit() {
    let mut rng = Rng(42);
    for _ in 0..5_000 {
        let v = gen_float(&mut rng);
        let text = canonical::to_string(&v);
        let back = canonical::from_slice(text.as_bytes()).unwrap();
        let (a, b) = (v.as_f64().unwrap(), back.as_f64().unwrap());
        assert_eq!(a.to_bits(), b.to_bits(), "{text}");
        assert!(text.contains('.') || text.contains('e'), "{text}");
    }
}

#[test]
fn non_canonical_input_becomes_canonical() {
    let input = br#"{"b":[1,2.50,true],"a":{"z":null,"y":"\u00e9\/"}}"#;
    let v = canonical::from_slice(input).unwrap();
    assert!(!canonical::is_canonical(input));
    assert_eq!(
        canonical::to_string(&v),
        "{\n  \"a\": {\n    \"y\": \"é/\",\n    \"z\": null\n  },\n  \"b\": [\n    1,\n    2.5,\n    true\n  ]\n}\n"
    );
    let reordered = br#"{ "a" : { "y" : "\u00e9/", "z" : null }, "b" : [ 1, 25e-1, true ] }"#;
    assert_eq!(
        canonical::to_vec(&canonical::from_slice(reordered).unwrap()),
        canonical::to_vec(&v),
        "the same value gives the same bytes"
    );
}

#[test]
fn keys_sort_by_code_point_not_utf16() {
    // In UTF-16 order, U+1F3B5 (a surrogate pair from D83C) would come
    // before U+FF3A.
    let keys = ["\u{1F3B5}", "\u{FF3A}", "z", "\u{e9}", "Z", ""];
    let v = Value::object(keys.iter().map(|k| (*k, Value::Null)));
    let text = canonical::to_string(&v);
    let pos = |k: &str| text.find(&format!("\"{k}\": ")).unwrap();
    let order = ["", "Z", "z", "\u{e9}", "\u{FF3A}", "\u{1F3B5}"];
    assert!(order.windows(2).all(|w| pos(w[0]) < pos(w[1])), "{text}");
}

#[test]
fn numbers() {
    // -0.0 is written 0.0, and parses back as +0.0.
    assert_eq!(
        Finite::new(-0.0).map(Finite::get).map(f64::to_bits),
        Some(0)
    );
    assert_eq!(canonical::to_string(&Value::float(-0.0).unwrap()), "0.0\n");
    let back = canonical::from_slice(b"-0.0").unwrap();
    assert_eq!(back.as_f64().map(f64::to_bits), Some(0.0f64.to_bits()));

    // Integers and floats stay distinct.
    assert_ne!(
        canonical::from_slice(b"1").unwrap(),
        canonical::from_slice(b"1.0").unwrap()
    );
    assert_eq!(canonical::to_string(&Value::float(1.0).unwrap()), "1.0\n");

    // Forms at the boundaries.
    for (x, text) in [
        (1e21, "1e21\n"),
        (1e-7, "1e-7\n"),
        (1.23e-7, "1.23e-7\n"),
        (1e-6, "0.000001\n"),
        (-2.5, "-2.5\n"),
    ] {
        assert_eq!(canonical::to_string(&Value::float(x).unwrap()), text);
    }

    // 64-bit integer range.
    assert!(Value::int(Int::HIGHEST).is_some());
    assert!(Value::int(Int::HIGHEST + 1).is_none());
    assert!(Value::int(Int::LOWEST - 1).is_none());
    assert_eq!(
        canonical::from_slice(b"-9223372036854775808")
            .unwrap()
            .as_i64(),
        Some(i64::MIN)
    );
    assert_eq!(
        canonical::from_slice(b"-9223372036854775809"),
        Err(ParseError::IntOutOfRange)
    );

    // NaN and infinity have no form.
    assert!(Value::float(f64::NAN).is_none());
    assert!(Value::float(f64::INFINITY).is_none());
    assert!(canonical::from_slice(b"NaN").is_err());
    assert_eq!(
        canonical::from_slice(b"1e400"),
        Err(ParseError::FloatOutOfRange)
    );
}

#[test]
fn files_on_disk_are_canonical() {
    let io = SimIo::default();
    let mut s = create(&io);
    let doc = Value::object([
        ("gain", Value::float(-0.0).unwrap()),
        ("name", Value::from("Take 1 🎵")),
        (
            "tracks",
            Value::Array(vec![Value::from(1u64), Value::from(-2i64)]),
        ),
    ]);
    commit(&mut s, |c| {
        c.write_canonical(fp("session.json"), &doc).unwrap();
    });
    let bytes = s.read_file(&fp("session.json")).unwrap();
    assert_eq!(bytes, canonical::to_vec(&doc));
    assert_eq!(canonical::from_slice(&bytes).unwrap(), doc);
    s.close().unwrap();

    let manifest = io.raw_read(".tapestry/manifest.json").unwrap();
    assert!(canonical::is_canonical(&manifest));
    let parsed = Manifest::from_bytes(&manifest).unwrap();
    assert_eq!(parsed.to_bytes(), manifest);
}

#[cfg(feature = "serde")]
#[test]
fn serde_values_follow_the_same_rules() {
    use std::collections::BTreeMap;
    use tapestry_store::canonical::CanonError;

    let mut m = BTreeMap::new();
    m.insert("gain".to_owned(), f64::NAN);
    assert_eq!(canonical::to_vec_serde(&m), Err(CanonError::NonFinite));
    m.insert("gain".to_owned(), -0.0);
    assert_eq!(
        canonical::to_vec_serde(&m).unwrap(),
        b"{\n  \"gain\": 0.0\n}\n".to_vec()
    );
    let dup: Result<BTreeMap<String, u32>, _> = canonical::from_slice_serde(br#"{"a":1,"a":2}"#);
    assert!(dup.is_err());
}
