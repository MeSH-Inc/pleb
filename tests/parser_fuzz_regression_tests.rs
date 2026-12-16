//! Deterministic, zero-network parser fuzzing & adversarial mutation regression suite (S13).
//!
//! Exercises every untrusted input parser boundary (HTTP/1.1, WebSocket, HTML/Markdown,
//! RSS/Atom feeds, XML sitemaps, robots.txt, structured data/JSON/CSV/NDJSON, citations,
//! focus/outline, and pure-safe PDF parsing) with hand-crafted adversarial edge cases and
//! seeded deterministic byte mutations to guarantee zero panics and bounded runtime.

mod common;

use common::build_minimal_text_pdf;
use pleb::evidence::citation::{CitationHandle, CitationLocator, SnippetCitation};
use pleb::extract::data::{extract_structured_data, DataFormat};
use pleb::extract::feed::extract_feed;
use pleb::extract::focus::{extract_outline, focus_document};
use pleb::extract::{extract_document_bytes, ExtractOptions, OutputFormat};
use pleb::policy::{classify_response, robots};
use pleb::transport::{cdp::ws, fuzz_parse_http1_bytes};
use url::Url;

/// Simple deterministic xorshift64 PRNG so regression runs are 100% reproducible.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn mutate(&mut self, seed: &[u8]) -> Vec<u8> {
        let mut buf = seed.to_vec();
        let ops = (self.next_u64() % 6) + 1;
        for _ in 0..ops {
            let op = self.next_u64() % 5;
            if buf.is_empty() {
                buf.push((self.next_u64() & 0xff) as u8);
                continue;
            }
            let pos = (self.next_u64() as usize) % buf.len();
            match op {
                0 => buf[pos] ^= (1u8).wrapping_shl((self.next_u64() % 8) as u32),
                1 => buf[pos] = (self.next_u64() & 0xff) as u8,
                2 => {
                    let b = (self.next_u64() & 0xff) as u8;
                    buf.insert(pos, b);
                }
                3 => {
                    buf.remove(pos);
                }
                _ => {
                    let end = (pos + ((self.next_u64() as usize) % 16) + 1).min(buf.len());
                    buf.truncate(end);
                }
            }
        }
        buf
    }
}

#[test]
fn fuzz_regression_http1_and_ws_parsers_never_panic() {
    let http_seeds: &[&[u8]] = &[
        b"",
        b"\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Encoding: gzip, deflate\r\n\r\n",
        b"HTTP/1.0 999 Weird\r\nTransfer-Encoding: chunked\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nBad Header No Colon\r\n:empty\r\n\x00:nul\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nContent-Encoding: br, zstd, \xff\xfe\r\n\r\n",
        b"ffffffffffffffff;ext=val\r\n0;a=b\r\n\r\n",
        b"10;foo=\"bar\"\r\n-1\r\n+1\r\n\r\n",
    ];
    for seed in http_seeds {
        fuzz_parse_http1_bytes(seed);
    }
    let huge_headers = format!(
        "HTTP/1.1 200 OK\r\n{}\r\n",
        "X-Header: value\r\n".repeat(1200)
    );
    fuzz_parse_http1_bytes(huge_headers.as_bytes());

    let mut rng = Rng::new(0x51a7_1001);
    for i in 0..400 {
        let seed = http_seeds[i % http_seeds.len()];
        let mutated = rng.mutate(seed);
        fuzz_parse_http1_bytes(&mutated);
    }

    let ws_seeds: &[&[u8]] = &[
        b"",
        b"\x81\x00",
        b"\x81\x80\x11\x22\x33\x44",
        b"\x81\x7e\x00\x7ehello",
        b"\x81\x7f\x80\x00\x00\x00\x00\x00\x00\x01",
        b"\x81\x7f\x00\x00\x00\x00\x00\x00\x00\x05hello",
        b"\x88\x02\x03\xe8",
        b"\x08\x00", // fragmented control frame
        b"\xf1\x00", // non-zero RSV
        b"\x8b\x00", // invalid opcode
    ];
    for seed in ws_seeds {
        ws::fuzz_decode_ws_frame(seed, true);
        ws::fuzz_decode_ws_frame(seed, false);
    }
    for i in 0..400 {
        let seed = ws_seeds[i % ws_seeds.len()];
        let mutated = rng.mutate(seed);
        ws::fuzz_decode_ws_frame(&mutated, true);
        ws::fuzz_decode_ws_frame(&mutated, false);
    }
}

