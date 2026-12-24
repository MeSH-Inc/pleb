//! Typed option contract shared by the `pleb` command line and the MCP tools.
//!
//! Each option is declared once, as a field of an argument group. The group's
//! derives produce the clap flag, the MCP parameter, and the JSON Schema property;
//! each operation's validator owns every rule both interfaces share
//! (`docs/16-typed-option-contract.md`).

pub mod document;
pub mod evidence;
pub mod extract;
pub mod fetch;
pub mod reference;
pub mod search;
pub mod traversal;

use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt;
use std::str::FromStr;
use std::sync::OnceLock;

use schemars::generate::SchemaSettings;
use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::de::{self, DeserializeOwned, Deserializer, Visitor};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

pub use reference::{reference_table, ReferenceTable};

/// Pattern accepted for HTTP(S) URL parameters before full URL parsing.
pub const HTTP_URL_PATTERN: &str = r"^\s*[Hh][Tt][Tt][Pp][Ss]?:\s*\S";
/// Pattern of a SHA-256 digest parameter.
pub const SHA256_PATTERN: &str = "^[0-9a-fA-F]{64}$";

/// Search result count.
pub type SearchLimit = Bounded<1, 20, 5>;
/// Crawl link depth below the seed.
pub type CrawlDepth = Bounded<0, 5, 2>;
/// Crawl pages returned.
pub type CrawlPageCount = Bounded<1, 50, 10>;
/// Crawl page acquisition attempts; the default derives from the page count.
pub type TraversalAttempts = Bounded<1, 200>;
/// Map page acquisition attempts.
pub type MapAttempts = Bounded<1, 200, 20>;
/// Map URLs discovered.
pub type MapUrlCount = Bounded<1, 5000, 100>;
/// Browser viewport scroll steps before capture.
pub type ScrollSteps = Bounded<0, { crate::transport::reveal::MAX_SCROLL_STEPS as u64 }, 0>;
/// Concurrent requests in a command-line batch.
pub type BatchConcurrency = Bounded<1, 16, 4>;
/// Positive byte budget.
pub type ByteCount = Bounded<1, { u64::MAX }>;
/// Byte offset into extracted content.
pub type ByteOffset = Bounded<0, { u64::MAX }>;

/// The request interface that reads a message or cue, so every hint names an argument its
/// reader can actually pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    /// `pleb fetch` command-line flags.
    CliFetch,
    /// `pleb extract` command-line flags; network actions point at `pleb fetch`.
    CliExtract,
    /// `pleb search` command-line flags.
    CliSearch,
    /// `pleb_fetch` MCP tool arguments.
    McpFetch,
    /// `pleb_extract` MCP tool arguments.
    McpExtract,
    /// `pleb_search` MCP tool arguments.
    McpSearch,
    /// `pleb_crawl` MCP tool arguments.
    McpCrawl,
    /// `pleb_map` MCP tool arguments.
    McpMap,
    /// `pleb_status` MCP tool arguments.
    McpStatus,
}

impl Surface {
    /// Name of the MCP tool, or of the `pleb` subcommand for command-line surfaces.
    pub const fn operation(self) -> &'static str {
        match self {
            Self::CliFetch => "fetch",
            Self::CliExtract => "extract",
            Self::CliSearch => "search",
            Self::McpFetch => "pleb_fetch",
            Self::McpExtract => "pleb_extract",
            Self::McpSearch => "pleb_search",
            Self::McpCrawl => "pleb_crawl",
            Self::McpMap => "pleb_map",
            Self::McpStatus => "pleb_status",
        }
    }

    /// Whether the reader passes command-line flags rather than MCP tool arguments.
    pub const fn is_command_line(self) -> bool {
        matches!(self, Self::CliFetch | Self::CliExtract | Self::CliSearch)
    }

    /// Spells parameter `name` (the snake_case field identifier), as `--max-bytes` or `'max_bytes'`.
    pub fn parameter(self, name: &str) -> String {
        if self.is_command_line() {
            command_line_flag(self.operation(), name)
        } else {
            format!("'{name}'")
        }
    }

    /// Spells parameter `name` set to `value`, as `--render cronet` or `render="cronet"`.
    pub fn setting(self, name: &str, value: &str) -> String {
        if self.is_command_line() {
            format!("{} {value}", command_line_flag(self.operation(), name))
        } else {
            format!("{name}=\"{value}\"")
        }
    }

    /// Spells an action that needs network acquisition, which offline extraction cannot do.
    pub fn fetch_action(self, name: &str, value: &str) -> String {
        match self {
            Self::CliExtract | Self::CliSearch => format!(
                "re-fetch with pleb fetch {}",
                Self::CliFetch.setting(name, value)
            ),
            Self::McpExtract
            | Self::McpSearch
            | Self::McpCrawl
            | Self::McpMap
            | Self::McpStatus => format!(
                "re-fetch with pleb_fetch {}",
                Self::McpFetch.setting(name, value)
            ),
            Self::CliFetch | Self::McpFetch => format!("pass {}", self.setting(name, value)),
        }
    }
}

