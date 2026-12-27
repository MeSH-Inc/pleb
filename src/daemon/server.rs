use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{watch, Notify};
use tokio::task::JoinSet;

use super::admission::{Admission, BODY_BUDGET, HEADER_READ_TIMEOUT};
use super::protocol::{
    lock_path, read_bounded_line, socket_path, storage_key, write_frame_slices_with_timeout,
    write_frame_with_timeout, DaemonRequest, DaemonResponseHeader, DigestBufferMetadata, BUILD_ID,
    DEFAULT_WRITE_TIMEOUT, MAX_DIGEST_ENTRY_BYTES, MAX_DIGEST_META_BYTES, MAX_FRAME_BODY_BYTES,
    MAX_HEADER_LINE_BYTES, MAX_SEARCH_HEADER_COUNT, MAX_SEARCH_REQUEST_BODY_BYTES,
    PROTOCOL_VERSION,
};
use crate::fs_private::{ensure_cache_dir_tag, ensure_private_dir, open_private_lock_file};
use crate::transport::cef::{
    clamp_disk_cache_size_bytes, CefRenderOptions, CefRenderer, DEFAULT_DISK_CACHE_SIZE_BYTES,
};
use crate::transport::{DaemonStorage, RequestHeaderOptions, TransportClient, TransportErrorKind};

const MAX_PROXY_SLOTS: usize = 4;
const DEFAULT_CEF_MAX_SLOTS: usize = 2;
const MAX_CEF_SLOTS: usize = 4;
const CEF_SECONDARY_IDLE_REAP_INTERVAL: Duration = Duration::from_secs(10);
const CEF_SECONDARY_SLOT_IDLE_REAP: Duration = Duration::from_secs(60);
const MAX_CONCURRENT_CONNECTIONS: usize = 64;

fn configured_cef_max_slots() -> usize {
    std::env::var("PLEB_CEF_MAX_SLOTS")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .map_or(DEFAULT_CEF_MAX_SLOTS, |n| n.clamp(1, MAX_CEF_SLOTS))
}

fn cef_slot_disk_cache_bytes(max_slots: usize) -> u64 {
    let divisor = max_slots.clamp(1, MAX_CEF_SLOTS) as u64;
    clamp_disk_cache_size_bytes(DEFAULT_DISK_CACHE_SIZE_BYTES / divisor)
}
const LOCK_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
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

struct DigestPayload {
    body: Vec<u8>,
    meta_json: Vec<u8>,
}

impl DigestPayload {
    fn byte_len(&self) -> usize {
        self.body.len().saturating_add(self.meta_json.len())
    }
}

struct DigestBufferEntry {
    payload: Arc<DigestPayload>,
    stored_at: Instant,
    last_used: Instant,
}

impl DigestBufferEntry {
    fn byte_len(&self) -> usize {
        self.payload.byte_len()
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
                payload: Arc::new(DigestPayload { body, meta_json }),
                stored_at: now,
                last_used: now,
            },
        );
        true
    }

    fn lookup(&mut self, key: &DigestBufferKey, now: Instant) -> Option<Arc<DigestPayload>> {
        self.prune_expired(now);
        let entry = self.entries.get_mut(key)?;
        entry.last_used = now;
        Some(Arc::clone(&entry.payload))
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
        self.inner
            .lock()
            .is_ok_and(|mut g| g.store(key, body, meta_json, now))
    }

    fn lookup(&self, key: &DigestBufferKey, now: Instant) -> Option<Arc<DigestPayload>> {
        self.inner.lock().ok()?.lookup(key, now)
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
        if counter.fetch_add(1, Ordering::AcqRel) == 0 {
            notify.notify_one();
        }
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

/// Browser capacity covers physical lifetime, independent of request admission.
/// The renderer drops first, so a cold start cannot overtake a retiring process.
struct CefWorkerSlot {
    slot_idx: usize,
    renderer: CefRenderer,
    in_flight: AtomicUsize,
    last_used: Mutex<Instant>,
    lifetime: CefLifetime,
}

struct CefLifetime {
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    changed: Arc<Notify>,
    _storage: Option<DaemonStorage>,
}

impl Drop for CefLifetime {
    fn drop(&mut self) {
        drop(self.permit.take());
        self.changed.notify_waiters();
    }
}

enum WorkerSelection {
    Ready(CefWorkerLease),
    Retire(Arc<CefWorkerSlot>),
    Wait,
}

impl CefWorkerSlot {
    fn touch(&self) {
        if let Ok(mut ts) = self.last_used.lock() {
            *ts = Instant::now();
        }
    }

    fn last_used_at(&self) -> Instant {
        self.last_used
            .lock()
            .map(|ts| *ts)
            .unwrap_or_else(|_| Instant::now())
    }
}

struct CefWorkerLease {
    worker: Arc<CefWorkerSlot>,
}

impl CefWorkerLease {
    // Called under the pool's slots mutex after observing the worker idle.
    fn acquire(worker: &Arc<CefWorkerSlot>) -> Self {
        worker.touch();
        worker.in_flight.fetch_add(1, Ordering::AcqRel);
        Self {
            worker: Arc::clone(worker),
        }
    }
}

impl Drop for CefWorkerLease {
    fn drop(&mut self) {
        self.worker.touch();
        self.worker.in_flight.fetch_sub(1, Ordering::AcqRel);
        self.worker.lifetime.changed.notify_waiters();
    }
}

type DirectClientBuilder =
    Arc<dyn Fn(PathBuf, Option<String>, Duration) -> Result<Arc<TransportClient>> + Send + Sync>;

struct ProxySlot {
    state_dir: PathBuf,
    data_dir: PathBuf,
    proxy: Option<String>,
    default_timeout: Duration,
    client: Mutex<Option<Arc<TransportClient>>>,
    client_init_lock: Arc<tokio::sync::Mutex<()>>,
    cef_workers: Mutex<Vec<Arc<CefWorkerSlot>>>,
    in_flight: Arc<AtomicUsize>,
    last_used: Mutex<Instant>,
}

impl ProxySlot {
    async fn get_or_init_client(self: &Arc<Self>, pool: &SlotPool) -> Result<Arc<TransportClient>> {
        if let Ok(guard) = self.client.lock() {
            if let Some(ref client) = *guard {
                return Ok(Arc::clone(client));
            }
        }
        let init_guard = Arc::clone(&self.client_init_lock).lock_owned().await;
        if let Ok(guard) = self.client.lock() {
            if let Some(ref client) = *guard {
                return Ok(Arc::clone(client));
            }
        }
        let state_dir = self.state_dir.clone();
        let data_dir = self.data_dir.clone();
        let proxy = self.proxy.clone();
        let default_timeout = self.default_timeout;
        let builder = pool.direct_client_builder.clone();
        // Cancellation must not release initialization or eviction exclusion
        // before the blocking worker has published (or destroyed) its client.
        let slot = Arc::clone(self);
        let lease = SlotLease::acquire(&slot.in_flight);
        let storage = pool.storage.clone();
        tokio::task::spawn_blocking(move || {
            let (_init_guard, _lease, _storage) = (init_guard, lease, storage);
            let client = (|| -> Result<Arc<TransportClient>> {
                let data_root = state_dir.join("data");
                ensure_private_dir(&data_root)?;
                ensure_cache_dir_tag(&data_root);
                ensure_private_dir(&data_dir)?;
                if let Some(builder) = builder {
                    builder(data_dir, proxy, default_timeout)
                } else {
                    Ok(Arc::new(TransportClient::new_direct(
                        &data_dir,
                        proxy.as_deref(),
                        default_timeout,
                    )?))
                }
            })()?;
            #[cfg(feature = "cronet")]
            if let Some(owner) = &_storage {
                client.retain_daemon_storage(owner.clone());
            }
            let mut guard = slot
                .client
                .lock()
                .map_err(|_| anyhow::anyhow!("daemon HTTP client lock poisoned"))?;
            *guard = Some(Arc::clone(&client));
            Ok(client)
        })
        .await
        .map_err(|err| anyhow::anyhow!("failed to construct daemon HTTP client: {err}"))?
    }

    fn live_cef_count(&self) -> usize {
        let Ok(workers) = self.cef_workers.lock() else {
            return 0;
        };
        workers
            .iter()
            .filter(|w| w.renderer.has_live_process())
            .count()
    }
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
        let client = crate::transport::http1::build_search_http_client(
            Duration::from_secs(30),
            crate::transport::ProxyPolicy::Direct,
        )?;
        *guard = Some(client.clone());
        Ok(client)
    }
}

