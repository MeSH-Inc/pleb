//! Command-line interface definition for the `pleb` binary.
//!
//! Lives in the library so tests and the reference generator can introspect
//! `Cli::command()`; `src/main.rs` only dispatches.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use schemars::JsonSchema;

use crate::arguments::evidence::{
    EvidenceCaptureArguments, EvidenceDeleteArguments, EvidenceDiffArguments,
    EvidenceImportArguments, EvidenceInitArguments, EvidenceListArguments, EvidenceReadArguments,
    EvidenceRecoverArguments, EvidenceSearchArguments, EvidenceVerifyArguments,
};
use crate::arguments::extract::ExtractArguments;
use crate::arguments::fetch::FetchArguments;
use crate::arguments::search::SearchArguments;
use crate::arguments::traversal::{CrawlArguments, MapArguments};
use crate::arguments::{BatchConcurrency, Bounded, ByteCount};
use crate::auth::bundle::CredentialGroup;
use crate::auth::{CredentialProvider, CredentialStorage};
use crate::context::{McpProfile, RuntimeConfig};
use crate::schema::SchemaOperation;
use crate::setup;

#[derive(Args)]
#[command(
    name = "pleb",
    version,
    about = "Local, zero-telemetry web search, browser-grade fetch, and MCP server for AI agents"
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArguments,

    #[command(subcommand)]
    pub command: Command,
}

impl CommandFactory for Cli {
    fn command() -> clap::Command {
        Self::augment_args(clap::Command::new("pleb"))
    }
    fn command_for_update() -> clap::Command {
        Self::augment_args_for_update(clap::Command::new("pleb"))
    }
}

impl Parser for Cli {
    fn try_parse() -> Result<Self, clap::Error> {
        Self::try_parse_from(std::env::args_os())
    }
    fn parse() -> Self {
        Self::try_parse().unwrap_or_else(|e| e.exit())
    }
    fn parse_from<I, T>(args: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        Self::try_parse_from(args).unwrap_or_else(|e| e.exit())
    }
    fn try_parse_from<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let mut cmd = Self::command();
        let mut input = args.into_iter().map(Into::into).peekable();
        let mut args = Vec::new();
        args.extend(input.next());
        let mut subcommand = None;
        while let Some(mut arg) = input.next() {
            if arg == "--" {
                args.push(arg);
                args.extend(input);
                break;
            }
            if arg == "--state-dir" {
                args.push(arg);
                args.extend(input.next());
                continue;
            }
            if subcommand.is_none() {
                subcommand = arg.to_str().and_then(|name| cmd.find_subcommand(name));
            }
            if let (Some(sub), Some(value)) = (subcommand, input.peek()) {
                if (arg == "--focus" || arg == "--section" || arg == "--find")
                    && value
                        .to_str()
                        .is_some_and(|s| literal_selector(&cmd, sub, s))
                {
                    arg.push("=");
                    arg.push(input.next().unwrap());
                }
            }
            args.push(arg);
        }
        let mut matches = cmd.try_get_matches_from_mut(args)?;
        let explicit_robots = matches.subcommand_matches("fetch").is_some_and(|sub| {
            sub.value_source("robots") == Some(clap::parser::ValueSource::CommandLine)
        });
        let cli = Self::from_arg_matches_mut(&mut matches).map_err(|e| e.format(&mut cmd))?;
        if cli.global.json
            && matches!(&cli.command, Command::Fetch {command_line,..} if command_line.jsonl)
        {
            return Err(cmd.error(
                clap::error::ErrorKind::ArgumentConflict,
                "the argument '--json' cannot be used with '--jsonl'",
            ));
        }
        if explicit_robots
            && matches!(
                &cli.command,
                Command::Fetch {
                    command_line,
                    arguments,
                    ..
                } if command_line.save_evidence.is_some()
                    && arguments.acquisition.robots == crate::policy::RobotsPolicy::Ignore
            )
        {
            return Err(cmd.error(
                clap::error::ErrorKind::ArgumentConflict,
                "--save-evidence enforces robots.txt (cannot use --robots ignore)",
            ));
        }
        Ok(cli)
    }
}

// clap's allow_hyphen_values consumes even known options. Attach only
// literal selectors with '=' and leave missing-value diagnostics to clap.
fn literal_selector(root: &clap::Command, sub: &clap::Command, value: &str) -> bool {
    if !value.starts_with('-') || matches!(value, "--" | "--help" | "-h") {
        return false;
    }
    // Keep the documented -v selector even though -v elsewhere means verbose.
    if value == "-v" {
        return true;
    }
    let name = value.split('=').next().unwrap_or_default();
    !sub.get_arguments()
        .chain(root.get_arguments().filter(|a| a.is_global_set()))
        .any(|arg| {
            if let Some(long) = name.strip_prefix("--") {
                arg.get_long() == Some(long)
                    || arg.get_all_aliases().is_some_and(|a| a.contains(&long))
            } else {
                name.len() == 2 && arg.get_short() == name.chars().nth(1)
            }
        })
}

/// Options every subcommand accepts, before or after its name.
#[derive(clap::Args, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
pub struct GlobalArguments {
    /// Directory for local cache and session state; defaults to `~/.pleb`.
    #[arg(
        long,
        global = true,
        help_heading = "Global Options",
        env = "PLEB_HOME",
        hide_env_values = true,
        help = "State dir (~/.pleb)",
        long_help = "Directory for local cache and session state; defaults to `~/.pleb`"
    )]
    pub state_dir: Option<PathBuf>,

    /// Enable verbose diagnostic logging to stderr.
    #[arg(
        short,
        long,
        global = true,
        help_heading = "Global Options",
        help = "Verbose stderr logs",
        long_help = "Enable verbose diagnostic logging to stderr"
    )]
    pub verbose: bool,

    /// Suppress non-error status lines on stderr and `[pleb: ...]` lines on a piped stdout.
    #[arg(
        short,
        long,
        global = true,
        help_heading = "Global Options",
        help = "Quiet stderr",
        long_help = "Suppress non-error status lines on stderr and `[pleb: ...]` lines on a piped stdout"
    )]
    pub quiet: bool,

    /// Emit JSON output on stdout and JSON error envelopes on stderr.
    #[arg(
        long,
        global = true,
        help_heading = "Global Options",
        help = "JSON output & errors",
        long_help = "Emit JSON output on stdout and JSON error envelopes on stderr"
    )]
    pub json: bool,
}

/// Whole seconds of at least one, defaulting to `DEFAULT`.
pub type Seconds<const DEFAULT: u64> = Bounded<1, { u64::MAX }, DEFAULT>;

