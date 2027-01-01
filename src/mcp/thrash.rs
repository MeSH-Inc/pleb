use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::context::RuntimeContext;
use crate::policy::BlockReason;
use crate::search;

const SESSION_THRASH_WARNING_THRESHOLD: usize = 5;
const SESSION_TIMEOUT_WARNING_THRESHOLD: usize = 2;
const SESSION_THRASH_MAP_CAP: usize = 256;
const SESSION_WALLED_HOSTS_CAP: usize = 256;

struct SessionThrashState {
    ctx: Weak<RuntimeContext>,
    by_host: HashMap<String, (usize, u64)>,
    by_stem: HashMap<String, (usize, u64)>,
    thrash_seq: u64,
    walled_hosts: HashMap<String, (BlockReason, u64)>,
    walled_seq: u64,
    timed_out_hosts: HashMap<String, (usize, u64)>,
    timeout_seq: u64,
}

fn session_thrash_registry() -> &'static Mutex<Vec<SessionThrashState>> {
    static REGISTRY: OnceLock<Mutex<Vec<SessionThrashState>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

fn normalize_thrash_host(raw: &str) -> Option<String> {
    let norm = search::normalize_site(raw)?;
    let host = norm.split('/').next().unwrap_or(&norm);
    let host = host.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).trim();
    (!host.is_empty()).then(|| host.to_owned())
}

fn normalize_thrash_hosts(query: &str, site: Option<&str>) -> BTreeSet<String> {
    let mut hosts = BTreeSet::new();
    if let Some(raw_site) = site {
        for entry in search::normalize_sites(raw_site) {
            if let Some(host) = normalize_thrash_host(&entry) {
                hosts.insert(host);
            }
        }
    }
    for entry in search::site_constraints(query, None) {
        if let Some(host) = normalize_thrash_host(&entry) {
            hosts.insert(host);
        }
    }
    hosts
}

fn normalize_thrash_stem(query: &str) -> Option<String> {
    let focused = search::derive_read_focus(query)?;
    let mut tokens: Vec<String> = focused
        .split_whitespace()
        .map(|tok| {
            tok.trim_matches(|c: char| !c.is_alphanumeric())
                .to_ascii_lowercase()
        })
        .filter(|tok| !tok.is_empty())
        .collect();
    if tokens.is_empty() {
        return None;
    }
    tokens.sort();
    tokens.dedup();
    Some(tokens.join(" "))
}

fn session_thrash_entry_mut<'a>(
    guard: &'a mut Vec<SessionThrashState>,
    ctx: &Arc<RuntimeContext>,
) -> &'a mut SessionThrashState {
    let key = Arc::downgrade(ctx);
    // Drop entries for ended sessions before lookup so allocator address reuse cannot collide.
    guard.retain(|entry| entry.ctx.strong_count() > 0);
    if let Some(pos) = guard.iter().position(|entry| entry.ctx.ptr_eq(&key)) {
        &mut guard[pos]
    } else {
        guard.push(SessionThrashState {
            ctx: key,
            by_host: HashMap::new(),
            by_stem: HashMap::new(),
            thrash_seq: 0,
            walled_hosts: HashMap::new(),
            walled_seq: 0,
            timed_out_hosts: HashMap::new(),
            timeout_seq: 0,
        });
        guard.last_mut().expect("just pushed")
    }
}

pub(super) fn record_session_walled_host(
    ctx: &Arc<RuntimeContext>,
    raw_url: &str,
    reason: BlockReason,
) {
    let Some(host) = url::Url::parse(raw_url)
        .ok()
        .and_then(|u| u.host_str().and_then(normalize_thrash_host))
    else {
        return;
    };
    let mut guard = session_thrash_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let entry = session_thrash_entry_mut(&mut guard, ctx);
    entry.walled_seq = entry.walled_seq.wrapping_add(1);
    let seq = entry.walled_seq;
    if !entry.walled_hosts.contains_key(&host)
        && entry.walled_hosts.len() >= SESSION_WALLED_HOSTS_CAP
    {
        if let Some(oldest_key) = entry
            .walled_hosts
            .iter()
            .min_by_key(|(_, (_, s))| *s)
            .map(|(k, _)| k.clone())
        {
            entry.walled_hosts.remove(&oldest_key);
        }
    }
    entry.walled_hosts.insert(host, (reason, seq));
}

