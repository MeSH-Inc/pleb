use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct RobotsResponse {
    pub status: u16,
    pub body: String,
}

pub trait RobotsFetcher: Sync {
    fn fetch_robots<'a>(
        &'a self,
        url: &'a str,
        max_bytes: usize,
        public_only: bool,
    ) -> impl Future<Output = Option<RobotsResponse>> + Send + 'a;
}

impl<T: RobotsFetcher + Send + Sync + ?Sized> RobotsFetcher for Arc<T> {
    fn fetch_robots<'a>(
        &'a self,
        url: &'a str,
        max_bytes: usize,
        public_only: bool,
    ) -> impl Future<Output = Option<RobotsResponse>> + Send + 'a {
        (**self).fetch_robots(url, max_bytes, public_only)
    }
}

const TTL: Duration = Duration::from_secs(3600);
const MAX_HOSTS: usize = 500;
const MAX_CRAWL_DELAY_SECS: f64 = 30.0;
const AGENT_NAME: &str = "pleb";

#[derive(Debug, Clone, PartialEq, Eq)]
struct RobotsRule {
    pattern: String,
    allow: bool,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct RobotsRules {
    rules: Vec<RobotsRule>,
    pub(crate) sitemaps: Vec<String>,
    crawl_delay: Option<Duration>,
}

impl RobotsRules {
    pub(crate) fn disallow_all() -> Self {
        Self {
            rules: vec![RobotsRule {
                pattern: "/".to_string(),
                allow: false,
            }],
            sitemaps: Vec::new(),
            crawl_delay: None,
        }
    }

