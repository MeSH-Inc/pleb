//! Low-level invocation surface and boolean environment flag parsing (Layer 0).
//!
//! Lives at Layer 0 so both lower-layer telemetry/history engines (`src/history/`,
//! `src/stats/`) and higher-layer runtime contexts (`src/context.rs`) can share
//! surface attribution without introducing upward DAG dependencies.

use serde::{Deserialize, Serialize};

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
