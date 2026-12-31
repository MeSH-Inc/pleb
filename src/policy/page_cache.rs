use crate::fs_private::read_generation_file;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::ContentOutcome;
pub use crate::calendar::now_unix_secs;
use crate::fs_private::{
    acquire_private_lock, acquire_private_lock_shared, cleanup_abandoned_atomic_temps,
    ensure_cache_dir_tag, ensure_private_dir, remove_private_state_entry,
    write_private_file_atomic,
};
pub use crate::http_evidence::{
    classify_hop_evidence_refusal, classify_single_hop_refusal, explicit_hop_deadline_unix,
    is_hop_evidence_disqualifying, PublicCaptureRefusal,
};
use crate::http_evidence::{CustodyAdmission, HttpCacheEvidence};
use crate::sha256_hex;

pub const PAGE_CACHE_DEFAULT_TTL_SECS: u64 = 300;
pub const PAGE_CACHE_MAX_TTL_SECS: u64 = 3600;
pub const PAGE_CACHE_MAX_ENTRY_BYTES: usize = 16 * 1024 * 1024;
pub const PAGE_CACHE_MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
pub const PAGE_CACHE_MAX_ENTRIES: usize = 256;

pub const DOCS_INDEX_CACHE_DEFAULT_TTL_SECS: u64 = 86_400;
pub const DOCS_INDEX_CACHE_MAX_TTL_SECS: u64 = 86_400;
pub const DOCS_INDEX_CACHE_MAX_ENTRY_BYTES: usize = 16 * 1024 * 1024;
pub const DOCS_INDEX_CACHE_MAX_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
pub const DOCS_INDEX_CACHE_MAX_ENTRIES: usize = 16;

/// Profile configuring directory, lock/generation files, retention bounds, and TTL ceilings
/// for a [`PageCache`] instance (`docs/89` §6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskCacheProfile {
    pub dir_name: &'static str,
    pub lock_name: &'static str,
    pub gen_name: &'static str,
    pub max_total_bytes: u64,
    pub max_entries: usize,
    pub max_entry_bytes: usize,
    pub default_ttl_secs: u64,
    pub max_ttl_secs: u64,
}

pub const PAGE_CACHE_PROFILE: DiskCacheProfile = DiskCacheProfile {
    dir_name: PAGE_CACHE_DIR_NAME,
    lock_name: PAGE_CACHE_LOCK_NAME,
    gen_name: PAGE_CACHE_GEN_NAME,
    max_total_bytes: PAGE_CACHE_MAX_TOTAL_BYTES,
    max_entries: PAGE_CACHE_MAX_ENTRIES,
    max_entry_bytes: PAGE_CACHE_MAX_ENTRY_BYTES,
    default_ttl_secs: PAGE_CACHE_DEFAULT_TTL_SECS,
    max_ttl_secs: PAGE_CACHE_MAX_TTL_SECS,
};

pub const DOCS_INDEX_CACHE_PROFILE: DiskCacheProfile = DiskCacheProfile {
    dir_name: DOCS_INDEX_CACHE_DIR_NAME,
    lock_name: DOCS_INDEX_CACHE_LOCK_NAME,
    gen_name: DOCS_INDEX_CACHE_GEN_NAME,
    max_total_bytes: DOCS_INDEX_CACHE_MAX_TOTAL_BYTES,
    max_entries: DOCS_INDEX_CACHE_MAX_ENTRIES,
    max_entry_bytes: DOCS_INDEX_CACHE_MAX_ENTRY_BYTES,
    default_ttl_secs: DOCS_INDEX_CACHE_DEFAULT_TTL_SECS,
    max_ttl_secs: DOCS_INDEX_CACHE_MAX_TTL_SECS,
};

const RECORD_MAGIC: &[u8; 8] = b"PLEBPGC1";
// Bumped to 7 for docs/81 W1a + docs/82 W1 completeness/paywall classifiers & mirror paid metadata.
const RECORD_SCHEMA_VERSION: u32 = 7;
const MAX_RECORD_HEADER_BYTES: usize = 64 * 1024;
const TRAILER_SHA256_BYTES: usize = 32;
const PAGE_CACHE_DIR_NAME: &str = "page-cache";
const PAGE_CACHE_LOCK_NAME: &str = "page-cache.lock";
const PAGE_CACHE_GEN_NAME: &str = "page-cache.gen";
pub const DOCS_INDEX_CACHE_DIR_NAME: &str = "docs-index-cache";
const DOCS_INDEX_CACHE_LOCK_NAME: &str = "docs-index-cache.lock";
const DOCS_INDEX_CACHE_GEN_NAME: &str = "docs-index-cache.gen";
const MAX_AUX_METADATA_FILES: usize = 128;
const MAX_AUX_METADATA_FILE_BYTES: u64 = 16 * 1024;
const MAX_HOST_HINTS_PER_FILE: usize = 8;
const MAX_RECORD_FILE_LEN: u64 = (RECORD_MAGIC.len()
    + 4
    + MAX_RECORD_HEADER_BYTES
    + PAGE_CACHE_MAX_ENTRY_BYTES
    + TRAILER_SHA256_BYTES) as u64;

fn validate_record_header_len(len: usize) -> Result<()> {
    if len == 0 || len > MAX_RECORD_HEADER_BYTES {
        anyhow::bail!("page cache record invalid header length");
    }
    Ok(())
}

static REVISION_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_record_revision() -> u64 {
    let seq = REVISION_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let pid = u64::from(std::process::id());
    let mixed = nanos.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ pid.rotate_left(21)
        ^ seq.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    if mixed == 0 {
        1
    } else {
        mixed
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PageCacheStats {
    pub entries: usize,
    pub bytes: u64,
}

impl PageCacheStats {
    pub fn is_empty(&self) -> bool {
        self.entries == 0 && self.bytes == 0
    }
}

/// Persisted root hint recorded in `docs-index-cache/` (hashed filename, zero plaintext paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocsIndexHintRecord {
    pub root_url: String,
    pub index_url: String,
    pub format: String,
    pub verified_public_egress: bool,
    pub expires_at_unix: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NegativeTombstoneRecord {
    status: u16,
    expires_at_unix: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HostHintsFile {
    hints: Vec<DocsIndexHintRecord>,
}

/// All cacheable requests are anonymous, and bodies are stored decoded.
///
/// `Vary: Accept-Encoding` is safe without including encoding in `PageCacheKey` because
/// compressed wire responses (`gzip`, `deflate`, `br`, and Cronet `zstd`) are decoded prior
/// to cache admission; bumping `RECORD_SCHEMA_VERSION` cleanly invalidates prior records
/// whenever negotiated `Accept-Encoding` changes.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AcceptClass {
    Html,
    MarkdownNegotiate,
    Raw,
}

#[derive(Debug, Clone, Serialize)]
pub struct PageCacheKey {
    schema_version: u32,
    request_url: String,
    accept: AcceptClass,
}

impl PageCacheKey {
    pub fn build(request_url: &url::Url, accept: AcceptClass) -> Self {
        let mut normalized = request_url.clone();
        normalized.set_fragment(None);
        Self {
            schema_version: RECORD_SCHEMA_VERSION,
            request_url: normalized.into(),
            accept,
        }
    }

    pub fn key_hex(&self) -> String {
        let canonical = serde_json::to_vec(self).unwrap_or_default();
        sha256_hex(&canonical)
    }
}

pub(crate) fn credential_query(url: &url::Url) -> bool {
    crate::net_identity::has_signed_url_params(url)
}

pub(crate) fn cache_urls_safe(
    request: &str,
    final_url: &str,
    base: Option<&str>,
    redirects: &[String],
) -> bool {
    redirects.len() <= 64
        && [request, final_url]
            .into_iter()
            .chain(base)
            .chain(redirects.iter().map(String::as_str))
            .all(|raw| {
                url::Url::parse(raw).is_ok_and(|u| {
                    matches!(u.scheme(), "http" | "https")
                        && u.username().is_empty()
                        && u.password().is_none()
                        && !credential_query(&u)
                })
            })
}

/// HTML navigation captured before substituting a Markdown mirror.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CachedLink(
    pub String,
    pub Option<String>,
    #[serde(default)] pub crate::surface::LinkPriority,
);
pub type CachedNavigationLinks = Vec<CachedLink>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MirrorMetadata {
    pub title: Option<String>,
    pub author: Option<String>,
    pub published_date: Option<String>,
    #[serde(default)]
    pub is_paid_content: bool,
}

macro_rules! record_header {
    ($name:ident $(<$lt:lifetime>)?, $d:meta, $def:meta, $s:ty, $opt_s:ty, $meta:ty, $links:ty, $slice:ty, $skip_slice:literal) => {
        #[$d]
        struct $name $(<$lt>)? {
            #[$def] verified_public_egress: bool,
            #[$def] markdown_discovery_checked: bool,
            #[$def] redirect_urls: $slice,
            #[$def] had_redirects: bool,
            schema_version: u32, revision: u64, key_hex: $s, request_url: $s, final_url: $s,
            #[$def] #[serde(skip_serializing_if = "Option::is_none")] extract_base_url: $opt_s,
            #[$def] #[serde(skip_serializing_if = "Option::is_none")] mirror_metadata: $meta,
            #[$def] #[serde(skip_serializing_if = "Option::is_none")] navigational_links: $links,
            status_code: u16,
            #[$def] #[serde(skip_serializing_if = "Option::is_none")] content_type: $opt_s,
            strategy: $s,
            #[$def] #[serde(skip_serializing_if = "Option::is_none")] etag: $opt_s,
            #[$def] #[serde(skip_serializing_if = "Option::is_none")] last_modified: $opt_s,
            #[$def] #[serde(skip_serializing_if = $skip_slice)] cache_control: $slice,
            #[$def] #[serde(skip_serializing_if = $skip_slice)] vary: $slice,
            #[$def] #[serde(skip_serializing_if = "Option::is_none")] expires: $opt_s,
            #[$def] #[serde(skip_serializing_if = "Option::is_none")] date: $opt_s,
            #[$def] #[serde(skip_serializing_if = "Option::is_none")] age_secs: Option<u64>,
            stored_at_unix: u64, expires_at_unix: u64, body_len: usize, body_sha256: $s,
        }
    };
}
record_header!(
    PageCacheRecordHeader,
    derive(Debug, Clone, Serialize, Deserialize),
    serde(default),
    String,
    Option<String>,
    Option<MirrorMetadata>,
    Option<CachedNavigationLinks>,
    Vec<String>,
    "Vec::is_empty"
);
record_header!(
    PageCacheRecordHeaderRef<'a>,
    derive(Serialize),
    cfg_attr(any(), serde()),
    &'a str,
    Option<&'a str>,
    Option<&'a MirrorMetadata>,
    Option<&'a [CachedLink]>,
    &'a [String],
    "slice_is_empty"
);

fn slice_is_empty<T>(slice: &&[T]) -> bool {
    slice.is_empty()
}

#[derive(Debug, Clone)]
pub struct CachedPageEntry {
    pub verified_public_egress: bool,
    pub markdown_discovery_checked: bool,
    pub redirect_urls: Vec<String>,
    pub had_redirects: bool,
    pub revision: u64,
    pub request_url: String,
    pub final_url: String,
    pub extract_base_url: Option<String>,
    pub(crate) mirror_metadata: Option<MirrorMetadata>,
    pub navigational_links: Option<CachedNavigationLinks>,
    pub status_code: u16,
    pub content_type: Option<String>,
    pub strategy: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub cache_control: Vec<String>,
    pub vary: Vec<String>,
    pub expires: Option<String>,
    pub date: Option<String>,
    pub age_secs: Option<u64>,
    pub stored_at_unix: u64,
    pub expires_at_unix: u64,
    pub body_sha256: String,
    pub body: Vec<u8>,
}

impl CachedPageEntry {
    pub(crate) fn replay_allowed(&self, public_only: bool, robots: bool) -> bool {
        (!public_only || self.verified_public_egress)
            && (!robots || !self.is_redirected_representation() || !self.redirect_urls.is_empty())
    }
    pub(crate) fn is_mirror_representation(&self) -> bool {
        self.strategy == "markdown_mirror"
            || (self.strategy == "markdown_negotiated" && self.extract_base_url.is_some())
    }
    pub(crate) fn is_redirected_representation(&self) -> bool {
        self.had_redirects || self.request_url != self.final_url
    }
    pub(crate) fn supports_conditional_revalidation(&self) -> bool {
        !self.is_mirror_representation()
            && !self.is_redirected_representation()
            && self
                .extract_base_url
                .as_deref()
                .is_none_or(|base| base == self.request_url)
    }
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
pub(crate) struct CacheObservation {
    pub(crate) generation: u64,
    pub(crate) key: String,
    pub(crate) revision: Option<u64>,
}

impl CacheObservation {
    pub(crate) fn new(generation: u64, key: String, revision: Option<u64>) -> Self {
        Self {
            generation,
            key,
            revision,
        }
    }
}

pub(crate) enum CacheWriteDisposition<'a> {
    Commit {
        input: &'a PageCacheStoreInput<'a>,
        evidence: &'a HttpCacheEvidence,
        now_unix: u64,
        body_sha256: &'a str,
        mirror_metadata: Option<&'a MirrorMetadata>,
    },
    EvictOnly,
}

pub(crate) struct CacheCommit<'a> {
    pub(crate) observation: CacheObservation,
    pub(crate) disposition: CacheWriteDisposition<'a>,
}