/// The long flag that `pleb <command>` declares for field `name`, read from the clap
/// definition so renamed flags such as `--section` (field `sections`) spell correctly.
fn command_line_flag(command: &str, name: &str) -> String {
    static COMMAND: OnceLock<clap::Command> = OnceLock::new();
    let long = COMMAND
        .get_or_init(<crate::cli::Cli as clap::CommandFactory>::command)
        .find_subcommand(command)
        .and_then(|command| {
            command
                .get_arguments()
                .find(|argument| argument.get_id() == name)
        })
        .and_then(clap::Arg::get_long);
    debug_assert!(
        long.is_some(),
        "pleb {command} declares no flag for '{name}'"
    );
    match long {
        Some(long) => format!("--{long}"),
        None => format!("--{}", name.replace('_', "-")),
    }
}

/// A parameter mentioned by an [`ArgumentError`], optionally with the value that triggered it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parameter {
    name: Cow<'static, str>,
    value: Option<Cow<'static, str>>,
}

impl Parameter {
    pub fn named(name: impl Into<Cow<'static, str>>) -> Self {
        Self {
            name: name.into(),
            value: None,
        }
    }

    pub fn set_to(name: impl Into<Cow<'static, str>>, value: impl Into<Cow<'static, str>>) -> Self {
        Self {
            name: name.into(),
            value: Some(value.into()),
        }
    }

    /// `name` set to the canonical spelling of enum `value`.
    pub fn set_to_variant(name: &'static str, value: impl clap::ValueEnum) -> Self {
        let value = value
            .to_possible_value()
            .expect("option enum variants are visible");
        Self::set_to(name, value.get_name().to_owned())
    }

    fn render(&self, surface: Surface) -> String {
        match &self.value {
            Some(value) => surface.setting(&self.name, value),
            None => surface.parameter(&self.name),
        }
    }
}

/// An argument rejected before any work starts; rendered in the caller's surface spelling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArgumentError {
    /// A value failed to parse; `path` is a JSON path such as `requests[3].max_bytes`.
    Invalid { path: String, message: String },
    /// An argument the tool does not define; `name` may be indexed, as `requests[3].proxy`.
    Unknown { name: String },
    /// A cross-field rule; `template` refers to `parameters` as `{0}`, `{1}`, and so on.
    Rule {
        template: &'static str,
        parameters: Vec<Parameter>,
    },
    /// A rule broken by one element of an argument list, such as `requests[3]`.
    Element { path: String, error: Box<Self> },
}

impl ArgumentError {
    pub fn rule(template: &'static str, parameters: impl Into<Vec<Parameter>>) -> Self {
        Self::Rule {
            template,
            parameters: parameters.into(),
        }
    }

    /// Places the error inside list element `path`, as `requests[3]`.
    pub fn within(self, path: &str) -> Self {
        match self {
            Self::Invalid {
                path: inner,
                message,
            } => Self::Invalid {
                path: join_path(path, &inner),
                message,
            },
            Self::Unknown { name } => Self::Unknown {
                name: join_path(path, &name),
            },
            rule => Self::Element {
                path: path.to_owned(),
                error: Box::new(rule),
            },
        }
    }

    pub fn render(&self, surface: Surface) -> String {
        match self {
            Self::Invalid { path, message } if path.is_empty() => {
                format!("invalid arguments for {}: {message}", surface.operation())
            }
            Self::Invalid { path, message } if surface.is_command_line() => {
                format!("invalid {}: {message}", surface.parameter(path))
            }
            Self::Invalid { path, message } => format!("invalid '{path}': {message}"),
            Self::Unknown { name } if surface.is_command_line() => {
                format!("unexpected argument {}", surface.parameter(name))
            }
            Self::Unknown { name } => {
                format!("unknown argument '{name}' for {}", surface.operation())
            }
            Self::Rule {
                template,
                parameters,
            } => {
                let mut message = (*template).to_owned();
                for (index, parameter) in parameters.iter().enumerate() {
                    message = message.replace(&format!("{{{index}}}"), &parameter.render(surface));
                }
                debug_assert!(
                    !message.contains("{0}"),
                    "rule template has unfilled placeholders: {template}"
                );
                message
            }
            Self::Element { path, error } => format!("{path}: {}", error.render(surface)),
        }
    }
}

