use anyhow::{bail, Context, Result};
use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use super::protocol::{
    lock_path, log_path, read_frame_bounded, socket_path, DaemonRequest, DaemonResponseHeader,
    DaemonStatus, DigestBufferMetadata, BUILD_ID, MAX_DIGEST_ENTRY_BYTES, MAX_DIGEST_META_BYTES,
    MAX_FRAME_BODY_BYTES, PROTOCOL_VERSION,
};
use super::server::{stop_legacy_cef_daemon, DRAIN_TIMEOUT};
use crate::context::ensure_private_dir;
use crate::transport::cef::{
    CefProtocolError, CefRenderOptions, CefRenderResult, CefSandboxError, CefStartupError,
    CefStartupFailureKind, CefTimeoutError,
};
use crate::transport::{
    BrowserCaptureMetadata, ChallengeTransportError, HttpResponse, RequestHeaderOptions,
    ResponseTooLargeError, TransportError, TransportErrorKind,
};

const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(8);
const DAEMON_STOP_TIMEOUT: Duration = DRAIN_TIMEOUT.saturating_add(Duration::from_secs(3));
const CLIENT_IO_GRACE: Duration = Duration::from_secs(5);
const MAX_DAEMON_LOG_BYTES: u64 = 4 * 1024 * 1024;

pub(crate) fn rotate_daemon_log_if_oversized(log_path: &Path, max_bytes: u64) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = match std::fs::symlink_metadata(log_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!(
            "refusing to rotate non-regular daemon log {}",
            log_path.display()
        );
    }
    let current_uid = unsafe { libc::geteuid() };
    if meta.uid() != current_uid {
        bail!(
            "refusing to rotate daemon log not owned by current user: {}",
            log_path.display()
        );
    }
    if meta.len() < max_bytes {
        return Ok(());
    }
    let backup = log_path.with_extension("log.1");
    if let Ok(backup_meta) = std::fs::symlink_metadata(&backup) {
        if backup_meta.file_type().is_symlink() || !backup_meta.is_file() {
            bail!(
                "refusing to overwrite non-regular daemon log backup {}",
                backup.display()
            );
        }
    }
    std::fs::rename(log_path, &backup)
        .with_context(|| format!("failed to rotate daemon log {}", log_path.display()))?;
    Ok(())
}

