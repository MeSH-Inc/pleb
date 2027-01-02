use crate::extract::RevealPolicy;
use crate::fs_private::HeldLock;
use crate::transport::reveal::{
    BrowserCaptureMetadata, MAX_SCROLL_STEPS, MAX_TOTAL_REVEAL_META_BYTES,
};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::{oneshot, Mutex as AsyncMutex};

pub const EXPECTED_PROTOCOL: &str = "v6-meta";
pub const EXPECTED_SANDBOX_CAPABILITY: &str = "sandbox-v1";
pub const EXPECTED_POLICY_REVISION: &str = "egress-v2";
pub const EXPECTED_LIFECYCLE_CAPABILITY: &str = "lifecycle-v2";
pub const MAX_CUSTODY_REDIRECT_URLS: usize = 32;
pub const MAX_CUSTODY_URL_BYTES: usize = 4096;
pub const DEFAULT_DISK_CACHE_SIZE_BYTES: u64 = 128 * 1024 * 1024;
pub const MIN_DISK_CACHE_SIZE_BYTES: u64 = 1024 * 1024;
pub const MAX_DISK_CACHE_SIZE_BYTES: u64 = 512 * 1024 * 1024;
const RENDERER_MARKER_NAMESPACE: &[u8] = b"PLEB_RENDERER_";
const PROTOCOL_MARKER_SUFFIX: &[u8] = b"PROTOCOL=";
const SANDBOX_MARKER_SUFFIX: &[u8] = b"SANDBOX=";
const POLICY_MARKER_SUFFIX: &[u8] = b"POLICY=";
const LIFECYCLE_MARKER_SUFFIX: &[u8] = b"LIFECYCLE=";
const MAX_READY_LINE_BYTES: usize = 64 * 1024;
/// Holds a full record of redirects and the other fields.
pub(crate) const MAX_RENDER_HEADER_LINE_BYTES: usize = 256 * 1024;
const _: () = assert!(
    MAX_RENDER_HEADER_LINE_BYTES >= MAX_CUSTODY_REDIRECT_URLS * MAX_CUSTODY_URL_BYTES + 128 * 1024
);
const STDERR_TAIL_MAX_BYTES: usize = 64 * 1024;
pub(crate) const MAX_HTML_BYTES: usize = 64 * 1024 * 1024;
const MAX_DIRECT_SLOT_LEASES: usize = 16;
pub(crate) const CEF_NAMESPACE_LOCK_NAME: &str = "cef-cache.lock";
pub(crate) const CEF_SLOT_LOCK_NAME: &str = ".pleb-cef-slot.lock";

/// Clamps a requested CEF HTTP/code disk-cache ceiling to safe positive bounds
/// (`1 MiB..=512 MiB`, matching `cef/protocol.h` so `0` can never disable capping).
pub fn clamp_disk_cache_size_bytes(bytes: u64) -> u64 {
    bytes.clamp(MIN_DISK_CACHE_SIZE_BYTES, MAX_DISK_CACHE_SIZE_BYTES)
}

/// Binary capability markers extracted from a `pleb-renderer` executable on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RendererCapabilities {
    pub protocol: Option<String>,
    pub sandbox: Option<String>,
    pub policy: Option<String>,
    pub lifecycle: Option<String>,
}

impl RendererCapabilities {
    /// Returns `true` only when the renderer binary advertises full protocol,
    /// sandbox, egress policy, and native lifecycle / `--disk-cache-size` support.
    pub fn supports_lifecycle_and_cache_budget(&self) -> bool {
        self.protocol.as_deref() == Some(EXPECTED_PROTOCOL)
            && self.sandbox.as_deref() == Some(EXPECTED_SANDBOX_CAPABILITY)
            && self.policy.as_deref() == Some(EXPECTED_POLICY_REVISION)
            && self.lifecycle.as_deref() == Some(EXPECTED_LIFECYCLE_CAPABILITY)
    }
}