    fn parse(body: &str, agent: &str) -> Self {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum GroupMatch {
            None,
            Wildcard,
            Specific,
        }

        let mut current = GroupMatch::None;
        let mut saw_group_directive = false;
        let mut has_specific_group = false;
        let mut specific_rules: Vec<RobotsRule> = Vec::new();
        let mut wildcard_rules: Vec<RobotsRule> = Vec::new();
        let mut specific_delay: Option<Duration> = None;
        let mut wildcard_delay: Option<Duration> = None;
        let mut sitemaps: Vec<String> = Vec::new();
        let mut seen_sitemaps: HashSet<String> = HashSet::new();

        let body = body.strip_prefix('\u{FEFF}').unwrap_or(body);
        for raw_line in body.split(['\n', '\r']) {
            let line = raw_line.split('#').next().unwrap_or("").trim();
            let Some((raw_key, raw_value)) = line.split_once(':') else {
                continue;
            };
            let key = raw_key.trim();
            let value = raw_value.trim();

            if key.eq_ignore_ascii_case("sitemap") {
                if let Ok(parsed) = url::Url::parse(value) {
                    if matches!(parsed.scheme(), "http" | "https")
                        && seen_sitemaps.insert(value.to_string())
                    {
                        sitemaps.push(value.to_string());
                    }
                }
                continue;
            }

            if key.eq_ignore_ascii_case("user-agent") {
                if saw_group_directive {
                    current = GroupMatch::None;
                    saw_group_directive = false;
                }
                let token = extract_product_token(value);
                if token.eq_ignore_ascii_case(agent) {
                    current = GroupMatch::Specific;
                    has_specific_group = true;
                } else if token == "*" && current != GroupMatch::Specific {
                    current = GroupMatch::Wildcard;
                }
                continue;
            }

            saw_group_directive = true;
            if current == GroupMatch::None {
                continue;
            }

            if key.eq_ignore_ascii_case("allow") || key.eq_ignore_ascii_case("disallow") {
                if value.is_empty() {
                    continue;
                }
                let allow = key.eq_ignore_ascii_case("allow");
                let normalized = normalize_robots_path(value);
                let rule = RobotsRule {
                    pattern: normalized,
                    allow,
                };
                match current {
                    GroupMatch::Specific => specific_rules.push(rule),
                    GroupMatch::Wildcard => wildcard_rules.push(rule),
                    GroupMatch::None => {}
                }
            } else if key.eq_ignore_ascii_case("crawl-delay") {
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

        // RFC 9309 §2.2.1: specific user-agent groups completely override `*` groups.
        let rules = if has_specific_group {
            specific_rules
        } else {
            wildcard_rules
        };
        let crawl_delay = specific_delay.or(wildcard_delay);

        Self {
            rules,
            sitemaps,
            crawl_delay,
        }
    }

    pub(crate) fn is_url_allowed(&self, url: &str) -> bool {
        if self.rules.is_empty() {
            return true;
        }
        let Ok(parsed) = url::Url::parse(url) else {
            return self.is_target_allowed("/");
        };
        self.is_url_allowed_parsed(&parsed)
    }

    pub(crate) fn is_url_allowed_parsed(&self, parsed: &url::Url) -> bool {
        if self.rules.is_empty() {
            return true;
        }
        let target = target_path_and_query(parsed);
        self.is_target_allowed(&target)
    }

    fn is_target_allowed(&self, target: &str) -> bool {
        let normalized_target = normalize_robots_path(target);

        let mut best_allow: Option<usize> = None;
        let mut best_disallow: Option<usize> = None;

        for rule in &self.rules {
            if pattern_matches(&rule.pattern, &normalized_target) {
                let specificity = rule.pattern.len();
                if rule.allow {
                    best_allow = Some(best_allow.map_or(specificity, |prev| prev.max(specificity)));
                } else {
                    best_disallow =
                        Some(best_disallow.map_or(specificity, |prev| prev.max(specificity)));
                }
            }
        }

        match (best_allow, best_disallow) {
            (_, None) => true,
            (None, Some(_)) => false,
            // RFC 9309 §2.2.2: longest match wins; on equal length, Allow wins.
            (Some(allow_len), Some(disallow_len)) => allow_len >= disallow_len,
        }
    }
}

/// Fuzz/regression entry point exercising RFC 9309 `robots.txt` parsing, wildcard matching,
/// longest-match specificity, `Allow`-over-`Disallow` tie-breaking, and specific-agent override.
#[doc(hidden)]
pub fn fuzz_parse_robots(body: &str) {
    let rules = RobotsRules::parse(body, AGENT_NAME);

    // Semantic oracle 1: extracted sitemaps must be unique valid http/https URLs and
    // Crawl-delay must remain bounded by MAX_CRAWL_DELAY_SECS.
    let mut seen_sitemaps = HashSet::new();
    for sitemap in &rules.sitemaps {
        let parsed = url::Url::parse(sitemap).expect("recorded sitemap must be a valid URL");
        assert!(
            matches!(parsed.scheme(), "http" | "https"),
            "recorded sitemap must use http or https: {sitemap}"
        );
        assert!(
            seen_sitemaps.insert(sitemap.as_str()),
            "recorded sitemaps must be deduplicated: {sitemap}"
        );
    }
    if let Some(delay) = rules.crawl_delay {
        assert!(
            delay <= Duration::from_secs_f64(MAX_CRAWL_DELAY_SECS),
            "crawl-delay exceeded cap: {delay:?}"
        );
    }

    // Semantic oracle 2: deterministic matching + RFC 9309 §2.2.2 unreserved percent-encoding
    // equivalence (`%41` == `A`, `%7e` == `~`).
    for (a, b) in [
        ("https://fuzz.example/", "https://fuzz.example/"),
        (
            "https://fuzz.example/docs/Alpha~1?page=2",
            "https://fuzz.example/docs/%41lpha%7e1?page=2",
        ),
        (
            "https://fuzz.example/admin/secret.html",
            "https://fuzz.example/admin/secret%2ehtml",
        ),
    ] {
        assert_eq!(
            rules.is_url_allowed(a),
            rules.is_url_allowed(b),
            "RFC 9309 unreserved percent-encoding equivalence violated for {a} vs {b}"
        );
    }

    // Semantic oracle 3: RFC 9309 longest-match, Allow-over-Disallow tie-breaking,
    // wildcard/anchor precedence, and specific User-agent override driven by fuzzed segment.
    let seg: String = body
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(16)
        .collect();
    let seg = if seg.is_empty() { "alpha" } else { &seg };

    let specificity_doc =
        format!("User-agent: *\nDisallow: /{seg}\nAllow: /{seg}/pub\nDisallow: /{seg}/pub/sec$\n");
    let specificity_rules = RobotsRules::parse(&specificity_doc, AGENT_NAME);
    assert!(!specificity_rules.is_url_allowed(&format!("https://fuzz.example/{seg}/private")));
    assert!(specificity_rules.is_url_allowed(&format!("https://fuzz.example/{seg}/pub/open")));
    assert!(!specificity_rules.is_url_allowed(&format!("https://fuzz.example/{seg}/pub/sec")));
    assert!(specificity_rules.is_url_allowed(&format!("https://fuzz.example/{seg}/pub/sec/child")));

    // Equal-length Allow vs Disallow must always resolve to Allow regardless of declaration order.
    let tie_da = format!("User-agent: *\nDisallow: /{seg}/tie\nAllow: /{seg}/tie\n");
    let tie_ad = format!("User-agent: *\nAllow: /{seg}/tie\nDisallow: /{seg}/tie\n");
    let tie_url = format!("https://fuzz.example/{seg}/tie/page");
    assert!(RobotsRules::parse(&tie_da, AGENT_NAME).is_url_allowed(&tie_url));
    assert!(RobotsRules::parse(&tie_ad, AGENT_NAME).is_url_allowed(&tie_url));

    // Wildcard Disallow beaten by a strictly longer Allow, plus specific `pleb` agent override.
    let wildcard_doc =
        format!("User-agent: *\nDisallow: /*/{seg}*\nAllow: /allowed-prefix/{seg}/public\n");
    let wildcard_rules = RobotsRules::parse(&wildcard_doc, AGENT_NAME);
    assert!(!wildcard_rules.is_url_allowed(&format!("https://fuzz.example/x/{seg}1")));
    assert!(wildcard_rules.is_url_allowed(&format!(
        "https://fuzz.example/allowed-prefix/{seg}/public/doc"
    )));

    let override_doc =
        format!("User-agent: *\nDisallow: /\n\nUser-agent: {AGENT_NAME}\nAllow: /{seg}\n");
    let override_rules = RobotsRules::parse(&override_doc, AGENT_NAME);
    assert!(override_rules.is_url_allowed(&format!("https://fuzz.example/{seg}/item")));
}

struct CacheEntry {
    rules: Arc<RobotsRules>,
    fetched_at: Instant,
}

#[derive(Default)]
pub struct RobotsCache {
    politeness: crate::politeness::OriginPoliteness,
    entries: Mutex<HashMap<String, CacheEntry>>,
    origin_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl RobotsCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_politeness(politeness: &crate::politeness::OriginPoliteness) -> Self {
        Self {
            politeness: politeness.clone(),
            ..Self::default()
        }
    }

    pub async fn is_allowed<F: RobotsFetcher + ?Sized>(&self, fetcher: &F, url: &str) -> bool {
        self.is_allowed_with_policy(fetcher, url, false).await
    }

    /// Evaluate `robots.txt` allow/deny while honoring `public_only` destination isolation.
    pub async fn is_allowed_with_policy<F: RobotsFetcher + ?Sized>(
        &self,
        fetcher: &F,
        url: &str,
        public_only: bool,
    ) -> bool {
        self.is_allowed_since(fetcher, url, public_only, None).await
    }

    pub(crate) async fn is_allowed_since<F: RobotsFetcher + ?Sized>(
        &self,
        fetcher: &F,
        url: &str,
        public_only: bool,
        fresh_since: Option<Instant>,
    ) -> bool {
        let Some(origin) = origin_for_url(url) else {
            return false;
        };

        let rules = self
            .get_robots(fetcher, &origin, public_only, fresh_since)
            .await;

        rules.is_url_allowed(url)
    }

    /// Use one origin policy for both sitemap discovery and all of its entries.
    pub(crate) async fn sitemap_rules<F: RobotsFetcher + ?Sized>(
        &self,
        fetcher: &F,
        url: &str,
        public_only: bool,
    ) -> Option<Arc<RobotsRules>> {
        let origin = origin_for_url(url)?;
        Some(self.get_robots(fetcher, &origin, public_only, None).await)
    }

    /// Extract the applicable `Crawl-delay` directive (in seconds) for our user agent or `*`.
    pub(crate) async fn crawl_delay_with_policy<F: RobotsFetcher + ?Sized>(
        &self,
        fetcher: &F,
        url: &str,
        public_only: bool,
    ) -> Option<Duration> {
        let origin = origin_for_url(url)?;
        let rules = self.get_robots(fetcher, &origin, public_only, None).await;
        rules.crawl_delay
    }

    async fn get_robots<F: RobotsFetcher + ?Sized>(
        &self,
        fetcher: &F,
        origin: &str,
        public_only: bool,
        fresh_since: Option<Instant>,
    ) -> Arc<RobotsRules> {
        let cache_key = if public_only {
            format!("pub:{origin}")
        } else {
            origin.to_string()
        };
        if let Some(cached) = self.get_cached(&cache_key, fresh_since) {
            return cached;
        }

        let Some(origin_lock) = self.origin_lock(&cache_key) else {
            return Arc::new(RobotsRules::disallow_all());
        };
        let _guard = origin_lock.lock().await;

        if let Some(cached) = self.get_cached(&cache_key, fresh_since) {
            return cached;
        }

        // RFC 9309 §2.5 recommends parsing at least the first 500 KiB; cap at 512 KiB
        // so long-lived servers bound per-host robots.txt RAM usage.
        const MAX_ROBOTS_BYTES: usize = 512 * 1024;
        let robots_url = format!("{}/robots.txt", origin);
        let Some(resp) = fetcher
            .fetch_robots(&robots_url, MAX_ROBOTS_BYTES, public_only)
            .await
        else {
            // RFC 9309 §2.3.1.4: unreachable/network/oversized failures fail closed
            // without poisoning the 1-hour cache.
            return Arc::new(RobotsRules::disallow_all());
        };
        let rules = match resp.status {
            // RFC 9309 §2.3.1.1: 2xx responses parse robots.txt rules.
            200..=299 => Arc::new(RobotsRules::parse(&resp.body, AGENT_NAME)),
            // RFC 9309 §2.3.1.4: 429 and 5xx (and unresolved non-2xx/4xx) fail closed
            // without caching for the full TTL so recovery takes effect immediately.
            429 | 500..=599 => return Arc::new(RobotsRules::disallow_all()),
            // RFC 9309 §2.3.1.3: 4xx (other than 429) grants full allow.
            400..=499 => Arc::new(RobotsRules::default()),
            _ => return Arc::new(RobotsRules::disallow_all()),
        };

        // Publish the delay before making the rules visible, including for
        // direct reads and sitemap checks that did not enter through crawl.
        if let Some(delay) = rules.crawl_delay {
            self.politeness.record_crawl_delay(origin, delay);
        }
        if let Ok(mut cache) = self.entries.lock() {
            cache_robots(&mut cache, cache_key, Arc::clone(&rules), Instant::now());
        }
        rules
    }

    fn get_cached(&self, origin: &str, fresh_since: Option<Instant>) -> Option<Arc<RobotsRules>> {
        let cache = self.entries.lock().ok()?;
        let entry = cache.get(origin)?;
        if entry.fetched_at.elapsed() < TTL
            && fresh_since.is_none_or(|since| entry.fetched_at >= since)
        {
            Some(Arc::clone(&entry.rules))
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
    rules: Arc<RobotsRules>,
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
    cache.insert(cache_key, CacheEntry { rules, fetched_at });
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

/// Extract RFC 9309 §2.2.1 product token (`*` or leading `[A-Za-z_-]+`, stripping any `/version`).
fn extract_product_token(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed == "*" {
        return "*";
    }
    let end = trimmed
        .bytes()
        .position(|b| !(b.is_ascii_alphabetic() || b == b'-' || b == b'_'))
        .unwrap_or(trimmed.len());
    &trimmed[..end]
}

fn target_path_and_query(parsed: &url::Url) -> String {
    let path = parsed.path();
    let path = if path.is_empty() { "/" } else { path };
    match parsed.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    }
}

/// Normalize a robots.txt rule pattern or target path per RFC 9309 §2.2.2:
/// - Decode percent-encoded unreserved ASCII bytes (`A-Z`, `a-z`, `0-9`, `-`, `.`, `_`, `~`).
/// - Uppercase hex digits in remaining valid `%XX` escapes (preserving reserved escapes like `%2F`).
/// - Percent-encode non-ASCII bytes as uppercase `%XX`.
fn normalize_robots_path(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            if let (Some(hi), Some(lo)) = (
                bytes.get(i + 1).copied().and_then(crate::hex_nibble),
                bytes.get(i + 2).copied().and_then(crate::hex_nibble),
            ) {
                let decoded = (hi << 4) | lo;
                if is_unreserved_uri_byte(decoded) {
                    out.push(decoded as char);
                } else {
                    out.push('%');
                    out.push(HEX[hi as usize] as char);
                    out.push(HEX[lo as usize] as char);
                }
                i += 3;
                continue;
            }
            out.push('%');
            i += 1;
        } else if b >= 0x80 {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
            i += 1;
        } else {
            out.push(b as char);
            i += 1;
        }
    }
    out
}

fn is_unreserved_uri_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

/// Linear-time RFC 9309 wildcard matcher (`*` matches any sequence, trailing `$` anchors to end)
/// using greedy literal-run matching with `memchr::memmem::find`.
fn pattern_matches(pattern: &str, path: &str) -> bool {
    let (anchored_end, pat_str) = match pattern.strip_suffix('$') {
        Some(prefix) => (true, prefix),
        None => (false, pattern),
    };
    let pat = pat_str.as_bytes();
    let txt = path.as_bytes();

    let Some(first_star) = memchr::memchr(b'*', pat) else {
        return if anchored_end {
            txt == pat
        } else {
            txt.starts_with(pat)
        };
    };

    let prefix = &pat[..first_star];
    if !txt.starts_with(prefix) {
        return false;
    }
    let mut pos = prefix.len();
    let mut rest = &pat[first_star + 1..];

    while let Some(next_star) = memchr::memchr(b'*', rest) {
        let lit = &rest[..next_star];
        if !lit.is_empty() {
            let Some(found) = memchr::memmem::find(&txt[pos..], lit) else {
                return false;
            };
            pos += found + lit.len();
        }
        rest = &rest[next_star + 1..];
    }

    if rest.is_empty() {
        true
    } else if anchored_end {
        txt[pos..].ends_with(rest)
    } else {
        memchr::memmem::find(&txt[pos..], rest).is_some()
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[tokio::test]
    async fn direct_robots_checks_publish_the_delay_to_the_transport_before_returning() {
        struct Rules;
        impl RobotsFetcher for Rules {
            async fn fetch_robots<'a>(
                &'a self,
                _: &'a str,
                _: usize,
                _: bool,
            ) -> Option<RobotsResponse> {
                Some(RobotsResponse {
                    status: 200,
                    body: "User-agent: *\nCrawl-delay: 1.25\n".into(),
                })
            }
        }
        let limiter = crate::politeness::OriginPoliteness::new();
        let cache = RobotsCache::with_politeness(&limiter);
        assert!(cache.is_allowed(&Rules, "https://example.org:8443/a").await);
        assert_eq!(
            limiter.recorded_spacing("https://example.org:8443"),
            Duration::from_millis(1250)
        );
        assert_eq!(
            limiter.recorded_spacing("https://example.org"),
            Duration::ZERO
        );
    }

    #[test]
    fn fresh_robots_entries_are_bounded_across_distinct_hosts() {
        let mut cache = HashMap::new();
        let now = Instant::now();
        for index in 0..=MAX_HOSTS {
            cache_robots(
                &mut cache,
                format!("https://site-{index:03}.example"),
                Arc::new(RobotsRules::default()),
                now + Duration::from_millis(index as u64),
            );
            assert!(cache.len() <= MAX_HOSTS);
        }
        assert_eq!(cache.len(), MAX_HOSTS);
        assert!(!cache.contains_key("https://site-000.example"));
        let retained = "https://site-001.example";
        let updated = Arc::new(RobotsRules::parse(
            "User-agent: *\nDisallow: /secret\n",
            AGENT_NAME,
        ));
        cache_robots(
            &mut cache,
            retained.into(),
            updated,
            now + Duration::from_secs(1),
        );
        assert_eq!(cache.len(), MAX_HOSTS);
        assert!(!cache[retained]
            .rules
            .is_url_allowed("https://site-001.example/secret/doc"));
    }

    #[test]
    fn rfc9309_pleb_group_overrides_wildcard_disallow() {
        let robots = "User-agent: *\nDisallow: /\n\nUser-agent: pleb\nAllow: /\n";
        let rules = RobotsRules::parse(robots, AGENT_NAME);
        assert!(rules.is_url_allowed("https://example.com/docs"));

        // Empty specific group also overrides wildcard disallow.
        let empty_specific = "User-agent: *\nDisallow: /\n\nUser-agent: pleb/1.0\nDisallow:\n";
        assert!(RobotsRules::parse(empty_specific, AGENT_NAME)
            .is_url_allowed("https://example.com/anything"));

        let fallback_disallow = "User-agent: *\nDisallow: /private\n";
        assert!(!RobotsRules::parse(fallback_disallow, AGENT_NAME)
            .is_url_allowed("https://example.com/private/page"));
    }

    #[test]
    fn rfc9309_specificity_ties_wildcards_anchors_and_percent_encoding() {
        let robots = "\u{FEFF}\
            User-agent: *\n\
            Disallow: /docs/\n\
            Allow: /docs/public/\n\
            Disallow: /docs/public/secret$\n\
            Allow: /tie\n\
            Disallow: /tie\n\
            Disallow: /*.pdf$\n\
            Disallow: /café/\n\
            Disallow: /a%2Fb\n\
            Sitemap: https://example.com/sitemap.xml\n\
            Crawl-delay: 2.5\n";
        let rules = RobotsRules::parse(robots, AGENT_NAME);

        assert!(!rules.is_url_allowed("https://example.com/docs/internal"));
        assert!(rules.is_url_allowed("https://example.com/docs/public/guide"));
        assert!(!rules.is_url_allowed("https://example.com/docs/public/secret"));
        assert!(rules.is_url_allowed("https://example.com/docs/public/secret/more"));
        // Tie goes to Allow.
        assert!(rules.is_url_allowed("https://example.com/tie/page"));
        // Wildcard + end anchor.
        assert!(!rules.is_url_allowed("https://example.com/files/report.pdf"));
        assert!(rules.is_url_allowed("https://example.com/files/report.pdf?download=1"));
        // Percent-encoding normalization: UTF-8 and unreserved match; reserved %2F stays distinct.
        assert!(!rules.is_url_allowed("https://example.com/caf%c3%a9/menu"));
        assert!(!rules.is_url_allowed("https://example.com/a%2fb"));
        assert!(rules.is_url_allowed("https://example.com/a/b"));
        assert_eq!(rules.sitemaps, vec!["https://example.com/sitemap.xml"]);
        assert_eq!(rules.crawl_delay, Some(Duration::from_secs_f64(2.5)));
    }

    #[test]
    fn wildcard_literal_run_matcher_matches_backtracking_reference() {
        fn reference_matches(pattern: &str, path: &str) -> bool {
            let (anchored_end, pat_str) = match pattern.strip_suffix('$') {
                Some(prefix) => (true, prefix),
                None => (false, pattern),
            };
            let pat = pat_str.as_bytes();
            let txt = path.as_bytes();
            let mut pi = 0usize;
            let mut ti = 0usize;
            let mut star_pi: Option<usize> = None;
            let mut star_ti = 0usize;
            while pi < pat.len() || (anchored_end && ti < txt.len()) {
                if pi < pat.len() && pat[pi] == b'*' {
                    while pi < pat.len() && pat[pi] == b'*' {
                        pi += 1;
                    }
                    if !anchored_end && pi == pat.len() {
                        return true;
                    }
                    star_pi = Some(pi);
                    star_ti = ti;
                    continue;
                }
                if pi < pat.len() && ti < txt.len() && pat[pi] == txt[ti] {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                if let Some(sp) = star_pi {
                    if star_ti < txt.len() {
                        star_ti += 1;
                        ti = star_ti;
                        pi = sp;
                        continue;
                    }
                }
                return false;
            }
            true
        }

        let patterns = [
            "",
            "$",
            "*",
            "*$",
            "**",
            "**$",
            "/",
            "/$",
            "/a",
            "/a$",
            "/a*",
            "/a*$",
            "/*a",
            "/*a$",
            "a*a",
            "a*a$",
            "a**b*c",
            "a**b*c$",
            "/*/*/",
            "/*/*/$",
            "/*.pdf$",
            "/ab*ab*ab$",
            "*a*b*c*",
        ];
        let paths = [
            "",
            "/",
            "/a",
            "/ab",
            "/aa",
            "/a/b/c/",
            "/a/b/c/d",
            "/files/report.pdf",
            "/files/report.pdf?x=1",
            "a",
            "aa",
            "ab",
            "abc",
            "aXXbYYc",
            "aXXbYYcZ",
            "/abababab",
            "/ab1ab2ab",
            "/ab1ab2ab3",
        ];
        for pat in patterns {
            for path in paths {
                assert_eq!(
                    pattern_matches(pat, path),
                    reference_matches(pat, path),
                    "mismatch for pattern={pat:?} path={path:?}"
                );
            }
        }
        // Exhaustive small alphabet fuzzing (deterministic PRNG).
        let alphabet = *b"ab*";
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize
        };
        for _ in 0..5000 {
            let pat_len = next() % 8;
            let mut pat = String::with_capacity(pat_len + 1);
            for _ in 0..pat_len {
                pat.push(alphabet[next() % alphabet.len()] as char);
            }
            if next() % 2 == 0 {
                pat.push('$');
            }
            let txt_len = next() % 10;
            let mut txt = String::with_capacity(txt_len);
            for _ in 0..txt_len {
                txt.push(if next() % 2 == 0 { 'a' } else { 'b' });
            }
            assert_eq!(
                pattern_matches(&pat, &txt),
                reference_matches(&pat, &txt),
                "mismatch for pattern={pat:?} path={txt:?}"
            );
        }
    }
}
