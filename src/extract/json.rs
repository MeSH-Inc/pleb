//! Private JSON projection tree. A displayed number can have the same text as a
//! string without being the same value for shared-column detection.
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

use serde::de::value::MapDeserializer;
use serde::de::{DeserializeSeed, Error, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::Number;

pub(super) type Object<'s> = BTreeMap<Cow<'s, str>, Value<'s>>;

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize), serde(untagged))]
pub(super) enum Value<'s> {
    Null,
    Bool(bool),
    Number(Number),
    RawNumber(&'s str),
    String(Cow<'s, str>),
    Array(Vec<Self>),
    Object(Object<'s>),
}

// As with serde_json::Value, absent properties read as null in schema lookups.
impl std::ops::Index<&str> for Value<'_> {
    type Output = Self;
    fn index(&self, key: &str) -> &Self {
        self.get(key).unwrap_or(&Self::Null)
    }
}

impl<'s> Value<'s> {
    pub(super) fn get(&self, key: &str) -> Option<&Self> {
        self.as_object()?.get(key)
    }

    pub(super) fn as_str(&self) -> Option<&str> {
        if let Self::String(s) = self {
            Some(s)
        } else {
            None
        }
    }

    pub(super) fn as_bool(&self) -> Option<bool> {
        if let Self::Bool(v) = self {
            Some(*v)
        } else {
            None
        }
    }

    pub(super) fn as_array(&self) -> Option<&[Self]> {
        if let Self::Array(items) = self {
            Some(items)
        } else {
            None
        }
    }

    pub(super) fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub(super) fn as_object(&self) -> Option<&Object<'s>> {
        if let Self::Object(m) = self {
            Some(m)
        } else {
            None
        }
    }

    pub(super) fn is_object(&self) -> bool {
        matches!(self, Self::Object(_))
    }

    pub(super) fn as_i64(&self) -> Option<i64> {
        if let Self::Number(n) = self {
            n.as_i64()
        } else {
            None
        }
    }
}

pub(super) fn needs_spelling(token: &str) -> bool {
    let rest = token.strip_prefix('-').unwrap_or(token);
    rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && rest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'.' | b'-' | b'+' | b'e' | b'E'))
        && (token == "-0"
            || token.len() >= 19
            || rest.bytes().any(|b| matches!(b, b'.' | b'e' | b'E')))
}

pub(super) fn parse(body: &str, preserve: bool) -> serde_json::Result<Value<'_>> {
    let mut de = serde_json::Deserializer::from_str(body);
    let mut seed = if preserve {
        Projection::Verbatim(body)
    } else {
        Projection::Normalized
    };
    let value = (&mut seed).deserialize(&mut de)?;
    de.end()?;
    Ok(value)
}

// serde_json validates syntax, range and depth. Match each numeric callback to
// its spelling in source order, before a map can reorder or replace keys. The
// cursor only skips strings and slices tokens. It never accepts or parses JSON.
enum Projection<'s> {
    Normalized,
    Verbatim(&'s str),
    Decoded,
}

impl<'s> Projection<'s> {
    fn number<E: Error>(&mut self, number: Number) -> Result<Value<'s>, E> {
        if let Self::Verbatim(remaining) = self {
            let raw = *remaining;
            let mut bytes = raw.bytes().enumerate();
            while let Some((i, b)) = bytes.next() {
                match b {
                    b'"' => {
                        while let Some((_, ch)) = bytes.next() {
                            if ch == b'\\' {
                                bytes.next();
                            } else if ch == b'"' {
                                break;
                            }
                        }
                    }
                    b'-' | b'0'..=b'9' => {
                        let end = bytes
                            .find(|&(_, c)| {
                                !matches!(c, b'0'..=b'9' | b'.' | b'-' | b'+' | b'e' | b'E')
                            })
                            .map_or(raw.len(), |(j, _)| j);
                        let token = &raw[i..end];
                        *remaining = &raw[end..];
                        return Ok(if needs_spelling(token) {
                            Value::RawNumber(token)
                        } else {
                            Value::Number(number)
                        });
                    }
                    _ => {}
                }
            }
            return Err(E::custom("missing JSON number spelling"));
        }
        Ok(Value::Number(number))
    }
}

impl<'s> DeserializeSeed<'s> for &mut Projection<'s> {
    type Value = Value<'s>;

    fn deserialize<D: serde::Deserializer<'s>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_any(self)
    }
}

#[derive(serde::Deserialize)]
struct Key<'s>(#[serde(borrow)] Cow<'s, str>);

impl<'s> Visitor<'s> for &mut Projection<'s> {
    type Value = Value<'s>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
        Ok(Value::Bool(v))
    }
    fn visit_u64<E: Error>(self, v: u64) -> Result<Self::Value, E> {
        self.number(v.into())
    }
    fn visit_i64<E: Error>(self, v: i64) -> Result<Self::Value, E> {
        self.number(v.into())
    }
    fn visit_f64<E: Error>(self, v: f64) -> Result<Self::Value, E> {
        self.number(Number::from_f64(v).ok_or_else(|| E::custom("non-finite JSON number"))?)
    }
    fn visit_borrowed_str<E>(self, s: &'s str) -> Result<Self::Value, E> {
        Ok(Value::String(Cow::Borrowed(s)))
    }
    fn visit_str<E>(self, s: &str) -> Result<Self::Value, E> {
        Ok(Value::String(Cow::Owned(s.to_owned())))
    }

    fn visit_string<E>(self, s: String) -> Result<Self::Value, E> {
        Ok(Value::String(Cow::Owned(s)))
    }

    fn visit_seq<S: SeqAccess<'s>>(self, mut seq: S) -> Result<Self::Value, S::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(&mut *self)? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<M: MapAccess<'s>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut entries = Object::new();
        while let Some(Key(key)) = map.next_key()? {
            // With raw_value enabled, serde_json interprets this first key as
            // embedded JSON. Delegate its exact validation to Value. Never
            // interpret the sorted keys of the decoded result a second time.
            if entries.is_empty()
                && key == "$serde_json::private::RawValue"
                && !matches!(self, Projection::Decoded)
            {
                let encoded: String = map.next_value()?;
                let pair = std::iter::once((key.into_owned(), encoded));
                let map = MapDeserializer::<_, M::Error>::new(pair);
                let inner = serde_json::Value::deserialize(map)?;
                return (&mut Projection::Decoded)
                    .deserialize(inner)
                    .map_err(Error::custom);
            }
            entries.insert(key, map.next_value_seed(&mut *self)?);
        }
        Ok(Value::Object(entries))
    }
}