pub fn expected_platform_sandbox() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos_seatbelt"
    } else if cfg!(target_os = "linux") {
        "linux_namespace_seccomp"
    } else {
        "unsupported"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CefStartupFailureKind {
    SandboxInitializationFailed,
    RendererStartupFailed,
}

#[derive(Debug, Error)]
#[error("{0}")]
pub struct CefTimeoutError(pub String);

#[derive(Debug, Error)]
#[error("{0}")]
pub struct CefProtocolError(pub String);

#[derive(Debug, Error)]
#[error("{0}")]
pub struct CefSandboxError(pub String);

#[derive(Debug, Error)]
#[error("{0}")]
pub struct CefStartupError(pub String);

pub fn cef_startup_failure_kind(err: &anyhow::Error) -> Option<CefStartupFailureKind> {
    if err.is::<CefSandboxError>() {
        return Some(CefStartupFailureKind::SandboxInitializationFailed);
    }
    if err.is::<CefStartupError>() {
        return Some(CefStartupFailureKind::RendererStartupFailed);
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RendererProbe {
    Ready(PathBuf),
    ProtocolMismatch {
        path: PathBuf,
        found: Option<String>,
        expected: &'static str,
    },
    NotInstalled,
}

/// Serializable status snapshot of the CEF renderer probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct RendererStatus {
    pub status: &'static str,
    pub path: Option<String>,
    pub found_protocol: Option<String>,
    pub expected_protocol: &'static str,
    pub sandbox_capability: Option<String>,
    pub sandbox_status: &'static str,
}

impl RendererProbe {
    /// Converts this probe result into a structured JSON status payload.
    pub fn to_status(&self) -> RendererStatus {
        match self {
            Self::Ready(path) => RendererStatus {
                status: "ready",
                path: Some(path.display().to_string()),
                found_protocol: Some(EXPECTED_PROTOCOL.to_string()),
                expected_protocol: EXPECTED_PROTOCOL,
                sandbox_capability: Some(EXPECTED_SANDBOX_CAPABILITY.to_string()),
                sandbox_status: "unverified",
            },
            Self::ProtocolMismatch {
                path,
                found,
                expected,
            } => {
                let legacy_unsandboxed = found
                    .as_deref()
                    .is_some_and(|v| v == format!("{EXPECTED_PROTOCOL} (unsandboxed)"));
                RendererStatus {
                    status: "protocol_mismatch",
                    path: Some(path.display().to_string()),
                    found_protocol: found.clone(),
                    expected_protocol: expected,
                    sandbox_capability: None,
                    sandbox_status: if legacy_unsandboxed {
                        "legacy_unsandboxed"
                    } else {
                        "protocol_mismatch"
                    },
                }
            }
            Self::NotInstalled => RendererStatus {
                status: "not_installed",
                path: None,
                found_protocol: None,
                expected_protocol: EXPECTED_PROTOCOL,
                sandbox_capability: None,
                sandbox_status: "not_installed",
            },
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CefRenderOptions {
    pub wait_for_selector: Option<String>,
    pub reveal: RevealPolicy,
    pub scroll_steps: usize,
}

/// Main-frame HTTP custody observations captured across all CEF navigation hops.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CefCacheCustody {
    #[serde(default)]
    pub complete: bool,
    #[serde(default)]
    pub has_no_store: bool,
    #[serde(default)]
    pub has_set_cookie: bool,
    #[serde(default)]
    pub redirect_urls: Vec<String>,
}

impl CefCacheCustody {
    /// An oversized redirect record is dropped whole, and the custody is then incomplete.
    pub(crate) fn enforce_bounds(&mut self) {
        if self.redirect_urls.len() > MAX_CUSTODY_REDIRECT_URLS
            || self
                .redirect_urls
                .iter()
                .any(|url| url.len() > MAX_CUSTODY_URL_BYTES)
        {
            self.complete = false;
            self.redirect_urls.clear();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CefRenderResult {
    pub html: String,
    pub final_url: String,
    pub status_code: u16,
    pub capture_meta: BrowserCaptureMetadata,
    pub diagnostic_headers: crate::transport::DiagnosticHeaders,
    pub cache_custody: CefCacheCustody,
}

#[derive(Serialize)]
struct RendererRequest<'a> {
    url: &'a str,
    wait_for_selector: Option<&'a str>,
    timeout_ms: u64,
    reveal: RevealPolicy,
    scroll: usize,
}

#[derive(Debug, Clone, Deserialize)]
struct RendererSandboxEvidence {
    verified: bool,
    #[serde(default)]
    platform: String,
    #[serde(default)]
    detail: Option<String>,
}

#[derive(Deserialize)]
struct ReadyBanner {
    ready: bool,
    #[serde(default)]
    protocol: String,
    #[serde(default)]
    sandbox_capability: Option<String>,
    #[serde(default)]
    policy_revision: Option<String>,
    #[serde(default)]
    lifecycle_capability: Option<String>,
    #[serde(default)]
    renderer_sandbox: Option<RendererSandboxEvidence>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_kind: Option<String>,
}

#[derive(Debug, Error)]
#[error("pleb-renderer closed stdout before sending ready handshake")]
struct ReadyEarlyEofError;

#[derive(Deserialize)]
struct RendererResponseHeader {
    status_code: u16,
    #[serde(default)]
    final_url: String,
    #[serde(default)]
    html_bytes: usize,
    #[serde(default)]
    meta_bytes: usize,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_kind: Option<crate::transport::TransportErrorKind>,
    #[serde(default)]
    renderer_terminated: bool,
    #[serde(default)]
    diagnostic_headers: crate::transport::DiagnosticHeaders,
    #[serde(default)]
    cache_custody: CefCacheCustody,
}

impl RendererResponseHeader {
    fn validate(&self) -> Result<()> {
        let valid = match (&self.error, self.error_kind) {
            (Some(_), Some(_)) => self.html_bytes == 0 && self.meta_bytes == 0,
            (None, None) => {
                !self.renderer_terminated
                    && !self.final_url.is_empty()
                    && (100..=599).contains(&self.status_code)
            }
            _ => false,
        };
        if !valid {
            return Err(CefProtocolError("contradictory CEF response header".into()).into());
        }
        Ok(())
    }
}

struct DaemonProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr: RendererStderr,
    /// Cross-process lock held for the lifetime of the child when using an
    /// owned `cef-cache/` directory so Chromium's `SingletonLock` never collides.
    _cache_lock: Option<CefCacheLease>,
}

fn kill_child_process_group(child: &mut Child) -> Option<std::process::ExitStatus> {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        if pid > 0 {
            // SAFETY: child was spawned in its own process group (`process_group(0)`).
            unsafe {
                let _ = libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    child.wait().ok()
}

fn shutdown_daemon_process(mut proc: DaemonProcess) {
    // Close stdin first so pleb-renderer observes EOF and runs cef_shutdown().
    drop(proc.stdin);
    let deadline = Instant::now() + Duration::from_millis(300);
    loop {
        match proc.child.try_wait() {
            Ok(Some(_)) => {
                drop(proc._cache_lock);
                return;
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => break,
        }
    }
    let _ = kill_child_process_group(&mut proc.child);
    drop(proc._cache_lock);
}

struct KillOnDrop {
    child: Option<Child>,
    // Field order guarantees `_cache_lock` drops strictly after `Drop::drop`
    // has killed and waited on `child`.
    _cache_lock: Option<CefCacheLease>,
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = kill_child_process_group(&mut child);
        }
    }
}

#[cfg(test)]
pub(crate) fn validate_cef_proxy_arg(raw: &str) -> Result<String> {
    crate::transport::proxy::validate_cef_proxy_url(raw)
        .map_err(|msg| anyhow::Error::new(CefProtocolError(msg)))
}

/// Request descriptor passed to an injected [`RemoteCefExecutor`].
#[derive(Debug, Clone)]
pub struct RemoteCefRenderRequest<'a> {
    pub url: &'a str,
    pub proxy: Option<&'a str>,
    pub timeout: Duration,
    pub opts: &'a CefRenderOptions,
}

/// Strategy hook allowing higher layers (such as the daemon module) to execute CEF renders
/// remotely without `transport::cef` depending on the daemon module.
pub trait RemoteCefExecutor: Send + Sync {
    fn render<'a>(
        &'a self,
        req: RemoteCefRenderRequest<'a>,
    ) -> super::TransportFuture<'a, Result<CefRenderResult>>;
}

/// Manages a persistent `pleb-renderer` CEF child process or delegates to a remote executor.
pub struct CefRenderer {
    politeness: Option<crate::politeness::OriginPoliteness>,
    state_dir: PathBuf,
    cache_dir: Option<PathBuf>,
    renderer_executable: Option<PathBuf>,
    remote: Option<Arc<dyn RemoteCefExecutor>>,
    disk_cache_size_bytes: Option<u64>,
    preferred_disk_cache_size_bytes: Option<u64>,
    require_lifecycle_capability: bool,
    proxy: crate::transport::ProxyPolicy,
    verbose: bool,
    disabled: bool,
    daemon: AsyncMutex<Option<DaemonProcess>>,
}

impl CefRenderer {
    pub(crate) fn with_politeness(mut self, limiter: &crate::politeness::OriginPoliteness) -> Self {
        self.politeness = Some(limiter.clone());
        self
    }

    /// Constructs a disabled CEF renderer that never probes disk or launches
    /// any process (used by `AuthenticatedRuntime`).
    pub fn disabled() -> Self {
        Self {
            state_dir: PathBuf::new(),
            politeness: None,
            cache_dir: None,
            renderer_executable: None,
            remote: None,
            disk_cache_size_bytes: None,
            preferred_disk_cache_size_bytes: None,
            require_lifecycle_capability: false,
            proxy: crate::transport::ProxyPolicy::Direct,
            verbose: false,
            disabled: true,
            daemon: AsyncMutex::new(None),
        }
    }

    pub fn new(state_dir: PathBuf, proxy: Option<String>, verbose: bool) -> Self {
        Self::new_with_policy(
            state_dir,
            crate::transport::ProxyPolicy::from_explicit_opt(proxy.as_deref()),
            verbose,
        )
    }

    pub fn new_with_policy(
        state_dir: PathBuf,
        proxy: crate::transport::ProxyPolicy,
        verbose: bool,
    ) -> Self {
        Self {
            state_dir,
            politeness: None,
            cache_dir: None,
            renderer_executable: None,
            remote: None,
            disk_cache_size_bytes: None,
            preferred_disk_cache_size_bytes: None,
            require_lifecycle_capability: false,
            proxy,
            verbose,
            disabled: false,
            daemon: AsyncMutex::new(None),
        }
    }

    pub fn new_direct(state_dir: PathBuf, proxy: Option<String>, verbose: bool) -> Self {
        Self::new(state_dir, proxy, verbose)
    }

    pub fn with_cache_dir(mut self, cache_dir: PathBuf) -> Self {
        self.cache_dir = Some(cache_dir);
        self
    }

    pub fn with_remote_executor(mut self, remote: Arc<dyn RemoteCefExecutor>) -> Self {
        self.remote = Some(remote);
        self
    }

    pub fn with_renderer_executable(mut self, renderer_executable: Option<PathBuf>) -> Self {
        self.renderer_executable = renderer_executable;
        self
    }

    /// Configures a bounded Chromium HTTP/code disk cache ceiling (`--disk-cache-size`)
    /// for this renderer instance. Requires a renderer advertising `EXPECTED_LIFECYCLE_CAPABILITY`.
    pub fn with_disk_cache_size_bytes(mut self, bytes: u64) -> Self {
        self.disk_cache_size_bytes = Some(clamp_disk_cache_size_bytes(bytes));
        self
    }

    /// Configures a bounded Chromium HTTP/code disk cache ceiling passed whenever
    /// the renderer advertises `EXPECTED_LIFECYCLE_CAPABILITY`.
    pub fn with_disk_cache_budget_if_supported(mut self, bytes: u64) -> Self {
        self.preferred_disk_cache_size_bytes = Some(clamp_disk_cache_size_bytes(bytes));
        self
    }

    /// Requires the renderer binary and ready banner to advertise `EXPECTED_LIFECYCLE_CAPABILITY`.
    pub fn with_require_lifecycle_capability(mut self, require: bool) -> Self {
        self.require_lifecycle_capability = require;
        self
    }

    pub fn effective_disk_cache_size_bytes(&self) -> u64 {
        self.disk_cache_size_bytes
            .or(self.preferred_disk_cache_size_bytes)
            .unwrap_or(DEFAULT_DISK_CACHE_SIZE_BYTES)
    }

    pub fn supports_lifecycle_and_cache_budget(&self) -> bool {
        if self.disabled {
            return false;
        }
        self.renderer_path()
            .and_then(|p| probe_renderer_capabilities(&p))
            .is_some_and(|caps| caps.supports_lifecycle_and_cache_budget())
    }

    fn inspect_renderer(&self) -> InspectedRenderer {
        if self.disabled {
            return InspectedRenderer {
                probe: RendererProbe::NotInstalled,
                caps: None,
            };
        }
        match find_renderer_with_override(&self.state_dir, self.renderer_executable.as_deref()) {
            Some(path) => inspect_renderer_binary(&path),
            None => InspectedRenderer {
                probe: RendererProbe::NotInstalled,
                caps: None,
            },
        }
    }

    pub fn probe(&self) -> RendererProbe {
        self.inspect_renderer().probe
    }

    pub fn is_available(&self) -> bool {
        self.renderer_path().is_some_and(|path| {
            std::fs::File::open(path)
                .and_then(|file| file.metadata())
                .is_ok_and(|metadata| metadata.is_file())
        })
    }

    pub fn renderer_path(&self) -> Option<PathBuf> {
        if self.disabled {
            return None;
        }
        find_renderer_with_override(&self.state_dir, self.renderer_executable.as_deref())
    }

    pub fn has_live_process(&self) -> bool {
        if self.disabled {
            return false;
        }
        match self.daemon.try_lock() {
            Ok(mut guard) => match guard.as_mut() {
                Some(proc) => {
                    if matches!(proc.child.try_wait(), Ok(Some(_))) {
                        *guard = None;
                        false
                    } else {
                        // Keep ownership if inspection failed. Dropping the
                        // Child handle alone does not terminate a process.
                        true
                    }
                }
                None => false,
            },
            Err(_) => true,
        }
    }

    /// Shuts down and reaps any in-process direct `pleb-renderer` child so
    /// subsequent `execve` calls cannot orphan or leave zombie children.
    pub async fn shutdown_direct(&self) {
        if self.disabled {
            return;
        }
        let proc = {
            let mut guard = self.daemon.lock().await;
            guard.take()
        };
        if let Some(proc) = proc {
            let _ = tokio::task::spawn_blocking(move || shutdown_daemon_process(proc)).await;
        }
    }

    pub async fn render(
        &self,
        url: &str,
        opts: &CefRenderOptions,
        timeout: Duration,
    ) -> Result<CefRenderResult> {
        if self.disabled {
            bail!("CEF rendering is disabled in authenticated mode");
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let _origin = match self.politeness.as_ref() {
            Some(limiter) => {
                super::acquire_origin(Some(limiter), &url::Url::parse(url)?, deadline).await?
            }
            None => None,
        };
        let timeout = super::remaining_time(deadline)?;
        let sanitized_proxy = self.proxy.cef_proxy_arg().map_err(CefProtocolError)?;
        if self.renderer_executable.is_none() {
            if let Some(ref remote) = self.remote {
                return remote
                    .render(RemoteCefRenderRequest {
                        url,
                        proxy: sanitized_proxy.as_deref(),
                        timeout,
                        opts,
                    })
                    .await;
            }
        }

        self.render_direct(url, opts, timeout, sanitized_proxy.as_deref())
            .await
    }

    async fn render_direct(
        &self,
        url: &str,
        opts: &CefRenderOptions,
        timeout: Duration,
        sanitized_proxy: Option<&str>,
    ) -> Result<CefRenderResult> {
        let deadline = Instant::now() + timeout;
        let mut guard =
            tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), self.daemon.lock())
                .await
                .map_err(|_| {
                    anyhow::Error::new(CefTimeoutError(format!(
                        "CEF render timed out after {:?} waiting for renderer queue for {}",
                        timeout, url
                    )))
                })?;

        if let Some(ref mut proc) = *guard {
            if proc.child.try_wait()?.is_some() {
                *guard = None;
            }
        }

        if guard.is_none() {
            let start_timeout = deadline.saturating_duration_since(Instant::now());
            if start_timeout.is_zero() {
                return Err(anyhow::Error::new(CefTimeoutError(format!(
                    "CEF render timed out before starting renderer for {}",
                    url
                ))));
            }
            let spawned = self
                .spawn_and_await_ready(start_timeout, sanitized_proxy)
                .await?;
            *guard = Some(spawned);
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(anyhow::Error::new(CefTimeoutError(format!(
                "CEF render timed out waiting for renderer startup for {}",
                url
            ))));
        }

        let proc = guard
            .take()
            .ok_or_else(|| anyhow::anyhow!("CEF renderer failed to initialize"))?;

        let DaemonProcess {
            child,
            mut stdin,
            mut stdout,
            stderr,
            _cache_lock,
        } = proc;

        let mut kill_guard = KillOnDrop {
            child: Some(child),
            _cache_lock,
        };
        let clean_url = url.to_string();
        let clean_selector = opts.wait_for_selector.clone();
        let reveal = opts.reveal;
        let scroll_steps = opts.scroll_steps.min(MAX_SCROLL_STEPS);
        let timeout_ms = remaining.as_millis().min(u128::from(u64::MAX)) as u64;
        let url_for_err = clean_url.clone();

        let (tx, rx) = oneshot::channel();
        let capacity = super::daemon_body_capacity();
        std::thread::Builder::new()
            .name("pleb-cef-io".into())
            .spawn(move || {
                let _capacity = capacity;
                let res = perform_render(
                    &mut stdin,
                    &mut stdout,
                    &clean_url,
                    clean_selector.as_deref(),
                    timeout_ms,
                    reveal,
                    scroll_steps,
                );
                let _ = tx.send((stdin, stdout, res));
            })
            .map_err(|e| anyhow::anyhow!("failed to spawn CEF I/O thread: {}", e))?;

        match tokio::time::timeout(remaining, rx).await {
            Ok(Ok((stdin, stdout, Ok(page_res)))) => {
                let child_exited = kill_guard
                    .child
                    .as_mut()
                    .and_then(|c| c.try_wait().ok().flatten())
                    .is_some();
                if child_exited {
                    kill_guard.child.take();
                    drop(kill_guard);
                } else {
                    let child = kill_guard.child.take().expect("child still owned");
                    let _cache_lock = kill_guard._cache_lock.take();
                    *guard = Some(DaemonProcess {
                        child,
                        stdin,
                        stdout,
                        stderr,
                        _cache_lock,
                    });
                }
                page_res
            }
            Ok(Ok((_, _, Err(e)))) => {
                drop(kill_guard);
                Err(stderr.context(e))
            }
            Ok(Err(_)) => {
                drop(kill_guard);
                bail!(
                    "{}",
                    stderr.append(format!(
                        "CEF renderer I/O worker terminated unexpectedly for {}",
                        url_for_err
                    ))
                )
            }
            Err(_) => {
                drop(kill_guard);
                let msg = stderr.append(format!(
                    "CEF render timed out after {:?} for {}",
                    timeout, url_for_err
                ));
                Err(anyhow::Error::new(CefTimeoutError(msg)))
            }
        }
    }

    async fn spawn_and_await_ready(
        &self,
        timeout: Duration,
        sanitized_proxy: Option<&str>,
    ) -> Result<DaemonProcess> {
        let inspected = self.inspect_renderer();
        let renderer_path = match inspected.probe {
            RendererProbe::Ready(path) => path,
            RendererProbe::ProtocolMismatch {
                path,
                found,
                expected,
            } => {
                return Err(anyhow::Error::new(CefProtocolError(format!(
                    "pleb-renderer at {} has protocol {} (expected {} with {EXPECTED_SANDBOX_CAPABILITY}, {EXPECTED_POLICY_REVISION}, {EXPECTED_LIFECYCLE_CAPABILITY}); rebuild with: {}",
                    path.display(),
                    found.as_deref().unwrap_or("unknown"),
                    expected,
                    rebuild_command_hint()
                ))));
            }
            RendererProbe::NotInstalled => {
                return Err(anyhow::Error::new(CefProtocolError(format!(
                    "pleb-renderer not found; install with: {}",
                    rebuild_command_hint()
                ))));
            }
        };

        let caps = inspected.caps;
        let supports_lifecycle = caps
            .as_ref()
            .is_some_and(RendererCapabilities::supports_lifecycle_and_cache_budget);
        let require_lifecycle =
            self.require_lifecycle_capability || self.disk_cache_size_bytes.is_some();
        if require_lifecycle && !supports_lifecycle {
            let found_cap = caps
                .as_ref()
                .and_then(|c| c.lifecycle.as_deref())
                .unwrap_or("none");
            return Err(anyhow::Error::new(CefProtocolError(format!(
                "pleb-renderer at {} lacks lifecycle/cache capability '{}' (found '{}'); rebuild with: {}",
                renderer_path.display(),
                EXPECTED_LIFECYCLE_CAPABILITY,
                found_cap,
                rebuild_command_hint()
            ))));
        }

        let resolved_renderer =
            std::fs::canonicalize(&renderer_path).unwrap_or_else(|_| renderer_path.clone());
        #[cfg(target_os = "linux")]
        let renderer_dir = resolved_renderer
            .parent()
            .ok_or_else(|| anyhow::anyhow!("renderer path has no parent directory"))?
            .to_path_buf();

        let launch_path = if cfg!(target_os = "macos") {
            &resolved_renderer
        } else {
            &renderer_path
        };
        let mut cmd = Command::new(launch_path);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        super::child::ChildRole::Renderer.configure(&mut cmd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("PLEB_HOME", &self.state_dir);

        let (leased_cache_dir, cache_lock) = resolve_and_lock_cef_cache_dir(
            &self.state_dir,
            self.cache_dir.as_deref(),
            sanitized_proxy,
        )?;
        if let Some(ref cache_dir) = leased_cache_dir {
            cmd.arg(format!("--cache-dir={}", cache_dir.display()));
        }

        if supports_lifecycle {
            cmd.arg(format!(
                "--disk-cache-size={}",
                self.effective_disk_cache_size_bytes()
            ));
        }

        if let Some(sanitized) = sanitized_proxy {
            cmd.arg(format!("--proxy-server={sanitized}"));
        }

        #[cfg(target_os = "linux")]
        if std::env::var("DISPLAY").is_ok_and(|d| d.trim().is_empty()) {
            cmd.env_remove("DISPLAY");
        }

        #[cfg(target_os = "linux")]
        {
            let mut dirs = Vec::new();
            if std::env::var("DISPLAY").is_ok_and(|d| !d.trim().is_empty()) {
                dirs.extend(linux_multiarch_lib_dir());
            }
            dirs.push(renderer_dir);
            cmd.env("LD_LIBRARY_PATH", std::env::join_paths(dirs)?);
        }
        let child = cmd.spawn().map_err(|e| {
            anyhow::anyhow!("failed to start CEF renderer {:?}: {}", renderer_path, e)
        })?;
        // Install ownership before taking any fallible pipe or thread setup step.
        let mut kill_guard = KillOnDrop {
            child: Some(child),
            _cache_lock: cache_lock,
        };
        let child = kill_guard.child.as_mut().expect("child just installed");
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("CEF renderer stdin unavailable"))?;
        let mut stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| anyhow::anyhow!("CEF renderer stdout unavailable"))?,
        );
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow::anyhow!("CEF renderer stderr unavailable"))?;

        let mut stderr = RendererStderr::start(stderr, self.verbose)?;
        let expect_lifecycle_banner = require_lifecycle || supports_lifecycle;
        let (tx, rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("pleb-cef-ready".into())
            .spawn(move || {
                let res = read_ready_banner(&mut stdout, expect_lifecycle_banner);
                let _ = tx.send((stdout, res));
            })
            .map_err(|e| anyhow::anyhow!("failed to spawn CEF ready reader: {}", e))?;

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok((stdout, Ok(())))) => {
                let child = kill_guard.child.take().expect("child still owned");
                let _cache_lock = kill_guard._cache_lock.take();
                Ok(DaemonProcess {
                    child,
                    stdin,
                    stdout,
                    stderr,
                    _cache_lock,
                })
            }
            Ok(Ok((_, Err(e)))) => {
                if !e.is::<ReadyEarlyEofError>() {
                    drop(kill_guard);
                    return Err(stderr.context(e));
                }
                let base = match reap_child_status(kill_guard, &mut stderr).await {
                    Some(status) => {
                        format!("pleb-renderer exited before sending ready handshake ({status})")
                    }
                    None => e.to_string(),
                };
                Err(stderr.context(anyhow::Error::new(CefStartupError(base))))
            }
            Ok(Err(_)) => {
                let base = match reap_child_status(kill_guard, &mut stderr).await {
                    Some(status) => {
                        format!("CEF renderer exited before ready handshake ({status})")
                    }
                    None => "CEF renderer exited before ready handshake".to_string(),
                };
                Err(stderr.context(anyhow::Error::new(CefStartupError(base))))
            }
            Err(_) => {
                drop(kill_guard);
                let msg = stderr.append(format!(
                    "CEF renderer ready handshake timed out after {:?}",
                    timeout
                ));
                Err(anyhow::Error::new(CefTimeoutError(msg)))
            }
        }
    }
}

