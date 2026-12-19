use anyhow::Result;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::auth::storage_state::PinnedCookieJar;
use crate::policy::{robots::RobotsCache, SiteCache, SiteRules};
use crate::transport::{
    cdp::CdpRenderer, cef::CefRenderer, web_bot_auth::WebBotAuthSigner, ProxyPolicy,
    TransportClient,
};

#[derive(Debug, thiserror::Error)]
pub(crate) enum SearchRedirectError {
    #[error("search redirect refused because the origin changed")]
    OriginChanged,
    #[error("search redirect limit reached")]
    LimitReached,
}

/// Isolated, invocation-owned state for domain-pinned `--storage-state`
/// authenticated sessions.
pub struct AuthenticatedSession {
    pub jar: Mutex<PinnedCookieJar>,
    pub output_dir: Option<PathBuf>,
}

impl std::fmt::Debug for AuthenticatedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthenticatedSession")
            .field("output_dir", &self.output_dir)
            .finish_non_exhaustive()
    }
}

impl AuthenticatedSession {
    pub fn new(jar: PinnedCookieJar, output_dir: Option<PathBuf>) -> Self {
        Self {
            jar: Mutex::new(jar),
            output_dir,
        }
    }
}

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Surface from which a pleb operation was invoked (for local usage ledger attribution).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallerSurface {
    #[default]
    Cli,
    Mcp,
}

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
            allow_local_page_cache_for_tests: false,
            allow_local_mcp_batch_for_tests: false,
        }
    }
}

/// Parses one boolean flag value from the shared `PLEB_*` vocabulary: `1`, `true`, `yes`,
/// or `on` enable; `0`, `false`, `no`, `off`, or empty disable (trimmed, ASCII
/// case-insensitive). Returns `None` for anything else.
pub fn parse_flag_value(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" | "" => Some(false),
        _ => None,
    }
}

/// Reports whether boolean environment flag `name` is set to an enabling value.
pub fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| parse_flag_value(&v) == Some(true))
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

pub fn ensure_private_dir(path: &Path) -> Result<()> {
    crate::anchored_file::ensure_private_directory_fd(path).map_err(|error| {
        anyhow::anyhow!(
            "cannot use {} as a private directory (requires current ownership and no leaf symlink): {error}{}",
            path.display(),
            unwritable_state_hint(&error)
        )
    })?;
    Ok(())
}

/// Explains a permission refusal on pleb state, which inside an agent sandbox means the CLI
/// cannot reach `~/.pleb` or the Keychain at all.
fn unwritable_state_hint(error: &std::io::Error) -> &'static str {
    #[cfg(unix)]
    if matches!(
        error.raw_os_error(),
        Some(libc::EPERM | libc::EACCES | libc::EROFS)
    ) {
        return "; this process cannot write pleb state (inside an agent sandbox, use the pleb MCP tools, \
                or set PLEB_HOME to a writable directory and pass credentials with PLEB_CREDENTIALS)";
    }
    let _ = error;
    ""
}

pub(crate) fn open_private_lock_file(lock_path: &Path) -> std::io::Result<std::fs::File> {
    let mut lock_opts = std::fs::OpenOptions::new();
    lock_opts
        .create(true)
        .truncate(false)
        .read(true)
        .write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        lock_opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let lock_file = lock_opts.open(lock_path).map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!(
                "cannot open lock file {}: {error}{}",
                lock_path.display(),
                unwritable_state_hint(&error)
            ),
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = lock_file.metadata()?;
        let current_uid = unsafe { libc::geteuid() };
        if !meta.is_file() || meta.uid() != current_uid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing to use lock file {}", lock_path.display()),
            ));
        }
        if meta.mode() & 0o077 != 0 {
            lock_file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(lock_file)
}

pub fn acquire_private_lock(lock_path: &Path) -> std::io::Result<std::fs::File> {
    let lock_file = open_private_lock_file(lock_path)?;
    lock_file.lock()?;
    Ok(lock_file)
}

pub(crate) fn acquire_private_lock_shared(lock_path: &Path) -> std::io::Result<std::fs::File> {
    let lock_file = open_private_lock_file(lock_path)?;
    lock_file.lock_shared()?;
    Ok(lock_file)
}

