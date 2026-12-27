//! Shared per-origin concurrency limiter and `Crawl-delay` spacing clock.
//!
//! Owned by [`crate::context::RuntimeContext`] so concurrent MCP tool calls,
//! batches, search-and-read, crawls, and maps share one politeness budget per
//! origin rather than multiplying request rates by tool fan-out.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use url::Url;

/// Maximum simultaneous in-flight requests allowed to one origin.
pub const DEFAULT_MAX_CONCURRENT_PER_ORIGIN: usize = 2;

const PRUNE_THRESHOLD: usize = 256;

static GLOBAL_POLITENESS: OnceLock<OriginPoliteness> = OnceLock::new();

/// Process-wide fallback politeness coordinator for owned HTTP hops running
/// outside an explicit task-local `OriginPermitScope`.
pub(crate) fn global_origin_politeness() -> &'static OriginPoliteness {
    GLOBAL_POLITENESS.get_or_init(OriginPoliteness::new)
}

struct OriginState {
    semaphore: Arc<Semaphore>,
    dispatch_lock: Arc<tokio::sync::Mutex<()>>,
    min_spacing: Duration,
    last_dispatch_at: Option<Instant>,
    next_dispatch_at: Option<Instant>,
}

impl OriginState {
    fn new(max_concurrent: usize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrent.max(1))),
            dispatch_lock: Arc::new(tokio::sync::Mutex::new(())),
            min_spacing: Duration::ZERO,
            last_dispatch_at: None,
            next_dispatch_at: None,
        }
    }

    fn record_delay(&mut self, delay: Duration) {
        if delay <= self.min_spacing {
            return;
        }
        self.min_spacing = delay;
        if let Some(last) = self.last_dispatch_at {
            let floor = last + delay;
            self.next_dispatch_at = Some(self.next_dispatch_at.map_or(floor, |cur| cur.max(floor)));
        }
    }

    /// Checks whether a request may dispatch at `now` under the latest
    /// `min_spacing` and `requested_spacing`. Only records `last_dispatch_at`
    /// when releasing the caller so newly observed delays are never bypassed
    /// by an earlier pre-reserved wake slot.
    fn try_dispatch_or_deadline(&mut self, requested_spacing: Duration) -> Option<Instant> {
        let effective = self.min_spacing.max(requested_spacing);
        let now = Instant::now();
        let from_last = self.last_dispatch_at.map(|last| last + effective);
        let earliest = match (self.next_dispatch_at, from_last) {
            (Some(next), Some(last)) => Some(next.max(last)),
            (next, last) => next.or(last),
        };
        if let Some(deadline) = earliest {
            if deadline > now {
                return Some(deadline);
            }
        }
        self.last_dispatch_at = Some(now);
        self.next_dispatch_at = (!effective.is_zero()).then_some(now + effective);
        None
    }
}

/// Active concurrency slot held for the lifetime of an origin request.
pub struct OriginPermit {
    _permit: OwnedSemaphorePermit,
}

/// Task-local permit holder enabling cross-origin HTTP hops to drop the
/// previous origin's permit before acquiring the redirect destination's permit
/// from the same [`OriginPoliteness`] instance.
pub(crate) struct OriginPermitScope {
    limiter: OriginPoliteness,
    slot: Mutex<Option<(String, OriginPermit)>>,
}

tokio::task_local! {
    static ACTIVE_ORIGIN_SCOPE: OriginPermitScope;
}

/// Runs `fut` with an optional pre-acquired permit registered in the task-local
/// [`OriginPermitScope`].
pub(crate) async fn scope_with_permit<F: Future>(
    limiter: OriginPoliteness,
    initial: Option<(String, OriginPermit)>,
    fut: F,
) -> F::Output {
    let scope = OriginPermitScope {
        limiter,
        slot: Mutex::new(initial),
    };
    ACTIVE_ORIGIN_SCOPE.scope(scope, fut).await
}

/// Active permit guard returned by [`acquire_hop_permit`].
///
/// When running inside an [`OriginPermitScope`], the permit stays parked in the
/// task-local slot so subsequent sequential hops (redirects, robots checks,
/// mirror fetches) reuse same-origin slots without double-acquiring and transfer
/// across origins by dropping the old permit first. Outside a scope, the owned
/// permit lives for the duration of the HTTP hop loop and transfers across
/// cross-origin redirects against [`global_origin_politeness`].
pub(crate) enum HopOriginPermit {
    Scoped,
    Owned {
        origin: String,
        _permit: OriginPermit,
    },
}

