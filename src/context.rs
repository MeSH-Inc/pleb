use anyhow::Result;
use std::path::Path;

pub use crate::auth::AuthenticatedSession;
pub use crate::fs_private::{
    acquire_private_lock, ensure_private_dir, write_private_file_atomic,
    write_private_file_atomic_advisory,
};
pub(crate) use crate::fs_private::{cleanup_abandoned_atomic_temps, remove_private_state_entry};
pub use crate::runtime::{
    default_state_dir, sanitize_proxy_url_for_display, McpProfile, RuntimeConfig, RuntimeContext,
};

/// Surface from which a pleb operation was invoked (re-exported from Layer-0 `surface`).
pub use crate::surface::{env_flag_enabled, parse_flag_value, CallerSurface};

/// Read-only status probe snapshot with credential material dropped immediately
/// after deriving sanitized status structs.
pub struct RuntimeStatusProbe {
    pub cef_probe: crate::transport::cef::RendererProbe,
    pub page_cache: crate::policy::PageCacheStats,
    pub search_providers: std::collections::BTreeMap<String, crate::search::SearchProviderStatus>,
    pub search_onboarding: crate::search::SearchOnboarding,
    pub agent_identity: crate::auth::AgentIdentityStatus,
    pub cdp_access: crate::auth::CdpAccessStatus,
    pub credential_errors: Vec<String>,
    pub evidence_collections: Vec<crate::evidence::ExposedEvidenceCollection>,
}

/// Performs the blocking read-only runtime status probes (Keychain/credentials,
/// provider standing, CEF binary inspection, page cache stats, and exposed
/// evidence collections), dropping raw credential material before returning.
pub fn probe_runtime_status(config: &RuntimeConfig) -> Result<RuntimeStatusProbe> {
    let state_dir = &config.state_dir;
    let credentials = crate::auth::resolve_all_provider_results(state_dir)?;
    let credential_errors = credentials
        .iter()
        .filter_map(|(provider, res)| {
            res.as_ref()
                .err()
                .map(|err| format!("{}: {err}", provider.as_str()))
        })
        .collect();
    let search_providers =
        crate::search::search_provider_statuses_from_results(state_dir, &credentials)?;
    let agent_identity =
        crate::auth::agent_identity_status_from_results(&credentials, config.no_web_bot_auth);
    let cdp_access = crate::auth::cdp_access_status_from_results(&credentials);
    drop(credentials);
    let search_onboarding = crate::search::search_onboarding(state_dir, &search_providers);
    let cef_probe = config.probe_cef_renderer();
    let page_cache = crate::policy::page_cache::page_cache_stats(state_dir);
    let evidence_collections = crate::evidence::list_exposed_collections_readonly(state_dir);
    Ok(RuntimeStatusProbe {
        cef_probe,
        page_cache,
        search_providers,
        search_onboarding,
        agent_identity,
        cdp_access,
        credential_errors,
        evidence_collections,
    })
}

/// Awaited off-thread stats event append preserving the caller-side timestamp.
/// Strictly skipped for authenticated sessions.
pub async fn record_stats_async(ctx: &RuntimeContext, event: crate::stats::StatsEvent) {
    if ctx.is_authenticated() {
        return;
    }
    let state_dir = ctx.config.state_dir.clone();
    let ts = crate::calendar::now_unix_secs();
    let _ = ctx
        .spawn_blocking_tracked(move || {
            crate::stats::record_event_at(&state_dir, event, ts);
        })
        .await;
}

/// Awaited off-thread redacted extract failure log write preserving timestamp.
pub(crate) async fn record_extract_failure_async(
    ctx: &RuntimeContext,
    kind: &str,
    url: Option<&str>,
    detail: &str,
    timing_ms: u64,
) {
    if ctx.is_authenticated() {
        return;
    }
    let pending = crate::stats::PendingFailure::from_extract_failure(
        ctx.config.caller_surface,
        kind,
        url,
        detail,
        timing_ms,
    );
    let state_dir = ctx.config.state_dir.clone();
    let _ = ctx
        .spawn_blocking_tracked(move || pending.record(&state_dir))
        .await;
}

