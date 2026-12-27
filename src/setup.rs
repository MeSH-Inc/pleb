use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::context::McpProfile;
use crate::mcp::ToolOperation;

static SETTINGS_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
const HOOK_EVENTS: [&str; 2] = ["PreToolUse", "PostToolUseFailure"];
const MAX_HOOK_STDIN_BYTES: u64 = 256 * 1024;
const ANTIGRAVITY_HOOK_KEY: &str = "pleb-websearch";
const CODEX_READINESS: &str = "catalog";
const CODEX_TIMEOUT_SEC: u64 = 45;
const RESTART_HINT: &str = "The pleb_* MCP tools appear only in a new harness session; the pleb CLI (pleb search, pleb fetch) works now.";
const ANTIGRAVITY_MARKERS: [&str; 4] = [
    ".gemini/config/mcp_config.json",
    ".gemini/config/config.json",
    ".gemini/antigravity",
    ".gemini/antigravity-cli",
];
const ANTIGRAVITY_ENVS: [&str; 3] = [
    "PLEB_ANTIGRAVITY_MCP_CONFIG",
    "PLEB_ANTIGRAVITY_HOOKS",
    "PLEB_ANTIGRAVITY_SETTINGS",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupTarget {
    #[default]
    All,
    Claude,
    Codex,
    Antigravity,
    Opencode,
    Gemini,
    Cursor,
    #[value(name = "claude-desktop")]
    #[serde(rename = "claude-desktop")]
    ClaudeDesktop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeScope {
    #[default]
    User,
    Local,
    Project,
}

impl ClaudeScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Local => "local",
            Self::Project => "project",
        }
    }
}

/// Claude Code WebFetch hook mode installed into Claude settings.json.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HookMode {
    Fallback,
    #[default]
    Redirect,
    None,
}

