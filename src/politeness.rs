//! Shared per-origin concurrency limiter and `Crawl-delay` spacing clock.
//!
//! Owned by [`crate::context::RuntimeContext`] so concurrent MCP tool calls,
//! batches, search-and-read, crawls, and maps share one politeness budget per
//! origin rather than multiplying request rates by tool fan-out.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use url::Url;

/// Maximum simultaneous in-flight requests allowed to one origin.
pub const DEFAULT_MAX_CONCURRENT_PER_ORIGIN: usize = 2;

const PRUNE_THRESHOLD: usize = 256;

struct OriginState {
    semaphore: Arc<Semaphore>,
    min_spacing: Duration,
    last_dispatch_at: Option<Instant>,
    next_dispatch_at: Option<Instant>,
}

impl OriginState {
    fn new(max_concurrent: usize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrent.max(1))),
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

    fn reserve_dispatch(&mut self, requested_spacing: Duration) -> Option<Instant> {
        let effective = self.min_spacing.max(requested_spacing);
        let now = Instant::now();
        if effective.is_zero() {
            self.last_dispatch_at = Some(now);
            return None;
        }
        let baseline = match (self.next_dispatch_at, self.last_dispatch_at) {
            (Some(next), Some(last)) => Some(next.max(last + effective)),
            (Some(next), None) => Some(next),
            (None, Some(last)) => Some(last + effective),
            (None, None) => None,
        };
        let dispatch_at = baseline.map_or(now, |next| next.max(now));
        self.next_dispatch_at = Some(dispatch_at + effective);
        self.last_dispatch_at = Some(dispatch_at);
        (dispatch_at > now).then_some(dispatch_at)
    }
}

/// Active concurrency slot held for the lifetime of an origin request.
pub struct OriginPermit {
    _permit: OwnedSemaphorePermit,
}

struct OriginTable {
    map: HashMap<String, OriginState>,
    next_prune_len: usize,
}

/// Thread-safe per-origin concurrency and spacing coordinator.
pub struct OriginPoliteness {
    max_concurrent: usize,
    origins: Mutex<OriginTable>,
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
            origins: Mutex::new(OriginTable {
                map: HashMap::new(),
                next_prune_len: PRUNE_THRESHOLD,
            }),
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
        let semaphore = {
            let mut table = self.origins.lock().expect("politeness mutex poisoned");
            if table.map.len() > table.next_prune_len {
                let now = Instant::now();
                table.map.retain(|k, state| {
                    k == origin
                        || Arc::strong_count(&state.semaphore) > 1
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
            Arc::clone(&state.semaphore)
        };

        let permit = semaphore
            .acquire_owned()
            .await
            .expect("origin semaphore is never closed");

        let wait_until = {
            let mut table = self.origins.lock().expect("politeness mutex poisoned");
            let state = match table.map.get_mut(origin) {
                Some(state) => state,
                None => table
                    .map
                    .entry(origin.to_owned())
                    .or_insert_with(|| OriginState::new(self.max_concurrent)),
            };
            state.reserve_dispatch(requested_spacing)
        };

        if let Some(deadline) = wait_until {
            tokio::time::sleep_until(deadline).await;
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
}