#[test]
fn fuzz_regression_html_markdown_and_structured_data_never_panic() {
    let url = Url::parse("https://fuzz.example/article").unwrap();
    let opts = ExtractOptions::default();
    let text_opts = ExtractOptions {
        format: OutputFormat::Text,
        ..Default::default()
    };

    let deep_nested = format!("{}leaf{}", "<div>".repeat(400), "</div>".repeat(400));
    let wide_table = format!(
        "<table><tr>{}</tr><tr>{}</tr></table>",
        "<th>Col</th>".repeat(120),
        "<td>Val</td>".repeat(120)
    );
    let html_seeds: Vec<Vec<u8>> = vec![
        b"".to_vec(),
        b"\x00\xff\xfe<!doctype html><html><body><p>hi\x00there</p>".to_vec(),
        b"<html><head><meta http-equiv=\"refresh\" content=\"0;url=javascript:alert(1)\"><title>\xef\xbb\xbfTitle</title></head><body><script>var x='</script>';</script><main><h1>H1</h1><p>Body text</p></main></body></html>".to_vec(),
        b"<svg><foreignObject><math><mtext><p>nested</p></mtext></math></foreignObject></svg>".to_vec(),
        b"```rust\nfn main() {}\n```".to_vec(),
        deep_nested.into_bytes(),
        wide_table.into_bytes(),
    ];

    for seed in &html_seeds {
        let _ = extract_document_bytes(seed, &url, Some("text/html; charset=utf-8"), &opts);
        let _ = extract_document_bytes(seed, &url, Some("text/html"), &text_opts);
        let lossy = String::from_utf8_lossy(seed);
        let _ = classify_response(200, true, &lossy);
    }

    let mut rng = Rng::new(0x51a7_2002);
    for i in 0..200 {
        let seed = &html_seeds[i % 5];
        let mutated = rng.mutate(seed);
        let _ = extract_document_bytes(&mutated, &url, Some("text/html"), &opts);
    }

    let data_seeds = [
        r#"{"a":{"b":[1,2,3,null,true,false,"x\"y"]}}"#,
        "[[[[[[[[[[[[[[[[[[[[[]]]]]]]]]]]]]]]]]]]]]",
        "col1,col2,col3\n\"unclosed,val,3\n1,2\n",
        "a\tb\tc\n1\t2\t3\t4\n",
        "{\"k\":1}\nnot-json\n{\"k\":2}\n",
        r#"{"openapi":"3.1.0","info":{"title":"API"},"paths":{"/v1":{"get":{"summary":"List"}}}}"#,
    ];
    for fmt in [
        DataFormat::Json,
        DataFormat::Csv,
        DataFormat::Tsv,
        DataFormat::Ndjson,
    ] {
        for seed in &data_seeds {
            let _ = extract_structured_data(seed, fmt, &opts);
        }
    }
    for i in 0..160 {
        let seed = data_seeds[i % data_seeds.len()].as_bytes();
        let mutated = rng.mutate(seed);
        let text = String::from_utf8_lossy(&mutated);
        let _ = extract_structured_data(&text, DataFormat::Json, &opts);
        let _ = extract_structured_data(&text, DataFormat::Csv, &opts);
    }
}