fn join_path(prefix: &str, path: &str) -> String {
    if path.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}.{path}")
    }
}

/// Kind of the configured Chrome DevTools Protocol endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CdpEndpoint {
    /// A loopback `ws://<host>/devtools/page/<id>` tab, the only target of passive attach.
    LoopbackPage,
    /// Any other endpoint, such as a browser-level `/devtools/browser` endpoint.
    Other,
}

impl CdpEndpoint {
    fn classify(url: &str) -> Self {
        if crate::transport::cdp::validate_loopback_page_cdp_url(url).is_ok() {
            Self::LoopbackPage
        } else {
            Self::Other
        }
    }
}

/// Runtime facts the validators need, read from a `RuntimeConfig` before any runtime starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ValidationContext {
    /// The configured CDP endpoint, if any.
    pub cdp_endpoint: Option<CdpEndpoint>,
    /// Whether an explicit proxy is configured.
    pub proxy: bool,
}

impl ValidationContext {
    pub fn new(config: &crate::context::RuntimeConfig) -> Self {
        Self {
            cdp_endpoint: config
                .resolve_cdp_url()
                .map(|url| CdpEndpoint::classify(&url)),
            proxy: config.proxy.is_active(),
        }
    }
}

/// Treats `null` values and empty arrays as absent, so the parameter's default applies.
pub fn remove_absent(arguments: &mut Map<String, Value>) {
    arguments.retain(|_, value| !is_absent(value));
}

pub(crate) fn is_absent(value: &Value) -> bool {
    value.is_null() || value.as_array().is_some_and(Vec::is_empty)
}

/// Rejects arguments that are not in the permitted property slice.
pub(crate) fn reject_unknown_keys(
    arguments: &Map<String, Value>,
    allowed_keys: &[String],
) -> Result<(), ArgumentError> {
    match arguments.keys().find(|name| !allowed_keys.contains(name)) {
        Some(name) => Err(ArgumentError::Unknown { name: name.clone() }),
        None => Ok(()),
    }
}

/// Parameter names declared by the input schema of `T`, in declaration order.
pub fn property_names<T: JsonSchema>() -> Vec<String> {
    catalog_input_schema::<T>()["properties"]
        .as_object()
        .expect("argument schema declares properties")
        .keys()
        .cloned()
        .collect()
}

/// Deserializes one argument group from a tool's argument object.
///
/// Groups parse independently instead of through `#[serde(flatten)]`, which drops the
/// parameter path from error messages.
pub fn parse_group<T: DeserializeOwned>(
    arguments: &Map<String, Value>,
) -> Result<T, ArgumentError> {
    let track = PathTracker::default();
    T::deserialize(TrackedMapDeserializer {
        map: arguments,
        track: &track,
    })
    .map_err(|error| ArgumentError::Invalid {
        path: track.take_error_path(),
        message: error.to_string(),
    })
}

enum PathSegment {
    Key(String),
    Index(usize),
}

#[derive(Default)]
struct PathTracker {
    stack: RefCell<Vec<PathSegment>>,
    error_path: RefCell<Option<String>>,
}

impl PathTracker {
    fn push_key(&self, key: &str) {
        self.stack
            .borrow_mut()
            .push(PathSegment::Key(key.to_owned()));
    }

    fn push_index(&self, index: usize) {
        self.stack.borrow_mut().push(PathSegment::Index(index));
    }

    fn pop(&self) {
        self.stack.borrow_mut().pop();
    }

    fn capture_error(&self) {
        let mut slot = self.error_path.borrow_mut();
        if slot.is_some() {
            return;
        }
        let stack = self.stack.borrow();
        let mut rendered = String::new();
        for segment in stack.iter() {
            match segment {
                PathSegment::Key(key) => {
                    if !rendered.is_empty() {
                        rendered.push('.');
                    }
                    rendered.push_str(key);
                }
                PathSegment::Index(index) => {
                    use std::fmt::Write as _;
                    let _ = write!(rendered, "[{index}]");
                }
            }
        }
        *slot = Some(rendered);
    }

    fn take_error_path(&self) -> String {
        self.error_path.borrow_mut().take().unwrap_or_default()
    }
}

struct TrackedMapDeserializer<'de, 't> {
    map: &'de Map<String, Value>,
    track: &'t PathTracker,
}

