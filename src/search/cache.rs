use anyhow::Result;
use ring::digest::{Context as Sha256Context, SHA256};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::context::{
    cleanup_abandoned_atomic_temps, ensure_cache_dir_tag, ensure_private_dir, env_flag_enabled,
    remove_private_state_entry,
};

use super::{
    normalize_sites, BudgetPolicy, ConcreteProvider, FallbackEntry, ProviderEndpoints, SearchMode,
    SearchOptions, SearchProvider, SearchResponse, SearchResult,
};

pub(crate) const SEARCH_CACHE_DIR_NAME: &str = "search-cache";
pub(crate) const DEFAULT_SEARCH_CACHE_TTL_SECS: u64 = 180;
const MAX_SEARCH_CACHE_ENTRIES: usize = 256;
const MAX_SEARCH_CACHE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SEARCH_CACHE_ENTRY_BYTES: usize = 512 * 1024;
const CACHE_SCHEMA_VERSION: &str = "v2";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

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
        "brave" => Some("brave"),
        "tavily" => Some("tavily"),
        "serper" => Some("serper"),
        "exa" => Some("exa"),
        "firecrawl" => Some("firecrawl"),
        "searxng" => Some("searxng"),
        "duckduckgo" => Some("duckduckgo"),
        "federated" => Some("federated"),
        _ => None,
    }
}

fn update_len_prefixed(hasher: &mut Sha256Context, field: &[u8]) {
    hasher.update(&(field.len() as u64).to_be_bytes());
    hasher.update(field);
}

fn budget_str(policy: BudgetPolicy) -> &'static str {
    match policy {
        BudgetPolicy::Balanced => "balanced",
        BudgetPolicy::FreeOnly => "free-only",
        BudgetPolicy::Ignore => "ignore",
    }
}

fn provider_str(provider: SearchProvider) -> &'static str {
    match provider {
        SearchProvider::Auto => "auto",
        SearchProvider::Brave => "brave",
        SearchProvider::Tavily => "tavily",
        SearchProvider::Serper => "serper",
        SearchProvider::Exa => "exa",
        SearchProvider::Firecrawl => "firecrawl",
        SearchProvider::Searxng => "searxng",
        SearchProvider::DuckDuckGo => "duckduckgo",
        SearchProvider::Federated => "federated",
    }
}

fn mode_str(mode: SearchMode) -> &'static str {
    match mode {
        SearchMode::Auto => "auto",
        SearchMode::Exact => "exact",
        SearchMode::Semantic => "semantic",
    }
}

/// Computes a deterministic SHA-256 hex cache key covering query, options,
/// endpoints, and the active credential fingerprint set.
pub(crate) fn compute_cache_key(
    query: &str,
    options: &SearchOptions,
    endpoints: &ProviderEndpoints,
    cred_fingerprints: &BTreeMap<ConcreteProvider, String>,
    exa_variant: &str,
) -> String {
    let mut h = Sha256Context::new(&SHA256);
    update_len_prefixed(&mut h, CACHE_SCHEMA_VERSION.as_bytes());
    update_len_prefixed(&mut h, query.trim().as_bytes());
    update_len_prefixed(&mut h, provider_str(options.provider).as_bytes());
    update_len_prefixed(&mut h, mode_str(options.mode).as_bytes());
    update_len_prefixed(&mut h, options.limit.as_usize().to_string().as_bytes());
    update_len_prefixed(
        &mut h,
        options
            .freshness
            .map(|f| f.time_range_param())
            .unwrap_or("")
            .as_bytes(),
    );
    let norm_sites = options
        .site
        .as_deref()
        .map(normalize_sites)
        .unwrap_or_default()
        .join(",");
    update_len_prefixed(&mut h, norm_sites.as_bytes());
    let norm_excludes = options
        .exclude_site
        .as_deref()
        .map(normalize_sites)
        .unwrap_or_default()
        .join(",");
    update_len_prefixed(&mut h, norm_excludes.as_bytes());
    update_len_prefixed(&mut h, options.after.as_deref().unwrap_or("").as_bytes());
    update_len_prefixed(&mut h, if options.extra_snippets { b"1" } else { b"0" });
    update_len_prefixed(&mut h, if options.read_results { b"1" } else { b"0" });
    update_len_prefixed(
        &mut h,
        options.budget.map(budget_str).unwrap_or("").as_bytes(),
    );
    update_len_prefixed(&mut h, endpoints.brave_url.as_bytes());
    update_len_prefixed(&mut h, endpoints.tavily_url.as_bytes());
    update_len_prefixed(&mut h, endpoints.serper_url.as_bytes());
    update_len_prefixed(&mut h, endpoints.exa_url.as_bytes());
    update_len_prefixed(&mut h, endpoints.firecrawl_url.as_bytes());
    update_len_prefixed(&mut h, endpoints.ddg_url.as_bytes());
    update_len_prefixed(&mut h, exa_variant.as_bytes());
    for (provider, fp) in cred_fingerprints {
        update_len_prefixed(&mut h, provider.as_str().as_bytes());
        update_len_prefixed(&mut h, fp.as_bytes());
    }
    crate::sha256_digest_hex(h.finish())
}

