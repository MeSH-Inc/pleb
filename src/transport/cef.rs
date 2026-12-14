use crate::extract::RevealPolicy;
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
const PROTOCOL_MARKER_PREFIX: &[u8] = b"PLEB_RENDERER_PROTOCOL=";
const SANDBOX_MARKER_PREFIX: &[u8] = b"PLEB_RENDERER_SANDBOX=";
const MAX_READY_LINE_BYTES: usize = 64 * 1024;
const MAX_RENDER_HEADER_LINE_BYTES: usize = 64 * 1024;
const STDERR_TAIL_MAX_BYTES: usize = 64 * 1024;
const MAX_HTML_BYTES: usize = 64 * 1024 * 1024;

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CefRenderResult {
    pub html: String,
    pub final_url: String,
    pub status_code: u16,
    pub capture_meta: BrowserCaptureMetadata,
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
}

struct DaemonProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
}

fn kill_child_process_group(child: &mut Child) {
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
    let _ = child.wait();
}

struct KillOnDrop(Option<Child>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            kill_child_process_group(&mut child);
        }
    }
}

/// Validate and normalize a proxy URL before passing `--proxy-server=` to `pleb-renderer`.
///
/// Refuses credential-bearing, query/fragment-bearing, or unsupported proxy URLs so
/// secrets are never exposed on process argv (`ps` / `/proc/<pid>/cmdline`).
pub(crate) fn validate_cef_proxy_arg(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if !trimmed.contains("://") {
        return Err(anyhow::Error::new(CefProtocolError(
            "invalid proxy URL: missing scheme (expected http://, https://, or socks5://)"
                .to_string(),
        )));
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| {
        anyhow::Error::new(CefProtocolError(
            "CEF renderer received an invalid proxy URL".to_string(),
        ))
    })?;
    match parsed.scheme() {
        "http" | "https" | "socks5" | "socks5h" => {}
        _ => {
            return Err(anyhow::Error::new(CefProtocolError(
                "unsupported proxy scheme (expected http://, https://, or socks5://)".to_string(),
            )));
        }
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(anyhow::Error::new(CefProtocolError(
            "CEF renderer refuses credential-bearing proxy URLs to avoid exposing secrets in process argv; use an unauthenticated local proxy forwarder or --render cronet".to_string(),
        )));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(anyhow::Error::new(CefProtocolError(
            "CEF renderer refuses proxy URLs containing query or fragment components".to_string(),
        )));
    }
    let Some(host) = parsed.host_str() else {
        return Err(anyhow::Error::new(CefProtocolError(
            "CEF renderer proxy URL is missing a host".to_string(),
        )));
    };
    let formatted_host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    Ok(match parsed.port() {
        Some(port) => format!("{}://{formatted_host}:{port}", parsed.scheme()),
        None => format!("{}://{formatted_host}", parsed.scheme()),
    })
}

/// Manages a persistent `pleb-renderer` CEF child process.
pub struct CefRenderer {
    state_dir: PathBuf,
    cache_dir: Option<PathBuf>,
    daemon_executable: Option<PathBuf>,
    renderer_executable: Option<PathBuf>,
    proxy: crate::transport::ProxyPolicy,
    idle_timeout: Duration,
    use_daemon: bool,
    verbose: bool,
    disabled: bool,
    daemon: AsyncMutex<Option<DaemonProcess>>,
}

impl CefRenderer {
    /// Constructs a disabled CEF renderer that never probes disk or launches
    /// any process (used by `AuthenticatedRuntime`).
    pub fn disabled() -> Self {
        Self {
            state_dir: PathBuf::new(),
            cache_dir: None,
            daemon_executable: None,
            renderer_executable: None,
            proxy: crate::transport::ProxyPolicy::Direct,
            idle_timeout: Duration::ZERO,
            use_daemon: false,
            verbose: false,
            disabled: true,
            daemon: AsyncMutex::new(None),
        }
    }

    pub fn new(
        state_dir: PathBuf,
        proxy: Option<String>,
        idle_timeout: Duration,
        use_daemon: bool,
        verbose: bool,
    ) -> Self {
        Self::new_with_policy(
            state_dir,
            crate::transport::ProxyPolicy::from_explicit_opt(proxy.as_deref()),
            idle_timeout,
            use_daemon,
            verbose,
        )
    }

