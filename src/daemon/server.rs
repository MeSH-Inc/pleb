use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{watch, Notify};
use tokio::task::JoinSet;

use super::protocol::{
    lock_path, read_bounded_line, socket_path, storage_key, write_frame, DaemonRequest,
    DaemonResponseHeader, DigestBufferMetadata, BUILD_ID, MAX_DIGEST_ENTRY_BYTES,
    MAX_DIGEST_META_BYTES, MAX_FRAME_BODY_BYTES, MAX_HEADER_LINE_BYTES, MAX_SEARCH_HEADER_COUNT,
    MAX_SEARCH_REQUEST_BODY_BYTES, PROTOCOL_VERSION,
};
use crate::context::{ensure_cache_dir_tag, ensure_private_dir};
use crate::transport::cef::{cef_startup_failure_kind, CefRenderOptions, CefRenderer};
use crate::transport::{
    is_retryable_network_error, transport_error_kind, ChallengeTransportError,
    RequestHeaderOptions, ResponseTooLargeError, TransportClient, TransportErrorKind,
};

const MAX_PROXY_SLOTS: usize = 4;
const MAX_CONCURRENT_CONNECTIONS: usize = 64;
const LOCK_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_DIGEST_ENTRIES: usize = 32;
const MAX_DIGEST_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const DIGEST_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DigestBufferKey {
    proxy_key: String,
    request_url: String,
    class_key: String,
    sha256: String,
}

struct DigestBufferEntry {
    body: Vec<u8>,
    meta_json: Vec<u8>,
    stored_at: Instant,
    last_used: Instant,
}

impl DigestBufferEntry {
    fn byte_len(&self) -> usize {
        self.body.len().saturating_add(self.meta_json.len())
    }
}

struct DigestBufferInner {
    entries: HashMap<DigestBufferKey, DigestBufferEntry>,
    total_bytes: usize,
    max_entries: usize,
    max_total_bytes: usize,
    ttl: Duration,
}

impl DigestBufferInner {
    fn new(max_entries: usize, max_total_bytes: usize, ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            max_entries,
            max_total_bytes,
            ttl,
        }
    }

    fn prune_expired(&mut self, now: Instant) {
        let ttl = self.ttl;
        self.entries.retain(|_, entry| {
            if now.saturating_duration_since(entry.stored_at) >= ttl {
                self.total_bytes = self.total_bytes.saturating_sub(entry.byte_len());
                false
            } else {
                true
            }
        });
    }

    fn store(
        &mut self,
        key: DigestBufferKey,
        body: Vec<u8>,
        meta_json: Vec<u8>,
        now: Instant,
    ) -> bool {
        if body.len() > MAX_DIGEST_ENTRY_BYTES
            || meta_json.is_empty()
            || meta_json.len() > MAX_DIGEST_META_BYTES
        {
            return false;
        }
        let entry_bytes = body.len().saturating_add(meta_json.len());
        if entry_bytes > self.max_total_bytes || self.max_entries == 0 {
            return false;
        }
        self.prune_expired(now);
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.byte_len());
        }
        while self.entries.len() >= self.max_entries
            || self.total_bytes.saturating_add(entry_bytes) > self.max_total_bytes
        {
            let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| (entry.last_used, entry.stored_at))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&evict_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.byte_len());
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
        self.entries.insert(
            key,
            DigestBufferEntry {
                body,
                meta_json,
                stored_at: now,
                last_used: now,
            },
        );
        true
    }

    fn lookup(&mut self, key: &DigestBufferKey, now: Instant) -> Option<(Vec<u8>, Vec<u8>)> {
        self.prune_expired(now);
        let entry = self.entries.get_mut(key)?;
        entry.last_used = now;
        Some((entry.body.clone(), entry.meta_json.clone()))
    }
}

struct DigestBuffer {
    inner: Mutex<DigestBufferInner>,
}

impl Default for DigestBuffer {
    fn default() -> Self {
        Self::new(MAX_DIGEST_ENTRIES, MAX_DIGEST_TOTAL_BYTES, DIGEST_TTL)
    }
}

impl DigestBuffer {
    fn new(max_entries: usize, max_total_bytes: usize, ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(DigestBufferInner::new(max_entries, max_total_bytes, ttl)),
        }
    }

    fn store(&self, key: DigestBufferKey, body: Vec<u8>, meta_json: Vec<u8>, now: Instant) -> bool {
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        guard.store(key, body, meta_json, now)
    }

    fn lookup(&self, key: &DigestBufferKey, now: Instant) -> Option<(Vec<u8>, Vec<u8>)> {
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        guard.lookup(key, now)
    }
}

fn is_valid_digest_key(proxy_key: &str, request_url: &str, class_key: &str, sha256: &str) -> bool {
    !proxy_key.is_empty()
        && proxy_key.len() <= 64
        && !request_url.is_empty()
        && request_url.len() <= 8192
        && class_key.len() <= 1024
        && sha256.len() == 64
        && sha256.bytes().all(|b| b.is_ascii_hexdigit())
}

struct SocketCleanupGuard {
    sock_path: PathBuf,
}

impl Drop for SocketCleanupGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

struct ActiveRequestGuard {
    counter: Arc<AtomicUsize>,
    notify: Arc<Notify>,
}

impl ActiveRequestGuard {
    fn new(counter: Arc<AtomicUsize>, notify: Arc<Notify>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self { counter, notify }
    }
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        if self.counter.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.notify.notify_one();
        }
    }
}

struct SlotLease {
    in_flight: Arc<AtomicUsize>,
}