impl HookMode {
    /// Returns the CLI/JSON kebab/snake identifier for this hook mode.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fallback => "fallback",
            Self::Redirect => "redirect",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SetupOptions {
    pub target: SetupTarget,
    pub claude_scope: ClaudeScope,
    pub hooks: HookMode,
    pub profile: McpProfile,
    pub public_only: bool,
    pub allow_read_tools: bool,
    pub remove: bool,
    pub dry_run: bool,
    pub pleb_binary: Option<PathBuf>,
}

impl Default for SetupOptions {
    fn default() -> Self {
        Self {
            target: SetupTarget::All,
            claude_scope: ClaudeScope::User,
            hooks: HookMode::Redirect,
            profile: McpProfile::Full,
            public_only: false,
            allow_read_tools: false,
            remove: false,
            dry_run: false,
            pleb_binary: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HarnessSetupResult {
    pub target: &'static str,
    pub status: &'static str,
    pub binary: Option<String>,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkillInstallStatus {
    pub path: String,
    pub status: &'static str,
}

/// Outcome of configuring or removing a harness web hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookSetupResult {
    pub target: &'static str,
    pub mode: &'static str,
    pub status: &'static str,
    pub settings_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<&'static str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remove: Option<String>,
}

/// Outcome of configuring or removing opt-in narrow read-only MCP tool allow rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PermissionSetupResult {
    pub target: &'static str,
    pub status: &'static str,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<&'static str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<&'static str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo: Option<String>,
}

/// Read-only runtime trap or drift diagnostic discovered in a local harness configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HarnessDiagnostic {
    pub target: &'static str,
    pub code: &'static str,
    pub severity: &'static str,
    pub summary: String,
    pub remediation: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SetupReport {
    pub pleb_binary: String,
    pub dry_run: bool,
    pub remove: bool,
    pub results: Vec<HarnessSetupResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook: Option<HookSetupResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub antigravity_hook: Option<HookSetupResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<PermissionSetupResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<SkillInstallStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_hint: Option<&'static str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_onboarding: Option<crate::search::SearchOnboarding>,
}

// (target, display_name, env_var, cli_name, install_hint, scoped)
type CliMcpDef = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    bool,
);
const CLI_CLAUDE: CliMcpDef = (
    "claude",
    "Claude Code",
    "PLEB_CLAUDE_BIN",
    "claude",
    "Claude Code",
    true,
);
const CLI_CODEX: CliMcpDef = (
    "codex",
    "Codex",
    "PLEB_CODEX_BIN",
    "codex",
    "Codex CLI",
    false,
);
const CLI_AGY: CliMcpDef = (
    "antigravity",
    "Antigravity",
    "PLEB_AGY_BIN",
    "agy",
    "Antigravity CLI",
    false,
);

// (SetupTarget, target, env_override, cli_name, top_key, opencode_format)
type JsonMcpDef = (
    SetupTarget,
    &'static str,
    &'static str,
    Option<&'static str>,
    &'static str,
    bool,
);
const JSON_AGY: JsonMcpDef = (
    SetupTarget::Antigravity,
    "antigravity",
    "PLEB_ANTIGRAVITY_MCP_CONFIG",
    Some("agy"),
    "mcpServers",
    false,
);
const JSON_MCP_HOSTS: &[JsonMcpDef] = &[
    (
        SetupTarget::Opencode,
        "opencode",
        "PLEB_OPENCODE_CONFIG",
        Some("opencode"),
        "mcp",
        true,
    ),
    (
        SetupTarget::Gemini,
        "gemini",
        "PLEB_GEMINI_SETTINGS",
        Some("gemini"),
        "mcpServers",
        false,
    ),
    (
        SetupTarget::Cursor,
        "cursor",
        "PLEB_CURSOR_MCP_CONFIG",
        Some("cursor"),
        "mcpServers",
        false,
    ),
    (
        SetupTarget::ClaudeDesktop,
        "claude-desktop",
        "PLEB_CLAUDE_DESKTOP_CONFIG",
        None,
        "mcpServers",
        false,
    ),
];

struct HookHostSpec {
    target: &'static str,
    env_override: &'static str,
    fallback_event: &'static str,
    container_key: Option<&'static str>,
    matchers: &'static [(&'static str, &'static str)],
    remove_summary: &'static str,
    redirect_effect: &'static str,
    fallback_effect: &'static str,
}

const CLAUDE_HOOK_HOST: HookHostSpec = HookHostSpec {
    target: "claude",
    env_override: "PLEB_CLAUDE_SETTINGS",
    fallback_event: "PostToolUseFailure",
    container_key: None,
    matchers: &[
        ("WebFetch", "claude-webfetch"),
        ("WebSearch", "claude-websearch"),
    ],
    remove_summary: "remove pleb WebFetch and WebSearch hooks",
    redirect_effect:
        "Claude Code WebFetch and WebSearch calls are redirected to pleb before they run.",
    fallback_effect:
        "When Claude Code WebFetch or WebSearch fails, Claude is told to retry with pleb.",
};

const ANTIGRAVITY_HOOK_HOST: HookHostSpec = HookHostSpec {
    target: "antigravity",
    env_override: "PLEB_ANTIGRAVITY_HOOKS",
    fallback_event: "PostToolUse",
    container_key: Some(ANTIGRAVITY_HOOK_KEY),
    matchers: &[("search_web", "antigravity-websearch")],
    remove_summary: "remove pleb search_web hook",
    redirect_effect: "Antigravity search_web calls are redirected to pleb before they run.",
    fallback_effect: "When Antigravity search_web fails, Antigravity is told to retry with pleb.",
};

struct PermissionHostSpec {
    target: &'static str,
    format_rule: fn(&str) -> String,
    resolve_path: fn(ClaudeScope) -> Result<PathBuf>,
    effect: &'static str,
}

const CLAUDE_PERM_HOST: PermissionHostSpec = PermissionHostSpec {
    target: "claude",
    format_rule: claude_allow_rule,
    resolve_path: resolve_claude_settings_path,
    effect: "Pre-allows narrow read-only pleb_* MCP tools in Claude Code permissions.allow (pleb_evidence remains gated).",
};

const ANTIGRAVITY_PERM_HOST: PermissionHostSpec = PermissionHostSpec {
    target: "antigravity",
    format_rule: antigravity_allow_rule,
    resolve_path: |_| env_path_or_home("PLEB_ANTIGRAVITY_SETTINGS", ".gemini/antigravity-cli/settings.json"),
    effect: "Pre-allows narrow read-only mcp(pleb/pleb_*) tools in Antigravity CLI permissions.allow (pleb_evidence remains gated).",
};

struct ClaudeHookSpec {
    tool_name: &'static str,
    pleb_tool: &'static str,
    pleb_cli: &'static str,
    input_field: &'static str,
    max_chars: usize,
    reason_clause: &'static str,
    guidance: &'static str,
    quote_value: bool,
}

const WEBFETCH_HOOK_SPEC: ClaudeHookSpec = ClaudeHookSpec {
    tool_name: "WebFetch",
    pleb_tool: "mcp__pleb__pleb_fetch",
    pleb_cli: "pleb fetch",
    input_field: "url",
    max_chars: 1024,
    reason_clause: "local Chrome TLS + 403/SPA escalation",
    guidance: "Use focus for a known term. Otherwise start with outline=true, max_bytes=2000, then request sections (CLI --outline --max-bytes 2000, then --section).",
    quote_value: false,
};

const WEBSEARCH_HOOK_SPEC: ClaudeHookSpec = ClaudeHookSpec {
    tool_name: "WebSearch",
    pleb_tool: "mcp__pleb__pleb_search",
    pleb_cli: "pleb search",
    input_field: "query",
    max_chars: 512,
    reason_clause: "local multi-provider credit routing + search cache",
    guidance: "Pass read_bytes=4000 to search and read top public pages in one call, or follow up with pleb_fetch.",
    quote_value: true,
};

fn env_non_empty(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}
fn env_is_set(name: &str) -> bool {
    env_non_empty(name).is_some()
}
fn resolve_home_dir() -> Result<PathBuf> {
    env_non_empty("HOME")
        .or_else(|| env_non_empty("USERPROFILE"))
        .map(PathBuf::from)
        .context("cannot resolve HOME directory")
}
fn resolve_xdg_config_home() -> Result<PathBuf> {
    Ok(env_non_empty("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or(resolve_home_dir()?.join(".config")))
}
fn env_path_or_home(env_var: &str, rel_path: &str) -> Result<PathBuf> {
    Ok(env_non_empty(env_var)
        .map(PathBuf::from)
        .unwrap_or(resolve_home_dir()?.join(rel_path)))
}
fn resolve_claude_settings_path(scope: ClaudeScope) -> Result<PathBuf> {
    if let Some(p) = env_non_empty("PLEB_CLAUDE_SETTINGS") {
        return Ok(PathBuf::from(p));
    }
    Ok(match scope {
        ClaudeScope::User => resolve_home_dir()?.join(".claude/settings.json"),
        ClaudeScope::Project => PathBuf::from(".claude/settings.json"),
        ClaudeScope::Local => PathBuf::from(".claude/settings.local.json"),
    })
}
fn resolve_codex_config_path() -> Result<PathBuf> {
    if let Some(p) = env_non_empty("PLEB_CODEX_CONFIG") {
        return Ok(PathBuf::from(p));
    }
    Ok(env_non_empty("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or(resolve_home_dir()?.join(".codex"))
        .join("config.toml"))
}
fn resolve_json_mcp_path(def: &JsonMcpDef) -> Result<PathBuf> {
    if let Some(p) = env_non_empty(def.2) {
        return Ok(PathBuf::from(p));
    }
    Ok(match def.0 {
        SetupTarget::Antigravity => resolve_home_dir()?.join(".gemini/config/mcp_config.json"),
        SetupTarget::Opencode => resolve_xdg_config_home()?.join("opencode/opencode.json"),
        SetupTarget::Gemini => resolve_home_dir()?.join(".gemini/settings.json"),
        SetupTarget::Cursor => resolve_home_dir()?.join(".cursor/mcp.json"),
        SetupTarget::ClaudeDesktop if cfg!(target_os = "macos") => resolve_home_dir()?
            .join("Library/Application Support/Claude/claude_desktop_config.json"),
        SetupTarget::ClaudeDesktop if cfg!(target_os = "windows") => env_non_empty("APPDATA")
            .map(PathBuf::from)
            .unwrap_or(resolve_home_dir()?)
            .join("Claude/claude_desktop_config.json"),
        SetupTarget::ClaudeDesktop => {
            resolve_xdg_config_home()?.join("Claude/claude_desktop_config.json")
        }
        _ => bail!("unsupported JSON MCP target"),
    })
}
fn detect_antigravity_markers() -> bool {
    if ANTIGRAVITY_ENVS.into_iter().any(env_is_set)
        || resolve_harness_binary("PLEB_AGY_BIN", "agy").is_some()
    {
        return true;
    }
    // Do NOT treat `~/.gemini/config/` alone as proof: `pleb skill install` creates its `skills/` dir.
    resolve_home_dir().is_ok_and(|home| {
        ANTIGRAVITY_MARKERS
            .into_iter()
            .any(|r| home.join(r).exists())
    })
}
fn mcp_server_args(profile: McpProfile, public_only: bool) -> Vec<&'static str> {
    let mut args = vec!["mcp"];
    if profile == McpProfile::Core {
        args.extend(["--profile", "core"]);
    }
    if public_only {
        args.push("--public-only");
    }
    args
}
impl SetupOptions {
    // Only enum-derived words and fixed flags. A follow-up must not change
    // the target scope, privilege surface, or install unrelated skills.
    fn follow_up(&self, target: &str, hooks: HookMode, remove: bool) -> String {
        let mut words = vec!["pleb", "setup", "--target", target];
        if target == "claude" {
            words.extend(["--scope", self.claude_scope.as_str()]);
        }
        words.extend([
            "--profile",
            match self.profile {
                McpProfile::Core => "core",
                McpProfile::Full => "full",
            },
        ]);
        if self.public_only {
            words.push("--public-only");
        }
        if self.allow_read_tools {
            words.push("--allow-read-tools");
        }
        words.extend(["--skip-skill", "--hooks", hooks.as_str()]);
        if remove {
            words.push("--remove");
        }
        words.join(" ")
    }
}

/// `pleb_evidence` is strictly excluded because it carries `destructiveHint: true`.
fn read_only_tools_for_profile(profile: McpProfile) -> Vec<&'static str> {
    ToolOperation::specs()
        .iter()
        .filter(|spec| {
            spec.exposed_in(profile)
                && !spec.writes_durable_state
                && spec.operation != ToolOperation::Evidence
        })
        .map(|spec| spec.tool_name)
        .collect()
}
fn claude_allow_rule(tool: &str) -> String {
    format!("mcp__pleb__{tool}")
}
fn antigravity_allow_rule(tool: &str) -> String {
    format!("mcp(pleb/{tool})")
}
fn hook_mode_for_event(event: &str) -> &'static str {
    if event == "PreToolUse" {
        "redirect"
    } else {
        "fallback"
    }
}
fn hook_result(
    target: &'static str,
    mode: &'static str,
    status: &'static str,
    path: &Path,
    detail: Option<String>,
) -> HookSetupResult {
    HookSetupResult {
        target,
        mode,
        status,
        settings_path: path.display().to_string(),
        detail,
        effect: None,
        undo: None,
        remove: None,
    }
}
fn harness_entry(
    target: &'static str,
    status: &'static str,
    binary: Option<PathBuf>,
    command: String,
    detail: Option<String>,
) -> HarnessSetupResult {
    HarnessSetupResult {
        target,
        status,
        binary: binary.map(|p| p.display().to_string()),
        command,
        detail,
    }
}

/// Renders a portable MCP host configuration JSON snippet for pasting into any MCP client.
pub fn render_mcp_json_snippet(
    pleb_binary: Option<&Path>,
    profile: McpProfile,
    public_only: bool,
) -> Result<Value> {
    let pleb = resolve_pleb_binary(pleb_binary)?
        .to_string_lossy()
        .into_owned();
    let args = mcp_server_args(profile, public_only);
    Ok(json!({ "mcpServers": { "pleb": { "command": pleb, "args": args } } }))
}

pub fn run_setup(options: &SetupOptions) -> Result<SetupReport> {
    let pleb_str = resolve_pleb_binary(options.pleb_binary.as_deref())?
        .to_string_lossy()
        .into_owned();
    let explicit = options.target != SetupTarget::All;
    let wants = |t| options.target == SetupTarget::All || options.target == t;
    let mcp_args = mcp_server_args(options.profile, options.public_only);
    let mut results = Vec::new();

    if wants(SetupTarget::Claude) {
        results.push(setup_cli_mcp(
            CLI_CLAUDE, &pleb_str, &mcp_args, options, explicit,
        )?);
    }
    if wants(SetupTarget::Codex) {
        let mut res = setup_cli_mcp(CLI_CODEX, &pleb_str, &mcp_args, options, explicit)?;
        if matches!(res.status, "configured" | "up_to_date") {
            // `codex mcp add` has no flags for these; failure is reported without aborting other hosts.
            let settings = format!(
                "startup_readiness={CODEX_READINESS}, startup_timeout_sec={CODEX_TIMEOUT_SEC}"
            );
            res.detail =
                match resolve_codex_config_path().and_then(|p| ensure_codex_startup_settings(&p)) {
                    Ok(true) => Some(settings),
                    Ok(false) => None,
                    Err(err) => Some(format!("could not set {settings}: {err:#}")),
                };
        }
        results.push(res);
    }
    if wants(SetupTarget::Antigravity) && (explicit || detect_antigravity_markers()) {
        let agy_bin = resolve_harness_binary("PLEB_AGY_BIN", "agy");
        if !env_is_set("PLEB_ANTIGRAVITY_MCP_CONFIG") && agy_bin.is_some() {
            results.push(setup_cli_mcp(
                CLI_AGY, &pleb_str, &mcp_args, options, explicit,
            )?);
        } else {
            let path = resolve_json_mcp_path(&JSON_AGY)?;
            results.push(configure_json_mcp_file(
                &JSON_AGY, &path, agy_bin, &pleb_str, &mcp_args, options,
            )?);
        }
    }
    for def in JSON_MCP_HOSTS.iter().filter(|d| wants(d.0)) {
        let path = resolve_json_mcp_path(def)?;
        let cli = def.3.and_then(find_in_path);
        let detected = env_is_set(def.2)
            || path.exists()
            || path.parent().is_some_and(Path::exists)
            || cli.is_some();
        if explicit || detected {
            results.push(configure_json_mcp_file(
                def, &path, cli, &pleb_str, &mcp_args, options,
            )?);
        }
    }

    let seen = |t: &str| {
        results
            .iter()
            .any(|r| r.target == t && r.status != "not_found")
    };
    let (claude_ok, codex_ok, agy_ok) = (seen("claude"), seen("codex"), seen("antigravity"));
    let run_hook =
        |t, ok, spec: &HookHostSpec, path: Result<PathBuf>| -> Result<Option<HookSetupResult>> {
            if wants(t) && options.hooks != HookMode::None {
                configure_hooks(spec, &path?, &pleb_str, options, options.target == t || ok)
            } else {
                Ok(None)
            }
        };
    let hook = run_hook(
        SetupTarget::Claude,
        claude_ok,
        &CLAUDE_HOOK_HOST,
        resolve_claude_settings_path(options.claude_scope),
    )?;
    let antigravity_hook = run_hook(
        SetupTarget::Antigravity,
        agy_ok,
        &ANTIGRAVITY_HOOK_HOST,
        env_path_or_home("PLEB_ANTIGRAVITY_HOOKS", ".gemini/config/hooks.json"),
    )?;

    let mut permissions = Vec::new();
    if options.allow_read_tools || options.remove {
        for (t, ok, spec) in [
            (SetupTarget::Claude, claude_ok, &CLAUDE_PERM_HOST),
            (SetupTarget::Antigravity, agy_ok, &ANTIGRAVITY_PERM_HOST),
        ] {
            if wants(t) && (options.target == t || ok) {
                let path = (spec.resolve_path)(options.claude_scope)?;
                permissions.extend(configure_json_read_permissions(spec, &path, options)?);
            }
        }
        if options.allow_read_tools
            && !options.remove
            && wants(SetupTarget::Codex)
            && (options.target == SetupTarget::Codex || codex_ok)
        {
            permissions.push(PermissionSetupResult {
                target: "codex",
                status: "not_needed",
                settings_path: resolve_codex_config_path().ok().map(|p| p.display().to_string()),
                tools: read_only_tools_for_profile(options.profile).to_vec(),
                detail: Some("Read-only pleb_* tools (including pleb_fetch) already advertise readOnlyHint=true and are auto-allowed under Codex's default policy; if config.toml sets default_tools_approval_mode = \"prompt\", add per-tool [mcp_servers.pleb.tools.<tool>] approval_mode = \"approve\" entries instead of blanket-approving pleb_evidence.".to_string()),
                effect: None,
                undo: None,
            });
        }
    }

    Ok(SetupReport {
        pleb_binary: pleb_str,
        dry_run: options.dry_run,
        remove: options.remove,
        results,
        hook,
        antigravity_hook,
        permissions,
        skills: Vec::new(),
        restart_hint: (!options.remove).then_some(RESTART_HINT),
        search_onboarding: None,
    })
}

fn read_hook_payload(stdin: &mut impl Read) -> Result<Option<Value>> {
    let mut buf = Vec::new();
    stdin.take(MAX_HOOK_STDIN_BYTES).read_to_end(&mut buf)?;
    Ok((!buf.is_empty())
        .then(|| serde_json::from_slice(&buf).ok())
        .flatten())
}
fn sanitize_hook_value(raw: &str, max_chars: usize) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect();
    (!cleaned.trim().is_empty()).then_some(cleaned)
}
fn write_line_flush(out: &mut impl Write, line: impl std::fmt::Display, code: u8) -> Result<u8> {
    writeln!(out, "{line}")?;
    out.flush()?;
    Ok(code)
}

fn run_claude_hook(
    spec: &ClaudeHookSpec,
    mode: HookMode,
    stdin: &mut impl Read,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<u8> {
    if mode == HookMode::None {
        return Ok(0);
    }
    let parsed = read_hook_payload(stdin)?;
    if parsed
        .as_ref()
        .and_then(|v| v.get("is_interrupt")?.as_bool())
        .unwrap_or(false)
    {
        return Ok(0);
    }
    let val = parsed
        .as_ref()
        .and_then(|v| v.get("tool_input")?.get(spec.input_field)?.as_str())
        .and_then(|s| sanitize_hook_value(s, spec.max_chars));
    let (name, tool, cli, field, reason, guide) = (
        spec.tool_name,
        spec.pleb_tool,
        spec.pleb_cli,
        spec.input_field,
        spec.reason_clause,
        spec.guidance,
    );
    let (subject, hint) = match val.as_deref() {
        Some(v) => {
            let qv = if spec.quote_value {
                format!("{v:?}")
            } else {
                format!("\"{v}\"")
            };
            let subj = if spec.quote_value {
                format!(" for {v:?}")
            } else {
                format!(" for {v}")
            };
            (
                subj,
                format!("`{tool}` (load via ToolSearch if needed, {field}={qv}) or `{cli} {qv}`"),
            )
        }
        None => (
            String::new(),
            format!("`{tool}` (load via ToolSearch if needed) or `{cli} <{field}>`"),
        ),
    };
    match mode {
        HookMode::Fallback => {
            let ctx = format!("{name} failed{subject}. Retry with {hint} ({reason}). {guide}");
            let payload = json!({ "hookSpecificOutput": { "hookEventName": "PostToolUseFailure", "additionalContext": ctx } });
            write_line_flush(stdout, payload, 0)
        }
        HookMode::Redirect => {
            let suffix = if val.is_some() {
                format!(" ({reason})")
            } else {
                String::new()
            };
            write_line_flush(
                stderr,
                format!("Use {hint} instead of built-in {name}{suffix}. {guide}"),
                2,
            )
        }
        HookMode::None => Ok(0),
    }
}

/// Executes the Claude Code `WebFetch` hook protocol for `PreToolUse` (`redirect`) or `PostToolUseFailure` (`fallback`).
pub fn run_claude_webfetch_hook(
    mode: HookMode,
    stdin: &mut impl Read,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<u8> {
    run_claude_hook(&WEBFETCH_HOOK_SPEC, mode, stdin, stdout, stderr)
}

/// Executes the Claude Code `WebSearch` hook protocol for `PreToolUse` (`redirect`) or `PostToolUseFailure` (`fallback`).
pub fn run_claude_websearch_hook(
    mode: HookMode,
    stdin: &mut impl Read,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<u8> {
    run_claude_hook(&WEBSEARCH_HOOK_SPEC, mode, stdin, stdout, stderr)
}

/// Executes the Antigravity `search_web` hook protocol using strict camelCase protojson on stdout.
///
/// Always exits `0` (Antigravity treats non-zero exit codes as fail-open failures): `redirect`
/// returns `{"decision":"deny","reason":...}`; `fallback` returns `{}` or `{"overwriteResult":...}`.
pub fn run_antigravity_websearch_hook(
    mode: HookMode,
    stdin: &mut impl Read,
    stdout: &mut impl Write,
) -> Result<u8> {
    if mode == HookMode::None {
        return write_line_flush(stdout, "{}", 0);
    }
    let parsed = read_hook_payload(stdin)?;
    let args = parsed.as_ref().and_then(|v| {
        let tc = v.get("toolCall")?;
        tc.get("args")
            .or_else(|| tc.get("arguments"))
            .and_then(Value::as_object)
    });
    let get = |k, max| {
        args.and_then(|a| a.get(k)?.as_str())
            .and_then(|s| sanitize_hook_value(s, max))
    };
    let (query, domain) = (get("query", 512), get("domain", 256));
    let mut kv = Vec::new();
    let mut cli = vec!["pleb search".to_string()];
    if let Some(d) = domain.as_deref() {
        kv.push(format!("site={d:?}"));
        cli.push(format!("--site {d:?}"));
    }
    if let Some(q) = query.as_deref() {
        kv.insert(0, format!("query={q:?}"));
        cli.push(format!("{q:?}"));
    } else if domain.is_some() {
        cli.push("<query>".to_string());
    }
    let mcp_hint = if kv.is_empty() {
        "`pleb_search`".to_string()
    } else {
        format!("`pleb_search` ({})", kv.join(", "))
    };
    let cli_hint = if query.is_none() && domain.is_none() {
        "`pleb search <query>`".to_string()
    } else {
        format!("`{}`", cli.join(" "))
    };
    let (reason, guide) = (
        WEBSEARCH_HOOK_SPEC.reason_clause,
        WEBSEARCH_HOOK_SPEC.guidance,
    );
    let payload = match mode {
        HookMode::Redirect => {
            json!({ "decision": "deny", "reason": format!("Use {mcp_hint} or {cli_hint} instead of built-in search_web ({reason}). {guide}") })
        }
        HookMode::Fallback => match parsed
            .as_ref()
            .and_then(|v| v.get("error")?.as_str())
            .and_then(|s| sanitize_hook_value(s, 512))
        {
            Some(err) => {
                json!({ "overwriteResult": format!("{err}\n\nsearch_web failed. Retry with {mcp_hint} or {cli_hint} ({reason}). {guide}") })
            }
            None => json!({}),
        },
        HookMode::None => json!({}),
    };
    write_line_flush(stdout, payload, 0)
}

fn configure_json_mcp_file(
    def: &JsonMcpDef,
    path: &Path,
    binary: Option<PathBuf>,
    pleb_bin: &str,
    mcp_args: &[&str],
    options: &SetupOptions,
) -> Result<HarnessSetupResult> {
    let (_, target, _, _, top_key, opencode) = *def;
    let p_str = path.display().to_string();
    let command = if options.remove {
        format!("remove {top_key}.pleb from {p_str}")
    } else {
        format!("update {top_key}.pleb in {p_str}")
    };
    let status = if options.dry_run {
        "planned"
    } else if options.remove && !path.exists() {
        "not_present"
    } else {
        update_settings_json(path, options.remove, |root, original| {
            let root_obj = root_obj_mut(root, path)?;
            if options.remove && !root_obj.contains_key(top_key) {
                return Ok("not_present");
            }
            let servers = ensure_obj(root_obj, top_key, path)?;
            if let Some(previous) = servers.get("pleb") {
                if !valid_json_registration(previous, opencode) {
                    bail!("unrecognized {top_key}.pleb in {}. Review it before replacing or removing it", path.display());
                }
            }
            if options.remove {
                return Ok(if servers.remove("pleb").is_some() {
                    "removed"
                } else {
                    "not_present"
                });
            }
            let entry = if opencode {
                let mut cmd = vec![pleb_bin];
                cmd.extend(mcp_args.iter().copied());
                json!({ "type": "local", "command": cmd, "enabled": true })
            } else {
                json!({ "command": pleb_bin, "args": mcp_args })
            };
            // Keep user-provided environment, tool restrictions, and other host keys.
            let server = ensure_obj(servers, "pleb", path)?;
            server.extend(
                entry
                    .as_object()
                    .expect("local registration is an object")
                    .clone(),
            );
            Ok(status_from_diff(root, original))
        })?
    };
    Ok(harness_entry(target, status, binary, command, Some(p_str)))
}

fn configure_hooks(
    spec: &HookHostSpec,
    path: &Path,
    pleb_bin: &str,
    options: &SetupOptions,
    explicit_or_present: bool,
) -> Result<Option<HookSetupResult>> {
    let exists = path.exists();
    if !explicit_or_present && !env_is_set(spec.env_override) && !exists {
        return Ok(None);
    }
    let mode = options.hooks;
    let event = match mode {
        HookMode::Redirect => "PreToolUse",
        HookMode::Fallback => spec.fallback_event,
        HookMode::None => "",
    };
    let cmds: Vec<(&str, String)> = spec
        .matchers
        .iter()
        .map(|&(m, a)| (m, format_hook_command(pleb_bin, a, mode)))
        .collect();
    let (status, detail) = if options.dry_run {
        let joined = cmds
            .iter()
            .map(|(_, c)| c.as_str())
            .collect::<Vec<_>>()
            .join(" ; ");
        (
            "planned",
            Some(if options.remove {
                spec.remove_summary.to_string()
            } else {
                format!("{event} -> {joined}")
            }),
        )
    } else if !exists && options.remove {
        ("not_present", None)
    } else {
        let status = update_settings_json(path, options.remove, |root, original| {
            let root_obj = root_obj_mut(root, path)?;
            if let Some(key) = spec.container_key {
                let removed = root_obj.remove(key).is_some();
                if options.remove {
                    return Ok(if removed { "removed" } else { "not_present" });
                }
                let entries: Vec<Value> = cmds.iter().map(|(m, c)| hook_entry_json(m, c)).collect();
                root_obj.insert(key.to_string(), json!({ event: entries }));
            } else {
                let removed = strip_pleb_hooks(root_obj);
                if options.remove {
                    return Ok(if removed { "removed" } else { "not_present" });
                }
                let arr = ensure_arr(ensure_obj(root_obj, "hooks", path)?, event, path)?;
                arr.extend(cmds.iter().map(|(m, c)| hook_entry_json(m, c)));
            }
            Ok(status_from_diff(root, original))
        })?;
        (status, (!options.remove).then(|| format!("event={event}")))
    };
    let mut res = hook_result(spec.target, mode.as_str(), status, path, detail);
    if !options.remove && matches!(status, "configured" | "planned" | "up_to_date") {
        let remove = options.follow_up(spec.target, mode, true);
        res.undo = Some(match mode {
            HookMode::Redirect => {
                res.effect = Some(spec.redirect_effect);
                options.follow_up(spec.target, HookMode::Fallback, false)
            }
            HookMode::Fallback => {
                res.effect = Some(spec.fallback_effect);
                remove.clone()
            }
            HookMode::None => unreachable!("disabled hooks are skipped"),
        });
        res.remove = Some(remove);
    }
    Ok(Some(res))
}

fn hook_entry_json(matcher: &str, command: &str) -> Value {
    json!({ "matcher": matcher, "hooks": [{ "type": "command", "command": command }] })
}
fn format_hook_command(pleb_bin: &str, adapter: &str, mode: HookMode) -> String {
    let safe = !pleb_bin.is_empty()
        && pleb_bin
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_-.:".contains(&b));
    let quoted = if safe {
        pleb_bin.to_string()
    } else {
        format!("'{}'", pleb_bin.replace('\'', "'\\''"))
    };
    format!("{quoted} hook {adapter} --mode {}", mode.as_str())
}
fn is_pleb_hook_command(cmd: &str) -> bool {
    let Some(exe) = extract_shell_executable(cmd) else {
        return false;
    };
    Path::new(&exe)
        .file_name()
        .is_some_and(|name| name == "pleb")
        && ["claude-webfetch", "claude-websearch"]
            .iter()
            .any(|adapter| {
                [HookMode::Redirect, HookMode::Fallback]
                    .iter()
                    .any(|mode| cmd.trim() == format_hook_command(&exe, adapter, *mode))
            })
}
fn strip_pleb_hooks(root_obj: &mut Map<String, Value>) -> bool {
    let Some(hooks_obj) = root_obj.get_mut("hooks").and_then(Value::as_object_mut) else {
        return false;
    };
    let mut removed_any = false;
    for event in HOOK_EVENTS {
        let Some(entries) = hooks_obj.get_mut(event).and_then(Value::as_array_mut) else {
            continue;
        };
        entries.retain_mut(|entry| {
            let Some(inner) = entry
                .as_object_mut()
                .and_then(|o| o.get_mut("hooks")?.as_array_mut())
            else {
                return true;
            };
            let before = inner.len();
            inner.retain(|h| {
                let ours = h
                    .get("command")
                    .and_then(Value::as_str)
                    .is_some_and(is_pleb_hook_command);
                removed_any |= ours;
                !ours
            });
            !(inner.len() != before && inner.is_empty())
        });
        if entries.is_empty() {
            hooks_obj.remove(event);
        }
    }
    if hooks_obj.is_empty() {
        root_obj.remove("hooks");
    }
    removed_any
}

fn configure_json_read_permissions(
    spec: &PermissionHostSpec,
    path: &Path,
    options: &SetupOptions,
) -> Result<Option<PermissionSetupResult>> {
    let tools = read_only_tools_for_profile(options.profile);
    let desired: Vec<String> = tools.iter().map(|t| (spec.format_rule)(t)).collect();
    let (explicit, remove) = (options.allow_read_tools, options.remove);
    let (status, detail) = if options.dry_run {
        if remove && !explicit {
            return Ok(None);
        }
        let msg = if remove {
            "remove narrow pleb read-only tool allow rules from permissions.allow".to_string()
        } else {
            format!("add {} to permissions.allow", desired.join(", "))
        };
        ("planned", Some(msg))
    } else if remove && !path.exists() {
        if !explicit {
            return Ok(None);
        }
        ("not_present", None)
    } else {
        let status = update_settings_json(path, remove, |root, original| {
            let root_obj = root_obj_mut(root, path)?;
            if remove {
                let Some(perms) = root_obj
                    .get_mut("permissions")
                    .and_then(Value::as_object_mut)
                else {
                    return Ok("not_present");
                };
                let Some(allow) = perms.get_mut("allow").and_then(Value::as_array_mut) else {
                    return Ok("not_present");
                };
                let before = allow.len();
                allow.retain(|e| !e.as_str().is_some_and(|r| desired.iter().any(|m| m == r)));
                let removed = allow.len() != before;
                if removed && allow.is_empty() {
                    perms.remove("allow");
                    if perms.is_empty() {
                        root_obj.remove("permissions");
                    }
                }
                return Ok(if removed { "removed" } else { "not_present" });
            }
            let allow = ensure_arr(ensure_obj(root_obj, "permissions", path)?, "allow", path)?;
            for rule in &desired {
                if !allow.iter().any(|v| v.as_str() == Some(rule.as_str())) {
                    allow.push(Value::String(rule.clone()));
                }
            }
            Ok(status_from_diff(root, original))
        })?;
        if remove && status == "not_present" && !explicit {
            return Ok(None);
        }
        (
            status,
            (!remove).then(|| format!("{} read-only tool rule(s)", desired.len())),
        )
    };
    Ok(Some(PermissionSetupResult {
        target: spec.target,
        status,
        settings_path: Some(path.display().to_string()),
        tools: if remove { Vec::new() } else { tools.to_vec() },
        detail,
        effect: (!remove).then_some(spec.effect),
        undo: (!remove).then(|| options.follow_up(spec.target, options.hooks, true)),
    }))
}

#[derive(Debug, Default, PartialEq, Eq)]
struct CodexPlebConfig {
    present: bool,
    malformed: bool,
    enabled: bool,
    command: Option<String>,
    args: Vec<String>,
    profile: McpProfile,
    startup_readiness: Option<String>,
    startup_timeout_set: bool,
    default_tools_approval_mode: Option<String>,
    tool_approval_modes: BTreeMap<String, String>,
}

/// Inserts missing recommended startup keys directly below `[mcp_servers.pleb]`, keeping all other bytes.
fn add_codex_startup_settings(raw: &str) -> Option<String> {
    // Only edit an actual explicit table. A string containing a line that
    // looks like a header, dotted keys, and inline tables are never targets.
    let doc = toml_edit::Document::parse(raw).ok()?;
    let table = doc.as_item().get("mcp_servers")?.get("pleb")?.as_table()?;
    if table.is_implicit() || table.is_dotted() {
        return None;
    }
    let mut missing = String::new();
    if !table.contains_key("startup_readiness") {
        missing.push_str(&format!("startup_readiness = \"{CODEX_READINESS}\"\n"));
    }
    if !table.contains_key("startup_timeout_sec") && !table.contains_key("startup_timeout_ms") {
        missing.push_str(&format!("startup_timeout_sec = {CODEX_TIMEOUT_SEC}\n"));
    }
    if missing.is_empty() {
        return None;
    }
    let start = table.span()?.start;
    let end = raw[start..].find('\n').map_or(raw.len(), |n| start + n + 1);
    let (before, after) = raw.split_at(end);
    let nl = if before.ends_with('\n') { "" } else { "\n" };
    let updated = format!("{before}{nl}{missing}{after}");
    // Refuse to publish on a parse or placement error.
    let check = toml_edit::Document::parse(&updated).ok()?;
    let entry = check
        .as_item()
        .get("mcp_servers")?
        .get("pleb")?
        .as_table()?;
    (entry.contains_key("startup_readiness")
        && (entry.contains_key("startup_timeout_sec") || entry.contains_key("startup_timeout_ms")))
    .then_some(updated)
}

/// Writes missing startup keys to Codex's `config.toml` (canonicalizing symlinks first).
fn ensure_codex_startup_settings(path: &Path) -> Result<bool> {
    let path = match std::fs::canonicalize(path) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", path.display())),
    };
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let Some(updated) = add_codex_startup_settings(&raw) else {
        return Ok(false);
    };
    write_settings_atomic(&path, updated.as_bytes(), file_mode(&path))?;
    Ok(true)
}

fn parse_codex_pleb_config(raw: &str) -> CodexPlebConfig {
    use toml_edit::Item;
    let mut cfg = CodexPlebConfig {
        enabled: true,
        ..Default::default()
    };
    let Ok(doc) = toml_edit::Document::parse(raw) else {
        cfg.malformed = true;
        return cfg;
    };
    let Some(servers) = doc.as_item().get("mcp_servers") else {
        return cfg;
    };
    if servers.as_table_like().is_none() {
        cfg.malformed = true;
        return cfg;
    }
    let Some(entry) = servers.get("pleb") else {
        return cfg;
    };
    cfg.present = true;
    let string = |key: &str| entry.get(key).and_then(Item::as_str).map(str::to_owned);
    cfg.command = string("command");
    let enabled = entry.get("enabled").map_or(Some(true), Item::as_bool);
    let args: Option<Vec<_>> = entry
        .get("args")
        .and_then(Item::as_array)
        .and_then(|items| {
            items
                .iter()
                .map(|arg| arg.as_str().map(str::to_owned))
                .collect()
        });
    cfg.enabled = enabled.unwrap_or(false);
    cfg.args = args.unwrap_or_default();
    cfg.malformed = enabled.is_none()
        || cfg.command.as_ref().is_none_or(|s| s.trim().is_empty())
        || !cfg.args.iter().any(|s| s == "mcp");
    if cfg.args.iter().any(|a| a == "--profile=core")
        || cfg.args.windows(2).any(|w| w == ["--profile", "core"])
    {
        cfg.profile = McpProfile::Core;
    }
    cfg.startup_readiness = string("startup_readiness");
    cfg.startup_timeout_set = entry
        .get("startup_timeout_sec")
        .or_else(|| entry.get("startup_timeout_ms"))
        .is_some();
    cfg.default_tools_approval_mode = string("default_tools_approval_mode");
    if let Some(tools) = entry.get("tools").and_then(Item::as_table_like) {
        for (tool, settings) in tools.iter() {
            if let Some(mode) = settings.get("approval_mode").and_then(Item::as_str) {
                cfg.tool_approval_modes
                    .insert(tool.to_owned(), mode.to_owned());
            }
        }
    }
    cfg
}

fn read_json_file(path: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}
fn read_json_mcp_entry(path: &Path, top_key: &str) -> Option<Value> {
    read_json_file(path)?.get(top_key)?.get("pleb").cloned()
}
fn read_json_object_at(path: &Path, key: &str) -> Option<Map<String, Value>> {
    read_json_file(path)?.get(key)?.as_object().cloned()
}
fn inspect_claude_mcp_entry() -> Option<(PathBuf, Value)> {
    let path = env_path_or_home("PLEB_CLAUDE_CONFIG", ".claude.json").ok()?;
    let parsed = read_json_file(&path)?;
    if let Some(entry) = parsed.get("mcpServers").and_then(|s| s.get("pleb")) {
        return Some((path, entry.clone()));
    }
    let cwd = std::env::current_dir().ok()?;
    let entry = parsed
        .get("projects")?
        .get(cwd.to_string_lossy().as_ref())?
        .get("mcpServers")?
        .get("pleb")?;
    Some((path, entry.clone()))
}
fn for_each_hook_command(
    hooks_obj: &Map<String, Value>,
    events: &[&str],
    mut f: impl FnMut(&str, &str),
) {
    for &event in events {
        let Some(entries) = hooks_obj.get(event).and_then(Value::as_array) else {
            continue;
        };
        for cmd in entries
            .iter()
            .filter_map(|e| e.get("hooks")?.as_array())
            .flatten()
            .filter_map(|h| h.get("command")?.as_str())
        {
            f(event, cmd);
        }
    }
}
fn extract_shell_executable(cmd: &str) -> Option<String> {
    let trimmed = cmd.trim();
    if let Some(mut rest) = trimmed.strip_prefix('\'') {
        let mut out = String::new();
        while let Some(i) = rest.find('\'') {
            out.push_str(&rest[..i]);
            let Some(next) = rest[i + 1..].strip_prefix("\\''") else {
                return (!out.is_empty()).then_some(out);
            };
            out.push('\'');
            rest = next;
        }
        out.push_str(rest);
        return (!out.is_empty()).then_some(out);
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let (mut out, mut chars) = (String::new(), rest.chars());
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => out.extend(chars.next()),
                '"' => break,
                o => out.push(o),
            }
        }
        return (!out.is_empty()).then_some(out);
    }
    let tok: String = trimmed.chars().take_while(|c| !c.is_whitespace()).collect();
    (!tok.is_empty()).then_some(tok)
}
fn check_registered_binary(configured: &str, current: &Path) -> Option<(String, Option<String>)> {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cfg_path = if trimmed.contains('/') {
        let p = PathBuf::from(trimmed);
        if !p.exists() {
            return Some((trimmed.to_string(), None));
        }
        p
    } else {
        find_in_path(trimmed)?
    };
    let (Ok(a), Ok(b)) = (
        std::fs::canonicalize(&cfg_path),
        std::fs::canonicalize(current),
    ) else {
        return None;
    };
    (a != b).then(|| {
        (
            cfg_path.display().to_string(),
            Some(current.display().to_string()),
        )
    })
}

/// Inspects configured harness registrations (read-only) for `pleb doctor`.
pub fn inspect_harness_registrations() -> Vec<HarnessSetupResult> {
    let mk = |t, b, s, d| harness_entry(t, s, b, format!("pleb setup --target {t}"), d);
    let mut out = Vec::new();

    let claude_bin = resolve_harness_binary("PLEB_CLAUDE_BIN", "claude");
    let (cs, cd) = env_path_or_home("PLEB_CLAUDE_CONFIG", ".claude.json")
        .ok()
        .and_then(|path| {
            let detected = claude_bin.is_some() || path.exists();
            let mut result =
                inspect_json_registration(&path, "mcpServers", "", false, detected, true);
            if result
                .as_ref()
                .is_none_or(|(status, _)| *status == "not_configured")
            {
                if let Some(project) =
                    json_reg_status(Path::new(".mcp.json"), "mcpServers", "", false, false)
                {
                    result = Some(project);
                }
            }
            result
        })
        .map_or(("not_found", None), |(status, path)| (status, Some(path)));
    out.push(mk("claude", claude_bin, cs, cd));

    let codex_bin = resolve_harness_binary("PLEB_CODEX_BIN", "codex");
    let codex_path = resolve_codex_config_path().ok();
    let codex_cfg = codex_path
        .as_deref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|r| parse_codex_pleb_config(&r));
    let (xs, xd) = match (&codex_cfg, &codex_path, &codex_bin) {
        (Some(c), Some(p), _) if c.malformed => ("malformed", Some(p.display().to_string())),
        (Some(c), Some(p), _) if c.present && !c.enabled => {
            ("disabled", Some(format!("{} (enabled=false)", p.display())))
        }
        (Some(c), Some(p), _) if c.present => (
            "configured",
            Some(format!(
                "{} (profile={})",
                p.display(),
                if c.profile == McpProfile::Core {
                    "core"
                } else {
                    "full"
                }
            )),
        ),
        (_, Some(p), Some(_)) => ("not_configured", Some(p.display().to_string())),
        (_, Some(p), None) if p.exists() => ("not_configured", Some(p.display().to_string())),
        _ => ("not_found", None),
    };
    out.push(mk("codex", codex_bin, xs, xd));