    pub fn new_with_policy(
        state_dir: PathBuf,
        proxy: crate::transport::ProxyPolicy,
        idle_timeout: Duration,
        use_daemon: bool,
        verbose: bool,
    ) -> Self {
        Self {
            state_dir,
            cache_dir: None,
            daemon_executable: None,
            renderer_executable: None,
            proxy,
            idle_timeout,
            use_daemon,
            verbose,
            disabled: false,
            daemon: AsyncMutex::new(None),
        }
    }

    pub fn new_direct(state_dir: PathBuf, proxy: Option<String>, verbose: bool) -> Self {
        Self::new(state_dir, proxy, Duration::ZERO, false, verbose)
    }

    pub fn with_cache_dir(mut self, cache_dir: PathBuf) -> Self {
        self.cache_dir = Some(cache_dir);
        self
    }

    pub fn with_daemon_executable(mut self, daemon_executable: Option<PathBuf>) -> Self {
        self.daemon_executable = daemon_executable;
        self
    }

    pub fn with_renderer_executable(mut self, renderer_executable: Option<PathBuf>) -> Self {
        self.renderer_executable = renderer_executable;
        self
    }

    pub fn probe(&self) -> RendererProbe {
        if self.disabled {
            return RendererProbe::NotInstalled;
        }
        probe_renderer_with_override(&self.state_dir, self.renderer_executable.as_deref())
    }

    pub fn is_available(&self) -> bool {
        !self.disabled && !matches!(self.probe(), RendererProbe::NotInstalled)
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
                Some(proc) => matches!(proc.child.try_wait(), Ok(None)),
                None => false,
            },
            Err(_) => true,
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
        let resolved_proxy = self.proxy.cef_proxy_url().map_err(CefProtocolError)?;
        if let Some(proxy) = resolved_proxy {
            validate_cef_proxy_arg(proxy)?;
        }
        #[cfg(unix)]
        if self.use_daemon && self.renderer_executable.is_none() {
            return crate::daemon::daemon_cef_render_with_executable(
                &self.state_dir,
                resolved_proxy,
                timeout,
                self.idle_timeout,
                self.verbose,
                url,
                opts,
                self.daemon_executable.as_deref(),
            )
            .await;
        }

