use anyhow::{bail, Context, Result};
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use super::protocol::{
    lock_path, log_path, read_frame_bounded, socket_path, DaemonRequest, DaemonResponseHeader,
    DaemonStatus, DigestBufferMetadata, BUILD_ID, MAX_DIGEST_ENTRY_BYTES, MAX_DIGEST_META_BYTES,
    MAX_FRAME_BODY_BYTES, PROTOCOL_VERSION,
};
use super::server::{stop_legacy_cef_daemon, DRAIN_TIMEOUT};
use crate::fs_private::ensure_private_dir;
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

/// Resolves an executable invocation string the same way POSIX `execvp` / `Command::new` does,
/// preserving symlinks on the returned absolute path so symlink-based upgrades remain detectable:
/// - Paths containing `/` are absolutized relative to `cwd` (never searched on `PATH`).
/// - Bare names without `/` are searched on `PATH`, skipping non-executable regular files.
fn resolve_executable_invocation_path_in(
    raw: &Path,
    cwd: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Option<PathBuf> {
    if raw.as_os_str().is_empty() {
        return None;
    }
    if has_path_separator(raw) {
        let abs = absolutize_with_cwd(raw, cwd)?;
        return is_executable_regular_file(&abs).then_some(abs);
    }
    let path_var = path_var?;
    for dir in std::env::split_paths(path_var) {
        let candidate = if dir.as_os_str().is_empty() {
            cwd?.join(raw)
        } else if dir.is_absolute() {
            dir.join(raw)
        } else {
            cwd?.join(dir).join(raw)
        };
        if is_executable_regular_file(&candidate) {
            return Some(candidate);
        }
    }
    None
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
    if arg0.is_empty() {
        return None;
    }
    let raw = Path::new(arg0);
    if has_path_separator(raw) {
        let abs = absolutize_with_cwd(raw, cwd)?;
        let (canon, id) = stat_executable_identity(&abs)?;
        return (id == *exe_id).then_some((abs, canon, id));
    }
    let path_var = path_var?;
    for dir in std::env::split_paths(path_var) {
        let candidate = if dir.as_os_str().is_empty() {
            cwd?.join(raw)
        } else if dir.is_absolute() {
            dir.join(raw)
        } else {
            cwd?.join(dir).join(raw)
        };
        if !is_executable_regular_file(&candidate) {
            continue;
        }
        if let Some((canon, id)) = stat_executable_identity(&candidate) {
            if id == *exe_id {
                return Some((candidate, canon, id));
            }
        }
    }
    None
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
    let map = OVERRIDE_EXE_SNAPSHOTS.get_or_init(|| std::sync::Mutex::new(Default::default()));
    if let Some(abs) =
        resolve_executable_invocation_path_in(&path, cwd.as_deref(), path_var.as_deref())
    {
        let resolved = stat_executable_identity(&abs);
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        guard.entry(abs.clone()).or_insert(resolved);
        abs
    } else if has_path_separator(&path) {
        let abs = absolutize_with_cwd(&path, cwd.as_deref()).unwrap_or(path);
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        guard.entry(abs.clone()).or_insert(None);
        abs
    } else {
        // Keep failed bare-name PATH lookups distinct from any `cwd/<name>` absolute path so
        // an unresolved bare name can never collide with an explicit absolute override in cwd.
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        guard.entry(path.clone()).or_insert(None);
        path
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

fn validate_daemon_executable_identity(
    override_exe: Option<&Path>,
) -> (ExeIdentityStatus, Option<PathBuf>) {
    let Some(snap) = STARTUP_EXE.get_or_init(capture_startup_exe).as_ref() else {
        return (ExeIdentityStatus::Unknown, None);
    };
    let current_exe_now = std::env::current_exe().ok();
    let exe_id_now = stat_identity(&snap.exe_path);
    let argv0_now = snap
        .argv0_path
        .as_ref()
        .and_then(|p| stat_executable_identity(p));
    let self_status = snapshot_identity_status(
        snap,
        current_exe_now.as_deref(),
        exe_id_now.as_ref(),
        argv0_now.as_ref(),
    );
    if self_status != ExeIdentityStatus::Current {
        return (self_status, None);
    }

    let cwd = std::env::current_dir().ok();
    let path_var = std::env::var_os("PATH");

    if let Some(raw) = override_exe.filter(|p| !p.as_os_str().is_empty()) {
        let map = OVERRIDE_EXE_SNAPSHOTS.get_or_init(|| std::sync::Mutex::new(Default::default()));
        if !raw.is_absolute() && !has_path_separator(raw) {
            let guard = map.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(guard.get(raw), Some(None)) {
                return (ExeIdentityStatus::Stale, None);
            }
        }
        let abs = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            let Some(resolved) =
                resolve_executable_invocation_path_in(raw, cwd.as_deref(), path_var.as_deref())
            else {
                return (ExeIdentityStatus::Stale, None);
            };
            resolved
        };
        let orig = {
            let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .entry(abs.clone())
                .or_insert_with(|| stat_executable_identity(&abs))
                .clone()
        };
        let Some((orig_canon, orig_id)) = orig else {
            return (ExeIdentityStatus::Stale, None);
        };
        return match stat_executable_identity(&abs) {
            Some((now_canon, now_id)) if now_canon == orig_canon && now_id == orig_id => {
                (ExeIdentityStatus::Current, Some(abs))
            }
            _ => (ExeIdentityStatus::Stale, None),
        };
    }

    let env_now = std::env::var_os("PLEB_DAEMON_EXECUTABLE")
        .filter(|p| !p.is_empty())
        .map(|raw| {
            // Re-validate the preserved startup `orig_abs` path directly when the env var value is
            // unchanged so a subsequent `chdir` with a relative PATH entry never invalidates an
            // unchanged executable or resolves a different file.
            let Some((ref orig_raw, ref orig_abs, _, _)) = snap.env_override else {
                let abs = resolve_executable_invocation_path_in(
                    Path::new(&raw),
                    cwd.as_deref(),
                    path_var.as_deref(),
                )?;
                let (canon, id) = stat_executable_identity(&abs)?;
                return Some((raw, abs, canon, id));
            };
            if raw != *orig_raw {
                return None;
            }
            let (canon, id) = stat_executable_identity(orig_abs)?;
            Some((raw, orig_abs.clone(), canon, id))
        });

    let status =
        resolve_override_identity_status(self_status, None, snap.env_override.as_ref(), env_now);
    if status == ExeIdentityStatus::Current {
        let validated_env_path = snap.env_override.as_ref().map(|(_, abs, _, _)| abs.clone());
        (ExeIdentityStatus::Current, validated_env_path)
    } else {
        (status, None)
    }
}

fn exe_identity_status(override_exe: Option<&Path>) -> ExeIdentityStatus {
    validate_daemon_executable_identity(override_exe).0
}

/// Checks whether the current daemon process's own executable on disk is still
/// unchanged since startup (ignoring client-side `PLEB_DAEMON_EXECUTABLE` overrides).
pub(super) fn daemon_self_exe_is_current() -> bool {
    let Some(snap) = STARTUP_EXE.get_or_init(capture_startup_exe).as_ref() else {
        return false;
    };
    let current_exe_now = std::env::current_exe().ok();
    let exe_id_now = stat_identity(&snap.exe_path);
    let argv0_now = snap
        .argv0_path
        .as_ref()
        .and_then(|p| stat_executable_identity(p));
    snapshot_identity_status(
        snap,
        current_exe_now.as_deref(),
        exe_id_now.as_ref(),
        argv0_now.as_ref(),
    ) == ExeIdentityStatus::Current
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
        DaemonRequest::SearchHttp { .. } => true,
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
    let lp = lock_path(state_dir);
    if !lp.exists() {
        return false;
    }
    let Ok(file) = OpenOptions::new().read(true).open(&lp) else {
        return false;
    };
    matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// Acquires an exclusive non-blocking lock on `daemon.lock` without unlinking it.
/// Returns `Ok(None)` when another process currently holds the lock.
pub(crate) fn try_acquire_daemon_lock(state_dir: &Path) -> Result<Option<std::fs::File>> {
    ensure_private_dir(state_dir)?;
    Ok(crate::fs_private::try_acquire_private_lock(&lock_path(
        state_dir,
    ))?)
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
        named_host: opts.named_host.clone(),
        pdf_max_body_bytes: opts.pdf_max_body_bytes,
        expected_protocol_version: Some(PROTOCOL_VERSION),
        expected_build_id: Some(BUILD_ID.to_string()),
    };
    let io_timeout = timeout.saturating_add(CLIENT_IO_GRACE);
    let rpc_body_limit = max_body_bytes.max(opts.pdf_max_body_bytes.unwrap_or(0));
    let (hdr, body) = send_daemon_rpc(
        state_dir,
        req,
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
    let (hdr, mut body) = send_daemon_rpc(
        state_dir,
        req,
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
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        Ok(CefRenderResult {
            html,
            final_url: hdr.final_url.unwrap_or_else(|| url.to_string()),
            status_code: hdr.status_code.unwrap_or(200),
            diagnostic_headers: hdr.diagnostics,
            capture_meta,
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

#[allow(clippy::too_many_arguments)]
pub(crate) async fn daemon_search_http(
    state_dir: &Path,
    method: &str,
    url: &str,
    headers: Vec<(String, String)>,
    body: &[u8],
    timeout: Duration,
    max_body_bytes: usize,
    idle_timeout: Duration,
    verbose: bool,
    daemon_executable: Option<&Path>,
) -> Result<DaemonSearchHttpResponse> {
    let req = DaemonRequest::SearchHttp {
        method: method.to_string(),
        url: url.to_string(),
        headers,
        body_bytes: body.len(),
        timeout_ms: timeout.as_millis().min(u128::from(u64::MAX)) as u64,
        max_body_bytes,
        expected_protocol_version: Some(PROTOCOL_VERSION),
        expected_build_id: Some(BUILD_ID.to_string()),
    };
    let io_timeout = timeout.saturating_add(CLIENT_IO_GRACE);
    let (hdr, resp_body) = send_daemon_rpc_with_payload(
        state_dir,
        req,
        body,
        io_timeout,
        max_body_bytes,
        idle_timeout,
        verbose,
        daemon_executable,
    )
    .await?;
    if hdr.ok {
        Ok(DaemonSearchHttpResponse {
            status_code: hdr.status_code.unwrap_or(200),
            content_type: hdr.content_type,
            headers: hdr.response_headers,
            body: resp_body,
        })
    } else {
        Err(map_daemon_error(
            &hdr,
            "daemon search HTTP request failed",
            false,
        ))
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
    req: DaemonRequest,
    io_timeout: Duration,
    max_body_bytes: usize,
    idle_timeout: Duration,
    verbose: bool,
    daemon_executable: Option<&Path>,
) -> Result<(DaemonResponseHeader, Vec<u8>)> {
    send_daemon_rpc_with_payload(
        state_dir,
        req,
        &[],
        io_timeout,
        max_body_bytes,
        idle_timeout,
        verbose,
        daemon_executable,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_daemon_rpc_with_payload(
    state_dir: &Path,
    mut req: DaemonRequest,
    payload: &[u8],
    io_timeout: Duration,
    max_body_bytes: usize,
    idle_timeout: Duration,
    verbose: bool,
    daemon_executable: Option<&Path>,
) -> Result<(DaemonResponseHeader, Vec<u8>)> {
    let sock = socket_path(state_dir);
    let restart = DaemonRestartTarget {
        state_dir,
        idle_timeout,
        verbose,
        daemon_executable,
    };
    let (hdr, body) =
        match try_send_once_with_payload(&sock, &req, payload, &[], io_timeout, max_body_bytes)
            .await
        {
            Ok(res) => res,
            Err(err) if is_retryable_pre_response_error(&err) => {
                let mut spawned_now = false;
                if is_connect_missing_error(&err) && !is_daemon_running(state_dir) {
                    spawn_detached_daemon(state_dir, idle_timeout, verbose, daemon_executable)?;
                    spawned_now = true;
                }
                send_with_start_retry_with_payload(
                    &sock,
                    &req,
                    payload,
                    io_timeout,
                    max_body_bytes,
                    Some(restart),
                    spawned_now,
                )
                .await?
            }
            Err(err) => return Err(err),
        };

    if hdr.protocol_version != PROTOCOL_VERSION || hdr.build_id != BUILD_ID {
        let legacy_unknown_op_before_exec = matches!(req, DaemonRequest::SearchHttp { .. })
            && !hdr.ok
            && hdr.protocol_version < PROTOCOL_VERSION
            && hdr.error_kind == Some(TransportErrorKind::ProtocolMismatch);
        let pre_exec_mismatch = (!hdr.ok
            && hdr.version_rejected_before_exec
            && hdr.error_kind == Some(TransportErrorKind::ProtocolMismatch))
            || legacy_unknown_op_before_exec;
        let identity = exe_identity_status(daemon_executable);
        if identity != ExeIdentityStatus::Current {
            // Never shut down a live shared daemon when this client's executable was replaced
            // on disk or its identity cannot be verified. Only retry when the daemon explicitly
            // rejected the pre-execution mismatch AND advertises compatible transport/policy
            // capabilities, pinning the retry to that exact daemon build_id.
            if pre_exec_mismatch && daemon_capabilities_compatible(&req, &hdr) {
                let target_build_id = hdr.build_id.clone();
                req.set_expected_build_id(Some(target_build_id.clone()));
                log_compat_daemon_reuse_once(&target_build_id);
                let (compat_hdr, compat_body) = send_with_start_retry_with_payload(
                    &sock,
                    &req,
                    payload,
                    io_timeout,
                    max_body_bytes,
                    Some(restart),
                    false,
                )
                .await?;
                if compat_hdr.protocol_version != PROTOCOL_VERSION
                    || compat_hdr.build_id != target_build_id
                {
                    return Err(daemon_protocol_mismatch_error(format!(
                        "running pleb binary was replaced on disk and active daemon changed during request (got v{}/{}, expected v{}/{}); retry the call, and if it still fails restart this MCP or client session to use the updated pleb binary",
                        compat_hdr.protocol_version,
                        compat_hdr.build_id,
                        PROTOCOL_VERSION,
                        target_build_id
                    )));
                }
                return Ok((compat_hdr, compat_body));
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
            match try_send_once_with_payload(&sock, &req, payload, &[], io_timeout, max_body_bytes)
                .await
            {
                Ok((compat_hdr, compat_body)) => {
                    if compat_hdr.protocol_version == PROTOCOL_VERSION
                        && compat_hdr.build_id == target_build_id
                    {
                        return Ok((compat_hdr, compat_body));
                    }
                    if !compat_hdr.ok
                        && compat_hdr.version_rejected_before_exec
                        && compat_hdr.error_kind == Some(TransportErrorKind::ProtocolMismatch)
                        && compat_hdr.protocol_version == PROTOCOL_VERSION
                        && compat_hdr.build_id == BUILD_ID
                    {
                        req.set_expected_build_id(Some(BUILD_ID.to_string()));
                        let (own_hdr, own_body) = send_with_start_retry_with_payload(
                            &sock,
                            &req,
                            payload,
                            io_timeout,
                            max_body_bytes,
                            Some(restart),
                            false,
                        )
                        .await?;
                        if own_hdr.protocol_version == PROTOCOL_VERSION
                            && own_hdr.build_id == BUILD_ID
                        {
                            return Ok((own_hdr, own_body));
                        }
                        return Err(daemon_protocol_mismatch_error(format!(
                            "shared daemon changed build during handoff (got v{}/{}, expected v{}/{}); retry the request",
                            own_hdr.protocol_version, own_hdr.build_id, PROTOCOL_VERSION, BUILD_ID
                        )));
                    }
                    return Err(daemon_protocol_mismatch_error(format!(
                        "shared daemon changed build during compatible reuse (got v{}/{}, expected v{}/{}); retry the request",
                        compat_hdr.protocol_version,
                        compat_hdr.build_id,
                        PROTOCOL_VERSION,
                        target_build_id
                    )));
                }
                Err(err) if is_retryable_pre_response_error(&err) => {
                    // The live daemon exited right before our pinned retry; restore our
                    // own build_id and fall through to starting our own daemon cleanly.
                    req.set_expected_build_id(Some(BUILD_ID.to_string()));
                }
                Err(err) => return Err(err),
            }
        }

        // Conditional shutdown: only stop the daemon if its build_id is still the stale one we
        // observed, so a concurrent upgrade by another client is never interrupted.
        let _ = daemon_stop_if_build(state_dir, &hdr.build_id).await;
        if !pre_exec_mismatch {
            // A legacy daemon ignored `expected_build_id` and already executed the request.
            // Never replay an already-executed request; stop the stale daemon above so subsequent
            // calls launch the current binary, and only return a compatible response.
            if hdr.ok && daemon_capabilities_compatible(&req, &hdr) {
                return Ok((hdr, body));
            }
            if !hdr.ok && hdr.protocol_version == PROTOCOL_VERSION {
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
        let mut spawned_now = false;
        if !is_daemon_running(state_dir) {
            spawn_detached_daemon(state_dir, idle_timeout, verbose, daemon_executable)?;
            spawned_now = true;
        }
        let (restarted_hdr, restarted_body) = send_with_start_retry_with_payload(
            &sock,
            &req,
            payload,
            io_timeout,
            max_body_bytes,
            Some(restart),
            spawned_now,
        )
        .await?;
        if restarted_hdr.protocol_version != PROTOCOL_VERSION || restarted_hdr.build_id != BUILD_ID
        {
            return Err(daemon_protocol_mismatch_error(format!(
                "daemon version mismatch after restart (got v{}/{}, expected v{}/{})",
                restarted_hdr.protocol_version, restarted_hdr.build_id, PROTOCOL_VERSION, BUILD_ID
            )));
        }
        return Ok((restarted_hdr, restarted_body));
    }

    Ok((hdr, body))
}

#[derive(Clone, Copy)]
struct DaemonRestartTarget<'a> {
    state_dir: &'a Path,
    idle_timeout: Duration,
    verbose: bool,
    daemon_executable: Option<&'a Path>,
}

const RESPAWN_THROTTLE: Duration = Duration::from_millis(250);

async fn send_with_start_retry_with_payload(
    sock: &Path,
    req: &DaemonRequest,
    payload: &[u8],
    io_timeout: Duration,
    max_body_bytes: usize,
    restart: Option<DaemonRestartTarget<'_>>,
    initially_spawned: bool,
) -> Result<(DaemonResponseHeader, Vec<u8>)> {
    let started = tokio::time::Instant::now();
    let deadline = started + DAEMON_START_TIMEOUT;
    let mut last_spawn = initially_spawned.then_some(started);
    loop {
        match try_send_once_with_payload(sock, req, payload, &[], io_timeout, max_body_bytes).await
        {
            Ok(res) => return Ok(res),
            Err(err) if is_retryable_pre_response_error(&err) => {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    return Err(err).with_context(|| {
                        format!("timed out connecting to daemon socket {}", sock.display())
                    });
                }
                if let Some(target) = restart {
                    if is_connect_missing_error(&err)
                        && !is_daemon_running(target.state_dir)
                        && last_spawn
                            .is_none_or(|t| now.saturating_duration_since(t) >= RESPAWN_THROTTLE)
                    {
                        spawn_detached_daemon(
                            target.state_dir,
                            target.idle_timeout,
                            target.verbose,
                            target.daemon_executable,
                        )?;
                        last_spawn = Some(tokio::time::Instant::now());
                    }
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

fn spawn_detached_daemon(
    state_dir: &Path,
    idle_timeout: Duration,
    verbose: bool,
    daemon_executable: Option<&Path>,
) -> Result<()> {
    let exe = resolve_daemon_executable(daemon_executable)?;
    ensure_private_dir(state_dir)?;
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
        .stderr(Stdio::from(log_file));

    if verbose {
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
    let _ = child.wait();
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
        let idempotent = req.is_idempotent();
        let map_post_write_err = |err: anyhow::Error| -> anyhow::Error {
            if idempotent {
                return err;
            }
            if let Some(io_err) = err.downcast_ref::<std::io::Error>() {
                return anyhow::Error::new(
                    TransportError::new(
                        TransportErrorKind::Network,
                        format!(
                            "daemon connection failed after request transmission started (non-idempotent request not retried): {io_err}"
                        ),
                    )
                    .with_retryable(false),
                );
            }
            err
        };
        write_half
            .write_all(encoded.as_bytes())
            .await
            .map_err(|err| map_post_write_err(err.into()))?;
        if !payload_a.is_empty() {
            write_half
                .write_all(payload_a)
                .await
                .map_err(|err| map_post_write_err(err.into()))?;
        }
        if !payload_b.is_empty() {
            write_half
                .write_all(payload_b)
                .await
                .map_err(|err| map_post_write_err(err.into()))?;
        }
        write_half
            .flush()
            .await
            .map_err(|err| map_post_write_err(err.into()))?;

        let mut reader = BufReader::new(read_half);
        let res = read_frame_bounded(&mut reader, max_body_bytes)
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

fn is_connect_missing_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<std::io::Error>().is_some_and(|io_err| {
        matches!(
            io_err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
        )
    })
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
    async fn search_http_post_is_never_retried_after_payload_eof() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::AsyncReadExt;
        use tokio::net::UnixListener;

        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-conc4", std::process::id()));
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
                // Close immediately after reading the POST request (simulating crash mid-dispatch).
                drop(stream);
            }
        });

        let err = daemon_search_http(
            &dir,
            "POST",
            "https://api.example/search",
            vec![("content-type".into(), "application/json".into())],
            br#"{"q":"test"}"#,
            Duration::from_secs(2),
            65_536,
            Duration::from_secs(30),
            false,
            None,
        )
        .await
        .expect_err("EOF after SearchHttp POST write must fail");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "POST must not be retried");
        assert_eq!(
            crate::transport::transport_error_kind(&err),
            Some(TransportErrorKind::Network)
        );
        assert!(!crate::transport::is_retryable_network_error(&err));

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