fn collect_cef_slot_locks(
    dir: &Path,
    locks: &mut Vec<std::fs::File>,
    lock_paths: &mut std::collections::HashSet<std::path::PathBuf>,
) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            anyhow::bail!("refusing to clear symlinked state entry {}", path.display());
        }
        if !crate::anchored_file::owned_by_current_user(&meta) {
            anyhow::bail!(
                "refusing to clear state entry not owned by current user: {}",
                path.display()
            );
        }
        if meta.is_dir() {
            collect_cef_slot_locks(&path, locks, lock_paths)?;
        } else if entry.file_name() == crate::transport::cef::CEF_SLOT_LOCK_NAME {
            let Some(file) = crate::fs_private::try_acquire_private_lock(&path)? else {
                anyhow::bail!(
                    "CEF cache slot {} is currently held by another process; cannot clear state directory",
                    dir.display()
                );
            };
            locks.push(file);
            lock_paths.insert(path);
        }
    }
    Ok(())
}

fn clear_dir_preserving_paths(
    dir: &Path,
    preserved: &std::collections::HashSet<std::path::PathBuf>,
) -> Result<bool> {
    let mut keep_dir = false;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if preserved.contains(&path) {
            keep_dir = true;
            continue;
        }
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            anyhow::bail!("refusing to clear symlinked state entry {}", path.display());
        }
        if !crate::anchored_file::owned_by_current_user(&meta) {
            anyhow::bail!(
                "refusing to clear state entry not owned by current user: {}",
                path.display()
            );
        }
        if meta.is_dir() {
            if clear_dir_preserving_paths(&path, preserved)? {
                keep_dir = true;
            } else {
                std::fs::remove_dir(&path)?;
            }
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(keep_dir)
}

fn acquire_cef_cache_locks(
    cef_cache_dir: &Path,
) -> Result<(
    Vec<std::fs::File>,
    std::collections::HashSet<std::path::PathBuf>,
    bool,
)> {
    let mut locks = Vec::new();
    let mut lock_paths = std::collections::HashSet::new();
    let meta = match std::fs::symlink_metadata(cef_cache_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((locks, lock_paths, false));
        }
        Err(err) => return Err(err.into()),
    };
    if meta.file_type().is_symlink() {
        anyhow::bail!(
            "refusing to clear symlinked state entry {}",
            cef_cache_dir.display()
        );
    }
    if !crate::anchored_file::owned_by_current_user(&meta) {
        anyhow::bail!(
            "refusing to clear state entry not owned by current user: {}",
            cef_cache_dir.display()
        );
    }
    if meta.is_dir() {
        collect_cef_slot_locks(cef_cache_dir, &mut locks, &mut lock_paths)?;
    }
    Ok((locks, lock_paths, true))
}

fn clear_state_dir_with_locks<T>(state_dir: &Path, after: impl FnOnce() -> Result<T>) -> Result<T> {
    ensure_private_dir(state_dir)?;
    // Hold exclusive non-blocking `daemon.lock` AND all `.pleb-cef-slot.lock`
    // files across the entire clear operation before deleting anything so live
    // daemons or `--no-daemon` CEF sessions never lose active lock inodes.
    let Some(_daemon_lock) = crate::daemon::try_acquire_daemon_lock(state_dir)? else {
        anyhow::bail!(
            "daemon is running or starting for {}; stop it before clearing state directory",
            state_dir.display()
        );
    };
    let cef_cache_dir = state_dir.join("cef-cache");
    let (cef_slot_locks, preserved_locks, cef_cache_exists) =
        acquire_cef_cache_locks(&cef_cache_dir)?;

    let data_dir = state_dir.join("data");
    remove_private_state_entry(&data_dir)?;
    ensure_private_dir(&data_dir)?;
    if cef_cache_exists {
        if preserved_locks.is_empty() {
            remove_private_state_entry(&cef_cache_dir)?;
        } else {
            let _ = clear_dir_preserving_paths(&cef_cache_dir, &preserved_locks)?;
        }
    }
    let artifacts_dir = state_dir.join("artifacts");
    remove_private_state_entry(&artifacts_dir)?;
    let lock_file = acquire_private_lock(&state_dir.join("site-cache.lock"))?;

    let cache_file = state_dir.join("site-cache.json");
    remove_private_state_entry(&cache_file)?;
    cleanup_abandoned_atomic_temps(&cache_file);
    drop(lock_file);

    crate::policy::page_cache::clear_page_cache(state_dir)?;
    crate::search::clear_search_state(state_dir)?;
    crate::stats::clear_failure_log(state_dir)?;
    let result = after()?;
    drop(cef_slot_locks);
    Ok(result)
}