#[derive(Debug)]
pub enum Refresh304Outcome {
    Refreshed(Box<CachedPageEntry>),
    AdmissionDeclined,
    Unusable,
}

struct StoreRequest<'a> {
    key_hex: &'a str,
    input: &'a PageCacheStoreInput<'a>,
    evidence: &'a HttpCacheEvidence,
    now_unix: u64,
    body_sha256: Option<&'a str>,
    mirror_metadata: Option<&'a MirrorMetadata>,
}

#[derive(Debug, Clone)]
pub struct PageCacheStoreInput<'a> {
    pub request_url: String,
    pub final_url: String,
    pub extract_base_url: Option<String>,
    pub navigational_links: Option<CachedNavigationLinks>,
    pub status_code: u16,
    pub content_type: Option<String>,
    pub strategy: String,
    pub content_outcome: ContentOutcome,
    pub body: &'a [u8],
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CacheDirectiveEval {
    cacheable: bool,
    must_revalidate_immediately: bool,
    max_age_secs: Option<u64>,
    refusal: Option<PublicCaptureRefusal>,
}

#[cfg(test)]
fn evaluate_cache_control(headers: &[String]) -> CacheDirectiveEval {
    let directives = crate::http_evidence::parse_cache_control_directives(headers);
    let refusal = directives.refusal();
    CacheDirectiveEval {
        cacheable: refusal.is_none(),
        must_revalidate_immediately: refusal.is_none() && directives.must_revalidate_immediately,
        max_age_secs: directives
            .max_age_secs
            .filter(|_| refusal.is_none())
            .map(|secs| secs.min(PAGE_CACHE_MAX_TTL_SECS)),
        refusal,
    }
}

/// Evaluate Phase B post-acquisition cache admission and compute `expires_at_unix`
/// using the default `page-cache` profile.
pub fn evaluate_admission_expiry(
    evidence: &HttpCacheEvidence,
    status_code: u16,
    content_outcome: ContentOutcome,
    body_len: usize,
    effective_etag: Option<&str>,
    effective_last_modified: Option<&str>,
    now_unix: u64,
) -> Option<u64> {
    evaluate_admission_expiry_with_profile(
        &PAGE_CACHE_PROFILE,
        evidence,
        status_code,
        content_outcome,
        body_len,
        effective_etag,
        effective_last_modified,
        now_unix,
    )
}

/// Evaluate Phase B post-acquisition cache admission and compute `expires_at_unix`
/// under `profile`'s entry-byte, default-TTL, and max-TTL bounds.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_admission_expiry_with_profile(
    profile: &DiskCacheProfile,
    evidence: &HttpCacheEvidence,
    status_code: u16,
    content_outcome: ContentOutcome,
    body_len: usize,
    effective_etag: Option<&str>,
    effective_last_modified: Option<&str>,
    now_unix: u64,
) -> Option<u64> {
    let admission = CustodyAdmission::check(evidence).ok()?;
    if !matches!(status_code, 200 | 304) || content_outcome != ContentOutcome::Complete {
        return None;
    }
    if body_len > profile.max_entry_bytes {
        return None;
    }

    let anchor_unix = evidence.received_at_unix.unwrap_or(now_unix).min(now_unix);
    let adjusted_ttl = admission
        .retention_ttl(anchor_unix)
        .unwrap_or_else(|| {
            profile
                .default_ttl_secs
                .saturating_sub(evidence.age_secs.unwrap_or(0))
        })
        .min(profile.max_ttl_secs);
    let final_expires = anchor_unix.saturating_add(adjusted_ttl);
    let expires_at_unix = final_expires.min(evidence.max_chain_expires_at_unix.unwrap_or(u64::MAX));

    let has_validator = effective_etag.is_some() || effective_last_modified.is_some();
    if expires_at_unix <= now_unix && (!has_validator || !evidence.redirect_urls.is_empty()) {
        return None;
    }

    Some(expires_at_unix)
}

#[derive(Debug, Clone)]
pub struct PageCache {
    state_dir: PathBuf,
    profile: DiskCacheProfile,
}

impl PageCache {
    pub fn new(state_dir: PathBuf) -> Self {
        Self::with_profile(state_dir, PAGE_CACHE_PROFILE)
    }

    pub fn for_docs_index(state_dir: PathBuf) -> Self {
        Self::with_profile(state_dir, DOCS_INDEX_CACHE_PROFILE)
    }

    pub fn with_profile(state_dir: PathBuf, profile: DiskCacheProfile) -> Self {
        Self { state_dir, profile }
    }

    pub fn profile(&self) -> DiskCacheProfile {
        self.profile
    }

    #[cfg(test)]
    fn with_limits(state_dir: PathBuf, max_total_bytes: u64, max_entries: usize) -> Self {
        Self {
            state_dir,
            profile: DiskCacheProfile {
                max_total_bytes,
                max_entries,
                ..PAGE_CACHE_PROFILE
            },
        }
    }

    fn cache_dir(&self) -> PathBuf {
        self.state_dir.join(self.profile.dir_name)
    }

    fn lock_path(&self) -> PathBuf {
        self.state_dir.join(self.profile.lock_name)
    }

    fn gen_path(&self) -> PathBuf {
        self.state_dir.join(self.profile.gen_name)
    }

    fn entry_filename(key_hex: &str) -> String {
        format!("{key_hex}.plebcache")
    }

    /// Read the current generation counter without creating any files.
    pub fn current_generation(&self) -> Result<u64> {
        read_generation_file(&self.gen_path())
    }

    /// Look up a cached entry by `key_hex` alongside its atomic generation snapshot.
    /// Performs zero writes when neither `page-cache/` nor `page-cache.gen` exists.
    pub fn lookup_with_generation(
        &self,
        key_hex: &str,
        now_unix: u64,
    ) -> Result<(PageCacheLookup, u64)> {
        let (lookup, generation, _) = self.lookup_for_acquisition(key_hex, now_unix)?;
        Ok((lookup, generation))
    }

    // Even an expired record without validators has a revision for conditional replacement.
    pub(crate) fn lookup_for_acquisition(
        &self,
        key_hex: &str,
        now_unix: u64,
    ) -> Result<(PageCacheLookup, u64, Option<u64>)> {
        if !is_valid_key_hex(key_hex) {
            anyhow::bail!("invalid page cache key");
        }
        let cache_dir = self.cache_dir();
        let gen_path = self.gen_path();
        if !cache_dir.try_exists()?
            && std::fs::symlink_metadata(&gen_path)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok((PageCacheLookup::Miss, 0, None));
        }

