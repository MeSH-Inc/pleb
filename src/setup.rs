use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::context::McpProfile;

static SETTINGS_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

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

/// Outcome of configuring or removing the Claude Code WebFetch hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookSetupResult {
    pub target: &'static str,
    pub mode: &'static str,
    pub status: &'static str,
    pub settings_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// What the hook changes for the user, and how to undo it, so an agent reading the JSON
    /// can tell them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<&'static str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo: Option<&'static str>,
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
    pub undo: Option<&'static str>,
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
    /// Set when this run registered or would register the MCP server: its tools appear only in
    /// a new harness session, while the CLI works at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_hint: Option<&'static str>,
    /// Search key standing after registration, so an installing agent knows whether to ask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_onboarding: Option<crate::search::SearchOnboarding>,
}

struct HarnessSpec<'a> {
    target: &'static str,
    display_name: &'static str,
    env_var: &'static str,
    cli_name: &'static str,
    install_hint: &'static str,
    remove_args: &'a [&'a str],
    add_args: &'a [&'a str],
    detail: Option<String>,
}

fn hook_effect_and_undo(mode: HookMode) -> (Option<&'static str>, Option<&'static str>) {
    match mode {
        HookMode::Redirect => (
            Some("Claude Code WebFetch and WebSearch calls are redirected to pleb before they run."),
            Some("pleb setup --target claude --hooks fallback (pleb only after WebFetch/WebSearch fails)"),
        ),
        HookMode::Fallback => (
            Some("When Claude Code WebFetch or WebSearch fails, Claude is told to retry with pleb."),
            Some("pleb setup --target claude --remove (also unregisters the pleb MCP server)"),
        ),
        HookMode::None => (None, None),
    }
}

const RESTART_HINT: &str = "The pleb_* MCP tools appear only in a new harness session; the pleb CLI (pleb search, pleb fetch) works now.";

fn mcp_server_args(profile: crate::context::McpProfile, public_only: bool) -> Vec<&'static str> {
    let mut args = vec!["mcp"];
    if profile == crate::context::McpProfile::Core {
        args.push("--profile");
        args.push("core");
    }
    if public_only {
        args.push("--public-only");
    }
    args
}

/// Renders a portable MCP host configuration JSON snippet for pasting into any MCP client.
pub fn render_mcp_json_snippet(
    pleb_binary: Option<&Path>,
    profile: crate::context::McpProfile,
    public_only: bool,
) -> Result<Value> {
    let pleb_bin = resolve_pleb_binary(pleb_binary)?;
    let pleb_str = pleb_bin.to_string_lossy().into_owned();
    let args = mcp_server_args(profile, public_only);
    Ok(json!({
        "mcpServers": {
            "pleb": {
                "command": pleb_str,
                "args": args,
            }
        }
    }))
}

