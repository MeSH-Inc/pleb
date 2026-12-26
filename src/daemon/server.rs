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
use crate::transport::{RequestHeaderOptions, TransportClient, TransportErrorKind};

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
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        guard.store(key, body, meta_json, now)
    }

    fn lookup(&self, key: &DigestBufferKey, now: Instant) -> Option<Arc<DigestPayload>> {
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

struct CefWorkerSlot {
    slot_idx: usize,
    renderer: Arc<CefRenderer>,
    in_flight: Arc<AtomicUsize>,
    last_used: Mutex<Instant>,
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
    _in_flight: SlotLease,
}

impl Drop for CefWorkerLease {
    fn drop(&mut self) {
        self.worker.touch();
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
    client_init_lock: tokio::sync::Mutex<()>,
    cef_workers: Mutex<Vec<Arc<CefWorkerSlot>>>,
    in_flight: Arc<AtomicUsize>,
    last_used: Mutex<Instant>,
}

impl ProxySlot {
    async fn get_or_init_client(&self, pool: &SlotPool) -> Result<Arc<TransportClient>> {
        if let Ok(guard) = self.client.lock() {
            if let Some(ref client) = *guard {
                return Ok(Arc::clone(client));
            }
        }
        let _init_guard = self.client_init_lock.lock().await;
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
        let (tx, rx) = tokio::sync::oneshot::channel();
        let handle = tokio::task::spawn_blocking(move || {
            let res = (|| -> Result<Arc<TransportClient>> {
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
            })();
            let _ = tx.send(res);
        });
        pool.track_pending_init(handle);
        let client = rx
            .await
            .map_err(|err| anyhow::anyhow!("failed to construct daemon HTTP client: {err}"))??;
        let mut guard = self
            .client
            .lock()
            .map_err(|_| anyhow::anyhow!("daemon HTTP client lock poisoned"))?;
        *guard = Some(Arc::clone(&client));
        Ok(client)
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
    /// Serializes CEF worker selection/creation/eviction across all proxy keys so
    /// aggregate live browsers never exceed `cef_max_slots`.
    cef_init_lock: tokio::sync::Mutex<()>,
    cef_max_slots: usize,
    cef_slot_disk_cache_bytes: u64,
    cef_semaphore: Arc<tokio::sync::Semaphore>,
    /// Tracks detached `spawn_blocking` `TransportClient::new_direct` init tasks so
    /// `daemon.lock` is never released while an init thread still touches `data_dir`.
    pending_inits: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    direct_client_builder: Option<DirectClientBuilder>,
}

impl SlotPool {
    #[cfg(test)]
    fn new(cef_max_slots: usize) -> Self {
        Self::with_client_builder(cef_max_slots, None)
    }

    fn with_client_builder(
        cef_max_slots: usize,
        direct_client_builder: Option<DirectClientBuilder>,
    ) -> Self {
        let clamped = cef_max_slots.clamp(1, MAX_CEF_SLOTS);
        Self {
            slots: Mutex::new(HashMap::new()),
            init_lock: tokio::sync::Mutex::new(()),
            cef_init_lock: tokio::sync::Mutex::new(()),
            cef_max_slots: clamped,
            cef_slot_disk_cache_bytes: cef_slot_disk_cache_bytes(clamped),
            cef_semaphore: Arc::new(tokio::sync::Semaphore::new(clamped)),
            pending_inits: Mutex::new(Vec::new()),
            direct_client_builder,
        }
    }

    fn track_pending_init(&self, handle: tokio::task::JoinHandle<()>) {
        if let Ok(mut pending) = self.pending_inits.lock() {
            pending.retain(|h| !h.is_finished());
            pending.push(handle);
        }
    }

    async fn wait_pending_inits(&self) {
        loop {
            let handles = {
                let Ok(mut pending) = self.pending_inits.lock() else {
                    break;
                };
                std::mem::take(&mut *pending)
            };
            if handles.is_empty() {
                break;
            }
            for handle in handles {
                let _ = handle.await;
            }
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
        let cef_cache_root = state_dir.join("cef-cache");
        if ensure_private_dir(&cef_cache_root).is_ok() {
            ensure_cache_dir_tag(&cef_cache_root);
        }
        let new_slot = Arc::new(ProxySlot {
            state_dir: state_dir.to_path_buf(),
            data_dir,
            proxy: normalized_proxy.map(str::to_string),
            default_timeout,
            client: Mutex::new(None),
            client_init_lock: tokio::sync::Mutex::new(()),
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
        let _init_guard = self.cef_init_lock.lock().await;

        // 1. Reuse an idle worker already warm on this proxy key, preferring slot 0.
        {
            let workers = proxy_slot
                .cef_workers
                .lock()
                .map_err(|_| anyhow::anyhow!("daemon CEF worker pool lock poisoned"))?;
            if let Some(worker) = workers
                .iter()
                .filter(|w| w.in_flight.load(Ordering::Acquire) == 0)
                .min_by_key(|w| w.slot_idx)
            {
                worker.touch();
                let lease = SlotLease::acquire(&worker.in_flight);
                return Ok(CefWorkerLease {
                    worker: Arc::clone(worker),
                    _in_flight: lease,
                });
            }
        }

        // 2. Enforce the daemon-wide CEF worker ceiling across ALL proxy keys by
        //    evicting the LRU idle worker (preferring secondary slots > 0 and other
        //    proxy keys on ties) before allocating another browser slot.
        let evicted_worker = {
            let slots_guard = self
                .slots
                .lock()
                .map_err(|_| anyhow::anyhow!("daemon slot pool lock poisoned"))?;
            let mut total_workers = 0usize;
            let mut victim: Option<(String, usize, bool, bool, Instant)> = None;
            for (slot_key, slot) in slots_guard.iter() {
                let Ok(workers) = slot.cef_workers.lock() else {
                    continue;
                };
                total_workers += workers.len();
                for (vec_idx, w) in workers.iter().enumerate() {
                    if w.in_flight.load(Ordering::Acquire) != 0 {
                        continue;
                    }
                    let same_proxy = slot_key == proxy_key;
                    let is_primary = w.slot_idx == 0;
                    let cand_key = (same_proxy, is_primary, w.last_used_at());
                    if victim
                        .as_ref()
                        .is_none_or(|(_, _, sp, ip, lu)| cand_key < (*sp, *ip, *lu))
                    {
                        victim = Some((
                            slot_key.clone(),
                            vec_idx,
                            same_proxy,
                            is_primary,
                            cand_key.2,
                        ));
                    }
                }
            }
            if total_workers >= self.cef_max_slots {
                if let Some((evict_proxy_key, evict_idx, _, _, _)) = victim {
                    slots_guard.get(&evict_proxy_key).and_then(|slot| {
                        let mut workers = slot.cef_workers.lock().ok()?;
                        if evict_idx < workers.len()
                            && workers[evict_idx].in_flight.load(Ordering::Acquire) == 0
                        {
                            Some(workers.swap_remove(evict_idx))
                        } else {
                            None
                        }
                    })
                } else {
                    bail!(
                        "all {} global CEF renderer slots are busy; retry after active renders finish",
                        self.cef_max_slots
                    );
                }
            } else {
                None
            }
        };

        if let Some(discarded) = evicted_worker {
            let _ = tokio::task::spawn_blocking(move || drop(discarded)).await;
        }

        // 3. Allocate the lowest unused `(proxy_key, slot_idx)` worker. Leaving
        //    `cache_dir = None` lets `CefRenderer` atomically lease
        //    `cef-cache/<proxy_key>/slot-<k>` via private flock so it also avoids
        //    colliding with concurrent `--no-daemon` processes.
        let proxy_owned = proxy.map(str::to_string);
        let mut workers = proxy_slot
            .cef_workers
            .lock()
            .map_err(|_| anyhow::anyhow!("daemon CEF worker pool lock poisoned"))?;
        let slot_idx = (0..self.cef_max_slots)
            .find(|idx| workers.iter().all(|w| w.slot_idx != *idx))
            .unwrap_or(workers.len());
        let renderer = Arc::new(
            CefRenderer::new_direct(state_dir.to_path_buf(), proxy_owned, verbose)
                .with_disk_cache_budget_if_supported(self.cef_slot_disk_cache_bytes),
        );
        let worker = Arc::new(CefWorkerSlot {
            slot_idx,
            renderer,
            in_flight: Arc::new(AtomicUsize::new(0)),
            last_used: Mutex::new(Instant::now()),
        });
        let lease = SlotLease::acquire(&worker.in_flight);
        workers.push(Arc::clone(&worker));
        Ok(CefWorkerLease {
            worker,
            _in_flight: lease,
        })
    }

    async fn reap_idle_secondary_cef_slots(&self, max_idle: Duration) -> usize {
        let reaped = {
            let Ok(slots_guard) = self.slots.lock() else {
                return 0;
            };
            let mut collected = Vec::new();
            for slot in slots_guard.values() {
                let Ok(mut workers) = slot.cef_workers.lock() else {
                    continue;
                };
                let mut i = 0;
                while i < workers.len() {
                    let is_idle_secondary = workers[i].slot_idx > 0
                        && workers[i].in_flight.load(Ordering::Acquire) == 0
                        && workers[i].last_used_at().elapsed() >= max_idle;
                    if is_idle_secondary {
                        collected.push(workers.swap_remove(i));
                    } else {
                        i += 1;
                    }
                }
            }
            collected
        };
        let count = reaped.len();
        if count > 0 {
            let _ = tokio::task::spawn_blocking(move || drop(reaped)).await;
        }
        count
    }

    fn stats(&self) -> (usize, usize) {
        let Ok(guard) = self.slots.lock() else {
            return (0, 0);
        };
        let cronet_slots = guard.len();
        let cef_alive = guard.values().map(|slot| slot.live_cef_count()).sum();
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
    let started_at = Instant::now();
    let cef_max_slots = configured_cef_max_slots();
    let pool = Arc::new(SlotPool::with_client_builder(
        cef_max_slots,
        direct_client_builder,
    ));
    let search_pool = Arc::new(SearchHttpPool::default());
    let digest_buffer = Arc::new(DigestBuffer::default());
    let conn_sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let active_requests = Arc::new(AtomicUsize::new(0));
    let in_flight_conns = Arc::new(AtomicUsize::new(0));
    let requests_served = Arc::new(AtomicU64::new(0));
    let idle_notify = Arc::new(Notify::new());
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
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

        let is_idle = active_requests.load(Ordering::Acquire) == 0
            && in_flight_conns.load(Ordering::Acquire) == 0;
        tokio::select! {
            _ = recv_signal(&mut sigterm) => {
                let _ = shutdown_tx.send(true);
                break "signal";
            }
            _ = recv_signal(&mut sigint) => {
                let _ = shutdown_tx.send(true);
                break "signal";
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break "rpc_shutdown";
                }
            }
            _ = idle_notify.notified() => {
                if active_requests.load(Ordering::Acquire) == 0
                    && in_flight_conns.load(Ordering::Acquire) == 0
                {
                    idle_sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                }
            }
            _ = cef_reap_interval.tick() => {
                let _ = pool.reap_idle_secondary_cef_slots(CEF_SECONDARY_SLOT_IDLE_REAP).await;
            }
            _ = &mut idle_sleep, if is_idle => {
                if active_requests.load(Ordering::Acquire) == 0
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
                            Arc::clone(&idle_notify),
                        );
                        idle_sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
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
                            let _conn_guard = conn_guard;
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

    // Never release `daemon.lock` while a detached `spawn_blocking` client init
    // may still be mutating `<state_dir>/data/`.
    pool.wait_pending_inits().await;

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
            let _ =
                write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT).await;
            return Ok(());
        }
        Err(_) => {
            let hdr = DaemonResponseHeader::err(
                "timed out reading daemon request",
                Some(TransportErrorKind::Timeout),
                None,
            );
            let _ =
                write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT).await;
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
            let _ =
                write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT).await;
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
            write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT).await?;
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
                let _ = write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT)
                    .await;
                return Ok(());
            }
            let hdr = DaemonResponseHeader::ok_empty();
            let _ =
                write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT).await;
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
            named_host,
            pdf_max_body_bytes,
            expected_protocol_version,
            expected_build_id,
        } => {
            if is_version_mismatch(expected_protocol_version, expected_build_id.as_deref()) {
                let hdr = version_mismatch_header(&active_requests, started_at);
                let _ = write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT)
                    .await;
                return Ok(());
            }
            requests_served.fetch_add(1, Ordering::Relaxed);
            let active = ActiveRequestGuard::new(active_requests, idle_notify);
            let timeout = Duration::from_millis(timeout_ms.max(1));
            let (slot, lease) = match pool.acquire(&state_dir, proxy.as_deref(), timeout).await {
                Ok(pair) => pair,
                Err(err) => {
                    drop(active);
                    let hdr = DaemonResponseHeader::err(err.to_string(), None, None);
                    let _ =
                        write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT)
                            .await;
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
            let client = match slot.get_or_init_client(&pool).await {
                Ok(client) => client,
                Err(err) => {
                    drop(lease);
                    drop(active);
                    let hdr = DaemonResponseHeader::from_error(&err, false);
                    let _ =
                        write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT)
                            .await;
                    return Ok(());
                }
            };
            let get_fut = client.get_with_request_options(&url, timeout, max_body_bytes, &opts);
            let (hdr, body) = tokio::select! {
                biased;
                _ = wait_for_client_disconnect(&mut reader) => {
                    return Ok(());
                }
                res = get_fut => match res {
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
            drop(lease);
            drop(active);
            let _ =
                write_frame_with_timeout(&mut write_half, &hdr, &body, DEFAULT_WRITE_TIMEOUT).await;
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
                let _ = write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT)
                    .await;
                return Ok(());
            }
            requests_served.fetch_add(1, Ordering::Relaxed);
            let active = ActiveRequestGuard::new(active_requests, idle_notify);
            let timeout = Duration::from_millis(timeout_ms.max(1));
            let deadline = tokio::time::Instant::now() + timeout;
            let normalized_proxy = proxy.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let proxy_key = storage_key(normalized_proxy);

            // Acquire global daemon-wide CEF permit first (outer lock order) so queued
            // CEF renders never saturate `MAX_PROXY_SLOTS` or multiply past `cef_max_slots`.
            let permit_wait = deadline.saturating_duration_since(tokio::time::Instant::now());
            let cef_permit = tokio::select! {
                biased;
                _ = wait_for_client_disconnect(&mut reader) => {
                    return Ok(());
                }
                res = tokio::time::timeout(
                    permit_wait,
                    Arc::clone(&pool.cef_semaphore).acquire_owned(),
                ) => match res {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => {
                        drop(active);
                        let hdr = DaemonResponseHeader::err(
                            "CEF renderer pool is shutting down",
                            Some(TransportErrorKind::Canceled),
                            None,
                        );
                        let _ = write_frame_with_timeout(
                            &mut write_half,
                            &hdr,
                            &[],
                            DEFAULT_WRITE_TIMEOUT,
                        )
                        .await;
                        return Ok(());
                    }
                    Err(_) => {
                        drop(active);
                        let hdr = DaemonResponseHeader::err(
                            format!("CEF render timed out waiting for global slot after {:?}", timeout),
                            Some(TransportErrorKind::Timeout),
                            None,
                        );
                        let _ = write_frame_with_timeout(
                            &mut write_half,
                            &hdr,
                            &[],
                            DEFAULT_WRITE_TIMEOUT,
                        )
                        .await;
                        return Ok(());
                    }
                }
            };

            let (slot, lease) = match pool.acquire(&state_dir, normalized_proxy, timeout).await {
                Ok(pair) => pair,
                Err(err) => {
                    drop(cef_permit);
                    drop(active);
                    let hdr = DaemonResponseHeader::err(err.to_string(), None, None);
                    let _ =
                        write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT)
                            .await;
                    return Ok(());
                }
            };

            let worker_lease = match pool
                .acquire_cef_worker(&state_dir, &proxy_key, &slot, normalized_proxy, verbose)
                .await
            {
                Ok(lease) => lease,
                Err(err) => {
                    drop(lease);
                    drop(cef_permit);
                    drop(active);
                    let hdr = DaemonResponseHeader::err(err.to_string(), None, None);
                    let _ =
                        write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT)
                            .await;
                    return Ok(());
                }
            };

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                drop(worker_lease);
                drop(lease);
                drop(cef_permit);
                drop(active);
                let hdr = DaemonResponseHeader::err(
                    format!("CEF render timed out after {:?}", timeout),
                    Some(TransportErrorKind::Timeout),
                    None,
                );
                let _ = write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT)
                    .await;
                return Ok(());
            }

            let opts = CefRenderOptions {
                wait_for_selector,
                reveal,
                scroll_steps,
            };
            let render_fut = worker_lease.worker.renderer.render(&url, &opts, remaining);
            let (hdr, html_bytes, meta_vec) = tokio::select! {
                biased;
                _ = wait_for_client_disconnect(&mut reader) => {
                    return Ok(());
                }
                res = render_fut => match res {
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
            drop(worker_lease);
            drop(lease);
            drop(cef_permit);
            drop(active);
            let _ = write_frame_slices_with_timeout(
                &mut write_half,
                &hdr,
                &[&html_bytes, &meta_vec],
                DEFAULT_WRITE_TIMEOUT,
            )
            .await;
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
                let _ = write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT)
                    .await;
                return Ok(());
            }
            let active = ActiveRequestGuard::new(active_requests, idle_notify);
            if !is_valid_digest_key(&proxy_key, &request_url, &class_key, &sha256) {
                drop(active);
                let _ = write_frame_with_timeout(
                    &mut write_half,
                    &DaemonResponseHeader::ok_empty(),
                    &[],
                    DEFAULT_WRITE_TIMEOUT,
                )
                .await;
                return Ok(());
            }
            let key = DigestBufferKey {
                proxy_key,
                request_url,
                class_key,
                sha256: sha256.to_ascii_lowercase(),
            };
            let found = digest_buffer.lookup(&key, Instant::now());
            drop(active);
            if let Some(payload) = found {
                let mut hdr = DaemonResponseHeader::ok_empty();
                hdr.body_bytes = payload.byte_len();
                hdr.meta_bytes = payload.meta_json.len();
                let _ = write_frame_slices_with_timeout(
                    &mut write_half,
                    &hdr,
                    &[&payload.body, &payload.meta_json],
                    DEFAULT_WRITE_TIMEOUT,
                )
                .await;
            } else {
                let _ = write_frame_with_timeout(
                    &mut write_half,
                    &DaemonResponseHeader::ok_empty(),
                    &[],
                    DEFAULT_WRITE_TIMEOUT,
                )
                .await;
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
                let _ = write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT)
                    .await;
                return Ok(());
            }
            let active = ActiveRequestGuard::new(active_requests, idle_notify);
            if !is_valid_digest_key(&proxy_key, &request_url, &class_key, &sha256)
                || body_bytes > MAX_DIGEST_ENTRY_BYTES
                || meta_bytes == 0
                || meta_bytes > MAX_DIGEST_META_BYTES
            {
                drop(active);
                let hdr = DaemonResponseHeader::err(
                    "invalid digest store frame",
                    Some(TransportErrorKind::ProtocolMismatch),
                    None,
                );
                let _ = write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT)
                    .await;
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
            let hdr = match read_res {
                Ok(Ok(_)) => {
                    let digest_ok = crate::sha256_hex(&body).eq_ignore_ascii_case(&sha256);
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
                    DaemonResponseHeader::ok_empty()
                }
                Ok(Err(err)) => DaemonResponseHeader::err(
                    format!("failed reading digest store payload: {err}"),
                    Some(TransportErrorKind::ProtocolMismatch),
                    None,
                ),
                Err(_) => DaemonResponseHeader::err(
                    "timed out reading digest store payload",
                    Some(TransportErrorKind::Timeout),
                    None,
                ),
            };
            drop(active);
            let _ =
                write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT).await;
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
                let _ = write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT)
                    .await;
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
                let _ = write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT)
                    .await;
                return Ok(());
            }
            let Ok(parsed_url) = url::Url::parse(&url) else {
                let hdr = DaemonResponseHeader::err(
                    "invalid search HTTP URL",
                    Some(TransportErrorKind::ProtocolMismatch),
                    None,
                );
                let _ = write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT)
                    .await;
                return Ok(());
            };
            if !matches!(parsed_url.scheme(), "http" | "https") {
                let hdr = DaemonResponseHeader::err(
                    "unsupported search HTTP URL scheme",
                    Some(TransportErrorKind::ProtocolMismatch),
                    None,
                );
                let _ = write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT)
                    .await;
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
                        let _ = write_frame_with_timeout(
                            &mut write_half,
                            &hdr,
                            &[],
                            DEFAULT_WRITE_TIMEOUT,
                        )
                        .await;
                        return Ok(());
                    }
                    Err(_) => {
                        let hdr = DaemonResponseHeader::err(
                            "timed out reading search HTTP body",
                            Some(TransportErrorKind::Timeout),
                            None,
                        );
                        let _ = write_frame_with_timeout(
                            &mut write_half,
                            &hdr,
                            &[],
                            DEFAULT_WRITE_TIMEOUT,
                        )
                        .await;
                        return Ok(());
                    }
                }
            }

            requests_served.fetch_add(1, Ordering::Relaxed);
            let active = ActiveRequestGuard::new(active_requests, idle_notify);
            let timeout = Duration::from_millis(timeout_ms.max(1));
            let client = match search_pool.get_or_init() {
                Ok(client) => client,
                Err(err) => {
                    drop(active);
                    let hdr = DaemonResponseHeader::err(
                        format!("failed to initialize search HTTP pool: {err}"),
                        Some(TransportErrorKind::Network),
                        None,
                    );
                    let _ =
                        write_frame_with_timeout(&mut write_half, &hdr, &[], DEFAULT_WRITE_TIMEOUT)
                            .await;
                    return Ok(());
                }
            };

            let exec_fut = crate::transport::http1::search_exchange(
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
                _ = wait_for_client_disconnect(&mut reader) => {
                    return Ok(());
                }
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
                        let (kind, msg, limit) = match err {
                            crate::transport::http1::SearchExchangeError::Redirect(redir) => {
                                (TransportErrorKind::RedirectBlocked, redir.to_string(), None)
                            }
                            crate::transport::http1::SearchExchangeError::Timeout(msg) => {
                                (TransportErrorKind::Timeout, msg, None)
                            }
                            crate::transport::http1::SearchExchangeError::TooLarge {
                                status_code: _,
                                limit_bytes,
                            } => (
                                TransportErrorKind::ResponseTooLarge,
                                format!("search response exceeded {limit_bytes} byte limit"),
                                Some(limit_bytes),
                            ),
                            crate::transport::http1::SearchExchangeError::Transport(msg) => {
                                (TransportErrorKind::Network, msg, None)
                            }
                        };
                        (DaemonResponseHeader::err(msg, Some(kind), limit), Vec::new())
                    }
                }
            };
            drop(active);
            let _ =
                write_frame_with_timeout(&mut write_half, &hdr, &body, DEFAULT_WRITE_TIMEOUT).await;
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
    async fn reap_idle_secondary_cef_slots_keeps_primary_and_busy_secondary() {
        let pool = SlotPool::new(3);
        let dir = std::env::temp_dir().join(format!(
            "pleb-cef-reap-unit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        ensure_private_dir(&dir).unwrap();
        let data_dir = dir.join("data").join("direct");
        ensure_private_dir(&data_dir).unwrap();

        let client =
            Arc::new(TransportClient::new_direct(&data_dir, None, Duration::from_secs(5)).unwrap());
        let old = Instant::now() - Duration::from_secs(120);
        let mk_worker = |slot_idx: usize, busy: bool| {
            let in_flight = Arc::new(AtomicUsize::new(usize::from(busy)));
            Arc::new(CefWorkerSlot {
                slot_idx,
                renderer: Arc::new(CefRenderer::disabled()),
                in_flight,
                last_used: Mutex::new(old),
            })
        };
        let slot = Arc::new(ProxySlot {
            state_dir: dir.clone(),
            data_dir,
            proxy: None,
            default_timeout: Duration::from_secs(5),
            client: Mutex::new(Some(client)),
            client_init_lock: tokio::sync::Mutex::new(()),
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

        let reaped = pool
            .reap_idle_secondary_cef_slots(Duration::from_secs(60))
            .await;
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
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-conc23", std::process::id()));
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