struct SlotPool {
    slots: Mutex<HashMap<String, Arc<ProxySlot>>>,
    /// Serializes `ProxySlot` construction/eviction asynchronously so two concurrent requests
    /// never start duplicate Cronet engines on the same `storage_path` directory.
    init_lock: tokio::sync::Mutex<()>,
    cef_lifetimes: Arc<tokio::sync::Semaphore>,
    cef_changed: Arc<Notify>,
    cef_max_slots: usize,
    cef_slot_disk_cache_bytes: u64,
    cef_semaphore: Arc<tokio::sync::Semaphore>,
    direct_client_builder: Option<DirectClientBuilder>,
    // Last field outlives users of the pool during normal and cancelled shutdown.
    storage: Option<DaemonStorage>,
}

impl SlotPool {
    #[cfg(test)]
    fn new(cef_max_slots: usize) -> Self {
        Self::with_client_builder(cef_max_slots, None, None)
    }

    fn with_client_builder(
        cef_max_slots: usize,
        direct_client_builder: Option<DirectClientBuilder>,
        storage: Option<DaemonStorage>,
    ) -> Self {
        let clamped = cef_max_slots.clamp(1, MAX_CEF_SLOTS);
        Self {
            slots: Mutex::new(HashMap::new()),
            init_lock: tokio::sync::Mutex::new(()),
            cef_lifetimes: Arc::new(tokio::sync::Semaphore::new(clamped)),
            cef_changed: Arc::new(Notify::new()),
            cef_max_slots: clamped,
            cef_slot_disk_cache_bytes: cef_slot_disk_cache_bytes(clamped),
            cef_semaphore: Arc::new(tokio::sync::Semaphore::new(clamped)),
            storage,
            direct_client_builder,
        }
    }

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
                    // The direct slot is the only persistent engine. Retain it
                    // until shutdown so no other engine can open the same data.
                    .filter(|(_, s)| !cfg!(feature = "cronet") || s.proxy.is_some())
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
            let storage = self.storage.clone();
            tokio::task::spawn_blocking(move || drop((discarded, storage)));
        }

        let data_dir = state_dir.join("data").join(&key);
        let new_slot = Arc::new(ProxySlot {
            state_dir: state_dir.to_path_buf(),
            data_dir,
            proxy: normalized_proxy.map(str::to_string),
            default_timeout,
            client: Mutex::new(None),
            client_init_lock: Arc::new(tokio::sync::Mutex::new(())),
            cef_workers: Mutex::new(Vec::new()),
            in_flight: Arc::new(AtomicUsize::new(0)),
            last_used: Mutex::new(Instant::now()),
        });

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

    async fn acquire_cef_worker(
        &self,
        state_dir: &Path,
        proxy_key: &str,
        proxy_slot: &Arc<ProxySlot>,
        proxy: Option<&str>,
        verbose: bool,
    ) -> Result<CefWorkerLease> {
        loop {
            // Register before selection to avoid losing the last release
            // between checking capacity and parking this waiter.
            let changed = self.cef_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            match self.select_cef_worker(state_dir, proxy_key, proxy_slot, proxy, verbose)? {
                WorkerSelection::Ready(lease) => return Ok(lease),
                WorkerSelection::Retire(worker) => {
                    tokio::task::spawn_blocking(move || drop(worker));
                }
                WorkerSelection::Wait => {}
            }
            changed.await;
        }
    }

    fn try_reserve_cef_lifetime(&self) -> Option<CefLifetime> {
        Some(CefLifetime {
            permit: Some(self.cef_lifetimes.clone().try_acquire_owned().ok()?),
            changed: self.cef_changed.clone(),
            _storage: self.storage.clone(),
        })
    }

    /// Hold one lock order (slots, then one worker list) for selection only.
    /// No shutdown, process launch, filesystem operation or await inside it.
    fn select_cef_worker(
        &self,
        state_dir: &Path,
        proxy_key: &str,
        proxy_slot: &Arc<ProxySlot>,
        proxy: Option<&str>,
        verbose: bool,
    ) -> Result<WorkerSelection> {
        let slots = self
            .slots
            .lock()
            .map_err(|_| anyhow::anyhow!("daemon slot pool lock poisoned"))?;
        {
            let mut workers = proxy_slot
                .cef_workers
                .lock()
                .map_err(|_| anyhow::anyhow!("daemon CEF worker pool lock poisoned"))?;
            if let Some(worker) = workers
                .iter()
                .filter(|worker| worker.in_flight.load(Ordering::Acquire) == 0)
                .min_by_key(|worker| worker.slot_idx)
            {
                return Ok(WorkerSelection::Ready(CefWorkerLease::acquire(worker)));
            }
            if let Some(lifetime) = self.try_reserve_cef_lifetime() {
                let slot_idx = (0..self.cef_max_slots)
                    .find(|idx| workers.iter().all(|worker| worker.slot_idx != *idx))
                    .expect("a free browser permit has an unused index");
                let worker = Arc::new(CefWorkerSlot {
                    slot_idx,
                    renderer: CefRenderer::new_direct(
                        state_dir.to_path_buf(),
                        proxy.map(str::to_string),
                        verbose,
                    )
                    .with_disk_cache_budget_if_supported(self.cef_slot_disk_cache_bytes),
                    in_flight: AtomicUsize::new(0),
                    last_used: Mutex::new(Instant::now()),
                    lifetime,
                });
                let lease = CefWorkerLease::acquire(&worker);
                workers.push(worker);
                return Ok(WorkerSelection::Ready(lease));
            }
        }

        let mut total = 0;
        let mut victim = None;
        for (key, slot) in slots.iter() {
            let workers = slot
                .cef_workers
                .lock()
                .map_err(|_| anyhow::anyhow!("daemon CEF worker pool lock poisoned"))?;
            total += workers.len();
            for (idx, worker) in workers.iter().enumerate() {
                if worker.in_flight.load(Ordering::Acquire) != 0 {
                    continue;
                }
                let priority = (
                    key == proxy_key,
                    worker.slot_idx == 0,
                    worker.last_used_at(),
                );
                if victim.as_ref().is_none_or(|(best, _, _)| priority < *best) {
                    victim = Some((priority, slot, idx));
                }
            }
        }
        // A removed worker still owns its capacity until shutdown completes.
        // Wait for that one instead of cascading additional evictions.
        if total < self.cef_max_slots {
            return Ok(WorkerSelection::Wait);
        }
        let Some((_, slot, index)) = victim else {
            return Ok(WorkerSelection::Wait);
        };
        let mut workers = slot
            .cef_workers
            .lock()
            .map_err(|_| anyhow::anyhow!("daemon CEF worker pool lock poisoned"))?;
        Ok(WorkerSelection::Retire(workers.swap_remove(index)))
    }

    fn reap_idle_secondary_cef_slots(&self, max_idle: Duration) -> usize {
        let mut reaped = Vec::new();
        if let Ok(slots_guard) = self.slots.lock() {
            for slot in slots_guard.values() {
                let Ok(mut ws) = slot.cef_workers.lock() else {
                    continue;
                };
                let mut i = 0;
                while i < ws.len() {
                    if ws[i].slot_idx > 0
                        && ws[i].in_flight.load(Ordering::Acquire) == 0
                        && ws[i].last_used_at().elapsed() >= max_idle
                    {
                        reaped.push(ws.swap_remove(i));
                    } else {
                        i += 1;
                    }
                }
            }
        }
        let count = reaped.len();
        if count > 0 {
            tokio::task::spawn_blocking(move || drop(reaped));
        }
        count
    }

    fn stats(&self) -> (usize, usize) {
        self.slots.lock().map_or((0, 0), |g| {
            (g.len(), g.values().map(|s| s.live_cef_count()).sum())
        })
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
    run_daemon_inner(state_dir, idle_timeout, verbose, DRAIN_TIMEOUT, None).await
}