        let filename = Self::entry_filename(key_hex);
        // Drop the shared lock before taking exclusive access for a corrupt record.
        for exclusive in [false, true] {
            let _guard = if exclusive {
                acquire_private_lock(&self.lock_path())?
            } else {
                acquire_private_lock_shared(&self.lock_path())?
            };
            let generation = read_generation_file(&gen_path)?;
            match read_verified_record_anchored(&cache_dir, &filename, key_hex) {
                Ok(Some((entry, file))) => {
                    return Ok(Self::classify_lookup_entry(
                        entry, &file, generation, now_unix,
                    ));
                }
                Ok(None) => return Ok((PageCacheLookup::Miss, generation, None)),
                Err(_) if exclusive => {
                    let _ = unlink_entry_anchored(&cache_dir, &filename);
                    return Ok((PageCacheLookup::Miss, generation, None));
                }
                Err(_) => continue,
            }
        }
        unreachable!("the exclusive probe always returns")
    }

    fn classify_lookup_entry(
        entry: CachedPageEntry,
        verified_file: &std::fs::File,
        gen: u64,
        now_unix: u64,
    ) -> (PageCacheLookup, u64, Option<u64>) {
        let revision = Some(entry.revision);
        if now_unix < entry.expires_at_unix {
            touch_verified_file_mtime(verified_file);
            (PageCacheLookup::Fresh(entry), gen, revision)
        } else if entry.etag.is_some() || entry.last_modified.is_some() {
            (PageCacheLookup::Stale(entry), gen, revision)
        } else {
            (PageCacheLookup::Miss, gen, revision)
        }
    }

    /// Offload a read-only `lookup_for_acquisition` onto Tokio's blocking pool so
    /// lock acquisition, disk reads, and SHA-256 verification never stall async workers.
    pub(crate) async fn lookup_for_acquisition_async(
        &self,
        key_hex: String,
        now_unix: u64,
    ) -> Option<(PageCacheLookup, u64, Option<u64>)> {
        let cache = self.clone();
        // An unavailable generation permits uncached I/O, never a cache write.
        tokio::task::spawn_blocking(move || cache.lookup_for_acquisition(&key_hex, now_unix))
            .await
            .ok()?
            .ok()
    }

    /// Look up a cached entry by `key_hex`. Performs zero writes on miss; updates
    /// file mtime on fresh hit for true LRU eviction ordering.
    pub fn lookup(&self, key_hex: &str, now_unix: u64) -> PageCacheLookup {
        self.lookup_with_generation(key_hex, now_unix)
            .map_or(PageCacheLookup::Miss, |(lookup, _)| lookup)
    }

    pub fn can_admit_store(
        &self,
        status_code: u16,
        content_outcome: ContentOutcome,
        body_len: usize,
        evidence: &HttpCacheEvidence,
        now_unix: u64,
    ) -> bool {
        status_code == 200
            && (body_len as u64) < self.profile.max_total_bytes
            && evaluate_admission_expiry_with_profile(
                &self.profile,
                evidence,
                status_code,
                content_outcome,
                body_len,
                evidence.etag.as_deref(),
                evidence.last_modified.as_deref(),
                now_unix,
            )
            .is_some()
    }

    /// Admit and atomically store a new HTTP `200` page record if Phase B passes,
    /// the cache generation has not been bumped by `pleb session clear`, and (when
    /// replacing a stale entry) the on-disk record revision still matches `expected_revision`.
    pub fn store(
        &self,
        expected_gen: u64,
        expected_revision: Option<u64>,
        key_hex: &str,
        input: &PageCacheStoreInput<'_>,
        evidence: &HttpCacheEvidence,
        now_unix: u64,
    ) -> Result<bool> {
        self.store_with_digest(
            expected_gen,
            expected_revision,
            &StoreRequest {
                key_hex,
                input,
                evidence,
                now_unix,
                body_sha256: None,
                mirror_metadata: None,
            },
        )
    }

    /// Async commit-or-evict transition offloading lock acquisition, trailer hashing,
    /// LRU eviction, and disk writes to `spawn_blocking` while enforcing generation and
    /// revision CAS checks under the lock.
    pub(crate) async fn commit_or_evict_async(&self, commit: CacheCommit<'_>) {
        let CacheCommit {
            observation:
                CacheObservation {
                    generation,
                    key,
                    revision,
                },
            disposition,
        } = commit;
        let prepared = match disposition {
            CacheWriteDisposition::Commit {
                input,
                evidence,
                now_unix,
                body_sha256,
                mirror_metadata,
            } => self
                .prepare_store_payload(&StoreRequest {
                    key_hex: &key,
                    input,
                    evidence,
                    now_unix,
                    body_sha256: Some(body_sha256),
                    mirror_metadata,
                })
                .ok()
                .flatten(),
            CacheWriteDisposition::EvictOnly => None,
        };
        if prepared.is_none() && revision.is_none() {
            return;
        }
        let cache = self.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let stored = match prepared {
                Some(payload) => cache
                    .commit_prepared_payload(generation, revision, &key, payload, true)
                    .unwrap_or(false),
                None => false,
            };
            if !stored {
                if let Some(rev) = revision {
                    let _ = cache.evict_if_matches(generation, &key, rev);
                }
            }
        })
        .await;
    }

    fn commit_record_parts(
        &self,
        expected_gen: u64,
        expected_revision: Option<u64>,
        key_hex: &str,
        parts: &[&[u8]],
        encoded_len: u64,
        reject_concurrent_insert: bool,
    ) -> Result<bool> {
        ensure_private_dir(&self.state_dir)?;
        let _lock = acquire_private_lock(&self.lock_path())?;
        if read_generation_file(&self.gen_path())? != expected_gen {
            return Ok(false);
        }

        let dir = self.cache_dir();
        ensure_private_dir(&dir)?;
        ensure_cache_dir_tag(&dir);
        let filename = Self::entry_filename(key_hex);
        if let Some(expected_rev) = expected_revision {
            let current_rev = match read_record_revision_anchored(&dir, &filename, key_hex) {
                Ok(Some(rev)) => rev,
                _ => return Ok(false),
            };
            if current_rev != expected_rev {
                return Ok(false);
            }
        } else if reject_concurrent_insert
            && read_record_revision_anchored(&dir, &filename, key_hex)?.is_some()
        {
            // Acquisition observed a miss. A concurrent insert wins.
            return Ok(false);
        }
        reserve_lru_budget_anchored(
            &dir,
            self.profile.max_total_bytes,
            self.profile.max_entries,
            encoded_len,
            &filename,
        )?;
        write_record_parts_atomic_anchored(&dir, &filename, parts)?;
        Ok(true)
    }

    fn prepare_store_header_prefix(&self, req: &StoreRequest<'_>) -> Result<Option<Vec<u8>>> {
        let input = req.input;
        let evidence = req.evidence;
        if !is_valid_key_hex(req.key_hex)
            || input.status_code != 200
            || !cache_urls_safe(
                &input.request_url,
                &input.final_url,
                input.extract_base_url.as_deref(),
                &evidence.redirect_urls,
            )
        {
            return Ok(None);
        }
        let Some(expires_at_unix) = evaluate_admission_expiry_with_profile(
            &self.profile,
            evidence,
            input.status_code,
            input.content_outcome,
            input.body.len(),
            evidence.etag.as_deref(),
            evidence.last_modified.as_deref(),
            req.now_unix,
        ) else {
            return Ok(None);
        };
        let had_redirects =
            !evidence.redirect_urls.is_empty() || input.request_url != input.final_url;
        if had_redirects && expires_at_unix <= req.now_unix {
            return Ok(None);
        }

        let computed_digest;
        let body_digest = match req.body_sha256 {
            Some(d) => d,
            None => {
                computed_digest = sha256_hex(input.body);
                computed_digest.as_str()
            }
        };
        let header = PageCacheRecordHeaderRef {
            schema_version: RECORD_SCHEMA_VERSION,
            revision: next_record_revision(),
            verified_public_egress: evidence.verified_public_egress,
            markdown_discovery_checked: evidence.markdown_discovery_checked,
            redirect_urls: &evidence.redirect_urls,
            had_redirects,
            key_hex: req.key_hex,
            request_url: &input.request_url,
            final_url: &input.final_url,
            extract_base_url: input.extract_base_url.as_deref(),
            mirror_metadata: req.mirror_metadata,
            navigational_links: input.navigational_links.as_deref(),
            status_code: input.status_code,
            content_type: input.content_type.as_deref(),
            strategy: &input.strategy,
            etag: evidence.etag.as_deref(),
            last_modified: evidence.last_modified.as_deref(),
            cache_control: &evidence.cache_control,
            vary: &evidence.vary,
            expires: evidence.expires.as_deref(),
            date: evidence.date.as_deref(),
            age_secs: evidence.age_secs,
            stored_at_unix: req.now_unix,
            expires_at_unix,
            body_len: input.body.len(),
            body_sha256: body_digest,
        };
        self.encode_checked_prefix(&header, input.body.len())
    }

    fn encode_checked_prefix(
        &self,
        header: &PageCacheRecordHeaderRef<'_>,
        body_len: usize,
    ) -> Result<Option<Vec<u8>>> {
        let prefix = encode_header_prefix(header)?;
        Ok(
            (encoded_record_len(prefix.len(), body_len) <= self.profile.max_total_bytes)
                .then_some(prefix),
        )
    }

    fn prepare_store_payload(&self, req: &StoreRequest<'_>) -> Result<Option<Vec<u8>>> {
        let Some(mut payload) = self.prepare_store_header_prefix(req)? else {
            return Ok(None);
        };
        payload.reserve_exact(req.input.body.len());
        payload.extend_from_slice(req.input.body);
        Ok(Some(payload))
    }

    fn commit_prepared_payload(
        &self,
        expected_gen: u64,
        expected_revision: Option<u64>,
        key_hex: &str,
        payload: Vec<u8>,
        reject_concurrent_insert: bool,
    ) -> Result<bool> {
        let trailer = ring::digest::digest(&ring::digest::SHA256, &payload);
        let encoded_len = (payload.len() as u64).saturating_add(TRAILER_SHA256_BYTES as u64);
        self.commit_record_parts(
            expected_gen,
            expected_revision,
            key_hex,
            &[&payload, trailer.as_ref()],
            encoded_len,
            reject_concurrent_insert,
        )
    }

    fn store_with_digest(
        &self,
        expected_gen: u64,
        expected_revision: Option<u64>,
        req: &StoreRequest<'_>,
    ) -> Result<bool> {
        let Some(prefix) = self.prepare_store_header_prefix(req)? else {
            return Ok(false);
        };
        let trailer = compute_record_trailer(&prefix, req.input.body);
        let encoded_len = encoded_record_len(prefix.len(), req.input.body.len());
        self.commit_record_parts(
            expected_gen,
            expected_revision,
            req.key_hex,
            &[&prefix, req.input.body, trailer.as_ref()],
            encoded_len,
            req.body_sha256.is_some(),
        )
    }

    /// Re-validate a stale entry upon receiving HTTP `304 Not Modified`.
    /// Merges the `304` freshness headers onto the persisted original `200` headers
    /// (preserving directives like `no-cache` when omitted by the `304`), and
    /// requires BOTH `expected_gen` and on-disk `stale.revision` to match under lock.
    pub fn refresh_on_304_with_admission(
        &self,
        expected_gen: u64,
        key_hex: &str,
        mut stale: CachedPageEntry,
        evidence_304: &HttpCacheEvidence,
        now_unix: u64,
        allow_refresh: bool,
    ) -> Result<Refresh304Outcome> {
        if !is_valid_key_hex(key_hex) || !stale.supports_conditional_revalidation() {
            return Ok(Refresh304Outcome::Unusable);
        }
        let has_new_freshness = !evidence_304.cache_control.is_empty()
            || evidence_304.expires.is_some()
            || evidence_304.date.is_some()
            || evidence_304.age_secs.is_some();
        let merged = merge_304_evidence(&stale, evidence_304, now_unix);
        let Some(raw_expires_at_unix) = evaluate_admission_expiry_with_profile(
            &self.profile,
            &merged,
            304,
            ContentOutcome::Complete,
            stale.body.len(),
            merged.etag.as_deref(),
            merged.last_modified.as_deref(),
            now_unix,
        ) else {
            let _ = self.evict_if_matches(expected_gen, key_hex, stale.revision);
            return Ok(Refresh304Outcome::Unusable);
        };
        ensure_private_dir(&self.state_dir)?;
        let _lock = acquire_private_lock(&self.lock_path())?;
        if read_generation_file(&self.gen_path())? != expected_gen {
            return Ok(Refresh304Outcome::Unusable);
        }
        let dir = self.cache_dir();
        if !dir.exists() {
            return Ok(Refresh304Outcome::Unusable);
        }
        let filename = Self::entry_filename(key_hex);
        let current_rev = match read_record_revision_anchored(&dir, &filename, key_hex) {
            Ok(Some(rev)) => rev,
            _ => return Ok(Refresh304Outcome::Unusable),
        };
        if current_rev != stale.revision {
            return Ok(Refresh304Outcome::Unusable);
        }

        if !allow_refresh {
            return Ok(Refresh304Outcome::AdmissionDeclined);
        }
        let expires_at_unix = if has_new_freshness {
            raw_expires_at_unix
        } else {
            // Header-light 304 supplied no new freshness evidence: never renew past stored expiry
            // (including when the initial record hit the local 3600s max-TTL cap).
            raw_expires_at_unix.min(stale.expires_at_unix)
        };

        let new_revision = next_record_revision();
        stale.revision = new_revision;
        stale.verified_public_egress &= evidence_304.verified_public_egress;
        // A Markdown-only 304 does not validate the HTML discovery response.
        stale.mirror_metadata = None;
        stale.navigational_links = None;
        stale.status_code = 200;
        stale.etag = merged.etag;
        stale.last_modified = merged.last_modified;
        stale.cache_control = merged.cache_control;
        stale.vary = merged.vary;
        stale.expires = merged.expires;
        stale.date = merged.date;
        stale.age_secs = merged.age_secs;
        stale.stored_at_unix = now_unix;
        stale.expires_at_unix = expires_at_unix;

        let header = PageCacheRecordHeaderRef {
            schema_version: RECORD_SCHEMA_VERSION,
            revision: new_revision,
            verified_public_egress: stale.verified_public_egress,
            markdown_discovery_checked: stale.markdown_discovery_checked,
            redirect_urls: &stale.redirect_urls,
            had_redirects: stale.had_redirects,
            key_hex,
            request_url: &stale.request_url,
            final_url: &stale.final_url,
            extract_base_url: stale.extract_base_url.as_deref(),
            mirror_metadata: None,
            navigational_links: None,
            status_code: 200,
            content_type: stale.content_type.as_deref(),
            strategy: &stale.strategy,
            etag: stale.etag.as_deref(),
            last_modified: stale.last_modified.as_deref(),
            cache_control: &stale.cache_control,
            vary: &stale.vary,
            expires: stale.expires.as_deref(),
            date: stale.date.as_deref(),
            age_secs: stale.age_secs,
            stored_at_unix: now_unix,
            expires_at_unix,
            body_len: stale.body.len(),
            body_sha256: &stale.body_sha256,
        };
        let Some(prefix) = self.encode_checked_prefix(&header, stale.body.len())? else {
            return Ok(Refresh304Outcome::Unusable);
        };
        let encoded_len = encoded_record_len(prefix.len(), stale.body.len());
        let trailer = compute_record_trailer(&prefix, &stale.body);

        reserve_lru_budget_anchored(
            &dir,
            self.profile.max_total_bytes,
            self.profile.max_entries,
            encoded_len,
            &filename,
        )?;
        write_record_parts_atomic_anchored(
            &dir,
            &filename,
            &[&prefix, &stale.body, trailer.as_ref()],
        )?;
        Ok(Refresh304Outcome::Refreshed(Box::new(stale)))
    }

    /// Async wrapper around [`Self::refresh_on_304_with_admission`] running on `spawn_blocking`.
    pub async fn refresh_on_304_with_admission_async(
        &self,
        expected_gen: u64,
        key_hex: String,
        stale: CachedPageEntry,
        evidence_304: HttpCacheEvidence,
        now_unix: u64,
        allow_refresh: bool,
    ) -> Result<Refresh304Outcome> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || {
            cache.refresh_on_304_with_admission(
                expected_gen,
                &key_hex,
                stale,
                &evidence_304,
                now_unix,
                allow_refresh,
            )
        })
        .await
        .map_err(|err| anyhow::anyhow!("page cache 304 refresh task failed: {err}"))?
    }

    /// Evict a cached entry only if both generation and record revision still match.
    pub fn evict_if_matches(
        &self,
        expected_gen: u64,
        key_hex: &str,
        expected_revision: u64,
    ) -> Result<()> {
        if !is_valid_key_hex(key_hex) || !self.cache_dir().exists() {
            return Ok(());
        }
        let _lock = acquire_private_lock(&self.lock_path())?;
        if read_generation_file(&self.gen_path())? != expected_gen {
            return Ok(());
        }
        let dir = self.cache_dir();
        let filename = Self::entry_filename(key_hex);
        if let Ok(Some(revision)) = read_record_revision_anchored(&dir, &filename, key_hex) {
            if revision == expected_revision {
                let _ = unlink_entry_anchored(&dir, &filename);
            }
        }
        Ok(())
    }

    /// Async wrapper around [`Self::evict_if_matches`] running on `spawn_blocking`.
    pub async fn evict_if_matches_async(
        &self,
        expected_gen: u64,
        key_hex: String,
        expected_revision: u64,
    ) -> Result<()> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || {
            cache.evict_if_matches(expected_gen, &key_hex, expected_revision)
        })
        .await
        .map_err(|err| anyhow::anyhow!("page cache eviction task failed: {err}"))?
    }

    fn tombstone_filename(proxy_key: &str, normalized_url: &str) -> String {
        let key = sha256_hex(format!("neg\0{proxy_key}\0{normalized_url}").as_bytes());
        format!("{key}.neg.json")
    }

    fn host_hints_filename(proxy_key: &str, host: &str) -> String {
        let key =
            sha256_hex(format!("hint\0{proxy_key}\0{}", host.to_ascii_lowercase()).as_bytes());
        format!("{key}.hint.json")
    }

    /// Returns `true` when an unexpired `404`/`410` negative discovery tombstone exists for
    /// `(proxy_key, normalized_url)` inside this cache directory. Performs zero writes on miss.
    pub fn is_negative_tombstone_active(
        &self,
        proxy_key: &str,
        normalized_url: &str,
        now_unix: u64,
    ) -> bool {
        let dir = self.cache_dir();
        if !dir.try_exists().unwrap_or(false) {
            return false;
        }
        let Ok(_guard) = acquire_private_lock_shared(&self.lock_path()) else {
            return false;
        };
        let filename = Self::tombstone_filename(proxy_key, normalized_url);
        let Ok(Some(bytes)) = read_aux_metadata_anchored(&dir, &filename) else {
            return false;
        };
        serde_json::from_slice::<NegativeTombstoneRecord>(&bytes)
            .is_ok_and(|rec| now_unix < rec.expires_at_unix && matches!(rec.status, 404 | 410))
    }

    /// Record a short-TTL negative discovery tombstone for a clean HTTP `404`/`410` response,
    /// fenced by `expected_gen` under the cache lock. Never stores plaintext URLs on disk.
    pub fn record_negative_tombstone(
        &self,
        expected_gen: u64,
        proxy_key: &str,
        normalized_url: &str,
        status: u16,
        ttl_secs: u64,
        now_unix: u64,
    ) -> Result<bool> {
        if !matches!(status, 404 | 410) || ttl_secs == 0 {
            return Ok(false);
        }
        ensure_private_dir(&self.state_dir)?;
        let _lock = acquire_private_lock(&self.lock_path())?;
        if read_generation_file(&self.gen_path())? != expected_gen {
            return Ok(false);
        }
        let dir = self.cache_dir();
        ensure_private_dir(&dir)?;
        ensure_cache_dir_tag(&dir);
        prune_aux_metadata_anchored(&dir, ".neg.json", MAX_AUX_METADATA_FILES)?;
        let record = NegativeTombstoneRecord {
            status,
            expires_at_unix: now_unix.saturating_add(ttl_secs),
        };
        let bytes = serde_json::to_vec(&record)?;
        let filename = Self::tombstone_filename(proxy_key, normalized_url);
        write_record_parts_atomic_anchored(&dir, &filename, &[&bytes])?;
        Ok(true)
    }

    /// Look up unexpired passively- or actively-discovered docs-index root hints for `host`.
    /// Performs zero writes when no hint file exists.
    pub fn lookup_host_hints(
        &self,
        proxy_key: &str,
        host: &str,
        now_unix: u64,
    ) -> Vec<DocsIndexHintRecord> {
        let dir = self.cache_dir();
        if !dir.try_exists().unwrap_or(false) {
            return Vec::new();
        }
        let Ok(_guard) = acquire_private_lock_shared(&self.lock_path()) else {
            return Vec::new();
        };
        let filename = Self::host_hints_filename(proxy_key, host);
        let Ok(Some(bytes)) = read_aux_metadata_anchored(&dir, &filename) else {
            return Vec::new();
        };
        let Ok(file) = serde_json::from_slice::<HostHintsFile>(&bytes) else {
            return Vec::new();
        };
        file.hints
            .into_iter()
            .filter(|h| now_unix < h.expires_at_unix)
            .collect()
    }

    /// Record or refresh a docs-index root hint for `host`, fenced by `expected_gen`.
    pub fn record_host_hint(
        &self,
        expected_gen: u64,
        proxy_key: &str,
        host: &str,
        hint: DocsIndexHintRecord,
        now_unix: u64,
    ) -> Result<bool> {
        if now_unix >= hint.expires_at_unix {
            return Ok(false);
        }
        ensure_private_dir(&self.state_dir)?;
        let _lock = acquire_private_lock(&self.lock_path())?;
        if read_generation_file(&self.gen_path())? != expected_gen {
            return Ok(false);
        }
        let dir = self.cache_dir();
        ensure_private_dir(&dir)?;
        ensure_cache_dir_tag(&dir);
        prune_aux_metadata_anchored(&dir, ".hint.json", MAX_AUX_METADATA_FILES)?;
        let filename = Self::host_hints_filename(proxy_key, host);
        let mut hints = read_aux_metadata_anchored(&dir, &filename)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_slice::<HostHintsFile>(&raw).ok())
            .map(|f| f.hints)
            .unwrap_or_default();
        hints.retain(|h| now_unix < h.expires_at_unix && h.index_url != hint.index_url);
        hints.insert(0, hint);
        hints.truncate(MAX_HOST_HINTS_PER_FILE);
        let bytes = serde_json::to_vec(&HostHintsFile { hints })?;
        if (bytes.len() as u64) > MAX_AUX_METADATA_FILE_BYTES {
            return Ok(false);
        }
        write_record_parts_atomic_anchored(&dir, &filename, &[&bytes])?;
        Ok(true)
    }
}