pub fn run_setup(options: &SetupOptions) -> Result<SetupReport> {
    let pleb_bin = resolve_pleb_binary(options.pleb_binary.as_deref())?;
    let pleb_str = pleb_bin.to_string_lossy().into_owned();
    let explicit_single = options.target != SetupTarget::All;
    let scope_str = options.claude_scope.as_str();
    let mcp_args = mcp_server_args(options.profile, options.public_only);

    let mut results = Vec::new();
    if matches!(options.target, SetupTarget::All | SetupTarget::Claude) {
        let remove_args = ["mcp", "remove", "-s", scope_str, "pleb"];
        let mut add_args: Vec<&str> = vec![
            "mcp", "add", "-s", scope_str, "-t", "stdio", "pleb", "--", &pleb_str,
        ];
        add_args.extend(mcp_args.iter().copied());
        results.push(setup_harness(
            HarnessSpec {
                target: "claude",
                display_name: "Claude Code",
                env_var: "PLEB_CLAUDE_BIN",
                cli_name: "claude",
                install_hint: "Claude Code",
                remove_args: &remove_args,
                add_args: &add_args,
                detail: Some(format!("scope={scope_str}")),
            },
            options.remove,
            options.dry_run,
            explicit_single,
        )?);
    }

    if matches!(options.target, SetupTarget::All | SetupTarget::Codex) {
        let remove_args = ["mcp", "remove", "pleb"];
        let mut add_args: Vec<&str> = vec!["mcp", "add", "pleb", "--", &pleb_str];
        add_args.extend(mcp_args.iter().copied());
        let mut codex_res = setup_harness(
            HarnessSpec {
                target: "codex",
                display_name: "Codex",
                env_var: "PLEB_CODEX_BIN",
                cli_name: "codex",
                install_hint: "Codex CLI",
                remove_args: &remove_args,
                add_args: &add_args,
                detail: None,
            },
            options.remove,
            options.dry_run,
            explicit_single,
        )?;
        if codex_res.status == "configured" {
            // `codex mcp add` has no flags for these. The registration already works without
            // them, so a failure is reported and does not stop the remaining harnesses.
            let settings = format!(
                "startup_readiness={CODEX_RECOMMENDED_STARTUP_READINESS}, startup_timeout_sec={CODEX_RECOMMENDED_STARTUP_TIMEOUT_SEC}"
            );
            codex_res.detail = match resolve_codex_config_path()
                .and_then(|path| ensure_codex_startup_settings(&path))
            {
                Ok(true) => Some(settings),
                Ok(false) => None,
                Err(err) => Some(format!("could not set {settings}: {err:#}")),
            };
        }
        results.push(codex_res);
    }

    if matches!(options.target, SetupTarget::All | SetupTarget::Antigravity) {
        if let Some(res) = configure_antigravity_mcp(
            &pleb_str,
            &mcp_args,
            options.remove,
            options.dry_run,
            explicit_single,
        )? {
            results.push(res);
        }
    }

    for json_target in [
        SetupTarget::Opencode,
        SetupTarget::Gemini,
        SetupTarget::Cursor,
        SetupTarget::ClaudeDesktop,
    ] {
        if options.target == SetupTarget::All || options.target == json_target {
            if let Some(res) = configure_json_mcp_host(
                json_target,
                &pleb_str,
                &mcp_args,
                options.remove,
                options.dry_run,
                explicit_single,
            )? {
                results.push(res);
            }
        }
    }

    let claude_detected = results
        .iter()
        .any(|r| r.target == "claude" && r.status != "not_found");
    let codex_detected = results
        .iter()
        .any(|r| r.target == "codex" && r.status != "not_found");
    let antigravity_detected = results
        .iter()
        .any(|r| r.target == "antigravity" && r.status != "not_found");

    let hook = if matches!(options.target, SetupTarget::All | SetupTarget::Claude)
        && options.hooks != HookMode::None
    {
        configure_claude_hooks(
            options.claude_scope,
            options.hooks,
            &pleb_str,
            options.remove,
            options.dry_run,
            options.target == SetupTarget::Claude || claude_detected,
        )?
        .map(|mut hook| {
            if !options.remove && matches!(hook.status, "configured" | "planned" | "up_to_date") {
                let (effect, undo) = hook_effect_and_undo(options.hooks);
                hook.effect = effect;
                hook.undo = undo;
            }
            hook
        })
    } else {
        None
    };

    let antigravity_hook = if matches!(options.target, SetupTarget::All | SetupTarget::Antigravity)
        && options.hooks != HookMode::None
    {
        configure_antigravity_hooks(
            options.hooks,
            &pleb_str,
            options.remove,
            options.dry_run,
            options.target == SetupTarget::Antigravity || antigravity_detected,
        )?
        .map(|mut hook| {
            if !options.remove && matches!(hook.status, "configured" | "planned" | "up_to_date") {
                let (effect, undo) = antigravity_hook_effect_and_undo(options.hooks);
                hook.effect = effect;
                hook.undo = undo;
            }
            hook
        })
    } else {
        None
    };

    let mut permissions = Vec::new();
    if options.allow_read_tools || options.remove {
        if matches!(options.target, SetupTarget::All | SetupTarget::Claude)
            && (options.target == SetupTarget::Claude || claude_detected)
        {
            if let Some(res) = configure_claude_read_permissions(
                options.claude_scope,
                options.profile,
                options.allow_read_tools,
                options.remove,
                options.dry_run,
            )? {
                permissions.push(res);
            }
        }
        if matches!(options.target, SetupTarget::All | SetupTarget::Antigravity)
            && (options.target == SetupTarget::Antigravity || antigravity_detected)
        {
            if let Some(res) = configure_antigravity_read_permissions(
                options.profile,
                options.allow_read_tools,
                options.remove,
                options.dry_run,
            )? {
                permissions.push(res);
            }
        }
        if options.allow_read_tools
            && !options.remove
            && matches!(options.target, SetupTarget::All | SetupTarget::Codex)
            && (options.target == SetupTarget::Codex || codex_detected)
        {
            permissions.push(codex_read_permissions_advisory(options.profile));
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

const HOOK_EVENTS: [&str; 2] = ["PreToolUse", "PostToolUseFailure"];
const MAX_HOOK_STDIN_BYTES: u64 = 256 * 1024;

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

fn run_claude_hook(
    spec: &ClaudeHookSpec,
    mode: HookMode,
    stdin: &mut impl Read,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<u8> {
    let mut buf = Vec::new();
    stdin.take(MAX_HOOK_STDIN_BYTES).read_to_end(&mut buf)?;
    if mode == HookMode::None {
        return Ok(0);
    }

    let parsed = (!buf.is_empty())
        .then(|| serde_json::from_slice::<Value>(&buf).ok())
        .flatten();
    if parsed
        .as_ref()
        .and_then(|v| v.get("is_interrupt"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(0);
    }

    let sanitized_value = parsed
        .as_ref()
        .and_then(|v| v.get("tool_input"))
        .and_then(|ti| ti.get(spec.input_field))
        .and_then(Value::as_str)
        .map(|s| {
            s.chars()
                .filter(|c| !c.is_control())
                .take(spec.max_chars)
                .collect::<String>()
        })
        .filter(|s| !s.trim().is_empty());

    let fmt_val = |v: &str| {
        if spec.quote_value {
            format!("{v:?}")
        } else {
            format!("\"{v}\"")
        }
    };
    let fmt_subject = |v: &str| {
        if spec.quote_value {
            format!("{v:?}")
        } else {
            v.to_string()
        }
    };
    let fmt_cli = |v: &str| {
        if spec.quote_value {
            format!("{} {v:?}", spec.pleb_cli)
        } else {
            format!("{} \"{v}\"", spec.pleb_cli)
        }
    };

    match mode {
        HookMode::Fallback => {
            let msg = match sanitized_value.as_deref() {
                Some(val) => format!(
                    "{} failed for {}. Retry with `{}` (load via ToolSearch if needed, {}={}) or `{}` ({}).",
                    spec.tool_name,
                    fmt_subject(val),
                    spec.pleb_tool,
                    spec.input_field,
                    fmt_val(val),
                    fmt_cli(val),
                    spec.reason_clause,
                ),
                None => format!(
                    "{} failed. Retry with `{}` (load via ToolSearch if needed) or `{} <{}>` ({}).",
                    spec.tool_name, spec.pleb_tool, spec.pleb_cli, spec.input_field, spec.reason_clause,
                ),
            };
            let payload = json!({
                "hookSpecificOutput": {
                    "hookEventName": "PostToolUseFailure",
                    "additionalContext": format!("{msg} {}", spec.guidance),
                }
            });
            writeln!(stdout, "{payload}")?;
            stdout.flush()?;
            Ok(0)
        }
        HookMode::Redirect => {
            let msg = match sanitized_value.as_deref() {
                Some(val) => format!(
                    "Use `{}` (load via ToolSearch if needed, {}={}) or `{}` instead of built-in {} ({}).",
                    spec.pleb_tool,
                    spec.input_field,
                    fmt_val(val),
                    fmt_cli(val),
                    spec.tool_name,
                    spec.reason_clause,
                ),
                None => format!(
                    "Use `{}` (load via ToolSearch if needed) or `{} <{}>` instead of built-in {}.",
                    spec.pleb_tool, spec.pleb_cli, spec.input_field, spec.tool_name,
                ),
            };
            writeln!(stderr, "{msg} {}", spec.guidance)?;
            stderr.flush()?;
            Ok(2)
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

const ANTIGRAVITY_HOOK_KEY: &str = "pleb-websearch";

fn antigravity_hook_effect_and_undo(
    mode: HookMode,
) -> (Option<&'static str>, Option<&'static str>) {
    match mode {
        HookMode::Redirect => (
            Some("Antigravity search_web calls are redirected to pleb before they run."),
            Some("pleb setup --target antigravity --hooks fallback (pleb only after search_web fails) or pleb setup --target antigravity --remove"),
        ),
        HookMode::Fallback => (
            Some("When Antigravity search_web fails, Antigravity is told to retry with pleb."),
            Some("pleb setup --target antigravity --remove (also unregisters the pleb MCP server)"),
        ),
        HookMode::None => (None, None),
    }
}

fn sanitize_hook_value(raw: &str, max_chars: usize) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect();
    (!cleaned.trim().is_empty()).then_some(cleaned)
}

/// Executes the Antigravity `search_web` hook protocol using strict camelCase protojson on stdout.
///
/// Always exits with status `0` because Antigravity treats non-zero exit codes in user hooks
/// as fail-open execution failures; `redirect` returns `{"decision":"deny","reason":...}` for
/// `PreToolUse`, while `fallback` returns `{}` on success or `{"overwriteResult":...}` when
/// `PostToolUse` reports a non-empty `error`.
pub fn run_antigravity_websearch_hook(
    mode: HookMode,
    stdin: &mut impl Read,
    stdout: &mut impl Write,
) -> Result<u8> {
    let mut buf = Vec::new();
    stdin.take(MAX_HOOK_STDIN_BYTES).read_to_end(&mut buf)?;
    if mode == HookMode::None {
        writeln!(stdout, "{{}}")?;
        stdout.flush()?;
        return Ok(0);
    }

    let parsed = (!buf.is_empty())
        .then(|| serde_json::from_slice::<Value>(&buf).ok())
        .flatten();
    let tool_args = parsed
        .as_ref()
        .and_then(|v| v.get("toolCall"))
        .and_then(|tc| {
            tc.get("args")
                .or_else(|| tc.get("arguments"))
                .and_then(Value::as_object)
        });
    let query = tool_args
        .and_then(|a| a.get("query"))
        .and_then(Value::as_str)
        .and_then(|s| sanitize_hook_value(s, 512));
    let domain = tool_args
        .and_then(|a| a.get("domain"))
        .and_then(Value::as_str)
        .and_then(|s| sanitize_hook_value(s, 256));

    let (mcp_hint, cli_hint) = match (query.as_deref(), domain.as_deref()) {
        (Some(q), Some(d)) => (
            format!("`pleb_search` (query={q:?}, site={d:?})"),
            format!("`pleb search --site {d:?} {q:?}`"),
        ),
        (Some(q), None) => (
            format!("`pleb_search` (query={q:?})"),
            format!("`pleb search {q:?}`"),
        ),
        (None, Some(d)) => (
            format!("`pleb_search` (site={d:?})"),
            format!("`pleb search --site {d:?} <query>`"),
        ),
        (None, None) => (
            "`pleb_search`".to_string(),
            "`pleb search <query>`".to_string(),
        ),
    };

    match mode {
        HookMode::Redirect => {
            let reason = format!(
                "Use {mcp_hint} or {cli_hint} instead of built-in search_web ({}). {}",
                WEBSEARCH_HOOK_SPEC.reason_clause, WEBSEARCH_HOOK_SPEC.guidance
            );
            let payload = json!({
                "decision": "deny",
                "reason": reason,
            });
            writeln!(stdout, "{payload}")?;
            stdout.flush()?;
            Ok(0)
        }
        HookMode::Fallback => {
            let err_text = parsed
                .as_ref()
                .and_then(|v| v.get("error"))
                .and_then(Value::as_str)
                .and_then(|s| sanitize_hook_value(s, 512));
            let payload = match err_text {
                Some(err) => {
                    let retry = format!(
                        "{err}\n\nsearch_web failed. Retry with {mcp_hint} or {cli_hint} ({}). {}",
                        WEBSEARCH_HOOK_SPEC.reason_clause, WEBSEARCH_HOOK_SPEC.guidance
                    );
                    json!({ "overwriteResult": retry })
                }
                None => json!({}),
            };
            writeln!(stdout, "{payload}")?;
            stdout.flush()?;
            Ok(0)
        }
        HookMode::None => Ok(0),
    }
}

fn env_path_or_home(env_var: &str, rel_path: &str) -> Result<PathBuf> {
    if let Some(override_path) = std::env::var_os(env_var).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(override_path));
    }
    Ok(resolve_home_dir()?.join(rel_path))
}

fn resolve_antigravity_mcp_config_path() -> Result<PathBuf> {
    env_path_or_home(
        "PLEB_ANTIGRAVITY_MCP_CONFIG",
        ".gemini/config/mcp_config.json",
    )
}

fn resolve_antigravity_hooks_path() -> Result<PathBuf> {
    env_path_or_home("PLEB_ANTIGRAVITY_HOOKS", ".gemini/config/hooks.json")
}

fn resolve_antigravity_settings_path() -> Result<PathBuf> {
    env_path_or_home(
        "PLEB_ANTIGRAVITY_SETTINGS",
        ".gemini/antigravity-cli/settings.json",
    )
}

fn resolve_claude_config_path() -> Result<PathBuf> {
    env_path_or_home("PLEB_CLAUDE_CONFIG", ".claude.json")
}

fn resolve_codex_config_path() -> Result<PathBuf> {
    if let Some(override_path) = std::env::var_os("PLEB_CODEX_CONFIG").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(override_path));
    }
    let base = match std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => resolve_home_dir()?.join(".codex"),
    };
    Ok(base.join("config.toml"))
}

fn detect_antigravity_markers() -> bool {
    if std::env::var_os("PLEB_ANTIGRAVITY_MCP_CONFIG").is_some_and(|v| !v.is_empty())
        || std::env::var_os("PLEB_ANTIGRAVITY_HOOKS").is_some_and(|v| !v.is_empty())
        || std::env::var_os("PLEB_ANTIGRAVITY_SETTINGS").is_some_and(|v| !v.is_empty())
    {
        return true;
    }
    if resolve_harness_binary("PLEB_AGY_BIN", "agy").is_some() {
        return true;
    }
    let Ok(home) = resolve_home_dir() else {
        return false;
    };
    // Do NOT treat `~/.gemini/config/` alone as proof Antigravity is installed, because
    // `pleb skill install` creates `~/.gemini/config/skills/pleb/` on all machines.
    home.join(".gemini/config/mcp_config.json").exists()
        || home.join(".gemini/config/config.json").exists()
        || home.join(".gemini/antigravity").exists()
        || home.join(".gemini/antigravity-cli").exists()
}

fn configure_antigravity_mcp(
    pleb_bin: &str,
    mcp_args: &[&str],
    remove: bool,
    dry_run: bool,
    explicit: bool,
) -> Result<Option<HarnessSetupResult>> {
    let config_override =
        std::env::var_os("PLEB_ANTIGRAVITY_MCP_CONFIG").is_some_and(|v| !v.is_empty());
    let agy_bin = resolve_harness_binary("PLEB_AGY_BIN", "agy");
    let detected = detect_antigravity_markers();

    if !explicit && !detected {
        return Ok(None);
    }

    // Prefer the official `agy mcp` CLI whenever available and no custom config file override is set.
    if !config_override && agy_bin.is_some() {
        let remove_args = ["mcp", "remove", "pleb"];
        let mut add_args: Vec<&str> = vec!["mcp", "add", "pleb", "--", pleb_bin];
        add_args.extend(mcp_args.iter().copied());
        return setup_harness(
            HarnessSpec {
                target: "antigravity",
                display_name: "Antigravity",
                env_var: "PLEB_AGY_BIN",
                cli_name: "agy",
                install_hint: "Antigravity CLI",
                remove_args: &remove_args,
                add_args: &add_args,
                detail: None,
            },
            remove,
            dry_run,
            explicit,
        )
        .map(Some);
    }

    let config_path = resolve_antigravity_mcp_config_path()?;
    let path_str = config_path.display().to_string();
    let action_cmd = if remove {
        format!("remove mcpServers.pleb from {path_str}")
    } else {
        format!("update mcpServers.pleb in {path_str}")
    };

    if dry_run {
        return Ok(Some(HarnessSetupResult {
            target: "antigravity",
            status: "planned",
            binary: agy_bin.map(|p| p.display().to_string()),
            command: action_cmd,
            detail: Some(path_str),
        }));
    }

    if remove && !config_path.exists() {
        return Ok(Some(HarnessSetupResult {
            target: "antigravity",
            status: "not_present",
            binary: agy_bin.map(|p| p.display().to_string()),
            command: action_cmd,
            detail: Some(path_str),
        }));
    }

    let status = update_settings_json(&config_path, remove, |root, original| {
        if remove {
            let removed = root
                .as_object_mut()
                .and_then(|o| o.get_mut("mcpServers"))
                .and_then(Value::as_object_mut)
                .is_some_and(|servers| servers.remove("pleb").is_some());
            Ok(if removed { "removed" } else { "not_present" })
        } else {
            let root_obj = root.as_object_mut().ok_or_else(|| {
                anyhow::anyhow!(
                    "expected top-level JSON object in {}",
                    config_path.display()
                )
            })?;
            let servers = root_obj
                .entry("mcpServers")
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "expected \"mcpServers\" to be a JSON object in {}",
                        config_path.display()
                    )
                })?;
            servers.insert(
                "pleb".to_string(),
                json!({
                    "command": pleb_bin,
                    "args": mcp_args,
                }),
            );
            Ok(if root == original {
                "up_to_date"
            } else {
                "configured"
            })
        }
    })?;

    Ok(Some(HarnessSetupResult {
        target: "antigravity",
        status,
        binary: agy_bin.map(|p| p.display().to_string()),
        command: action_cmd,
        detail: Some(path_str),
    }))
}