async fn run_daemon_inner(
    state_dir: PathBuf,
    idle_timeout: Duration,
    verbose: bool,
    drain_timeout: Duration,
    direct_client_builder: Option<DirectClientBuilder>,
) -> Result<()> {
    ensure_private_dir(&state_dir)?;
    stop_legacy_cef_daemon(&state_dir).await;

    let lp = lock_path(&state_dir);
    let lock_file = open_private_lock_file(&lp)
        .with_context(|| format!("failed to open daemon lock file {}", lp.display()))?;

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
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let started_at = Instant::now();
    let cef_max_slots = configured_cef_max_slots();
    let cef_cache_root = state_dir.join("cef-cache");
    if ensure_private_dir(&cef_cache_root).is_ok() {
        ensure_cache_dir_tag(&cef_cache_root);
    }
    let (storage, drained) = DaemonStorage::new(lock_file);
    let pool = Arc::new(SlotPool::with_client_builder(
        cef_max_slots,
        direct_client_builder,
        Some(storage),
    ));
    let ctx = DaemonCtx {
        state_dir,
        pool: Arc::clone(&pool),
        search_pool: Arc::new(SearchHttpPool::default()),
        digest_buffer: Arc::new(DigestBuffer::default()),
        body_budget: Arc::new(tokio::sync::Semaphore::new(BODY_BUDGET)),
        active_requests: Arc::new(AtomicUsize::new(0)),
        requests_served: Arc::new(AtomicU64::new(0)),
        idle_notify: Arc::new(Notify::new()),
        shutdown_tx,
        started_at,
        verbose,
    };
    let conn_sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let in_flight_conns = Arc::new(AtomicUsize::new(0));
    let mut tasks = JoinSet::new();

    crate::log::info!(
        "daemon ready pid={} version={} build_id={} protocol={} idle_timeout_secs={} cronet={} cef_max_slots={} cef_slot_cache_bytes={}",
        std::process::id(),
        env!("CARGO_PKG_VERSION"),
        BUILD_ID,
        PROTOCOL_VERSION,
        idle_timeout.as_secs(),
        cfg!(feature = "cronet"),
        pool.cef_max_slots,
        pool.cef_slot_disk_cache_bytes,
    );

    let idle_sleep = tokio::time::sleep(idle_timeout);
    tokio::pin!(idle_sleep);
    let mut cef_reap_interval = tokio::time::interval(CEF_SECONDARY_IDLE_REAP_INTERVAL);
    cef_reap_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate initial tick so reaping starts after one interval.
    cef_reap_interval.tick().await;

    // Register signal streams once before the accept loop so signals arriving
    // between `select!` iterations are buffered instead of lost.
    use tokio::signal::unix::{signal, SignalKind};
    let mut sigterm = signal(SignalKind::terminate()).ok();
    let mut sigint = signal(SignalKind::interrupt()).ok();

    let stop_reason = loop {
        while tasks.try_join_next().is_some() {}

        let is_idle = ctx.active_requests.load(Ordering::Acquire) == 0
            && in_flight_conns.load(Ordering::Acquire) == 0;
        tokio::select! {
            _ = recv_signal(&mut sigterm) => {
                let _ = ctx.shutdown_tx.send(true);
                break "signal";
            }
            _ = recv_signal(&mut sigint) => {
                let _ = ctx.shutdown_tx.send(true);
                break "signal";
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break "rpc_shutdown";
                }
            }
            _ = ctx.idle_notify.notified() => {
                if ctx.active_requests.load(Ordering::Acquire) == 0
                    && in_flight_conns.load(Ordering::Acquire) == 0
                {
                    idle_sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                }
            }
            _ = cef_reap_interval.tick() => {
                let _ = pool.reap_idle_secondary_cef_slots(CEF_SECONDARY_SLOT_IDLE_REAP);
            }
            _ = &mut idle_sleep, if is_idle => {
                if ctx.active_requests.load(Ordering::Acquire) == 0
                    && in_flight_conns.load(Ordering::Acquire) == 0
                {
                    break "idle_timeout";
                }
                idle_sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
            }
            res = listener.accept() => {
                match res {
                    Ok((stream, _)) => {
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
                            let _ = write_frame_with_timeout(
                                &mut write_half,
                                &hdr,
                                &[],
                                Duration::from_millis(100),
                            )
                            .await;
                            continue;
                        };
                        // Increment before spawning so `idle_sleep` cannot fire between
                        // `accept()` and `handle_connection` entering its request guard.
                        let conn_guard = ActiveRequestGuard::new(
                            Arc::clone(&in_flight_conns),
                            Arc::clone(&ctx.idle_notify),
                        );
                        idle_sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                        let ctx_c = ctx.clone();
                        tasks.spawn(async move {
                            let _conn_permit = conn_permit;
                            let _conn_guard = conn_guard;
                            if let Err(err) = handle_connection(stream, ctx_c).await {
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
    if tokio::time::timeout(drain_timeout, drain_fut)
        .await
        .is_err()
    {
        drain_aborted = true;
        crate::log::warn!(
            "daemon shutdown drain timed out after {:?}; aborting remaining tasks",
            drain_timeout
        );
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }

    let requests_served = ctx.requests_served.load(Ordering::Relaxed);
    drop(ctx);
    // Reaping CEF and joining the persistent Cronet executor may block. Every
    // detached initializer holds a storage lease even after its caller exits.
    tokio::task::spawn_blocking(move || drop(pool)).await?;
    drained.closed().await;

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
        requests_served,
    );

    Ok(())
}

#[derive(Clone)]
struct DaemonCtx {
    state_dir: PathBuf,
    pool: Arc<SlotPool>,
    search_pool: Arc<SearchHttpPool>,
    digest_buffer: Arc<DigestBuffer>,
    body_budget: Arc<tokio::sync::Semaphore>,
    active_requests: Arc<AtomicUsize>,
    requests_served: Arc<AtomicU64>,
    idle_notify: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
    started_at: Instant,
    verbose: bool,
}

impl DaemonCtx {
    fn begin_request(&self) -> ActiveRequestGuard {
        ActiveRequestGuard::new(
            Arc::clone(&self.active_requests),
            Arc::clone(&self.idle_notify),
        )
    }

    async fn reject_mismatch(
        &self,
        w: &mut tokio::net::unix::OwnedWriteHalf,
        ver: Option<u32>,
        build: Option<&str>,
        with_stats: bool,
    ) -> bool {
        if !is_version_mismatch(ver, build) {
            return false;
        }
        let hdr = if with_stats {
            version_mismatch_header(&self.active_requests, self.started_at)
        } else {
            DaemonResponseHeader::version_mismatch("daemon version mismatch")
        };
        reply(w, &hdr, &[]).await;
        true
    }
}

async fn reply(w: &mut tokio::net::unix::OwnedWriteHalf, hdr: &DaemonResponseHeader, body: &[u8]) {
    match write_frame_with_timeout(w, hdr, body, DEFAULT_WRITE_TIMEOUT).await {
        Ok(()) => {}
        Err(err)
            if hdr.ok
                && crate::transport::transport_error_kind(&err)
                    == Some(TransportErrorKind::ProtocolMismatch) =>
        {
            let fallback = DaemonResponseHeader::err(
                err.to_string(),
                Some(TransportErrorKind::ProtocolMismatch),
                None,
            );
            let _ = write_frame_with_timeout(w, &fallback, &[], DEFAULT_WRITE_TIMEOUT).await;
        }
        Err(_) => {}
    }
}

async fn reply_err(
    w: &mut tokio::net::unix::OwnedWriteHalf,
    msg: impl Into<String>,
    kind: Option<TransportErrorKind>,
) {
    reply(w, &DaemonResponseHeader::err(msg, kind, None), &[]).await;
}

async fn reject_before_dispatch(
    w: &mut tokio::net::unix::OwnedWriteHalf,
    err: &anyhow::Error,
    search: bool,
) {
    let mut header = DaemonResponseHeader::from_error(err, false);
    header.search_unsent = search;
    reply(w, &header, &[]).await;
}

async fn read_body_timed(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    len: usize,
    label: &str,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    let deadline = deadline.min(tokio::time::Instant::now() + HEADER_READ_TIMEOUT);
    tokio::time::timeout_at(deadline, reader.read_exact(&mut buf))
        .await
        .map_err(|_| {
            crate::transport::TransportError::new(
                TransportErrorKind::Timeout,
                format!("timed out reading {label}"),
            )
        })?
        .map_err(|err| {
            crate::transport::TransportError::new(
                TransportErrorKind::ProtocolMismatch,
                format!("failed reading {label}: {err}"),
            )
        })?;
    Ok(buf)
}

fn remaining(deadline: tokio::time::Instant) -> Result<Duration> {
    let wait = deadline.saturating_duration_since(tokio::time::Instant::now());
    if wait.is_zero() {
        return Err(crate::transport::TransportError::new(
            TransportErrorKind::Timeout,
            "daemon request deadline expired",
        )
        .into());
    }
    Ok(wait)
}

async fn await_connected<T>(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    deadline: tokio::time::Instant,
    operation: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        _ = wait_for_client_disconnect(reader) => Err(crate::transport::TransportError::new(
            TransportErrorKind::Canceled, "daemon client disconnected",
        ).into()),
        _ = tokio::time::sleep_until(deadline) => Err(crate::transport::TransportError::new(
            TransportErrorKind::Timeout, "daemon request timed out waiting for a transport slot",
        ).into()),
        result = operation => result,
    }
}

async fn handle_connection(stream: UnixStream, ctx: DaemonCtx) -> Result<()> {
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

    let (read_half, mut w) = stream.into_split();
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
            reply_err(
                &mut w,
                format!("invalid daemon request frame: {err}"),
                Some(TransportErrorKind::ProtocolMismatch),
            )
            .await;
            return Ok(());
        }
        Err(_) => {
            reply_err(
                &mut w,
                "timed out reading daemon request",
                Some(TransportErrorKind::Timeout),
            )
            .await;
            return Ok(());
        }
    };
    let req: DaemonRequest = match serde_json::from_str(line.trim()) {
        Ok(req) => req,
        Err(err) => {
            reply_err(
                &mut w,
                format!("invalid daemon request: {err}"),
                Some(TransportErrorKind::ProtocolMismatch),
            )
            .await;
            return Ok(());
        }
    };

    if let Some((ver, build, with_stats)) = req.expected_version() {
        if ctx.reject_mismatch(&mut w, ver, build, with_stats).await {
            return Ok(());
        }
    }
    let search = matches!(req, DaemonRequest::SearchHttp { .. });
    let admission = match Admission::for_request(&req) {
        Ok(a) => a,
        Err(err) => {
            reject_before_dispatch(&mut w, &err.into(), search).await;
            return Ok(());
        }
    };
    let reservation = tokio::select! {
        biased;
        result = admission.reserve(&ctx.body_budget) => match result {
            Ok(permit) => permit,
            Err(err) => {
                reject_before_dispatch(&mut w, &err.into(), search).await;
                return Ok(());
            }
        },
        // An input payload follows a search/store header. A disconnect probe
        // must never consume the unread body.
        _ = wait_for_client_disconnect(&mut reader), if !admission.expects_payload => return Ok(()),
    };
    crate::transport::DAEMON_BODY_CAPACITY
        .scope(
            reservation,
            dispatch(req, ctx, reader, w, admission.deadline),
        )
        .await
}

async fn dispatch(
    req: DaemonRequest,
    ctx: DaemonCtx,
    mut reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    mut w: tokio::net::unix::OwnedWriteHalf,
    deadline: tokio::time::Instant,
) -> Result<()> {
    match req {
        DaemonRequest::Ping => {
            let (cronet_slots, cef_renderers_alive) = ctx.pool.stats();
            let mut hdr = DaemonResponseHeader::ok_empty();
            hdr.pid = Some(std::process::id());
            hdr.active_requests = Some(ctx.active_requests.load(Ordering::Acquire));
            hdr.cronet_slots = Some(cronet_slots);
            hdr.cef_renderers_alive = Some(cef_renderers_alive);
            write_frame_with_timeout(&mut w, &hdr, &[], DEFAULT_WRITE_TIMEOUT).await?;
        }
        DaemonRequest::Shutdown { expected_build_id } => {
            if expected_build_id
                .as_deref()
                .is_some_and(|id| id != BUILD_ID)
            {
                let hdr = DaemonResponseHeader::version_mismatch(
                    "daemon build_id mismatch on conditional shutdown",
                );
                reply(&mut w, &hdr, &[]).await;
                return Ok(());
            }
            reply(&mut w, &DaemonResponseHeader::ok_empty(), &[]).await;
            let _ = ctx.shutdown_tx.send(true);
        }
        DaemonRequest::HttpGet {
            url,
            proxy,
            max_body_bytes,
            accept_markdown,
            referer,
            subresource_dest,
            web_bot_auth,
            disable_redirects,
            if_none_match,
            if_modified_since,
            stateless_anonymous,
            named_host,
            pdf_max_body_bytes,
            ..
        } => {
            ctx.requests_served.fetch_add(1, Ordering::Relaxed);
            let active = ctx.begin_request();
            let ready = await_connected(&mut reader, deadline, async {
                let (slot, lease) = ctx
                    .pool
                    .acquire(&ctx.state_dir, proxy.as_deref(), remaining(deadline)?)
                    .await?;
                let client = slot.get_or_init_client(&ctx.pool).await?;
                Ok((slot, lease, client, remaining(deadline)?))
            })
            .await;
            let (slot, lease, client, timeout) = match ready {
                Ok(ready) => ready,
                Err(err) => {
                    drop(active);
                    reject_before_dispatch(&mut w, &err, false).await;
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
                named_host,
                public_only: false,
                pdf_max_body_bytes,
                ..Default::default()
            };
            let (hdr, body) = tokio::select! {
                biased;
                _ = wait_for_client_disconnect(&mut reader) => return Ok(()),
                res = client.get_with_request_options(&url, timeout, max_body_bytes, &opts) => match res {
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
                        (hdr, resp.body)
                    }
                    Err(err) => (DaemonResponseHeader::from_error(&err, false), Vec::new()),
                }
            };
            drop((client, slot, lease, active));
            reply(&mut w, &hdr, &body).await;
        }
        DaemonRequest::CefRender {
            url,
            wait_for_selector,
            proxy,
            reveal,
            scroll_steps,
            ..
        } => {
            ctx.requests_served.fetch_add(1, Ordering::Relaxed);
            let active = ctx.begin_request();
            let norm_proxy = proxy.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let proxy_key = storage_key(norm_proxy);
            // Admission order is payload bytes, global render slot, proxy, browser.
            let ready = await_connected(&mut reader, deadline, async {
                let cef_permit = ctx
                    .pool
                    .cef_semaphore
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| {
                        crate::transport::TransportError::new(
                            TransportErrorKind::Canceled,
                            "CEF renderer pool is shutting down",
                        )
                    })?;
                let (slot, lease) = ctx
                    .pool
                    .acquire(&ctx.state_dir, norm_proxy, remaining(deadline)?)
                    .await?;
                let worker = ctx
                    .pool
                    .acquire_cef_worker(&ctx.state_dir, &proxy_key, &slot, norm_proxy, ctx.verbose)
                    .await?;
                Ok((slot, lease, cef_permit, worker, remaining(deadline)?))
            })
            .await;
            let (slot, lease, cef_permit, worker_lease, remaining) = match ready {
                Ok(ready) => ready,
                Err(err) => {
                    drop(active);
                    reject_before_dispatch(&mut w, &err, false).await;
                    return Ok(());
                }
            };
            let opts = CefRenderOptions {
                wait_for_selector,
                reveal,
                scroll_steps,
            };
            let (hdr, html_bytes, meta_vec) = tokio::select! {
                biased;
                _ = wait_for_client_disconnect(&mut reader) => return Ok(()),
                res = worker_lease.worker.renderer.render(&url, &opts, remaining) => match res {
                    Ok(result) => match serde_json::to_vec(&result.capture_meta) {
                        Ok(meta_vec) => {
                            let html_bytes = result.html.into_bytes();
                            let mut hdr = DaemonResponseHeader::ok_empty();
                            hdr.status_code = Some(result.status_code);
                            hdr.final_url = Some(result.final_url);
                            hdr.content_type = Some("text/html".to_string());
                            hdr.diagnostics = result.diagnostic_headers;
                            hdr.meta_bytes = meta_vec.len();
                            hdr.body_bytes = html_bytes.len().saturating_add(meta_vec.len());
                            (hdr, html_bytes, meta_vec)
                        }
                        Err(err) => (
                            DaemonResponseHeader::err(
                                format!("failed to serialize CEF capture metadata: {err}"),
                                Some(TransportErrorKind::ProtocolMismatch),
                                None,
                            ),
                            Vec::new(),
                            Vec::new(),
                        ),
                    },
                    Err(err) => (DaemonResponseHeader::from_error(&err, true), Vec::new(), Vec::new()),
                }
            };
            // Release renderer slot, proxy lease, CEF permit, and active counter
            // before writing the reply frame so a slow/stalled reader never pins a slot.
            drop((worker_lease, slot, lease, cef_permit, active));
            let _ = write_frame_slices_with_timeout(
                &mut w,
                &hdr,
                &[&html_bytes, &meta_vec],
                DEFAULT_WRITE_TIMEOUT,
            )
            .await;
        }
        DaemonRequest::DigestLookup {
            proxy_key,
            request_url,
            class_key,
            sha256,
            ..
        } => {
            let active = ctx.begin_request();
            let found = is_valid_digest_key(&proxy_key, &request_url, &class_key, &sha256)
                .then(|| {
                    let key = DigestBufferKey {
                        proxy_key,
                        request_url,
                        class_key,
                        sha256: sha256.to_ascii_lowercase(),
                    };
                    ctx.digest_buffer.lookup(&key, Instant::now())
                })
                .flatten();
            drop(active);
            if let Some(payload) = found {
                let mut hdr = DaemonResponseHeader::ok_empty();
                hdr.body_bytes = payload.byte_len();
                hdr.meta_bytes = payload.meta_json.len();
                let _ = write_frame_slices_with_timeout(
                    &mut w,
                    &hdr,
                    &[&payload.body, &payload.meta_json],
                    DEFAULT_WRITE_TIMEOUT,
                )
                .await;
            } else {
                reply(&mut w, &DaemonResponseHeader::ok_empty(), &[]).await;
            }
        }
        DaemonRequest::DigestStore {
            proxy_key,
            request_url,
            class_key,
            sha256,
            body_bytes,
            meta_bytes,
            ..
        } => {
            let active = ctx.begin_request();
            if !is_valid_digest_key(&proxy_key, &request_url, &class_key, &sha256)
                || body_bytes > MAX_DIGEST_ENTRY_BYTES
                || meta_bytes == 0
                || meta_bytes > MAX_DIGEST_META_BYTES
            {
                drop(active);
                reply_err(
                    &mut w,
                    "invalid digest store frame",
                    Some(TransportErrorKind::ProtocolMismatch),
                )
                .await;
                return Ok(());
            }
            let payload = async {
                let body =
                    read_body_timed(&mut reader, body_bytes, "digest store payload", deadline)
                        .await?;
                let meta =
                    read_body_timed(&mut reader, meta_bytes, "digest store metadata", deadline)
                        .await?;
                Ok((body, meta))
            }
            .await;
            let (body, meta_json) = match payload {
                Ok(payload) => payload,
                Err(err) => {
                    drop(active);
                    reject_before_dispatch(&mut w, &err, false).await;
                    return Ok(());
                }
            };
            let digest_ok = crate::sha256_hex(&body).eq_ignore_ascii_case(&sha256);
            let meta_ok =
                serde_json::from_slice::<DigestBufferMetadata>(&meta_json).is_ok_and(|m| {
                    crate::policy::page_cache::cache_urls_safe(
                        &m.request_url,
                        &m.final_url,
                        m.extract_base_url.as_deref(),
                        &m.redirect_urls,
                    )
                });
            if digest_ok && meta_ok {
                let key = DigestBufferKey {
                    proxy_key,
                    request_url,
                    class_key,
                    sha256: sha256.to_ascii_lowercase(),
                };
                ctx.digest_buffer
                    .store(key, body, meta_json, Instant::now());
            }
            drop(active);
            reply(&mut w, &DaemonResponseHeader::ok_empty(), &[]).await;
        }
        DaemonRequest::SearchHttp {
            method,
            url,
            headers,
            body_bytes,
            max_body_bytes,
            ..
        } => {
            let bad = if !matches!(method.as_str(), "GET" | "POST")
                || headers.len() > MAX_SEARCH_HEADER_COUNT
                || body_bytes > MAX_SEARCH_REQUEST_BODY_BYTES
                || max_body_bytes == 0
                || max_body_bytes > MAX_FRAME_BODY_BYTES
            {
                Some("invalid search HTTP daemon request")
            } else {
                match url::Url::parse(&url) {
                    Err(_) => Some("invalid search HTTP URL"),
                    Ok(u) if !matches!(u.scheme(), "http" | "https") => {
                        Some("unsupported search HTTP URL scheme")
                    }
                    Ok(_) => None,
                }
            };
            let ready = async {
                if let Some(msg) = bad {
                    return Err(crate::transport::TransportError::new(
                        TransportErrorKind::ProtocolMismatch,
                        msg,
                    )
                    .into());
                }
                let req_body =
                    read_body_timed(&mut reader, body_bytes, "search HTTP body", deadline).await?;
                let client = ctx.search_pool.get_or_init()?;
                Ok((req_body, client, remaining(deadline)?))
            }
            .await;
            let (req_body, client, timeout) = match ready {
                Ok(ready) => ready,
                Err(err) => {
                    reject_before_dispatch(&mut w, &err, true).await;
                    return Ok(());
                }
            };
            ctx.requests_served.fetch_add(1, Ordering::Relaxed);
            let active = ctx.begin_request();
            let exec_fut = crate::transport::http1::search_dispatch(
                &client,
                &method,
                &url,
                headers,
                req_body,
                timeout,
                max_body_bytes,
            );
            let (hdr, body) = tokio::select! {
                biased;
                _ = wait_for_client_disconnect(&mut reader) => return Ok(()),
                res = exec_fut => match res {
                    Ok(resp) => {
                        let mut hdr = DaemonResponseHeader::ok_empty();
                        hdr.status_code = Some(resp.status_code);
                        hdr.content_type = resp.content_type;
                        hdr.response_headers = resp.response_headers;
                        hdr.body_bytes = resp.body.len();
                        (hdr, resp.body)
                    }
                    Err(err) => {
                        use crate::transport::http1::{SearchDispatchError, SearchExchangeError as E};
                        let (err, unsent) = match err {
                            SearchDispatchError::Unsent(msg) => (E::Transport(msg), true),
                            SearchDispatchError::Exchange(err) => (err, false),
                        };
                        let (kind, msg, limit, status_code) = match err {
                            E::Redirect(r) => {
                                (TransportErrorKind::RedirectBlocked, r.to_string(), None, None)
                            }
                            E::Timeout(m) => (TransportErrorKind::Timeout, m, None, None),
                            E::TooLarge {
                                status_code,
                                limit_bytes,
                            } => (
                                TransportErrorKind::ResponseTooLarge,
                                format!("search response exceeded {limit_bytes} byte limit"),
                                Some(limit_bytes),
                                Some(status_code),
                            ),
                            E::Transport(m) => (TransportErrorKind::Network, m, None, None),
                        };
                        let mut hdr = DaemonResponseHeader::err(msg, Some(kind), limit);
                        hdr.status_code = status_code;
                        hdr.search_unsent = unsent;
                        (hdr, Vec::new())
                    }
                }
            };
            drop(active);
            reply(&mut w, &hdr, &body).await;
        }
    }
    Ok(())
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

async fn recv_signal(sig: &mut Option<tokio::signal::unix::Signal>) {
    match sig {
        Some(stream) => {
            let _ = stream.recv().await;
        }
        None => std::future::pending::<()>().await,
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
                .as_deref()
                .map(|p| p.body.as_slice()),
            Some([1u8; 40].as_slice())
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
                .map(|p| p.body.len()),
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

#[cfg(test)]
mod cef_pool_tests {
    use super::*;

    #[test]
    fn cef_slot_disk_cache_budget_splits_aggregate_128_mib_ceiling() {
        assert_eq!(cef_slot_disk_cache_bytes(0), 128 * 1024 * 1024);
        assert_eq!(cef_slot_disk_cache_bytes(1), 128 * 1024 * 1024);
        assert_eq!(cef_slot_disk_cache_bytes(2), 64 * 1024 * 1024);
        assert_eq!(cef_slot_disk_cache_bytes(3), (128 * 1024 * 1024) / 3);
        assert_eq!(cef_slot_disk_cache_bytes(4), 32 * 1024 * 1024);
        assert_eq!(cef_slot_disk_cache_bytes(99), 32 * 1024 * 1024);
    }

    #[tokio::test]
    async fn retiring_browser_holds_capacity_but_does_not_block_warm_reuse() {
        let pool = SlotPool::new(2);
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-8324", std::process::id()));
        ensure_private_dir(&dir).unwrap();
        let timeout = Duration::from_secs(2);
        let a = Some("http://127.0.0.1:1001");
        let b = Some("http://127.0.0.1:1002");
        let c = Some("http://127.0.0.1:1003");
        let (old, _la) = pool.acquire(&dir, a, timeout).await.unwrap();
        let (warm, _lb) = pool.acquire(&dir, b, timeout).await.unwrap();
        let (cold, _lc) = pool.acquire(&dir, c, timeout).await.unwrap();
        let lease = pool
            .acquire_cef_worker(&dir, &storage_key(a), &old, a, false)
            .await
            .unwrap();
        let delayed_shutdown = lease.worker.clone();
        drop(lease);
        *delayed_shutdown.last_used.lock().unwrap() = Instant::now() - Duration::from_secs(120);
        let warm_key = storage_key(b);
        drop(
            pool.acquire_cef_worker(&dir, &warm_key, &warm, b, false)
                .await
                .unwrap(),
        );
        let cold_key = storage_key(c);
        let waiting = pool.acquire_cef_worker(&dir, &cold_key, &cold, c, false);
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut waiting)
                .await
                .is_err()
        );
        assert!(old.cef_workers.lock().unwrap().is_empty());
        assert!(cold.cef_workers.lock().unwrap().is_empty());
        assert_eq!(pool.cef_lifetimes.available_permits(), 0);
        let warm_lease = tokio::time::timeout(
            timeout,
            pool.acquire_cef_worker(&dir, &warm_key, &warm, b, false),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(warm_lease.worker.slot_idx, 0);
        drop(delayed_shutdown);
        let cold_lease = tokio::time::timeout(timeout, waiting)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cold_lease.worker.slot_idx, 0);
        assert_eq!(pool.cef_lifetimes.available_permits(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn reap_idle_secondary_cef_slots_keeps_primary_and_busy_secondary() {
        let pool = SlotPool::new(3);
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-8325", std::process::id()));
        ensure_private_dir(&dir).unwrap();
        let data_dir = dir.join("data").join("direct");
        ensure_private_dir(&data_dir).unwrap();

        let client =
            Arc::new(TransportClient::new_direct(&data_dir, None, Duration::from_secs(5)).unwrap());
        let old = Instant::now() - Duration::from_secs(120);
        let mk_worker = |slot_idx: usize, busy: bool| {
            Arc::new(CefWorkerSlot {
                slot_idx,
                renderer: CefRenderer::disabled(),
                in_flight: AtomicUsize::new(usize::from(busy)),
                last_used: Mutex::new(old),
                lifetime: pool.try_reserve_cef_lifetime().unwrap(),
            })
        };
        let slot = Arc::new(ProxySlot {
            state_dir: dir.clone(),
            data_dir,
            proxy: None,
            default_timeout: Duration::from_secs(5),
            client: Mutex::new(Some(client)),
            client_init_lock: Arc::new(tokio::sync::Mutex::new(())),
            cef_workers: Mutex::new(vec![
                mk_worker(0, false),
                mk_worker(1, false),
                mk_worker(2, true),
            ]),
            in_flight: Arc::new(AtomicUsize::new(1)),
            last_used: Mutex::new(old),
        });
        pool.slots
            .lock()
            .unwrap()
            .insert("direct".to_string(), Arc::clone(&slot));

        let reaped = pool.reap_idle_secondary_cef_slots(Duration::from_secs(60));
        assert_eq!(reaped, 1, "only idle secondary slot 1 should be reaped");
        let remaining_idxs: Vec<usize> = slot
            .cef_workers
            .lock()
            .unwrap()
            .iter()
            .map(|w| w.slot_idx)
            .collect();
        assert_eq!(remaining_idxs, vec![0, 2]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn daemon_lock_remains_held_until_blocking_client_init_exits_after_drain_timeout() {
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-8326", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ensure_private_dir(&dir).unwrap();

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));

        let builder: DirectClientBuilder = Arc::new(move |_, _, _| {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = release_rx.lock().unwrap().recv();
            Err(anyhow::anyhow!("delayed init aborted for test"))
        });

        let dir_srv = dir.clone();
        let srv = tokio::spawn(async move {
            run_daemon_inner(
                dir_srv,
                Duration::from_secs(30),
                false,
                Duration::from_millis(100),
                Some(builder),
            )
            .await
        });

        // Wait until daemon socket is listening.
        for _ in 0..80 {
            if super::super::client::daemon_ping(&dir).await.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // Trigger an HttpGet so `get_or_init_client` enters the delayed blocking init hook.
        let sock = socket_path(&dir);
        let mut req_stream = UnixStream::connect(&sock).await.unwrap();
        let req = DaemonRequest::HttpGet {
            url: "http://127.0.0.1:9/".into(),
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
            expected_build_id: Some(BUILD_ID.to_string()),
        };
        let encoded = format!("{}\n", serde_json::to_string(&req).unwrap());
        req_stream.write_all(encoded.as_bytes()).await.unwrap();
        req_stream.flush().await.unwrap();

        tokio::time::timeout(Duration::from_secs(3), entered_rx)
            .await
            .expect("blocking init hook entered")
            .unwrap();

        // Request shutdown, read its reply, and wait until the socket is unlinked
        // so we know the accept loop exited and entered the 100ms drain timeout.
        let mut shut_stream = UnixStream::connect(&sock).await.unwrap();
        let shut = format!(
            "{}\n",
            serde_json::to_string(&DaemonRequest::Shutdown {
                expected_build_id: None
            })
            .unwrap()
        );
        shut_stream.write_all(shut.as_bytes()).await.unwrap();
        shut_stream.flush().await.unwrap();
        let mut shut_reader = BufReader::new(shut_stream);
        let mut shut_reply = String::new();
        use tokio::io::AsyncBufReadExt as _;
        tokio::time::timeout(
            Duration::from_secs(2),
            shut_reader.read_line(&mut shut_reply),
        )
        .await
        .expect("shutdown reply")
        .unwrap();
        drop(shut_reader);
        for _ in 0..80 {
            if !sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!sock.exists(), "daemon socket must unlink upon shutdown");
        tokio::time::sleep(Duration::from_millis(260)).await;

        assert!(
            crate::fs_private::try_acquire_private_lock(&lock_path(&dir))
                .unwrap()
                .is_none(),
            "daemon.lock MUST stay held while detached spawn_blocking init is still running"
        );

        let _ = release_tx.send(());
        drop(req_stream);
        tokio::time::timeout(Duration::from_secs(5), srv)
            .await
            .expect("daemon exited after blocking init returned")
            .unwrap()
            .unwrap();
        assert!(
            crate::fs_private::try_acquire_private_lock(&lock_path(&dir))
                .unwrap()
                .is_some(),
            "daemon.lock must be released once blocking init finishes"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
