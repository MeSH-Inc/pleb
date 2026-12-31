use crate::transport::http1::SearchRequest;
use anyhow::{bail, Context, Result};
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use super::lifecycle::{daemon_lease_held, elect_launcher, stop_legacy_cef_daemon, DRAIN_TIMEOUT};
use super::protocol::{
    log_path, read_frame_for, socket_path, DaemonRequest, DaemonResponseHeader, DaemonStatus,
    DigestBufferMetadata, BUILD_ID, MAX_DIGEST_ENTRY_BYTES, MAX_DIGEST_META_BYTES,
    PROTOCOL_VERSION,
};
use crate::fs_private::ensure_private_dir;
use crate::transport::cef::{
    CefProtocolError, CefRenderOptions, CefRenderResult, CefSandboxError, CefStartupError,
    CefStartupFailureKind, CefTimeoutError, RemoteCefExecutor, RemoteCefRenderRequest,
};
use crate::transport::{
    BrowserCaptureMetadata, ChallengeTransportError, HttpResponse, RemoteHttpExecutor,
    RemoteHttpGetRequest, RequestHeaderOptions, ResponseTooLargeError, TransportClient,
    TransportError, TransportErrorKind, TransportFuture,
};

const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(8);
const DAEMON_STOP_TIMEOUT: Duration = DRAIN_TIMEOUT.saturating_add(Duration::from_secs(3));
const MAX_DAEMON_LOG_BYTES: u64 = 4 * 1024 * 1024;
/// Minimum uptime before another live, distinct binary may preempt an idle
/// capability-compatible daemon sharing the same state directory.
const LIVE_DAEMON_HANDOFF_GRACE_SECS: u64 = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileIdentity {
    dev: u64,
    ino: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExeIdentityStatus {
    Current,
    Stale,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StartupExeSnapshot {
    /// Canonicalized executable path captured at startup (e.g. from `current_exe()`).
    exe_path: PathBuf,
    exe_id: FileIdentity,
    /// Optional absolute invocation path (e.g. `/opt/homebrew/bin/pleb` symlink) recorded at
    /// startup so symlink-based upgrades (like Homebrew) are detected even while the old Cellar
    /// binary exists. Normalized to absolute at startup so later `chdir` cannot change its target.
    argv0_path: Option<PathBuf>,
    argv0_resolved: Option<(PathBuf, FileIdentity)>,
    /// Optional `PLEB_DAEMON_EXECUTABLE` captured at startup:
    /// `(raw_env_value, resolved_abs_invocation_path, canonical_path, file_identity)`.
    env_override: Option<(OsString, PathBuf, PathBuf, FileIdentity)>,
}

type ResolvedExeIdentity = (PathBuf, FileIdentity);
type OverrideExeSnapshotMap = std::collections::HashMap<PathBuf, Option<ResolvedExeIdentity>>;

static STARTUP_EXE: OnceLock<Option<StartupExeSnapshot>> = OnceLock::new();
static OVERRIDE_EXE_SNAPSHOTS: OnceLock<std::sync::Mutex<OverrideExeSnapshotMap>> = OnceLock::new();
static LOGGED_COMPAT_DAEMON_BUILD: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn log_compat_daemon_reuse_once(target_build_id: &str) {
    let mut last = LOGGED_COMPAT_DAEMON_BUILD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if last.as_deref() != Some(target_build_id) {
        *last = Some(target_build_id.to_string());
        drop(last);
        crate::log::debug!(
            "running pleb binary was replaced on disk (client build_id={}, daemon build_id={}); reusing capability-compatible daemon without restarting",
            BUILD_ID,
            target_build_id
        );
    }
}

fn log_live_daemon_reuse_once(
    target_build_id: &str,
    active_requests: Option<usize>,
    uptime_secs: Option<u64>,
) {
    let mut last = LOGGED_COMPAT_DAEMON_BUILD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if last.as_deref() != Some(target_build_id) {
        *last = Some(target_build_id.to_string());
        drop(last);
        crate::log::debug!(
            "reusing active capability-compatible daemon owned by another live pleb binary (client build_id={}, daemon build_id={}, active_requests={:?}, uptime_secs={:?})",
            BUILD_ID,
            target_build_id,
            active_requests,
            uptime_secs
        );
    }
}

fn is_executable_regular_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
}

fn stat_executable_identity(path: &Path) -> Option<(PathBuf, FileIdentity)> {
    let canon = std::fs::canonicalize(path).ok()?;
    let meta = std::fs::metadata(&canon).ok()?;
    if !meta.is_file() || (meta.permissions().mode() & 0o111 == 0) {
        return None;
    }
    Some((
        canon,
        FileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        },
    ))
}

fn has_path_separator(path: &Path) -> bool {
    path.as_os_str().as_encoded_bytes().contains(&b'/')
}

fn absolutize_with_cwd(path: &Path, cwd: Option<&Path>) -> Option<PathBuf> {
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        Some(cwd?.join(path))
    }
}