/// Merge HTTP `304 Not Modified` cache headers over the stored `200` headers per RFC 9111 §3.2.
fn merge_304_evidence(
    stale: &CachedPageEntry,
    evidence_304: &HttpCacheEvidence,
    now_unix: u64,
) -> HttpCacheEvidence {
    if is_hop_evidence_disqualifying(evidence_304) {
        return evidence_304.clone();
    }
    let has_new_freshness = !evidence_304.cache_control.is_empty()
        || evidence_304.expires.is_some()
        || evidence_304.date.is_some()
        || evidence_304.age_secs.is_some();
    let merged_age_secs = if evidence_304.age_secs.is_some() {
        evidence_304.age_secs
    } else if !has_new_freshness {
        // Header-light 304 supplied no new freshness evidence: preserve accumulated age
        // anchored at receipt time so the original lifetime cannot be silently extended.
        let ref_unix = evidence_304
            .received_at_unix
            .unwrap_or(now_unix)
            .min(now_unix);
        Some(
            stale
                .age_secs
                .unwrap_or(0)
                .saturating_add(ref_unix.saturating_sub(stale.stored_at_unix)),
        )
    } else {
        None
    };
    HttpCacheEvidence {
        etag: evidence_304.etag.clone().or_else(|| stale.etag.clone()),
        last_modified: evidence_304
            .last_modified
            .clone()
            .or_else(|| stale.last_modified.clone()),
        cache_control: if !evidence_304.cache_control.is_empty() {
            evidence_304.cache_control.clone()
        } else {
            stale.cache_control.clone()
        },
        vary: if !evidence_304.vary.is_empty() {
            evidence_304.vary.clone()
        } else {
            stale.vary.clone()
        },
        expires: evidence_304
            .expires
            .clone()
            .or_else(|| stale.expires.clone()),
        date: evidence_304.date.clone().or_else(|| stale.date.clone()),
        age_secs: merged_age_secs,
        max_chain_expires_at_unix: evidence_304.max_chain_expires_at_unix,
        received_at_unix: evidence_304.received_at_unix,
        had_set_cookie_any_hop: false,
        disqualified_any_hop: false,
        first_refusal: None,
        anonymous_cache_request: evidence_304.anonymous_cache_request,
        transport_used_cookies: false,
        cache_evidence_complete: true,
        ..Default::default()
    }
}

/// Atomically bump `<state_dir>/<gen_name>` under `<state_dir>/<lock_name>`
/// and remove `<state_dir>/<dir_name>/` so in-flight writers cannot resurrect cleared entries.
pub fn clear_cache_for_profile(state_dir: &Path, profile: DiskCacheProfile) -> Result<()> {
    ensure_private_dir(state_dir)?;
    let _lock = acquire_private_lock(&state_dir.join(profile.lock_name))?;
    let gen_path = state_dir.join(profile.gen_name);
    let next_gen = read_generation_file(&gen_path)?
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("{} generation exhausted", profile.dir_name))?;
    write_private_file_atomic(&gen_path, format!("{next_gen}\n").as_bytes())?;
    cleanup_abandoned_atomic_temps(&gen_path);

    let cache_dir = state_dir.join(profile.dir_name);
    remove_private_state_entry(&cache_dir)?;
    Ok(())
}

/// Atomically bump `<state_dir>/page-cache.gen` under `<state_dir>/page-cache.lock`
/// and remove `<state_dir>/page-cache/` so in-flight writers cannot resurrect cleared entries.
pub fn clear_page_cache(state_dir: &Path) -> Result<()> {
    clear_cache_for_profile(state_dir, PAGE_CACHE_PROFILE)
}

/// Atomically bump `<state_dir>/docs-index-cache.gen` under `<state_dir>/docs-index-cache.lock`
/// and remove `<state_dir>/docs-index-cache/` (including tombstones and root hints).
pub fn clear_docs_index_cache(state_dir: &Path) -> Result<()> {
    clear_cache_for_profile(state_dir, DOCS_INDEX_CACHE_PROFILE)
}

/// Read-only inspection of a disk cache directory for `pleb status --json`.
pub fn cache_stats_for_profile(state_dir: &Path, profile: DiskCacheProfile) -> PageCacheStats {
    let cache_dir = state_dir.join(profile.dir_name);
    let Ok(rd) = std::fs::read_dir(&cache_dir) else {
        return PageCacheStats::default();
    };
    let mut stats = PageCacheStats::default();
    for entry in rd.flatten() {
        let file_name = entry.file_name();
        if Path::new(&file_name).extension().and_then(|e| e.to_str()) != Some("plebcache") {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            if !meta.file_type().is_symlink() && meta.is_file() {
                stats.entries += 1;
                stats.bytes = stats.bytes.saturating_add(meta.len());
            }
        }
    }
    stats
}

/// Read-only inspection of `<state_dir>/page-cache/` for `pleb status --json`.
pub fn page_cache_stats(state_dir: &Path) -> PageCacheStats {
    cache_stats_for_profile(state_dir, PAGE_CACHE_PROFILE)
}

/// Read-only inspection of `<state_dir>/docs-index-cache/` for `pleb status --json`.
pub fn docs_index_cache_stats(state_dir: &Path) -> PageCacheStats {
    cache_stats_for_profile(state_dir, DOCS_INDEX_CACHE_PROFILE)
}

fn read_aux_metadata_anchored(dir: &Path, filename: &str) -> Result<Option<Vec<u8>>> {
    let Some((file, meta)) = open_verified_record_file(dir, filename)? else {
        return Ok(None);
    };
    if meta.len() > MAX_AUX_METADATA_FILE_BYTES {
        anyhow::bail!("aux metadata record exceeded limit");
    }
    let raw =
        crate::anchored_file::read_at_most(&file, meta.len(), MAX_AUX_METADATA_FILE_BYTES + 1)?;
    Ok(Some(raw))
}

fn prune_aux_metadata_anchored(dir: &Path, suffix: &str, max_files: usize) -> Result<()> {
    let mut items: Vec<(String, SystemTime)> = Vec::new();
    for item in std::fs::read_dir(dir)?.flatten() {
        let name = item.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.ends_with(suffix) {
            continue;
        }
        if let Ok(meta) = std::fs::symlink_metadata(item.path()) {
            if meta.is_file() {
                items.push((name_str.to_string(), meta.modified().unwrap_or(UNIX_EPOCH)));
            }
        }
    }
    if items.len() < max_files {
        return Ok(());
    }
    items.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    let drop_count = items.len().saturating_sub(max_files.saturating_sub(1));
    for (name, _) in items.into_iter().take(drop_count) {
        let _ = unlink_entry_anchored(dir, &name);
    }
    Ok(())
}

fn is_valid_key_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn encoded_record_len(prefix_len: usize, body_len: usize) -> u64 {
    (prefix_len as u64)
        .saturating_add(body_len as u64)
        .saturating_add(TRAILER_SHA256_BYTES as u64)
}

fn encode_header_prefix<T: Serialize>(header: &T) -> Result<Vec<u8>> {
    let header_json = serde_json::to_vec(header)?;
    if header_json.len() > MAX_RECORD_HEADER_BYTES {
        anyhow::bail!("page cache record header exceeded limit");
    }
    let header_len = u32::try_from(header_json.len())?;
    let mut prefix = Vec::with_capacity(RECORD_MAGIC.len() + 4 + header_json.len());
    prefix.extend_from_slice(RECORD_MAGIC);
    prefix.extend_from_slice(&header_len.to_be_bytes());
    prefix.extend_from_slice(&header_json);
    Ok(prefix)
}

fn compute_record_trailer(prefix: &[u8], body: &[u8]) -> ring::digest::Digest {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(prefix);
    ctx.update(body);
    ctx.finish()
}

fn encode_record<T: Serialize>(header: &T, body: &[u8]) -> Result<Vec<u8>> {
    let prefix = encode_header_prefix(header)?;
    let trailer = compute_record_trailer(&prefix, body);
    let mut buf = Vec::with_capacity(prefix.len() + body.len() + TRAILER_SHA256_BYTES);
    buf.extend_from_slice(&prefix);
    buf.extend_from_slice(body);
    buf.extend_from_slice(trailer.as_ref());
    Ok(buf)
}

fn parse_header_magic_len(prefix: &[u8]) -> Result<usize> {
    if prefix.len() < RECORD_MAGIC.len() + 4 || &prefix[..RECORD_MAGIC.len()] != RECORD_MAGIC {
        anyhow::bail!("page cache record bad magic");
    }
    let header_len =
        u32::from_be_bytes(prefix[RECORD_MAGIC.len()..RECORD_MAGIC.len() + 4].try_into()?) as usize;
    validate_record_header_len(header_len)?;
    Ok(header_len)
}

fn parse_verified_header(
    header_bytes: &[u8],
    expected_key_hex: Option<&str>,
) -> Result<Option<PageCacheRecordHeader>> {
    let header: PageCacheRecordHeader = serde_json::from_slice(header_bytes)?;
    if !cache_urls_safe(
        &header.request_url,
        &header.final_url,
        header.extract_base_url.as_deref(),
        &header.redirect_urls,
    ) {
        return Ok(None);
    }
    if header.schema_version != RECORD_SCHEMA_VERSION
        || expected_key_hex.is_some_and(|expected| header.key_hex != expected)
    {
        anyhow::bail!("page cache record schema or key mismatch");
    }
    Ok(Some(header))
}

