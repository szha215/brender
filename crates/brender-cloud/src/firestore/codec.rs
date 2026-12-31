use std::collections::BTreeMap;
use std::fmt::{self, Display};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{
        self, DeserializeOwned, DeserializeSeed, EnumAccess, IntoDeserializer, MapAccess,
        SeqAccess, VariantAccess, Visitor,
    },
    forward_to_deserialize_any,
};
use serde_json::{Map, Number, Value};

use super::{FirestoreError, records::IndexedRow};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FsDocument {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub fields: BTreeMap<String, Value>,
}

pub fn encode_row(row: IndexedRow) -> Result<BTreeMap<String, Value>, FirestoreError> {
    let mut fields = BTreeMap::new();
    fields.insert("kind".into(), fs_string(row.kind));
    fields.insert("key".into(), fs_string_owned(row.key));
    fields.insert("is_open".into(), fs_bool(row.is_open));
    if let Some(project) = row.project {
        fields.insert("project".into(), fs_string_owned(project));
    }
    if let Some(owner) = row.owner {
        fields.insert("owner".into(), fs_string_owned(owner));
    }
    if let Some(position) = row.position {
        fields.insert("position".into(), fs_int(position));
    }
    if let Some(day) = row.day {
        fields.insert("day".into(), fs_string_owned(day));
    }
    if let Some(due) = row.due {
        fields.insert("due".into(), fs_int(due));
    }
    fields.insert("body".into(), to_fs_value_owned(row.body)?);
    Ok(fields)
}

pub fn decode_body<R: DeserializeOwned>(doc: &FsDocument) -> Result<R, FirestoreError> {
    let raw = doc
        .fields
        .get("body")
        .ok_or_else(|| FirestoreError::Unavailable("missing body field".into()))?;
    R::deserialize(FsValueDeserializer { value: raw }).map_err(DecodeErr::into_fs_error)
}

#[must_use]
pub fn field_str<'a>(doc: &'a FsDocument, name: &str) -> Option<&'a str> {
    doc.fields
        .get(name)
        .and_then(|v| v.get("stringValue"))
        .and_then(Value::as_str)
}

#[must_use]
pub fn field_i64(doc: &FsDocument, name: &str) -> Option<i64> {
    let val = doc.fields.get(name)?.get("integerValue")?;
    val.as_i64()
        .or_else(|| val.as_str().and_then(|s| s.parse::<i64>().ok()))
}

#[must_use]
pub fn fs_string(value: &str) -> Value {
    fs_string_owned(value.to_owned())
}

fn fs_string_owned(value: String) -> Value {
    let mut map = Map::with_capacity(1);
    map.insert("stringValue".into(), Value::String(value));
    Value::Object(map)
}

#[must_use]
pub fn fs_bool(value: bool) -> Value {
    let mut map = Map::with_capacity(1);
    map.insert("booleanValue".into(), Value::Bool(value));
    Value::Object(map)
}

#[must_use]
pub fn fs_int(value: i64) -> Value {
    let mut map = Map::with_capacity(1);
    map.insert("integerValue".into(), Value::String(value.to_string()));
    Value::Object(map)
}

#[must_use]
pub fn fs_reference(doc_name: &str) -> Value {
    let mut map = Map::with_capacity(1);
    map.insert("referenceValue".into(), Value::String(doc_name.to_owned()));
    Value::Object(map)
}

pub fn to_fs_value(value: &Value) -> Result<Value, FirestoreError> {
    to_fs_value_owned(value.clone())
}

fn to_fs_value_owned(value: Value) -> Result<Value, FirestoreError> {
    let mut obj = Map::with_capacity(1);
    match value {
        Value::Null => {
            obj.insert("nullValue".into(), Value::Null);
        }
        Value::Bool(b) => {
            obj.insert("booleanValue".into(), Value::Bool(b));
        }
        Value::Number(num) => encode_number(&num, &mut obj)?,
        Value::String(s) => {
            obj.insert("stringValue".into(), Value::String(s));
        }
        Value::Array(items) => {
            let mut arr = Map::new();
            if !items.is_empty() {
                let mut encoded = Vec::with_capacity(items.len());
                for item in items {
                    encoded.push(to_fs_value_owned(item)?);
                }
                arr.insert("values".into(), Value::Array(encoded));
            }
            obj.insert("arrayValue".into(), Value::Object(arr));
        }
        Value::Object(fields) => {
            let mut map = Map::new();
            if !fields.is_empty() {
                let mut inner = Map::with_capacity(fields.len());
                for (k, v) in fields {
                    inner.insert(k, to_fs_value_owned(v)?);
                }
                map.insert("fields".into(), Value::Object(inner));
            }
            obj.insert("mapValue".into(), Value::Object(map));
        }
    }
    Ok(Value::Object(obj))
}