fn antigravity_hook_event_name(mode: HookMode) -> &'static str {
    match mode {
        HookMode::Redirect => "PreToolUse",
        HookMode::Fallback => "PostToolUse",
        HookMode::None => "",
    }
}

fn configure_antigravity_hooks(
    mode: HookMode,
    pleb_bin: &str,
    remove: bool,
    dry_run: bool,
    antigravity_explicit_or_present: bool,
) -> Result<Option<HookSetupResult>> {
    let hooks_override = std::env::var_os("PLEB_ANTIGRAVITY_HOOKS")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let hooks_path = match &hooks_override {
        Some(p) => p.clone(),
        None => resolve_antigravity_hooks_path()?,
    };
    let path_str = hooks_path.display().to_string();
    let exists = hooks_path.exists();
    if !antigravity_explicit_or_present && hooks_override.is_none() && !exists {
        return Ok(None);
    }

    let websearch_cmd = format_hook_command(pleb_bin, "antigravity-websearch", mode);
    let event = antigravity_hook_event_name(mode);
    if dry_run {
        return Ok(Some(HookSetupResult {
            target: "antigravity",
            mode: mode.as_str(),
            status: "planned",
            settings_path: path_str,
            detail: Some(if remove {
                "remove pleb search_web hook".to_string()
            } else {
                format!("{event} -> {websearch_cmd}")
            }),
            effect: None,
            undo: None,
        }));
    }

    if !exists && remove {
        return Ok(Some(HookSetupResult {
            target: "antigravity",
            mode: mode.as_str(),
            status: "not_present",
            settings_path: path_str,
            detail: None,
            effect: None,
            undo: None,
        }));
    }

    let status = update_settings_json(&hooks_path, remove, |root, original| {
        let root_obj = root.as_object_mut().ok_or_else(|| {
            anyhow::anyhow!("expected top-level JSON object in {}", hooks_path.display())
        })?;
        let removed_any = root_obj.remove(ANTIGRAVITY_HOOK_KEY).is_some();
        if remove {
            Ok(if removed_any {
                "removed"
            } else {
                "not_present"
            })
        } else {
            root_obj.insert(
                ANTIGRAVITY_HOOK_KEY.to_string(),
                json!({
                    event: [{
                        "matcher": "search_web",
                        "hooks": [{
                            "type": "command",
                            "command": websearch_cmd,
                        }],
                    }],
                }),
            );
            Ok(if root == original {
                "up_to_date"
            } else {
                "configured"
            })
        }
    })?;

    Ok(Some(HookSetupResult {
        target: "antigravity",
        mode: mode.as_str(),
        status,
        settings_path: path_str,
        detail: (!remove).then(|| format!("event={event}")),
        effect: None,
        undo: None,
    }))
}

/// Read-only MCP tool names eligible for opt-in `--allow-read-tools`.
/// `pleb_evidence` is strictly excluded because it carries `destructiveHint: true`.
const CORE_READ_ONLY_TOOLS: &[&str] = &["pleb_fetch", "pleb_search", "pleb_status"];
const FULL_READ_ONLY_TOOLS: &[&str] = &[
    "pleb_fetch",
    "pleb_search",
    "pleb_crawl",
    "pleb_map",
    "pleb_extract",
    "pleb_status",
];

fn read_only_tools_for_profile(profile: McpProfile) -> &'static [&'static str] {
    match profile {
        McpProfile::Core => CORE_READ_ONLY_TOOLS,
        McpProfile::Full => FULL_READ_ONLY_TOOLS,
    }
}

fn claude_allow_rule(tool: &str) -> String {
    format!("mcp__pleb__{tool}")
}

fn antigravity_allow_rule(tool: &str) -> String {
    format!("mcp(pleb/{tool})")
}

fn update_allow_rules_json(
    path: &Path,
    desired_rules: &[String],
    all_managed_rules: &[String],
    remove: bool,
) -> Result<&'static str> {
    update_settings_json(path, remove, |root, original| {
        let root_obj = root.as_object_mut().ok_or_else(|| {
            anyhow::anyhow!("expected top-level JSON object in {}", path.display())
        })?;
        if remove {
            let Some(perms_obj) = root_obj
                .get_mut("permissions")
                .and_then(Value::as_object_mut)
            else {
                return Ok("not_present");
            };
            let Some(allow_arr) = perms_obj.get_mut("allow").and_then(Value::as_array_mut) else {
                return Ok("not_present");
            };
            let before = allow_arr.len();
            allow_arr.retain(|entry| {
                !entry
                    .as_str()
                    .is_some_and(|rule| all_managed_rules.iter().any(|m| m == rule))
            });
            let removed = allow_arr.len() != before;
            if removed && allow_arr.is_empty() {
                perms_obj.remove("allow");
                if perms_obj.is_empty() {
                    root_obj.remove("permissions");
                }
            }
            return Ok(if removed { "removed" } else { "not_present" });
        }

        let perms_obj = root_obj
            .entry("permissions")
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "expected \"permissions\" to be a JSON object in {}",
                    path.display()
                )
            })?;
        let allow_arr = perms_obj
            .entry("allow")
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "expected permissions.allow to be a JSON array in {}",
                    path.display()
                )
            })?;
        for rule in desired_rules {
            if !allow_arr.iter().any(|v| v.as_str() == Some(rule.as_str())) {
                allow_arr.push(Value::String(rule.clone()));
            }
        }
        Ok(if root == original {
            "up_to_date"
        } else {
            "configured"
        })
    })
}

struct ReadPermissionHostSpec {
    target: &'static str,
    settings_path: PathBuf,
    format_rule: fn(&str) -> String,
    effect: &'static str,
    undo: &'static str,
}

fn configure_json_read_permissions(
    spec: ReadPermissionHostSpec,
    profile: McpProfile,
    explicit_allow_flag: bool,
    remove: bool,
    dry_run: bool,
) -> Result<Option<PermissionSetupResult>> {
    let path_str = spec.settings_path.display().to_string();
    let tools = read_only_tools_for_profile(profile);
    let desired: Vec<String> = tools.iter().map(|t| (spec.format_rule)(t)).collect();
    let all_managed: Vec<String> = FULL_READ_ONLY_TOOLS
        .iter()
        .map(|t| (spec.format_rule)(t))
        .collect();

    if dry_run {
        if remove && !explicit_allow_flag {
            return Ok(None);
        }
        return Ok(Some(PermissionSetupResult {
            target: spec.target,
            status: "planned",
            settings_path: Some(path_str),
            tools: tools.to_vec(),
            detail: Some(if remove {
                "remove narrow pleb read-only tool allow rules from permissions.allow".to_string()
            } else {
                format!("add {} to permissions.allow", desired.join(", "))
            }),
            effect: (!remove).then_some(spec.effect),
            undo: (!remove).then_some(spec.undo),
        }));
    }

    if remove && !spec.settings_path.exists() {
        return Ok(explicit_allow_flag.then_some(PermissionSetupResult {
            target: spec.target,
            status: "not_present",
            settings_path: Some(path_str),
            tools: Vec::new(),
            detail: None,
            effect: None,
            undo: None,
        }));
    }

    let status = update_allow_rules_json(&spec.settings_path, &desired, &all_managed, remove)?;
    if remove && status == "not_present" && !explicit_allow_flag {
        return Ok(None);
    }

    Ok(Some(PermissionSetupResult {
        target: spec.target,
        status,
        settings_path: Some(path_str),
        tools: if remove { Vec::new() } else { tools.to_vec() },
        detail: (!remove).then(|| format!("{} read-only tool rule(s)", desired.len())),
        effect: (!remove).then_some(spec.effect),
        undo: (!remove).then_some(spec.undo),
    }))
}