    let agy_bin = resolve_harness_binary("PLEB_AGY_BIN", "agy");
    if let Ok(p) = resolve_json_mcp_path(&JSON_AGY) {
        if let Some((s, d)) = json_reg_status(
            &p,
            "mcpServers",
            "disabled",
            true,
            detect_antigravity_markers(),
        ) {
            out.push(mk("antigravity", agy_bin, s, Some(d)));
        }
    }
    for def in JSON_MCP_HOSTS {
        let Ok(p) = resolve_json_mcp_path(def) else {
            continue;
        };
        let cli = def.3.and_then(find_in_path);
        let present = p.exists() || p.parent().is_some_and(Path::exists) || cli.is_some();
        if let Some((s, d)) = json_reg_status(
            &p,
            def.4,
            if def.5 { "enabled" } else { "" },
            false,
            present,
        ) {
            out.push(mk(def.1, cli, s, Some(d)));
        }
    }
    out
}

fn json_reg_status(
    path: &Path,
    top_key: &str,
    flag_key: &str,
    disabled_when: bool,
    present: bool,
) -> Option<(&'static str, String)> {
    inspect_json_registration(path, top_key, flag_key, disabled_when, present, false)
}

fn inspect_json_registration(
    path: &Path,
    top_key: &str,
    flag_key: &str,
    disabled_when: bool,
    present: bool,
    claude: bool,
) -> Option<(&'static str, String)> {
    let status = |s| Some((s, path.display().to_string()));
    let absent = || {
        if present {
            status("not_configured")
        } else {
            None
        }
    };
    let content = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return absent(),
        Err(_) => return status("unreadable"),
    };
    let Ok(root) = serde_json::from_slice::<Value>(&content) else {
        return status("malformed");
    };
    if !root.is_object() || root.get(top_key).is_some_and(|v| !v.is_object()) {
        return status("malformed");
    }
    let entry = root
        .get(top_key)
        .and_then(|servers| servers.get("pleb"))
        .or_else(|| {
            if !claude {
                return None;
            }
            let cwd = std::env::current_dir().ok()?;
            root.get("projects")?
                .get(cwd.to_string_lossy().as_ref())?
                .get(top_key)?
                .get("pleb")
        });
    let Some(entry) = entry else {
        return absent();
    };
    if entry.is_null() {
        return status("null");
    }
    let flag = (!flag_key.is_empty())
        .then(|| entry.get(flag_key))
        .flatten();
    if !valid_json_registration(entry, top_key == "mcp") || flag.is_some_and(|v| !v.is_boolean()) {
        return status("malformed");
    }
    if flag.and_then(Value::as_bool) == Some(disabled_when) {
        return Some((
            "disabled",
            format!("{} ({flag_key}={disabled_when})", path.display()),
        ));
    }
    status("configured")
}

