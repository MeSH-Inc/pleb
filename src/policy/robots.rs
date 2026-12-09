use robotstxt::DefaultMatcher;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::transport::TransportClient;

const TTL: Duration = Duration::from_secs(3600);
const MAX_HOSTS: usize = 500;
const MAX_CRAWL_DELAY_SECS: f64 = 30.0;

struct CacheEntry {
    body: String,
    fetched_at: Instant,
}

#[derive(Default)]
pub struct RobotsCache {
    entries: Mutex<HashMap<String, CacheEntry>>,
    origin_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl RobotsCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn is_allowed(&self, client: &TransportClient, url: &str) -> bool {
        self.is_allowed_with_policy(client, url, false).await
    }

    /// Evaluate `robots.txt` allow/deny while honoring `public_only` destination isolation.
    pub async fn is_allowed_with_policy(
        &self,
        client: &TransportClient,
        url: &str,
        public_only: bool,
    ) -> bool {
        self.is_allowed_since(client, url, public_only, None).await
    }

    pub(crate) async fn is_allowed_since(
        &self,
        client: &TransportClient,
        url: &str,
        public_only: bool,
        fresh_since: Option<Instant>,
    ) -> bool {
        let Some(origin) = origin_for_url(url) else {
            return true;
        };

        let Some(robots_body) = self
            .get_robots(client, &origin, public_only, fresh_since)
            .await
        else {
            return true;
        };

        let mut matcher = DefaultMatcher::default();
        // RFC 9309 §2.2.1: robotstxt's one_agent_allowed_by_robots evaluates the most specific
        // matching `pleb` group and falls back to `*` only when no `pleb` group exists.
        matcher.one_agent_allowed_by_robots(&robots_body, "pleb", url)
    }

    /// Extract `Sitemap:` directive URLs (case-insensitive) from the origin's cached `robots.txt`.
    pub async fn sitemap_urls(&self, client: &TransportClient, url: &str) -> Vec<String> {
        self.sitemap_urls_with_policy(client, url, false).await
    }

    pub(crate) async fn sitemap_urls_with_policy(
        &self,
        client: &TransportClient,
        url: &str,
        public_only: bool,
    ) -> Vec<String> {
        let Some(origin) = origin_for_url(url) else {
            return Vec::new();
        };
        let Some(robots_body) = self.get_robots(client, &origin, public_only, None).await else {
            return Vec::new();
        };
        parse_sitemap_directives(&robots_body)
    }

    /// Extract the applicable `Crawl-delay` directive (in seconds) for our user agent or `*`.
    pub(crate) async fn crawl_delay_with_policy(
        &self,
        client: &TransportClient,
        url: &str,
        public_only: bool,
    ) -> Option<Duration> {
        let origin = origin_for_url(url)?;
        let robots_body = self.get_robots(client, &origin, public_only, None).await?;
        parse_crawl_delay(&robots_body)
    }

    async fn get_robots(
        &self,
        client: &TransportClient,
        origin: &str,
        public_only: bool,
        fresh_since: Option<Instant>,
    ) -> Option<String> {
        let cache_key = if public_only {
            format!("pub:{origin}")
        } else {
            origin.to_string()
        };
        if let Some(cached) = self.get_cached(&cache_key, fresh_since) {
            return Some(cached);
        }

        let origin_lock = self.origin_lock(&cache_key)?;
        let _guard = origin_lock.lock().await;

        if let Some(cached) = self.get_cached(&cache_key, fresh_since) {
            return Some(cached);
        }

        // RFC 9309 §2.5 recommends parsing at least the first 500 KiB; cap at 512 KiB
        // so long-lived servers bound per-host robots.txt RAM usage.
        const MAX_ROBOTS_BYTES: usize = 512 * 1024;
        let robots_url = format!("{}/robots.txt", origin);
        let opts = crate::transport::RequestHeaderOptions {
            public_only,
            ..Default::default()
        };
        let resp = client
            .get_with_request_options(
                &robots_url,
                client.default_timeout(),
                MAX_ROBOTS_BYTES,
                &opts,
            )
            .await
            .ok()?;
        let robots_body = match resp.status {
            200 => resp.text(),
            404 | 410 => String::new(),
            _ => return None,
        };

        let mut cache = self.entries.lock().ok()?;
        cache_robots(&mut cache, cache_key, robots_body.clone(), Instant::now());
        Some(robots_body)
    }