impl Drop for CefRenderer {
    fn drop(&mut self) {
        if let Some(proc) = self.daemon.get_mut().take() {
            shutdown_daemon_process(proc);
        }
    }
}

async fn reap_child_status(mut guard: KillOnDrop, stderr: &mut RendererStderr) -> Option<String> {
    // Share the existing exit grace with the pipe reader. A descendant can
    // keep stderr open after the renderer closes stdout and exits.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
    let child = guard.child.as_mut()?;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep_until(
                    (tokio::time::Instant::now() + Duration::from_millis(10)).min(deadline),
                )
                .await;
            }
            _ => break kill_child_process_group(child),
        }
    };
    guard.child.take();
    // Release `_cache_lock` only after the child has fully exited.
    drop(guard);
    let _ = tokio::time::timeout_at(deadline, &mut stderr.reader).await;
    let status = status?;
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return Some(format!("signal {sig}"));
        }
    }
    match status.code() {
        Some(code) => Some(format!("exit code {code}")),
        None => Some(status.to_string()),
    }
}

fn read_bounded_sync_line(
    reader: &mut BufReader<ChildStdout>,
    max_bytes: usize,
    label: &str,
) -> Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(nl_pos) = chunk.iter().position(|&b| b == b'\n') {
            if buf.len() + nl_pos > max_bytes {
                return Err(anyhow::Error::new(CefProtocolError(format!(
                    "pleb-renderer {label} exceeded {max_bytes} byte limit"
                ))));
            }
            buf.extend_from_slice(&chunk[..nl_pos]);
            reader.consume(nl_pos + 1);
            break;
        }
        if buf.len() + chunk.len() > max_bytes {
            return Err(anyhow::Error::new(CefProtocolError(format!(
                "pleb-renderer {label} exceeded {max_bytes} byte limit"
            ))));
        }
        buf.extend_from_slice(chunk);
        let consumed = chunk.len();
        reader.consume(consumed);
    }
    while buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf).map(Some).map_err(|e| {
        anyhow::Error::new(CefProtocolError(format!(
            "pleb-renderer {label} was not valid UTF-8: {e}"
        )))
    })
}