fn valid_json_registration(entry: &Value, opencode: bool) -> bool {
    let (command, args) = if opencode {
        let Some((command, args)) = entry
            .get("command")
            .and_then(Value::as_array)
            .and_then(|a| a.split_first())
        else {
            return false;
        };
        (command.as_str(), args)
    } else {
        let Some(args) = entry.get("args").and_then(Value::as_array) else {
            return false;
        };
        (
            entry.get("command").and_then(Value::as_str),
            args.as_slice(),
        )
    };
    command.is_some_and(|v| !v.trim().is_empty())
        && args.iter().all(Value::is_string)
        && args.iter().any(|v| v == "mcp")
}

/// Inspects Antigravity `hooks.json` installation state (read-only) for `pleb doctor`.
pub fn inspect_antigravity_hooks() -> Option<HookSetupResult> {
    let path = env_path_or_home("PLEB_ANTIGRAVITY_HOOKS", ".gemini/config/hooks.json").ok()?;
    let hook_obj = read_json_object_at(&path, ANTIGRAVITY_HOOK_KEY)?;
    let enabled = hook_obj
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut found = None;
    for_each_hook_command(&hook_obj, &["PreToolUse", "PostToolUse"], |ev, cmd| {
        if cmd.contains("hook antigravity-websearch") && cmd.contains("pleb") {
            found = Some(hook_mode_for_event(ev));
        }
    });
    let (status, mode, detail) = match (found, enabled) {
        (Some(m), true) => ("configured", m, Some("search_web hook active".to_string())),
        (Some(m), false) => (
            "disabled",
            m,
            Some("pleb-websearch hook has enabled=false".to_string()),
        ),
        (None, _) => ("not_configured", "none", None),
    };
    Some(hook_result("antigravity", mode, status, &path, detail))
}