impl<'de> Deserializer<'de> for TrackedMapDeserializer<'de, '_> {
    type Error = serde_json::Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_map(TrackedMapAccess {
            iter: self.map.iter(),
            pending: None,
            track: self.track,
        })
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

struct TrackedValue<'de, 't> {
    value: &'de Value,
    track: &'t PathTracker,
}

impl<'de> Deserializer<'de> for TrackedValue<'de, '_> {
    type Error = serde_json::Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self.value {
            Value::Array(items) => visitor.visit_seq(TrackedSeqAccess {
                iter: items.iter().enumerate(),
                track: self.track,
            }),
            Value::Object(map) => visitor.visit_map(TrackedMapAccess {
                iter: map.iter(),
                pending: None,
                track: self.track,
            }),
            _ => self.value.deserialize_any(visitor),
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self.value {
            Value::Null => visitor.visit_none(),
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

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self.value {
            Value::Array(items) => visitor.visit_seq(TrackedSeqAccess {
                iter: items.iter().enumerate(),
                track: self.track,
            }),
            _ => self.value.deserialize_seq(visitor),
        }
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        match self.value {
            Value::Array(items) => visitor.visit_seq(TrackedSeqAccess {
                iter: items.iter().enumerate(),
                track: self.track,
            }),
            _ => self.value.deserialize_tuple(len, visitor),
        }
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        match self.value {
            Value::Array(items) => visitor.visit_seq(TrackedSeqAccess {
                iter: items.iter().enumerate(),
                track: self.track,
            }),
            _ => self.value.deserialize_tuple_struct(name, len, visitor),
        }
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self.value {
            Value::Object(map) => visitor.visit_map(TrackedMapAccess {
                iter: map.iter(),
                pending: None,
                track: self.track,
            }),
            _ => self.value.deserialize_map(visitor),
        }
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        match self.value {
            Value::Object(map) => visitor.visit_map(TrackedMapAccess {
                iter: map.iter(),
                pending: None,
                track: self.track,
            }),
            Value::Array(items) => visitor.visit_seq(TrackedSeqAccess {
                iter: items.iter().enumerate(),
                track: self.track,
            }),
            _ => self.value.deserialize_struct(name, fields, visitor),
        }
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        match self.value {
            Value::Object(map) if map.len() == 1 => {
                let (variant, payload) = map.iter().next().expect("checked len == 1");
                visitor.visit_enum(TrackedEnumAccess {
                    variant,
                    payload,
                    track: self.track,
                })
            }
            _ => self.value.deserialize_enum(name, variants, visitor),
        }
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_bool(visitor)
    }

    fn deserialize_i8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_i8(visitor)
    }

    fn deserialize_i16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_i16(visitor)
    }

    fn deserialize_i32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_i32(visitor)
    }

    fn deserialize_i64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_i64(visitor)
    }

    fn deserialize_i128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_i128(visitor)
    }

    fn deserialize_u8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_u8(visitor)
    }

    fn deserialize_u16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_u16(visitor)
    }

    fn deserialize_u32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_u32(visitor)
    }

    fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_u64(visitor)
    }

    fn deserialize_u128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_u128(visitor)
    }

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_f32(visitor)
    }

    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_f64(visitor)
    }

    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_char(visitor)
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_str(visitor)
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_string(visitor)
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_bytes(visitor)
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_byte_buf(visitor)
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_unit(visitor)
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.value.deserialize_unit_struct(name, visitor)
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_identifier(visitor)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.value.deserialize_ignored_any(visitor)
    }
}

struct TrackedMapAccess<'de, 't> {
    iter: serde_json::map::Iter<'de>,
    pending: Option<(&'de str, &'de Value)>,
    track: &'t PathTracker,
}

impl<'de> de::MapAccess<'de> for TrackedMapAccess<'de, '_> {
    type Error = serde_json::Error;

    fn next_key_seed<K: de::DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        let Some((key, value)) = self.iter.next() else {
            return Ok(None);
        };
        self.pending = Some((key.as_str(), value));
        seed.deserialize(de::value::BorrowedStrDeserializer::<serde_json::Error>::new(key.as_str()))
            .map(Some)
    }

    fn next_value_seed<V: de::DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        let (key, value) = self
            .pending
            .take()
            .expect("next_value_seed called without preceding next_key_seed");
        self.track.push_key(key);
        let result = seed.deserialize(TrackedValue {
            value,
            track: self.track,
        });
        if result.is_err() {
            self.track.capture_error();
        }
        self.track.pop();
        result
    }
}

struct TrackedSeqAccess<'de, 't> {
    iter: std::iter::Enumerate<std::slice::Iter<'de, Value>>,
    track: &'t PathTracker,
}

impl<'de> de::SeqAccess<'de> for TrackedSeqAccess<'de, '_> {
    type Error = serde_json::Error;

