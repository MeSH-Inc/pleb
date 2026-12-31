#[path = "common/state_dir.rs"]
mod state_dir;

use pleb::classify::{
    classify_response, classify_response_with_context, classify_response_with_headers,
    classify_response_with_parsed, ResponseClassification,
};
use pleb::extract::ParsedHtml;
use pleb::policy::{
    plan_strategy, BlockReason, EscalationBackend, PrimaryTransport, RenderMode, SiteCache,
    SiteCacheEntry, SiteRule, SiteRules,
};
use pleb::transport::DiagnosticHeaders;
use state_dir::TempStateDir;
use url::Url;

#[test]
fn strategy_router_precedence() {
    let cef_rule = SiteRule {
        render: Some("cef".to_string()),
        ..Default::default()
    };
    let cronet_rule = SiteRule {
        render: Some("cronet".to_string()),
        ..Default::default()
    };
    let cef_cached = SiteCacheEntry {
        cef_required_for: None,
        strategy: "cef".to_string(),
        updated_at_epoch_secs: 100,
    };

    // Forced modes win over rules and cache.
    let p_forced_cronet = plan_strategy(
        RenderMode::Cronet,
        Some(&cef_rule),
        Some(&cef_cached),
        true,
        true,
        true,
    );
    assert_eq!(p_forced_cronet.primary, PrimaryTransport::Cronet);
    assert_eq!(p_forced_cronet.escalation, EscalationBackend::None);

    let p_forced_cef = plan_strategy(RenderMode::Cef, Some(&cronet_rule), None, true, true, true);
    assert_eq!(p_forced_cef.primary, PrimaryTransport::Cef);
    assert!(!p_forced_cef.allow_cronet_fallback);

    // Auto without CEF or CDP installed never picks CEF or CDP.
    let p_no_cef = plan_strategy(
        RenderMode::Auto,
        Some(&cef_rule),
        Some(&cef_cached),
        false,
        false,
        false,
    );
    assert_eq!(p_no_cef.primary, PrimaryTransport::Cronet);
    assert_eq!(p_no_cef.escalation, EscalationBackend::None);

    // Auto: curated rule beats local cache.
    let p_rule_cef = plan_strategy(RenderMode::Auto, Some(&cef_rule), None, true, false, false);
    assert_eq!(p_rule_cef.primary, PrimaryTransport::Cef);
    assert!(p_rule_cef.allow_cronet_fallback);

    let p_rule_cronet = plan_strategy(
        RenderMode::Auto,
        Some(&cronet_rule),
        Some(&cef_cached),
        true,
        false,
        false,
    );
    assert_eq!(p_rule_cronet.primary, PrimaryTransport::Cronet);
    assert_eq!(p_rule_cronet.escalation, EscalationBackend::Cef);

    // Auto with no rule uses a learned browser.
    let p_cached_cef = plan_strategy(
        RenderMode::Auto,
        None,
        Some(&cef_cached),
        true,
        false,
        false,
    );
    assert_eq!(p_cached_cef.primary, PrimaryTransport::Cef);

    // Explicit CDP render never falls back to Cronet.
    let p_cdp = plan_strategy(RenderMode::Cdp, None, None, true, true, false);
    assert_eq!(p_cdp.primary, PrimaryTransport::Cdp);
    assert_eq!(p_cdp.escalation, EscalationBackend::None);
    assert!(!p_cdp.allow_cronet_fallback);

    // site-rules "render": "cdp" uses Cdp when configured, otherwise falls back cleanly.
    let cdp_rule = SiteRule {
        render: Some("cdp".to_string()),
        ..Default::default()
    };
    let p_rule_cdp = plan_strategy(RenderMode::Auto, Some(&cdp_rule), None, true, true, false);
    assert_eq!(p_rule_cdp.primary, PrimaryTransport::Cdp);
    assert!(p_rule_cdp.allow_cronet_fallback);

    let p_rule_cdp_missing =
        plan_strategy(RenderMode::Auto, Some(&cdp_rule), None, true, false, false);
    assert_eq!(p_rule_cdp_missing.primary, PrimaryTransport::Cronet);
    assert_eq!(p_rule_cdp_missing.escalation, EscalationBackend::Cef);

    // prefer_cdp redirects CEF-preferred rules and caches toward CDP.
    let p_rule_cef_prefer_cdp =
        plan_strategy(RenderMode::Auto, Some(&cef_rule), None, true, true, true);
    assert_eq!(p_rule_cef_prefer_cdp.primary, PrimaryTransport::Cdp);
    assert!(p_rule_cef_prefer_cdp.allow_cronet_fallback);

    // Cached "cdp" strategy selects Cdp primary when available, else Cronet.
    let cdp_cached = SiteCacheEntry {
        cef_required_for: None,
        strategy: "cdp".to_string(),
        updated_at_epoch_secs: 1_000,
    };
    let p_cached_cdp = plan_strategy(RenderMode::Auto, None, Some(&cdp_cached), true, true, false);
    assert_eq!(p_cached_cdp.primary, PrimaryTransport::Cdp);
    assert!(p_cached_cdp.allow_cronet_fallback);

    let p_cached_cef_prefer_cdp =
        plan_strategy(RenderMode::Auto, None, Some(&cef_cached), true, true, true);
    assert_eq!(p_cached_cef_prefer_cdp.primary, PrimaryTransport::Cdp);
}

#[test]
fn site_cache_atomic_save_and_ttl_expiry() {
    let dir_guard = TempStateDir::new();
    let dir = dir_guard.path().to_path_buf();
    let cache_path = dir.join("site-cache.json");

    let cache = SiteCache::load(cache_path.clone());
    cache.record_at("example.com", "cef", 1_000_000);

    let reloaded = SiteCache::load(cache_path.clone());
    assert!(reloaded
        .get_at("www.example.com", 1_000_000 + 3600)
        .is_none());
    assert_eq!(
        reloaded
            .get_at("example.com", 1_000_000 + 3600)
            .map(|e| e.strategy),
        Some("cef".to_string())
    );
    assert!(reloaded
        .get_at("example.com", 1_000_000 + 7 * 24 * 3600 + 1)
        .is_none());

    // Repeated same-strategy record within the refresh interval skips disk rewrite,
    // while a strategy change or post-interval refresh persists immediately.
    let before_same = std::fs::read_to_string(dir.join("site-cache.json")).unwrap();
    cache.record_at("example.com", "cef", 1_000_000 + 60);
    let after_same = std::fs::read_to_string(dir.join("site-cache.json")).unwrap();
    assert_eq!(
        before_same, after_same,
        "unchanged fresh strategy must not rewrite site-cache.json"
    );

    // A network answer removes the hint, also for a process that had read it before.
    assert!(reloaded.get_at("example.com", 1_000_120).is_some());
    cache.record_at("example.com", "cronet", 1_000_000 + 61);
    assert!(reloaded.get_at("example.com", 1_000_120).is_none());
    // A file that could not be read is tried again, although nothing replaced it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |bits| {
            let permissions = std::fs::Permissions::from_mode(bits);
            std::fs::set_permissions(dir.join("site-cache.json"), permissions).unwrap();
        };
        cache.record_at("locked.example", "cef", 1_000_100);
        mode(0o000);
        let reader = SiteCache::load(dir.join("site-cache.json"));
        let _ = reader.get_at("locked.example", 1_000_120);
        mode(0o600);
        assert!(reader.get_at("locked.example", 1_000_120).is_some());
    }
    // Hints written by another process are seen without a restart.
    cache.record_at("app.example", "cdp", 1_000_200);
    assert_eq!(
        reloaded.get_at("app.example", 1_000_260).unwrap().strategy,
        "cdp"
    );
}

