use std::collections::BTreeMap;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Number, Value};

use super::{FirestoreError, records::IndexedRow};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FsDocument {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub fields: BTreeMap<String, Value>,
}

pub fn encode_row(row: &IndexedRow) -> Result<BTreeMap<String, Value>, FirestoreError> {
    let mut fields = BTreeMap::new();
    fields.insert("kind".into(), fs_string(row.kind));
    fields.insert("key".into(), fs_string(&row.key));
    fields.insert("is_open".into(), fs_bool(row.is_open));
    if let Some(project) = &row.project {
        fields.insert("project".into(), fs_string(project));
    }
    if let Some(owner) = &row.owner {
        fields.insert("owner".into(), fs_string(owner));
    }
    if let Some(position) = row.position {
        fields.insert("position".into(), fs_int(position));
    }
    if let Some(day) = &row.day {
        fields.insert("day".into(), fs_string(day));
    }
    if let Some(due) = row.due {
        fields.insert("due".into(), fs_int(due));
    }
    fields.insert("body".into(), to_fs_value(&row.body)?);
    Ok(fields)
}

pub fn decode_body<R: DeserializeOwned>(doc: &FsDocument) -> Result<R, FirestoreError> {
    let raw = doc
        .fields
        .get("body")
        .ok_or_else(|| FirestoreError::Unavailable("missing body field".into()))?;
    let json = from_fs_value(raw)?;
    serde_json::from_value(json)
        .map_err(|_| FirestoreError::Unavailable("corrupt record body".into()))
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
    let mut map = Map::new();
    map.insert("stringValue".into(), Value::String(value.to_owned()));
    Value::Object(map)
}

#[must_use]
pub fn fs_bool(value: bool) -> Value {
    let mut map = Map::new();
    map.insert("booleanValue".into(), Value::Bool(value));
    Value::Object(map)
}

#[must_use]
pub fn fs_int(value: i64) -> Value {
    let mut map = Map::new();
    map.insert("integerValue".into(), Value::String(value.to_string()));
    Value::Object(map)
}

#[must_use]
pub fn fs_reference(doc_name: &str) -> Value {
    let mut map = Map::new();
    map.insert("referenceValue".into(), Value::String(doc_name.to_owned()));
    Value::Object(map)
}

pub fn to_fs_value(value: &Value) -> Result<Value, FirestoreError> {
    let mut obj = Map::new();
    match value {
        Value::Null => {
            obj.insert("nullValue".into(), Value::Null);
        }
        Value::Bool(b) => {
            obj.insert("booleanValue".into(), Value::Bool(*b));
        }
        Value::Number(num) => encode_number(num, &mut obj)?,
        Value::String(s) => {
            obj.insert("stringValue".into(), Value::String(s.clone()));
        }
        Value::Array(items) => {
            let mut arr = Map::new();
            if !items.is_empty() {
                let encoded = items
                    .iter()
                    .map(to_fs_value)
                    .collect::<Result<Vec<_>, _>>()?;
                arr.insert("values".into(), Value::Array(encoded));
            }
            obj.insert("arrayValue".into(), Value::Object(arr));
        }
        Value::Object(fields) => {
            let mut map = Map::new();
            if !fields.is_empty() {
                let mut inner = Map::new();
                for (k, v) in fields {
                    inner.insert(k.clone(), to_fs_value(v)?);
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
    let obj = value
        .as_object()
        .ok_or_else(|| FirestoreError::Unavailable("expected Firestore value object".into()))?;
    if obj.len() != 1 {
        return Err(FirestoreError::Unavailable(
            "expected single-field Firestore value".into(),
        ));
    }
    let Some((kind, inner)) = obj.iter().next() else {
        return Err(FirestoreError::Unavailable("empty Firestore value".into()));
    };
    match kind.as_str() {
        "nullValue" => {
            if inner.is_null() {
                Ok(Value::Null)
            } else {
                Err(FirestoreError::Unavailable("invalid nullValue".into()))
            }
        }
        "booleanValue" => inner
            .as_bool()
            .map(Value::Bool)
            .ok_or_else(|| FirestoreError::Unavailable("invalid booleanValue".into())),
        "integerValue" => inner
            .as_i64()
            .or_else(|| inner.as_str().and_then(|s| s.parse::<i64>().ok()))
            .map(|n| Value::Number(n.into()))
            .ok_or_else(|| FirestoreError::Unavailable("invalid integerValue".into())),
        "doubleValue" => decode_double(inner),
        "stringValue" => inner
            .as_str()
            .map(|s| Value::String(s.to_owned()))
            .ok_or_else(|| FirestoreError::Unavailable("invalid stringValue".into())),
        "arrayValue" => decode_array(inner),
        "mapValue" => decode_map(inner),
        _ => Err(FirestoreError::Unavailable(
            "unsupported Firestore value".into(),
        )),
    }
}

fn decode_double(val: &Value) -> Result<Value, FirestoreError> {
    if let Some(n) = val.as_number() {
        return Ok(Value::Number(n.clone()));
    }
    if let Some(s) = val.as_str()
        && let Ok(f) = s.parse::<f64>()
        && let Some(n) = Number::from_f64(f)
    {
        return Ok(Value::Number(n));
    }
    Err(FirestoreError::Unavailable("invalid doubleValue".into()))
}

fn decode_array(val: &Value) -> Result<Value, FirestoreError> {
    let arr = val
        .as_object()
        .ok_or_else(|| FirestoreError::Unavailable("invalid arrayValue".into()))?;
    if arr.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    if arr.len() != 1 {
        return Err(FirestoreError::Unavailable("invalid arrayValue".into()));
    }
    let items = arr
        .get("values")
        .and_then(Value::as_array)
        .ok_or_else(|| FirestoreError::Unavailable("invalid arrayValue".into()))?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(from_fs_value(item)?);
    }
    Ok(Value::Array(out))
}

fn decode_map(val: &Value) -> Result<Value, FirestoreError> {
    let map = val
        .as_object()
        .ok_or_else(|| FirestoreError::Unavailable("invalid mapValue".into()))?;
    if map.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    if map.len() != 1 {
        return Err(FirestoreError::Unavailable("invalid mapValue".into()));
    }
    let fields = map
        .get("fields")
        .and_then(Value::as_object)
        .ok_or_else(|| FirestoreError::Unavailable("invalid mapValue".into()))?;
    let mut out = Map::with_capacity(fields.len());
    for (k, v) in fields {
        out.insert(k.clone(), from_fs_value(v)?);
    }
    Ok(Value::Object(out))
}
