//! A `serde` serializer that builds a canonical [`Value`], refusing NaN,
//! infinity and out-of-range integers.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use serde::Serialize;
use serde::ser;

use super::{CanonError, Finite, Int, Value};

impl ser::Error for CanonError {
    fn custom<T: std::fmt::Display>(msg: T) -> Self {
        CanonError::Serde(msg.to_string())
    }
}

/// Converts any `Serialize` value to a canonical [`Value`].
pub(super) fn to_value<T: Serialize + ?Sized>(v: &T) -> Result<Value, CanonError> {
    v.serialize(ValueSerializer)
}

struct ValueSerializer;

fn insert_unique(
    map: &mut BTreeMap<String, Value>,
    key: String,
    value: Value,
) -> Result<(), CanonError> {
    match map.entry(key) {
        Entry::Occupied(e) => Err(CanonError::Serde(format!("duplicate key {:?}", e.key()))),
        Entry::Vacant(e) => {
            e.insert(value);
            Ok(())
        }
    }
}

fn key_string(v: Value) -> Result<String, CanonError> {
    match v {
        Value::String(s) => Ok(s),
        Value::Int(i) => Ok(i.get().to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        _ => Err(CanonError::Serde("map key must be a string".into())),
    }
}

fn single(variant: &str, value: Value) -> Value {
    let mut m = BTreeMap::new();
    m.insert(variant.to_owned(), value);
    Value::Object(m)
}

impl ser::Serializer for ValueSerializer {
    type Ok = Value;
    type Error = CanonError;
    type SerializeSeq = SeqSer;
    type SerializeTuple = SeqSer;
    type SerializeTupleStruct = SeqSer;
    type SerializeTupleVariant = TupleVariantSer;
    type SerializeMap = MapSer;
    type SerializeStruct = MapSer;
    type SerializeStructVariant = StructVariantSer;

    fn serialize_bool(self, v: bool) -> Result<Value, CanonError> {
        Ok(Value::Bool(v))
    }
    fn serialize_i8(self, v: i8) -> Result<Value, CanonError> {
        Ok(Value::Int(Int::from(i64::from(v))))
    }
    fn serialize_i16(self, v: i16) -> Result<Value, CanonError> {
        Ok(Value::Int(Int::from(i64::from(v))))
    }
    fn serialize_i32(self, v: i32) -> Result<Value, CanonError> {
        Ok(Value::Int(Int::from(v)))
    }
    fn serialize_i64(self, v: i64) -> Result<Value, CanonError> {
        Ok(Value::Int(Int::from(v)))
    }
    fn serialize_i128(self, v: i128) -> Result<Value, CanonError> {
        Int::new(v).map(Value::Int).ok_or(CanonError::IntOutOfRange)
    }
    fn serialize_u8(self, v: u8) -> Result<Value, CanonError> {
        Ok(Value::Int(Int::from(u64::from(v))))
    }
    fn serialize_u16(self, v: u16) -> Result<Value, CanonError> {
        Ok(Value::Int(Int::from(u64::from(v))))
    }
    fn serialize_u32(self, v: u32) -> Result<Value, CanonError> {
        Ok(Value::Int(Int::from(v)))
    }
    fn serialize_u64(self, v: u64) -> Result<Value, CanonError> {
        Ok(Value::Int(Int::from(v)))
    }
    fn serialize_u128(self, v: u128) -> Result<Value, CanonError> {
        i128::try_from(v)
            .ok()
            .and_then(Int::new)
            .map(Value::Int)
            .ok_or(CanonError::IntOutOfRange)
    }
    fn serialize_f32(self, v: f32) -> Result<Value, CanonError> {
        self.serialize_f64(f64::from(v))
    }
    fn serialize_f64(self, v: f64) -> Result<Value, CanonError> {
        Finite::new(v)
            .map(Value::Float)
            .ok_or(CanonError::NonFinite)
    }
    fn serialize_char(self, v: char) -> Result<Value, CanonError> {
        Ok(Value::String(v.to_string()))
    }
    fn serialize_str(self, v: &str) -> Result<Value, CanonError> {
        Ok(Value::String(v.to_owned()))
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<Value, CanonError> {
        Ok(Value::Array(
            v.iter()
                .map(|b| Value::Int(Int::from(u64::from(*b))))
                .collect(),
        ))
    }
    fn serialize_none(self) -> Result<Value, CanonError> {
        Ok(Value::Null)
    }
    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<Value, CanonError> {
        value.serialize(self)
    }
    fn serialize_unit(self) -> Result<Value, CanonError> {
        Ok(Value::Null)
    }
    fn serialize_unit_struct(self, _name: &'static str) -> Result<Value, CanonError> {
        Ok(Value::Null)
    }
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
    ) -> Result<Value, CanonError> {
        Ok(Value::String(variant.to_owned()))
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<Value, CanonError> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<Value, CanonError> {
        Ok(single(variant, value.serialize(ValueSerializer)?))
    }
    fn serialize_seq(self, len: Option<usize>) -> Result<SeqSer, CanonError> {
        Ok(SeqSer {
            items: Vec::with_capacity(len.unwrap_or(0)),
        })
    }
    fn serialize_tuple(self, len: usize) -> Result<SeqSer, CanonError> {
        Ok(SeqSer {
            items: Vec::with_capacity(len),
        })
    }
    fn serialize_tuple_struct(self, _name: &'static str, len: usize) -> Result<SeqSer, CanonError> {
        Ok(SeqSer {
            items: Vec::with_capacity(len),
        })
    }
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<TupleVariantSer, CanonError> {
        Ok(TupleVariantSer {
            variant,
            items: Vec::with_capacity(len),
        })
    }
    fn serialize_map(self, _len: Option<usize>) -> Result<MapSer, CanonError> {
        Ok(MapSer {
            map: BTreeMap::new(),
            key: None,
        })
    }
    fn serialize_struct(self, _name: &'static str, _len: usize) -> Result<MapSer, CanonError> {
        Ok(MapSer {
            map: BTreeMap::new(),
            key: None,
        })
    }
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<StructVariantSer, CanonError> {
        Ok(StructVariantSer {
            variant,
            map: BTreeMap::new(),
        })
    }
}

struct SeqSer {
    items: Vec<Value>,
}

impl ser::SerializeSeq for SeqSer {
    type Ok = Value;
    type Error = CanonError;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), CanonError> {
        self.items.push(value.serialize(ValueSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<Value, CanonError> {
        Ok(Value::Array(self.items))
    }
}

impl ser::SerializeTuple for SeqSer {
    type Ok = Value;
    type Error = CanonError;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), CanonError> {
        self.items.push(value.serialize(ValueSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<Value, CanonError> {
        Ok(Value::Array(self.items))
    }
}

impl ser::SerializeTupleStruct for SeqSer {
    type Ok = Value;
    type Error = CanonError;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), CanonError> {
        self.items.push(value.serialize(ValueSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<Value, CanonError> {
        Ok(Value::Array(self.items))
    }
}

struct TupleVariantSer {
    variant: &'static str,
    items: Vec<Value>,
}

impl ser::SerializeTupleVariant for TupleVariantSer {
    type Ok = Value;
    type Error = CanonError;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), CanonError> {
        self.items.push(value.serialize(ValueSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<Value, CanonError> {
        Ok(single(self.variant, Value::Array(self.items)))
    }
}

struct MapSer {
    map: BTreeMap<String, Value>,
    key: Option<String>,
}

impl ser::SerializeMap for MapSer {
    type Ok = Value;
    type Error = CanonError;
    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), CanonError> {
        self.key = Some(key_string(key.serialize(ValueSerializer)?)?);
        Ok(())
    }
    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), CanonError> {
        let key = self
            .key
            .take()
            .ok_or_else(|| CanonError::Serde("map value without a key".into()))?;
        insert_unique(&mut self.map, key, value.serialize(ValueSerializer)?)
    }
    fn end(self) -> Result<Value, CanonError> {
        Ok(Value::Object(self.map))
    }
}

impl ser::SerializeStruct for MapSer {
    type Ok = Value;
    type Error = CanonError;
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), CanonError> {
        insert_unique(
            &mut self.map,
            key.to_owned(),
            value.serialize(ValueSerializer)?,
        )
    }
    fn end(self) -> Result<Value, CanonError> {
        Ok(Value::Object(self.map))
    }
}

struct StructVariantSer {
    variant: &'static str,
    map: BTreeMap<String, Value>,
}

impl ser::SerializeStructVariant for StructVariantSer {
    type Ok = Value;
    type Error = CanonError;
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), CanonError> {
        insert_unique(
            &mut self.map,
            key.to_owned(),
            value.serialize(ValueSerializer)?,
        )
    }
    fn end(self) -> Result<Value, CanonError> {
        Ok(single(self.variant, Value::Object(self.map)))
    }
}