pub(crate) fn try_acquire_private_lock(lock_path: &Path) -> std::io::Result<Option<std::fs::File>> {
    let lock_file = open_private_lock_file(lock_path)?;
    match lock_file.try_lock() {
        Ok(()) => Ok(Some(lock_file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    }
}

pub fn write_private_file_atomic(path: &Path, payload: &[u8]) -> std::io::Result<()> {
    write_private_file_atomic_with(path, payload, true)
}

/// Like [`write_private_file_atomic`] without flushing to stable storage. The rename stays
/// atomic, so readers see the old or the new file; a power loss may revert it. For advisory
/// state that is cheap to lose, such as provider cooldowns and counters.
pub fn write_private_file_atomic_advisory(path: &Path, payload: &[u8]) -> std::io::Result<()> {
    write_private_file_atomic_with(path, payload, false)
}

fn write_private_file_atomic_with(
    path: &Path,
    payload: &[u8],
    durable: bool,
) -> std::io::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        Some(_) => Path::new("."),
        None => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("path has no parent directory: {}", path.display()),
            ));
        }
    };
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state.json");
    let pid = std::process::id();

    let (temp_path, mut temp_file) = (0..16)
        .find_map(|_| {
            let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!("{file_name}.tmp.{pid}.{seq}"));
            let mut opts = std::fs::OpenOptions::new();
            opts.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            match opts.open(&candidate) {
                Ok(file) => Some(Ok((candidate, file))),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(err) => Some(Err(err)),
            }
        })
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("failed to allocate temporary file in {}", parent.display()),
            )
        })??;

    let write_result = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            temp_file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        temp_file.write_all(payload)?;
        if durable {
            temp_file.sync_all()?;
        }
        Ok(())
    })();
    drop(temp_file);

    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err);
    }
    Ok(())
}

#[cfg(any(not(unix), test))]
const CACHE_DIR_TAG_NAME: &str = "CACHEDIR.TAG";
const CACHE_DIR_TAG_CONTENT: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by pleb.\n# For information about cache directory tags see https://bford.info/cachedir/\n";

/// Best-effort creation of a standard `CACHEDIR.TAG` marker inside an already-validated
/// disposable pleb-owned cache directory so cache-aware backup tools skip it automatically.
/// On Unix, opens the directory descriptor with `O_NOFOLLOW` and creates the tag via `openat`
/// so neither a symlinked directory nor a symlinked tag entry is ever followed.
pub(crate) fn ensure_cache_dir_tag(dir: &Path) {
    #[cfg(unix)]
    {
        let Ok(dir_fd) = crate::anchored_file::open_state_directory(dir) else {
            return;
        };
        let Ok(meta) = dir_fd.metadata() else {
            return;
        };
        if !meta.is_dir() || !crate::anchored_file::owned_by_current_user(&meta) {
            return;
        }
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        if let Ok(mut file) = crate::anchored_file::open_at(&dir_fd, c"CACHEDIR.TAG", flags, 0o600)
        {
            let _ = file.write_all(CACHE_DIR_TAG_CONTENT);
        }
    }
    #[cfg(not(unix))]
    {
        let Ok(meta) = std::fs::symlink_metadata(dir) else {
            return;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return;
        }
        let tag_path = dir.join(CACHE_DIR_TAG_NAME);
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        if let Ok(mut file) = opts.open(&tag_path) {
            let _ = file.write_all(CACHE_DIR_TAG_CONTENT);
        }
    }
}

/// Reclaims abandoned `{file_name}.tmp.<pid>.<seq>` regular files left by crashed
/// atomic writers in `path.parent()`. Callers must hold the exclusive file lock
/// serializing writes to `path` so no live writer can be creating a matching temp file.
pub(crate) fn cleanup_abandoned_atomic_temps(path: &Path) -> usize {
    let Some(parent) = path.parent() else {
        return 0;
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return 0;
    };
    let prefix = format!("{file_name}.tmp.");
    #[cfg(unix)]
    let dir_fd = {
        let Ok(fd) = crate::anchored_file::open_state_directory(parent) else {
            return 0;
        };
        let Ok(meta) = fd.metadata() else {
            return 0;
        };
        if !meta.is_dir() || !crate::anchored_file::owned_by_current_user(&meta) {
            return 0;
        }
        fd
    };
    let Ok(read_dir) = std::fs::read_dir(parent) else {
        return 0;
    };

    let mut removed = 0usize;
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(rest) = name_str.strip_prefix(&prefix) else {
            continue;
        };
        let Some((pid_str, seq_str)) = rest.split_once('.') else {
            continue;
        };
        if pid_str.is_empty()
            || !pid_str.bytes().all(|b| b.is_ascii_digit())
            || seq_str.is_empty()
            || !seq_str.bytes().all(|b| b.is_ascii_digit())
            || pid_str.parse::<u32>().is_err()
            || seq_str.parse::<u64>().is_err()
        {
            continue;
        }
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::fd::AsRawFd;
            let Ok(c_name) = CString::new(name_str) else {
                continue;
            };
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let rc = unsafe {
                libc::fstatat(
                    dir_fd.as_raw_fd(),
                    c_name.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if rc != 0 {
                continue;
            }
            let current_uid = unsafe { libc::geteuid() };
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_uid != current_uid {
                continue;
            }
            if unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0) } == 0 {
                removed += 1;
            }
        }
        #[cfg(not(unix))]
        {
            let candidate = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&candidate) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            if std::fs::remove_file(&candidate).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

