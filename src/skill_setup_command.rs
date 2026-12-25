use std::io::Read;
use std::path::PathBuf;

use pleb::fetch;
use pleb::search::SearchOnboardingState;
use pleb::setup;
use pleb::surface::CliRuntimeErrorKind;
use pleb::transport::cef::{self, RendererProbe};
use serde::Serialize;

use crate::cli_output::{write_file_atomic, CliError};

pub(crate) const BUNDLED_SKILL_MD: &str = include_str!("../skills/pleb/SKILL.md");
const SKILL_CHECKSUM_FILE: &str = ".pleb-skill.sha256";
const PRIOR_RELEASE_SKILL_SHA256: &str =
    "d7a6b99d7159e6870ced58d5cd7ed690eab1ee8539786f15396d6bcccc59b827";
const MAX_SKILL_BYTES: u64 = 1024 * 1024;

#[derive(Serialize)]
pub(crate) struct SkillStatusEntry {
    pub(crate) path: String,
    pub(crate) status: &'static str,
}

#[derive(Serialize)]
pub(crate) struct SkillInstallEntry {
    pub(crate) path: String,
    pub(crate) status: &'static str,
}

fn resolve_home_dir() -> Result<PathBuf, CliError> {
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty());
    #[cfg(windows)]
    let home = home.or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()));
    home.map(PathBuf::from).ok_or_else(|| {
        CliError::runtime(
            CliRuntimeErrorKind::SkillError,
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

pub(crate) fn resolve_setup_skill_targets(
    target: setup::SetupTarget,
) -> Result<Vec<PathBuf>, CliError> {
    match target {
        setup::SetupTarget::All => resolve_skill_install_targets(None),
        setup::SetupTarget::Claude => Ok(vec![resolve_home_dir()?.join(".claude/skills/pleb")]),
        setup::SetupTarget::Codex => Ok(vec![resolve_codex_skill_target()?]),
        setup::SetupTarget::Antigravity => {
            Ok(vec![resolve_home_dir()?.join(".gemini/config/skills/pleb")])
        }
        setup::SetupTarget::Opencode => Ok(vec![
            resolve_home_dir()?.join(".config/opencode/skills/pleb")
        ]),
        setup::SetupTarget::Gemini => {
            Ok(vec![resolve_home_dir()?.join(".gemini/config/skills/pleb")])
        }
        setup::SetupTarget::Cursor | setup::SetupTarget::ClaudeDesktop => {
            Ok(vec![resolve_home_dir()?.join(".agents/skills/pleb")])
        }
    }
}

pub(crate) fn print_setup_report(report: &setup::SetupReport, cef_probe: &RendererProbe) {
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
        if hook.mode == "redirect" && matches!(hook.status, "configured" | "planned") {
            println!("    effect: PreToolUse redirects Claude Code WebFetch and WebSearch calls to pleb.");
            println!("    undo: switch to fallback-only with `pleb setup --target claude --hooks fallback` or remove with `pleb setup --target claude --hooks redirect --remove`.");
        }
    }
    if let Some(ref hook) = report.antigravity_hook {
        let mut line = format!(
            "  antigravity hook ({}, mode={}): {}",
            hook.status, hook.mode, hook.settings_path
        );
        if let Some(ref detail) = hook.detail {
            line.push_str(&format!(" ({detail})"));
        }
        println!("{line}");
        if let Some(effect) = hook.effect {
            println!("    effect: {effect}");
        }
        if let Some(undo) = hook.undo {
            println!("    undo: {undo}");
        }
    }
    for perm in &report.permissions {
        let path_part = perm
            .settings_path
            .as_deref()
            .map(|p| format!(": {p}"))
            .unwrap_or_default();
        let mut line = format!(
            "  {} permissions ({}){}",
            perm.target, perm.status, path_part
        );
        if let Some(ref detail) = perm.detail {
            line.push_str(&format!(" ({detail})"));
        }
        println!("{line}");
        if let Some(effect) = perm.effect {
            println!("    effect: {effect}");
        }
        if let Some(undo) = perm.undo {
            println!("    undo: {undo}");
        }
    }
    if report
        .search_onboarding
        .as_ref()
        .is_some_and(|onboarding| onboarding.state == SearchOnboardingState::Pending)
    {
        println!(
            "  search keys: none yet; DuckDuckGo works without one. Add keys: `pleb auth setup` in a terminal, or from an agent `pleb auth setup --providers <names> --dialog`; `pleb auth setup --decline` stops agents offering. Provider list: `pleb setup --json` (search_onboarding)."
        );
    }
    if let Some(hint) = report.restart_hint {
        println!("  next session: {hint}");
    }
    println!(
        "  Cronet TLS: {}",
        if cfg!(feature = "cronet") {
            "enabled (Chromium 154)"
        } else {
            "disabled (http1 fallback — build with --features cronet for Chrome TLS/HTTP2/QUIC)"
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

pub(crate) fn resolve_skill_install_targets(
    dir: Option<PathBuf>,
) -> Result<Vec<PathBuf>, CliError> {
    if let Some(explicit) = dir {
        if explicit.as_os_str().is_empty() {
            return Err(CliError::invalid_input("--dir must not be empty"));
        }
        return Ok(vec![explicit]);
    }
    let home = resolve_home_dir()?;
    let mut targets = vec![
        home.join(".agents/skills/pleb"),
        home.join(".gemini/config/skills/pleb"),
        home.join(".claude/skills/pleb"),
        resolve_codex_skill_target()?,
        home.join(".config/opencode/skills/pleb"),
    ];
    // Cursor reads `~/.agents/skills`, so it needs no copy of its own. Keep one that another
    // tool installed current, because it would otherwise go stale unnoticed.
    let cursor = home.join(".cursor/skills/pleb");
    if cursor.join("SKILL.md").exists() {
        targets.push(cursor);
    }
    Ok(targets)
}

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

fn write_managed_skill_checksum_hex(dest: &std::path::Path, digest: &str) -> std::io::Result<()> {
    let expected = format!("{digest}\n");
    let checksum_path = dest.join(SKILL_CHECKSUM_FILE);
    if let Ok(existing) = read_skill_text(&checksum_path, 128) {
        if existing == expected {
            return Ok(());
        }
    }
    write_file_atomic(&checksum_path, expected.as_bytes())
}

pub(crate) fn probe_installed_skills() -> Vec<SkillStatusEntry> {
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

pub(crate) fn install_bundled_skill(
    dir: Option<PathBuf>,
    force: bool,
) -> Result<Vec<SkillInstallEntry>, CliError> {
    let targets = resolve_skill_install_targets(dir)?;
    install_bundled_skill_targets(targets, force)
}

pub(crate) fn install_bundled_skill_targets(
    targets: Vec<PathBuf>,
    force: bool,
) -> Result<Vec<SkillInstallEntry>, CliError> {
    let bundled_digest = fetch::sha256_hex(BUNDLED_SKILL_MD.as_bytes());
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
                        CliRuntimeErrorKind::SkillError,
                        format!(
                            "refusing to overwrite symlink at {}; pass --force to replace",
                            dest.display()
                        ),
                    ));
                }
                std::fs::remove_file(&dest)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SkillError, e))?;
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(CliError::runtime(
                    CliRuntimeErrorKind::SkillError,
                    format!(
                        "skill target exists and is not a directory: {}",
                        dest.display()
                    ),
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(CliError::runtime(CliRuntimeErrorKind::SkillError, err)),
        }

        std::fs::create_dir_all(&dest)
            .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SkillError, e))?;

        let mut was_managed_upgrade = false;
        match std::fs::symlink_metadata(&skill_path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if !force {
                    return Err(CliError::runtime(
                        CliRuntimeErrorKind::SkillError,
                        format!(
                            "refusing to overwrite symlink {}; pass --force to replace",
                            skill_path.display()
                        ),
                    ));
                }
                std::fs::remove_file(&skill_path)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SkillError, e))?;
            }
            Ok(meta) if !meta.is_file() => {
                return Err(CliError::runtime(
                    CliRuntimeErrorKind::SkillError,
                    format!(
                        "refusing to overwrite non-file path {}",
                        skill_path.display()
                    ),
                ));
            }
            Ok(_) => {
                let existing = read_skill_text(&skill_path, MAX_SKILL_BYTES)
                    .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SkillError, e))?;
                if existing == BUNDLED_SKILL_MD {
                    write_managed_skill_checksum_hex(&dest, &bundled_digest)
                        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SkillError, e))?;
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
                        CliRuntimeErrorKind::SkillError,
                        format!(
                            "refusing to overwrite modified {}; pass --force to overwrite",
                            skill_path.display()
                        ),
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(CliError::runtime(CliRuntimeErrorKind::SkillError, err)),
        }

        write_skill_file_atomic(&skill_path, BUNDLED_SKILL_MD)
            .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SkillError, e))?;
        write_managed_skill_checksum_hex(&dest, &bundled_digest)
            .map_err(|e| CliError::runtime(CliRuntimeErrorKind::SkillError, e))?;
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
