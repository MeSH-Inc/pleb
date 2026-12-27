//! Low-level invocation surface, argument value primitives, and boolean environment flag parsing (Layer 0).
//!
//! Lives at Layer 0 so lower-layer engines (`src/history/`, `src/stats/`, `src/extract/`,
//! `src/fetch/`, `src/crawl.rs`, `src/search/`) and higher-layer argument/runtime modules
//! share surface attribution, error rendering, and bounded scalar types without introducing
//! upward DAG dependencies.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};

/// Pattern of a SHA-256 digest parameter.
pub const SHA256_PATTERN: &str = "^[0-9a-fA-F]{64}$";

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

/// Structured data payload format detected from MIME type or filename extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataFormat {
    Json,
    Ndjson,
    Csv,
    Tsv,
}

impl DataFormat {
    pub fn label(self) -> &'static str {
        match self {
            Self::Json => "JSON",
            Self::Ndjson => "NDJSON",
            Self::Csv => "CSV",
            Self::Tsv => "TSV",
        }
    }
}

/// Structural priority tier for discovered HTML navigation links.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum LinkPriority {
    Content,
    #[default]
    Normal,
    Chrome,
}

/// Surface from which a pleb operation was invoked.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CallerSurface {
    #[default]
    Cli,
    Mcp,
}

impl CallerSurface {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Mcp => "mcp",
        }
    }
}

macro_rules! cli_runtime_error_kinds {
    ($($variant:ident => $kind:literal,)+) => {
        /// Typed error kind for CLI and wire runtime errors outside `FetchError` and `EvidenceError`.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum CliRuntimeErrorKind {
            $($variant,)+
        }

        impl CliRuntimeErrorKind {
            pub const ERROR_KINDS: &'static [&'static str] = &[$($kind),+];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $kind,)+
                }
            }
        }
    };
}

cli_runtime_error_kinds! {
    AuthError => "auth_error",
    ContextError => "context_error",
    CrawlError => "crawl_error",
    DaemonError => "daemon_error",
    DialogUnavailable => "dialog_unavailable",
    ExtractError => "extract_error",
    HookError => "hook_error",
    Interrupted => "interrupted",
    IoError => "io_error",
    MapError => "map_error",
    McpError => "mcp_error",
    NotFound => "not_found",
    RuntimeError => "runtime_error",
    SearchError => "search_error",
    SerializationError => "serialization_error",
    SessionError => "session_error",
    SetupError => "setup_error",
    SkillError => "skill_error",
    StatsError => "stats_error",
    StatusError => "status_error",
    WireLimit => "wire_limit",
}

/// Parses one boolean flag value from the shared `PLEB_*` vocabulary: `1`, `true`, `yes`,
/// or `on` enable; `0`, `false`, `no`, `off`, or empty disable (trimmed, ASCII
/// case-insensitive). Returns `None` for anything else.
pub fn parse_flag_value(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" | "" => Some(false),
        _ => None,
    }
}

/// Reports whether boolean environment flag `name` is set to an enabling value.
pub fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| parse_flag_value(&v) == Some(true))
}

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
            command_line_flag(name)
        } else {
            format!("'{name}'")
        }
    }

    /// Spells parameter `name` set to `value`, as `--render cronet` or `render="cronet"`.
    pub fn setting(self, name: &str, value: &str) -> String {
        if self.is_command_line() {
            format!("{} {value}", command_line_flag(name))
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

/// Maps a shared snake_case field identifier to its `pleb` CLI long flag spelling.
/// Verified against `clap::CommandFactory` by `surface_flags_match_cli_command`.
fn command_line_flag(name: &str) -> String {
    match name {
        "expected_sha256" => "--expect-sha256".to_owned(),
        "sections" => "--section".to_owned(),
        "resource_kinds" => "--resource-kind".to_owned(),
        _ => format!("--{}", name.replace('_', "-")),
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

        impl<const MIN: u64, const MAX: u64, const DEFAULT: u64> de::Visitor<'_>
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
