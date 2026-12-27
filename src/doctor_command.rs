use std::collections::BTreeMap;
use std::process::ExitCode;

use pleb::arguments::SearchLimit;
use pleb::auth;
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::daemon::{daemon_status_json, processes::running_pleb_processes, DaemonStatusJson};
use pleb::evidence::{list_exposed_collections_readonly, ExposedEvidenceCollection};
use pleb::extract::pdf::{measure_pdf_worker_sandbox, PdfContainmentReport, PdfWorkerProbeStatus};
use pleb::search::{
    self, BudgetStanding, SearchOnboarding, SearchOnboardingState, SearchOptions,
    SearchProviderStatus,
};
use pleb::setup::{
    inspect_antigravity_hooks, inspect_claude_hooks, inspect_harness_diagnostics,
    inspect_harness_registrations, resolve_pleb_binary, ClaudeScope, HarnessDiagnostic,
    HarnessSetupResult, HookSetupResult,
};
use pleb::transport::cef::{self, RendererProbe, RendererStatus};
use serde::Serialize;

use crate::cli_output::{
    build_cdp_status, emit_output, format_coverage_caps, CdpStatusJson, CliError,
};
use crate::skill_setup_command::{probe_installed_skills, SkillStatusEntry};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckStatus {
    Ok,
    Warn,
    Error,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct DoctorCheck {
    pub(crate) name: &'static str,
    pub(crate) status: CheckStatus,
    pub(crate) summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) remediation: Option<String>,
}

impl DoctorCheck {
    fn ok(name: &'static str, summary: impl Into<String>) -> Self {
        Self {
            name,
            status: CheckStatus::Ok,
            summary: summary.into(),
            remediation: None,
        }
    }
    fn warn(name: &'static str, summary: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            name,
            status: CheckStatus::Warn,
            summary: summary.into(),
            remediation: Some(fix.into()),
        }
    }
    fn err(name: &'static str, summary: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            name,
            status: CheckStatus::Error,
            summary: summary.into(),
            remediation: Some(fix.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct LiveSearchCheck {
    pub(crate) ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) provider: Option<String>,
    pub(crate) results: usize,
    pub(crate) timing_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct DoctorReport {
    pub(crate) ok: bool,
    pub(crate) version: &'static str,
    pub(crate) binary: String,
    pub(crate) state_dir: String,
    pub(crate) checks: Vec<DoctorCheck>,
    pub(crate) harnesses: Vec<HarnessSetupResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) claude_hook: Option<HookSetupResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) antigravity_hook: Option<HookSetupResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) harness_diagnostics: Vec<HarnessDiagnostic>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) skills: Vec<SkillStatusEntry>,
    pub(crate) cronet_enabled: bool,
    pub(crate) cef_renderer: RendererStatus,
    pub(crate) cdp_renderer: CdpStatusJson,
    pub(crate) daemon: DaemonStatusJson,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pdf_sandbox: Option<PdfContainmentReport>,
    pub(crate) search_providers: BTreeMap<String, SearchProviderStatus>,
    pub(crate) search_onboarding: SearchOnboarding,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) evidence_collections: Vec<ExposedEvidenceCollection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) live_search: Option<LiveSearchCheck>,
}

fn failed_live_search(start: std::time::Instant, error: impl std::fmt::Display) -> LiveSearchCheck {
    LiveSearchCheck {
        ok: false,
        provider: None,
        results: 0,
        timing_ms: start.elapsed().as_millis() as u64,
        error: Some(error.to_string()),
    }
}

