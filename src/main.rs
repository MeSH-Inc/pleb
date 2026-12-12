mod evidence_command;

use clap::{CommandFactory, Parser};
use pleb::arguments::fetch::FetchPlan;
use pleb::arguments::search::SearchPlan;
use pleb::arguments::traversal::{CrawlPlan, MapPlan};
use pleb::arguments::{ArgumentError, Surface, ValidationContext};
use pleb::auth::{self, CredentialProvider, CredentialSource, SecretString};
use pleb::cli::{
    AuthAction, Cli, Command, DaemonAction, ExtractCommandLine, FetchCommandLine, GlobalArguments,
    HookAction, SessionAction, SkillAction, StorageStateArguments,
};
use pleb::context::{clear_state_dir, default_state_dir, RuntimeConfig, RuntimeContext};
use pleb::crawl;
#[cfg(unix)]
use pleb::daemon;
use pleb::daemon::{daemon_status_json, DaemonStatusJson};
use pleb::extract::{format_page_section, InDomRescue, OutputFormat, RevealPolicy};
use pleb::fetch::{
    self, BatchFetchOptions, BatchItemResult, FetchError, FetchMetadataOutput, FetchOptions,
};
use pleb::policy::{RenderMode, ResourcePolicy, ToolPolicy};
use pleb::schema::{contract_catalog, SchemaOperation};
use pleb::search::{self, SearchProviderStatus};
use pleb::setup;
use pleb::transport::cdp;
use pleb::transport::cef::{self, RendererProbe};
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
#[cfg(unix)]
use std::sync::atomic::Ordering;
use std::sync::Arc;

const BUNDLED_SKILL_MD: &str = include_str!("../skills/pleb/SKILL.md");

#[derive(Debug)]
struct CliError {
    message: String,
    kind: &'static str,
    hint: Option<&'static str>,
    block_reason: Option<pleb::policy::BlockReason>,
    exit_code: u8,
}

impl CliError {
    fn invalid_input(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: "invalid_input",
            hint: None,
            block_reason: None,
            exit_code: 6,
        }
    }

    fn invalid_argument(error: ArgumentError, surface: Surface) -> Self {
        Self::invalid_input(error.render(surface))
    }

    fn from_fetch(err: FetchError) -> Self {
        Self {
            hint: match &err {
                FetchError::HttpError { status: 404, .. } => {
                    Some("Check the URL or use pleb map on the site root to find available pages.")
                }
                FetchError::UnsupportedContentType { .. } => Some(
                    "Use --stage to save this asset or --raw -o <path> to download the response.",
                ),
                _ => None,
            },
            kind: err.kind(),
            block_reason: err.block_reason(),
            exit_code: err.exit_code().clamp(1, 255) as u8,
            message: err.to_string(),
        }
    }

    fn runtime(kind: &'static str, err: impl std::fmt::Display) -> Self {
        Self {
            message: err.to_string(),
            kind,
            hint: None,
            block_reason: None,
            exit_code: 1,
        }
    }

    fn response_too_large(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: "response_too_large",
            hint: None,
            block_reason: None,
            exit_code: 8,
        }
    }
}

#[derive(Serialize)]
struct ExtractOutput<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<&'a str>,
    content_type: &'a str,
    title: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    author: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    published_date: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'a str>,
    content_bytes: usize,
    content_outcome: fetch::ContentOutcome,
    acquired_sha256: &'a str,
    truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next_offset: Option<usize>,
    timing_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    warning: Option<&'a str>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    resources: &'a [pleb::extract::ResourceDescriptor],
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    sections: &'a [pleb::extract::SectionMatch],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    tools: &'a [pleb::extract::WebMcpToolDescriptor],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    ui_gates: &'a [pleb::extract::UiGateDescriptor],
}

#[derive(Serialize)]
struct CdpStatusJson {
    configured: bool,
    url: Option<String>,
    prefer_cdp: bool,
    proxy_blocked: bool,
    access: auth::CdpAccessStatus,
    status_error: Option<String>,
}

#[derive(Serialize)]
struct SkillStatusEntry {
    path: String,
    status: &'static str,
}

#[derive(Serialize)]
struct StatusJson {
    version: &'static str,
    cronet_enabled: bool,
    cef_renderer: cef::RendererStatus,
    cdp_renderer: CdpStatusJson,
    daemon: DaemonStatusJson,
    state_dir: String,
    page_cache: pleb::policy::PageCacheStats,
    search_providers: BTreeMap<String, SearchProviderStatus>,
    agent_identity: auth::AgentIdentityStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    skills: Vec<SkillStatusEntry>,
}

#[derive(Serialize)]
struct AuthStatusJson {
    #[serde(flatten)]
    search_providers: BTreeMap<String, SearchProviderStatus>,
    agent_identity: auth::AgentIdentityStatus,
    cdp_access: auth::CdpAccessStatus,
}

fn invokes_schema() -> bool {
    if !std::env::args_os().skip(1).any(|arg| arg == "schema") {
        return false;
    }
    let command = Cli::command();
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if !arg.as_encoded_bytes().starts_with(b"-") || arg == "-" {
            return arg == "schema";
        }
        if let Some(flag) = arg.to_str().and_then(|arg| arg.strip_prefix("--")) {
            if command.get_arguments().any(|arg| {
                arg.is_global_set()
                    && arg.get_long() == Some(flag)
                    && arg.get_action().takes_values()
            }) && args.next().is_some_and(|value| value == "--")
            {
                break;
            }
        }
    }
    false
}

fn main() -> ExitCode {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--internal-pdf-extract")
    {
        return ExitCode::from(pleb::extract::pdf::run_pdf_worker_stdio() as u8);
    }

    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            if err.use_stderr() {
                if invokes_schema() || std::env::args_os().any(|a| a == "--json" || a == "--jsonl")
                {
                    let cli_err = CliError::invalid_input(err.to_string().trim_end());
                    emit_cli_error(&cli_err, true);
                } else {
                    let _ = err.print();
                }
                return ExitCode::from(6);
            }
            let _ = err.print();
            return ExitCode::SUCCESS;
        }
    };

    if let Command::Schema { operation } = cli.command {
        return match write_contract_catalog(std::io::stdout().lock(), operation) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                emit_cli_error(&err, true);
                ExitCode::from(err.exit_code)
            }
        };
    }

    let is_auth_cmd = matches!(
        &cli.command,
        Command::Fetch {
            command_line: FetchCommandLine {
                storage: StorageStateArguments {
                    storage_state: Some(_),
                    ..
                },
                ..
            },
            ..
        } | Command::Crawl {
            storage: StorageStateArguments {
                storage_state: Some(_),
                ..
            },
            ..
        }
    );
    pleb::log::init(cli.global.verbose, is_auth_cmd);
    let json_error_mode = cli.global.json
        || matches!(
            &cli.command,
            Command::Fetch {
                command_line: FetchCommandLine { jsonl: true, .. },
                ..
            }
        );

    let cli = match try_run_sync(cli) {
        evidence_command::SyncDispatch::Done(Ok(code)) => return code,
        evidence_command::SyncDispatch::Done(Err(err)) => {
            emit_cli_error(&err, json_error_mode);
            return ExitCode::from(err.exit_code);
        }
        evidence_command::SyncDispatch::Async(async_cli) => *async_cli,
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let cli_err = CliError::runtime("runtime_error", err);
            emit_cli_error(&cli_err, json_error_mode);
            return ExitCode::from(cli_err.exit_code);
        }
    };

    match runtime.block_on(run(cli)) {
        Ok(code) => code,
        Err(err) => {
            drop(runtime);
            emit_cli_error(&err, json_error_mode);
            ExitCode::from(err.exit_code)
        }
    }
}

fn build_runtime_config(command: &Command, global: &GlobalArguments) -> RuntimeConfig {
    let state_dir = global.state_dir.clone().unwrap_or_else(default_state_dir);
    let mut config = match command.network() {
        Some(network) => network.runtime_config(state_dir, global.verbose),
        None => RuntimeConfig {
            state_dir,
            verbose: global.verbose,
            ..RuntimeConfig::default()
        },
    };
    if let Command::Mcp { public_only, .. } = command {
        config.mcp_public_only = *public_only;
    }
    config
}

/// Dispatches purely synchronous CLI commands directly on the main thread without spawning
/// a multi-threaded Tokio runtime.
fn try_run_sync(cli: Cli) -> evidence_command::SyncDispatch<Cli> {
    use evidence_command::SyncDispatch;

    let config = build_runtime_config(&cli.command, &cli.global);
    let quiet = cli.global.quiet;
    let json = cli.global.json;
    match cli.command {
        Command::Evidence { action } => match evidence_command::try_run_sync(action, &config, json)
        {
            SyncDispatch::Done(res) => SyncDispatch::Done(res),
            SyncDispatch::Async(action) => SyncDispatch::Async(Box::new(Cli {
                global: cli.global,
                command: Command::Evidence { action: *action },
            })),
        },
        Command::Skill { action } => SyncDispatch::Done((|| match action {
            SkillAction::Print => {
                if json {
                    print_json(&serde_json::json!({
                        "name": "pleb",
                        "version": env!("CARGO_PKG_VERSION"),
                        "content": BUNDLED_SKILL_MD,
                    }))?;
                } else {
                    print!("{}", BUNDLED_SKILL_MD);
                }
                Ok(ExitCode::SUCCESS)
            }
            SkillAction::Install { dir, force } => {
                let entries = install_bundled_skill(dir, force)?;
                if json {
                    print_json(&serde_json::json!({
                        "name": "pleb",
                        "version": env!("CARGO_PKG_VERSION"),
                        "installed": entries,
                    }))?;
                } else if !quiet {
                    for entry in &entries {
                        match entry.status {
                            "up_to_date" => println!("Up to date: {}", entry.path),
                            _ => println!("Installed {}", entry.path),
                        }
                    }
                }
                Ok(ExitCode::SUCCESS)
            }
        })()),
        Command::Setup {
            target,
            scope,
            hooks,
            skip_skill,
            force,
            remove,
            dry_run,
        } => SyncDispatch::Done((|| {
            let opts = setup::SetupOptions {
                target,
                claude_scope: scope,
                hooks,
                remove,
                dry_run,
                pleb_binary: None,
            };
            let mut report =
                setup::run_setup(&opts).map_err(|e| CliError::runtime("setup_error", e))?;
            if !skip_skill && !remove && !dry_run {
                let targets = resolve_setup_skill_targets(target)?;
                let installed = install_bundled_skill_targets(targets, force)?;
                report.skills = installed
                    .into_iter()
                    .map(|e| setup::SkillInstallStatus {
                        path: e.path,
                        status: e.status,
                    })
                    .collect();
            }
            if json {
                print_json(&report)?;
            } else if !quiet {
                let cef_probe = cef::probe_renderer_in(&config.state_dir);
                print_setup_report(&report, &cef_probe);
            }
            Ok(ExitCode::SUCCESS)
        })()),
        Command::Hook { action } => SyncDispatch::Done((|| match action {
            HookAction::ClaudeWebfetch { mode } => {
                let mut stdin = std::io::stdin().lock();
                let mut stdout = std::io::stdout().lock();
                let mut stderr = std::io::stderr().lock();
                let code =
                    setup::run_claude_webfetch_hook(mode, &mut stdin, &mut stdout, &mut stderr)
                        .map_err(|e| CliError::runtime("hook_error", e))?;
                Ok(ExitCode::from(code))
            }
        })()),
        Command::Auth {
            action: AuthAction::Setup,
        } => SyncDispatch::Async(Box::new(Cli {
            global: cli.global,
            command: Command::Auth {
                action: AuthAction::Setup,
            },
        })),
        Command::Auth { action } => SyncDispatch::Done(run_sync_auth(action, &config, quiet, json)),
        other => SyncDispatch::Async(Box::new(Cli {
            global: cli.global,
            command: other,
        })),
    }
}

