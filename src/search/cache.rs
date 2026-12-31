use anyhow::Result;
use ring::digest::{Context as Sha256Context, SHA256};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::calendar::now_unix_secs;
use crate::fs_private::{
    acquire_private_lock, acquire_private_lock_shared, ensure_cache_dir_tag, ensure_private_dir,
    remove_private_state_entry, write_private_file_atomic_advisory,
};
use crate::surface::env_flag_enabled;

use super::{
    normalize_sites, BudgetPolicy, ConcreteProvider, FallbackEntry, ProviderEndpoints,
    SearchOptions, SearchResponse, SearchResult,
};

pub(crate) const SEARCH_CACHE_DIR_NAME: &str = "search-cache";
pub(crate) const DEFAULT_SEARCH_CACHE_TTL_SECS: u64 = 180;
const SEARCH_CACHE_LOCK_NAME: &str = "search-cache.lock";
const MAX_SEARCH_CACHE_ENTRIES: usize = 256;
const MAX_SEARCH_CACHE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SEARCH_CACHE_ENTRY_BYTES: usize = 512 * 1024;
// Cached results are already ranked, truncated, and sanitized.
// Bumped to v6 for docs/89 Track 3 cached docs-index fusion, derivative custody, and `site_source`.
const CACHE_SCHEMA_VERSION: &str = "v6";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedSearchEntry {
    cached_at_epoch_secs: u64,
    ttl_secs: u64,
    provider: String,
    #[serde(default)]
    providers_used: Vec<String>,
    results: Vec<SearchResult>,
    #[serde(default)]
    collapsed_duplicates: usize,
    #[serde(default)]
    site_dropped_results: usize,
    #[serde(default)]
    fallback_from: Vec<FallbackEntry>,
    #[serde(default)]
    site_source: Option<String>,
    #[serde(default)]
    verified_public_egress: bool,
}

#[derive(Serialize)]
struct CachedSearchEntryRef<'a> {
    cached_at_epoch_secs: u64,
    ttl_secs: u64,
    provider: &'a str,
    providers_used: &'a [&'static str],
    results: &'a [SearchResult],
    collapsed_duplicates: usize,
    site_dropped_results: usize,
    fallback_from: &'a [FallbackEntry],
    #[serde(skip_serializing_if = "Option::is_none")]
    site_source: Option<&'a str>,
    verified_public_egress: bool,
}

pub(crate) fn search_cache_disabled_by_env() -> bool {
    env_flag_enabled("PLEB_NO_SEARCH_CACHE")
}

pub(crate) fn search_cache_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(SEARCH_CACHE_DIR_NAME)
}

pub(crate) fn clear_search_cache(state_dir: &Path) -> Result<()> {
    let dir = search_cache_dir(state_dir);
    remove_private_state_entry(&dir)?;
    Ok(())
}

fn known_provider_name(raw: &str) -> Option<&'static str> {
    match raw {
        "federated" => return Some("federated"),
        "docs_index" => return Some("docs_index"),
        _ => {}
    }
    ConcreteProvider::ALL
        .iter()
        .find(|p| p.as_str() == raw)
        .map(|p| p.as_str())
}

fn update_len_prefixed(hasher: &mut Sha256Context, field: &[u8]) {
    hasher.update(&(field.len() as u64).to_be_bytes());
    hasher.update(field);
}

