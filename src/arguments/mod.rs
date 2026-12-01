//! Typed option contract shared by the `pleb` command line and the MCP tools.
//!
//! Each option is declared once, as a field of an argument group. The group's
//! derives produce the clap flag, the MCP parameter, and the JSON Schema property;
//! each operation's validator owns every rule both interfaces share
//! (`docs/16-typed-option-contract.md`).

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use schemars::generate::SchemaSettings;
use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::de::{self, DeserializeOwned, Deserializer, Visitor};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

/// Pattern accepted for HTTP(S) URL parameters before full URL parsing.
pub const HTTP_URL_PATTERN: &str = r"^\s*[Hh][Tt][Tt][Pp][Ss]?:\s*\S";

/// Search result count.
pub type SearchLimit = Bounded<1, 20, 8>;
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
pub type ScrollSteps = Bounded<0, 20, 0>;
/// Concurrent requests in a command-line batch.
pub type BatchConcurrency = Bounded<1, 16, 4>;
/// Positive byte budget.
pub type ByteCount = Bounded<1, { u64::MAX }>;

/// How an interface spells parameter names in messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interface {
    /// Command-line flags such as `--max-bytes`.
    CommandLine,
    /// MCP tool arguments such as `max_bytes`.
    Mcp,
}

impl Interface {
    /// Spells parameter `name` (snake_case).
    pub fn parameter(self, name: &str) -> String {
        match self {
            Self::CommandLine => format!("--{}", name.replace('_', "-")),
            Self::Mcp => format!("'{name}'"),
        }
    }

    /// Spells parameter `name` (snake_case) set to `value`.
    pub fn setting(self, name: &str, value: &str) -> String {
        match self {
            Self::CommandLine => format!("--{} {value}", name.replace('_', "-")),
            Self::Mcp => format!("{name}=\"{value}\""),
        }
    }
}

/// A parameter mentioned by an [`ArgumentError`], optionally with the value that triggered it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parameter {
    name: &'static str,
    value: Option<&'static str>,
}

impl Parameter {
    pub const fn named(name: &'static str) -> Self {
        Self { name, value: None }
    }

    pub const fn set_to(name: &'static str, value: &'static str) -> Self {
        Self {
            name,
            value: Some(value),
        }
    }

    fn render(self, interface: Interface) -> String {
        match self.value {
            Some(value) => interface.setting(self.name, value),
            None => interface.parameter(self.name),
        }
    }
}

/// An argument rejected before any work starts; rendered in the caller's interface spelling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArgumentError {
    /// A value failed to parse; `path` is a JSON path such as `requests[3].max_bytes`.
    Invalid { path: String, message: String },
    /// An argument the tool does not define.
    Unknown { name: String, tool: &'static str },
    /// A cross-field rule; `template` refers to `parameters` as `{0}`, `{1}`, and so on.
    Rule {
        template: &'static str,
        parameters: Vec<Parameter>,
    },
}

impl ArgumentError {
    pub fn rule(template: &'static str, parameters: impl Into<Vec<Parameter>>) -> Self {
        Self::Rule {
            template,
            parameters: parameters.into(),
        }
    }

    /// Prefixes the path of an invalid value, as for `requests[3]`.
    pub fn within(self, prefix: &str) -> Self {
        match self {
            Self::Invalid { path, message } => Self::Invalid {
                path: format!("{prefix}.{path}"),
                message,
            },
            other => other,
        }
    }

    pub fn render(&self, interface: Interface) -> String {
        match self {
            Self::Invalid { path, message } => match interface {
                Interface::CommandLine => {
                    format!("invalid {}: {message}", interface.parameter(path))
                }
                Interface::Mcp => format!("invalid '{path}': {message}"),
            },
            Self::Unknown { name, tool } => match interface {
                Interface::CommandLine => {
                    format!("unexpected argument {}", interface.parameter(name))
                }
                Interface::Mcp => format!("unknown argument '{name}' for {tool}"),
            },
            Self::Rule {
                template,
                parameters,
            } => {
                let mut message = (*template).to_owned();
                for (index, parameter) in parameters.iter().enumerate() {
                    message =
                        message.replace(&format!("{{{index}}}"), &parameter.render(interface));
                }
                debug_assert!(
                    !message.contains("{0}"),
                    "rule template has unfilled placeholders: {template}"
                );
                message
            }
        }
    }
}

/// Treats `null` values and empty arrays as absent, so the parameter's default applies.
pub fn remove_absent(arguments: &mut Map<String, Value>) {
    arguments.retain(|_, value| !(value.is_null() || value.as_array().is_some_and(Vec::is_empty)));
}

