// Shadow the standard macros in this binary. Those panic when a reader such as `head` closes the
// pipe early.
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::cli_output::print_stdout(format_args!($($arg)*))
    };
}
macro_rules! println {
    () => {
        print!("\n")
    };
    ($($arg:tt)*) => {
        print!("{}\n", format_args!($($arg)*))
    };
}

mod auth_command;
mod cli_output;
mod doctor_command;
mod evidence_command;
mod history_command;
mod skill_setup_command;
mod stdout_target;

use auth_command::{
    format_agent_identity_summary, run_auth_budget, run_auth_setup, run_sync_auth,
    AuthBudgetRequest, AuthSetupOptions,
};
use cli_output::{
    batch_jsonl_io_error, batch_jsonl_stdout, bounded_jsonl, build_cdp_status, cut_line,
    emit_cli_error, eprint_terminal_block, eprintln_terminal_line, failure_line, feed_cue,
    fetch_stderr_cues, find_result_cue, format_terminal_stderr_line, jsonl_omission_record,
    markdown_source_cue, pipes_page_text, plain_cli_message, plain_error_message, plain_manifest,
    preflight_authenticated_context, print_cdp_status, print_daemon_status, print_json,
    println_terminal, read_bounded_auth_batch_stdin, read_bounded_batch_stdin, read_bounded_stdin,
    reserve_cut_line, staged_asset_cue, stdout_result, write_batch_jsonl, write_cli_output_file,
    write_contract_catalog, write_file_atomic, write_terminal_stdout, CliError, ExtractOutput,
    StatusJson, BATCH_BYTES,
};
use skill_setup_command::{
    install_bundled_skill, install_bundled_skill_targets, print_setup_report,
    probe_installed_skills, resolve_setup_skill_targets, BUNDLED_SKILL_MD,
};
use stdout_target::stdout_is_saved_or_piped;

use clap::{CommandFactory, Parser};
use pleb::arguments::fetch::FetchPlan;
use pleb::arguments::search::SearchPlan;
use pleb::arguments::traversal::{CrawlPlan, MapPlan};
use pleb::arguments::{Surface, ValidationContext};
use pleb::cli::{
    AuthAction, Cli, Command, DaemonAction, ExtractCommandLine, FetchCommandLine, GlobalArguments,
    HookAction, SessionAction, SkillAction, StatsAction,
};
use pleb::context::{
    clear_state_dir, default_state_dir, probe_runtime_status, CallerSurface, RuntimeConfig,
    RuntimeContext,
};
use pleb::crawl;
use pleb::daemon;
use pleb::daemon::daemon_status_json;
use pleb::extract::{format_page_section, InDomRescue, OutputFormat};
use pleb::fetch::{self, BatchFetchOptions, BatchItemResult, FetchError, FetchMetadataOutput};
use pleb::policy::{RenderMode, ResourcePolicy};
use pleb::search;
use pleb::setup;
use pleb::surface::CliRuntimeErrorKind;
use pleb::transport::cef::{self, RendererProbe};
use std::io::{IsTerminal, Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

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

    pleb::daemon::record_startup_executable_identity();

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

    let is_auth_cmd = match &cli.command {
        Command::Fetch { command_line, .. } => command_line.storage.is_authenticated(),
        Command::Crawl { storage, .. } => storage.is_authenticated(),
        _ => false,
    };
    if matches!(
        cli.command,
        Command::Daemon {
            action: DaemonAction::Run { .. }
        }
    ) {
        pleb::log::init_daemon(cli.global.verbose, cli.global.quiet || cli.global.json);
    } else {
        pleb::log::init(cli.global.verbose, is_auth_cmd);
    }
    let json_error_mode = cli.global.json
        || matches!(
            &cli.command,
            Command::Fetch { command_line, .. } if command_line.jsonl
        );

    let pipes_page = pipes_page_text(&cli);
    let fail = |err: &CliError| {
        emit_cli_error(err, json_error_mode);
        if pipes_page {
            write_terminal_stdout(&failure_line("", err.exit_code, &plain_cli_message(err)));
        }
        ExitCode::from(err.exit_code)
    };

    let (async_job, multi_thread) = match try_run_sync(cli, pipes_page) {
        MainDispatch::Done(Ok(code)) => return code,
        MainDispatch::Done(Err(err)) => return fail(&err),
        MainDispatch::Async(async_cli, config) => {
            let multi_thread = needs_multi_thread_runtime(&async_cli.command);
            (AsyncJob::Command(async_cli, config), multi_thread)
        }
        MainDispatch::PdfExtract(prepared) => (AsyncJob::PdfExtract(prepared), false),
    };

    let mut runtime_builder = if multi_thread {
        tokio::runtime::Builder::new_multi_thread()
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    let runtime = match runtime_builder.enable_all().build() {
        Ok(rt) => rt,
        Err(err) => {
            return fail(&CliError::runtime(CliRuntimeErrorKind::RuntimeError, err));
        }
    };

    let result = match async_job {
        AsyncJob::Command(cli, config) => runtime.block_on(run(*cli, *config, pipes_page)),
        AsyncJob::PdfExtract(prepared) => runtime.block_on(run_pdf_extract(*prepared)),
    };
    match result {
        Ok(code) => code,
        Err(err) => {
            drop(runtime);
            fail(&err)
        }
    }
}

enum MainDispatch {
    Done(Result<ExitCode, CliError>),
    Async(Box<Cli>, Box<RuntimeConfig>),
    PdfExtract(Box<PreparedExtract>),
}

enum AsyncJob {
    Command(Box<Cli>, Box<RuntimeConfig>),
    PdfExtract(Box<PreparedExtract>),
}

struct PreparedExtract {
    config: RuntimeConfig,
    plan: pleb::arguments::extract::ExtractPlan,
    output: Option<std::path::PathBuf>,
    raw_bytes: Vec<u8>,
    parsed_url: url::Url,
    prepared: fetch::PreparedOfflineInput,
    manifest_offset: usize,
    start: std::time::Instant,
    quiet: bool,
    json: bool,
    pipes_page: bool,
}

fn needs_multi_thread_runtime(command: &Command) -> bool {
    match command {
        Command::Daemon {
            action: DaemonAction::Run { .. },
        }
        | Command::Mcp { .. }
        | Command::Crawl { .. }
        | Command::Map { .. } => true,
        Command::Fetch { command_line, .. } => {
            command_line.urls.len() > 1 || command_line.urls.first().is_some_and(|u| u == "-")
        }
        _ => false,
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
    config.no_history = command.no_history();
    if let Command::Mcp {
        public_only,
        profile,
        ..
    } = command
    {
        config.mcp_public_only = *public_only;
        config.mcp_profile = *profile;
        config.caller_surface = CallerSurface::Mcp;
    }
    config
}

/// Dispatches purely synchronous CLI commands directly on the main thread without spawning
/// a Tokio runtime.
fn try_run_sync(cli: Cli, pipes_page: bool) -> MainDispatch {
    use evidence_command::SyncDispatch;

    let config = build_runtime_config(&cli.command, &cli.global);
    let quiet = cli.global.quiet;
    let json = cli.global.json;
    match cli.command {
        Command::Evidence { action } => match evidence_command::try_run_sync(action, &config, json)
        {
            SyncDispatch::Done(res) => MainDispatch::Done(res),
            SyncDispatch::Async(action) => MainDispatch::Async(
                Box::new(Cli {
                    global: cli.global,
                    command: Command::Evidence { action: *action },
                }),
                Box::new(config),
            ),
        },
        Command::History { action } => {
            match history_command::try_run_sync(action, &config, quiet, json) {
                SyncDispatch::Done(res) => MainDispatch::Done(res),
                SyncDispatch::Async(action) => MainDispatch::Async(
                    Box::new(Cli {
                        global: cli.global,
                        command: Command::History {
                            action: Some(*action),
                        },
                    }),
                    Box::new(config),
                ),
            }
        }
        Command::Skill { action } => MainDispatch::Done((|| match action {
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
            profile,
            public_only,
            allow_read_tools,
            print_mcp_json,
            skip_skill,
            force,
            remove,
            dry_run,
        } => MainDispatch::Done((|| {
            if print_mcp_json {
                let snippet = setup::render_mcp_json_snippet(None, profile, public_only)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SetupError, e))?;
                let rendered = serde_json::to_string_pretty(&snippet)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SerializationError, e))?;
                println!("{rendered}");
                return Ok(ExitCode::SUCCESS);
            }
            let opts = setup::SetupOptions {
                target,
                claude_scope: scope,
                hooks,
                profile,
                public_only,
                allow_read_tools,
                remove,
                dry_run,
                pleb_binary: None,
            };
            let mut report = setup::run_setup(&opts)
                .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SetupError, e))?;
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
            if !remove && (json || !quiet) {
                report.search_onboarding =
                    Some(match search::search_provider_statuses(&config.state_dir) {
                        Ok(statuses) => search::search_onboarding(&config.state_dir, &statuses),
                        Err(err) => search::SearchOnboarding::unknown(err),
                    });
            }
            if json {
                print_json(&report)?;
            } else if !quiet {
                let cef_probe = config.probe_cef_renderer();
                print_setup_report(&report, &cef_probe);
            }
            Ok(ExitCode::SUCCESS)
        })()),
        Command::Hook { action } => MainDispatch::Done((|| match action {
            HookAction::ClaudeWebfetch { mode } => {
                let mut stdin = std::io::stdin().lock();
                let mut stdout = std::io::stdout().lock();
                let mut stderr = std::io::stderr().lock();
                let code =
                    setup::run_claude_webfetch_hook(mode, &mut stdin, &mut stdout, &mut stderr)
                        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::HookError, e))?;
                Ok(ExitCode::from(code))
            }
            HookAction::ClaudeWebsearch { mode } => {
                let mut stdin = std::io::stdin().lock();
                let mut stdout = std::io::stdout().lock();
                let mut stderr = std::io::stderr().lock();
                let code =
                    setup::run_claude_websearch_hook(mode, &mut stdin, &mut stdout, &mut stderr)
                        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::HookError, e))?;
                Ok(ExitCode::from(code))
            }
            HookAction::AntigravityWebsearch { mode } => {
                let mut stdin = std::io::stdin().lock();
                let mut stdout = std::io::stdout().lock();
                let code = setup::run_antigravity_websearch_hook(mode, &mut stdin, &mut stdout)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::HookError, e))?;
                Ok(ExitCode::from(code))
            }
        })()),
        Command::Auth {
            action: action @ (AuthAction::Setup { .. } | AuthAction::Budget { .. }),
        } => MainDispatch::Async(
            Box::new(Cli {
                global: cli.global,
                command: Command::Auth { action },
            }),
            Box::new(config),
        ),
        Command::Auth { action } => MainDispatch::Done(run_sync_auth(action, &config, quiet, json)),
        Command::Extract {
            command_line,
            arguments,
        } => match prepare_extract(config, command_line, arguments, quiet, json, pipes_page) {
            Ok(prepared) => {
                if let Some(offline_res) = fetch::try_extract_prepared_offline_bytes_sync(
                    &prepared.raw_bytes,
                    &prepared.parsed_url,
                    &prepared.prepared,
                    &prepared.plan.options,
                    prepared.plan.resource_manifest,
                ) {
                    MainDispatch::Done(finish_extract(&prepared, offline_res))
                } else {
                    MainDispatch::PdfExtract(Box::new(prepared))
                }
            }
            Err(err) => MainDispatch::Done(Err(err)),
        },
        Command::Stats {
            action,
            since,
            month,
            daily,
            section,
            provider,
            refresh,
            failures,
            limit,
        } => {
            if refresh && action.is_none() {
                MainDispatch::Async(
                    Box::new(Cli {
                        global: cli.global,
                        command: Command::Stats {
                            action,
                            since,
                            month,
                            daily,
                            section,
                            provider,
                            refresh,
                            failures,
                            limit,
                        },
                    }),
                    Box::new(config),
                )
            } else {
                MainDispatch::Done(run_sync_stats(
                    &config.state_dir,
                    action,
                    since,
                    month,
                    daily,
                    section,
                    provider,
                    refresh,
                    failures,
                    limit,
                    quiet,
                    json,
                ))
            }
        }
        other => MainDispatch::Async(
            Box::new(Cli {
                global: cli.global,
                command: other,
            }),
            Box::new(config),
        ),
    }
}

