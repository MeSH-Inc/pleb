//! Preserve fields owned by later writers without interpreting their JSON.
//! Inputs have already passed the store's byte limit and typed validation.
//! Do not enable arbitrary precision globally or change JSON-RPC number types.

use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::{to_raw_value, RawValue};
use serde_json::{Result, Value};
use std::collections::BTreeMap;

pub type Extensions = BTreeMap<String, Field>;

#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct Field(Box<RawValue>);

impl PartialEq for Field {
    fn eq(&self, other: &Self) -> bool {
        self.0.get() == other.0.get()
    }
}
impl Eq for Field {}

impl<'de> Deserialize<'de> for Field {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        // Serde buffers flattened fields. The first pass discovers their names,
        // but has already normalized numeric tokens. Store readers rebind each
        // value to its original slice before exposing the object to a writer.
        let value = Value::deserialize(d)?;
        Ok(Self(
            to_raw_value(&value).map_err(serde::de::Error::custom)?,
        ))
    }
}

type Object = BTreeMap<String, Box<RawValue>>;

pub(crate) fn object(bytes: &[u8]) -> Result<Object> {
    struct Fields;
    impl<'de> Visitor<'de> for Fields {
        type Value = Object;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object with unique keys")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Object, A::Error> {
            let mut fields = Object::new();
            while let Some((key, value)) = map.next_entry()? {
                if fields.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate stored field"));
                }
            }
            Ok(fields)
        }
    }
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let fields = decoder.deserialize_map(Fields)?;
    decoder.end()?;
    Ok(fields)
}

pub(crate) fn member<'a>(fields: &'a Object, name: &str) -> Result<&'a [u8]> {
    fields
        .get(name)
        .map(|raw| raw.get().as_bytes())
        .ok_or_else(|| serde::de::Error::custom("missing stored field"))
}

pub(crate) fn bind(fields: &mut Extensions, bytes: &[u8]) -> Result<()> {
    if fields.is_empty() {
        return Ok(());
    }
    let mut raw = object(bytes)?;
    for (name, field) in fields {
        field.0 = raw
            .remove(name)
            .ok_or_else(|| <serde_json::Error as serde::de::Error>::custom("missing extension"))?;
    }
    Ok(())
}

/// Usage ledgers only add counters or replace known values. Descend through
/// objects in the typed patch, leaving every other value as opaque bytes.
pub(crate) fn overlay(bytes: Option<&[u8]>, patch: Value) -> Result<Box<RawValue>> {
    let Some(raw) = bytes else {
        return to_raw_value(&patch);
    };
    let Value::Object(keys) = patch else {
        return to_raw_value(&patch);
    };
    let mut fields = object(raw)?;
    for (name, field) in keys {
        let value = overlay(fields.get(&name).map(|v| v.get().as_bytes()), field)?;
        fields.insert(name, value);
    }
    to_raw_value(&fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_only_decodes_touched_objects_and_rejects_duplicate_keys() {
        let old = br#"{"nest":{"counter":2,"id":1208925819614629174706299},"arr":[1],"raw":[ 1e999, -0.00 ]}"#;
        let patch = serde_json::json!({"nest":{"counter":3}, "arr":[2]});
        let raw = overlay(Some(old), patch.clone()).unwrap();
        assert!(raw.get().contains(r#""id":1208925819614629174706299"#));
        assert!(raw.get().contains("[ 1e999, -0.00 ]"));
        assert!(raw.get().contains(r#""counter":3"#));
        assert!(raw.get().contains(r#""arr":[2]"#));
        for src in [
            r#"{"nest":{}, "nest":{}}"#,
            r#"{"nest":{"x":1,"\u0078":2}}"#,
        ] {
            assert!(overlay(Some(src.as_bytes()), patch.clone()).is_err());
        }
    }
}