/// Request signing, shared by the network commands and `auth status`.
#[derive(clap::Args, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
pub struct SigningArguments {
    /// Disable RFC 9421 Web Bot Auth request signing.
    #[arg(
        long,
        env = "PLEB_NO_WEB_BOT_AUTH", hide_env_values = true,
        value_parser = parse_flag_argument,
        hide_short_help = true,
        long_help = "Disable RFC 9421 Web Bot Auth request signing"
    )]
    pub no_web_bot_auth: bool,
}

/// Transport options of the commands that build a network runtime: `fetch`, `search`,
/// `crawl`, `map`, `mcp`, `daemon run` and `status`.
#[derive(clap::Args, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
#[command(next_help_heading = "Network Options")]
pub struct NetworkArguments {
    /// SOCKS5 or HTTP proxy URL, such as `socks5://localhost:1080`, or `env` to read
    /// `HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY`.
    #[arg(
        long,
        env = "PLEB_PROXY",
        hide_env_values = true,
        help = "Proxy URL or `env`",
        long_help = "SOCKS5 or HTTP proxy URL, such as `socks5://localhost:1080`, or `env` to opt in to `HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY`"
    )]
    pub proxy: Option<String>,

    /// Network request timeout in seconds.
    #[arg(
        long,
        default_value_t,
        help = "Request timeout (s)",
        long_help = "Network request timeout in seconds"
    )]
    pub timeout: Seconds<30>,

    /// Maximum HTTP response body bytes to read; defaults to 16 MiB for documents and 128 MiB
    /// for raw output.
    #[arg(
        long,
        hide_short_help = true,
        long_help = "Maximum HTTP response body bytes to read; defaults to 16 MiB for documents and 128 MiB for raw output"
    )]
    pub max_response_bytes: Option<ByteCount>,

    /// CEF render timeout in seconds.
    #[arg(
        long,
        default_value_t,
        hide_short_help = true,
        long_help = "CEF render timeout in seconds"
    )]
    pub cef_timeout: Seconds<60>,

    #[command(flatten)]
    #[schemars(flatten)]
    pub signing: SigningArguments,

    /// WebSocket CDP or Kitesurf endpoint URL: `ws://` on loopback, or `wss://`.
    #[arg(
        long,
        env = "PLEB_CDP_URL",
        hide_env_values = true,
        help = "CDP WebSocket URL",
        long_help = "WebSocket CDP or Kitesurf endpoint URL: `ws://` on loopback, or `wss://`"
    )]
    pub cdp_url: Option<String>,

    /// CDP render timeout in seconds.
    #[arg(
        long,
        env = "PLEB_CDP_TIMEOUT",
        hide_env_values = true,
        default_value_t,
        hide_short_help = true,
        long_help = "CDP render timeout in seconds"
    )]
    pub cdp_timeout: Seconds<60>,

    /// Prefer CDP over local CEF during `--render auto` escalation.
    #[arg(
        long,
        env = "PLEB_PREFER_CDP", hide_env_values = true,
        value_parser = parse_flag_argument,
        hide_short_help = true,
        long_help = "Prefer CDP over local CEF during `--render auto` escalation"
    )]
    pub prefer_cdp: bool,

    /// Run transport in-process instead of through the background daemon.
    #[arg(
        long,
        env = "PLEB_NO_DAEMON", hide_env_values = true,
        value_parser = parse_flag_argument,
        hide_short_help = true,
        long_help = "Run transport in-process instead of through the background daemon"
    )]
    pub no_daemon: bool,

    /// Idle timeout in seconds of the auto-started background daemon.
    #[arg(
        long,
        env = "PLEB_DAEMON_IDLE_SECONDS",
        hide_env_values = true,
        default_value_t,
        hide_short_help = true,
        long_help = "Idle timeout in seconds of the auto-started background daemon"
    )]
    pub daemon_idle_timeout: Seconds<300>,
}

impl NetworkArguments {
    /// The runtime configuration these options select for `state_dir`.
    pub fn runtime_config(&self, state_dir: PathBuf, verbose: bool) -> RuntimeConfig {
        let nonblank = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        RuntimeConfig {
            state_dir,
            verbose,
            proxy: crate::transport::ProxyPolicy::from_arg(self.proxy.as_deref()),
            timeout: Duration::from_secs(self.timeout.get()),
            max_response_bytes: self.max_response_bytes.map(ByteCount::as_usize),
            cef_timeout: Duration::from_secs(self.cef_timeout.get()),
            daemon_idle_timeout: Duration::from_secs(self.daemon_idle_timeout.get()),
            use_daemon: !self.no_daemon,
            no_web_bot_auth: self.signing.no_web_bot_auth,
            cdp_url: nonblank(&self.cdp_url),
            cdp_timeout: Duration::from_secs(self.cdp_timeout.get()),
            prefer_cdp: self.prefer_cdp,
            ..RuntimeConfig::default()
        }
    }
}

impl Command {
    /// The network options of this command, if it builds a network runtime.
    pub fn network(&self) -> Option<&NetworkArguments> {
        match self {
            Self::Fetch { network, .. }
            | Self::Search { network, .. }
            | Self::Crawl { network, .. }
            | Self::Map { network, .. }
            | Self::Mcp { network, .. }
            | Self::Status { network }
            | Self::Doctor { network, .. }
            | Self::Daemon {
                action: DaemonAction::Run { network },
            }
            | Self::History {
                action: Some(HistoryAction::Promote { network, .. }),
            } => Some(network),
            _ => None,
        }
    }

    pub fn no_history(&self) -> bool {
        match self {
            Self::Fetch { history, .. }
            | Self::Search { history, .. }
            | Self::Crawl { history, .. }
            | Self::Map { history, .. } => history.no_history,
            _ => false,
        }
    }
}

/// Parses boolean flag values (including `PLEB_*` environment values) with the shared vocabulary.
fn parse_flag_argument(value: &str) -> Result<bool, String> {
    crate::context::parse_flag_value(value)
        .ok_or_else(|| "expected 1, true, yes, on, 0, false, no, or off".to_string())
}

