//! One real search-and-read over hits that share a page on a private fixture origin.
use crate::common::{test_runtime_config, MockHttpResponse, MockHttpServer, TempStateDir};
use pleb::context::RuntimeContext;
use pleb::fetch::{sha256_hex, BatchItemResult};
use pleb::search::{
    execute_search_read_requests, prepare_search_read_requests, SearchReadPlan, SearchResult,
};
use serde_json::{json, Value};
use std::{sync::Arc, time::Instant};

fn guide(per_section: usize) -> String {
    let mut html = String::from(
        "<!doctype html><html><head><title>Relay guide</title></head><body>\
         <nav><a href=/>Home</a><a href=/parts>Parts</a></nav><main><h1>Relay guide</h1>",
    );
    for section in 0..8 {
        html += &format!("<h2 id=part-{section}>Bench {section}</h2>");
        for i in 0..per_section {
            html += &format!(
                "<p>Relay <a href=/relay/{section}-{i}>{section}-{i}</a> supports a current of \
                 <b>185 milliamps</b> at 12 volts. Confirm the winding temperature before use.</p>"
            );
        }
        html += &format!("<p>Checkpoint ravenwood marks the last relay on bench {section}.</p>");
    }
    html + "</main></body></html>"
}

pub(super) async fn trial(view: &str, per_section: usize) -> Value {
    let html = guide(per_section);
    let origin = MockHttpServer::spawn(move |req| match req.path.as_str() {
        "/guide" => MockHttpResponse::ok("text/html; charset=utf-8", html.as_bytes()),
        _ => MockHttpResponse::not_found(),
    })
    .await;
    let state = TempStateDir::new();
    let mut config = test_runtime_config(state.path());
    config.allow_local_mcp_batch_for_tests = true;
    let ctx = Arc::new(RuntimeContext::new(config).unwrap());
    // Only an explicit focus without an anchor bypasses the shared projection.
    let (anchors, focus): (&[&str], _) = match view {
        "single" => (&[""], Some("ravenwood".to_owned())),
        "hit" => (&["#part-3"], None),
        "miss" => (&["#gone"], None),
        "hits-2" => (&["#part-1", "#part-6"], None),
        "hits-4" => (&["#part-0", "#part-2", "#part-5", "#part-7"], None),
        "mixed-4" => (&["#part-2", "#gone", "#part-5", "#lost"], None),
        _ => panic!("unknown grouped read"),
    };
    let hits: Vec<_> = anchors
        .iter()
        .map(|anchor| SearchResult {
            title: "Relay guide".into(),
            url: origin.url(&format!("/guide{anchor}")),
            snippet: "Relay ratings".into(),
            published_date: None,
            extra_snippets: Vec::new(),
            alternate_urls: Vec::new(),
            is_image: false,
            note: None,
        })
        .collect();
    let plan = SearchReadPlan {
        max_bytes: 2048,
        focus,
        outline: false,
        no_links: false,
    };
    let site = vec![format!("127.0.0.1:{}", origin.port())];
    let prepared =
        prepare_search_read_requests(&ctx, &hits, "ravenwood checkpoint", site, &plan).unwrap();
    let start = Instant::now();
    let items = execute_search_read_requests(ctx, prepared).await;
    let elapsed_us = start.elapsed().as_micros();
    assert_eq!(origin.hits_for("/guide"), 1);
    let members: Vec<_> = items
        .iter()
        .zip(anchors)
        .map(|(item, anchor)| {
            let BatchItemResult::Success(row) = item else {
                panic!("{anchor}: {item:?}");
            };
            let found = anchor.strip_prefix("#part-").map(|n| format!("part-{n}"));
            assert_eq!(row.fragment_matched, found);
            let content = row.content.as_deref().unwrap();
            assert!(content.len() <= 2048);
            assert!(found.is_some() || content.contains("ravenwood"));
            // Links in the content name the origin, whose port differs between runs.
            let content = content.replace(&origin.url(""), "http://origin");
            json!([
                sha256_hex(content.as_bytes()),
                row.truncated,
                row.next_offset,
                row.warning
            ])
        })
        .collect();
    json!({
        "elapsed_us": elapsed_us, "requests": origin.hits_for("/guide"),
        "members": members.len(), "members_sha256": sha256_hex(json!(members).to_string().as_bytes()),
    })
}
