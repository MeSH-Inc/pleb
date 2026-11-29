use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::context::{acquire_private_lock, ensure_private_dir, write_private_file_atomic};
use crate::fetch::{sha256_hex, ContentOutcome};
use crate::policy::SourceMode;
use crate::transport::HttpCacheEvidence;

pub const PAGE_CACHE_DEFAULT_TTL_SECS: u64 = 300;
pub const PAGE_CACHE_MAX_TTL_SECS: u64 = 3600;
pub const PAGE_CACHE_MAX_ENTRY_BYTES: usize = 16 * 1024 * 1024;
pub const PAGE_CACHE_MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
pub const PAGE_CACHE_MAX_ENTRIES: usize = 256;

const RECORD_MAGIC: &[u8; 8] = b"PLEBPGC1";
const RECORD_SCHEMA_VERSION: u32 = 1;
const MAX_RECORD_HEADER_BYTES: usize = 64 * 1024;
const TRAILER_SHA256_BYTES: usize = 32;
const PAGE_CACHE_DIR_NAME: &str = "page-cache";
const PAGE_CACHE_LOCK_NAME: &str = "page-cache.lock";
const PAGE_CACHE_GEN_NAME: &str = "page-cache.gen";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageCacheStats {
    pub entries: usize,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PageCacheKey {
    pub schema_version: u32,
    pub request_url: String,
    pub source_mode: &'static str,
    pub apply_rewrites: bool,
    pub accept_header: String,
    pub accept_encoding: String,
    pub user_agent: String,
}

impl PageCacheKey {
    pub fn build(
        request_url: &url::Url,
        source_mode: SourceMode,
        apply_rewrites: bool,
        accept_header: impl Into<String>,
        accept_encoding: impl Into<String>,
        user_agent: impl Into<String>,
    ) -> Self {
        let mut normalized = request_url.clone();
        normalized.set_fragment(None);
        let source_str = match source_mode {
            SourceMode::Auto => "auto",
            SourceMode::Negotiate => "negotiate",
            SourceMode::None => "none",
        };
        Self {
            schema_version: RECORD_SCHEMA_VERSION,
            request_url: normalized.into(),
            source_mode: source_str,
            apply_rewrites,
            accept_header: accept_header.into(),
            accept_encoding: accept_encoding.into(),
            user_agent: user_agent.into(),
        }
    }

    pub fn key_hex(&self) -> String {
        let canonical = serde_json::to_vec(self).unwrap_or_default();
        sha256_hex(&canonical)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PageCacheRecordHeader {
    schema_version: u32,
    key_hex: String,
    request_url: String,
    final_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    extract_base_url: Option<String>,
    status_code: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_type: Option<String>,
    strategy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_modified: Option<String>,
    stored_at_unix: u64,
    expires_at_unix: u64,
    body_len: usize,
    body_sha256: String,
}

#[derive(Debug, Clone)]
pub struct CachedPageEntry {
    pub request_url: String,
    pub final_url: String,
    pub extract_base_url: Option<String>,
    pub status_code: u16,
    pub content_type: Option<String>,
    pub strategy: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub stored_at_unix: u64,
    pub expires_at_unix: u64,
    pub body: Vec<u8>,
}

impl CachedPageEntry {
    pub fn representation_url(&self) -> &str {
        self.extract_base_url
            .as_deref()
            .unwrap_or(self.final_url.as_str())
    }
}

#[derive(Debug, Clone)]
pub enum PageCacheLookup {
    Miss,
    Fresh(CachedPageEntry),
    Stale(CachedPageEntry),
}

#[derive(Debug, Clone)]
pub struct PageCacheStoreInput {
    pub request_url: String,
    pub final_url: String,
    pub extract_base_url: Option<String>,
    pub status_code: u16,
    pub content_type: Option<String>,
    pub strategy: String,
    pub content_outcome: ContentOutcome,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CacheDirectiveEval {
    cacheable: bool,
    must_revalidate_immediately: bool,
    max_age_secs: Option<u64>,
}

/// Strict RFC 9111 Cache-Control parser across repeated headers.
/// Fails closed (returns `cacheable = false`) on `no-store`, `private`,
/// malformed syntax, or unparseable `max-age` values.
fn evaluate_cache_control(headers: &[String]) -> CacheDirectiveEval {
    let mut must_revalidate_immediately = false;
    let mut min_max_age: Option<u64> = None;

    for raw in headers {
        let bytes = raw.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let name_start = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'='
                && bytes[i] != b','
            {
                i += 1;
            }
            let name = &raw[name_start..i];
            if name.is_empty() || !name.bytes().all(is_tchar) {
                return CacheDirectiveEval {
                    cacheable: false,
                    must_revalidate_immediately: false,
                    max_age_secs: None,
                };
            }
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let mut value: Option<String> = None;
            if i < bytes.len() && bytes[i] == b'=' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i >= bytes.len() || bytes[i] == b',' {
                    return CacheDirectiveEval {
                        cacheable: false,
                        must_revalidate_immediately: false,
                        max_age_secs: None,
                    };
                }
                if bytes[i] == b'"' {
                    i += 1;
                    let mut unquoted = String::new();
                    let mut closed = false;
                    while i < bytes.len() {
                        if bytes[i] == b'\\' {
                            i += 1;
                            if i >= bytes.len() {
                                break;
                            }
                            unquoted.push(bytes[i] as char);
                            i += 1;
                        } else if bytes[i] == b'"' {
                            i += 1;
                            closed = true;
                            break;
                        } else {
                            unquoted.push(bytes[i] as char);
                            i += 1;
                        }
                    }
                    if !closed {
                        return CacheDirectiveEval {
                            cacheable: false,
                            must_revalidate_immediately: false,
                            max_age_secs: None,
                        };
                    }
                    value = Some(unquoted);
                } else {
                    let val_start = i;
                    while i < bytes.len() && bytes[i] != b',' && !bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    value = Some(raw[val_start..i].to_string());
                }
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] != b',' {
                    return CacheDirectiveEval {
                        cacheable: false,
                        must_revalidate_immediately: false,
                        max_age_secs: None,
                    };
                }
            }

            if name.eq_ignore_ascii_case("no-store") || name.eq_ignore_ascii_case("private") {
                return CacheDirectiveEval {
                    cacheable: false,
                    must_revalidate_immediately: false,
                    max_age_secs: None,
                };
            } else if name.eq_ignore_ascii_case("no-cache") {
                must_revalidate_immediately = true;
            } else if name.eq_ignore_ascii_case("max-age") {
                let Some(val) = value.as_deref() else {
                    return CacheDirectiveEval {
                        cacheable: false,
                        must_revalidate_immediately: false,
                        max_age_secs: None,
                    };
                };
                if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                    return CacheDirectiveEval {
                        cacheable: false,
                        must_revalidate_immediately: false,
                        max_age_secs: None,
                    };
                }
                let secs = val.parse::<u64>().unwrap_or(PAGE_CACHE_MAX_TTL_SECS);
                min_max_age = Some(min_max_age.map_or(secs, |prev| prev.min(secs)));
            }
        }
    }

    CacheDirectiveEval {
        cacheable: true,
        must_revalidate_immediately,
        max_age_secs: min_max_age,
    }
}

fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// Only `Accept` and `Accept-Encoding` are keyed in `PageCacheKey`.
/// Any other `Vary` field (including `*`, `Cookie`, `Authorization`, `User-Agent`, `Origin`)
/// skips caching cleanly.
fn is_vary_supported(vary_headers: &[String]) -> bool {
    for raw in vary_headers {
        for token in raw.split(',') {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !trimmed.eq_ignore_ascii_case("accept")
                && !trimmed.eq_ignore_ascii_case("accept-encoding")
            {
                return false;
            }
        }
    }
    true
}

/// Parse RFC 9110 IMF-fixdate ("Sun, 06 Nov 1994 08:49:37 GMT") into Unix seconds.
pub(crate) fn parse_http_date_unix(raw: &str) -> Option<u64> {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() != 6 || !parts[5].eq_ignore_ascii_case("GMT") || !parts[0].ends_with(',') {
        return None;
    }
    let day: u32 = parts[1].parse().ok()?;
    let month: u32 = match parts[2] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    if parts[3].len() != 4 {
        return None;
    }
    let year: i64 = parts[3].parse().ok()?;
    if year < 1970 {
        return None;
    }
    let hms: Vec<&str> = parts[4].split(':').collect();
    if hms.len() != 3 {
        return None;
    }
    let hour: u64 = hms[0].parse().ok()?;
    let min: u64 = hms[1].parse().ok()?;
    let sec: u64 = hms[2].parse().ok()?;
    if hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let days = crate::search::days_from_civil(year, month, day);
    if days < 0 || crate::search::civil_from_days(days) != (year, month, day) {
        return None;
    }
    (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + min * 60 + sec.min(59))
}

