//! Core runtime configuration, client pools, and history recording handle (Layer 5).
//!
//! Separated from Layer-11 `crate::context` (status probes, state clearing, and stats
//! ledger helpers) so `fetch`, `crawl`, `evidence`, and `search` depend strictly downward
//! on `RuntimeContext`.

use anyhow::Result;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::auth::storage_state::PinnedCookieJar;
pub use crate::auth::AuthenticatedSession;
use crate::fs_private::ensure_private_dir;
use crate::policy::{robots::RobotsCache, SiteCache, SiteRules};
use crate::surface::CallerSurface;
use crate::transport::{
    cdp::CdpRenderer, cef::CefRenderer, web_bot_auth::WebBotAuthSigner, ProxyPolicy,
    TransportClient,
};

/// MCP tool catalog profile exposed by `pleb mcp`.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum McpProfile {
    /// All seven tools with full schemas (under 12,288 B max-ID `tools/list`).
    #[default]
    Full,
    /// Compact 3-tool surface (`pleb_fetch` core args, `pleb_search`, `pleb_status`; under 4,096 B).
    Core,
}

#[derive(Clone)]
pub struct RuntimeConfig {
    pub state_dir: PathBuf,
    pub proxy: ProxyPolicy,
    pub timeout: Duration,
    pub max_response_bytes: Option<usize>,
    pub cef_timeout: Duration,
    pub daemon_idle_timeout: Duration,
    pub use_daemon: bool,
    pub verbose: bool,
    pub daemon_executable: Option<PathBuf>,
    pub pdf_worker_executable: Option<PathBuf>,
    pub cef_renderer_executable: Option<PathBuf>,
    pub no_web_bot_auth: bool,
    pub cdp_url: Option<String>,
    pub cdp_timeout: Duration,
    pub prefer_cdp: bool,
    pub mcp_public_only: bool,
    pub mcp_profile: McpProfile,
    pub caller_surface: CallerSurface,
    pub no_history: bool,
    /// Internal integration-test override; never enabled by CLI/MCP production code.
    #[doc(hidden)]
    pub allow_local_page_cache_for_tests: bool,
    /// Internal integration-test override; never enabled by CLI/MCP production code.
    #[doc(hidden)]
    pub allow_local_mcp_batch_for_tests: bool,
}

/// Redact credentials, query parameters, and fragments from a proxy URL for logs/Debug.
pub fn sanitize_proxy_url_for_display(raw: &str) -> String {
    crate::transport::proxy::ParsedProxyUrl::sanitize_for_display(raw)
}

impl std::fmt::Debug for RuntimeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted_cdp = self
            .cdp_url
            .as_deref()
            .map(crate::transport::cdp::sanitize_cdp_url_for_display);
        f.debug_struct("RuntimeConfig")
            .field("state_dir", &self.state_dir)
            .field("proxy", &self.proxy)
            .field("timeout", &self.timeout)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("cef_timeout", &self.cef_timeout)
            .field("daemon_idle_timeout", &self.daemon_idle_timeout)
            .field("use_daemon", &self.use_daemon)
            .field("verbose", &self.verbose)
            .field("daemon_executable", &self.daemon_executable)
            .field("pdf_worker_executable", &self.pdf_worker_executable)
            .field("cef_renderer_executable", &self.cef_renderer_executable)
            .field("no_web_bot_auth", &self.no_web_bot_auth)
            .field("cdp_url", &redacted_cdp)
            .field("cdp_timeout", &self.cdp_timeout)
            .field("prefer_cdp", &self.prefer_cdp)
            .field("mcp_public_only", &self.mcp_public_only)
            .field("mcp_profile", &self.mcp_profile)
            .field("caller_surface", &self.caller_surface)
            .field("no_history", &self.no_history)
            .field(
                "allow_local_page_cache_for_tests",
                &self.allow_local_page_cache_for_tests,
            )
            .field(
                "allow_local_mcp_batch_for_tests",
                &self.allow_local_mcp_batch_for_tests,
            )
            .finish()
    }
}

impl RuntimeConfig {
    /// Side-effect-free CEF renderer capability probe shared by CLI `status`, `setup`, and MCP `pleb_status`.
    pub fn probe_cef_renderer(&self) -> crate::transport::cef::RendererProbe {
        crate::transport::cef::probe_renderer_with_override(
            &self.state_dir,
            self.cef_renderer_executable.as_deref(),
        )
    }

    /// Resolve the configured CDP endpoint, falling back to PLEB_CDP_URL.
    pub fn resolve_cdp_url(&self) -> Option<String> {
        self.cdp_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                std::env::var("PLEB_CDP_URL")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
    }
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            state_dir: default_state_dir(),
            proxy: ProxyPolicy::Direct,
            timeout: Duration::from_secs(30),
            max_response_bytes: None,
            cef_timeout: Duration::from_secs(60),
            daemon_idle_timeout: Duration::from_secs(300),
            use_daemon: false,
            verbose: false,
            daemon_executable: None,
            pdf_worker_executable: None,
            cef_renderer_executable: None,
            no_web_bot_auth: false,
            cdp_url: None,
            cdp_timeout: Duration::from_secs(60),
            prefer_cdp: false,
            mcp_public_only: false,
            mcp_profile: McpProfile::Full,
            caller_surface: CallerSurface::Cli,
            no_history: false,
            allow_local_page_cache_for_tests: false,
            allow_local_mcp_batch_for_tests: false,
        }
    }
}