pub struct RuntimeContext {
    pub config: RuntimeConfig,
    client: Mutex<Option<Arc<TransportClient>>>,
    pub cef: CefRenderer,
    pub rules: SiteRules,
    pub site_cache: SiteCache,
    pub page_cache: crate::policy::PageCache,
    pub robots: RobotsCache,
    robots_client: Mutex<Option<Arc<TransportClient>>>,
    auth_session: Option<Arc<AuthenticatedSession>>,
    http_client: Mutex<Option<crate::transport::http1::Http1Client>>,
    http1_client: Mutex<Option<Arc<TransportClient>>>,
    web_bot_auth_signer: Mutex<Option<Option<Arc<WebBotAuthSigner>>>>,
    cdp_renderer: Mutex<Option<Option<Arc<CdpRenderer>>>>,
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
            robots_client: Mutex::new(None),
            auth_session: Some(Arc::new(AuthenticatedSession::new(jar, output_dir))),
            http_client: Mutex::new(None),
            http1_client: Mutex::new(None),
            web_bot_auth_signer: Mutex::new(Some(None)),
            cdp_renderer: Mutex::new(None),
        })
    }

    pub fn auth_session(&self) -> Option<&Arc<AuthenticatedSession>> {
        self.auth_session.as_ref()
    }

    pub fn is_authenticated(&self) -> bool {
        self.auth_session.is_some()
    }

    /// Name of the primary transport that `client()` uses without triggering
    /// lazy Cronet/HTTP/1.1 initialization.
    pub fn primary_transport_name(&self) -> &'static str {
        if let Ok(guard) = self.client.try_lock() {
            if let Some(ref client) = *guard {
                return client.transport_name();
            }
        }
        #[cfg(feature = "cronet")]
        {
            if self.config.proxy.is_active() {
                return "http1";
            }
            "cronet"
        }
        #[cfg(not(feature = "cronet"))]
        {
            "http1"
        }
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
            #[cfg(unix)]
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
            #[cfg(not(unix))]
            standalone()?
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

        #[cfg(unix)]
        {
            if config.use_daemon || config.daemon_executable.is_some() {
                crate::daemon::record_startup_executable_identity();
            }
            if let Some(exe) = config.daemon_executable.take() {
                config.daemon_executable = Some(crate::daemon::prepare_override_executable(exe));
            }
        }
        #[cfg(unix)]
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
            robots_client: Mutex::new(None),
            auth_session: None,
            http_client: Mutex::new(None),
            http1_client: Mutex::new(None),
            web_bot_auth_signer: Mutex::new(None),
            cdp_renderer: Mutex::new(None),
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
        let client = build_search_http_client(self.config.timeout, self.config.proxy.clone())?;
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

/// Build an HTTP/1.1 client for search API providers with origin-bound redirects
/// so API keys and authorization headers never leak cross-origin.
pub(crate) fn build_search_http_client(
    timeout: Duration,
    proxy: ProxyPolicy,
) -> Result<crate::transport::http1::Http1Client> {
    use crate::transport::http1::{header, Http1Client, RedirectPolicy};
    let mut default_headers = header::HeaderMap::new();
    default_headers.insert(
        header::ACCEPT_ENCODING,
        header::HeaderValue::from_static("gzip, deflate"),
    );
    Ok(Http1Client::builder_lazy()
        .user_agent(concat!("pleb/", env!("CARGO_PKG_VERSION")))
        .default_headers(default_headers)
        .redirect_policy(RedirectPolicy::SameOrigin { max_hops: 5 })
        .timeout(timeout)
        .proxy_policy(proxy)
        .build()?)
}

