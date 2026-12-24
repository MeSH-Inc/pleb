use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::auth::storage_state::PinnedCookieJar;
pub use crate::auth::AuthenticatedSession;
use crate::policy::{robots::RobotsCache, SiteCache, SiteRules};
use crate::transport::{
    cdp::CdpRenderer, cef::CefRenderer, web_bot_auth::WebBotAuthSigner, ProxyPolicy,
    TransportClient,
};

pub use crate::fs_private::{
    acquire_private_lock, ensure_private_dir, write_private_file_atomic,
    write_private_file_atomic_advisory,
};
pub(crate) use crate::fs_private::{
    cleanup_abandoned_atomic_temps, ensure_cache_dir_tag, remove_private_state_entry,
};

/// Surface from which a pleb operation was invoked (re-exported from Layer-0 `surface`).
pub use crate::surface::{env_flag_enabled, parse_flag_value, CallerSurface};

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

pub struct RuntimeContext {
    pub config: RuntimeConfig,
    client: Mutex<Option<Arc<TransportClient>>>,
    pub cef: CefRenderer,
    pub rules: SiteRules,
    pub site_cache: SiteCache,
    pub page_cache: crate::policy::PageCache,
    pub robots: RobotsCache,
    pub(crate) politeness: crate::politeness::OriginPoliteness,
    robots_client: Mutex<Option<Arc<TransportClient>>>,
    auth_session: Option<Arc<AuthenticatedSession>>,
    http_client: Mutex<Option<crate::transport::http1::Http1Client>>,
    http1_client: Mutex<Option<Arc<TransportClient>>>,
    web_bot_auth_signer: Mutex<Option<Option<Arc<WebBotAuthSigner>>>>,
    cdp_renderer: Mutex<Option<Option<Arc<CdpRenderer>>>>,
    mcp_client_name: Mutex<Option<String>>,
}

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

impl RuntimeContext {
    /// Constructs an isolated `AuthenticatedRuntime` BEFORE normal context
    /// setup: never creates or reads `state_dir`, never checks or talks to
    /// `daemon.sock`, never reads/locks/writes `site-cache.json`, never loads
    /// Web Bot Auth credentials, never initializes CEF, and uses fresh
    /// cookieless single-hop HTTP clients plus a separate anonymous `robots.txt`
    /// client.
    pub fn new_authenticated(
        mut config: RuntimeConfig,
        jar: PinnedCookieJar,
        output_dir: Option<PathBuf>,
    ) -> Result<Self> {
        config.use_daemon = false;
        config.no_web_bot_auth = true;

        let page_cache = crate::policy::PageCache::new(config.state_dir.clone());
        Ok(Self {
            config,
            client: Mutex::new(None),
            cef: CefRenderer::disabled(),
            rules: SiteRules::empty(),
            site_cache: SiteCache::disabled(),
            page_cache,
            robots: RobotsCache::new(),
            politeness: crate::politeness::OriginPoliteness::new(),
            robots_client: Mutex::new(None),
            auth_session: Some(Arc::new(AuthenticatedSession::new(jar, output_dir))),
            http_client: Mutex::new(None),
            http1_client: Mutex::new(None),
            web_bot_auth_signer: Mutex::new(Some(None)),
            cdp_renderer: Mutex::new(None),
            mcp_client_name: Mutex::new(None),
        })
    }

    pub fn auth_session(&self) -> Option<&Arc<AuthenticatedSession>> {
        self.auth_session.as_ref()
    }

    pub fn is_authenticated(&self) -> bool {
        self.auth_session.is_some()
    }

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

    /// Cheap in-memory check before inspecting history config on disk.
    pub fn history_recording_allowed(&self) -> bool {
        !self.is_authenticated() && !self.config.no_history
    }

    /// Read-only check verifying history is effectively enabled (env override or
    /// persisted config, fail-closed on invalid config, without creating dirs)
    /// before constructing expensive search/crawl/map observations.
    pub fn history_recording_enabled(&self) -> bool {
        self.history_recording_allowed()
            && crate::history::resolve_history_config(&self.config.state_dir)
                .mode
                .is_enabled()
    }