impl SlotLease {
    fn acquire(in_flight: &Arc<AtomicUsize>) -> Self {
        in_flight.fetch_add(1, Ordering::AcqRel);
        Self {
            in_flight: Arc::clone(in_flight),
        }
    }
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

struct ProxySlot {
    client: Arc<TransportClient>,
    cef: Arc<CefRenderer>,
    in_flight: Arc<AtomicUsize>,
    last_used: Mutex<Instant>,
}

#[derive(Default)]
struct SearchHttpPool {
    client: Mutex<Option<crate::transport::http1::Http1Client>>,
}

impl SearchHttpPool {
    fn get_or_init(&self) -> Result<crate::transport::http1::Http1Client> {
        let mut guard = self
            .client
            .lock()
            .map_err(|_| anyhow::anyhow!("search HTTP pool lock poisoned"))?;
        if let Some(ref client) = *guard {
            return Ok(client.clone());
        }
        let client = crate::context::build_search_http_client(
            Duration::from_secs(30),
            crate::transport::ProxyPolicy::Direct,
        )?;
        *guard = Some(client.clone());
        Ok(client)
    }
}

#[derive(Default)]
struct SlotPool {
    slots: Mutex<HashMap<String, Arc<ProxySlot>>>,
    /// Serializes slot construction/eviction asynchronously so two concurrent requests
    /// never start duplicate Cronet engines on the same `storage_path` directory.
    init_lock: tokio::sync::Mutex<()>,
}

impl SlotPool {
    fn try_get_existing(&self, key: &str) -> Result<Option<(Arc<ProxySlot>, SlotLease)>> {
        let guard = self
            .slots
            .lock()
            .map_err(|_| anyhow::anyhow!("daemon slot pool lock poisoned"))?;
        if let Some(slot) = guard.get(key) {
            if let Ok(mut ts) = slot.last_used.lock() {
                *ts = Instant::now();
            }
            let lease = SlotLease::acquire(&slot.in_flight);
            return Ok(Some((Arc::clone(slot), lease)));
        }
        Ok(None)
    }

    async fn acquire(
        &self,
        state_dir: &Path,
        proxy: Option<&str>,
        default_timeout: Duration,
        verbose: bool,
    ) -> Result<(Arc<ProxySlot>, SlotLease)> {
        let normalized_proxy = proxy.map(str::trim).filter(|s| !s.is_empty());
        let key = storage_key(normalized_proxy);

        if let Some(found) = self.try_get_existing(&key)? {
            return Ok(found);
        }

        let _init_guard = self.init_lock.lock().await;
        if let Some(found) = self.try_get_existing(&key)? {
            return Ok(found);
        }

        let evicted_slot = {
            let mut guard = self
                .slots
                .lock()
                .map_err(|_| anyhow::anyhow!("daemon slot pool lock poisoned"))?;
            if guard.len() >= MAX_PROXY_SLOTS {
                let lru_key = guard
                    .iter()
                    .filter(|(_, s)| s.in_flight.load(Ordering::Acquire) == 0)
                    .min_by_key(|(_, s)| {
                        s.last_used
                            .lock()
                            .map(|ts| *ts)
                            .unwrap_or_else(|_| Instant::now())
                    })
                    .map(|(k, _)| k.clone());

                let Some(evict_key) = lru_key else {
                    bail!(
                        "all {} proxy transport slots are busy; retry after active requests finish",
                        MAX_PROXY_SLOTS
                    );
                };
                guard.remove(&evict_key)
            } else {
                None
            }
        };

        if let Some(discarded) = evicted_slot {
            let _ = tokio::task::spawn_blocking(move || drop(discarded)).await;
        }

        let data_dir = state_dir.join("data").join(&key);
        let cef_cache_dir = state_dir.join("cef-cache").join(&key);
        let proxy_owned = normalized_proxy.map(str::to_string);
        let state_dir_owned = state_dir.to_path_buf();
        let new_slot = tokio::task::spawn_blocking(move || -> Result<Arc<ProxySlot>> {
            let data_root = state_dir_owned.join("data");
            ensure_private_dir(&data_root)?;
            ensure_cache_dir_tag(&data_root);
            ensure_private_dir(&data_dir)?;
            let cef_cache_root = state_dir_owned.join("cef-cache");
            if ensure_private_dir(&cef_cache_root).is_ok() {
                ensure_cache_dir_tag(&cef_cache_root);
            }
            let client = Arc::new(TransportClient::new_direct(
                &data_dir,
                proxy_owned.as_deref(),
                default_timeout,
            )?);
            let cef = Arc::new(
                CefRenderer::new_direct(state_dir_owned, proxy_owned, verbose)
                    .with_cache_dir(cef_cache_dir),
            );
            Ok(Arc::new(ProxySlot {
                client,
                cef,
                in_flight: Arc::new(AtomicUsize::new(0)),
                last_used: Mutex::new(Instant::now()),
            }))
        })
        .await
        .map_err(|err| anyhow::anyhow!("failed to construct daemon transport slot: {err}"))??;

        let lease = SlotLease::acquire(&new_slot.in_flight);
        {
            let mut guard = self
                .slots
                .lock()
                .map_err(|_| anyhow::anyhow!("daemon slot pool lock poisoned"))?;
            guard.insert(key, Arc::clone(&new_slot));
        }
        Ok((new_slot, lease))
    }

