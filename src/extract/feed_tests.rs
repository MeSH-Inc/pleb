use super::super::extract_document;
use super::*;

const RSS: &str = "application/rss+xml";
const ATOM: &str = "application/atom+xml";
const JFEED: &str = "application/feed+json";
const FEED_URL: &str = "https://example.org/feed.xml";

fn furl(s: &str) -> Url {
    Url::parse(s).unwrap()
}
fn pf(body: &str, url: &Url, mime: &str) -> ExtractedDocument {
    extract_feed(body, url, Some(mime), &ExtractOptions::default()).unwrap()
}
fn pf_opt(body: &str, url: &Url, mime: &str, opts: &ExtractOptions) -> ExtractedDocument {
    extract_feed(body, url, Some(mime), opts).unwrap()
}
fn pd(body: &str, url: &Url, mime: &str, opts: &ExtractOptions) -> ExtractedDocument {
    extract_document(body, url, Some(mime), opts).unwrap()
}
fn o_find(q: &str) -> ExtractOptions {
    ExtractOptions {
        find: Some(q.into()),
        ..Default::default()
    }
}
fn o_focus(q: &str) -> ExtractOptions {
    ExtractOptions {
        focus: Some(q.into()),
        ..Default::default()
    }
}
fn o_fmt(format: OutputFormat) -> ExtractOptions {
    ExtractOptions {
        format,
        ..Default::default()
    }
}
fn o_fmt_find(format: OutputFormat, q: &str) -> ExtractOptions {
    ExtractOptions {
        format,
        find: Some(q.into()),
        ..Default::default()
    }
}
fn o_out() -> ExtractOptions {
    ExtractOptions {
        outline: true,
        ..Default::default()
    }
}
fn o_sec(s: &str) -> ExtractOptions {
    ExtractOptions {
        sections: vec![s.into()],
        ..Default::default()
    }
}