    fn next_element_seed<T: de::DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Self::Error> {
        let Some((index, value)) = self.iter.next() else {
            return Ok(None);
        };
        self.track.push_index(index);
        let result = seed.deserialize(TrackedValue {
            value,
            track: self.track,
        });
        if result.is_err() {
            self.track.capture_error();
        }
        self.track.pop();
        result.map(Some)
    }
}

struct TrackedEnumAccess<'de, 't> {
    variant: &'de str,
    payload: &'de Value,
    track: &'t PathTracker,
}

impl<'de, 't> de::EnumAccess<'de> for TrackedEnumAccess<'de, 't> {
    type Error = serde_json::Error;
    type Variant = TrackedVariantAccess<'de, 't>;

    fn variant_seed<V: de::DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), Self::Error> {
        let key = seed.deserialize(
            de::value::BorrowedStrDeserializer::<serde_json::Error>::new(self.variant),
        )?;
        Ok((
            key,
            TrackedVariantAccess {
                variant: self.variant,
                payload: self.payload,
                track: self.track,
            },
        ))
    }
}

struct TrackedVariantAccess<'de, 't> {
    variant: &'de str,
    payload: &'de Value,
    track: &'t PathTracker,
}

impl<'de> de::VariantAccess<'de> for TrackedVariantAccess<'de, '_> {
    type Error = serde_json::Error;

    fn unit_variant(self) -> Result<(), Self::Error> {
        self.payload.deserialize_unit(de::IgnoredAny).map(|_| ())
    }

    fn newtype_variant_seed<T: de::DeserializeSeed<'de>>(
        self,
        seed: T,
    ) -> Result<T::Value, Self::Error> {
        self.track.push_key(self.variant);
        let result = seed.deserialize(TrackedValue {
            value: self.payload,
            track: self.track,
        });
        if result.is_err() {
            self.track.capture_error();
        }
        self.track.pop();
        result
    }

    fn tuple_variant<V: Visitor<'de>>(
        self,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.track.push_key(self.variant);
        let result = TrackedValue {
            value: self.payload,
            track: self.track,
        }
        .deserialize_tuple(len, visitor);
        if result.is_err() {
            self.track.capture_error();
        }
        self.track.pop();
        result
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.track.push_key(self.variant);
        let result = TrackedValue {
            value: self.payload,
            track: self.track,
        }
        .deserialize_struct("", fields, visitor);
        if result.is_err() {
            self.track.capture_error();
        }
        self.track.pop();
        result
    }
}

fn schema_generator() -> SchemaGenerator {
    SchemaSettings::draft2020_12()
        .with(|settings| {
            settings.inline_subschemas = true;
            settings.meta_schema = None;
        })
        .into_generator()
}

/// Full input schema for the `pleb schema` catalog: complete descriptions, nullable types, and defaults.
pub fn catalog_input_schema<T: JsonSchema>() -> Value {
    let mut schema = schema_generator().into_root_schema_for::<T>().to_value();
    let root = schema.as_object_mut().expect("input schema is an object");
    root.remove("title");
    schema
}

/// Compacts the catalog schema for discovery. Full descriptions remain in the catalog.
pub(crate) fn compact_tool_input(mut schema: Value) -> Value {
    remove_descriptions(&mut schema);
    compact_schema(&mut schema);
    schema
}

fn remove_descriptions(schema: &mut Value) {
    match schema {
        Value::Object(object) => {
            object.remove("description");
            object.values_mut().for_each(remove_descriptions);
        }
        Value::Array(items) => items.iter_mut().for_each(remove_descriptions),
        _ => {}
    }
}

/// Drops members that cost catalog bytes without constraining input: integer `format`
/// annotations, `null`/`false`/empty defaults, the `null` member of optional types and
/// enums, `minLength: 1` beside a pattern that requires a non-whitespace character.
fn compact_schema(schema: &mut Value) {
    match schema {
        Value::Object(object) => {
            if object
                .get("format")
                .and_then(Value::as_str)
                .is_some_and(|format| format.starts_with("int") || format.starts_with("uint"))
            {
                object.remove("format");
            }
            if object.get("default").is_some_and(|default| {
                default.is_null()
                    || *default == Value::Bool(false)
                    || default.as_array().is_some_and(Vec::is_empty)
            }) {
                object.remove("default");
            }
            if let Some(Value::Array(types)) = object.get("type") {
                let present: Vec<_> = types.iter().filter(|kind| *kind != "null").collect();
                if let [only] = present[..] {
                    let only = only.clone();
                    object.insert("type".into(), only);
                    if let Some(Value::Array(members)) = object.get_mut("enum") {
                        members.retain(|member| !member.is_null());
                    }
                }
            }
            // Both patterns require a non-whitespace character, so they already reject empty text.
            if object.get("minLength") == Some(&Value::from(1))
                && object
                    .get("pattern")
                    .and_then(Value::as_str)
                    .is_some_and(|pattern| pattern == r"\S" || pattern == HTTP_URL_PATTERN)
            {
                object.remove("minLength");
            }
            if let Some(variants) = documented_variants(object) {
                object.remove("oneOf");
                object.insert("type".into(), "string".into());
                object.insert("enum".into(), variants.into());
            }
            object.values_mut().for_each(compact_schema);
        }
        Value::Array(items) => items.iter_mut().for_each(compact_schema),
        _ => {}
    }
}