    fn stats(&self) -> (usize, usize) {
        let Ok(guard) = self.slots.lock() else {
            return (0, 0);
        };
        let cronet_slots = guard.len();
        let cef_alive = guard
            .values()
            .filter(|slot| slot.cef.has_live_process())
            .count();
        (cronet_slots, cef_alive)
    }
}

pub async fn stop_legacy_cef_daemon(state_dir: &Path) {
    let legacy_sock = state_dir.join("cef.sock");
    let legacy_lock = state_dir.join("cef.lock");
    if legacy_sock.exists() {
        if let Ok(Ok(mut stream)) = tokio::time::timeout(
            Duration::from_millis(500),
            UnixStream::connect(&legacy_sock),
        )
        .await
        {
            let _ = stream.write_all(b"{\"op\":\"shutdown\"}\n").await;
            let _ = stream.flush().await;
            let mut sink = [0u8; 256];
            let _ = tokio::time::timeout(Duration::from_millis(500), stream.read(&mut sink)).await;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while legacy_sock.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if legacy_sock.exists() {
            let _ = std::fs::remove_file(&legacy_sock);
        }
    }
    if legacy_lock.exists() {
        let _ = std::fs::remove_file(&legacy_lock);
    }
}

pub async fn run_daemon(state_dir: PathBuf, idle_timeout: Duration, verbose: bool) -> Result<()> {
    ensure_private_dir(&state_dir)?;
    stop_legacy_cef_daemon(&state_dir).await;

    let lp = lock_path(&state_dir);
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lp)
        .with_context(|| format!("failed to open daemon lock file {}", lp.display()))?;
    {
        use std::os::unix::fs::MetadataExt;
        let meta = lock_file.metadata()?;
        let current_uid = unsafe { libc::geteuid() };
        if !meta.is_file() || meta.uid() != current_uid {
            bail!("refusing to use daemon lock file {}", lp.display());
        }
        if meta.mode() & 0o077 != 0 {
            lock_file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }

    let lock_deadline = tokio::time::Instant::now() + LOCK_ACQUIRE_TIMEOUT;
    loop {
        match lock_file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                if socket_path(&state_dir).exists()
                    && tokio::time::timeout(
                        Duration::from_millis(200),
                        super::client::daemon_ping(&state_dir),
                    )
                    .await
                    .ok()
                    .flatten()
                    .is_some()
                {
                    return Ok(());
                }
                if tokio::time::Instant::now() >= lock_deadline {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(err) => {
                return Err(err).context("failed to acquire daemon lock");
            }
        }
    }

    let sock_path = socket_path(&state_dir);
    if sock_path.as_os_str().len() >= 100 {
        bail!(
            "state_dir socket path too long for Unix domain socket ({} bytes): {}",
            sock_path.as_os_str().len(),
            sock_path.display()
        );
    }

    match std::fs::symlink_metadata(&sock_path) {
        Ok(meta) => {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            let current_uid = unsafe { libc::geteuid() };
            if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
                bail!(
                    "refusing to replace non-socket daemon path {}",
                    sock_path.display()
                );
            }
            if meta.uid() != current_uid {
                bail!(
                    "refusing to replace daemon socket owned by uid {}: {}",
                    meta.uid(),
                    sock_path.display()
                );
            }
            std::fs::remove_file(&sock_path)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }

    let listener = UnixListener::bind(&sock_path)
        .with_context(|| format!("failed to bind daemon socket {}", sock_path.display()))?;
    std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))?;

    let sock_guard = SocketCleanupGuard {
        sock_path: sock_path.clone(),
    };

    crate::daemon::record_startup_executable_identity();
    let started_at = Instant::now();
    let pool = Arc::new(SlotPool::default());
    let search_pool = Arc::new(SearchHttpPool::default());
    let digest_buffer = Arc::new(DigestBuffer::default());
    let conn_sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let active_requests = Arc::new(AtomicUsize::new(0));
    let requests_served = Arc::new(AtomicU64::new(0));
    let idle_notify = Arc::new(Notify::new());
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let mut tasks = JoinSet::new();

    crate::log::info!(
        "daemon ready pid={} version={} build_id={} protocol={} idle_timeout_secs={} cronet={}",
        std::process::id(),
        env!("CARGO_PKG_VERSION"),
        BUILD_ID,
        PROTOCOL_VERSION,
        idle_timeout.as_secs(),
        cfg!(feature = "cronet"),
    );

    let idle_sleep = tokio::time::sleep(idle_timeout);
    tokio::pin!(idle_sleep);