#[test]
fn atomic_feed_queries_require_literal_entries() {
    let url = furl("https://example.org/rss");
    for (mime, body) in [
        (
            RSS,
            "<rss><channel><item><title>Python version TT now</title></item></channel></rss>",
        ),
        (
            ATOM,
            "<feed><entry><title>Python version TT now</title></entry></feed>",
        ),
        (JFEED, r#"{"items":[{"title":"Python version TT now"}]}"#),
    ] {
        for query in [
            ".python-version",
            "TT.now",
            "python_version",
            "PythonVersion",
        ] {
            let options = o_focus(query);
            let mut doc = pf_opt(body, &url, mime, &options);
            project(&mut doc, &options, false);
            assert!(doc.warning.unwrap().contains("matched no entries"));
        }
    }
}

#[test]
fn digest_limits_entries_and_summary_bytes_in_all_feed_formats() {
    let url = furl("https://example.org/rss");
    let long = "猫".repeat(300);
    let rss_item = format!(
        "<item><title>Story</title><description><![CDATA[<h1>Inner</h1><p>猫猫</p><p>{long}</p>]]></description></item>"
    );
    let atom_entry = format!(
        r#"<entry><title>Story</title><content type="text">## Extra

猫猫

{long}</content></entry>"#
    );
    let json_item = serde_json::json!({"title":"Story","summary":long});
    let rss = format!("<rss><channel>{}</channel></rss>", rss_item.repeat(51));
    let atom = format!("<feed>{}</feed>", atom_entry.repeat(51));
    let json = serde_json::json!({"items":vec![json_item;51]}).to_string();
    for (mime, body, nested) in [
        (RSS, rss, Some("### Inner")),
        (ATOM, atom, Some("#### Extra")),
        (JFEED, json, None),
    ] {
        let doc = pf(&body, &url, mime);
        for format in [OutputFormat::Markdown, OutputFormat::Text] {
            let mut options = ExtractOptions {
                format,
                max_entries: Some(1),
                ..Default::default()
            };
            let one = pf_opt(&body, &url, mime, &options);
            assert!(one.truncated && one.warning.is_none());
            assert_eq!(one.content.matches("Story").count(), 1);
            options.max_entries = Some(51);
            let entry = one.content.split("\n\n_Showing ").next().unwrap();
            options.max_bytes = Some(entry.len() + 4);
            let cut = pf_opt(&body, &url, mime, &options);
            assert!(cut.truncated && cut.content == entry, "{}", cut.content);
        }
        assert!(doc.truncated && doc.warning.unwrap().contains("51"));
        assert!(doc.content.contains("_Showing 50 of 51 entries._"));
        assert_eq!(doc.content.matches("## Story").count(), 50);
        assert!(doc.content.contains("猫猫") && !doc.content.contains(&long));
        if let Some(heading) = nested {
            assert_eq!(
                doc.content.lines().filter(|&line| line == heading).count(),
                50
            );
            assert!(doc
                .content
                .lines()
                .filter(|line| line.starts_with("## "))
                .all(|line| line == "## Story"));
        }
        let options = ExtractOptions {
            scope: ExtractionScope::Full,
            ..Default::default()
        };
        let full = pf_opt(&body, &url, mime, &options);
        assert_eq!(full.content, body);
    }
}

#[test]
fn detect_xml_feed_root_handles_multibyte_utf8_at_doctype_boundary() {
    // Byte 9 falls inside '語' (bytes 7..10); previously panicked on &s[..9].
    let xml = "<日本語>hi</日本語>";
    assert_eq!(detect_xml_feed_root(xml), None);
    assert!(!is_parseable_feed(xml, Some("application/xml")));

    let xml2 = "<ééééé/>";
    assert_eq!(detect_xml_feed_root(xml2), None);
}

#[test]
fn find_skips_360b_excerpt_and_max_bytes_preclip_while_excerpted_feed_marks_source_incomplete() {
    let url = furl("https://example.org/rss.xml");
    let long_prefix = "Routine changelog context about transport improvements. ".repeat(12);
    let rss = format!(
        "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>Releases</title>\
         <item><title>First</title><description>Introductory note.</description></item>\
         <item><title>Second</title><description>{long_prefix} Deep token deep_needle_past_360 appears here.</description></item>\
         </channel></rss>"
    );

    // 1. Ordinary feed fetch excerpts >360B entry and sets `source_incomplete = true`
    //    without flipping `truncated` on an otherwise-unclipped feed.
    let ordinary = pf(&rss, &url, RSS);
    assert!(!ordinary.truncated);
    assert!(ordinary.is_source_incomplete());
    assert!(!ordinary.content.contains("deep_needle_past_360"));

    // 2. Direct `extract_feed` with `--find` and tight `--max-bytes` neither pre-clips entries
    //    nor clips entry bodies at 360 bytes.
    let find_opts = ExtractOptions {
        find: Some("deep_needle_past_360".into()),
        max_bytes: Some(200),
        ..Default::default()
    };
    let raw_find = pf_opt(&rss, &url, RSS, &find_opts);
    assert!(!raw_find.is_source_incomplete());
    assert!(raw_find.content.contains("deep_needle_past_360"));

    // End-to-end `extract_document` finds the needle past byte 360 and bounds output to max_bytes.
    let doc_find = pd(&rss, &url, RSS, &find_opts);
    let fr = doc_find.find_result.as_ref().unwrap();
    assert_eq!(fr.total_matches, 1);
    assert!(fr.complete && !fr.certified_absent);
    assert!(doc_find.content.len() <= 200);
    assert!(doc_find.content.contains("deep_needle_past_360"));

    // 3. `--focus` on excerpted feed refuses whole-document absence claim for clipped token.
    let focus_doc = pd(&rss, &url, RSS, &o_focus("Routine deep_needle_past_360"));
    let warn = focus_doc.warning.as_deref().unwrap_or("");
    assert!(
        warn.contains("focus literal missing from excerpt")
            && !warn.contains("absent from entire extracted document"),
        "{warn:?}"
    );
}

#[test]
fn is_parseable_feed_rejects_html_and_malformed_payloads() {
    let valid_rss = "<rss version=\"2.0\"><channel><title>T</title><item><title>A</title></item></channel></rss>";
    let valid_atom = "<feed xmlns=\"http://www.w3.org/2005/Atom\"><title>T</title></feed>";
    let valid_json = r#"{"version":"https://jsonfeed.org/version/1.1","title":"T","items":[]}"#;

    assert!(is_parseable_feed(
        valid_rss,
        Some("application/rss+xml; charset=utf-8")
    ));
    assert!(is_parseable_feed(valid_atom, Some(ATOM)));
    assert!(is_parseable_feed(valid_json, Some(JFEED)));
    assert!(is_parseable_feed(valid_json, Some("application/json")));
    assert!(is_parseable_feed(valid_rss, None));
    assert!(is_parseable_feed(valid_json, None));

    // HTML error page or broken XML served with feed MIME must be rejected.
    assert!(!is_parseable_feed(
        "<!doctype html><html><body>502 Bad Gateway</body></html>",
        Some(RSS)
    ));
    assert!(!is_parseable_feed("<rss></rss>", Some(RSS)));
    assert!(!is_parseable_feed("not xml at all", Some(ATOM)));
    assert!(!is_parseable_feed(r#"{"error":"not a feed"}"#, Some(JFEED)));
    assert!(!is_parseable_feed(
        r#"{"items":[{"title":"plain api"}]}"#,
        Some("application/json")
    ));
    assert!(!is_parseable_feed(valid_rss, Some("text/html")));

    // Truncated XML (EOF recovery), commented closing tags, and self-closing roots are rejected.
    assert!(!is_parseable_feed(
        "<feed><title>T</title><entry><title>A</title></entry>",
        Some(ATOM)
    ));
    assert!(!is_parseable_feed(
        "<feed><title>T</title><!-- </feed> -->",
        Some(ATOM)
    ));
    assert!(!is_parseable_feed("<feed/>", Some(ATOM)));
    assert!(!is_parseable_feed(
        "<rss version=\"2.0\"><channel><title>T</title><item><title>A</title></item></channel>",
        Some(RSS)
    ));
}

#[test]
fn atom_and_json_feed_full_body_find_and_summary_incomplete_honesty() {
    let url = furl("https://example.org/feed");
    let atom = r#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom">
        <title>Engineering</title>
        <entry>
            <title>Mutex Update</title>
            <summary>Short summary about locks.</summary>
            <content type="html">&lt;p&gt;Full article mentioning clear_poison_token in detail.&lt;/p&gt;</content>
        </entry>
        <entry>
            <title>Summary Only</title>
            <summary>Fallback summary_only_token works when content is absent.</summary>
        </entry>
    </feed>"#;
    let json_feed = serde_json::json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Engineering",
        "items": [
            {
                "title": "Mutex Update",
                "summary": "Short summary about locks.",
                "content_html": "<p>Full article mentioning clear_poison_token in detail.</p>"
            },
            {
                "title": "Summary Only",
                "summary": "Fallback summary_only_token works when content is absent."
            }
        ]
    })
    .to_string();

    for (mime, body) in [
        (ATOM, atom),
        (JFEED, json_feed.as_str()),
        ("application/json", json_feed.as_str()),
    ] {
        // Ordinary projection renders summary-first and marks `source_incomplete = true`.
        let ordinary = pd(body, &url, mime, &ExtractOptions::default());
        assert!(
            ordinary.is_source_incomplete(),
            "{mime}: expected source_incomplete when full body omitted"
        );
        assert!(
            ordinary.content.contains("Short summary about locks.")
                && !ordinary.content.contains("clear_poison_token"),
            "{mime}: {}",
            ordinary.content
        );

        // `--focus` refuses whole-document absence claim when full body was omitted.
        let focus_doc = pd(body, &url, mime, &o_focus("locks clear_poison_token"));
        let warn = focus_doc.warning.as_deref().unwrap_or("");
        assert!(
            warn.contains("focus literal missing from excerpt")
                && !warn.contains("absent from entire extracted document"),
            "{mime}: {warn:?}"
        );

        // `--find` searches full body when available, falls back to summary when absent,
        // and certifies absence when absent from full content.
        let found_full = pd(body, &url, mime, &o_find("clear_poison_token"));
        let fr_full = found_full.find_result.as_ref().unwrap();
        assert_eq!(fr_full.total_matches, 1, "{mime}");
        assert!(fr_full.complete && !fr_full.certified_absent, "{mime}");
        assert!(
            found_full.content.contains("clear_poison_token")
                || found_full.content.contains("clear\\_poison\\_token"),
            "{mime}: {}",
            found_full.content
        );

        let found_fallback = pd(body, &url, mime, &o_find("summary_only_token"));
        assert_eq!(
            found_fallback.find_result.as_ref().unwrap().total_matches,
            1,
            "{mime}"
        );

        let absent = pd(body, &url, mime, &o_find("never_present_token"));
        let fr_abs = absent.find_result.as_ref().unwrap();
        assert_eq!(fr_abs.total_matches, 0, "{mime}");
        assert!(fr_abs.complete && fr_abs.certified_absent, "{mime}");

        // `--find` also retains distinct summary text alongside full content so it never
        // falsely certifies text absent that ordinary extraction shows.
        let found_summary = pd(body, &url, mime, &o_find("Short summary about locks."));
        let fr_sum = found_summary.find_result.as_ref().unwrap();
        assert_eq!(fr_sum.total_matches, 1, "{mime}");
        assert!(fr_sum.complete && !fr_sum.certified_absent, "{mime}");
    }
}

#[test]
fn xml_dtd_subset_incomplete_recovery_and_atom_xhtml_support() {
    let url = furl(FEED_URL);

    // 1. Inline DOCTYPE internal DTD subset is skipped cleanly by both root detection and parsing.
    let dtd_rss = r#"<?xml version="1.0"?>
<!DOCTYPE rss [<!ENTITY nbsp "&#160;"> <!ENTITY gt ">">]>
<rss version="2.0"><channel><title>DTD Feed</title><item><title>Alpha</title><description>Body text.</description></item></channel></rss>"#;
    assert_eq!(detect_xml_feed_root(dtd_rss), Some("rss"));
    assert!(is_parseable_feed(dtd_rss, Some("application/xml")));
    let dtd_doc = pf(dtd_rss, &url, "application/xml");
    assert!(!dtd_doc.is_source_incomplete());
    assert!(dtd_doc.content.contains("Alpha") && dtd_doc.content.contains("Body text."));

    // 2. Truncated/unclosed CDATA or unclosed tags mark `source_incomplete` so `--find`
    //    never certifies absence on recovered XML feeds.
    for broken in [
        "<rss><channel><item><title>A</title><description><![CDATA[unfinished",
        "<rss><channel><item><title>A</title><description>ok</item></channel></rss>",
        "<rss><channel><item><title>A</title></item></channel>",
    ] {
        let doc = pd(broken, &url, RSS, &o_find("missing_token"));
        assert!(doc.is_source_incomplete(), "broken={broken}");
        let fr = doc.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 0);
        assert!(!fr.certified_absent, "broken={broken}");
    }

    // 3. Atom `<content type="xhtml">` and `<summary type="xhtml">` preserve nested tags,
    //    attributes, and mixed-content document order.
    let xhtml_atom = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>XHTML Feed</title>
  <entry>
<title>Post</title>
<summary type="xhtml"><div xmlns="http://www.w3.org/1999/xhtml"><p>Summary <em>lead</em>.</p></div></summary>
<content type="xhtml"><div xmlns="http://www.w3.org/1999/xhtml"><p>Before <strong>needle</strong> and <a href="https://example.org/doc">link</a> after.</p></div></content>
  </entry>
</feed>"#;
    let xhtml_ordinary = pf(xhtml_atom, &url, ATOM);
    assert!(
        xhtml_ordinary.content.contains("Summary *lead*.")
            || xhtml_ordinary.content.contains("Summary _lead_."),
        "{}",
        xhtml_ordinary.content
    );
    let xhtml_find = pd(
        xhtml_atom,
        &url,
        ATOM,
        &o_find("Before needle and link after."),
    );
    assert_eq!(xhtml_find.find_result.as_ref().unwrap().total_matches, 1);
    assert!(
        xhtml_find
            .content
            .contains("[link](https://example.org/doc)"),
        "{}",
        xhtml_find.content
    );

    // 4. Streaming `is_parseable_feed` validates large XML feeds without DOM allocation.
    let large_rss = format!(
        "<rss version=\"2.0\"><channel><title>Big</title>{}</channel></rss>",
        "<item><title>Entry</title><description>Text</description></item>".repeat(2_000)
    );
    assert!(is_parseable_feed(&large_rss, Some(RSS)));
}