async fn run(cli: Cli, config: RuntimeConfig, pipes_page: bool) -> Result<ExitCode, CliError> {
    let GlobalArguments { quiet, json, .. } = cli.global;

    match cli.command {
        Command::Schema { .. } => unreachable!("schema is dispatched before runtime startup"),
        Command::Evidence { action } => evidence_command::run(action, config, json).await,
        Command::History {
            action: Some(action),
        } => history_command::run_async(action, config, quiet, json).await,
        Command::History { action: None } => unreachable!("bare history dispatches sync"),
        Command::Daemon { action } => match action {
            DaemonAction::Run { .. } => {
                // Narrow process creation mask before binding daemon.sock so the
                // socket inode is created strictly 0o600/0o700 without a race window.
                unsafe {
                    libc::umask(0o077);
                }
                daemon::run_daemon(config.state_dir, config.daemon_idle_timeout, config.verbose)
                    .await
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::DaemonError, e))?;
                Ok(ExitCode::SUCCESS)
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
                let stopped = daemon::daemon_stop(&config.state_dir)
                    .await
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::DaemonError, e))?;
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
        },
        Command::Session { action } => match action {
            SessionAction::Clear { include_history } => {
                daemon::daemon_stop(&config.state_dir)
                    .await
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SessionError, e))?;
                if daemon::is_daemon_running(&config.state_dir) {
                    return Err(CliError::runtime(
                        CliRuntimeErrorKind::SessionError,
                        "daemon is still running after stop; cannot clear state directory",
                    ));
                }
                clear_state_dir(&config.state_dir)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SessionError, e))?;
                let mut history_cleared = false;
                let mut history_preserved = false;
                if include_history {
                    pleb::history::clear_history(&config.state_dir, false)
                        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SessionError, e))?;
                    history_cleared = true;
                } else if pleb::history::has_stored_history(&config.state_dir) {
                    history_preserved = true;
                }
                if json {
                    let mut payload = serde_json::json!({
                        "cleared": true,
                        "state_dir": config.state_dir.display().to_string(),
                    });
                    if history_cleared {
                        payload["history_cleared"] = serde_json::json!(true);
                    }
                    if history_preserved {
                        payload["history_preserved"] = serde_json::json!(true);
                    }
                    println!("{payload}");
                } else if !quiet {
                    eprintln!("Cleared session state at {}", config.state_dir.display());
                    if history_cleared {
                        eprintln!("Cleared opt-in history segments.");
                    } else if history_preserved {
                        eprintln!("Preserved opt-in history (pass `--include-history` or run `pleb history clear` to wipe).");
                    }
                }
                Ok(ExitCode::SUCCESS)
            }
        },
        Command::Status { .. } => {
            let daemon_json = daemon_status_json(&config.state_dir).await;
            let status_probe = probe_runtime_status(&config)
                .map_err(|e| CliError::runtime(CliRuntimeErrorKind::StatusError, e))?;
            let probe = status_probe.cef_probe;
            let renderer_json = probe.to_status();
            let search_providers = status_probe.search_providers;
            let search_onboarding = status_probe.search_onboarding;
            let agent_identity = status_probe.agent_identity;
            let cdp_renderer = build_cdp_status(&config, status_probe.cdp_access);
            let page_cache = status_probe.page_cache;
            let skills = probe_installed_skills();
            let evidence_collections = status_probe.evidence_collections;

            if json {
                let payload = StatusJson {
                    version: env!("CARGO_PKG_VERSION"),
                    build_id: pleb::daemon::BUILD_ID,
                    cronet_enabled: cfg!(feature = "cronet"),
                    cef_renderer: renderer_json,
                    cdp_renderer,
                    daemon: daemon_json,
                    state_dir: config.state_dir.display().to_string(),
                    page_cache,
                    search_providers,
                    search_onboarding,
                    agent_identity,
                    evidence_collections,
                    skills,
                };
                print_json(&payload)?;
            } else {
                println!(
                    "pleb {} (build {})",
                    env!("CARGO_PKG_VERSION"),
                    pleb::daemon::BUILD_ID
                );
                println!(
                    "Cronet: {}",
                    if cfg!(feature = "cronet") {
                        "enabled"
                    } else {
                        "disabled (http1 fallback — build with --features cronet for Chrome TLS/HTTP2/QUIC)"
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
                let pdf_sandbox = pleb::extract::pdf::probe_pdf_worker_sandbox_status();
                println!(
                    "PDF sandbox: {} ({})",
                    pdf_sandbox.posture.as_str(),
                    pdf_sandbox.detail
                );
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
                    } else if let Some(cov) = &search_onboarding.coverage {
                        let mut caps = Vec::new();
                        if cov.exact {
                            caps.push("exact");
                        }
                        if cov.semantic {
                            caps.push("semantic");
                        }
                        if cov.unmetered {
                            caps.push("unmetered");
                        }
                        if caps.is_empty() {
                            configured.join(", ")
                        } else {
                            format!("{} ({})", configured.join(", "), caps.join(" + "))
                        }
                    } else {
                        configured.join(", ")
                    }
                );
                if !evidence_collections.is_empty() {
                    let formatted: Vec<String> = evidence_collections
                        .iter()
                        .map(|entry| {
                            format!("{} ({})", entry.collection, entry.mcp_access.as_str())
                        })
                        .collect();
                    println!("Evidence collections (MCP): {}", formatted.join(", "));
                }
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
        Command::Doctor { live, .. } => doctor_command::run_doctor(config, live, quiet, json).await,
        Command::Skill { .. } | Command::Setup { .. } | Command::Hook { .. } => {
            unreachable!("sync commands are dispatched before runtime startup")
        }
        Command::Stats {
            action,
            since,
            month,
            daily,
            section,
            provider,
            refresh,
            failures,
            limit,
        } => {
            if action.is_some() || !refresh {
                unreachable!("non-refresh stats commands are dispatched before runtime startup")
            }
            let query = build_stats_query(since, month, daily, section, provider, failures, limit)?;
            let ctx = RuntimeContext::new(config)
                .map_err(|e| CliError::runtime(CliRuntimeErrorKind::ContextError, e))?;
            search::refresh_stale_budgets(&ctx, &search::UsageEndpoints::default(), true).await;
            emit_stats_query(&ctx.config.state_dir, &query, json)
        }
        Command::Mcp { public_only, .. } => {
            if public_only && config.proxy.is_active() {
                return Err(CliError::invalid_input(
                    "--public-only cannot be combined with --proxy",
                ));
            }
            let ctx = Arc::new(
                RuntimeContext::new(config)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::ContextError, e))?,
            );
            pleb::mcp::serve_stdio(ctx)
                .await
                .map_err(|e| CliError::runtime(CliRuntimeErrorKind::McpError, e))?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Fetch {
            command_line,
            arguments,
            ..
        } => {
            let FetchCommandLine {
                urls,
                referer,
                raw,
                expect_content_type,
                stage,
                output,
                concurrency,
                max_entries,
                jsonl,
                storage,
                output_dir,
                save_evidence,
            } = *command_line;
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
            let auth_source = storage.jar_source().map_err(CliError::invalid_input)?;
            let is_authenticated = auth_source.is_some();
            if output_dir.is_some() && !is_authenticated {
                return Err(CliError::invalid_input(
                    "--output-dir can only be used with --storage-state or --cookie-header",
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
            if is_stdin
                && auth_source
                    .as_ref()
                    .is_some_and(|(src, _)| src.reads_stdin())
            {
                return Err(CliError::invalid_input(
                    "--storage-state - / --cookie-header - cannot be combined with reading URLs from stdin ('-')",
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
            if save_evidence.is_some() {
                if batch_mode {
                    return Err(CliError::invalid_input(
                        "--save-evidence cannot be combined with batch mode",
                    ));
                }
                if matches!(render, RenderMode::Cef | RenderMode::Cdp) {
                    return Err(CliError::invalid_input(
                        "--save-evidence requires anonymous HTTP capture (cannot use --render cef or --render cdp)",
                    ));
                }
                if opts.source == pleb::policy::SourceMode::Literal {
                    return Err(CliError::invalid_input(
                        "--save-evidence requires default source acquisition (cannot use --source literal)",
                    ));
                }
                if !opts.stage_resources.is_empty() {
                    return Err(CliError::invalid_input(
                        "--save-evidence cannot be combined with --stage-resource",
                    ));
                }
                if opts.referer.is_some() {
                    return Err(CliError::invalid_input(
                        "--save-evidence requires anonymous public capture (cannot use --referer)",
                    ));
                }
                if opts.wait_for_selector.is_some() {
                    return Err(CliError::invalid_input(
                        "--save-evidence cannot be combined with --wait-for-selector",
                    ));
                }
                if config.proxy.is_active() {
                    return Err(CliError::invalid_input(
                        "--save-evidence requires direct public egress (cannot use --proxy)",
                    ));
                }
            }
            let checked_download =
                raw && (json || opts.expected_sha256.is_some() || expect_content_type.is_some());
            if raw && batch_mode {
                return Err(CliError::invalid_input(
                    "--raw cannot be combined with batch mode",
                ));
            }
            if checked_download && output.is_none() {
                return Err(CliError::invalid_input(
                    "--raw with --json or download checks requires --output <path>",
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
                if let Some(conflict) = opts.authenticated_render_conflict() {
                    return Err(CliError::invalid_input(conflict));
                }
                if render == RenderMode::Cdp && (raw || stage) {
                    return Err(CliError::invalid_input(
                        "--storage-state / --cookie-header cannot combine --render cdp with --raw or --stage",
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

            if render == RenderMode::Cdp && config.proxy.is_active() {
                return Err(CliError::from_fetch(FetchError::cdp_proxy_bypass()));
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

            let ctx = if let Some((jar_source, cd_host)) = auth_source {
                preflight_authenticated_context(
                    config,
                    &jar_source,
                    &cd_host,
                    &target_urls,
                    render == RenderMode::Cdp,
                    output_dir,
                )?
            } else {
                RuntimeContext::new(config)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::ContextError, e))?
            };

            if stage {
                let url = &target_urls[0];
                let res =
                    fetch::fetch_staged_asset(&ctx, url, opts.referer.as_deref(), respect_robots)
                        .await
                        .map_err(|err| {
                            CliError::from_fetch_with_auth(err, ctx.is_authenticated())
                        })?;
                if json {
                    print_json(&res)?;
                } else {
                    if !quiet {
                        eprintln_terminal_line(&staged_asset_cue(&res, ctx.is_authenticated()));
                    }
                    println_terminal(&res.staged_path);
                }
                return Ok(ExitCode::SUCCESS);
            }

            if raw {
                let url = &target_urls[0];
                let checks = checked_download.then_some(fetch::DownloadChecks {
                    expected_sha256: opts.expected_sha256.as_deref(),
                    expected_content_type: expect_content_type.as_deref(),
                });
                let res = fetch::fetch_raw_with_checks(&ctx, url, respect_robots, checks)
                    .await
                    .map_err(|err| CliError::from_fetch_with_auth(err, ctx.is_authenticated()))?;

                if !quiet && !json {
                    eprintln!(
                        "Status: {} | Time: {}ms | Bytes: {}",
                        res.status_code,
                        res.timing_ms,
                        res.bytes.len()
                    );
                }
                if let Some(ref path) = output {
                    write_cli_output_file(
                        path,
                        &res.bytes,
                        checked_download || ctx.is_authenticated(),
                    )?;
                    if json {
                        print_json(&serde_json::json!({
                            "url": res.url,
                            "final_url": res.final_url,
                            "status_code": res.status_code,
                            "content_type": res.content_type,
                            "byte_count": res.bytes.len(),
                            "acquired_sha256": res.acquired_sha256,
                        }))?;
                    }
                } else {
                    stdout_result(std::io::stdout().write_all(&res.bytes))?;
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
                    && opts.extract.find.is_none()
                    && opts.extract.sections.is_empty()
                    && !opts.extract.outline
                    && !stdout_is_saved_or_piped();
                if default_page {
                    opts.extract.max_bytes = Some(BATCH_BYTES);
                }
                let pipes_page = pipes_page && !metadata_only;
                if pipes_page {
                    reserve_cut_line(&mut opts.extract);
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
                let mut res = if let Some(ref collection) = save_evidence {
                    let capture_start = std::time::Instant::now();
                    let hist_ticket = if opts.suppress_history {
                        pleb::history::HistoryTicket::DISABLED
                    } else {
                        ctx.capture_history_ticket_async().await
                    };
                    let (receipt, acquired, canonical_projected) =
                        pleb::evidence::ops::capture_public_snapshot_with_acquired(
                            &ctx,
                            collection,
                            &display_url,
                            opts.expected_sha256.clone(),
                        )
                        .await
                        .map_err(CliError::from)?;
                    let raw_len = acquired.raw_bytes.len() as u64;
                    let acq_final_url = acquired.final_url.clone();
                    let acq_sha = acquired.acquired_sha256.clone();
                    let ev_link = pleb::history::EvidenceLinkReceipt {
                        collection: receipt.collection.to_string(),
                        snapshot_id: receipt.snapshot_id.to_string(),
                        citation: receipt.citation.clone(),
                    };
                    let projected_res = fetch::project_acquired_to_fetch_output(
                        &ctx,
                        acquired,
                        Some(canonical_projected),
                        &opts.extract,
                        capture_start,
                    )
                    .await;
                    match projected_res {
                        Ok(mut projected) => {
                            projected.evidence = Some(fetch::SavedEvidenceReceipt {
                                collection: receipt.collection.to_string(),
                                snapshot_id: receipt.snapshot_id.to_string(),
                                citation: receipt.citation,
                            });
                            fetch::record_save_evidence_fetch_history(
                                &ctx,
                                fetch::SaveEvidenceHistoryInput {
                                    out: Some(&projected),
                                    raw_bytes: raw_len,
                                    request_url: &display_url,
                                    final_url: Some(&acq_final_url),
                                    acquired_sha256: Some(&acq_sha),
                                    evidence: ev_link,
                                    error_kind: None,
                                    timing_ms: projected.timing_ms,
                                    options: &opts,
                                    history_ticket: hist_ticket,
                                },
                            )
                            .await;
                            projected
                        }
                        Err(err) => {
                            let kind = err.kind().to_string();
                            fetch::record_save_evidence_fetch_history(
                                &ctx,
                                fetch::SaveEvidenceHistoryInput {
                                    out: None,
                                    raw_bytes: raw_len,
                                    request_url: &display_url,
                                    final_url: Some(&acq_final_url),
                                    acquired_sha256: Some(&acq_sha),
                                    evidence: ev_link,
                                    error_kind: Some(kind),
                                    timing_ms: capture_start.elapsed().as_millis() as u64,
                                    options: &opts,
                                    history_ticket: hist_ticket,
                                },
                            )
                            .await;
                            return Err(CliError::from_fetch_with_auth(
                                err,
                                ctx.is_authenticated(),
                            ));
                        }
                    }
                } else {
                    fetch::fetch_target(&ctx, target, &opts)
                        .await
                        .map_err(|err| {
                            CliError::from_fetch_with_auth(err, ctx.is_authenticated())
                        })?
                };

                if jsonl {
                    let item = BatchItemResult::from_result(&display_url, Ok(res), metadata_only);
                    if let Some(ref path) = output {
                        let encoded = serde_json::to_string(&item).map_err(|e| {
                            CliError::runtime(CliRuntimeErrorKind::SerializationError, e)
                        })?;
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
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SerializationError, e))?;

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
                        res.feed_ends = None;
                    }
                    if !quiet {
                        let stderr_is_tty = std::io::stderr().is_terminal();
                        let mut block = String::new();
                        let mut push_line = |line: &str| {
                            block.push_str(&format_terminal_stderr_line(line, stderr_is_tty));
                            block.push('\n');
                        };
                        for cue in
                            fetch_stderr_cues(&res, &opts, ctx.is_authenticated(), metadata_only)
                        {
                            push_line(&cue);
                        }
                        if let Some(warning) = &res.warning {
                            push_line(&format!("Warning: {warning}"));
                        }
                        if metadata_only {
                            push_line(&format!(
                                "Bytes: {} | Truncated: {}",
                                res.content_bytes, res.truncated
                            ));
                        }
                        if let Some(next_offset) = res.next_offset {
                            push_line(&format!("Next-Offset: {next_offset}"));
                            if default_page {
                                push_line(&format!(
                                    "32 KiB limit. Continue with --offset {next_offset}, select --section or --focus, or pass --max-bytes <N> or --scope full."
                                ));
                            }
                        }
                        if let Some(ev) = &res.evidence {
                            push_line(&format!("Evidence: {}", ev.citation));
                        }
                        if res.cached {
                            push_line(&format!(
                                "Status: {} | Strategy: {} | Cached: true | Time: {}ms",
                                res.status_code, res.strategy, res.timing_ms
                            ));
                        } else {
                            push_line(&format!(
                                "Status: {} | Strategy: {} | Time: {}ms",
                                res.status_code, res.strategy, res.timing_ms
                            ));
                        }
                        block.push('\n');
                        eprint!("{block}");
                    }
                    if let Some(ref path) = output {
                        write_cli_output_file(
                            path,
                            res.content.as_bytes(),
                            ctx.is_authenticated(),
                        )?;
                    } else {
                        if pipes_page {
                            if let Some(line) = cut_line(
                                &opts.extract,
                                res.content_bytes,
                                res.slice_origin,
                                res.next_offset,
                            ) {
                                write_terminal_stdout(&line);
                            }
                        }
                        write_terminal_stdout(&res.content);
                    }
                }
                return Ok(ExitCode::SUCCESS);
            }

            let concurrency = concurrency.as_usize();
            let default_budget = opts.extract.max_bytes.is_none()
                && opts.extract.scope != pleb::extract::ExtractionScope::Full
                && (jsonl || !(json || stdout_is_saved_or_piped()));
            let mut count = Some(target_urls.len());
            let mut stdin_requests = None;
            if stream_stdin {
                let mut streaming = opts.clone();
                if default_budget {
                    streaming.extract.max_bytes = Some(BATCH_BYTES / 4 - 512);
                }
                let source = fetch::batch_stdin_requests(streaming, metadata_only)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::IoError, e))?;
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
                        && opts.extract.find.is_none()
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
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SerializationError, e))?;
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
                                s.feed_ends = None;
                                s.next_offset = next;
                                s.truncated = truncated;
                                s.slice_origin = pleb::extract::SliceOrigin {
                                    start_offset: manifest_offset,
                                    source_bytes: s.content_bytes,
                                    ..Default::default()
                                };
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
                                let framing = page.len().saturating_sub(s.content_bytes)
                                    + " | Truncated: true | Next-Offset: ".len()
                                    + usize::MAX.to_string().len();
                                s.limit_content(
                                    budget.saturating_sub(framing),
                                    format == OutputFormat::Markdown,
                                );
                                page = render(s);
                                if page.len() > budget {
                                    page = format!(
                                        "[{}/{}] [... truncated; fetch this URL separately]\n",
                                        i + 1,
                                        total
                                    );
                                    s.content_bytes = 0;
                                    s.truncated = true;
                                    s.next_offset = None;
                                    if let Some(ref mut find) = s.find_result {
                                        find.expanded = false;
                                    }
                                }
                                if page.len() > budget {
                                    return Err(CliError::invalid_input(
                                        "32 KiB batch budget exhausted; pass --max-bytes per URL",
                                    ));
                                }
                            }
                            if !quiet {
                                let target = if batch_is_authenticated {
                                    fetch::sanitize_diagnostic_origin(&s.url)
                                } else {
                                    fetch::diagnostic_path(&s.url)
                                };
                                if let Some(cue) = markdown_source_cue(source, &s.strategy) {
                                    eprintln_terminal_line(&format!("[{target}] {cue}"));
                                }
                                if let Some(ref find) = s.find_result {
                                    eprintln_terminal_line(&format!(
                                        "[{target}] {}",
                                        find_result_cue(find)
                                    ));
                                }
                                if s.feed_ends.is_some() {
                                    if let Some(cue) =
                                        feed_cue(s.content_bytes, s.truncated, entry_limit)
                                    {
                                        eprintln_terminal_line(&format!("[{target}] {cue}"));
                                    }
                                }
                                if let Some(ref warning) = s.warning {
                                    eprintln_terminal_line(&format!(
                                        "warning [{target}]: {warning}"
                                    ));
                                }
                            }
                            if printed_any {
                                write_terminal_stdout("\n");
                            }
                            write_terminal_stdout(&page);
                            printed_any = true;
                        }
                        BatchItemResult::Failure(f) => {
                            let mut msg =
                                plain_error_message(&f.error, f.exit_code, f.block_reason);
                            if batch_is_authenticated
                                && f.block_reason == Some(pleb::policy::BlockReason::LoginWall)
                            {
                                msg.push_str("; hint: ");
                                msg.push_str(CliError::AUTH_LOGIN_WALL_HINT);
                            }
                            eprintln_terminal_line(&format!("error [{}]: {msg}", f.url));
                            if pipes_page {
                                let budget = if capped {
                                    share.saturating_sub(usize::from(printed_any))
                                } else {
                                    usize::MAX
                                };
                                let row = format!("{}/{total} ", i + 1);
                                let text = format!("{}: {msg}", f.url);
                                let mut line = failure_line(&row, f.exit_code, &text);
                                if line.len() > budget {
                                    line = failure_line(&row, f.exit_code, "fetch separately");
                                }
                                if line.len() <= budget {
                                    if printed_any {
                                        write_terminal_stdout("\n");
                                    }
                                    write_terminal_stdout(&line);
                                    printed_any = true;
                                }
                            }
                        }
                    }
                }
            }

            Ok(ExitCode::from(exit_code))
        }
        Command::Extract { .. } => {
            unreachable!("extract is prepared in try_run_sync before runtime startup")
        }
        Command::Search { arguments, .. } => {
            let SearchPlan {
                query,
                options: opts,
                urls_only,
                read,
            } = arguments
                .validate()
                .map_err(|e| CliError::invalid_argument(e, Surface::CliSearch))?;
            let ctx = std::sync::Arc::new(
                RuntimeContext::new(config)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::ContextError, e))?,
            );
            let sites = if read.is_some() {
                fetch::public_egress(&ctx).map_err(|e| CliError::invalid_input(e.to_string()))?;
                search::resolve_search_read_sites(&query, opts.site.as_deref())
                    .map_err(CliError::invalid_input)?
            } else {
                Vec::new()
            };
            let response = search::search(&ctx, &query, &opts).await.map_err(|e| {
                CliError::runtime(CliRuntimeErrorKind::SearchError, e)
                    .with_hint(search::zero_key_search_hint(&ctx.config.state_dir))
            })?;
            let effective_limit = opts.limit.as_usize();
            if let Some(read_plan) = read {
                let mut prepared = search::prepare_search_read_requests(
                    &ctx,
                    &response.results,
                    &query,
                    sites,
                    &read_plan,
                )
                .map_err(|e| CliError::invalid_input(e.to_string()))?;
                prepared.set_history_parent_id(response.history_id.clone());
                let omitted = prepared.omitted;
                let items =
                    search::execute_search_read_requests(std::sync::Arc::clone(&ctx), prepared)
                        .await;
                if json {
                    print_json(&crate::cli_output::SearchReadCliOutput {
                        provider: response.provider,
                        providers_used: response.providers_used,
                        items,
                        timing_ms: response.timing_ms,
                        paced_ms: response.paced_ms,
                        collapsed_duplicates: response.collapsed_duplicates,
                        site_dropped_results: response.site_dropped_results,
                        omitted_results: omitted,
                        fallback_from: response.fallback_from,
                        cached: response.cached,
                    })?;
                } else {
                    if !quiet {
                        eprint_terminal_block(&format!(
                            "{}\n\n",
                            search::format_search_status_line(&response, effective_limit)
                        ));
                    }
                    let total = items.len();
                    if total == 0 {
                        println_terminal("No readable public results found.");
                    } else {
                        for (idx, item) in items.iter().enumerate() {
                            if idx > 0 {
                                println_terminal("\n---");
                            }
                            match item {
                                fetch::BatchItemResult::Success(row) => {
                                    println_terminal(&format!(
                                        "## [{}/{}] {}",
                                        idx + 1,
                                        total,
                                        row.final_url
                                    ));
                                    if let Some(title) = row.title.as_deref() {
                                        println_terminal(&format!("Title: {title}"));
                                    }
                                    println_terminal(&format!(
                                        "Status: {} | Strategy: {} | Bytes: {} | SHA-256: {}",
                                        row.status_code,
                                        row.strategy,
                                        row.content_bytes,
                                        row.acquired_sha256
                                    ));
                                    if let Some(body) = row.content.as_deref() {
                                        if !body.is_empty() {
                                            println_terminal(&format!("\n{body}"));
                                        }
                                    }
                                }
                                fetch::BatchItemResult::Failure(fail) => {
                                    println_terminal(&format!(
                                        "## [{}/{}] {}",
                                        idx + 1,
                                        total,
                                        fail.url
                                    ));
                                    println_terminal(&format!(
                                        "Error: {} (kind={})",
                                        fail.error, fail.kind
                                    ));
                                    if let Some(snippet) = &fail.search_snippet {
                                        if !snippet.title.is_empty() {
                                            println_terminal(&format!(
                                                "Search-Title: {}",
                                                snippet.title
                                            ));
                                        }
                                        if !snippet.snippet.is_empty() {
                                            println_terminal(&format!(
                                                "Search-Snippet: {}",
                                                snippet.snippet
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            } else if urls_only {
                if !quiet {
                    eprintln_terminal_line(&search::format_search_status_line(
                        &response,
                        effective_limit,
                    ));
                }
                if !response.results.is_empty() {
                    println_terminal(&search::format_urls_only(&response));
                }
            } else if json {
                print_json(&response)?;
            } else {
                if !quiet {
                    eprint_terminal_block(&format!(
                        "{}\n\n",
                        search::format_search_status_line(&response, effective_limit)
                    ));
                }
                println_terminal(&search::format_results(&response));
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Auth {
            action:
                AuthAction::Setup {
                    providers,
                    dialog,
                    decline,
                },
        } => {
            run_auth_setup(
                config,
                AuthSetupOptions {
                    providers,
                    dialog,
                    decline,
                },
                json,
            )
            .await
        }
        Command::Auth {
            action:
                AuthAction::Budget {
                    policy,
                    provider,
                    monthly,
                    once,
                    paid,
                    free,
                    clear,
                },
        } => {
            let request = AuthBudgetRequest {
                policy,
                provider,
                monthly,
                once,
                paid,
                free,
                clear,
            };
            run_auth_budget(config, request, json).await
        }
        Command::Auth { .. } => {
            unreachable!("sync auth commands are dispatched before runtime startup")
        }
        Command::Crawl {
            arguments, storage, ..
        } => {
            let auth_source = storage.jar_source().map_err(CliError::invalid_input)?;
            let CrawlPlan { url, options } = arguments.plan();
            let ctx = if let Some((jar_source, cd_host)) = auth_source {
                preflight_authenticated_context(
                    config,
                    &jar_source,
                    &cd_host,
                    std::slice::from_ref(&url),
                    false,
                    None,
                )?
            } else {
                RuntimeContext::new(config)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::ContextError, e))?
            };
            let result = crawl::crawl(&ctx, &url, options).await.map_err(|e| {
                match e.downcast::<FetchError>() {
                    Ok(fetch_err) => {
                        CliError::from_fetch_with_auth(fetch_err, ctx.is_authenticated())
                    }
                    Err(other) => {
                        if ctx.is_authenticated() {
                            CliError::runtime(
                                CliRuntimeErrorKind::CrawlError,
                                anyhow::anyhow!("authenticated crawl failed"),
                            )
                        } else {
                            CliError::runtime(CliRuntimeErrorKind::CrawlError, other)
                        }
                    }
                }
            })?;
            if json {
                print_json(&result)?;
            } else {
                let host = crawl::url_host_or_raw(&url);
                if !quiet {
                    eprint_terminal_block(&format!(
                        "Crawled {} pages in {:.1}s\n\n",
                        result.pages.len(),
                        result.timing_ms as f64 / 1000.0
                    ));
                }
                write_terminal_stdout(&crawl::format_crawl_output(&result, &host));
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Map { arguments, .. } => {
            let MapPlan { url, options } = arguments.plan();
            let ctx = RuntimeContext::new(config)
                .map_err(|e| CliError::runtime(CliRuntimeErrorKind::ContextError, e))?;
            let result = crawl::map(&ctx, &url, options).await.map_err(|e| {
                match e.downcast::<FetchError>() {
                    Ok(fetch_err) => CliError::from_fetch(fetch_err),
                    Err(other) => CliError::runtime(CliRuntimeErrorKind::MapError, other),
                }
            })?;
            if json {
                print_json(&result)?;
            } else {
                let host = crawl::url_host_or_raw(&url);
                if !quiet {
                    eprint_terminal_block(&format!(
                        "Found {} URLs in {:.1}s\n\n",
                        result.urls.len(),
                        result.timing_ms as f64 / 1000.0
                    ));
                }
                write_terminal_stdout(&crawl::format_map_output(&result, &host));
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn prepare_extract(
    config: RuntimeConfig,
    command_line: ExtractCommandLine,
    arguments: pleb::arguments::extract::ExtractArguments,
    quiet: bool,
    json: bool,
    pipes_page: bool,
) -> Result<PreparedExtract, CliError> {
    let ExtractCommandLine {
        input,
        expected_sha256,
        output,
        max_input_bytes,
        max_entries,
    } = command_line;
    let mut plan = arguments
        .validate()
        .map_err(|error| CliError::invalid_argument(error, Surface::CliExtract))?;
    if plan.metadata_only && !(json || plan.resource_manifest) {
        return Err(CliError::invalid_input(
            "--metadata-only requires --json or --resources manifest",
        ));
    }
    plan.options.max_entries = max_entries.map(|n| n.as_usize());
    let pipes_page = pipes_page && !plan.metadata_only;
    if pipes_page {
        reserve_cut_line(&mut plan.options);
    }
    let max_input_bytes = max_input_bytes.as_usize();
    let parsed_url = plan.base_url();
    // One byte past the limit detects oversized input.
    let read_limit = max_input_bytes.saturating_add(1);
    let raw_bytes = match input.as_deref() {
        None => read_bounded_stdin(read_limit)?,
        Some(p) if p == std::path::Path::new("-") => read_bounded_stdin(read_limit)?,
        Some(path) => {
            let file = std::fs::File::open(path)
                .map_err(|e| CliError::runtime(CliRuntimeErrorKind::IoError, e))?;
            let mut buf = Vec::new();
            file.take(read_limit as u64)
                .read_to_end(&mut buf)
                .map_err(|e| CliError::runtime(CliRuntimeErrorKind::IoError, e))?;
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
        fetch::infer_offline_content_type_for_bytes(
            input_ext.as_deref(),
            parsed_url.path(),
            &raw_bytes,
        )
        .to_string()
    });
    let prepared = fetch::PreparedOfflineInput::prepare(
        &raw_bytes,
        &parsed_url,
        initial_content_type,
        expected_sha256.as_ref(),
    )
    .map_err(CliError::from_fetch)?;

    let start = std::time::Instant::now();
    let manifest_offset = if plan.metadata_only && !json {
        std::mem::take(&mut plan.options.offset)
    } else {
        0
    };

    Ok(PreparedExtract {
        config,
        plan,
        output,
        raw_bytes,
        parsed_url,
        prepared,
        manifest_offset,
        start,
        quiet,
        json,
        pipes_page,
    })
}

async fn run_pdf_extract(prepared: PreparedExtract) -> Result<ExitCode, CliError> {
    let offline = fetch::extract_prepared_offline_bytes(
        &prepared.raw_bytes,
        &prepared.parsed_url,
        &prepared.prepared,
        &prepared.plan.options,
        prepared.plan.resource_manifest,
        prepared.config.pdf_worker_executable.as_deref(),
    )
    .await;
    finish_extract(&prepared, offline)
}

fn finish_extract(
    prepared: &PreparedExtract,
    offline: std::result::Result<fetch::OfflineExtractResult, fetch::OfflineExtractError>,
) -> Result<ExitCode, CliError> {
    let PreparedExtract {
        config,
        plan,
        output,
        raw_bytes,
        prepared: offline_input,
        manifest_offset,
        start,
        quiet,
        json,
        pipes_page,
        ..
    } = prepared;
    let quiet = *quiet;
    let json = *json;
    let metadata_only = plan.metadata_only;
    let extract_opts = &plan.options;
    let raw_byte_len = raw_bytes.len() as u64;
    let input_is_pdf = offline_input.is_pdf;

    let offline = match offline {
        Ok(res) => res,
        Err(err) => {
            let timing_ms = start.elapsed().as_millis() as u64;
            let (error_kind, detail) = match &err {
                fetch::OfflineExtractError::UnsupportedContent(msg) => {
                    ("unsupported_content", msg.clone())
                }
                fetch::OfflineExtractError::Extract(e) => (
                    if input_is_pdf {
                        "pdf_extract_error"
                    } else {
                        "extract_error"
                    },
                    e.to_string(),
                ),
            };
            pleb::stats::record_event(
                &config.state_dir,
                pleb::stats::StatsEvent::Extract {
                    surface: CallerSurface::Cli,
                    ok: false,
                    pdf: input_is_pdf,
                    error_kind: Some(error_kind.to_string()),
                    raw_bytes: raw_byte_len,
                    output_bytes: 0,
                    timing_ms,
                },
            );
            pleb::stats::record_extract_failure(
                &config.state_dir,
                CallerSurface::Cli,
                error_kind,
                plan.url.as_ref().map(url::Url::as_str),
                &detail,
                timing_ms,
            );
            return Err(match err {
                fetch::OfflineExtractError::UnsupportedContent(message) => CliError {
                    message,
                    kind: "unsupported_content_type",
                    hint: None,
                    block_reason: None,
                    exit_code: 5,
                },
                fetch::OfflineExtractError::Extract(e) => {
                    CliError::runtime(CliRuntimeErrorKind::ExtractError, e)
                }
            });
        }
    };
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
            *manifest_offset,
            extract_opts.max_bytes,
        );
        doc.feed_ends = None;
    }
    let content_bytes = doc.content.len();
    pleb::stats::record_event(
        &config.state_dir,
        pleb::stats::StatsEvent::Extract {
            surface: CallerSurface::Cli,
            ok: true,
            pdf: input_is_pdf || content_type.to_ascii_lowercase().contains("pdf"),
            error_kind: None,
            raw_bytes: raw_byte_len,
            output_bytes: content_bytes as u64,
            timing_ms,
        },
    );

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
            focus_outcome: doc.focus_outcome,
            focus_section: doc.focus_section.as_deref(),
            find_result: doc.find_result.as_ref(),
            warning: doc.warning.as_deref(),
            resources: &doc.resources,
            sections: &doc.section_matches,
            ui_gates: &doc.ui_gates,
        };
        let encoded = serde_json::to_string(&payload)
            .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SerializationError, e))?;
        if let Some(ref path) = output {
            write_file_atomic(path, format!("{encoded}\n").as_bytes())
                .map_err(|e| CliError::runtime(CliRuntimeErrorKind::IoError, e))?;
        } else {
            println!("{encoded}");
        }
    } else {
        if !quiet {
            let stderr_is_tty = std::io::stderr().is_terminal();
            let mut block = String::new();
            let mut push_line = |line: &str| {
                block.push_str(&format_terminal_stderr_line(line, stderr_is_tty));
                block.push('\n');
            };
            if let Some(title) = doc.title.as_ref().filter(|_| !metadata_only) {
                push_line(&format!("Title: {title}"));
            }
            if let Some(ref find) = doc.find_result {
                push_line(&find_result_cue(find));
            }
            if let Some(provenance) = pleb::extract::format_provenance_line(
                doc.published_date.as_deref(),
                doc.author.as_deref(),
            ) {
                push_line(&provenance);
            }
            if !metadata_only {
                if let Some(cue) = extract_opts.sections_cue(
                    doc.pre_slice_sections.as_ref(),
                    &doc.content,
                    Surface::CliExtract,
                ) {
                    push_line(&cue);
                }
            }
            if !plan.resource_manifest {
                if let Some(cue) = fetch::format_resource_cue(&doc.resources, Surface::CliExtract) {
                    push_line(&cue);
                }
            }
            if let Some(cue) = pleb::extract::format_ui_gates_cue(
                &doc.ui_gates,
                InDomRescue::for_document(extract_opts.format, extract_opts.scope, false),
                Surface::CliExtract,
            ) {
                push_line(&cue);
            }
            if doc.feed_ends.is_some() {
                if let Some(cue) = feed_cue(content_bytes, doc.truncated, extract_opts.max_entries)
                {
                    push_line(&cue);
                }
            }
            if let Some(ref warning) = doc.warning {
                push_line(&format!("Warning: {warning}"));
            }
            if metadata_only {
                push_line(&format!("Truncated: {}", doc.truncated));
            }
            if let Some(next_offset) = doc.next_offset {
                push_line(&format!("Next-Offset: {next_offset}"));
            }
            push_line(&format!("Bytes: {content_bytes} | Time: {timing_ms}ms"));
            block.push('\n');
            eprint!("{block}");
        }
        if let Some(ref path) = output {
            write_file_atomic(path, doc.content.as_bytes())
                .map_err(|e| CliError::runtime(CliRuntimeErrorKind::IoError, e))?;
        } else {
            if *pipes_page {
                if let Some(line) = cut_line(
                    extract_opts,
                    content_bytes,
                    doc.slice_origin,
                    doc.next_offset,
                ) {
                    write_terminal_stdout(&line);
                }
            }
            write_terminal_stdout(&doc.content);
        }
    }

    Ok(ExitCode::SUCCESS)
}

fn build_stats_query(
    since: Option<String>,
    month: Option<String>,
    daily: bool,
    section: Option<pleb::stats::StatsSection>,
    provider: Option<search::ConcreteProvider>,
    failures: bool,
    limit: Option<usize>,
) -> Result<pleb::stats::StatsQuery, CliError> {
    let window = match (since, month) {
        (Some(raw), None) => pleb::stats::StatsWindow::parse_since(&raw)
            .map_err(|e| CliError::invalid_input(e.to_string()))?,
        (None, Some(raw)) => pleb::stats::StatsWindow::parse_month(&raw)
            .map_err(|e| CliError::invalid_input(e.to_string()))?,
        (None, None) => pleb::stats::StatsWindow::default(),
        (Some(_), Some(_)) => {
            return Err(CliError::invalid_input(
                "--since cannot be combined with --month",
            ));
        }
    };
    if let Some(n) = limit {
        if n == 0 || n > pleb::stats::MAX_FAILURE_LOG_ENTRIES {
            return Err(CliError::invalid_input(format!(
                "--limit must be between 1 and {}",
                pleb::stats::MAX_FAILURE_LOG_ENTRIES
            )));
        }
    }
    let wants_failures =
        failures || limit.is_some() || matches!(section, Some(pleb::stats::StatsSection::Failures));
    if provider.is_some() && matches!(section, Some(pleb::stats::StatsSection::Failures)) {
        return Err(CliError::invalid_input(
            "--provider can only be used with --section search or --section all",
        ));
    }
    let effective_section = match (section, provider, wants_failures) {
        (Some(sec), Some(_), _)
            if !matches!(
                sec,
                pleb::stats::StatsSection::All | pleb::stats::StatsSection::Search
            ) =>
        {
            return Err(CliError::invalid_input(
                "--provider can only be used with --section search or --section all",
            ));
        }
        (Some(sec), _, _) => sec,
        (None, Some(_), _) => pleb::stats::StatsSection::Search,
        (None, None, true) => pleb::stats::StatsSection::Failures,
        (None, None, false) => pleb::stats::StatsSection::All,
    };
    Ok(pleb::stats::StatsQuery {
        window,
        daily,
        section: effective_section,
        provider: provider.map(|p| p.as_str().to_string()),
        include_failures: wants_failures,
        failure_limit: limit,
    })
}

fn emit_stats_query(
    state_dir: &Path,
    query: &pleb::stats::StatsQuery,
    json: bool,
) -> Result<ExitCode, CliError> {
    let report = pleb::stats::query_stats(state_dir, query)
        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::StatsError, e))?;
    if json {
        print_json(&report)?;
    } else {
        print!("{}", pleb::stats::format_stats_report(&report));
    }
    Ok(ExitCode::SUCCESS)
}

#[allow(clippy::too_many_arguments)]
fn run_sync_stats(
    state_dir: &Path,
    action: Option<StatsAction>,
    since: Option<String>,
    month: Option<String>,
    daily: bool,
    section: Option<pleb::stats::StatsSection>,
    provider: Option<search::ConcreteProvider>,
    refresh: bool,
    failures: bool,
    limit: Option<usize>,
    quiet: bool,
    json: bool,
) -> Result<ExitCode, CliError> {
    let has_query_flags = since.is_some()
        || month.is_some()
        || daily
        || section.is_some()
        || provider.is_some()
        || refresh
        || failures
        || limit.is_some();

    if let Some(action) = action {
        match action {
            StatsAction::Reset {
                before,
                failures: failures_only,
            } => {
                if has_query_flags {
                    return Err(CliError::invalid_input(
                        "query flags cannot be combined with `pleb stats reset`",
                    ));
                }
                let validated_before = match before.as_deref() {
                    Some(raw) => Some(
                        pleb::stats::validate_month_arg(raw).map_err(CliError::invalid_input)?,
                    ),
                    None => None,
                };
                let outcome =
                    pleb::stats::reset_stats(state_dir, validated_before.as_deref(), failures_only)
                        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::StatsError, e))?;
                if json {
                    print_json(&outcome)?;
                } else if !quiet {
                    if failures_only {
                        if outcome.failures_cleared {
                            println!("Cleared recent failure log.");
                        } else {
                            println!("No recent failure log to clear.");
                        }
                    } else if outcome.cleared_all {
                        if outcome.months_removed.is_empty()
                            && !outcome.journal_cleared
                            && !outcome.failures_cleared
                        {
                            println!("No usage stats to clear.");
                        } else {
                            let failure_note = if outcome.failures_cleared {
                                ", failure log cleared"
                            } else {
                                ""
                            };
                            println!(
                                "Cleared usage stats ({} month file(s) removed{failure_note}).",
                                outcome.months_removed.len()
                            );
                        }
                    } else if let Some(ref cutoff) = outcome.before {
                        let failure_note = if outcome.failures_pruned > 0 {
                            format!(", {} failure entry(ies) pruned", outcome.failures_pruned)
                        } else {
                            String::new()
                        };
                        println!(
                            "Pruned {} month file(s) before {cutoff}{failure_note}.",
                            outcome.months_removed.len()
                        );
                    }
                }
                return Ok(ExitCode::SUCCESS);
            }
            StatsAction::Config { failure_log } => {
                if has_query_flags {
                    return Err(CliError::invalid_input(
                        "query flags cannot be combined with `pleb stats config`",
                    ));
                }
                let effective = match failure_log {
                    Some(mode) => pleb::stats::set_failure_log_mode(state_dir, mode)
                        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::StatsError, e))?,
                    None => pleb::stats::resolve_stats_config(state_dir),
                };
                if json {
                    print_json(&effective)?;
                } else if !quiet {
                    print!("{}", pleb::stats::format_stats_config(&effective));
                }
                return Ok(ExitCode::SUCCESS);
            }
        }
    }

    let query = build_stats_query(since, month, daily, section, provider, failures, limit)?;
    emit_stats_query(state_dir, &query, json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth_command::validate_secret_input;
    use crate::cli_output::{cli_error_json, plain_cli_error};
    use pleb::auth::CredentialProvider;
    use pleb::fetch::FetchOptions;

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
        assert_eq!(
            markdown_source_cue(SourceMode::Auto, "feed_rewrite").as_deref(),
            Some("Using feed_rewrite. Pass --source literal for live HTML.")
        );
        assert!(markdown_source_cue(SourceMode::Literal, "feed_rewrite").is_none());
        assert!(markdown_source_cue(SourceMode::Negotiate, "feed_rewrite").is_none());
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
                source_bytes: content.len(),
                ..Default::default()
            },
            timing_ms: 0,
            content_bytes: content.len(),
            warning: None,
            focus_outcome: None,
            focus_section: None,
            find_result: None,
            content: Some(content),
            resources: vec![],
            sections: vec![],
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
            search_snippet: None,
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
            UiGatePresence,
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
            strategy: "http1".into(),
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
            focus_outcome: None,
            focus_section: None,
            find_result: None,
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
            evidence: None,
            history_projected_text_sha256: None,
            history_headings: Vec::new(),
            history_custody: Default::default(),
        };
        let options = FetchOptions::default();
        let authenticated = fetch_stderr_cues(&output, &options, true, false);
        assert_eq!(
            authenticated,
            [
                "Resources: 1 diagram — pass --resources manifest or --stage-resources <ids>",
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

    #[tokio::test]
    async fn cdp_with_proxy_fails_before_touching_output_dir() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static SEQ: AtomicUsize = AtomicUsize::new(9100);
        std::env::set_var("PLEB_NO_HOME_CEF", "1");
        std::env::set_var("PLEB_NO_KEYCHAIN", "1");

        let root = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let state_dir = root.join("state");
        let existing_out = root.join("existing_out");
        let missing_out = root.join("missing_out");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&existing_out).unwrap();
        std::fs::set_permissions(&existing_out, std::fs::Permissions::from_mode(0o755)).unwrap();

        let storage_path = root.join("storage.json");
        std::fs::write(
            &storage_path,
            br#"{"cookies":[{"name":"sid","value":"abc","domain":"example.com","path":"/","expires":-1,"httpOnly":true,"secure":true,"sameSite":"Lax"}]}"#,
        )
        .unwrap();

        for out_dir in [&existing_out, &missing_out] {
            let cli = Cli::try_parse_from([
                "pleb",
                "--state-dir",
                state_dir.to_str().unwrap(),
                "fetch",
                "--no-daemon",
                "--render",
                "cdp",
                "--cdp-url",
                "ws://127.0.0.1:9222/devtools/browser/test",
                "--proxy",
                "http://127.0.0.1:8080",
                "--storage-state",
                storage_path.to_str().unwrap(),
                "--cookie-domain",
                "example.com",
                "--output-dir",
                out_dir.to_str().unwrap(),
                "https://example.com/private",
            ])
            .unwrap();
            let config = build_runtime_config(&cli.command, &cli.global);
            let err = run(cli, config, false).await.unwrap_err();
            assert_eq!(err.exit_code, 8);
            assert_eq!(err.kind, "cdp_unavailable");
            assert!(err.message.contains("cannot be used with --proxy"));
        }

        let existing_mode = std::fs::metadata(&existing_out)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            existing_mode, 0o755,
            "existing --output-dir permissions must remain untouched on CDP+proxy refusal"
        );
        assert!(
            !missing_out.exists(),
            "missing --output-dir must not be created on CDP+proxy refusal"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plain_metadata_only_feed_batch_clears_feed_ends_before_budget_truncation() {
        use pleb::extract::{extract_document, ExtractOptions, ExtractionScope};

        let title = format!("{}ééé", "A".repeat(68));
        let rss = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel><title>{title}</title><link>https://example.org/</link><item><title>Entry</title><description>Body text</description></item></channel></rss>"#
        );
        let url = url::Url::parse("https://example.org/feed.xml").unwrap();
        let doc = extract_document(
            &rss,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        let mut s = batch_success(doc.content);
        s.title = doc.title;
        s.content_type = Some("application/rss+xml".into());
        s.feed_ends = doc.feed_ends;
        assert!(s.feed_ends.is_some());

        let (page, truncated, next) = plain_manifest(
            &mut s.title,
            s.content_type.as_deref(),
            &s.resources,
            ExtractionScope::Clean,
            0,
            None,
        );
        s.content_bytes = page.len();
        s.content = Some(page);
        s.feed_ends = None;
        s.next_offset = next;
        s.truncated = truncated;
        s.slice_origin = pleb::extract::SliceOrigin {
            source_bytes: s.content_bytes,
            ..Default::default()
        };
        s.limit_content(79, true);
        assert!(s.truncated);
        assert!(s.content_bytes <= 79);
    }

    #[test]
    fn runtime_sizing_selects_multi_thread_only_for_concurrent_commands() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).unwrap().command;
        assert!(needs_multi_thread_runtime(&parse(&[
            "pleb", "daemon", "run"
        ])));
        assert!(needs_multi_thread_runtime(&parse(&["pleb", "mcp"])));
        assert!(needs_multi_thread_runtime(&parse(&[
            "pleb",
            "crawl",
            "https://example.com"
        ])));
        assert!(needs_multi_thread_runtime(&parse(&[
            "pleb",
            "map",
            "https://example.com"
        ])));
        assert!(needs_multi_thread_runtime(&parse(&[
            "pleb",
            "fetch",
            "https://a.example",
            "https://b.example"
        ])));
        assert!(needs_multi_thread_runtime(&parse(&["pleb", "fetch", "-"])));

        assert!(!needs_multi_thread_runtime(&parse(&[
            "pleb",
            "fetch",
            "https://example.com"
        ])));
        assert!(!needs_multi_thread_runtime(&parse(&["pleb", "status"])));
        assert!(!needs_multi_thread_runtime(&parse(&[
            "pleb", "daemon", "status"
        ])));
        assert!(!needs_multi_thread_runtime(&parse(&[
            "pleb", "daemon", "stop"
        ])));
        assert!(!needs_multi_thread_runtime(&parse(&[
            "pleb", "session", "clear"
        ])));
        assert!(!needs_multi_thread_runtime(&parse(&[
            "pleb", "search", "rust"
        ])));
        assert!(!needs_multi_thread_runtime(&parse(&[
            "pleb",
            "stats",
            "--refresh"
        ])));
        assert!(!needs_multi_thread_runtime(&parse(&[
            "pleb",
            "evidence",
            "capture",
            "col",
            "https://example.com"
        ])));
    }

    #[test]
    fn sync_offline_extract_handles_non_pdf_and_defers_verified_pdf() {
        let url = url::Url::parse("https://example.com/doc").unwrap();
        let opts = pleb::extract::ExtractOptions::default();

        let html = b"<html><body><main><h1>Hi</h1><p>Sync path body.</p></main></body></html>";
        let Ok(sync_res) = fetch::try_extract_offline_bytes_sync(
            html,
            &url,
            "text/html".to_string(),
            &opts,
            false,
        )
        .expect("HTML must resolve synchronously") else {
            panic!("HTML extraction must succeed");
        };
        assert!(sync_res.document.content.contains("Sync path body."));

        let pdf = b"%PDF-1.7\n1 0 obj<<>>endobj\n%%EOF\n";
        assert!(
            fetch::try_extract_offline_bytes_sync(
                pdf,
                &url,
                "application/pdf".to_string(),
                &opts,
                false,
            )
            .is_none(),
            "verified PDF must defer to the supervised async worker"
        );
    }
}