#[derive(Subcommand)]
pub enum Command {
    /// Print the offline JSON Schema contract catalog
    Schema {
        #[arg(value_enum, default_value_t = SchemaOperation::All)]
        operation: SchemaOperation,
    },
    /// Manage local evidence snapshots and replay citations
    Evidence {
        #[command(subcommand)]
        action: EvidenceAction,
    },
    /// Fetch URLs or use - for stdin
    ///
    /// With -, read one URL per line.
    Fetch {
        #[command(flatten)]
        command_line: Box<FetchCommandLine>,
        #[command(flatten)]
        arguments: FetchArguments,
        #[command(flatten)]
        history: HistoryCommandLine,
        #[command(flatten)]
        network: NetworkArguments,
    },
    /// Extract clean Markdown, text, or HTML offline from stdin or a local file
    Extract {
        #[command(flatten)]
        command_line: ExtractCommandLine,
        #[command(flatten)]
        arguments: ExtractArguments,
    },
    /// Search the web and print results
    Search {
        #[command(flatten)]
        command_line: SearchCommandLine,
        #[command(flatten)]
        arguments: SearchArguments,
        #[command(flatten)]
        history: HistoryCommandLine,
        #[command(flatten)]
        network: NetworkArguments,
    },
    /// Manage stored search, agent identity, and CDP Access credentials
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// Crawl a website starting from a URL (per-page content capped at 10 KiB; plain output at 100 KiB)
    Crawl {
        #[command(flatten)]
        arguments: CrawlArguments,
        #[command(flatten)]
        storage: StorageStateArguments,
        #[command(flatten)]
        history: HistoryCommandLine,
        #[command(flatten)]
        network: NetworkArguments,
    },
    /// Discover URLs on a website via sitemap.xml and bounded HTML traversal
    Map {
        #[command(flatten)]
        arguments: MapArguments,
        #[command(flatten)]
        history: HistoryCommandLine,
        #[command(flatten)]
        network: NetworkArguments,
    },
    /// Manage persistent unified transport daemon (Cronet/HTTP/1.1 + CEF)
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Manage local browser/network session state
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    /// Show binary, Cronet, CEF, CDP, agent identity, and search configuration status
    Status {
        #[command(flatten)]
        network: NetworkArguments,
    },
    /// Run unified setup, credential, transport, skill, and search diagnostics
    Doctor {
        /// Run a 1-result live search probe to verify end-to-end search connectivity
        #[arg(long)]
        live: bool,
        #[command(flatten)]
        network: NetworkArguments,
    },
    /// Inspect, search, export, promote, and manage opt-in local acquisition history (`off` by default)
    History {
        #[command(subcommand)]
        action: Option<HistoryAction>,
    },
    /// Show local usage ledger stats (search credits, fetch efficiency, errors, and disk footprint)
    Stats {
        #[command(subcommand)]
        action: Option<StatsAction>,
        /// Rolling or calendar window (`today`, `7d`, `30d`, `90d`, `<N>d`, `month`, `all`, `YYYY-MM`, `YYYY-MM-DD`; default `30d`)
        #[arg(long, value_name = "WINDOW", conflicts_with = "month")]
        since: Option<String>,
        /// Exact UTC month (`YYYY-MM`, e.g. `2026-12`)
        #[arg(long, value_name = "YYYY-MM", conflicts_with = "since")]
        month: Option<String>,
        /// Include a per-day breakdown table
        #[arg(long)]
        daily: bool,
        /// Limit output to one section (defaults to `all`, `search` with `--provider`, or `failures` with `--failures`/`--limit`)
        #[arg(long, value_enum)]
        section: Option<crate::stats::StatsSection>,
        /// Filter search breakdown to one concrete provider
        #[arg(long, value_enum)]
        provider: Option<crate::search::ConcreteProvider>,
        /// Refresh Tavily/Firecrawl credit balances from their usage endpoints before printing
        #[arg(long)]
        refresh: bool,
        /// Show recent redacted failures from `failures.jsonl`
        #[arg(long)]
        failures: bool,
        /// Maximum number of recent failures to display (1–200, default 25; implies `--failures`)
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
    },
    /// Print or install the canonical version-locked pleb agent skill
    Skill {
        #[command(subcommand)]
        action: SkillAction,
    },
    /// Run a local stdio MCP server exposing pleb_fetch, pleb_extract, pleb_search, pleb_crawl, pleb_map, pleb_evidence, and pleb_status
    Mcp {
        #[command(flatten)]
        network: NetworkArguments,
        /// Enforce DNS-pinned public-only egress on single-URL pleb_fetch (disallows local/LAN targets, proxies, and loopback CDP attach)
        #[arg(long, env = "PLEB_MCP_PUBLIC_ONLY", hide_env_values = true, value_parser = parse_flag_argument)]
        public_only: bool,
        /// MCP tool catalog profile (`full` = all 7 tools; `core` = compact 3-tool fetch/search/status surface)
        #[arg(
            long,
            value_enum,
            env = "PLEB_MCP_PROFILE",
            hide_env_values = true,
            default_value_t
        )]
        profile: McpProfile,
    },
    /// Register `pleb mcp`, bundled skill, and harness hooks across supported agent harnesses
    Setup {
        /// Target agent harness to configure
        #[arg(long, value_enum, default_value_t = setup::SetupTarget::All)]
        target: setup::SetupTarget,
        /// Claude Code MCP scope (user, local, or project)
        #[arg(long, value_enum, default_value_t = setup::ClaudeScope::User)]
        scope: setup::ClaudeScope,
        /// Harness web-tool hook mode (redirect, fallback, or none; Claude Code WebFetch/WebSearch and Antigravity search_web)
        #[arg(
            long,
            value_enum,
            default_value_t = setup::HookMode::Redirect,
            default_missing_value = "redirect",
            num_args = 0..=1
        )]
        hooks: setup::HookMode,
        /// MCP tool profile to register (full: 7 tools, core: 3 tools)
        #[arg(long, value_enum, default_value_t = McpProfile::Full)]
        profile: McpProfile,
        /// Register the MCP server with --public-only enabled
        #[arg(long)]
        public_only: bool,
        /// Opt in to narrow per-tool allow rules for read-only pleb_* MCP tools (never pleb_evidence)
        #[arg(long, conflicts_with = "print_mcp_json")]
        allow_read_tools: bool,
        /// Print a portable mcpServers JSON config snippet without modifying any host config
        #[arg(long, conflicts_with_all = ["remove", "dry_run"])]
        print_mcp_json: bool,
        /// Skip installing or updating the bundled SKILL.md
        #[arg(long)]
        skip_skill: bool,
        /// Overwrite locally modified SKILL.md files or symlinks during setup
        #[arg(long)]
        force: bool,
        /// Unregister `pleb` from the target harness(es)
        #[arg(long)]
        remove: bool,
        /// Print planned registration commands without modifying harness configs
        #[arg(long)]
        dry_run: bool,
    },
    /// Run harness hook adapters invoked by Claude Code and Antigravity
    Hook {
        #[command(subcommand)]
        action: HookAction,
    },
}