/// The values of an enum whose variants carry doc comments, which schemars emits as a
/// `oneOf` of string `const` schemas.
fn documented_variants(object: &Map<String, Value>) -> Option<Vec<Value>> {
    object
        .get("oneOf")?
        .as_array()?
        .iter()
        .map(|variant| {
            variant
                .get("const")
                .filter(|value| value.is_string())
                .cloned()
        })
        .collect()
}

/// Integer constrained to `MIN..=MAX` with default `DEFAULT`, parsed identically from
/// command-line text and MCP JSON (where integral floats such as `5.0` are accepted).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Bounded<const MIN: u64, const MAX: u64, const DEFAULT: u64 = MIN>(u64);

impl<const MIN: u64, const MAX: u64, const DEFAULT: u64> Bounded<MIN, MAX, DEFAULT> {
    /// Greatest accepted value.
    pub const MAX: u64 = MAX;
    /// Value taken when the parameter is absent.
    pub const DEFAULT: u64 = DEFAULT;
    const DEFAULT_IN_RANGE: () = assert!(MIN <= DEFAULT && DEFAULT <= MAX && MIN <= MAX);

    pub fn new(value: u64) -> Result<Self, String> {
        if (MIN..=MAX).contains(&value) {
            Ok(Self(value))
        } else {
            Err(Self::range_message())
        }
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    pub fn as_usize(self) -> usize {
        usize::try_from(self.0).unwrap_or(usize::MAX)
    }

    fn range_message() -> String {
        if MAX == u64::MAX {
            format!("must be at least {MIN}")
        } else {
            format!("must be between {MIN} and {MAX}")
        }
    }

    fn expectation() -> String {
        if MAX == u64::MAX {
            format!("an integer of at least {MIN}")
        } else {
            format!("an integer between {MIN} and {MAX}")
        }
    }
}

impl<const MIN: u64, const MAX: u64, const DEFAULT: u64> Default for Bounded<MIN, MAX, DEFAULT> {
    fn default() -> Self {
        let () = Self::DEFAULT_IN_RANGE;
        Self(DEFAULT)
    }
}

impl<const MIN: u64, const MAX: u64, const DEFAULT: u64> fmt::Display
    for Bounded<MIN, MAX, DEFAULT>
{
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl<const MIN: u64, const MAX: u64, const DEFAULT: u64> FromStr for Bounded<MIN, MAX, DEFAULT> {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let value = text
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("expected {}", Self::expectation()))?;
        Self::new(value)
    }
}

impl<const MIN: u64, const MAX: u64, const DEFAULT: u64> Serialize for Bounded<MIN, MAX, DEFAULT> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(self.0)
    }
}

impl<'de, const MIN: u64, const MAX: u64, const DEFAULT: u64> Deserialize<'de>
    for Bounded<MIN, MAX, DEFAULT>
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BoundedVisitor<const MIN: u64, const MAX: u64, const DEFAULT: u64>;

        impl<const MIN: u64, const MAX: u64, const DEFAULT: u64> Visitor<'_>
            for BoundedVisitor<MIN, MAX, DEFAULT>
        {
            type Value = Bounded<MIN, MAX, DEFAULT>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&Bounded::<MIN, MAX, DEFAULT>::expectation())
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Bounded::new(value).map_err(E::custom)
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                u64::try_from(value)
                    .map_err(|_| E::custom(Bounded::<MIN, MAX, DEFAULT>::range_message()))
                    .and_then(|value| self.visit_u64(value))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                // u64::MAX rounds up to 2^64 as f64, which is outside the integer range.
                if value.is_finite()
                    && value.fract() == 0.0
                    && value >= 0.0
                    && value < u64::MAX as f64
                {
                    self.visit_u64(value as u64)
                } else if value.is_finite() && value.fract() == 0.0 {
                    Err(E::custom(Bounded::<MIN, MAX, DEFAULT>::range_message()))
                } else {
                    Err(E::invalid_type(de::Unexpected::Float(value), &self))
                }
            }
        }

        deserializer.deserialize_any(BoundedVisitor::<MIN, MAX, DEFAULT>)
    }
}

