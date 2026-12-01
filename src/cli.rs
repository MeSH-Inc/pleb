//! Command-line interface definition for the `pleb` binary.
//!
//! Lives in the library so tests and the reference generator can introspect
//! `Cli::command()`; `src/main.rs` only dispatches.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::auth::{CredentialProvider, CredentialStorage};
use crate::extract::{ExpandPolicy, ExtractionScope, OutputFormat};
use crate::policy::{RenderMode, ResourcePolicy, RobotsPolicy, SourceMode, ToolPolicy};
use crate::schema::SchemaOperation;
use crate::search::{Freshness, SearchMode, SearchProvider};
use crate::setup;
use crate::transport::reveal::RevealPolicy;

#[derive(Parser)]
#[command(
    name = "pleb",
    version,
    about = "Local browser-grade web fetch (CLI + MCP) that resolves agent 403 blocks and empty shells"
)]
pub struct Cli {
    /// SOCKS5/HTTP proxy URL (e.g., socks5://localhost:1080)
    #[arg(
        long,
        global = true,
        help_heading = "Global Options",
        env = "PLEB_PROXY"
    )]
    pub proxy: Option<String>,

    /// Network request timeout in seconds
    #[arg(
        long,
        global = true,
        help_heading = "Global Options",
        default_value = "30"
    )]
    pub timeout: u64,

    /// Maximum HTTP response body bytes to read (defaults: 16 MiB document, 128 MiB raw)
    #[arg(long, global = true, help_heading = "Global Options")]
    pub max_response_bytes: Option<usize>,

    /// CEF render timeout in seconds
    #[arg(
        long,
        global = true,
        help_heading = "Global Options",
        default_value = "60"
    )]
    pub cef_timeout: u64,

    /// Disable RFC 9421 Web Bot Auth request signing
    #[arg(long, global = true, help_heading = "Global Options", env = "PLEB_NO_WEB_BOT_AUTH", value_parser = parse_flag_argument)]
    pub no_web_bot_auth: bool,

    /// WebSocket CDP / Kitesurf endpoint URL (ws:// loopback or wss:// remote)
    #[arg(
        long,
        global = true,
        help_heading = "Global Options",
        env = "PLEB_CDP_URL"
    )]
    pub cdp_url: Option<String>,

    /// CDP render timeout in seconds
    #[arg(
        long,
        global = true,
        help_heading = "Global Options",
        env = "PLEB_CDP_TIMEOUT",
        default_value = "60"
    )]
    pub cdp_timeout: u64,

    /// Prefer CDP over local CEF during --render auto escalation
    #[arg(long, global = true, help_heading = "Global Options", env = "PLEB_PREFER_CDP", value_parser = parse_flag_argument)]
    pub prefer_cdp: bool,

    /// Directory for local cache and session state
    #[arg(
        long,
        global = true,
        help_heading = "Global Options",
        env = "PLEB_HOME"
    )]
    pub state_dir: Option<PathBuf>,

    /// Disable persistent background daemon sharing for this command
    #[arg(long, global = true, help_heading = "Global Options", env = "PLEB_NO_DAEMON", value_parser = parse_flag_argument)]
    pub no_daemon: bool,

    /// Idle timeout in seconds for the auto-spawned background daemon
    #[arg(
        long,
        global = true,
        help_heading = "Global Options",
        env = "PLEB_DAEMON_IDLE_SECONDS",
        default_value = "300"
    )]
    pub daemon_idle_timeout: u64,

    /// Enable verbose diagnostic logging to stderr
    #[arg(short, long, global = true, help_heading = "Global Options")]
    pub verbose: bool,

    /// Suppress non-error status metadata lines on stderr
    #[arg(short, long, global = true, help_heading = "Global Options")]
    pub quiet: bool,

    /// Emit structured JSON output on stdout and JSON error envelopes on stderr
    #[arg(long, global = true, help_heading = "Global Options")]
    pub json: bool,

    #[command(subcommand)]
    pub command: Command,
}

/// Parses boolean flag values (including `PLEB_*` environment values) with the shared vocabulary.
fn parse_flag_argument(value: &str) -> Result<bool, String> {
    crate::context::parse_flag_value(value)
        .ok_or_else(|| "expected 1, true, yes, on, 0, false, no, or off".to_string())
}