fn find_executable_in(
    raw: &Path,
    cwd: Option<&Path>,
    path_var: Option<&OsStr>,
    mut accept: impl FnMut(&Path) -> bool,
) -> Option<PathBuf> {
    if raw.as_os_str().is_empty() {
        return None;
    }
    if has_path_separator(raw) {
        let abs = absolutize_with_cwd(raw, cwd)?;
        return (is_executable_regular_file(&abs) && accept(&abs)).then_some(abs);
    }
    for dir in std::env::split_paths(path_var?) {
        let candidate = if dir.as_os_str().is_empty() {
            cwd?.join(raw)
        } else if dir.is_absolute() {
            dir.join(raw)
        } else {
            cwd?.join(dir).join(raw)
        };
        if is_executable_regular_file(&candidate) && accept(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Resolves an executable invocation string the same way POSIX `execvp` / `Command::new` does,
/// preserving symlinks on the returned absolute path so symlink-based upgrades remain detectable:
/// - Paths containing `/` are absolutized relative to `cwd` (never searched on `PATH`).
/// - Bare names without `/` are searched on `PATH`, skipping non-executable regular files.
fn resolve_executable_invocation_path_in(
    raw: &Path,
    cwd: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Option<PathBuf> {
    find_executable_in(raw, cwd, path_var, |_| true)
}

/// Resolves `argv[0]` to an absolute invocation path (preserving symlinks) whose canonical
/// executable identity matches the running process's `exe_id`. For bare `argv[0]`, scans `PATH`
/// across executable candidates so an earlier non-executable shadowing file never discards the
/// real Homebrew/symlink invocation path.
fn resolve_argv0_matching_exe_in(
    arg0: &OsStr,
    exe_id: &FileIdentity,
    cwd: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Option<(PathBuf, PathBuf, FileIdentity)> {
    let mut matched = None;
    let abs = find_executable_in(Path::new(arg0), cwd, path_var, |candidate| {
        if let Some((canon, id)) = stat_executable_identity(candidate) {
            if id == *exe_id {
                matched = Some((canon, id));
                return true;
            }
        }
        false
    })?;
    let (canon, id) = matched?;
    Some((abs, canon, id))
}

/// Captures client startup identity, resolves an explicit `daemon_executable` override ONCE to an
/// absolute invocation path (preserving symlinks and resolving bare names through `PATH`), and
/// snapshots its canonical target and `(dev, ino)` so later replacement, removal, or `chdir`
/// cannot bypass staleness checks or cause validation and execution to observe different files.
pub(crate) fn prepare_override_executable(path: PathBuf) -> PathBuf {
    record_startup_executable_identity();
    if path.as_os_str().is_empty() {
        return path;
    }
    let cwd = std::env::current_dir().ok();
    let path_var = std::env::var_os("PATH");
    let map = override_snapshots();
    if let Some(abs) =
        resolve_executable_invocation_path_in(&path, cwd.as_deref(), path_var.as_deref())
    {
        let resolved = stat_executable_identity(&abs);
        map.lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(abs.clone())
            .or_insert(resolved);
        abs
    } else {
        // Keep failed bare-name PATH lookups distinct from `cwd/<name>` so they never collide.
        let key = if has_path_separator(&path) {
            absolutize_with_cwd(&path, cwd.as_deref()).unwrap_or(path)
        } else {
            path
        };
        map.lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.clone())
            .or_insert(None);
        key
    }
}

impl FileIdentity {
    pub(super) fn new(dev: u64, ino: u64) -> Self {
        Self { dev, ino }
    }
}

pub(super) fn stat_identity(path: &Path) -> Option<FileIdentity> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

fn capture_startup_exe() -> Option<StartupExeSnapshot> {
    let raw_exe = std::env::current_exe().ok()?;
    if raw_exe.to_str().is_some_and(|s| s.ends_with(" (deleted)")) {
        return None;
    }
    let exe_path = std::fs::canonicalize(&raw_exe).ok()?;
    let exe_id = stat_identity(&exe_path)?;
    let cwd = std::env::current_dir().ok();
    let path_var = std::env::var_os("PATH");
    let (argv0_path, argv0_resolved) = std::env::args_os()
        .next()
        .and_then(|arg0| {
            resolve_argv0_matching_exe_in(&arg0, &exe_id, cwd.as_deref(), path_var.as_deref())
        })
        .map(|(abs, canon, id)| (Some(abs), Some((canon, id))))
        .unwrap_or((None, None));
    let env_override = std::env::var_os("PLEB_DAEMON_EXECUTABLE")
        .filter(|p| !p.is_empty())
        .and_then(|raw| {
            let abs = resolve_executable_invocation_path_in(
                Path::new(&raw),
                cwd.as_deref(),
                path_var.as_deref(),
            )?;
            let (canon, id) = stat_executable_identity(&abs)?;
            Some((raw, abs, canon, id))
        });
    Some(StartupExeSnapshot {
        exe_path,
        exe_id,
        argv0_path,
        argv0_resolved,
        env_override,
    })
}

/// Captures the running executable's `(dev, ino)` and optional absolute `argv[0]` symlink target
/// at process startup so long-lived clients (such as `pleb mcp`) can detect when the on-disk
/// binary was replaced or upgraded before deciding whether to restart a shared daemon.
pub fn record_startup_executable_identity() {
    let _ = STARTUP_EXE.get_or_init(capture_startup_exe);
}

/// Returns the symlink-preserving absolute invocation path of the running `pleb` executable
/// (e.g. `/opt/homebrew/bin/pleb` instead of a versioned Cellar target), falling back to
/// `std::env::current_exe()` when `argv[0]` does not resolve to the same binary.
pub(crate) fn resolve_invocation_binary_path() -> anyhow::Result<PathBuf> {
    if let Some(snap) = STARTUP_EXE.get_or_init(capture_startup_exe) {
        if let Some(ref argv0) = snap.argv0_path {
            return Ok(argv0.clone());
        }
    }
    std::env::current_exe().context("failed to resolve current pleb executable")
}

/// An executable that has taken the place of the running one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplacementExecutable {
    pub(crate) path: PathBuf,
    identity: FileIdentity,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

/// Finds the binary a fresh launch of this process would now run, if it differs from the
/// running one. Follows the `argv[0]` symlink first, so a retargeted Homebrew link counts even
/// while the old Cellar binary is still installed.
pub(crate) fn replacement_executable() -> Option<ReplacementExecutable> {
    let snap = STARTUP_EXE.get_or_init(capture_startup_exe).as_ref()?;
    let path = snap
        .argv0_path
        .iter()
        .chain(std::iter::once(&snap.exe_path))
        .find(|path| is_executable_regular_file(path))?;
    let meta = std::fs::metadata(path).ok()?;
    let identity = FileIdentity::new(meta.dev(), meta.ino());
    (identity != snap.exe_id).then(|| ReplacementExecutable {
        path: path.clone(),
        identity,
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

fn snapshot_identity_status(
    snap: &StartupExeSnapshot,
    current_exe_now: Option<&Path>,
    exe_id_now: Option<&FileIdentity>,
    argv0_now: Option<&(PathBuf, FileIdentity)>,
) -> ExeIdentityStatus {
    if let Some(cur) = current_exe_now {
        if cur.to_str().is_some_and(|s| s.ends_with(" (deleted)")) {
            return ExeIdentityStatus::Stale;
        }
    } else {
        return ExeIdentityStatus::Stale;
    }
    if exe_id_now != Some(&snap.exe_id) {
        return ExeIdentityStatus::Stale;
    }
    if let Some((ref orig_canon, ref orig_id)) = snap.argv0_resolved {
        match argv0_now {
            Some((now_canon, now_id)) if now_canon == orig_canon && now_id == orig_id => {}
            _ => return ExeIdentityStatus::Stale,
        }
    }
    ExeIdentityStatus::Current
}

fn resolve_override_identity_status(
    self_status: ExeIdentityStatus,
    override_check: Option<ExeIdentityStatus>,
    env_orig: Option<&(OsString, PathBuf, PathBuf, FileIdentity)>,
    env_now: Option<Option<(OsString, PathBuf, PathBuf, FileIdentity)>>,
) -> ExeIdentityStatus {
    // The running client process's own identity is mandatory; neither a programmatic
    // override nor PLEB_DAEMON_EXECUTABLE may grant restart/spawn authority to a stale client.
    if self_status != ExeIdentityStatus::Current {
        return self_status;
    }
    if let Some(status) = override_check {
        return status;
    }
    match (env_orig, env_now) {
        (None, None) => ExeIdentityStatus::Current,
        (None, Some(_)) => ExeIdentityStatus::Unknown,
        (Some(_), None) => ExeIdentityStatus::Stale,
        (Some(orig), Some(Some(now))) if now == *orig => ExeIdentityStatus::Current,
        (Some(_), Some(_)) => ExeIdentityStatus::Stale,
    }
}

fn override_snapshots() -> &'static std::sync::Mutex<OverrideExeSnapshotMap> {
    OVERRIDE_EXE_SNAPSHOTS.get_or_init(|| std::sync::Mutex::new(Default::default()))
}

fn current_self_identity() -> (ExeIdentityStatus, Option<&'static StartupExeSnapshot>) {
    let Some(snap) = STARTUP_EXE.get_or_init(capture_startup_exe).as_ref() else {
        return (ExeIdentityStatus::Unknown, None);
    };
    let current_exe_now = std::env::current_exe().ok();
    let exe_id_now = stat_identity(&snap.exe_path);
    let argv0_now = snap
        .argv0_path
        .as_ref()
        .and_then(|p| stat_executable_identity(p));
    let status = snapshot_identity_status(
        snap,
        current_exe_now.as_deref(),
        exe_id_now.as_ref(),
        argv0_now.as_ref(),
    );
    (status, Some(snap))
}

async fn spawn_if_stopped(
    target: DaemonTarget<'_>,
    deadline: tokio::time::Instant,
) -> Result<bool> {
    let state_dir = target.state_dir.to_path_buf();
    let executable = target.daemon_executable.map(Path::to_path_buf);
    let idle_timeout = target.idle_timeout;
    let verbose = target.verbose;
    // Own the election through the fork and startup handshake, including
    // cancellation of the triggering RPC. Other callers retry the socket.
    tokio::task::spawn_blocking(move || {
        if daemon_lease_held(&state_dir)? {
            return Ok(false);
        }
        let Some(_election) = elect_launcher(&state_dir)? else {
            return Ok(false);
        };
        if daemon_lease_held(&state_dir)? || std::time::Instant::now() >= deadline.into_std() {
            return Ok(false);
        }
        spawn_detached_daemon(DaemonTarget {
            state_dir: &state_dir,
            daemon_executable: executable.as_deref(),
            idle_timeout,
            verbose,
        })?;
        let until = std::time::Instant::now() + Duration::from_secs(2);
        while !daemon_lease_held(&state_dir)? && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(4));
        }
        Ok(true)
    })
    .await?
}

fn validate_daemon_executable_identity(
    override_exe: Option<&Path>,
) -> (ExeIdentityStatus, Option<PathBuf>) {
    let (self_status, Some(snap)) = current_self_identity() else {
        return (ExeIdentityStatus::Unknown, None);
    };
    if self_status != ExeIdentityStatus::Current {
        return (self_status, None);
    }
    let cwd = std::env::current_dir().ok();
    let path_var = std::env::var_os("PATH");
    if let Some(raw) = override_exe.filter(|p| !p.as_os_str().is_empty()) {
        let map = override_snapshots();
        if !raw.is_absolute()
            && !has_path_separator(raw)
            && matches!(
                map.lock().unwrap_or_else(|e| e.into_inner()).get(raw),
                Some(None)
            )
        {
            return (ExeIdentityStatus::Stale, None);
        }
        let abs = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            let Some(r) =
                resolve_executable_invocation_path_in(raw, cwd.as_deref(), path_var.as_deref())
            else {
                return (ExeIdentityStatus::Stale, None);
            };
            r
        };
        let orig = map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(abs.clone())
            .or_insert_with(|| stat_executable_identity(&abs))
            .clone();
        let Some((orig_canon, orig_id)) = orig else {
            return (ExeIdentityStatus::Stale, None);
        };
        return match stat_executable_identity(&abs) {
            Some((c, id)) if c == orig_canon && id == orig_id => {
                (ExeIdentityStatus::Current, Some(abs))
            }
            _ => (ExeIdentityStatus::Stale, None),
        };
    }
    let env_now = std::env::var_os("PLEB_DAEMON_EXECUTABLE")
        .filter(|p| !p.is_empty())
        .map(|raw| {
            let abs = match snap.env_override {
                Some((ref orig_raw, ref orig_abs, _, _)) if raw == *orig_raw => orig_abs.clone(),
                Some(_) => return None,
                None => resolve_executable_invocation_path_in(
                    Path::new(&raw),
                    cwd.as_deref(),
                    path_var.as_deref(),
                )?,
            };
            let (canon, id) = stat_executable_identity(&abs)?;
            Some((raw, abs, canon, id))
        });
    let status =
        resolve_override_identity_status(self_status, None, snap.env_override.as_ref(), env_now);
    let path = (status == ExeIdentityStatus::Current)
        .then(|| snap.env_override.as_ref().map(|(_, abs, _, _)| abs.clone()))
        .flatten();
    (status, path)
}

fn exe_identity_status(override_exe: Option<&Path>) -> ExeIdentityStatus {
    validate_daemon_executable_identity(override_exe).0
}

/// Checks whether the current daemon process's own executable on disk is still
/// unchanged since startup (ignoring client-side `PLEB_DAEMON_EXECUTABLE` overrides).
pub(super) fn daemon_self_exe_is_current() -> bool {
    current_self_identity().0 == ExeIdentityStatus::Current
}

/// Returns `true` when two distinct, live binaries share one `state_dir` and the
/// running daemon is capability-compatible and either actively serving requests
/// or freshly started, so reusing it avoids dual-binary `rpc_shutdown` ping-pong
/// and 5s drain aborts without ever blocking in-place upgrades (`daemon_exe_current == Some(false)`).
fn should_reuse_live_compatible_daemon(
    req: &DaemonRequest,
    hdr: &DaemonResponseHeader,
    pre_exec_mismatch: bool,
) -> bool {
    pre_exec_mismatch
        && daemon_capabilities_compatible(req, hdr)
        && hdr.daemon_exe_current == Some(true)
        && (hdr.active_requests.unwrap_or(0) > 0
            || hdr
                .uptime_secs
                .is_some_and(|uptime| uptime < LIVE_DAEMON_HANDOFF_GRACE_SECS))
}

fn daemon_protocol_mismatch_error(msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(TransportError::new(
        TransportErrorKind::ProtocolMismatch,
        msg.into(),
    ))
}

fn daemon_capabilities_compatible(req: &DaemonRequest, hdr: &DaemonResponseHeader) -> bool {
    if hdr.protocol_version != PROTOCOL_VERSION {
        return false;
    }
    match req {
        DaemonRequest::HttpGet { .. } => {
            hdr.checks_named_host && hdr.cronet_enabled == Some(cfg!(feature = "cronet"))
        }
        DaemonRequest::CefRender { .. } => {
            hdr.cef_policy_revision.as_deref()
                == Some(crate::transport::cef::EXPECTED_POLICY_REVISION)
        }
        DaemonRequest::SearchHttp { .. } => hdr.search_single_dispatch,
        DaemonRequest::Ping
        | DaemonRequest::Shutdown { .. }
        | DaemonRequest::DigestLookup { .. }
        | DaemonRequest::DigestStore { .. } => false,
    }
}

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
    // The legacy boolean is conservative. Callers needing authority to
    // launch or clear must obtain a checked lease instead.
    daemon_lease_held(state_dir).unwrap_or(true)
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
    daemon_stop_inner(state_dir, None).await
}

async fn daemon_stop_if_build(state_dir: &Path, expected_build_id: &str) -> Result<bool> {
    daemon_stop_inner(state_dir, Some(expected_build_id.to_string())).await
}

async fn daemon_stop_inner(state_dir: &Path, expected_build_id: Option<String>) -> Result<bool> {
    stop_legacy_cef_daemon(state_dir).await;
    let sock = socket_path(state_dir);
    let is_conditional = expected_build_id.is_some();
    let req = DaemonRequest::Shutdown { expected_build_id };
    match try_send_once(&sock, &req, Duration::from_secs(3), 0).await {
        Ok((hdr, _)) => {
            if !hdr.ok {
                if is_conditional
                    && hdr.version_rejected_before_exec
                    && hdr.error_kind == Some(TransportErrorKind::ProtocolMismatch)
                {
                    return Ok(false);
                }
                return Err(map_daemon_error(&hdr, "daemon refused shutdown", false));
            }
            if !wait_for_daemon_exit(state_dir, &sock).await {
                bail!(
                    "daemon at {} did not release its lock and remove its socket after shutdown",
                    state_dir.display()
                );
            }
            Ok(true)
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

/// Owned daemon RPC client implementing `transport`'s remote HTTP and CEF traits.
#[derive(Debug, Clone)]
pub struct DaemonClient {
    state_dir: PathBuf,
    proxy: Option<String>,
    idle_timeout: Duration,
    verbose: bool,
    daemon_executable: Option<PathBuf>,
}

impl DaemonClient {
    pub fn new(
        state_dir: PathBuf,
        proxy: Option<String>,
        idle_timeout: Duration,
        verbose: bool,
    ) -> Self {
        record_startup_executable_identity();
        Self {
            state_dir,
            proxy,
            idle_timeout,
            verbose,
            daemon_executable: None,
        }
    }

    pub fn with_daemon_executable(mut self, daemon_executable: Option<PathBuf>) -> Self {
        self.daemon_executable = daemon_executable.map(prepare_override_executable);
        self
    }

    pub fn into_transport_client(self, timeout: Duration) -> TransportClient {
        let proxied = self.proxy.as_deref().is_some_and(|s| !s.trim().is_empty());
        TransportClient::new_remote(std::sync::Arc::new(self), timeout, proxied)
    }

    fn target(&self) -> DaemonTarget<'_> {
        DaemonTarget {
            state_dir: &self.state_dir,
            idle_timeout: self.idle_timeout,
            verbose: self.verbose,
            daemon_executable: self.daemon_executable.as_deref(),
        }
    }
}

impl RemoteHttpExecutor for DaemonClient {
    fn http_get<'a>(
        &'a self,
        req: RemoteHttpGetRequest<'a>,
    ) -> TransportFuture<'a, Result<HttpResponse>> {
        Box::pin(
            async move { daemon_http_get_inner(self.target(), self.proxy.as_deref(), req).await },
        )
    }
}

impl RemoteCefExecutor for DaemonClient {
    fn render<'a>(
        &'a self,
        req: RemoteCefRenderRequest<'a>,
    ) -> TransportFuture<'a, Result<CefRenderResult>> {
        Box::pin(async move {
            daemon_cef_render_with_executable(
                self.target(),
                req.proxy,
                req.timeout,
                req.url,
                req.opts,
            )
            .await
        })
    }
}