/// Verifies a record and returns its entry, whose body reuses the record's buffer.
fn decode_record_bytes(
    mut raw: Vec<u8>,
    expected_key_hex: Option<&str>,
) -> Result<Option<CachedPageEntry>> {
    if raw.len() as u64 > MAX_RECORD_FILE_LEN
        || raw.len() < RECORD_MAGIC.len() + 4 + TRAILER_SHA256_BYTES
    {
        anyhow::bail!("page cache record truncated or oversized");
    }
    let payload_len = raw.len() - TRAILER_SHA256_BYTES;
    let (payload, trailer) = raw.split_at(payload_len);
    if trailer != ring::digest::digest(&ring::digest::SHA256, payload).as_ref() {
        anyhow::bail!("page cache record checksum mismatch");
    }
    let header_len = parse_header_magic_len(payload)?;
    let header_start = RECORD_MAGIC.len() + 4;
    let body_start = header_start.saturating_add(header_len);
    if body_start > payload.len() {
        anyhow::bail!("page cache record header out of bounds");
    }
    let Some(header) = parse_verified_header(&payload[header_start..body_start], expected_key_hex)?
    else {
        return Ok(None);
    };
    raw.truncate(payload_len);
    raw.drain(..body_start);
    let body = raw;
    if body.len() != header.body_len || body.len() > PAGE_CACHE_MAX_ENTRY_BYTES {
        anyhow::bail!("page cache record body length mismatch");
    }
    if sha256_hex(&body) != header.body_sha256 {
        anyhow::bail!("page cache record body sha256 mismatch");
    }

    Ok(Some(CachedPageEntry {
        revision: header.revision,
        verified_public_egress: header.verified_public_egress,
        markdown_discovery_checked: header.markdown_discovery_checked,
        redirect_urls: header.redirect_urls,
        had_redirects: header.had_redirects,
        request_url: header.request_url,
        final_url: header.final_url,
        extract_base_url: header.extract_base_url,
        mirror_metadata: header.mirror_metadata,
        navigational_links: header.navigational_links,
        status_code: header.status_code,
        content_type: header.content_type,
        strategy: header.strategy,
        etag: header.etag,
        last_modified: header.last_modified,
        cache_control: header.cache_control,
        vary: header.vary,
        expires: header.expires,
        date: header.date,
        age_secs: header.age_secs,
        stored_at_unix: header.stored_at_unix,
        expires_at_unix: header.expires_at_unix,
        body_sha256: header.body_sha256,
        body,
    }))
}

/// Pure in-memory fuzz oracle for `PLEBPGC1` page-cache record decoding and
/// single-bit SHA-256 trailer tamper rejection (performs zero disk I/O).
#[doc(hidden)]
pub fn fuzz_page_cache_record(data: &[u8]) {
    // 1. Arbitrary input decoding must never panic; if a valid record is decoded,
    //    any single-bit tamper in the SHA-256 trailer or payload must fail verification.
    if let Ok(Some(entry)) = decode_record_bytes(data.to_vec(), None) {
        assert!(entry.body.len() <= PAGE_CACHE_MAX_ENTRY_BYTES);
        assert!(cache_urls_safe(
            &entry.request_url,
            &entry.final_url,
            entry.extract_base_url.as_deref(),
            &entry.redirect_urls,
        ));
        let mut tampered_trailer = data.to_vec();
        let last = tampered_trailer.len() - 1;
        tampered_trailer[last] ^= 0x01;
        assert!(
            decode_record_bytes(tampered_trailer, None).is_err(),
            "single-bit SHA-256 trailer tamper must be rejected"
        );
        let mut tampered_payload = data.to_vec();
        tampered_payload[0] ^= 0x01;
        assert!(
            decode_record_bytes(tampered_payload, None).is_err(),
            "single-bit payload tamper must be rejected"
        );
    }

    // 2. Round-trip encode -> decode oracle + single-bit trailer/payload tamper rejection.
    let body = &data[..data.len().min(64 * 1024)];
    let key_hex = sha256_hex(b"pleb-fuzz-page-cache-key");
    let header = PageCacheRecordHeader {
        verified_public_egress: true,
        markdown_discovery_checked: true,
        redirect_urls: Vec::new(),
        had_redirects: false,
        schema_version: RECORD_SCHEMA_VERSION,
        revision: 42,
        key_hex: key_hex.clone(),
        request_url: "https://example.org/fuzz".to_string(),
        final_url: "https://example.org/fuzz".to_string(),
        extract_base_url: None,
        mirror_metadata: None,
        navigational_links: None,
        status_code: 200,
        content_type: Some("text/html".to_string()),
        strategy: "http1".to_string(),
        etag: Some("\"fuzz\"".to_string()),
        last_modified: None,
        cache_control: vec!["public, max-age=60".to_string()],
        vary: Vec::new(),
        expires: None,
        date: None,
        age_secs: None,
        stored_at_unix: 1_800_000_000,
        expires_at_unix: 1_800_000_060,
        body_len: body.len(),
        body_sha256: sha256_hex(body),
    };
    let encoded = encode_record(&header, body).expect("valid page cache record must encode");
    let decoded = decode_record_bytes(encoded.clone(), Some(&key_hex))
        .expect("encoded page cache record must decode")
        .expect("safe URLs must be accepted");
    assert_eq!(decoded.body, body);
    assert_eq!(decoded.revision, header.revision);
    assert_eq!(decoded.final_url, header.final_url);

    let wrong_key = sha256_hex(b"pleb-fuzz-other-key");
    assert!(
        decode_record_bytes(encoded.clone(), Some(&wrong_key)).is_err(),
        "key_hex mismatch must be rejected"
    );

    let trailer_bit = data.first().copied().unwrap_or(0) as usize % (TRAILER_SHA256_BYTES * 8);
    let mut tampered_trailer = encoded.clone();
    let trailer_idx = tampered_trailer.len() - TRAILER_SHA256_BYTES + (trailer_bit / 8);
    tampered_trailer[trailer_idx] ^= 1u8 << (trailer_bit % 8);
    assert!(
        decode_record_bytes(tampered_trailer, Some(&key_hex)).is_err(),
        "single-bit SHA-256 trailer tamper must be rejected"
    );

    let payload_len = encoded.len() - TRAILER_SHA256_BYTES;
    let payload_byte = data.get(1).copied().unwrap_or(0) as usize % payload_len;
    let payload_bit = data.get(2).copied().unwrap_or(0) % 8;
    let mut tampered_payload = encoded;
    tampered_payload[payload_byte] ^= 1u8 << payload_bit;
    assert!(
        decode_record_bytes(tampered_payload, Some(&key_hex)).is_err(),
        "single-bit payload tamper must be rejected"
    );
}

fn open_verified_cache_dir(dir: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::MetadataExt;

    let directory = crate::anchored_file::open_directory(dir)?;
    let metadata = directory.metadata()?;
    if !crate::anchored_file::owned_by_current_user(&metadata) {
        anyhow::bail!("page cache directory owned by another uid");
    }
    if metadata.mode() & 0o077 != 0 {
        anyhow::bail!("page cache directory has group/other permissions");
    }
    Ok(directory)
}

fn open_verified_cache_dir_opt(dir: &Path) -> Result<Option<std::fs::File>> {
    match open_verified_cache_dir(dir) {
        Ok(fd) => Ok(Some(fd)),
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn open_verified_record_file(
    dir: &Path,
    filename: &str,
) -> Result<Option<(std::fs::File, std::fs::Metadata)>> {
    use crate::anchored_file::{open_at, PRIVATE_FILE_FLAGS};
    use std::ffi::CString;

    let Some(dir_fd) = open_verified_cache_dir_opt(dir)? else {
        return Ok(None);
    };
    let file = match open_at(
        &dir_fd,
        &CString::new(filename)?,
        libc::O_RDONLY | PRIVATE_FILE_FLAGS,
        0,
    ) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };

    let meta = file.metadata()?;
    if !meta.is_file() {
        anyhow::bail!("page cache entry is not a regular file");
    }
    if !crate::anchored_file::is_private_regular_file(&meta) {
        anyhow::bail!(
            "page cache entry must be private, owned by the current uid, and single-linked"
        );
    }
    if meta.len() > MAX_RECORD_FILE_LEN {
        anyhow::bail!("page cache record exceeded maximum size");
    }
    Ok(Some((file, meta)))
}

/// Fast anchored header-only revision reader for CAS checks under the exclusive lock.
/// Full record + trailer + body SHA-256 verification remains enforced on all `lookup` paths.
fn read_record_revision_anchored(
    dir: &Path,
    filename: &str,
    expected_key_hex: &str,
) -> Result<Option<u64>> {
    use std::io::Read as _;

    let Some((mut file, meta)) = open_verified_record_file(dir, filename)? else {
        return Ok(None);
    };
    let file_len = meta.len();
    let header_start = RECORD_MAGIC.len() + 4;
    if file_len < (header_start + TRAILER_SHA256_BYTES) as u64 {
        anyhow::bail!("page cache record truncated");
    }
    let mut prefix = [0u8; 12];
    file.read_exact(&mut prefix)?;
    let header_len = parse_header_magic_len(&prefix)?;
    let header_end = (header_start + header_len) as u64;
    if header_end + TRAILER_SHA256_BYTES as u64 > file_len {
        anyhow::bail!("page cache record header out of bounds");
    }
    let mut header_bytes = vec![0u8; header_len];
    file.read_exact(&mut header_bytes)?;
    let Some(header) = parse_verified_header(&header_bytes, Some(expected_key_hex))? else {
        return Ok(None);
    };
    let expected_len = header_end
        .saturating_add(header.body_len as u64)
        .saturating_add(TRAILER_SHA256_BYTES as u64);
    if header.body_len > PAGE_CACHE_MAX_ENTRY_BYTES || file_len != expected_len {
        anyhow::bail!("page cache record length mismatch");
    }
    Ok(Some(header.revision))
}

fn read_verified_record_anchored(
    dir: &Path,
    filename: &str,
    expected_key_hex: &str,
) -> Result<Option<(CachedPageEntry, std::fs::File)>> {
    let Some((file, meta)) = open_verified_record_file(dir, filename)? else {
        return Ok(None);
    };
    let raw = crate::anchored_file::read_at_most(&file, meta.len(), MAX_RECORD_FILE_LEN + 1)?;
    let Some(entry) = decode_record_bytes(raw, Some(expected_key_hex))? else {
        return Ok(None);
    };
    Ok(Some((entry, file)))
}

fn touch_verified_file_mtime(file: &std::fs::File) {
    use std::os::unix::io::AsRawFd;
    unsafe {
        let _ = libc::futimens(file.as_raw_fd(), std::ptr::null());
    }
}

fn unlink_entry_anchored(dir: &Path, filename: &str) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::io::AsRawFd;

    let Some(dir_fd) = open_verified_cache_dir_opt(dir)? else {
        return Ok(());
    };
    let c_name = CString::new(filename)?;
    let rc = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0) };
    if rc != 0 {
        let io_err = std::io::Error::last_os_error();
        if io_err.kind() != std::io::ErrorKind::NotFound {
            return Err(io_err.into());
        }
    }
    Ok(())
}

#[cfg(test)]
fn write_record_atomic_anchored(dir: &Path, filename: &str, bytes: &[u8]) -> Result<()> {
    write_record_parts_atomic_anchored(dir, filename, &[bytes])
}

fn write_record_parts_atomic_anchored(dir: &Path, filename: &str, parts: &[&[u8]]) -> Result<()> {
    let dir_fd = open_verified_cache_dir(dir)?;
    // Not flushed: a record torn by a power loss fails its checksum and is dropped.
    crate::fs_private::write_anchored_parts_atomic(&dir_fd, filename, parts, false)?;
    Ok(())
}

