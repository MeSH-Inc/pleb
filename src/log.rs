use std::fmt;
use std::io::Write as _;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Level {
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
    Trace = 5,
}

impl Level {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
            Self::Trace => "TRACE",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum LevelFilter {
    Off = 0,
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
    Trace = 5,
}

#[derive(Debug, Clone)]
pub struct TargetLogFilter {
    default_level: LevelFilter,
    directives: Vec<(String, LevelFilter)>,
}

impl TargetLogFilter {
    pub fn parse(spec: &str) -> Option<Self> {
        let mut default_level = LevelFilter::OFF;
        let mut directives = Vec::new();
        for raw in spec.split(',') {
            let item = raw.trim();
            if item.is_empty() {
                continue;
            }
            if let Some((target, level_str)) = item.split_once('=') {
                let target = target.trim();
                let level = parse_level_filter(level_str.trim())?;
                if target.is_empty() {
                    default_level = level;
                } else {
                    directives.push((target.to_string(), level));
                }
            } else if let Some(level) = parse_level_filter(item) {
                default_level = level;
            } else {
                directives.push((item.to_string(), LevelFilter::TRACE));
            }
        }
        Some(Self {
            default_level,
            directives,
        })
    }

    pub fn allows(&self, target: &str, level: Level) -> bool {
        let mut matched_len: Option<usize> = None;
        let mut matched_level = self.default_level;
        for (prefix, directive_level) in &self.directives {
            let matches = target == prefix
                || target
                    .strip_prefix(prefix.as_str())
                    .is_some_and(|rest| rest.starts_with("::"));
            if matches && matched_len.is_none_or(|prev| prefix.len() >= prev) {
                matched_len = Some(prefix.len());
                matched_level = *directive_level;
            }
        }
        (level as u8) <= (matched_level as u8)
    }

    pub fn max_level(&self) -> LevelFilter {
        self.directives
            .iter()
            .map(|(_, level)| *level)
            .fold(self.default_level, std::cmp::max)
    }
}

impl LevelFilter {
    pub const OFF: Self = Self::Off;
    pub const ERROR: Self = Self::Error;
    pub const WARN: Self = Self::Warn;
    pub const INFO: Self = Self::Info;
    pub const DEBUG: Self = Self::Debug;
    pub const TRACE: Self = Self::Trace;
}

fn parse_level_filter(raw: &str) -> Option<LevelFilter> {
    if raw.eq_ignore_ascii_case("off") {
        Some(LevelFilter::Off)
    } else if raw.eq_ignore_ascii_case("error") {
        Some(LevelFilter::Error)
    } else if raw.eq_ignore_ascii_case("warn") {
        Some(LevelFilter::Warn)
    } else if raw.eq_ignore_ascii_case("info") {
        Some(LevelFilter::Info)
    } else if raw.eq_ignore_ascii_case("debug") {
        Some(LevelFilter::Debug)
    } else if raw.eq_ignore_ascii_case("trace") {
        Some(LevelFilter::Trace)
    } else {
        None
    }
}

pub fn build_log_filter(
    verbose: bool,
    authenticated: bool,
    rust_log: Option<&str>,
) -> TargetLogFilter {
    if authenticated {
        // Non-overridable allowlist under AuthenticatedRuntime: ignore RUST_LOG
        // so dependency wire tracers can never dump Cookie/localStorage/CDP frame payloads.
        let auth_spec = if verbose {
            "off,pleb=debug"
        } else {
            "off,pleb=warn"
        };
        return TargetLogFilter::parse(auth_spec).expect("static auth log spec");
    }
    let default_spec = if verbose {
        "warn,pleb=debug,reqwest=warn,hyper=warn,hyper_util=warn,h2=warn,rustls=warn"
    } else {
        "warn,reqwest=warn,hyper=warn,hyper_util=warn,h2=warn,rustls=warn"
    };
    rust_log
        .filter(|val| !val.trim().is_empty())
        .and_then(TargetLogFilter::parse)
        .unwrap_or_else(|| TargetLogFilter::parse(default_spec).expect("static default log spec"))
}

static MAX_LEVEL: AtomicU8 = AtomicU8::new(LevelFilter::Off as u8);
static GLOBAL_FILTER: OnceLock<TargetLogFilter> = OnceLock::new();

pub fn init(verbose: bool, authenticated: bool) {
    let rust_log = std::env::var("RUST_LOG").ok();
    let filter = build_log_filter(verbose, authenticated, rust_log.as_deref());
    let max_level = filter.max_level() as u8;
    if GLOBAL_FILTER.set(filter).is_ok() {
        MAX_LEVEL.store(max_level, Ordering::Release);
    }
}

#[inline]
pub fn enabled(target: &str, level: Level) -> bool {
    if (level as u8) > MAX_LEVEL.load(Ordering::Relaxed) {
        return false;
    }
    GLOBAL_FILTER
        .get()
        .is_some_and(|filter| filter.allows(target, level))
}

#[cold]
pub fn emit(level: Level, target: &str, args: fmt::Arguments<'_>) {
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{:>5} {target}: {args}", level.as_str());
}

macro_rules! log_debug {
    ($($arg:tt)+) => {{
        if $crate::log::enabled(module_path!(), $crate::log::Level::Debug) {
            $crate::log::emit(
                $crate::log::Level::Debug,
                module_path!(),
                format_args!($($arg)+),
            );
        }
    }};
}

macro_rules! log_warn {
    ($($arg:tt)+) => {{
        if $crate::log::enabled(module_path!(), $crate::log::Level::Warn) {
            $crate::log::emit(
                $crate::log::Level::Warn,
                module_path!(),
                format_args!($($arg)+),
            );
        }
    }};
}

macro_rules! log_error {
    ($($arg:tt)+) => {{
        if $crate::log::enabled(module_path!(), $crate::log::Level::Error) {
            $crate::log::emit(
                $crate::log::Level::Error,
                module_path!(),
                format_args!($($arg)+),
            );
        }
    }};
}

pub(crate) use log_debug as debug;
pub(crate) use log_error as error;
pub(crate) use log_warn as warn;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_filter_enforces_authenticated_allowlist_and_target_specificity() {
        let auth_verbose =
            build_log_filter(true, true, Some("trace,tungstenite=trace,hyper=trace"));
        assert!(auth_verbose.allows("pleb::fetch", Level::Debug));
        assert!(!auth_verbose.allows("pleb::fetch", Level::Trace));
        assert!(!auth_verbose.allows("tungstenite::protocol", Level::Error));
        assert!(!auth_verbose.allows("hyper::client", Level::Error));
        assert!(!auth_verbose.allows("pleb_other", Level::Error));

        let env_custom = build_log_filter(false, false, Some("warn,pleb::crawl=debug,pleb=info"));
        assert!(env_custom.allows("pleb::crawl::sitemap", Level::Debug));
        assert!(env_custom.allows("pleb::fetch", Level::Info));
        assert!(!env_custom.allows("pleb::fetch", Level::Debug));
        assert!(env_custom.allows("reqwest::connect", Level::Warn));
        assert!(!env_custom.allows("reqwest::connect", Level::Info));
    }
}