/// Domain-pinned Playwright session or raw `Cookie:` header handoff of `pleb fetch` and `pleb crawl`; command-line only.
#[derive(clap::Args, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
pub struct StorageStateArguments {
    /// Playwright `storageState.json` file with mode `0600`, or `-` to read it from stdin;
    /// requires `--cookie-domain`.
    #[arg(
        long,
        value_name = "PATH|-",
        conflicts_with = "cookie_header",
        help = "Playwright storageState (0600)",
        long_help = "Playwright `storageState.json` file with mode `0600`, or `-` to read it from stdin; requires `--cookie-domain`"
    )]
    pub storage_state: Option<PathBuf>,
    /// Read a raw `Cookie:` header (`name=value; ...`) from stdin (`-` only); requires `--cookie-domain`.
    #[arg(
        long,
        value_name = "-",
        conflicts_with = "storage_state",
        requires = "cookie_domain",
        hide_short_help = true,
        long_help = "Read a raw `Cookie:` header (`name=value; ...`) from stdin (`-` only); requires `--cookie-domain`"
    )]
    pub cookie_header: Option<PathBuf>,
    /// Bare DNS hostname that pins cookie eligibility for `--storage-state` or `--cookie-header`.
    #[arg(
        long,
        value_name = "HOST",
        help = "Cookie host pin",
        long_help = "Bare DNS hostname that pins cookie eligibility for `--storage-state` or `--cookie-header`"
    )]
    pub cookie_domain: Option<String>,
}

impl StorageStateArguments {
    /// Returns true if either `--storage-state` or `--cookie-header` is active.
    pub fn is_authenticated(&self) -> bool {
        self.storage_state.is_some() || self.cookie_header.is_some()
    }

    /// Validate and resolve the unified credential source and pinned cookie domain.
    pub fn jar_source(
        &self,
    ) -> Result<Option<(crate::auth::storage_state::JarSource, String)>, &'static str> {
        use crate::auth::storage_state::JarSource;
        match (
            &self.storage_state,
            &self.cookie_header,
            &self.cookie_domain,
        ) {
            (None, None, None) => Ok(None),
            (None, None, Some(_)) => {
                Err("--cookie-domain requires --storage-state or --cookie-header")
            }
            (Some(_), Some(_), _) => Err("--storage-state cannot be combined with --cookie-header"),
            (Some(_), None, None) => {
                Err("--storage-state and --cookie-domain must be provided together")
            }
            (None, Some(_), None) => {
                Err("--cookie-header and --cookie-domain must be provided together")
            }
            (Some(path), None, Some(domain)) => {
                let src = if path.as_os_str() == "-" {
                    JarSource::Stdin
                } else {
                    JarSource::Path(path.clone())
                };
                Ok(Some((src, domain.clone())))
            }
            (None, Some(path), Some(domain)) => {
                if path.as_os_str() != "-" {
                    return Err("--cookie-header only accepts '-' to read from stdin");
                }
                Ok(Some((JarSource::CookieHeaderStdin, domain.clone())))
            }
        }
    }
}

fn parse_media_type(value: &str) -> Result<String, String> {
    let token = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
    };
    match value.split_once('/') {
        Some((ty, subtype)) if token(ty) && token(subtype) => Ok(value.to_ascii_lowercase()),
        _ => Err("expected a media type such as application/pdf without parameters".into()),
    }
}

/// Command-line-only opt-out flag for local history recording (never exposed in MCP schemas).
#[derive(clap::Args, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryCommandLine {
    /// Suppress local opt-in acquisition history recording for this invocation.
    #[arg(long, hide_short_help = true)]
    pub no_history: bool,
}

/// Command-line-only arguments of `pleb fetch`.
#[derive(clap::Args, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchCommandLine {
    /// HTTP(S) URLs, or `-` to read newline-separated URLs from stdin; with `--no-navigate`, an
    /// optional expected origin.
    #[arg(
        help = "HTTP(S) URLs, or `-` for stdin",
        long_help = "HTTP(S) URLs, or `-` to read newline-separated URLs from stdin; with `--no-navigate`, an optional expected origin"
    )]
    pub urls: Vec<String>,
    /// Parent page URL used to compute `Referer` and `Sec-Fetch-*` headers.
    #[arg(
        long,
        help = "Parent URL for Referer",
        long_help = "Parent page URL used to compute `Referer` and `Sec-Fetch-*` headers"
    )]
    pub referer: Option<String>,
    /// Write raw bytes. With `--output PATH --json`, check the download and print its receipt.
    #[arg(
        long,
        help = "Write raw bytes",
        long_help = "Write raw response bytes to stdout or `--output`. With `--output PATH --json`, check the download and print its receipt",
        conflicts_with_all = [
            "format", "scope", "reveal", "focus", "find", "sections", "outline", "offset",
            "metadata_only", "max_bytes", "max_entries", "jsonl", "no_navigate", "scroll",
        ]
    )]
    pub raw: bool,
    /// Require a matching media type on a raw file download (ignores response parameters).
    #[arg(long, requires_all = ["raw", "output"], value_name = "TYPE/SUBTYPE", value_parser = parse_media_type)]
    pub expect_content_type: Option<String>,
    /// Stage one fetched asset into `<state_dir>/artifacts/` and print its local path.
    #[arg(
        long,
        help = "Stage asset into artifacts/",
        long_help = "Stage one fetched asset into `<state_dir>/artifacts/` and print its local path",
        conflicts_with_all = [
            "raw", "output", "format", "reveal", "focus", "find", "sections", "outline", "offset",
            "metadata_only", "max_entries", "jsonl", "no_navigate", "scroll", "expected_sha256",
        ]
    )]
    pub stage: bool,
    /// Maximum feed entries (default 50). Byte limits keep whole entries.
    #[arg(
        long,
        value_name = "N",
        help = "Feed entry cap (default 50)",
        long_help = "Maximum feed entries (default 50). Byte limits keep whole entries"
    )]
    pub max_entries: Option<Bounded<1, 10000>>,
    /// Write output to this file instead of stdout, only after success.
    #[arg(
        short = 'o',
        long,
        conflicts_with = "metadata_only",
        help = "Write to file",
        long_help = "Write output to this file instead of stdout, only after success"
    )]
    pub output: Option<PathBuf>,
    /// Concurrent requests in batch mode.
    #[arg(
        long,
        default_value_t,
        help = "Batch concurrency",
        long_help = "Concurrent requests in batch mode"
    )]
    pub concurrency: BatchConcurrency,
    /// Stream one JSON object per completed URL in batch mode.
    #[arg(
        long,
        help = "Stream batch JSONL",
        long_help = "Stream one JSON object per completed URL in batch mode"
    )]
    pub jsonl: bool,
    #[command(flatten)]
    #[schemars(flatten)]
    pub storage: StorageStateArguments,
    /// Private (`0700`) directory that receives staged files of an authenticated `--stage`,
    /// `--stage-resources` or `--resources diagrams|all`.
    #[arg(
        long,
        value_name = "DIR",
        help = "Private dir (0700) for auth staging",
        long_help = "Private (`0700`) directory that receives staged files of an authenticated `--stage`, `--stage-resources` or `--resources diagrams|all`"
    )]
    pub output_dir: Option<PathBuf>,
    /// Project only specified comma-separated JSON field paths (dot paths, array indices, or `[*]`).
    #[arg(
        long,
        value_name = "PATH,...",
        hide_short_help = true,
        long_help = "Project only specified comma-separated JSON field paths (dot paths, array indices, or bounded `[*]` wildcards; JSON responses only)"
    )]
    pub fields: Option<String>,
    /// Capture the live public response into an existing local evidence collection in the same
    /// request, enforcing public-capture custody (`robots.txt`, anonymous HTTP, no cookies/no-store).
    #[arg(
        long,
        value_name = "COLLECTION",
        conflicts_with_all = [
            "raw", "stage", "jsonl", "no_navigate", "storage_state", "cookie_header", "scroll",
            "reveal",
        ],
        help = "Save public capture into evidence collection",
        long_help = "Capture the live public response into an already-initialized local evidence collection in the same single HTTP request, enforcing full public-capture custody (`robots.txt`, unsigned anonymous HTTP, no cookies or `no-store`) while still projecting the requested view"
    )]
    pub save_evidence: Option<crate::evidence::CollectionName>,
}