/// Ensures the caller holds a permit for `url`'s origin, releasing any prior
/// different-origin permit BEFORE acquiring the new one.
pub(crate) async fn acquire_hop_permit(
    url: &Url,
    prev: Option<HopOriginPermit>,
) -> Option<HopOriginPermit> {
    let target_origin = OriginPoliteness::origin_key_for_url(url)?;
    if let Some(HopOriginPermit::Owned { origin, _permit }) = prev {
        if origin == target_origin {
            return Some(HopOriginPermit::Owned { origin, _permit });
        }
        // Release the previous origin permit before waiting on the new origin.
        drop(_permit);
    }

    let scoped_limiter = ACTIVE_ORIGIN_SCOPE
        .try_with(|scope| {
            let mut slot = scope.slot.lock().expect("origin scope mutex poisoned");
            if slot.as_ref().is_some_and(|(cur, _)| cur == &target_origin) {
                return None;
            }
            // Drop the prior origin's permit BEFORE awaiting the new origin.
            let _released = slot.take();
            Some(scope.limiter.clone())
        })
        .ok();

    match scoped_limiter {
        Some(None) => Some(HopOriginPermit::Scoped),
        Some(Some(limiter)) => {
            let permit = limiter.acquire(&target_origin).await;
            let _ = ACTIVE_ORIGIN_SCOPE.try_with(|scope| {
                let mut slot = scope.slot.lock().expect("origin scope mutex poisoned");
                *slot = Some((target_origin, permit));
            });
            Some(HopOriginPermit::Scoped)
        }
        None => {
            let permit = global_origin_politeness().acquire(&target_origin).await;
            Some(HopOriginPermit::Owned {
                origin: target_origin,
                _permit: permit,
            })
        }
    }
}

struct OriginTable {
    map: HashMap<String, OriginState>,
    next_prune_len: usize,
}

/// Thread-safe per-origin concurrency and spacing coordinator.
#[derive(Clone)]
pub struct OriginPoliteness {
    max_concurrent: usize,
    origins: Arc<Mutex<OriginTable>>,
}

impl Default for OriginPoliteness {
    fn default() -> Self {
        Self::new()
    }
}

impl OriginPoliteness {
    pub fn new() -> Self {
        Self::with_max_concurrent(DEFAULT_MAX_CONCURRENT_PER_ORIGIN)
    }

    pub fn with_max_concurrent(max_concurrent: usize) -> Self {
        Self {
            max_concurrent: max_concurrent.max(1),
            origins: Arc::new(Mutex::new(OriginTable {
                map: HashMap::new(),
                next_prune_len: PRUNE_THRESHOLD,
            })),
        }
    }

    /// Canonical origin key (`scheme://host[:non-default-port]`) preserving
    /// loopback port distinction across independent origins.
    pub fn origin_key_for_url(url: &Url) -> Option<String> {
        let serialized = url.origin().ascii_serialization();
        if serialized != "null" {
            Some(serialized)
        } else {
            url.host_str().map(str::to_ascii_lowercase)
        }
    }

    /// Monotonically records a `robots.txt` `Crawl-delay` for `origin`.
    /// Never relaxes a stricter previously recorded delay.
    pub fn record_crawl_delay(&self, origin: &str, delay: Duration) {
        if delay.is_zero() || origin.is_empty() {
            return;
        }
        let mut table = self.origins.lock().expect("politeness mutex poisoned");
        let state = table
            .map
            .entry(origin.to_owned())
            .or_insert_with(|| OriginState::new(self.max_concurrent));
        state.record_delay(delay);
    }

    /// Acquires a per-origin permit and waits until any active `Crawl-delay`
    /// spacing deadline has elapsed.
    pub async fn acquire(&self, origin: &str) -> OriginPermit {
        self.acquire_with_spacing(origin, Duration::ZERO).await
    }

    /// Acquires a per-origin permit for `raw_url` if it parses to a valid origin.
    pub async fn acquire_for_url(&self, raw_url: &str) -> Option<OriginPermit> {
        self.acquire_for_url_with_spacing(raw_url, Duration::ZERO)
            .await
    }

    /// Acquires a per-origin permit for `raw_url` with an optional caller spacing floor.
    pub async fn acquire_for_url_with_spacing(
        &self,
        raw_url: &str,
        requested_spacing: Duration,
    ) -> Option<OriginPermit> {
        let parsed = Url::parse(raw_url).ok()?;
        let key = Self::origin_key_for_url(&parsed)?;
        Some(self.acquire_with_spacing(&key, requested_spacing).await)
    }