fn configure_claude_read_permissions(
    scope: ClaudeScope,
    profile: McpProfile,
    explicit_allow_flag: bool,
    remove: bool,
    dry_run: bool,
) -> Result<Option<PermissionSetupResult>> {
    let settings_path = match std::env::var_os("PLEB_CLAUDE_SETTINGS").filter(|v| !v.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => resolve_claude_settings_path(scope)?,
    };
    configure_json_read_permissions(
        ReadPermissionHostSpec {
            target: "claude",
            settings_path,
            format_rule: claude_allow_rule,
            effect: "Pre-allows narrow read-only pleb_* MCP tools in Claude Code permissions.allow (pleb_evidence remains gated).",
            undo: "pleb setup --target claude --allow-read-tools --remove (also unregisters pleb MCP and hooks)",
        },
        profile,
        explicit_allow_flag,
        remove,
        dry_run,
    )
}

fn configure_antigravity_read_permissions(
    profile: McpProfile,
    explicit_allow_flag: bool,
    remove: bool,
    dry_run: bool,
) -> Result<Option<PermissionSetupResult>> {
    configure_json_read_permissions(
        ReadPermissionHostSpec {
            target: "antigravity",
            settings_path: resolve_antigravity_settings_path()?,
            format_rule: antigravity_allow_rule,
            effect: "Pre-allows narrow read-only mcp(pleb/pleb_*) tools in Antigravity CLI permissions.allow (pleb_evidence remains gated).",
            undo: "pleb setup --target antigravity --allow-read-tools --remove (also unregisters pleb MCP and hooks)",
        },
        profile,
        explicit_allow_flag,
        remove,
        dry_run,
    )
}

fn codex_read_permissions_advisory(profile: McpProfile) -> PermissionSetupResult {
    let config_path = resolve_codex_config_path()
        .ok()
        .map(|p| p.display().to_string());
    PermissionSetupResult {
        target: "codex",
        status: "not_needed",
        settings_path: config_path,
        tools: read_only_tools_for_profile(profile).to_vec(),
        detail: Some(
            "Read-only pleb_* tools (including pleb_fetch) already advertise readOnlyHint=true and are auto-allowed under Codex's default policy; if config.toml sets default_tools_approval_mode = \"prompt\", add per-tool [mcp_servers.pleb.tools.<tool>] approval_mode = \"approve\" entries instead of blanket-approving pleb_evidence."
                .to_string(),
        ),
        effect: None,
        undo: None,
    }
}

fn configure_claude_hooks(
    scope: ClaudeScope,
    mode: HookMode,
    pleb_bin: &str,
    remove: bool,
    dry_run: bool,
    claude_explicit_or_present: bool,
) -> Result<Option<HookSetupResult>> {
    let settings_override = std::env::var_os("PLEB_CLAUDE_SETTINGS")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let settings_path = match &settings_override {
        Some(p) => p.clone(),
        None => resolve_claude_settings_path(scope)?,
    };
    let path_str = settings_path.display().to_string();

    let exists = settings_path.exists();
    if !claude_explicit_or_present && settings_override.is_none() && !exists {
        return Ok(None);
    }

    let webfetch_cmd = format_hook_command(pleb_bin, "claude-webfetch", mode);
    let websearch_cmd = format_hook_command(pleb_bin, "claude-websearch", mode);
    if dry_run {
        return Ok(Some(HookSetupResult {
            target: "claude",
            mode: mode.as_str(),
            status: "planned",
            settings_path: path_str,
            detail: Some(if remove {
                "remove pleb WebFetch and WebSearch hooks".to_string()
            } else {
                format!(
                    "{} -> {} ; {}",
                    hook_event_name(mode),
                    webfetch_cmd,
                    websearch_cmd
                )
            }),
            effect: None,
            undo: None,
        }));
    }

    if !exists && remove {
        return Ok(Some(HookSetupResult {
            target: "claude",
            mode: mode.as_str(),
            status: "not_present",
            settings_path: path_str,
            detail: None,
            effect: None,
            undo: None,
        }));
    }

    let status = update_settings_json(&settings_path, remove, |root, original| {
        let removed_any = strip_pleb_hooks(root);
        if remove {
            Ok(if removed_any {
                "removed"
            } else {
                "not_present"
            })
        } else {
            insert_pleb_hooks(root, mode, &webfetch_cmd, &websearch_cmd, &settings_path)?;
            Ok(if root == original {
                "up_to_date"
            } else {
                "configured"
            })
        }
    })?;

    Ok(Some(HookSetupResult {
        target: "claude",
        mode: mode.as_str(),
        status,
        settings_path: path_str,
        detail: (!remove).then(|| format!("event={}", hook_event_name(mode))),
        effect: None,
        undo: None,
    }))
}

fn hook_event_name(mode: HookMode) -> &'static str {
    match mode {
        HookMode::Fallback => "PostToolUseFailure",
        HookMode::Redirect => "PreToolUse",
        HookMode::None => "",
    }
}

fn format_hook_command(pleb_bin: &str, adapter: &str, mode: HookMode) -> String {
    let quoted = if !pleb_bin.is_empty()
        && pleb_bin
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.' | b':'))
    {
        pleb_bin.to_string()
    } else {
        format!("'{}'", pleb_bin.replace('\'', "'\\''"))
    };
    format!("{quoted} hook {adapter} --mode {}", mode.as_str())
}

fn is_pleb_hook_command(cmd: &str) -> bool {
    (cmd.contains("hook claude-webfetch") || cmd.contains("hook claude-websearch"))
        && cmd.contains("pleb")
}

fn strip_pleb_hooks(root: &mut Value) -> bool {
    let Some(root_obj) = root.as_object_mut() else {
        return false;
    };
    let Some(hooks_obj) = root_obj.get_mut("hooks").and_then(Value::as_object_mut) else {
        return false;
    };

    let mut removed_any = false;
    for event in HOOK_EVENTS {
        let Some(entries) = hooks_obj.get_mut(event).and_then(Value::as_array_mut) else {
            continue;
        };
        entries.retain_mut(|entry| {
            let Some(entry_obj) = entry.as_object_mut() else {
                return true;
            };
            let Some(inner_hooks) = entry_obj.get_mut("hooks").and_then(Value::as_array_mut) else {
                return true;
            };
            let before_len = inner_hooks.len();
            inner_hooks.retain(|h| {
                let is_ours = h
                    .get("command")
                    .and_then(Value::as_str)
                    .is_some_and(is_pleb_hook_command);
                if is_ours {
                    removed_any = true;
                }
                !is_ours
            });
            !(inner_hooks.len() != before_len && inner_hooks.is_empty())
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

fn insert_pleb_hooks(
    root: &mut Value,
    mode: HookMode,
    webfetch_cmd: &str,
    websearch_cmd: &str,
    settings_path: &Path,
) -> Result<()> {
    let root_obj = root.as_object_mut().ok_or_else(|| {
        anyhow::anyhow!(
            "expected top-level JSON object in {}",
            settings_path.display()
        )
    })?;
    let hooks_entry = root_obj
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()));
    let hooks_obj = hooks_entry.as_object_mut().ok_or_else(|| {
        anyhow::anyhow!(
            "expected \"hooks\" to be a JSON object in {}",
            settings_path.display()
        )
    })?;
    let event = hook_event_name(mode);
    let event_entry = hooks_obj
        .entry(event)
        .or_insert_with(|| Value::Array(Vec::new()));
    let event_arr = event_entry.as_array_mut().ok_or_else(|| {
        anyhow::anyhow!(
            "expected hooks.{event} to be a JSON array in {}",
            settings_path.display()
        )
    })?;
    for (matcher, command) in [("WebFetch", webfetch_cmd), ("WebSearch", websearch_cmd)] {
        event_arr.push(json!({
            "matcher": matcher,
            "hooks": [{
                "type": "command",
                "command": command,
            }],
        }));
    }
    Ok(())
}

fn resolve_home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .context("cannot resolve HOME directory")
}

fn resolve_xdg_config_home() -> Result<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg));
    }
    Ok(resolve_home_dir()?.join(".config"))
}

struct JsonMcpHostSpec {
    target: &'static str,
    env_override: &'static str,
    cli_name: Option<&'static str>,
    config_path: PathBuf,
    top_key: &'static str,
    opencode_format: bool,
}

fn json_mcp_host_spec(target: SetupTarget) -> Result<JsonMcpHostSpec> {
    let (name, env_override, cli_name, default_path, top_key, opencode_format) = match target {
        SetupTarget::Opencode => (
            "opencode",
            "PLEB_OPENCODE_CONFIG",
            Some("opencode"),
            resolve_xdg_config_home()?
                .join("opencode")
                .join("opencode.json"),
            "mcp",
            true,
        ),
        SetupTarget::Gemini => (
            "gemini",
            "PLEB_GEMINI_SETTINGS",
            Some("gemini"),
            resolve_home_dir()?.join(".gemini").join("settings.json"),
            "mcpServers",
            false,
        ),
        SetupTarget::Cursor => (
            "cursor",
            "PLEB_CURSOR_MCP_CONFIG",
            Some("cursor"),
            resolve_home_dir()?.join(".cursor").join("mcp.json"),
            "mcpServers",
            false,
        ),
        SetupTarget::ClaudeDesktop => {
            let path = if cfg!(target_os = "macos") {
                resolve_home_dir()?
                    .join("Library")
                    .join("Application Support")
                    .join("Claude")
                    .join("claude_desktop_config.json")
            } else if cfg!(target_os = "windows") {
                std::env::var_os("APPDATA")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or(resolve_home_dir()?)
                    .join("Claude")
                    .join("claude_desktop_config.json")
            } else {
                resolve_xdg_config_home()?
                    .join("Claude")
                    .join("claude_desktop_config.json")
            };
            (
                "claude-desktop",
                "PLEB_CLAUDE_DESKTOP_CONFIG",
                None,
                path,
                "mcpServers",
                false,
            )
        }
        _ => bail!("unsupported JSON MCP target"),
    };
    let config_path = std::env::var_os(env_override)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or(default_path);
    Ok(JsonMcpHostSpec {
        target: name,
        env_override,
        cli_name,
        config_path,
        top_key,
        opencode_format,
    })
}

