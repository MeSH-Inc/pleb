use std::fmt;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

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
        "warn,pleb=debug,rustls=warn"
    } else {
        "warn,pleb::mcp::upgrade=info,rustls=warn"
    };
    rust_log
        .filter(|val| !val.trim().is_empty())
        .and_then(TargetLogFilter::parse)
        .unwrap_or_else(|| TargetLogFilter::parse(default_spec).expect("static default log spec"))
}

pub fn build_daemon_log_filter(
    verbose: bool,
    quiet: bool,
    rust_log: Option<&str>,
) -> TargetLogFilter {
    let default_spec = if quiet {
        "error,rustls=error"
    } else if verbose {
        "warn,pleb=debug,rustls=warn"
    } else {
        "warn,pleb::daemon=info,rustls=warn"
    };
    rust_log
        .filter(|val| !val.trim().is_empty())
        .and_then(TargetLogFilter::parse)
        .unwrap_or_else(|| TargetLogFilter::parse(default_spec).expect("static daemon log spec"))
}

static MAX_LEVEL: AtomicU8 = AtomicU8::new(LevelFilter::Off as u8);
static GLOBAL_FILTER: OnceLock<TargetLogFilter> = OnceLock::new();
static INCLUDE_UTC_TIMESTAMPS: AtomicBool = AtomicBool::new(false);

pub fn init(verbose: bool, authenticated: bool) {
    let rust_log = std::env::var("RUST_LOG").ok();
    let filter = build_log_filter(verbose, authenticated, rust_log.as_deref());
    let max_level = filter.max_level() as u8;
    if GLOBAL_FILTER.set(filter).is_ok() {
        MAX_LEVEL.store(max_level, Ordering::Release);
    }
}

/// Initializes logging for the background `pleb daemon run` process: prefixes every
/// Rust log line with a UTC ISO-8601 timestamp and enables `pleb::daemon=info` by
/// default (unless `quiet` is set) so `daemon.log` records compact lifecycle events
/// without altering CLI stderr.
pub fn init_daemon(verbose: bool, quiet: bool) {
    let rust_log = std::env::var("RUST_LOG").ok();
    let filter = build_daemon_log_filter(verbose, quiet, rust_log.as_deref());
    let max_level = filter.max_level() as u8;
    if GLOBAL_FILTER.set(filter).is_ok() {
        INCLUDE_UTC_TIMESTAMPS.store(true, Ordering::Release);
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

fn format_utc_timestamp(now: SystemTime) -> String {
    let dur = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let days = (total_secs / 86_400) as i64;
    let sod = total_secs % 86_400;
    let hour = sod / 3_600;
    let min = (sod % 3_600) / 60;
    let sec = sod % 60;
    // Howard Hinnant's civil_from_days algorithm (proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

#[cold]
pub fn emit(level: Level, target: &str, args: fmt::Arguments<'_>) {
    let mut stderr = std::io::stderr().lock();
    if INCLUDE_UTC_TIMESTAMPS.load(Ordering::Relaxed) {
        let ts = format_utc_timestamp(SystemTime::now());
        let _ = writeln!(stderr, "{ts} {:>5} {target}: {args}", level.as_str());
    } else {
        let _ = writeln!(stderr, "{:>5} {target}: {args}", level.as_str());
    }
}

macro_rules! log_info {
    ($($arg:tt)+) => {{
        if $crate::log::enabled(module_path!(), $crate::log::Level::Info) {
            $crate::log::emit(
                $crate::log::Level::Info,
                module_path!(),
                format_args!($($arg)+),
            );
        }
    }};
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
pub(crate) use log_info as info;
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
        assert!(env_custom.allows("rustls::conn", Level::Warn));
        assert!(!env_custom.allows("rustls::conn", Level::Info));

        let daemon_default = build_daemon_log_filter(false, false, None);
        assert!(daemon_default.allows("pleb::daemon::server", Level::Info));
        assert!(!daemon_default.allows("pleb::daemon::server", Level::Debug));
        assert!(!daemon_default.allows("pleb::fetch", Level::Info));
        assert!(daemon_default.allows("pleb::fetch", Level::Warn));

        let daemon_quiet = build_daemon_log_filter(false, true, None);
        assert!(!daemon_quiet.allows("pleb::daemon::server", Level::Info));
        assert!(!daemon_quiet.allows("pleb::daemon::server", Level::Warn));
        assert!(daemon_quiet.allows("pleb::daemon::server", Level::Error));

        let daemon_quiet_beats_verbose = build_daemon_log_filter(true, true, None);
        assert!(!daemon_quiet_beats_verbose.allows("pleb::daemon::server", Level::Info));
        assert!(!daemon_quiet_beats_verbose.allows("pleb::daemon::server", Level::Debug));
        assert!(daemon_quiet_beats_verbose.allows("pleb::daemon::server", Level::Error));
    }

    #[test]
    fn utc_timestamp_formatter_handles_epoch_and_leap_day() {
        assert_eq!(format_utc_timestamp(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        // 2024-02-29T12:34:56.789Z = 1709210096s + 789ms
        let leap = UNIX_EPOCH + std::time::Duration::new(1_709_210_096, 789_000_000);
        assert_eq!(format_utc_timestamp(leap), "2024-02-29T12:34:56.789Z");
    }
}