pub fn default_state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("PLEB_HOME") {
        let path = PathBuf::from(dir);
        if !path.as_os_str().is_empty() {
            return path;
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let path = PathBuf::from(home);
        if !path.as_os_str().is_empty() {
            return path.join(".pleb");
        }
    }
    let user = std::env::var("USER")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| std::process::id().to_string());
    std::env::temp_dir().join(format!("pleb-{user}"))
}

/// Tracks in-flight detached `spawn_blocking` background commits so MCP
/// in-place `execve` upgrades wait for stats/search/evidence writes to finish.
#[derive(Clone, Default)]
pub(crate) struct BackgroundWork {
    state: Arc<(Mutex<usize>, std::sync::Condvar)>,
}

pub(crate) struct BackgroundWorkGuard(Arc<(Mutex<usize>, std::sync::Condvar)>);

impl Drop for BackgroundWorkGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            cvar.notify_all();
        }
    }
}

impl BackgroundWork {
    pub(crate) fn track(&self) -> BackgroundWorkGuard {
        let (lock, _) = &*self.state;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_add(1);
        BackgroundWorkGuard(Arc::clone(&self.state))
    }

    #[allow(dead_code)]
    pub(crate) fn in_flight(&self) -> usize {
        let (lock, _) = &*self.state;
        *lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn wait_idle(&self, deadline: std::time::Instant) -> bool {
        let (lock, cvar) = &*self.state;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *count > 0 {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (next, _) = cvar
                .wait_timeout(count, remaining)
                .unwrap_or_else(|e| e.into_inner());
            count = next;
        }
        true
    }
}

type Signer = Option<Arc<WebBotAuthSigner>>;
type LookupOutcome = Option<Result<Signer, String>>;

/// One in-flight lookup per runtime. Keep its receiver alive when all current
/// waiters cancel. A successful absence is cacheable, a failure is retryable.
#[derive(Default)]
struct SignerLookup(Mutex<Option<tokio::sync::watch::Receiver<LookupOutcome>>>);

impl SignerLookup {
    async fn resolve(
        &self,
        background: &BackgroundWork,
        lookup: impl FnOnce() -> Result<Signer> + Send + 'static,
    ) -> Result<Signer> {
        let mut receiver = {
            let mut current = self
                .0
                .lock()
                .map_err(|_| anyhow::anyhow!("Web Bot Auth lookup lock poisoned"))?;
            let retry = current.as_ref().is_none_or(|rx| match &*rx.borrow() {
                Some(result) => result.is_err(),
                None => rx.has_changed().is_err(),
            });
            if retry {
                let (sender, receiver) = tokio::sync::watch::channel(None);
                let guard = background.track();
                crate::work::spawn_blocking(move || {
                    let _guard = guard;
                    sender.send_replace(Some(lookup().map_err(|err| err.to_string())));
                });
                *current = Some(receiver);
            }
            current.as_ref().expect("lookup installed").clone()
        };
        let result = receiver
            .wait_for(Option::is_some)
            .await
            .map_err(|_| anyhow::anyhow!("Web Bot Auth lookup stopped unexpectedly"))?;
        result
            .as_ref()
            .expect("completed lookup")
            .clone()
            .map_err(anyhow::Error::msg)
    }
}

mod acquisition;
pub use acquisition::{Acquisition, AuthenticatedContext};

pub(crate) const MAX_SESSION_DIGEST_ENTRIES: usize = 8;
pub(crate) const MAX_SESSION_DIGEST_ENTRY_BYTES: usize =
    crate::transport::DEFAULT_PDF_MAX_RESPONSE_BYTES;
pub(crate) const MAX_SESSION_DIGEST_TOTAL_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const SESSION_DIGEST_TTL: Duration = Duration::from_secs(300);

struct SessionDigestEntry {
    proxy_key: String,
    request_url: String,
    class_key: String,
    sha256: String,
    body: Vec<u8>,
    meta: crate::daemon::protocol::DigestBufferMetadata,
    stored_at: Instant,
    cache_generation: u64,
    seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct InFlightAcquisitionKey {
    pub(crate) proxy_key: String,
    pub(crate) request_url: String,
    pub(crate) render_mode: u8,
    pub(crate) source_mode: u8,
    pub(crate) accept_class: u8,
    pub(crate) public_only: bool,
    pub(crate) respect_robots: bool,
    pub(crate) reveal: u8,
    pub(crate) scroll_steps: usize,
    pub(crate) wait_for_selector: Option<String>,
    pub(crate) collect_links: bool,
    pub(crate) max_bytes: usize,
    pub(crate) pdf_max_body_bytes: Option<usize>,
    pub(crate) scoped_site: Vec<String>,
}

pub(crate) struct SharedInFlightPage {
    pub(crate) body: Vec<u8>,
    pub(crate) body_is_utf8: bool,
    pub(crate) acquired_sha256: Option<String>,
    pub(crate) request_url: String,
    pub(crate) final_url: String,
    pub(crate) extract_base_url: Option<String>,
    pub(crate) status_code: u16,
    pub(crate) content_type: Option<String>,
    pub(crate) strategy: String,
    pub(crate) content_outcome: crate::policy::ContentOutcome,
    pub(crate) escalated: bool,
    pub(crate) warning: Option<String>,
    pub(crate) capture_meta: crate::transport::BrowserCaptureMetadata,
    pub(crate) mirror_metadata: Option<crate::policy::page_cache::MirrorMetadata>,
    pub(crate) navigational_links: Option<crate::policy::page_cache::CachedNavigationLinks>,
    pub(crate) navigation_clipped: bool,
    pub(crate) verified_public_egress: bool,
    pub(crate) redirect_urls: Vec<String>,
    pub(crate) is_cef: bool,
}

#[derive(Clone)]
pub(crate) enum InFlightOutcome {
    Shared(Arc<SharedInFlightPage>),
    NotShareable,
}

#[derive(Default)]
struct InFlightAcquisitions {
    next_id: u64,
    active: std::collections::HashMap<
        InFlightAcquisitionKey,
        (u64, tokio::sync::watch::Receiver<Option<InFlightOutcome>>),
    >,
}

pub(crate) struct InFlightLeaderGuard {
    table: Arc<Mutex<InFlightAcquisitions>>,
    key: InFlightAcquisitionKey,
    id: u64,
    sender: Option<tokio::sync::watch::Sender<Option<InFlightOutcome>>>,
}

impl InFlightLeaderGuard {
    fn remove_active(&self) {
        if let Ok(mut guard) = self.table.lock() {
            if guard
                .active
                .get(&self.key)
                .is_some_and(|(cur, _)| *cur == self.id)
            {
                guard.active.remove(&self.key);
            }
        }
    }