    /// Acquires a per-origin permit and waits for `max(recorded_crawl_delay, requested_spacing)`.
    pub async fn acquire_with_spacing(
        &self,
        origin: &str,
        requested_spacing: Duration,
    ) -> OriginPermit {
        let (semaphore, dispatch_lock) = {
            let mut table = self.origins.lock().expect("politeness mutex poisoned");
            if table.map.len() > table.next_prune_len {
                let now = Instant::now();
                table.map.retain(|k, state| {
                    k == origin
                        || Arc::strong_count(&state.semaphore) > 1
                        || Arc::strong_count(&state.dispatch_lock) > 1
                        || !state.min_spacing.is_zero()
                        || state.next_dispatch_at.is_some_and(|t| t > now)
                });
                table.next_prune_len = table
                    .map
                    .len()
                    .saturating_add(PRUNE_THRESHOLD / 2)
                    .max(PRUNE_THRESHOLD);
            }
            let state = match table.map.get(origin) {
                Some(state) => state,
                None => table
                    .map
                    .entry(origin.to_owned())
                    .or_insert_with(|| OriginState::new(self.max_concurrent)),
            };
            (
                Arc::clone(&state.semaphore),
                Arc::clone(&state.dispatch_lock),
            )
        };

        // Strict lock order: semaphore -> dispatch_lock -> origins mutex.
        let permit = semaphore
            .acquire_owned()
            .await
            .expect("origin semaphore is never closed");

        let _dispatch_guard = dispatch_lock.lock().await;
        loop {
            let wait_until = {
                let mut table = self.origins.lock().expect("politeness mutex poisoned");
                let state = match table.map.get_mut(origin) {
                    Some(state) => state,
                    None => table
                        .map
                        .entry(origin.to_owned())
                        .or_insert_with(|| OriginState::new(self.max_concurrent)),
                };
                state.try_dispatch_or_deadline(requested_spacing)
            };

            match wait_until {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => break,
            }
        }

        OriginPermit { _permit: permit }
    }

    #[cfg(test)]
    pub(crate) fn recorded_spacing(&self, origin: &str) -> Duration {
        self.origins
            .lock()
            .expect("politeness mutex poisoned")
            .map
            .get(origin)
            .map_or(Duration::ZERO, |s| s.min_spacing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn enforces_per_origin_cap_while_distinct_origins_overlap() {
        let limiter = Arc::new(OriginPoliteness::new());
        let active_a = Arc::new(AtomicUsize::new(0));
        let max_a = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let l = Arc::clone(&limiter);
            let a = Arc::clone(&active_a);
            let m = Arc::clone(&max_a);
            handles.push(tokio::spawn(async move {
                let _guard = l.acquire("http://127.0.0.1:10001").await;
                let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
                m.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                a.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        // Distinct port on same host is a distinct origin and must not block behind port 10001.
        let l_b = Arc::clone(&limiter);
        let b_task = tokio::spawn(async move {
            let start = Instant::now();
            let _guard = l_b.acquire("http://127.0.0.1:10002").await;
            start.elapsed()
        });
        assert!(b_task.await.unwrap() < Duration::from_millis(30));
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(max_a.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn crawl_delay_spacing_is_monotonic_and_retro_applies_after_first_dispatch() {
        let limiter = OriginPoliteness::new();
        let origin = "http://127.0.0.1:10003";

        let _p1 = limiter.acquire(origin).await;
        drop(_p1);

        let after_first = Instant::now();
        limiter.record_crawl_delay(origin, Duration::from_millis(120));
        // Smaller delay must never relax an existing stricter Crawl-delay.
        limiter.record_crawl_delay(origin, Duration::from_millis(20));
        assert_eq!(limiter.recorded_spacing(origin), Duration::from_millis(120));

        let _p2 = limiter.acquire(origin).await;
        let d2 = after_first.elapsed();
        drop(_p2);
        assert!(
            d2 >= Duration::from_millis(100),
            "expected retro Crawl-delay wait >= 100ms, got {d2:?}"
        );

        let _p3 = limiter.acquire(origin).await;
        let d3 = after_first.elapsed();
        drop(_p3);
        assert!(
            d3 >= Duration::from_millis(210),
            "expected cumulative Crawl-delay spacing >= 210ms, got {d3:?}"
        );
    }

    #[tokio::test]
    async fn f11_spacing_rechecks_increased_crawl_delay_at_dispatch_wake_time() {
        let limiter = Arc::new(OriginPoliteness::new());
        let origin = "http://127.0.0.1:10004";

        // Initial dispatch with a short 40ms Crawl-delay.
        limiter.record_crawl_delay(origin, Duration::from_millis(40));
        let start = Instant::now();
        let p1 = limiter.acquire(origin).await;
        drop(p1);

        // Start a waiter that initially expects to wake at ~40ms.
        let l_wait = Arc::clone(&limiter);
        let waiter = tokio::spawn(async move {
            let _p2 = l_wait.acquire(origin).await;
            start.elapsed()
        });

        // While the waiter sleeps on the 40ms deadline, raise Crawl-delay to 180ms.
        tokio::time::sleep(Duration::from_millis(10)).await;
        limiter.record_crawl_delay(origin, Duration::from_millis(180));

        let elapsed = waiter.await.unwrap();
        assert!(
            elapsed >= Duration::from_millis(165),
            "waiter bypassed increased Crawl-delay (180ms) and woke early at {elapsed:?}"
        );
    }
}
