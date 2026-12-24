//! Low-level invocation surface and boolean environment flag parsing (Layer 0).
//!
//! Lives at Layer 0 so both lower-layer telemetry/history engines (`src/history/`,
//! `src/stats/`) and higher-layer runtime contexts (`src/context.rs`) can share
//! surface attribution without introducing upward DAG dependencies.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{de, Deserialize, Deserializer, Serialize};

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