    pub(crate) fn publish(mut self, outcome: InFlightOutcome) {
        self.remove_active();
        if let Some(sender) = self.sender.take() {
            sender.send_replace(Some(outcome));
        }
    }
}

impl Drop for InFlightLeaderGuard {
    fn drop(&mut self) {
        if self.sender.is_some() {
            self.remove_active();
        }
    }
}

pub(crate) enum InFlightRole {
    Leader(InFlightLeaderGuard),
    Follower(tokio::sync::watch::Receiver<Option<InFlightOutcome>>),
}

#[derive(Default)]
struct SessionDigestBuffer {
    entries: Vec<SessionDigestEntry>,
    total_bytes: usize,
    next_seq: u64,
}

impl SessionDigestBuffer {
    fn prune_expired_and_stale(&mut self, now: Instant, current_generation: u64) {
        let mut reclaimed = 0usize;
        self.entries.retain(|e| {
            let keep = e.cache_generation == current_generation
                && now.saturating_duration_since(e.stored_at) < SESSION_DIGEST_TTL;
            if !keep {
                reclaimed = reclaimed.saturating_add(e.body.len());
            }
            keep
        });
        self.total_bytes = self.total_bytes.saturating_sub(reclaimed);
    }

    #[allow(clippy::too_many_arguments)]
    fn store(
        &mut self,
        proxy_key: String,
        request_url: String,
        class_key: String,
        sha256: &str,
        body: &[u8],
        meta: crate::daemon::protocol::DigestBufferMetadata,
        now: Instant,
        cache_generation: u64,
    ) {
        self.prune_expired_and_stale(now, cache_generation);
        if body.len() > MAX_SESSION_DIGEST_ENTRY_BYTES
            || body.len() > MAX_SESSION_DIGEST_TOTAL_BYTES
        {
            return;
        }
        let sha_lower = sha256.to_ascii_lowercase();
        if let Some(pos) = self.entries.iter().position(|e| {
            e.proxy_key == proxy_key
                && e.request_url == request_url
                && e.class_key == class_key
                && e.sha256 == sha_lower
        }) {
            let removed = self.entries.remove(pos);
            self.total_bytes = self.total_bytes.saturating_sub(removed.body.len());
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= MAX_SESSION_DIGEST_ENTRIES
                || self.total_bytes + body.len() > MAX_SESSION_DIGEST_TOTAL_BYTES)
        {
            if let Some((oldest_idx, _)) =
                self.entries.iter().enumerate().min_by_key(|(_, e)| e.seq)
            {
                let evicted = self.entries.remove(oldest_idx);
                self.total_bytes = self.total_bytes.saturating_sub(evicted.body.len());
            } else {
                break;
            }
        }
        self.next_seq = self.next_seq.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(body.len());
        self.entries.push(SessionDigestEntry {
            proxy_key,
            request_url,
            class_key,
            sha256: sha_lower,
            body: body.to_vec(),
            meta,
            stored_at: now,
            cache_generation,
            seq: self.next_seq,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn lookup(
        &mut self,
        proxy_key: &str,
        request_url: &str,
        class_key: &str,
        sha256: &str,
        allow_relaxed_class_key: bool,
        now: Instant,
        current_generation: u64,
        mut is_compatible: impl FnMut(&crate::daemon::protocol::DigestBufferMetadata) -> bool,
    ) -> Option<(Vec<u8>, crate::daemon::protocol::DigestBufferMetadata)> {
        self.prune_expired_and_stale(now, current_generation);
        let mut find_match = |match_final: bool, relax_class: bool| {
            self.entries
                .iter()
                .enumerate()
                .filter(|(_, e)| {
                    let url_matches = if match_final {
                        strip_url_fragment(&e.meta.final_url) == request_url
                    } else {
                        e.request_url == request_url
                    };
                    e.proxy_key == proxy_key
                        && url_matches
                        && (relax_class || e.class_key == class_key)
                        && e.sha256.eq_ignore_ascii_case(sha256)
                        && is_compatible(&e.meta)
                })
                .max_by_key(|(_, e)| e.seq)
                .map(|(i, _)| i)
        };
        let idx = find_match(false, false)
            .or_else(|| {
                allow_relaxed_class_key
                    .then(|| find_match(false, true))
                    .flatten()
            })
            .or_else(|| find_match(true, false))
            .or_else(|| {
                allow_relaxed_class_key
                    .then(|| find_match(true, true))
                    .flatten()
            })?;
        self.next_seq = self.next_seq.wrapping_add(1);
        let entry = &mut self.entries[idx];
        entry.seq = self.next_seq;
        Some((entry.body.clone(), entry.meta.clone()))
    }
}

fn strip_url_fragment(url: &str) -> &str {
    url.split_once('#').map_or(url, |(base, _)| base)
}

type ParsedDocsIndexLruEntry = ((String, String), Arc<dyn std::any::Any + Send + Sync>);

/// Persistent anonymous runtime. Only this context can construct public
/// requests, accept provider credentials, or write anonymous stores.
pub struct RuntimeContext {
    pub config: RuntimeConfig,
    daemon: Option<Arc<crate::daemon::DaemonClient>>,
    client: Mutex<Option<Arc<TransportClient>>>,
    pub cef: CefRenderer,
    pub rules: SiteRules,
    pub site_cache: SiteCache,
    pub page_cache: crate::policy::PageCache,
    pub docs_index_cache: crate::policy::PageCache,
    pub robots: RobotsCache,
    pub(crate) politeness: crate::politeness::OriginPoliteness,
    pub(crate) background_work: BackgroundWork,
    http_client: Mutex<Option<crate::transport::http1::Http1Client>>,
    http1_client: Mutex<Option<Arc<TransportClient>>>,
    web_bot_auth_signer: SignerLookup,
    cdp_renderer: Mutex<Option<Option<Arc<CdpRenderer>>>>,
    mcp_client_name: Mutex<Option<String>>,
    session_digest_buffer: Mutex<SessionDigestBuffer>,
    in_flight_acquisitions: Arc<Mutex<InFlightAcquisitions>>,
    parsed_docs_index_lru: Mutex<std::collections::VecDeque<ParsedDocsIndexLruEntry>>,
}

impl RuntimeContext {
    /// Stores the MCP `clientInfo.name` validated during `initialize`.
    pub fn set_mcp_client_name(&self, name: String) {
        if let Ok(mut guard) = self.mcp_client_name.lock() {
            let trimmed = name.trim();
            *guard = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
    }

    /// Returns the MCP `clientInfo.name`, when initialized over MCP.
    pub fn mcp_client_name(&self) -> Option<String> {
        self.mcp_client_name.lock().ok().and_then(|g| g.clone())
    }

    /// Stores a custody-eligible acquisition in this session's bounded in-memory digest buffer.
    /// Zero disk persistence; drops when this `RuntimeContext` ends, after `SESSION_DIGEST_TTL`,
    /// or when `pleb session clear` bumps the page-cache generation.
    pub(crate) fn store_session_digest(
        &self,
        proxy_key: String,
        request_url: String,
        class_key: String,
        sha256: &str,
        body: &[u8],
        meta: crate::daemon::protocol::DigestBufferMetadata,
    ) {
        let Ok(cache_generation) = self.page_cache.current_generation() else {
            return;
        };
        if let Ok(mut guard) = self.session_digest_buffer.lock() {
            guard.store(
                proxy_key,
                request_url,
                class_key,
                sha256,
                body,
                meta,
                Instant::now(),
                cache_generation,
            );
        }
    }

    /// Looks up a pinned `(proxy_key, request_url, sha256)` entry in this session's in-memory buffer.
    pub(crate) fn lookup_session_digest(
        &self,
        proxy_key: &str,
        request_url: &str,
        class_key: &str,
        sha256: &str,
        allow_relaxed_class_key: bool,
        is_compatible: impl FnMut(&crate::daemon::protocol::DigestBufferMetadata) -> bool,
    ) -> Option<(Vec<u8>, crate::daemon::protocol::DigestBufferMetadata)> {
        let Ok(current_generation) = self.page_cache.current_generation() else {
            return None;
        };
        self.session_digest_buffer
            .lock()
            .ok()
            .and_then(|mut guard| {
                guard.lookup(
                    proxy_key,
                    request_url,
                    class_key,
                    sha256,
                    allow_relaxed_class_key,
                    Instant::now(),
                    current_generation,
                    is_compatible,
                )
            })
    }

    /// Joins or leads an in-process singleflight acquisition for concurrent identical reads.
    pub(crate) fn enter_in_flight(&self, key: InFlightAcquisitionKey) -> InFlightRole {
        let mut guard = self
            .in_flight_acquisitions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((_, rx)) = guard.active.get(&key) {
            if rx.has_changed().is_ok() {
                return InFlightRole::Follower(rx.clone());
            }
        }
        let id = guard.next_id;
        guard.next_id = guard.next_id.wrapping_add(1);
        let (tx, rx) = tokio::sync::watch::channel(None);
        guard.active.insert(key.clone(), (id, rx));
        InFlightRole::Leader(InFlightLeaderGuard {
            table: Arc::clone(&self.in_flight_acquisitions),
            key,
            id,
            sender: Some(tx),
        })
    }

    /// Records a unit of detached background work awaited before MCP `execve` upgrades.
    pub(crate) fn track_background_work(&self) -> BackgroundWorkGuard {
        self.background_work.track()
    }

    /// Spawns a blocking closure tracked by [`Self::background_work`].
    /// Even if the caller cancels/drops the returned `JoinHandle`, the guard stays
    /// held until the blocking thread finishes.
    pub(crate) fn spawn_blocking_tracked<F, R>(&self, f: F) -> tokio::task::JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let guard = self.track_background_work();
        crate::work::spawn_blocking(move || {
            let _guard = guard;
            f()
        })
    }

    /// Waits until all tracked background blocking tasks complete, or `deadline` expires.
    pub(crate) fn wait_background_idle(&self, deadline: std::time::Instant) -> bool {
        self.background_work.wait_idle(deadline)
    }

    /// Cheap in-memory check before inspecting history config on disk.
    pub fn history_recording_allowed(&self) -> bool {
        !self.config.no_history
    }

    /// Read-only off-thread probe capturing history authorization, mode, active tag, and
    /// generation counter once before acquisition so a concurrent `history clear` rejects
    /// stale receipts and async workers never block on `config.json` / `meta.json`.
    pub async fn capture_history_ticket_async(&self) -> crate::history::HistoryTicket {
        if !self.history_recording_allowed() {
            return crate::history::HistoryTicket::DISABLED;
        }
        let state_dir = self.config.state_dir.clone();
        self.spawn_blocking_tracked(move || crate::history::capture_history_ticket(&state_dir))
            .await
            .unwrap_or(crate::history::HistoryTicket::DISABLED)
    }

    /// Executes a history recording closure off the async worker / MCP cooperative dispatcher
    /// using a pre-acquisition [`crate::history::HistoryTicket`].
    ///
    /// Performs zero I/O when history is disabled, authenticated, or `--no-history` is set,
    /// and rejects the append if a concurrent `history clear` invalidated the ticket.
    pub async fn record_history_with_ticket_async<F, R>(
        &self,
        ticket: crate::history::HistoryTicket,
        f: F,
    ) -> Option<R>
    where
        F: FnOnce(crate::history::HistoryRecorder) -> Option<R> + Send + 'static,
        R: Send + 'static,
    {
        if !self.history_recording_allowed() || !ticket.is_enabled() {
            return None;
        }
        let state_dir = self.config.state_dir.clone();
        let surface = self.config.caller_surface;
        let client = self.mcp_client_name();
        self.spawn_blocking_tracked(move || {
            let recorder =
                crate::history::HistoryRecorder::from_ticket(&state_dir, surface, client, ticket);
            if !recorder.is_enabled() {
                return None;
            }
            f(recorder)
        })
        .await
        .ok()
        .flatten()
    }

    /// Lazily initialize the primary `TransportClient` on first network use so
    /// cached fetches, CDP renders, API searches, and validation errors never
    /// pay Cronet/TLS startup cost.
    pub fn client(&self) -> Result<Arc<TransportClient>> {
        let mut guard = self
            .client
            .lock()
            .map_err(|_| anyhow::anyhow!("transport client lock poisoned"))?;
        if let Some(ref client) = *guard {
            return Ok(Arc::clone(client));
        }
        let client = if self.config.proxy.is_active() {
            // Any active ProxyPolicy (Explicit or Env) executes in-process via HTTP/1.1
            // so Cronet never fails open and the daemon wire protocol needs zero churn.
            TransportClient::new_http1_with_policy(self.config.proxy.clone(), self.config.timeout)?
        } else {
            // Only the daemon owns a persistent Cronet cache. A standalone CLI
            // and an MCP server may overlap even when both use --no-daemon.
            let standalone = || {
                #[cfg(feature = "cronet")]
                return TransportClient::new_ephemeral_direct_with_policy(
                    ProxyPolicy::Direct,
                    self.config.timeout,
                );
                #[cfg(not(feature = "cronet"))]
                TransportClient::new_http1_with_policy(ProxyPolicy::Direct, self.config.timeout)
            };
            if let Some(ref daemon) = self.daemon {
                TransportClient::new_remote(
                    Arc::clone(daemon) as Arc<dyn crate::transport::RemoteHttpExecutor>,
                    self.config.timeout,
                    false,
                )
            } else {
                standalone()?
            }
        };
        let client = Arc::new(client.with_politeness(&self.politeness));
        *guard = Some(Arc::clone(&client));
        Ok(client)
    }

    pub fn robots_client(&self) -> Result<Arc<TransportClient>> {
        self.client()
    }

    pub fn new(mut config: RuntimeConfig) -> Result<Self> {
        ensure_private_dir(&config.state_dir)?;

        if config.use_daemon || config.daemon_executable.is_some() {
            crate::daemon::record_startup_executable_identity();
        }
        if let Some(exe) = config.daemon_executable.take() {
            config.daemon_executable = Some(crate::daemon::prepare_override_executable(exe));
        }
        if !config.use_daemon && crate::daemon::is_daemon_running(&config.state_dir) {
            anyhow::bail!(
                "a background pleb daemon owns {} (run `pleb daemon stop` or pass an isolated `--state-dir`)",
                config.state_dir.display()
            );
        }

        let daemon = config.use_daemon.then(|| {
            Arc::new(
                crate::daemon::DaemonClient::new(
                    config.state_dir.clone(),
                    None,
                    config.daemon_idle_timeout,
                    config.verbose,
                )
                .with_daemon_executable(config.daemon_executable.clone()),
            )
        });
        let politeness = crate::politeness::OriginPoliteness::new();
        let mut cef = CefRenderer::new_with_policy(
            config.state_dir.clone(),
            config.proxy.clone(),
            config.verbose,
        )
        .with_renderer_executable(config.cef_renderer_executable.clone())
        .with_politeness(&politeness);
        if let Some(ref daemon) = daemon {
            cef = cef.with_remote_executor(
                Arc::clone(daemon) as Arc<dyn crate::transport::cef::RemoteCefExecutor>
            );
        }
        let rules = SiteRules::load(&config.state_dir);
        let site_cache = SiteCache::load(config.state_dir.join("site-cache.json"));
        let page_cache = crate::policy::PageCache::new(config.state_dir.clone());
        let docs_index_cache = crate::policy::PageCache::for_docs_index(config.state_dir.clone());
        let robots = RobotsCache::with_politeness(&politeness);

        Ok(Self {
            config,
            daemon,
            client: Mutex::new(None),
            cef,
            rules,
            site_cache,
            page_cache,
            docs_index_cache,
            robots,
            politeness,
            background_work: BackgroundWork::default(),
            http_client: Mutex::new(None),
            http1_client: Mutex::new(None),
            web_bot_auth_signer: SignerLookup::default(),
            cdp_renderer: Mutex::new(None),
            mcp_client_name: Mutex::new(None),
            session_digest_buffer: Mutex::new(SessionDigestBuffer::default()),
            in_flight_acquisitions: Arc::new(Mutex::new(InFlightAcquisitions::default())),
            parsed_docs_index_lru: Mutex::new(std::collections::VecDeque::with_capacity(4)),
        })
    }

    /// Look up a parsed docs index from the bounded 4-entry in-process LRU keyed by
    /// `(root_url, acquired_sha256)`.
    pub(crate) fn get_parsed_docs_index<T: Send + Sync + 'static>(
        &self,
        root_url: &str,
        sha256: &str,
    ) -> Option<Arc<T>> {
        let mut lru = self.parsed_docs_index_lru.lock().ok()?;
        let pos = lru
            .iter()
            .position(|((r, s), _)| r == root_url && s == sha256)?;
        let entry = lru.remove(pos)?;
        let val = Arc::clone(&entry.1);
        lru.push_back(entry);
        val.downcast::<T>().ok()
    }

    /// Insert a parsed docs index into the bounded 4-entry in-process LRU.
    pub(crate) fn put_parsed_docs_index<T: Send + Sync + 'static>(
        &self,
        root_url: String,
        sha256: String,
        value: Arc<T>,
    ) {
        const MAX_PARSED_DOCS_INDEX_LRU: usize = 4;
        if let Ok(mut lru) = self.parsed_docs_index_lru.lock() {
            if let Some(pos) = lru
                .iter()
                .position(|((r, s), _)| r == &root_url && s == &sha256)
            {
                lru.remove(pos);
            }
            while lru.len() >= MAX_PARSED_DOCS_INDEX_LRU {
                lru.pop_front();
            }
            lru.push_back(((root_url, sha256), value));
        }
    }

    pub async fn resolve_web_bot_auth_signer_for_url(
        &self,
        url: &url::Url,
    ) -> Result<Option<Arc<WebBotAuthSigner>>> {
        if self.config.no_web_bot_auth || url.scheme() != "https" {
            return Ok(None);
        }
        let Some(host) = url.host_str() else {
            return Ok(None);
        };
        if crate::policy::is_local_or_private_host(host) {
            return Ok(None);
        }
        let state_dir = self.config.state_dir.clone();
        self.web_bot_auth_signer
            .resolve(&self.background_work, move || {
                Ok(WebBotAuthSigner::from_state_dir(&state_dir)?.map(Arc::new))
            })
            .await
    }

    pub fn configured_cdp_url(&self) -> Option<String> {
        self.config.resolve_cdp_url()
    }

    /// Returns true when CEF is installed/ready and the configured proxy policy
    /// is accepted by CEF's single `--proxy-server` argv validation.
    pub fn cef_usable(&self) -> bool {
        self.cef.is_available() && self.config.proxy.cef_proxy_arg().is_ok()
    }

    pub fn cdp_renderer(&self) -> Option<Arc<CdpRenderer>> {
        if self.config.proxy.is_active() {
            return None;
        }
        let mut guard = self.cdp_renderer.lock().ok()?;
        if let Some(ref cached) = *guard {
            return cached.clone();
        }
        let renderer = self.configured_cdp_url().map(|cdp_url| {
            Arc::new(
                CdpRenderer::new(cdp_url, self.config.state_dir.clone(), None)
                    .with_politeness(&self.politeness),
            )
        });
        *guard = Some(renderer.clone());
        renderer
    }

    /// Lazily build the shared search-provider client with origin-bound redirects.
    pub(crate) fn http_client(&self) -> Result<crate::transport::http1::Http1Client> {
        let mut guard = self
            .http_client
            .lock()
            .map_err(|_| anyhow::anyhow!("HTTP client lock poisoned"))?;
        if let Some(ref client) = *guard {
            return Ok(client.clone());
        }
        let client = crate::transport::http1::build_search_http_client(
            self.config.timeout,
            self.config.proxy.clone(),
        )?;
        *guard = Some(client.clone());
        Ok(client)
    }

    /// Lazily build a shared HTTP/1.1-only fallback `TransportClient` respecting
    /// the configured proxy and timeout.
    pub fn http1_fallback_client(&self) -> Result<Arc<TransportClient>> {
        let mut guard = self
            .http1_client
            .lock()
            .map_err(|_| anyhow::anyhow!("HTTP/1.1 fallback client lock poisoned"))?;
        if let Some(ref client) = *guard {
            return Ok(Arc::clone(client));
        }
        let client = Arc::new(
            TransportClient::new_http1_with_policy(self.config.proxy.clone(), self.config.timeout)?
                .with_politeness(&self.politeness),
        );
        *guard = Some(Arc::clone(&client));
        Ok(client)
    }
}

pub(crate) use crate::transport::http1::{SearchDispatchError, SearchRequest};
use crate::transport::http1::{SearchExchangeError, SearchExchangeResponse};

/// Provider transport owns the replay policy on both sides of daemon IPC.
#[derive(Clone)]
pub(crate) enum SearchHttpTransport {
    Local(crate::transport::http1::Http1Client),
    Daemon {
        state_dir: PathBuf,
        idle_timeout: Duration,
        verbose: bool,
        daemon_executable: Option<PathBuf>,
    },
}

impl SearchHttpTransport {
    pub(crate) fn from_context(ctx: &RuntimeContext) -> Result<Self> {
        if ctx.config.use_daemon && !ctx.config.proxy.is_active() {
            return Ok(Self::Daemon {
                state_dir: ctx.config.state_dir.clone(),
                idle_timeout: ctx.config.daemon_idle_timeout,
                verbose: ctx.config.verbose,
                daemon_executable: ctx.config.daemon_executable.clone(),
            });
        }
        Ok(Self::Local(ctx.http_client()?))
    }