fn encode_number(num: &Number, obj: &mut Map<String, Value>) -> Result<(), FirestoreError> {
    if let Some(i) = num.as_i64() {
        obj.insert("integerValue".into(), Value::String(i.to_string()));
        return Ok(());
    }
    if let Some(u) = num.as_u64() {
        if let Ok(i) = i64::try_from(u) {
            obj.insert("integerValue".into(), Value::String(i.to_string()));
            return Ok(());
        }
        return Err(FirestoreError::Unavailable("integer overflow".into()));
    }
    if let Some(f) = num.as_f64() {
        let num = Number::from_f64(f)
            .ok_or_else(|| FirestoreError::Unavailable("non-finite float".into()))?;
        obj.insert("doubleValue".into(), Value::Number(num));
        return Ok(());
    }
    Err(FirestoreError::Unavailable("unsupported number".into()))
}

pub fn from_fs_value(value: &Value) -> Result<Value, FirestoreError> {
    Value::deserialize(FsValueDeserializer { value }).map_err(DecodeErr::into_fs_error)
}

#[derive(Debug)]
struct DecodeErr(String);

impl DecodeErr {
    fn new(msg: &str) -> Self {
        Self(msg.to_owned())
    }

    fn into_fs_error(self) -> FirestoreError {
        FirestoreError::Unavailable(self.0)
    }
}

impl Display for DecodeErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DecodeErr {}

impl de::Error for DecodeErr {
    fn custom<T: Display>(_msg: T) -> Self {
        Self("corrupt record body".into())
    }
}

enum FsDouble {
    I64(i64),
    U64(u64),
    F64(f64),
}

enum FsKind<'de> {
    Null,
    Bool(bool),
    Int(i64),
    Double(FsDouble),
    Str(&'de str),
    Array(&'de [Value]),
    Map(Option<&'de Map<String, Value>>),
}

fn inspect_fs_value(value: &Value) -> Result<FsKind<'_>, DecodeErr> {
    let obj = value
        .as_object()
        .ok_or_else(|| DecodeErr::new("expected Firestore value object"))?;
    if obj.len() != 1 {
        return Err(DecodeErr::new("expected single-field Firestore value"));
    }
    let Some((kind, inner)) = obj.iter().next() else {
        return Err(DecodeErr::new("empty Firestore value"));
    };
    match kind.as_str() {
        "nullValue" => {
            if inner.is_null() {
                Ok(FsKind::Null)
            } else {
                Err(DecodeErr::new("invalid nullValue"))
            }
        }
        "booleanValue" => inner
            .as_bool()
            .map(FsKind::Bool)
            .ok_or_else(|| DecodeErr::new("invalid booleanValue")),
        "integerValue" => inner
            .as_i64()
            .or_else(|| inner.as_str().and_then(|s| s.parse::<i64>().ok()))
            .map(FsKind::Int)
            .ok_or_else(|| DecodeErr::new("invalid integerValue")),
        "doubleValue" => inspect_double(inner).map(FsKind::Double),
        "stringValue" => inner
            .as_str()
            .map(FsKind::Str)
            .ok_or_else(|| DecodeErr::new("invalid stringValue")),
        "arrayValue" => inspect_array(inner).map(FsKind::Array),
        "mapValue" => inspect_map(inner).map(FsKind::Map),
        _ => Err(DecodeErr::new("unsupported Firestore value")),
    }
}

fn inspect_double(val: &Value) -> Result<FsDouble, DecodeErr> {
    if let Some(n) = val.as_number() {
        if let Some(i) = n.as_i64() {
            return Ok(FsDouble::I64(i));
        }
        if let Some(u) = n.as_u64() {
            return Ok(FsDouble::U64(u));
        }
        if let Some(f) = n.as_f64() {
            return Ok(FsDouble::F64(f));
        }
    }
    if let Some(s) = val.as_str()
        && let Ok(f) = s.parse::<f64>()
        && f.is_finite()
    {
        return Ok(FsDouble::F64(f));
    }
    Err(DecodeErr::new("invalid doubleValue"))
}

fn inspect_array(val: &Value) -> Result<&[Value], DecodeErr> {
    let arr = val
        .as_object()
        .ok_or_else(|| DecodeErr::new("invalid arrayValue"))?;
    if arr.is_empty() {
        return Ok(&[]);
    }
    if arr.len() != 1 {
        return Err(DecodeErr::new("invalid arrayValue"));
    }
    arr.get("values")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| DecodeErr::new("invalid arrayValue"))
}

fn inspect_map(val: &Value) -> Result<Option<&Map<String, Value>>, DecodeErr> {
    let map = val
        .as_object()
        .ok_or_else(|| DecodeErr::new("invalid mapValue"))?;
    if map.is_empty() {
        return Ok(None);
    }
    if map.len() != 1 {
        return Err(DecodeErr::new("invalid mapValue"));
    }
    map.get("fields")
        .and_then(Value::as_object)
        .map(Some)
        .ok_or_else(|| DecodeErr::new("invalid mapValue"))
}