/// Rejects arguments that are not properties of the tool's input schema.
pub fn reject_unknown(
    arguments: &Map<String, Value>,
    input_schema: &Value,
    tool: &'static str,
) -> Result<(), ArgumentError> {
    let properties = input_schema["properties"]
        .as_object()
        .expect("tool input schema declares properties");
    match arguments
        .keys()
        .find(|name| !properties.contains_key(*name))
    {
        Some(name) => Err(ArgumentError::Unknown {
            name: name.clone(),
            tool,
        }),
        None => Ok(()),
    }
}

/// Deserializes one argument group from a tool's argument object.
///
/// Groups parse independently instead of through `#[serde(flatten)]`, which drops the
/// parameter path from error messages.
pub fn parse_group<T: DeserializeOwned>(arguments: &Value) -> Result<T, ArgumentError> {
    serde_path_to_error::deserialize(arguments).map_err(|error| ArgumentError::Invalid {
        path: error.path().to_string(),
        message: error.inner().to_string(),
    })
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

/// Compact input schema for `tools/list`.
pub fn tool_input_schema<T: JsonSchema>() -> Value {
    let mut schema = catalog_input_schema::<T>();
    schema
        .as_object_mut()
        .expect("input schema is an object")
        .remove("description");
    compact_schema(&mut schema);
    schema
}

/// Drops members that cost catalog bytes without constraining input: integer `format`
/// annotations, `null`/`false`/empty defaults, the `null` member of optional types, and
/// every description paragraph after the first.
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
                }
            }
            if let Some(Value::String(description)) = object.get_mut("description") {
                if let Some((summary, _)) = description.split_once("\n\n") {
                    *description = summary.to_owned();
                }
            }
            object.values_mut().for_each(compact_schema);
        }
        Value::Array(items) => items.iter_mut().for_each(compact_schema),
        _ => {}
    }
}

/// Integer constrained to `MIN..=MAX` with default `DEFAULT`, parsed identically from
/// command-line text and MCP JSON (where integral floats such as `5.0` are accepted).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Bounded<const MIN: u64, const MAX: u64, const DEFAULT: u64 = MIN>(u64);

impl<const MIN: u64, const MAX: u64, const DEFAULT: u64> Bounded<MIN, MAX, DEFAULT> {
    /// Least accepted value.
    pub const MIN: u64 = MIN;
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

impl Sha256Digest {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Sha256Digest {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        crate::fetch::normalize_sha256_hex(text).map(Self)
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
            "type": "string", "minLength": 64, "maxLength": 64, "pattern": "^[0-9a-fA-F]{64}$"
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
        parse_group(&Value::Object(arguments))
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
    }

    #[test]
    fn absent_values_take_defaults_and_errors_name_the_parameter() {
        assert_eq!(
            parse(json!({"focus": null, "sections": [], "limit": null})).unwrap(),
            SampleGroup::default()
        );
        assert_eq!(SampleGroup::default().limit.get(), 8);
        let error = parse(json!({"focus": "  "})).unwrap_err();
        assert_eq!(
            error.render(Interface::Mcp),
            "invalid 'focus': must not be blank"
        );
        let error = parse(json!({"sections": ["Setup", 7]}))
            .unwrap_err()
            .within("requests[3]");
        assert!(
            error
                .render(Interface::Mcp)
                .starts_with("invalid 'requests[3].sections[1]': invalid type: integer `7`"),
            "{error:?}"
        );
    }

    #[test]
    fn rules_spell_parameters_in_each_interface() {
        let error = ArgumentError::rule(
            "{0} cannot be combined with {1}",
            [
                Parameter::named("no_navigate"),
                Parameter::set_to("render", "cronet"),
            ],
        );
        assert_eq!(
            error.render(Interface::CommandLine),
            "--no-navigate cannot be combined with --render cronet"
        );
        assert_eq!(
            error.render(Interface::Mcp),
            "'no_navigate' cannot be combined with render=\"cronet\""
        );
    }

    #[test]
    fn tool_schema_keeps_only_constraining_members() {
        assert_eq!(
            tool_input_schema::<SampleGroup>(),
            json!({
                "type": "object",
                "properties": {
                    "focus": {"description": "Query text.", "type": "string", "minLength": 1, "pattern": r"\S"},
                    "limit": {"description": "Result count.", "type": "integer", "minimum": 1, "maximum": 20, "default": 8},
                    "no_cache": {"description": "Bypass the cache.", "type": "boolean"},
                    "sections": {"description": "Section selectors.", "type": "array", "items": {"type": "string", "minLength": 1, "pattern": r"\S"}}
                }
            })
        );
        let catalog = catalog_input_schema::<SampleGroup>();
        assert_eq!(
            catalog["properties"]["focus"]["description"],
            "Query text.\n\nSecond paragraph, shown only by `--help` and `pleb schema`."
        );
    }
}