#[test]
fn round3_nested_xml_markup_visible_summary_dedupe_and_malformed_validation() {
    let url = furl(FEED_URL);

    // 1. RSS & Atom nested element markup in descriptions/content/summary and titles/dates.
    let nested_rss = r#"<?xml version="1.0"?>
<rss version="2.0">
  <channel>
<title>Feed <em>Title</em></title>
<item>
  <title>Post <em>emph</em> end</title>
  <pubDate><span>2026-12-14</span></pubDate>
  <description><p>First mentions rustacean.</p></description>
</item>
<item>
  <title>Mixed<br/>Break</title>
  <description>Hello <b>needleword</b> tail.</description>
</item>
<item>
  <title>Line Break</title>
  <description>Line one<br/>breakneedle</description>
</item>
  </channel>
</rss>"#;
    let rss_doc = pf(nested_rss, &url, RSS);
    assert_eq!(rss_doc.title.as_deref(), Some("Feed Title"));
    assert!(
        rss_doc.content.contains("## Post emph end"),
        "{}",
        rss_doc.content
    );
    assert!(
        rss_doc.content.contains("*2026-12-14*"),
        "{}",
        rss_doc.content
    );
    assert!(
        rss_doc.content.contains("## Mixed Break"),
        "{}",
        rss_doc.content
    );
    assert!(
        rss_doc.content.contains("First mentions rustacean."),
        "{}",
        rss_doc.content
    );
    assert!(
        rss_doc.content.contains("Hello **needleword** tail."),
        "{}",
        rss_doc.content
    );
    assert!(
        rss_doc.content.contains("Line one") && rss_doc.content.contains("breakneedle"),
        "{}",
        rss_doc.content
    );

    let atom_mixed = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Atom <em>Feed</em></title>
  <entry>
<title>Post <em>emph</em> end</title>
<summary>Hello <b>atomneedle</b> tail.</summary>
<content>Line one<br/>contentneedle</content>
  </entry>
</feed>"#;
    let atom_find = pd(atom_mixed, &url, ATOM, &o_find("Hello atomneedle tail."));
    assert_eq!(atom_find.find_result.as_ref().unwrap().total_matches, 1);
    let atom_find_content = pd(atom_mixed, &url, ATOM, &o_find("contentneedle"));
    assert_eq!(
        atom_find_content
            .find_result
            .as_ref()
            .unwrap()
            .total_matches,
        1
    );

    // 2. Summary dedupe compares visible Markdown text, never raw hidden link URLs.
    let url_shadow_atom = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Releases</title>
  <entry>
<title>v2</title>
<summary>release-notes</summary>
<content type="html">&lt;p&gt;&lt;a href="https://example.org/release-notes"&gt;Read&lt;/a&gt;&lt;/p&gt;</content>
  </entry>
</feed>"#;
    let found_summary = pd(url_shadow_atom, &url, ATOM, &o_find("release-notes"));
    let fr = found_summary.find_result.as_ref().unwrap();
    assert_eq!(fr.total_matches, 1);
    assert!(fr.complete && !fr.certified_absent);

    // Inverse: summary link URL shadowing content text still reports omission honesty (`source_incomplete`).
    let flipped_shadow_atom = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Releases</title>
  <entry>
<title>v2</title>
<summary type="html">&lt;p&gt;&lt;a href="https://example.org/release-notes"&gt;Read&lt;/a&gt;&lt;/p&gt;</summary>
<content>release-notes</content>
  </entry>
</feed>"#;
    let flipped_ordinary = pf(flipped_shadow_atom, &url, ATOM);
    assert!(flipped_ordinary.is_source_incomplete());

    // 3. `is_parseable_feed` rejects mismatched/unclosed child tags while direct `extract_feed` recovers.
    let malformed_atom = "<feed><entry></feed>";
    assert!(!is_parseable_feed(malformed_atom, Some(ATOM)));
    assert!(!is_parseable_feed(
        "<rss><channel><item><title>A</title><description>ok</item></channel></rss>",
        Some(RSS)
    ));
    let recovered = pf(malformed_atom, &url, ATOM);
    assert!(recovered.is_source_incomplete());
}

