use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::fs_private::{
    acquire_private_lock, cleanup_abandoned_atomic_temps, write_private_file_atomic,
};

const MAX_SITE_CACHE_HOSTS: usize = 512;
const SITE_CACHE_SCHEMA_VERSION: u32 = 1;
const STRATEGY_TTL_SECS: u64 = 7 * 24 * 3600;
const TIMEOUT_TTL_SECS: u64 = 24 * 3600;
const DISK_REFRESH_INTERVAL_SECS: u64 = 3600;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VersionedSiteCache {
    schema_version: u32,
    entries: HashMap<String, SiteCacheEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteCacheEntry {
    pub strategy: String,
    /// Digest of the exact HTML request that required CEF after a negative
    /// Markdown discovery check. Older hints carry no such evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cef_required_for: Option<String>,
    pub avg_time_ms: u64,
    pub successes: u32,
    pub updated_at_epoch_secs: u64,
}

pub struct SiteCache {
    path: Option<PathBuf>,
    entries: Mutex<Option<HashMap<String, SiteCacheEntry>>>,
}

impl SiteCache {
    /// Constructs an in-memory no-op site cache that performs zero disk reads,
    /// locks, or writes (used by `AuthenticatedRuntime`).
    pub fn disabled() -> Self {
        Self {
            path: None,
            entries: Mutex::new(Some(HashMap::new())),
        }
    }

    /// Defers reading `site-cache.json` until the first cache lookup or write so
    /// commands that never consult host strategies perform zero cache disk I/O.
    pub fn load(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            entries: Mutex::new(None),
        }
    }

    fn ensure_loaded<'a>(
        path: &Path,
        slot: &'a mut Option<HashMap<String, SiteCacheEntry>>,
    ) -> &'a mut HashMap<String, SiteCacheEntry> {
        slot.get_or_insert_with(|| {
            let mut entries = match read_cache_map(path) {
                Ok(map) => map,
                Err(CacheReadError::UnsupportedVersion(found)) => {
                    crate::log::warn!(
                        "site cache {} uses unsupported schema_version {} (supported: {}), ignoring cached hints",
                        path.display(),
                        found,
                        SITE_CACHE_SCHEMA_VERSION
                    );
                    HashMap::new()
                }
                Err(CacheReadError::Corrupt(err)) => {
                    crate::log::warn!(
                        "site cache {} contains corrupted JSON, starting empty: {}",
                        path.display(),
                        err
                    );
                    HashMap::new()
                }
                Err(CacheReadError::Io(err)) => {
                    crate::log::warn!("failed to read site cache {}: {}", path.display(), err);
                    HashMap::new()
                }
            };
            bound_hosts(&mut entries);
            entries
        })
    }

    /// Keep path hints local to an origin without persisting possible path secrets.
    pub fn key(url: &url::Url) -> String {
        let segment = url
            .path_segments()
            .and_then(|mut parts| parts.next())
            .unwrap_or("");
        format!(
            "{}/{}",
            url.origin().ascii_serialization(),
            crate::sha256_hex(segment.as_bytes())
        )
    }

    pub fn get(&self, host: &str) -> Option<SiteCacheEntry> {
        self.get_at(host, now_epoch_secs())
    }

    pub fn get_at(&self, host: &str, now_secs: u64) -> Option<SiteCacheEntry> {
        let path = self.path.as_ref()?;
        let mut guard = self.entries.lock().ok()?;
        let entries = Self::ensure_loaded(path, &mut guard);
        let entry = entries.get(host)?;
        if is_expired(entry, now_secs) {
            None
        } else {
            Some(entry.clone())
        }
    }

    pub fn record(&self, host: &str, strategy: &str, time_ms: u64) {
        self.record_at(host, strategy, time_ms, now_epoch_secs());
    }

    pub fn record_at(&self, host: &str, strategy: &str, time_ms: u64, now_secs: u64) {
        self.record_strategy(host, strategy, time_ms, now_secs, None);
    }

    pub(crate) fn record_cef(&self, host: &str, time_ms: u64, checked: Option<&str>) {
        self.record_strategy(host, "cef", time_ms, now_epoch_secs(), checked);
    }

    fn record_strategy(
        &self,
        host: &str,
        strategy: &str,
        time_ms: u64,
        now_secs: u64,
        checked: Option<&str>,
    ) {
        let Some(ref path) = self.path else {
            return;
        };
        // Avoid lock/read/fsync churn on repeated fetches to the same host when
        // the cached strategy is unchanged and freshly persisted on disk.
        if let Ok(mut guard) = self.entries.lock() {
            if let Some(entries) = guard.as_mut() {
                if let Some(existing) = entries.get_mut(host) {
                    if existing.strategy == strategy
                        && existing.cef_required_for.as_deref() == checked
                        && now_secs.saturating_sub(existing.updated_at_epoch_secs)
                            < DISK_REFRESH_INTERVAL_SECS
                    {
                        existing.successes = existing.successes.saturating_add(1);
                        existing.avg_time_ms = (existing.avg_time_ms * 3 + time_ms) / 4;
                        return;
                    }
                }
            }
        }

        let lock_file = match acquire_cache_lock(path) {
            Ok(file) => file,
            Err(err) => {
                crate::log::warn!("failed to lock site cache {}: {}", path.display(), err);
                return;
            }
        };

        let mut merged = match read_cache_map(path) {
            Ok(map) => map,
            Err(CacheReadError::UnsupportedVersion(found)) => {
                crate::log::warn!(
                    "site cache {} uses unsupported schema_version {}, refusing to overwrite",
                    path.display(),
                    found
                );
                drop(lock_file);
                return;
            }
            Err(CacheReadError::Corrupt(err)) => {
                crate::log::warn!(
                    "site cache {} contains corrupted JSON, rebuilding: {}",
                    path.display(),
                    err
                );
                HashMap::new()
            }
            Err(CacheReadError::Io(err)) => {
                crate::log::warn!(
                    "failed to read site cache {} before update, refusing to overwrite: {}",
                    path.display(),
                    err
                );
                drop(lock_file);
                return;
            }
        };

        let entry = merged
            .entry(host.to_string())
            .or_insert_with(|| SiteCacheEntry {
                strategy: strategy.to_string(),
                cef_required_for: None,
                avg_time_ms: time_ms,
                successes: 0,
                updated_at_epoch_secs: now_secs,
            });

        entry.successes = entry.successes.saturating_add(1);
        entry.avg_time_ms = (entry.avg_time_ms * 3 + time_ms) / 4;
        entry.updated_at_epoch_secs = now_secs;
        entry.strategy = strategy.to_string();
        entry.cef_required_for = checked.map(str::to_owned);

        bound_hosts(&mut merged);
        if let Err(err) = save_atomic(path, &merged) {
            crate::log::warn!("failed to save site cache {}: {}", path.display(), err);
        }

        if let Ok(mut guard) = self.entries.lock() {
            *guard = Some(merged);
        }
        drop(lock_file);
    }

    pub fn clear(&self) -> anyhow::Result<()> {
        let Some(ref path) = self.path else {
            return Ok(());
        };
        let lock_file = acquire_cache_lock(path)?;
        if let Ok(mut guard) = self.entries.lock() {
            *guard = Some(HashMap::new());
        }
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        cleanup_abandoned_atomic_temps(path);
        drop(lock_file);
        Ok(())
    }
}