/// Command-line-only arguments of `pleb extract`.
#[derive(clap::Args, JsonSchema, Clone, Debug, PartialEq, Eq)]
pub struct ExtractCommandLine {
    /// Input file path, or `-` to read stdin.
    #[arg(value_name = "INPUT")]
    pub input: Option<PathBuf>,
    /// Maximum feed entries (default 50). Byte limits keep whole entries.
    #[arg(long, value_name = "N")]
    pub max_entries: Option<Bounded<1, 10000>>,
    /// Write output to this file instead of stdout, only after success.
    #[arg(short = 'o', long, conflicts_with = "metadata_only")]
    pub output: Option<PathBuf>,
    /// Project only specified comma-separated JSON field paths (dot paths, array indices, or `[*]`).
    #[arg(
        long,
        value_name = "PATH,...",
        hide_short_help = true,
        long_help = "Project only specified comma-separated JSON field paths (dot paths, array indices, or bounded `[*]` wildcards; JSON inputs only)"
    )]
    pub fields: Option<String>,
    /// Maximum raw input bytes to read before rejecting the input.
    #[arg(long, default_value_t)]
    pub max_input_bytes: InputByteCount,
}

/// Raw input bytes `pleb extract` reads, defaulting to the document response limit.
pub type InputByteCount =
    Bounded<1, { u64::MAX }, { crate::transport::DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES as u64 }>;

/// Command-line-only arguments of `pleb search`.
#[derive(clap::Args, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchCommandLine {
    /// Skip cached site docs-index augmentation on `--site` searches.
    #[arg(
        long,
        hide_short_help = true,
        long_help = "Bypass cached site-native documentation indexes (Sphinx, MkDocs, llms.txt, rustdoc) on --site searches"
    )]
    pub no_site_index: bool,
}

#[derive(Subcommand)]
pub enum EvidenceAction {
    /// Initialize a collection with explicit custody and budget settings
    Init(EvidenceInitArguments),
    /// Capture a fresh public representation
    Capture(EvidenceCaptureArguments),
    /// Import a local file or stdin
    Import(EvidenceImportArguments),
    /// List stored passage handles offline.
    Outline(crate::arguments::evidence::EvidenceOutlineArguments),
    /// Replay and verify an exact citation
    Read(EvidenceReadArguments),
    /// Search the passages in a collection
    Search(EvidenceSearchArguments),
    /// Compare citations or align snapshots
    Diff(EvidenceDiffArguments),
    /// List collections or their snapshots
    List(EvidenceListArguments),
    /// Verify stored manifests, records, projections, and blobs offline
    Verify(EvidenceVerifyArguments),
    /// Preview unlisted files and explicitly restore, export or purge one candidate offline
    Recover(EvidenceRecoverArguments),
    /// Delete a snapshot or collection
    Delete(EvidenceDeleteArguments),
}

#[derive(Subcommand)]
pub enum HookAction {
    /// Claude Code WebFetch hook adapter (PreToolUse redirect or PostToolUseFailure fallback)
    ClaudeWebfetch {
        /// Hook mode configured in Claude Code settings
        #[arg(long, value_enum, default_value_t = setup::HookMode::Redirect)]
        mode: setup::HookMode,
    },
    /// Claude Code WebSearch hook adapter (PreToolUse redirect or PostToolUseFailure fallback)
    ClaudeWebsearch {
        /// Hook mode configured in Claude Code settings
        #[arg(long, value_enum, default_value_t = setup::HookMode::Redirect)]
        mode: setup::HookMode,
    },
    /// Antigravity search_web hook adapter (PreToolUse redirect or PostToolUse fallback)
    AntigravityWebsearch {
        /// Hook mode configured in Antigravity hooks.json
        #[arg(long, value_enum, default_value_t = setup::HookMode::Redirect)]
        mode: setup::HookMode,
    },
}