pub(super) fn record_session_timeout_host(
    ctx: &Arc<RuntimeContext>,
    raw_url: &str,
) -> Option<String> {
    let host = url::Url::parse(raw_url)
        .ok()
        .and_then(|u| u.host_str().and_then(normalize_thrash_host))?;
    let mut guard = session_thrash_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let entry = session_thrash_entry_mut(&mut guard, ctx);
    entry.timeout_seq = entry.timeout_seq.wrapping_add(1);
    let seq = entry.timeout_seq;
    if !entry.timed_out_hosts.contains_key(&host)
        && entry.timed_out_hosts.len() >= SESSION_WALLED_HOSTS_CAP
    {
        if let Some(oldest_key) = entry
            .timed_out_hosts
            .iter()
            .min_by_key(|(_, (_, s))| *s)
            .map(|(k, _)| k.clone())
        {
            entry.timed_out_hosts.remove(&oldest_key);
        }
    }
    let count = match entry.timed_out_hosts.get_mut(&host) {
        Some((count, last_seq)) => {
            *count += 1;
            *last_seq = seq;
            *count
        }
        None => {
            entry.timed_out_hosts.insert(host.clone(), (1, seq));
            1
        }
    };
    (count >= SESSION_TIMEOUT_WARNING_THRESHOLD).then(|| {
        format!(
            "Host '{host}' has timed out {count} times in this session; pivot to another source instead of retrying this host."
        )
    })
}

fn format_walled_thrash_warning(host: &str, count: usize, reason: BlockReason) -> String {
    match reason {
        BlockReason::RateLimited => format!(
            "Repeated uncached searches ({count}) for host '{host}' in this session; '{host}' returned rate_limited in this session—pause before querying this host or pass exclude_site."
        ),
        other => format!(
            "Repeated uncached searches ({count}) for host '{host}' in this session; '{host}' already returned {} in this session—stop searching this host or pass exclude_site.",
            other.as_str()
        ),
    }
}

fn format_generic_thrash_warning(subject: &str, count: usize, public_only: bool) -> String {
    if public_only {
        format!(
            "Repeated uncached searches ({count}) for {subject} in this session; try pleb_fetch with find or outline instead of repeating searches."
        )
    } else {
        format!(
            "Repeated uncached searches ({count}) for {subject} in this session; try pleb_fetch with render:\"cef\", find, or outline instead of repeating searches."
        )
    }
}