/// Inspects Claude Code settings.json hook installation state (read-only) for `pleb doctor`.
pub fn inspect_claude_hooks(scope: ClaudeScope) -> Option<HookSetupResult> {
    let path = resolve_claude_settings_path(scope).ok()?;
    let hooks_obj = read_json_object_at(&path, "hooks")?;
    let (mut fetch, mut search) = (None, None);
    for_each_hook_command(&hooks_obj, &HOOK_EVENTS, |ev, cmd| {
        if !cmd.contains("pleb") {
            return;
        }
        let m = hook_mode_for_event(ev);
        if cmd.contains("hook claude-webfetch") {
            fetch = Some(m);
        }
        if cmd.contains("hook claude-websearch") {
            search = Some(m);
        }
    });
    let (status, mode, detail) = match (fetch, search) {
        (Some(a), Some(b)) if a == b => (
            "configured",
            a,
            Some("WebFetch + WebSearch hooks active".to_string()),
        ),
        (Some(m), None) => (
            "partial",
            m,
            Some(
                "WebFetch hook active; WebSearch hook missing (run `pleb setup --target claude`)"
                    .to_string(),
            ),
        ),
        (None, Some(m)) => (
            "partial",
            m,
            Some(
                "WebSearch hook active; WebFetch hook missing (run `pleb setup --target claude`)"
                    .to_string(),
            ),
        ),
        (Some(a), Some(b)) => (
            "partial",
            a,
            Some(format!("mixed modes (WebFetch={a}, WebSearch={b})")),
        ),
        (None, None) => ("not_configured", "none", None),
    };
    Some(hook_result("claude", mode, status, &path, detail))
}

