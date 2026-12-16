#![no_main]

use libfuzzer_sys::fuzz_target;
use pleb::evidence::citation::{CitationHandle, CitationLocator, SnippetCitation};
use pleb::extract::focus::{extract_outline, focus_document};
use pleb::transport::HttpCacheEvidence;

fn apply_fuzzed_headers(ev: &mut HttpCacheEvidence, raw: &str) {
    for line in raw.lines().take(24) {
        if let Some((name, value)) = line.split_once(':') {
            ev.capture_header(name.trim(), value.trim());
        }
    }
}

fuzz_target!(|data: &[u8]| {
    if data.len() > 128 * 1024 {
        return;
    }
    let text = String::from_utf8_lossy(data);

    // Semantic oracle 1: accepted citations must round-trip format -> parse identically.
    if let Ok(handle) = CitationHandle::parse(&text) {
        let formatted = handle.to_string();
        let reparsed = CitationHandle::parse(&formatted)
            .expect("formatted CitationHandle must always re-parse");
        assert_eq!(reparsed, handle);
    }
    if let Ok(snippet) = SnippetCitation::parse(&text) {
        let formatted = snippet.to_string();
        let reparsed = SnippetCitation::parse(&formatted)
            .expect("formatted SnippetCitation must always re-parse");
        assert_eq!(reparsed, snippet);
    }
    if let Ok(locator) = CitationLocator::parse(&text) {
        let formatted = locator.to_string();
        let reparsed = CitationLocator::parse(&formatted)
            .expect("formatted CitationLocator must always re-parse");
        assert_eq!(reparsed, locator);
    }

    // Semantic oracle 2: outline and focus outputs must remain deterministic.
    let _ = extract_outline(&text);
    let focused_a = focus_document(&text, "summary authentication", 4096, true);
    let focused_b = focus_document(&text, "summary authentication", 4096, true);
    assert_eq!(focused_a.content, focused_b.content);
    let _ = focus_document(&text, "summary authentication", 4096, false);

    // Semantic oracle 3: multi-hop HTTP cache evidence merge must be monotone on
    // disqualifiers, completeness, cookie usage, no-store, public egress, and earliest deadline.
    let split = text.len() / 2;
    let split = text.floor_char_boundary(split);
    let (h1_raw, h2_raw) = text.split_at(split);

    let mut hop1 = HttpCacheEvidence {
        verified_public_egress: true,
        cache_evidence_complete: true,
        received_at_unix: Some(1_800_000_000),
        ..Default::default()
    };
    apply_fuzzed_headers(&mut hop1, h1_raw);

    let mut hop2 = HttpCacheEvidence {
        verified_public_egress: true,
        cache_evidence_complete: true,
        received_at_unix: Some(1_800_000_010),
        ..Default::default()
    };
    apply_fuzzed_headers(&mut hop2, h2_raw);

    let before_cookie = hop1.had_set_cookie_any_hop;
    let before_no_store = hop1.any_no_store;
    let before_used_cookies = hop1.transport_used_cookies;
    let before_incomplete = !hop1.cache_evidence_complete;
    let before_unverified = !hop1.verified_public_egress;
    let before_deadline = hop1.max_chain_expires_at_unix;

    hop2.merge_hop(&hop1);

    if before_cookie {
        assert!(hop2.had_set_cookie_any_hop);
    }
    if before_no_store {
        assert!(hop2.any_no_store);
    }
    if before_used_cookies {
        assert!(hop2.transport_used_cookies);
    }
    if before_incomplete {
        assert!(!hop2.cache_evidence_complete);
    }
    if before_unverified {
        assert!(!hop2.verified_public_egress);
    }
    if let (Some(prev_dl), Some(merged_dl)) = (before_deadline, hop2.max_chain_expires_at_unix) {
        assert!(merged_dl <= prev_dl);
    }
});