/// Computes a deterministic SHA-256 hex cache key covering query, options,
/// endpoints, active proxy/docs-index state, and the credential fingerprint set.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_cache_key_with_site_index(
    query: &str,
    options: &SearchOptions,
    endpoints: &ProviderEndpoints,
    cred_fingerprints: &BTreeMap<ConcreteProvider, String>,
    exa_variant: &str,
    parallel_mode: &str,
    proxy_key: &str,
    docs_index_fingerprint: Option<&str>,
) -> String {
    let mut h = Sha256Context::new(&SHA256);
    let mut push = |field: &[u8]| update_len_prefixed(&mut h, field);
    let limit = options.limit.as_usize().to_string();
    let norm_sites = options
        .site
        .as_deref()
        .map(normalize_sites)
        .unwrap_or_default()
        .join(",");
    let norm_excludes = options
        .exclude_site
        .as_deref()
        .map(normalize_sites)
        .unwrap_or_default()
        .join(",");
    for field in [
        CACHE_SCHEMA_VERSION,
        query.trim(),
        options.provider.as_str(),
        options.mode.as_str(),
        &limit,
        options.freshness.map_or("", |f| f.time_range_param()),
        &norm_sites,
        &norm_excludes,
        options.after.as_deref().unwrap_or(""),
        if options.extra_snippets { "1" } else { "0" },
        if options.read_results { "1" } else { "0" },
        if options.no_site_index { "1" } else { "0" },
        options.budget.map_or("", BudgetPolicy::as_str),
        proxy_key,
        docs_index_fingerprint.unwrap_or("none"),
        &endpoints.brave_url,
        &endpoints.tavily_url,
        &endpoints.serper_url,
        &endpoints.exa_url,
        &endpoints.firecrawl_url,
        &endpoints.parallel_url,
        &endpoints.ddg_url,
        exa_variant,
        parallel_mode,
    ] {
        push(field.as_bytes());
    }
    for (provider, fp) in cred_fingerprints {
        push(provider.as_str().as_bytes());
        push(fp.as_bytes());
    }
    crate::sha256_digest_hex(h.finish())
}

#[cfg(test)]
pub(crate) fn compute_cache_key(
    query: &str,
    options: &SearchOptions,
    endpoints: &ProviderEndpoints,
    cred_fingerprints: &BTreeMap<ConcreteProvider, String>,
    exa_variant: &str,
    parallel_mode: &str,
) -> String {
    compute_cache_key_with_site_index(
        query,
        options,
        endpoints,
        cred_fingerprints,
        exa_variant,
        parallel_mode,
        "direct",
        None,
    )
}

fn entry_path(state_dir: &Path, key: &str) -> PathBuf {
    search_cache_dir(state_dir).join(format!("{key}.json"))
}

fn is_entry_expired(entry: &CachedSearchEntry, now_secs: u64) -> bool {
    now_secs
        .checked_sub(entry.cached_at_epoch_secs)
        .is_none_or(|age| age >= entry.ttl_secs)
}

#[cfg(test)]
pub(crate) fn lookup_cached_search(
    state_dir: &Path,
    key: &str,
    now_secs: u64,
) -> Option<SearchResponse> {
    lookup_cached_search_with_generation(state_dir, key, now_secs, false)
        .unwrap()
        .0
}

/// Looks up a cached search entry alongside the persistent `search_generation` snapshot.
/// Performs zero file creation when neither `search-cache/` nor `search-state.gen` exists.
/// Lock order is strictly `search-state.lock` (shared) -> `search-cache.lock` (exclusive).
pub(crate) fn lookup_cached_search_with_generation(
    state_dir: &Path,
    key: &str,
    now_secs: u64,
    require_verified_public: bool,
) -> Result<(Option<SearchResponse>, u64)> {
    let dir = search_cache_dir(state_dir);
    if !dir.try_exists()? {
        return Ok((None, super::state::current_search_generation(state_dir)?));
    }
    let _state_lock = acquire_private_lock_shared(&state_dir.join(super::state::LOCK_FILE_NAME))?;
    let generation = super::state::current_search_generation(state_dir)?;
    Ok((
        lookup_locked(state_dir, key, now_secs, true, require_verified_public),
        generation,
    ))
}