fn configure_json_mcp_host(
    target: SetupTarget,
    pleb_bin: &str,
    mcp_args: &[&str],
    remove: bool,
    dry_run: bool,
    explicit: bool,
) -> Result<Option<HarnessSetupResult>> {
    let spec = json_mcp_host_spec(target)?;
    let env_set = std::env::var_os(spec.env_override).is_some_and(|v| !v.is_empty());
    let file_exists = spec.config_path.exists();
    let dir_exists = spec.config_path.parent().is_some_and(Path::exists);
    let cli_found = spec.cli_name.and_then(find_in_path);
    let detected = env_set || file_exists || dir_exists || cli_found.is_some();

    if !explicit && !detected {
        return Ok(None);
    }

    let path_str = spec.config_path.display().to_string();
    let action_cmd = if remove {
        format!("remove {}.pleb from {path_str}", spec.top_key)
    } else {
        format!("update {}.pleb in {path_str}", spec.top_key)
    };

    if dry_run {
        return Ok(Some(HarnessSetupResult {
            target: spec.target,
            status: "planned",
            binary: cli_found.map(|p| p.display().to_string()),
            command: action_cmd,
            detail: Some(path_str),
        }));
    }

    if remove && !file_exists {
        return Ok(Some(HarnessSetupResult {
            target: spec.target,
            status: "not_present",
            binary: cli_found.map(|p| p.display().to_string()),
            command: action_cmd,
            detail: Some(path_str),
        }));
    }

    let status = update_settings_json(&spec.config_path, remove, |root, original| {
        if remove {
            let removed = root
                .as_object_mut()
                .and_then(|o| o.get_mut(spec.top_key))
                .and_then(Value::as_object_mut)
                .is_some_and(|servers| servers.remove("pleb").is_some());
            Ok(if removed { "removed" } else { "not_present" })
        } else {
            let entry = if spec.opencode_format {
                let mut full_cmd = Vec::with_capacity(1 + mcp_args.len());
                full_cmd.push(pleb_bin);
                full_cmd.extend(mcp_args.iter().copied());
                json!({
                    "type": "local",
                    "command": full_cmd,
                    "enabled": true,
                })
            } else {
                json!({
                    "command": pleb_bin,
                    "args": mcp_args,
                })
            };
            let root_obj = root.as_object_mut().ok_or_else(|| {
                anyhow::anyhow!(
                    "expected top-level JSON object in {}",
                    spec.config_path.display()
                )
            })?;
            let servers = root_obj
                .entry(spec.top_key)
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "expected \"{}\" to be a JSON object in {}",
                        spec.top_key,
                        spec.config_path.display()
                    )
                })?;
            servers.insert("pleb".to_string(), entry);
            Ok(if root == original {
                "up_to_date"
            } else {
                "configured"
            })
        }
    })?;

    Ok(Some(HarnessSetupResult {
        target: spec.target,
        status,
        binary: cli_found.map(|p| p.display().to_string()),
        command: action_cmd,
        detail: Some(path_str),
    }))
}

/// Parsed subset of Codex `config.toml` relevant to `[mcp_servers.pleb]`.
#[derive(Debug, Default, PartialEq, Eq)]
struct CodexPlebConfig {
    present: bool,
    enabled: bool,
    command: Option<String>,
    args: Vec<String>,
    profile: McpProfile,
    startup_readiness: Option<String>,
    startup_timeout_set: bool,
    default_tools_approval_mode: Option<String>,
    tool_approval_modes: BTreeMap<String, String>,
}

const CODEX_RECOMMENDED_STARTUP_READINESS: &str = "catalog";
const CODEX_RECOMMENDED_STARTUP_TIMEOUT_SEC: u64 = 45;

/// Adds the recommended startup keys that are missing from an explicit `[mcp_servers.pleb]`
/// table, directly below its header. Every other byte is kept, and so are values already set.
/// Returns `None` when there is nothing to add or no such table.
fn add_codex_startup_settings(raw: &str) -> Option<String> {
    let parsed = parse_codex_pleb_config(raw);
    let mut missing = String::new();
    if parsed.startup_readiness.is_none() {
        missing.push_str(&format!(
            "startup_readiness = \"{CODEX_RECOMMENDED_STARTUP_READINESS}\"\n"
        ));
    }
    if !parsed.startup_timeout_set {
        missing.push_str(&format!(
            "startup_timeout_sec = {CODEX_RECOMMENDED_STARTUP_TIMEOUT_SEC}\n"
        ));
    }
    if missing.is_empty() {
        return None;
    }

    let mut header_end = 0;
    for line in raw.split_inclusive('\n') {
        header_end += line.len();
        let header = strip_toml_comment(line).trim();
        let Some(name) = header.strip_prefix('[').and_then(|h| h.strip_suffix(']')) else {
            continue;
        };
        if split_toml_dotted_keys(name) == ["mcp_servers", "pleb"] {
            let newline = if line.ends_with('\n') { "" } else { "\n" };
            let (before, after) = raw.split_at(header_end);
            return Some(format!("{before}{newline}{missing}{after}"));
        }
    }
    None
}

/// Writes the recommended startup keys to Codex's `config.toml`. Returns whether it changed.
fn ensure_codex_startup_settings(path: &Path) -> Result<bool> {
    // Resolve a symlinked config first, so the atomic rename replaces its target, not the link.
    let path = match std::fs::canonicalize(path) {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err).with_context(|| format!("failed to read {}", path.display())),
    };
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let Some(updated) = add_codex_startup_settings(&raw) else {
        return Ok(false);
    };
    let existing_mode = std::fs::metadata(&path).ok().map(|m| {
        use std::os::unix::fs::PermissionsExt;
        m.permissions().mode() & 0o777
    });
    write_settings_atomic(&path, updated.as_bytes(), existing_mode)?;
    Ok(true)
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_double && !in_single => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn split_toml_dotted_keys(raw: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in raw.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if q == '"' && ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '.' => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_string());
    }
    parts
}

fn parse_toml_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        return Some(inner.to_string());
    }
    let inner = trimmed.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

fn parse_toml_string_array(raw: &str) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    let inner = trimmed.strip_prefix('[')?.strip_suffix(']')?;
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            cur.push(ch);
            if q == '"' && ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                cur.push(ch);
            }
            ',' => {
                if let Some(val) = parse_toml_string(&cur) {
                    items.push(val);
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        if let Some(val) = parse_toml_string(&cur) {
            items.push(val);
        }
    }
    Some(items)
}

fn split_toml_key_value(line: &str) -> Option<(&str, &str)> {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if q == '"' && ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '=' => return Some((line[..idx].trim(), line[idx + 1..].trim())),
            _ => {}
        }
    }
    None
}

fn toml_brackets_balanced(text: &str) -> bool {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in text.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if q == '"' && ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '[' => depth += 1,
            ']' => depth -= 1,
            _ => {}
        }
    }
    depth <= 0
}

fn profile_from_mcp_args(args: &[String]) -> McpProfile {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--profile=core" {
            return McpProfile::Core;
        }
        if arg == "--profile" && iter.next().is_some_and(|v| v == "core") {
            return McpProfile::Core;
        }
    }
    McpProfile::Full
}

fn parse_codex_pleb_config(raw: &str) -> CodexPlebConfig {
    let mut cfg = CodexPlebConfig {
        enabled: true,
        ..CodexPlebConfig::default()
    };
    let mut section: Vec<String> = Vec::new();
    let mut lines = raw.lines().peekable();

    while let Some(raw_line) = lines.next() {
        let stripped = strip_toml_comment(raw_line).trim();
        if stripped.is_empty() {
            continue;
        }
        if stripped.starts_with('[') && stripped.ends_with(']') {
            let inner = if let Some(arr) = stripped
                .strip_prefix("[[")
                .and_then(|s| s.strip_suffix("]]"))
            {
                // Array of tables resets section outside mcp_servers.pleb
                let _ = arr;
                section = vec!["__array__".to_string()];
                continue;
            } else {
                &stripped[1..stripped.len() - 1]
            };
            section = split_toml_dotted_keys(inner);
            if section.len() >= 2 && section[0] == "mcp_servers" && section[1] == "pleb" {
                cfg.present = true;
            }
            continue;
        }

        let Some((key_raw, val_start)) = split_toml_key_value(stripped) else {
            continue;
        };
        let mut value = val_start.to_string();
        if value.starts_with('[') && !toml_brackets_balanced(&value) {
            for next_line in lines.by_ref() {
                let next_clean = strip_toml_comment(next_line).trim();
                if !next_clean.is_empty() {
                    value.push(' ');
                    value.push_str(next_clean);
                }
                if toml_brackets_balanced(&value) {
                    break;
                }
            }
        }

        let mut full_path = section.clone();
        full_path.extend(split_toml_dotted_keys(key_raw));
        if full_path.len() < 3 || full_path[0] != "mcp_servers" || full_path[1] != "pleb" {
            continue;
        }
        cfg.present = true;
        match full_path.as_slice() {
            [_, _, key] if key == "command" => {
                if let Some(cmd) = parse_toml_string(&value) {
                    cfg.command = Some(cmd);
                }
            }
            [_, _, key] if key == "args" => {
                if let Some(args) = parse_toml_string_array(&value) {
                    cfg.profile = profile_from_mcp_args(&args);
                    cfg.args = args;
                }
            }
            [_, _, key] if key == "enabled" => match value.trim() {
                "true" => cfg.enabled = true,
                "false" => cfg.enabled = false,
                _ => {}
            },
            [_, _, key] if key == "startup_readiness" => {
                cfg.startup_readiness = Some(parse_toml_string(&value).unwrap_or(value));
            }
            // Presence only: Codex also takes fractions and the older `startup_timeout_ms`.
            [_, _, key] if key == "startup_timeout_sec" || key == "startup_timeout_ms" => {
                cfg.startup_timeout_set = true;
            }
            [_, _, key] if key == "default_tools_approval_mode" => {
                if let Some(mode) = parse_toml_string(&value) {
                    cfg.default_tools_approval_mode = Some(mode);
                }
            }
            [_, _, tools_key, tool_name, field]
                if tools_key == "tools" && field == "approval_mode" =>
            {
                if let Some(mode) = parse_toml_string(&value) {
                    cfg.tool_approval_modes.insert(tool_name.clone(), mode);
                }
            }
            _ => {}
        }
    }
    cfg
}

