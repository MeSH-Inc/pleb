#![no_main]

use libfuzzer_sys::fuzz_target;
use pleb::extract::feed::extract_feed;
use pleb::extract::ExtractOptions;
use url::Url;

#[path = "../../tests/corpus_fuzz/structured.rs"]
mod structured;

fuzz_target!(|data: &[u8]| {
    if data.len() > 256 * 1024 {
        return;
    }
    structured::check(data, 0);
    let text = String::from_utf8_lossy(data);
    let url = Url::parse("https://fuzz.example/feed.xml").unwrap();
    let _ = extract_feed(
        &text,
        &url,
        Some("application/rss+xml"),
        &ExtractOptions::default(),
    );
    let _ = extract_feed(
        &text,
        &url,
        Some("application/feed+json"),
        &ExtractOptions::default(),
    );

    // Sitemap XML parsing + URL admission (same-origin, path_filter, SSRF/scheme checks).
    pleb::crawl::fuzz_parse_sitemap(&text);
    pleb::crawl::fuzz_check_sitemap_url_admission(text.trim());

    // RFC 9309 robots.txt parsing + longest-match / Allow-over-Disallow / wildcard oracles.
    pleb::policy::robots::fuzz_parse_robots(&text);
});
