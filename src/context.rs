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
    let _ = tokio::task::spawn_blocking(move || {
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
    let _ = tokio::task::spawn_blocking(move || pending.record(&state_dir)).await;
}

pub fn clear_state_dir(state_dir: &Path) -> Result<()> {
    ensure_private_dir(state_dir)?;
    let data_dir = state_dir.join("data");
    remove_private_state_entry(&data_dir)?;
    ensure_private_dir(&data_dir)?;
    let cef_cache_dir = state_dir.join("cef-cache");
    remove_private_state_entry(&cef_cache_dir)?;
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
    Ok(())
}