        self.render_direct(url, opts, timeout).await
    }

    async fn render_direct(
        &self,
        url: &str,
        opts: &CefRenderOptions,
        timeout: Duration,
    ) -> Result<CefRenderResult> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.daemon.lock().await;

        if let Some(ref mut proc) = *guard {
            if !matches!(proc.child.try_wait(), Ok(None)) {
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
            let spawned = self.spawn_and_await_ready(start_timeout).await?;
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
            stderr_tail,
        } = proc;

        let mut kill_guard = KillOnDrop(Some(child));
        let clean_url = url.to_string();
        let clean_selector = opts.wait_for_selector.clone();
        let reveal = opts.reveal;
        let scroll_steps = opts.scroll_steps.min(MAX_SCROLL_STEPS);
        let timeout_ms = remaining.as_millis().min(u128::from(u64::MAX)) as u64;
        let url_for_err = clean_url.clone();

        let (tx, rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("pleb-cef-io".into())
            .spawn(move || {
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
                    .0
                    .as_mut()
                    .and_then(|c| c.try_wait().ok().flatten())
                    .is_some();
                if child_exited {
                    drop(kill_guard);
                } else {
                    let child = kill_guard.0.take().expect("child still owned");
                    *guard = Some(DaemonProcess {
                        child,
                        stdin,
                        stdout,
                        stderr_tail,
                    });
                }
                page_res
            }
            Ok(Ok((_, _, Err(e)))) => {
                drop(kill_guard);
                match renderer_stderr_tail(&stderr_tail) {
                    Some(stderr) => {
                        let message = format!("{e}\nRenderer stderr:\n{stderr}");
                        Err(e.context(message))
                    }
                    None => Err(e),
                }
            }
            Ok(Err(_)) => {
                drop(kill_guard);
                bail!(
                    "{}",
                    append_stderr_tail(
                        format!(
                            "CEF renderer I/O worker terminated unexpectedly for {}",
                            url_for_err
                        ),
                        &stderr_tail,
                    )
                )
            }
            Err(_) => {
                drop(kill_guard);
                let msg = append_stderr_tail(
                    format!(
                        "CEF render timed out after {:?} for {}",
                        timeout, url_for_err
                    ),
                    &stderr_tail,
                );
                Err(anyhow::Error::new(CefTimeoutError(msg)))
            }
        }
    }

    async fn spawn_and_await_ready(&self, timeout: Duration) -> Result<DaemonProcess> {
        let renderer_path = match self.probe() {
            RendererProbe::Ready(path) => path,
            RendererProbe::ProtocolMismatch {
                path,
                found,
                expected,
            } => {
                return Err(anyhow::Error::new(CefProtocolError(format!(
                    "pleb-renderer at {} has protocol {} (expected {}); rebuild with: {}",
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

        let resolved_renderer =
            std::fs::canonicalize(&renderer_path).unwrap_or_else(|_| renderer_path.clone());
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
        crate::auth::scrub_sensitive_env(&mut cmd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("PLEB_HOME", &self.state_dir);

        if let Some(ref cache_dir) = self.cache_dir {
            cmd.arg(format!("--cache-dir={}", cache_dir.display()));
        }

        let resolved_proxy = self.proxy.cef_proxy_url().map_err(CefProtocolError)?;
        if let Some(proxy) = resolved_proxy {
            let sanitized = validate_cef_proxy_arg(proxy)?;
            cmd.arg(format!("--proxy-server={sanitized}"));
        }

        #[cfg(target_os = "linux")]
        if std::env::var("DISPLAY").is_ok_and(|d| d.trim().is_empty()) {
            cmd.env_remove("DISPLAY");
        }

        let lib_path = match std::env::var("LD_LIBRARY_PATH") {
            Ok(existing) => {
                #[cfg(target_os = "linux")]
                {
                    let mut parts = Vec::new();
                    if std::env::var("DISPLAY").is_ok_and(|d| !d.trim().is_empty()) {
                        if let Some(multiarch) = linux_multiarch_lib_dir() {
                            parts.push(multiarch.display().to_string());
                        }
                    }
                    parts.push(renderer_dir.display().to_string());
                    parts.push(existing);
                    parts.join(":")
                }
                #[cfg(not(target_os = "linux"))]
                format!("{}:{}", renderer_dir.display(), existing)
            }
            Err(_) => renderer_dir.display().to_string(),
        };
        cmd.env("LD_LIBRARY_PATH", &lib_path);

        let mut child = cmd.spawn().map_err(|e| {
            anyhow::anyhow!("failed to start CEF renderer {:?}: {}", renderer_path, e)
        })?;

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

        let stderr_tail = Arc::new(Mutex::new(Vec::new()));
        spawn_stderr_drain(stderr, Arc::clone(&stderr_tail), self.verbose);

        let mut kill_guard = KillOnDrop(Some(child));
        let (tx, rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("pleb-cef-ready".into())
            .spawn(move || {
                let res = read_ready_banner(&mut stdout);
                let _ = tx.send((stdout, res));
            })
            .map_err(|e| anyhow::anyhow!("failed to spawn CEF ready reader: {}", e))?;

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok((stdout, Ok(())))) => {
                let child = kill_guard.0.take().expect("child still owned");
                Ok(DaemonProcess {
                    child,
                    stdin,
                    stdout,
                    stderr_tail,
                })
            }
            Ok(Ok((_, Err(e)))) => {
                let exit_detail = if e.is::<ReadyEarlyEofError>() {
                    reap_child_status(&mut kill_guard)
                } else {
                    drop(kill_guard);
                    None
                };
                let typed_err = if e.is::<ReadyEarlyEofError>() {
                    let base = match exit_detail {
                        Some(status_text) => format!(
                            "pleb-renderer exited before sending ready handshake ({status_text})"
                        ),
                        None => {
                            "pleb-renderer closed stdout before sending ready handshake".to_string()
                        }
                    };
                    anyhow::Error::new(CefStartupError(base))
                } else {
                    e
                };
                match renderer_stderr_tail(&stderr_tail) {
                    Some(stderr) => {
                        let message = format!("{typed_err}\nRenderer stderr:\n{stderr}");
                        Err(typed_err.context(message))
                    }
                    None => Err(typed_err),
                }
            }
            Ok(Err(_)) => {
                let exit_detail = reap_child_status(&mut kill_guard);
                let base = match exit_detail {
                    Some(status_text) => {
                        format!("CEF renderer exited before ready handshake ({status_text})")
                    }
                    None => "CEF renderer exited before ready handshake".to_string(),
                };
                let typed_err = anyhow::Error::new(CefStartupError(base));
                match renderer_stderr_tail(&stderr_tail) {
                    Some(stderr) => {
                        let message = format!("{typed_err}\nRenderer stderr:\n{stderr}");
                        Err(typed_err.context(message))
                    }
                    None => Err(typed_err),
                }
            }
            Err(_) => {
                drop(kill_guard);
                let msg = append_stderr_tail(
                    format!("CEF renderer ready handshake timed out after {:?}", timeout),
                    &stderr_tail,
                );
                Err(anyhow::Error::new(CefTimeoutError(msg)))
            }
        }
    }
}

impl Drop for CefRenderer {
    fn drop(&mut self) {
        if let Some(mut proc) = self.daemon.get_mut().take() {
            // Close stdin first so pleb-renderer observes EOF and runs cef_shutdown().
            drop(proc.stdin);
            let deadline = Instant::now() + Duration::from_millis(300);
            loop {
                match proc.child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    _ => break,
                }
            }
            kill_child_process_group(&mut proc.child);
        }
    }
}

fn reap_child_status(kill_guard: &mut KillOnDrop) -> Option<String> {
    let mut child = kill_guard.0.take()?;
    let deadline = Instant::now() + Duration::from_millis(250);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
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
                break child.wait().ok();
            }
        }
    }?;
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

fn read_ready_banner(stdout: &mut BufReader<ChildStdout>) -> Result<()> {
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
        reveal,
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

    let header: RendererResponseHeader = serde_json::from_str(header_line.trim()).map_err(|e| {
        anyhow::Error::new(CefProtocolError(format!(
            "bad CEF response header '{}': {}",
            header_line.trim(),
            e
        )))
    })?;

    if header.html_bytes > MAX_HTML_BYTES {
        return Err(anyhow::Error::new(
            crate::transport::ResponseTooLargeError {
                limit_bytes: MAX_HTML_BYTES,
            },
        ));
    }
    if header.meta_bytes > MAX_TOTAL_REVEAL_META_BYTES {
        return Err(anyhow::Error::new(
            crate::transport::ResponseTooLargeError {
                limit_bytes: MAX_TOTAL_REVEAL_META_BYTES,
            },
        ));
    }

    let mut html_buf = vec![0u8; header.html_bytes];
    if header.html_bytes > 0 {
        stdout.read_exact(&mut html_buf)?;
    }

    let mut meta_buf = vec![0u8; header.meta_bytes];
    if header.meta_bytes > 0 {
        stdout.read_exact(&mut meta_buf)?;
    }

    if let Some(err_msg) = header.error {
        let formatted = format!("pleb-renderer failed for {}: {}", url, err_msg);
        let kind = header
            .error_kind
            .unwrap_or(crate::transport::TransportErrorKind::Network);
        let err = match kind {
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
            other => anyhow::Error::new(crate::transport::TransportError::new(other, formatted)),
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

    let final_url = if header.final_url.is_empty() {
        url.to_string()
    } else {
        header.final_url
    };
    let final_parsed = url::Url::parse(&final_url).ok();
    if final_parsed
        .as_ref()
        .is_none_or(|parsed| !crate::policy::is_safe_redirect_url(&origin_url, parsed))
    {
        return Ok(Err(anyhow::Error::new(
            crate::transport::TransportError::new(
                crate::transport::TransportErrorKind::RedirectBlocked,
                format!("blocked unsafe CEF final redirect URL: {final_url}"),
            ),
        )));
    }

    Ok(Ok(CefRenderResult {
        html: String::from_utf8_lossy(&html_buf).into_owned(),
        final_url,
        status_code: header.status_code,
        capture_meta,
    }))
}

fn spawn_stderr_drain(
    mut stderr: std::process::ChildStderr,
    tail: Arc<Mutex<Vec<u8>>>,
    verbose: bool,
) {
    let _ = std::thread::Builder::new()
        .name("pleb-cef-stderr".into())
        .spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if verbose {
                            let _ = std::io::stderr().write_all(&buf[..n]);
                        }
                        if let Ok(mut guard) = tail.lock() {
                            guard.extend_from_slice(&buf[..n]);
                            if guard.len() > STDERR_TAIL_MAX_BYTES {
                                let excess = guard.len() - STDERR_TAIL_MAX_BYTES;
                                guard.drain(..excess);
                            }
                        }
                    }
                }
            }
        });
}