/// Evaluate Phase B post-acquisition cache admission and compute `expires_at_unix`.
/// Returns `None` if the response is NOT eligible for caching.
pub fn evaluate_admission_expiry(
    evidence: &HttpCacheEvidence,
    status_code: u16,
    content_outcome: ContentOutcome,
    body_len: usize,
    effective_etag: Option<&str>,
    effective_last_modified: Option<&str>,
    now_unix: u64,
) -> Option<u64> {
    if evidence.transport_used_cookies
        || !evidence.cache_evidence_complete
        || evidence.had_set_cookie_any_hop
    {
        return None;
    }
    if !matches!(status_code, 200 | 304) || content_outcome != ContentOutcome::Complete {
        return None;
    }
    if body_len > PAGE_CACHE_MAX_ENTRY_BYTES {
        return None;
    }
    if !is_vary_supported(&evidence.vary) {
        return None;
    }

    let cc = evaluate_cache_control(&evidence.cache_control);
    if !cc.cacheable {
        return None;
    }

    let raw_ttl = if cc.must_revalidate_immediately {
        0
    } else if let Some(max_age) = cc.max_age_secs {
        max_age
    } else if let (Some(exp_raw), Some(date_raw)) =
        (evidence.expires.as_deref(), evidence.date.as_deref())
    {
        match (
            parse_http_date_unix(exp_raw),
            parse_http_date_unix(date_raw),
        ) {
            (Some(exp), Some(date)) => exp.saturating_sub(date),
            _ => 0,
        }
    } else {
        PAGE_CACHE_DEFAULT_TTL_SECS
    };

    let adjusted_ttl = raw_ttl
        .saturating_sub(evidence.age_secs.unwrap_or(0))
        .min(PAGE_CACHE_MAX_TTL_SECS);

    let has_validator = effective_etag.is_some() || effective_last_modified.is_some();
    if adjusted_ttl == 0 && !has_validator {
        return None;
    }

    Some(now_unix.saturating_add(adjusted_ttl))
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct PageCache {
    state_dir: PathBuf,
    max_total_bytes: u64,
    max_entries: usize,
}

impl PageCache {
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            state_dir,
            max_total_bytes: PAGE_CACHE_MAX_TOTAL_BYTES,
            max_entries: PAGE_CACHE_MAX_ENTRIES,
        }
    }

    #[cfg(test)]
    fn with_limits(state_dir: PathBuf, max_total_bytes: u64, max_entries: usize) -> Self {
        Self {
            state_dir,
            max_total_bytes,
            max_entries,
        }
    }

    fn cache_dir(&self) -> PathBuf {
        self.state_dir.join(PAGE_CACHE_DIR_NAME)
    }

    fn lock_path(&self) -> PathBuf {
        self.state_dir.join(PAGE_CACHE_LOCK_NAME)
    }

    fn gen_path(&self) -> PathBuf {
        self.state_dir.join(PAGE_CACHE_GEN_NAME)
    }

    fn entry_path(&self, key_hex: &str) -> PathBuf {
        self.cache_dir().join(format!("{key_hex}.plebcache"))
    }

    /// Read the current generation counter without creating any files.
    pub fn current_generation(&self) -> u64 {
        read_generation_file(&self.gen_path())
    }

    /// Look up a cached entry by `key_hex`. Performs zero writes on miss; updates
    /// file mtime on fresh hit for true LRU eviction ordering.
    pub fn lookup(&self, key_hex: &str, now_unix: u64) -> PageCacheLookup {
        if !is_valid_key_hex(key_hex) {
            return PageCacheLookup::Miss;
        }
        let path = self.entry_path(key_hex);
        let entry = match read_verified_record(&path, key_hex) {
            Ok(Some(entry)) => entry,
            Ok(None) => return PageCacheLookup::Miss,
            Err(_) => {
                let _ = std::fs::remove_file(&path);
                return PageCacheLookup::Miss;
            }
        };

        if now_unix < entry.expires_at_unix {
            touch_entry_mtime(&path);
            PageCacheLookup::Fresh(entry)
        } else if entry.etag.is_some() || entry.last_modified.is_some() {
            PageCacheLookup::Stale(entry)
        } else {
            PageCacheLookup::Miss
        }
    }

    /// Admit and atomically store a new HTTP `200` page record if Phase B passes
    /// and the cache generation has not been bumped by `pleb session clear`.
    pub fn store(
        &self,
        expected_gen: u64,
        key_hex: &str,
        input: &PageCacheStoreInput,
        evidence: &HttpCacheEvidence,
        now_unix: u64,
    ) -> Result<bool> {
        if !is_valid_key_hex(key_hex) {
            return Ok(false);
        }
        let Some(expires_at_unix) = evaluate_admission_expiry(
            evidence,
            input.status_code,
            input.content_outcome,
            input.body.len(),
            evidence.etag.as_deref(),
            evidence.last_modified.as_deref(),
            now_unix,
        ) else {
            return Ok(false);
        };

        let header = PageCacheRecordHeader {
            schema_version: RECORD_SCHEMA_VERSION,
            key_hex: key_hex.to_string(),
            request_url: input.request_url.clone(),
            final_url: input.final_url.clone(),
            extract_base_url: input.extract_base_url.clone(),
            status_code: input.status_code,
            content_type: input.content_type.clone(),
            strategy: input.strategy.clone(),
            etag: evidence.etag.clone(),
            last_modified: evidence.last_modified.clone(),
            stored_at_unix: now_unix,
            expires_at_unix,
            body_len: input.body.len(),
            body_sha256: sha256_hex(&input.body),
        };
        let encoded = encode_record(&header, &input.body)?;

        ensure_private_dir(&self.state_dir)?;
        let _lock = acquire_private_lock(&self.lock_path())?;
        if read_generation_file(&self.gen_path()) != expected_gen {
            return Ok(false);
        }

        let dir = self.cache_dir();
        ensure_private_dir(&dir)?;
        let target = self.entry_path(key_hex);
        write_private_file_atomic(&target, &encoded)?;
        let _ = evict_lru_unlocked(&dir, self.max_total_bytes, self.max_entries, Some(&target));
        Ok(true)
    }

    /// Re-validate a stale entry upon receiving HTTP `304 Not Modified`.
    /// If the `304` response now declares `Set-Cookie`, `no-store`, `private`, or
    /// unsupported `Vary`, evicts the stale entry and returns `Ok(None)`.
    pub fn refresh_on_304(
        &self,
        expected_gen: u64,
        key_hex: &str,
        stale: &CachedPageEntry,
        evidence_304: &HttpCacheEvidence,
        now_unix: u64,
    ) -> Result<Option<CachedPageEntry>> {
        if !is_valid_key_hex(key_hex) {
            return Ok(None);
        }
        let merged_etag = evidence_304.etag.clone().or_else(|| stale.etag.clone());
        let merged_last_mod = evidence_304
            .last_modified
            .clone()
            .or_else(|| stale.last_modified.clone());

        let Some(expires_at_unix) = evaluate_admission_expiry(
            evidence_304,
            304,
            ContentOutcome::Complete,
            stale.body.len(),
            merged_etag.as_deref(),
            merged_last_mod.as_deref(),
            now_unix,
        ) else {
            let _ = self.evict(key_hex);
            return Ok(None);
        };

        let refreshed = CachedPageEntry {
            request_url: stale.request_url.clone(),
            final_url: stale.final_url.clone(),
            extract_base_url: stale.extract_base_url.clone(),
            status_code: 200,
            content_type: stale.content_type.clone(),
            strategy: stale.strategy.clone(),
            etag: merged_etag,
            last_modified: merged_last_mod,
            stored_at_unix: now_unix,
            expires_at_unix,
            body: stale.body.clone(),
        };

        let header = PageCacheRecordHeader {
            schema_version: RECORD_SCHEMA_VERSION,
            key_hex: key_hex.to_string(),
            request_url: refreshed.request_url.clone(),
            final_url: refreshed.final_url.clone(),
            extract_base_url: refreshed.extract_base_url.clone(),
            status_code: 200,
            content_type: refreshed.content_type.clone(),
            strategy: refreshed.strategy.clone(),
            etag: refreshed.etag.clone(),
            last_modified: refreshed.last_modified.clone(),
            stored_at_unix: now_unix,
            expires_at_unix,
            body_len: refreshed.body.len(),
            body_sha256: sha256_hex(&refreshed.body),
        };
        let encoded = encode_record(&header, &refreshed.body)?;

        ensure_private_dir(&self.state_dir)?;
        let _lock = acquire_private_lock(&self.lock_path())?;
        if read_generation_file(&self.gen_path()) == expected_gen {
            let dir = self.cache_dir();
            ensure_private_dir(&dir)?;
            let target = self.entry_path(key_hex);
            write_private_file_atomic(&target, &encoded)?;
            let _ = evict_lru_unlocked(&dir, self.max_total_bytes, self.max_entries, Some(&target));
        }

        Ok(Some(refreshed))
    }

    pub fn evict(&self, key_hex: &str) -> Result<()> {
        if !is_valid_key_hex(key_hex) || !self.cache_dir().exists() {
            return Ok(());
        }
        let _lock = acquire_private_lock(&self.lock_path())?;
        let target = self.entry_path(key_hex);
        match std::fs::remove_file(&target) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

/// Atomically bump `<state_dir>/page-cache.gen` under `<state_dir>/page-cache.lock`
/// and remove `<state_dir>/page-cache/` so in-flight writers cannot resurrect cleared entries.
pub fn clear_page_cache(state_dir: &Path) -> Result<()> {
    ensure_private_dir(state_dir)?;
    let _lock = acquire_private_lock(&state_dir.join(PAGE_CACHE_LOCK_NAME))?;
    let gen_path = state_dir.join(PAGE_CACHE_GEN_NAME);
    let next_gen = read_generation_file(&gen_path).wrapping_add(1);
    write_private_file_atomic(&gen_path, format!("{next_gen}\n").as_bytes())?;

    let cache_dir = state_dir.join(PAGE_CACHE_DIR_NAME);
    if cache_dir.exists() {
        std::fs::remove_dir_all(&cache_dir)?;
    }
    Ok(())
}

/// Read-only inspection of `<state_dir>/page-cache/` for `pleb status --json`.
pub fn page_cache_stats(state_dir: &Path) -> PageCacheStats {
    let cache_dir = state_dir.join(PAGE_CACHE_DIR_NAME);
    let Ok(rd) = std::fs::read_dir(&cache_dir) else {
        return PageCacheStats::default();
    };
    let mut stats = PageCacheStats::default();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("plebcache") {
            continue;
        }
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.is_file() {
                stats.entries += 1;
                stats.bytes = stats.bytes.saturating_add(meta.len());
            }
        }
    }
    stats
}