pub(super) fn record_session_search_thrash(
    ctx: &Arc<RuntimeContext>,
    query: &str,
    site: Option<&str>,
) -> Option<String> {
    let hosts = normalize_thrash_hosts(query, site);
    let stem = normalize_thrash_stem(query);
    if hosts.is_empty() && stem.is_none() {
        return None;
    }
    let mut guard = session_thrash_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let entry = session_thrash_entry_mut(&mut guard, ctx);
    let bump_capped = |map: &mut HashMap<String, (usize, u64)>, seq: &mut u64, key: String| {
        *seq = seq.wrapping_add(1);
        let cur_seq = *seq;
        if !map.contains_key(&key) && map.len() >= SESSION_THRASH_MAP_CAP {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, (_, s))| *s)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        let slot = map.entry(key).or_insert((0, cur_seq));
        slot.0 += 1;
        slot.1 = cur_seq;
        slot.0
    };
    let host_counts: Vec<(String, usize)> = hosts
        .into_iter()
        .map(|host| {
            let count = bump_capped(&mut entry.by_host, &mut entry.thrash_seq, host.clone());
            (host, count)
        })
        .collect();
    let top_walled = host_counts
        .iter()
        .filter_map(|(host, hc)| {
            entry
                .walled_hosts
                .get(host)
                .map(|(reason, _)| (host.clone(), *hc, *reason))
        })
        .max_by_key(|(_, hc, _)| *hc);
    let top_host = host_counts.into_iter().max_by_key(|(_, count)| *count);
    let top_stem = stem.map(|stem| {
        let count = bump_capped(&mut entry.by_stem, &mut entry.thrash_seq, stem.clone());
        (stem, count)
    });
    let public_only = ctx.config.mcp_public_only;
    match (top_host, top_stem) {
        (Some((host, hc)), Some((_, sc))) if hc >= SESSION_THRASH_WARNING_THRESHOLD && hc >= sc => {
            if let Some((walled_host, walled_hc, reason)) = top_walled {
                Some(format_walled_thrash_warning(
                    &walled_host,
                    walled_hc,
                    reason,
                ))
            } else {
                Some(format_generic_thrash_warning(
                    &format!("host '{host}'"),
                    hc,
                    public_only,
                ))
            }
        }
        (_, Some((stem, sc))) if sc >= SESSION_THRASH_WARNING_THRESHOLD => {
            if let Some((walled_host, walled_hc, reason)) = top_walled {
                Some(format_walled_thrash_warning(
                    &walled_host,
                    walled_hc,
                    reason,
                ))
            } else {
                Some(format_generic_thrash_warning(
                    &format!("query stem '{stem}'"),
                    sc,
                    public_only,
                ))
            }
        }
        (Some((host, hc)), _) if hc >= SESSION_THRASH_WARNING_THRESHOLD => {
            if let Some((walled_host, walled_hc, reason)) = top_walled {
                Some(format_walled_thrash_warning(
                    &walled_host,
                    walled_hc,
                    reason,
                ))
            } else {
                Some(format_generic_thrash_warning(
                    &format!("host '{host}'"),
                    hc,
                    public_only,
                ))
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx(dir: &std::path::Path) -> Arc<RuntimeContext> {
        Arc::new(
            RuntimeContext::new(crate::runtime::RuntimeConfig {
                state_dir: dir.to_path_buf(),
                use_daemon: false,
                no_web_bot_auth: true,
                cef_renderer_executable: Some(dir.join("disabled")),
                ..Default::default()
            })
            .unwrap(),
        )
    }

    #[test]
    fn thrash_normalization_merges_typed_and_inline_site_operators() {
        let hosts = normalize_thrash_hosts(
            "site:www.t-mobile.com/cell-phone-plans site:t-mobile.com Go5G Plus",
            Some("https://www.t-mobile.com/plans"),
        );
        assert_eq!(hosts.len(), 1);
        assert!(hosts.contains("t-mobile.com"));

        let s1 = normalize_thrash_stem("site:www.t-mobile.com Go5G Plus 3 lines");
        let s2 = normalize_thrash_stem("3 lines, plus Go5G!");
        assert_eq!(s1, s2);
        assert_eq!(normalize_thrash_stem("site:t-mobile.com"), None);
    }

    #[test]
    fn thrash_warning_fires_after_five_uncached_searches_and_isolates_sessions() {
        let dir = crate::test_state::TempStateDir::new();
        let ctx_a = test_ctx(dir.path());
        for i in 1..=4 {
            let w = record_session_search_thrash(
                &ctx_a,
                &format!("site:www.t-mobile.com/plan-{i} query-{i}"),
                None,
            );
            assert!(w.is_none(), "call {i} should not warn: {w:?}");
        }
        let w5 = record_session_search_thrash(&ctx_a, "final plan question", Some("t-mobile.com"))
            .expect("5th uncached call for same host must warn");
        assert!(w5.contains("t-mobile.com"), "{w5}");
        assert!(
            w5.contains("pleb_fetch") && w5.contains("render:\"cef\""),
            "{w5}"
        );

        // A distinct session starts with a fresh counter.
        let ctx_b = test_ctx(dir.path());
        for i in 1..=4 {
            assert!(
                record_session_search_thrash(&ctx_b, "Go5G Plus pricing", None).is_none(),
                "stem call {i}"
            );
        }
        let stem_warn = record_session_search_thrash(&ctx_b, "pricing, Go5G Plus!", None)
            .expect("5th uncached call for same stem must warn");
        assert!(
            stem_warn.contains("pleb_fetch") && stem_warn.contains("find"),
            "{stem_warn}"
        );
    }

    #[test]
    fn walled_host_suppresses_cef_thrash_advice_and_enforces_256_entry_cap() {
        let dir = crate::test_state::TempStateDir::new();
        let ctx = test_ctx(dir.path());

        // Permanent wall suppresses CEF retry suggestion on host thrash.
        record_session_walled_host(
            &ctx,
            "https://www.walled.example/pricing",
            BlockReason::CloudflareChallenge,
        );
        for i in 1..=4 {
            assert!(record_session_search_thrash(
                &ctx,
                &format!("site:walled.example/p{i} pricing-{i}"),
                None
            )
            .is_none());
        }
        let warn = record_session_search_thrash(&ctx, "pricing tiers", Some("walled.example"))
            .expect("5th search on walled host warns");
        assert!(warn.contains("cloudflare_challenge"), "{warn}");
        assert!(warn.contains("exclude_site"), "{warn}");
        assert!(
            !warn.contains("render:\"cef\""),
            "must never advise CEF on an already-walled host: {warn}"
        );

        // Stem thrash targeting a walled host also suppresses CEF retry advice.
        let ctx_stem = test_ctx(dir.path());
        record_session_walled_host(
            &ctx_stem,
            "https://limited.example/api",
            BlockReason::RateLimited,
        );
        for _ in 1..=4 {
            assert!(record_session_search_thrash(&ctx_stem, "rate limit docs", None).is_none());
        }
        let stem_warn =
            record_session_search_thrash(&ctx_stem, "rate limit docs", Some("limited.example"))
                .expect("5th stem search touching rate-limited host warns");
        assert!(stem_warn.contains("rate_limited"), "{stem_warn}");
        assert!(stem_warn.contains("pause before querying"), "{stem_warn}");
        assert!(
            stem_warn.contains("(1) for host 'limited.example'"),
            "stem warning must report host count (1), not stem count (5): {stem_warn}"
        );
        assert!(!stem_warn.contains("render:\"cef\""), "{stem_warn}");

        // Capacity bound: inserting 260 distinct walled hosts, search hosts, and stems caps all maps <= 256.
        let ctx_cap = test_ctx(dir.path());
        for i in 0..260 {
            record_session_walled_host(
                &ctx_cap,
                &format!("https://host-{i}.example/page"),
                BlockReason::BotChallenge,
            );
            let _ = record_session_search_thrash(
                &ctx_cap,
                &format!("unique-topic-{i}"),
                Some(&format!("search-host-{i}.example")),
            );
        }
        let guard = session_thrash_registry().lock().unwrap();
        let key = Arc::downgrade(&ctx_cap);
        let state = guard.iter().find(|e| e.ctx.ptr_eq(&key)).unwrap();
        assert_eq!(state.walled_hosts.len(), SESSION_WALLED_HOSTS_CAP);
        assert_eq!(state.by_host.len(), SESSION_THRASH_MAP_CAP);
        assert_eq!(state.by_stem.len(), SESSION_THRASH_MAP_CAP);
        assert!(!state.walled_hosts.contains_key("host-0.example"));
        assert!(!state.walled_hosts.contains_key("host-3.example"));
        assert!(state.walled_hosts.contains_key("host-4.example"));
        assert!(state.walled_hosts.contains_key("host-259.example"));
        assert!(!state.by_host.contains_key("search-host-0.example"));
        assert!(state.by_host.contains_key("search-host-259.example"));
    }

    #[test]
    fn public_only_omits_cef_advice_and_multi_host_prefers_walled_host() {
        let dir = crate::test_state::TempStateDir::new();
        let public_ctx = Arc::new(
            RuntimeContext::new(crate::runtime::RuntimeConfig {
                state_dir: dir.path().to_path_buf(),
                use_daemon: false,
                no_web_bot_auth: true,
                mcp_public_only: true,
                cef_renderer_executable: Some(dir.path().join("disabled")),
                ..Default::default()
            })
            .unwrap(),
        );
        for i in 1..=4 {
            assert!(record_session_search_thrash(
                &public_ctx,
                &format!("site:open.example/p{i} unique-{i}"),
                None
            )
            .is_none());
        }
        let host_warn =
            record_session_search_thrash(&public_ctx, "final question", Some("open.example"))
                .expect("5th host search warns");
        assert!(!host_warn.contains("render:\"cef\""), "{host_warn}");
        assert!(host_warn.contains("find or outline"), "{host_warn}");

        for _ in 1..=4 {
            assert!(
                record_session_search_thrash(&public_ctx, "repeated public stem", None).is_none()
            );
        }
        let stem_warn = record_session_search_thrash(&public_ctx, "repeated public stem", None)
            .expect("5th stem search warns");
        assert!(!stem_warn.contains("render:\"cef\""), "{stem_warn}");
        assert!(stem_warn.contains("find or outline"), "{stem_warn}");

        // Multi-host query: even when unwalled open.example dominates count (6 vs 1),
        // the known walled host is preferred in the warning.
        let multi_ctx = test_ctx(dir.path());
        record_session_walled_host(
            &multi_ctx,
            "https://gated.example/docs",
            BlockReason::CloudflareChallenge,
        );
        for i in 1..=5 {
            let _ = record_session_search_thrash(
                &multi_ctx,
                &format!("site:open.example/x{i} topic-{i}"),
                None,
            );
        }
        let multi_warn = record_session_search_thrash(
            &multi_ctx,
            "site:open.example site:gated.example final",
            None,
        )
        .expect("multi-host thrash warns");
        assert!(
            multi_warn.contains("gated.example") && multi_warn.contains("cloudflare_challenge"),
            "expected walled host warning, got: {multi_warn}"
        );
        assert!(
            multi_warn.contains("(1) for host 'gated.example'"),
            "{multi_warn}"
        );
        assert!(!multi_warn.contains("render:\"cef\""), "{multi_warn}");
    }

    #[test]
    fn repeated_host_timeouts_advise_pivoting_and_enforce_cap() {
        let dir = crate::test_state::TempStateDir::new();
        let ctx = test_ctx(dir.path());
        assert!(record_session_timeout_host(&ctx, "https://man.openbsd.org/sshd_config").is_none());
        // Different host does not trigger the threshold for openbsd.
        assert!(record_session_timeout_host(&ctx, "https://example.org/docs").is_none());
        // Second timeout on the same normalized host (with www. stripped) triggers pivot advice.
        let hint = record_session_timeout_host(&ctx, "https://www.man.openbsd.org/ssh")
            .expect("2nd timeout on same host warns");
        assert!(hint.contains("man.openbsd.org"), "{hint}");
        assert!(hint.contains("2 times"), "{hint}");
        assert!(hint.contains("pivot to another source"), "{hint}");

        let hint3 = record_session_timeout_host(&ctx, "https://man.openbsd.org/pf.conf")
            .expect("3rd timeout keeps warning");
        assert!(hint3.contains("3 times"), "{hint3}");

        for i in 0..260 {
            let _ = record_session_timeout_host(&ctx, &format!("https://slow-{i}.example/page"));
        }
        let guard = session_thrash_registry().lock().unwrap();
        let key = Arc::downgrade(&ctx);
        let state = guard.iter().find(|e| e.ctx.ptr_eq(&key)).unwrap();
        assert_eq!(state.timed_out_hosts.len(), SESSION_WALLED_HOSTS_CAP);
    }
}