fn run_sync_auth(
    action: AuthAction,
    config: &RuntimeConfig,
    quiet: bool,
    json: bool,
) -> Result<ExitCode, CliError> {
    match action {
        AuthAction::Set {
            provider,
            stdin,
            storage,
        } => {
            let secret = if stdin {
                read_secret_from_stdin(provider)?
            } else {
                read_secret_from_tty(provider)?
            };
            let source =
                auth::set_credential(&config.state_dir, provider, secret.as_str(), storage)
                    .map_err(|e| CliError::runtime("auth_error", e))?;
            drop(secret);
            if provider.is_search_provider() {
                search::clear_provider_cooldown(&config.state_dir, provider)
                    .map_err(|e| CliError::runtime("auth_error", e))?;
            }
            if json {
                print_json(&serde_json::json!({
                    "provider": provider.as_str(),
                    "stored": true,
                    "source": source,
                }))?;
            } else if !quiet {
                println!(
                    "Stored {} credential ({})",
                    provider.as_str(),
                    credential_source_label(source)
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        AuthAction::Remove { provider, storage } => {
            let removed = auth::remove_credential(&config.state_dir, provider, storage)
                .map_err(|e| CliError::runtime("auth_error", e))?;
            if provider.is_search_provider() {
                search::clear_provider_cooldown(&config.state_dir, provider)
                    .map_err(|e| CliError::runtime("auth_error", e))?;
            }
            let environment_override = auth::environment_override(provider)
                .map_err(|e| CliError::runtime("auth_error", e))?;
            let env_var_still_set = environment_override.is_some();
            if let Some(variable) = environment_override {
                eprintln!(
                    "warning: {variable} still supplies {} and will continue to take precedence",
                    provider.as_str()
                );
            }
            if json {
                print_json(&serde_json::json!({
                    "provider": provider.as_str(),
                    "removed": !removed.is_empty(),
                    "removed_from": removed,
                    "env_var_still_set": env_var_still_set,
                }))?;
            } else if !quiet {
                if removed.is_empty() {
                    println!("No stored {} credential found", provider.as_str());
                } else {
                    let stores: Vec<&'static str> = removed
                        .iter()
                        .copied()
                        .map(credential_source_label)
                        .collect();
                    println!(
                        "Removed {} credential ({})",
                        provider.as_str(),
                        stores.join(", ")
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        AuthAction::Export { include } => {
            let exported = auth::export_credential_bundle(&config.state_dir, &include)
                .map_err(|e| CliError::runtime("auth_error", e))?;
            let providers: Vec<&str> = exported.providers.iter().map(|p| p.as_str()).collect();
            if json {
                print_json(&serde_json::json!({
                    "env_var": auth::bundle::BUNDLE_ENV,
                    "providers": providers,
                    "value": exported.value.as_str(),
                }))?;
            } else {
                println!("{}", exported.value.as_str());
                if !quiet {
                    eprintln!(
                        "Exported {} as one {} value. Store it as a secret in the sandbox or cloud environment, not in a repository or shell profile.",
                        providers.join(", "),
                        auth::bundle::BUNDLE_ENV
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        AuthAction::Status { signing } => {
            let all_creds = auth::resolve_all_provider_results(&config.state_dir)
                .map_err(|e| CliError::runtime("auth_error", e))?;
            let search_providers =
                search::search_provider_statuses_from_results(&config.state_dir, &all_creds)
                    .map_err(|e| CliError::runtime("auth_error", e))?;
            let agent_identity =
                auth::agent_identity_status_from_results(&all_creds, signing.no_web_bot_auth);
            let cdp_access = auth::cdp_access_status_from_results(&all_creds);
            let payload = AuthStatusJson {
                search_providers,
                agent_identity,
                cdp_access,
            };
            if json {
                print_json(&payload)?;
            } else {
                print_auth_statuses(&payload);
            }
            Ok(ExitCode::SUCCESS)
        }
        AuthAction::InitWebBotAuth {
            agent,
            storage,
            force,
        } => {
            let res = auth::init_web_bot_auth(&config.state_dir, &agent, storage, force)
                .map_err(|e| CliError::runtime("auth_error", e))?;
            for provider in [
                CredentialProvider::WebBotAuthJwk,
                CredentialProvider::WebBotAuthAgent,
            ] {
                if let Some(variable) = auth::environment_override(provider)
                    .map_err(|e| CliError::runtime("auth_error", e))?
                {
                    eprintln!(
                        "warning: {variable} supplies {} and will take precedence over the stored credential",
                        provider.as_str()
                    );
                }
            }
            if json {
                print_json(&res)?;
            } else if !quiet {
                println!("Initialized Web Bot Auth identity (keyid: {})", res.keyid);
                println!(
                    "  Agent URL: {} ({})",
                    res.agent_url,
                    credential_source_label(res.agent_source)
                );
                println!(
                    "  Private JWK: stored ({})",
                    credential_source_label(res.jwk_source)
                );
                println!("  Publish this JSON at {}:", res.directory_url);
                let pretty = serde_json::to_string_pretty(&res.directory_json)
                    .map_err(|e| CliError::runtime("serialization_error", e))?;
                println!("{pretty}");
            }
            Ok(ExitCode::SUCCESS)
        }
        AuthAction::Setup => unreachable!("auth setup is async"),
    }
}

async fn run(cli: Cli) -> Result<ExitCode, CliError> {
    let config = build_runtime_config(&cli.command, &cli.global);
    let GlobalArguments { quiet, json, .. } = cli.global;

    match cli.command {
        Command::Schema { .. } => unreachable!("schema is dispatched before runtime startup"),
        Command::Evidence { action } => evidence_command::run(action, config, json).await,
        Command::Daemon { action } => match action {
            DaemonAction::Run { .. } => {
                #[cfg(unix)]
                {
                    // Narrow process creation mask before binding daemon.sock so the
                    // socket inode is created strictly 0o600/0o700 without a race window.
                    unsafe {
                        libc::umask(0o077);
                    }
                    daemon::run_daemon(
                        config.state_dir,
                        config.daemon_idle_timeout,
                        config.verbose,
                    )
                    .await
                    .map_err(|e| CliError::runtime("daemon_error", e))?;
                    Ok(ExitCode::SUCCESS)
                }
                #[cfg(not(unix))]
                {
                    Err(CliError::invalid_input(
                        "Transport daemon mode is only supported on Unix systems",
                    ))
                }
            }
            DaemonAction::Status => {
                let status = daemon_status_json(&config.state_dir).await;
                if json {
                    print_json(&status)?;
                } else {
                    print_daemon_status(&status);
                }
                Ok(ExitCode::SUCCESS)
            }
            DaemonAction::Stop => {
                #[cfg(unix)]
                {
                    let stopped = daemon::daemon_stop(&config.state_dir)
                        .await
                        .map_err(|e| CliError::runtime("daemon_error", e))?;
                    if json {
                        println!("{}", serde_json::json!({ "stopped": stopped }));
                    } else if !quiet {
                        if stopped {
                            println!("Stopped transport daemon");
                        } else {
                            println!("Transport daemon not running");
                        }
                    }
                    Ok(ExitCode::SUCCESS)
                }
                #[cfg(not(unix))]
                {
                    Err(CliError::invalid_input(
                        "Transport daemon mode is only supported on Unix systems",
                    ))
                }
            }
        },
        Command::Session { action } => match action {
            SessionAction::Clear => {
                #[cfg(unix)]
                {
                    daemon::daemon_stop(&config.state_dir)
                        .await
                        .map_err(|e| CliError::runtime("session_error", e))?;
                    if daemon::is_daemon_running(&config.state_dir) {
                        return Err(CliError::runtime(
                            "session_error",
                            "daemon is still running after stop; cannot clear state directory",
                        ));
                    }
                }
                clear_state_dir(&config.state_dir)
                    .map_err(|e| CliError::runtime("session_error", e))?;
                if json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "cleared": true,
                            "state_dir": config.state_dir.display().to_string(),
                        })
                    );
                } else if !quiet {
                    eprintln!("Cleared session state at {}", config.state_dir.display());
                }
                Ok(ExitCode::SUCCESS)
            }
        },
        Command::Status { .. } => {
            let probe = cef::probe_renderer_in(&config.state_dir);
            let renderer_json = probe.to_status();
            let daemon_json = daemon_status_json(&config.state_dir).await;
            let all_creds = auth::resolve_all_provider_results(&config.state_dir)
                .map_err(|e| CliError::runtime("status_error", e))?;
            let search_providers =
                search::search_provider_statuses_from_results(&config.state_dir, &all_creds)
                    .map_err(|e| CliError::runtime("status_error", e))?;
            let agent_identity =
                auth::agent_identity_status_from_results(&all_creds, config.no_web_bot_auth);
            let cdp_access = auth::cdp_access_status_from_results(&all_creds);
            let cdp_renderer = build_cdp_status(&config, cdp_access);
            let page_cache = pleb::policy::page_cache::page_cache_stats(&config.state_dir);
            let skills = probe_installed_skills();

            if json {
                let payload = StatusJson {
                    version: env!("CARGO_PKG_VERSION"),
                    cronet_enabled: cfg!(feature = "cronet"),
                    cef_renderer: renderer_json,
                    cdp_renderer,
                    daemon: daemon_json,
                    state_dir: config.state_dir.display().to_string(),
                    page_cache,
                    search_providers,
                    agent_identity,
                    skills,
                };
                print_json(&payload)?;
            } else {
                println!("pleb {}", env!("CARGO_PKG_VERSION"));
                println!(
                    "Cronet: {}",
                    if cfg!(feature = "cronet") {
                        "enabled"
                    } else {
                        "disabled (reqwest fallback — build with --features cronet for Chrome TLS/HTTP2/QUIC)"
                    }
                );
                match probe {
                    RendererProbe::Ready(path) => println!(
                        "CEF renderer: installed ({}, protocol {}, sandbox {} unverified until launch)",
                        path.display(),
                        cef::EXPECTED_PROTOCOL,
                        cef::EXPECTED_SANDBOX_CAPABILITY
                    ),
                    RendererProbe::ProtocolMismatch {
                        path,
                        found,
                        expected,
                    } => println!(
                        "CEF renderer: protocol mismatch at {} (found {}, expected {}; rebuild with: {})",
                        path.display(),
                        found.as_deref().unwrap_or("none"),
                        expected,
                        cef::rebuild_command_hint()
                    ),
                    RendererProbe::NotInstalled => println!("CEF renderer: not installed"),
                }
                print_cdp_status(&cdp_renderer);
                print_daemon_status(&daemon_json);
                println!("State dir: {}", config.state_dir.display());
                println!(
                    "Page cache: {} entries ({} bytes)",
                    page_cache.entries, page_cache.bytes
                );
                println!(
                    "Agent identity: {}",
                    format_agent_identity_summary(&agent_identity)
                );
                let configured: Vec<&str> = search_providers
                    .iter()
                    .filter(|(_, st)| st.configured)
                    .map(|(name, _)| name.as_str())
                    .collect();
                println!(
                    "Search providers: {}",
                    if configured.is_empty() {
                        "none configured (duckduckgo fallback)".to_string()
                    } else {
                        configured.join(", ")
                    }
                );
                if !skills.is_empty() {
                    let stale = skills.iter().filter(|s| s.status == "stale").count();
                    let modified = skills.iter().filter(|s| s.status == "modified").count();
                    if stale == 0 && modified == 0 {
                        println!("Skills: {} installed (all up to date)", skills.len());
                    } else {
                        println!(
                            "Skills: {} installed ({} stale, {} modified — run `pleb skill install` or `pleb skill install --force`)",
                            skills.len(),
                            stale,
                            modified
                        );
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Skill { .. } | Command::Setup { .. } | Command::Hook { .. } => {
            unreachable!("sync commands are dispatched before runtime startup")
        }
        Command::Mcp { public_only, .. } => {
            if public_only && config.proxy.is_some() {
                return Err(CliError::invalid_input(
                    "--public-only cannot be combined with --proxy",
                ));
            }
            let ctx = Arc::new(
                RuntimeContext::new(config).map_err(|e| CliError::runtime("context_error", e))?,
            );
            pleb::mcp::serve_stdio(ctx)
                .await
                .map_err(|e| CliError::runtime("mcp_error", e))?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Fetch {
            command_line:
                FetchCommandLine {
                    urls,
                    referer,
                    raw,
                    stage,
                    output,
                    concurrency,
                    max_entries,
                    jsonl,
                    storage:
                        StorageStateArguments {
                            storage_state,
                            cookie_domain,
                        },
                    output_dir,
                },
            arguments,
            ..
        } => {
            let validation = ValidationContext::new(&config);
            let FetchPlan {
                options: mut opts,
                metadata_only,
                passive_attach: no_navigate,
            } = arguments
                .validate(&validation)
                .map_err(|error| CliError::invalid_argument(error, Surface::CliFetch))?;
            opts.extract.raw_available = true;
            opts.extract.max_entries = max_entries.map(|n| n.as_usize());
            opts.referer = referer;
            let respect_robots = opts.respect_robots;
            let render = opts.render;
            if storage_state.is_some() != cookie_domain.is_some() {
                return Err(CliError::invalid_input(
                    "--storage-state and --cookie-domain must be provided together",
                ));
            }
            if output_dir.is_some() && storage_state.is_none() {
                return Err(CliError::invalid_input(
                    "--output-dir can only be used with --storage-state",
                ));
            }
            if metadata_only && !(json || jsonl || opts.resources == ResourcePolicy::Manifest) {
                return Err(CliError::invalid_input(
                    "--metadata-only requires --json, --jsonl or --resources manifest",
                ));
            }
            if !no_navigate && urls.is_empty() {
                return Err(CliError::invalid_input(
                    "a target URL (or '-' for stdin) is required unless --no-navigate is set",
                ));
            }
            let is_stdin = !no_navigate && urls.len() == 1 && urls[0] == "-";
            if !no_navigate && urls.len() > 1 && urls.iter().any(|u| u == "-") {
                return Err(CliError::invalid_input(
                    "stdin '-' cannot be mixed with positional URLs",
                ));
            }
            let batch_mode = !no_navigate && (is_stdin || urls.len() > 1);
            if opts.expected_sha256.is_some() && batch_mode {
                return Err(CliError::invalid_input(
                    "--expect-sha256 cannot be combined with batch mode",
                ));
            }
            let is_authenticated = storage_state.is_some();
            if is_authenticated && is_stdin && storage_state.as_deref() == Some(Path::new("-")) {
                return Err(CliError::invalid_input(
                    "--storage-state - cannot be combined with reading URLs from stdin ('-')",
                ));
            }
            let mut expected_attach_origin: Option<String> = None;
            if no_navigate {
                if urls.len() > 1 {
                    return Err(CliError::invalid_input(
                        "--no-navigate accepts at most one optional expected-origin URL",
                    ));
                }
                if let Some(raw_expected) = urls.first() {
                    if raw_expected == "-" {
                        return Err(CliError::invalid_input(
                            "--no-navigate cannot be combined with stdin '-' batch mode",
                        ));
                    }
                    let parsed =
                        fetch::parse_http_url(raw_expected).map_err(CliError::from_fetch)?;
                    expected_attach_origin = Some(parsed.to_string());
                }
            }
            if stage && batch_mode {
                return Err(CliError::invalid_input(
                    "--stage cannot be combined with batch mode",
                ));
            }
            if raw && (json || batch_mode) {
                return Err(CliError::invalid_input(
                    "--raw cannot be combined with batch mode or --json",
                ));
            }
            if batch_mode && output.is_some() {
                return Err(CliError::invalid_input(
                    "--output cannot be combined with batch mode",
                ));
            }
            if raw && output.is_none() && std::io::stdout().is_terminal() {
                return Err(CliError::invalid_input(
                    "refusing to write raw bytes to a terminal; pass --output <path> or redirect stdout",
                ));
            }

            if is_authenticated {
                let format = opts.extract.format;
                if render == RenderMode::Cef {
                    return Err(CliError::invalid_input(
                        "--storage-state cannot be combined with --render cef",
                    ));
                }
                if render == RenderMode::Cdp && (raw || stage) {
                    return Err(CliError::invalid_input(
                        "--storage-state cannot combine --render cdp with --raw or --stage",
                    ));
                }
                let requires_cdp = opts.scroll_steps > 0
                    || (opts.extract.reveal != RevealPolicy::None && render != RenderMode::Cronet)
                    || opts.wait_for_selector.is_some()
                    || format == OutputFormat::Axtree;
                if requires_cdp && render != RenderMode::Cdp {
                    return Err(CliError::invalid_input(
                        "with --storage-state, browser-only options (--reveal, --scroll, --wait-for-selector, --format axtree) require explicit --render cdp",
                    ));
                }
                if render == RenderMode::Cdp {
                    let effective_cdp = config.resolve_cdp_url().ok_or_else(|| {
                        CliError::invalid_input(
                            "authenticated --render cdp requires --cdp-url or PLEB_CDP_URL pointing to a /devtools/browser endpoint",
                        )
                    })?;
                    pleb::transport::cdp::validate_browser_cdp_url(&effective_cdp)
                        .map_err(|e| CliError::invalid_input(e.to_string()))?;
                }
                let writes_staged = stage
                    || !opts.stage_resources.is_empty()
                    || matches!(
                        opts.resources,
                        ResourcePolicy::Diagrams | ResourcePolicy::All
                    );
                if writes_staged && output_dir.is_none() {
                    return Err(CliError::invalid_input(
                        "authenticated staging (--stage, --stage-resources, --resources diagrams|all) requires an explicit private --output-dir <DIR>",
                    ));
                }
            }

            let stream_stdin = is_stdin && jsonl && !is_authenticated;
            let target_urls = if is_stdin && !stream_stdin {
                if is_authenticated {
                    read_bounded_auth_batch_stdin()?
                } else {
                    read_bounded_batch_stdin()?
                }
            } else {
                urls
            };

            let ctx = if let (Some(ss_path), Some(cd_host)) = (storage_state, cookie_domain) {
                preflight_authenticated_context(
                    config,
                    &ss_path,
                    &cd_host,
                    &target_urls,
                    render == RenderMode::Cdp,
                    output_dir,
                )?
            } else {
                RuntimeContext::new(config).map_err(|e| CliError::runtime("context_error", e))?
            };

            if stage {
                let url = &target_urls[0];
                let res =
                    fetch::fetch_staged_asset(&ctx, url, opts.referer.as_deref(), respect_robots)
                        .await
                        .map_err(CliError::from_fetch)?;
                if json {
                    print_json(&res)?;
                } else {
                    if !quiet {
                        eprintln!("{}", staged_asset_cue(&res, ctx.is_authenticated()));
                    }
                    println!("{}", res.staged_path);
                }
                return Ok(ExitCode::SUCCESS);
            }

            if raw {
                let url = &target_urls[0];
                let res = fetch::fetch_raw(&ctx, url, respect_robots)
                    .await
                    .map_err(CliError::from_fetch)?;

                if !quiet {
                    eprintln!(
                        "Status: {} | Time: {}ms | Bytes: {}",
                        res.status_code,
                        res.timing_ms,
                        res.bytes.len()
                    );
                }
                if let Some(ref path) = output {
                    write_cli_output_file(path, &res.bytes, ctx.is_authenticated())?;
                } else {
                    std::io::stdout()
                        .write_all(&res.bytes)
                        .map_err(|e| CliError::runtime("io_error", e))?;
                }
                return Ok(ExitCode::SUCCESS);
            }

            let manifest_offset = if metadata_only && !json && !jsonl {
                std::mem::take(&mut opts.extract.offset)
            } else {
                0
            };
            if !batch_mode {
                // Raw responses returned above. Continuations use the same page size.
                let default_page = !json
                    && !jsonl
                    && output.is_none()
                    && !metadata_only
                    && opts.extract.scope != pleb::extract::ExtractionScope::Full
                    && opts.extract.max_bytes.is_none()
                    && opts.extract.focus.is_none()
                    && opts.extract.sections.is_empty()
                    && !opts.extract.outline;
                if default_page {
                    opts.extract.max_bytes = Some(BATCH_BYTES);
                }
                let (display_url, target) = if no_navigate {
                    (
                        expected_attach_origin
                            .clone()
                            .unwrap_or_else(|| "attached-cdp-page".to_string()),
                        fetch::FetchTarget::AttachCdp {
                            expected_origin: expected_attach_origin,
                        },
                    )
                } else {
                    let u = target_urls[0].clone();
                    (u.clone(), fetch::FetchTarget::Navigate(u))
                };
                let mut res = fetch::fetch_target(&ctx, target, &opts)
                    .await
                    .map_err(CliError::from_fetch)?;

                if jsonl {
                    let item = BatchItemResult::from_result(&display_url, Ok(res), metadata_only);
                    if let Some(ref path) = output {
                        let encoded = serde_json::to_string(&item)
                            .map_err(|e| CliError::runtime("serialization_error", e))?;
                        write_cli_output_file(
                            path,
                            format!("{encoded}\n").as_bytes(),
                            ctx.is_authenticated(),
                        )?;
                    } else {
                        return match batch_jsonl_stdout()
                            .and_then(|mut stdout| write_batch_jsonl(&mut stdout, &item))
                        {
                            Ok(()) => Ok(ExitCode::SUCCESS),
                            Err(error) => batch_jsonl_io_error(error),
                        };
                    }
                } else if json {
                    let encoded = if metadata_only {
                        serde_json::to_string(&FetchMetadataOutput::from(&res))
                    } else {
                        serde_json::to_string(&res)
                    }
                    .map_err(|e| CliError::runtime("serialization_error", e))?;

                    if let Some(ref path) = output {
                        write_cli_output_file(
                            path,
                            format!("{encoded}\n").as_bytes(),
                            ctx.is_authenticated(),
                        )?;
                    } else {
                        println!("{}", encoded);
                    }
                } else {
                    if metadata_only {
                        (res.content, res.truncated, res.next_offset) = plain_manifest(
                            &mut res.title,
                            res.content_type.as_deref(),
                            &res.resources,
                            opts.extract.scope,
                            manifest_offset,
                            opts.extract.max_bytes,
                        );
                        res.content_bytes = res.content.len();
                    }
                    if !quiet {
                        use std::fmt::Write as _;
                        let mut block = String::new();
                        for cue in
                            fetch_stderr_cues(&res, &opts, ctx.is_authenticated(), metadata_only)
                        {
                            writeln!(block, "{cue}").unwrap();
                        }
                        if let Some(warning) = &res.warning {
                            writeln!(block, "Warning: {}", warning).unwrap();
                        }
                        if metadata_only {
                            writeln!(
                                block,
                                "Bytes: {} | Truncated: {}",
                                res.content_bytes, res.truncated
                            )
                            .unwrap();
                        }
                        if let Some(next_offset) = res.next_offset {
                            writeln!(block, "Next-Offset: {}", next_offset).unwrap();
                            if default_page {
                                writeln!(block, "32 KiB limit. Continue with --offset {next_offset}, select --section or --focus, or pass --max-bytes <N> or --scope full.").unwrap();
                            }
                        }
                        if res.cached {
                            writeln!(
                                block,
                                "Status: {} | Strategy: {} | Cached: true | Time: {}ms\n",
                                res.status_code, res.strategy, res.timing_ms
                            )
                            .unwrap();
                        } else {
                            writeln!(
                                block,
                                "Status: {} | Strategy: {} | Time: {}ms\n",
                                res.status_code, res.strategy, res.timing_ms
                            )
                            .unwrap();
                        }
                        eprint!("{block}");
                    }
                    if let Some(ref path) = output {
                        write_cli_output_file(
                            path,
                            res.content.as_bytes(),
                            ctx.is_authenticated(),
                        )?;
                    } else {
                        print!("{}", res.content);
                    }
                }
                return Ok(ExitCode::SUCCESS);
            }

            let concurrency = concurrency.as_usize();
            let default_budget = opts.extract.max_bytes.is_none()
                && (jsonl || !json)
                && opts.extract.scope != pleb::extract::ExtractionScope::Full;
            let mut count = Some(target_urls.len());
            let mut stdin_requests = None;
            if stream_stdin {
                let mut streaming = opts.clone();
                if default_budget {
                    streaming.extract.max_bytes = Some(BATCH_BYTES / 4 - 512);
                }
                let source = fetch::batch_stdin_requests(streaming, metadata_only)
                    .map_err(|e| CliError::runtime("io_error", e))?;
                let (source, size) = if default_budget {
                    match source.preview_stdin().await {
                        Ok(result) => result,
                        Err(e) => return batch_jsonl_io_error(e),
                    }
                } else {
                    (source, None)
                };
                stdin_requests = Some(source);
                count = size;
            }
            let capped = default_budget
                && (count.is_none_or(|n| n > 1)
                    || (!jsonl
                        && !metadata_only
                        && opts.extract.focus.is_none()
                        && opts.extract.sections.is_empty()
                        && !opts.extract.outline));
            let share = BATCH_BYTES / count.unwrap_or(4).max(1);
            if capped {
                opts.extract.max_bytes =
                    Some(share.saturating_sub(if jsonl { 512 } else { 160 }).max(1));
            }
            if let Some(fetch::BatchRequestSource::List(items)) = &mut stdin_requests {
                for item in items.as_mut_slice() {
                    item.fetch.extract.max_bytes = opts.extract.max_bytes;
                }
            }
            let (format, scope) = (opts.extract.format, opts.extract.scope);
            let source = opts.source;
            let entry_limit = opts.extract.max_entries;
            let manifest_limit = opts.extract.max_bytes;
            let batch_opts = BatchFetchOptions {
                fetch: opts,
                concurrency,
                metadata_only,
            };
            let batch_is_authenticated = ctx.is_authenticated();
            let ctx = Arc::new(ctx);
            if jsonl {
                let mut stdout = match batch_jsonl_stdout() {
                    Ok(stdout) => stdout,
                    Err(error) => return batch_jsonl_io_error(error),
                };
                let mut remaining = BATCH_BYTES;
                let mut emitted = 0usize;
                let mut warned_budget = false;
                let completed = |index, item: &BatchItemResult, outstanding: usize| {
                    if !capped {
                        return write_batch_jsonl(&mut stdout, item);
                    }
                    // Reserve a worst-case compact record for queued and in-flight
                    // requests, and at least the first 128 arrivals on open pipes.
                    const FRAME: usize = 64;
                    let record = if remaining > 0 {
                        let limit = if count.is_none() {
                            let reserve = outstanding
                                .max(127usize.saturating_sub(emitted))
                                .min(remaining.saturating_sub(FRAME) / FRAME);
                            let spare = remaining.saturating_sub((reserve + 1) * FRAME);
                            FRAME + spare / (outstanding + 1).max(4)
                        } else {
                            share.max(FRAME)
                        };
                        bounded_jsonl(
                            index,
                            item,
                            limit.min(remaining),
                            format == OutputFormat::Markdown,
                        )?
                    } else {
                        Vec::new()
                    };
                    let record = if record.is_empty() {
                        remaining = 0;
                        if !warned_budget {
                            warned_budget = true;
                            eprintln!(
                                "warning: 32 KiB JSONL content budget reached after {emitted} records; emitting compact omitted stubs for remaining items. Pass --max-bytes for per-URL limits."
                            );
                        }
                        jsonl_omission_record(index, item)?
                    } else {
                        remaining = remaining.saturating_sub(record.len());
                        record
                    };
                    emitted += 1;
                    stdout.write_all(&record)?;
                    stdout.flush()
                };
                let requests = stdin_requests.unwrap_or_else(|| {
                    fetch::BatchRequestSource::from_requests(batch_opts.requests(target_urls))
                });
                let result =
                    fetch::fetch_batch_stream_with_pending(ctx, requests, concurrency, completed)
                        .await;
                return match result {
                    Ok(summary) if summary.total == 0 => {
                        Err(CliError::invalid_input("no URLs provided on stdin"))
                    }
                    Ok(summary) => Ok(ExitCode::from(summary.exit_code())),
                    Err(error) => batch_jsonl_io_error(error),
                };
            }
            let mut results = fetch::fetch_batch(ctx, target_urls, batch_opts, |_, _| {}).await;

            results.sort_by_key(|(idx, _)| *idx);
            let mut ordered: Vec<BatchItemResult> =
                results.into_iter().map(|(_, item)| item).collect();
            let exit_code = fetch::batch_exit_code(&ordered);

            if json {
                let encoded = serde_json::to_string(&ordered)
                    .map_err(|e| CliError::runtime("serialization_error", e))?;
                println!("{encoded}");
            } else {
                let total = ordered.len();
                let mut printed_any = false;
                for (i, item) in ordered.iter_mut().enumerate() {
                    match item {
                        BatchItemResult::Success(s) => {
                            if metadata_only {
                                let (page, truncated, next) = plain_manifest(
                                    &mut s.title,
                                    s.content_type.as_deref(),
                                    &s.resources,
                                    scope,
                                    manifest_offset,
                                    manifest_limit,
                                );
                                s.content_bytes = page.len();
                                s.content = Some(page);
                                s.next_offset = next;
                                s.truncated = truncated;
                                s.slice_origin = pleb::extract::SliceOrigin {
                                    start_offset: manifest_offset,
                                    prefix_bytes: 0,
                                    source_bytes: s.content_bytes,
                                };
                            }
                            if !quiet {
                                let target = if batch_is_authenticated {
                                    fetch::sanitize_diagnostic_origin(&s.url)
                                } else {
                                    fetch::diagnostic_path(&s.url)
                                };
                                if let Some(cue) = markdown_source_cue(source, &s.strategy) {
                                    eprintln!("[{target}] {cue}");
                                }
                                if s.feed_ends.is_some() {
                                    if let Some(cue) =
                                        feed_cue(s.content_bytes, s.truncated, entry_limit)
                                    {
                                        eprintln!("[{target}] {cue}");
                                    }
                                }
                                if let Some(ref warning) = s.warning {
                                    eprintln!("warning [{target}]: {warning}");
                                }
                            }
                            let cue = pleb::extract::format_ui_gates_cue_with_details(
                                &s.ui_gates,
                                InDomRescue::for_document(
                                    format,
                                    scope,
                                    !matches!(s.strategy.as_str(), "cef" | "cdp" | "cdp_attach"),
                                ),
                                Surface::CliFetch,
                                !batch_is_authenticated,
                            );
                            let render = |row: &fetch::BatchItemSuccess| {
                                let mut body = format!(
                                    "> Status: {} | Strategy: {} | Bytes: {} | Cached: {}",
                                    row.status_code, row.strategy, row.content_bytes, row.cached
                                );
                                if let Some(offset) = row.next_offset {
                                    use std::fmt::Write as _;
                                    write!(body, " | Next-Offset: {offset}").unwrap();
                                }
                                if row.truncated {
                                    body.push_str(" | Truncated: true");
                                }
                                if let Some(cue) = &cue {
                                    body.push_str(" | ");
                                    body.push_str(cue);
                                }
                                body.push_str("\n\n");
                                body.push_str(row.content.as_deref().unwrap_or(""));
                                format_page_section(
                                    i + 1,
                                    total,
                                    row.title.as_deref(),
                                    &row.final_url,
                                    &body,
                                )
                            };
                            let mut page = render(s);
                            let budget = share.saturating_sub(usize::from(printed_any));
                            if capped && page.len() > budget {
                                let mut short = s.clone();
                                let framing = page.len().saturating_sub(s.content_bytes)
                                    + " | Truncated: true | Next-Offset: ".len()
                                    + usize::MAX.to_string().len();
                                short.limit_content(
                                    budget.saturating_sub(framing),
                                    format == OutputFormat::Markdown,
                                );
                                page = render(&short);
                                if page.len() > budget {
                                    page = format!(
                                        "[{}/{}] [... truncated; fetch this URL separately]\n",
                                        i + 1,
                                        total
                                    );
                                }
                                if page.len() > budget {
                                    return Err(CliError::invalid_input(
                                        "32 KiB batch budget exhausted; pass --max-bytes per URL",
                                    ));
                                }
                            }
                            if printed_any {
                                println!();
                            }
                            print!("{page}");
                            printed_any = true;
                        }
                        BatchItemResult::Failure(f) => {
                            eprintln!(
                                "error [{}]: {}",
                                f.url,
                                plain_error_message(&f.error, f.exit_code, f.block_reason)
                            );
                        }
                    }
                }
            }

            Ok(ExitCode::from(exit_code))
        }
        Command::Extract {
            command_line:
                ExtractCommandLine {
                    input,
                    output,
                    max_input_bytes,
                    max_entries,
                },
            arguments,
        } => {
            let mut plan = arguments
                .validate()
                .map_err(|error| CliError::invalid_argument(error, Surface::CliExtract))?;
            if plan.metadata_only && !(json || plan.resource_manifest) {
                return Err(CliError::invalid_input(
                    "--metadata-only requires --json or --resources manifest",
                ));
            }
            plan.options.max_entries = max_entries.map(|n| n.as_usize());
            let max_input_bytes = max_input_bytes.as_usize();
            let parsed_url = plan.base_url();
            // One byte past the limit detects oversized input.
            let read_limit = max_input_bytes.saturating_add(1);
            let raw_bytes = match input.as_deref() {
                None => read_bounded_stdin(read_limit)?,
                Some(p) if p == std::path::Path::new("-") => read_bounded_stdin(read_limit)?,
                Some(path) => {
                    let file =
                        std::fs::File::open(path).map_err(|e| CliError::runtime("io_error", e))?;
                    let mut buf = Vec::new();
                    file.take(read_limit as u64)
                        .read_to_end(&mut buf)
                        .map_err(|e| CliError::runtime("io_error", e))?;
                    buf
                }
            };
            if raw_bytes.len() > max_input_bytes {
                return Err(CliError::response_too_large(format!(
                    "input exceeded {max_input_bytes} byte limit"
                )));
            }

            let input_ext = input
                .as_deref()
                .and_then(|p| (p != Path::new("-")).then(|| p.extension().and_then(|e| e.to_str())))
                .flatten()
                .map(|s| s.to_ascii_lowercase());
            let initial_content_type = plan.content_type.clone().unwrap_or_else(|| {
                fetch::infer_offline_content_type(input_ext.as_deref(), parsed_url.path())
                    .to_string()
            });

            let start = std::time::Instant::now();
            let metadata_only = plan.metadata_only;
            let manifest_offset = if metadata_only && !json {
                std::mem::take(&mut plan.options.offset)
            } else {
                0
            };
            let extract_opts = &plan.options;

            let offline = fetch::extract_offline_bytes(
                &raw_bytes,
                &parsed_url,
                initial_content_type,
                extract_opts,
                plan.resource_manifest,
                plan.tool_manifest,
                config.pdf_worker_executable.as_deref(),
            )
            .await
            .map_err(|err| match err {
                fetch::OfflineExtractError::UnsupportedContent(message) => CliError {
                    message,
                    kind: "unsupported_content_type",
                    hint: None,
                    block_reason: None,
                    exit_code: 5,
                },
                fetch::OfflineExtractError::Extract(e) => CliError::runtime("extract_error", e),
            })?;
            let fetch::OfflineExtractResult {
                document: mut doc,
                content_type,
                content_outcome,
                acquired_sha256,
            } = offline;
            let timing_ms = start.elapsed().as_millis() as u64;
            if metadata_only && !json {
                (doc.content, doc.truncated, doc.next_offset) = plain_manifest(
                    &mut doc.title,
                    Some(&content_type),
                    &doc.resources,
                    extract_opts.scope,
                    manifest_offset,
                    extract_opts.max_bytes,
                );
            }
            let content_bytes = doc.content.len();

            if json {
                let payload = ExtractOutput {
                    url: plan.url.as_ref().map(url::Url::as_str),
                    content_type: &content_type,
                    title: doc.title.as_deref(),
                    author: doc.author.as_deref(),
                    published_date: doc.published_date.as_deref(),
                    content: (!metadata_only).then_some(doc.content.as_str()),
                    content_bytes,
                    content_outcome,
                    acquired_sha256: &acquired_sha256,
                    truncated: doc.truncated,
                    next_offset: doc.next_offset,
                    timing_ms,
                    warning: doc.warning.as_deref(),
                    resources: &doc.resources,
                    sections: &doc.section_matches,
                    tools: &doc.tools,
                    ui_gates: &doc.ui_gates,
                };
                let encoded = serde_json::to_string(&payload)
                    .map_err(|e| CliError::runtime("serialization_error", e))?;
                if let Some(ref path) = output {
                    write_file_atomic(path, format!("{encoded}\n").as_bytes())
                        .map_err(|e| CliError::runtime("io_error", e))?;
                } else {
                    println!("{encoded}");
                }
            } else {
                if !quiet {
                    use std::fmt::Write as _;
                    let mut block = String::new();
                    if let Some(title) = doc.title.as_ref().filter(|_| !metadata_only) {
                        writeln!(block, "Title: {title}").unwrap();
                    }
                    if let Some(provenance) = pleb::extract::format_provenance_line(
                        doc.published_date.as_deref(),
                        doc.author.as_deref(),
                    ) {
                        writeln!(block, "{provenance}").unwrap();
                    }
                    if !metadata_only {
                        if let Some(cue) = extract_opts.sections_cue(
                            doc.pre_slice_sections.as_ref(),
                            &doc.content,
                            Surface::CliExtract,
                        ) {
                            writeln!(block, "{cue}").unwrap();
                        }
                    }
                    if !plan.resource_manifest {
                        if let Some(cue) =
                            fetch::format_resource_cue(&doc.resources, Surface::CliExtract)
                        {
                            writeln!(block, "{cue}").unwrap();
                        }
                    }
                    if !plan.tool_manifest {
                        if let Some(cue) =
                            pleb::extract::format_webmcp_cue(&doc.tools, Surface::CliExtract)
                        {
                            writeln!(block, "{cue}").unwrap();
                        }
                    }
                    if let Some(cue) = pleb::extract::format_ui_gates_cue(
                        &doc.ui_gates,
                        InDomRescue::for_document(extract_opts.format, extract_opts.scope, false),
                        Surface::CliExtract,
                    ) {
                        writeln!(block, "{cue}").unwrap();
                    }
                    if doc.feed_ends.is_some() {
                        if let Some(cue) =
                            feed_cue(content_bytes, doc.truncated, extract_opts.max_entries)
                        {
                            writeln!(block, "{cue}").unwrap();
                        }
                    }
                    if let Some(ref warning) = doc.warning {
                        writeln!(block, "Warning: {warning}").unwrap();
                    }
                    if metadata_only {
                        writeln!(block, "Truncated: {}", doc.truncated).unwrap();
                    }
                    if let Some(next_offset) = doc.next_offset {
                        writeln!(block, "Next-Offset: {next_offset}").unwrap();
                    }
                    writeln!(block, "Bytes: {content_bytes} | Time: {timing_ms}ms\n").unwrap();
                    eprint!("{block}");
                }
                if let Some(ref path) = output {
                    write_file_atomic(path, doc.content.as_bytes())
                        .map_err(|e| CliError::runtime("io_error", e))?;
                } else {
                    print!("{}", doc.content);
                }
            }

            Ok(ExitCode::SUCCESS)
        }
        Command::Search { arguments, .. } => {
            let SearchPlan {
                query,
                options: opts,
                urls_only,
            } = arguments.plan();
            let ctx =
                RuntimeContext::new(config).map_err(|e| CliError::runtime("context_error", e))?;
            let response = search::search(&ctx, &query, &opts)
                .await
                .map_err(|e| CliError::runtime("search_error", e))?;
            let effective_limit = opts.limit.as_usize();
            if urls_only {
                if !quiet {
                    eprintln!(
                        "{}",
                        search::format_search_status_line(&response, effective_limit)
                    );
                }
                if !response.results.is_empty() {
                    println!("{}", search::format_urls_only(&response));
                }
            } else if json {
                print_json(&response)?;
            } else {
                if !quiet {
                    eprintln!(
                        "{}\n",
                        search::format_search_status_line(&response, effective_limit)
                    );
                }
                println!("{}", search::format_results(&response));
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Auth {
            action: AuthAction::Setup,
        } => run_auth_setup(config, json).await,
        Command::Auth { .. } => {
            unreachable!("sync auth commands are dispatched before runtime startup")
        }
        Command::Crawl {
            arguments,
            storage:
                StorageStateArguments {
                    storage_state,
                    cookie_domain,
                },
            ..
        } => {
            if storage_state.is_some() != cookie_domain.is_some() {
                return Err(CliError::invalid_input(
                    "--storage-state and --cookie-domain must be provided together",
                ));
            }
            let CrawlPlan { url, options } = arguments.plan();
            let ctx = if let (Some(ss_path), Some(cd_host)) = (storage_state, cookie_domain) {
                preflight_authenticated_context(
                    config,
                    &ss_path,
                    &cd_host,
                    std::slice::from_ref(&url),
                    false,
                    None,
                )?
            } else {
                RuntimeContext::new(config).map_err(|e| CliError::runtime("context_error", e))?
            };
            let result = crawl::crawl(&ctx, &url, options).await.map_err(|e| {
                match e.downcast::<FetchError>() {
                    Ok(fetch_err) => CliError::from_fetch(fetch_err),
                    Err(other) => {
                        if ctx.is_authenticated() {
                            CliError::runtime(
                                "crawl_error",
                                anyhow::anyhow!("authenticated crawl failed"),
                            )
                        } else {
                            CliError::runtime("crawl_error", other)
                        }
                    }
                }
            })?;
            if json {
                print_json(&result)?;
            } else {
                let host = crawl::url_host_or_raw(&url);
                if !quiet {
                    eprintln!(
                        "Crawled {} pages in {:.1}s\n",
                        result.pages.len(),
                        result.timing_ms as f64 / 1000.0
                    );
                }
                print!("{}", crawl::format_crawl_output(&result, &host));
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Map { arguments, .. } => {
            let MapPlan { url, options } = arguments.plan();
            let ctx =
                RuntimeContext::new(config).map_err(|e| CliError::runtime("context_error", e))?;
            let result = crawl::map(&ctx, &url, options).await.map_err(|e| {
                match e.downcast::<FetchError>() {
                    Ok(fetch_err) => CliError::from_fetch(fetch_err),
                    Err(other) => CliError::runtime("map_error", other),
                }
            })?;
            if json {
                print_json(&result)?;
            } else {
                let host = crawl::url_host_or_raw(&url);
                if !quiet {
                    eprintln!(
                        "Found {} URLs in {:.1}s\n",
                        result.urls.len(),
                        result.timing_ms as f64 / 1000.0
                    );
                }
                print!("{}", crawl::format_map_output(&result, &host));
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn write_contract_catalog(
    mut writer: impl Write,
    operation: SchemaOperation,
) -> Result<(), CliError> {
    serde_json::to_writer_pretty(&mut writer, &contract_catalog(operation))
        .map_err(|err| CliError::runtime("io_error", err))?;
    writer
        .write_all(b"\n")
        .and_then(|()| writer.flush())
        .map_err(|err| CliError::runtime("io_error", err))
}

fn print_json<T: Serialize>(value: &T) -> Result<(), CliError> {
    let encoded =
        serde_json::to_string(value).map_err(|e| CliError::runtime("serialization_error", e))?;
    println!("{encoded}");
    Ok(())
}

fn print_daemon_status(status: &DaemonStatusJson) {
    if !status.supported {
        println!("Transport daemon: unsupported on this OS");
    } else if status.running {
        println!(
            "Transport daemon: running (pid {}, {} active, {} slot(s), {} CEF warm)",
            status.pid.unwrap_or(0),
            status.active_requests,
            status.cronet_slots,
            status.cef_renderers_alive
        );
    } else {
        println!("Transport daemon: stopped");
    }
}

const MAX_SECRET_INPUT_BYTES: usize = 4096;

fn validate_secret_input(
    provider: CredentialProvider,
    raw: &mut [u8],
) -> Result<SecretString, CliError> {
    if raw.len() > MAX_SECRET_INPUT_BYTES {
        auth::zeroize_bytes(raw);
        return Err(CliError::invalid_input(
            "credential input exceeds 4096-byte limit",
        ));
    }
    let result = match std::str::from_utf8(raw) {
        Ok(text) => {
            let trimmed = text.trim();
            let allow_json_ws = provider == CredentialProvider::WebBotAuthJwk;
            let has_disallowed_byte = trimmed.bytes().any(|b| {
                !b.is_ascii()
                    || (b.is_ascii_control()
                        && !(allow_json_ws && matches!(b, b'\n' | b'\r' | b'\t')))
            });
            if trimmed.is_empty() {
                Err(CliError::invalid_input("credential cannot be empty"))
            } else if has_disallowed_byte {
                Err(CliError::invalid_input(if allow_json_ws {
                    "credential must contain printable ASCII or JSON whitespace only"
                } else {
                    "credential must be a single line of printable ASCII characters"
                }))
            } else {
                Ok(SecretString::new(trimmed.to_string()))
            }
        }
        Err(_) => Err(CliError::invalid_input(
            "credential must be printable ASCII",
        )),
    };
    auth::zeroize_bytes(raw);
    result
}

fn read_secret_from_stdin(provider: CredentialProvider) -> Result<SecretString, CliError> {
    let mut buf = Vec::new();
    let mut limited = std::io::stdin().take((MAX_SECRET_INPUT_BYTES + 1) as u64);
    if let Err(err) = limited.read_to_end(&mut buf) {
        auth::zeroize_bytes(&mut buf);
        return Err(CliError::runtime("io_error", err));
    }
    validate_secret_input(provider, &mut buf)
}

fn read_secret_from_tty(provider: CredentialProvider) -> Result<SecretString, CliError> {
    let mut buf = read_hidden_tty_line(&format!(
        "Enter {} ({}): ",
        provider.as_str(),
        provider.env_var()
    ))?;
    validate_secret_input(provider, &mut buf)
}

/// Reads one line from the controlling terminal with echo disabled. The caller owns zeroizing
/// the returned bytes.
#[cfg(unix)]
fn read_hidden_tty_line(prompt: &str) -> Result<Vec<u8>, CliError> {
    use std::fs::OpenOptions;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::AtomicBool;

    static TTY_INTERRUPTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn handle_tty_interrupt(_sig: libc::c_int) {
        TTY_INTERRUPTED.store(true, Ordering::SeqCst);
    }

    struct EchoGuard {
        fd: libc::c_int,
        orig_termios: libc::termios,
        prev_sigint: libc::sigaction,
        prev_sigterm: libc::sigaction,
    }

    impl Drop for EchoGuard {
        fn drop(&mut self) {
            unsafe {
                libc::tcsetattr(self.fd, libc::TCSAFLUSH, &self.orig_termios);
                libc::sigaction(libc::SIGINT, &self.prev_sigint, std::ptr::null_mut());
                libc::sigaction(libc::SIGTERM, &self.prev_sigterm, std::ptr::null_mut());
            }
            let _ = writeln!(std::io::stderr());
        }
    }

    if !std::io::stdin().is_terminal() {
        return Err(CliError::invalid_input(
            "stdin is not a terminal; pass --stdin to read a credential from a pipe",
        ));
    }

    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open("/dev/tty")
        .map_err(|e| CliError::runtime("io_error", e))?;
    let fd = tty.as_raw_fd();

    let mut orig_termios: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd, &mut orig_termios) } != 0 {
        return Err(CliError::runtime(
            "io_error",
            std::io::Error::last_os_error(),
        ));
    }

    TTY_INTERRUPTED.store(false, Ordering::SeqCst);

    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = handle_tty_interrupt as *const () as libc::sighandler_t;
    sa.sa_flags = 0; // Explicitly omit SA_RESTART so Ctrl-C interrupts read() with EINTR.
    unsafe {
        libc::sigemptyset(&mut sa.sa_mask);
    }

    let mut prev_sigint: libc::sigaction = unsafe { std::mem::zeroed() };
    if unsafe { libc::sigaction(libc::SIGINT, &sa, &mut prev_sigint) } != 0 {
        return Err(CliError::runtime(
            "io_error",
            std::io::Error::last_os_error(),
        ));
    }

    let mut prev_sigterm: libc::sigaction = unsafe { std::mem::zeroed() };
    if unsafe { libc::sigaction(libc::SIGTERM, &sa, &mut prev_sigterm) } != 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::sigaction(libc::SIGINT, &prev_sigint, std::ptr::null_mut());
        }
        return Err(CliError::runtime("io_error", err));
    }

    let mut noecho = orig_termios;
    noecho.c_lflag &= !(libc::ECHO | libc::ECHONL);
    if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &noecho) } != 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::sigaction(libc::SIGINT, &prev_sigint, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &prev_sigterm, std::ptr::null_mut());
        }
        return Err(CliError::runtime("io_error", err));
    }

    let guard = EchoGuard {
        fd,
        orig_termios,
        prev_sigint,
        prev_sigterm,
    };

    eprint!("{prompt}");
    let _ = std::io::stderr().flush();

    let mut buf = Vec::new();
    let mut byte = 0u8;
    loop {
        let n = unsafe { libc::read(fd, (&mut byte as *mut u8).cast::<libc::c_void>(), 1) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) || TTY_INTERRUPTED.load(Ordering::SeqCst) {
                auth::zeroize_bytes(&mut buf);
                drop(guard);
                return Err(CliError {
                    message: "interrupted".to_string(),
                    kind: "interrupted",
                    hint: None,
                    block_reason: None,
                    exit_code: 130,
                });
            }
            auth::zeroize_bytes(&mut buf);
            drop(guard);
            return Err(CliError::runtime("io_error", err));
        }
        if n == 0 || byte == b'\n' {
            break;
        }
        buf.push(byte);
        if buf.len() > MAX_SECRET_INPUT_BYTES {
            break;
        }
    }

    drop(guard);
    if TTY_INTERRUPTED.load(Ordering::SeqCst) {
        auth::zeroize_bytes(&mut buf);
        return Err(CliError {
            message: "interrupted".to_string(),
            kind: "interrupted",
            hint: None,
            block_reason: None,
            exit_code: 130,
        });
    }

    Ok(buf)
}

#[cfg(not(unix))]
fn read_hidden_tty_line(_prompt: &str) -> Result<Vec<u8>, CliError> {
    if !std::io::stdin().is_terminal() {
        return Err(CliError::invalid_input(
            "stdin is not a terminal; pass --stdin to read a credential from a pipe",
        ));
    }
    Err(CliError::invalid_input(
        "interactive TTY credential prompts are only supported on Unix; pass --stdin",
    ))
}

fn credential_source_label(source: CredentialSource) -> &'static str {
    match source {
        CredentialSource::Environment => "environment",
        CredentialSource::Bundle => "PLEB_CREDENTIALS bundle",
        CredentialSource::Keychain => "keychain",
        CredentialSource::File => "file",
    }
}

fn build_cdp_status(config: &RuntimeConfig, access: auth::CdpAccessStatus) -> CdpStatusJson {
    let configured = config.cdp_url.is_some();
    let url = config
        .cdp_url
        .as_deref()
        .map(cdp::sanitize_cdp_url_for_display);
    let proxy_blocked = configured && config.proxy.is_some();
    let status_error = if let Some(raw) = config.cdp_url.as_deref() {
        if let Err(err) = cdp::validate_cdp_url(raw) {
            Some(err.to_string())
        } else if config.proxy.is_some() {
            Some("CDP renderer disabled while --proxy / PLEB_PROXY is active".to_string())
        } else {
            access.status_error.clone()
        }
    } else {
        access.status_error.clone()
    };
    CdpStatusJson {
        configured,
        url,
        prefer_cdp: config.prefer_cdp,
        proxy_blocked,
        access,
        status_error,
    }
}

fn print_cdp_status(status: &CdpStatusJson) {
    if !status.configured {
        println!("CDP renderer: not configured");
    } else {
        let mut line = format!(
            "CDP renderer: {} (prefer_cdp: {})",
            status.url.as_deref().unwrap_or("[invalid-cdp-url]"),
            status.prefer_cdp
        );
        if status.proxy_blocked {
            line.push_str(" [blocked by proxy]");
        }
        if status.access.configured {
            if let Some(ref host) = status.access.access_host {
                line.push_str(&format!(" | access_host: {host}"));
            }
        }
        if let Some(ref err) = status.status_error {
            line.push_str(&format!(" | error: {err}"));
        }
        println!("{line}");
    }
}

fn format_agent_identity_summary(status: &auth::AgentIdentityStatus) -> String {
    let mode = if !status.web_bot_auth_enabled {
        "disabled (--no-web-bot-auth)"
    } else if status.jwk_configured && status.agent_configured {
        "configured"
    } else if status.jwk_configured || status.agent_configured {
        "incomplete"
    } else {
        "not configured"
    };
    let mut summary = mode.to_string();
    if let Some(ref keyid) = status.keyid {
        summary.push_str(&format!(" (keyid: {keyid})"));
    }
    if let Some(ref err) = status.status_error {
        summary.push_str(&format!(" | error: {err}"));
    }
    summary
}

fn format_cdp_access_summary(status: &auth::CdpAccessStatus) -> String {
    let mut summary = if status.configured {
        match status.access_host.as_deref() {
            Some(host) => format!("configured (host: {host})"),
            None => "configured".to_string(),
        }
    } else if status.client_id_configured
        || status.client_secret_configured
        || status.host_configured
    {
        "incomplete".to_string()
    } else {
        "not configured".to_string()
    };
    if let Some(ref err) = status.status_error {
        summary.push_str(&format!(" | error: {err}"));
    }
    summary
}

/// Walks the user through each search provider: where to get a key, a hidden prompt, storage,
/// and one verification query.
async fn run_auth_setup(config: RuntimeConfig, json: bool) -> Result<ExitCode, CliError> {
    if !std::io::stdin().is_terminal() {
        return Err(CliError::invalid_input(
            "pleb auth setup needs an interactive terminal; pipe each key into `pleb auth set <provider> --stdin` instead",
        ));
    }
    let state_dir = config.state_dir.clone();
    let configured = auth::resolve_credentials(&state_dir, CredentialProvider::SEARCH_PROVIDERS)
        .map_err(|e| CliError::runtime("auth_error", e))?;
    let ctx = RuntimeContext::new(config).map_err(|e| CliError::runtime("context_error", e))?;
    eprintln!(
        "Search provider setup. Without any key, pleb searches DuckDuckGo. Keys are read without echo; press Enter to skip a provider."
    );
    let mut stored = Vec::new();
    let mut verified = Vec::new();
    let mut failed = Vec::new();
    for &provider in CredentialProvider::SEARCH_PROVIDERS {
        let guide = search::provider_guide(provider).expect("search providers have a guide");
        eprintln!(
            "\n{}: {}\n  {}: {}",
            provider.as_str(),
            guide.role,
            guide.obtain_label,
            guide.obtain_url
        );
        if let Some(existing) = configured.get(&provider) {
            eprintln!(
                "  Already configured ({}); skipping. Replace it with `pleb auth set {}`.",
                credential_source_label(existing.source),
                provider.as_str()
            );
            continue;
        }
        let mut buf = read_hidden_tty_line(&format!(
            "  Enter {} ({}), or press Enter to skip: ",
            provider.as_str(),
            provider.env_var()
        ))?;
        if buf.trim_ascii().is_empty() {
            auth::zeroize_bytes(&mut buf);
            eprintln!("  Skipped.");
            continue;
        }
        let secret = validate_secret_input(provider, &mut buf)?;
        let source = auth::set_credential(
            &state_dir,
            provider,
            secret.as_str(),
            auth::CredentialStorage::Auto,
        )
        .map_err(|e| CliError::runtime("auth_error", e))?;
        drop(secret);
        search::clear_provider_cooldown(&state_dir, provider)
            .map_err(|e| CliError::runtime("auth_error", e))?;
        stored.push(provider.as_str());
        eprintln!(
            "  Stored ({}). Verifying with one query...",
            credential_source_label(source)
        );
        match search::verify_provider(&ctx, provider).await {
            Ok(count) => {
                verified.push(provider.as_str());
                eprintln!("  Verified: the test query returned {count} result(s).");
            }
            Err(err) => {
                failed.push(provider.as_str());
                eprintln!(
                    "  Verification failed: {err:#}\n  The key stays stored; correct it with `pleb auth set {0}` or delete it with `pleb auth remove {0}`.",
                    provider.as_str()
                );
            }
        }
    }
    eprintln!(
        "\nAgents in a local sandbox should call the pleb MCP tools, which read these keys outside the sandbox. For containers and cloud agents, `pleb auth export` packs the keys into one {} secret.",
        auth::bundle::BUNDLE_ENV
    );
    if json {
        print_json(&serde_json::json!({
            "stored": stored,
            "verified": verified,
            "verification_failed": failed,
        }))?;
    }
    if failed.is_empty() {
        Ok(ExitCode::SUCCESS)
    } else {
        Err(CliError::runtime(
            "auth_error",
            format!("verification failed for: {}", failed.join(", ")),
        ))
    }
}

fn print_auth_statuses(statuses: &AuthStatusJson) {
    for (provider, status) in &statuses.search_providers {
        let mut line = if status.configured {
            let source = status
                .source
                .map(credential_source_label)
                .unwrap_or("configured");
            format!("{provider}: configured ({source})")
        } else {
            format!("{provider}: not configured")
        };
        if status.month_requests > 0 {
            line.push_str(&format!(" | month_requests: {}", status.month_requests));
        }
        if status.cooldown_remaining_secs > 0 {
            line.push_str(&format!(" | cooldown: {}s", status.cooldown_remaining_secs));
        }
        if let Some(code) = status.last_error_status {
            line.push_str(&format!(" | last_error: HTTP {code}"));
        }
        println!("{line}");
    }
    println!(
        "web-bot-auth: {}",
        format_agent_identity_summary(&statuses.agent_identity)
    );
    println!(
        "cdp-access: {}",
        format_cdp_access_summary(&statuses.cdp_access)
    );
}

#[derive(Serialize)]
struct SkillInstallEntry {
    path: String,
    status: &'static str,
}

fn resolve_home_dir() -> Result<PathBuf, CliError> {
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty());
    #[cfg(windows)]
    let home = home.or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()));
    home.map(PathBuf::from).ok_or_else(|| {
        CliError::runtime(
            "skill_error",
            "cannot determine home directory (HOME is unset); pass --dir <PATH>",
        )
    })
}

fn resolve_codex_skill_target() -> Result<PathBuf, CliError> {
    let base = match std::env::var_os("CODEX_HOME").filter(|value| !value.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => resolve_home_dir()?.join(".codex"),
    };
    Ok(base.join("skills/pleb"))
}

fn resolve_setup_skill_targets(target: setup::SetupTarget) -> Result<Vec<PathBuf>, CliError> {
    match target {
        setup::SetupTarget::All => resolve_skill_install_targets(None),
        setup::SetupTarget::Claude => Ok(vec![resolve_home_dir()?.join(".claude/skills/pleb")]),
        setup::SetupTarget::Codex => Ok(vec![resolve_codex_skill_target()?]),
    }
}

fn print_setup_report(report: &setup::SetupReport, cef_probe: &RendererProbe) {
    println!("pleb setup (binary: {})", report.pleb_binary);
    for entry in &report.results {
        let mut line = format!("  {}: {}", entry.target, entry.status);
        if let Some(ref detail) = entry.detail {
            line.push_str(&format!(" ({detail})"));
        }
        if entry.status == "planned" || entry.status == "not_found" {
            line.push_str(&format!(" -> {}", entry.command));
        }
        println!("{line}");
    }
    for skill in &report.skills {
        println!("  skill ({}): {}", skill.status, skill.path);
    }
    if let Some(ref hook) = report.hook {
        let mut line = format!(
            "  claude hook ({}, mode={}): {}",
            hook.status, hook.mode, hook.settings_path
        );
        if let Some(ref detail) = hook.detail {
            line.push_str(&format!(" ({detail})"));
        }
        println!("{line}");
    }
    println!(
        "  Cronet TLS: {}",
        if cfg!(feature = "cronet") {
            "enabled (Chromium 154)"
        } else {
            "disabled (reqwest fallback — build with --features cronet for Chrome TLS/HTTP2/QUIC)"
        }
    );
    match cef_probe {
        RendererProbe::Ready(path) => {
            println!("  CEF renderer: ready ({})", path.display());
        }
        RendererProbe::ProtocolMismatch { path, .. } => {
            println!(
                "  CEF renderer: protocol mismatch at {} (rebuild: {})",
                path.display(),
                cef::rebuild_command_hint()
            );
        }
        RendererProbe::NotInstalled => {
            println!(
                "  CEF renderer: not installed (optional SPA escalation: {})",
                cef::rebuild_command_hint()
            );
        }
    }
}

fn resolve_skill_install_targets(dir: Option<PathBuf>) -> Result<Vec<PathBuf>, CliError> {
    if let Some(explicit) = dir {
        if explicit.as_os_str().is_empty() {
            return Err(CliError::invalid_input("--dir must not be empty"));
        }
        return Ok(vec![explicit]);
    }
    let home = resolve_home_dir()?;
    Ok(vec![
        home.join(".agents/skills/pleb"),
        home.join(".gemini/config/skills/pleb"),
        home.join(".claude/skills/pleb"),
        resolve_codex_skill_target()?,
        home.join(".config/opencode/skills/pleb"),
    ])
}

fn read_bounded_stdin(read_limit: usize) -> Result<Vec<u8>, CliError> {
    if std::io::stdin().is_terminal() {
        return Err(CliError::invalid_input(
            "no input provided on stdin; pipe content or pass a file path",
        ));
    }
    let mut buf = Vec::new();
    std::io::stdin()
        .lock()
        .take(read_limit as u64)
        .read_to_end(&mut buf)
        .map_err(|e| CliError::runtime("io_error", e))?;
    Ok(buf)
}

fn write_file_atomic(dest: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)?;
    if let Err(err) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(file);
    if let Err(err) = std::fs::rename(&tmp_path, dest) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

const SKILL_CHECKSUM_FILE: &str = ".pleb-skill.sha256";
const PRIOR_RELEASE_SKILL_SHA256: &str =
    "d7a6b99d7159e6870ced58d5cd7ed690eab1ee8539786f15396d6bcccc59b827";
const MAX_SKILL_BYTES: u64 = 1024 * 1024;

fn write_skill_file_atomic(skill_path: &std::path::Path, content: &str) -> std::io::Result<()> {
    write_file_atomic(skill_path, content.as_bytes())
}

fn read_skill_text(path: &std::path::Path, limit: u64) -> std::io::Result<String> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid skill file type or size",
        ));
    }
    let mut text = String::new();
    file.take(limit + 1).read_to_string(&mut text)?;
    if text.len() as u64 > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "skill file exceeds its size limit",
        ));
    }
    Ok(text)
}

