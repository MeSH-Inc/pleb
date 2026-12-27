use std::{fmt, ops::Range, str::FromStr};

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{EvidenceError, PassageUnit};
use crate::fetch::sha256_hex;

fn lowercase_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(super) fn valid_digest(value: &str) -> bool {
    value.len() == 64 && lowercase_hex(value)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct CollectionName(String);

impl CollectionName {
    pub fn parse(value: &str) -> Result<Self, EvidenceError> {
        let alphanumeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
        if !(1..=64).contains(&value.len())
            || !value.bytes().next().is_some_and(alphanumeric)
            || !value
                .bytes()
                .all(|byte| alphanumeric(byte) || matches!(byte, b'_' | b'-'))
        {
            return Err(EvidenceError::InvalidInput(format!(
                "invalid collection name {value:?}"
            )));
        }
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct SnapshotId(String);

impl SnapshotId {
    pub fn is_valid(value: &str) -> bool {
        value
            .strip_prefix("ev_")
            .is_some_and(|hex| hex.len() == 16 && lowercase_hex(hex))
    }

    pub fn parse(value: &str) -> Result<Self, EvidenceError> {
        if !Self::is_valid(value) {
            return Err(EvidenceError::InvalidInput(format!(
                "invalid snapshot ID {value:?}"
            )));
        }
        Ok(Self(value.to_owned()))
    }

    pub(super) fn derive(provenance: &[u8]) -> Self {
        Self(format!("ev_{}", &sha256_hex(provenance)[..16]))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

macro_rules! string_identifier {
    ($identifier:ty) => {
        impl TryFrom<String> for $identifier {
            type Error = EvidenceError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::parse(&value)
            }
        }

        impl FromStr for $identifier {
            type Err = EvidenceError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::parse(value)
            }
        }

        impl fmt::Display for $identifier {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }
    };
}

string_identifier!(CollectionName);
string_identifier!(SnapshotId);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSlice {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CitationLocator {
    Doc,
    Toc,
    Tail,
    Section(usize),
    Page(usize),
}

impl fmt::Display for CitationLocator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Doc => formatter.write_str("doc"),
            Self::Toc => formatter.write_str("toc"),
            Self::Tail => formatter.write_str("tail"),
            Self::Section(number) => write!(formatter, "sec:{number}"),
            Self::Page(number) => write!(formatter, "page:{number}"),
        }
    }
}

fn decimal(value: &str) -> Option<usize> {
    (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

fn invalid_citation(reason: impl fmt::Display) -> EvidenceError {
    EvidenceError::InvalidCitation(format!("{reason} (expected 'cite:<collection>/<snapshot_id>#<locator>[@start..end]', e.g. 'cite:audit/ev_0123456789abcdef#doc')"))
}

impl CitationLocator {
    pub fn parse(value: &str) -> Result<Self, EvidenceError> {
        let locator = match value {
            "doc" => Some(Self::Doc),
            "toc" => Some(Self::Toc),
            "tail" => Some(Self::Tail),
            _ => value
                .strip_prefix("sec:")
                .and_then(decimal)
                .map(Self::Section)
                .or_else(|| {
                    value
                        .strip_prefix("page:")
                        .and_then(decimal)
                        .filter(|number| *number > 0)
                        .map(Self::Page)
                }),
        };
        locator.ok_or_else(|| {
            invalid_citation("invalid locator (expected doc, toc, tail, sec:N or page:N)")
        })
    }
}

impl ByteSlice {
    pub fn parse(value: &str) -> Result<Self, EvidenceError> {
        let (start, end) = value
            .split_once("..")
            .and_then(|(a, b)| Some((decimal(a)?, decimal(b)?)))
            .ok_or_else(|| invalid_citation("invalid byte slice (expected start..end)"))?;
        if start >= end {
            return Err(invalid_citation(format_args!(
                "invalid byte slice {start}..{end}: start must precede end"
            )));
        }
        Ok(Self { start, end })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CitationHandle {
    pub collection: CollectionName,
    pub snapshot_id: SnapshotId,
    pub locator: CitationLocator,
    pub slice: Option<ByteSlice>,
}

impl FromStr for CitationHandle {
    type Err = EvidenceError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl Serialize for CitationHandle {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for CitationHandle {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

macro_rules! identifier_schema {
    ($identifier:ty, $pattern:expr) => {
        impl JsonSchema for $identifier {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                stringify!($identifier).into()
            }

            fn inline_schema() -> bool {
                true
            }

            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                json_schema!({"type": "string", "pattern": $pattern})
            }
        }
    };
}

const COLLECTION_PATTERN: &str = "[a-z0-9][a-z0-9_-]{0,63}";
const SNAPSHOT_PATTERN: &str = "ev_[0-9a-f]{16}";
pub(super) const CITATION_FRAGMENT_PATTERN: &str =
    "(?:#(?:doc|toc|tail|sec:[0-9]+|page:0*[1-9][0-9]*)(?:@[0-9]+\\.\\.[0-9]+)?)?";
pub(super) fn snapshot_reference_pattern() -> String {
    format!("{COLLECTION_PATTERN}/{SNAPSHOT_PATTERN}")
}

identifier_schema!(CollectionName, format!("^{COLLECTION_PATTERN}$"));
identifier_schema!(SnapshotId, format!("^{SNAPSHOT_PATTERN}$"));
impl JsonSchema for CitationHandle {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "CitationHandle".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": format!("^cite:{}{CITATION_FRAGMENT_PATTERN}$", snapshot_reference_pattern()),
            "$comment": "Runtime validates numeric range order, bounds, and UTF-8 boundaries."
        })
    }
}

impl CitationHandle {
    pub(crate) fn check_structure(&self, offset: usize) -> Result<(), EvidenceError> {
        if self.locator != CitationLocator::Doc || self.slice.is_some() || offset != 0 {
            return Err(EvidenceError::InvalidInput(
                "structure requires an unsliced #doc citation with no offset".into(),
            ));
        }
        Ok(())
    }

    pub fn parse(raw: &str) -> Result<Self, EvidenceError> {
        let invalid = || invalid_citation("invalid handle");
        let qualified = raw.strip_prefix("cite:").ok_or_else(invalid)?;
        let (snapshot, fragment) = qualified.split_once('#').unwrap_or((qualified, "doc"));
        let (collection, snapshot_id) = snapshot.split_once('/').ok_or_else(invalid)?;
        let (locator, slice) = match fragment.split_once('@') {
            Some((locator, slice)) => (locator, Some(ByteSlice::parse(slice)?)),
            None => (fragment, None),
        };
        Ok(Self {
            collection: CollectionName::parse(collection).map_err(|_| invalid())?,
            snapshot_id: SnapshotId::parse(snapshot_id).map_err(|_| invalid())?,
            locator: CitationLocator::parse(locator)?,
            slice,
        })
    }

    pub fn resolve_range<'units>(
        &self,
        projection: &str,
        units: &'units [PassageUnit],
    ) -> Result<(Range<usize>, Option<&'units PassageUnit>), EvidenceError> {
        if self.locator == CitationLocator::Page(0) {
            return Err(EvidenceError::InvalidCitation(
                "PDF pages are numbered from 1".into(),
            ));
        }
        let locator = self.locator.to_string();
        let unit = units.iter().find(|unit| unit.locator == locator);
        let range = if self.locator == CitationLocator::Doc {
            0..projection.len()
        } else {
            let unit = unit.ok_or_else(|| EvidenceError::NotFound(self.to_string()))?;
            unit.byte_start..unit.byte_end
        };
        if projection.get(range.clone()).is_none() {
            return Err(EvidenceError::IntegrityMismatch(format!(
                "invalid range for {locator}"
            )));
        }
        let Some(slice) = self.slice else {
            return Ok((range, unit));
        };
        if slice.start >= slice.end || slice.end > range.len() {
            return Err(EvidenceError::InvalidCitation(
                "byte slice is outside the passage".into(),
            ));
        }
        let slice_range = range.start + slice.start..range.start + slice.end;
        if projection.get(slice_range.clone()).is_none() {
            return Err(EvidenceError::InvalidCitation(
                "byte slice splits a UTF-8 character".into(),
            ));
        }
        Ok((slice_range, unit))
    }
}

impl fmt::Display for CitationHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "cite:{}/{}#{}",
            self.collection, self.snapshot_id, self.locator
        )?;
        if let Some(slice) = self.slice {
            write!(formatter, "@{}..{}", slice.start, slice.end)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnippetCitation(CitationHandle);

impl SnippetCitation {
    pub fn new(
        collection: CollectionName,
        snapshot_id: SnapshotId,
        locator: CitationLocator,
        slice: ByteSlice,
    ) -> Result<Self, EvidenceError> {
        if slice.start >= slice.end || locator == CitationLocator::Page(0) {
            return Err(EvidenceError::InvalidCitation(
                "snippet requires a valid locator and a nonempty byte slice".into(),
            ));
        }
        Ok(Self(CitationHandle {
            collection,
            snapshot_id,
            locator,
            slice: Some(slice),
        }))
    }

    pub fn parse(raw: &str) -> Result<Self, EvidenceError> {
        let handle = CitationHandle::parse(raw)?;
        if handle.slice.is_none() {
            return Err(EvidenceError::InvalidCitation(
                "snippet citation requires a byte slice".into(),
            ));
        }
        Ok(Self(handle))
    }

    pub fn as_handle(&self) -> &CitationHandle {
        &self.0
    }

    pub fn into_handle(self) -> CitationHandle {
        self.0
    }

    pub fn slice(&self) -> ByteSlice {
        self.0
            .slice
            .expect("snippet citation contains a byte slice")
    }
}

impl FromStr for SnippetCitation {
    type Err = EvidenceError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl fmt::Display for SnippetCitation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl Serialize for SnippetCitation {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for SnippetCitation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for SnippetCitation {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SnippetCitation".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": format!(
                r"^cite:{}#(?:doc|toc|tail|sec:[0-9]+|page:0*[1-9][0-9]*)@[0-9]+\.\.[0-9]+$",
                snapshot_reference_pattern()
            ),
            "$comment": "Runtime validates numeric range order, bounds, and UTF-8 boundaries."
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_handle_explains_citation_grammar() {
        assert!(CitationHandle::parse("bad")
            .unwrap_err()
            .to_string()
            .contains("cite:<collection>/<snapshot_id>#<locator>[@start..end]"));
    }
}