/// Reserve disk budget BEFORE writing a new `incoming_bytes` record into `dir`,
/// evicting oldest-accessed entries via anchored `unlinkat` and propagating errors.
fn reserve_lru_budget_anchored(
    dir: &Path,
    max_total_bytes: u64,
    max_entries: usize,
    incoming_bytes: u64,
    target_filename: &str,
) -> Result<usize> {
    let mut entries: Vec<(String, u64, SystemTime)> = Vec::new();
    let mut total_bytes = 0u64;
    let mut target_present_len: Option<u64> = None;

    for item in std::fs::read_dir(dir)?.flatten() {
        let name = item.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') && name_str.contains(".tmp.") {
            // Reclaim any abandoned temp files left by crashed writers under the exclusive lock.
            unlink_entry_anchored(dir, name_str)?;
            continue;
        }
        if !name_str.ends_with(".plebcache") {
            continue;
        }
        let path = item.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let len = meta.len();
        // Charge the existing target record in `total_bytes` because it coexists on disk
        // with the replacement temp file until `renameat` completes.
        total_bytes = total_bytes.saturating_add(len);
        if name_str == target_filename {
            target_present_len = Some(len);
            continue;
        }
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        entries.push((name_str.to_string(), len, mtime));
    }

    let target_bytes_budget = max_total_bytes.saturating_sub(incoming_bytes);
    let target_entries_budget = max_entries.saturating_sub(1);
    if total_bytes <= target_bytes_budget && entries.len() <= target_entries_budget {
        return Ok(0);
    }

    // Evict oldest-accessed entries first.
    entries.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));

    let mut remaining_entries = entries.len();
    let mut evicted = 0usize;
    for (name, len, _) in entries {
        if total_bytes <= target_bytes_budget && remaining_entries <= target_entries_budget {
            break;
        }
        unlink_entry_anchored(dir, &name)?;
        total_bytes = total_bytes.saturating_sub(len);
        remaining_entries = remaining_entries.saturating_sub(1);
        evicted += 1;
    }
    // If the existing target alone prevents peak disk usage from fitting even after evicting
    // all other entries, unlink the stale target before writing the replacement temp file.
    if total_bytes > target_bytes_budget {
        if let Some(tlen) = target_present_len {
            unlink_entry_anchored(dir, target_filename)?;
            total_bytes = total_bytes.saturating_sub(tlen);
        }
    }
    if total_bytes > target_bytes_budget || remaining_entries > target_entries_budget {
        anyhow::bail!("page cache unable to reclaim enough space for new record");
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
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        d
    }

    #[test]
    fn cache_control_refusal_precedence_scans_every_directive_and_field() {
        use PublicCaptureRefusal::{InvalidCacheControl, NoStore, Private};

        for (fields, refusal) in [
            (vec!["private, no-store"], NoStore),
            (vec!["no-store, PRIVATE"], NoStore),
            (vec!["private", "no-store"], NoStore),
            (vec!["no-store", "private"], NoStore),
            (vec!["max-age=invalid, no-store"], NoStore),
            (vec!["no-store, max-age=invalid"], NoStore),
            (vec!["max-age=1, max-age=2, private"], Private),
            (vec!["private, max-age=1, max-age=2"], Private),
            (vec!["max-age=bad, max-age=60"], InvalidCacheControl),
            (vec!["max-age=60, max-age=bad"], InvalidCacheControl),
            (
                vec!["max-age=1", "max-age=2", "max-age=1"],
                InvalidCacheControl,
            ),
            (vec!["max-age=, public"], InvalidCacheControl),
            (vec!["max-age"], InvalidCacheControl),
            (vec![r#"ext="open, no-store, private"#], InvalidCacheControl),
            (vec![r#"ext="open, no-store"#, "private"], Private),
            (vec![r#"ext="open, private"#, "no-store"], NoStore),
        ] {
            let headers = fields
                .iter()
                .map(|field| (*field).to_owned())
                .collect::<Vec<_>>();
            assert_eq!(
                evaluate_cache_control(&headers),
                CacheDirectiveEval {
                    cacheable: false,
                    must_revalidate_immediately: false,
                    max_age_secs: None,
                    refusal: Some(refusal),
                },
                "{fields:?}"
            );
        }
    }

    #[test]
    fn cache_control_ignores_quoted_extensions_and_preserves_freshness() {
        for (fields, max_age_secs, must_revalidate_immediately) in [
            (vec![r#", ext="private,no-store", , "#], None, false),
            (
                vec![r#"ext="escaped \"quote, no-store", No-Cache, max-age="6\0""#],
                Some(60),
                true,
            ),
            (vec!["max-age=60", "max-age=60, no-cache"], Some(60), true),
            (vec!["max-age=0060", "max-age=60"], Some(60), false),
            (vec!["max-age=000", "max-age=0"], Some(0), false),
            (
                vec!["max-age=18446744073709551616"],
                Some(PAGE_CACHE_MAX_TTL_SECS),
                false,
            ),
            (
                vec![
                    "max-age=18446744073709551616",
                    "max-age=0018446744073709551616",
                ],
                Some(PAGE_CACHE_MAX_TTL_SECS),
                false,
            ),
        ] {
            let headers = fields
                .iter()
                .map(|field| (*field).to_owned())
                .collect::<Vec<_>>();
            assert_eq!(
                evaluate_cache_control(&headers),
                CacheDirectiveEval {
                    cacheable: true,
                    must_revalidate_immediately,
                    max_age_secs,
                    refusal: None,
                },
                "{fields:?}"
            );
        }

        // Distinct max-age values must conflict before u64 overflow clamping.
        for conflicting in [
            vec!["max-age=18446744073709551616, max-age=3600"],
            vec!["max-age=3600", "max-age=18446744073709551616"],
            vec!["max-age=18446744073709551616, max-age=18446744073709551617"],
        ] {
            let headers = conflicting
                .iter()
                .map(|field| (*field).to_owned())
                .collect::<Vec<_>>();
            assert_eq!(
                evaluate_cache_control(&headers),
                CacheDirectiveEval {
                    cacheable: false,
                    must_revalidate_immediately: false,
                    max_age_secs: None,
                    refusal: Some(PublicCaptureRefusal::InvalidCacheControl),
                },
                "{conflicting:?}"
            );
        }
    }

    #[test]
    fn vary_authorization_requires_proven_anonymous_cache_request() {
        let mut ev = HttpCacheEvidence {
            cache_evidence_complete: true,
            vary: vec!["Authorization, Accept-Encoding".into()],
            ..Default::default()
        };
        assert_eq!(
            classify_hop_evidence_refusal(&ev),
            Some(PublicCaptureRefusal::UnsupportedVary)
        );
        ev.anonymous_cache_request = true;
        assert_eq!(classify_hop_evidence_refusal(&ev), None);
        ev.record_refusal(PublicCaptureRefusal::AuthenticatedRequest);
        assert_eq!(
            classify_hop_evidence_refusal(&ev),
            Some(PublicCaptureRefusal::AuthenticatedRequest)
        );
    }

    #[test]
    fn page_key_is_fragment_independent_and_representation_specific() {
        let key = |path: &str, class| {
            PageCacheKey::build(&url::Url::parse(path).unwrap(), class).key_hex()
        };
        let url = "https://example.com/doc";
        let html = key(url, AcceptClass::Html);
        assert_eq!(
            html,
            key("https://example.com/doc#heading", AcceptClass::Html)
        );
        assert_ne!(html, key(url, AcceptClass::MarkdownNegotiate));
        assert_ne!(html, key(url, AcceptClass::Raw));
        assert_ne!(
            key(url, AcceptClass::MarkdownNegotiate),
            key(url, AcceptClass::Raw)
        );
    }

    #[test]
    fn refusal_order_and_daemon_v6_compatibility() {
        use PublicCaptureRefusal::{
            AuthenticatedRequest, IncompleteHeaders, NoStore, SetCookie, TransportUsedCookies,
            UnsupportedVary,
        };

        for refusal in [SetCookie, UnsupportedVary, NoStore] {
            let text = refusal.to_string();
            assert!(text.contains("pleb fetch --raw <url> | pleb evidence import"));
            assert!(text.contains("only if safe"));
        }
        assert!(!AuthenticatedRequest.to_string().contains("hint:"));
        let wire = r#"{"cache_evidence_complete":true,"disqualified_any_hop":true}"#;
        let mut evidence: HttpCacheEvidence = serde_json::from_str(wire).unwrap();
        assert_eq!(evidence.first_refusal, None);
        assert_eq!(
            classify_hop_evidence_refusal(&evidence),
            Some(IncompleteHeaders)
        );
        assert!(serde_json::to_value(&evidence)
            .unwrap()
            .get("first_refusal")
            .is_none());

        evidence.cache_control.push("no-store".into());
        assert_eq!(classify_hop_evidence_refusal(&evidence), Some(NoStore));
        evidence.vary.push("Cookie".into());
        assert_eq!(
            classify_hop_evidence_refusal(&evidence),
            Some(UnsupportedVary)
        );
        evidence.had_set_cookie_any_hop = true;
        assert_eq!(classify_hop_evidence_refusal(&evidence), Some(SetCookie));
        evidence.cache_evidence_complete = false;
        assert_eq!(
            classify_hop_evidence_refusal(&evidence),
            Some(IncompleteHeaders)
        );
        evidence.transport_used_cookies = true;
        assert_eq!(
            classify_hop_evidence_refusal(&evidence),
            Some(TransportUsedCookies)
        );

        evidence.record_refusal(AuthenticatedRequest);
        evidence.record_refusal(TransportUsedCookies);
        assert_eq!(
            classify_hop_evidence_refusal(&evidence),
            Some(AuthenticatedRequest)
        );
        let serialized = serde_json::to_value(&evidence).unwrap();
        assert_eq!(serialized["first_refusal"], "authenticated_request");
        assert_eq!(serialized["disqualified_any_hop"], true);
        assert_eq!(
            serde_json::from_value::<HttpCacheEvidence>(serialized).unwrap(),
            evidence
        );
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
        for bad_vary in [
            "*",
            "Cookie",
            "accept, cookie",
            "accept, *",
            "Accept, Authorization",
            "User-Agent",
        ] {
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
    fn f09_final_response_freshness_anchors_at_receipt_and_preserves_validator_only_stale() {
        let dir = temp_dir();
        let cache = PageCache::new(dir.clone());
        let url = url::Url::parse("https://example.org/slow-body").unwrap();
        let key = PageCacheKey::build(&url, AcceptClass::Html).key_hex();

        let mut ev = HttpCacheEvidence {
            cache_evidence_complete: true,
            ..Default::default()
        };
        ev.capture_header_at("Cache-Control", "public, max-age=5", 1_000);
        ev.capture_header_at("ETag", "\"v1\"", 1_000);

        // Admission at commit time 1_008 (> receipt 1_000 + max-age 5 = 1_005) must store as
        // validator-only stale (expires_at = 1_005), never falsely fresh until 1_013.
        assert_eq!(
            evaluate_admission_expiry(
                &ev,
                200,
                ContentOutcome::Complete,
                12,
                ev.etag.as_deref(),
                None,
                1_008
            ),
            Some(1_005)
        );
        let input = PageCacheStoreInput {
            request_url: url.to_string(),
            final_url: url.to_string(),
            extract_base_url: None,
            navigational_links: None,
            status_code: 200,
            content_type: Some("text/html".to_string()),
            strategy: "http1".to_string(),
            content_outcome: ContentOutcome::Complete,
            body: b"<p>hello</p>",
        };
        assert!(cache.store(0, None, &key, &input, &ev, 1_008).unwrap());
        match cache.lookup(&key, 1_008) {
            PageCacheLookup::Stale(entry) => assert_eq!(entry.expires_at_unix, 1_005),
            other => panic!("expected Stale validator-only entry, got {other:?}"),
        }

        // Without validators, an already-elapsed receipt deadline refuses admission outright.
        let mut no_val = HttpCacheEvidence {
            cache_evidence_complete: true,
            ..Default::default()
        };
        no_val.capture_header_at("Cache-Control", "public, max-age=5", 1_000);
        assert_eq!(
            evaluate_admission_expiry(
                &no_val,
                200,
                ContentOutcome::Complete,
                12,
                None,
                None,
                1_008
            ),
            None
        );

        // Chain deadline intersects receipt-anchored final deadline rather than commit clock.
        let mut chained = ev.clone();
        chained.redirect_urls = vec!["https://example.org/r".to_string()];
        chained.max_chain_expires_at_unix = Some(1_010);
        assert_eq!(
            evaluate_admission_expiry(
                &chained,
                200,
                ContentOutcome::Complete,
                12,
                chained.etag.as_deref(),
                None,
                1_008
            ),
            None
        );
        assert_eq!(
            evaluate_admission_expiry(
                &chained,
                200,
                ContentOutcome::Complete,
                12,
                chained.etag.as_deref(),
                None,
                1_002
            ),
            Some(1_005)
        );
        // Header-light 304 preserves receipt-anchored age without extending past stored expiry.
        let mut stale = match cache.lookup(&key, 1_008) {
            PageCacheLookup::Stale(entry) => entry,
            other => panic!("expected stale entry, got {other:?}"),
        };
        stale.stored_at_unix = 1_000;
        stale.expires_at_unix = 1_060;
        stale.cache_control = vec!["public, max-age=60".to_string()];
        let mut bare_304 = HttpCacheEvidence {
            cache_evidence_complete: true,
            ..Default::default()
        };
        bare_304.capture_header_at("ETag", "\"v1\"", 1_010);
        let merged = merge_304_evidence(&stale, &bare_304, 1_020);
        assert_eq!(merged.age_secs, Some(10));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn damaged_generation_never_grants_a_cache_write() {
        let dir = temp_dir();
        let cache = PageCache::new(dir.clone());
        let key = sha256_hex(b"outstanding");
        assert_eq!(cache.current_generation().unwrap(), 0);
        clear_page_cache(&dir).unwrap();
        for corrupt in ["", "0", "bad", "18446744073709551616", "1\n\n"] {
            std::fs::write(cache.gen_path(), corrupt).unwrap();
            assert!(cache
                .lookup_for_acquisition_async(key.clone(), 1)
                .await
                .is_none());
            assert!(cache
                .commit_record_parts(0, None, &key, &[], 0, true)
                .is_err());
            assert!(clear_page_cache(&dir).is_err());
            assert_eq!(std::fs::read_to_string(cache.gen_path()).unwrap(), corrupt);
        }
        std::fs::write(cache.gen_path(), u64::MAX.to_string()).unwrap();
        assert!(clear_page_cache(&dir).is_err());
        std::fs::remove_file(cache.gen_path()).unwrap();
        std::os::unix::fs::symlink(dir.join("missing"), cache.gen_path()).unwrap();
        assert!(cache.current_generation().is_err());
        assert!(cache.lookup_for_acquisition(&key, 0).is_err());
        std::fs::remove_dir_all(dir).unwrap();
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
            navigational_links: None,
            status_code: 200,
            content_type: Some("text/html".to_string()),
            strategy: "cronet".to_string(),
            content_outcome: ContentOutcome::Complete,
            body: b"<html>hello</html>",
        };

        let gen0 = cache.current_generation().unwrap();
        clear_page_cache(&dir).unwrap();
        let k0 = sha256_hex(b"k0");
        assert!(
            !cache
                .store(gen0, None, &k0, &input("https://a.example/0"), &ev, 1000)
                .unwrap(),
            "stale generation commit must abort after session clear"
        );
        assert!(matches!(cache.lookup(&k0, 1000), PageCacheLookup::Miss));

        let gen1 = cache.current_generation().unwrap();
        let k1 = sha256_hex(b"k1");
        let k2 = sha256_hex(b"k2");
        let k3 = sha256_hex(b"k3");
        assert!(cache
            .store(gen1, None, &k1, &input("https://a.example/1"), &ev, 1000)
            .unwrap());
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(cache
            .store(gen1, None, &k2, &input("https://a.example/2"), &ev, 1000)
            .unwrap());
        std::thread::sleep(std::time::Duration::from_millis(20));
        // Touch k1 so k2 becomes LRU.
        assert!(matches!(cache.lookup(&k1, 1005), PageCacheLookup::Fresh(_)));
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(cache
            .store(gen1, None, &k3, &input("https://a.example/3"), &ev, 1000)
            .unwrap());

        assert!(matches!(cache.lookup(&k1, 1005), PageCacheLookup::Fresh(_)));
        assert!(matches!(cache.lookup(&k2, 1005), PageCacheLookup::Miss));
        assert!(matches!(cache.lookup(&k3, 1005), PageCacheLookup::Fresh(_)));

        let stats = page_cache_stats(&dir);
        assert_eq!(stats.entries, 2);
        assert!(stats.bytes > 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fuzz_page_cache_record_verifies_valid_corrupt_and_arbitrary_inputs() {
        fuzz_page_cache_record(b"");
        fuzz_page_cache_record(b"PLEBPGC1\x00\x00\x00\x02{}");
        fuzz_page_cache_record(b"<html><body>arbitrary fuzz payload</body></html>");

        let body = b"<html><body>valid encoded record</body></html>";
        let key_hex = sha256_hex(b"valid-fuzz-oracle-key");
        let header = PageCacheRecordHeader {
            verified_public_egress: true,
            markdown_discovery_checked: true,
            redirect_urls: Vec::new(),
            had_redirects: false,
            schema_version: RECORD_SCHEMA_VERSION,
            revision: 7,
            key_hex,
            request_url: "https://example.org/valid".into(),
            final_url: "https://example.org/valid".into(),
            extract_base_url: None,
            mirror_metadata: None,
            navigational_links: None,
            status_code: 200,
            content_type: Some("text/html".into()),
            strategy: "http1".into(),
            etag: Some("\"v1\"".into()),
            last_modified: None,
            cache_control: vec!["public, max-age=60".into()],
            vary: Vec::new(),
            expires: None,
            date: None,
            age_secs: None,
            stored_at_unix: 1000,
            expires_at_unix: 1060,
            body_len: body.len(),
            body_sha256: sha256_hex(body),
        };
        let valid_record = encode_record(&header, body).unwrap();
        fuzz_page_cache_record(&valid_record);
    }

    #[test]
    fn shared_read_lock_upgrades_cleanly_on_corrupt_entry_under_concurrent_readers() {
        let dir = temp_dir();
        let cache = PageCache::new(dir.clone());
        let ev = HttpCacheEvidence {
            cache_evidence_complete: true,
            cache_control: vec!["max-age=60".to_string()],
            ..Default::default()
        };
        let key = sha256_hex(b"corrupt-upgrade-key");
        assert!(cache
            .store(
                cache.current_generation().unwrap(),
                None,
                &key,
                &PageCacheStoreInput {
                    request_url: "https://example.org/corrupt".into(),
                    final_url: "https://example.org/corrupt".into(),
                    extract_base_url: None,
                    navigational_links: None,
                    status_code: 200,
                    content_type: Some("text/html".into()),
                    strategy: "http1".into(),
                    content_outcome: ContentOutcome::Complete,
                    body: b"<html>ok</html>",
                },
                &ev,
                1000,
            )
            .unwrap());

        let record_path = cache.cache_dir().join(PageCache::entry_filename(&key));
        let mut bytes = std::fs::read(&record_path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        std::fs::write(&record_path, &bytes).unwrap();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let cache = cache.clone();
                let key = key.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    cache.lookup_for_acquisition(&key, 1005).unwrap()
                })
            })
            .collect();
        for handle in handles {
            let (lookup, _, rev) = handle.join().unwrap();
            assert!(matches!(lookup, PageCacheLookup::Miss));
            assert_eq!(rev, None);
        }
        assert!(
            !record_path.exists(),
            "corrupt cache record must be unlinked after shared->exclusive lock upgrade"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn signed_urls_are_excluded_in_every_cache_position() {
        let plain = "https://example.org/a";
        for query in [
            "X-Amz-Signature=x",
            "x-amz-credential=x",
            "x-amz-security-token=x",
            "X-Goog-Signature=x",
            "x-goog-credential=x",
            "sig=x&se=y",
            "sp=y&sig=x",
            "sig=x&sv=y",
            "access_token=x",
            "auth_token=x",
            "id_token=x",
            "api_key=x",
            "apikey=x",
            "%74oken=x",
            "signature=x&expires=y",
            "expire=y&signature=x",
        ] {
            let signed = format!("{plain}?{query}");
            assert!(!cache_urls_safe(&signed, plain, None, &[]));
            assert!(!cache_urls_safe(plain, &signed, None, &[]));
            assert!(!cache_urls_safe(plain, plain, Some(&signed), &[]));
            assert!(!cache_urls_safe(plain, plain, None, &[signed]));
        }
        assert!(cache_urls_safe(
            plain,
            "https://example.org/?expires=y&sig=x",
            None,
            &[]
        ));
    }

    #[test]
    fn mirror_cas_and_public_provenance_survive_revalidation() {
        let state = crate::evidence::tests::StateDirectory::new();
        let cache = PageCache::new(state.path().to_owned());
        let url = "https://example.org/page.md";
        let key = PageCacheKey::build(
            &url::Url::parse(url).unwrap(),
            AcceptClass::MarkdownNegotiate,
        )
        .key_hex();
        let input = || PageCacheStoreInput {
            request_url: url.into(),
            final_url: url.into(),
            extract_base_url: None,
            navigational_links: None,
            status_code: 200,
            content_type: Some("text/markdown".into()),
            strategy: "markdown_negotiated".into(),
            content_outcome: ContentOutcome::Complete,
            body: b"# Cached",
        };
        let evidence = HttpCacheEvidence {
            cache_evidence_complete: true,
            verified_public_egress: true,
            etag: Some("v1".into()),
            cache_control: vec!["max-age=1".into()],
            ..Default::default()
        };
        let (_, generation, miss) = cache.lookup_for_acquisition(&key, 100).unwrap();
        let commit = |rev: Option<u64>, ev: &HttpCacheEvidence| {
            let inp = input();
            let digest = sha256_hex(inp.body);
            let meta = MirrorMetadata {
                title: Some("HTML title".into()),
                author: None,
                published_date: None,
                is_paid_content: false,
            };
            let stored = cache
                .store_with_digest(
                    generation,
                    rev,
                    &StoreRequest {
                        key_hex: &key,
                        input: &inp,
                        evidence: ev,
                        now_unix: 100,
                        body_sha256: Some(&digest),
                        mirror_metadata: Some(&meta),
                    },
                )
                .unwrap_or(false);
            if !stored {
                if let Some(r) = rev {
                    let _ = cache.evict_if_matches(generation, &key, r);
                }
            }
        };
        commit(miss, &evidence);
        let (PageCacheLookup::Stale(old), _, stale) =
            cache.lookup_for_acquisition(&key, 102).unwrap()
        else {
            panic!()
        };
        assert!(old.replay_allowed(true, true));
        assert!(!old.is_redirected_representation());
        assert!(old.supports_conditional_revalidation());
        commit(miss, &evidence);
        let Refresh304Outcome::Refreshed(newer) = cache
            .refresh_on_304_with_admission(
                generation,
                &key,
                old.clone(),
                &HttpCacheEvidence {
                    verified_public_egress: false,
                    ..evidence.clone()
                },
                102,
                true,
            )
            .unwrap()
        else {
            panic!("expected refreshed entry");
        };
        assert!(old.mirror_metadata.is_some());
        assert!(newer.mirror_metadata.is_none());
        assert!(!newer.replay_allowed(true, false));

        // Redirected entries must never conditionally revalidate via refresh_on_304_with_admission,
        // and still enforce redirect_urls provenance under robots replay checks.
        let mut redirected_entry = old.clone();
        redirected_entry.had_redirects = true;
        redirected_entry.redirect_urls = vec!["https://example.org/via".into(), url.into()];
        assert!(redirected_entry.is_redirected_representation());
        assert!(!redirected_entry.supports_conditional_revalidation());
        assert!(redirected_entry.replay_allowed(true, true));
        assert!(matches!(
            cache
                .refresh_on_304_with_admission(
                    generation,
                    &key,
                    redirected_entry.clone(),
                    &evidence,
                    102,
                    true,
                )
                .unwrap(),
            Refresh304Outcome::Unusable
        ));
        redirected_entry.redirect_urls.clear();
        assert!(!redirected_entry.replay_allowed(false, true));

        commit(stale, &evidence);
        let disallowed = HttpCacheEvidence {
            had_set_cookie_any_hop: true,
            ..evidence
        };
        commit(stale, &disallowed);
        assert_eq!(
            cache.lookup_for_acquisition(&key, 102).unwrap().2,
            Some(newer.revision)
        );
        commit(Some(newer.revision), &disallowed);
        assert!(matches!(cache.lookup(&key, 102), PageCacheLookup::Miss));
    }

    #[test]
    fn legacy_v3_and_v4_records_are_rejected_and_revalidation_predicates_enforce_redirects() {
        let state = crate::evidence::tests::StateDirectory::new();
        let cache = PageCache::new(state.path().to_owned());
        let url = url::Url::parse("https://example.org/docs/guide").unwrap();
        let current_key = PageCacheKey::build(&url, AcceptClass::Html).key_hex();
        let legacy_key = |version: u32| {
            sha256_hex(
                &serde_json::to_vec(&PageCacheKey {
                    schema_version: version,
                    request_url: url.as_str().to_owned(),
                    accept: AcceptClass::Html,
                })
                .unwrap(),
            )
        };
        let v3_key = legacy_key(3);
        let v4_key = legacy_key(4);
        assert_ne!(
            current_key, v3_key,
            "current schema bump must isolate v3 cache keys"
        );
        assert_ne!(
            current_key, v4_key,
            "current schema bump must isolate v4 cache keys"
        );

        let body = b"# Legacy record stored under an older schema";
        let dir = cache.cache_dir();
        ensure_private_dir(&dir).unwrap();

        // Even if a serialized v3 or v4 PLEBPGC1 record (fresh or stale with ETag) exists
        // under either its legacy key or the current key filename, lookup must reject it cleanly
        // as PageCacheLookup::Miss so it can never be served or revalidated.
        for (schema_version, key, expires_at_unix) in [
            (3u32, &v3_key, 9_999_999_999u64),
            (3u32, &current_key, 9_999_999_999u64),
            (4u32, &v4_key, 9_999_999_999u64),
            (4u32, &current_key, 9_999_999_999u64),
            (4u32, &current_key, 500u64),
        ] {
            let header = PageCacheRecordHeader {
                verified_public_egress: true,
                markdown_discovery_checked: true,
                redirect_urls: Vec::new(),
                had_redirects: false,
                schema_version,
                revision: 7,
                key_hex: (*key).clone(),
                request_url: url.as_str().to_owned(),
                final_url: url.as_str().to_owned(),
                extract_base_url: None,
                mirror_metadata: None,
                navigational_links: None,
                status_code: 200,
                content_type: Some("text/markdown".into()),
                strategy: "cronet".into(),
                etag: Some("\"legacy\"".into()),
                last_modified: None,
                cache_control: vec!["max-age=600".into()],
                vary: Vec::new(),
                expires: None,
                date: None,
                age_secs: None,
                stored_at_unix: 1000,
                expires_at_unix,
                body_len: body.len(),
                body_sha256: sha256_hex(body),
            };
            let encoded = encode_record(&header, body).unwrap();
            let filename = PageCache::entry_filename(key);
            write_record_atomic_anchored(&dir, &filename, &encoded).unwrap();
            assert!(matches!(cache.lookup(key, 1005), PageCacheLookup::Miss));
            assert!(matches!(
                cache.lookup_for_acquisition(key, 1005).unwrap().0,
                PageCacheLookup::Miss
            ));
        }

        let make_entry = |strategy: &str, extract_base_url: Option<&str>| CachedPageEntry {
            verified_public_egress: true,
            markdown_discovery_checked: true,
            redirect_urls: Vec::new(),
            had_redirects: false,
            revision: 1,
            request_url: url.as_str().to_owned(),
            final_url: url.as_str().to_owned(),
            extract_base_url: extract_base_url.map(str::to_owned),
            mirror_metadata: None,
            navigational_links: None,
            status_code: 200,
            content_type: Some("text/html".into()),
            strategy: strategy.to_owned(),
            etag: Some("\"e1\"".into()),
            last_modified: None,
            cache_control: Vec::new(),
            vary: Vec::new(),
            expires: None,
            date: None,
            age_secs: None,
            stored_at_unix: 1000,
            expires_at_unix: 1600,
            body_sha256: sha256_hex(b"body"),
            body: b"body".to_vec(),
        };
        let html_entry = make_entry("cronet", None);
        assert!(!html_entry.is_mirror_representation());
        assert!(!html_entry.is_redirected_representation());
        assert!(html_entry.supports_conditional_revalidation());

        let mirror_by_strategy = make_entry("markdown_mirror", None);
        assert!(mirror_by_strategy.is_mirror_representation());
        assert!(!mirror_by_strategy.supports_conditional_revalidation());

        let mirror_by_base = make_entry(
            "markdown_negotiated",
            Some("https://example.org/docs/guide.md"),
        );
        assert!(mirror_by_base.is_mirror_representation());
        assert!(!mirror_by_base.supports_conditional_revalidation());

        // Direct negotiated markdown (no alternate extract_base_url or mirror metadata) is not a mirror.
        let direct_negotiated = make_entry("markdown_negotiated", None);
        assert!(!direct_negotiated.is_mirror_representation());
        assert!(direct_negotiated.supports_conditional_revalidation());

        // Non-mirror alternate representations (feed_rewrite, structured_api) must not be
        // misclassified as Markdown mirrors, yet still decline conditional revalidation when
        // fetched from an alternate URL.
        let feed_rewrite = make_entry("feed_rewrite", Some("https://www.reddit.com/r/rust.rss"));
        assert!(!feed_rewrite.is_mirror_representation());
        assert!(!feed_rewrite.supports_conditional_revalidation());

        let structured_api_alt = make_entry(
            "structured_api",
            Some("https://crates.io/api/v1/crates/serde"),
        );
        assert!(!structured_api_alt.is_mirror_representation());
        assert!(!structured_api_alt.supports_conditional_revalidation());

        let structured_api_direct = make_entry("structured_api", None);
        assert!(!structured_api_direct.is_mirror_representation());
        assert!(structured_api_direct.supports_conditional_revalidation());

        let same_base = make_entry("cronet", Some(url.as_str()));
        assert!(!same_base.is_mirror_representation());
        assert!(same_base.supports_conditional_revalidation());

        let mut redirected_by_flag = make_entry("cronet", None);
        redirected_by_flag.had_redirects = true;
        assert!(redirected_by_flag.is_redirected_representation());
        assert!(!redirected_by_flag.supports_conditional_revalidation());

        let mut redirected_by_url = make_entry("cronet", None);
        redirected_by_url.final_url = "https://example.org/docs/guide-v2".into();
        assert!(redirected_by_url.is_redirected_representation());
        assert!(!redirected_by_url.supports_conditional_revalidation());

        // Redirected responses whose absolute chain deadline has expired (or is zero) must not
        // be admitted even with validators, both via redirect_urls and via request_url != final_url.
        let expired_chain_ev = HttpCacheEvidence {
            cache_evidence_complete: true,
            etag: Some("\"v1\"".into()),
            cache_control: vec!["max-age=600".into()],
            max_chain_expires_at_unix: Some(1000),
            ..Default::default()
        };
        let mut expired_chain_with_redirects = expired_chain_ev.clone();
        expired_chain_with_redirects
            .redirect_urls
            .push("https://example.org/docs/guide-v1".into());
        assert_eq!(
            evaluate_admission_expiry(
                &expired_chain_with_redirects,
                200,
                ContentOutcome::Complete,
                10,
                Some("\"v1\""),
                None,
                1000
            ),
            None
        );
        // Exhausted during slow destination fetch (deadline 1002 < arrival now_unix 1004).
        let exhausted_redirect = HttpCacheEvidence {
            max_chain_expires_at_unix: Some(1002),
            ..expired_chain_with_redirects.clone()
        };
        assert_eq!(
            evaluate_admission_expiry(
                &exhausted_redirect,
                200,
                ContentOutcome::Complete,
                10,
                Some("\"v1\""),
                None,
                1004
            ),
            None
        );
        // Still fresh redirected chain caps expiry at the redirect's absolute deadline.
        assert_eq!(
            evaluate_admission_expiry(
                &exhausted_redirect,
                200,
                ContentOutcome::Complete,
                10,
                Some("\"v1\""),
                None,
                1001
            ),
            Some(1002)
        );
        // Non-redirected entry with validator caps cleanly at max_chain_expires_at_unix.
        assert_eq!(
            evaluate_admission_expiry(
                &expired_chain_ev,
                200,
                ContentOutcome::Complete,
                10,
                Some("\"v1\""),
                None,
                1000
            ),
            Some(1000)
        );
        let stored = cache
            .store(
                cache.current_generation().unwrap(),
                None,
                &current_key,
                &PageCacheStoreInput {
                    request_url: url.as_str().to_owned(),
                    final_url: "https://example.org/docs/guide-v1".into(),
                    extract_base_url: None,
                    navigational_links: None,
                    status_code: 200,
                    content_type: Some("text/html".into()),
                    strategy: "cronet".into(),
                    content_outcome: ContentOutcome::Complete,
                    body: b"<html>v1</html>",
                },
                &expired_chain_ev,
                1000,
            )
            .unwrap();
        assert!(
            !stored,
            "redirected response with expired absolute chain deadline must not be admitted even with ETag"
        );

        // explicit_hop_deadline_unix handles no-cache, must-revalidate, max-age, Expires, and bare hops.
        let bare = HttpCacheEvidence {
            cache_evidence_complete: true,
            ..Default::default()
        };
        assert_eq!(explicit_hop_deadline_unix(&bare, 1000), None);
        for zero_cc in ["no-cache", "must-revalidate", "max-age=0"] {
            let ev = HttpCacheEvidence {
                cache_control: vec![zero_cc.into()],
                ..bare.clone()
            };
            assert_eq!(
                explicit_hop_deadline_unix(&ev, 1000),
                Some(1000),
                "{zero_cc}"
            );
        }
        let max_age_must_revalidate = HttpCacheEvidence {
            cache_control: vec!["max-age=60, must-revalidate".into()],
            ..bare.clone()
        };
        assert_eq!(
            explicit_hop_deadline_unix(&max_age_must_revalidate, 1000),
            Some(1060)
        );
        let aged = HttpCacheEvidence {
            cache_control: vec!["max-age=100".into()],
            age_secs: Some(35),
            ..bare.clone()
        };
        assert_eq!(explicit_hop_deadline_unix(&aged, 1000), Some(1065));
        let invalid_expires = HttpCacheEvidence {
            expires: Some("0".into()),
            ..bare.clone()
        };
        assert_eq!(
            explicit_hop_deadline_unix(&invalid_expires, 1000),
            Some(1000)
        );
        let dated_expires = HttpCacheEvidence {
            date: Some("Sun, 06 Nov 1994 08:49:00 GMT".into()),
            expires: Some("Sun, 06 Nov 1994 08:50:00 GMT".into()),
            age_secs: Some(15),
            ..bare
        };
        assert_eq!(explicit_hop_deadline_unix(&dated_expires, 1000), Some(1045));
    }

    #[test]
    fn read_record_revision_anchored_validates_header_and_exact_length() {
        let state = crate::evidence::tests::StateDirectory::new();
        let dir = state.path().join(PAGE_CACHE_DIR_NAME);
        ensure_private_dir(&dir).unwrap();
        let url = url::Url::parse("https://example.org/rev-check").unwrap();
        let key_hex = PageCacheKey::build(&url, AcceptClass::Html).key_hex();
        let body = b"hello world";
        let header = PageCacheRecordHeader {
            verified_public_egress: true,
            markdown_discovery_checked: true,
            redirect_urls: Vec::new(),
            had_redirects: false,
            schema_version: RECORD_SCHEMA_VERSION,
            revision: 9876,
            key_hex: key_hex.clone(),
            request_url: url.to_string(),
            final_url: url.to_string(),
            extract_base_url: None,
            mirror_metadata: None,
            navigational_links: None,
            status_code: 200,
            content_type: Some("text/plain".into()),
            strategy: "http1".into(),
            etag: None,
            last_modified: None,
            cache_control: Vec::new(),
            vary: Vec::new(),
            expires: None,
            date: None,
            age_secs: None,
            stored_at_unix: 1000,
            expires_at_unix: 1300,
            body_len: body.len(),
            body_sha256: sha256_hex(body),
        };
        let encoded = encode_record(&header, body).unwrap();
        let filename = PageCache::entry_filename(&key_hex);
        write_record_atomic_anchored(&dir, &filename, &encoded).unwrap();
        assert_eq!(
            read_record_revision_anchored(&dir, &filename, &key_hex).unwrap(),
            Some(9876)
        );

        // Wrong key fails closed.
        let other_key = sha256_hex(b"other");
        assert!(read_record_revision_anchored(&dir, &filename, &other_key).is_err());

        // Truncated body (length mismatch) fails closed.
        write_record_atomic_anchored(&dir, &filename, &encoded[..encoded.len() - 1]).unwrap();
        assert!(read_record_revision_anchored(&dir, &filename, &key_hex).is_err());

        // Bad magic fails closed.
        let mut bad_magic = encoded.clone();
        bad_magic[0] ^= 0x01;
        write_record_atomic_anchored(&dir, &filename, &bad_magic).unwrap();
        assert!(read_record_revision_anchored(&dir, &filename, &key_hex).is_err());

        // Corrupt trailer is still caught on full lookup (header-only check skips trailer).
        let mut bad_trailer = encoded;
        let last = bad_trailer.len() - 1;
        bad_trailer[last] ^= 0x01;
        write_record_atomic_anchored(&dir, &filename, &bad_trailer).unwrap();
        assert_eq!(
            read_record_revision_anchored(&dir, &filename, &key_hex).unwrap(),
            Some(9876)
        );
        assert!(read_verified_record_anchored(&dir, &filename, &key_hex).is_err());
    }

    #[test]
    fn streamed_three_part_record_write_matches_encode_record_bytes() {
        let state = crate::evidence::tests::StateDirectory::new();
        let dir = state.path().join(PAGE_CACHE_DIR_NAME);
        ensure_private_dir(&dir).unwrap();
        let url = url::Url::parse("https://example.org/streamed").unwrap();
        let key_hex = PageCacheKey::build(&url, AcceptClass::Html).key_hex();
        let body = b"streamed body payload with unicode \xE2\x9C\x93";
        let body_sha256 = sha256_hex(body);
        let header_ref = PageCacheRecordHeaderRef {
            verified_public_egress: true,
            markdown_discovery_checked: false,
            redirect_urls: &[],
            had_redirects: false,
            schema_version: RECORD_SCHEMA_VERSION,
            revision: 4321,
            key_hex: &key_hex,
            request_url: url.as_str(),
            final_url: url.as_str(),
            extract_base_url: None,
            mirror_metadata: None,
            navigational_links: None,
            status_code: 200,
            content_type: Some("text/html"),
            strategy: "http1",
            etag: Some("\"v1\""),
            last_modified: None,
            cache_control: &[],
            vary: &[],
            expires: None,
            date: None,
            age_secs: None,
            stored_at_unix: 1000,
            expires_at_unix: 1300,
            body_len: body.len(),
            body_sha256: &body_sha256,
        };
        let expected = encode_record(&header_ref, body).unwrap();
        let prefix = encode_header_prefix(&header_ref).unwrap();
        let trailer = compute_record_trailer(&prefix, body);
        let filename = PageCache::entry_filename(&key_hex);
        write_record_parts_atomic_anchored(&dir, &filename, &[&prefix, body, trailer.as_ref()])
            .unwrap();
        assert_eq!(std::fs::read(dir.join(&filename)).unwrap(), expected);
        assert_eq!(
            encoded_record_len(prefix.len(), body.len()),
            expected.len() as u64
        );
    }
}