fn is_managed_skill(dest: &std::path::Path, content: &str) -> bool {
    let digest = fetch::sha256_hex(content.as_bytes());
    match read_skill_text(&dest.join(SKILL_CHECKSUM_FILE), 128) {
        Ok(saved) => saved.trim().eq_ignore_ascii_case(&digest),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            digest == PRIOR_RELEASE_SKILL_SHA256
        }
        Err(_) => false,
    }
}

fn write_managed_skill_checksum(dest: &std::path::Path, content: &str) -> std::io::Result<()> {
    let checksum = format!("{}\n", fetch::sha256_hex(content.as_bytes()));
    write_file_atomic(&dest.join(SKILL_CHECKSUM_FILE), checksum.as_bytes())
}

fn probe_installed_skills() -> Vec<SkillStatusEntry> {
    let Ok(targets) = resolve_skill_install_targets(None) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for dest in targets {
        let skill_path = dest.join("SKILL.md");
        let Ok(existing) = read_skill_text(&skill_path, MAX_SKILL_BYTES) else {
            continue;
        };
        let status = if existing == BUNDLED_SKILL_MD {
            "up_to_date"
        } else if is_managed_skill(&dest, &existing) {
            "stale"
        } else {
            "modified"
        };
        entries.push(SkillStatusEntry {
            path: skill_path.display().to_string(),
            status,
        });
    }
    entries
}