#[test]
fn round4_url_preserving_dedupe_rss_description_and_trailing_xml_roots() {
    let url = furl(FEED_URL);

    // 1. Feed deduplication retains secondary body when visible text matches but link URL differs.
    let diff_url_atom = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Links</title>
  <entry>
<title>Item</title>
<summary type="html">&lt;a href="https://example.org/summary"&gt;Read&lt;/a&gt;</summary>
<content type="html">&lt;a href="https://example.org/body"&gt;Read&lt;/a&gt;</content>
  </entry>
</feed>"#;
    let find_summary_url = pd(
        diff_url_atom,
        &url,
        ATOM,
        &o_find("https://example.org/summary"),
    );
    assert_eq!(
        find_summary_url.find_result.as_ref().unwrap().total_matches,
        1
    );

    let ordinary_diff = pf(diff_url_atom, &url, ATOM);
    assert!(ordinary_diff.is_source_incomplete());

    // True duplicate stays deduplicated cleanly.
    let dup_atom = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Dup</title>
  <entry>
<title>Item</title>
<summary>Hello world</summary>
<content>Hello world

More details.</content>
  </entry>
</feed>"#;
    let dup_find = pd(dup_atom, &url, ATOM, &o_find("Hello world"));
    assert_eq!(dup_find.find_result.as_ref().unwrap().total_matches, 1);

    // 2. RSS `<description>` is preserved alongside `<content:encoded>` for `--find`,
    //    while ordinary RSS display still leads with `<content:encoded>` and marks omission.
    let rss_both = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
<title>Blog</title>
<item>
  <title>Launch</title>
  <description>Teaser with <b>embargo</b></description>
  <content:encoded>Release notes</content:encoded>
</item>
  </channel>
</rss>"#;
    let rss_ordinary = pf(rss_both, &url, RSS);
    assert!(rss_ordinary.content.contains("Release notes"));
    assert!(!rss_ordinary.content.contains("embargo"));
    assert!(rss_ordinary.is_source_incomplete());

    let rss_find = pd(rss_both, &url, RSS, &o_find("embargo"));
    let fr = rss_find.find_result.as_ref().unwrap();
    assert_eq!(fr.total_matches, 1);
    assert!(fr.complete && !fr.certified_absent);

    // When `<content:encoded>` covers `<description>`, ordinary RSS is complete & deduplicated.
    let rss_covered = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
<title>Blog</title>
<item>
  <title>Launch</title>
  <description>Intro line</description>
  <content:encoded>&lt;p&gt;Intro line&lt;/p&gt;&lt;p&gt;More.&lt;/p&gt;</content:encoded>
</item>
  </channel>
</rss>"#;
    let rss_cov_ordinary = pf(rss_covered, &url, RSS);
    assert!(!rss_cov_ordinary.is_source_incomplete());

    // 3. Concatenated XML roots / trailing junk are rejected by `is_parseable_feed`
    //    and flagged `source_incomplete`, while trailing comments/PIs remain valid.
    let concat_atom = "<feed><title>A</title></feed><feed><title>B</title></feed>";
    assert!(!is_parseable_feed(concat_atom, Some(ATOM)));
    let recovered_concat = pf(concat_atom, &url, ATOM);
    assert!(recovered_concat.is_source_incomplete());

    assert!(!is_parseable_feed(
        "<rss><channel><title>A</title></channel></rss>trailing",
        Some(RSS)
    ));
    assert!(!is_parseable_feed(
        "<feed><title>A</title></feed><!-- unclosed",
        Some(ATOM)
    ));
    assert!(is_parseable_feed(
        "<feed><title>A</title></feed>\n<!-- trailing comment --><?pi ok?>\n",
        Some(ATOM)
    ));
}

#[test]
fn round5_wordpress_dedupe_json_content_text_and_plain_bracket_escaping() {
    let url = furl("https://blog.example.org/feed.xml");

    // 1. WordPress RSS: plain `<description>` covered by richer HTML `<content:encoded>`
    //    is cleanly deduplicated with zero duplicate text and `source_incomplete == false`.
    let wp_rss = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
<title>WP Blog</title>
<item>
  <title>Release</title>
  <description>Hello world, see the release notes.</description>
  <content:encoded>&lt;p&gt;Hello &lt;em&gt;world&lt;/em&gt;, see the &lt;a href="https://blog.example.org/notes"&gt;release notes&lt;/a&gt;.&lt;/p&gt;</content:encoded>
</item>
  </channel>
</rss>"#;
    let wp_ordinary = pf(wp_rss, &url, RSS);
    assert!(!wp_ordinary.is_source_incomplete(), "{wp_ordinary:?}");
    assert_eq!(wp_ordinary.content.matches("Hello").count(), 1);
    assert!(wp_ordinary
        .content
        .contains("[release notes](https://blog.example.org/notes)"));

    let wp_find = pd(wp_rss, &url, RSS, &o_find("release notes"));
    assert_eq!(wp_find.find_result.as_ref().unwrap().total_matches, 1);

    // 2. JSON Feed retains `content_text` alongside `content_html` when distinct,
    //    while deduplicating plaintext-equivalent `content_text` cleanly.
    let json_distinct = serde_json::json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Updates",
        "items": [{
            "id": "1",
            "title": "v3",
            "content_html": "<p>Release notes.</p>",
            "content_text": "Release notes. Offline support: 555-0199"
        }]
    })
    .to_string();
    let json_ordinary = pf(&json_distinct, &url, JFEED);
    assert!(json_ordinary.is_source_incomplete());
    assert!(json_ordinary.content.contains("Release notes."));
    assert!(!json_ordinary.content.contains("555-0199"));

    let json_find = pd(&json_distinct, &url, JFEED, &o_find("555-0199"));
    let fr = json_find.find_result.as_ref().unwrap();
    assert_eq!(fr.total_matches, 1);
    assert!(fr.complete && !fr.certified_absent);

    let json_equiv = serde_json::json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Updates",
        "items": [{
            "id": "1",
            "title": "v3",
            "content_html": "<p>Hello <em>world</em>, see the <a href=\"https://blog.example.org/notes\">release notes</a>.</p>",
            "content_text": "Hello world, see the release notes."
        }]
    })
    .to_string();
    let json_equiv_ord = pf(&json_equiv, &url, JFEED);
    assert!(!json_equiv_ord.is_source_incomplete());
    let json_equiv_find = pd(&json_equiv, &url, JFEED, &o_find("Hello world"));
    assert_eq!(
        json_equiv_find.find_result.as_ref().unwrap().total_matches,
        1
    );

    // 3. Plain-text Atom `<summary type="text">` escapes Markdown link brackets so
    //    `callbacks[i](payload)` is searchable via `--find payload`.
    let plain_atom = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Code Feed</title>
  <entry>
<title>Dispatch</title>
<summary type="text">callbacks[i](payload) and arr[0]</summary>
  </entry>
</feed>"#;
    let atom_find = pd(plain_atom, &url, ATOM, &o_find("payload"));
    let atom_fr = atom_find.find_result.as_ref().unwrap();
    assert_eq!(atom_fr.total_matches, 1);
    assert!(atom_fr.complete && !atom_fr.certified_absent);
    assert!(atom_find.content.contains("arr[0]"));
}

#[test]
fn round6_token_dedupe_image_url_coverage_and_title_bracket_escaping() {
    let url = furl("https://blog.example.org/feed.xml");

    // 1. JSON Feed multi-paragraph + list `content_html` covers equivalent `content_text`.
    let json_multi = serde_json::json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Updates",
        "items": [{
            "id": "1",
            "title": "Release",
            "content_html": "<p>First paragraph.</p><p>Second paragraph.</p><ul><li>One</li><li>Two</li></ul>",
            "content_text": "First paragraph.\nSecond paragraph.\nOne\nTwo"
        }]
    })
    .to_string();
    let multi_ord = pf(&json_multi, &url, JFEED);
    assert!(!multi_ord.is_source_incomplete(), "{multi_ord:?}");
    assert_eq!(multi_ord.content.matches("Second paragraph").count(), 1);
    let multi_find = pd(&json_multi, &url, JFEED, &o_find("Second paragraph"));
    assert_eq!(multi_find.find_result.as_ref().unwrap().total_matches, 1);
    assert_eq!(multi_find.content.matches("Second paragraph").count(), 1);

    // 2. WordPress RSS `<description>` excerpt ending in `[…]` / `[&#8230;]` / `[&hellip;]` / `...`
    //    is cleanly deduplicated against full `<content:encoded>`.
    for teaser in [
        "We shipped offline sync for mobile clients [&#8230;]",
        "<![CDATA[We shipped offline sync for mobile clients [&#8230;]]]>",
        "<![CDATA[We shipped offline sync for mobile clients [&hellip;]]]>",
        "We shipped offline sync for mobile clients […]",
        "We shipped offline sync for mobile clients...",
    ] {
        let wp_rss = format!(
            r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
<title>WP Blog</title>
<item>
  <title>Sync</title>
  <description>{teaser}</description>
  <content:encoded>&lt;p&gt;We shipped &lt;strong&gt;offline sync&lt;/strong&gt; for mobile clients across iOS and Android.&lt;/p&gt;</content:encoded>
</item>
  </channel>
</rss>"#
        );
        let wp_ord = pf(&wp_rss, &url, RSS);
        assert!(
            !wp_ord.is_source_incomplete(),
            "teaser={teaser:?} {wp_ord:?}"
        );
        let wp_find = pd(&wp_rss, &url, RSS, &o_find("offline sync"));
        assert_eq!(
            wp_find.find_result.as_ref().unwrap().total_matches,
            1,
            "teaser={teaser:?} {wp_find:?}"
        );
        assert_eq!(
            wp_find.content.matches("offline sync").count(),
            1,
            "teaser={teaser:?} {}",
            wp_find.content
        );
    }

    // 3. Round 3 URL-shadow & Round 4 distinct link URL remain NOT covered (retained).
    let url_shadow = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>News</title>
  <entry>