#[test]
fn fuzz_regression_feeds_sitemaps_robots_and_citations_never_panic() {
    let feed_url = Url::parse("https://fuzz.example/feed.xml").unwrap();
    let opts = ExtractOptions::default();

    let xml_seeds = [
        "",
        "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>Feed</title><item><title>A &amp; &#x1f600; &#999999999;</title><link>https://fuzz.example/1</link><description><![CDATA[<p>Hi</p>]]></description></item></channel></rss>",
        "<feed xmlns=\"http://www.w3.org/2005/Atom\"><entry><title>Atom</title><link href=\"/rel\"/><content type=\"html\">&lt;p&gt;Body&lt;/p&gt;</content></entry></feed>",
        "<?xml version=\"1.0\"?><urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\"><url><loc>https://fuzz.example/a</loc></url><url><loc><![CDATA[https://fuzz.example/b]]></loc></url></urlset>",
        "<sitemapindex><sitemap><loc>https://fuzz.example/s1.xml</loc></sitemap></sitemapindex>",
        "<\u{00e9}broken><!---><!CDATA[unclosed",
    ];
    for seed in &xml_seeds {
        let _ = extract_feed(seed, &feed_url, Some("application/rss+xml"), &opts);
        pleb::crawl::fuzz_parse_sitemap(seed);
    }

    // Wildcard bombs and malformed directives in robots.txt must complete rapidly without panic.
    let robots_wildcard_bomb = format!("User-agent: *\nDisallow: {}x\nAllow: /\n", "/*".repeat(64));
    let robots_seeds = [
        "",
        "\u{feff}User-agent: pleb\nDisallow: /private*\nAllow: /private/public$\nCrawl-delay: 99999999999999\nSitemap: https://fuzz.example/sitemap.xml\n",
        "User-agent: *\nDisallow: /a*b*c*d*e*f*g*h*i*j*k\n",
        robots_wildcard_bomb.as_str(),
    ];
    for seed in &robots_seeds {
        robots::fuzz_parse_robots(seed);
    }

    let citation_seeds = [
        "",
        "cite:col/snap",
        "cite:col/snap#sec:1",
        "cite:col/snap#sec:0-999999999999999999999",
        "cite:col/snap#p:1..5",
        "cite:col/snap#line:1-2@0..10",
        "cite:../escape/snap#sec:1",
        "cite:col/snap#bytes:999999999999999999999..0",
        "#sec:1",
        "#p:1-0",
        "### Heading\n\nBody paragraph\n\n```md\n# Fake heading\n```\n\n## Second\nMore text",
        "<<\r=\r=\r=",
        "```rust\rfn a() {}\r```\r# H2\rbody",
        "[skip](#main)\r[a]: https://example.com\r[a]\r",
    ];
    for seed in &citation_seeds {
        let _ = CitationHandle::parse(seed);
        let _ = SnippetCitation::parse(seed);
        let _ = CitationLocator::parse(seed);
        let _ = extract_outline(seed);
        let _ = focus_document(seed, "heading body", 256, true);
        let _ = focus_document(seed, "heading body", 256, false);
    }

    let mut rng = Rng::new(0x51a7_3003);
    for i in 0..250 {
        let xml_mut = rng.mutate(xml_seeds[i % xml_seeds.len()].as_bytes());
        let xml_str = String::from_utf8_lossy(&xml_mut);
        let _ = extract_feed(&xml_str, &feed_url, Some("application/rss+xml"), &opts);
        pleb::crawl::fuzz_parse_sitemap(&xml_str);

        let rob_mut = rng.mutate(robots_seeds[i % 3].as_bytes());
        robots::fuzz_parse_robots(&String::from_utf8_lossy(&rob_mut));

        let cit_mut = rng.mutate(citation_seeds[i % citation_seeds.len()].as_bytes());
        let cit_str = String::from_utf8_lossy(&cit_mut);
        let _ = CitationHandle::parse(&cit_str);
        let _ = SnippetCitation::parse(&cit_str);
        let _ = CitationLocator::parse(&cit_str);
        let _ = extract_outline(&cit_str);
        let _ = focus_document(&cit_str, "heading", 128, true);
    }
}