fn install_bundled_skill(
    dir: Option<PathBuf>,
    force: bool,
) -> Result<Vec<SkillInstallEntry>, CliError> {
    let targets = resolve_skill_install_targets(dir)?;
    install_bundled_skill_targets(targets, force)
}

fn install_bundled_skill_targets(
    targets: Vec<PathBuf>,
    force: bool,
) -> Result<Vec<SkillInstallEntry>, CliError> {
    let mut entries = Vec::with_capacity(targets.len());
    for dest in targets {
        let skill_path = dest.join("SKILL.md");
        match std::fs::symlink_metadata(&dest) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if !force {
                    if let Ok(existing) = read_skill_text(&skill_path, MAX_SKILL_BYTES) {
                        if existing == BUNDLED_SKILL_MD {
                            entries.push(SkillInstallEntry {
                                path: skill_path.display().to_string(),
                                status: "up_to_date",
                            });
                            continue;
                        }
                    }
                    return Err(CliError::runtime(
                        "skill_error",
                        format!(
                            "refusing to overwrite symlink at {}; pass --force to replace",
                            dest.display()
                        ),
                    ));
                }
                std::fs::remove_file(&dest).map_err(|e| CliError::runtime("skill_error", e))?;
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(CliError::runtime(
                    "skill_error",
                    format!(
                        "skill target exists and is not a directory: {}",
                        dest.display()
                    ),
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(CliError::runtime("skill_error", err)),
        }

        std::fs::create_dir_all(&dest).map_err(|e| CliError::runtime("skill_error", e))?;

        let mut was_managed_upgrade = false;
        match std::fs::symlink_metadata(&skill_path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if !force {
                    return Err(CliError::runtime(
                        "skill_error",
                        format!(
                            "refusing to overwrite symlink {}; pass --force to replace",
                            skill_path.display()
                        ),
                    ));
                }
                std::fs::remove_file(&skill_path)
                    .map_err(|e| CliError::runtime("skill_error", e))?;
            }
            Ok(meta) if !meta.is_file() => {
                return Err(CliError::runtime(
                    "skill_error",
                    format!(
                        "refusing to overwrite non-file path {}",
                        skill_path.display()
                    ),
                ));
            }
            Ok(_) => {
                let existing = read_skill_text(&skill_path, MAX_SKILL_BYTES)
                    .map_err(|e| CliError::runtime("skill_error", e))?;
                if existing == BUNDLED_SKILL_MD {
                    write_managed_skill_checksum(&dest, BUNDLED_SKILL_MD)
                        .map_err(|e| CliError::runtime("skill_error", e))?;
                    entries.push(SkillInstallEntry {
                        path: skill_path.display().to_string(),
                        status: "up_to_date",
                    });
                    continue;
                }
                let is_unmodified_managed = is_managed_skill(&dest, &existing);
                if is_unmodified_managed {
                    was_managed_upgrade = true;
                } else if !force {
                    return Err(CliError::runtime(
                        "skill_error",
                        format!(
                            "refusing to overwrite modified {}; pass --force to overwrite",
                            skill_path.display()
                        ),
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(CliError::runtime("skill_error", err)),
        }

        write_skill_file_atomic(&skill_path, BUNDLED_SKILL_MD)
            .map_err(|e| CliError::runtime("skill_error", e))?;
        write_managed_skill_checksum(&dest, BUNDLED_SKILL_MD)
            .map_err(|e| CliError::runtime("skill_error", e))?;
        entries.push(SkillInstallEntry {
            path: skill_path.display().to_string(),
            status: if was_managed_upgrade {
                "updated"
            } else {
                "installed"
            },
        });
    }
    Ok(entries)
}

const MAX_BATCH_STDIN_BYTES: usize = 16 * 1024 * 1024;

fn read_bounded_batch_stdin() -> Result<Vec<String>, CliError> {
    let mut raw = Vec::new();
    std::io::stdin()
        .take(MAX_BATCH_STDIN_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|e| CliError::runtime("io_error", e))?;
    if raw.len() > MAX_BATCH_STDIN_BYTES {
        return Err(CliError::invalid_input(format!(
            "batch stdin exceeds {MAX_BATCH_STDIN_BYTES} byte limit"
        )));
    }
    let text = String::from_utf8(raw)
        .map_err(|_| CliError::invalid_input("batch stdin must be valid UTF-8"))?;
    let parsed = fetch::parse_batch_stdin(&text);
    if parsed.is_empty() {
        return Err(CliError::invalid_input("no URLs provided on stdin"));
    }
    Ok(parsed)
}

fn read_bounded_auth_batch_stdin() -> Result<Vec<String>, CliError> {
    use pleb::auth::storage_state::{MAX_AUTH_BATCH_BYTES, MAX_AUTH_BATCH_URLS};
    let mut raw = Vec::new();
    std::io::stdin()
        .take(MAX_AUTH_BATCH_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|e| CliError::runtime("io_error", e))?;
    if raw.len() > MAX_AUTH_BATCH_BYTES {
        return Err(CliError::invalid_input(format!(
            "authenticated batch stdin exceeds {MAX_AUTH_BATCH_BYTES} byte limit"
        )));
    }
    let text = String::from_utf8(raw)
        .map_err(|_| CliError::invalid_input("authenticated batch stdin must be valid UTF-8"))?;
    let parsed = fetch::parse_batch_stdin(&text);
    if parsed.is_empty() {
        return Err(CliError::invalid_input("no URLs provided on stdin"));
    }
    if parsed.len() > MAX_AUTH_BATCH_URLS {
        return Err(CliError::invalid_input(format!(
            "authenticated batch URL count ({}) exceeds limit of {MAX_AUTH_BATCH_URLS}",
            parsed.len()
        )));
    }
    Ok(parsed)
}

fn preflight_authenticated_context(
    config: RuntimeConfig,
    storage_state_path: &Path,
    cookie_domain: &str,
    target_urls: &[String],
    use_cdp: bool,
    output_dir: Option<PathBuf>,
) -> Result<RuntimeContext, CliError> {
    use pleb::auth::storage_state::{now_unix_secs, CookieDomainPin, PinnedCookieJar};

    let pin = CookieDomainPin::parse(cookie_domain)
        .map_err(|e| CliError::invalid_input(e.to_string()))?;

    let mut validated_origins = Vec::with_capacity(target_urls.len());
    for raw in target_urls {
        let origin = pin
            .validate_target_url_str(raw)
            .map_err(|e| CliError::invalid_input(e.to_string()))?;
        validated_origins.push(origin);
    }

    let jar = if storage_state_path == Path::new("-") {
        PinnedCookieJar::from_reader(std::io::stdin().lock(), pin)
    } else {
        PinnedCookieJar::from_path(storage_state_path, pin)
    }
    .map_err(|e| CliError::invalid_input(e.to_string()))?;

    let now = now_unix_secs();
    if use_cdp {
        for origin in &validated_origins {
            jar.ensure_usable_for_cdp(origin, now)
                .map_err(|e| CliError::invalid_input(e.to_string()))?;
        }
    } else {
        jar.ensure_usable_for_http(now)
            .map_err(|e| CliError::invalid_input(e.to_string()))?;
    }

    // Validate/create private --output-dir ONLY after storage state and usable
    // credential checks pass, so rejected invocations never modify directory modes.
    if let Some(ref out_dir) = output_dir {
        #[cfg(not(unix))]
        {
            let _ = out_dir;
            return Err(CliError::invalid_input(
                "private authenticated --output-dir staging is not yet supported on this platform",
            ));
        }
        #[cfg(unix)]
        pleb::context::ensure_private_dir(out_dir)
            .map_err(|e| CliError::invalid_input(format!("invalid --output-dir: {e}")))?;
    }

    RuntimeContext::new_authenticated(config, jar, output_dir)
        .map_err(|e| CliError::runtime("context_error", e))
}

fn batch_jsonl_stdout() -> std::io::Result<impl Write> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        // The standard stdout wrapper silently discards EBADF.
        let descriptor = std::io::stdout().as_fd().try_clone_to_owned()?;
        Ok(std::io::BufWriter::new(std::fs::File::from(descriptor)))
    }
    #[cfg(not(unix))]
    Ok(std::io::stdout())
}

const BATCH_BYTES: usize = 32 * 1024;

// Budget the encoded record, including escaping, optional metadata and LF.
fn bounded_jsonl(
    index: usize,
    item: &BatchItemResult,
    limit: usize,
    markdown: bool,
) -> std::io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(item)?;
    if bytes.len() >= limit {
        if let BatchItemResult::Success(original) = item {
            let mut row = original.clone();
            // Measure the real serialized size. Reproject from the original
            // prefix so every probe has a balanced fence and accurate metadata.
            let mut low = 0;
            let mut high = row.content_bytes;
            if original.content.is_some() {
                while low < high {
                    let mid = low + (high - low) / 2;
                    row.content.clone_from(&original.content);
                    row.sections.clone_from(&original.sections);
                    row.limit_content(mid, markdown);
                    let candidate = serde_json::to_vec(&row)?;
                    if candidate.len() < limit {
                        bytes = candidate;
                        low = mid + 1;
                    } else {
                        high = mid;
                    }
                }
            }
        }
        if bytes.len() >= limit {
            let (url, kind) = match item {
                BatchItemResult::Success(s) => (&s.url, None),
                BatchItemResult::Failure(f) => (&f.url, Some(&f.kind)),
            };
            let mut omission = serde_json::json!({"index":index,"omitted":true});
            if let Some(kind) = kind {
                omission["kind"] = serde_json::json!(kind);
            }
            bytes = serde_json::to_vec(&omission)?;
            omission["ok"] = serde_json::json!(kind.is_none());
            omission["truncated"] = serde_json::json!(true);
            for include_url in [false, true] {
                if include_url {
                    omission["url"] = serde_json::json!(url);
                }
                let candidate = serde_json::to_vec(&omission)?;
                if candidate.len() >= limit {
                    break;
                }
                bytes = candidate;
            }
        }
    }
    bytes.push(b'\n');
    if bytes.len() > limit {
        bytes.clear();
    }
    Ok(bytes)
}

fn jsonl_omission_record(index: usize, item: &BatchItemResult) -> std::io::Result<Vec<u8>> {
    let (url, kind) = match item {
        BatchItemResult::Success(s) => (&s.url, None),
        BatchItemResult::Failure(f) => (&f.url, Some(&f.kind)),
    };
    let mut omission = serde_json::json!({
        "index": index,
        "omitted": true,
        "ok": kind.is_none(),
        "truncated": true,
    });
    if let Some(kind) = kind {
        omission["kind"] = serde_json::json!(kind);
    }
    if url.len() <= 2048 {
        omission["url"] = serde_json::json!(url);
    }
    let mut bytes = serde_json::to_vec(&omission)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn write_batch_jsonl(mut stdout: impl Write, item: &BatchItemResult) -> std::io::Result<()> {
    serde_json::to_writer(&mut stdout, item)?;
    stdout.write_all(b"\n")?;
    stdout.flush()
}

fn batch_jsonl_io_error(error: std::io::Error) -> Result<ExitCode, CliError> {
    if error.kind() == std::io::ErrorKind::BrokenPipe {
        Ok(ExitCode::SUCCESS)
    } else {
        Err(CliError::runtime("io_error", error))
    }
}

fn write_cli_output_file(path: &Path, bytes: &[u8], private_atomic: bool) -> Result<(), CliError> {
    if private_atomic {
        #[cfg(not(unix))]
        {
            let _ = (path, bytes);
            return Err(CliError::invalid_input(
                "private authenticated -o file writes are not yet supported on this platform",
            ));
        }
        #[cfg(unix)]
        pleb::context::write_private_file_atomic(path, bytes)
            .map_err(|e| CliError::runtime("io_error", e))
    } else {
        std::fs::write(path, bytes).map_err(|e| CliError::runtime("io_error", e))
    }
}

fn emit_cli_error(err: &CliError, json: bool) {
    if json {
        eprintln!("{}", cli_error_json(err));
    } else {
        eprintln!("{}", plain_cli_error(err));
    }
}

fn cli_error_json(err: &CliError) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "error": err.message,
        "kind": err.kind,
        "exit_code": err.exit_code,
        "hint": err.hint.unwrap_or_else(|| fetch::recovery_hint(err.kind)),
    });
    if let Some(reason) = err.block_reason {
        payload["block_reason"] = serde_json::json!(reason);
    }
    payload
}