#[derive(Subcommand)]
pub enum AuthAction {
    /// Store a search, Web Bot Auth, or CDP Access credential (hidden TTY prompt, or read from --stdin)
    Set {
        /// Credential provider or slot to store
        #[arg(value_enum)]
        provider: CredentialProvider,
        /// Read credential from stdin (<= 4096 bytes; single line, or multi-line JSON for web-bot-auth-jwk)
        #[arg(long)]
        stdin: bool,
        /// Without a terminal, ask through a native secure-input dialog (or the PLEB_ASKPASS program)
        #[arg(long, conflicts_with = "stdin")]
        dialog: bool,
        /// Credential storage backend
        #[arg(long, value_enum, default_value_t = CredentialStorage::Auto)]
        storage: CredentialStorage,
    },
    /// Remove a stored search, Web Bot Auth, or CDP Access credential
    Remove {
        /// Credential provider or slot to remove
        #[arg(value_enum)]
        provider: CredentialProvider,
        /// Credential storage backend to remove from
        #[arg(long, value_enum, default_value_t = CredentialStorage::Auto)]
        storage: CredentialStorage,
    },
    /// Interactively store and verify search provider keys, one provider at a time
    Setup {
        /// Search providers to ask about, comma-separated (default: every unconfigured one)
        #[arg(long, value_enum, value_delimiter = ',', conflicts_with = "decline")]
        providers: Vec<CredentialProvider>,
        /// Without a terminal, ask through a native secure-input dialog (or the PLEB_ASKPASS program)
        #[arg(long, conflicts_with = "decline")]
        dialog: bool,
        /// Record that the user does not want search keys, so agents stop offering them
        #[arg(long)]
        decline: bool,
    },
    /// Sweep currently exported search provider API keys from the environment into local storage without echo
    ImportEnv {
        /// Credential storage backend
        #[arg(long, value_enum, default_value_t = CredentialStorage::Auto)]
        storage: CredentialStorage,
        /// Overwrite credentials that are already stored locally
        #[arg(long)]
        force: bool,
        /// Show which environment variables would be imported without writing anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Print selected credentials as one PLEB_CREDENTIALS value for sandboxed and cloud agents
    Export {
        /// Credential groups to include; web-bot-auth and cdp-access carry signing identity and access tokens
        #[arg(long, value_enum, value_delimiter = ',', default_values_t = [CredentialGroup::Search])]
        include: Vec<CredentialGroup>,
    },
    /// Refresh and show search credit budgets, or declare one for a provider
    Budget {
        /// Save the default credit budget policy for searches without --budget, including MCP
        #[arg(long, value_enum, conflicts_with = "provider")]
        policy: Option<crate::search::BudgetPolicy>,
        /// Search provider to declare a budget for; omit to refresh and list every budget
        #[arg(value_enum)]
        provider: Option<CredentialProvider>,
        /// Monthly credit allowance that resets at the start of each UTC month
        #[arg(long, requires = "provider", conflicts_with_all = ["once", "clear"])]
        monthly: Option<u64>,
        /// One-time credit pool, spent down until declared again
        #[arg(long, requires = "provider", conflicts_with = "clear")]
        once: Option<u64>,
        /// Mark the provider's credits as paid; --budget free-only skips paid credits
        #[arg(long, requires = "provider", conflicts_with_all = ["free", "clear"])]
        paid: bool,
        /// Confirm credits are free. Free-only also requires a known balance
        #[arg(long, requires = "provider", conflicts_with = "clear")]
        free: bool,
        /// Remove the provider's allowance and billing designation
        #[arg(long, requires = "provider")]
        clear: bool,
        /// List unresolved local credit reservations without looking up credentials
        #[arg(long, requires = "provider", conflicts_with_all = ["monthly", "once", "paid", "free", "clear", "resolve"])]
        pending: bool,
        /// Correct one pending reservation by ID after checking with the provider
        #[arg(long, requires = "provider", conflicts_with_all = ["monthly", "once", "paid", "free", "clear"])]
        resolve: Option<u64>,
        /// Record the reserved credits as spent
        #[arg(long, requires = "resolve", conflicts_with = "uncharged")]
        charged: bool,
        /// Release the reservation after confirming there was no charge
        #[arg(long, requires = "resolve")]
        uncharged: bool,
    },
    /// Show search provider, Web Bot Auth, and CDP Access credential and cooldown status
    Status {
        #[command(flatten)]
        signing: SigningArguments,
    },
    /// Generate an Ed25519 Web Bot Auth keypair and print its public directory JSON
    InitWebBotAuth {
        /// HTTPS signature-agent URL for your crawler/agent identity
        #[arg(long)]
        agent: String,
        /// Credential storage backend
        #[arg(long, value_enum, default_value_t = CredentialStorage::Auto)]
        storage: CredentialStorage,
        /// Overwrite existing Web Bot Auth credentials
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
pub enum SkillAction {
    /// Print the bundled pleb SKILL.md to stdout
    Print,
    /// Install the bundled pleb SKILL.md into local agent skill directories (or --dir <PATH>)
    #[allow(rustdoc::invalid_html_tags)]
    Install {
        /// Target directory to write <DIR>/SKILL.md into instead of default agent locations
        #[allow(rustdoc::invalid_html_tags)]
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Overwrite existing modified SKILL.md files or symlinks
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
pub enum DaemonAction {
    /// Run the unified transport daemon (auto-started on demand)
    Run {
        #[command(flatten)]
        network: NetworkArguments,
    },
    /// Show unified transport daemon status
    Status,
    /// Stop the running unified transport daemon
    Stop,
}

#[derive(Subcommand)]
pub enum SessionAction {
    /// Preview a pre-upgrade migration, or activate after stopping and upgrading every writer
    Migrate {
        /// Confirm all clients sharing the state directory are stopped and upgraded
        #[arg(long)]
        writers_drained: bool,
    },
    /// Stop daemon and clear caches, artifacts, failure log, and site/search state (preserves credentials, budgets, usage rollups, stats config, opt-in history, and site-rules.json)
    Clear {
        /// Also clear opt-in acquisition history segments (preserves history config and HMAC key)
        #[arg(long)]
        include_history: bool,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum HistoryExportFormat {
    /// Inert Markdown bibliography with explicit untrusted-content framing
    #[default]
    Md,
    /// Streaming JSON Lines (`HistoryRecord` per line)
    Jsonl,
}

#[derive(Subcommand)]
pub enum HistoryAction {
    /// List recorded acquisitions in reverse chronological order (default when bare `pleb history` is run)
    List {
        /// Time window (`today`, `<N>h`, `<N>d`, `month`, `all`, `YYYY-MM`, `YYYY-MM-DD`)
        #[arg(long, value_name = "WINDOW")]
        since: Option<String>,
        /// Filter to one operation kind
        #[arg(long, value_enum)]
        op: Option<crate::history::HistoryOp>,
        /// Filter to entries touching a domain (exact or subdomain match)
        #[arg(long, value_name = "HOST")]
        domain: Option<String>,
        /// Filter by caller surface (`cli` or `mcp`)
        #[arg(long, value_name = "SURFACE", value_parser = parse_surface_argument)]
        surface: Option<crate::surface::CallerSurface>,
        /// Filter by MCP client name (case-insensitive)
        #[arg(long, value_name = "NAME")]
        client: Option<String>,
        /// Filter by history tag (`PLEB_HISTORY_TAG`)
        #[arg(long, value_name = "TAG")]
        tag: Option<String>,
        /// Show only failed acquisitions
        #[arg(long)]
        failed: bool,
        /// Maximum entries to return (default 25, max 500)
        #[arg(long, short = 'n', default_value_t = crate::history::DEFAULT_LIST_LIMIT)]
        limit: usize,
        /// Emit one JSON record per line (conflicts with `--json`)
        #[arg(long)]
        jsonl: bool,
    },
    /// Offline lexical search across recorded queries, URLs, titles, headings, and snippets (multi-term AND + quoted phrases)
    Search {
        /// Search query (supports quoted phrases like `"rate limit" retry`)
        query: String,
        /// Time window (`today`, `<N>h`, `<N>d`, `month`, `all`, `YYYY-MM`, `YYYY-MM-DD`)
        #[arg(long, value_name = "WINDOW")]
        since: Option<String>,
        /// Filter to one operation kind
        #[arg(long, value_enum)]
        op: Option<crate::history::HistoryOp>,
        /// Filter to entries touching a domain
        #[arg(long, value_name = "HOST")]
        domain: Option<String>,
        /// Filter by caller surface (`cli` or `mcp`)
        #[arg(long, value_name = "SURFACE", value_parser = parse_surface_argument)]
        surface: Option<crate::surface::CallerSurface>,
        /// Filter by MCP client name
        #[arg(long, value_name = "NAME")]
        client: Option<String>,
        /// Filter by history tag
        #[arg(long, value_name = "TAG")]
        tag: Option<String>,
        /// Show only failed acquisitions
        #[arg(long)]
        failed: bool,
        /// Maximum matches to return (default 25, max 500)
        #[arg(long, short = 'n', default_value_t = crate::history::DEFAULT_LIST_LIMIT)]
        limit: usize,
        /// Emit one JSON record per line (conflicts with `--json`)
        #[arg(long)]
        jsonl: bool,
    },
    /// Inspect one receipt by ID along with linked parent/child/batch records
    Show {
        /// History receipt ID (`h_...`)
        id: String,
    },
    /// Show chronological digest and change-observation timeline for one URL
    Timeline {
        /// Target HTTP(S) URL
        url: String,
        /// Maximum timeline observations to return (default 25, max 500)
        #[arg(long, short = 'n', default_value_t = crate::history::DEFAULT_LIST_LIMIT)]
        limit: usize,
    },
    /// Promote a recorded fetch/evidence receipt into a durable `pleb evidence` collection via fresh public capture
    Promote {
        /// History receipt ID (`h_...`)
        id: String,
        /// Target evidence collection name
        collection: crate::evidence::CollectionName,
        /// Fail with exit code 8 if the live captured SHA-256 differs from the recorded receipt digest
        #[arg(long)]
        require_exact: bool,
        #[command(flatten)]
        network: NetworkArguments,
    },
    /// Export matching history receipts as inert Markdown or JSONL
    Export {
        /// Time window (`today`, `<N>h`, `<N>d`, `month`, `all`, `YYYY-MM`, `YYYY-MM-DD`)
        #[arg(long, value_name = "WINDOW")]
        since: Option<String>,
        /// Filter to one operation kind
        #[arg(long, value_enum)]
        op: Option<crate::history::HistoryOp>,
        /// Filter to entries touching a domain
        #[arg(long, value_name = "HOST")]
        domain: Option<String>,
        /// Filter by history tag
        #[arg(long, value_name = "TAG")]
        tag: Option<String>,
        /// Maximum entries to export (default 100, max 500)
        #[arg(long, short = 'n', default_value_t = 100)]
        limit: usize,
        /// Export format (`md` or `jsonl`)
        #[arg(long, value_enum, default_value_t = HistoryExportFormat::Md)]
        format: HistoryExportFormat,
    },
    /// Surgically delete history receipts by ID or purge structured references to a domain
    Delete {
        /// One or more history receipt IDs (`h_...`)
        #[arg(conflicts_with = "domain")]
        ids: Vec<String>,
        /// Purge all receipts and nested references matching this domain (exact or subdomain)
        #[arg(long, value_name = "HOST", conflicts_with = "ids")]
        domain: Option<String>,
    },
    /// Prune history records strictly older than a cutoff window or date
    Prune {
        /// Cutoff window (`<N>h`, `<N>d`, `YYYY-MM`, `YYYY-MM-DD`; defaults to configured `retention_days`)
        #[arg(long, value_name = "WINDOW")]
        before: Option<String>,
    },
    /// Clear all stored history segments (preserves config and HMAC key unless `--all` is passed)
    Clear {
        /// Also reset persisted history configuration and rotate/remove the local HMAC key
        #[arg(long)]
        all: bool,
    },
    /// View or update opt-in local acquisition history configuration (`off` by default)
    Config {
        /// Recording mode (`off` = disabled (default), `metadata` = receipts/digests/titles/queries, `rich` = adds snippets & headings)
        #[arg(long, value_enum)]
        mode: Option<crate::history::HistoryMode>,
        /// Independently toggle recording user-authored queries and selectors (`true`/`false`)
        #[arg(long, value_parser = parse_flag_argument)]
        record_queries: Option<bool>,
        /// Independently toggle recording downloaded snippets and headings (`true`/`false`)
        #[arg(long, value_parser = parse_flag_argument)]
        record_excerpts: Option<bool>,
        /// Allow recording loopback/private-host HTTP(S) targets (`true`/`false`; never relaxes auth/passive-CDP exclusions)
        #[arg(long, value_parser = parse_flag_argument)]
        include_local: Option<bool>,
        /// Rolling UTC retention horizon in days (`1..=3650`, default `90`)
        #[arg(long, value_name = "DAYS")]
        retention_days: Option<u32>,
        /// Maximum aggregate history storage budget in MiB (`1..=512`, default `64`)
        #[arg(long, value_name = "MIB")]
        max_mb: Option<u64>,
        /// Exclude a domain (exact or `*.suffix`) from recording (repeatable)
        #[arg(long = "exclude-domain", value_name = "HOST")]
        exclude_domains: Vec<String>,
        /// Clear all configured `exclude_domains`
        #[arg(long)]
        clear_excluded_domains: bool,
    },
}

fn parse_surface_argument(value: &str) -> Result<crate::surface::CallerSurface, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "cli" => Ok(crate::surface::CallerSurface::Cli),
        "mcp" => Ok(crate::surface::CallerSurface::Mcp),
        _ => Err("expected cli or mcp".to_string()),
    }
}

#[derive(Subcommand)]
pub enum StatsAction {
    /// Clear usage ledger history, prune months strictly before `YYYY-MM`, or clear only the failure log
    Reset {
        /// Only prune monthly rollup files and failure entries strictly before this UTC month (`YYYY-MM`)
        #[arg(long, value_name = "YYYY-MM", conflicts_with = "failures")]
        before: Option<String>,
        /// Clear only the recent-failure diagnostic log (`failures.jsonl`), keeping aggregate counters
        #[arg(long, conflicts_with = "before")]
        failures: bool,
    },
    /// View or update persistent usage-ledger settings (such as failure logging opt-out)
    Config {
        /// Set recent failure diagnostic log mode (`on` = origin+path without query/fragment, `host` = origin only, `off` = disabled)
        #[arg(long, value_enum)]
        failure_log: Option<crate::stats::FailureLogMode>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_switch_collisions() {
        for flag in ["--focus", "--section", "--find"] {
            for value in ["-shm", "-v", "--max-connections"] {
                let parsed = Cli::try_parse_from(["pleb", "extract", flag, value, "-"]).unwrap();
                assert!(!parsed.global.verbose);
                let Command::Extract { arguments, .. } = parsed.command else {
                    panic!()
                };
                let selector = arguments
                    .selection
                    .focus
                    .as_ref()
                    .or_else(|| arguments.selection.find.first())
                    .or_else(|| arguments.selection.sections.first())
                    .unwrap();
                assert_eq!(selector.as_str(), value);
            }
            for value in ["--json", "--format", "--quiet", "--max-bytes=42"] {
                assert!(Cli::try_parse_from(["pleb", "extract", flag, value, "-"]).is_err());
            }
            assert!(Cli::try_parse_from(["pleb", "extract", flag]).is_err());
            assert!(
                !Cli::try_parse_from(["pleb", "extract", &format!("{flag}=--json"), "-"])
                    .unwrap()
                    .global
                    .json
            );
        }
        for cmd in ["fetch", "crawl"] {
            assert!(
                Cli::try_parse_from(["pleb", cmd, "--focus", "--json", "https://example.org"])
                    .is_err()
            );
            Cli::try_parse_from(["pleb", cmd, "--focus", "-v", "https://example.org"]).unwrap();
        }
    }

    #[test]
    fn json_conflicts_with_stream_in_both_positions() {
        let mut errors = Vec::new();
        for args in [["--json", "fetch"], ["fetch", "--json"]] {
            let err = Cli::try_parse_from(
                ["pleb"]
                    .into_iter()
                    .chain(args)
                    .chain(["--jsonl", "a", "b"]),
            )
            .err()
            .unwrap();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
            errors.push(err.to_string());
        }
        assert_eq!(errors[0], errors[1]);
    }

    #[test]
    fn cli_accepts_digest_alias_and_explains_document_and_evidence_options() {
        for (flag, value) in [("--focus", "-shm"), ("--section", "-v")] {
            Cli::try_parse_from(["pleb", "fetch", flag, value, "https://example.org"]).unwrap();
        }
        let digest = "a".repeat(64);
        for mut args in [
            vec!["pleb", "fetch"],
            vec!["pleb", "evidence", "capture", "audit"],
        ] {
            args.extend(["https://example.org", "--expected-sha256", &digest]);
            Cli::try_parse_from(args).unwrap();
        }
        let help = |args: &[&str]| Cli::try_parse_from(args).err().unwrap().to_string();
        let fetch = help(&["pleb", "fetch", "--help"]);
        assert!(
            fetch.contains("Repeat --section")
                && !fetch.contains("max_bytes")
                && !fetch.contains("262144")
        );
        assert!(help(&["pleb", "mcp", "--help"]).contains("pleb_evidence"));
        assert!(help(&["pleb", "evidence", "read", "--help"])
            .contains("cite:<collection>/<id>#<locator>[@start..end]"));

        let fetch_short = help(&["pleb", "fetch", "-h"]);
        let search_short = help(&["pleb", "search", "-h"]);
        let search_long = help(&["pleb", "search", "--help"]);
        assert!(
            fetch_short.len() < fetch.len() && fetch_short.len() <= 3_200,
            "expected compact `pleb fetch -h` (<= 3200 B), got {} B:\n{fetch_short}",
            fetch_short.len()
        );
        assert!(
            search_short.len() < search_long.len() && search_short.len() <= 1_400,
            "expected compact `pleb search -h` (<= 1400 B), got {} B:\n{search_short}",
            search_short.len()
        );
        assert!(
            fetch_short.contains("--focus")
                && fetch_short.contains("--proxy")
                && fetch_short.contains("--cdp-url")
                && fetch.contains("--daemon-idle-timeout")
        );
    }

    #[test]
    fn storage_state_exact_stdin_sentinel_rejects_trailing_slash() {
        use crate::auth::storage_state::JarSource;

        let bad_cookie_header = StorageStateArguments {
            storage_state: None,
            cookie_header: Some(PathBuf::from("-/")),
            cookie_domain: Some("example.com".to_string()),
        };
        assert_eq!(
            bad_cookie_header.jar_source(),
            Err("--cookie-header only accepts '-' to read from stdin")
        );

        let ok_cookie_header = StorageStateArguments {
            storage_state: None,
            cookie_header: Some(PathBuf::from("-")),
            cookie_domain: Some("example.com".to_string()),
        };
        let (src, domain) = ok_cookie_header.jar_source().unwrap().unwrap();
        assert!(src.reads_stdin());
        assert_eq!(
            (src, domain),
            (JarSource::CookieHeaderStdin, "example.com".to_string())
        );

        let trailing_slash_storage = StorageStateArguments {
            storage_state: Some(PathBuf::from("-/")),
            cookie_header: None,
            cookie_domain: Some("example.com".to_string()),
        };
        let (src, domain) = trailing_slash_storage.jar_source().unwrap().unwrap();
        assert!(!src.reads_stdin());
        assert_eq!(
            (src, domain),
            (
                JarSource::Path(PathBuf::from("-/")),
                "example.com".to_string()
            )
        );

        let stdin_storage = StorageStateArguments {
            storage_state: Some(PathBuf::from("-")),
            cookie_header: None,
            cookie_domain: Some("example.com".to_string()),
        };
        let (src, domain) = stdin_storage.jar_source().unwrap().unwrap();
        assert!(src.reads_stdin());
        assert_eq!((src, domain), (JarSource::Stdin, "example.com".to_string()));
    }
}
