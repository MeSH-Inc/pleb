use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::fs_private::{
    acquire_private_lock, cleanup_abandoned_atomic_temps, write_private_file_atomic_advisory,
};

const MAX_SITE_CACHE_HOSTS: usize = 512;
/// Version 2 dropped fields that older releases require, so they must leave the file alone.
const SITE_CACHE_SCHEMA_VERSION: u32 = 2;
const STRATEGY_TTL_SECS: u64 = 7 * 24 * 3600;
const DISK_REFRESH_INTERVAL_SECS: u64 = 3600;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VersionedSiteCache {
    schema_version: u32,
    entries: HashMap<String, SiteCacheEntry>,
}

/// A page family that needed a browser. Pages the network answers need no entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteCacheEntry {
    /// `cef` or `cdp`.
    pub strategy: String,
    /// Digest of the exact HTML request that required CEF after a negative
    /// Markdown discovery check. Older hints carry no such evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cef_required_for: Option<String>,
    pub updated_at_epoch_secs: u64,
}

pub struct SiteCache {
    path: Option<PathBuf>,
    loaded: Mutex<Option<Loaded>>,
}

struct Loaded {
    entries: HashMap<String, SiteCacheEntry>,
    /// The file is not valid JSON; the next update replaces it.
    damaged: bool,
    stamp: Option<FileStamp>,
}

/// Tells one version of the file from the next. Writers replace the file, so its identity changes.
#[derive(PartialEq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    inode: u64,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        Some(Self {
            modified: meta.modified().ok(),
            len: meta.len(),
            #[cfg(unix)]
            inode: std::os::unix::fs::MetadataExt::ino(&meta),
        })
    }
}

impl SiteCache {
    /// Constructs an in-memory no-op site cache that performs zero disk reads,
    /// locks, or writes (used by `AuthenticatedRuntime`).
    pub fn disabled() -> Self {
        Self {
            path: None,
            loaded: Mutex::new(None),
        }
    }