fn read_ready_banner(
    stdout: &mut BufReader<ChildStdout>,
    require_lifecycle_capability: bool,
) -> Result<()> {
    let Some(line) = read_bounded_sync_line(stdout, MAX_READY_LINE_BYTES, "ready banner")? else {
        return Err(anyhow::Error::new(ReadyEarlyEofError));
    };
    let trimmed = line.trim();
    let banner: ReadyBanner = serde_json::from_str(trimmed).map_err(|e| {
        anyhow::Error::new(CefProtocolError(format!(
            "invalid pleb-renderer ready banner '{}': {}",
            trimmed, e
        )))
    })?;
    if banner.protocol != EXPECTED_PROTOCOL {
        return Err(anyhow::Error::new(CefProtocolError(format!(
            "pleb-renderer reported protocol '{}' (expected {}); rebuild with: {}",
            banner.protocol,
            EXPECTED_PROTOCOL,
            rebuild_command_hint()
        ))));
    }
    if banner.sandbox_capability.as_deref() != Some(EXPECTED_SANDBOX_CAPABILITY) {
        return Err(anyhow::Error::new(CefProtocolError(format!(
            "pleb-renderer reported sandbox capability '{}' (expected {}); rebuild with: {}",
            banner.sandbox_capability.as_deref().unwrap_or("none"),
            EXPECTED_SANDBOX_CAPABILITY,
            rebuild_command_hint()
        ))));
    }
    if banner.policy_revision.as_deref() != Some(EXPECTED_POLICY_REVISION) {
        return Err(anyhow::Error::new(CefProtocolError(format!(
            "pleb-renderer reported policy revision '{}' (expected {}); rebuild with: {}",
            banner.policy_revision.as_deref().unwrap_or("none"),
            EXPECTED_POLICY_REVISION,
            rebuild_command_hint()
        ))));
    }
    if banner.lifecycle_capability.as_deref() != Some(EXPECTED_LIFECYCLE_CAPABILITY) {
        return Err(anyhow::Error::new(CefProtocolError(format!(
            "pleb-renderer reported lifecycle capability '{}' (expected {}); rebuild with: {}",
            banner.lifecycle_capability.as_deref().unwrap_or("none"),
            EXPECTED_LIFECYCLE_CAPABILITY,
            rebuild_command_hint()
        ))));
    }
    let _ = require_lifecycle_capability;
    if !banner.ready {
        let detail = banner
            .error
            .unwrap_or_else(|| "unknown initialization error".to_string());
        let sandbox_note = banner
            .renderer_sandbox
            .as_ref()
            .and_then(|sb| sb.detail.as_deref())
            .filter(|d| !d.is_empty());
        let msg = match sandbox_note {
            Some(note) => format!("pleb-renderer failed startup: {detail} ({note})"),
            None => format!("pleb-renderer failed startup: {detail}"),
        };
        return match banner.error_kind.as_deref() {
            Some("sandbox_init_failed") => Err(anyhow::Error::new(CefSandboxError(msg))),
            Some("protocol_mismatch") => Err(anyhow::Error::new(CefProtocolError(msg))),
            Some("timeout") => Err(anyhow::Error::new(CefTimeoutError(msg))),
            Some("renderer_startup_failed") | None => Err(anyhow::Error::new(CefStartupError(msg))),
            Some(unknown) => Err(anyhow::Error::new(CefProtocolError(format!(
                "pleb-renderer reported unknown startup error_kind '{unknown}': {detail}"
            )))),
        };
    }
    if banner.error.is_some() || banner.error_kind.is_some() {
        return Err(anyhow::Error::new(CefProtocolError(
            "pleb-renderer reported contradictory ready=true with error metadata".to_string(),
        )));
    }
    let Some(evidence) = banner.renderer_sandbox else {
        return Err(anyhow::Error::new(CefProtocolError(format!(
            "pleb-renderer reported ready=true without sandbox verification evidence; rebuild with: {}",
            rebuild_command_hint()
        ))));
    };
    let expected_platform = expected_platform_sandbox();
    if !evidence.verified || evidence.platform != expected_platform {
        return Err(anyhow::Error::new(CefProtocolError(format!(
            "pleb-renderer sandbox evidence invalid (verified={}, platform='{}', expected='{}')",
            evidence.verified, evidence.platform, expected_platform
        ))));
    }
    Ok(())
}

