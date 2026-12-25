use std::collections::BTreeMap;
use std::process::ExitCode;

use pleb::arguments::SearchLimit;
use pleb::auth;
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::daemon::{daemon_status_json, processes::running_pleb_processes, DaemonStatusJson};
use pleb::evidence::{list_exposed_collections_readonly, ExposedEvidenceCollection};
use pleb::extract::pdf::{probe_pdf_worker_sandbox_status, PdfSandboxPosture, PdfSandboxStatus};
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

use crate::cli_output::{build_cdp_status, print_json, CdpStatusJson, CliError};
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
    pub(crate) pdf_sandbox: Option<PdfSandboxStatus>,
    pub(crate) search_providers: BTreeMap<String, SearchProviderStatus>,
    pub(crate) search_onboarding: SearchOnboarding,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) evidence_collections: Vec<ExposedEvidenceCollection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) live_search: Option<LiveSearchCheck>,
}

pub(crate) async fn run_doctor(
    config: RuntimeConfig,
    live: bool,
    quiet: bool,
    json: bool,
) -> Result<ExitCode, CliError> {
    let mut checks: Vec<DoctorCheck> = Vec::new();

    // 1. Binary & symlink stability.
    let resolved_bin = resolve_pleb_binary(None)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "pleb".to_string());
    let canonical_exe = std::env::current_exe().ok();
    let bin_is_symlink = std::fs::symlink_metadata(&resolved_bin)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    let bin_summary = if bin_is_symlink {
        format!(
            "{resolved_bin} (symlink -> {})",
            canonical_exe
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "resolved".to_string())
        )
    } else {
        resolved_bin.clone()
    };
    checks.push(DoctorCheck {
        name: "binary",
        status: CheckStatus::Ok,
        summary: bin_summary,
        remediation: None,
    });

    // 2. Harnesses, hooks, and read-only harness config diagnostics.
    let evidence_collections = list_exposed_collections_readonly(&config.state_dir);
    let harnesses = inspect_harness_registrations();
    let configured_harnesses: Vec<&str> = harnesses
        .iter()
        .filter(|h| h.status == "configured" || h.status == "present")
        .map(|h| h.target)
        .collect();
    let unconfigured_harnesses: Vec<&str> = harnesses
        .iter()
        .filter(|h| matches!(h.status, "not_configured" | "disabled"))
        .map(|h| h.target)
        .collect();
    if unconfigured_harnesses.is_empty() {
        checks.push(DoctorCheck {
            name: "harnesses",
            status: CheckStatus::Ok,
            summary: if configured_harnesses.is_empty() {
                "no local agent harnesses detected".to_string()
            } else {
                format!("detected/configured: {}", configured_harnesses.join(", "))
            },
            remediation: None,
        });
    } else {
        let mut summary = format!(
            "installed but not registered/enabled for MCP: {}",
            unconfigured_harnesses.join(", ")
        );
        if !configured_harnesses.is_empty() {
            summary.push_str(&format!(
                " (configured: {})",
                configured_harnesses.join(", ")
            ));
        }
        checks.push(DoctorCheck {
            name: "harnesses",
            status: CheckStatus::Warn,
            summary,
            remediation: Some(
                "Run `pleb setup` to register pleb MCP in detected harnesses.".into(),
            ),
        });
    }

    let claude_hook = inspect_claude_hooks(ClaudeScope::User);
    let claude_mcp_configured = harnesses
        .iter()
        .any(|h| h.target == "claude" && h.status == "configured");
    if let Some(ref hook) = claude_hook {
        match hook.status {
            "configured" => checks.push(DoctorCheck {
                name: "claude_hooks",
                status: CheckStatus::Ok,
                summary: format!(
                    "mode={} ({})",
                    hook.mode,
                    hook.detail.as_deref().unwrap_or("active")
                ),
                remediation: None,
            }),
            "partial" => checks.push(DoctorCheck {
                name: "claude_hooks",
                status: CheckStatus::Warn,
                summary: format!(
                    "partial hooks ({})",
                    hook.detail.as_deref().unwrap_or("missing pair")
                ),
                remediation: Some(
                    "Run `pleb setup --target claude` to install paired WebFetch + WebSearch hooks."
                        .into(),
                ),
            }),
            "not_configured" if claude_mcp_configured => checks.push(DoctorCheck {
                name: "claude_hooks",
                status: CheckStatus::Warn,
                summary: "pleb MCP registered in Claude Code without WebFetch/WebSearch hooks"
                    .to_string(),
                remediation: Some(
                    "Run `pleb setup --target claude` (or `--hooks fallback`) to wire Claude Code hooks."
                        .into(),
                ),
            }),
            _ => checks.push(DoctorCheck {
                name: "claude_hooks",
                status: CheckStatus::Ok,
                summary: format!("status={}", hook.status),
                remediation: None,
            }),
        }
    } else if claude_mcp_configured {
        checks.push(DoctorCheck {
            name: "claude_hooks",
            status: CheckStatus::Warn,
            summary: "pleb MCP registered in Claude Code without WebFetch/WebSearch hooks"
                .to_string(),
            remediation: Some(
                "Run `pleb setup --target claude` (or `--hooks fallback`) to wire Claude Code hooks."
                    .into(),
            ),
        });
    }

    let antigravity_hook = inspect_antigravity_hooks();
    if let Some(ref hook) = antigravity_hook {
        match hook.status {
            "configured" => checks.push(DoctorCheck {
                name: "antigravity_hooks",
                status: CheckStatus::Ok,
                summary: format!(
                    "mode={} ({})",
                    hook.mode,
                    hook.detail.as_deref().unwrap_or("active")
                ),
                remediation: None,
            }),
            "disabled" => checks.push(DoctorCheck {
                name: "antigravity_hooks",
                status: CheckStatus::Warn,
                summary: format!(
                    "disabled ({})",
                    hook.detail.as_deref().unwrap_or("pleb-websearch disabled")
                ),
                remediation: Some(
                    "Run `pleb setup --target antigravity` to re-enable or `--hooks none` to skip hooks."
                        .into(),
                ),
            }),
            _ => {}
        }
    }

    let harness_diagnostics = inspect_harness_diagnostics(
        std::path::Path::new(&resolved_bin),
        !evidence_collections.is_empty(),
    );
    for diag in &harness_diagnostics {
        checks.push(DoctorCheck {
            name: "harness_config",
            status: CheckStatus::Warn,
            summary: format!("{}: {}", diag.target, diag.summary),
            remediation: Some(diag.remediation.clone()),
        });
    }

    // 3. Installed bundled skills drift.
    let skills = probe_installed_skills();
    let stale_skills = skills.iter().filter(|s| s.status == "stale").count();
    let modified_skills = skills.iter().filter(|s| s.status == "modified").count();
    if skills.is_empty() {
        checks.push(DoctorCheck {
            name: "skills",
            status: CheckStatus::Warn,
            summary: "no bundled SKILL.md copies installed".to_string(),
            remediation: Some("Run `pleb skill install` (or `pleb setup`).".into()),
        });
    } else if stale_skills > 0 || modified_skills > 0 {
        checks.push(DoctorCheck {
            name: "skills",
            status: CheckStatus::Warn,
            summary: format!(
                "{} installed ({stale_skills} stale, {modified_skills} modified)",
                skills.len()
            ),
            remediation: Some(
                "Run `pleb skill install` (or `--force` to overwrite local edits).".into(),
            ),
        });
    } else {
        checks.push(DoctorCheck {
            name: "skills",
            status: CheckStatus::Ok,
            summary: format!("{} installed (all up to date)", skills.len()),
            remediation: None,
        });
    }

    // 4. Transport: Cronet, CEF, CDP, Daemon.
    let cronet_enabled = cfg!(feature = "cronet");
    checks.push(DoctorCheck {
        name: "cronet",
        status: if cronet_enabled {
            CheckStatus::Ok
        } else {
            CheckStatus::Warn
        },
        summary: if cronet_enabled {
            "enabled (Chromium TLS/HTTP2/QUIC)".to_string()
        } else {
            "disabled (http1 fallback)".to_string()
        },
        remediation: (!cronet_enabled)
            .then(|| "Rebuild with `--features cronet` for Chrome TLS/HTTP2/QUIC.".into()),
    });

    let cef_probe = config.probe_cef_renderer();
    let cef_renderer = cef_probe.to_status();
    match &cef_probe {
        RendererProbe::Ready(path) => checks.push(DoctorCheck {
            name: "cef_renderer",
            status: CheckStatus::Ok,
            summary: format!("ready ({})", path.display()),
            remediation: None,
        }),
        RendererProbe::NotInstalled => checks.push(DoctorCheck {
            name: "cef_renderer",
            status: CheckStatus::Ok,
            summary: "not installed (optional SPA escalation)".to_string(),
            remediation: None,
        }),
        RendererProbe::ProtocolMismatch {
            path,
            found,
            expected,
        } => checks.push(DoctorCheck {
            name: "cef_renderer",
            status: CheckStatus::Error,
            summary: format!(
                "protocol mismatch at {} (found {}, expected {expected})",
                path.display(),
                found.as_deref().unwrap_or("none")
            ),
            remediation: Some(format!("Rebuild with: {}", cef::rebuild_command_hint())),
        }),
    }

    let daemon = daemon_status_json(&config.state_dir).await;
    checks.push(DoctorCheck {
        name: "daemon",
        status: CheckStatus::Ok,
        summary: if daemon.running {
            format!(
                "running (pid {}, cronet_slots={}, cef_alive={})",
                daemon.pid.unwrap_or(0),
                daemon.cronet_slots,
                daemon.cef_renderers_alive
            )
        } else {
            "stopped (auto-starts on demand)".to_string()
        },
        remediation: None,
    });

    let processes = running_pleb_processes(daemon.pid.as_slice());
    let outdated: Vec<String> = processes
        .outdated
        .iter()
        .map(|process| match &process.parent {
            Some(parent) => format!("pid {} ({parent})", process.pid),
            None => format!("pid {}", process.pid),
        })
        .collect();
    checks.push(DoctorCheck {
        name: "processes",
        status: if outdated.is_empty() {
            CheckStatus::Ok
        } else {
            CheckStatus::Warn
        },
        summary: if outdated.is_empty() {
            format!("{} running (all on the installed binary)", processes.running)
        } else {
            format!(
                "{} of {} running on a replaced binary: {}",
                outdated.len(),
                processes.running,
                outdated.join(", ")
            )
        },
        remediation: (!outdated.is_empty()).then(|| {
            "MCP servers newer than 1.0.0-rc.13 switch on their next call; restart the listed app or session for older ones.".into()
        }),
    });

    let pdf_sandbox = probe_pdf_worker_sandbox_status();
    checks.push(DoctorCheck {
        name: "pdf_sandbox",
        status: if pdf_sandbox.posture.is_kernel_enforced() {
            CheckStatus::Ok
        } else {
            CheckStatus::Warn
        },
        summary: format!("{} ({})", pdf_sandbox.posture.as_str(), pdf_sandbox.detail),
        remediation: match pdf_sandbox.posture {
            PdfSandboxPosture::SeccompAllowlist | PdfSandboxPosture::Seatbelt => None,
            PdfSandboxPosture::DegradedEnosys => Some(
                "Kernel or container runtime disabled seccomp(2) (ENOSYS); run on a seccomp-enabled Linux kernel/container for full syscall allowlist isolation.".into(),
            ),
            PdfSandboxPosture::RlimitOnly => Some(
                "PDF worker is running with Layer 1 POSIX rlimit containment only (no nested kernel MAC sandbox); see SECURITY.md §3.3.".into(),
            ),
        },
    });

    // 5. Credentials vault, Keychain readability, CDP access, and search provider standing.
    let (search_providers, search_onboarding, cdp_renderer) =
        match auth::resolve_all_provider_results(&config.state_dir) {
            Ok(all_creds) => {
                let cdp_access = auth::cdp_access_status_from_results(&all_creds);
                let cdp_renderer = build_cdp_status(&config, cdp_access);
                let cred_errors: Vec<String> = all_creds
                    .iter()
                    .filter_map(|(provider, res)| {
                        res.as_ref()
                            .err()
                            .map(|err| format!("{}: {err}", provider.as_str()))
                    })
                    .collect();
                if cred_errors.is_empty() {
                    checks.push(DoctorCheck {
                        name: "credentials",
                        status: CheckStatus::Ok,
                        summary: "credential store readable".to_string(),
                        remediation: None,
                    });
                } else {
                    checks.push(DoctorCheck {
                        name: "credentials",
                        status: CheckStatus::Error,
                        summary: format!("credential errors: {}", cred_errors.join("; ")),
                        remediation: Some(
                            "Inspect Keychain access or `~/.pleb/credentials.json` (`0600`) and run `pleb auth status`."
                                .into(),
                        ),
                    });
                }
                let statuses =
                    search::search_provider_statuses_from_results(&config.state_dir, &all_creds);
                drop(all_creds);
                match statuses {
                    Ok(statuses) => {
                        let onboarding = search::search_onboarding(&config.state_dir, &statuses);
                        record_search_checks(&mut checks, &statuses, &onboarding);
                        (statuses, onboarding, cdp_renderer)
                    }
                    Err(err) => {
                        checks.push(DoctorCheck {
                            name: "search",
                            status: CheckStatus::Error,
                            summary: format!("failed to inspect search providers: {err:#}"),
                            remediation: Some(
                                "Run `pleb auth status` to inspect credentials.".into(),
                            ),
                        });
                        (
                            BTreeMap::new(),
                            SearchOnboarding::unknown(err),
                            cdp_renderer,
                        )
                    }
                }
            }
            Err(err) => {
                let cdp_renderer = build_cdp_status(&config, auth::CdpAccessStatus::default());
                checks.push(DoctorCheck {
                    name: "credentials",
                    status: CheckStatus::Error,
                    summary: format!("failed to read credential store: {err:#}"),
                    remediation: Some(
                        "Check Keychain unlock state or fix permissions/syntax on `~/.pleb/credentials.json` (`0600`)."
                            .into(),
                    ),
                });
                (
                    BTreeMap::new(),
                    SearchOnboarding::unknown(err),
                    cdp_renderer,
                )
            }
        };

    // 6. Exposed MCP evidence collections (side-effect-free; probed earlier for harness checks).
    checks.push(DoctorCheck {
        name: "evidence",
        status: CheckStatus::Ok,
        summary: if evidence_collections.is_empty() {
            "no MCP-exposed collections (CLI-only unless initialized with --mcp-access)".to_string()
        } else {
            let names: Vec<String> = evidence_collections
                .iter()
                .map(|c| format!("{} ({})", c.collection, c.mcp_access.as_str()))
                .collect();
            format!("MCP-exposed: {}", names.join(", "))
        },
        remediation: None,
    });

    // 7. Optional `--live` 1-query search smoke check (never pollutes research history).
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
                    Err(err) => LiveSearchCheck {
                        ok: false,
                        provider: None,
                        results: 0,
                        timing_ms: start.elapsed().as_millis() as u64,
                        error: Some(err.to_string()),
                    },
                }
            }
            Err(err) => LiveSearchCheck {
                ok: false,
                provider: None,
                results: 0,
                timing_ms: start.elapsed().as_millis() as u64,
                error: Some(err.to_string()),
            },
        };
        if probe.ok {
            checks.push(DoctorCheck {
                name: "live_search",
                status: CheckStatus::Ok,
                summary: format!(
                    "provider={} ({} result(s), {}ms)",
                    probe.provider.as_deref().unwrap_or("unknown"),
                    probe.results,
                    probe.timing_ms
                ),
                remediation: None,
            });
        } else {
            checks.push(DoctorCheck {
                name: "live_search",
                status: CheckStatus::Error,
                summary: format!(
                    "live search probe failed: {}",
                    probe.error.as_deref().unwrap_or("unknown error")
                ),
                remediation: Some(
                    "Check network connectivity and configured provider keys (`pleb auth status`)."
                        .into(),
                ),
            });
        }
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

    if json {
        print_json(&report)?;
    } else if !quiet {
        println!("pleb doctor ({})", report.version);
        for check in &report.checks {
            let tag = match check.status {
                CheckStatus::Ok => "ok",
                CheckStatus::Warn => "warn",
                CheckStatus::Error => "ERROR",
            };
            println!("  [{tag}] {}: {}", check.name, check.summary);
            if let Some(ref fix) = check.remediation {
                println!("        fix: {fix}");
            }
        }
        if ok {
            println!(
                "Doctor: ok ({} checks, {} warning(s))",
                report.checks.len(),
                warnings
            );
        } else {
            println!("Doctor: failed ({errors} error(s), {warnings} warning(s))");
        }
    }

    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn record_search_checks(
    checks: &mut Vec<DoctorCheck>,
    statuses: &BTreeMap<String, SearchProviderStatus>,
    onboarding: &SearchOnboarding,
) {
    let configured: Vec<&str> = statuses
        .iter()
        .filter(|(_, s)| s.configured)
        .map(|(name, _)| name.as_str())
        .collect();
    if configured.is_empty() {
        let status = if onboarding.state == SearchOnboardingState::Declined {
            CheckStatus::Ok
        } else {
            CheckStatus::Warn
        };
        checks.push(DoctorCheck {
            name: "search",
            status,
            summary: "no API keys configured (duckduckgo zero-key fallback only)".to_string(),
            remediation: (status == CheckStatus::Warn).then(|| {
                "Run `pleb auth import-env` or `pleb auth setup --dialog` to add a free-tier provider."
                    .into()
            }),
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
        .map(|(name, _)| name.as_str())
        .collect();
    let cooled: Vec<String> = statuses
        .iter()
        .filter(|(_, s)| s.configured && s.cooldown_remaining_secs > 0)
        .map(|(name, s)| format!("{name} ({}s)", s.cooldown_remaining_secs))
        .collect();

    let mut summary = configured.join(", ");
    if let Some(ref cov) = onboarding.coverage {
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
        if !caps.is_empty() {
            summary.push_str(&format!(" [{}]", caps.join(" + ")));
        }
    }
    if !exhausted.is_empty() {
        summary.push_str(&format!("; exhausted: {}", exhausted.join(", ")));
    }
    if !cooled.is_empty() {
        summary.push_str(&format!("; cooldown: {}", cooled.join(", ")));
    }

    let all_exhausted = exhausted.len() == configured.len();
    checks.push(DoctorCheck {
        name: "search",
        status: if all_exhausted || !exhausted.is_empty() || !cooled.is_empty() {
            CheckStatus::Warn
        } else {
            CheckStatus::Ok
        },
        summary,
        remediation: (!exhausted.is_empty()).then(|| {
            "Run `pleb auth budget` to inspect remaining credits or add another search provider."
                .into()
        }),
    });
}