#[test]
fn fuzz_regression_pdf_parser_handles_malformed_and_mutated_pdfs_without_panic() {
    let valid_pdf = build_minimal_text_pdf(&["Fuzz seed page one", "Fuzz seed page two"]);
    let edge_pdfs: &[&[u8]] = &[
        b"",
        b"%PDF-1.7\n%%EOF\n",
        b"%PDF-2.0\n1 0 obj\n<< /Type /Catalog /Pages 1 0 R >>\nendobj\nstartxref\n0\n%%EOF\n",
        b"%PDF-1.4\n1 0 obj\n<< /Length 999999999 /Filter /FlateDecode >>\nstream\n\x78\x9c\xff\xff\nendstream\nendobj\n%%EOF\n",
        &valid_pdf,
    ];
    for sample in edge_pdfs {
        pleb::extract::pdf::fuzz_parse_pdf_bytes(sample);
    }

    let mut rng = Rng::new(0x51a7_4004);
    for _ in 0..200 {
        let mutated = rng.mutate(&valid_pdf);
        pleb::extract::pdf::fuzz_parse_pdf_bytes(&mutated);
    }
}

#[test]
fn semantic_oracle_citations_round_trip_and_cache_merge_is_monotone() {
    use pleb::transport::HttpCacheEvidence;

    let valid_handles = [
        "cite:audit/ev_0123456789abcdef#doc",
        "cite:audit/ev_0123456789abcdef#sec:0",
        "cite:audit/ev_0123456789abcdef#doc@0..12",
        "cite:audit/ev_0123456789abcdef#page:1@4..18",
    ];
    for raw in valid_handles {
        let parsed = CitationHandle::parse(raw).expect("valid handle");
        let reparsed = CitationHandle::parse(&parsed.to_string()).expect("round-trip handle");
        assert_eq!(reparsed, parsed);
    }

    let valid_locators = ["doc", "toc", "tail", "sec:0", "sec:12", "page:1"];
    for raw in valid_locators {
        let parsed = CitationLocator::parse(raw).expect("valid locator");
        let reparsed = CitationLocator::parse(&parsed.to_string()).expect("round-trip locator");
        assert_eq!(reparsed, parsed);
    }

    let valid_snippets = [
        "cite:audit/ev_0123456789abcdef#doc@0..12",
        "cite:audit/ev_0123456789abcdef#sec:0@4..18",
    ];
    for raw in valid_snippets {
        let parsed = SnippetCitation::parse(raw).expect("valid snippet citation");
        let reparsed =
            SnippetCitation::parse(&parsed.to_string()).expect("round-trip snippet citation");
        assert_eq!(reparsed, parsed);
    }

    // Mutated multi-hop HTTP cache header sequences must preserve monotonic custody flags.
    let header_seeds = [
        "Set-Cookie: sid=1; Path=/\nCache-Control: public, max-age=300\n",
        "Cache-Control: no-store\nETag: \"v1\"\n",
        "Cache-Control: public, max-age=60\nAge: 10\n",
        "Cache-Control: public, max-age=3600\nVary: *\n",
        "Age: invalid-non-numeric\nCache-Control: max-age=120\n",
    ];
    let mut rng = Rng::new(0x51a7_5005);
    for i in 0..120 {
        let raw1 =
            String::from_utf8_lossy(&rng.mutate(header_seeds[i % header_seeds.len()].as_bytes()))
                .into_owned();
        let raw2 = String::from_utf8_lossy(
            &rng.mutate(header_seeds[(i + 1) % header_seeds.len()].as_bytes()),
        )
        .into_owned();
        let mut hop1 = HttpCacheEvidence {
            verified_public_egress: i % 3 != 0,
            cache_evidence_complete: true,
            received_at_unix: Some(1_800_000_000),
            ..Default::default()
        };
        for line in raw1.lines() {
            if let Some((k, v)) = line.split_once(':') {
                hop1.capture_header(k.trim(), v.trim());
            }
        }
        let mut hop2 = HttpCacheEvidence {
            verified_public_egress: true,
            cache_evidence_complete: true,
            received_at_unix: Some(1_800_000_010),
            ..Default::default()
        };
        for line in raw2.lines() {
            if let Some((k, v)) = line.split_once(':') {
                hop2.capture_header(k.trim(), v.trim());
            }
        }

        let before_cookie = hop1.had_set_cookie_any_hop;
        let before_no_store = hop1.any_no_store;
        let before_incomplete = !hop1.cache_evidence_complete;
        let before_unverified = !hop1.verified_public_egress;

        hop2.merge_hop(&hop1);

        if before_cookie {
            assert!(hop2.had_set_cookie_any_hop);
        }
        if before_no_store {
            assert!(hop2.any_no_store);
        }
        if before_incomplete {
            assert!(!hop2.cache_evidence_complete);
        }
        if before_unverified {
            assert!(!hop2.verified_public_egress);
        }
    }
}