/// Returns `Err` on unrecoverable framing/IO failure (caller kills child) and
/// `Ok(Err(...))` when framing stayed intact and the child remains reusable.
fn perform_render(
    stdin: &mut ChildStdin,
    stdout: &mut BufReader<ChildStdout>,
    url: &str,
    wait_for_selector: Option<&str>,
    timeout_ms: u64,
    reveal: RevealPolicy,
    scroll: usize,
) -> Result<Result<CefRenderResult>> {
    let origin_url = match url::Url::parse(url) {
        Ok(parsed)
            if matches!(parsed.scheme(), "http" | "https")
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.host_str().is_some() =>
        {
            parsed
        }
        _ => {
            return Ok(Err(anyhow::Error::new(
                crate::transport::TransportError::new(
                    crate::transport::TransportErrorKind::RedirectBlocked,
                    format!("blocked CEF navigation to unsafe URL: {url}"),
                ),
            )));
        }
    };
    let req = RendererRequest {
        url,
        wait_for_selector: wait_for_selector.filter(|s| !s.trim().is_empty()),
        timeout_ms: timeout_ms.max(1),
        reveal: reveal.browser(),
        scroll,
    };
    let encoded = serde_json::to_string(&req)?;
    writeln!(stdin, "{}", encoded)?;
    stdin.flush()?;

    let Some(header_line) =
        read_bounded_sync_line(stdout, MAX_RENDER_HEADER_LINE_BYTES, "response header")?
    else {
        bail!("pleb-renderer closed stdout without a response");
    };

    let mut header: RendererResponseHeader =
        serde_json::from_str(header_line.trim()).map_err(|e| {
            anyhow::Error::new(CefProtocolError(format!(
                "bad CEF response header ({} bytes): {}",
                header_line.len(),
                e
            )))
        })?;
    let diagnostic_headers =
        sanitize_cef_diagnostic_headers(std::mem::take(&mut header.diagnostic_headers));

    if header.html_bytes > MAX_HTML_BYTES || header.meta_bytes > MAX_TOTAL_REVEAL_META_BYTES {
        if let Some(challenge) =
            definitive_cef_challenge_error(url, &origin_url, &header, &diagnostic_headers)
        {
            return Err(anyhow::Error::new(challenge));
        }
        let limit_bytes = if header.html_bytes > MAX_HTML_BYTES {
            MAX_HTML_BYTES
        } else {
            MAX_TOTAL_REVEAL_META_BYTES
        };
        return Err(anyhow::Error::new(
            crate::transport::ResponseTooLargeError { limit_bytes },
        ));
    }

    header.validate()?;

    let mut html_buf = vec![0u8; header.html_bytes];
    if header.html_bytes > 0 {
        stdout.read_exact(&mut html_buf)?;
    }

    let mut meta_buf = vec![0u8; header.meta_bytes];
    if header.meta_bytes > 0 {
        stdout.read_exact(&mut meta_buf)?;
    }

    decode_renderer_response(
        url,
        &origin_url,
        header,
        diagnostic_headers,
        (html_buf, meta_buf),
    )
}

fn definitive_cef_challenge_error(
    url: &str,
    origin_url: &url::Url,
    header: &RendererResponseHeader,
    diagnostic_headers: &crate::transport::DiagnosticHeaders,
) -> Option<crate::transport::ChallengeTransportError> {
    let challenge = crate::classify::classify_definitive_challenge_headers(
        header.status_code,
        diagnostic_headers,
    )?;
    let challenge_url = if !header.final_url.is_empty()
        && url::Url::parse(&header.final_url)
            .ok()
            .is_some_and(|parsed| crate::policy::is_safe_redirect_url(origin_url, &parsed))
    {
        header.final_url.clone()
    } else {
        url.to_string()
    };
    Some(crate::transport::ChallengeTransportError {
        url: challenge_url,
        status: header.status_code,
        block_reason: challenge.block_reason(),
        reason: challenge.to_string(),
    })
}

fn decode_renderer_response(
    url: &str,
    origin_url: &url::Url,
    header: RendererResponseHeader,
    diagnostic_headers: crate::transport::DiagnosticHeaders,
    payloads: (Vec<u8>, Vec<u8>),
) -> Result<Result<CefRenderResult>> {
    let (html_buf, meta_buf) = payloads;
    if let Some(err_msg) = header.error.as_deref() {
        let err = if let Some(challenge) =
            definitive_cef_challenge_error(url, origin_url, &header, &diagnostic_headers)
        {
            anyhow::Error::new(challenge)
        } else {
            let formatted = format!("pleb-renderer failed for {}: {}", url, err_msg);
            let kind = header
                .error_kind
                .ok_or_else(|| CefProtocolError("CEF error reply lacks error kind".into()))?;
            match kind {
                crate::transport::TransportErrorKind::Timeout => {
                    anyhow::Error::new(CefTimeoutError(formatted))
                }
                crate::transport::TransportErrorKind::ProtocolMismatch => {
                    anyhow::Error::new(CefProtocolError(formatted))
                }
                crate::transport::TransportErrorKind::ResponseTooLarge => {
                    anyhow::Error::new(crate::transport::ResponseTooLargeError {
                        limit_bytes: MAX_HTML_BYTES,
                    })
                }
                other => {
                    anyhow::Error::new(crate::transport::TransportError::new(other, formatted))
                }
            }
        };
        return if header.renderer_terminated {
            Err(err)
        } else {
            Ok(Err(err))
        };
    }

    let mut capture_meta: BrowserCaptureMetadata = if meta_buf.is_empty() {
        BrowserCaptureMetadata::default()
    } else {
        serde_json::from_slice(&meta_buf).map_err(|e| {
            anyhow::Error::new(CefProtocolError(format!(
                "bad CEF capture metadata JSON ({} bytes): {}",
                meta_buf.len(),
                e
            )))
        })?
    };
    capture_meta.enforce_bounds();

    let final_url = header.final_url;
    let final_parsed = url::Url::parse(&final_url).ok();
    if final_parsed
        .as_ref()
        .is_none_or(|parsed| !crate::policy::is_safe_redirect_url(origin_url, parsed))
    {
        return Ok(Err(anyhow::Error::new(
            crate::transport::TransportError::new(
                crate::transport::TransportErrorKind::RedirectBlocked,
                format!("blocked unsafe CEF final redirect URL: {final_url}"),
            ),
        )));
    }

    let mut cache_custody = header.cache_custody;
    cache_custody.enforce_bounds();

    Ok(Ok(CefRenderResult {
        html: String::from_utf8(html_buf)
            .map_err(|_| CefProtocolError("CEF HTML is not valid UTF-8".into()))?,
        final_url,
        status_code: header.status_code,
        capture_meta,
        diagnostic_headers,
        cache_custody,
    }))
}

fn sanitize_cef_diagnostic_headers(
    raw: crate::transport::DiagnosticHeaders,
) -> crate::transport::DiagnosticHeaders {
    let mut out = crate::transport::DiagnosticHeaders::default();
    if let Some(v) = raw.server.as_deref() {
        out.capture_header("server", v);
    }
    if let Some(v) = raw.cf_mitigated.as_deref() {
        out.capture_header("cf-mitigated", v);
    }
    if let Some(v) = raw.cf_ray.as_deref() {
        out.capture_header("cf-ray", v);
    }
    if let Some(v) = raw.retry_after.as_deref() {
        out.capture_header("retry-after", v);
    }
    if let Some(v) = raw.www_authenticate.as_deref() {
        out.capture_header("www-authenticate", v);
    }
    if let Some(v) = raw.waf_action.as_deref() {
        if v.len() >= 8 && v[..8].eq_ignore_ascii_case("aws-waf:") {
            out.capture_header("x-amzn-waf-action", &v[8..]);
        } else if v.eq_ignore_ascii_case("datadome") {
            out.capture_header("x-datadome", "1");
        } else if v.eq_ignore_ascii_case("sucuri") {
            out.capture_header("x-sucuri-id", "1");
        } else if v.eq_ignore_ascii_case("imperva") {
            out.capture_header("x-iinfo", "1");
        } else {
            let cleaned: String = v.trim().chars().filter(|c| !c.is_control()).collect();
            let trimmed = cleaned.trim();
            if !trimmed.is_empty() {
                let mut end = trimmed.len().min(128);
                while !trimmed.is_char_boundary(end) {
                    end -= 1;
                }
                out.waf_action = Some(trimmed[..end].to_string());
            }
        }
    }
    out
}

struct RendererStderr {
    tail: Arc<Mutex<Vec<u8>>>,
    reader: tokio::task::JoinHandle<()>,
}