#[test]
fn pages_answered_by_the_network_never_write_the_site_cache() {
    let dir = TempStateDir::new();
    let path = dir.path().join("site-cache.json");
    let cache = SiteCache::load(path.clone());
    for strategy in ["cronet", "http1"] {
        cache.record("https://example.com/a", strategy);
    }
    assert!(!path.exists() && !dir.path().join("site-cache.lock").exists());

    // A damaged file is the exception: one update replaces it, so the warning does not repeat.
    for damaged in [b"".as_slice(), b"{\"schema_version\":1,\"entr", b"\xff\x00"] {
        std::fs::write(&path, damaged).unwrap();
        SiteCache::load(path.clone()).record("https://example.com/a", "cronet");
        let repaired: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(repaired["entries"], serde_json::json!({}));
    }
}

#[test]
fn site_rules_bundled_parent_rewrite_and_local_overlay() {
    let dir = TempStateDir::new();
    let overlay = r#"{"rules":{"x.com":{"render":"cronet"},"sub.example.com":{"render":"cef"},"custom.dev":{"render":"cef"},"example.org":{"rewrite_host":"old.example.org"}}}"#;
    dir.write_file("site-rules.json", overlay);
    let rules = SiteRules::load(dir.path());

    // Local overlay overrides bundled x.com rule, preserving www. parent lookup.
    assert_eq!(
        rules.get("www.x.com").and_then(|r| r.render.as_deref()),
        Some("cronet")
    );
    assert_eq!(
        rules.get("custom.dev").and_then(|r| r.render.as_deref()),
        Some("cef")
    );

    // Exact subdomain does not overreach.
    assert!(rules.get("sub.example.com").is_some());
    assert!(rules.get("other.example.com").is_none());

    // Host rewrite works once and does not rewrite the target host again; stale reddit rewrite removed.
    let target = Url::parse("https://example.org/r/rust/").unwrap();
    let rewritten = rules
        .rewrite_url(&target)
        .expect("example.org should rewrite");
    assert_eq!(rewritten.as_str(), "https://old.example.org/r/rust/");
    assert!(rules.rewrite_url(&rewritten).is_none());
    let reddit = Url::parse("https://www.reddit.com/r/rust/").unwrap();
    assert!(rules.rewrite_url(&reddit).is_none());
}

#[test]
fn site_rules_overlay_merges_per_field_and_allows_explicit_null_clear() {
    let dir = TempStateDir::new();
    // Adding accept_markdown on bundled x.com must preserve bundled render and wait_for_selector.
    dir.write_file(
        "site-rules.json",
        r#"{"version":1,"rules":{"x.com":{"accept_markdown":true}}}"#,
    );
    let merged = SiteRules::load(dir.path());
    let x = merged.get("x.com").expect("bundled x.com rule");
    assert_eq!(x.render.as_deref(), Some("cef"));
    assert_eq!(x.wait_for_selector.as_deref(), Some("article"));
    assert!(x.accept_markdown);

    // Explicit null clears a single inherited field without clobbering sibling fields.
    dir.write_file(
        "site-rules.json",
        r#"{"version":1,"rules":{"x.com":{"wait_for_selector":null}}}"#,
    );
    let cleared = SiteRules::load(dir.path());
    let x_cleared = cleared.get("x.com").expect("bundled x.com rule");
    assert_eq!(x_cleared.render.as_deref(), Some("cef"));
    assert_eq!(x_cleared.wait_for_selector, None);
    assert!(!x_cleared.accept_markdown);
}

#[test]
fn site_rules_overlay_isolates_malformed_host_entries_and_rejects_bad_versions() {
    let dir = TempStateDir::new();
    // One malformed host entry must not drop valid sibling entries or bundled rules.
    dir.write_file(
        "site-rules.json",
        r#"{"version":1,"rules":{"broken.example":{"accept_markdown":"yes"},"good.example":{"render":"cef"}}}"#,
    );
    let rules = SiteRules::load(dir.path());
    assert!(rules.get("broken.example").is_none());
    assert_eq!(
        rules.get("good.example").and_then(|r| r.render.as_deref()),
        Some("cef")
    );
    assert_eq!(
        rules.get("x.com").and_then(|r| r.render.as_deref()),
        Some("cef")
    );

    // Unsupported schema versions (0 or > 1) are rejected while keeping bundled rules.
    for bad_version in [0, 2, 99] {
        dir.write_file(
            "site-rules.json",
            format!(
                r#"{{"version":{bad_version},"rules":{{"future.example":{{"render":"cef"}}}}}}"#
            ),
        );
        let rejected = SiteRules::load(dir.path());
        assert!(
            rejected.get("future.example").is_none(),
            "version {bad_version} overlay must be rejected"
        );
        assert_eq!(
            rejected.get("x.com").and_then(|r| r.render.as_deref()),
            Some("cef")
        );
    }

    // Omitted version remains accepted for backward compatibility with existing user overlays.
    dir.write_file(
        "site-rules.json",
        r#"{"rules":{"legacy.example":{"render":"cronet"}}}"#,
    );
    let legacy = SiteRules::load(dir.path());
    assert_eq!(
        legacy
            .get("legacy.example")
            .and_then(|r| r.render.as_deref()),
        Some("cronet")
    );
}

#[test]
fn site_rules_parent_lookup_never_inherits_across_shared_public_suffixes() {
    let dir = TempStateDir::new();
    dir.write_file(
        "site-rules.json",
        r#"{"version":1,"rules":{"github.io":{"render":"cef"},"co.uk":{"render":"cef"},"example.org":{"render":"cef"}}}"#,
    );
    let rules = SiteRules::load(dir.path());

    // Exact shared-suffix keys still match themselves, but tenants underneath must never inherit.
    assert_eq!(
        rules.get("github.io").and_then(|r| r.render.as_deref()),
        Some("cef")
    );
    assert!(rules.get("tenant.github.io").is_none());
    assert!(rules.get("shop.co.uk").is_none());

    // Normal registrable parent domains continue to inherit.
    assert_eq!(
        rules
            .get("www.example.org")
            .and_then(|r| r.render.as_deref()),
        Some("cef")
    );
}