fn bound_hosts(entries: &mut HashMap<String, SiteCacheEntry>) {
    if entries.len() > MAX_SITE_CACHE_HOSTS {
        let mut oldest: Vec<_> = entries
            .iter()
            .map(|(host, entry)| (entry.updated_at_epoch_secs, host))
            .collect();
        oldest.sort_unstable();
        let evictions: Vec<_> = oldest
            .into_iter()
            .take(entries.len() - MAX_SITE_CACHE_HOSTS)
            .map(|(_, host)| host.clone())
            .collect();
        for host in evictions {
            entries.remove(&host);
        }
    }
}

enum CacheReadError {
    Io(std::io::Error),
    Corrupt(serde_json::Error),
    UnsupportedVersion(u64),
}

fn read_cache_map(path: &Path) -> Result<HashMap<String, SiteCacheEntry>, CacheReadError> {
    let data = {
        #[cfg(unix)]
        {
            match crate::anchored_file::open_path_without_symlinks(path) {
                Ok(mut file) => {
                    let mut buf = String::new();
                    use std::io::Read as _;
                    file.read_to_string(&mut buf).map_err(CacheReadError::Io)?;
                    buf
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(HashMap::new());
                }
                Err(err) => return Err(CacheReadError::Io(err)),
            }
        }
        #[cfg(not(unix))]
        {
            match std::fs::read_to_string(path) {
                Ok(data) => data,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(HashMap::new());
                }
                Err(err) => return Err(CacheReadError::Io(err)),
            }
        }
    };
    let value: serde_json::Value = serde_json::from_str(&data).map_err(CacheReadError::Corrupt)?;
    if let Some(version) = value.get("schema_version") {
        let Some(num) = version.as_u64() else {
            return Err(CacheReadError::UnsupportedVersion(0));
        };
        if num != u64::from(SITE_CACHE_SCHEMA_VERSION) {
            return Err(CacheReadError::UnsupportedVersion(num));
        }
        let parsed: VersionedSiteCache =
            serde_json::from_value(value).map_err(CacheReadError::Corrupt)?;
        return Ok(normalize_legacy_strategies(parsed.entries));
    }
    // Legacy v0.10.0 unversioned host-strategy map.
    let entries: HashMap<String, SiteCacheEntry> =
        serde_json::from_value(value).map_err(CacheReadError::Corrupt)?;
    Ok(normalize_legacy_strategies(entries))
}

