#![no_main]

use libfuzzer_sys::fuzz_target;
use pleb::extract::feed::extract_feed;
use pleb::extract::ExtractOptions;
use url::Url;

fuzz_target!(|data: &[u8]| {
    if data.len() > 256 * 1024 {
        return;
    }
    let text = String::from_utf8_lossy(data);
    let url = Url::parse("https://fuzz.example/feed.xml").unwrap();
    let _ = extract_feed(&text, &url, Some("application/rss+xml"), &ExtractOptions::default());
    let _ = extract_feed(&text, &url, Some("application/feed+json"), &ExtractOptions::default());
    pleb::crawl::fuzz_parse_sitemap(&text);
    pleb::policy::robots::fuzz_parse_robots(&text);
});