impl<const MIN: u64, const MAX: u64, const DEFAULT: u64> JsonSchema for Bounded<MIN, MAX, DEFAULT> {
    fn schema_name() -> Cow<'static, str> {
        format!("Bounded_{MIN}_{MAX}").into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        let mut schema = json_schema!({"type": "integer", "minimum": MIN});
        if MAX != u64::MAX {
            schema.insert("maximum".into(), MAX.into());
        }
        schema
    }
}

/// Text that is not empty after trimming surrounding whitespace.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct NonblankString(String);

impl NonblankString {
    pub fn new(text: &str) -> Result<Self, &'static str> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            Err("must not be blank")
        } else {
            Ok(Self(trimmed.to_owned()))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for NonblankString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for NonblankString {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::new(text)
    }
}

impl<'de> Deserialize<'de> for NonblankString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new(&text).map_err(de::Error::custom)
    }
}

impl JsonSchema for NonblankString {
    fn schema_name() -> Cow<'static, str> {
        "NonblankString".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"type": "string", "minLength": 1, "pattern": r"\S"})
    }
}

/// Accepts a list, or a bare string as a list of one.
pub(crate) fn one_or_many<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<NonblankString>, D::Error> {
    struct OneOrMany;

    impl<'de> Visitor<'de> for OneOrMany {
        type Value = Vec<NonblankString>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a string or a list of strings")
        }

        fn visit_str<E: de::Error>(self, text: &str) -> Result<Self::Value, E> {
            NonblankString::new(text)
                .map(|text| vec![text])
                .map_err(E::custom)
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, items: A) -> Result<Self::Value, A::Error> {
            Vec::deserialize(de::value::SeqAccessDeserializer::new(items))
        }
    }

    deserializer.deserialize_any(OneOrMany)
}

/// Calendar date in strict ISO `YYYY-MM-DD` form.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct IsoDate(String);

impl IsoDate {
    pub fn new(text: &str) -> Result<Self, &'static str> {
        let trimmed = text.trim();
        if crate::calendar::is_iso_date(trimmed) {
            Ok(Self(trimmed.to_owned()))
        } else {
            Err("expected a valid YYYY-MM-DD date")
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for IsoDate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for IsoDate {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::new(text)
    }
}

impl<'de> Deserialize<'de> for IsoDate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new(&text).map_err(de::Error::custom)
    }
}

impl JsonSchema for IsoDate {
    fn schema_name() -> Cow<'static, str> {
        "IsoDate".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"type": "string", "pattern": r"^\d{4}-\d{2}-\d{2}$"})
    }
}

/// Syntactically valid `http` or `https` URL; authority checks happen during validation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HttpUrl(url::Url);

impl HttpUrl {
    pub fn as_url(&self) -> &url::Url {
        &self.0
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl FromStr for HttpUrl {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        crate::fetch::parse_http_url(text.trim())
            .map(Self)
            .map_err(|error| error.to_string())
    }
}

impl fmt::Display for HttpUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl Serialize for HttpUrl {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.as_str())
    }
}

impl<'de> Deserialize<'de> for HttpUrl {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(de::Error::custom)
    }
}

impl JsonSchema for HttpUrl {
    fn schema_name() -> Cow<'static, str> {
        "HttpUrl".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"type": "string", "minLength": 1, "pattern": HTTP_URL_PATTERN})
    }
}

/// SHA-256 digest written as 64 hexadecimal digits, normalized to lowercase.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct Sha256Digest(String);

impl std::ops::Deref for Sha256Digest {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl FromStr for Sha256Digest {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() != 64 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("expected a SHA-256 digest of exactly 64 hexadecimal digits".to_owned());
        }
        Ok(Self(text.to_ascii_lowercase()))
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl<'de> Deserialize<'de> for Sha256Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(de::Error::custom)
    }
}

impl JsonSchema for Sha256Digest {
    fn schema_name() -> Cow<'static, str> {
        "Sha256Digest".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string", "minLength": 64, "maxLength": 64, "pattern": SHA256_PATTERN
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Sample group.
    #[derive(Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
    #[serde(default)]
    struct SampleGroup {
        /// Query text.
        ///
        /// Second paragraph, shown only by `--help` and `pleb schema`.
        focus: Option<NonblankString>,
        /// Result count.
        limit: SearchLimit,
        /// Bypass the cache.
        no_cache: bool,
        /// Section selectors.
        sections: Vec<NonblankString>,
    }