    /// Defers reading `site-cache.json` until the first cache lookup or write so
    /// commands that never consult host strategies perform zero cache disk I/O.
    pub fn load(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            loaded: Mutex::new(None),
        }
    }

    /// Reads the file on first use and again whenever another process has replaced it.
    fn current<'a>(path: &Path, slot: &'a mut Option<Loaded>) -> &'a Loaded {
        // Taken before the read, so a file replaced in between is read again next time.
        let stamp = FileStamp::of(path);
        let loaded = match slot.take() {
            Some(loaded) if loaded.stamp == stamp => loaded,
            _ => Self::read(path, stamp),
        };
        slot.insert(loaded)
    }

    fn read(path: &Path, mut stamp: Option<FileStamp>) -> Loaded {
        let mut damaged = false;
        let mut entries = read_cache_map(path).unwrap_or_else(|err| {
            match err {
                CacheReadError::UnsupportedVersion(found) => crate::log::warn!(
                    "site cache {} uses unsupported schema_version {} (supported: {}), ignoring cached hints",
                    path.display(),
                    found,
                    SITE_CACHE_SCHEMA_VERSION
                ),
                CacheReadError::Corrupt(err) => {
                    damaged = true;
                    crate::log::warn!(
                        "site cache {} contains corrupted JSON, starting empty: {}",
                        path.display(),
                        err
                    );
                }
                CacheReadError::Io(err) => {
                    // The file may be readable next time.
                    stamp = None;
                    crate::log::warn!("failed to read site cache {}: {}", path.display(), err);
                }
            }
            HashMap::new()
        });
        bound_hosts(&mut entries);
        Loaded {
            entries,
            damaged,
            stamp,
        }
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
        let mut guard = self.loaded.lock().ok()?;
        let entry = Self::current(path, &mut guard).entries.get(host)?;
        (!is_expired(entry, now_secs)).then(|| entry.clone())
    }

    /// Learns from how a page was fetched. A browser that worked becomes a hint; an answer
    /// from the network removes the hint.
    pub fn record(&self, host: &str, strategy: &str) {
        self.record_at(host, strategy, now_epoch_secs());
    }

    pub fn record_at(&self, host: &str, strategy: &str, now_secs: u64) {
        self.update(
            host,
            is_browser(strategy).then_some((strategy, None)),
            now_secs,
        );
    }

    /// Drops the hint after a browser timed out.
    pub(crate) fn forget(&self, host: &str) {
        self.update(host, None, now_epoch_secs());
    }

    pub(crate) fn record_cef(&self, host: &str, checked: Option<&str>) {
        self.update(host, Some(("cef", checked)), now_epoch_secs());
    }

    fn update(&self, host: &str, hint: Option<(&str, Option<&str>)>, now_secs: u64) {
        let Some(ref path) = self.path else {
            return;
        };
        // Most fetches change nothing here and must not write.
        if let Ok(mut guard) = self.loaded.lock() {
            let loaded = Self::current(path, &mut guard);
            let unchanged = match (loaded.entries.get(host), hint) {
                (None, None) => !loaded.damaged,
                (Some(known), Some((strategy, checked))) => {
                    known.strategy == strategy
                        && known.cef_required_for.as_deref() == checked
                        && now_secs.saturating_sub(known.updated_at_epoch_secs)
                            < DISK_REFRESH_INTERVAL_SECS
                }
                _ => false,
            };
            if unchanged {
                return;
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

        match hint {
            Some((strategy, checked)) => {
                merged.insert(
                    host.to_string(),
                    SiteCacheEntry {
                        strategy: strategy.to_string(),
                        cef_required_for: checked.map(str::to_owned),
                        updated_at_epoch_secs: now_secs,
                    },
                );
            }
            None => {
                merged.remove(host);
            }
        }

        bound_hosts(&mut merged);
        if let Err(err) = save_atomic(path, &merged) {
            crate::log::warn!("failed to save site cache {}: {}", path.display(), err);
        }

        if let Ok(mut guard) = self.loaded.lock() {
            *guard = Some(Loaded {
                entries: merged,
                damaged: false,
                stamp: FileStamp::of(path),
            });
        }
        drop(lock_file);
    }

    pub fn clear(&self) -> anyhow::Result<()> {
        let Some(ref path) = self.path else {
            return Ok(());
        };
        let lock_file = acquire_cache_lock(path)?;
        if let Ok(mut guard) = self.loaded.lock() {
            *guard = None;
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

fn is_browser(strategy: &str) -> bool {
    matches!(strategy, "cef" | "cdp")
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
                    let mut buf = Vec::new();
                    use std::io::Read as _;
                    file.read_to_end(&mut buf).map_err(CacheReadError::Io)?;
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
            match std::fs::read(path) {
                Ok(data) => data,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(HashMap::new());
                }
                Err(err) => return Err(CacheReadError::Io(err)),
            }
        }
    };
    let value: serde_json::Value =
        serde_json::from_slice(&data).map_err(CacheReadError::Corrupt)?;
    if let Some(version) = value.get("schema_version") {
        let Some(num) = version.as_u64() else {
            return Err(CacheReadError::UnsupportedVersion(0));
        };
        if !(1..=u64::from(SITE_CACHE_SCHEMA_VERSION)).contains(&num) {
            return Err(CacheReadError::UnsupportedVersion(num));
        }
        let parsed: VersionedSiteCache =
            serde_json::from_value(value).map_err(CacheReadError::Corrupt)?;
        return Ok(browser_hints(parsed.entries));
    }
    // Legacy v0.10.0 unversioned host-strategy map.
    let entries: HashMap<String, SiteCacheEntry> =
        serde_json::from_value(value).map_err(CacheReadError::Corrupt)?;
    Ok(browser_hints(entries))
}

/// Earlier releases also listed pages that needed no browser.
fn browser_hints(mut entries: HashMap<String, SiteCacheEntry>) -> HashMap<String, SiteCacheEntry> {
    entries.retain(|_, entry| is_browser(&entry.strategy));
    entries
}

fn acquire_cache_lock(cache_path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(dir) = cache_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    acquire_private_lock(&cache_path.with_file_name("site-cache.lock"))
}

fn is_expired(entry: &SiteCacheEntry, now_secs: u64) -> bool {
    now_secs.saturating_sub(entry.updated_at_epoch_secs) > STRATEGY_TTL_SECS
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
    write_private_file_atomic_advisory(path, &data)?;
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
                        strategy: "cef".into(),
                        cef_required_for: None,
                        updated_at_epoch_secs: if index == 1 { 2 } else { 3 },
                    },
                )
            })
            .collect();
        save_atomic(&path, &entries).unwrap();

        let cache = SiteCache::load(path.clone());
        cache.record_at("new.example", "cef", 4);
        cache.record_at("newer.example", "cdp", 5);
        let guard = cache.loaded.lock().unwrap();
        let mem = &guard.as_ref().unwrap().entries;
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
        cache.record_at("example.com", "cef", 100);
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