fn visit_fs_seq<'de, V: Visitor<'de>>(
    items: &'de [Value],
    visitor: V,
) -> Result<V::Value, DecodeErr> {
    let mut seq = FsSeqAccess { iter: items.iter() };
    let value = visitor.visit_seq(&mut seq)?;
    if seq.iter.next().is_some() {
        return Err(DecodeErr::new("corrupt record body"));
    }
    Ok(value)
}

#[derive(Clone, Copy)]
struct FsValueDeserializer<'de> {
    value: &'de Value,
}

impl<'de> Deserializer<'de> for FsValueDeserializer<'de> {
    type Error = DecodeErr;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match inspect_fs_value(self.value)? {
            FsKind::Null => visitor.visit_unit(),
            FsKind::Bool(b) => visitor.visit_bool(b),
            FsKind::Int(i) | FsKind::Double(FsDouble::I64(i)) => visitor.visit_i64(i),
            FsKind::Double(FsDouble::U64(u)) => visitor.visit_u64(u),
            FsKind::Double(FsDouble::F64(f)) => visitor.visit_f64(f),
            FsKind::Str(s) => visitor.visit_borrowed_str(s),
            FsKind::Array(items) => visit_fs_seq(items, visitor),
            FsKind::Map(fields) => visitor.visit_map(FsMapAccess {
                iter: fields.map(Map::iter),
                pending: None,
            }),
        }
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match inspect_fs_value(self.value)? {
            FsKind::Array(items) => visit_fs_seq(items, visitor),
            _ => Err(DecodeErr::new("corrupt record body")),
        }
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match inspect_fs_value(self.value)? {
            FsKind::Null => visitor.visit_none(),
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        match inspect_fs_value(self.value)? {
            FsKind::Str(s) => visitor.visit_enum(s.into_deserializer()),
            FsKind::Map(Some(fields)) if fields.len() == 1 => {
                let Some((variant, value)) = fields.iter().next() else {
                    return Err(DecodeErr::new("invalid enum mapValue"));
                };
                visitor.visit_enum(FsEnumAccess {
                    variant: variant.as_str(),
                    value,
                })
            }
            _ => Err(DecodeErr::new("expected stringValue or mapValue for enum")),
        }
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct map struct identifier ignored_any
    }
}

struct FsSeqAccess<'de> {
    iter: std::slice::Iter<'de, Value>,
}

impl<'de> SeqAccess<'de> for FsSeqAccess<'de> {
    type Error = DecodeErr;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Self::Error> {
        match self.iter.next() {
            Some(value) => seed.deserialize(FsValueDeserializer { value }).map(Some),
            None => Ok(None),
        }
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.iter.len())
    }
}

struct FsMapAccess<'de> {
    iter: Option<serde_json::map::Iter<'de>>,
    pending: Option<&'de Value>,
}

impl<'de> MapAccess<'de> for FsMapAccess<'de> {
    type Error = DecodeErr;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        let Some(iter) = self.iter.as_mut() else {
            return Ok(None);
        };
        let Some((key, value)) = iter.next() else {
            return Ok(None);
        };
        self.pending = Some(value);
        seed.deserialize(key.as_str().into_deserializer()).map(Some)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        let value = self
            .pending
            .take()
            .ok_or_else(|| DecodeErr::new("missing map value"))?;
        seed.deserialize(FsValueDeserializer { value })
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.iter.as_ref().map_or(0, ExactSizeIterator::len))
    }
}

struct FsEnumAccess<'de> {
    variant: &'de str,
    value: &'de Value,
}

impl<'de> EnumAccess<'de> for FsEnumAccess<'de> {
    type Error = DecodeErr;
    type Variant = FsVariantAccess<'de>;

    fn variant_seed<V: DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), Self::Error> {
        let val = seed.deserialize(self.variant.into_deserializer())?;
        Ok((val, FsVariantAccess { value: self.value }))
    }
}

struct FsVariantAccess<'de> {
    value: &'de Value,
}

impl<'de> VariantAccess<'de> for FsVariantAccess<'de> {
    type Error = DecodeErr;

    fn unit_variant(self) -> Result<(), Self::Error> {
        match inspect_fs_value(self.value)? {
            FsKind::Null => Ok(()),
            _ => Err(DecodeErr::new("expected nullValue for unit variant")),
        }
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(
        self,
        seed: T,
    ) -> Result<T::Value, Self::Error> {
        seed.deserialize(FsValueDeserializer { value: self.value })
    }

    fn tuple_variant<V: Visitor<'de>>(
        self,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        FsValueDeserializer { value: self.value }.deserialize_seq(visitor)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        FsValueDeserializer { value: self.value }.deserialize_map(visitor)
    }
}