/// Inspects detected harness configs read-only for stale binary paths, disabled MCP entries,
/// and Codex approval-policy traps without modifying any config file.
pub fn inspect_harness_diagnostics(
    current_binary: &Path,
    has_exposed_evidence: bool,
) -> Vec<HarnessDiagnostic> {
    let mut out = Vec::new();
    let push = |out: &mut Vec<HarnessDiagnostic>, target, code, summary, remediation| {
        out.push(HarnessDiagnostic {
            target,
            code,
            severity: "warn",
            summary,
            remediation,
        });
    };
    let check_bin = |out: &mut Vec<HarnessDiagnostic>, target, label: &str, code, cmd: &str| {
        if let Some((cfg, cur)) = check_registered_binary(cmd, current_binary) {
            let summary = match cur {
                None => format!("{label} points to missing binary `{cfg}`"),
                Some(c) => format!("{label} points to `{cfg}` instead of `{c}`"),
            };
            push(
                out,
                target,
                code,
                summary,
                format!("Run `pleb setup --target {target}` to refresh the registered path."),
            );
        }
    };
    let check_hooks = |out: &mut Vec<HarnessDiagnostic>,
                       target,
                       hooks: &Map<String, Value>,
                       events: &[&str],
                       hit: fn(&str) -> bool| {
        let mut reported = false;
        for_each_hook_command(hooks, events, |_, cmd| {
            if !reported && hit(cmd) {
                if let Some(exe) = extract_shell_executable(cmd) {
                    let before = out.len();
                    check_bin(out, target, "hook command", "stale_hook_binary", &exe);
                    reported = out.len() > before;
                }
            }
        });
    };

    if let Ok(path) = resolve_codex_config_path() {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            let cfg = parse_codex_pleb_config(&raw);
            let p = path.display();
            if cfg.present && !cfg.malformed {
                if !cfg.enabled {
                    push(&mut out, "codex", "mcp_disabled", format!("[mcp_servers.pleb] has enabled = false in {p}"), format!("Set `enabled = true` under [mcp_servers.pleb] in {p} or re-run `pleb setup --target codex`."));
                }
                if let Some(ref cmd) = cfg.command {
                    check_bin(&mut out, "codex", "MCP server", "stale_binary", cmd);
                }
                if cfg.enabled && cfg.startup_readiness.as_deref() != Some(CODEX_READINESS) {
                    push(&mut out, "codex", "codex_startup_readiness_not_catalog", format!("[mcp_servers.pleb] in {p} does not set startup_readiness = \"{CODEX_READINESS}\"; Codex may start turns before pleb tools finish registering"), format!("Set `startup_readiness = \"{CODEX_READINESS}\"` and `startup_timeout_sec = {CODEX_TIMEOUT_SEC}` under [mcp_servers.pleb] in {p} or re-run `pleb setup --target codex`."));
                }
                let dm = cfg.default_tools_approval_mode.as_deref();
                let ev = cfg
                    .tool_approval_modes
                    .get("pleb_evidence")
                    .map(String::as_str);
                let fe = cfg
                    .tool_approval_modes
                    .get("pleb_fetch")
                    .map(String::as_str);
                let auto = matches!(dm, Some("approve" | "auto"));
                if dm == Some("prompt") && !matches!(fe, Some("approve" | "auto")) {
                    push(&mut out, "codex", "codex_prompt_blocks_read_tools", format!("default_tools_approval_mode = \"prompt\" in {p} blocks read-only pleb_* tools in non-interactive `codex exec` runs"), "Remove `default_tools_approval_mode = \"prompt\"` (or set `\"writes\"`); read-only pleb_* tools including pleb_fetch advertise readOnlyHint=true.".to_string());
                }
                if cfg.profile == McpProfile::Full && auto && ev != Some("prompt") {
                    push(&mut out, "codex", "codex_blanket_approval_includes_evidence", format!("default_tools_approval_mode = {:?} in {p} blanket-approves destructive pleb_evidence calls too", dm.unwrap_or_default()), "Prefer `default_tools_approval_mode = \"writes\"` (all read-only pleb_* tools run without prompts) or add `[mcp_servers.pleb.tools.pleb_evidence]` `approval_mode = \"prompt\"`.".to_string());
                }
                if cfg.profile == McpProfile::Full
                    && has_exposed_evidence
                    && !auto
                    && !matches!(ev, Some("approve" | "auto"))
                {
                    push(&mut out, "codex", "codex_evidence_requires_approval", "MCP-exposed evidence collections exist, but pleb_evidence (destructiveHint=true) has no per-tool approval rule for non-interactive `codex exec`".to_string(), format!("If Codex runs `pleb_evidence` non-interactively, add `[mcp_servers.pleb.tools.pleb_evidence]` with `approval_mode = \"approve\"` to {p}; otherwise run `pleb setup --target codex --profile core` for a 3-tool read-only surface."));
                }
            }
        }
    }
    if let Some(cmd) =
        inspect_claude_mcp_entry().and_then(|(_, e)| e.get("command")?.as_str().map(str::to_owned))
    {
        check_bin(&mut out, "claude", "MCP server", "stale_binary", &cmd);
    }
    if let Some(hooks) = resolve_claude_settings_path(ClaudeScope::User)
        .ok()
        .and_then(|p| read_json_object_at(&p, "hooks"))
    {
        check_hooks(
            &mut out,
            "claude",
            &hooks,
            &HOOK_EVENTS,
            is_pleb_hook_command,
        );
    }
    if let Ok(p) = resolve_json_mcp_path(&JSON_AGY) {
        if let Some(e) = read_json_mcp_entry(&p, "mcpServers") {
            if e.get("disabled").and_then(Value::as_bool) == Some(true) {
                push(
                    &mut out,
                    "antigravity",
                    "mcp_disabled",
                    format!("mcpServers.pleb has disabled = true in {}", p.display()),
                    "Run `agy mcp enable pleb` or `pleb setup --target antigravity`.".to_string(),
                );
            }
            if let Some(cmd) = e.get("command").and_then(Value::as_str) {
                check_bin(&mut out, "antigravity", "MCP server", "stale_binary", cmd);
            }
        }
    }
    if let Some(hooks) = env_path_or_home("PLEB_ANTIGRAVITY_HOOKS", ".gemini/config/hooks.json")
        .ok()
        .and_then(|p| read_json_object_at(&p, ANTIGRAVITY_HOOK_KEY))
    {
        check_hooks(
            &mut out,
            "antigravity",
            &hooks,
            &["PreToolUse", "PostToolUse"],
            |c| c.contains("hook antigravity-websearch"),
        );
    }
    for def in JSON_MCP_HOSTS {
        let Some(e) = resolve_json_mcp_path(def)
            .ok()
            .and_then(|p| read_json_mcp_entry(&p, def.4))
        else {
            continue;
        };
        let cmd = if def.5 {
            e.get("command")
                .and_then(Value::as_array)
                .and_then(|a| a.first()?.as_str())
        } else {
            e.get("command").and_then(Value::as_str)
        };
        if let Some(cmd) = cmd {
            check_bin(&mut out, def.1, "MCP server", "stale_binary", cmd);
        }
    }
    out
}