pub fn is_daemon_running(state_dir: &Path) -> bool {
    let lp = lock_path(state_dir);
    if !lp.exists() {
        return false;
    }
    let Ok(file) = OpenOptions::new().read(true).open(&lp) else {
        return false;
    };
    matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

pub async fn daemon_ping(state_dir: &Path) -> Option<DaemonStatus> {
    let sock = socket_path(state_dir);
    let (hdr, _) = try_send_once(&sock, &DaemonRequest::Ping, Duration::from_secs(2), 0)
        .await
        .ok()?;
    if !hdr.ok {
        return None;
    }
    Some(DaemonStatus {
        pid: hdr.pid?,
        protocol_version: hdr.protocol_version,
        build_id: hdr.build_id,
        active_requests: hdr.active_requests.unwrap_or(0),
        cronet_slots: hdr.cronet_slots.unwrap_or(0),
        cef_renderers_alive: hdr.cef_renderers_alive.unwrap_or(0),
    })
}

pub async fn daemon_stop(state_dir: &Path) -> Result<bool> {
    stop_legacy_cef_daemon(state_dir).await;
    let sock = socket_path(state_dir);
    match try_send_once(&sock, &DaemonRequest::Shutdown, Duration::from_secs(3), 0).await {
        Ok((hdr, _)) => {
            if !wait_for_daemon_exit(state_dir, &sock).await {
                bail!(
                    "daemon at {} did not release its lock and remove its socket after shutdown",
                    state_dir.display()
                );
            }
            Ok(hdr.ok)
        }
        Err(err) if is_retryable_pre_response_error(&err) => {
            if is_daemon_running(state_dir) && !wait_for_daemon_exit(state_dir, &sock).await {
                return Err(err);
            }
            Ok(false)
        }
        Err(err) => Err(err),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn daemon_http_get(
    state_dir: &Path,
    proxy: Option<&str>,
    timeout: Duration,
    max_body_bytes: usize,
    idle_timeout: Duration,
    verbose: bool,
    url: &str,
) -> Result<HttpResponse> {
    daemon_http_get_with_executable(
        state_dir,
        proxy,
        timeout,
        max_body_bytes,
        idle_timeout,
        verbose,
        url,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn daemon_http_get_with_executable(
    state_dir: &Path,
    proxy: Option<&str>,
    timeout: Duration,
    max_body_bytes: usize,
    idle_timeout: Duration,
    verbose: bool,
    url: &str,
    daemon_executable: Option<&Path>,
) -> Result<HttpResponse> {
    daemon_http_get_with_request_options(
        state_dir,
        proxy,
        timeout,
        max_body_bytes,
        &RequestHeaderOptions::default(),
        idle_timeout,
        verbose,
        url,
        daemon_executable,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn daemon_http_get_with_request_options(
    state_dir: &Path,
    proxy: Option<&str>,
    timeout: Duration,
    max_body_bytes: usize,
    opts: &RequestHeaderOptions,
    idle_timeout: Duration,
    verbose: bool,
    url: &str,
    daemon_executable: Option<&Path>,
) -> Result<HttpResponse> {
    let req = DaemonRequest::HttpGet {
        url: url.to_string(),
        proxy: proxy.map(str::to_string),
        timeout_ms: timeout.as_millis().min(u128::from(u64::MAX)) as u64,
        max_body_bytes,
        accept_markdown: opts.accept_markdown,
        referer: opts.referer.clone(),
        subresource_dest: opts.subresource_dest,
        web_bot_auth: opts.web_bot_auth.clone(),
        disable_redirects: opts.disable_redirects,
        if_none_match: opts.if_none_match.clone(),
        if_modified_since: opts.if_modified_since.clone(),
        stateless_anonymous: opts.stateless_anonymous,
        pdf_max_body_bytes: opts.pdf_max_body_bytes,
        expected_protocol_version: Some(PROTOCOL_VERSION),
        expected_build_id: Some(BUILD_ID.to_string()),
    };
    let io_timeout = timeout.saturating_add(CLIENT_IO_GRACE);
    let rpc_body_limit = max_body_bytes.max(opts.pdf_max_body_bytes.unwrap_or(0));
    let (hdr, body) = send_daemon_rpc(
        state_dir,
        &req,
        io_timeout,
        rpc_body_limit,
        idle_timeout,
        verbose,
        daemon_executable,
    )
    .await?;

    if hdr.ok {
        Ok(HttpResponse {
            status: hdr.status_code.unwrap_or(200),
            final_url: hdr.final_url.unwrap_or_else(|| url.to_string()),
            content_type: hdr.content_type,
            link_header: hdr.link_header,
            location_header: hdr.location_header,
            set_cookies: Vec::new(),
            diagnostics: hdr.diagnostics,
            cache_evidence: hdr.cache_evidence.unwrap_or_default(),
            body,
        })
    } else {
        Err(map_daemon_error(&hdr, "daemon HTTP request failed", false))
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn daemon_cef_render(
    state_dir: &Path,
    proxy: Option<&str>,
    timeout: Duration,
    idle_timeout: Duration,
    verbose: bool,
    url: &str,
    opts: &CefRenderOptions,
) -> Result<CefRenderResult> {
    daemon_cef_render_with_executable(
        state_dir,
        proxy,
        timeout,
        idle_timeout,
        verbose,
        url,
        opts,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn daemon_cef_render_with_executable(
    state_dir: &Path,
    proxy: Option<&str>,
    timeout: Duration,
    idle_timeout: Duration,
    verbose: bool,
    url: &str,
    opts: &CefRenderOptions,
    daemon_executable: Option<&Path>,
) -> Result<CefRenderResult> {
    let req = DaemonRequest::CefRender {
        url: url.to_string(),
        wait_for_selector: opts.wait_for_selector.clone(),
        proxy: proxy.map(str::to_string),
        timeout_ms: timeout.as_millis().min(u128::from(u64::MAX)) as u64,
        reveal: opts.reveal,
        scroll_steps: opts.scroll_steps,
        expected_protocol_version: Some(PROTOCOL_VERSION),
        expected_build_id: Some(BUILD_ID.to_string()),
    };
    let io_timeout = timeout.saturating_add(CLIENT_IO_GRACE);
    let (hdr, body) = send_daemon_rpc(
        state_dir,
        &req,
        io_timeout,
        MAX_FRAME_BODY_BYTES,
        idle_timeout,
        verbose,
        daemon_executable,
    )
    .await?;

    if hdr.ok {
        if hdr.meta_bytes > body.len()
            || hdr.meta_bytes > crate::transport::reveal::MAX_TOTAL_REVEAL_META_BYTES
        {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::ProtocolMismatch,
                format!(
                    "daemon CEF response had invalid meta_bytes ({} > body {})",
                    hdr.meta_bytes,
                    body.len()
                ),
            )));
        }
        let split = body.len() - hdr.meta_bytes;
        let html = String::from_utf8_lossy(&body[..split]).into_owned();
        let capture_meta = if hdr.meta_bytes == 0 {
            BrowserCaptureMetadata::default()
        } else {
            serde_json::from_slice(&body[split..]).map_err(|e| {
                TransportError::new(
                    TransportErrorKind::ProtocolMismatch,
                    format!("daemon CEF capture metadata invalid JSON: {e}"),
                )
            })?
        };
        Ok(CefRenderResult {
            html,
            final_url: hdr.final_url.unwrap_or_else(|| url.to_string()),
            status_code: hdr.status_code.unwrap_or(200),
            capture_meta,
        })
    } else {
        Err(map_daemon_error(&hdr, "daemon CEF render failed", true))
    }
}

pub(crate) async fn daemon_digest_lookup(
    state_dir: &Path,
    proxy_key: &str,
    request_url: &str,
    class_key: &str,
    sha256: &str,
    max_body_bytes: usize,
) -> Option<(Vec<u8>, DigestBufferMetadata)> {
    if !is_daemon_running(state_dir) {
        return None;
    }
    let sock = socket_path(state_dir);
    let req = DaemonRequest::DigestLookup {
        proxy_key: proxy_key.to_string(),
        request_url: request_url.to_string(),
        class_key: class_key.to_string(),
        sha256: sha256.to_ascii_lowercase(),
        expected_protocol_version: Some(PROTOCOL_VERSION),
        expected_build_id: Some(BUILD_ID.to_string()),
    };
    let frame_limit = max_body_bytes
        .min(MAX_DIGEST_ENTRY_BYTES)
        .saturating_add(MAX_DIGEST_META_BYTES);
    let (hdr, mut combined) = try_send_once(&sock, &req, Duration::from_secs(2), frame_limit)
        .await
        .ok()?;
    if !hdr.ok
        || hdr.protocol_version != PROTOCOL_VERSION
        || hdr.build_id != BUILD_ID
        || hdr.meta_bytes == 0
        || hdr.meta_bytes > combined.len()
        || hdr.meta_bytes > MAX_DIGEST_META_BYTES
    {
        return None;
    }
    let split = combined.len() - hdr.meta_bytes;
    let meta: DigestBufferMetadata = serde_json::from_slice(&combined[split..]).ok()?;
    combined.truncate(split);
    if !crate::fetch::sha256_hex(&combined).eq_ignore_ascii_case(sha256) {
        return None;
    }
    Some((combined, meta))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn daemon_digest_store(
    state_dir: &Path,
    proxy_key: &str,
    request_url: &str,
    class_key: &str,
    sha256: &str,
    body: &[u8],
    meta: &DigestBufferMetadata,
) {
    if !is_daemon_running(state_dir) || body.len() > MAX_DIGEST_ENTRY_BYTES {
        return;
    }
    let Ok(meta_json) = serde_json::to_vec(meta) else {
        return;
    };
    if meta_json.is_empty() || meta_json.len() > MAX_DIGEST_META_BYTES {
        return;
    }
    let sock = socket_path(state_dir);
    let req = DaemonRequest::DigestStore {
        proxy_key: proxy_key.to_string(),
        request_url: request_url.to_string(),
        class_key: class_key.to_string(),
        sha256: sha256.to_ascii_lowercase(),
        body_bytes: body.len(),
        meta_bytes: meta_json.len(),
        expected_protocol_version: Some(PROTOCOL_VERSION),
        expected_build_id: Some(BUILD_ID.to_string()),
    };
    let _ =
        try_send_once_with_payload(&sock, &req, body, &meta_json, Duration::from_secs(2), 0).await;
}

fn map_daemon_error(hdr: &DaemonResponseHeader, default_msg: &str, is_cef: bool) -> anyhow::Error {
    let msg = hdr.error.as_deref().unwrap_or(default_msg).to_string();
    if let Some(startup_failure) = hdr.cef_startup_failure {
        return match startup_failure {
            CefStartupFailureKind::SandboxInitializationFailed => {
                anyhow::Error::new(CefSandboxError(msg))
            }
            CefStartupFailureKind::RendererStartupFailed => {
                anyhow::Error::new(CefStartupError(msg))
            }
        };
    }
    match hdr.error_kind {
        Some(TransportErrorKind::Timeout) if is_cef => anyhow::Error::new(CefTimeoutError(msg)),
        Some(TransportErrorKind::ProtocolMismatch) if is_cef => {
            anyhow::Error::new(CefProtocolError(msg))
        }
        Some(TransportErrorKind::ResponseTooLarge) => anyhow::Error::new(ResponseTooLargeError {
            limit_bytes: hdr.limit_bytes.unwrap_or(0),
        }),
        Some(TransportErrorKind::ChallengeBlocked) => match (&hdr.final_url, hdr.status_code) {
            (Some(url), Some(status)) => ChallengeTransportError {
                url: url.clone(),
                status,
                block_reason: hdr
                    .block_reason
                    .unwrap_or(crate::policy::BlockReason::BotChallenge),
                reason: msg,
            }
            .into(),
            _ => TransportError::new(
                TransportErrorKind::ProtocolMismatch,
                "daemon challenge reply omitted its URL or status",
            )
            .into(),
        },
        Some(kind) => {
            anyhow::Error::new(TransportError::new(kind, msg).with_retryable(hdr.error_retryable))
        }
        None => anyhow::Error::new(
            TransportError::new(TransportErrorKind::Network, msg)
                .with_retryable(hdr.error_retryable),
        ),
    }
}

async fn send_daemon_rpc(
    state_dir: &Path,
    req: &DaemonRequest,
    io_timeout: Duration,
    max_body_bytes: usize,
    idle_timeout: Duration,
    verbose: bool,
    daemon_executable: Option<&Path>,
) -> Result<(DaemonResponseHeader, Vec<u8>)> {
    let sock = socket_path(state_dir);
    let (hdr, body) = match try_send_once(&sock, req, io_timeout, max_body_bytes).await {
        Ok(res) => res,
        Err(err) if is_retryable_pre_response_error(&err) => {
            if !is_daemon_running(state_dir) {
                spawn_detached_daemon(state_dir, idle_timeout, verbose, daemon_executable)?;
            }
            send_with_start_retry(&sock, req, io_timeout, max_body_bytes).await?
        }
        Err(err) => return Err(err),
    };

    if hdr.protocol_version != PROTOCOL_VERSION || hdr.build_id != BUILD_ID {
        let _ = daemon_stop(state_dir).await;
        spawn_detached_daemon(state_dir, idle_timeout, verbose, daemon_executable)?;
        let (restarted_hdr, restarted_body) =
            send_with_start_retry(&sock, req, io_timeout, max_body_bytes).await?;
        if restarted_hdr.protocol_version != PROTOCOL_VERSION || restarted_hdr.build_id != BUILD_ID
        {
            bail!(
                "daemon version mismatch after restart (got v{}/{}, expected v{}/{})",
                restarted_hdr.protocol_version,
                restarted_hdr.build_id,
                PROTOCOL_VERSION,
                BUILD_ID
            );
        }
        return Ok((restarted_hdr, restarted_body));
    }

    Ok((hdr, body))
}

async fn send_with_start_retry(
    sock: &Path,
    req: &DaemonRequest,
    io_timeout: Duration,
    max_body_bytes: usize,
) -> Result<(DaemonResponseHeader, Vec<u8>)> {
    let deadline = tokio::time::Instant::now() + DAEMON_START_TIMEOUT;
    loop {
        match try_send_once(sock, req, io_timeout, max_body_bytes).await {
            Ok(res) => return Ok(res),
            Err(err) if is_retryable_pre_response_error(&err) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(err).with_context(|| {
                        format!("timed out connecting to daemon socket {}", sock.display())
                    });
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(err) => return Err(err),
        }
    }
}

pub fn resolve_daemon_executable(override_exe: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = override_exe {
        if !path.as_os_str().is_empty() {
            return Ok(path.to_path_buf());
        }
    }
    if let Some(path) = std::env::var_os("PLEB_DAEMON_EXECUTABLE") {
        if !path.is_empty() {
            return Ok(PathBuf::from(path));
        }
    }
    let exe = std::env::current_exe().context("failed to resolve current executable")?;
    if exe
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "deps")
    {
        bail!(
            "refusing to spawn Cargo test binary {} as pleb daemon; set RuntimeConfig::daemon_executable or PLEB_DAEMON_EXECUTABLE",
            exe.display()
        );
    }
    Ok(exe)
}

fn spawn_detached_daemon(
    state_dir: &Path,
    idle_timeout: Duration,
    verbose: bool,
    daemon_executable: Option<&Path>,
) -> Result<()> {
    ensure_private_dir(state_dir)?;
    let exe = resolve_daemon_executable(daemon_executable)?;
    let idle_secs = idle_timeout.as_secs().max(1).to_string();

    let lp = log_path(state_dir);
    rotate_daemon_log_if_oversized(&lp, MAX_DAEMON_LOG_BYTES)?;
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lp)
        .context("failed to open daemon.log")?;
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = log_file.metadata()?;
        let current_uid = unsafe { libc::geteuid() };
        if !meta.is_file() || meta.uid() != current_uid {
            bail!("refusing to use daemon log file {}", lp.display());
        }
        if meta.mode() & 0o077 != 0 {
            log_file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }

    let mut cmd = Command::new(exe);
    crate::auth::scrub_sensitive_env(&mut cmd);
    cmd.arg("--state-dir")
        .arg(state_dir)
        .arg("daemon")
        .arg("run")
        .arg("--daemon-idle-timeout")
        .arg(&idle_secs)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file))
        .process_group(0);

    if verbose {
        cmd.arg("--verbose");
    }

    // Start the reaper first so a thread creation failure cannot orphan a child.
    let (sender, receiver) = std::sync::mpsc::channel::<std::process::Child>();
    std::thread::Builder::new()
        .name("pleb-daemon-reaper".into())
        .spawn(move || {
            if let Ok(mut child) = receiver.recv() {
                let _ = child.wait();
            }
        })
        .context("failed to start transport daemon reaper")?;
    let child = cmd
        .spawn()
        .context("failed to spawn detached transport daemon")?;
    sender
        .send(child)
        .context("transport daemon reaper exited")?;
    Ok(())
}

async fn wait_for_daemon_exit(state_dir: &Path, sock_path: &Path) -> bool {
    let deadline = tokio::time::Instant::now() + DAEMON_STOP_TIMEOUT;
    loop {
        if !is_daemon_running(state_dir) && !sock_path.exists() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn try_send_once(
    sock_path: &Path,
    req: &DaemonRequest,
    timeout: Duration,
    max_body_bytes: usize,
) -> Result<(DaemonResponseHeader, Vec<u8>)> {
    try_send_once_with_payload(sock_path, req, &[], &[], timeout, max_body_bytes).await
}

async fn try_send_once_with_payload(
    sock_path: &Path,
    req: &DaemonRequest,
    payload_a: &[u8],
    payload_b: &[u8],
    timeout: Duration,
    max_body_bytes: usize,
) -> Result<(DaemonResponseHeader, Vec<u8>)> {
    let fut = async {
        {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            let meta = std::fs::symlink_metadata(sock_path)?;
            let expected_uid = unsafe { libc::geteuid() };
            if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
                bail!(
                    "refusing to connect to non-socket daemon path {}",
                    sock_path.display()
                );
            }
            if meta.uid() != expected_uid {
                bail!(
                    "refusing to connect to daemon socket owned by uid {} (expected {})",
                    meta.uid(),
                    expected_uid
                );
            }
        }
        let stream = UnixStream::connect(sock_path).await?;
        let cred = stream
            .peer_cred()
            .context("failed to verify daemon peer credentials")?;
        let expected_uid = unsafe { libc::geteuid() };
        if cred.uid() != expected_uid {
            bail!(
                "refusing daemon response from uid {} (expected {})",
                cred.uid(),
                expected_uid
            );
        }
        let (read_half, mut write_half) = stream.into_split();

        let mut encoded = serde_json::to_string(req)?;
        encoded.push('\n');
        write_half.write_all(encoded.as_bytes()).await?;
        if !payload_a.is_empty() {
            write_half.write_all(payload_a).await?;
        }
        if !payload_b.is_empty() {
            write_half.write_all(payload_b).await?;
        }
        write_half.flush().await?;

        let mut reader = BufReader::new(read_half);
        let res = read_frame_bounded(&mut reader, max_body_bytes).await?;
        drop(write_half);
        Ok::<(DaemonResponseHeader, Vec<u8>), anyhow::Error>(res)
    };

    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| CefTimeoutError(format!("daemon request timed out after {:?}", timeout)))?
}

fn is_retryable_pre_response_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<std::io::Error>().is_some_and(|io_err| {
        matches!(
            io_err.kind(),
            std::io::ErrorKind::NotFound
                | std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::BrokenPipe
        )
    })
}

#[cfg(test)]
mod challenge_tests {
    use super::*;

    #[test]
    fn daemon_challenge_error_preserves_status_reason_and_final_url() {
        let challenge = ChallengeTransportError {
            url: "https://example.com/redirect-target".into(),
            status: 202,
            block_reason: crate::policy::BlockReason::BotChallenge,
            reason: "AWS WAF challenge (x-amzn-waf-action)".into(),
        };
        let frame = serde_json::to_vec(&DaemonResponseHeader::challenge(&challenge)).unwrap();
        let header = serde_json::from_slice(&frame).unwrap();
        let error = map_daemon_error(&header, "daemon HTTP request failed", false);
        let decoded = error.downcast_ref::<ChallengeTransportError>().unwrap();
        assert_eq!(decoded.url, challenge.url);
        assert_eq!(decoded.status, challenge.status);
        assert_eq!(decoded.reason, challenge.reason);
    }
}