fn plain_cli_error(err: &CliError) -> String {
    let message = plain_error_message(&err.message, err.exit_code, err.block_reason);
    if err.kind == "invalid_citation" {
        if let Some(hint) = err.hint {
            return format!("error: {message}; hint: {hint}");
        }
    }
    format!("error: {message}")
}

fn plain_error_message(
    message: &str,
    code: u8,
    reason: Option<pleb::policy::BlockReason>,
) -> String {
    match reason {
        Some(reason) if code == 2 => {
            format!("{message} [block_reason: {reason}; do not retry via pleb]")
        }
        _ => message.to_owned(),
    }
}

fn staged_asset_cue(res: &fetch::StagedAssetOutput, authenticated: bool) -> String {
    let staged = if authenticated {
        "1 file"
    } else {
        &res.staged_path
    };
    format!(
        "Status: {} | Bytes: {} | Staged: {staged}",
        res.status_code, res.byte_count
    )
}

fn feed_cue(bytes: usize, truncated: bool, max_entries: Option<usize>) -> Option<String> {
    if !truncated && bytes <= 12 * 1024 {
        return None;
    }
    Some(match max_entries {
        Some(limit) => format!("Feed: requested up to {limit} entries (--max-entries <N>)"),
        None => "Feed: pass --max-entries <N> to choose the entry count".into(),
    })
}