<title>Post</title>
<summary type="text">release-notes</summary>
<content type="html">&lt;a href="https://blog.example.org/release-notes"&gt;Read&lt;/a&gt;</content>
  </entry>
</feed>"#;
    let shadow_find = pd(url_shadow, &url, ATOM, &o_find("release-notes"));
    assert_eq!(shadow_find.find_result.as_ref().unwrap().total_matches, 1);

    let distinct_link = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>News</title>
  <entry>
<title>Post</title>
<summary type="html">&lt;a href="https://blog.example.org/summary"&gt;Read&lt;/a&gt;</summary>
<content type="html">&lt;a href="https://blog.example.org/body"&gt;Read&lt;/a&gt;</content>
  </entry>
</feed>"#;
    let dl_ord = pf(distinct_link, &url, ATOM);
    assert!(dl_ord.is_source_incomplete());
    let dl_find = pd(
        distinct_link,
        &url,
        ATOM,
        &o_find("https://blog.example.org/summary"),
    );
    assert_eq!(dl_find.find_result.as_ref().unwrap().total_matches, 1);

    // 4. Astra P0-2: distinct image URL (`thumb.jpg` vs `photo.jpg`) is NEVER discarded,
    //    whether alt text matches or is empty; identical image URL IS deduplicated.
    for alt_attr in [r#" alt="Hero""#, ""] {
        let distinct_img = format!(
            r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Gallery</title>
  <entry>
<title>Shot</title>
<summary type="html">&lt;img src="https://blog.example.org/thumb.jpg"{alt_attr}&gt;</summary>
<content type="html">&lt;img src="https://blog.example.org/photo.jpg"{alt_attr}&gt;</content>
  </entry>
</feed>"#
        );
        let img_ord = pf(&distinct_img, &url, ATOM);
        assert!(
            img_ord.is_source_incomplete(),
            "alt={alt_attr:?} {img_ord:?}"
        );
        let img_find = pd(
            &distinct_img,
            &url,
            ATOM,
            &o_find("https://blog.example.org/thumb.jpg"),
        );
        assert_eq!(
            img_find.find_result.as_ref().unwrap().total_matches,
            1,
            "alt={alt_attr:?} {img_find:?}"
        );
    }

    // 5. Astra P0-5: Feed title and entry titles escape Markdown link brackets in Markdown
    //    output while keeping `doc.title` metadata clean and unescaped.
    let json_title_brackets = serde_json::json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Feed arr[i](header_arg)",
        "items": [{
            "id": "1",
            "title": "Calling callbacks[i](payload)",
            "content_text": "Instructions."
        }]
    })
    .to_string();
    let tb_doc = pf(&json_title_brackets, &url, JFEED);
    assert_eq!(tb_doc.title.as_deref(), Some("Feed arr[i](header_arg)"));
    assert!(tb_doc.content.contains(r"# Feed arr\[i\](header_arg)"));
    assert!(tb_doc
        .content
        .contains(r"## Calling callbacks\[i\](payload)"));

    for query in ["payload", "header_arg"] {
        let tb_find = pd(&json_title_brackets, &url, JFEED, &o_find(query));
        assert_eq!(
            tb_find.find_result.as_ref().unwrap().total_matches,
            1,
            "query={query:?} {tb_find:?}"
        );
    }

    // Also when entry has a link (`## [Calling callbacks\[i\](payload)](https://...)`).
    let json_linked_title = serde_json::json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Code",
        "items": [{
            "id": "1",
            "url": "https://blog.example.org/post",
            "title": "Calling callbacks[i](payload)",
            "content_text": "Instructions."
        }]
    })
    .to_string();
    let linked_find = pd(&json_linked_title, &url, JFEED, &o_find("payload"));
    assert_eq!(linked_find.find_result.as_ref().unwrap().total_matches, 1);
}

#[test]
fn round7_coverage_tokens_preserve_punctuation_ascii_case_and_teaser_entities() {
    let url = furl("https://blog.example.org/feed.xml");

    // 1. Punctuation (`C++` vs `C`) is preserved so `summary` is not falsely dropped.
    let json_cpp = serde_json::json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Code",
        "items": [{
            "id": "1",
            "title": "Guide",
            "content_html": "<p>Learn C programming</p>",
            "summary": "Learn C++ programming"
        }]
    })
    .to_string();
    let cpp_ord = pf(&json_cpp, &url, JFEED);
    assert!(cpp_ord.is_source_incomplete(), "{cpp_ord:?}");
    let cpp_find = pd(&json_cpp, &url, JFEED, &o_find("C++"));
    let cpp_fr = cpp_find.find_result.as_ref().unwrap();
    assert_eq!(cpp_fr.total_matches, 1, "{cpp_find:?}");
    assert!(!cpp_fr.certified_absent, "{cpp_fr:?}");

    // 2. ASCII apostrophe (`can't`) vs curly apostrophe (`&#8217;` -> `’`) is preserved.
    let rss_apostrophe = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
<title>Blog</title>
<item>
  <title>Sync</title>
  <description>We can't ship offline sync yet.</description>
  <content:encoded>&lt;p&gt;We can&#8217;t ship offline sync yet.&lt;/p&gt;</content:encoded>
</item>
  </channel>