    pub(crate) async fn exchange(
        &self,
        request: SearchRequest<'_>,
    ) -> std::result::Result<SearchExchangeResponse, SearchDispatchError> {
        use crate::transport::TransportErrorKind;
        let max_body_bytes = request.max_body_bytes;
        match self {
            Self::Local(client) => crate::transport::http1::search_dispatch(client, request).await,
            Self::Daemon {
                state_dir,
                idle_timeout,
                verbose,
                daemon_executable,
            } => {
                let response = crate::daemon::daemon_search_http(
                    crate::daemon::DaemonTarget {
                        state_dir,
                        idle_timeout: *idle_timeout,
                        verbose: *verbose,
                        daemon_executable: daemon_executable.as_deref(),
                    },
                    request,
                )
                .await
                .map_err(|err| {
                    if err.unsent {
                        return SearchDispatchError::Unsent(err.error.to_string());
                    }
                    SearchDispatchError::Exchange(
                        match (
                            crate::transport::transport_error_kind(&err.error),
                            err.status_code,
                        ) {
                            (Some(TransportErrorKind::ResponseTooLarge), Some(status_code)) => {
                                SearchExchangeError::TooLarge {
                                    status_code,
                                    limit_bytes: max_body_bytes,
                                }
                            }
                            (Some(TransportErrorKind::Timeout), _) => {
                                SearchExchangeError::Timeout(err.error.to_string())
                            }
                            _ => SearchExchangeError::Transport(err.error.to_string()),
                        },
                    )
                })?;
                Ok(SearchExchangeResponse {
                    status_code: response.status_code,
                    content_type: response.content_type,
                    response_headers: response.headers,
                    body: response.body,
                })
            }
        }
    }
}

#[cfg(test)]
mod provider_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test(flavor = "current_thread")]
    async fn cold_signer_lookup_survives_cancel_shares_failure_and_retries() {
        let background = BackgroundWork::default();
        let signer = Arc::new(SignerLookup::default());
        let (started, ready) = tokio::sync::oneshot::channel();
        let (finish, wait) = std::sync::mpsc::channel();
        let first = {
            let signer = signer.clone();
            let background = background.clone();
            tokio::spawn(async move {
                signer
                    .resolve(&background, move || {
                        started.send(()).unwrap();
                        wait.recv_timeout(Duration::from_secs(2)).unwrap();
                        anyhow::bail!("helper timed out")
                    })
                    .await
            })
        };
        ready.await.unwrap();
        first.abort();
        let _ = first.await;
        assert_eq!(background.in_flight(), 1);
        let retry = signer.resolve(&background, || panic!("duplicate lookup"));
        tokio::pin!(retry);
        // This timer advances on the only runtime thread, while the tracked
        // blocking task still owns and drains the cancelled caller's work.
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut retry)
            .await
            .is_err());
        finish.send(()).unwrap();
        assert_eq!(retry.await.err().unwrap().to_string(), "helper timed out");
        assert!(signer
            .resolve(&background, || Ok(None))
            .await
            .unwrap()
            .is_none());
        assert!(signer
            .resolve(&background, || panic!("cache miss"))
            .await
            .unwrap()
            .is_none());
        assert!(background.wait_idle(std::time::Instant::now() + Duration::from_secs(2)));
    }

    #[tokio::test]
    async fn credit_bearing_get_does_not_replay_on_pooled_eof() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/search", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            for n in 0..2 {
                loop {
                    let mut line = String::new();
                    assert!(stream.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                if n == 0 {
                    stream
                        .get_mut()
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                        .await
                        .unwrap();
                }
            }
            // Reply lost after the second request arrived on the pooled connection.
            drop(stream);
            tokio::time::timeout(Duration::from_millis(150), listener.accept())
                .await
                .is_err()
        });

        let timeout = Duration::from_secs(2);
        let transport = SearchHttpTransport::Local(
            crate::transport::http1::build_search_http_client(timeout, ProxyPolicy::Direct)
                .unwrap(),
        );
        let send = async |url: &str| {
            transport
                .exchange(SearchRequest {
                    method: "GET",
                    url,
                    headers: vec![],
                    body: vec![],
                    timeout,
                    max_body_bytes: 64,
                    transmitted: &std::sync::atomic::AtomicBool::new(false),
                })
                .await
        };
        assert_eq!(send(&url).await.unwrap().body, b"ok");
        assert!(matches!(
            send(&url).await,
            Err(SearchDispatchError::Exchange(
                SearchExchangeError::Transport(_)
            ))
        ));
        assert!(
            server.await.unwrap(),
            "unexpected fresh dial after possible transmission"
        );
        for url in ["malformed URL", "ftp://invalid.example/"] {
            assert!(matches!(
                send(url).await,
                Err(SearchDispatchError::Unsent(_))
            ));
        }
    }

    #[test]
    fn session_digest_buffer_expires_after_ttl_and_invalidates_on_generation_bump() {
        let mut buf = SessionDigestBuffer::default();
        let meta = crate::daemon::protocol::DigestBufferMetadata {
            request_url: "https://example.org/doc".into(),
            final_url: "https://example.org/doc".into(),
            extract_base_url: None,
            status_code: 200,
            content_type: Some("text/html".into()),
            strategy: "cronet".into(),
            verified_public_egress: true,
            transport_used_cookies: false,
            markdown_discovery_checked: true,
            redirect_urls: Vec::new(),
            had_redirects: false,
            mirror_metadata: None,
            navigational_links: None,
            capture_meta: Default::default(),
        };
        let t0 = Instant::now();
        let body = b"hello world";
        buf.store(
            "direct".into(),
            "https://example.org/doc".into(),
            "html".into(),
            "abc",
            body,
            meta.clone(),
            t0,
            3,
        );
        assert_eq!(buf.total_bytes, body.len());

        // Just before TTL at matching generation hits.
        assert!(buf
            .lookup(
                "direct",
                "https://example.org/doc",
                "html",
                "abc",
                false,
                t0 + SESSION_DIGEST_TTL - Duration::from_secs(1),
                3,
                |_| true,
            )
            .is_some());

        // At TTL boundary entry is pruned and bytes reclaimed.
        assert!(buf
            .lookup(
                "direct",
                "https://example.org/doc",
                "html",
                "abc",
                false,
                t0 + SESSION_DIGEST_TTL,
                3,
                |_| true,
            )
            .is_none());
        assert_eq!(buf.total_bytes, 0);
        assert!(buf.entries.is_empty());

        // Generation bump (as performed by `pleb session clear`) prunes immediately.
        buf.store(
            "direct".into(),
            "https://example.org/doc".into(),
            "html".into(),
            "def",
            body,
            meta,
            t0,
            3,
        );
        assert_eq!(buf.total_bytes, body.len());
        assert!(buf
            .lookup(
                "direct",
                "https://example.org/doc",
                "html",
                "def",
                false,
                t0 + Duration::from_secs(1),
                4,
                |_| true,
            )
            .is_none());
        assert_eq!(buf.total_bytes, 0);
        assert!(buf.entries.is_empty());
    }
}