fn inspect_claude_mcp_entry() -> Option<(PathBuf, Value)> {
    let path = resolve_claude_config_path().ok()?;
    let raw = std::fs::read_to_string(&path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    if let Some(entry) = parsed.get("mcpServers").and_then(|s| s.get("pleb")) {
        return Some((path, entry.clone()));
    }
    if let Ok(cwd) = std::env::current_dir() {
        let cwd_str = cwd.to_string_lossy();
        if let Some(entry) = parsed
            .get("projects")
            .and_then(|p| p.get(cwd_str.as_ref()))
            .and_then(|p| p.get("mcpServers"))
            .and_then(|s| s.get("pleb"))
        {
            return Some((path, entry.clone()));
        }
    }
    None
}

fn extract_shell_executable(cmd: &str) -> Option<String> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(mut rest) = trimmed.strip_prefix('\'') {
        let mut out = String::new();
        loop {
            match rest.find('\'') {
                Some(idx) => {
                    out.push_str(&rest[..idx]);
                    let after = &rest[idx + 1..];
                    if let Some(next) = after.strip_prefix("\\''") {
                        out.push('\'');
                        rest = next;
                        continue;
                    }
                    break;
                }
                None => {
                    out.push_str(rest);
                    break;
                }
            }
        }
        return (!out.is_empty()).then_some(out);
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else if ch == '"' {
                break;
            } else {
                out.push(ch);
            }
        }
        return (!out.is_empty()).then_some(out);
    }
    let token: String = trimmed.chars().take_while(|c| !c.is_whitespace()).collect();
    (!token.is_empty()).then_some(token)
}

#[derive(Debug, PartialEq, Eq)]
enum BinaryDrift {
    Missing(String),
    Mismatched { configured: String, current: String },
}

fn check_registered_binary(configured: &str, current: &Path) -> Option<BinaryDrift> {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        return None;
    }
    let configured_path = if trimmed.contains('/') {
        let p = PathBuf::from(trimmed);
        if !p.exists() {
            return Some(BinaryDrift::Missing(trimmed.to_string()));
        }
        p
    } else {
        find_in_path(trimmed)?
    };
    let Ok(canon_cfg) = std::fs::canonicalize(&configured_path) else {
        return None;
    };
    let Ok(canon_cur) = std::fs::canonicalize(current) else {
        return None;
    };
    if canon_cfg != canon_cur {
        Some(BinaryDrift::Mismatched {
            configured: configured_path.display().to_string(),
            current: current.display().to_string(),
        })
    } else {
        None
    }
}

/// Inspects configured harness registrations (read-only) for `pleb doctor`.
pub fn inspect_harness_registrations() -> Vec<HarnessSetupResult> {
    let mut out = Vec::new();

    // 1. Claude Code (`~/.claude.json` + `claude` binary).
    let claude_bin = resolve_harness_binary("PLEB_CLAUDE_BIN", "claude");
    let claude_entry = inspect_claude_mcp_entry();
    let (claude_status, claude_detail) = match (&claude_entry, &claude_bin) {
        (Some((path, _)), _) => ("configured", Some(path.display().to_string())),
        (None, Some(_)) => (
            "not_configured",
            resolve_claude_config_path()
                .ok()
                .map(|p| p.display().to_string()),
        ),
        (None, None) => ("not_found", None),
    };
    out.push(HarnessSetupResult {
        target: "claude",
        status: claude_status,
        binary: claude_bin.map(|p| p.display().to_string()),
        command: "pleb setup --target claude".to_string(),
        detail: claude_detail,
    });

    // 2. Codex (`$CODEX_HOME/config.toml` / `~/.codex/config.toml` + `codex` binary).
    let codex_bin = resolve_harness_binary("PLEB_CODEX_BIN", "codex");
    let codex_path = resolve_codex_config_path().ok();
    let codex_cfg = codex_path
        .as_deref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|raw| parse_codex_pleb_config(&raw));
    let (codex_status, codex_detail) = match (&codex_cfg, &codex_path, &codex_bin) {
        (Some(cfg), Some(path), _) if cfg.present && !cfg.enabled => (
            "disabled",
            Some(format!("{} (enabled=false)", path.display())),
        ),
        (Some(cfg), Some(path), _) if cfg.present => {
            let profile_name = match cfg.profile {
                McpProfile::Core => "core",
                McpProfile::Full => "full",
            };
            (
                "configured",
                Some(format!("{} (profile={profile_name})", path.display())),
            )
        }
        (_, Some(path), Some(_)) => ("not_configured", Some(path.display().to_string())),
        (_, Some(path), None) if path.exists() => {
            ("not_configured", Some(path.display().to_string()))
        }
        _ => ("not_found", None),
    };
    out.push(HarnessSetupResult {
        target: "codex",
        status: codex_status,
        binary: codex_bin.map(|p| p.display().to_string()),
        command: "pleb setup --target codex".to_string(),
        detail: codex_detail,
    });

    // 3. Antigravity (`~/.gemini/config/mcp_config.json` + `agy` binary).
    let agy_bin = resolve_harness_binary("PLEB_AGY_BIN", "agy");
    if let Ok(agy_path) = resolve_antigravity_mcp_config_path() {
        let registered = std::fs::read_to_string(&agy_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.get("mcpServers")?.get("pleb").cloned());
        let entry = match registered {
            Some(ref val) if val.get("disabled").and_then(Value::as_bool) == Some(true) => Some((
                "disabled",
                Some(format!("{} (disabled=true)", agy_path.display())),
            )),
            Some(_) => Some(("configured", Some(agy_path.display().to_string()))),
            None if detect_antigravity_markers() => {
                Some(("not_configured", Some(agy_path.display().to_string())))
            }
            None => None,
        };
        if let Some((status, detail)) = entry {
            out.push(HarnessSetupResult {
                target: "antigravity",
                status,
                binary: agy_bin.map(|p| p.display().to_string()),
                command: "pleb setup --target antigravity".to_string(),
                detail,
            });
        }
    }

    // 4. OpenCode, Gemini CLI, Cursor, Claude Desktop JSON configs.
    for target in [
        SetupTarget::Opencode,
        SetupTarget::Gemini,
        SetupTarget::Cursor,
        SetupTarget::ClaudeDesktop,
    ] {
        let Ok(spec) = json_mcp_host_spec(target) else {
            continue;
        };
        let cli_found = spec.cli_name.and_then(find_in_path);
        let registered = std::fs::read_to_string(&spec.config_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.get(spec.top_key)?.get("pleb").cloned());
        let (status, detail) = match registered {
            Some(ref val)
                if spec.opencode_format
                    && val.get("enabled").and_then(Value::as_bool) == Some(false) =>
            {
                (
                    "disabled",
                    Some(format!("{} (enabled=false)", spec.config_path.display())),
                )
            }
            Some(_) => ("configured", Some(spec.config_path.display().to_string())),
            None if spec.config_path.exists()
                || spec.config_path.parent().is_some_and(Path::exists)
                || cli_found.is_some() =>
            {
                (
                    "not_configured",
                    Some(spec.config_path.display().to_string()),
                )
            }
            None => continue,
        };
        out.push(HarnessSetupResult {
            target: spec.target,
            status,
            binary: cli_found.map(|p| p.display().to_string()),
            command: format!("pleb setup --target {}", spec.target),
            detail,
        });
    }
    out
}

/// Inspects Antigravity `hooks.json` installation state (read-only) for `pleb doctor`.
pub fn inspect_antigravity_hooks() -> Option<HookSetupResult> {
    let path = resolve_antigravity_hooks_path().ok()?;
    let raw = std::fs::read_to_string(&path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let hook_obj = parsed.get(ANTIGRAVITY_HOOK_KEY)?.as_object()?;
    let enabled = hook_obj
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut found_mode = None;
    for (event, mode) in [("PreToolUse", "redirect"), ("PostToolUse", "fallback")] {
        let Some(entries) = hook_obj.get(event).and_then(Value::as_array) else {
            continue;
        };
        for entry in entries {
            let Some(inner) = entry.get("hooks").and_then(Value::as_array) else {
                continue;
            };
            if inner.iter().any(|h| {
                h.get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|c| c.contains("hook antigravity-websearch") && c.contains("pleb"))
            }) {
                found_mode = Some(mode);
            }
        }
    }
    let (status, mode, detail) = match (found_mode, enabled) {
        (Some(m), true) => ("configured", m, Some("search_web hook active".to_string())),
        (Some(m), false) => (
            "disabled",
            m,
            Some("pleb-websearch hook has enabled=false".to_string()),
        ),
        (None, _) => ("not_configured", "none", None),
    };
    Some(HookSetupResult {
        target: "antigravity",
        mode,
        status,
        settings_path: path.display().to_string(),
        detail,
        effect: None,
        undo: None,
    })
}

