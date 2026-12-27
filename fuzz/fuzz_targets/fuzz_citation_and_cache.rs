#![no_main]

use libfuzzer_sys::fuzz_target;
use pleb::evidence::citation::{
    ByteSlice, CitationHandle, CitationLocator, CollectionName, SnapshotId, SnippetCitation,
};
use pleb::evidence::index::index_projection;
use pleb::evidence::EvidenceError;
use pleb::extract::focus::{extract_outline, focus_document};
use pleb::fetch::ProjectionUnitsHint;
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
    assert_eq!(focused_a, focused_b);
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

    // Semantic oracle 4: CitationHandle UTF-8 byte-slice resolution against PassageUnit ranges.
    if let Ok(units) = index_projection(&text, &ProjectionUnitsHint::Markdown) {
        let collection = CollectionName::parse("fuzz").expect("valid collection");
        let snapshot_id = SnapshotId::parse("ev_0123456789abcdef").expect("valid snapshot");
        for unit in units.iter().take(32) {
            let unit_slice = text
                .get(unit.byte_start..unit.byte_end)
                .expect("indexed PassageUnit must span valid UTF-8 byte boundaries");
            assert_eq!(
                pleb::sha256_hex(unit_slice.as_bytes()),
                unit.unit_sha256,
                "PassageUnit SHA-256 mismatch for {}",
                unit.locator
            );

            let locator = CitationLocator::parse(&unit.locator)
                .expect("indexed PassageUnit locator must always parse");
            let whole = CitationHandle {
                collection: collection.clone(),
                snapshot_id: snapshot_id.clone(),
                locator,
                slice: None,
            };
            let (resolved_range, resolved_unit) = whole
                .resolve_range(&text, &units)
                .expect("whole PassageUnit citation must resolve");
            if locator != CitationLocator::Doc {
                assert_eq!(resolved_range, unit.byte_start..unit.byte_end);
                assert_eq!(
                    resolved_unit.map(|u| u.locator.as_str()),
                    Some(unit.locator.as_str())
                );
            }

            // Valid UTF-8 sub-slice resolves identically before and after Display -> parse round-trip.
            let char_bounds: Vec<usize> = unit_slice
                .char_indices()
                .map(|(idx, _)| idx)
                .chain(std::iter::once(unit_slice.len()))
                .collect();
            if char_bounds.len() >= 2 {
                let start = char_bounds[0];
                let end = char_bounds[char_bounds.len() / 2].max(char_bounds[1]);
                let sub = CitationHandle {
                    collection: collection.clone(),
                    snapshot_id: snapshot_id.clone(),
                    locator,
                    slice: Some(ByteSlice { start, end }),
                };
                let (sub_range, _) = sub
                    .resolve_range(&text, &units)
                    .expect("UTF-8-aligned byte slice within unit must resolve");
                assert_eq!(
                    sub_range,
                    (resolved_range.start + start)..(resolved_range.start + end)
                );
                assert!(text.get(sub_range.clone()).is_some());

                let reparsed = CitationHandle::parse(&sub.to_string())
                    .expect("formatted sliced CitationHandle must re-parse");
                let (reparsed_range, _) = reparsed
                    .resolve_range(&text, &units)
                    .expect("re-parsed sliced CitationHandle must resolve");
                assert_eq!(reparsed_range, sub_range);
            }

            // Out-of-bounds byte slice must fail with InvalidCitation.
            let oob = CitationHandle {
                collection: collection.clone(),
                snapshot_id: snapshot_id.clone(),
                locator,
                slice: Some(ByteSlice {
                    start: 0,
                    end: resolved_range.len().saturating_add(1),
                }),
            };
            assert!(matches!(
                oob.resolve_range(&text, &units),
                Err(EvidenceError::InvalidCitation(_))
            ));

            // Splitting any multi-byte UTF-8 character inside the unit must fail with InvalidCitation.
            if let Some((idx, ch)) = unit_slice.char_indices().find(|(_, ch)| ch.len_utf8() > 1) {
                let mid = idx + 1;
                let bad_utf8 = CitationHandle {
                    collection: collection.clone(),
                    snapshot_id: snapshot_id.clone(),
                    locator,
                    slice: Some(ByteSlice {
                        start: mid,
                        end: idx + ch.len_utf8(),
                    }),
                };
                assert!(matches!(
                    bad_utf8.resolve_range(&text, &units),
                    Err(EvidenceError::InvalidCitation(_))
                ));
            }
        }
    }

    // Semantic oracle 5: pure in-memory PLEBPGC1 record decode + single-bit SHA-256 tamper rejection.
    pleb::policy::page_cache::fuzz_page_cache_record(data);
});