    let stop_reason = loop {
        while tasks.try_join_next().is_some() {}

        let is_idle = active_requests.load(Ordering::Acquire) == 0;
        tokio::select! {
            _ = shutdown_signal() => {
                let _ = shutdown_tx.send(true);
                break "signal";
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break "rpc_shutdown";
                }
            }
            _ = idle_notify.notified() => {
                if active_requests.load(Ordering::Acquire) == 0 {
                    idle_sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                }
            }
            _ = &mut idle_sleep, if is_idle => {
                break "idle_timeout";
            }
            res = listener.accept() => {
                match res {
                    Ok((stream, _)) => {
                        if active_requests.load(Ordering::Acquire) == 0 {
                            idle_sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                        }
                        let Ok(conn_permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                            crate::log::warn!(
                                "daemon connection limit reached (max {}); rejecting connection",
                                MAX_CONCURRENT_CONNECTIONS
                            );
                            let (_, mut write_half) = stream.into_split();
                            let hdr = DaemonResponseHeader::err(
                                "daemon connection limit reached; retry shortly",
                                Some(TransportErrorKind::Network),
                                None,
                            );
                            let _ = tokio::time::timeout(
                                Duration::from_millis(100),
                                write_frame(&mut write_half, &hdr, &[]),
                            )
                            .await;
                            continue;
                        };
                        let state_dir_c = state_dir.clone();
                        let pool_c = Arc::clone(&pool);
                        let search_pool_c = Arc::clone(&search_pool);
                        let digest_buffer_c = Arc::clone(&digest_buffer);
                        let active_c = Arc::clone(&active_requests);
                        let served_c = Arc::clone(&requests_served);
                        let notify_c = Arc::clone(&idle_notify);
                        let shutdown_tx_c = shutdown_tx.clone();
                        tasks.spawn(async move {
                            let _conn_permit = conn_permit;
                            if let Err(err) = handle_connection(
                                stream,
                                state_dir_c,
                                pool_c,
                                search_pool_c,
                                digest_buffer_c,
                                active_c,
                                served_c,
                                notify_c,
                                shutdown_tx_c,
                                started_at,
                                verbose,
                            )
                            .await
                            {
                                crate::log::debug!("daemon connection ended with error: {}", err);
                            }
                        });
                    }
                    Err(err) => {
                        crate::log::error!("daemon accept failed: {}", err);
                        break "accept_error";
                    }
                }
            }
        }
    };

    // Unlink socket before dropping listener so clients see NotFound immediately.
    drop(sock_guard);
    drop(listener);

    let mut drain_aborted = false;
    let drain_fut = async { while tasks.join_next().await.is_some() {} };
    if tokio::time::timeout(DRAIN_TIMEOUT, drain_fut)
        .await
        .is_err()
    {
        drain_aborted = true;
        crate::log::warn!(
            "daemon shutdown drain timed out after {}s; aborting remaining tasks",
            DRAIN_TIMEOUT.as_secs()
        );
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }

    crate::log::info!(
        "daemon stopped pid={} uptime_secs={} reason={} drain={} requests_served={}",
        std::process::id(),
        started_at.elapsed().as_secs(),
        stop_reason,
        if drain_aborted {
            "timeout_aborted"
        } else {
            "clean"
        },
        requests_served.load(Ordering::Relaxed),
    );

    drop(pool);
    drop(lock_file);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_connection(
    stream: UnixStream,
    state_dir: PathBuf,
    pool: Arc<SlotPool>,
    search_pool: Arc<SearchHttpPool>,
    digest_buffer: Arc<DigestBuffer>,
    active_requests: Arc<AtomicUsize>,
    requests_served: Arc<AtomicU64>,
    idle_notify: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
    started_at: Instant,
    verbose: bool,
) -> Result<()> {
    let cred = stream
        .peer_cred()
        .context("failed to read daemon client peer credentials")?;
    let expected_uid = unsafe { libc::geteuid() };
    if cred.uid() != expected_uid {
        bail!(
            "refusing daemon connection from uid {} (expected {})",
            cred.uid(),
            expected_uid
        );
    }

    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let line = match tokio::time::timeout(
        HEADER_READ_TIMEOUT,
        read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES),
    )
    .await
    {
        Ok(Ok(Some(line))) => line,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(err)) => {
            let hdr = DaemonResponseHeader::err(
                format!("invalid daemon request frame: {}", err),
                Some(TransportErrorKind::ProtocolMismatch),
                None,
            );
            let _ = write_frame(&mut write_half, &hdr, &[]).await;
            return Ok(());
        }
        Err(_) => {
            let hdr = DaemonResponseHeader::err(
                "timed out reading daemon request",
                Some(TransportErrorKind::Timeout),
                None,
            );
            let _ = write_frame(&mut write_half, &hdr, &[]).await;
            return Ok(());
        }
    };

    let req: DaemonRequest = match serde_json::from_str(line.trim()) {
        Ok(req) => req,
        Err(err) => {
            let hdr = DaemonResponseHeader::err(
                format!("invalid daemon request: {}", err),
                Some(TransportErrorKind::ProtocolMismatch),
                None,
            );
            let _ = write_frame(&mut write_half, &hdr, &[]).await;
            return Ok(());
        }
    };

    match req {
        DaemonRequest::Ping => {
            let (cronet_slots, cef_renderers_alive) = pool.stats();
            let mut hdr = DaemonResponseHeader::ok_empty();
            hdr.pid = Some(std::process::id());
            hdr.active_requests = Some(active_requests.load(Ordering::Acquire));
            hdr.cronet_slots = Some(cronet_slots);
            hdr.cef_renderers_alive = Some(cef_renderers_alive);
            write_frame(&mut write_half, &hdr, &[]).await?;
            Ok(())
        }
        DaemonRequest::Shutdown { expected_build_id } => {
            if expected_build_id
                .as_deref()
                .is_some_and(|id| id != BUILD_ID)
            {
                let hdr = DaemonResponseHeader::version_mismatch(
                    "daemon build_id mismatch on conditional shutdown",
                );
                let _ = write_frame(&mut write_half, &hdr, &[]).await;
                return Ok(());
            }
            let hdr = DaemonResponseHeader::ok_empty();
            let _ = write_frame(&mut write_half, &hdr, &[]).await;
            let _ = shutdown_tx.send(true);
            Ok(())
        }
        DaemonRequest::HttpGet {
            url,
            proxy,
            timeout_ms,
            max_body_bytes,
            accept_markdown,
            referer,
            subresource_dest,
            web_bot_auth,
            disable_redirects,
            if_none_match,
            if_modified_since,
            stateless_anonymous,
            pdf_max_body_bytes,
            expected_protocol_version,
            expected_build_id,
        } => {
            if is_version_mismatch(expected_protocol_version, expected_build_id.as_deref()) {
                let hdr = version_mismatch_header(&active_requests, started_at);
                let _ = write_frame(&mut write_half, &hdr, &[]).await;
                return Ok(());
            }
            requests_served.fetch_add(1, Ordering::Relaxed);
            let _active = ActiveRequestGuard::new(active_requests, idle_notify);
            let timeout = Duration::from_millis(timeout_ms.max(1));
            let (slot, _lease) = match pool
                .acquire(&state_dir, proxy.as_deref(), timeout, verbose)
                .await
            {
                Ok(pair) => pair,
                Err(err) => {
                    let hdr = DaemonResponseHeader::err(err.to_string(), None, None);
                    let _ = write_frame(&mut write_half, &hdr, &[]).await;
                    return Ok(());
                }
            };

            let opts = RequestHeaderOptions {
                accept_markdown,
                referer,
                subresource_dest,
                web_bot_auth,
                disable_redirects,
                if_none_match,
                if_modified_since,
                stateless_anonymous,
                public_only: false,
                pdf_max_body_bytes,
                ..Default::default()
            };
            let get_fut =
                slot.client
                    .get_with_request_options(&url, timeout, max_body_bytes, &opts);
            tokio::select! {
                biased;
                _ = wait_for_client_disconnect(&mut reader) => {
                    return Ok(());
                }
                res = get_fut => {
                    match res {
                        Ok(resp) => {
                            let mut hdr = DaemonResponseHeader::ok_empty();
                            hdr.status_code = Some(resp.status);
                            hdr.final_url = Some(resp.final_url);
                            hdr.content_type = resp.content_type;
                            hdr.link_header = resp.link_header;
                            hdr.location_header = resp.location_header;
                            hdr.diagnostics = resp.diagnostics;
                            hdr.cache_evidence = Some(resp.cache_evidence);
                            hdr.body_bytes = resp.body.len();
                            let _ = write_frame(&mut write_half, &hdr, &resp.body).await;
                        }
                        Err(err) => {
                            let hdr = if let Some(too_large) = err.downcast_ref::<ResponseTooLargeError>() {
                                DaemonResponseHeader::err(
                                    err.to_string(),
                                    Some(TransportErrorKind::ResponseTooLarge),
                                    Some(too_large.limit_bytes),
                                )
                            } else if let Some(challenge) = err.downcast_ref::<ChallengeTransportError>() {
                                DaemonResponseHeader::challenge(challenge)
                            } else {
                                let kind =
                                    transport_error_kind(&err).unwrap_or(TransportErrorKind::Network);
                                DaemonResponseHeader::err(err.to_string(), Some(kind), None)
                                    .with_retryable(is_retryable_network_error(&err))
                            };
                            let _ = write_frame(&mut write_half, &hdr, &[]).await;
                        }
                    }
                }
            }
            Ok(())
        }
        DaemonRequest::CefRender {
            url,
            wait_for_selector,
            proxy,
            timeout_ms,
            reveal,
            scroll_steps,
            expected_protocol_version,
            expected_build_id,
        } => {
            if is_version_mismatch(expected_protocol_version, expected_build_id.as_deref()) {
                let hdr = version_mismatch_header(&active_requests, started_at);
                let _ = write_frame(&mut write_half, &hdr, &[]).await;
                return Ok(());
            }
            requests_served.fetch_add(1, Ordering::Relaxed);
            let _active = ActiveRequestGuard::new(active_requests, idle_notify);
            let timeout = Duration::from_millis(timeout_ms.max(1));
            let deadline = tokio::time::Instant::now() + timeout;

            let (slot, _lease) = match pool
                .acquire(&state_dir, proxy.as_deref(), timeout, verbose)
                .await
            {
                Ok(pair) => pair,
                Err(err) => {
                    let hdr = DaemonResponseHeader::err(err.to_string(), None, None);
                    let _ = write_frame(&mut write_half, &hdr, &[]).await;
                    return Ok(());
                }
            };

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                let hdr = DaemonResponseHeader::err(
                    format!("CEF render timed out after {:?}", timeout),
                    Some(TransportErrorKind::Timeout),
                    None,
                );
                let _ = write_frame(&mut write_half, &hdr, &[]).await;
                return Ok(());
            }

            let opts = CefRenderOptions {
                wait_for_selector,
                reveal,
                scroll_steps,
            };
            let render_fut = slot.cef.render(&url, &opts, remaining);
            tokio::select! {
                biased;
                _ = wait_for_client_disconnect(&mut reader) => {
                    return Ok(());
                }
                res = render_fut => {
                    match res {
                        Ok(result) => {
                            let html_bytes = result.html.as_bytes();
                            let meta_vec = match serde_json::to_vec(&result.capture_meta) {
                                Ok(v) => v,
                                Err(err) => {
                                    let hdr = DaemonResponseHeader::err(
                                        format!("failed to serialize CEF capture metadata: {err}"),
                                        Some(TransportErrorKind::ProtocolMismatch),
                                        None,
                                    );
                                    let _ = write_frame(&mut write_half, &hdr, &[]).await;
                                    return Ok(());
                                }
                            };
                            let mut combined =
                                Vec::with_capacity(html_bytes.len() + meta_vec.len());
                            combined.extend_from_slice(html_bytes);
                            combined.extend_from_slice(&meta_vec);
                            let mut hdr = DaemonResponseHeader::ok_empty();
                            hdr.status_code = Some(result.status_code);
                            hdr.final_url = Some(result.final_url);
                            hdr.content_type = Some("text/html".to_string());
                            hdr.meta_bytes = meta_vec.len();
                            hdr.body_bytes = combined.len();
                            let _ = write_frame(&mut write_half, &hdr, &combined).await;
                        }
                        Err(err) => {
                            let startup_failure = cef_startup_failure_kind(&err);
                            let limit_bytes = err
                                .downcast_ref::<ResponseTooLargeError>()
                                .map(|e| e.limit_bytes);
                            let kind = if startup_failure.is_some() {
                                TransportErrorKind::LoadError
                            } else if limit_bytes.is_some() {
                                TransportErrorKind::ResponseTooLarge
                            } else {
                                transport_error_kind(&err).unwrap_or(TransportErrorKind::Network)
                            };
                            let hdr =
                                DaemonResponseHeader::err(err.to_string(), Some(kind), limit_bytes)
                                    .with_cef_startup_failure(startup_failure);
                            let _ = write_frame(&mut write_half, &hdr, &[]).await;
                        }
                    }
                }
            }
            Ok(())
        }
        DaemonRequest::DigestLookup {
            proxy_key,
            request_url,
            class_key,
            sha256,
            expected_protocol_version,
            expected_build_id,
        } => {
            if is_version_mismatch(expected_protocol_version, expected_build_id.as_deref()) {
                let hdr = DaemonResponseHeader::version_mismatch("daemon version mismatch");
                let _ = write_frame(&mut write_half, &hdr, &[]).await;
                return Ok(());
            }
            let _active = ActiveRequestGuard::new(active_requests, idle_notify);
            if !is_valid_digest_key(&proxy_key, &request_url, &class_key, &sha256) {
                let _ = write_frame(&mut write_half, &DaemonResponseHeader::ok_empty(), &[]).await;
                return Ok(());
            }
            let key = DigestBufferKey {
                proxy_key,
                request_url,
                class_key,
                sha256: sha256.to_ascii_lowercase(),
            };
            if let Some((body, meta_json)) = digest_buffer.lookup(&key, Instant::now()) {
                let mut combined = Vec::with_capacity(body.len() + meta_json.len());
                combined.extend_from_slice(&body);
                combined.extend_from_slice(&meta_json);
                let mut hdr = DaemonResponseHeader::ok_empty();
                hdr.body_bytes = combined.len();
                hdr.meta_bytes = meta_json.len();
                let _ = write_frame(&mut write_half, &hdr, &combined).await;
            } else {
                let _ = write_frame(&mut write_half, &DaemonResponseHeader::ok_empty(), &[]).await;
            }
            Ok(())
        }
        DaemonRequest::DigestStore {
            proxy_key,
            request_url,
            class_key,
            sha256,
            body_bytes,
            meta_bytes,
            expected_protocol_version,
            expected_build_id,
        } => {
            if is_version_mismatch(expected_protocol_version, expected_build_id.as_deref()) {
                let hdr = DaemonResponseHeader::version_mismatch("daemon version mismatch");
                let _ = write_frame(&mut write_half, &hdr, &[]).await;
                return Ok(());
            }
            let _active = ActiveRequestGuard::new(active_requests, idle_notify);
            if !is_valid_digest_key(&proxy_key, &request_url, &class_key, &sha256)
                || body_bytes > MAX_DIGEST_ENTRY_BYTES
                || meta_bytes == 0
                || meta_bytes > MAX_DIGEST_META_BYTES
            {
                let hdr = DaemonResponseHeader::err(
                    "invalid digest store frame",
                    Some(TransportErrorKind::ProtocolMismatch),
                    None,
                );
                let _ = write_frame(&mut write_half, &hdr, &[]).await;
                return Ok(());
            }
            let mut body = vec![0u8; body_bytes];
            let mut meta_json = vec![0u8; meta_bytes];
            let read_res = tokio::time::timeout(HEADER_READ_TIMEOUT, async {
                if body_bytes > 0 {
                    reader.read_exact(&mut body).await?;
                }
                reader.read_exact(&mut meta_json).await
            })
            .await;
            match read_res {
                Ok(Ok(_)) => {
                    let digest_ok = crate::fetch::sha256_hex(&body).eq_ignore_ascii_case(&sha256);
                    let meta_ok = serde_json::from_slice::<DigestBufferMetadata>(&meta_json)
                        .is_ok_and(|meta| {
                            crate::policy::page_cache::cache_urls_safe(
                                &meta.request_url,
                                &meta.final_url,
                                meta.extract_base_url.as_deref(),
                                &meta.redirect_urls,
                            )
                        });
                    if digest_ok && meta_ok {
                        let key = DigestBufferKey {
                            proxy_key,
                            request_url,
                            class_key,
                            sha256: sha256.to_ascii_lowercase(),
                        };
                        digest_buffer.store(key, body, meta_json, Instant::now());
                    }
                    let _ =
                        write_frame(&mut write_half, &DaemonResponseHeader::ok_empty(), &[]).await;
                }
                Ok(Err(err)) => {
                    let hdr = DaemonResponseHeader::err(
                        format!("failed reading digest store payload: {err}"),
                        Some(TransportErrorKind::ProtocolMismatch),
                        None,
                    );
                    let _ = write_frame(&mut write_half, &hdr, &[]).await;
                }
                Err(_) => {
                    let hdr = DaemonResponseHeader::err(
                        "timed out reading digest store payload",
                        Some(TransportErrorKind::Timeout),
                        None,
                    );
                    let _ = write_frame(&mut write_half, &hdr, &[]).await;
                }
            }
            Ok(())
        }
        DaemonRequest::SearchHttp {
            method,
            url,
            headers,
            body_bytes,
            timeout_ms,
            max_body_bytes,
            expected_protocol_version,
            expected_build_id,
        } => {
            if is_version_mismatch(expected_protocol_version, expected_build_id.as_deref()) {
                let hdr = version_mismatch_header(&active_requests, started_at);
                let _ = write_frame(&mut write_half, &hdr, &[]).await;
                return Ok(());
            }
            if !matches!(method.as_str(), "GET" | "POST")
                || headers.len() > MAX_SEARCH_HEADER_COUNT
                || body_bytes > MAX_SEARCH_REQUEST_BODY_BYTES
                || max_body_bytes == 0
                || max_body_bytes > MAX_FRAME_BODY_BYTES
            {
                let hdr = DaemonResponseHeader::err(
                    "invalid search HTTP daemon request",
                    Some(TransportErrorKind::ProtocolMismatch),
                    None,
                );
                let _ = write_frame(&mut write_half, &hdr, &[]).await;
                return Ok(());
            }
            let Ok(parsed_url) = url::Url::parse(&url) else {
                let hdr = DaemonResponseHeader::err(
                    "invalid search HTTP URL",
                    Some(TransportErrorKind::ProtocolMismatch),
                    None,
                );
                let _ = write_frame(&mut write_half, &hdr, &[]).await;
                return Ok(());
            };
            if !matches!(parsed_url.scheme(), "http" | "https") {
                let hdr = DaemonResponseHeader::err(
                    "unsupported search HTTP URL scheme",
                    Some(TransportErrorKind::ProtocolMismatch),
                    None,
                );
                let _ = write_frame(&mut write_half, &hdr, &[]).await;
                return Ok(());
            }
            let mut req_body = vec![0u8; body_bytes];
            if body_bytes > 0 {
                match tokio::time::timeout(HEADER_READ_TIMEOUT, reader.read_exact(&mut req_body))
                    .await
                {
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        let hdr = DaemonResponseHeader::err(
                            format!("failed reading search HTTP body: {err}"),
                            Some(TransportErrorKind::ProtocolMismatch),
                            None,
                        );
                        let _ = write_frame(&mut write_half, &hdr, &[]).await;
                        return Ok(());
                    }
                    Err(_) => {
                        let hdr = DaemonResponseHeader::err(
                            "timed out reading search HTTP body",
                            Some(TransportErrorKind::Timeout),
                            None,
                        );
                        let _ = write_frame(&mut write_half, &hdr, &[]).await;
                        return Ok(());
                    }
                }
            }

            requests_served.fetch_add(1, Ordering::Relaxed);
            let _active = ActiveRequestGuard::new(active_requests, idle_notify);
            let timeout = Duration::from_millis(timeout_ms.max(1));
            let client = match search_pool.get_or_init() {
                Ok(client) => client,
                Err(err) => {
                    let hdr = DaemonResponseHeader::err(
                        format!("failed to initialize search HTTP pool: {err}"),
                        Some(TransportErrorKind::Network),
                        None,
                    );
                    let _ = write_frame(&mut write_half, &hdr, &[]).await;
                    return Ok(());
                }
            };

            let mut req_builder = if method == "POST" {
                client.post(&url)
            } else {
                client.get(&url)
            };
            req_builder = req_builder.timeout(timeout);
            for (name, value) in headers {
                req_builder = req_builder.header(name, value);
            }
            if !req_body.is_empty() {
                req_builder = req_builder.body(req_body);
            }

            let exec_fut = async {
                use crate::transport::http1::header::{CONTENT_LENGTH, CONTENT_TYPE, RETRY_AFTER};
                let mut resp = req_builder.send().await.map_err(|err| {
                    let err = anyhow::Error::new(err.without_url());
                    if let Some(redir) = err
                        .chain()
                        .find_map(|c| c.downcast_ref::<crate::context::SearchRedirectError>())
                    {
                        return (TransportErrorKind::RedirectBlocked, redir.to_string(), None);
                    }
                    (TransportErrorKind::Network, err.to_string(), None)
                })?;

                let status_code = resp.status().as_u16();
                let content_type = resp
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let mut response_headers = Vec::new();
                for name in [
                    RETRY_AFTER,
                    "x-ratelimit-limit",
                    "x-ratelimit-remaining",
                    "x-ratelimit-reset",
                ] {
                    if let Some(val) = resp.headers().get(name).and_then(|v| v.to_str().ok()) {
                        response_headers.push((name.to_string(), val.to_string()));
                    }
                }

                let body = if resp.status().is_success() {
                    let is_encoded =
                        crate::transport::encoding::parse_content_encodings(resp.headers())
                            .ok()
                            .flatten()
                            .is_some();
                    if !is_encoded
                        && resp
                            .headers()
                            .get(CONTENT_LENGTH)
                            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
                            .is_some_and(|len| len > max_body_bytes as u64)
                    {
                        return Err((
                            TransportErrorKind::ResponseTooLarge,
                            format!("search response exceeded {max_body_bytes} byte limit"),
                            Some(max_body_bytes),
                        ));
                    }
                    crate::transport::encoding::read_http1_body_bounded(&mut resp, max_body_bytes)
                        .await
                        .map_err(|err| match err {
                            crate::transport::encoding::BodyReadError::TooLarge { .. } => (
                                TransportErrorKind::ResponseTooLarge,
                                format!("search response exceeded {max_body_bytes} byte limit"),
                                Some(max_body_bytes),
                            ),
                            crate::transport::encoding::BodyReadError::Transport(err) => (
                                TransportErrorKind::Network,
                                err.without_url().to_string(),
                                None,
                            ),
                            crate::transport::encoding::BodyReadError::Decode(msg)
                            | crate::transport::encoding::BodyReadError::UnsupportedEncoding(
                                msg,
                            ) => (TransportErrorKind::Network, msg, None),
                        })?
                } else if status_code == 400 {
                    crate::transport::encoding::read_http1_body_bounded(&mut resp, 8 * 1024)
                        .await
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };

                Ok((status_code, content_type, response_headers, body))
            };

            tokio::select! {
                biased;
                _ = wait_for_client_disconnect(&mut reader) => {
                    return Ok(());
                }
                res = exec_fut => {
                    match res {
                        Ok((status_code, content_type, response_headers, body)) => {
                            let mut hdr = DaemonResponseHeader::ok_empty();
                            hdr.status_code = Some(status_code);
                            hdr.content_type = content_type;
                            hdr.response_headers = response_headers;
                            hdr.body_bytes = body.len();
                            let _ = write_frame(&mut write_half, &hdr, &body).await;
                        }
                        Err((kind, msg, limit)) => {
                            let hdr = DaemonResponseHeader::err(msg, Some(kind), limit);
                            let _ = write_frame(&mut write_half, &hdr, &[]).await;
                        }
                    }
                }
            }
            Ok(())
        }
    }
}