fn is_valid_key_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn read_generation_file(path: &Path) -> u64 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn encode_record(header: &PageCacheRecordHeader, body: &[u8]) -> Result<Vec<u8>> {
    let header_json = serde_json::to_vec(header)?;
    if header_json.len() > MAX_RECORD_HEADER_BYTES {
        anyhow::bail!("page cache record header exceeded limit");
    }
    let header_len = u32::try_from(header_json.len())?;
    let total_len = RECORD_MAGIC.len() + 4 + header_json.len() + body.len() + TRAILER_SHA256_BYTES;
    let mut buf = Vec::with_capacity(total_len);
    buf.extend_from_slice(RECORD_MAGIC);
    buf.extend_from_slice(&header_len.to_be_bytes());
    buf.extend_from_slice(&header_json);
    buf.extend_from_slice(body);
    let digest = ring::digest::digest(&ring::digest::SHA256, &buf);
    buf.extend_from_slice(digest.as_ref());
    Ok(buf)
}

fn read_verified_record(path: &Path, expected_key_hex: &str) -> Result<Option<CachedPageEntry>> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        anyhow::bail!("page cache entry is not a regular file");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let current_uid = unsafe { libc::geteuid() };
        if meta.uid() != current_uid {
            anyhow::bail!("page cache entry owned by another uid");
        }
    }
    let max_file_len = (RECORD_MAGIC.len()
        + 4
        + MAX_RECORD_HEADER_BYTES
        + PAGE_CACHE_MAX_ENTRY_BYTES
        + TRAILER_SHA256_BYTES) as u64;
    if meta.len() > max_file_len {
        anyhow::bail!("page cache record exceeded maximum size");
    }

    let mut raw = Vec::new();
    file.take(max_file_len + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > max_file_len || raw.len() < RECORD_MAGIC.len() + 4 + TRAILER_SHA256_BYTES
    {
        anyhow::bail!("page cache record truncated or oversized");
    }

    let (payload, trailer) = raw.split_at(raw.len() - TRAILER_SHA256_BYTES);
    let expected_digest = ring::digest::digest(&ring::digest::SHA256, payload);
    if trailer != expected_digest.as_ref() {
        anyhow::bail!("page cache record checksum mismatch");
    }

    if &payload[..RECORD_MAGIC.len()] != RECORD_MAGIC {
        anyhow::bail!("page cache record bad magic");
    }
    let header_len =
        u32::from_be_bytes(payload[RECORD_MAGIC.len()..RECORD_MAGIC.len() + 4].try_into()?)
            as usize;
    if header_len == 0 || header_len > MAX_RECORD_HEADER_BYTES {
        anyhow::bail!("page cache record invalid header length");
    }
    let header_start = RECORD_MAGIC.len() + 4;
    let body_start = header_start.saturating_add(header_len);
    if body_start > payload.len() {
        anyhow::bail!("page cache record header out of bounds");
    }

    let header: PageCacheRecordHeader = serde_json::from_slice(&payload[header_start..body_start])?;
    if header.schema_version != RECORD_SCHEMA_VERSION || header.key_hex != expected_key_hex {
        anyhow::bail!("page cache record schema or key mismatch");
    }
    let body = payload[body_start..].to_vec();
    if body.len() != header.body_len || body.len() > PAGE_CACHE_MAX_ENTRY_BYTES {
        anyhow::bail!("page cache record body length mismatch");
    }
    if sha256_hex(&body) != header.body_sha256 {
        anyhow::bail!("page cache record body sha256 mismatch");
    }

    Ok(Some(CachedPageEntry {
        request_url: header.request_url,
        final_url: header.final_url,
        extract_base_url: header.extract_base_url,
        status_code: header.status_code,
        content_type: header.content_type,
        strategy: header.strategy,
        etag: header.etag,
        last_modified: header.last_modified,
        stored_at_unix: header.stored_at_unix,
        expires_at_unix: header.expires_at_unix,
        body,
    }))
}