pub async fn daemon_http_get(
    state_dir: &Path,
    proxy: Option<&str>,
    timeout: Duration,
    max_body_bytes: usize,
    idle_timeout: Duration,
    verbose: bool,
    url: &str,
) -> Result<HttpResponse> {
    let target = DaemonTarget {
        state_dir,
        idle_timeout,
        verbose,
        daemon_executable: None,
    };
    daemon_http_get_with_executable(target, proxy, timeout, max_body_bytes, url).await
}

pub async fn daemon_http_get_with_executable(
    target: DaemonTarget<'_>,
    proxy: Option<&str>,
    timeout: Duration,
    max_body_bytes: usize,
    url: &str,
) -> Result<HttpResponse> {
    let opts = RequestHeaderOptions::default();
    let req = RemoteHttpGetRequest {
        url,
        timeout,
        max_body_bytes,
        opts: &opts,
    };
    daemon_http_get_inner(target, proxy, req).await
}

async fn daemon_http_get_inner(
    target: DaemonTarget<'_>,
    proxy: Option<&str>,
    request: RemoteHttpGetRequest<'_>,
) -> Result<HttpResponse> {
    let opts = request.opts;
    let req = DaemonRequest::HttpGet {
        url: request.url.to_string(),
        proxy: proxy.map(str::to_string),
        timeout_ms: request.timeout.as_millis().min(u128::from(u64::MAX)) as u64,
        max_body_bytes: request.max_body_bytes,
        accept_markdown: opts.accept_markdown,
        referer: opts.referer.clone(),
        subresource_dest: opts.subresource_dest,
        web_bot_auth: opts.web_bot_auth.clone(),
        disable_redirects: opts.disable_redirects,
        if_none_match: opts.if_none_match.clone(),
        if_modified_since: opts.if_modified_since.clone(),
        stateless_anonymous: opts.stateless_anonymous,
        named_host: opts.named_host.clone(),
        pdf_max_body_bytes: opts.pdf_max_body_bytes,
        product_user_agent: opts.product_user_agent,
        expected_protocol_version: Some(PROTOCOL_VERSION),
        expected_build_id: Some(BUILD_ID.to_string()),
    };
    let limit = request
        .max_body_bytes
        .max(opts.pdf_max_body_bytes.unwrap_or(0));
    let (mut hdr, body) = send_daemon_rpc(
        &target.call(&[], request.timeout, limit, &AtomicBool::new(false)),
        req,
    )
    .await?;

    if hdr.ok {
        let (status, final_url) = hdr.take_document_identity(request.url)?;
        Ok(HttpResponse {
            status,
            final_url,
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
        DaemonTarget {
            state_dir,
            idle_timeout,
            verbose,
            daemon_executable: None,
        },
        proxy,
        timeout,
        url,
        opts,
    )
    .await
}

pub async fn daemon_cef_render_with_executable(
    target: DaemonTarget<'_>,
    proxy: Option<&str>,
    timeout: Duration,
    url: &str,
    opts: &CefRenderOptions,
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
    let limit = crate::transport::cef::MAX_HTML_BYTES
        + crate::transport::reveal::MAX_TOTAL_REVEAL_META_BYTES;
    let (mut hdr, mut body) = send_daemon_rpc(
        &target.call(&[], timeout, limit, &AtomicBool::new(false)),
        req,
    )
    .await?;

    if hdr.ok {
        let (status_code, final_url) = hdr.take_document_identity(url)?;
        let split = body.len() - hdr.meta_bytes;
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
        body.truncate(split);
        let html = String::from_utf8(body)
            .map_err(|_| daemon_protocol_mismatch_error("daemon CEF HTML was not valid UTF-8"))?;
        let mut cache_custody = hdr.cef_cache_custody.unwrap_or_default();
        cache_custody.enforce_bounds();
        Ok(CefRenderResult {
            html,
            final_url,
            status_code,
            diagnostic_headers: hdr.diagnostics,
            capture_meta,
            cache_custody,
        })
    } else {
        Err(map_daemon_error(&hdr, "daemon CEF render failed", true))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DaemonSearchHttpResponse {
    pub status_code: u16,
    pub content_type: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug)]
pub(crate) struct DaemonSearchHttpError {
    pub unsent: bool,
    pub status_code: Option<u16>,
    pub error: anyhow::Error,
}

pub(crate) async fn daemon_search_http(
    target: DaemonTarget<'_>,
    request: SearchRequest<'_>,
) -> std::result::Result<DaemonSearchHttpResponse, DaemonSearchHttpError> {
    let req = DaemonRequest::SearchHttp {
        method: request.method.to_string(),
        url: request.url.to_string(),
        headers: request.headers,
        body_bytes: request.body.len(),
        timeout_ms: request.timeout.as_millis().min(u128::from(u64::MAX)) as u64,
        max_body_bytes: request.max_body_bytes,
        expected_protocol_version: Some(PROTOCOL_VERSION),
        expected_build_id: Some(BUILD_ID.to_string()),
    };
    let call = target.call(
        &request.body,
        request.timeout,
        request.max_body_bytes,
        request.transmitted,
    );
    let (hdr, resp_body) =
        send_daemon_rpc(&call, req)
            .await
            .map_err(|error| DaemonSearchHttpError {
                unsent: !call.transmitted.load(Ordering::Relaxed),
                status_code: None,
                error,
            })?;
    if hdr.ok {
        let status_code = hdr
            .status_code
            .filter(|s| (100..=599).contains(s))
            .ok_or_else(|| DaemonSearchHttpError {
                unsent: false,
                status_code: None,
                error: daemon_protocol_mismatch_error(
                    "daemon search response missing valid status",
                ),
            })?;
        Ok(DaemonSearchHttpResponse {
            status_code,
            content_type: hdr.content_type,
            headers: hdr.response_headers,
            body: resp_body,
        })
    } else {
        Err(DaemonSearchHttpError {
            unsent: hdr.search_unsent || hdr.version_rejected_before_exec,
            status_code: hdr.status_code,
            error: map_daemon_error(&hdr, "daemon search HTTP request failed", false),
        })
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
    if !crate::sha256_hex(&combined).eq_ignore_ascii_case(sha256) {
        return None;
    }
    Some((combined, meta))
}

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
    let _ = try_send_once_with_payload(
        &sock,
        &req,
        body,
        &meta_json,
        Duration::from_secs(2),
        0,
        None,
    )
    .await;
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

impl<'a> DaemonTarget<'a> {
    fn call(
        self,
        payload: &'a [u8],
        timeout: Duration,
        max_body_bytes: usize,
        transmitted: &'a AtomicBool,
    ) -> RpcCall<'a> {
        RpcCall {
            restart: self,
            payload,
            deadline: tokio::time::Instant::now()
                .checked_add(timeout)
                .unwrap_or_else(tokio::time::Instant::now),
            transmitted,
            max_body_bytes,
        }
    }
}

struct RpcCall<'a> {
    restart: DaemonTarget<'a>,
    payload: &'a [u8],
    deadline: tokio::time::Instant,
    max_body_bytes: usize,
    // Set before writing. Only a pre-execution refusal can clear the flag.
    transmitted: &'a AtomicBool,
}

impl RpcCall<'_> {
    async fn attempt(
        &self,
        socket: &Path,
        request: &mut DaemonRequest,
    ) -> Result<(DaemonResponseHeader, Vec<u8>)> {
        let remaining = self
            .deadline
            .saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(TransportError::new(
                TransportErrorKind::Timeout,
                "daemon request deadline expired",
            )
            .into());
        }
        match request {
            DaemonRequest::HttpGet { timeout_ms, .. }
            | DaemonRequest::CefRender { timeout_ms, .. }
            | DaemonRequest::SearchHttp { timeout_ms, .. } => {
                *timeout_ms = (*timeout_ms).min(remaining.as_millis().max(1) as u64);
            }
            _ => {}
        }
        try_send_once_with_payload(
            socket,
            request,
            self.payload,
            &[],
            remaining,
            self.max_body_bytes,
            Some(self.transmitted),
        )
        .await
    }
}