impl RendererStderr {
    fn start(pipe: std::process::ChildStderr, verbose: bool) -> std::io::Result<Self> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut pipe = tokio::process::ChildStderr::from_std(pipe)?;
        let tail = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::clone(&tail);
        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            loop {
                let n = match pipe.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                if let Ok(mut bytes) = output.lock() {
                    bytes.extend_from_slice(&buf[..n]);
                    let excess = bytes.len().saturating_sub(STDERR_TAIL_MAX_BYTES);
                    if excess > 0 {
                        bytes.drain(..excess);
                    }
                }
                if verbose {
                    let _ = tokio::io::stderr().write_all(&buf[..n]).await;
                }
            }
        });
        Ok(Self { tail, reader })
    }

    fn text(&self) -> Option<String> {
        self.tail
            .lock()
            .ok()
            .map(|buf| String::from_utf8_lossy(&buf).trim().to_string())
            .filter(|text| !text.is_empty())
    }

    fn context(&self, error: anyhow::Error) -> anyhow::Error {
        match self.text() {
            Some(text) => {
                let message = format!("{error}\nRenderer stderr:\n{text}");
                error.context(message)
            }
            None => error,
        }
    }

    fn append(&self, msg: String) -> String {
        match self.text() {
            Some(text) => format!("{msg}\nRenderer stderr:\n{text}"),
            None => msg,
        }
    }
}

impl Drop for RendererStderr {
    fn drop(&mut self) {
        // A cancelled render must not leave a reader waiting on an inherited pipe.
        self.reader.abort();
    }
}

/// The command that installs the CEF renderer for this binary: the install script shipped
/// beside it (`<prefix>/share/pleb/scripts`, as Homebrew lays it out) when present, else the
/// script in a source checkout, which crates.io installs do not have.
pub fn rebuild_command_hint() -> &'static str {
    static HINT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    HINT.get_or_init(|| {
        let script = if cfg!(target_os = "macos") {
            "install-cef-mac.sh"
        } else {
            "install-cef-linux.sh"
        };
        let shipped = std::env::current_exe()
            .and_then(std::fs::canonicalize)
            .ok()
            .and_then(|exe| {
                let prefix = exe.parent()?.parent()?;
                let path = prefix.join("share/pleb/scripts").join(script);
                path.is_file().then_some(path)
            });
        match shipped {
            Some(path) => format!("bash \"{}\" --force", path.display()),
            None => format!(
                "bash scripts/{script} --force (from a checkout of https://github.com/MeSH-Inc/pleb)"
            ),
        }
    })
}

pub fn probe_renderer_in(state_dir: &Path) -> RendererProbe {
    probe_renderer_with_override(state_dir, None)
}

pub fn probe_renderer_with_override(
    state_dir: &Path,
    renderer_executable: Option<&Path>,
) -> RendererProbe {
    match find_renderer_with_override(state_dir, renderer_executable) {
        Some(path) => probe_renderer_binary(&path),
        None => RendererProbe::NotInstalled,
    }
}

pub fn probe_renderer_capabilities(path: &Path) -> Option<RendererCapabilities> {
    let bytes = std::fs::read(path).ok()?;
    Some(extract_marker_capabilities(&bytes))
}

struct InspectedRenderer {
    probe: RendererProbe,
    caps: Option<RendererCapabilities>,
}

fn inspect_renderer_binary(path: &Path) -> InspectedRenderer {
    let Some(caps) = probe_renderer_capabilities(path) else {
        return InspectedRenderer {
            probe: RendererProbe::NotInstalled,
            caps: None,
        };
    };

    let found_protocol = caps.protocol.as_deref();
    let found_sandbox = caps.sandbox.as_deref();
    let found_policy = caps.policy.as_deref();
    let found_lifecycle = caps.lifecycle.as_deref();
    let probe = match found_protocol {
        Some(ver)
            if ver == EXPECTED_PROTOCOL
                && found_sandbox == Some(EXPECTED_SANDBOX_CAPABILITY)
                && found_policy == Some(EXPECTED_POLICY_REVISION)
                && found_lifecycle == Some(EXPECTED_LIFECYCLE_CAPABILITY) =>
        {
            RendererProbe::Ready(path.to_path_buf())
        }
        Some(ver) if ver == EXPECTED_PROTOCOL => RendererProbe::ProtocolMismatch {
            path: path.to_path_buf(),
            found: Some(match (found_sandbox, found_policy, found_lifecycle) {
                (Some(cap), Some(pol), Some(lc))
                    if cap == EXPECTED_SANDBOX_CAPABILITY && pol == EXPECTED_POLICY_REVISION =>
                {
                    format!("{ver} ({cap}, {pol}, {lc})")
                }
                (Some(cap), Some(pol), None)
                    if cap == EXPECTED_SANDBOX_CAPABILITY && pol == EXPECTED_POLICY_REVISION =>
                {
                    format!("{ver} ({cap}, {pol}, legacy-lifecycle)")
                }
                (Some(cap), Some(pol), _) if cap == EXPECTED_SANDBOX_CAPABILITY => {
                    format!("{ver} ({cap}, {pol})")
                }
                (Some(cap), None, _) if cap == EXPECTED_SANDBOX_CAPABILITY => {
                    format!("{ver} ({cap}, legacy-egress)")
                }
                (Some(cap), _, _) => format!("{ver} ({cap})"),
                (None, _, _) => format!("{ver} (unsandboxed)"),
            }),
            expected: EXPECTED_PROTOCOL,
        },
        other => RendererProbe::ProtocolMismatch {
            path: path.to_path_buf(),
            found: other.map(str::to_string),
            expected: EXPECTED_PROTOCOL,
        },
    };
    InspectedRenderer {
        probe,
        caps: Some(caps),
    }
}

pub fn probe_renderer_binary(path: &Path) -> RendererProbe {
    inspect_renderer_binary(path).probe
}

fn extract_marker_capabilities(bytes: &[u8]) -> RendererCapabilities {
    let mut protocol = None;
    let mut sandbox = None;
    let mut policy = None;
    let mut lifecycle = None;
    let mut seen_protocol = false;
    let mut seen_sandbox = false;
    let mut seen_policy = false;
    let mut seen_lifecycle = false;

    // `b"PLEB_RENDERER_"` has no self-overlap (`P` occurs only at index 0), so
    // `find_iter` visits every occurrence in exact ascending order in one scan.
    for pos in memchr::memmem::find_iter(bytes, RENDERER_MARKER_NAMESPACE) {
        let rest = &bytes[pos + RENDERER_MARKER_NAMESPACE.len()..];
        if let Some(tail) = rest.strip_prefix(PROTOCOL_MARKER_SUFFIX) {
            if !seen_protocol {
                seen_protocol = true;
                protocol = parse_marker_value(tail);
            }
        } else if let Some(tail) = rest.strip_prefix(SANDBOX_MARKER_SUFFIX) {
            if !seen_sandbox {
                seen_sandbox = true;
                sandbox = parse_marker_value(tail);
            }
        } else if let Some(tail) = rest.strip_prefix(POLICY_MARKER_SUFFIX) {
            if !seen_policy {
                seen_policy = true;
                policy = parse_marker_value(tail);
            }
        } else if let Some(tail) = rest.strip_prefix(LIFECYCLE_MARKER_SUFFIX) {
            if !seen_lifecycle {
                seen_lifecycle = true;
                lifecycle = parse_marker_value(tail);
            }
        }
        if seen_protocol && seen_sandbox && seen_policy && seen_lifecycle {
            break;
        }
    }

    RendererCapabilities {
        protocol,
        sandbox,
        policy,
        lifecycle,
    }
}

fn parse_marker_value(tail: &[u8]) -> Option<String> {
    let end = tail
        .iter()
        .position(|&b| {
            b == 0 || b == b'\n' || b == b'\r' || b == b'"' || b == b'\'' || b.is_ascii_whitespace()
        })
        .unwrap_or(tail.len());
    let ver = std::str::from_utf8(&tail[..end]).ok()?.trim();
    (!ver.is_empty()).then(|| ver.to_string())
}

pub fn find_renderer_in(state_dir: &Path) -> Option<PathBuf> {
    find_renderer_with_override(state_dir, None)
}

pub fn find_renderer_with_override(
    state_dir: &Path,
    renderer_executable: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(explicit) = renderer_executable {
        if !explicit.as_os_str().is_empty() {
            return explicit.exists().then(|| explicit.to_path_buf());
        }
    }

    if let Some(env_path) = std::env::var_os("PLEB_CEF_RENDERER") {
        if !env_path.is_empty() {
            let path = PathBuf::from(env_path);
            return path.exists().then_some(path);
        }
    }

    let no_home_cef = crate::surface::env_flag_enabled("PLEB_NO_HOME_CEF");
    let mut candidates = Vec::new();

    if !no_home_cef {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("pleb-renderer.app/Contents/MacOS/pleb-renderer"));
                candidates.push(dir.join("pleb-renderer"));
            }
        }
    }

    let state_cef = state_dir.join("cef");
    candidates.push(state_cef.join("pleb-renderer.app/Contents/MacOS/pleb-renderer"));
    candidates.push(state_cef.join("pleb-renderer"));

    if !no_home_cef {
        if let Some(home) = std::env::var_os("HOME") {
            let pleb_cef = PathBuf::from(home).join(".pleb").join("cef");
            candidates.push(pleb_cef.join("pleb-renderer.app/Contents/MacOS/pleb-renderer"));
            candidates.push(pleb_cef.join("pleb-renderer"));
        }

        candidates.push(PathBuf::from("/opt/pleb/pleb-renderer"));
    }

    candidates.into_iter().find(|path| path.exists())
}