fn touch_entry_mtime(path: &Path) {
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

fn evict_lru_unlocked(
    dir: &Path,
    max_total_bytes: u64,
    max_entries: usize,
    protected: Option<&Path>,
) -> Result<usize> {
    let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total_bytes = 0u64;
    for item in std::fs::read_dir(dir)?.flatten() {
        let path = item.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let len = meta.len();
        total_bytes = total_bytes.saturating_add(len);
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        entries.push((path, len, mtime));
    }

    if total_bytes <= max_total_bytes && entries.len() <= max_entries {
        return Ok(0);
    }

    // Evict oldest-accessed entries first.
    entries.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));

    let mut remaining_entries = entries.len();
    let mut evicted = 0usize;
    for (path, len, _) in entries {
        if total_bytes <= max_total_bytes && remaining_entries <= max_entries {
            break;
        }
        if protected.is_some_and(|p| p == path) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            total_bytes = total_bytes.saturating_sub(len);
            remaining_entries = remaining_entries.saturating_sub(1);
            evicted += 1;
        }
    }
    Ok(evicted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir() -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let d = PathBuf::from(format!("/tmp/pleb-t-{}-pc-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        d
    }

    #[test]
    fn rfc9111_cache_control_vary_and_freshness_gates_fail_closed() {
        let base_ev = HttpCacheEvidence {
            cache_evidence_complete: true,
            ..Default::default()
        };

        // Default TTL 300s when no explicit freshness header is present.
        assert_eq!(
            evaluate_admission_expiry(
                &base_ev,
                200,
                ContentOutcome::Complete,
                100,
                None,
                None,
                1000
            ),
            Some(1300)
        );

        // max-age minus Age, clamped to PAGE_CACHE_MAX_TTL_SECS.
        let mut ev = base_ev.clone();
        ev.cache_control = vec!["public, max-age=7200".to_string()];
        ev.age_secs = Some(200);
        assert_eq!(
            evaluate_admission_expiry(&ev, 200, ContentOutcome::Complete, 100, None, None, 1000),
            Some(1000 + PAGE_CACHE_MAX_TTL_SECS)
        );

        // no-store and private (including quoted field lists) are never cached.
        for bad_cc in [
            "no-store",
            "public, no-store",
            "private",
            "private=\"Set-Cookie\"",
            "max-age=notanumber",
            "public, foo=\"unterminated",
        ] {
            let mut bad = base_ev.clone();
            bad.cache_control = vec![bad_cc.to_string()];
            assert_eq!(
                evaluate_admission_expiry(
                    &bad,
                    200,
                    ContentOutcome::Complete,
                    100,
                    Some("\"v1\""),
                    None,
                    1000
                ),
                None,
                "Cache-Control `{bad_cc}` must fail closed"
            );
        }

        // Vary: Accept, Accept-Encoding is allowed; Vary: Cookie / * / User-Agent skipped.
        let mut ok_vary = base_ev.clone();
        ok_vary.vary = vec!["Accept, Accept-Encoding".to_string()];
        assert!(evaluate_admission_expiry(
            &ok_vary,
            200,
            ContentOutcome::Complete,
            100,
            None,
            None,
            1000
        )
        .is_some());
        for bad_vary in ["*", "Cookie", "Accept, Authorization", "User-Agent"] {
            let mut bad = base_ev.clone();
            bad.vary = vec![bad_vary.to_string()];
            assert_eq!(
                evaluate_admission_expiry(
                    &bad,
                    200,
                    ContentOutcome::Complete,
                    100,
                    None,
                    None,
                    1000
                ),
                None,
                "Vary `{bad_vary}` must skip caching"
            );
        }

        // no-cache with ETag stores at expires_at = now (immediate revalidation); without validator skips.
        let mut nc = base_ev.clone();
        nc.cache_control = vec!["no-cache".to_string()];
        assert_eq!(
            evaluate_admission_expiry(&nc, 200, ContentOutcome::Complete, 100, None, None, 1000),
            None
        );
        assert_eq!(
            evaluate_admission_expiry(
                &nc,
                200,
                ContentOutcome::Complete,
                100,
                Some("\"v1\""),
                None,
                1000
            ),
            Some(1000)
        );

        // Set-Cookie on any hop or cookies sent or incomplete evidence skips caching.
        let mut sc = base_ev.clone();
        sc.had_set_cookie_any_hop = true;
        assert_eq!(
            evaluate_admission_expiry(&sc, 200, ContentOutcome::Complete, 100, None, None, 1000),
            None
        );
    }

    #[test]
    fn generation_bump_blocks_stale_commit_and_lru_evicts_oldest() {
        let dir = temp_dir();
        let cache = PageCache::with_limits(dir.clone(), 4096, 2);
        let ev = HttpCacheEvidence {
            cache_evidence_complete: true,
            cache_control: vec!["max-age=60".to_string()],
            etag: Some("\"e1\"".to_string()),
            ..Default::default()
        };
        let input = |u: &str| PageCacheStoreInput {
            request_url: u.to_string(),
            final_url: u.to_string(),
            extract_base_url: None,
            status_code: 200,
            content_type: Some("text/html".to_string()),
            strategy: "cronet".to_string(),
            content_outcome: ContentOutcome::Complete,
            body: b"<html>hello</html>".to_vec(),
        };

        let gen0 = cache.current_generation();
        clear_page_cache(&dir).unwrap();
        let k0 = sha256_hex(b"k0");
        assert!(
            !cache
                .store(gen0, &k0, &input("https://a.example/0"), &ev, 1000)
                .unwrap(),
            "stale generation commit must abort after session clear"
        );
        assert!(matches!(cache.lookup(&k0, 1000), PageCacheLookup::Miss));

        let gen1 = cache.current_generation();
        let k1 = sha256_hex(b"k1");
        let k2 = sha256_hex(b"k2");
        let k3 = sha256_hex(b"k3");
        assert!(cache
            .store(gen1, &k1, &input("https://a.example/1"), &ev, 1000)
            .unwrap());
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(cache
            .store(gen1, &k2, &input("https://a.example/2"), &ev, 1000)
            .unwrap());
        std::thread::sleep(std::time::Duration::from_millis(20));
        // Touch k1 so k2 becomes LRU.
        assert!(matches!(cache.lookup(&k1, 1005), PageCacheLookup::Fresh(_)));
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(cache
            .store(gen1, &k3, &input("https://a.example/3"), &ev, 1000)
            .unwrap());

        assert!(matches!(cache.lookup(&k1, 1005), PageCacheLookup::Fresh(_)));
        assert!(matches!(cache.lookup(&k2, 1005), PageCacheLookup::Miss));
        assert!(matches!(cache.lookup(&k3, 1005), PageCacheLookup::Fresh(_)));

        let stats = page_cache_stats(&dir);
        assert_eq!(stats.entries, 2);
        assert!(stats.bytes > 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