fn is_version_mismatch(
    expected_protocol_version: Option<u32>,
    expected_build_id: Option<&str>,
) -> bool {
    expected_protocol_version.is_some_and(|v| v != PROTOCOL_VERSION)
        || expected_build_id.is_some_and(|id| id != BUILD_ID)
}

fn version_mismatch_header(
    active_requests: &AtomicUsize,
    started_at: Instant,
) -> DaemonResponseHeader {
    let mut hdr = DaemonResponseHeader::version_mismatch("daemon version mismatch");
    hdr.active_requests = Some(active_requests.load(Ordering::Acquire));
    hdr.uptime_secs = Some(started_at.elapsed().as_secs());
    hdr.daemon_exe_current = Some(super::client::daemon_self_exe_is_current());
    hdr
}

async fn wait_for_client_disconnect<R: tokio::io::AsyncRead + Unpin>(reader: &mut R) {
    let mut buf = [0u8; 64];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut sigterm = signal(SignalKind::terminate()).ok();
    match sigterm {
        Some(ref mut term) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        None => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

#[cfg(test)]
mod digest_buffer_tests {
    use super::*;

    fn key(proxy: &str, url: &str, class: &str, digest_char: char) -> DigestBufferKey {
        DigestBufferKey {
            proxy_key: proxy.to_string(),
            request_url: url.to_string(),
            class_key: class.to_string(),
            sha256: std::iter::repeat_n(digest_char, 64).collect(),
        }
    }

    #[test]
    fn digest_buffer_isolates_keys_and_enforces_lru_count_and_byte_caps() {
        let base = Instant::now();
        let buf = DigestBuffer::new(2, 200, Duration::from_secs(60));
        let k1 = key("direct", "https://example.com/a", "c1", 'a');
        let k2 = key("direct", "https://example.com/b", "c1", 'b');
        let k3 = key("direct", "https://example.com/c", "c1", 'c');
        let k1_other_proxy = key("proxy-1234", "https://example.com/a", "c1", 'a');
        let k1_other_class = key("direct", "https://example.com/a", "c2", 'a');

        assert!(buf.store(k1.clone(), vec![1u8; 40], b"{}".to_vec(), base));
        assert!(buf.store(
            k2.clone(),
            vec![2u8; 40],
            b"{}".to_vec(),
            base + Duration::from_secs(1),
        ));
        // Touch k1 so k2 becomes the LRU entry.
        assert_eq!(
            buf.lookup(&k1, base + Duration::from_secs(2))
                .map(|(b, _)| b),
            Some(vec![1u8; 40])
        );
        // Key isolation: different proxy_key or class_key must miss.
        assert!(buf
            .lookup(&k1_other_proxy, base + Duration::from_secs(2))
            .is_none());
        assert!(buf
            .lookup(&k1_other_class, base + Duration::from_secs(2))
            .is_none());

        // Inserting k3 at max_entries=2 evicts k2 (LRU) while keeping k1.
        assert!(buf.store(
            k3.clone(),
            vec![3u8; 40],
            b"{}".to_vec(),
            base + Duration::from_secs(3),
        ));
        assert!(buf.lookup(&k2, base + Duration::from_secs(4)).is_none());
        assert!(buf.lookup(&k1, base + Duration::from_secs(4)).is_some());
        assert!(buf.lookup(&k3, base + Duration::from_secs(4)).is_some());

        // Byte-budget eviction: inserting a 160-byte entry evicts older entries to stay <= 200B.
        let k4 = key("direct", "https://example.com/d", "c1", 'd');
        assert!(buf.store(
            k4.clone(),
            vec![4u8; 160],
            b"{}".to_vec(),
            base + Duration::from_secs(5),
        ));
        assert!(buf.lookup(&k1, base + Duration::from_secs(6)).is_none());
        assert!(buf.lookup(&k3, base + Duration::from_secs(6)).is_none());
        assert_eq!(
            buf.lookup(&k4, base + Duration::from_secs(6))
                .map(|(b, _)| b.len()),
            Some(160)
        );
    }

    #[test]
    fn digest_buffer_expires_entries_at_ttl_and_rejects_oversized_payloads() {
        let base = Instant::now();
        let buf = DigestBuffer::new(4, 1024, Duration::from_secs(10));
        let k1 = key("direct", "https://example.com/ttl", "c1", '1');
        assert!(buf.store(k1.clone(), b"hello".to_vec(), b"{}".to_vec(), base));
        assert!(buf.lookup(&k1, base + Duration::from_secs(9)).is_some());
        assert!(buf.lookup(&k1, base + Duration::from_secs(10)).is_none());

        // Entry larger than max_total_bytes or empty metadata is rejected.
        let k2 = key("direct", "https://example.com/big", "c1", '2');
        assert!(!buf.store(k2.clone(), vec![0u8; 2048], b"{}".to_vec(), base));
        assert!(!buf.store(k2, b"ok".to_vec(), Vec::new(), base));
    }
}