</rss>"#;
    let apo_ord = pf(rss_apostrophe, &url, RSS);
    assert!(apo_ord.is_source_incomplete(), "{apo_ord:?}");
    let apo_find = pd(rss_apostrophe, &url, RSS, &o_find("can't"));
    let apo_fr = apo_find.find_result.as_ref().unwrap();
    assert_eq!(apo_fr.total_matches, 1, "{apo_find:?}");
    assert!(!apo_fr.certified_absent, "{apo_fr:?}");

    // 3. Range dash (`2020-2024` vs `2020–2024`) and non-ASCII case (`Ärger` vs `ärger`)
    //    are never collapsed during coverage deduplication.
    for (summary, content_html, query, expected_matches) in [
        (
            "Roadmap 2020-2024",
            "<p>Roadmap 2020–2024</p>",
            "2020-2024",
            1,
        ),
        ("Ärger im System", "<p>ärger im System</p>", "Ärger", 2),
    ] {
        let body = serde_json::json!({
            "version": "https://jsonfeed.org/version/1.1",
            "title": "Notes",
            "items": [{
                "id": "1",
                "title": "Note",
                "summary": summary,
                "content_html": content_html
            }]
        })
        .to_string();
        let ord = pf(&body, &url, JFEED);
        assert!(ord.is_source_incomplete(), "query={query} {ord:?}");
        let found = pd(&body, &url, JFEED, &o_find(query));
        let fr = found.find_result.as_ref().unwrap();
        assert_eq!(
            fr.total_matches, expected_matches,
            "query={query} {found:?}"
        );
        assert!(!fr.certified_absent, "query={query} {fr:?}");
        assert!(found.content.contains(summary), "query={query} {found:?}");
    }

    // 4. Hex/named HTML5 ellipsis teaser entities decode cleanly and deduplicate.
    for teaser in [
        "<![CDATA[We shipped offline sync for mobile clients [&#x2026;]]]>",
        "<![CDATA[We shipped offline sync for mobile clients [&#X2026;]]]>",
        "<![CDATA[We shipped offline sync for mobile clients &hellip;]]>",
    ] {
        let rss = format!(
            r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
<title>WP Blog</title>
<item>
  <title>Sync</title>
  <description>{teaser}</description>
  <content:encoded>&lt;p&gt;We shipped &lt;strong&gt;offline sync&lt;/strong&gt; for mobile clients across iOS and Android.&lt;/p&gt;</content:encoded>
</item>
  </channel>
</rss>"#
        );
        let ord = pf(&rss, &url, RSS);
        assert!(!ord.is_source_incomplete(), "teaser={teaser:?} {ord:?}");
    }
}