/// Admission already holds search-state.lock exclusively. It never needs
/// to wait on cleanup of an expired entry inside that critical section.
pub(super) fn lookup_locked(
    state_dir: &Path,
    key: &str,
    now_secs: u64,
    cleanup: bool,
    require_verified_public: bool,
) -> Option<SearchResponse> {
    let dir = search_cache_dir(state_dir);
    let path = entry_path(state_dir, key);
    let raw = read_private_cache_file(&path)?;
    let entry = serde_json::from_slice::<CachedSearchEntry>(&raw).ok()?;
    if is_entry_expired(&entry, now_secs) {
        if !cleanup {
            return None;
        }
        // Re-check under the cache lock so an expired read cannot unlink a newer entry
        // written concurrently by another process.
        if let Ok(_lock) = acquire_private_lock(&dir.join(SEARCH_CACHE_LOCK_NAME)) {
            if let Some(current_raw) = read_private_cache_file(&path) {
                let still_expired = serde_json::from_slice::<CachedSearchEntry>(&current_raw)
                    .map(|cur| is_entry_expired(&cur, now_secs))
                    .unwrap_or(true);
                if still_expired {
                    let _ = remove_private_state_entry(&path);
                }
            }
        }
        return None;
    }
    if require_verified_public
        && (entry.site_source.is_some() || entry.provider == "docs_index")
        && !entry.verified_public_egress
    {
        return None;
    }
    let provider = known_provider_name(&entry.provider)?;
    let providers_used = entry
        .providers_used
        .iter()
        .map(|p| known_provider_name(p))
        .collect::<Option<Vec<_>>>()?;
    let fallback_from = entry
        .fallback_from
        .into_iter()
        .map(|item| {
            let name = known_provider_name(&item.provider)?;
            Some(FallbackEntry::new(name, item.reason))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(SearchResponse {
        provider,
        providers_used,
        results: entry.results,
        timing_ms: 0,
        paced_ms: 0,
        collapsed_duplicates: entry.collapsed_duplicates,
        site_dropped_results: entry.site_dropped_results,
        fallback_from,
        cached: true,
        estimated_credits: Some(0),
        surcharge_warning: None,
        warning: None,
        site_source: entry.site_source,
        history_id: None,
    })
}

/// Persists a search response only when `search_generation` still matches `expected_gen`.
/// Lock order is strictly `search-state.lock` (shared) -> `search-cache.lock` (exclusive),
/// matching `clear_search_state` (exclusive `search-state.lock`).
pub(crate) fn store_cached_search_with_generation(
    state_dir: &Path,
    key: &str,
    response: &SearchResponse,
    ttl_secs: u64,
    expected_gen: u64,
    verified_public_egress: bool,
) {
    if response.results.is_empty() || ttl_secs == 0 {
        return;
    }
    store_cached_search_at(
        state_dir,
        key,
        response,
        ttl_secs,
        now_unix_secs(),
        expected_gen,
        verified_public_egress,
    );
}

#[cfg(test)]
fn store_cached_search(state_dir: &Path, key: &str, response: &SearchResponse, ttl_secs: u64) {
    let expected_gen = super::state::current_search_generation(state_dir).unwrap();
    store_cached_search_with_generation(state_dir, key, response, ttl_secs, expected_gen, true);
}

fn store_cached_search_at(
    state_dir: &Path,
    key: &str,
    response: &SearchResponse,
    ttl_secs: u64,
    now_secs: u64,
    expected_gen: u64,
    verified_public_egress: bool,
) {
    let entry = CachedSearchEntryRef {
        cached_at_epoch_secs: now_secs,
        ttl_secs,
        provider: response.provider,
        providers_used: &response.providers_used,
        results: &response.results,
        collapsed_duplicates: response.collapsed_duplicates,
        site_dropped_results: response.site_dropped_results,
        fallback_from: &response.fallback_from,
        site_source: response.site_source.as_deref(),
        verified_public_egress,
    };
    let Ok(bytes) = serde_json::to_vec(&entry) else {
        return;
    };
    if bytes.len() > MAX_SEARCH_CACHE_ENTRY_BYTES {
        return;
    }
    if super::state::current_search_generation(state_dir).ok() != Some(expected_gen) {
        return;
    }
    if ensure_private_dir(state_dir).is_err() {
        return;
    }
    let Ok(_state_lock) =
        acquire_private_lock_shared(&state_dir.join(super::state::LOCK_FILE_NAME))
    else {
        return;
    };
    if super::state::current_search_generation(state_dir).ok() != Some(expected_gen) {
        return;
    }
    let dir = search_cache_dir(state_dir);
    if ensure_private_dir(&dir).is_err() {
        return;
    }
    ensure_cache_dir_tag(&dir);
    let Ok(_lock) = acquire_private_lock(&dir.join(SEARCH_CACHE_LOCK_NAME)) else {
        return;
    };
    let target = entry_path(state_dir, key);
    if write_private_file_atomic_advisory(&target, &bytes).is_err() {
        return;
    }
    prune_cache_dir(&dir, now_secs);
}

fn read_private_cache_file(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    let mut opts = OpenOptions::new();
    opts.read(true).custom_flags(libc::O_NOFOLLOW);
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() as usize > MAX_SEARCH_CACHE_ENTRY_BYTES {
        return None;
    }
    if !crate::anchored_file::owned_by_current_user(&meta) {
        return None;
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take((MAX_SEARCH_CACHE_ENTRY_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_SEARCH_CACHE_ENTRY_BYTES {
        return None;
    }
    Some(buf)
}

fn prune_cache_dir(dir: &Path, now_secs: u64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut live: Vec<(PathBuf, u64, u64)> = Vec::new();
    let mut total_bytes = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry
            .file_type()
            .is_ok_and(|ft| !ft.is_symlink() && ft.is_file())
            || path.extension().and_then(|e| e.to_str()) != Some("json")
        {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let mtime_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        if now_secs.saturating_sub(mtime_secs) >= DEFAULT_SEARCH_CACHE_TTL_SECS {
            let _ = remove_private_state_entry(&path);
            continue;
        }
        total_bytes = total_bytes.saturating_add(meta.len());
        live.push((path, meta.len(), mtime_secs));
    }
    if live.len() <= MAX_SEARCH_CACHE_ENTRIES && total_bytes <= MAX_SEARCH_CACHE_BYTES {
        return;
    }
    live.sort_by_key(|(_, _, mtime)| *mtime);
    let mut count = live.len();
    for (path, bytes, _) in live {
        if count <= MAX_SEARCH_CACHE_ENTRIES && total_bytes <= MAX_SEARCH_CACHE_BYTES {
            break;
        }
        if remove_private_state_entry(&path).is_ok() {
            count = count.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!(
            "/tmp/pleb-t-{}-scache-{tag}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        ensure_private_dir(&dir).unwrap();
        dir
    }

    fn sample_response() -> SearchResponse {
        SearchResponse {
            provider: "brave",
            providers_used: vec![],
            results: vec![SearchResult {
                title: "Tokio".into(),
                url: "https://tokio.rs".into(),
                snippet: "Async runtime".into(),
                published_date: None,
                extra_snippets: vec![],
                alternate_urls: vec![],
                is_image: false,
                note: None,
            }],
            timing_ms: 42,
            paced_ms: 0,
            collapsed_duplicates: 1,
            site_dropped_results: 0,
            fallback_from: vec![FallbackEntry::new(
                "searxng",
                crate::search::FallbackReason::Cooldown,
            )],
            cached: false,
            estimated_credits: None,
            surcharge_warning: None,
            warning: None,
            site_source: None,
            history_id: None,
        }
    }

    #[test]
    fn search_cache_roundtrip_ttl_expiry_and_clear() {
        let dir = temp_dir("roundtrip");
        let opts = SearchOptions::default();
        let endpoints = ProviderEndpoints::default();
        let mut fps = BTreeMap::new();
        fps.insert(ConcreteProvider::Brave, "fp-a".to_string());

        let key = compute_cache_key("  rust async  ", &opts, &endpoints, &fps, "lite", "fast");
        let same = compute_cache_key("rust async", &opts, &endpoints, &fps, "lite", "fast");
        assert_eq!(key, same);
        // This query's v2 key can point at a reply truncated before social reranking.
        assert_ne!(
            key,
            "45e9fccc9c7122379217b80441915aa629d4df1eb804e17e25f8f9033dc3c4fd"
        );
        // Switching Parallel mode invalidates the cache key.
        assert_ne!(
            key,
            compute_cache_key("rust async", &opts, &endpoints, &fps, "lite", "basic")
        );

        // Local read focus never enters SearchOptions and never pollutes cache keys.
        let plan_a = crate::arguments::search::SearchArguments::validate(
            serde_json::from_value(serde_json::json!({
                "query": "rust async",
                "read_bytes": 2000,
                "focus": "secret local topic alpha"
            }))
            .unwrap(),
        )
        .unwrap();
        let plan_b = crate::arguments::search::SearchArguments::validate(
            serde_json::from_value(serde_json::json!({
                "query": "rust async",
                "read_bytes": 2000,
                "focus": "secret local topic beta"
            }))
            .unwrap(),
        )
        .unwrap();
        let plan_none = crate::arguments::search::SearchArguments::validate(
            serde_json::from_value(serde_json::json!({
                "query": "rust async",
                "read_bytes": 2000
            }))
            .unwrap(),
        )
        .unwrap();
        let k_a = compute_cache_key(
            "rust async",
            &plan_a.options,
            &endpoints,
            &fps,
            "lite",
            "fast",
        );
        let k_b = compute_cache_key(
            "rust async",
            &plan_b.options,
            &endpoints,
            &fps,
            "lite",
            "fast",
        );
        let k_n = compute_cache_key(
            "rust async",
            &plan_none.options,
            &endpoints,
            &fps,
            "lite",
            "fast",
        );
        assert_eq!(k_a, k_b);
        assert_eq!(k_a, k_n);

        // Credential change invalidates the key.
        fps.insert(ConcreteProvider::Brave, "fp-b".to_string());
        let rotated = compute_cache_key("rust async", &opts, &endpoints, &fps, "lite", "fast");
        assert_ne!(key, rotated);

        let now = 1_750_000_000u64;
        store_cached_search_at(&dir, &key, &sample_response(), 180, now, 0, true);

        let hit = lookup_cached_search(&dir, &key, now + 179).expect("expected cache hit");
        assert!(hit.cached);
        assert_eq!(hit.provider, "brave");
        assert_eq!(hit.results.len(), 1);
        assert_eq!(hit.collapsed_duplicates, 1);
        assert_eq!(
            hit.fallback_from,
            vec![FallbackEntry::new(
                "searxng",
                crate::search::FallbackReason::Cooldown,
            )]
        );

        // Expired entry returns None and is cleaned up.
        assert!(lookup_cached_search(&dir, &key, now + 180).is_none());
        assert!(!entry_path(&dir, &key).exists());

        // Clear removes the directory completely.
        store_cached_search_at(&dir, &key, &sample_response(), 180, now, 0, true);
        assert!(search_cache_dir(&dir).exists());
        clear_search_cache(&dir).unwrap();
        assert!(!search_cache_dir(&dir).exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_cache_rejects_stale_generation_writes_after_clear() {
        let dir = temp_dir("gen");
        let (initial, gen0) =
            lookup_cached_search_with_generation(&dir, "stale", 1_750_000_000, false).unwrap();
        assert!(initial.is_none());
        assert_eq!(gen0, 0);

        crate::search::state::clear_search_state(&dir).unwrap();
        let (after, gen1) =
            lookup_cached_search_with_generation(&dir, "stale", 1_750_000_000, false).unwrap();
        assert!(after.is_none());
        assert_eq!(gen1, 1);

        // Pre-clear writer with gen0 must not recreate search-cache/.
        store_cached_search_with_generation(&dir, "stale", &sample_response(), 180, gen0, true);
        assert!(!search_cache_dir(&dir).exists());

        // Current generation writer succeeds.
        store_cached_search_with_generation(&dir, "fresh", &sample_response(), 180, gen1, true);
        assert!(lookup_cached_search(&dir, "fresh", now_unix_secs()).is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_or_exhausted_generations_cannot_publish_or_wrap() {
        let dir = crate::test_state::TempStateDir::new();
        for damaged in ["0", "", "01", "invalid", "9999999999999999999999999999"] {
            dir.write_private_file(super::super::state::SEARCH_GEN_NAME, damaged);
            assert!(lookup_cached_search_with_generation(dir.path(), "k", 0, false).is_err());
            store_cached_search_with_generation(dir.path(), "k", &sample_response(), 180, 0, true);
            assert!(!search_cache_dir(dir.path()).exists());
            assert!(super::super::state::clear_search_state(dir.path()).is_err());
        }
        let path =
            dir.write_private_file(super::super::state::SEARCH_GEN_NAME, u64::MAX.to_string());
        assert!(super::super::state::clear_search_state(dir.path()).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), u64::MAX.to_string());
    }

    #[tokio::test]
    async fn cache_fill_during_pacing_suppresses_every_metered_slot_without_a_hold() {
        use super::super::{
            credential_inputs_fingerprint, credits::Active, providers::Admission, DispatchCheck,
        };
        let dir = crate::test_state::TempStateDir::new();
        let (hit, generation) =
            lookup_cached_search_with_generation(dir.path(), "new", now_unix_secs(), false)
                .unwrap();
        assert!(hit.is_none());
        let check = DispatchCheck::new(
            credential_inputs_fingerprint(dir.path()),
            Some(("new".into(), generation)),
            false,
        );
        let work = crate::runtime::BackgroundWork::default();
        let admission = Admission {
            check: &check,
            dir: dir.path(),
            work: &work,
            commits: None,
            policy: None,
            dispatched: None,
        };
        store_cached_search_with_generation(
            dir.path(),
            "new",
            &sample_response(),
            180,
            generation,
            true,
        );
        for provider in [ConcreteProvider::Tavily, ConcreteProvider::Brave] {
            assert!(
                Active::begin(admission, provider, "feedface00000001".to_string(), 1)
                    .await
                    .is_err()
            );
            assert!(super::super::pending_credits(dir.path(), provider.as_str())
                .unwrap()
                .is_empty());
        }
        let response = check.cached().unwrap();
        assert!(response.cached);
        assert_eq!(response.provider, "brave");
        assert_eq!(response.results, sample_response().results);
        assert!(!dir.join("search-credits.json").exists());
    }

    #[tokio::test]
    async fn same_size_file_rotation_during_pacing_invalidates_dispatch_before_reservation() {
        use super::super::{credits::Active, providers::Admission, DispatchCheck};
        let dir = crate::test_state::TempStateDir::new();
        let path = dir.write_private_file("credentials.json", b"{}");
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let check = DispatchCheck::uncacheable(dir.path());
        let replaced = dir.write_private_file("replacement", b"{}");
        std::fs::File::open(&replaced)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        std::fs::rename(replaced, path).unwrap();
        let work = crate::runtime::BackgroundWork::default();
        let admission = Admission {
            check: &check,
            dir: dir.path(),
            work: &work,
            commits: None,
            policy: None,
            dispatched: None,
        };
        assert!(Active::begin(
            admission,
            ConcreteProvider::Brave,
            "feedface00000001".to_string(),
            1
        )
        .await
        .is_err());
        assert!(!dir.join("search-credits.json").exists());
        assert!(check.cached().is_none());
    }

    #[test]
    fn search_cache_skips_empty_results() {
        let dir = temp_dir("empty");
        let mut empty = sample_response();
        empty.results.clear();
        store_cached_search(&dir, "abcd", &empty, 180);
        assert!(!entry_path(&dir, "abcd").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
