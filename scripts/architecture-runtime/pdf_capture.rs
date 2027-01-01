//! One real public capture against a private fixture origin. Count launches
//! separately from latency so the logging wrapper cannot inflate a speedup.
use crate::common::{
    build_outlined_text_pdf, test_runtime_config, write_executable, MockHttpResponse,
    MockHttpServer, TempStateDir,
};
use pleb::context::RuntimeContext;
use pleb::evidence::{ops, CitationHandle, CitationLocator, EvidenceStore, McpAccess};
use pleb::extract::{ExtractOptions, ExtractionScope, OutputFormat, RevealPolicy, SourceAccess};
use pleb::fetch::{sha256_hex, FetchOptions};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::symlink, time::Instant};

pub(super) async fn trial(view: &str, pages: usize, count_starts: bool) -> Value {
    assert!((2..=256).contains(&pages));
    let mut text = vec!["Check the relay rating before applying current."; pages];
    text[pages - 1] = "Final reading after cooling the relay.";
    let pdf = build_outlined_text_pdf(&text, &["Relay inspection"]);
    let digest = sha256_hex(&pdf);
    let origin = MockHttpServer::spawn(move |req| match req.path.as_str() {
        "/robots.txt" => MockHttpResponse::ok("text/plain", "User-agent: *\nAllow: /\n"),
        "/relay.pdf" => MockHttpResponse::ok("application/pdf", &pdf),
        _ => panic!("unexpected request {}", req.path),
    })
    .await;
    let state = TempStateDir::new();
    let mut config = test_runtime_config(state.path());
    config.allow_local_mcp_batch_for_tests = true;
    if count_starts {
        symlink(env!("CARGO_BIN_EXE_pleb"), state.join("worker.pleb")).unwrap();
        let wrapper = state.join("worker");
        write_executable(
            &wrapper,
            "#!/bin/sh\nset -eu\n[ \"$1\" = --internal-pdf-extract ]\necho \"$$\" >> \"$0.log\"\nexec \"$0.pleb\" \"$@\"\n",
        );
        config.pdf_worker_executable = Some(wrapper);
    }
    let ctx = RuntimeContext::new(config).unwrap();
    let collection = "study".parse().unwrap();
    ops::init_collection(state.path(), &collection, 8 << 20, 1, McpAccess::None).unwrap();
    let mut extract = ExtractOptions {
        source_access: SourceAccess::OriginalBytes,
        max_bytes: Some(96),
        ..Default::default()
    };
    match view {
        "capped" => {}
        "uncapped" => extract.max_bytes = None,
        "fits" => extract.max_bytes = Some(1 << 20),
        "text" => extract.format = OutputFormat::Text,
        "full" => extract.scope = ExtractionScope::Full,
        "hidden" => extract.reveal = RevealPolicy::None,
        "find" => extract.find = Some("Final reading".into()),
        _ => panic!("unknown PDF view"),
    }
    let options = FetchOptions {
        extract,
        expected_sha256: Some(digest.parse().unwrap()),
        ..Default::default()
    };
    let url = origin.url("/relay.pdf");
    let start = Instant::now();
    let out = ops::fetch_with_saved_evidence(&ctx, &collection, &url, &options)
        .await
        .unwrap();
    let elapsed_us = start.elapsed().as_micros();
    let starts = count_starts.then(|| {
        fs::read_to_string(state.join("worker.log"))
            .unwrap()
            .lines()
            .count()
    });
    assert_eq!(origin.hits_for("/relay.pdf"), 1);
    assert_eq!(out.acquired_sha256, digest);
    let receipt = out.evidence.as_ref().unwrap();
    let store = EvidenceStore::open_existing(state.path()).unwrap().unwrap();
    let saved = store
        .read_snapshot_and_projection(&collection, &receipt.snapshot_id.parse().unwrap(), true)
        .unwrap();
    assert_eq!(saved.record.acquired_sha256, digest);
    assert_eq!(saved.record.units.len(), pages + 1);
    assert_eq!(saved.record.units[0].locator, "toc");
    let last = CitationHandle {
        locator: CitationLocator::Page(pages),
        ..receipt.citation.parse().unwrap()
    };
    let page = store.read_citation(&last, true).unwrap();
    assert!(page.passage().contains("Final reading"));
    assert_eq!(page.passage(), &saved.projection[page.byte_range.clone()]);
    if view == "capped" {
        assert!(out.truncated && out.content_bytes <= 96 && out.next_offset.is_some());
        assert!(!out.content.contains("Final reading"));
        assert_eq!(out.slice_origin.total_bytes, saved.projection.len());
        assert_eq!(
            out.history_projected_text_sha256.as_ref(),
            Some(&saved.record.projected_sha256)
        );
    } else if matches!(view, "uncapped" | "fits") {
        assert_eq!(out.content, saved.projection);
        assert!(!out.truncated);
    }
    json!({
        "elapsed_us": elapsed_us, "worker_starts": starts, "requests": origin.hits_for("/relay.pdf"),
        "robots": origin.hits_for("/robots.txt"), "output_sha256": sha256_hex(out.content.as_bytes()),
        "output_bytes": out.content_bytes, "next_offset": out.next_offset,
        "truncated": out.truncated, "warning": out.warning, "acquired_sha256": digest,
        "projected_sha256": saved.record.projected_sha256, "projected_bytes": saved.projection.len(),
        "unit_index_sha256": saved.record.unit_index_sha256,
    })
}