pub fn clear_state_dir(state_dir: &Path) -> Result<()> {
    clear_state_dir_with_locks(state_dir, || Ok(()))
}

/// Clears session state (and optionally history) while holding `daemon.lock`
/// and all CEF cache slot locks continuously. Returns `(history_cleared, history_preserved)`.
pub fn clear_session_state(state_dir: &Path, include_history: bool) -> Result<(bool, bool)> {
    clear_state_dir_with_locks(state_dir, || {
        if include_history {
            crate::history::clear_history(state_dir, false)?;
            Ok((true, false))
        } else {
            Ok((false, crate::history::has_stored_history(state_dir)))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    #[test]
    fn clear_state_dir_refuses_when_daemon_or_cef_slot_lock_is_held_and_preserves_inodes() {
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-conc5", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ensure_private_dir(&dir).unwrap();
        let data_dir = dir.join("data");
        ensure_private_dir(&data_dir).unwrap();
        std::fs::write(data_dir.join("keep"), b"keep-data").unwrap();
        let slot_dir = dir.join("cef-cache").join("direct").join("slot-0");
        ensure_private_dir(&slot_dir).unwrap();
        std::fs::write(slot_dir.join("keep"), b"keep-cef").unwrap();
        let slot_lock_path = slot_dir.join(crate::transport::cef::CEF_SLOT_LOCK_NAME);
        let slot_lock = crate::fs_private::acquire_private_lock(&slot_lock_path).unwrap();
        let slot_ino = std::fs::metadata(&slot_lock_path).unwrap().ino();

        // Held CEF slot lock -> clean refusal, nothing deleted, lock inode intact.
        let err = clear_state_dir(&dir).unwrap_err();
        assert!(err.to_string().contains("CEF cache slot"), "{err:#}");
        assert!(data_dir.join("keep").is_file());
        assert!(slot_dir.join("keep").is_file());
        assert_eq!(std::fs::metadata(&slot_lock_path).unwrap().ino(), slot_ino);

        // Held daemon.lock -> clean refusal, nothing deleted.
        drop(slot_lock);
        let daemon_lock = crate::daemon::try_acquire_daemon_lock(&dir)
            .unwrap()
            .expect("daemon lock free");
        let daemon_ino = std::fs::metadata(crate::daemon::lock_path(&dir))
            .unwrap()
            .ino();
        let err = clear_state_dir(&dir).unwrap_err();
        assert!(err.to_string().contains("daemon is running"), "{err:#}");
        assert!(data_dir.join("keep").is_file());
        assert!(slot_dir.join("keep").is_file());
        assert_eq!(
            std::fs::metadata(crate::daemon::lock_path(&dir))
                .unwrap()
                .ino(),
            daemon_ino
        );

        // Released locks -> contents cleared while preserving the locked slot-lock inode.
        drop(daemon_lock);
        clear_state_dir(&dir).unwrap();
        assert!(!data_dir.join("keep").exists());
        assert!(!slot_dir.join("keep").exists());
        assert_eq!(std::fs::metadata(&slot_lock_path).unwrap().ino(), slot_ino);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