#[test]
fn semantic_oracle_find_certified_absent_and_concealed_html_non_leak() {
    let url = Url::parse("https://fuzz.example/oracle").unwrap();
    let hidden_markers = [
        "PLEB_HIDDEN_OPACITY_ORACLE_771",
        "PLEB_HIDDEN_FONTSIZE_ORACLE_772",
        "PLEB_HIDDEN_ATTR_ORACLE_773",
    ];
    let body_seeds = [
        "<p>Normal paragraph</p><div>Sibling content</div>",
        "<table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>",
        "<pre><code>fn main() {}</code></pre><details><summary>More</summary><p>Detail</p></details>",
        "<script>var x = '</section>';</script><p>After script</p>",
    ];
    let mut rng = Rng::new(0x51a7_6006);
    for i in 0..80 {
        let mut_body =
            String::from_utf8_lossy(&rng.mutate(body_seeds[i % body_seeds.len()].as_bytes()))
                .into_owned();
        let html = format!(
            "<!doctype html><html><body><main>\
             <h1>Oracle Document</h1>\
             <p>Visible baseline paragraph for concealed-content verification.</p>\
             <span style=\"opacity:0\">{}</span>\
             <span style=\"font-size:0\">{}</span>\
             <div hidden>{}</div>\
             <section>{mut_body}</section>\
             </main></body></html>",
            hidden_markers[0], hidden_markers[1], hidden_markers[2]
        );
        for scope in [
            pleb::extract::ExtractionScope::Clean,
            pleb::extract::ExtractionScope::Article,
        ] {
            let opts = ExtractOptions {
                scope,
                ..ExtractOptions::default()
            };
            let doc = extract_document_bytes(
                html.as_bytes(),
                &url,
                Some("text/html; charset=utf-8"),
                &opts,
            )
            .unwrap();
            for marker in hidden_markers {
                assert!(
                    !doc.content.contains(marker),
                    "hidden marker {marker} leaked under {scope:?}"
                );
            }
        }
    }

    // `--find` soundness: present sentinel is never certified_absent, and certified_absent
    // implies total_matches == 0 && complete == true.
    let sentinel = "PLEB_FUZZ_FIND_SENTINEL_9421";
    let md_seeds = [
        "# Title\n\nParagraph text.\n\n```rs\nlet x = 1;\n```\n",
        "## Overview\n- item 1\n- item 2\n",
        "Plain markdown body without headings.\n",
    ];
    for i in 0..80 {
        let mutated = String::from_utf8_lossy(&rng.mutate(md_seeds[i % md_seeds.len()].as_bytes()))
            .into_owned();
        let present_md = format!("# Sentinel\n\n{sentinel}\n\n{mutated}");
        let find_present = ExtractOptions {
            find: Some(sentinel.to_string()),
            max_bytes: Some(512),
            ..ExtractOptions::default()
        };
        let doc = extract_document_bytes(
            present_md.as_bytes(),
            &url,
            Some("text/markdown; charset=utf-8"),
            &find_present,
        )
        .unwrap();
        let find = doc.find_result.as_ref().expect("find_result present");
        assert!(!find.certified_absent, "present sentinel certified absent");
        assert!(find.total_matches >= 1);

        let find_absent = ExtractOptions {
            find: Some("ZZZ_DEFINITELY_NOT_IN_SEED_9999".to_string()),
            max_bytes: Some(64),
            ..ExtractOptions::default()
        };
        let doc = extract_document_bytes(
            mutated.as_bytes(),
            &url,
            Some("text/markdown; charset=utf-8"),
            &find_absent,
        )
        .unwrap();
        if let Some(ref find) = doc.find_result {
            if find.certified_absent {
                assert_eq!(find.total_matches, 0);
                assert!(find.complete);
            }
        }
    }
}