/// Inspects detected harness configs read-only for stale binary paths, disabled MCP entries,
/// and Codex approval-policy traps without modifying any config file.
pub fn inspect_harness_diagnostics(
    current_binary: &Path,
    has_exposed_evidence: bool,
) -> Vec<HarnessDiagnostic> {
    let mut out = Vec::new();
    let push_binary_drift = |out: &mut Vec<HarnessDiagnostic>,
                             target: &'static str,
                             kind_label: &str,
                             code: &'static str,
                             cmd: &str| {
        if let Some(drift) = check_registered_binary(cmd, current_binary) {
            let summary = match drift {
                BinaryDrift::Missing(path) => {
                    format!("{kind_label} points to missing binary `{path}`")
                }
                BinaryDrift::Mismatched {
                    configured,
                    current,
                } => format!("{kind_label} points to `{configured}` instead of `{current}`"),
            };
            out.push(HarnessDiagnostic {
                target,
                code,
                severity: "warn",
                summary,
                remediation: format!(
                    "Run `pleb setup --target {target}` to refresh the registered path."
                ),
            });
        }
    };

    // 1. Codex config.toml diagnostics.
    if let Ok(codex_path) = resolve_codex_config_path() {
        if let Ok(raw) = std::fs::read_to_string(&codex_path) {
            let cfg = parse_codex_pleb_config(&raw);
            if cfg.present {
                if !cfg.enabled {
                    out.push(HarnessDiagnostic {
                        target: "codex",
                        code: "mcp_disabled",
                        severity: "warn",
                        summary: format!(
                            "[mcp_servers.pleb] has enabled = false in {}",
                            codex_path.display()
                        ),
                        remediation: format!(
                            "Set `enabled = true` under [mcp_servers.pleb] in {} or re-run `pleb setup --target codex`.",
                            codex_path.display()
                        ),
                    });
                }
                if let Some(ref cmd) = cfg.command {
                    push_binary_drift(&mut out, "codex", "MCP server", "stale_binary", cmd);
                }
                if cfg.enabled
                    && cfg.startup_readiness.as_deref() != Some(CODEX_RECOMMENDED_STARTUP_READINESS)
                {
                    out.push(HarnessDiagnostic {
                        target: "codex",
                        code: "codex_startup_readiness_not_catalog",
                        severity: "warn",
                        summary: format!(
                            "[mcp_servers.pleb] in {} does not set startup_readiness = \"{CODEX_RECOMMENDED_STARTUP_READINESS}\"; Codex may start turns before pleb tools finish registering",
                            codex_path.display()
                        ),
                        remediation: format!(
                            "Set `startup_readiness = \"{CODEX_RECOMMENDED_STARTUP_READINESS}\"` and `startup_timeout_sec = {CODEX_RECOMMENDED_STARTUP_TIMEOUT_SEC}` under [mcp_servers.pleb] in {} or re-run `pleb setup --target codex`.",
                            codex_path.display()
                        ),
                    });
                }
                let default_mode = cfg.default_tools_approval_mode.as_deref();
                let evidence_mode = cfg
                    .tool_approval_modes
                    .get("pleb_evidence")
                    .map(String::as_str);
                let fetch_mode = cfg
                    .tool_approval_modes
                    .get("pleb_fetch")
                    .map(String::as_str);

                if default_mode == Some("prompt") && !matches!(fetch_mode, Some("approve" | "auto"))
                {
                    out.push(HarnessDiagnostic {
                        target: "codex",
                        code: "codex_prompt_blocks_read_tools",
                        severity: "warn",
                        summary: format!(
                            "default_tools_approval_mode = \"prompt\" in {} blocks read-only pleb_* tools in non-interactive `codex exec` runs",
                            codex_path.display()
                        ),
                        remediation: "Remove `default_tools_approval_mode = \"prompt\"` (or set `\"writes\"`); read-only pleb_* tools including pleb_fetch advertise readOnlyHint=true.".to_string(),
                    });
                }

                if cfg.profile == McpProfile::Full
                    && matches!(default_mode, Some("approve" | "auto"))
                    && evidence_mode != Some("prompt")
                {
                    out.push(HarnessDiagnostic {
                        target: "codex",
                        code: "codex_blanket_approval_includes_evidence",
                        severity: "warn",
                        summary: format!(
                            "default_tools_approval_mode = {:?} in {} blanket-approves destructive pleb_evidence calls too",
                            default_mode.unwrap_or_default(),
                            codex_path.display()
                        ),
                        remediation: "Prefer `default_tools_approval_mode = \"writes\"` (all read-only pleb_* tools run without prompts) or add `[mcp_servers.pleb.tools.pleb_evidence]` `approval_mode = \"prompt\"`.".to_string(),
                    });
                }

                if cfg.profile == McpProfile::Full
                    && has_exposed_evidence
                    && !matches!(default_mode, Some("approve" | "auto"))
                    && !matches!(evidence_mode, Some("approve" | "auto"))
                {
                    out.push(HarnessDiagnostic {
                        target: "codex",
                        code: "codex_evidence_requires_approval",
                        severity: "warn",
                        summary: "MCP-exposed evidence collections exist, but pleb_evidence (destructiveHint=true) has no per-tool approval rule for non-interactive `codex exec`".to_string(),
                        remediation: format!(
                            "If Codex runs `pleb_evidence` non-interactively, add `[mcp_servers.pleb.tools.pleb_evidence]` with `approval_mode = \"approve\"` to {}; otherwise run `pleb setup --target codex --profile core` for a 3-tool read-only surface.",
                            codex_path.display()
                        ),
                    });
                }
            }
        }
    }

    let check_hooks_binary_drift =
        |out: &mut Vec<HarnessDiagnostic>,
         target: &'static str,
         hooks_obj: &Map<String, Value>,
         events: &[&str],
         matches_cmd: fn(&str) -> bool| {
            for event in events {
                let Some(entries) = hooks_obj.get(*event).and_then(Value::as_array) else {
                    continue;
                };
                for entry in entries {
                    let Some(inner) = entry.get("hooks").and_then(Value::as_array) else {
                        continue;
                    };
                    for h in inner {
                        let Some(cmd) = h.get("command").and_then(Value::as_str) else {
                            continue;
                        };
                        if matches_cmd(cmd) {
                            if let Some(exe) = extract_shell_executable(cmd) {
                                let before = out.len();
                                push_binary_drift(
                                    out,
                                    target,
                                    "hook command",
                                    "stale_hook_binary",
                                    &exe,
                                );
                                if out.len() > before {
                                    return;
                                }
                            }
                        }
                    }
                }
            }
        };

    // 2. Claude Code MCP & hook binary drift.
    if let Some((_, entry)) = inspect_claude_mcp_entry() {
        if let Some(cmd) = entry.get("command").and_then(Value::as_str) {
            push_binary_drift(&mut out, "claude", "MCP server", "stale_binary", cmd);
        }
    }
    if let Some(path) = std::env::var_os("PLEB_CLAUDE_SETTINGS")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| resolve_claude_settings_path(ClaudeScope::User).ok())
    {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                if let Some(hooks_obj) = parsed.get("hooks").and_then(Value::as_object) {
                    check_hooks_binary_drift(
                        &mut out,
                        "claude",
                        hooks_obj,
                        &HOOK_EVENTS,
                        is_pleb_hook_command,
                    );
                }
            }
        }
    }

    // 3. Antigravity MCP & hook binary drift.
    if let Ok(agy_path) = resolve_antigravity_mcp_config_path() {
        if let Ok(raw) = std::fs::read_to_string(&agy_path) {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                if let Some(entry) = parsed.get("mcpServers").and_then(|s| s.get("pleb")) {
                    if entry.get("disabled").and_then(Value::as_bool) == Some(true) {
                        out.push(HarnessDiagnostic {
                            target: "antigravity",
                            code: "mcp_disabled",
                            severity: "warn",
                            summary: format!(
                                "mcpServers.pleb has disabled = true in {}",
                                agy_path.display()
                            ),
                            remediation:
                                "Run `agy mcp enable pleb` or `pleb setup --target antigravity`."
                                    .to_string(),
                        });
                    }
                    if let Some(cmd) = entry.get("command").and_then(Value::as_str) {
                        push_binary_drift(
                            &mut out,
                            "antigravity",
                            "MCP server",
                            "stale_binary",
                            cmd,
                        );
                    }
                }
            }
        }
    }
    if let Ok(hooks_path) = resolve_antigravity_hooks_path() {
        if let Ok(raw) = std::fs::read_to_string(&hooks_path) {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                if let Some(hook_obj) = parsed.get(ANTIGRAVITY_HOOK_KEY).and_then(Value::as_object)
                {
                    check_hooks_binary_drift(
                        &mut out,
                        "antigravity",
                        hook_obj,
                        &["PreToolUse", "PostToolUse"],
                        |cmd| cmd.contains("hook antigravity-websearch"),
                    );
                }
            }
        }
    }

    // 4. JSON MCP hosts (OpenCode, Gemini CLI, Cursor, Claude Desktop) binary drift.
    for target in [
        SetupTarget::Opencode,
        SetupTarget::Gemini,
        SetupTarget::Cursor,
        SetupTarget::ClaudeDesktop,
    ] {
        let Ok(spec) = json_mcp_host_spec(target) else {
            continue;
        };
        let Ok(raw) = std::fs::read_to_string(&spec.config_path) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(entry) = parsed.get(spec.top_key).and_then(|s| s.get("pleb")) else {
            continue;
        };
        let cmd = if spec.opencode_format {
            entry
                .get("command")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
        } else {
            entry.get("command").and_then(Value::as_str)
        };
        if let Some(cmd) = cmd {
            push_binary_drift(&mut out, spec.target, "MCP server", "stale_binary", cmd);
        }
    }

    out
}