fn printable(c: char, scope: pleb::extract::ExtractionScope) -> bool {
    !c.is_control()
        && (scope == pleb::extract::ExtractionScope::Full
            || !pleb::extract::is_concealed_unicode(c))
}

fn terminal_title(value: &str, scope: pleb::extract::ExtractionScope) -> String {
    value.chars().filter(|&c| printable(c, scope)).collect()
}

fn plain_manifest(
    title: &mut Option<String>,
    mime: Option<&str>,
    resources: &[pleb::extract::ResourceDescriptor],
    scope: pleb::extract::ExtractionScope,
    offset: usize,
    limit: Option<usize>,
) -> (String, bool, Option<usize>) {
    if let Some(title) = title {
        title.retain(|c| printable(c, scope));
    }
    let mut text = format!(
        "Title: {}\nContent-Type: {}\nResources: {}\n\n{}",
        title.as_deref().unwrap_or("(untitled)"),
        terminal_title(mime.unwrap_or("unknown"), scope),
        resources.len(),
        pleb::extract::format_resource_manifest_markdown(resources)
    );
    text.retain(|c| c == '\n' || printable(c, scope));
    let start = text.ceil_char_boundary(offset.min(text.len()));
    let end = text.floor_char_boundary(
        start
            .saturating_add(limit.unwrap_or(usize::MAX))
            .min(text.len()),
    );
    let truncated = end < text.len();
    (
        text[start..end].to_owned(),
        truncated,
        (truncated && end > start).then_some(end),
    )
}