fn status_from_diff(root: &Value, original: &Value) -> &'static str {
    if root == original {
        "up_to_date"
    } else {
        "configured"
    }
}
fn root_obj_mut<'a>(root: &'a mut Value, path: &Path) -> Result<&'a mut Map<String, Value>> {
    root.as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("expected top-level JSON object in {}", path.display()))
}
fn ensure_obj<'a>(
    parent: &'a mut Map<String, Value>,
    key: &str,
    path: &Path,
) -> Result<&'a mut Map<String, Value>> {
    parent
        .entry(key)
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "expected \"{key}\" to be a JSON object in {}",
                path.display()
            )
        })
}
fn ensure_arr<'a>(
    parent: &'a mut Map<String, Value>,
    key: &str,
    path: &Path,
) -> Result<&'a mut Vec<Value>> {
    parent
        .entry(key)
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "expected \"{key}\" to be a JSON array in {}",
                path.display()
            )
        })
}
fn file_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .ok()
        .map(|m| m.permissions().mode() & 0o777)
}

fn update_settings_json(
    path: &Path,
    remove: bool,
    mutate: impl FnOnce(&mut Value, &Value) -> Result<&'static str>,
) -> Result<&'static str> {
    let (mut root, existed, mode) = match std::fs::read_to_string(path) {
        Ok(raw) if raw.trim().is_empty() => (Value::Object(Map::new()), true, file_mode(path)),
        Ok(raw) => {
            let v: Value = serde_json::from_str(&raw)
                .with_context(|| format!("invalid JSON in {}", path.display()))?;
            if !v.is_object() {
                bail!("expected top-level JSON object in {}", path.display());
            }
            (v, true, file_mode(path))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && remove => return Ok("not_present"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            (Value::Object(Map::new()), false, None)
        }
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", path.display())),
    };
    let original = root.clone();
    let status = mutate(&mut root, &original)?;
    if root != original || (!existed && !remove) {
        let mut encoded = serde_json::to_string_pretty(&root)?;
        encoded.push('\n');
        write_settings_atomic(path, encoded.as_bytes(), mode)?;
    }
    Ok(status)
}

fn write_settings_atomic(path: &Path, bytes: &[u8], preserve_mode: Option<u32>) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let parent = path.parent().ok_or_else(|| {
        anyhow::anyhow!("settings path {} missing parent directory", path.display())
    })?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create {}", parent.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("settings.json");
    let tmp = parent.join(format!(
        ".{name}.tmp.{}.{}",
        std::process::id(),
        SETTINGS_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(preserve_mode.unwrap_or(0o600))
        .open(&tmp)
        .with_context(|| format!("failed to create temporary settings {}", tmp.display()))?;
    let write_res = (|| {
        file.write_all(bytes)?;
        if let Some(m) = preserve_mode {
            file.set_permissions(std::fs::Permissions::from_mode(m))?;
        }
        file.sync_all()
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err)
            .with_context(|| format!("failed to write temporary settings {}", tmp.display()));
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("failed to replace {}", path.display()));
    }
    Ok(())
}

/// Return true only for the exact command in the scope about to be changed.
/// A shadowing entry in another scope cannot authorize a replacement.
fn cli_registration_matches(target: &str, scope: ClaudeScope, bin: &str, args: &[&str]) -> bool {
    let entry = match target {
        "claude" if scope == ClaudeScope::Project => {
            read_json_mcp_entry(Path::new(".mcp.json"), "mcpServers")
        }
        "claude" => env_path_or_home("PLEB_CLAUDE_CONFIG", ".claude.json")
            .ok()
            .and_then(|path| read_json_file(&path))
            .and_then(|root| {
                let config = match scope {
                    ClaudeScope::Local => root
                        .get("projects")?
                        .get(std::env::current_dir().ok()?.to_string_lossy().as_ref())?,
                    _ => &root,
                };
                config.get("mcpServers")?.get("pleb").cloned()
            }),
        "antigravity" => resolve_json_mcp_path(&JSON_AGY)
            .ok()
            .and_then(|path| read_json_mcp_entry(&path, "mcpServers")),
        "codex" => {
            return resolve_codex_config_path()
                .ok()
                .and_then(|path| std::fs::read_to_string(path).ok())
                .is_some_and(|raw| {
                    let cfg = parse_codex_pleb_config(&raw);
                    !cfg.malformed
                        && cfg.enabled
                        && cfg.command.as_deref() == Some(bin)
                        && cfg.args == args
                })
        }
        _ => None,
    };
    entry.is_some_and(|entry| {
        entry["command"] == bin
            && entry["args"] == json!(args)
            && entry.get("disabled").is_none_or(|v| v == false)
    })
}

fn setup_cli_mcp(
    def: CliMcpDef,
    pleb_bin: &str,
    mcp_args: &[&str],
    options: &SetupOptions,
    fail_if_missing: bool,
) -> Result<HarnessSetupResult> {
    let (target, display, env_var, cli_name, hint, scoped) = def;
    let scope = options.claude_scope.as_str();
    let (mut rm, mut add) = (vec!["mcp", "remove"], vec!["mcp", "add"]);
    if scoped {
        rm.extend(["-s", scope]);
        add.extend(["-s", scope, "-t", "stdio"]);
    }
    rm.push("pleb");
    add.extend(["pleb", "--", pleb_bin]);
    add.extend(mcp_args.iter().copied());
    let active = if options.remove { &rm } else { &add };
    let manual = std::iter::once(cli_name.to_string())
        .chain(active.iter().map(|a| {
            if a.contains(char::is_whitespace) {
                format!("{a:?}")
            } else {
                (*a).to_string()
            }
        }))
        .collect::<Vec<_>>()
        .join(" ");
    let bin = resolve_harness_binary(env_var, cli_name);
    if options.dry_run {
        return Ok(harness_entry(target, "planned", bin, manual, None));
    }
    let Some(cli_bin) = bin else {
        if fail_if_missing {
            bail!("{cli_name} CLI not found on PATH; install {hint} or run manually: {manual}");
        }
        return Ok(harness_entry(
            target,
            "not_found",
            None,
            manual,
            Some(format!("{cli_name} CLI not found on PATH")),
        ));
    };
    if !options.remove && cli_registration_matches(target, options.claude_scope, pleb_bin, mcp_args)
    {
        return Ok(harness_entry(
            target,
            "up_to_date",
            Some(cli_bin),
            manual,
            scoped.then(|| format!("scope={scope}")),
        ));
    }
    // CLI exit failures are not proof of absence or permission to delete a
    // different registration. Only a successful operation is reported as such.
    let (ok, detail) = run_harness_cmd(&cli_bin, active)?;
    if !ok {
        let verb = if options.remove { "remove" } else { "register" };
        let why = if detail.is_empty() {
            "non-zero exit"
        } else {
            &detail
        };
        bail!(
            "failed to {verb} pleb MCP server with {display} ({}): {why}",
            cli_bin.display()
        );
    }
    Ok(harness_entry(
        target,
        if options.remove {
            "removed"
        } else {
            "configured"
        },
        Some(cli_bin),
        manual,
        scoped.then(|| format!("scope={scope}")),
    ))
}

fn run_harness_cmd(bin: &Path, args: &[&str]) -> Result<(bool, String)> {
    let mut cmd = Command::new(bin);
    crate::auth::scrub_sensitive_env(&mut cmd);
    let out = cmd
        .args(args)
        .output()
        .with_context(|| format!("failed to execute {}", bin.display()))?;
    let msg = [out.stdout, out.stderr]
        .into_iter()
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    Ok((out.status.success(), msg))
}