#[cfg(target_os = "linux")]
fn linux_multiarch_lib_dir() -> Option<PathBuf> {
    // Resolve the native ABI directly. Selecting an arbitrary foreign
    // multiarch directory or executing a PATH helper is unnecessary.
    let triplet = match std::env::consts::ARCH {
        "x86_64" => "x86_64-linux-gnu",
        "aarch64" => "aarch64-linux-gnu",
        "x86" => "i386-linux-gnu",
        "arm" => "arm-linux-gnueabihf",
        _ => return None,
    };
    let path = PathBuf::from("/usr/lib").join(triplet);
    path.is_dir().then_some(path)
}

fn is_owned_cef_cache_dir(cache_root: &Path, candidate: &Path) -> bool {
    let Ok(rel) = candidate.strip_prefix(cache_root) else {
        return false;
    };
    for comp in rel.components() {
        if !matches!(comp, std::path::Component::Normal(_)) {
            return false;
        }
    }
    if std::fs::symlink_metadata(cache_root)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        return false;
    }
    let mut cur = cache_root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => return false,
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) => return false,
        }
    }
    true
}

fn prepare_cef_cache_dirs(state_dir: &Path, cache_dir: Option<&Path>) -> Result<bool> {
    let cache_root = state_dir.join("cef-cache");
    crate::fs_private::ensure_private_dir(&cache_root)?;
    crate::fs_private::ensure_cache_dir_tag(&cache_root);
    if let Some(cache_dir) = cache_dir {
        if cache_dir
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            anyhow::bail!(
                "refusing CEF cache directory with parent traversal: {}",
                cache_dir.display()
            );
        }
        let canon_root = std::fs::canonicalize(&cache_root).ok();
        let matched_root = if cache_dir.starts_with(&cache_root) {
            Some(cache_root.as_path())
        } else if let Some(ref cr) = canon_root {
            if cache_dir.starts_with(cr) {
                Some(cr.as_path())
            } else {
                // Handle OS root aliases in either direction (e.g. state_dir under `/private/tmp`
                // and cache_dir under `/tmp`, or vice versa) by matching any ancestor of
                // `cache_dir` whose canonical path equals `canon_root`.
                cache_dir.ancestors().find(|ancestor| {
                    std::fs::canonicalize(ancestor)
                        .ok()
                        .is_some_and(|canon| canon == *cr)
                })
            }
        } else {
            None
        };
        if let Some(root) = matched_root {
            if cache_dir == root {
                return Ok(true);
            }
            if !is_owned_cef_cache_dir(root, cache_dir) {
                anyhow::bail!(
                    "refusing symlinked or escaped CEF cache directory under {}: {}",
                    root.display(),
                    cache_dir.display()
                );
            }
            crate::fs_private::ensure_private_dir(cache_dir)?;
            crate::fs_private::ensure_cache_dir_tag(cache_dir);
            return Ok(true);
        }
    }
    Ok(false)
}

struct CefCacheLease {
    _slot: HeldLock,
    _namespace: HeldLock,
}

fn resolve_and_lock_cef_cache_dir(
    state_dir: &Path,
    explicit_cache_dir: Option<&Path>,
    sanitized_proxy: Option<&str>,
) -> Result<(Option<PathBuf>, Option<CefCacheLease>)> {
    // Never touch the cache tree until the stable state-root lock excludes
    // session clear. Concurrent renderers may still take distinct slots.
    crate::fs_private::ensure_private_dir(state_dir)?;
    let namespace =
        crate::fs_private::open_private_lock_file(&state_dir.join(CEF_NAMESPACE_LOCK_NAME))?;
    match namespace.try_lock_shared() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => bail!("CEF cache is being cleared"),
        Err(std::fs::TryLockError::Error(err)) => return Err(err.into()),
    }
    let namespace = HeldLock(namespace);
    if let Some(cache_dir) = explicit_cache_dir {
        let is_owned_subpath = prepare_cef_cache_dirs(state_dir, Some(cache_dir))?;
        let lock = if is_owned_subpath {
            let lock_path = cache_dir.join(CEF_SLOT_LOCK_NAME);
            match crate::fs_private::try_acquire_private_lock(&lock_path).map_err(|e| {
                anyhow::anyhow!("failed to lock CEF cache slot {}: {e}", cache_dir.display())
            })? {
                Some(file) => Some(CefCacheLease {
                    _slot: file,
                    _namespace: namespace,
                }),
                None => bail!(
                    "CEF cache slot {} is currently held by another process",
                    cache_dir.display()
                ),
            }
        } else {
            None
        };
        return Ok((Some(cache_dir.to_path_buf()), lock));
    }

    // Dynamically lease `cef-cache/<proxy_key>/slot-<k>` across processes via
    // private flock so concurrent daemon workers and `--no-daemon` processes
    // never collide on Chromium's `SingletonLock`.
    let cache_root = state_dir.join("cef-cache");
    let proxy_key = crate::net_identity::storage_key(sanitized_proxy);
    let proxy_dir = cache_root.join(&proxy_key);
    let _ = prepare_cef_cache_dirs(state_dir, Some(&proxy_dir))?;
    for slot_idx in 0..MAX_DIRECT_SLOT_LEASES {
        let slot_dir = proxy_dir.join(format!("slot-{slot_idx}"));
        let _ = prepare_cef_cache_dirs(state_dir, Some(&slot_dir))?;
        let lock_path = slot_dir.join(CEF_SLOT_LOCK_NAME);
        match crate::fs_private::try_acquire_private_lock(&lock_path).map_err(|e| {
            anyhow::anyhow!(
                "failed to lock direct CEF cache slot {}: {e}",
                slot_dir.display()
            )
        })? {
            Some(file) => {
                return Ok((
                    Some(slot_dir),
                    Some(CefCacheLease {
                        _slot: file,
                        _namespace: namespace,
                    }),
                ))
            }
            None => continue,
        }
    }
    bail!(
        "all {MAX_DIRECT_SLOT_LEASES} direct CEF cache slots are busy under {}; retry after active renders finish",
        proxy_dir.display()
    )
}

#[cfg(test)]
mod tests {
    use super::{
        extract_marker_capabilities, is_owned_cef_cache_dir, prepare_cef_cache_dirs,
        validate_cef_proxy_arg, RendererCapabilities,
    };

    #[test]
    fn extract_marker_capabilities_single_pass_preserves_first_occurrence_semantics() {
        let caps = extract_marker_capabilities(
            b"junk PLEB_RENDERER_UNKNOWN=skip PLEB_RENDERER_LIFECYCLE=lifecycle-v2\0\
              PLEB_RENDERER_POLICY=egress-v2\" PLEB_RENDERER_SANDBOX=sandbox-v1'\n\
              PLEB_RENDERER_PROTOCOL=v6-meta\r\nPLEB_RENDERER_PROTOCOL=should-ignore",
        );
        assert_eq!(
            caps,
            RendererCapabilities {
                protocol: Some("v6-meta".to_string()),
                sandbox: Some("sandbox-v1".to_string()),
                policy: Some("egress-v2".to_string()),
                lifecycle: Some("lifecycle-v2".to_string()),
            }
        );

        let malformed_first = extract_marker_capabilities(
            b"PLEB_RENDERER_PROTOCOL=\xff\xff\nPLEB_RENDERER_PROTOCOL=v6-meta\n\
              PLEB_RENDERER_SANDBOX= \nPLEB_RENDERER_SANDBOX=sandbox-v1\n\
              PLEB_RENDERER_POLICY=egress-v2\nPLEB_RENDERER_PROTO",
        );
        assert_eq!(
            malformed_first,
            RendererCapabilities {
                protocol: None,
                sandbox: None,
                policy: Some("egress-v2".to_string()),
                lifecycle: None,
            }
        );
    }

    #[test]
    fn validate_cef_proxy_arg_never_leaks_schemeless_credentials_or_bad_scheme() {
        let err_schemeless = validate_cef_proxy_arg("AKIAxyzTOKEN:@proxy.vendor.com:8001")
            .unwrap_err()
            .to_string();
        assert!(
            !err_schemeless.contains("AKIAxyzTOKEN"),
            "schemeless CEF proxy error leaked token: {err_schemeless}"
        );
        assert!(
            err_schemeless.contains("missing scheme"),
            "unexpected error: {err_schemeless}"
        );

        let err_scheme = validate_cef_proxy_arg("AKIAxyzTOKEN://proxy.vendor.com:8001")
            .unwrap_err()
            .to_string();
        assert!(
            !err_scheme.contains("AKIAxyzTOKEN"),
            "unsupported CEF proxy scheme error leaked token: {err_scheme}"
        );
        assert!(
            err_scheme.contains("unsupported proxy scheme"),
            "unexpected error: {err_scheme}"
        );
    }