fn markdown_source_cue(source: pleb::policy::SourceMode, strategy: &str) -> Option<String> {
    (source == pleb::policy::SourceMode::Auto
        && matches!(strategy, "markdown_mirror" | "markdown_negotiated"))
    .then(|| format!("Using {strategy}. Pass --source literal for live HTML and UI gates."))
}

fn fetch_stderr_cues(
    res: &fetch::FetchOutput,
    options: &FetchOptions,
    authenticated: bool,
    metadata_only: bool,
) -> Vec<String> {
    let mut cues = Vec::new();
    let surface = Surface::CliFetch;
    cues.extend(markdown_source_cue(options.source, &res.strategy));
    if res.feed_ends.is_some() {
        cues.extend(feed_cue(
            res.content_bytes,
            res.truncated,
            options.extract.max_entries,
        ));
    }
    if !authenticated {
        if !metadata_only {
            cues.extend(res.title.as_ref().map(|title| format!("Title: {title}")));
        }
        cues.extend(pleb::extract::format_provenance_line(
            res.published_date.as_deref(),
            res.author.as_deref(),
        ));
        if !metadata_only {
            cues.extend(options.extract.sections_cue(
                res.pre_slice_sections.as_ref(),
                &res.content,
                surface,
            ));
        }
    }
    if options.resources == ResourcePolicy::None && options.stage_resources.is_empty() {
        cues.extend(fetch::format_resource_cue_with_details(
            &res.resources,
            surface,
            !authenticated,
        ));
    }
    if options.tools == ToolPolicy::None {
        cues.extend(pleb::extract::format_webmcp_cue_with_details(
            &res.tools,
            surface,
            !authenticated,
        ));
    }
    cues.extend(pleb::extract::format_ui_gates_cue_with_details(
        &res.ui_gates,
        InDomRescue::for_document(
            options.extract.format,
            options.extract.scope,
            !res.is_browser_rendered(),
        ),
        surface,
        !authenticated,
    ));
    cues.extend(fetch::format_staged_resources_line_with_details(
        &res.resources,
        !authenticated,
    ));
    cues
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_automatic_markdown_needs_a_literal_source_cue() {
        let url = "https://example.org/guide?access_token=secret#frag";
        assert_eq!(fetch::diagnostic_path(url), "https://example.org/guide");
        assert_eq!(
            fetch::sanitize_diagnostic_origin(url),
            "https://example.org"
        );
        use pleb::policy::SourceMode;
        for strategy in ["markdown_mirror", "markdown_negotiated"] {
            assert!(markdown_source_cue(SourceMode::Auto, strategy)
                .unwrap()
                .contains("--source literal"));
            assert!(markdown_source_cue(SourceMode::Negotiate, strategy).is_none());
        }
        assert!(markdown_source_cue(SourceMode::Auto, "cronet").is_none());
    }

    fn batch_success(content: String) -> fetch::BatchItemSuccess {
        fetch::BatchItemSuccess {
            url: "https://example.org/".into(),
            final_url: "https://example.org/".into(),
            representation_url: None,
            ok: true,
            status_code: 200,
            content_type: None,
            title: None,
            author: None,
            published_date: None,
            strategy: "cronet".into(),
            content_outcome: fetch::ContentOutcome::Complete,
            acquired_sha256: "0".repeat(64),
            escalated: false,
            cached: true,
            truncated: false,
            next_offset: None,
            feed_ends: None,
            slice_origin: pleb::extract::SliceOrigin {
                start_offset: 100,
                prefix_bytes: 0,
                source_bytes: content.len(),
            },
            timing_ms: 0,
            content_bytes: content.len(),
            warning: None,
            content: Some(content),
            resources: vec![],
            sections: vec![],
            tools: vec![],
            ui_gates: vec![],
        }
    }

    #[test]
    fn batch_jsonl_charges_escaped_content_and_metadata() {
        let row = BatchItemResult::Success(Box::new(batch_success("\\\"\n猫\0".repeat(3000))));
        let record = bounded_jsonl(0, &row, BATCH_BYTES / 4, true).unwrap();
        assert!(4 * record.len() <= BATCH_BYTES);
        let value: serde_json::Value = serde_json::from_slice(&record).unwrap();
        assert_eq!(value["truncated"], true);
        let end = value["next_offset"].as_u64().unwrap() as usize - 100;
        let source = "\\\"\n猫\0".repeat(3000);
        let shown = value["content"]
            .as_str()
            .unwrap()
            .strip_suffix("\n\n[... truncated]")
            .unwrap();
        assert!(!shown.is_empty() && source.starts_with(shown));
        assert_eq!(
            end,
            shown.len() + usize::from(source[shown.len()..].starts_with('\n'))
        );
        assert_eq!(
            value["content_bytes"],
            value["content"].as_str().unwrap().len()
        );
        let BatchItemResult::Success(mut feed) = row else {
            unreachable!()
        };
        let first = "## First\n\ncomplete";
        let content = format!("{first}\n\n## Second\n\n{}", "\"".repeat(600));
        feed.content_bytes = content.len();
        feed.feed_ends = Some(
            [first.len(), content.len()]
                .map(|end| pleb::extract::FeedBoundary {
                    end,
                    next_offset: Some(100 + end),
                })
                .into(),
        );
        feed.content = Some(content);
        let bytes = bounded_jsonl(1, &BatchItemResult::Success(feed), 1024, true).unwrap();
        let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result["content"], first);
        assert_eq!(result["next_offset"], 100 + first.len());
    }

    #[test]
    fn feed_wire_cuts_resume_in_projection_coordinates() {
        use pleb::extract::{extract_document, ExtractOptions};
        let input = r#"{"version":"https://jsonfeed.org/version/1","title":"News","items":[{"title":"Item one","content_text":"needle first"},{"title":"Other","content_text":"skip"},{"title":"Item two","content_text":"needle last"}]}"#;
        let url = "https://example.org/feed.json".parse().unwrap();
        for (focus, selectors, resumable) in [
            (None, vec![], true),
            (None, vec!["Item"], true),
            (Some("needle"), vec![], false),
            (None, vec!["Item one", "Item two"], false),
        ] {
            let mut opts = ExtractOptions {
                focus: focus.map(String::from),
                max_entries: Some(3),
                sections: selectors.into_iter().map(String::from).collect(),
                ..Default::default()
            };
            let extract = |opts: &ExtractOptions| {
                extract_document(input, &url, Some("application/feed+json"), opts).unwrap()
            };
            let doc = extract(&opts);
            let first = doc.feed_ends.as_ref().unwrap()[0];
            let second = doc.feed_ends.as_ref().unwrap()[1];
            assert!(first.end < doc.content.len());
            assert_eq!(first.next_offset, resumable.then_some(first.end));
            let mut row = batch_success(doc.content.clone());
            row.feed_ends = doc.feed_ends;
            row.slice_origin = doc.slice_origin;
            row.limit_content(first.end, true);
            assert_eq!(row.next_offset, first.next_offset);
            assert_eq!(row.content.as_deref(), Some(&doc.content[..first.end]));
            opts.max_bytes = Some(first.end);
            if opts.focus.is_none() && opts.sections.is_empty() {
                // The header alone fits but the next entry cannot fit on a
                // fresh page. A larger page must still resume after the header.
                let blocked = extract(&opts);
                assert!(blocked.truncated && blocked.next_offset.is_none());
                assert!(blocked.warning.unwrap().contains("--max-bytes"));
                opts.max_bytes = Some(second.end - first.end - 2);
            }
            let clipped = extract(&opts);
            assert!(clipped.truncated);
            assert_eq!(clipped.next_offset, first.next_offset);
            if let Some(offset) = first.next_offset {
                opts.max_bytes = None;
                opts.offset = offset;
                assert_eq!(extract(&opts).content, doc.content[first.end + 2..]);
            }
        }
    }

    #[test]
    fn compact_error_preserves_index_and_kind() {
        let row = BatchItemResult::Failure(fetch::BatchItemFailure {
            url: "x".repeat(500),
            ok: false,
            error: "failed".into(),
            kind: "unsupported_content_type".into(),
            block_reason: None,
            exit_code: 1,
        });
        let bytes = bounded_jsonl(511, &row, 64, true).unwrap();
        assert!(bytes.len() <= 64);
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"index":511,"omitted":true,"kind":"unsupported_content_type"})
        );
    }

    #[test]
    fn remote_recovery_hints_are_specific_and_secret_free() {
        let url = "https://user:secret@example.com/page?key=secret#frag";
        let missing = CliError::from_fetch(FetchError::HttpError {
            status: 404,
            url: url.into(),
        });
        let binary = CliError::from_fetch(FetchError::UnsupportedContentType {
            url: "https://user:secret@redirect.example.org/file?key=secret#frag".into(),
            content_type: None,
            byte_count: 1,
            reason: fetch::UnsupportedContentReason::BinaryPayload,
        });
        assert!(missing.message.contains("https://example.com/page"));
        assert!(binary.message.contains("https://redirect.example.org/file"));
        let robots = CliError::from(pleb::evidence::EvidenceError::Fetch(
            FetchError::RobotsDisallowed {
                url: url.into(),
                host: "example.com".into(),
            },
        ));
        assert!(robots.message.contains("; hint: "));
        for (error, hint) in [
            (missing, "pleb map"),
            (binary, "--raw -o"),
            (robots, "robots.txt"),
        ] {
            let json = cli_error_json(&error);
            assert!(json["hint"].as_str().unwrap().contains(hint));
            for text in [json.to_string(), plain_cli_error(&error)] {
                for secret in ["user:", "secret", "?key=", "#frag"] {
                    assert!(!text.contains(secret), "{text}");
                }
            }
        }
        assert!(feed_cue(12289, false, None)
            .unwrap()
            .contains("--max-entries"));
        assert!(feed_cue(12288, false, None).is_none());
    }

    #[test]
    fn batch_challenge_includes_retry_guidance() {
        let reason = Some(pleb::policy::BlockReason::BotChallenge);
        assert_eq!(
            plain_error_message("blocked", 2, reason),
            "blocked [block_reason: bot_challenge; do not retry via pleb]"
        );
        assert_eq!(plain_error_message("other", 1, reason), "other");
    }

    #[test]
    fn challenge_error_includes_reason_and_retry_guidance() {
        let mut error = CliError::invalid_input("blocked");
        error.exit_code = 2;
        error.block_reason = Some(pleb::policy::BlockReason::BotChallenge);
        assert_eq!(
            plain_cli_error(&error),
            "error: blocked [block_reason: bot_challenge; do not retry via pleb]"
        );
    }

    #[test]
    fn authenticated_fetch_stderr_cues_contain_only_counts_and_actions() {
        use pleb::extract::{
            ResourceDescriptor, ResourceKind, ResourceSalience, UiGateDescriptor, UiGateKind,
            UiGatePresence, WebMcpToolDescriptor,
        };

        let staged_path = "/private/output/secret.png";
        let content = format!(
            "# PrivateTitle\n\n## PrivateHeading\n\n{}",
            "a".repeat(pleb::extract::focus::SECTIONS_CUE_MIN_BYTES)
        );
        let output = fetch::FetchOutput {
            url: "https://example.com".into(),
            final_url: "https://example.com".into(),
            representation_url: None,
            status_code: 200,
            content_type: Some("text/html".into()),
            title: Some("PrivateTitle".into()),
            author: Some("PrivateAuthor".into()),
            published_date: Some("2025-01-02".into()),
            content_bytes: content.len(),
            content,
            strategy: "reqwest".into(),
            content_outcome: fetch::ContentOutcome::Complete,
            acquired_sha256: "0".repeat(64),
            escalated: false,
            cached: false,
            truncated: false,
            next_offset: None,
            slice_origin: Default::default(),
            feed_ends: None,
            pre_slice_sections: None,
            timing_ms: 0,
            warning: None,
            resources: vec![ResourceDescriptor {
                identifier: "r_deadbeef".into(),
                kind: ResourceKind::Diagram,
                url: "https://example.com/private/secret.png?token=secret".into(),
                mime_hint: None,
                section_heading: None,
                label: None,
                dimensions: None,
                salience: ResourceSalience::High,
                staged_path: Some(staged_path.into()),
                byte_count: None,
                content_type: None,
            }],
            sections: Vec::new(),
            tools: vec![WebMcpToolDescriptor {
                name: "private_tool".into(),
                description: String::new(),
                title: None,
                source: pleb::extract::WebMcpToolSource::Declarative,
                input_schema: None,
                annotations: None,
                action_url: None,
                method: None,
            }],
            ui_gates: vec![UiGateDescriptor {
                identifier: "g_deadbeef".into(),
                kind: UiGateKind::Tablist,
                presence: UiGatePresence::InDom,
                section_heading: None,
                in_dom_labels: vec!["PrivateTab".into()],
                unmounted_labels: Vec::new(),
                gated_count: 1,
                capped: false,
                active_label: None,
                untrusted_content: true,
            }],
        };
        let options = FetchOptions::default();
        let authenticated = fetch_stderr_cues(&output, &options, true, false);
        assert_eq!(
            authenticated,
            [
                "Resources: 1 diagram — pass --resources manifest or --stage-resources <ids>",
                "Tools: 1 WebMCP tool — pass --tools manifest or --json",
                "UI-Gated: 1 tab in DOM (pass --render cronet --reveal tabs)",
                "Staged: 1 resource",
            ]
        );
        let listing = fetch_stderr_cues(&output, &options, false, true).join("\n");
        assert!(!listing.contains("Title:") && !listing.contains("Sections ("));
        let public = fetch_stderr_cues(&output, &options, false, false).join("\n");
        for detail in [
            "Title: PrivateTitle",
            "Published: 2025-01-02 | Author: PrivateAuthor",
            "Sections (",
            "PrivateHeading",
            "r_deadbeef",
            "private_tool",
            "PrivateTab",
            staged_path,
        ] {
            assert!(public.contains(detail), "{public}");
        }
        let staged = fetch::StagedAssetOutput {
            url: output.url,
            final_url: output.final_url,
            status_code: 200,
            content_type: None,
            byte_count: 10,
            staged_path: staged_path.into(),
            timing_ms: 0,
        };
        assert_eq!(
            staged_asset_cue(&staged, true),
            "Status: 200 | Bytes: 10 | Staged: 1 file"
        );
        assert!(staged_asset_cue(&staged, false).ends_with(staged_path));
    }

    #[test]
    fn validate_secret_input_allows_multiline_only_for_web_bot_auth_jwk() {
        let mut multiline_jwk =
            b"{\n  \"kty\": \"OKP\",\n  \"crv\": \"Ed25519\",\n  \"x\": \"abc\",\n  \"d\": \"def\"\n}\n"
                .to_vec();
        let ok = validate_secret_input(CredentialProvider::WebBotAuthJwk, &mut multiline_jwk)
            .expect("WebBotAuthJwk should accept JSON whitespace");
        assert!(ok.as_str().contains("\"kty\""));
        assert!(multiline_jwk.iter().all(|&b| b == 0));

        let mut multiline_brave = b"secret-1\nsecret-2\n".to_vec();
        assert!(validate_secret_input(CredentialProvider::Brave, &mut multiline_brave).is_err());
        assert!(multiline_brave.iter().all(|&b| b == 0));

        let mut nul_jwk = b"{\"kty\":\"OKP\"\x00}".to_vec();
        assert!(validate_secret_input(CredentialProvider::WebBotAuthJwk, &mut nul_jwk).is_err());
        assert!(nul_jwk.iter().all(|&b| b == 0));
    }
}