#[test]
fn round8_feed_entities_markdown_block_coverage_and_find_protection() {
    let url = furl("https://blog.example.org/feed.xml");

    // 1. RSS with heading and blockquote between sentences deduplicates cleanly.
    let rss_blocks = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
<title>Eng Blog</title>
<item>
  <title>Sync</title>
  <description><![CDATA[We shipped sync. Details The mobile clients [&#8230;]]]></description>
  <content:encoded><![CDATA[<p>We shipped sync.</p><h2>Details</h2><blockquote><p>The mobile clients across iOS and Android.</p></blockquote>]]></content:encoded>
</item>
  </channel>
</rss>"#;
    let blocks_ord = pf(rss_blocks, &url, RSS);
    assert!(!blocks_ord.is_source_incomplete(), "{blocks_ord:?}");
    let blocks_find = pd(rss_blocks, &url, RSS, &o_find("The mobile clients"));
    assert!(!blocks_find.is_source_incomplete(), "{blocks_find:?}");
    assert_eq!(
        blocks_find.find_result.as_ref().unwrap().total_matches,
        1,
        "{blocks_find:?}"
    );

    // Also verify table + hr + ordered list (>99) block markers deduplicate cleanly.
    let rss_table = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
<title>Eng Blog</title>
<item>
  <title>Matrix</title>
  <description><![CDATA[Name Role Alice Admin]]></description>
  <content:encoded><![CDATA[<table><tr><th>Name</th><th>Role</th></tr><tr><td>Alice</td><td>Admin</td></tr></table><hr><ol start="100"><li>Note</li></ol>]]></content:encoded>
</item>
  </channel>
</rss>"#;
    let table_ord = pf(rss_table, &url, RSS);
    assert!(!table_ord.is_source_incomplete(), "{table_ord:?}");

    // 2. Tagless HTML entities in WordPress/Hugo/Jekyll teasers decode cleanly in Markdown
    //    and plain-text outputs, match decoded `--find` queries, and deduplicate teasers.
    let rss_entities = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
<title>WP Blog</title>
<item>
  <title>Entities</title>
  <description><![CDATA[We can&#8217;t ship &#8230; [&#8230;]]]></description>
  <content:encoded><![CDATA[<p>We can&#8217;t ship yet. Don&rsquo;t ship &ldquo;offline&rdquo; yet. Q&amp;A with AT&amp;T engineers.</p>]]></content:encoded>
</item>
<item>
  <title>Tagless Only</title>
  <description><![CDATA[Don&rsquo;t ship &ldquo;offline&rdquo; yet. Q&amp;A with AT&amp;T engineers.]]></description>
</item>
  </channel>
</rss>"#;
    for fmt in [OutputFormat::Markdown, OutputFormat::Text] {
        let doc = pf_opt(rss_entities, &url, RSS, &o_fmt(fmt));
        assert!(!doc.is_source_incomplete(), "fmt={fmt:?} {doc:?}");
        assert!(
            doc.content.contains("We can\u{2019}t ship"),
            "fmt={fmt:?} {}",
            doc.content
        );
        assert!(
            doc.content
                .contains("Don\u{2019}t ship \u{201c}offline\u{201d} yet."),
            "fmt={fmt:?} {}",
            doc.content
        );
        assert!(
            doc.content.contains("Q&A with AT&T engineers"),
            "fmt={fmt:?} {}",
            doc.content
        );
        assert!(
            !doc.content.contains("&#8217;"),
            "fmt={fmt:?} {}",
            doc.content
        );
        assert!(
            !doc.content.contains("&rsquo;"),
            "fmt={fmt:?} {}",
            doc.content
        );
        assert!(
            !doc.content.contains("&amp;"),
            "fmt={fmt:?} {}",
            doc.content
        );
    }
    for (query, expected) in [("Don\u{2019}t ship", 2), ("AT&T", 2)] {
        let found = pd(rss_entities, &url, RSS, &o_find(query));
        let fr = found.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, expected, "query={query:?} {found:?}");
        assert!(!fr.certified_absent, "query={query:?} {fr:?}");
    }
    // Teaser deduplication does not double-count matches already present in primary body.
    let wp_dup_find = pd(rss_entities, &url, RSS, &o_find("We can\u{2019}t ship"));
    assert_eq!(
        wp_dup_find.find_result.as_ref().unwrap().total_matches,
        1,
        "{wp_dup_find:?}"
    );

    // 3. Astra P0-1: `--find` never falsely certifies an alternate body's exact match absent
    //    when token coverage collapses structural separators (e.g. list breaks).
    let json_protocols = serde_json::json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Protocols",
        "items": [{
            "id": "1",
            "title": "Transports",
            "summary": "Supported protocols: HTTP SSH",
            "content_html": "<p>Supported protocols:</p><ul><li>HTTP</li><li>SSH</li></ul>"
        }]
    })
    .to_string();
    for fmt in [OutputFormat::Markdown, OutputFormat::Text] {
        let found = pd(&json_protocols, &url, JFEED, &o_fmt_find(fmt, "HTTP SSH"));
        let fr = found.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1, "fmt={fmt:?} {found:?}");
        assert!(!fr.certified_absent, "fmt={fmt:?} {fr:?}");

        // Query already matched in primary body does not duplicate the summary.
        let primary_hit = pd(&json_protocols, &url, JFEED, &o_fmt_find(fmt, "HTTP"));
        assert_eq!(
            primary_hit.find_result.as_ref().unwrap().total_matches,
            1,
            "fmt={fmt:?} {primary_hit:?}"
        );
    }
}

#[test]
fn oversized_feed_entry_requires_larger_page() {
    let url = furl("https://example.org/feed");
    let body =
        serde_json::json!({"title":"Feed","items":[{"title":"x".repeat(33000)},{"title":"Later"}]})
            .to_string();
    for offset in [0, 6] {
        let page = |max| {
            pd(
                &body,
                &url,
                JFEED,
                &ExtractOptions {
                    max_bytes: Some(max),
                    offset,
                    ..Default::default()
                },
            )
        };
        let doc = page(32768);
        assert!(
            doc.truncated && doc.next_offset.is_none() && !doc.content.contains("Later"),
            "{doc:?}"
        );
        let warning = doc.warning.unwrap();
        assert!(warning.contains("--scope full"));
        let min = warning
            .split_once("--max-bytes ")
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(page(min).content.contains(&"x".repeat(33000)));
    }
}

#[test]
fn projections_never_split_entries_or_hide_header_truncation() {
    let url = furl("https://example.org/feed");
    let items = (0..3)
        .map(
            |i| serde_json::json!({"title":format!("Entry {i}"),"content_text":"body ".repeat(40)}),
        )
        .collect::<Vec<_>>();
    let body = serde_json::json!({"title":"Digest","items":items}).to_string();
    for (focus, sections, offset) in [
        (Some("Entry"), vec![], 0),
        (Some("absent"), vec![], 0),
        (None, vec!["Entry 0".to_owned()], 0),
        (None, vec![], 9),
    ] {
        let opts = ExtractOptions {
            max_bytes: Some(90),
            focus: focus.map(String::from),
            sections,
            offset,
            ..Default::default()
        };
        let doc = pd(&body, &url, JFEED, &opts);
        assert!(
            doc.truncated && !doc.content.contains("Entry") && !doc.content.contains("body"),
            "{doc:?}"
        );
    }
    let selected = pd(
        &body,
        &url,
        JFEED,
        &ExtractOptions {
            sections: vec!["Entry 1".into()],
            max_bytes: Some(256),
            ..Default::default()
        },
    );
    assert!(
        selected.content.starts_with("## Entry 1")
            && selected.content.matches("body").count() == 40
    );
    assert!(selected.section_matches[0].matched && !selected.section_matches[0].truncated);
    let rss = format!(
        "<rss><channel><title>{}</title></channel></rss>",
        "large".repeat(50)
    );
    let doc = pd(
        &rss,
        &url,
        RSS,
        &ExtractOptions {
            max_bytes: Some(20),
            ..Default::default()
        },
    );
    assert!(doc.truncated && doc.content.is_empty());
}

#[test]
fn round9_plain_feed_description_and_entity_ellipsis_teaser_dedupe() {
    let url = furl("https://example.org/feed");

    // 1. Astra P0-2: Atom `<subtitle type="text">` must preserve `&region=us` verbatim
    //    (never double-entity-decoded into `®ion=us`) in both Markdown and Text.
    let atom_subtitle = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>API Status</title>
  <subtitle type="text">Rates https://example.org/?id=1&amp;region=us</subtitle>
  <entry>
    <title>Update</title>
    <summary type="text">All regions operational.</summary>
  </entry>
</feed>"#;
    for fmt in [OutputFormat::Markdown, OutputFormat::Text] {
        let doc = pf_opt(atom_subtitle, &url, ATOM, &o_fmt(fmt));
        assert!(
            doc.content.contains("?id=1&region=us"),
            "fmt={fmt:?} expected verbatim query string:\n{}",
            doc.content
        );
        assert!(
            !doc.content.contains("®ion=us"),
            "fmt={fmt:?} must not double-decode HTML entities:\n{}",
            doc.content
        );

        let found = pd(atom_subtitle, &url, ATOM, &o_fmt_find(fmt, "region=us"));
        let fr = found.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1, "fmt={fmt:?} {found:?}");
        assert!(!fr.certified_absent, "fmt={fmt:?} {fr:?}");
    }

    // 2. Opus P1-1: Plain summaries ending in entity-encoded ellipsis (`[&hellip;]`,
    //    `[&#8230;]`, `[&#X2026;]`) deduplicate cleanly under `--find` without double-counting.
    let json_teaser = serde_json::json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Sync Feed",
        "description": "Rates https://example.org/?id=1&region=us",
        "items": [{
            "id": "1",
            "title": "Mobile Sync",
            "summary": "We shipped offline sync for mobile clients [&hellip;]",
            "content_html": "<p>We shipped offline sync for mobile clients with full conflict resolution.</p>"
        }]
    })
    .to_string();
    let atom_teaser = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Sync Feed</title>
  <entry>
    <title>Mobile Sync</title>
    <summary type="text">We shipped offline sync for mobile clients [&amp;#8230;]</summary>
    <content type="html">&lt;p&gt;We shipped offline sync for mobile clients with full conflict resolution.&lt;/p&gt;</content>
  </entry>
  <entry>
    <title>Hex Teaser</title>
    <summary type="text">Delta sync works reliably [&amp;#X2026;]</summary>
    <content type="html">&lt;p&gt;Delta sync works reliably across offline restarts.&lt;/p&gt;</content>
  </entry>
</feed>"#;
    for fmt in [OutputFormat::Markdown, OutputFormat::Text] {
        let json_plain_desc = pf_opt(&json_teaser, &url, JFEED, &o_fmt(fmt));
        assert!(
            json_plain_desc.content.contains("?id=1&region=us")
                && !json_plain_desc.content.contains("®ion=us"),
            "fmt={fmt:?} JSON Feed plain description must stay verbatim:\n{}",
            json_plain_desc.content
        );

        let json_find = pd(&json_teaser, &url, JFEED, &o_fmt_find(fmt, "offline sync"));
        assert_eq!(
            json_find.find_result.as_ref().unwrap().total_matches,
            1,
            "fmt={fmt:?} JSON Feed teaser must not double-count: {json_find:?}"
        );

        let atom_find = pd(atom_teaser, &url, ATOM, &o_fmt_find(fmt, "offline sync"));
        assert_eq!(
            atom_find.find_result.as_ref().unwrap().total_matches,
            1,
            "fmt={fmt:?} Atom plain teaser must not double-count: {atom_find:?}"
        );

        let atom_hex_find = pd(atom_teaser, &url, ATOM, &o_fmt_find(fmt, "Delta sync"));
        assert_eq!(
            atom_hex_find.find_result.as_ref().unwrap().total_matches,
            1,
            "fmt={fmt:?} Atom uppercase-hex ellipsis teaser must not double-count: {atom_hex_find:?}"
        );
    }
}

#[test]
fn round10_untyped_atom_text_constructs_default_to_plain_per_rfc4287() {
    let url = furl("https://example.org/feed.atom");
    let atom = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>API Status</title>
  <subtitle>Rates https://example.org/?id=1&amp;region=us</subtitle>
  <entry>
    <title>Update</title>
    <summary>Check https://example.org/?a=1&amp;copy=true</summary>
    <content type="html">&lt;p&gt;Explicit HTML &lt;strong&gt;stays HTML&lt;/strong&gt;.&lt;/p&gt;</content>
  </entry>
</feed>"#;

    for fmt in [OutputFormat::Markdown, OutputFormat::Text] {
        let doc = pf_opt(atom, &url, ATOM, &o_fmt(fmt));
        assert!(
            doc.content.contains("?id=1&region=us"),
            "fmt={fmt:?} untyped Atom <subtitle> must keep &region=us verbatim:\n{}",
            doc.content
        );
        assert!(
            !doc.content.contains("®ion=us"),
            "fmt={fmt:?} untyped Atom <subtitle> must not double-decode entities:\n{}",
            doc.content
        );
        assert!(
            doc.content.contains("?a=1&copy=true") && !doc.content.contains("©=true"),
            "fmt={fmt:?} untyped Atom <summary> must keep &copy=true verbatim:\n{}",
            doc.content
        );

        let found = pd(atom, &url, ATOM, &o_fmt_find(fmt, "region=us"));
        let fr = found.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1, "fmt={fmt:?} {found:?}");
        assert!(!fr.certified_absent, "fmt={fmt:?} {fr:?}");

        let html_found = pd(atom, &url, ATOM, &o_fmt_find(fmt, "stays HTML"));
        assert_eq!(
            html_found.find_result.as_ref().unwrap().total_matches,
            1,
            "fmt={fmt:?} explicit type=html content must still render:\n{}",
            html_found.content
        );
    }
}

#[test]
fn feed_outline_surfaces_entry_dates_and_preserves_section_handles() {
    let url = furl("https://blog.example.com/feed.xml");
    let rss = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel>
  <title>Engineering Notes</title>
  <item>
    <title>Release 2.0</title>
    <link>https://blog.example.com/posts/2-0</link>
    <pubDate>2026-03-15</pubDate>
    <description><![CDATA[<h3>Highlights</h3><p>Faster cold start.</p>]]></description>
  </item>
  <item>
    <title>Undated Post</title>
    <link>https://blog.example.com/posts/undated</link>
    <description>Brief summary.</description>
  </item>
</channel></rss>"#;

    let outline = pd(rss, &url, RSS, &o_out());
    assert!(
        outline
            .content
            .contains("- # Engineering Notes — feed, 2 entries (")
            && outline.content.contains("[#1]"),
        "{}",
        outline.content
    );
    assert!(
        outline
            .content
            .contains("  - ## Release 2.0 — 2026-03-15 (")
            && outline.content.contains("[#2]"),
        "{}",
        outline.content
    );
    assert!(
        outline.content.contains("##### Highlights (")
            && !outline.content.contains("Highlights — 2026-03-15"),
        "embedded entry subheadings must keep clean outline without stealing entry date: {}",
        outline.content
    );
    assert!(
        outline.content.contains("  - ## Undated Post (")
            && !outline.content.contains("Undated Post —"),
        "entries without dates should omit the em-dash note: {}",
        outline.content
    );

    // Every [#N] selector in the feed outline must round-trip cleanly with --section.
    let sec2 = pd(rss, &url, RSS, &o_sec("#2"));
    assert!(
        sec2.warning.is_none()
            && sec2.content.contains("Release 2.0")
            && sec2.content.contains("Faster cold start."),
        "{sec2:?}"
    );
    let sec4 = pd(rss, &url, RSS, &o_sec("#4"));
    assert!(
        sec4.warning.is_none()
            && sec4.content.contains("Undated Post")
            && sec4.content.contains("Brief summary."),
        "{sec4:?}"
    );

    // JSON Feed 1.1 also surfaces dates inline.
    let json_feed = serde_json::json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Status Feed",
        "items": [
            {
                "id": "1",
                "title": "Incident Resolved",
                "date_published": "2026-04-01T12:00:00Z",
                "content_text": "All systems operational."
            }
        ]
    })
    .to_string();
    let jf_outline = pd(&json_feed, &url, JFEED, &o_out());
    assert!(
        jf_outline
            .content
            .contains("- # Status Feed — feed, 1 entry (")
            && jf_outline
                .content
                .contains("  - ## Incident Resolved — 2026-04-01T12:00:00Z ("),
        "{}",
        jf_outline.content
    );
}

