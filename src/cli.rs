//! Command-line interface definition for the `pleb` binary.
//!
//! Lives in the library so tests and the reference generator can introspect
//! `Cli::command()`; `src/main.rs` only dispatches.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand};
use schemars::JsonSchema;

use crate::arguments::evidence::{
    EvidenceCaptureArguments, EvidenceDeleteArguments, EvidenceDiffArguments,
    EvidenceImportArguments, EvidenceInitArguments, EvidenceListArguments, EvidenceReadArguments,
    EvidenceSearchArguments,
};
use crate::arguments::extract::ExtractArguments;
use crate::arguments::fetch::FetchArguments;
use crate::arguments::search::SearchArguments;
use crate::arguments::traversal::{CrawlArguments, MapArguments};
use crate::arguments::{BatchConcurrency, Bounded, ByteCount};
use crate::auth::bundle::CredentialGroup;
use crate::auth::{CredentialProvider, CredentialStorage};
use crate::context::RuntimeConfig;
use crate::schema::SchemaOperation;
use crate::setup;

#[derive(Parser)]
#[command(
    name = "pleb",
    version,
    about = "Local browser-grade web fetch (CLI + MCP) that resolves agent 403 blocks and empty shells"
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArguments,

    #[command(subcommand)]
    pub command: Command,
}

/// Options every subcommand accepts, before or after its name.
#[derive(clap::Args, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
pub struct GlobalArguments {
    /// Directory for local cache and session state; defaults to `~/.pleb`.
    #[arg(
        long,
        global = true,
        help_heading = "Global Options",
        env = "PLEB_HOME"
    )]
    pub state_dir: Option<PathBuf>,

    /// Enable verbose diagnostic logging to stderr.
    #[arg(short, long, global = true, help_heading = "Global Options")]
    pub verbose: bool,

    /// Suppress non-error status lines on stderr.
    #[arg(short, long, global = true, help_heading = "Global Options")]
    pub quiet: bool,

    /// Emit JSON output on stdout and JSON error envelopes on stderr.
    #[arg(long, global = true, help_heading = "Global Options")]
    pub json: bool,
}

/// Whole seconds of at least one, defaulting to `DEFAULT`.
pub type Seconds<const DEFAULT: u64> = Bounded<1, { u64::MAX }, DEFAULT>;

/// Request signing, shared by the network commands and `auth status`.
#[derive(clap::Args, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
pub struct SigningArguments {
    /// Disable RFC 9421 Web Bot Auth request signing.
    #[arg(long, env = "PLEB_NO_WEB_BOT_AUTH", value_parser = parse_flag_argument)]
    pub no_web_bot_auth: bool,
}

/// Transport options of the commands that build a network runtime: `fetch`, `search`,
/// `crawl`, `map`, `mcp`, `daemon run` and `status`.
#[derive(clap::Args, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
#[command(next_help_heading = "Network Options")]
pub struct NetworkArguments {
    /// SOCKS5 or HTTP proxy URL, such as `socks5://localhost:1080`.
    #[arg(long, env = "PLEB_PROXY")]
    pub proxy: Option<String>,

    /// Network request timeout in seconds.
    #[arg(long, default_value_t)]
    pub timeout: Seconds<30>,

    /// Maximum HTTP response body bytes to read; defaults to 16 MiB for documents and 128 MiB
    /// for raw output.
    #[arg(long)]
    pub max_response_bytes: Option<ByteCount>,

    /// CEF render timeout in seconds.
    #[arg(long, default_value_t)]
    pub cef_timeout: Seconds<60>,

    #[command(flatten)]
    #[schemars(flatten)]
    pub signing: SigningArguments,

    /// WebSocket CDP or Kitesurf endpoint URL: `ws://` on loopback, or `wss://`.
    #[arg(long, env = "PLEB_CDP_URL")]
    pub cdp_url: Option<String>,

    /// CDP render timeout in seconds.
    #[arg(long, env = "PLEB_CDP_TIMEOUT", default_value_t)]
    pub cdp_timeout: Seconds<60>,

    /// Prefer CDP over local CEF during `--render auto` escalation.
    #[arg(long, env = "PLEB_PREFER_CDP", value_parser = parse_flag_argument)]
    pub prefer_cdp: bool,

    /// Run transport in-process instead of through the background daemon.
    #[arg(long, env = "PLEB_NO_DAEMON", value_parser = parse_flag_argument)]
    pub no_daemon: bool,

    /// Idle timeout in seconds of the auto-started background daemon.
    #[arg(long, env = "PLEB_DAEMON_IDLE_SECONDS", default_value_t)]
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
            proxy: nonblank(&self.proxy),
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
            | Self::Mcp { network }
            | Self::Status { network }
            | Self::Daemon {
                action: DaemonAction::Run { network },
            } => Some(network),
            _ => None,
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
    /// Fetch one or more URLs (or '-' to read newline-separated URLs from stdin)
    Fetch {
        #[command(flatten)]
        command_line: FetchCommandLine,
        #[command(flatten)]
        arguments: FetchArguments,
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
        arguments: SearchArguments,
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
        network: NetworkArguments,
    },
    /// Discover URLs on a website via sitemap.xml and bounded HTML traversal
    Map {
        #[command(flatten)]
        arguments: MapArguments,
        #[command(flatten)]
        network: NetworkArguments,
    },
    /// Manage persistent unified transport daemon (Cronet/reqwest + CEF)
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
    /// Print or install the canonical version-locked pleb agent skill
    Skill {
        #[command(subcommand)]
        action: SkillAction,
    },
    /// Run a local stdio MCP server exposing pleb_fetch, pleb_extract, pleb_search, pleb_crawl, pleb_map, pleb_evidence, and pleb_status
    Mcp {
        #[command(flatten)]
        network: NetworkArguments,
    },
    /// Register `pleb mcp` and bundled skill with Claude Code and Codex
    Setup {
        /// Target agent harness to configure
        #[arg(long, value_enum, default_value_t = setup::SetupTarget::All)]
        target: setup::SetupTarget,
        /// Claude Code MCP scope (user, local, or project)
        #[arg(long, value_enum, default_value_t = setup::ClaudeScope::User)]
        scope: setup::ClaudeScope,
        /// Claude Code WebFetch hook mode (redirect, fallback, or none)
        #[arg(
            long,
            value_enum,
            default_value_t = setup::HookMode::Redirect,
            default_missing_value = "redirect",
            num_args = 0..=1
        )]
        hooks: setup::HookMode,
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
    /// Run harness hook adapters invoked by Claude Code
    Hook {
        #[command(subcommand)]
        action: HookAction,
    },
}