fn require_daemon_build(
    hdr: DaemonResponseHeader,
    body: Vec<u8>,
    expected_build_id: &str,
    context: &str,
) -> Result<(DaemonResponseHeader, Vec<u8>)> {
    if hdr.protocol_version == PROTOCOL_VERSION && hdr.build_id == expected_build_id {
        return Ok((hdr, body));
    }
    Err(daemon_protocol_mismatch_error(format!(
        "{context} (got v{}/{}, expected v{}/{})",
        hdr.protocol_version, hdr.build_id, PROTOCOL_VERSION, expected_build_id
    )))
}

async fn send_daemon_rpc(
    call: &RpcCall<'_>,
    req: DaemonRequest,
) -> Result<(DaemonResponseHeader, Vec<u8>)> {
    let cef = matches!(req, DaemonRequest::CefRender { .. });
    tokio::time::timeout_at(call.deadline, execute_rpc(call, req))
        .await
        .map_err(|_| {
            let message = "daemon request deadline expired";
            if cef {
                anyhow::Error::new(CefTimeoutError(message.into()))
            } else {
                anyhow::Error::new(TransportError::new(TransportErrorKind::Timeout, message))
            }
        })?
}

async fn execute_rpc(
    call: &RpcCall<'_>,
    mut req: DaemonRequest,
) -> Result<(DaemonResponseHeader, Vec<u8>)> {
    let restart = call.restart;
    let sock = socket_path(restart.state_dir);
    let (hdr, body) = match call.attempt(&sock, &mut req).await {
        Ok(res) => res,
        Err(err) if is_retryable_pre_response_error(&err) => {
            let spawned =
                is_connect_missing_error(&err) && spawn_if_stopped(restart, call.deadline).await?;
            send_with_start_retry_with_payload(&sock, &mut req, call, true, spawned).await?
        }
        Err(err) => return Err(err),
    };

    if hdr.protocol_version == PROTOCOL_VERSION && hdr.build_id == BUILD_ID {
        return Ok((hdr, body));
    }
    let pre_exec_mismatch = !hdr.ok
        && hdr.version_rejected_before_exec
        && hdr.error_kind == Some(TransportErrorKind::ProtocolMismatch);
    if pre_exec_mismatch {
        call.transmitted.store(false, Ordering::Relaxed);
    }
    let identity = exe_identity_status(restart.daemon_executable);
    if identity != ExeIdentityStatus::Current {
        // Never shut down a live shared daemon when this client's executable was replaced
        // or cannot be verified; only reuse a pre-exec-rejected capability-compatible daemon.
        if pre_exec_mismatch && daemon_capabilities_compatible(&req, &hdr) {
            let target_build_id = hdr.build_id.clone();
            req.set_expected_build_id(Some(target_build_id.clone()));
            log_compat_daemon_reuse_once(&target_build_id);
            let (ch, cb) =
                send_with_start_retry_with_payload(&sock, &mut req, call, true, false).await?;
            return require_daemon_build(
                ch,
                cb,
                &target_build_id,
                "running pleb binary was replaced on disk and active daemon changed during request; retry the call, and if it still fails restart this MCP or client session to use the updated pleb binary",
            );
        }
        let reason = if identity == ExeIdentityStatus::Stale {
            "running pleb binary was replaced on disk"
        } else {
            "running pleb executable identity could not be verified"
        };
        return Err(daemon_protocol_mismatch_error(format!(
            "{reason} and active daemon (v{}/{}, cef_policy={:?}, cronet={:?}) is incompatible with this session (v{}/{}); restart this MCP or client session to use the updated pleb binary",
            hdr.protocol_version,
            hdr.build_id,
            hdr.cef_policy_revision,
            hdr.cronet_enabled,
            PROTOCOL_VERSION,
            BUILD_ID
        )));
    }

    if should_reuse_live_compatible_daemon(&req, &hdr, pre_exec_mismatch) {
        let target_build_id = hdr.build_id.clone();
        req.set_expected_build_id(Some(target_build_id.clone()));
        log_live_daemon_reuse_once(&target_build_id, hdr.active_requests, hdr.uptime_secs);
        match call.attempt(&sock, &mut req).await {
            Ok((ch, cb)) => {
                if ch.protocol_version == PROTOCOL_VERSION && ch.build_id == target_build_id {
                    return Ok((ch, cb));
                }
                if !ch.ok
                    && ch.version_rejected_before_exec
                    && ch.error_kind == Some(TransportErrorKind::ProtocolMismatch)
                    && ch.protocol_version == PROTOCOL_VERSION
                    && ch.build_id == BUILD_ID
                {
                    call.transmitted.store(false, Ordering::Relaxed);
                    req.set_expected_build_id(Some(BUILD_ID.to_string()));
                    let (oh, ob) =
                        send_with_start_retry_with_payload(&sock, &mut req, call, true, false)
                            .await?;
                    return require_daemon_build(
                        oh,
                        ob,
                        BUILD_ID,
                        "shared daemon changed build during handoff; retry the request",
                    );
                }
                return require_daemon_build(
                    ch,
                    cb,
                    &target_build_id,
                    "shared daemon changed build during compatible reuse; retry the request",
                );
            }
            Err(err) if is_retryable_pre_response_error(&err) => {
                req.set_expected_build_id(Some(BUILD_ID.to_string()));
            }
            Err(err) => return Err(err),
        }
    }

    // Conditional shutdown: never interrupt a concurrent upgrade by another client.
    let _ = daemon_stop_if_build(restart.state_dir, &hdr.build_id).await;
    if !pre_exec_mismatch {
        if (hdr.ok && daemon_capabilities_compatible(&req, &hdr))
            || (!hdr.ok && hdr.protocol_version == PROTOCOL_VERSION)
        {
            return Ok((hdr, body));
        }
        return Err(daemon_protocol_mismatch_error(format!(
            "stale daemon (v{}/{}, cef_policy={:?}, cronet={:?}) executed request without pre-execution version check (expected v{}/{}); stale daemon was stopped or replaced—retry the request",
            hdr.protocol_version,
            hdr.build_id,
            hdr.cef_policy_revision,
            hdr.cronet_enabled,
            PROTOCOL_VERSION,
            BUILD_ID
        )));
    }
    let spawned_now = spawn_if_stopped(restart, call.deadline).await?;
    let (rh, rb) =
        send_with_start_retry_with_payload(&sock, &mut req, call, true, spawned_now).await?;
    require_daemon_build(rh, rb, BUILD_ID, "daemon version mismatch after restart")
}