    fn get_cached(&self, origin: &str, fresh_since: Option<Instant>) -> Option<String> {
        let cache = self.entries.lock().ok()?;
        let entry = cache.get(origin)?;
        if entry.fetched_at.elapsed() < TTL
            && fresh_since.is_none_or(|since| entry.fetched_at >= since)
        {
            Some(entry.body.clone())
        } else {
            None
        }
    }

    fn origin_lock(&self, origin: &str) -> Option<Arc<tokio::sync::Mutex<()>>> {
        let mut locks = self.origin_locks.lock().ok()?;
        if locks.len() >= MAX_HOSTS {
            locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        Some(
            locks
                .entry(origin.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone(),
        )
    }
}

fn cache_robots(
    cache: &mut HashMap<String, CacheEntry>,
    cache_key: String,
    body: String,
    fetched_at: Instant,
) {
    if cache.len() >= MAX_HOSTS {
        cache.retain(|_, entry| fetched_at.saturating_duration_since(entry.fetched_at) < TTL);
        if cache.len() >= MAX_HOSTS && !cache.contains_key(&cache_key) {
            let oldest = cache
                .iter()
                .min_by_key(|(key, entry)| (entry.fetched_at, *key))
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                cache.remove(&oldest);
            }
        }
    }
    cache.insert(cache_key, CacheEntry { body, fetched_at });
}

fn origin_for_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let origin = parsed.origin().ascii_serialization();
    if origin == "null" {
        None
    } else {
        Some(origin)
    }
}

fn parse_sitemap_directives(robots_body: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen = HashSet::new();

    for raw_line in robots_body.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("sitemap") {
            continue;
        }
        let candidate = value.trim();
        if let Ok(parsed) = url::Url::parse(candidate) {
            if matches!(parsed.scheme(), "http" | "https") && seen.insert(candidate.to_string()) {
                urls.push(candidate.to_string());
            }
        }
    }

    urls
}

fn parse_crawl_delay(robots_body: &str) -> Option<Duration> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum GroupMatch {
        None,
        Wildcard,
        Specific,
    }

    let mut current = GroupMatch::None;
    let mut saw_rule_in_group = false;
    let mut specific_delay: Option<Duration> = None;
    let mut wildcard_delay: Option<Duration> = None;

    for raw_line in robots_body.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();

        if key.eq_ignore_ascii_case("user-agent") {
            if saw_rule_in_group {
                current = GroupMatch::None;
                saw_rule_in_group = false;
            }
            if value.eq_ignore_ascii_case("pleb") {
                current = GroupMatch::Specific;
            } else if value == "*" && current != GroupMatch::Specific {
                current = GroupMatch::Wildcard;
            }
        } else {
            saw_rule_in_group = true;
            if key.eq_ignore_ascii_case("crawl-delay") && current != GroupMatch::None {
                if let Ok(secs) = value.parse::<f64>() {
                    if secs.is_finite() && secs >= 0.0 {
                        let dur = Duration::from_secs_f64(secs.min(MAX_CRAWL_DELAY_SECS));
                        match current {
                            GroupMatch::Specific => specific_delay = Some(dur),
                            GroupMatch::Wildcard => wildcard_delay = Some(dur),
                            GroupMatch::None => {}
                        }
                    }
                }
            }
        }
    }

    specific_delay.or(wildcard_delay)
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn fresh_robots_entries_are_bounded_across_distinct_hosts() {
        let mut cache = HashMap::new();
        let now = Instant::now();
        for index in 0..=MAX_HOSTS {
            cache_robots(
                &mut cache,
                format!("https://site-{index:03}.example"),
                String::new(),
                now + Duration::from_millis(index as u64),
            );
            assert!(cache.len() <= MAX_HOSTS);
        }
        assert_eq!(cache.len(), MAX_HOSTS);
        assert!(!cache.contains_key("https://site-000.example"));
        let retained = "https://site-001.example";
        cache_robots(
            &mut cache,
            retained.into(),
            "updated".into(),
            now + Duration::from_secs(1),
        );
        assert_eq!(cache.len(), MAX_HOSTS);
        assert_eq!(cache[retained].body, "updated");
    }

    #[test]
    fn rfc9309_pleb_group_overrides_wildcard_disallow() {
        let robots = "User-agent: *\nDisallow: /\n\nUser-agent: pleb\nAllow: /\n";
        let mut matcher = DefaultMatcher::default();
        assert!(matcher.one_agent_allowed_by_robots(robots, "pleb", "https://example.com/docs"));

        let fallback_disallow = "User-agent: *\nDisallow: /private\n";
        assert!(!matcher.one_agent_allowed_by_robots(
            fallback_disallow,
            "pleb",
            "https://example.com/private/page"
        ));
    }
}