/// Domain-pinned Playwright session handoff of `pleb fetch` and `pleb crawl`; command-line only.
#[derive(clap::Args, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
pub struct StorageStateArguments {
    /// Playwright `storageState.json` file with mode `0600`, or `-` to read it from stdin;
    /// requires `--cookie-domain`.
    #[arg(long, value_name = "PATH|-")]
    pub storage_state: Option<PathBuf>,
    /// Bare DNS hostname that pins cookie eligibility for `--storage-state`.
    #[arg(long, value_name = "HOST")]
    pub cookie_domain: Option<String>,
}

/// Command-line-only arguments of `pleb fetch`.
#[derive(clap::Args, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchCommandLine {
    /// HTTP(S) URLs, or `-` to read newline-separated URLs from stdin; with `--no-navigate`, an
    /// optional expected origin.
    pub urls: Vec<String>,
    /// Parent page URL used to compute `Referer` and `Sec-Fetch-*` headers.
    #[arg(long)]
    pub referer: Option<String>,
    /// Write the raw response bytes, without extraction, to stdout or `--output`.
    #[arg(long, conflicts_with_all = [
        "format", "scope", "reveal", "tools", "focus", "sections", "outline", "offset",
        "metadata_only", "jsonl", "no_navigate", "scroll", "expected_sha256",
    ])]
    pub raw: bool,
    /// Stage one fetched asset into `<state_dir>/artifacts/` and print its local path.
    #[arg(long, conflicts_with_all = [
        "raw", "output", "format", "reveal", "tools", "focus", "sections", "outline", "offset",
        "metadata_only", "jsonl", "no_navigate", "scroll", "expected_sha256",
    ])]
    pub stage: bool,
    /// Write output to this file instead of stdout, only after success.
    #[arg(short = 'o', long, conflicts_with = "metadata_only")]
    pub output: Option<PathBuf>,
    /// Concurrent requests in batch mode.
    #[arg(long, default_value_t)]
    pub concurrency: BatchConcurrency,
    /// Stream one JSON object per completed URL in batch mode.
    #[arg(long, conflicts_with = "json")]
    pub jsonl: bool,
    #[command(flatten)]
    #[schemars(flatten)]
    pub storage: StorageStateArguments,
    /// Private (`0700`) directory that receives staged files of an authenticated `--stage`,
    /// `--stage-resources` or `--resources diagrams|all`.
    #[arg(long, value_name = "DIR")]
    pub output_dir: Option<PathBuf>,
}

/// Command-line-only arguments of `pleb extract`.
#[derive(clap::Args, JsonSchema, Clone, Debug, PartialEq, Eq)]
pub struct ExtractCommandLine {
    /// Input file path, or `-` to read stdin.
    #[arg(value_name = "INPUT")]
    pub input: Option<PathBuf>,
    /// Write output to this file instead of stdout, only after success.
    #[arg(short = 'o', long, conflicts_with = "metadata_only")]
    pub output: Option<PathBuf>,
    /// Maximum raw input bytes to read before rejecting the input.
    #[arg(long, default_value_t)]
    pub max_input_bytes: InputByteCount,
}

/// Raw input bytes `pleb extract` reads, defaulting to the document response limit.
pub type InputByteCount =
    Bounded<1, { u64::MAX }, { crate::transport::DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES as u64 }>;

#[derive(Subcommand)]
pub enum EvidenceAction {
    /// Initialize a collection with explicit custody and budget settings
    Init(EvidenceInitArguments),
    /// Capture a fresh public representation
    Capture(EvidenceCaptureArguments),
    /// Import a local file or stdin
    Import(EvidenceImportArguments),
    /// Replay and verify an exact citation
    Read(EvidenceReadArguments),
    /// Search the passages in a collection
    Search(EvidenceSearchArguments),
    /// Compare citations or align snapshots
    Diff(EvidenceDiffArguments),
    /// List collections or their snapshots
    List(EvidenceListArguments),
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
    Setup,
    /// Print selected credentials as one PLEB_CREDENTIALS value for sandboxed and cloud agents
    Export {
        /// Credential groups to include; web-bot-auth and cdp-access carry signing identity and access tokens
        #[arg(long, value_enum, value_delimiter = ',', default_values_t = [CredentialGroup::Search])]
        include: Vec<CredentialGroup>,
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
    Install {
        /// Target directory to write <DIR>/SKILL.md into instead of default agent locations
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
    /// Stop daemon and clear caches, artifacts, and site/search state (preserves credentials and site-rules.json)
    Clear,
}

#[test]
fn cli_accepts_digest_alias_and_explains_document_and_evidence_options() {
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
}
