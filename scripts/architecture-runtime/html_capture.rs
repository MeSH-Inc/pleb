//! One real public capture of an HTML page, with a search of the displayed text.
use crate::common::{test_runtime_config, MockHttpResponse, MockHttpServer, TempStateDir};
use pleb::context::RuntimeContext;
use pleb::evidence::{ops, EvidenceStore, McpAccess};
use pleb::extract::{ExtractOptions, FindTerms};
use pleb::fetch::{sha256_hex, FetchOptions};
use serde_json::{json, Value};
use std::time::Instant;

fn guide(sections: usize, hydrated: bool) -> String {
    let mut html = String::from(
        "<!doctype html><html><head><title>Relay guide</title></head><body><main>\
         <h1>Relay guide</h1>",
    );
    // Eight paragraphs in each section of the measured size.
    for i in 0..sections * 8 {
        html += &format!(
            "<p>Relay {i} supports a current of <b>185 milliamps</b> at 12 volts. \
             Confirm the winding temperature before use.</p>"
        );
    }
    html += "<h2>Appendix</h2><p>Checkpoint ravenwood marks the last relay.</p></main>";
    if hydrated {
        // The state must outweigh the visible text to count as unrendered.
        let state = "x".repeat(html.len() * 4 + 12_000);
        html += &format!(
            r#"<script id="__NEXT_DATA__" type="application/json">{{"plans":"{state}"}}</script>"#
        );
    }
    html + "</body></html>"
}

pub(super) async fn trial(view: &str, sections: usize) -> Value {
    let html = guide(sections, view == "hydrated");
    let origin = MockHttpServer::spawn(move |req| match req.path.as_str() {
        "/robots.txt" => MockHttpResponse::ok("text/plain", "User-agent: *\nAllow: /\n"),
        "/guide" => MockHttpResponse::ok("text/html; charset=utf-8", html.as_bytes()),
        _ => panic!("unexpected request {}", req.path),
    })
    .await;
    let terms: &[&str] = match view {
        "uncapped" => &[],
        "hit" => &["ravenwood"],
        "miss" | "hydrated" => &["nightshade"],
        "partial" => &["ravenwood", "nightshade"],
        _ => panic!("unknown HTML view"),
    };
    let state = TempStateDir::new();
    let mut config = test_runtime_config(state.path());
    config.allow_local_mcp_batch_for_tests = true;
    let ctx = RuntimeContext::new(config).unwrap();
    let collection = "study".parse().unwrap();
    ops::init_collection(state.path(), &collection, 32 << 20, 1, McpAccess::None).unwrap();
    let options = FetchOptions {
        extract: ExtractOptions {
            find: FindTerms::new(terms.iter().map(|term| term.to_string())),
            ..Default::default()
        },
        ..Default::default()
    };
    let start = Instant::now();
    let out = ops::fetch_with_saved_evidence(&ctx, &collection, &origin.url("/guide"), &options)
        .await
        .unwrap();
    let elapsed_us = start.elapsed().as_micros();
    assert_eq!(origin.hits_for("/guide"), 1);
    let receipt = out.evidence.as_ref().unwrap();
    let saved = EvidenceStore::open_existing(state.path())
        .unwrap()
        .unwrap()
        .read_snapshot_and_projection(&collection, &receipt.snapshot_id.parse().unwrap(), true)
        .unwrap();
    let found: Vec<_> = out
        .find_result
        .iter()
        .flat_map(|found| &found.terms)
        .map(|term| (term.total_matches, term.certified_absent))
        .collect();
    assert_eq!(
        found,
        match view {
            "uncapped" => vec![],
            "hit" => vec![(1, false)],
            "miss" => vec![(0, true)],
            "hydrated" => vec![(0, false)],
            _ => vec![(1, false), (0, true)],
        },
        "{view}"
    );
    json!({
        "elapsed_us": elapsed_us, "requests": origin.hits_for("/guide"),
        "output_sha256": sha256_hex(out.content.as_bytes()), "warning": out.warning,
        "find_sha256": sha256_hex(json!(out.find_result).to_string().as_bytes()),
        "projected_bytes": saved.projection.len(),
        "projected_sha256": saved.record.projected_sha256,
    })
}