/// Remove a state-directory file or directory without following symlinks.
pub(crate) fn remove_private_state_entry(path: &Path) -> Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    if meta.file_type().is_symlink() {
        anyhow::bail!("refusing to clear symlinked state entry {}", path.display());
    }
    #[cfg(unix)]
    if !crate::anchored_file::owned_by_current_user(&meta) {
        anyhow::bail!(
            "refusing to clear state entry not owned by current user: {}",
            path.display()
        );
    }
    if meta.is_dir() {
        std::fs::remove_dir_all(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_abandoned_atomic_temps_removes_only_matching_regular_files() {
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-ctx-tmp", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ensure_private_dir(&dir).unwrap();

        let target = dir.join("site-cache.json");
        std::fs::write(&target, b"{}").unwrap();
        let stale_a = dir.join("site-cache.json.tmp.5093.0");
        let stale_b = dir.join("site-cache.json.tmp.99999.42");
        let keep_bak = dir.join("site-cache.json.bak");
        let keep_bad_pid = dir.join("site-cache.json.tmp.notapid.0");
        let keep_plus_pid = dir.join("site-cache.json.tmp.+5093.0");
        let keep_extra_suffix = dir.join("site-cache.json.tmp.5093.0.keep");
        let keep_other = dir.join("other.json.tmp.5093.0");
        for p in [
            &stale_a,
            &stale_b,
            &keep_bak,
            &keep_bad_pid,
            &keep_plus_pid,
            &keep_extra_suffix,
            &keep_other,
        ] {
            std::fs::write(p, b"data").unwrap();
        }
        let keep_dir = dir.join("site-cache.json.tmp.777.0");
        std::fs::create_dir(&keep_dir).unwrap();

        #[cfg(unix)]
        let (sym_target, sym_link) = {
            let sym_target = dir.join("protected.txt");
            let sym_link = dir.join("site-cache.json.tmp.888.1");
            std::fs::write(&sym_target, b"keep-me").unwrap();
            std::os::unix::fs::symlink(&sym_target, &sym_link).unwrap();
            (sym_target, sym_link)
        };

        let removed = cleanup_abandoned_atomic_temps(&target);
        assert_eq!(removed, 2);
        assert!(!stale_a.exists());
        assert!(!stale_b.exists());
        assert!(target.exists());
        assert!(keep_bak.exists());
        assert!(keep_bad_pid.exists());
        assert!(keep_plus_pid.exists());
        assert!(keep_extra_suffix.exists());
        assert!(keep_other.exists());
        assert!(keep_dir.is_dir());
        #[cfg(unix)]
        {
            assert!(std::fs::symlink_metadata(&sym_link)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(std::fs::read(&sym_target).unwrap(), b"keep-me");
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ensure_cache_dir_tag_writes_standard_signature_and_refuses_symlinks() {
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-ctx-tag", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ensure_private_dir(&dir).unwrap();

        ensure_cache_dir_tag(&dir);
        let tag = dir.join(CACHE_DIR_TAG_NAME);
        let content = std::fs::read_to_string(&tag).unwrap();
        assert!(content.starts_with("Signature: 8a477f597d28d172789f06886806bc55\n"));

        // Idempotent when already present.
        ensure_cache_dir_tag(&dir);
        assert_eq!(std::fs::read_to_string(&tag).unwrap(), content);

        #[cfg(unix)]
        {
            std::fs::remove_file(&tag).unwrap();
            let target = dir.join("protected.txt");
            std::fs::write(&target, b"untouched").unwrap();
            std::os::unix::fs::symlink(&target, &tag).unwrap();
            ensure_cache_dir_tag(&dir);
            assert_eq!(std::fs::read(&target).unwrap(), b"untouched");

            // Symlinked directory itself must never be followed or tagged.
            let real_user_dir = dir.join("user-data");
            ensure_private_dir(&real_user_dir).unwrap();
            let sym_dir = dir.join("symlinked-cache-dir");
            std::os::unix::fs::symlink(&real_user_dir, &sym_dir).unwrap();
            ensure_cache_dir_tag(&sym_dir);
            assert!(!real_user_dir.join(CACHE_DIR_TAG_NAME).exists());
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