/// Target daemon socket and spawn configuration for a single RPC call.
#[derive(Debug, Clone, Copy)]
pub struct DaemonTarget<'a> {
    pub state_dir: &'a Path,
    pub idle_timeout: Duration,
    pub verbose: bool,
    pub daemon_executable: Option<&'a Path>,
}

const RESPAWN_THROTTLE: Duration = Duration::from_millis(250);

async fn send_with_start_retry_with_payload(
    sock: &Path,
    req: &mut DaemonRequest,
    call: &RpcCall<'_>,
    allow_restart: bool,
    initially_spawned: bool,
) -> Result<(DaemonResponseHeader, Vec<u8>)> {
    let started = tokio::time::Instant::now();
    let deadline = started + DAEMON_START_TIMEOUT;
    let mut last_spawn = initially_spawned.then_some(started);
    loop {
        match call.attempt(sock, req).await {
            Ok(res) => return Ok(res),
            Err(err) if is_retryable_pre_response_error(&err) => {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    return Err(err).with_context(|| {
                        format!("timed out connecting to daemon socket {}", sock.display())
                    });
                }
                if allow_restart
                    && is_connect_missing_error(&err)
                    && last_spawn
                        .is_none_or(|t| now.saturating_duration_since(t) >= RESPAWN_THROTTLE)
                {
                    let _ = spawn_if_stopped(call.restart, call.deadline).await?;
                    last_spawn = Some(tokio::time::Instant::now());
                }
                // A new daemon usually listens within 20 to 40 ms.
                let pause = if started.elapsed() < Duration::from_millis(100) {
                    2
                } else {
                    25
                };
                tokio::time::sleep(Duration::from_millis(pause)).await;
            }
            Err(err) => return Err(err),
        }
    }
}