    /// Cheap read-only probe capturing the current history generation before acquisition
    /// so a concurrent `history clear` during a slow render rejects the stale receipt.
    pub fn capture_history_generation(&self) -> Option<u64> {
        if !self.history_recording_allowed() {
            return None;
        }
        crate::history::capture_history_generation(&self.config.state_dir)
    }

    /// Executes a history recording closure off the async worker / MCP cooperative
    /// dispatcher so blocking filesystem locks can never stall concurrent requests.
    pub async fn record_history_async<F, R>(&self, f: F) -> Option<R>
    where
        F: FnOnce(crate::history::HistoryRecorder) -> Option<R> + Send + 'static,
        R: Send + 'static,
    {
        self.record_history_with_generation_async(None, f).await
    }

    /// Like `record_history_async`, but rejects the append if `expected_generation` was
    /// invalidated by a concurrent `history clear` while acquisition was in flight.
    pub async fn record_history_with_generation_async<F, R>(
        &self,
        expected_generation: Option<u64>,
        f: F,
    ) -> Option<R>
    where
        F: FnOnce(crate::history::HistoryRecorder) -> Option<R> + Send + 'static,
        R: Send + 'static,
    {
        if !self.history_recording_allowed() {
            return None;
        }
        let state_dir = self.config.state_dir.clone();
        let surface = self.config.caller_surface;
        let client = self.mcp_client_name();
        tokio::task::spawn_blocking(move || {
            let recorder = crate::history::HistoryRecorder::open_authorized_with_generation(
                &state_dir,
                false,
                false,
                surface,
                client,
                expected_generation,
            );
            if !recorder.is_enabled() {
                return None;
            }
            f(recorder)
        })
        .await
        .ok()
        .flatten()
    }

    /// Best-effort stats event append; strictly skipped for authenticated sessions.
    pub fn record_stats(&self, event: crate::stats::StatsEvent) {
        if self.is_authenticated() {
            return;
        }
        crate::stats::record_event(&self.config.state_dir, event);
    }

    /// Awaited off-thread stats event append preserving the caller-side timestamp.
    /// Strictly skipped for authenticated sessions.
    pub async fn record_stats_async(&self, event: crate::stats::StatsEvent) {
        if self.is_authenticated() {
            return;
        }
        let state_dir = self.config.state_dir.clone();
        let ts = crate::calendar::now_unix_secs();
        let _ = tokio::task::spawn_blocking(move || {
            crate::stats::record_event_at(&state_dir, event, ts);
        })
        .await;
    }

    /// Awaited off-thread redacted fetch failure log write preserving the caller-side timestamp.
    pub(crate) async fn record_fetch_failure_async(
        &self,
        err: &crate::fetch::FetchError,
        requested_url: Option<&str>,
        strategy: Option<&str>,
        escalated: bool,
        timing_ms: u64,
    ) {
        if self.is_authenticated() {
            return;
        }
        let pending = crate::stats::PendingFailure::from_fetch_error(
            self.config.caller_surface,
            err,
            requested_url,
            strategy,
            escalated,
            timing_ms,
        );
        let state_dir = self.config.state_dir.clone();
        let _ = tokio::task::spawn_blocking(move || pending.record(&state_dir)).await;
    }

    /// Awaited off-thread redacted search provider failure log write preserving timestamp.
    pub(crate) async fn record_search_failure_async(
        &self,
        provider: &str,
        status: Option<u16>,
        timing_ms: u64,
    ) {
        if self.is_authenticated() {
            return;
        }
        let pending = crate::stats::PendingFailure::from_search_failure(
            self.config.caller_surface,
            provider,
            status,
            timing_ms,
        );
        let state_dir = self.config.state_dir.clone();
        let _ = tokio::task::spawn_blocking(move || pending.record(&state_dir)).await;
    }

    /// Awaited off-thread redacted extract failure log write preserving timestamp.
    pub(crate) async fn record_extract_failure_async(
        &self,
        kind: &str,
        url: Option<&str>,
        detail: &str,
        timing_ms: u64,
    ) {
        if self.is_authenticated() {
            return;
        }
        let pending = crate::stats::PendingFailure::from_extract_failure(
            self.config.caller_surface,
            kind,
            url,
            detail,
            timing_ms,
        );
        let state_dir = self.config.state_dir.clone();
        let _ = tokio::task::spawn_blocking(move || pending.record(&state_dir)).await;
    }