pub(crate) async fn run_doctor(
    config: RuntimeConfig,
    live: bool,
    quiet: bool,
    json: bool,
) -> Result<ExitCode, CliError> {
    let mut checks = Vec::new();
    let resolved_bin = resolve_pleb_binary(None)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "pleb".to_string());
    let bin_summary =
        if std::fs::symlink_metadata(&resolved_bin).is_ok_and(|m| m.file_type().is_symlink()) {
            let target = std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "resolved".to_string());
            format!("{resolved_bin} (symlink -> {target})")
        } else {
            resolved_bin.clone()
        };
    checks.push(DoctorCheck::ok("binary", bin_summary));

    let evidence_collections = list_exposed_collections_readonly(&config.state_dir);
    let harnesses = inspect_harness_registrations();
    let pick = |wanted: &[&str]| -> Vec<&str> {
        harnesses
            .iter()
            .filter(|h| wanted.contains(&h.status))
            .map(|h| h.target)
            .collect()
    };
    let configured_h = pick(&["configured", "present"]);
    let unconfigured_h = pick(&["not_configured", "disabled"]);
    let invalid_h = pick(&["null", "malformed", "unreadable"]);
    checks.push(if !invalid_h.is_empty() {
        DoctorCheck::warn(
            "harnesses",
            format!("unusable MCP registrations: {}", invalid_h.join(", ")),
            "Check the indicated configuration files and correct the pleb command and arguments before running setup.",
        )
    } else if unconfigured_h.is_empty() {
        let msg = if configured_h.is_empty() {
            "no local agent harnesses detected".into()
        } else {
            format!("detected/configured: {}", configured_h.join(", "))
        };
        DoctorCheck::ok("harnesses", msg)
    } else {
        let extra = if configured_h.is_empty() {
            String::new()
        } else {
            format!(" (configured: {})", configured_h.join(", "))
        };
        DoctorCheck::warn(
            "harnesses",
            format!(
                "installed but not registered/enabled for MCP: {}{extra}",
                unconfigured_h.join(", ")
            ),
            "Run `pleb setup` to register pleb MCP in detected harnesses.",
        )
    });

    let claude_hook = inspect_claude_hooks(ClaudeScope::User);
    let claude_mcp = harnesses
        .iter()
        .any(|h| h.target == "claude" && h.status == "configured");
    let hook_ok = |name, h: &HookSetupResult| {
        DoctorCheck::ok(
            name,
            format!(
                "mode={} ({})",
                h.mode,
                h.detail.as_deref().unwrap_or("active")
            ),
        )
    };
    match claude_hook.as_ref() {
        Some(h) if h.status == "configured" => checks.push(hook_ok("claude_hooks", h)),
        Some(h) if h.status == "partial" => checks.push(DoctorCheck::warn(
            "claude_hooks",
            format!(
                "partial hooks ({})",
                h.detail.as_deref().unwrap_or("missing pair")
            ),
            "Run `pleb setup --target claude` to install paired WebFetch + WebSearch hooks.",
        )),
        Some(h) if h.status != "not_configured" => checks.push(DoctorCheck::ok(
            "claude_hooks",
            format!("status={}", h.status),
        )),
        _ if claude_mcp => checks.push(DoctorCheck::warn(
            "claude_hooks",
            "pleb MCP registered in Claude Code without WebFetch/WebSearch hooks",
            "Run `pleb setup --target claude` (or `--hooks fallback`) to wire Claude Code hooks.",
        )),
        Some(h) => checks.push(DoctorCheck::ok(
            "claude_hooks",
            format!("status={}", h.status),
        )),
        None => {}
    }

    let antigravity_hook = inspect_antigravity_hooks();
    if let Some(ref h) = antigravity_hook {
        match h.status {
            "configured" => checks.push(hook_ok("antigravity_hooks", h)),
            "disabled" => checks.push(DoctorCheck::warn(
                "antigravity_hooks",
                format!("disabled ({})", h.detail.as_deref().unwrap_or("pleb-websearch disabled")),
                "Run `pleb setup --target antigravity` to re-enable or `--hooks none` to skip hooks.",
            )),
            _ => {}
        }
    }

    let harness_diagnostics = inspect_harness_diagnostics(
        std::path::Path::new(&resolved_bin),
        !evidence_collections.is_empty(),
    );
    for d in &harness_diagnostics {
        checks.push(DoctorCheck::warn(
            "harness_config",
            format!("{}: {}", d.target, d.summary),
            &d.remediation,
        ));
    }

    let skills = probe_installed_skills();
    let stale = skills.iter().filter(|s| s.status == "stale").count();
    let modified = skills.iter().filter(|s| s.status == "modified").count();
    checks.push(if skills.is_empty() {
        DoctorCheck::warn(
            "skills",
            "no bundled SKILL.md copies installed",
            "Run `pleb skill install` (or `pleb setup`).",
        )
    } else if stale > 0 || modified > 0 {
        DoctorCheck::warn(
            "skills",
            format!(
                "{} installed ({stale} stale, {modified} modified)",
                skills.len()
            ),
            "Run `pleb skill install` (or `--force` to overwrite local edits).",
        )
    } else {
        DoctorCheck::ok(
            "skills",
            format!("{} installed (all up to date)", skills.len()),
        )
    });

    let cronet_enabled = cfg!(feature = "cronet");
    checks.push(if cronet_enabled {
        DoctorCheck::ok("cronet", "enabled (Chromium TLS/HTTP2/QUIC)")
    } else {
        DoctorCheck::warn(
            "cronet",
            "disabled (http1 fallback)",
            "Rebuild with `--features cronet` for Chrome TLS/HTTP2/QUIC.",
        )
    });

    let cef_probe = config.probe_cef_renderer();
    let cef_renderer = cef_probe.to_status();
    checks.push(match &cef_probe {
        RendererProbe::Ready(p) => {
            DoctorCheck::ok("cef_renderer", format!("ready ({})", p.display()))
        }
        RendererProbe::NotInstalled => {
            DoctorCheck::ok("cef_renderer", "not installed (optional SPA escalation)")
        }
        RendererProbe::ProtocolMismatch {
            path,
            found,
            expected,
        } => DoctorCheck::err(
            "cef_renderer",
            format!(
                "protocol mismatch at {} (found {}, expected {expected})",
                path.display(),
                found.as_deref().unwrap_or("none")
            ),
            format!("Rebuild with: {}", cef::rebuild_command_hint()),
        ),
    });

    let daemon = daemon_status_json(&config.state_dir).await;
    checks.push(DoctorCheck::ok(
        "daemon",
        if daemon.running {
            format!(
                "running (pid {}, cronet_slots={}, cef_alive={})",
                daemon.pid.unwrap_or(0),
                daemon.cronet_slots,
                daemon.cef_renderers_alive
            )
        } else {
            "stopped (auto-starts on demand)".into()
        },
    ));

    let processes = running_pleb_processes(daemon.pid.as_slice());
    let outdated: Vec<String> = processes
        .outdated
        .iter()
        .map(|p| match &p.parent {
            Some(parent) => format!("pid {} ({parent})", p.pid),
            None => format!("pid {}", p.pid),
        })
        .collect();
    checks.push(if outdated.is_empty() {
        DoctorCheck::ok("processes", format!("{} running (all on the installed binary)", processes.running))
    } else {
        DoctorCheck::warn(
            "processes",
            format!("{} of {} running on a replaced binary: {}", outdated.len(), processes.running, outdated.join(", ")),
            "MCP servers newer than 1.0.0-rc.13 switch on their next call; restart the listed app or session for older ones.",
        )
    });

    let pdf_sandbox = measure_pdf_worker_sandbox(config.pdf_worker_executable.as_deref()).await;
    let pdf_summary = pdf_sandbox.summary();
    checks.push(match pdf_sandbox.worker_status {
        PdfWorkerProbeStatus::Confirmed => DoctorCheck::ok("pdf_sandbox", pdf_summary),
        PdfWorkerProbeStatus::Limited => DoctorCheck::warn(
            "pdf_sandbox",
            pdf_summary,
            "Use a host that permits Seatbelt or seccomp for additional worker isolation.",
        ),
        PdfWorkerProbeStatus::Failed => DoctorCheck::err(
            "pdf_sandbox",
            pdf_summary,
            "Check that the PDF worker can launch and apply its resource limits.",
        ),
        PdfWorkerProbeStatus::Unknown | PdfWorkerProbeStatus::TimedOut => DoctorCheck::warn(
            "pdf_sandbox",
            pdf_summary,
            "Retry doctor with a matching worker binary before relying on PDF isolation.",
        ),
    });

    let (search_providers, search_onboarding, cdp_renderer) =
        inspect_credentials_and_search(&config, &mut checks);

    checks.push(DoctorCheck::ok(
        "evidence",
        if evidence_collections.is_empty() {
            "no MCP-exposed collections (CLI-only unless initialized with --mcp-access)".into()
        } else {
            let names: Vec<String> = evidence_collections
                .iter()
                .map(|c| format!("{} ({})", c.collection, c.mcp_access.as_str()))
                .collect();
            format!("MCP-exposed: {}", names.join(", "))
        },
    ));

    let live_search = if live {
        let start = std::time::Instant::now();
        let mut probe_config = config.clone();
        probe_config.no_history = true;
        let probe = match RuntimeContext::new(probe_config) {
            Ok(ctx) => {
                let opts = SearchOptions {
                    limit: SearchLimit::new(1).expect("1 is within SearchLimit"),
                    no_cache: true,
                    ..SearchOptions::default()
                };
                match search::search(&ctx, "rust programming language", &opts).await {
                    Ok(resp) => LiveSearchCheck {
                        ok: true,
                        provider: Some(resp.provider.to_string()),
                        results: resp.results.len(),
                        timing_ms: resp.timing_ms,
                        error: None,
                    },
                    Err(err) => failed_live_search(start, err),
                }
            }
            Err(err) => failed_live_search(start, err),
        };
        checks.push(if probe.ok {
            DoctorCheck::ok(
                "live_search",
                format!(
                    "provider={} ({} result(s), {}ms)",
                    probe.provider.as_deref().unwrap_or("unknown"),
                    probe.results,
                    probe.timing_ms
                ),
            )
        } else {
            DoctorCheck::err(
                "live_search",
                format!(
                    "live search probe failed: {}",
                    probe.error.as_deref().unwrap_or("unknown error")
                ),
                "Check network connectivity and configured provider keys (`pleb auth status`).",
            )
        });
        Some(probe)
    } else {
        None
    };

    let errors = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Error)
        .count();
    let warnings = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Warn)
        .count();
    let ok = errors == 0;
    let report = DoctorReport {
        ok,
        version: env!("CARGO_PKG_VERSION"),
        binary: resolved_bin,
        state_dir: config.state_dir.display().to_string(),
        checks,
        harnesses,
        claude_hook,
        antigravity_hook,
        harness_diagnostics,
        skills,
        cronet_enabled,
        cef_renderer,
        cdp_renderer,
        daemon,
        pdf_sandbox: Some(pdf_sandbox),
        search_providers,
        search_onboarding,
        evidence_collections,
        live_search,
    };
    emit_output(json, quiet, &report, |report| {
        println!("pleb doctor ({})", report.version);
        for c in &report.checks {
            let tag = match c.status {
                CheckStatus::Ok => "ok",
                CheckStatus::Warn => "warn",
                CheckStatus::Error => "ERROR",
            };
            println!("  [{tag}] {}: {}", c.name, c.summary);
            if let Some(ref fix) = c.remediation {
                println!("        fix: {fix}");
            }
        }
        if ok {
            println!(
                "Doctor: ok ({} checks, {warnings} warning(s))",
                report.checks.len()
            );
        } else {
            println!("Doctor: failed ({errors} error(s), {warnings} warning(s))");
        }
    })?;
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn inspect_credentials_and_search(
    config: &RuntimeConfig,
    checks: &mut Vec<DoctorCheck>,
) -> (
    BTreeMap<String, SearchProviderStatus>,
    SearchOnboarding,
    CdpStatusJson,
) {
    let all_creds = match auth::resolve_all_provider_results(&config.state_dir) {
        Ok(creds) => creds,
        Err(err) => {
            checks.push(DoctorCheck::err(
                "credentials",
                format!("failed to read credential store: {err:#}"),
                "Check Keychain unlock state or fix permissions/syntax on `~/.pleb/credentials.json` (`0600`).",
            ));
            return (
                BTreeMap::new(),
                SearchOnboarding::unknown(err),
                build_cdp_status(config, auth::CdpAccessStatus::default()),
            );
        }
    };
    let cdp_renderer = build_cdp_status(config, auth::cdp_access_status_from_results(&all_creds));
    let cred_errors: Vec<String> = all_creds
        .iter()
        .filter_map(|(p, r)| r.as_ref().err().map(|e| format!("{}: {e}", p.as_str())))
        .collect();
    checks.push(if cred_errors.is_empty() {
        DoctorCheck::ok("credentials", "credential store readable")
    } else {
        DoctorCheck::err(
            "credentials",
            format!("credential errors: {}", cred_errors.join("; ")),
            "Inspect Keychain access or `~/.pleb/credentials.json` (`0600`) and run `pleb auth status`.",
        )
    });
    let statuses = search::search_provider_statuses_from_results(&config.state_dir, &all_creds);
    drop(all_creds);
    match statuses {
        Ok(statuses) => {
            let onboarding = search::search_onboarding(&config.state_dir, &statuses);
            record_search_checks(checks, &statuses, &onboarding);
            (statuses, onboarding, cdp_renderer)
        }
        Err(err) => {
            checks.push(DoctorCheck::err(
                "search",
                format!("failed to inspect search providers: {err:#}"),
                "Run `pleb auth status` to inspect credentials.",
            ));
            (
                BTreeMap::new(),
                SearchOnboarding::unknown(err),
                cdp_renderer,
            )
        }
    }
}