fn entry_path(state_dir: &Path, key: &str) -> PathBuf {
    search_cache_dir(state_dir).join(format!("{key}.json"))
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn lookup_cached_search(
    state_dir: &Path,
    key: &str,
    now_secs: u64,
) -> Option<SearchResponse> {
    let path = entry_path(state_dir, key);
    let raw = read_private_cache_file(&path)?;
    let entry: CachedSearchEntry = serde_json::from_slice(&raw).ok()?;
    let age = now_secs.saturating_sub(entry.cached_at_epoch_secs);
    if entry.ttl_secs == 0 || age >= entry.ttl_secs {
        let _ = remove_private_state_entry(&path);
        return None;
    }
    let provider = known_provider_name(&entry.provider)?;
    let providers_used: Option<Vec<&'static str>> = entry
        .providers_used
        .iter()
        .map(|p| known_provider_name(p))
        .collect();
    let fallback_from: Option<Vec<FallbackEntry>> = entry
        .fallback_from
        .into_iter()
        .map(|item| {
            let name = known_provider_name(&item.provider)?;
            Some(FallbackEntry::new(name, item.reason))
        })
        .collect();
    Some(SearchResponse {
        provider,
        providers_used: providers_used?,
        results: entry.results,
        timing_ms: 0,
        paced_ms: 0,
        collapsed_duplicates: entry.collapsed_duplicates,
        site_dropped_results: entry.site_dropped_results,
        fallback_from: fallback_from?,
        cached: true,
        history_id: None,
    })
}

pub(crate) fn store_cached_search(
    state_dir: &Path,
    key: &str,
    response: &SearchResponse,
    ttl_secs: u64,
) {
    if response.results.is_empty() || ttl_secs == 0 {
        return;
    }
    let now_secs = now_epoch_secs();
    store_cached_search_at(state_dir, key, response, ttl_secs, now_secs);
}

fn store_cached_search_at(
    state_dir: &Path,
    key: &str,
    response: &SearchResponse,
    ttl_secs: u64,
    now_secs: u64,
) {
    let entry = CachedSearchEntry {
        cached_at_epoch_secs: now_secs,
        ttl_secs,
        provider: response.provider.to_string(),
        providers_used: response
            .providers_used
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        results: response.results.clone(),
        collapsed_duplicates: response.collapsed_duplicates,
        site_dropped_results: response.site_dropped_results,
        fallback_from: response.fallback_from.clone(),
    };
    let Ok(bytes) = serde_json::to_vec(&entry) else {
        return;
    };
    if bytes.len() > MAX_SEARCH_CACHE_ENTRY_BYTES {
        return;
    }
    let dir = search_cache_dir(state_dir);
    if ensure_private_dir(&dir).is_err() {
        return;
    }
    ensure_cache_dir_tag(&dir);
    let target = entry_path(state_dir, key);
    if write_private_atomic(&target, &bytes).is_err() {
        return;
    }
    prune_cache_dir(&dir, now_secs);
}

fn read_private_cache_file(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() as usize > MAX_SEARCH_CACHE_ENTRY_BYTES {
        return None;
    }
    #[cfg(unix)]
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

fn write_private_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| anyhow::anyhow!("search cache target has no parent"))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("entry.json");
    let tmp = parent.join(format!("{file_name}.tmp.{}.{seq}", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(&tmp)?;
    if let Err(err) = file.write_all(bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    cleanup_abandoned_atomic_temps(target);
    Ok(())
}

fn prune_cache_dir(dir: &Path, now_secs: u64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    struct EntryMeta {
        path: PathBuf,
        bytes: u64,
        mtime_secs: u64,
    }
    let mut live = Vec::new();
    let mut total_bytes = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let mtime_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if now_secs.saturating_sub(mtime_secs) >= DEFAULT_SEARCH_CACHE_TTL_SECS {
            let _ = remove_private_state_entry(&path);
            continue;
        }
        let bytes = meta.len();
        total_bytes = total_bytes.saturating_add(bytes);
        live.push(EntryMeta {
            path,
            bytes,
            mtime_secs,
        });
    }
    if live.len() <= MAX_SEARCH_CACHE_ENTRIES && total_bytes <= MAX_SEARCH_CACHE_BYTES {
        return;
    }
    live.sort_by_key(|e| e.mtime_secs);
    let mut count = live.len();
    for item in live {
        if count <= MAX_SEARCH_CACHE_ENTRIES && total_bytes <= MAX_SEARCH_CACHE_BYTES {
            break;
        }
        if remove_private_state_entry(&item.path).is_ok() {
            count = count.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(item.bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let key = compute_cache_key("  rust async  ", &opts, &endpoints, &fps, "lite");
        let same = compute_cache_key("rust async", &opts, &endpoints, &fps, "lite");
        assert_eq!(key, same);

        // Credential change invalidates the key.
        fps.insert(ConcreteProvider::Brave, "fp-b".to_string());
        let rotated = compute_cache_key("rust async", &opts, &endpoints, &fps, "lite");
        assert_ne!(key, rotated);

        let now = 1_750_000_000u64;
        store_cached_search_at(&dir, &key, &sample_response(), 180, now);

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
        store_cached_search_at(&dir, &key, &sample_response(), 180, now);
        assert!(search_cache_dir(&dir).exists());
        clear_search_cache(&dir).unwrap();
        assert!(!search_cache_dir(&dir).exists());

        let _ = fs::remove_dir_all(&dir);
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