#[test]
fn json_feed_malformed_items_mark_incomplete_and_withhold_certified_absent() {
    let url = furl("https://example.org/feed.json");
    let valid_item = serde_json::json!({
        "id": "1",
        "title": "Valid Entry",
        "content_text": "All clear here."
    });
    let malformed = serde_json::json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Updates",
        "items": [valid_item.clone(), "malformed entry containing sentinel"]
    })
    .to_string();
    let valid_only = serde_json::json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Updates",
        "items": [valid_item]
    })
    .to_string();

    for mime in [JFEED, "application/json"] {
        // Positive: valid object entry is retained, malformed record is flagged,
        // and `--find sentinel` withholds absence certification.
        let ordinary = pd(&malformed, &url, mime, &ExtractOptions::default());
        assert!(!ordinary.truncated, "{mime}: {ordinary:?}");
        assert!(
            ordinary
                .completeness
                .contains(CompletenessFlags::MALFORMED_RECORD),
            "{mime}: {ordinary:?}"
        );
        assert!(ordinary.is_source_incomplete(), "{mime}: {ordinary:?}");
        assert!(
            ordinary.content.contains("Valid Entry")
                && ordinary.content.contains("All clear here."),
            "{mime}: {}",
            ordinary.content
        );

        let found_valid = pd(&malformed, &url, mime, &o_find("Valid Entry"));
        assert!(
            found_valid
                .completeness
                .contains(CompletenessFlags::MALFORMED_RECORD),
            "{mime}: {found_valid:?}"
        );
        let fr_valid = found_valid.find_result.as_ref().unwrap();
        assert_eq!(fr_valid.total_matches, 1, "{mime}: {fr_valid:?}");
        assert!(
            !fr_valid.complete && !fr_valid.certified_absent,
            "{mime}: {fr_valid:?}"
        );

        let miss = pd(&malformed, &url, mime, &o_find("sentinel"));
        assert!(
            miss.completeness
                .contains(CompletenessFlags::MALFORMED_RECORD),
            "{mime}: {miss:?}"
        );
        assert!(miss.is_source_incomplete(), "{mime}: {miss:?}");
        let fr_miss = miss.find_result.as_ref().unwrap();
        assert_eq!(fr_miss.total_matches, 0, "{mime}: {fr_miss:?}");
        assert!(
            !fr_miss.complete && !fr_miss.certified_absent,
            "{mime}: {fr_miss:?}"
        );

        // Inverse control: identical feed without the non-object element stays complete
        // and certifies `"sentinel"` absent.
        let control_ord = pd(&valid_only, &url, mime, &ExtractOptions::default());
        assert!(!control_ord.truncated, "{mime}: {control_ord:?}");
        assert!(
            !control_ord
                .completeness
                .contains(CompletenessFlags::MALFORMED_RECORD),
            "{mime}: {control_ord:?}"
        );
        assert!(
            !control_ord.is_source_incomplete(),
            "{mime}: {control_ord:?}"
        );

        let control_miss = pd(&valid_only, &url, mime, &o_find("sentinel"));
        assert!(
            !control_miss.is_source_incomplete(),
            "{mime}: {control_miss:?}"
        );
        let fr_ctrl = control_miss.find_result.as_ref().unwrap();
        assert_eq!(fr_ctrl.total_matches, 0, "{mime}: {fr_ctrl:?}");
        assert!(
            fr_ctrl.complete && fr_ctrl.certified_absent,
            "{mime}: {fr_ctrl:?}"
        );
    }

    // Malformed entry past `max_entries` limit must still mark MALFORMED_RECORD.
    let capped = pd(
        &malformed,
        &url,
        JFEED,
        &ExtractOptions {
            max_entries: Some(1),
            find: Some("sentinel".into()),
            ..Default::default()
        },
    );
    assert!(
        capped
            .completeness
            .contains(CompletenessFlags::MALFORMED_RECORD),
        "{capped:?}"
    );
    let fr_capped = capped.find_result.as_ref().unwrap();
    assert!(
        !fr_capped.complete && !fr_capped.certified_absent,
        "{fr_capped:?}"
    );
}