    /// Awaited off-thread redacted crawl/map failure log write preserving timestamp.
    pub(crate) async fn record_traversal_failure_async(
        &self,
        op: crate::stats::FailureOp,
        start_url: &str,
        kind: &str,
        err: &anyhow::Error,
        timing_ms: u64,
    ) {
        if self.is_authenticated() {
            return;
        }
        let pending = crate::stats::PendingFailure::from_traversal_failure(
            self.config.caller_surface,
            op,
            start_url,
            kind,
            err,
            timing_ms,
        );
        let state_dir = self.config.state_dir.clone();
        let _ = tokio::task::spawn_blocking(move || pending.record(&state_dir)).await;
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
        let client = if self.is_authenticated() {
            TransportClient::new_ephemeral_direct_with_policy(
                self.config.proxy.clone(),
                self.config.timeout,
            )?
        } else if self.config.proxy.is_active() {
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
            if self.config.use_daemon {
                TransportClient::new_daemon(
                    self.config.state_dir.clone(),
                    None,
                    self.config.timeout,
                    self.config.daemon_idle_timeout,
                    self.config.verbose,
                )
                .with_daemon_executable(self.config.daemon_executable.clone())
            } else {
                standalone()?
            }
        };
        let client = Arc::new(client);
        *guard = Some(Arc::clone(&client));
        Ok(client)
    }

    /// Returns the transport client to use for `robots.txt` fetches (a separate
    /// anonymous cookieless client in authenticated mode).
    pub fn robots_client(&self) -> Result<Arc<TransportClient>> {
        if !self.is_authenticated() {
            return self.client();
        }
        let mut guard = self
            .robots_client
            .lock()
            .map_err(|_| anyhow::anyhow!("robots client lock poisoned"))?;
        if let Some(ref client) = *guard {
            return Ok(Arc::clone(client));
        }
        let client = Arc::new(TransportClient::new_ephemeral_http1_with_policy(
            self.config.proxy.clone(),
            self.config.timeout,
        )?);
        *guard = Some(Arc::clone(&client));
        Ok(client)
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

        let cef = CefRenderer::new_with_policy(
            config.state_dir.clone(),
            config.proxy.clone(),
            config.daemon_idle_timeout,
            config.use_daemon,
            config.verbose,
        )
        .with_daemon_executable(config.daemon_executable.clone())
        .with_renderer_executable(config.cef_renderer_executable.clone());
        let rules = SiteRules::load(&config.state_dir);
        let site_cache = SiteCache::load(config.state_dir.join("site-cache.json"));
        let page_cache = crate::policy::PageCache::new(config.state_dir.clone());
        let robots = RobotsCache::new();

        Ok(Self {
            config,
            client: Mutex::new(None),
            cef,
            rules,
            site_cache,
            page_cache,
            robots,
            politeness: crate::politeness::OriginPoliteness::new(),
            robots_client: Mutex::new(None),
            auth_session: None,
            http_client: Mutex::new(None),
            http1_client: Mutex::new(None),
            web_bot_auth_signer: Mutex::new(None),
            cdp_renderer: Mutex::new(None),
            mcp_client_name: Mutex::new(None),
        })
    }

    pub fn web_bot_auth_signer_for_url(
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
        let mut guard = self
            .web_bot_auth_signer
            .lock()
            .map_err(|_| anyhow::anyhow!("Web Bot Auth signer lock poisoned"))?;
        if let Some(ref cached) = *guard {
            return Ok(cached.clone());
        }
        let resolved = WebBotAuthSigner::from_state_dir(&self.config.state_dir)?.map(Arc::new);
        *guard = Some(resolved.clone());
        Ok(resolved)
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
        let is_authenticated = self.is_authenticated();
        let renderer = self.configured_cdp_url().map(|cdp_url| {
            Arc::new(
                CdpRenderer::new(cdp_url, self.config.state_dir.clone(), None)
                    .with_env_only_access_creds(is_authenticated),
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
        let client = Arc::new(if self.is_authenticated() {
            TransportClient::new_ephemeral_http1_with_policy(
                self.config.proxy.clone(),
                self.config.timeout,
            )?
        } else {
            TransportClient::new_http1_with_policy(self.config.proxy.clone(), self.config.timeout)?
        });
        *guard = Some(Arc::clone(&client));
        Ok(client)
    }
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