/// Inspects Claude Code settings.json hook installation state (read-only) for `pleb doctor`.
pub fn inspect_claude_hooks(scope: ClaudeScope) -> Option<HookSetupResult> {
    let path = std::env::var_os("PLEB_CLAUDE_SETTINGS")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| resolve_claude_settings_path(scope).ok())?;
    let raw = std::fs::read_to_string(&path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let hooks_obj = parsed.get("hooks")?.as_object()?;
    let mut found_fetch = None;
    let mut found_search = None;
    for (event, mode) in [
        ("PreToolUse", "redirect"),
        ("PostToolUseFailure", "fallback"),
    ] {
        let Some(entries) = hooks_obj.get(event).and_then(Value::as_array) else {
            continue;
        };
        for entry in entries {
            let Some(inner) = entry.get("hooks").and_then(Value::as_array) else {
                continue;
            };
            for h in inner {
                let Some(cmd) = h.get("command").and_then(Value::as_str) else {
                    continue;
                };
                if cmd.contains("hook claude-webfetch") && cmd.contains("pleb") {
                    found_fetch = Some(mode);
                }
                if cmd.contains("hook claude-websearch") && cmd.contains("pleb") {
                    found_search = Some(mode);
                }
            }
        }
    }
    let (status, mode, detail) = match (found_fetch, found_search) {
        (Some(m1), Some(m2)) if m1 == m2 => (
            "configured",
            m1,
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
        (Some(m1), Some(m2)) => (
            "partial",
            m1,
            Some(format!("mixed modes (WebFetch={m1}, WebSearch={m2})")),
        ),
        (None, None) => ("not_configured", "none", None),
    };
    Some(HookSetupResult {
        target: "claude",
        mode,
        status,
        settings_path: path.display().to_string(),
        detail,
        effect: None,
        undo: None,
    })
}

fn resolve_claude_settings_path(scope: ClaudeScope) -> Result<PathBuf> {
    match scope {
        ClaudeScope::User => Ok(resolve_home_dir()?.join(".claude").join("settings.json")),
        ClaudeScope::Project => Ok(PathBuf::from(".claude").join("settings.json")),
        ClaudeScope::Local => Ok(PathBuf::from(".claude").join("settings.local.json")),
    }
}

fn update_settings_json(
    path: &Path,
    remove: bool,
    mutate: impl FnOnce(&mut Value, &Value) -> Result<&'static str>,
) -> Result<&'static str> {
    let (mut root, existed, existing_mode) = match std::fs::read_to_string(path) {
        Ok(raw) => {
            let mode = std::fs::metadata(path).ok().map(|m| {
                use std::os::unix::fs::PermissionsExt;
                m.permissions().mode() & 0o777
            });
            let parsed = if raw.trim().is_empty() {
                Value::Object(Map::new())
            } else {
                let value: Value = serde_json::from_str(&raw)
                    .with_context(|| format!("invalid JSON in {}", path.display()))?;
                if !value.is_object() {
                    bail!("expected top-level JSON object in {}", path.display());
                }
                value
            };
            (parsed, true, mode)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if remove {
                return Ok("not_present");
            }
            (Value::Object(Map::new()), false, None)
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read {}", path.display()));
        }
    };

    let original = root.clone();
    let status = mutate(&mut root, &original)?;
    if root != original || (!existed && !remove) {
        let mut encoded = serde_json::to_string_pretty(&root)?;
        encoded.push('\n');
        write_settings_atomic(path, encoded.as_bytes(), existing_mode)?;
    }
    Ok(status)
}

fn write_settings_atomic(path: &Path, bytes: &[u8], preserve_mode: Option<u32>) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let parent = path.parent().ok_or_else(|| {
        anyhow::anyhow!("settings path {} missing parent directory", path.display())
    })?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create {}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("settings.json");
    let seq = SETTINGS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    let mode = preserve_mode.unwrap_or(0o600);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp_path)
        .with_context(|| format!("failed to create temporary settings {}", tmp_path.display()))?;
    let write_res = (|| {
        file.write_all(bytes)?;
        if let Some(m) = preserve_mode {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(m))?;
        }
        file.sync_all()
    })();
    if let Err(err) = write_res {
        drop(file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err)
            .with_context(|| format!("failed to write temporary settings {}", tmp_path.display()));
    }
    drop(file);
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("failed to replace {}", path.display()));
    }
    Ok(())
}

fn format_manual_command(cli_name: &str, args: &[&str]) -> String {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(cli_name.to_string());
    for arg in args {
        if arg.contains(char::is_whitespace) {
            parts.push(format!("{arg:?}"));
        } else {
            parts.push((*arg).to_string());
        }
    }
    parts.join(" ")
}

fn setup_harness(
    spec: HarnessSpec<'_>,
    remove: bool,
    dry_run: bool,
    fail_if_missing: bool,
) -> Result<HarnessSetupResult> {
    let active_args = if remove {
        spec.remove_args
    } else {
        spec.add_args
    };
    let manual_cmd = format_manual_command(spec.cli_name, active_args);
    let bin = resolve_harness_binary(spec.env_var, spec.cli_name);

    if dry_run {
        return Ok(HarnessSetupResult {
            target: spec.target,
            status: "planned",
            binary: bin.map(|p| p.display().to_string()),
            command: manual_cmd,
            detail: None,
        });
    }

    let Some(cli_bin) = bin else {
        if fail_if_missing {
            bail!(
                "{} CLI not found on PATH; install {} or run manually: {}",
                spec.cli_name,
                spec.install_hint,
                manual_cmd
            );
        }
        return Ok(HarnessSetupResult {
            target: spec.target,
            status: "not_found",
            binary: None,
            command: manual_cmd,
            detail: Some(format!("{} CLI not found on PATH", spec.cli_name)),
        });
    };

    if remove {
        let out = run_harness_cmd(&cli_bin, spec.remove_args)?;
        let status = if out.success {
            "removed"
        } else {
            "not_present"
        };
        let detail = (!out.success)
            .then_some(out.combined_output)
            .filter(|s| !s.is_empty());
        return Ok(HarnessSetupResult {
            target: spec.target,
            status,
            binary: Some(cli_bin.display().to_string()),
            command: manual_cmd,
            detail,
        });
    }

    // Rollback-safe registration: try `add` first so we never destroy a working entry
    // when `add` would fail for an unrelated reason (permissions, broken CLI, bad scope).
    // Only remove-and-readd when the harness reports an existing registration conflict.
    let first_add = run_harness_cmd(&cli_bin, spec.add_args)?;
    if first_add.success {
        return Ok(HarnessSetupResult {
            target: spec.target,
            status: "configured",
            binary: Some(cli_bin.display().to_string()),
            command: manual_cmd,
            detail: spec.detail,
        });
    }

    let lower_err = first_add.combined_output.to_ascii_lowercase();
    let is_existing_conflict = lower_err.contains("already exists")
        || lower_err.contains("already registered")
        || lower_err.contains("duplicate");
    if !is_existing_conflict {
        bail!(
            "failed to register pleb MCP server with {} ({}) (any existing registration was left untouched): {}",
            spec.display_name,
            cli_bin.display(),
            if first_add.combined_output.is_empty() {
                "non-zero exit".to_string()
            } else {
                first_add.combined_output
            }
        );
    }

    let _ = run_harness_cmd(&cli_bin, spec.remove_args);
    let retry_add = run_harness_cmd(&cli_bin, spec.add_args)?;
    if !retry_add.success {
        bail!(
            "failed to replace existing pleb MCP registration with {} ({}) — re-add manually with `{}`: {}",
            spec.display_name,
            cli_bin.display(),
            manual_cmd,
            if retry_add.combined_output.is_empty() {
                "non-zero exit".to_string()
            } else {
                retry_add.combined_output
            }
        );
    }

    Ok(HarnessSetupResult {
        target: spec.target,
        status: "configured",
        binary: Some(cli_bin.display().to_string()),
        command: manual_cmd,
        detail: spec.detail,
    })
}

struct CmdOutput {
    success: bool,
    combined_output: String,
}

fn run_harness_cmd(bin: &Path, args: &[&str]) -> Result<CmdOutput> {
    let mut cmd = Command::new(bin);
    crate::auth::scrub_sensitive_env(&mut cmd);
    cmd.args(args);
    let out = cmd
        .output()
        .with_context(|| format!("failed to execute {}", bin.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let combined = match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout,
        (true, false) => stderr,
        (false, false) => format!("{stdout}; {stderr}"),
    };
    Ok(CmdOutput {
        success: out.status.success(),
        combined_output: combined,
    })
}

/// Resolves the `pleb` executable path to register in harness configs, preserving symlinks
/// (such as Homebrew `/opt/homebrew/bin/pleb`) so upgrades do not leave stale Cellar paths.
pub fn resolve_pleb_binary(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        if !path.as_os_str().is_empty() {
            return Ok(path.to_path_buf());
        }
    }
    if let Some(env_path) = std::env::var_os("PLEB_SETUP_BINARY") {
        if !env_path.is_empty() {
            return Ok(PathBuf::from(env_path));
        }
    }
    crate::daemon::resolve_invocation_binary_path()
}

fn resolve_harness_binary(env_var: &str, name: &str) -> Option<PathBuf> {
    if let Some(override_path) = std::env::var_os(env_var) {
        if !override_path.is_empty() {
            let path = PathBuf::from(override_path);
            return is_executable_file(&path).then_some(path);
        }
    }
    find_in_path(name)
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if is_executable_file(&exe) {
                return Some(exe);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    meta.is_file() && meta.permissions().mode() & 0o111 != 0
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
        let dir = std::env::temp_dir().join(format!("pleb-codex-link-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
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
        std::fs::remove_dir_all(&dir).unwrap();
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