#[derive(clap::Args)]
pub struct ProjectionArguments {
    /// Output format
    #[arg(long, value_enum, default_value_t = OutputFormat::Markdown)]
    pub format: OutputFormat,
    /// Content extraction scope
    #[arg(long, value_enum, default_value_t = ExtractionScope::Clean)]
    pub scope: ExtractionScope,
    /// In-landmark ARIA disclosure rescue policy
    #[arg(long, value_enum, default_value_t = ExpandPolicy::None)]
    pub expand: ExpandPolicy,
    /// Linked resource policy
    #[arg(long, value_enum, default_value_t = ResourcePolicy::None)]
    pub resources: ResourcePolicy,
    /// WebMCP tool indexing policy
    #[arg(long, value_enum, default_value_t = ToolPolicy::None)]
    pub tools: ToolPolicy,
    /// Strip image references from markdown output
    #[arg(long)]
    pub no_images: bool,
    /// Unwrap hyperlink URLs in markdown output
    #[arg(long)]
    pub no_links: bool,
    /// Truncate extracted content to at most N bytes
    #[arg(long)]
    pub max_bytes: Option<usize>,
    /// Project long markdown/text output onto query-relevant sections (BM25 + bounded collapsed-section map; default 16000-byte budget or --max-bytes)
    #[arg(long)]
    pub focus: Option<String>,
    /// Select Markdown sections by heading, including subsections (repeatable)
    #[arg(long = "section", action = clap::ArgAction::Append, value_name = "SELECTOR")]
    pub sections: Vec<String>,
    /// Include only resource descriptors of these kinds (repeatable)
    #[arg(long = "resource-kind", action = clap::ArgAction::Append, value_name = "KIND")]
    pub resource_kinds: Vec<crate::extract::ResourceKind>,
    /// Return a compact indented Markdown heading outline with subtree sizes instead of full body
    #[arg(long)]
    pub outline: bool,
    /// Start byte offset within the extracted content for fence-safe sequential continuation
    #[arg(long, default_value_t = 0)]
    pub offset: usize,
    /// Omit the content field from JSON output and emit metadata only
    #[arg(long)]
    pub metadata_only: bool,
    /// Write output to file path instead of stdout after success
    #[arg(short = 'o', long, conflicts_with = "metadata_only")]
    pub output: Option<PathBuf>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Print the offline JSON Schema contract catalog
    Schema {
        #[arg(value_enum, default_value_t = SchemaOperation::All)]
        operation: SchemaOperation,
    },
    /// Fetch one or more URLs (or '-' to read newline-separated URLs from stdin)
    Fetch {
        /// Target URL(s) (http/https), or '-' to read URLs from stdin (optional with --no-navigate as origin assertion)
        urls: Vec<String>,
        /// Attach read-only to an already-loaded loopback /devtools/page/<id> tab without navigating
        #[arg(long)]
        no_navigate: bool,
        #[command(flatten)]
        projection: ProjectionArguments,
        /// Pre-capture DOM reveal policy for unmounted tabs and disclosures
        #[arg(long, value_enum, default_value_t = RevealPolicy::None)]
        reveal: RevealPolicy,
        /// Progressive viewport scroll steps before DOM capture (0-20)
        #[arg(long, default_value_t = 0)]
        scroll: usize,
        /// Transport mode
        #[arg(long, value_enum, default_value_t = RenderMode::Auto)]
        render: RenderMode,
        /// Structured source negotiation mode
        #[arg(long, value_enum, default_value_t = SourceMode::Auto)]
        source: SourceMode,
        /// Stage or inline resource IDs from the current page (e.g. r_01ab23cd,r_45ef6789)
        #[arg(long, value_delimiter = ',')]
        stage_resources: Vec<String>,
        /// Optional parent page URL used to compute Referer and Sec-Fetch-* headers
        #[arg(long)]
        referer: Option<String>,
        /// Write the raw response bytes, without extraction, to stdout or --output
        #[arg(long, conflicts_with_all = ["format", "scope"])]
        raw: bool,
        /// Stage a single fetched asset into <state_dir>/artifacts/ and print its local path
        #[arg(long, conflicts_with_all = ["output", "metadata_only", "jsonl"])]
        stage: bool,
        /// CSS selector to wait for when CEF or CDP renders
        #[arg(long)]
        wait_for_selector: Option<String>,
        /// Whether to honor robots.txt for this fetch
        #[arg(long, value_enum, default_value_t = RobotsPolicy::Ignore)]
        robots: RobotsPolicy,
        /// Bypass the local unauthenticated HTTP pagination cache (no reads, no writes)
        #[arg(long)]
        no_cache: bool,
        /// Require the acquired representation to match this SHA-256 digest
        #[arg(long = "expect-sha256", value_name = "SHA256")]
        expected_sha256: Option<String>,
        /// Maximum concurrent requests in batch mode (1-16)
        #[arg(long, default_value = "4")]
        concurrency: usize,
        /// Stream one JSON object per completed URL in batch mode
        #[arg(long, conflicts_with = "json")]
        jsonl: bool,
        /// Path to a 0600 Playwright storageState.json file, or '-' to read from stdin (requires --cookie-domain)
        #[arg(long, value_name = "PATH|-")]
        storage_state: Option<PathBuf>,
        /// Bare DNS hostname pinning cookie eligibility when --storage-state is provided
        #[arg(long, value_name = "HOST")]
        cookie_domain: Option<String>,
        /// Private (0700) output directory required for authenticated --stage, --stage-resources, or --resources diagrams|all
        #[arg(long, value_name = "DIR")]
        output_dir: Option<PathBuf>,
    },
    /// Extract clean Markdown, text, or HTML offline from stdin or a local file
    Extract {
        /// Input file path, or '-' to read from stdin
        #[arg(value_name = "INPUT")]
        input: Option<PathBuf>,
        /// Credential-free http/https origin URL for link resolution, base href fallback, and metadata (never fetched; relative links stay unexpanded when omitted)
        #[arg(long)]
        url: Option<String>,
        /// MIME Content-Type of the input payload (inferred from file/URL extension when omitted; defaults to text/html)
        #[arg(long)]
        content_type: Option<String>,
        #[command(flatten)]
        projection: ProjectionArguments,
        /// Maximum raw input bytes to read before rejecting (default: 16 MiB)
        #[arg(long, default_value_t = crate::transport::DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES)]
        max_input_bytes: usize,
    },
    /// Search the web and print results
    Search {
        /// Search query
        query: String,
        /// Maximum number of results (1-20)
        #[arg(short = 'n', long = "limit", default_value = "8")]
        limit: usize,
        /// Search provider
        #[arg(long, value_enum, default_value_t = SearchProvider::Auto)]
        provider: SearchProvider,
        /// Search routing intent mode
        #[arg(long, value_enum, default_value_t = SearchMode::Auto)]
        mode: SearchMode,
        /// Print only one bare URL per line (nothing on empty results)
        #[arg(long, conflicts_with = "json")]
        urls_only: bool,
        /// Filter search results by recency
        #[arg(long, value_enum)]
        freshness: Option<Freshness>,
        /// Restrict search results to a domain (prepends site:<domain>)
        #[arg(long)]
        site: Option<String>,
        /// Request additional snippet excerpts from supported search providers
        #[arg(long)]
        extra_snippets: bool,
    },
    /// Manage stored search, agent identity, and CDP Access credentials
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// Crawl a website starting from a URL (per-page content capped at 10 KiB; plain output at 100 KiB)
    Crawl {
        /// Starting URL
        url: String,
        /// Maximum link depth (max 5)
        #[arg(short, long, default_value = "2")]
        depth: u32,
        /// Maximum pages to fetch (max 50)
        #[arg(short = 'n', long, default_value = "10")]
        max_pages: u32,
        /// Content extraction scope
        #[arg(long, value_enum, default_value_t = ExtractionScope::Clean)]
        scope: ExtractionScope,
        /// Only follow URLs whose path starts with this prefix
        #[arg(long)]
        path_filter: Option<String>,
        /// Optional query for per-page BM25 section projection
        #[arg(long)]
        focus: Option<String>,
        /// Maximum total page acquisition attempts (including seed, failures, and skips)
        #[arg(long)]
        max_attempts: Option<u32>,
        /// Maximum aggregate extracted content bytes across returned pages
        #[arg(long)]
        max_output_bytes: Option<usize>,
        /// Bypass the local anonymous HTTP page cache
        #[arg(long)]
        no_cache: bool,
        /// Also fetch discovered PDF, JSON, NDJSON, CSV, TSV, and feed document leaves during crawl
        #[arg(long)]
        include_leaves: bool,
        /// Whether to honor robots.txt during crawl
        #[arg(long, value_enum, default_value_t = RobotsPolicy::Respect)]
        robots: RobotsPolicy,
        /// Path to a 0600 Playwright storageState.json file, or '-' to read from stdin (requires --cookie-domain)
        #[arg(long, value_name = "PATH|-")]
        storage_state: Option<PathBuf>,
        /// Bare DNS hostname pinning cookie eligibility when --storage-state is provided
        #[arg(long, value_name = "HOST")]
        cookie_domain: Option<String>,
    },
    /// Discover URLs on a website via sitemap.xml and bounded HTML traversal
    Map {
        /// Starting URL
        url: String,
        /// Maximum URLs to discover (max 5000)
        #[arg(short = 'n', long, default_value = "100")]
        limit: u32,
        /// Skip sitemap.xml discovery
        #[arg(long)]
        no_sitemap: bool,
        /// Only include URLs whose path starts with this prefix
        #[arg(long)]
        path_filter: Option<String>,
        /// Maximum HTML page attempts during discovery (default 20)
        #[arg(long)]
        max_attempts: Option<u32>,
        /// Bypass the local anonymous HTTP page cache
        #[arg(long)]
        no_cache: bool,
        /// Whether to honor robots.txt during discovery
        #[arg(long, value_enum, default_value_t = RobotsPolicy::Respect)]
        robots: RobotsPolicy,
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
    Status,
    /// Print or install the canonical version-locked pleb agent skill
    Skill {
        #[command(subcommand)]
        action: SkillAction,
    },
    /// Run a local stdio MCP server exposing pleb_fetch, pleb_extract, pleb_search, pleb_crawl, pleb_map, and pleb_status
    Mcp,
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
    /// Show search provider, Web Bot Auth, and CDP Access credential and cooldown status
    Status,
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
    Run,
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