fn normalize_legacy_strategies(
    mut entries: HashMap<String, SiteCacheEntry>,
) -> HashMap<String, SiteCacheEntry> {
    for entry in entries.values_mut() {
        if entry.strategy == "reqwest" {
            entry.strategy = "http1".to_string();
        }
    }
    entries
}

fn acquire_cache_lock(cache_path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(dir) = cache_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    acquire_private_lock(&cache_path.with_file_name("site-cache.lock"))
}

fn is_expired(entry: &SiteCacheEntry, now_secs: u64) -> bool {
    let ttl = match entry.strategy.as_str() {
        "cef_timeout" | "cdp_timeout" => TIMEOUT_TTL_SECS,
        _ => STRATEGY_TTL_SECS,
    };
    now_secs.saturating_sub(entry.updated_at_epoch_secs) > ttl
}

fn save_atomic(path: &Path, entries: &HashMap<String, SiteCacheEntry>) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let payload = VersionedSiteCache {
        schema_version: SITE_CACHE_SCHEMA_VERSION,
        entries: entries.clone(),
    };
    let data = serde_json::to_vec_pretty(&payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    write_private_file_atomic(path, &data)?;
    cleanup_abandoned_atomic_temps(path);
    Ok(())
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_cache_bounds_distinct_hosts_on_disk_and_in_memory() {
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-510", std::process::id()));
        crate::fs_private::ensure_private_dir(&dir).unwrap();
        let path = dir.join("site-cache.json");
        let entries = (0..MAX_SITE_CACHE_HOSTS)
            .map(|index| {
                (
                    format!("site-{index:03}.example"),
                    SiteCacheEntry {
                        strategy: "http1".into(),
                        cef_required_for: None,
                        avg_time_ms: 1,
                        successes: 1,
                        updated_at_epoch_secs: if index == 1 { 2 } else { 3 },
                    },
                )
            })
            .collect();
        save_atomic(&path, &entries).unwrap();

        let cache = SiteCache::load(path.clone());
        cache.record_at("new.example", "http1", 1, 4);
        cache.record_at("newer.example", "http1", 1, 5);
        let guard = cache.entries.lock().unwrap();
        let mem = guard.as_ref().unwrap();
        let persisted = read_cache_map(&path).ok().unwrap();
        for entries in [mem, &persisted] {
            assert_eq!(entries.len(), MAX_SITE_CACHE_HOSTS);
            assert!(!entries.contains_key("site-001.example"));
            assert!(!entries.contains_key("site-000.example"));
            assert!(entries.contains_key("site-002.example"));
            assert!(entries.contains_key("new.example"));
            assert!(entries.contains_key("newer.example"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn site_cache_record_and_clear_reclaim_abandoned_temp_files() {
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-511", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::fs_private::ensure_private_dir(&dir).unwrap();
        let path = dir.join("site-cache.json");
        let orphan_a = dir.join("site-cache.json.tmp.5093.0");
        let unrelated = dir.join("site-cache.json.bak");
        std::fs::write(&orphan_a, b"abandoned").unwrap();
        std::fs::write(&unrelated, b"keep").unwrap();

        let cache = SiteCache::load(path.clone());
        cache.record_at("example.com", "http1", 12, 100);
        assert!(!orphan_a.exists());
        assert!(unrelated.exists());

        let orphan_b = dir.join("site-cache.json.tmp.9001.3");
        std::fs::write(&orphan_b, b"abandoned-2").unwrap();
        cache.clear().unwrap();
        assert!(!orphan_b.exists());
        assert!(unrelated.exists());

        std::fs::remove_dir_all(dir).unwrap();
    }
}