pub fn resolve_daemon_executable(override_exe: Option<&Path>) -> Result<PathBuf> {
    let (status, validated_override) = validate_daemon_executable_identity(override_exe);
    match status {
        ExeIdentityStatus::Current => {}
        ExeIdentityStatus::Stale => {
            return Err(daemon_protocol_mismatch_error(
                "running pleb binary was replaced on disk; retry the call, and if it still fails restart this MCP or client session to use the updated pleb binary",
            ));
        }
        ExeIdentityStatus::Unknown => {
            return Err(daemon_protocol_mismatch_error(
                "running pleb executable identity could not be verified; restart this MCP or client session to use the updated pleb binary",
            ));
        }
    }
    if let Some(validated_abs) = validated_override {
        return Ok(validated_abs);
    }
    let exe = std::env::current_exe().context("failed to resolve current executable")?;
    if !exe.exists() || exe.to_str().is_some_and(|s| s.ends_with(" (deleted)")) {
        return Err(daemon_protocol_mismatch_error(format!(
            "running pleb binary ({}) was removed or replaced on disk; retry the call, and if it still fails restart this MCP or client session to use the updated pleb binary",
            exe.display()
        )));
    }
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

fn spawn_detached_daemon(target: DaemonTarget<'_>) -> Result<()> {
    let exe = resolve_daemon_executable(target.daemon_executable)?;
    ensure_private_dir(target.state_dir)?;
    let idle_secs = target.idle_timeout.as_secs().max(1).to_string();

    let lp = log_path(target.state_dir);
    rotate_daemon_log_if_oversized(&lp, MAX_DAEMON_LOG_BYTES)?;
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lp)
        .context("failed to open daemon.log")?;
    {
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
    crate::transport::child::ChildRole::Daemon.configure(&mut cmd);
    cmd.env("PLEB_HOME", target.state_dir);
    cmd.arg("--state-dir")
        .arg(target.state_dir)
        .arg("daemon")
        .arg("run")
        .arg("--daemon-idle-timeout")
        .arg(&idle_secs)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));

    if target.verbose {
        cmd.arg("--verbose");
    }

    // Double-fork inside `pre_exec` so the daemon is detached in a new session
    // and reparented to PID 1 (or the nearest subreaper) immediately, leaving
    // zero unreaped children or reaper threads across MCP `execve` upgrades.
    // SAFETY: `setsid`, `fork`, and `_exit` are async-signal-safe POSIX calls.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            let pid = libc::fork();
            if pid < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if pid > 0 {
                libc::_exit(0);
            }
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .context("failed to spawn detached transport daemon")?;
    let status = child.wait().context("failed to reap daemon launcher")?;
    if !status.success() {
        bail!("daemon launcher exited unsuccessfully");
    }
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
    try_send_once_with_payload(sock_path, req, &[], &[], timeout, max_body_bytes, None).await
}

async fn try_send_once_with_payload(
    sock_path: &Path,
    req: &DaemonRequest,
    payload_a: &[u8],
    payload_b: &[u8],
    timeout: Duration,
    max_body_bytes: usize,
    transmitted: Option<&AtomicBool>,
) -> Result<(DaemonResponseHeader, Vec<u8>)> {
    let fut = async {
        let expected_uid = unsafe { libc::geteuid() };
        {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            let meta = std::fs::symlink_metadata(sock_path)?;
            if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
                bail!(
                    "refusing to connect to non-socket daemon path {}",
                    sock_path.display()
                );
            }
            if meta.uid() != expected_uid {
                bail!("refusing to connect to daemon socket owned by uid {} (expected {expected_uid})", meta.uid());
            }
        }
        let stream = UnixStream::connect(sock_path).await?;
        let cred = stream
            .peer_cred()
            .context("failed to verify daemon peer credentials")?;
        if cred.uid() != expected_uid {
            bail!(
                "refusing daemon response from uid {} (expected {expected_uid})",
                cred.uid()
            );
        }
        let (read_half, mut write_half) = stream.into_split();

        let mut encoded = serde_json::to_string(req)?;
        encoded.push('\n');
        if encoded.len() > super::protocol::MAX_HEADER_LINE_BYTES {
            return Err(daemon_protocol_mismatch_error(
                "daemon request exceeds header limit",
            ));
        }
        let replay_allowed = req.permits_replay();
        let map_post_write_err = |err: anyhow::Error| -> anyhow::Error {
            if replay_allowed {
                return err;
            }
            if let Some(io_err) = err.downcast_ref::<std::io::Error>() {
                return anyhow::Error::new(
                    TransportError::new(
                        TransportErrorKind::Network,
                        format!(
                            "daemon connection failed after request transmission started (provider request not retried): {io_err}"
                        ),
                    )
                    .with_retryable(false),
                );
            }
            err
        };
        if let Some(transmitted) = transmitted {
            transmitted.store(true, Ordering::Relaxed);
        }
        for part in [encoded.as_bytes(), payload_a, payload_b] {
            if !part.is_empty() {
                write_half
                    .write_all(part)
                    .await
                    .map_err(|err| map_post_write_err(err.into()))?;
            }
        }
        write_half
            .flush()
            .await
            .map_err(|err| map_post_write_err(err.into()))?;

        let mut reader = BufReader::new(read_half);
        let res = read_frame_for(&mut reader, max_body_bytes, Some(req))
            .await
            .map_err(map_post_write_err)?;
        drop(write_half);
        Ok::<(DaemonResponseHeader, Vec<u8>), anyhow::Error>(res)
    };

    tokio::time::timeout(timeout, fut).await.map_err(|_| {
        let msg = format!("daemon request timed out after {:?}", timeout);
        if matches!(req, DaemonRequest::CefRender { .. }) {
            anyhow::Error::new(CefTimeoutError(msg))
        } else {
            anyhow::Error::new(TransportError::new(TransportErrorKind::Timeout, msg))
        }
    })?
}

fn is_io_kind_match(err: &anyhow::Error, match_fn: fn(std::io::ErrorKind) -> bool) -> bool {
    err.downcast_ref::<std::io::Error>()
        .is_some_and(|e| match_fn(e.kind()))
}

fn is_connect_missing_error(err: &anyhow::Error) -> bool {
    is_io_kind_match(err, |k| {
        matches!(
            k,
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
        )
    })
}