#[cfg(unix)]
#[test]
fn site_rules_load_rejects_symlinks_and_oversized_overlays() {
    use std::os::unix::fs::symlink;

    // 1. Symlinked site-rules.json must be refused.
    let dir = TempStateDir::new();
    let target = dir.path().join("real-rules.json");
    std::fs::write(
        &target,
        r#"{"version":1,"rules":{"symlinked.example":{"render":"cef"}}}"#,
    )
    .unwrap();
    symlink(&target, dir.path().join("site-rules.json")).unwrap();
    let from_symlink = SiteRules::load(dir.path());
    assert!(from_symlink.get("symlinked.example").is_none());
    assert_eq!(
        from_symlink.get("x.com").and_then(|r| r.render.as_deref()),
        Some("cef")
    );

    // 2. Oversized (> 256 KiB) overlay must be refused.
    let dir_big = TempStateDir::new();
    let pad = "a".repeat(260 * 1024);
    let oversized =
        format!(r#"{{"version":1,"note":"{pad}","rules":{{"huge.example":{{"render":"cef"}}}}}}"#);
    assert!(oversized.len() > 256 * 1024);
    dir_big.write_file("site-rules.json", oversized);
    let from_oversized = SiteRules::load(dir_big.path());
    assert!(from_oversized.get("huge.example").is_none());
    assert_eq!(
        from_oversized
            .get("x.com")
            .and_then(|r| r.render.as_deref()),
        Some("cef")
    );
}

#[test]
fn response_classifier_covers_challenges_js_shells_and_normal_pages() {
    let cf_403 = r#"<html><head><title>Just a moment...</title></head>
        <body><script src="https://challenges.cloudflare.com/turnstile/v0/api.js"></script></body></html>"#;
    assert!(matches!(
        classify_response(403, true, cf_403),
        ResponseClassification::Challenge { status: 403, .. }
    ));

    assert_eq!(
        classify_response(403, true, "Forbidden"),
        ResponseClassification::Blocked {
            status: 403,
            reason: BlockReason::OriginForbidden,
        }
    );
    assert_eq!(
        classify_response(404, true, "Not Found"),
        ResponseClassification::HttpError { status: 404 }
    );

    let x_shell = r#"<h1>JavaScript is not available.</h1><p>We've detected that JavaScript is disabled.</p>"#;
    assert!(matches!(
        classify_response(200, true, x_shell),
        ResponseClassification::JavaScriptShell { .. }
    ));

    let next_spa_shell =
        r#"<html><body><div id="__next"></div><script src="/a.js"></script></body></html>"#;
    assert!(matches!(
        classify_response(200, true, next_spa_shell),
        ResponseClassification::JavaScriptShell { .. }
    ));

    let normal_page = "<html><body><h1>Welcome</h1><p>Normal prose content here.</p></body></html>";
    assert_eq!(
        classify_response(200, true, normal_page),
        ResponseClassification::Ok
    );

    // Low-prose HTTP 200 human-verification challenge interstitial classifies as Challenge.
    let human_gate = r#"<html><head><title>Forum - Prove your humanity</title></head>
        <body><main><h1>Prove your humanity</h1>
        <p>We are committed to safety and security. But not for bots. Complete the challenge below and let us know you are a real person.</p>
        </main></body></html>"#;
    assert!(matches!(
        classify_response(200, true, human_gate),
        ResponseClassification::Challenge { status: 200, .. }
    ));

    // Inverse false-positive check: long prose article discussing challenge phrases classifies as Ok.
    let long_article = format!(
        "<html><body><article><h1>Understanding Anti-Bot Verification</h1><p>Modern sites sometimes ask visitors to prove your humanity or verify you are human using CAPTCHA bots before access is granted. {}</p></article></body></html>",
        "Detailed technical explanation of web authentication flows, session cookies, and browser rendering pipelines. ".repeat(10)
    );
    assert_eq!(
        classify_response(200, true, &long_article),
        ResponseClassification::Ok
    );

    // Boilerplate-heavy redirect from non-auth URL to /login with password input classifies as LoginWall.
    let login_redirect_html = format!(
        r#"<html><head><title>Welcome</title></head><body><main><h1>Sign in</h1><p>{}</p><form action="/login" method="post"><input type="text" name="u"><input type="password" name="p"></form></main></body></html>"#,
        "Please sign in to access discussions, configure preferences, and review community policies. ".repeat(10)
    );
    let mut parsed_login = None;
    assert_eq!(
        classify_response_with_context(
            200,
            true,
            Some("https://community.example.com/r/rust/"),
            Some("https://community.example.com/login/?reason=lor2"),
            &login_redirect_html,
            &mut parsed_login,
        ),
        ResponseClassification::Blocked {
            status: 200,
            reason: BlockReason::LoginWall,
        }
    );

    // Inverse false-positive check: direct navigation to /login (no non-auth -> login redirect) with >= 600 prose bytes classifies as Ok.
    let mut parsed_direct_login = None;
    assert_eq!(
        classify_response_with_context(
            200,
            true,
            Some("https://community.example.com/login"),
            Some("https://community.example.com/login"),
            &login_redirect_html,
            &mut parsed_direct_login,
        ),
        ResponseClassification::Ok
    );

    let huge = format!(
        "javascript is not available {}",
        "<p>article</p>".repeat(200_000)
    );
    assert!(huge.len() > 2_000_000);
    assert_eq!(
        classify_response(200, true, &huge),
        ResponseClassification::Ok
    );

    // Lazy parsing only populates ParsedHtml when DOM metrics are actually evaluated.
    let mut parsed: Option<ParsedHtml> = None;
    assert_eq!(
        classify_response_with_parsed(403, true, "Forbidden", &mut parsed),
        ResponseClassification::Blocked {
            status: 403,
            reason: BlockReason::OriginForbidden,
        }
    );
    assert!(parsed.is_none());

    assert!(matches!(
        classify_response_with_parsed(200, true, x_shell, &mut parsed),
        ResponseClassification::JavaScriptShell { .. }
    ));
    assert!(parsed.is_none());

    let loading = r#"<main><div id="root"></div><p>Loading your personalized dashboard...</p></main><noscript>Please enable JavaScript to continue</noscript><script src="/app.js"></script>"#;
    assert!(matches!(
        classify_response_with_parsed(200, true, loading, &mut parsed),
        ResponseClassification::JavaScriptShell { .. }
    ));
    assert!(parsed.is_none());

    // The empty SPA root is also sufficient without a recognized phrase.
    assert!(matches!(
        classify_response_with_parsed(200, true, &loading.replace(" to continue", ""), &mut None),
        ResponseClassification::JavaScriptShell { .. }
    ));

    assert_eq!(
        classify_response_with_parsed(200, true, normal_page, &mut parsed),
        ResponseClassification::Ok
    );
    assert!(parsed.is_some());
}

#[cfg(unix)]
#[test]
fn site_cache_file_has_private_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempStateDir::new();
    let cache_path = dir.join("site-cache.json");
    let cache = SiteCache::load(cache_path.clone());
    cache.record_at("example.com", "cef", 1_000_000);

    let mode = std::fs::metadata(&cache_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn site_cache_concurrent_multi_writer_merges_without_loss() {
    let dir = TempStateDir::new();
    let cache_path = dir.join("site-cache.json");

    let handles: Vec<_> = (0..8)
        .map(|i| {
            let path = cache_path.clone();
            std::thread::spawn(move || {
                let cache = SiteCache::load(path);
                cache.record_at(&format!("host-{i}.example"), "cef", 1_000_000);
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }

    let reloaded = SiteCache::load(cache_path);
    for i in 0..8 {
        assert_eq!(
            reloaded
                .get_at(&format!("host-{i}.example"), 1_000_000 + 60)
                .map(|e| e.strategy),
            Some("cef".to_string()),
            "missing concurrent writer entry for host-{i}.example"
        );
    }
}

#[test]
fn site_cache_recovers_corrupt_json_and_preserves_lock_on_clear() {
    let dir = TempStateDir::new();
    let cache_path = dir.write_file("site-cache.json", "{not valid json");
    let lock_path = dir.join("site-cache.lock");

    let cache = SiteCache::load(cache_path.clone());
    assert!(cache.get_at("example.com", 1_000_000).is_none());

    cache.record_at("example.com", "cef", 1_000_000);
    let reloaded = SiteCache::load(cache_path.clone());
    assert_eq!(
        reloaded
            .get_at("example.com", 1_000_060)
            .map(|e| e.strategy),
        Some("cef".to_string())
    );

    reloaded.clear().unwrap();
    assert!(!cache_path.exists());
    assert!(
        lock_path.exists(),
        "clear must never unlink site-cache.lock"
    );
}

#[test]
fn site_cache_does_not_overwrite_unreadable_file() {
    let dir = TempStateDir::new();
    // Place a directory at the cache path so read_to_string fails with an IO error (IsADirectory).
    let cache_path = dir.join("site-cache.json");
    std::fs::create_dir(&cache_path).unwrap();

    let cache = SiteCache::load(cache_path.clone());
    cache.record_at("example.com", "cef", 1_000_000);

    // Must still be a directory (not overwritten).
    assert!(cache_path.is_dir());
}

#[test]
#[ignore]
fn site_cache_subprocess_worker() {
    let cache_path = std::env::var("PLEB_TEST_CACHE_PATH").expect("PLEB_TEST_CACHE_PATH");
    let host = std::env::var("PLEB_TEST_CACHE_HOST").expect("PLEB_TEST_CACHE_HOST");
    let cache = SiteCache::load(std::path::PathBuf::from(cache_path));
    cache.record_at(&host, "cef", 1_000_000);
}

#[test]
fn site_cache_eight_subprocess_contention_preserves_all_entries() {
    let dir = TempStateDir::new();
    let cache_path = dir.join("site-cache.json");
    let exe = std::env::current_exe().unwrap();

    let mut children: Vec<_> = (0..8)
        .map(|i| {
            std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "site_cache_subprocess_worker",
                    "--ignored",
                    "--nocapture",
                ])
                .env("PLEB_TEST_CACHE_PATH", &cache_path)
                .env("PLEB_TEST_CACHE_HOST", format!("subproc-{i}.example"))
                .spawn()
                .expect("spawn subprocess worker")
        })
        .collect();

    for (i, child) in children.iter_mut().enumerate() {
        let status = child.wait().expect("wait subprocess worker");
        assert!(status.success(), "subprocess {i} exited with {status}");
    }

    let reloaded = SiteCache::load(cache_path);
    for i in 0..8 {
        let host = format!("subproc-{i}.example");
        assert_eq!(
            reloaded.get_at(&host, 1_000_060).map(|e| e.strategy),
            Some("cef".to_string()),
            "missing subprocess entry for {host}"
        );
    }
}

#[test]
fn classify_response_with_context_gates_http200_on_prose_and_detects_soft_blocks() {
    use pleb::classify::classify_response_with_context;

    // Long technical article (>= 600 prose bytes) quoting challenge text must stay Ok.
    let long_prose =
        "Detailed engineering explanation of reverse proxy behavior and authentication headers. "
            .repeat(12);
    let article = format!(
        "<html><head><title>Debugging</title></head><body><main><p>Just a moment... checking your browser</p><p>{long_prose}</p></main></body></html>"
    );
    let mut parsed = None;
    assert_eq!(
        classify_response_with_context(
            200,
            true,
            Some("https://docs.example.com/guide"),
            Some("https://docs.example.com/guide"),
            &article,
            &mut parsed
        ),
        ResponseClassification::Ok
    );

    // Login redirect (non-auth -> /login) with low prose classifies as Blocked.
    let login_page = "<html><head><title>Sign in</title></head><body><main><p>Please sign in.</p></main></body></html>";
    let mut parsed_login = None;
    assert_eq!(
        classify_response_with_context(
            200,
            true,
            Some("https://app.example.com/dashboard"),
            Some("https://app.example.com/login?next=/dashboard"),
            login_page,
            &mut parsed_login
        ),
        ResponseClassification::Blocked {
            status: 200,
            reason: BlockReason::LoginWall,
        }
    );

    // Password-form wall without redirect and prose < 400 classifies as Blocked.
    let form_wall = "<html><body><form><input type=\"password\" name=\"pw\"></form></body></html>";
    let mut parsed_form = None;
    assert_eq!(
        classify_response_with_context(200, true, None, None, form_wall, &mut parsed_form),
        ResponseClassification::Blocked {
            status: 200,
            reason: BlockReason::LoginWall,
        }
    );

    // Low-prose soft-404 title classifies as HttpError { status: 404 }.
    let soft_404 =
        "<html><head><title>404 - Page Not Found</title></head><body><p>Missing.</p></body></html>";
    let mut parsed_404 = None;
    assert_eq!(
        classify_response_with_context(200, true, None, None, soft_404, &mut parsed_404),
        ResponseClassification::HttpError { status: 404 }
    );
}

#[test]
fn adversarial_auth_path_segment_boundary_does_not_flag_login_guide_or_oauth2_docs() {
    use pleb::classify::classify_response_with_context;

    let short_doc = "<html><head><title>Migration Guide</title></head><body><main><p>Short technical guide with no password form.</p></main></body></html>";

    // Redirecting to `/login-guide` or `/oauth2/docs` must NOT match `/login` or `/oauth`.
    for final_url in [
        "https://docs.example.com/login-guide",
        "https://docs.example.com/oauth2/docs",
    ] {
        let mut parsed = None;
        assert_eq!(
            classify_response_with_context(
                200,
                true,
                Some("https://docs.example.com/old"),
                Some(final_url),
                short_doc,
                &mut parsed
            ),
            ResponseClassification::Ok,
            "path boundary false positive for {final_url}"
        );
    }
}

#[test]
fn adversarial_sveltekit_hydrated_and_zero_script_pages_not_flagged_as_js_shell() {
    use pleb::classify::classify_response_with_context;

    // Empty HTML with zero <script> tags must stay Ok (not JavaScriptShell).
    let no_script = "<html><head><title>Blank</title></head><body></body></html>";
    let mut p1 = None;
    assert_eq!(
        classify_response_with_context(200, true, None, None, no_script, &mut p1),
        ResponseClassification::Ok
    );

    // Hydrated SvelteKit page with >= 200 visible prose bytes must stay Ok.
    let prose = "Hydrated SvelteKit documentation content rendered on the server side. ".repeat(5);
    let hydrated = format!(
        "<html><head><title>Docs</title></head><body data-sveltekit-preload-data=\"hover\"><main><h1>Docs</h1><p>{prose}</p></main><script>window.__kit = 1;</script></body></html>"
    );
    let mut p2 = None;
    assert_eq!(
        classify_response_with_context(200, true, None, None, &hydrated, &mut p2),
        ResponseClassification::Ok
    );
}

#[test]
fn is_local_or_private_host_blocks_hardened_ipv4_and_ipv6_ranges() {
    use pleb::policy::is_local_or_private_host;

    for blocked in [
        "localhost",
        "api.localhost",
        "printer.local",
        "metadata.internal",
        "0.0.0.0",
        "0.12.34.56",
        "127.0.0.1",
        "10.0.0.1",
        "100.64.0.1",
        "169.254.169.254",
        "172.16.0.1",
        "192.0.0.9",
        "192.0.2.1",
        "192.88.99.1",
        "192.168.1.1",
        "198.18.0.1",
        "198.19.255.254",
        "198.51.100.1",
        "203.0.113.1",
        "224.0.0.1",
        "240.0.0.1",
        "::",
        "::1",
        "[::ffff:127.0.0.1]",
        "::ffff:198.18.0.1",
        "::192.0.2.1",
        "64:ff9b::1",
        "64:ff9b:1::1",
        "100::1",
        "100:0:0:1::1",
        "2001::1",
        "::ffff:93.184.216.34",
        "::93.184.216.34",
        "64:ff9b::93.184.216.34",
        "2001:2::1",
        "2001:10::1",
        "2001:2f::1",
        "2001:db8::1",
        "2002::1",
        "3fff::1",
        "4000::1",
        "6000::1",
        "5f00::1",
        "ff02::1",
        "fec0::1",
        "fc00::1",
        "fe80::1",
    ] {
        assert!(
            is_local_or_private_host(blocked),
            "expected private/local block for {blocked}"
        );
    }

    for public in [
        "1.1.1.1",
        "93.184.216.34",
        "198.20.0.1",
        "2001:3::1",
        "2606:2800:220:1:248:1893:25c8:1946",
        "2606:4700:4700::1111",
        "example.com",
    ] {
        assert!(
            !is_local_or_private_host(public),
            "expected public host allowance for {public}"
        );
    }
}

#[test]
fn public_egress_rejects_mixed_dns_answers() {
    use pleb::policy::source::resolved_addresses_are_public;
    use std::net::SocketAddr;

    let public_v4: SocketAddr = "93.184.216.34:443".parse().unwrap();
    let public_v6: SocketAddr = "[2606:2800:220:1:248:1893:25c8:1946]:443".parse().unwrap();
    assert!(resolved_addresses_are_public(&[public_v4, public_v6]));
    assert!(!resolved_addresses_are_public(&[]));
    for blocked in ["198.19.255.254:443", "[2001:db8::1]:443"] {
        let blocked = blocked.parse().unwrap();
        assert!(!resolved_addresses_are_public(&[public_v4, blocked]));
        assert!(!resolved_addresses_are_public(&[blocked, public_v6]));
    }
}

#[test]
fn cache_control_unquoted_extension_values_require_tokens() {
    use pleb::policy::page_cache::{classify_single_hop_refusal, PublicCaptureRefusal::*};
    use pleb::transport::HttpCacheEvidence;

    for (fields, expected) in [
        (&["ext=a/b"][..], Some(InvalidCacheControl)),
        (&["ext=a;b"][..], Some(InvalidCacheControl)),
        (&["ext=a:b"][..], Some(InvalidCacheControl)),
        (&["ext=a/b, private"][..], Some(Private)),
        (&["private, ext=a;b", "no-store"][..], Some(NoStore)),
        (&["ext=a_b+1"][..], None),
        (&[r#"ext="a/b""#][..], None),
        (&[r#"ext="a\"b,c", max-age=60"#][..], None),
    ] {
        let mut evidence = HttpCacheEvidence {
            cache_evidence_complete: true,
            ..Default::default()
        };
        for field in fields {
            evidence.capture_header("Cache-Control", field);
        }
        assert_eq!(
            classify_single_hop_refusal(&evidence),
            expected,
            "{fields:?}"
        );
    }
}

#[test]
fn classify_response_with_headers_distinguishes_waf_challenges_cookie_walls_and_429() {
    let mut cf_challenge = DiagnosticHeaders::default();
    cf_challenge.capture_header("Server", "cloudflare");
    cf_challenge.capture_header("CF-Mitigated", "challenge");
    let mut parsed = None;
    assert!(matches!(
        classify_response_with_headers(403, true, None, None, "Access denied", &cf_challenge, &mut parsed),
        ResponseClassification::Challenge {
            status: 403,
            block_reason: BlockReason::CloudflareChallenge,
            ref reason,
        } if reason.contains("cf-mitigated")
    ));

    let mut aws_challenge = DiagnosticHeaders::default();
    aws_challenge.capture_header("x-amzn-waf-action", "captcha");
    assert!(matches!(
        classify_response_with_headers(403, true, None, None, "Blocked", &aws_challenge, &mut parsed),
        ResponseClassification::Challenge {
            status: 403,
            block_reason: BlockReason::BotChallenge,
            ref reason,
        } if reason.contains("x-amzn-waf-action")
    ));

    let mut cf_edge = DiagnosticHeaders::default();
    cf_edge.capture_header("Server", "cloudflare");
    cf_edge.capture_header("CF-Ray", "123abc-SJC");
    assert_eq!(
        classify_response_with_headers(403, true, None, None, "Forbidden", &cf_edge, &mut parsed),
        ResponseClassification::Blocked {
            status: 403,
            reason: BlockReason::EdgeWafBlock,
        }
    );

    let mut rl_headers = DiagnosticHeaders::default();
    rl_headers.capture_header("Retry-After", "45");
    assert_eq!(
        classify_response_with_headers(
            429,
            true,
            None,
            None,
            "Slow down",
            &rl_headers,
            &mut parsed
        ),
        ResponseClassification::RateLimited {
            status: 429,
            retry_after_secs: Some(45),
        }
    );

    let cookie_wall =
        "<html><body><p>Before you continue to Example, please accept cookies.</p></body></html>";
    assert_eq!(
        classify_response_with_headers(
            200,
            true,
            None,
            None,
            cookie_wall,
            &DiagnosticHeaders::default(),
            &mut parsed
        ),
        ResponseClassification::Blocked {
            status: 200,
            reason: BlockReason::CookieWall,
        }
    );
}

#[test]
fn classify_response_with_headers_maps_403_login_redirect_to_login_wall_with_inverse_guards() {
    let mut cf_headers = DiagnosticHeaders::default();
    cf_headers.capture_header("Server", "cloudflare");
    let mut parsed = None;

    // HTTP 403 redirected from non-auth URL to /login classifies as LoginWall even behind edge WAF headers.
    assert_eq!(
        classify_response_with_headers(
            403,
            true,
            Some("https://old.example.com/r/rust/"),
            Some("https://old.example.com/login/?reason=lor2"),
            "<html><body><p>Please sign in.</p></body></html>",
            &cf_headers,
            &mut parsed
        ),
        ResponseClassification::Blocked {
            status: 403,
            reason: BlockReason::LoginWall,
        }
    );

    // Direct 403 on /login (no redirect) stays EdgeWafBlock / OriginForbidden.
    assert_eq!(
        classify_response_with_headers(
            403,
            true,
            Some("https://old.example.com/login"),
            Some("https://old.example.com/login"),
            "Forbidden",
            &cf_headers,
            &mut parsed
        ),
        ResponseClassification::Blocked {
            status: 403,
            reason: BlockReason::EdgeWafBlock,
        }
    );

    // Challenge signals on 403 /login still classify as Challenge.
    assert!(matches!(
        classify_response_with_headers(
            403,
            true,
            Some("https://old.example.com/r/rust/"),
            Some("https://old.example.com/login"),
            "Just a moment... challenges.cloudflare.com",
            &cf_headers,
            &mut parsed
        ),
        ResponseClassification::Challenge { status: 403, .. }
    ));

    // HTTP 503 redirected to /login remains OriginForbidden / EdgeWafBlock.
    assert_eq!(
        classify_response_with_headers(
            503,
            true,
            Some("https://old.example.com/r/rust/"),
            Some("https://old.example.com/login"),
            "Service Unavailable",
            &DiagnosticHeaders::default(),
            &mut parsed
        ),
        ResponseClassification::Blocked {
            status: 503,
            reason: BlockReason::OriginForbidden,
        }
    );
}

#[test]
fn hidden_js_challenge_form_classifies_only_low_prose_active_forms() {
    let active_interstitial = r#"<!DOCTYPE html>
<html>
  <head>
    <title>Forum</title>
    <script>document.forms[0].elements.namedItem("solution").value="ok";document.forms[0].requestSubmit();</script>
  </head>
  <body>
    <main><div class="logo"></div></main>
    <form hidden method="GET" action="/r/rust/">
      <input type="hidden" name="solution" />
      <input type="hidden" name="js_challenge" value="1" />
      <input type="hidden" name="jsc_token" value="deadbeef" />
    </form>
  </body>
</html>"#;
    assert!(matches!(
        classify_response(200, true, active_interstitial),
        ResponseClassification::Challenge { status: 200, .. }
    ));

    // Inverse false-positive 1: technical article quoting the challenge form in prose/code stays Ok.
    let quoted_in_article = format!(
        r#"<!DOCTYPE html><html><head><title>Bot Interstitials</title><script>console.log("ok");</script></head><body><article><h1>Analyzing JS Challenge Forms</h1><p>{}</p><pre><code>&lt;form hidden&gt;&lt;input type="hidden" name="js_challenge" value="1"&gt;&lt;input type="hidden" name="solution"&gt;&lt;/form&gt;</code></pre></article></body></html>"#,
        "Detailed explanation of HTTP 200 proof-of-work interstitial mechanics. ".repeat(15)
    );
    assert_eq!(
        classify_response(200, true, &quoted_in_article),
        ResponseClassification::Ok
    );

    // Inverse false-positive 2: short page with an ordinary CSRF hidden form is NOT a challenge.
    let csrf_form = r#"<!DOCTYPE html><html><head><title>Newsletter</title><script>window.ok=1;</script></head><body><form method="POST" action="/subscribe"><input type="hidden" name="csrf_token" value="abc123" /><input type="email" name="email" /><button type="submit">Subscribe</button></form></body></html>"#;
    assert_eq!(
        classify_response(200, true, csrf_form),
        ResponseClassification::Ok
    );
}

#[test]
fn hidden_boilerplate_does_not_mask_empty_spa_shell_while_react_streaming_ssr_stays_ok() {
    let hidden_text = "Hidden modal terms and legal disclosures repeated for length. ".repeat(25);
    let hidden_only_spa = format!(
        r#"<!DOCTYPE html><html><head><title>App</title><script src="/a.js"></script><script src="/b.js"></script><script src="/c.js"></script></head><body><div id="root"></div><div hidden>{hidden_text}</div></body></html>"#
    );
    assert!(
        matches!(
            classify_response(200, true, &hidden_only_spa),
            ResponseClassification::JavaScriptShell { .. }
        ),
        "hidden-only text must not prevent SPA shell detection"
    );

    // Inverse 1: real visible prose alongside a hidden drawer remains Ok.
    let visible_prose =
        "Detailed engineering architecture explanation for production systems. ".repeat(15);
    let visible_with_drawer = format!(
        r#"<!DOCTYPE html><html><head><title>Docs</title><script src="/a.js"></script><script src="/b.js"></script><script src="/c.js"></script></head><body><main><h1>Docs</h1><p>{visible_prose}</p></main><div hidden>{hidden_text}</div></body></html>"#
    );
    assert_eq!(
        classify_response(200, true, &visible_with_drawer),
        ResponseClassification::Ok
    );

    // Inverse 2: React streaming SSR whose hidden S:0 chunk splices into B:0 becomes visible and stays Ok.
    let react_ssr = format!(
        r#"<!DOCTYPE html><html><head><title>Post</title><script src="/a.js"></script><script src="/b.js"></script><script src="/c.js"></script></head><body><main><!--$?--><template id="B:0"></template><div>Loading</div><!--/$--></main><div hidden id="S:0"><article><h1>Post</h1><p>{visible_prose}</p></article></div><script>$RC("B:0","S:0")</script></body></html>"#
    );
    assert_eq!(
        classify_response(200, true, &react_ssr),
        ResponseClassification::Ok
    );
}

#[test]
fn http_203_pow_challenge_and_openreview_browser_verify_classify_as_challenge_without_false_positives(
) {
    let pmc_203 = r#"<!DOCTYPE html>
<html>
<head>
  <title>Preparing to download ...</title>
  <style>body { visibility: hidden; }</style>
  <script>
    const challengeId = "pow-abc-123";
    const bits = 12;
  </script>
</head>
<body>
  <div id="cookie-required" hidden>
    <h1>Cookies must be enabled</h1>
    <p>Please enable cookies in your browser to continue.</p>
  </div>
</body>
</html>"#;
    assert!(matches!(
        classify_response(203, true, pmc_203),
        ResponseClassification::Challenge { status: 203, .. }
    ));

    let openreview_200 = r#"<!DOCTYPE html>
<html>
<head><title>Verifying your browser | OpenReview</title></head>
<body>
  <h1>Verifying your browser</h1>
  <h2>Complete the check below to continue to OpenReview</h2>
  <p class="status">Please complete the verification above.</p>
  <script src="/static/verify.js"></script>
</body>
</html>"#;
    assert!(matches!(
        classify_response(200, true, openreview_200),
        ResponseClassification::Challenge { status: 200, .. }
    ));

    // Inverse 1: HTTP 203 transforming proxy delivering a full article stays Ok.
    let proxy_203_article = format!(
        r#"<!DOCTYPE html><html><head><title>Proxy Article</title></head><body><main><h1>Proxy Cache Result</h1><p>{}</p></main></body></html>"#,
        "Substantial article prose served through a non-authoritative HTTP 203 proxy. ".repeat(15)
    );
    assert_eq!(
        classify_response(203, true, &proxy_203_article),
        ResponseClassification::Ok
    );

    // Inverse 2: long prose article quoting OpenReview / cookie interstitial phrases stays Ok.
    let prose_quoting_interstitials = format!(
        r#"<!DOCTYPE html><html><head><title>Bot Gate Survey</title><script>window.x=1;</script></head><body><article><h1>Understanding Browser Verification</h1><p>Sites often show "Verifying your browser", "Complete the check below", and "Cookies must be enabled" during proof-of-work challenges. {}</p></article></body></html>"#,
        "Detailed analysis of web gateway interstitial behavior and client verification. "
            .repeat(15)
    );
    assert_eq!(
        classify_response(200, true, &prose_quoting_interstitials),
        ResponseClassification::Ok
    );
}

#[test]
fn is_safe_subresource_url_rejects_userinfo_credentials() {
    let parent = url::Url::parse("https://example.com/article").unwrap();
    let with_user_pass = url::Url::parse("https://user:pass@example.com/diagram.png").unwrap();
    let with_user_only = url::Url::parse("https://user@cdn.example.com/diagram.png").unwrap();
    let clean = url::Url::parse("https://cdn.example.com/diagram.png").unwrap();

    assert!(!pleb::policy::is_safe_subresource_url(
        &parent,
        &with_user_pass
    ));
    assert!(!pleb::policy::is_safe_subresource_url(
        &parent,
        &with_user_only
    ));
    assert!(pleb::policy::is_safe_subresource_url(&parent, &clean));
}

#[test]
fn page_cache_honors_expires_zero_and_past_date_without_date_header() {
    use pleb::fetch::ContentOutcome;
    use pleb::policy::page_cache::evaluate_admission_expiry;
    use pleb::transport::HttpCacheEvidence;

    let now = 1_750_000_000u64;
    let ev_zero = HttpCacheEvidence {
        cache_evidence_complete: true,
        expires: Some("0".to_string()),
        ..Default::default()
    };
    assert_eq!(
        evaluate_admission_expiry(
            &ev_zero,
            200,
            ContentOutcome::Complete,
            128,
            None,
            None,
            now
        ),
        None
    );

    let ev_past = HttpCacheEvidence {
        cache_evidence_complete: true,
        expires: Some("Thu, 01 Jan 1970 00:00:00 GMT".to_string()),
        ..Default::default()
    };
    assert_eq!(
        evaluate_admission_expiry(
            &ev_past,
            200,
            ContentOutcome::Complete,
            128,
            None,
            None,
            now
        ),
        None
    );

    // With ETag validator, Expires: 0 without Date admits immediately-stale (expires_at == now).
    assert_eq!(
        evaluate_admission_expiry(
            &ev_zero,
            200,
            ContentOutcome::Complete,
            128,
            Some("\"v1\""),
            None,
            now
        ),
        Some(now)
    );

    // Future Expires without Date falls back to local receipt clock (now).
    let ev_future = HttpCacheEvidence {
        cache_evidence_complete: true,
        expires: Some("Wed, 21 Oct 2026 07:28:00 GMT".to_string()),
        ..Default::default()
    };
    let future_exp = evaluate_admission_expiry(
        &ev_future,
        200,
        ContentOutcome::Complete,
        128,
        None,
        None,
        now,
    )
    .expect("future Expires without Date must still compute bounded TTL");
    assert!(future_exp > now);
}

#[test]
fn learned_strategy_is_local_to_origin_and_first_path_segment() {
    let dir = TempStateDir::new();
    let cache = SiteCache::load(dir.path().join("site-cache.json"));
    let key = |raw: &str| SiteCache::key(&url::Url::parse(raw).unwrap());
    cache.record(&key("https://example.com/app/view?q=1"), "cef");
    assert_eq!(
        cache
            .get(&key("https://example.com/app/edit"))
            .unwrap()
            .strategy,
        "cef"
    );
    for other in [
        "https://example.com/docs",
        "https://www.example.com/app",
        "http://example.com/app",
        "https://example.com:9443/app",
    ] {
        assert!(cache.get(&key(other)).is_none(), "{other}");
    }
}

#[test]
fn cookie_requirements_are_terminal_only_on_sparse_pages() {
    for message in [
        "Cookies Turned Off",
        "Your browser needs to accept cookies",
        "Enable cookies to continue",
    ] {
        let wall = format!("<main><h1>{message}</h1><p>{}</p></main>", "x".repeat(455));
        assert!(matches!(
            classify_response(200, true, &wall),
            ResponseClassification::Blocked {
                status: 200,
                reason: BlockReason::CookieWall
            }
        ));
        let article = format!(
            "<title>{message}</title><article><p>{}</p></article>",
            "A detailed explanation of browser cookie settings. ".repeat(20)
        );
        assert!(matches!(
            classify_response(200, true, &article),
            ResponseClassification::Ok
        ));
    }
    assert!(matches!(
        classify_response_with_context(
            200,
            true,
            None,
            Some("https://example.org/action/cookieAbsent?lang=en"),
            "<main>Preferences required</main>",
            &mut None
        ),
        ResponseClassification::Blocked {
            status: 200,
            reason: BlockReason::CookieWall
        }
    ));
    assert_eq!(
        serde_json::to_string(&BlockReason::CookieWall).unwrap(),
        "\"cookie_wall\""
    );
}

#[test]
fn cookie_signals_require_visible_sparse_document_prose() {
    for body in [
        "<main>Version 2 is available.</main><nav>Accept cookies to continue</nav>".to_owned(),
        "<main>Release notes</main><template>Cookies turned off</template>".into(),
        "<main>Release notes</main><!-- Cookies turned off --><p hidden>Accept cookies to continue</p>".into(),
        format!("<title>Cookies turned off</title><article>Cookies turned off</article><article>{}</article><article>{}</article>", "Release features ".repeat(21), "More improvements ".repeat(21)),
    ] {
        assert!(matches!(classify_response(200,true,&body),ResponseClassification::Ok),"{body}");
    }
    assert!(matches!(
        classify_response(
            200,
            true,
            r#"<div id="root"></div><script>const message = "Cookies turned off";</script>"#
        ),
        ResponseClassification::JavaScriptShell { .. }
    ));
}

#[test]
fn site_cache_upgrades_v0_10_0_unversioned_map_and_handles_future_version_and_corruption() {
    use std::os::unix::fs::symlink;

    let dir = TempStateDir::new();
    let cache_path = dir.path().join("site-cache.json");

    // 1. An unversioned v0.10.0 site-cache.json still loads. Only its browser hints matter, and
    //    the next write drops the rest and adds schema_version 2.
    let legacy_json = r#"{
        "https://legacy.example/abc": {
            "strategy": "cef",
            "avg_time_ms": 42,
            "successes": 3,
            "updated_at_epoch_secs": 1000000
        },
        "https://network.example/abc": {
            "strategy": "reqwest",
            "avg_time_ms": 42,
            "successes": 3,
            "updated_at_epoch_secs": 1000000
        }
    }"#;
    std::fs::write(&cache_path, legacy_json).unwrap();
    let cache = SiteCache::load(cache_path.clone());
    assert_eq!(
        cache
            .get_at("https://legacy.example/abc", 1_000_060)
            .map(|e| e.strategy),
        Some("cef".to_string())
    );
    cache.record_at("https://fresh.example/def", "cdp", 1_000_100);
    let upgraded: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&cache_path).unwrap()).unwrap();
    assert_eq!(upgraded["schema_version"], 2);
    assert_eq!(
        upgraded["entries"]["https://legacy.example/abc"]["strategy"],
        "cef"
    );
    assert_eq!(
        upgraded["entries"]["https://fresh.example/def"]["strategy"],
        "cdp"
    );
    assert_eq!(upgraded["entries"].as_object().unwrap().len(), 2);

    // 2. Unknown future schema_version fails safely to cache miss and is NOT clobbered on write.
    let future_payload = r#"{"schema_version":99,"entries":{"future":{}}}"#;
    std::fs::write(&cache_path, future_payload).unwrap();
    let future_cache = SiteCache::load(cache_path.clone());
    assert!(future_cache
        .get_at("https://legacy.example/abc", 1_000_200)
        .is_none());
    future_cache.record_at("https://new.example/x", "cef", 1_000_200);
    assert_eq!(
        std::fs::read_to_string(&cache_path).unwrap(),
        future_payload,
        "future schema_version site-cache must not be overwritten by older reader"
    );

    // 3. Corrupted JSON fails safely to miss and rebuilds cleanly on write.
    std::fs::write(&cache_path, b"{not-valid-json").unwrap();
    let corrupt_cache = SiteCache::load(cache_path.clone());
    assert!(corrupt_cache
        .get_at("https://legacy.example/abc", 1_000_300)
        .is_none());
    corrupt_cache.record_at("https://rebuilt.example/y", "cef", 1_000_300);
    let rebuilt: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&cache_path).unwrap()).unwrap();
    assert_eq!(rebuilt["schema_version"], 2);
    assert_eq!(
        rebuilt["entries"]["https://rebuilt.example/y"]["strategy"],
        "cef"
    );

    // 4. Symlinked site-cache.json fails safely to miss and never overwrites the target.
    std::fs::remove_file(&cache_path).unwrap();
    let target = dir.path().join("outside-target.txt");
    std::fs::write(&target, b"untouched").unwrap();
    symlink(&target, &cache_path).unwrap();
    let sym_cache = SiteCache::load(cache_path.clone());
    assert!(sym_cache
        .get_at("https://rebuilt.example/y", 1_000_400)
        .is_none());
    sym_cache.record_at("https://sym.example/z", "cef", 1_000_400);
    assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
}

#[test]
fn wave1_non_redirect_login_wall_and_adversarial_inverses() {
    let prose_900 = "Resume your workspace dashboard session to review live deployment pipelines, inspect compliance logs, and manage role bindings across production clusters. ".repeat(6);
    assert!(prose_900.len() >= 800 && prose_900.len() < 1200);

    // Non-redirect HTTP 200 SaaS dashboard login gate (url == final_url) classifies as LoginWall.
    let login_wall = format!(
        r#"<!doctype html><html><head><title>Sign in — Example App</title></head><body><main><h1>Sign in</h1><p>{prose_900}</p><form action="/session" method="post"><input type="email" name="email"><input type="password" name="password"><button type="submit">Sign in</button></form></main></body></html>"#
    );
    let mut parsed_wall = None;
    assert_eq!(
        classify_response_with_context(
            200,
            true,
            Some("https://app.example.com/dashboard"),
            Some("https://app.example.com/dashboard"),
            &login_wall,
            &mut parsed_wall,
        ),
        ResponseClassification::Blocked {
            status: 200,
            reason: BlockReason::LoginWall,
        }
    );
    assert!(parsed_wall.unwrap().text_metrics().has_visible_login_form);

    // Direct navigation to /login preserves ResponseClassification::Ok even with login title + visible form.
    let mut parsed_direct = None;
    assert_eq!(
        classify_response_with_context(
            200,
            true,
            Some("https://app.example.com/login"),
            Some("https://app.example.com/login"),
            &login_wall,
            &mut parsed_direct,
        ),
        ResponseClassification::Ok
    );

    // Adversarial inverse counterexamples: hidden/chrome/dialog/split/reset login forms must stay Ok,
    // even when the page title itself looks like a login title.
    for form_markup in [
        r#"<header><div hidden><form><input type="password"><button type="submit">Sign in</button></form></div></header>"#,
        r#"<header><form><input type="password"><button type="submit">Sign in</button></form></header>"#,
        r#"<nav><form><input type="password"><button type="submit">Log in</button></form></nav>"#,
        r#"<aside><form><input type="password"><button type="submit">Log in</button></form></aside>"#,
        r#"<dialog open><form><input type="password"><button type="submit">Sign in</button></form></dialog>"#,
        r#"<div role="dialog"><form><input type="password"><button type="submit">Sign in</button></form></div>"#,
        r#"<div style="display:none"><form><input type="password"><button type="submit">Sign in</button></form></div>"#,
        r#"<div aria-hidden="true"><form><input type="password"><button type="submit">Sign in</button></form></div>"#,
        r#"<main><form><input type="password"></form><form><button type="submit">Sign in</button></form></main>"#,
        r#"<main><form><input type="password"><button type="reset">Sign in</button></form></main>"#,
    ] {
        let html = format!(
            r#"<!doctype html><html><head><title>Sign in — Docs</title></head><body>{form_markup}<main><h1>Release Notes</h1><p>{prose_900}</p></main></body></html>"#
        );
        let mut parsed = None;
        assert_eq!(
            classify_response_with_context(
                200,
                true,
                Some("https://docs.example.com/releases/v1-4"),
                Some("https://docs.example.com/releases/v1-4"),
                &html,
                &mut parsed,
            ),
            ResponseClassification::Ok,
            "false-positive LoginWall for markup: {form_markup}"
        );
        assert!(
            !parsed.unwrap().text_metrics().has_visible_login_form,
            "has_visible_login_form should be false for markup: {form_markup}"
        );
    }

    // Documentation page discussing authentication with a visible demo form (non-login title) stays Ok.
    let docs_demo = format!(
        r#"<!doctype html><html><head><title>Building a Sign-in Widget</title></head><body><main><h1>Widget Demo</h1><p>{prose_900}</p><form><input type="password"><button type="submit">Sign in</button></form></main></body></html>"#
    );
    assert_eq!(
        classify_response_with_context(
            200,
            true,
            Some("https://docs.example.com/tutorials/widget"),
            Some("https://docs.example.com/tutorials/widget"),
            &docs_demo,
            &mut None,
        ),
        ResponseClassification::Ok
    );
}

#[test]
fn wave2_codeberg_raw_source_and_reddit_feed_rewrite_policies_stay_disjoint() {
    use pleb::policy::{resolve_feed_rewrite, resolve_raw_source_candidate, RawSourceKind};

    // 1. Codeberg/Forgejo raw-source rewrites across branch, tag, and commit refs.
    for (input, expected_raw, expected_name) in [
        (
            "https://codeberg.org/forgejo/forgejo/src/branch/main/README.md",
            "https://codeberg.org/forgejo/forgejo/raw/branch/main/README.md",
            "README.md",
        ),
        (
            "https://www.codeberg.org/org/repo/src/tag/v1.2.0/src/lib.rs",
            "https://codeberg.org/org/repo/raw/tag/v1.2.0/src/lib.rs",
            "lib.rs",
        ),
        (
            "https://codeberg.org/org/repo/src/commit/deadbeef/data/metrics.json",
            "https://codeberg.org/org/repo/raw/commit/deadbeef/data/metrics.json",
            "metrics.json",
        ),
    ] {
        let u = Url::parse(input).unwrap();
        let cand = resolve_raw_source_candidate(&u).unwrap_or_else(|| panic!("expected {input}"));
        assert_eq!(cand.raw_url.as_str(), expected_raw);
        assert_eq!(cand.filename, expected_name);
        assert!(resolve_feed_rewrite(&u).is_none());
    }
    let rs = resolve_raw_source_candidate(
        &Url::parse("https://codeberg.org/org/repo/src/branch/main/src/lib.rs").unwrap(),
    )
    .unwrap();
    assert!(matches!(
        rs.kind,
        RawSourceKind::Code {
            language: Some("rust")
        }
    ));

    // Rejected Codeberg URLs (directory trailing slash, binary ext, non-src, unsupported ref type, missing file).
    for rejected in [
        "https://codeberg.org/org/repo/src/branch/main/src/",
        "https://codeberg.org/org/repo/src/branch/main/logo.png",
        "https://codeberg.org/org/repo/src/tree/main/README.md",
        "https://codeberg.org/org/repo/src/branch/main",
        "https://codeberg.org/org/repo/issues/42",
    ] {
        assert!(
            resolve_raw_source_candidate(&Url::parse(rejected).unwrap()).is_none(),
            "must reject Codeberg URL: {rejected}"
        );
    }

    // 2. Reddit `.rss` feed rewrites stay strictly separate from `resolve_raw_source_candidate`
    //    so `pleb evidence capture` is never redirected to a feed.
    for (input, expected_feed) in [
        ("https://reddit.com/", "https://www.reddit.com/.rss"),
        (
            "https://old.reddit.com/r/rust/",
            "https://www.reddit.com/r/rust.rss",
        ),
        (
            "https://new.reddit.com/r/rust/top/?t=week",
            "https://www.reddit.com/r/rust/top.rss?t=week",
        ),
        (
            "https://www.reddit.com/r/rust/comments/1abcde/title/#frag",
            "https://www.reddit.com/r/rust/comments/1abcde/title.rss",
        ),
        (
            "https://np.reddit.com/user/rustacean/",
            "https://www.reddit.com/user/rustacean.rss",
        ),
        (
            "https://www.reddit.com/search?q=async+rust",
            "https://www.reddit.com/search.rss?q=async+rust",
        ),
    ] {
        let u = Url::parse(input).unwrap();
        let feed = resolve_feed_rewrite(&u).unwrap_or_else(|| panic!("expected feed for {input}"));
        assert_eq!(feed.feed_url.as_str(), expected_feed);
        assert!(
            resolve_raw_source_candidate(&u).is_none(),
            "Reddit URL must never resolve as raw forge candidate: {input}"
        );
    }

    // Excluded Reddit paths (already feed/json, shortlinks, auth/account, media/gallery, custom port/userinfo).
    for excluded in [
        "https://www.reddit.com/r/rust.rss",
        "https://www.reddit.com/r/rust.json",
        "https://www.reddit.com/login",
        "https://www.reddit.com/s/AbCdEf",
        "https://www.reddit.com/r/rust/s/AbCdEf",
        "https://www.reddit.com/gallery/1abcde",
        "https://www.reddit.com/api/v1/me",
        "https://redd.it/1abcde",
        "https://user:pass@www.reddit.com/r/rust",
        "https://www.reddit.com:8443/r/rust",
    ] {
        assert!(
            resolve_feed_rewrite(&Url::parse(excluded).unwrap()).is_none(),
            "must exclude Reddit URL: {excluded}"
        );
    }
}
