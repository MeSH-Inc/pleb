// Shared by the cargo-fuzz target and deterministic, ordinary cargo test witnesses.
use pleb::http_evidence::{
    classify_hop_evidence_refusal, explicit_hop_deadline_unix, HttpCacheEvidence,
    PublicCaptureRefusal,
};

const NOW: u64 = 1_800_000_000;

fn hop(index: usize, control: &[u8], headers: &str) -> HttpCacheEvidence {
    let [state, options, deadline, ttl] = [control[0], control[1], control[2], control[3]];
    let receipt = NOW + index as u64 * 10;
    let mut e = HttpCacheEvidence {
        verified_public_egress: state & 1 == 0,
        cache_evidence_complete: state & 2 == 0,
        transport_used_cookies: state & 4 != 0,
        any_no_store: state & 8 != 0,
        had_set_cookie_any_hop: state & 16 != 0,
        disqualified_any_hop: state & 32 != 0,
        max_chain_expires_at_unix: (state & 64 != 0).then_some(match deadline {
            0 => 0,
            u8::MAX => u64::MAX,
            n => NOW + u64::from(n),
        }),
        anonymous_cache_request: state & 128 != 0,
        ..Default::default()
    };
    if options & 2 != 0 {
        use PublicCaptureRefusal::*;
        e.record_refusal(
            [
                TransportUsedCookies,
                AuthenticatedRequest,
                IncompleteHeaders,
                SetCookie,
                UnsupportedVary,
                NoStore,
                Private,
                InvalidCacheControl,
            ][usize::from(options >> 5)],
        );
    }
    if options & 4 != 0 {
        e.capture_header_at("Cache-Control", &format!("max-age={ttl}"), receipt);
    }
    if options & 8 != 0 {
        e.capture_header_at("Age", &deadline.to_string(), receipt);
    }
    if options & 16 != 0 {
        e.redirect_urls
            .push(format!("https://fuzz.example/hop/{index}"));
    }
    for line in headers.lines().take(24) {
        if let Some((name, value)) = line.split_once(':') {
            e.capture_header_at(name.trim(), value.trim(), receipt);
        }
    }
    // Exercise a missing prior receipt even when a freshness header was supplied.
    e.received_at_unix = (options & 1 == 0).then_some(receipt);
    e
}

fn reference(hops: &[HttpCacheEvidence]) -> HttpCacheEvidence {
    // Compute directly over original hops. Never call merge on the reference path.
    let mut out = hops.last().unwrap().clone();
    out.verified_public_egress = hops.iter().all(|h| h.verified_public_egress);
    out.cache_evidence_complete = hops.iter().all(|h| h.cache_evidence_complete);
    out.had_set_cookie_any_hop = hops.iter().any(|h| h.had_set_cookie_any_hop);
    out.transport_used_cookies = hops.iter().any(|h| h.transport_used_cookies);
    out.any_no_store = hops.iter().any(HttpCacheEvidence::has_no_store_any_hop);
    out.first_refusal = hops.iter().find_map(classify_hop_evidence_refusal);
    out.disqualified_any_hop = out.first_refusal.is_some();
    out.redirect_urls = hops
        .iter()
        .flat_map(|h| h.redirect_urls.iter().cloned())
        .collect();
    let previous = &hops[..hops.len() - 1];
    out.max_chain_expires_at_unix = hops
        .iter()
        .filter_map(|h| h.max_chain_expires_at_unix)
        .chain(
            previous
                .iter()
                .filter_map(|h| explicit_hop_deadline_unix(h, h.received_at_unix.unwrap_or(NOW))),
        )
        .min();
    out
}

pub fn check(data: &[u8]) -> HttpCacheEvidence {
    let mut controls = [0; 12];
    let n = controls.len().min(data.len());
    controls[..n].copy_from_slice(&data[..n]);
    let raw = String::from_utf8_lossy(&data[n..]);
    let mut blocks = raw.splitn(3, "\n\n");
    let hops: [HttpCacheEvidence; 3] =
        std::array::from_fn(|i| hop(i, &controls[i * 4..][..4], blocks.next().unwrap_or("")));
    let mut chain = hops[0].clone();
    for i in 1..hops.len() {
        let mut current = hops[i].clone();
        current.merge_hop_at(&chain, NOW);
        // Includes exact Some/None deadlines, earliest refusal and final-response headers.
        assert_eq!(current, reference(&hops[..=i]));
        chain = current;
    }
    chain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_latch_can_be_set_independently_on_each_hop() {
        let clean = check(&[]);
        assert!(clean.verified_public_egress && clean.cache_evidence_complete);
        assert!(!clean.disqualified_any_hop && !clean.any_no_store);
        assert_eq!(clean.max_chain_expires_at_unix, None);
        for i in [0, 4, 8] {
            for bit in [1, 2, 4, 8, 16, 32, 64] {
                let mut data = [0; 12];
                data[i] = bit;
                let out = check(&data);
                assert_eq!(out.verified_public_egress, bit != 1);
                assert_eq!(out.cache_evidence_complete, bit != 2);
                assert_eq!(out.transport_used_cookies, bit == 4);
                assert_eq!(out.any_no_store, bit == 8);
                assert_eq!(out.had_set_cookie_any_hop, bit == 16);
                assert_eq!(out.disqualified_any_hop, matches!(bit, 2 | 4 | 8 | 16 | 32));
                assert_eq!(out.max_chain_expires_at_unix, (bit == 64).then_some(0));
            }
        }
    }

    #[test]
    fn prior_deadlines_refusals_and_redirects_do_not_overwrite_each_other() {
        let out = check(&[64, 18 | (6 << 5), 77, 0, 64, 18, 22, 0, 64, 16, 80, 0]);
        assert_eq!(out.first_refusal, Some(PublicCaptureRefusal::Private));
        assert_eq!(out.max_chain_expires_at_unix, Some(NOW + 22));
        assert_eq!(out.redirect_urls.len(), 3);
        let with_receipt = check(&[0, 0, 0, 0, 0, 12, 2, 7, 0, 4, 0, 1]);
        assert_eq!(with_receipt.max_chain_expires_at_unix, Some(NOW + 15));
        assert_eq!(with_receipt.cache_control, ["max-age=1"]);
        let fallback = check(&[0, 0, 0, 0, 0, 13, 2, 7, 0, 4, 0, 1]);
        assert_eq!(fallback.max_chain_expires_at_unix, Some(NOW + 5));
        let mut raw = vec![0; 12];
        raw.extend(b"Cache-Control: no-store\n\nSet-Cookie: opaque\n\nETag: final");
        let headers = check(&raw);
        assert!(headers.any_no_store && headers.had_set_cookie_any_hop);
        assert_eq!(headers.first_refusal, Some(PublicCaptureRefusal::NoStore));
        assert_eq!(headers.etag.as_deref(), Some("final"));
    }
}