fn is_retryable_pre_response_error(err: &anyhow::Error) -> bool {
    is_io_kind_match(err, |k| {
        matches!(
            k,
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
    use crate::daemon::lock_path;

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

    #[test]
    fn executable_staleness_detects_inode_replace_deleted_linux_and_symlink_retarget() {
        let orig_path = PathBuf::from("/opt/homebrew/Cellar/pleb/1.0.0/bin/pleb");
        let orig_id = FileIdentity { dev: 1, ino: 100 };
        let snap = StartupExeSnapshot {
            exe_path: orig_path.clone(),
            exe_id: orig_id.clone(),
            argv0_path: Some(PathBuf::from("/opt/homebrew/bin/pleb")),
            argv0_resolved: Some((orig_path.clone(), orig_id.clone())),
            env_override: None,
        };

        // Unchanged executable and symlink target -> Current.
        assert_eq!(
            snapshot_identity_status(
                &snap,
                Some(&orig_path),
                Some(&orig_id),
                Some(&(orig_path.clone(), orig_id.clone())),
            ),
            ExeIdentityStatus::Current
        );

        // In-place replacement (cargo install) changes inode -> Stale.
        let new_id = FileIdentity { dev: 1, ino: 200 };
        assert_eq!(
            snapshot_identity_status(
                &snap,
                Some(&orig_path),
                Some(&new_id),
                Some(&(orig_path.clone(), new_id.clone())),
            ),
            ExeIdentityStatus::Stale
        );

        // Unlinked executable on Linux (" (deleted)") -> Stale.
        let deleted = PathBuf::from("/usr/local/bin/pleb (deleted)");
        assert_eq!(
            snapshot_identity_status(
                &snap,
                Some(&deleted),
                Some(&orig_id),
                Some(&(orig_path.clone(), orig_id.clone())),
            ),
            ExeIdentityStatus::Stale
        );

        // Homebrew symlink retargeted to new Cellar version while old Cellar binary stays on disk -> Stale.
        let new_cellar = PathBuf::from("/opt/homebrew/Cellar/pleb/1.0.1/bin/pleb");
        assert_eq!(
            snapshot_identity_status(
                &snap,
                Some(&orig_path),
                Some(&orig_id),
                Some(&(new_cellar, new_id)),
            ),
            ExeIdentityStatus::Stale
        );
    }

    #[test]
    fn daemon_capabilities_enforce_cef_policy_and_cronet_parity() {
        let http_req = DaemonRequest::HttpGet {
            url: "https://example.com".into(),
            proxy: None,
            timeout_ms: 5_000,
            max_body_bytes: 1024,
            accept_markdown: false,
            referer: None,
            subresource_dest: None,
            web_bot_auth: None,
            disable_redirects: false,
            if_none_match: None,
            if_modified_since: None,
            stateless_anonymous: false,
            named_host: None,
            pdf_max_body_bytes: None,
            product_user_agent: false,
            expected_protocol_version: Some(PROTOCOL_VERSION),
            expected_build_id: Some("old".into()),
        };
        let cef_req = DaemonRequest::CefRender {
            url: "https://example.com".into(),
            wait_for_selector: None,
            proxy: None,
            timeout_ms: 5_000,
            reveal: crate::extract::RevealPolicy::None,
            scroll_steps: 0,
            expected_protocol_version: Some(PROTOCOL_VERSION),
            expected_build_id: Some("old".into()),
        };

        let matching = DaemonResponseHeader::ok_empty();
        assert!(daemon_capabilities_compatible(&http_req, &matching));
        assert!(daemon_capabilities_compatible(&cef_req, &matching));

        // Legacy rc.6 daemon omits cef_policy_revision and cronet_enabled -> incompatible!
        let mut legacy = DaemonResponseHeader::ok_empty();
        legacy.cef_policy_revision = None;
        legacy.cronet_enabled = None;
        assert!(!daemon_capabilities_compatible(&http_req, &legacy));
        assert!(!daemon_capabilities_compatible(&cef_req, &legacy));

        // Different Cronet build feature -> HTTP incompatible.
        let mut diff_cronet = DaemonResponseHeader::ok_empty();
        diff_cronet.cronet_enabled = Some(!cfg!(feature = "cronet"));
        assert!(!daemon_capabilities_compatible(&http_req, &diff_cronet));

        // A daemon that follows redirects by host name alone -> HTTP incompatible.
        let mut unchecked_names = DaemonResponseHeader::ok_empty();
        unchecked_names.checks_named_host = false;
        assert!(!daemon_capabilities_compatible(&http_req, &unchecked_names));

        // Different CEF policy revision -> CEF incompatible.
        let mut diff_policy = DaemonResponseHeader::ok_empty();
        diff_policy.cef_policy_revision = Some("egress-v0".into());
        assert!(!daemon_capabilities_compatible(&cef_req, &diff_policy));
    }

    #[test]
    fn live_compatible_daemon_reuse_prevents_dual_binary_ping_pong_without_blocking_upgrades() {
        let http_req = DaemonRequest::HttpGet {
            url: "https://example.com".into(),
            proxy: None,
            timeout_ms: 5_000,
            max_body_bytes: 1024,
            accept_markdown: false,
            referer: None,
            subresource_dest: None,
            web_bot_auth: None,
            disable_redirects: false,
            if_none_match: None,
            if_modified_since: None,
            stateless_anonymous: false,
            named_host: None,
            pdf_max_body_bytes: None,
            product_user_agent: false,
            expected_protocol_version: Some(PROTOCOL_VERSION),
            expected_build_id: Some("client-build".into()),
        };

        let mut live_busy = DaemonResponseHeader::version_mismatch("daemon version mismatch");
        live_busy.build_id = "other-live-build".into();
        live_busy.daemon_exe_current = Some(true);
        live_busy.active_requests = Some(1);
        live_busy.uptime_secs = Some(120);
        assert!(should_reuse_live_compatible_daemon(
            &http_req, &live_busy, true
        ));
        // Post-exec mismatches must never trigger reuse.
        assert!(!should_reuse_live_compatible_daemon(
            &http_req, &live_busy, false
        ));

        // Fresh idle live daemon (< grace window) is reused to stop sequential ping-pong.
        let mut live_fresh_idle = DaemonResponseHeader::version_mismatch("daemon version mismatch");
        live_fresh_idle.build_id = "other-live-build".into();
        live_fresh_idle.daemon_exe_current = Some(true);
        live_fresh_idle.active_requests = Some(0);
        live_fresh_idle.uptime_secs = Some(LIVE_DAEMON_HANDOFF_GRACE_SECS - 1);
        assert!(should_reuse_live_compatible_daemon(
            &http_req,
            &live_fresh_idle,
            true
        ));

        // Idle live daemon past the grace window allows a clean one-way handoff.
        let mut live_idle_aged = DaemonResponseHeader::version_mismatch("daemon version mismatch");
        live_idle_aged.build_id = "other-live-build".into();
        live_idle_aged.daemon_exe_current = Some(true);
        live_idle_aged.active_requests = Some(0);
        live_idle_aged.uptime_secs = Some(LIVE_DAEMON_HANDOFF_GRACE_SECS);
        assert!(!should_reuse_live_compatible_daemon(
            &http_req,
            &live_idle_aged,
            true
        ));

        // Replaced binary on disk (in-place upgrade) must restart even if busy or fresh.
        let mut replaced = live_busy;
        replaced.daemon_exe_current = Some(false);
        replaced.uptime_secs = Some(1);
        assert!(!should_reuse_live_compatible_daemon(
            &http_req, &replaced, true
        ));

        // Legacy/mock daemons omitting daemon_exe_current keep existing restart behavior.
        let mut legacy = DaemonResponseHeader::version_mismatch("daemon version mismatch");
        legacy.build_id = "stale-build".into();
        assert!(!should_reuse_live_compatible_daemon(
            &http_req, &legacy, true
        ));

        // Incompatible capabilities (e.g. Cronet vs HTTP1) must never be reused.
        let mut incompat = live_fresh_idle;
        incompat.cronet_enabled = Some(!cfg!(feature = "cronet"));
        assert!(!should_reuse_live_compatible_daemon(
            &http_req, &incompat, true
        ));
    }

    #[test]
    fn override_and_env_checks_never_bypass_stale_client_identity() {
        let env_orig = (
            OsString::from("/usr/local/bin/pleb"),
            PathBuf::from("/usr/local/bin/pleb"),
            PathBuf::from("/usr/local/bin/pleb"),
            FileIdentity { dev: 1, ino: 10 },
        );
        let env_replaced = (
            OsString::from("/usr/local/bin/pleb"),
            PathBuf::from("/usr/local/bin/pleb"),
            PathBuf::from("/usr/local/bin/pleb"),
            FileIdentity { dev: 1, ino: 20 },
        );

        // Stale client stays Stale even with Current programmatic override or unchanged env override.
        assert_eq!(
            resolve_override_identity_status(
                ExeIdentityStatus::Stale,
                Some(ExeIdentityStatus::Current),
                None,
                None,
            ),
            ExeIdentityStatus::Stale
        );
        assert_eq!(
            resolve_override_identity_status(
                ExeIdentityStatus::Stale,
                None,
                Some(&env_orig),
                Some(Some(env_orig.clone())),
            ),
            ExeIdentityStatus::Stale
        );
        assert_eq!(
            resolve_override_identity_status(
                ExeIdentityStatus::Unknown,
                Some(ExeIdentityStatus::Current),
                Some(&env_orig),
                Some(Some(env_orig.clone())),
            ),
            ExeIdentityStatus::Unknown
        );

        // Current client requires matching override / env identity.
        assert_eq!(
            resolve_override_identity_status(
                ExeIdentityStatus::Current,
                Some(ExeIdentityStatus::Current),
                None,
                None,
            ),
            ExeIdentityStatus::Current
        );
        assert_eq!(
            resolve_override_identity_status(
                ExeIdentityStatus::Current,
                Some(ExeIdentityStatus::Stale),
                None,
                None,
            ),
            ExeIdentityStatus::Stale
        );
        assert_eq!(
            resolve_override_identity_status(
                ExeIdentityStatus::Current,
                None,
                Some(&env_orig),
                Some(Some(env_orig.clone())),
            ),
            ExeIdentityStatus::Current
        );
        assert_eq!(
            resolve_override_identity_status(
                ExeIdentityStatus::Current,
                None,
                Some(&env_orig),
                Some(Some(env_replaced)),
            ),
            ExeIdentityStatus::Stale
        );
        assert_eq!(
            resolve_override_identity_status(
                ExeIdentityStatus::Current,
                None,
                Some(&env_orig),
                None,
            ),
            ExeIdentityStatus::Stale
        );
        assert_eq!(
            resolve_override_identity_status(
                ExeIdentityStatus::Current,
                None,
                None,
                Some(Some(env_orig)),
            ),
            ExeIdentityStatus::Unknown
        );
    }

    #[test]
    fn filesystem_backed_override_and_path_resolution_handle_shadowing_replace_remove_and_cwd() {
        let root = std::env::temp_dir().join(format!(
            "pleb-exe-id-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let shadow_dir = root.join("shadow");
        let brew_dir = root.join("brew");
        let cellar_v1 = root.join("cellar-v1");
        let cellar_v2 = root.join("cellar-v2");
        let cwd_a = root.join("cwd-a");
        let cwd_b = root.join("cwd-b");
        for d in [
            &shadow_dir,
            &brew_dir,
            &cellar_v1,
            &cellar_v2,
            &cwd_a,
            &cwd_b,
        ] {
            std::fs::create_dir_all(d).unwrap();
        }

        // 1. Bare `argv[0]` with an earlier non-executable shadowing `pleb` file in PATH must skip
        //    the non-executable shadow and capture the real executable Homebrew symlink.
        let shadow_file = shadow_dir.join("pleb");
        std::fs::write(&shadow_file, b"not executable").unwrap();
        std::fs::set_permissions(&shadow_file, std::fs::Permissions::from_mode(0o644)).unwrap();

        let v1_bin = cellar_v1.join("pleb");
        let v2_bin = cellar_v2.join("pleb");
        std::fs::write(&v1_bin, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::write(&v2_bin, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&v1_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&v2_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let brew_link = brew_dir.join("pleb");
        std::os::unix::fs::symlink(&v1_bin, &brew_link).unwrap();

        // Also create a different executable `./pleb` in cwd_a to verify bare name ignores `./pleb`.
        let cwd_a_bin = cwd_a.join("pleb");
        std::fs::write(&cwd_a_bin, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&cwd_a_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let path_var = std::env::join_paths([&shadow_dir, &brew_dir]).unwrap();
        let (v1_canon, v1_id) = stat_executable_identity(&v1_bin).unwrap();

        // Bare invocation path skips non-executable shadow AND ignores cwd_a/pleb.
        let resolved_bare = resolve_executable_invocation_path_in(
            Path::new("pleb"),
            Some(&cwd_a),
            Some(path_var.as_os_str()),
        )
        .unwrap();
        assert_eq!(resolved_bare, brew_link);

        // `resolve_argv0_matching_exe_in` skips non-executable shadow and captures brew symlink.
        let (argv0_abs, argv0_canon, argv0_id) = resolve_argv0_matching_exe_in(
            OsStr::new("pleb"),
            &v1_id,
            Some(&cwd_a),
            Some(path_var.as_os_str()),
        )
        .unwrap();
        assert_eq!(argv0_abs, brew_link);
        assert_eq!(argv0_canon, v1_canon);
        assert_eq!(argv0_id, v1_id);

        // Relative `./pleb` resolves relative to cwd_a (preserving exact file even if cwd changes).
        let rel_resolved = resolve_executable_invocation_path_in(
            Path::new("./pleb"),
            Some(&cwd_a),
            Some(path_var.as_os_str()),
        )
        .unwrap();
        assert_eq!(rel_resolved, cwd_a_bin);

        // 2. Real filesystem-backed programmatic override lifecycle: prepare -> Current ->
        //    replace inode -> Stale -> remove -> Stale, all using the exact validated absolute path.
        let prepared = prepare_override_executable(brew_link.clone());
        assert_eq!(prepared, brew_link);
        assert_eq!(
            resolve_daemon_executable(Some(&prepared)).unwrap(),
            brew_link
        );

        // Retarget symlink while v1_bin remains on disk -> Stale!
        let next_link = brew_dir.join("pleb.next");
        std::os::unix::fs::symlink(&v2_bin, &next_link).unwrap();
        std::fs::rename(&next_link, &brew_link).unwrap();
        assert!(v1_bin.exists());
        assert_eq!(
            exe_identity_status(Some(&prepared)),
            ExeIdentityStatus::Stale
        );
        assert!(resolve_daemon_executable(Some(&prepared)).is_err());

        // Separate override file: prepare -> Current -> remove -> Stale!
        let removable = root.join("removable-pleb");
        std::fs::write(&removable, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&removable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let prepared_rem = prepare_override_executable(removable.clone());
        assert_eq!(
            resolve_daemon_executable(Some(&prepared_rem)).unwrap(),
            removable
        );
        std::fs::remove_file(&removable).unwrap();
        assert_eq!(
            exe_identity_status(Some(&prepared_rem)),
            ExeIdentityStatus::Stale
        );
        assert!(resolve_daemon_executable(Some(&prepared_rem)).is_err());

        // 3. A failed bare-name override lookup must NEVER collide with an explicit absolute
        //    override path in cwd (keeps bare lookup key distinct from `cwd/<name>`).
        let unique_name = format!("pleb-no-path-collide-{}", std::process::id());
        let prepared_missing_bare = prepare_override_executable(PathBuf::from(&unique_name));
        assert_eq!(prepared_missing_bare, PathBuf::from(&unique_name));
        assert_eq!(
            exe_identity_status(Some(&prepared_missing_bare)),
            ExeIdentityStatus::Stale
        );
        assert!(resolve_daemon_executable(Some(&prepared_missing_bare)).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn search_deadline_is_unsent_before_election_and_uncertain_after_write() {
        use tokio::io::AsyncBufReadExt;
        use tokio::net::UnixListener;
        let root = PathBuf::from(format!("/tmp/pleb-t-{}-8355", std::process::id()));
        ensure_private_dir(&root).unwrap();
        let election = elect_launcher(&root).unwrap().unwrap();
        assert!(elect_launcher(&root).unwrap().is_none());
        let target = DaemonTarget {
            state_dir: &root,
            idle_timeout: Duration::from_secs(5),
            verbose: false,
            daemon_executable: None,
        };
        let transmitted = AtomicBool::new(false);
        let call = || {
            daemon_search_http(
                target,
                SearchRequest {
                    method: "GET",
                    url: "https://example.org/query",
                    headers: vec![],
                    body: vec![],
                    transmitted: &transmitted,
                    timeout: Duration::from_millis(150),
                    max_body_bytes: 1024,
                },
            )
        };
        let err = tokio::time::timeout(Duration::from_secs(2), call())
            .await
            .unwrap()
            .unwrap_err();
        assert!(err.unsent);
        assert_eq!(
            crate::transport::transport_error_kind(&err.error),
            Some(TransportErrorKind::Timeout)
        );
        drop(election);
        let listener = UnixListener::bind(socket_path(&root)).unwrap();
        let (sent, received) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            sent.send(!line.is_empty()).unwrap();
            let _ = reader.read_line(&mut line).await;
        });
        let err = tokio::time::timeout(Duration::from_secs(2), call())
            .await
            .unwrap()
            .unwrap_err();
        assert!(received.await.unwrap());
        assert!(!err.unsent);
        assert_eq!(
            crate::transport::transport_error_kind(&err.error),
            Some(TransportErrorKind::Timeout)
        );
        worker.await.unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn search_http_get_and_post_are_never_retried_after_payload_eof() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::AsyncReadExt;
        use tokio::net::UnixListener;

        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-8354", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ensure_private_dir(&dir).unwrap();
        // Hold daemon.lock so send_daemon_rpc_with_payload does not try to spawn a daemon binary.
        let _lock = crate::fs_private::acquire_private_lock(&lock_path(&dir)).unwrap();
        let sock = socket_path(&dir);
        let listener = UnixListener::bind(&sock).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                // Close immediately after reading the request (simulating crash mid-dispatch).
                drop(stream);
            }
        });

        for (expected, method) in [(1, "GET"), (2, "POST")] {
            let err = daemon_search_http(
                DaemonTarget {
                    state_dir: &dir,
                    idle_timeout: Duration::from_secs(30),
                    verbose: false,
                    daemon_executable: None,
                },
                SearchRequest {
                    method,
                    url: "https://api.example/search",
                    headers: vec![("content-type".into(), "application/json".into())],
                    transmitted: &AtomicBool::new(false),
                    body: if method == "GET" {
                        vec![]
                    } else {
                        br#"{"q":"test"}"#.to_vec()
                    },
                    timeout: Duration::from_secs(2),
                    max_body_bytes: 65_536,
                },
            )
            .await
            .expect_err("EOF after provider write must fail");
            assert!(!err.unsent);
            assert_eq!(
                hits.load(Ordering::SeqCst),
                expected,
                "{method} must not be retried"
            );
            assert_eq!(
                crate::transport::transport_error_kind(&err.error),
                Some(TransportErrorKind::Network)
            );
            assert!(!crate::transport::is_retryable_network_error(&err.error));
        }

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