fn record_search_checks(
    checks: &mut Vec<DoctorCheck>,
    statuses: &BTreeMap<String, SearchProviderStatus>,
    onboarding: &SearchOnboarding,
) {
    let configured: Vec<&str> = statuses
        .iter()
        .filter(|(_, s)| s.configured)
        .map(|(n, _)| n.as_str())
        .collect();
    if configured.is_empty() {
        checks.push(if onboarding.state == SearchOnboardingState::Declined {
            DoctorCheck::ok("search", "no API keys configured (duckduckgo zero-key fallback only)")
        } else {
            DoctorCheck::warn(
                "search",
                "no API keys configured (duckduckgo zero-key fallback only)",
                "Run `pleb auth import-env` or `pleb auth setup --dialog` to add a free-tier provider.",
            )
        });
        return;
    }
    let exhausted: Vec<&str> = statuses
        .iter()
        .filter(|(_, s)| {
            s.configured
                && s.budget
                    .as_ref()
                    .is_some_and(|b| b.standing == BudgetStanding::Exhausted)
        })
        .map(|(n, _)| n.as_str())
        .collect();
    let cooled: Vec<String> = statuses
        .iter()
        .filter(|(_, s)| s.configured && s.cooldown_remaining_secs > 0)
        .map(|(n, s)| format!("{n} ({}s)", s.cooldown_remaining_secs))
        .collect();
    let mut summary = configured.join(", ");
    if let Some(caps) = onboarding
        .coverage
        .as_ref()
        .and_then(|c| format_coverage_caps(c.exact, c.semantic, c.unmetered))
    {
        summary.push_str(&format!(" [{caps}]"));
    }
    if !exhausted.is_empty() {
        summary.push_str(&format!("; exhausted: {}", exhausted.join(", ")));
    }
    if !cooled.is_empty() {
        summary.push_str(&format!("; cooldown: {}", cooled.join(", ")));
    }
    checks.push(if !exhausted.is_empty() {
        DoctorCheck::warn(
            "search",
            summary,
            "Run `pleb auth budget` to inspect remaining credits or add another search provider.",
        )
    } else if !cooled.is_empty() {
        DoctorCheck {
            name: "search",
            status: CheckStatus::Warn,
            summary,
            remediation: None,
        }
    } else {
        DoctorCheck::ok("search", summary)
    });
}