fn renderer_stderr_tail(tail: &Mutex<Vec<u8>>) -> Option<String> {
    tail.lock()
        .ok()
        .map(|buf| String::from_utf8_lossy(&buf).trim().to_string())
        .filter(|stderr| !stderr.is_empty())
}

fn append_stderr_tail(msg: String, tail: &Mutex<Vec<u8>>) -> String {
    match renderer_stderr_tail(tail) {
        Some(stderr) => format!("{msg}\nRenderer stderr:\n{stderr}"),
        None => msg,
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

pub fn probe_renderer_binary(path: &Path) -> RendererProbe {
    let Ok(bytes) = std::fs::read(path) else {
        return RendererProbe::NotInstalled;
    };

    let found_protocol = extract_marker_value(&bytes, PROTOCOL_MARKER_PREFIX);
    let found_sandbox = extract_marker_value(&bytes, SANDBOX_MARKER_PREFIX);
    match found_protocol {
        Some(ref ver)
            if ver == EXPECTED_PROTOCOL
                && found_sandbox.as_deref() == Some(EXPECTED_SANDBOX_CAPABILITY) =>
        {
            RendererProbe::Ready(path.to_path_buf())
        }
        Some(ver) if ver == EXPECTED_PROTOCOL => RendererProbe::ProtocolMismatch {
            path: path.to_path_buf(),
            found: Some(match found_sandbox {
                Some(cap) => format!("{ver} ({cap})"),
                None => format!("{ver} (unsandboxed)"),
            }),
            expected: EXPECTED_PROTOCOL,
        },
        other => RendererProbe::ProtocolMismatch {
            path: path.to_path_buf(),
            found: other,
            expected: EXPECTED_PROTOCOL,
        },
    }
}

fn extract_marker_value(bytes: &[u8], prefix: &[u8]) -> Option<String> {
    bytes
        .windows(prefix.len())
        .position(|w| w == prefix)
        .and_then(|pos| {
            let tail = &bytes[pos + prefix.len()..];
            let end = tail
                .iter()
                .position(|&b| {
                    b == 0
                        || b == b'\n'
                        || b == b'\r'
                        || b == b'"'
                        || b == b'\''
                        || b.is_ascii_whitespace()
                })
                .unwrap_or(tail.len());
            let ver = std::str::from_utf8(&tail[..end]).ok()?.trim();
            (!ver.is_empty()).then(|| ver.to_string())
        })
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

    let no_home_cef = crate::context::env_flag_enabled("PLEB_NO_HOME_CEF");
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
    if let Ok(output) = Command::new("dpkg-architecture")
        .arg("-qDEB_HOST_MULTIARCH")
        .output()
    {
        if output.status.success() {
            let triplet = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !triplet.is_empty() {
                let path = PathBuf::from(format!("/usr/lib/{}", triplet));
                if path.is_dir() {
                    return Some(path);
                }
            }
        }
    }

    let entries = std::fs::read_dir("/usr/lib").ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.ends_with("-linux-gnu") {
                    return Some(path);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::validate_cef_proxy_arg;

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
}