    #[test]
    fn clear_fences_first_and_late_slot_creation_and_keeps_live_lease_inode() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::path::PathBuf::from(format!("/tmp/pleb-t-{}-2451", std::process::id()));
        crate::fs_private::ensure_private_dir(&dir).unwrap();
        let root_lock = dir.join(super::CEF_NAMESPACE_LOCK_NAME);
        let namespace = crate::fs_private::acquire_private_lock(&root_lock).unwrap();
        let root_ino = namespace.0.metadata().unwrap().ino();
        // Clear owns the namespace before any slot exists. Slot creation must
        // be refused even if enumeration has already reported an empty tree.
        assert!(super::resolve_and_lock_cef_cache_dir(&dir, None, None).is_err());
        assert!(!dir.join("cef-cache").exists());
        drop(namespace);
        let (slot, lease) = super::resolve_and_lock_cef_cache_dir(&dir, None, None).unwrap();
        let slot = slot.unwrap();
        let lock_path = slot.join(super::CEF_SLOT_LOCK_NAME);
        let ino = std::fs::metadata(&lock_path).unwrap().ino();
        assert!(crate::context::clear_state_dir(&dir).is_err());
        assert_eq!(std::fs::metadata(&lock_path).unwrap().ino(), ino);
        assert!(super::resolve_and_lock_cef_cache_dir(&dir, Some(&slot), None).is_err());
        let (other, second) = super::resolve_and_lock_cef_cache_dir(&dir, None, None).unwrap();
        assert_ne!(other.as_ref(), Some(&slot));
        // A process that is just starting may still have copies of the files open.
        let held = lease.as_ref().unwrap();
        let _inherited = (held._slot.0.try_clone(), held._namespace.0.try_clone());
        drop((lease, second));
        let namespace = crate::fs_private::try_acquire_private_lock(&root_lock)
            .unwrap()
            .unwrap();
        assert!(super::resolve_and_lock_cef_cache_dir(&dir, None, None).is_err());
        drop(namespace);
        crate::context::clear_state_dir(&dir).unwrap();
        assert_eq!(std::fs::metadata(&lock_path).unwrap().ino(), ino);
        assert_eq!(std::fs::metadata(&root_lock).unwrap().ino(), root_ino);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prepare_cef_cache_dirs_rejects_parent_traversal_and_symlink_escapes() {
        let root = std::env::temp_dir().join(format!(
            "pleb-cef-cache-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let evidence = root.join("evidence");
        std::fs::create_dir_all(&evidence).unwrap();

        // Lexical `..` traversal out of `cef-cache` must fail closed before launching Chromium.
        let traversal = root.join("cef-cache").join("..").join("evidence");
        assert!(!is_owned_cef_cache_dir(&root.join("cef-cache"), &traversal));
        let err = prepare_cef_cache_dirs(&root, Some(&traversal))
            .expect_err("parent traversal cache_dir must fail closed");
        assert!(err.to_string().contains("parent traversal"), "{err:#}");
        assert!(root.join("cef-cache").join("CACHEDIR.TAG").is_file());
        assert!(
            !evidence.join("CACHEDIR.TAG").exists(),
            "parent traversal must not write CACHEDIR.TAG into evidence/"
        );

        // Strict relative Normal child inside `cef-cache` is owned and tagged.
        let slot_dir = root.join("cef-cache").join("slot-0");
        assert!(is_owned_cef_cache_dir(&root.join("cef-cache"), &slot_dir));
        prepare_cef_cache_dirs(&root, Some(&slot_dir)).unwrap();
        assert!(slot_dir.join("CACHEDIR.TAG").is_file());

        // External explicit cache dir outside `cef-cache` (without `..`) succeeds without tagging.
        let external_dir = root.join("custom-external-cache");
        std::fs::create_dir_all(&external_dir).unwrap();
        prepare_cef_cache_dirs(&root, Some(&external_dir)).unwrap();
        assert!(!external_dir.join("CACHEDIR.TAG").exists());

        // Symlinked intermediate or leaf directory inside `cef-cache` fails closed.
        #[cfg(unix)]
        {
            let link = root.join("cef-cache").join("escape-link");
            std::os::unix::fs::symlink(&evidence, &link).unwrap();
            let err_leaf = prepare_cef_cache_dirs(&root, Some(&link))
                .expect_err("symlinked leaf under cef-cache must fail closed");
            assert!(err_leaf.to_string().contains("symlinked"), "{err_leaf:#}");

            let escaped_child = link.join("nested");
            assert!(!is_owned_cef_cache_dir(
                &root.join("cef-cache"),
                &escaped_child
            ));
            let err_nested = prepare_cef_cache_dirs(&root, Some(&escaped_child))
                .expect_err("symlinked intermediate under cef-cache must fail closed");
            assert!(
                err_nested.to_string().contains("symlinked"),
                "{err_nested:#}"
            );
            assert!(!evidence.join("nested").exists());
            assert!(!evidence.join("CACHEDIR.TAG").exists());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn contradictory_renderer_headers_never_imply_success_or_reuse() {
        for wire in [
            r#"{"status_code":200,"html_bytes":4}"#,
            r#"{"status_code":200,"final_url":"https://example.org","error_kind":"timeout"}"#,
            r#"{"status_code":0,"error":"untyped failure"}"#,
            r#"{"status_code":200,"final_url":"https://example.org","renderer_terminated":true}"#,
            r#"{"status_code":0,"error":"failed","error_kind":"timeout","html_bytes":1}"#,
        ] {
            let header: super::RendererResponseHeader = serde_json::from_str(wire).unwrap();
            let error = header.validate().unwrap_err();
            assert!(error.is::<super::CefProtocolError>());
        }
    }

    #[test]
    fn oversized_cef_error_prefers_definitive_challenge_headers() {
        let origin_url = url::Url::parse("https://example.com/blocked").unwrap();
        let mut diag = crate::transport::DiagnosticHeaders::default();
        diag.capture_header("cf-mitigated", "challenge");
        let sanitized = super::sanitize_cef_diagnostic_headers(diag);
        let challenge_header = super::RendererResponseHeader {
            status_code: 403,
            final_url: "https://example.com/blocked".to_string(),
            html_bytes: 0,
            meta_bytes: 0,
            error: Some("rendered HTML exceeded 64 MiB limit".to_string()),
            error_kind: Some(crate::transport::TransportErrorKind::ResponseTooLarge),
            renderer_terminated: false,
            diagnostic_headers: crate::transport::DiagnosticHeaders::default(),
            cache_custody: super::CefCacheCustody::default(),
        };
        let err = super::decode_renderer_response(
            "https://example.com/blocked",
            &origin_url,
            challenge_header,
            sanitized,
            (Vec::new(), Vec::new()),
        )
        .unwrap()
        .expect_err("challenge diagnostics must override generic oversized error");
        let challenge = err
            .downcast_ref::<crate::transport::ChallengeTransportError>()
            .expect("expected ChallengeTransportError");
        assert_eq!(challenge.status, 403);
        assert_eq!(
            challenge.block_reason,
            crate::policy::BlockReason::CloudflareChallenge
        );

        let plain_oversized = super::RendererResponseHeader {
            status_code: 200,
            final_url: "https://example.com/huge".to_string(),
            html_bytes: 0,
            meta_bytes: 0,
            error: Some("rendered HTML exceeded 64 MiB limit".to_string()),
            error_kind: Some(crate::transport::TransportErrorKind::ResponseTooLarge),
            renderer_terminated: false,
            diagnostic_headers: crate::transport::DiagnosticHeaders::default(),
            cache_custody: super::CefCacheCustody::default(),
        };
        let err = super::decode_renderer_response(
            "https://example.com/huge",
            &origin_url,
            plain_oversized,
            crate::transport::DiagnosticHeaders::default(),
            (Vec::new(), Vec::new()),
        )
        .unwrap()
        .expect_err("plain oversized error must stay ResponseTooLarge");
        assert!(err.is::<crate::transport::ResponseTooLargeError>());
    }

    #[tokio::test]
    async fn render_direct_times_out_waiting_for_held_renderer_mutex() {
        let renderer = super::CefRenderer::new_direct(
            std::env::temp_dir().join("pleb-cef-mutex-timeout"),
            None,
            false,
        );
        let held = renderer.daemon.lock().await;
        let started = std::time::Instant::now();
        let err = renderer
            .render_direct(
                "https://example.com/queued",
                &super::CefRenderOptions::default(),
                std::time::Duration::from_millis(40),
                None,
            )
            .await
            .expect_err("queued render_direct must time out while mutex is held");
        assert!(
            err.is::<super::CefTimeoutError>(),
            "unexpected error: {err:#}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "render_direct waited {:?} despite 40ms timeout",
            started.elapsed()
        );
        drop(held);
    }
}