    fn parse(arguments: Value) -> Result<SampleGroup, ArgumentError> {
        let Value::Object(mut arguments) = arguments else {
            unreachable!("arguments are an object");
        };
        remove_absent(&mut arguments);
        parse_group(&arguments)
    }

    #[test]
    fn bounded_values_parse_identically_from_text_and_json() {
        assert_eq!("20".parse::<SearchLimit>().unwrap().get(), 20);
        assert_eq!(parse(json!({"limit": 5.0})).unwrap().limit.get(), 5);
        let text_error = "21".parse::<SearchLimit>().unwrap_err();
        assert_eq!(text_error, "must be between 1 and 20");
        assert_eq!(
            parse(json!({"limit": 21})).unwrap_err(),
            ArgumentError::Invalid {
                path: "limit".into(),
                message: text_error,
            }
        );
        assert!(parse(json!({"limit": 1.5})).is_err());
        assert!(parse(json!({"limit": -1})).is_err());
        assert_eq!("0".parse::<ByteCount>().unwrap_err(), "must be at least 1");
        let byte_count = |value: Value| serde_json::from_value::<ByteCount>(value);
        assert_eq!(byte_count(json!(u64::MAX)).unwrap().get(), u64::MAX);
        for value in [
            json!(2.0_f64.powi(64)),
            json!(f64::NAN),
            json!("2"),
            json!(true),
        ] {
            assert!(byte_count(value.clone()).is_err(), "{value}");
        }
    }

    #[test]
    fn absent_values_take_defaults_and_errors_name_the_parameter() {
        assert_eq!(
            parse(json!({"focus": null, "sections": [], "limit": null})).unwrap(),
            SampleGroup::default()
        );
        assert_eq!(SampleGroup::default().limit.get(), 5);
        let error = parse(json!({"focus": "  "})).unwrap_err();
        assert_eq!(
            error.render(Surface::McpFetch),
            "invalid 'focus': must not be blank"
        );
        let error = parse(json!({"sections": ["Setup", 7]}))
            .unwrap_err()
            .within("requests[3]");
        assert!(
            error
                .render(Surface::McpFetch)
                .starts_with("invalid 'requests[3].sections[1]': invalid type: integer `7`"),
            "{error:?}"
        );
    }

    #[test]
    fn rules_spell_parameters_on_each_surface() {
        let error = ArgumentError::rule(
            "{0} cannot be combined with {1}",
            [
                Parameter::named("sections"),
                Parameter::set_to("render", "cronet"),
            ],
        );
        assert_eq!(
            error.render(Surface::CliFetch),
            "--section cannot be combined with --render cronet"
        );
        assert_eq!(
            error.render(Surface::McpFetch),
            "'sections' cannot be combined with render=\"cronet\""
        );
        assert_eq!(
            error.within("requests[2]").render(Surface::McpFetch),
            "requests[2]: 'sections' cannot be combined with render=\"cronet\""
        );
    }

    #[test]
    fn tool_schema_keeps_only_constraining_members() {
        assert_eq!(
            compact_tool_input(catalog_input_schema::<SampleGroup>()),
            json!({
                "type": "object",
                "properties": {
                    "focus": {"type": "string", "pattern": r"\S"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 20, "default": 5},
                    "no_cache": {"type": "boolean"},
                    "sections": {"type": "array", "items": {"type": "string", "pattern": r"\S"}}
                }
            })
        );
        let catalog = catalog_input_schema::<SampleGroup>();
        assert_eq!(
            catalog["properties"]["focus"]["description"],
            "Query text.\n\nSecond paragraph, shown only by `--help` and `pleb schema`."
        );
    }

    #[test]
    fn parse_group_tracks_nested_object_array_and_root_paths() {
        #[derive(Debug, Deserialize)]
        struct Nested {
            #[allow(dead_code)]
            required: String,
            #[allow(dead_code)]
            items: Vec<NestedItem>,
        }

        #[derive(Debug, Deserialize)]
        struct NestedItem {
            #[allow(dead_code)]
            count: SearchLimit,
        }

        let Value::Object(missing_root) = json!({"items": []}) else {
            unreachable!()
        };
        let err = parse_group::<Nested>(&missing_root).unwrap_err();
        assert!(matches!(err, ArgumentError::Invalid { ref path, .. } if path.is_empty()));

        let Value::Object(bad_nested) =
            json!({"required": "ok", "items": [{"count": 2}, {"count": 99}]})
        else {
            unreachable!()
        };
        assert_eq!(
            parse_group::<Nested>(&bad_nested).unwrap_err(),
            ArgumentError::Invalid {
                path: "items[1].count".into(),
                message: "must be between 1 and 20".into(),
            }
        );
    }
}