/// Resolves the `pleb` executable path to register in harness configs, preserving symlinks
/// (such as Homebrew `/opt/homebrew/bin/pleb`) so upgrades do not leave stale Cellar paths.
pub fn resolve_pleb_binary(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit.filter(|p| !p.as_os_str().is_empty()) {
        return Ok(p.to_path_buf());
    }
    if let Some(p) = env_non_empty("PLEB_SETUP_BINARY") {
        return Ok(PathBuf::from(p));
    }
    crate::daemon::resolve_invocation_binary_path()
}
fn resolve_harness_binary(env_var: &str, name: &str) -> Option<PathBuf> {
    if let Some(p) = env_non_empty(env_var) {
        let path = PathBuf::from(p);
        return is_executable_file(&path).then_some(path);
    }
    find_in_path(name)
}
fn find_in_path(name: &str) -> Option<PathBuf> {
    for dir in std::env::split_paths(&std::env::var_os("PATH")?) {
        let c = dir.join(name);
        if is_executable_file(&c) {
            return Some(c);
        }
        #[cfg(windows)]
        if is_executable_file(&dir.join(format!("{name}.exe"))) {
            return Some(dir.join(format!("{name}.exe")));
        }
    }
    None
}
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_tool_allow_lists_never_include_evidence_or_wildcards() {
        for profile in [McpProfile::Core, McpProfile::Full] {
            let tools = read_only_tools_for_profile(profile);
            assert!(tools.contains(&"pleb_fetch"));
            assert!(tools.contains(&"pleb_search"));
            assert!(tools.contains(&"pleb_status"));
            assert!(!tools.contains(&"pleb_evidence"));
            for tool in tools {
                let claude = claude_allow_rule(tool);
                let agy = antigravity_allow_rule(tool);
                assert!(!claude.contains('*') && !claude.contains("evidence"));
                assert!(!agy.contains('*') && !agy.contains("evidence"));
            }
        }
    }

    #[test]
    fn codex_toml_parser_extracts_pleb_section_multiline_args_and_tool_approvals() {
        let toml = r#"
# Top-level comment
model = "gpt-5"

[mcp_servers.other]
command = "/usr/bin/other"
default_tools_approval_mode = "prompt"

[mcp_servers.pleb]
command = "/opt/homebrew/bin/pleb" # inline comment
args = [
  "mcp",
  "--profile", # comment inside array
  "core",
]
enabled = true
default_tools_approval_mode = "writes"

[mcp_servers.pleb.tools.pleb_evidence]
approval_mode = "approve"

[mcp_servers.pleb.tools."pleb_fetch"]
approval_mode = 'auto'

[[projects]]
name = "unrelated"
"#;
        let parsed = parse_codex_pleb_config(toml);
        assert!(parsed.present);
        assert!(parsed.enabled);
        assert_eq!(parsed.command.as_deref(), Some("/opt/homebrew/bin/pleb"));
        assert_eq!(parsed.args, vec!["mcp", "--profile", "core"]);
        assert_eq!(parsed.profile, McpProfile::Core);
        assert_eq!(
            parsed.default_tools_approval_mode.as_deref(),
            Some("writes")
        );
        assert_eq!(
            parsed
                .tool_approval_modes
                .get("pleb_evidence")
                .map(String::as_str),
            Some("approve")
        );
        assert_eq!(
            parsed
                .tool_approval_modes
                .get("pleb_fetch")
                .map(String::as_str),
            Some("auto")
        );
    }

    #[test]
    fn codex_toml_parser_handles_dotted_keys_and_disabled_server() {
        let toml = r#"
[mcp_servers]
pleb.command = '/usr/local/bin/pleb'
pleb.args = ["mcp"]
pleb.enabled = false
pleb.tools.pleb_evidence.approval_mode = "prompt"
"#;
        let parsed = parse_codex_pleb_config(toml);
        assert!(parsed.present);
        assert!(!parsed.enabled);
        assert_eq!(parsed.command.as_deref(), Some("/usr/local/bin/pleb"));
        assert_eq!(parsed.profile, McpProfile::Full);
        assert_eq!(
            parsed
                .tool_approval_modes
                .get("pleb_evidence")
                .map(String::as_str),
            Some("prompt")
        );
    }

    #[test]
    fn only_real_codex_headers_can_receive_settings() {
        let decoy = "description = \"\"\"\n[mcp_servers.pleb]\n\"\"\"\n";
        assert!(!parse_codex_pleb_config(decoy).present);
        assert_eq!(add_codex_startup_settings(decoy), None);
        let real = format!("{decoy}[mcp_servers.pleb]\ncommand = \"pleb\"\nargs=[\"mcp\"]\n");
        let changed = add_codex_startup_settings(&real).unwrap();
        assert!(changed.starts_with(decoy));
        assert!(!parse_codex_pleb_config(&changed).malformed);
        let broken = "[mcp_servers.pleb]\nargs = [\n";
        assert!(parse_codex_pleb_config(broken).malformed);
        assert_eq!(add_codex_startup_settings(broken), None);
    }

    #[test]
    fn codex_startup_settings_are_added_once_and_keep_every_other_byte() {
        let base = "# mine\r\n[mcp_servers.other]\ncommand = \"other\"\n\n[mcp_servers.pleb] # local\ncommand = \"/usr/local/bin/pleb\"\nargs = [\"mcp\"]\n\n# evidence stays manual\n[mcp_servers.pleb.tools.pleb_evidence]\napproval_mode = \"prompt\"";
        let updated = add_codex_startup_settings(base).expect("both keys are missing");
        assert_eq!(
            updated.replace(
                "startup_readiness = \"catalog\"\nstartup_timeout_sec = 45\n",
                ""
            ),
            base
        );
        let parsed = parse_codex_pleb_config(&updated);
        assert_eq!(parsed.startup_readiness.as_deref(), Some("catalog"));
        assert!(parsed.startup_timeout_set);
        assert_eq!(parsed.command.as_deref(), Some("/usr/local/bin/pleb"));
        assert_eq!(parsed.tool_approval_modes["pleb_evidence"], "prompt");
        assert_eq!(add_codex_startup_settings(&updated), None);

        // A second copy of a key makes Codex reject the whole file, so any existing value counts.
        for timeout in [
            "startup_timeout_sec = 90.5",
            "startup_timeout_sec = 1_000",
            "startup_timeout_ms = 90000",
        ] {
            let custom =
                format!("[mcp_servers.pleb]\nstartup_readiness = 'connection'\n{timeout}\n");
            assert_eq!(add_codex_startup_settings(&custom), None, "{timeout}");
        }

        // A header that ends the file still gets its own line.
        assert_eq!(
            add_codex_startup_settings("[mcp_servers.pleb]").as_deref(),
            Some("[mcp_servers.pleb]\nstartup_readiness = \"catalog\"\nstartup_timeout_sec = 45\n")
        );
        assert_eq!(add_codex_startup_settings("# no pleb here\n"), None);
    }

    #[test]
    fn codex_startup_settings_follow_a_symlinked_config() {
        use std::os::unix::fs::PermissionsExt;
        let state = crate::test_state::TempStateDir::new();
        let dir = state.path();
        let (real, link) = (dir.join("dotfiles.toml"), dir.join("config.toml"));
        std::fs::write(&real, "[mcp_servers.pleb]\ncommand = \"pleb\"\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert!(ensure_codex_startup_settings(&link).unwrap());
        assert!(!ensure_codex_startup_settings(&link).unwrap());
        assert!(link.is_symlink());
        assert!(std::fs::read_to_string(&real).unwrap().contains("catalog"));
        assert_eq!(
            std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert!(!ensure_codex_startup_settings(&dir.join("absent.toml")).unwrap());
    }

    #[test]
    fn extract_shell_executable_handles_bare_and_quoted_paths() {
        assert_eq!(
            extract_shell_executable("/opt/homebrew/bin/pleb hook claude-webfetch --mode redirect"),
            Some("/opt/homebrew/bin/pleb".to_string())
        );
        assert_eq!(
            extract_shell_executable(
                "'/Users/a b/c'\\''d/pleb' hook claude-webfetch --mode redirect"
            ),
            Some("/Users/a b/c'd/pleb".to_string())
        );
        assert_eq!(
            extract_shell_executable("\"/tmp/日本語/pleb\" hook antigravity-websearch"),
            Some("/tmp/日本語/pleb".to_string())
        );
    }

    #[test]
    fn antigravity_websearch_hook_emits_strict_camel_case_protojson() {
        let mut stdout = Vec::new();
        let input = br#"{"toolCall":{"id":"t1","name":"search_web","args":{"query":"rust async","domain":"docs.rs"}},"hookEventName":"PreToolUse"}"#;
        let code = run_antigravity_websearch_hook(HookMode::Redirect, &mut &input[..], &mut stdout)
            .unwrap();
        assert_eq!(code, 0);
        let out: Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(out["decision"], "deny");
        let reason = out["reason"].as_str().unwrap();
        assert!(reason.contains("pleb_search"), "{reason}");
        assert!(reason.contains("rust async"), "{reason}");
        assert!(reason.contains("docs.rs"), "{reason}");
        assert_eq!(out.as_object().unwrap().len(), 2);

        // Fallback mode: success leaves output untouched ({}); failure overwrites with retry hint.
        let mut ok_out = Vec::new();
        let ok_in = br#"{"toolCall":{"name":"search_web","args":{"query":"rust"}},"hookEventName":"PostToolUse"}"#;
        assert_eq!(
            run_antigravity_websearch_hook(HookMode::Fallback, &mut &ok_in[..], &mut ok_out)
                .unwrap(),
            0
        );
        assert_eq!(serde_json::from_slice::<Value>(&ok_out).unwrap(), json!({}));

        let mut fail_out = Vec::new();
        let fail_in = br#"{"toolCall":{"name":"search_web","args":{"query":"rust"}},"error":"search backend 503","hookEventName":"PostToolUse"}"#;
        assert_eq!(
            run_antigravity_websearch_hook(HookMode::Fallback, &mut &fail_in[..], &mut fail_out)
                .unwrap(),
            0
        );
        let fail_val: Value = serde_json::from_slice(&fail_out).unwrap();
        assert_eq!(fail_val.as_object().unwrap().len(), 1);
        let msg = fail_val["overwriteResult"].as_str().unwrap();
        assert!(
            msg.contains("search backend 503") && msg.contains("pleb_search"),
            "{msg}"
        );
    }
}
