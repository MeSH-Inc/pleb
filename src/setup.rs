use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static SETTINGS_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupTarget {
    #[default]
    All,
    Claude,
    Codex,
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
    pub profile: crate::context::McpProfile,
    pub public_only: bool,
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
            profile: crate::context::McpProfile::Full,
            public_only: false,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SetupReport {
    pub pleb_binary: String,
    pub dry_run: bool,
    pub remove: bool,
    pub results: Vec<HarnessSetupResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook: Option<HookSetupResult>,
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
        results.push(setup_harness(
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
        )?);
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

    let hook = if matches!(options.target, SetupTarget::All | SetupTarget::Claude)
        && options.hooks != HookMode::None
    {
        let claude_detected = results
            .iter()
            .any(|r| r.target == "claude" && r.status != "not_found");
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

    Ok(SetupReport {
        pleb_binary: pleb_str,
        dry_run: options.dry_run,
        remove: options.remove,
        results,
        hook,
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

/// Inspects configured harness registrations and Claude hooks (read-only) for `pleb doctor`.
pub fn inspect_harness_registrations() -> Vec<HarnessSetupResult> {
    let mut out = Vec::new();
    for (target, env_var, cli_name) in [
        ("claude", "PLEB_CLAUDE_BIN", "claude"),
        ("codex", "PLEB_CODEX_BIN", "codex"),
    ] {
        let bin = resolve_harness_binary(env_var, cli_name);
        out.push(HarnessSetupResult {
            target,
            status: if bin.is_some() {
                "present"
            } else {
                "not_found"
            },
            binary: bin.map(|p| p.display().to_string()),
            command: format!("pleb setup --target {target}"),
            detail: None,
        });
    }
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
