mod common;
#[path = "extract_tests/parser_fuzz_regression.rs"]
mod parser_fuzz_regression;
#[path = "extract_tests/pdf_and_data.rs"]
mod pdf_and_data;

use pleb::extract::markdown::{compact_markdown, open_fence_at};
use pleb::extract::url::{clean_url, resolve_and_clean_url, ResolvedUrl};
use pleb::extract::{
    decode_text_bytes, detect_binary_content, extract_document, extract_document_bytes,
    finalize_extracted_document, format_resource_manifest_markdown, resource_identifier,
    truncate_markdown, truncate_utf8, wrap_raw_code_document, ExtractOptions, ExtractionScope,
    OutputFormat, ParsedHtml, ResourceKind, ResourceSalience,
};
use url::Url;

#[test]
fn table_compaction_shrinks_padded_tables_and_preserves_fences() {
    let html = r#"<!DOCTYPE html>
<html>
<head><title>Table Page</title></head>
<body>
<main>
<table>
  <tr><th>Rank</th><th>Story</th><th>Points</th></tr>
  <tr><td>1.</td><td><a href="https://example.com/1">A very long headline title that causes column padding in naive converters</a></td><td>420</td></tr>
  <tr><td>2.</td><td>Short</td><td>12</td></tr>
</table>
</main>
</body>
</html>"#;

    let url = Url::parse("https://news.ycombinator.com/").unwrap();
    let opts = ExtractOptions::default();
    let doc = extract_document(html, &url, Some("text/html"), &opts).unwrap();

    assert!(doc.content.contains("| Rank | Story | Points |"));
    assert!(doc.content.contains("| --- | --- | --- |"));
    assert!(!doc.content.contains("       "));

    let raw_md = "\
| A          | B                    |
| :--------- | -------------------: |
| 1          | two                  |

```text
|   keep     |   padded   |
|------------|------------|
```
";
    let compacted = compact_markdown(raw_md);
    assert!(compacted.contains("| A | B |"));
    assert!(compacted.contains("| :--- | ---: |"));
    assert!(compacted.contains("| 1 | two |"));
    assert!(compacted.contains("|   keep     |   padded   |"));
    assert!(compacted.contains("|------------|------------|"));
}

#[test]
fn clean_vs_article_vs_full_modes() {
    let html = r#"<!DOCTYPE html>
<html>
<head><title>Site Title</title></head>
<body>
<nav><a href="/">Home</a><a href="/pricing">Pricing</a></nav>
<header><div class="brand">Global Nav Header</div></header>
<div class="cookie-banner">Accept cookies</div>
<aside>Sidebar Promo</aside>
<main>
  <div class="intro">Site Announcement Banner</div>
  <article>
    <h1>Deep Dive Article</h1>
    <p>First real paragraph of the article with enough text to easily exceed the threshold for selection in article extraction mode.</p>
    <p>Second paragraph discussing Rust ownership and memory safety details.</p>
  </article>
</main>
<footer>Copyright 2026</footer>
<script>window.__SECRET = "do_not_leak";</script>
<style>.hidden { display: none; }</style>
</body>
</html>"#;

    let url = Url::parse("https://example.com/post").unwrap();

    let clean = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            scope: ExtractionScope::Clean,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(clean.content.contains("Deep Dive Article"));
    assert!(clean.content.contains("Site Announcement Banner"));
    assert!(!clean.content.contains("Pricing"));
    assert!(!clean.content.contains("Global Nav Header"));
    assert!(!clean.content.contains("Accept cookies"));
    assert!(!clean.content.contains("Sidebar Promo"));
    assert!(!clean.content.contains("Copyright 2026"));
    assert!(!clean.content.contains("do_not_leak"));

    let article = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            scope: ExtractionScope::Article,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(article.content.contains("Deep Dive Article"));
    assert!(!article.content.contains("Site Announcement Banner"));
    assert!(!article.content.contains("Pricing"));

    let full = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(full.content.contains("Pricing"));
    assert!(full.content.contains("Copyright 2026"));
    assert!(!full.content.contains("do_not_leak"));
}

#[test]
fn plain_text_mode_omits_scripts_and_decodes_entities() {
    let html = r#"<!DOCTYPE html>
<html>
<head><title>Plain &amp; Simple</title></head>
<body>
<script>const x = "secret_js_code";</script>
<style>body { color: red; }</style>
<main>
  <h1>Heading &amp; Title</h1>
  <p>It&#x27;s working &lt;cleanly&gt;.</p>
</main>
</body>
</html>"#;

    let url = Url::parse("https://example.com").unwrap();
    let doc = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            format: OutputFormat::Text,
            scope: ExtractionScope::Clean,
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(doc.title.as_deref(), Some("Plain & Simple"));
    assert!(!doc.content.contains("secret_js_code"));
    assert!(!doc.content.contains("color: red"));
    assert!(doc.content.contains("Heading & Title"));
    assert!(doc.content.contains("It's working <cleanly>."));
}

#[test]
fn unicode_uppercase_i_before_title_does_not_panic() {
    let html = "<html><head><!-- İ --> <title>İstanbul &amp; Ankara</title></head><body><p>İ test</p></body></html>";
    let url = Url::parse("https://example.com").unwrap();
    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert_eq!(doc.title.as_deref(), Some("İstanbul & Ankara"));
    assert!(doc.content.contains("İ test"));
}

#[test]
fn no_images_no_links_data_uri_and_utf8_max_bytes() {
    let html = r#"<html><body>
<img src="https://example.com/photo.jpg" alt="Photo">
<img src="data:image/png;base64,AAAA" alt="InlineData">
<p>Read <a href="https://example.com/docs">the docs</a> for details.</p>
<p>🦀🦀🦀🦀🦀🦀🦀🦀🦀🦀🦀🦀🦀🦀🦀</p>
</body></html>"#;

    let url = Url::parse("https://example.com").unwrap();
    let doc = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            format: OutputFormat::Markdown,
            scope: ExtractionScope::Clean,
            include_images: false,
            include_links: false,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(!doc.content.contains("photo.jpg"));
    assert!(!doc.content.contains("data:image/png"));
    assert!(doc.content.contains("Read the docs for details."));
    assert!(!doc.content.contains("https://example.com/docs"));

    let with_images = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            include_images: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(with_images.content.contains("photo.jpg"));
    assert!(!with_images.content.contains("data:image/png"));

    let truncated = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            max_bytes: Some(45),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(truncated.truncated);
    assert!(truncated.content.len() <= 45);
}

#[test]
fn non_html_passthrough_json_and_plain_text() {
    let url = Url::parse("https://api.example.com/v1/items").unwrap();
    let json_body = r#"{"items":[1,2,3],"title":"<not html>"}"#;
    let doc = extract_document(
        json_body,
        &url,
        Some("application/json; charset=utf-8"),
        &ExtractOptions::default(),
    )
    .unwrap();

    assert!(doc.content.contains("## Summary"));
    assert!(doc.content.contains("Format: JSON"));
    assert!(doc.content.contains("<not html>"));
    assert!(doc.content.contains("1, 2, 3"));
    assert!(doc.title.is_none());

    let txt = "Line 1\nLine 2\n| raw | pipe |";
    let doc_txt =
        extract_document(txt, &url, Some("text/plain"), &ExtractOptions::default()).unwrap();
    assert_eq!(doc_txt.content, txt);
}

fn assert_send<T: Send>() {}

#[test]
fn parsed_html_is_send_and_resolves_base_href_and_links() {
    assert_send::<ParsedHtml>();

    let html = r##"<!DOCTYPE html>
<html>
<head>
  <title>Docs Guide</title>
  <base href="https://cdn.example.com/v2/guide/">
</head>
<body>
  <main>
    <p>See <a href="getting-started?utm_source=x&amp;tab=rust">the <strong>Rust</strong> guide</a>.</p>
    <p>Jump to <a href="#overview">overview</a> or <a href="java&#x09;script:void(0)">expand details</a>.</p>
    <p>Empty <a href="https://example.com/empty">   </a> and image link <a href="https://example.com/big.jpg"><img src="thumb.png?fbclid=123" alt="Thumb"></a>.</p>
  </main>
</body>
</html>"##;

    let page_url = Url::parse("https://example.com/old/path").unwrap();
    let doc = extract_document(
        html,
        &page_url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(doc.content.contains(
        "[the **Rust** guide](https://cdn.example.com/v2/guide/getting-started?tab=rust)"
    ));
    assert!(doc.content.contains("[overview](#overview)"));
    assert!(doc.content.contains("expand details"));
    assert!(!doc.content.contains("javascript:"));
    assert!(!doc.content.contains("https://example.com/empty"));
    assert!(doc.content.contains(
        "[![Thumb](https://cdn.example.com/v2/guide/thumb.png)](https://example.com/big.jpg)"
    ));

    let no_img_doc = extract_document(
        html,
        &page_url,
        Some("text/html"),
        &ExtractOptions {
            include_images: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!no_img_doc.content.contains("big.jpg"));
    assert!(!no_img_doc.content.contains("thumb.png"));
}

#[test]
fn tracking_param_stripping_preserves_signed_urls_and_strips_case_insensitively() {
    let signed = Url::parse(
        "https://s3.example.com/obj?X-Amz-Signature=a%2Bb%20c&response-content-type=text%2Fplain",
    )
    .unwrap();
    assert_eq!(clean_url(&signed).as_str(), signed.as_str());

    let tracked =
        Url::parse("https://example.com/post?UTM_SOURCE=news&fbclid=abc&gclid=xyz").unwrap();
    assert_eq!(clean_url(&tracked).as_str(), "https://example.com/post");

    let base = Url::parse("https://example.com/docs/").unwrap();
    assert_eq!(
        resolve_and_clean_url("page?utm_medium=social&id=42", &base),
        ResolvedUrl::Resolved("https://example.com/docs/page?id=42".to_string())
    );
    assert_eq!(
        resolve_and_clean_url("java\tscript:alert(1)", &base),
        ResolvedUrl::UnwrapText
    );
}

#[test]
fn truncate_markdown_closes_fences_without_contaminating_non_markdown() {
    let json_with_backticks =
        r#"{"snippet":"```rust\nfn main() {}\n```","extra":"0123456789abcdef0123456789abcdef"}"#;
    let (json_cut, json_truncated) = truncate_utf8(json_with_backticks, 50);
    assert!(json_truncated);
    assert!(json_cut.len() <= 50);
    assert!(json_cut.ends_with("\n\n[... truncated]"));
    assert!(!json_cut.contains("\n```\n\n[... truncated]"));

    let md_four_ticks = "````markdown\n# Inside\nline two\nline three\nline four\n````\n";
    let (md_cut, md_truncated) = truncate_markdown(md_four_ticks, 55);
    assert!(md_truncated);
    assert!(md_cut.len() <= 55);
    assert!(md_cut.ends_with("\n````\n\n[... truncated]"));

    let md_cut_on_opening = "Intro paragraph.\n\n```rust\nfn very_long_function_name() {}\n```\n";
    let (rewound, rewound_truncated) = truncate_markdown(md_cut_on_opening, 42);
    assert!(rewound_truncated);
    assert!(rewound.len() <= 42);
    assert!(!rewound.contains("```rust"));
    assert!(rewound.contains("Intro paragraph."));
}

#[test]
fn binary_detection_handles_mimes_magic_svg_and_latin1() {
    assert!(detect_binary_content(Some("application/pdf"), b"%PDF-1.7").is_some());
    assert!(detect_binary_content(None, b"%PDF-1.7\n...").is_some());
    assert!(detect_binary_content(None, b"abc\x00def").is_some());
    assert!(detect_binary_content(Some("image/png"), b"\x89PNG\r\n\x1a\n").is_some());

    assert!(detect_binary_content(Some("image/svg+xml"), b"<svg></svg>").is_none());
    assert!(
        detect_binary_content(Some("text/html; charset=iso-8859-1"), b"<p>Caf\xe9</p>").is_none()
    );
}

#[test]
fn table_compaction_handles_backslash_before_multibyte_utf8() {
    let md = "| a\\é | b\\|c |\n| --- | --- |\n| 1 | 2\\ |";
    let compacted = compact_markdown(md);
    assert_eq!(compacted, "| a\\é | b\\|c |\n| --- | --- |\n| 1 | 2\\ |");
}

#[test]
fn truncate_markdown_exhaustive_byte_sweep_preserves_fence_balance() {
    let inputs = [
        "```rust\nfn main(){}\n```",
        "```rust\nfn main() {\n    println!(\"hello\");\n}\n```\n",
        "````markdown\n```rust\nfn nested() {}\n```\n````\n",
        "~~~python\ndef greet():\n    return 'hi'\n~~~\n",
        "Intro\n\n```rust\nlet crab = \"🦀🦀🦀\";\nlet accent = \"café naïve\";\n```\nAfter.",
        "```text\n```not-a-closing-fence\nline\n```\n",
        "```\n🦀\n```\n\n~~~sh\necho café\n~~~",
    ];

    for input in inputs {
        for max_bytes in 0..=input.len() {
            let (out, truncated) = truncate_markdown(input, max_bytes);
            assert!(
                out.len() <= max_bytes,
                "out.len()={} > max_bytes={} for input={:?} out={:?}",
                out.len(),
                max_bytes,
                input,
                out
            );
            assert_eq!(truncated, max_bytes < input.len());
            assert!(
                open_fence_at(&out, out.len()).is_none(),
                "unclosed fence at max_bytes={} for input={:?}: out={:?}",
                max_bytes,
                input,
                out
            );
        }
    }

    // Regression check for small budget (<= TRUNCATED_SUFFIX.len()) starting with a code fence.
    let (small, small_truncated) = truncate_markdown("```rust\nfn main(){}\n```", 10);
    assert!(small_truncated);
    assert_eq!(small, "");
    assert!(open_fence_at(&small, small.len()).is_none());
}

#[test]
fn charset_decoding_handles_windows1252_latin1_meta_and_boms() {
    // Header-declared ISO-8859-1 / Windows-1252 bytes: é (0xE9), “ (0x93), ” (0x94), € (0x80).
    let win1252_bytes = b"<p>Caf\xe9 costs \x8012 \x93today\x94</p>";
    for ct in [
        "text/html; charset=iso-8859-1",
        "text/html; charset=latin1",
        "text/html; charset=latin-1",
        "text/html; charset=cp1252",
        "text/html; charset=windows-1252",
        "text/html; CHARSET=\"Windows-1252\"",
    ] {
        let decoded = decode_text_bytes(win1252_bytes, Some(ct));
        assert_eq!(decoded, "<p>Café costs €12 “today”</p>", "failed for {ct}");
        assert!(!decoded.contains('\u{FFFD}'));
    }

    // Meta <meta charset="windows-1252"> sniffing when Content-Type omits charset.
    let meta_short = b"<!DOCTYPE html><html><head><meta charset=\"windows-1252\"><title>Caf\xe9</title></head><body><p>\x805 \x93ok\x94</p></body></html>";
    let decoded_short = decode_text_bytes(meta_short, Some("text/html"));
    assert!(decoded_short.contains("<title>Café</title>"));
    assert!(decoded_short.contains("<p>€5 “ok”</p>"));
    assert!(!decoded_short.contains('\u{FFFD}'));

    // Meta <meta http-equiv="Content-Type" content="text/html; charset=iso-8859-1"> sniffing.
    let meta_equiv = b"<html><head><!-- <meta charset=\"utf-8\"> --><meta http-equiv=\"Content-Type\" content=\"text/html; charset=iso-8859-1\"></head><body><p>Caf\xe9 \x93quote\x94 \x80</p></body></html>";
    let decoded_equiv = decode_text_bytes(meta_equiv, None);
    assert!(decoded_equiv.contains("Café “quote” €"));
    assert!(!decoded_equiv.contains('\u{FFFD}'));

    // UTF-8 BOM and UTF-16LE / UTF-16BE BOMs.
    let utf8_bom = b"\xEF\xBB\xBF<p>Caf\xC3\xA9</p>";
    assert_eq!(decode_text_bytes(utf8_bom, None), "<p>Café</p>");

    let utf16_le = b"\xFF\xFE<\x00p\x00>\x00\xAC\x20<\x00/\x00p\x00>\x00";
    assert_eq!(decode_text_bytes(utf16_le, None), "<p>€</p>");

    let utf16_be = b"\xFE\xFF\x00<\x00p\x00>\x20\xAC\x00<\x00/\x00p\x00>";
    assert_eq!(decode_text_bytes(utf16_be, None), "<p>€</p>");

    // Unknown charset falls back to lossy UTF-8 without panicking.
    let unknown = decode_text_bytes(b"Caf\xe9", Some("text/html; charset=x-unknown-999"));
    assert_eq!(unknown, "Caf\u{FFFD}");

    // End-to-end extract_document_bytes wiring.
    let url = Url::parse("https://example.com/cafe").unwrap();
    let doc = extract_document_bytes(
        meta_short,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(doc.title.as_deref(), Some("Café"));
    assert!(doc.content.contains("€5 “ok”"));
    assert!(!doc.content.contains('\u{FFFD}'));
}

#[test]
fn adversarial_charset_and_four_backtick_utf8_fence_boundaries() {
    use pleb::extract::markdown::open_fence_at;

    // Odd-byte UTF-16LE/BE payloads after BOM emit U+FFFD cleanly without panicking.
    let odd_le = decode_text_bytes(b"\xFF\xFEa\x00\x42", None);
    assert_eq!(odd_le, "a\u{FFFD}");
    let odd_be = decode_text_bytes(b"\xFE\xFF\x00a\x42", None);
    assert_eq!(odd_be, "a\u{FFFD}");

    // Content-Type charset parameter with surrounding spaces, quotes, and prior params.
    let spaced_ct = decode_text_bytes(
        b"<p>Caf\xe9 \x97 \x93ok\x94</p>",
        Some("text/html; version=1; charset = \"Windows-1252\""),
    );
    assert_eq!(spaced_ct, "<p>Café — “ok”</p>");

    // Unclosed HTML comment before <meta> must not panic or hang.
    let unclosed_comment = decode_text_bytes(b"<!-- unclosed comment \xe9", Some("text/html"));
    assert!(unclosed_comment.contains('\u{FFFD}'));

    // 4-backtick fence starting at byte 0 with multibyte UTF-8 characters: exhaustive sweep.
    let md = "````rust\nlet price = \"€12 — café 🚀\";\nprintln!(\"{price}\");\n````\n";
    for max_bytes in 0..=md.len() {
        let (out, truncated) = truncate_markdown(md, max_bytes);
        assert!(
            out.len() <= max_bytes,
            "max_bytes={max_bytes}: out.len()={} exceeded budget",
            out.len()
        );
        assert_eq!(truncated, max_bytes < md.len());
        assert!(
            open_fence_at(&out, out.len()).is_none(),
            "max_bytes={max_bytes}: unclosed 4-backtick fence in {out:?}"
        );
    }
}

#[test]
fn node_metrics_scales_linearly_with_dom_size() {
    let build_doc = |count: usize| -> String {
        let mut html = String::from("<html><body><main>");
        for i in 0..count {
            html.push_str(&format!("<p><a href=\"/p/{i}\">item {i}</a> text</p>"));
        }
        html.push_str("</main></body></html>");
        html
    };

    let small = ParsedHtml::parse(&build_doc(250));
    let (_, visits_small) = small.compute_node_metrics();

    let large = ParsedHtml::parse(&build_doc(2_500));
    let (_, visits_large) = large.compute_node_metrics();

    let ratio = visits_large as f64 / visits_small.max(1) as f64;
    assert!(
        ratio <= 12.0,
        "expected O(N) scaling (ratio <= 12.0), got {ratio:.2} ({visits_large} / {visits_small})"
    );
}

#[test]
fn wave1_extraction_preserves_data_tables_prose_links_svg_diagrams_code_pipes_and_title_dedup() {
    let html = r##"<!DOCTYPE html>
<html>
<head><title>Quickstart | Acme Docs</title></head>
<body>
  <main>
    <h1>Quickstart</h1>
    <p>Learn <a href="#csharp">C#</a> and inspect the architecture:</p>
    <svg aria-label="Request Pipeline"><path d="M0 0 L10 10"/></svg>
    <button><svg aria-label="Ignored Icon"><path d="M0 0"/></svg>Click</button>
    <details><summary>More info</summary><p>Hidden detail text.</p></details>
    <table>
      <tr><th>Line</th><th>Code</th></tr>
      <tr><td>1</td><td><code>a | b</code></td></tr>
      <tr><td>2</td><td><code>c | d</code></td></tr>
      <tr><td>3</td><td><code>e | f</code></td></tr>
    </table>
  </main>
</body>
</html>"##;

    let url = Url::parse("https://docs.example.com/quickstart").unwrap();
    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();

    // Title prefix deduplication: only one `# Quickstart`, no `# Quickstart | Acme Docs`.
    assert!(!doc.content.contains("# Quickstart | Acme Docs"));
    assert_eq!(doc.content.matches("# Quickstart").count(), 1);

    // Prose `[C#](#csharp)` link is NOT stripped.
    assert!(doc.content.contains("[C#](#csharp)"));

    // Labeled SVG outside interactive controls becomes `[Diagram: Request Pipeline]`.
    assert!(doc.content.contains("[Diagram: Request Pipeline]"));
    assert!(!doc.content.contains("[Diagram: Ignored Icon]"));

    // 2-column data table WITH `<th>` stays a Markdown table (not unwrapped as code gutter).
    assert!(doc.content.contains("| Line | Code |"));
    assert!(doc.content.contains("| 1 |"));
    assert!(!doc.content.contains("```"));

    // `split_table_cells` ignores `|` inside inline backtick code spans during compaction.
    let raw_pipe_table = "| Col A      | Col B          |\n| ---------- | -------------- |\n| 1          | `a | b`        |";
    assert_eq!(
        compact_markdown(raw_pipe_table),
        "| Col A | Col B |\n| --- | --- |\n| 1 | `a | b` |"
    );

    // `<details>` / `<summary>` emit block breaks in plain text mode.
    let txt = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            format: OutputFormat::Text,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(txt.content.contains("More info\nHidden detail text."));
    assert!(txt.content.contains("[Diagram: Request Pipeline]"));
}

#[test]
fn adversarial_wave1_heading_link_code_span_and_thead_table_false_positives() {
    let html = r##"<!DOCTYPE html>
<html>
<head><title>Adversarial False Positives</title></head>
<body>
  <main>
    <h1>Adversarial False Positives</h1>
    <h2 id="csharp">Using <a href="#csharp">C#</a> Interop <a class="headerlink" href="#csharp">#</a></h2>
    <p>Syntax spans containing the word Copy inside code blocks must survive:</p>
    <pre><button type="button">Copy</button><code class="language-rust">let action = <span class="tok-str">"Copy"</span>;</code></pre>
    <table>
      <thead><tr><th>Step</th><th>Snippet</th></tr></thead>
      <tbody>
        <tr><td>1</td><td><code>cargo check</code></td></tr>
        <tr><td>2</td><td><code>cargo test</code></td></tr>
        <tr><td>3</td><td><code>cargo clippy</code></td></tr>
        <tr><td>4</td><td><code>cargo fmt --check</code></td></tr>
      </tbody>
    </table>
  </main>
</body>
</html>"##;

    let url = Url::parse("https://docs.example.com/adversarial").unwrap();
    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();

    // Meaningful `[C#](#csharp)` link inside `<h2>` survives while trailing `#` permalink is stripped.
    assert!(
        doc.content.contains("[C#](#csharp)"),
        "meaningful C# link inside heading must survive: {}",
        doc.content
    );
    assert!(
        !doc.content.contains("[#](#csharp)"),
        "trailing permalink # should be stripped: {}",
        doc.content
    );

    // Syntax `<span>` literal `"Copy"` survives inside `<pre><code>` while `<button>Copy</button>` is stripped.
    assert!(
        doc.content.contains("let action = \"Copy\";"),
        "syntax span inside <pre><code> must survive: {}",
        doc.content
    );

    // 4-row 2-column table with `<thead>`/`<th>` stays a Markdown table.
    assert!(doc.content.contains("| Step | Snippet |"));
    assert!(doc.content.contains("| 4 | `cargo fmt --check` |"));
}

#[test]
fn html_markdown_alternate_link_discovery_and_ssrf_guard() {
    let page = Url::parse("https://docs.example.com/guide/intro").unwrap();

    // Standard relative alternate markdown link.
    let html_rel = r#"<html><head>
        <link rel="Alternate" type="text/markdown; charset=utf-8" href="./intro.md">
    </head><body><p>Hello</p></body></html>"#;
    assert_eq!(
        ParsedHtml::parse(html_rel)
            .markdown_alternate_url(&page)
            .map(|u| u.to_string())
            .as_deref(),
        Some("https://docs.example.com/guide/intro.md")
    );

    // Same registrable parent domain (subdomain sibling) is allowed.
    let html_sub = r#"<html><head>
        <link rel="alternate" type="text/x-markdown" href="https://raw.example.com/guide/intro.md">
    </head><body></body></html>"#;
    assert_eq!(
        ParsedHtml::parse(html_sub)
            .markdown_alternate_url(&page)
            .map(|u| u.to_string())
            .as_deref(),
        Some("https://raw.example.com/guide/intro.md")
    );

    // Multi-part ccTLD registrable domain check (`co.uk`).
    let uk_page = Url::parse("https://docs.acme.co.uk/api").unwrap();
    let uk_same = r#"<html><head><link rel="alternate" type="text/markdown" href="https://raw.acme.co.uk/api.md"></head></html>"#;
    let uk_other = r#"<html><head><link rel="alternate" type="text/markdown" href="https://raw.evil.co.uk/api.md"></head></html>"#;
    assert!(ParsedHtml::parse(uk_same)
        .markdown_alternate_url(&uk_page)
        .is_some());
    assert!(ParsedHtml::parse(uk_other)
        .markdown_alternate_url(&uk_page)
        .is_none());

    // Blocked targets: third-party host, HTTPS->HTTP downgrade, self-link, loopback/private IPs, non-HTTP scheme.
    for blocked_href in [
        "https://evil.com/intro.md",
        "https://example.com.evil.com/intro.md",
        "http://docs.example.com/guide/intro.md",
        "https://docs.example.com/guide/intro",
        "https://localhost/intro.md",
        "https://127.0.0.1/intro.md",
        "https://[::1]/intro.md",
        "https://10.0.0.1/intro.md",
        "https://172.16.0.5/intro.md",
        "https://192.168.1.10/intro.md",
        "https://169.254.169.254/latest/meta-data/",
        "file:///etc/passwd",
        "javascript:alert(1)",
    ] {
        let html = format!(
            r#"<html><head><link rel="alternate" type="text/markdown" href="{blocked_href}"></head><body></body></html>"#
        );
        assert!(
            ParsedHtml::parse(&html)
                .markdown_alternate_url(&page)
                .is_none(),
            "expected {blocked_href} to be rejected"
        );
    }

    // Loopback page URL allows same-origin loopback alternate link.
    let loopback_page = Url::parse("http://127.0.0.1:8080/docs").unwrap();
    let html_loopback =
        r#"<html><head><link rel="alternate" type="text/markdown" href="/docs.md"></head></html>"#;
    assert_eq!(
        ParsedHtml::parse(html_loopback)
            .markdown_alternate_url(&loopback_page)
            .map(|u| u.to_string())
            .as_deref(),
        Some("http://127.0.0.1:8080/docs.md")
    );

    // `<link>` inside `<body>` is ignored.
    let html_body_link = r#"<html><head></head><body><link rel="alternate" type="text/markdown" href="/body.md"></body></html>"#;
    assert!(ParsedHtml::parse(html_body_link)
        .markdown_alternate_url(&page)
        .is_none());
}

#[test]
fn native_markdown_frontmatter_horizontal_rules_links_and_truncation() {
    let url = Url::parse("https://docs.example.com/guides/start.md").unwrap();
    let md = "---\r\ntitle: \"Getting Started\"\r\ndescription: Quick guide\r\n---\r\n\r\nSee [Install](./install.md?utm_source=nav&tab=1) and ![Arch](/img/arch.png?fbclid=9).\r\n\r\nInline code `[keep](./raw.md)` and `![keep](/raw.png)` stay untouched.\r\n\r\n```rust\n// [code](./ignored.md) and # Not Title\nlet x = 1;\n```\n\n---\n\nFooter section.\n";

    // Clean mode: strips frontmatter, extracts title, injects `# Getting Started`, resolves links/images.
    let clean =
        extract_document(md, &url, Some("text/markdown"), &ExtractOptions::default()).unwrap();
    assert_eq!(clean.title.as_deref(), Some("Getting Started"));
    assert!(clean.content.starts_with("# Getting Started\n\n"));
    assert!(!clean.content.contains("description: Quick guide"));
    assert!(clean
        .content
        .contains("[Install](https://docs.example.com/guides/install.md?tab=1)"));
    assert!(clean
        .content
        .contains("![Arch](https://docs.example.com/img/arch.png)"));
    assert!(clean.content.contains("`[keep](./raw.md)`"));
    assert!(clean.content.contains("// [code](./ignored.md)"));
    assert!(clean.content.contains("\n---\n\nFooter section."));

    // Full mode: preserves YAML frontmatter.
    let full = extract_document(
        md,
        &url,
        Some("text/x-markdown; charset=utf-8"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(full.title.as_deref(), Some("Getting Started"));
    assert!(full
        .content
        .starts_with("---\r\ntitle: \"Getting Started\""));
    assert!(full.content.contains("description: Quick guide"));

    // `--no-images` and `--no-links` in native Markdown.
    let stripped = extract_document(
        md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            include_images: false,
            include_links: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(stripped.content.contains("See Install and ."));
    assert!(!stripped.content.contains("install.md"));
    assert!(!stripped.content.contains("arch.png"));

    // HTML output format keeps native Markdown verbatim.
    let as_html = extract_document(
        md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            format: OutputFormat::Html,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(as_html.content, md);

    // Text output format strips Markdown syntax cleanly.
    let as_text = extract_document(
        md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            format: OutputFormat::Text,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(as_text.title.as_deref(), Some("Getting Started"));
    assert!(as_text.content.contains("See Install and Arch."));
    assert!(!as_text.content.contains("```rust"));

    // Mid-document `---` horizontal rules are NEVER mistaken for frontmatter; fallback title skips code fences.
    let hr_md = "```sh\n# Shell Comment\n```\n\n# Real Heading\n\n---\n\nBody paragraph.\n\n---\n";
    let hr_doc = extract_document(
        hr_md,
        &url,
        Some("text/markdown"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(hr_doc.title.as_deref(), Some("Real Heading"));
    assert!(hr_doc.content.contains("# Shell Comment"));
    assert!(hr_doc.content.contains("Body paragraph."));

    // Fence-safe truncation under `--max-bytes`.
    let trunc = extract_document(
        md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            max_bytes: Some(260),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(trunc.truncated);
    assert!(trunc.content.len() <= 260);
    assert!(open_fence_at(&trunc.content, trunc.content.len()).is_none());
}

#[test]
fn wrap_raw_code_document_escapes_backtick_fences_and_handles_formats() {
    let code_with_ticks = "let doc = \"```rust\\nfn hi() {}\\n```\";\n";
    let md_doc = wrap_raw_code_document(
        "example.rs",
        code_with_ticks,
        Some("rust"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(md_doc.title.as_deref(), Some("example.rs"));
    assert!(md_doc.content.starts_with("# example.rs\n\n````rust\n"));
    assert!(md_doc.content.ends_with("\n````"));
    assert!(open_fence_at(&md_doc.content, md_doc.content.len()).is_none());

    // Truncated markdown code fence remains balanced.
    let trunc_md = wrap_raw_code_document(
        "example.rs",
        code_with_ticks,
        Some("rust"),
        &ExtractOptions {
            max_bytes: Some(50),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(trunc_md.truncated);
    assert!(trunc_md.content.len() <= 50);
    assert!(open_fence_at(&trunc_md.content, trunc_md.content.len()).is_none());

    // Text format returns raw code verbatim.
    let txt_doc = wrap_raw_code_document(
        "example.rs",
        code_with_ticks,
        Some("rust"),
        &ExtractOptions {
            format: OutputFormat::Text,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(txt_doc.title.as_deref(), Some("example.rs"));
    assert_eq!(txt_doc.content, code_with_ticks);
}

#[test]
fn feed_extraction_handles_rss_atom_json_feed_and_full_passthrough() {
    let url = Url::parse("https://blog.example.com/feed.xml").unwrap();

    // RSS 2.0 via `application/xml` with BOM, XML decl, and comment before `<rss>`.
    let rss = "\u{FEFF}<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- feed -->\n<rss version=\"2.0\" xmlns:content=\"http://purl.org/rss/1.0/modules/content/\">\
        <channel>\
          <title>Acme &amp; Co Blog</title>\
          <description>Release notes</description>\
          <item>\
            <title>Release 1.0</title>\
            <link>/posts/v1?utm_source=rss&amp;id=7</link>\
            <pubDate>Thu, 26 Nov 2026 10:00:00 GMT</pubDate>\
            <description><![CDATA[<p>Short summary</p>]]></description>\
            <content:encoded><![CDATA[<p>Full <strong>HTML</strong> with <a href=\"/changelog?fbclid=1\">changelog</a> and <img src=\"/pic.png\" alt=\"Pic\"></p>]]></content:encoded>\
          </item>\
        </channel>\
      </rss>";

    let rss_clean = extract_document(
        rss,
        &url,
        Some("application/xml"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(rss_clean.title.as_deref(), Some("Acme & Co Blog"));
    assert!(rss_clean.content.contains("# Acme & Co Blog"));
    assert!(rss_clean
        .content
        .contains("## [Release 1.0](https://blog.example.com/posts/v1?id=7)"));
    assert!(rss_clean
        .content
        .contains("*Thu, 26 Nov 2026 10:00:00 GMT*"));
    assert!(rss_clean
        .content
        .contains("[changelog](https://blog.example.com/changelog)"));
    assert!(rss_clean
        .content
        .contains("![Pic](https://blog.example.com/pic.png)"));

    // RSS Full mode preserves raw XML verbatim.
    let rss_full = extract_document(
        rss,
        &url,
        Some("application/rss+xml"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rss_full.content, rss);

    // Atom 1.0 via `application/atom+xml`.
    let atom = r#"<?xml version="1.0" encoding="utf-8"?>
      <feed xmlns="http://www.w3.org/2005/Atom">
        <title>Rust Releases</title>
        <subtitle>Official updates</subtitle>
        <entry>
          <title>Rust 1.90</title>
          <link rel="self" href="https://blog.example.com/self" />
          <link rel="alternate" href="/rust-1-90?utm_medium=feed" />
          <published>2026-11-26T00:00:00Z</published>
          <summary type="html">&lt;p&gt;Faster &lt;em&gt;builds&lt;/em&gt;.&lt;/p&gt;</summary>
        </entry>
      </feed>"#;
    let atom_doc = extract_document(
        atom,
        &url,
        Some("application/atom+xml"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(atom_doc.title.as_deref(), Some("Rust Releases"));
    assert!(atom_doc
        .content
        .contains("## [Rust 1.90](https://blog.example.com/rust-1-90)"));
    assert!(atom_doc.content.contains("*2026-11-26T00:00:00Z*"));
    assert!(atom_doc.content.contains("Faster *builds*."));

    // JSON Feed 1.1 with `--no-links` and `--no-images`.
    let json_feed = r#"{
        "version": "https://jsonfeed.org/version/1.1",
        "title": "JSON News",
        "items": [
            {
                "id": "1",
                "title": "Hello JSON Feed",
                "url": "/news/1?utm_campaign=launch",
                "date_published": "2026-11-26T12:00:00Z",
                "content_html": "<p>Read <a href=\"/more\">more</a><img src=\"/hero.png\" alt=\"Hero\"></p>"
            }
        ]
    }"#;
    let jf_doc = extract_document(
        json_feed,
        &url,
        Some("application/feed+json"),
        &ExtractOptions {
            include_links: false,
            include_images: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(jf_doc.title.as_deref(), Some("JSON News"));
    assert!(jf_doc.content.contains("# JSON News"));
    assert!(jf_doc.content.contains("## Hello JSON Feed"));
    assert!(!jf_doc.content.contains("blog.example.com/news/1"));
    assert!(!jf_doc.content.contains("hero.png"));
    assert!(jf_doc.content.contains("Read more"));

    // Non-feed XML still passes through verbatim.
    let plain_xml = "<?xml version=\"1.0\"?><catalog><item>A</item></catalog>";
    let xml_doc = extract_document(
        plain_xml,
        &url,
        Some("application/xml"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(xml_doc.content, plain_xml);
}

#[test]
fn feed_prefers_concise_summary_with_content_fallback_in_atom_and_json_feed() {
    let url = Url::parse("https://digest.example.org/feed").unwrap();

    let atom = r#"<?xml version="1.0" encoding="utf-8"?>
      <feed xmlns="http://www.w3.org/2005/Atom">
        <title>Digest Feed</title>
        <entry>
          <title>Summary Wins</title>
          <link rel="alternate" href="/posts/one" />
          <summary type="text">Concise summary line.</summary>
          <content type="html">&lt;p&gt;LONG-ATOM-BODY-OMITTED-IN-CLEAN&lt;/p&gt;</content>
        </entry>
        <entry>
          <title>Empty Summary Falls Back</title>
          <link rel="alternate" href="/posts/two" />
          <summary type="text">   </summary>
          <content type="html">&lt;p&gt;Fallback atom content.&lt;/p&gt;</content>
        </entry>
        <entry>
          <title>Content Only</title>
          <link rel="alternate" href="/posts/three" />
          <content type="text">Direct atom content.</content>
        </entry>
      </feed>"#;

    let atom_clean = extract_document(
        atom,
        &url,
        Some("application/atom+xml"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(atom_clean.content.contains("Concise summary line."));
    assert!(!atom_clean
        .content
        .contains("LONG-ATOM-BODY-OMITTED-IN-CLEAN"));
    assert!(atom_clean.content.contains("Fallback atom content."));
    assert!(atom_clean.content.contains("Direct atom content."));

    let atom_full = extract_document(
        atom,
        &url,
        Some("application/atom+xml"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(atom_full
        .content
        .contains("LONG-ATOM-BODY-OMITTED-IN-CLEAN"));

    let json_feed = r#"{
        "version": "https://jsonfeed.org/version/1.1",
        "title": "JSON Digest",
        "items": [
            {
                "id": "1",
                "title": "Summary Wins",
                "url": "/j/1",
                "summary": "Brief JSON summary.",
                "content_html": "<p>LONG-JSON-BODY-OMITTED-IN-CLEAN</p>"
            },
            {
                "id": "2",
                "title": "Empty Summary Falls Back",
                "url": "/j/2",
                "summary": "   ",
                "content_html": "<p>Fallback JSON HTML.</p>"
            },
            {
                "id": "3",
                "title": "Text Fallback",
                "url": "/j/3",
                "content_text": "Plain JSON text."
            }
        ]
    }"#;
    let jf_clean = extract_document(
        json_feed,
        &url,
        Some("application/feed+json"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(jf_clean.content.contains("Brief JSON summary."));
    assert!(!jf_clean.content.contains("LONG-JSON-BODY-OMITTED-IN-CLEAN"));
    assert!(jf_clean.content.contains("Fallback JSON HTML."));
    assert!(jf_clean.content.contains("Plain JSON text."));
}

#[test]
fn adversarial_m3_base_hijack_unclosed_frontmatter_five_tick_fence_and_feed_cap() {
    let page = Url::parse("https://docs.example.com/guide").unwrap();

    // 1. `<base href="https://evil.com/">` cannot hijack relative `<link rel="alternate" type="text/markdown">`
    //    past the same-origin / registrable-domain SSRF guard.
    let hijack_html = r#"<html><head>
        <base href="https://evil.com/">
        <link rel="alternate" type="text/markdown" href="/secret.md">
    </head><body><p>Body</p></body></html>"#;
    assert!(
        ParsedHtml::parse(hijack_html)
            .markdown_alternate_url(&page)
            .is_none(),
        "<base> redirect to third-party host must be rejected by markdown_alternate_url"
    );

    // 2. Leading `---` without a closing delimiter must NOT swallow the document as YAML frontmatter.
    let unclosed_hr = "---\n\n# Real Title\n\nUnclosed horizontal rule prose survives.\n";
    let md_doc = extract_document(
        unclosed_hr,
        &page,
        Some("text/markdown"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(
        md_doc
            .content
            .contains("Unclosed horizontal rule prose survives."),
        "unclosed leading --- swallowed document body: {}",
        md_doc.content
    );

    // 3. Raw code containing 4-backtick fences must be wrapped in a 5-backtick outer fence.
    let four_tick_code = "````markdown\n# Nested\n````\n";
    let wrapped = wrap_raw_code_document(
        "nested.md",
        four_tick_code,
        Some("markdown"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(
        wrapped.content.contains("`````markdown\n"),
        "expected 5-backtick outer fence: {}",
        wrapped.content
    );
    assert!(open_fence_at(&wrapped.content, wrapped.content.len()).is_none());

    // 4. Feed extraction caps oversized feeds at <= 50 items.
    let mut big_rss = String::from(
        "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>Big Feed</title>",
    );
    for i in 1..=60 {
        big_rss.push_str(&format!(
            "<item><title>Entry {i}</title><link>https://docs.example.com/e/{i}</link><description>Item {i}</description></item>"
        ));
    }
    big_rss.push_str("</channel></rss>");
    let big_doc = extract_document(
        &big_rss,
        &page,
        Some("application/rss+xml"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(big_doc.content.contains("Entry 1"));
    assert!(big_doc.content.contains("Entry 50"));
    assert!(
        !big_doc.content.contains("Entry 55"),
        "feed should cap items at <= 50"
    );
}

#[test]
fn inline_svg_text_rescue_handles_labeled_unlabeled_and_chrome_filtering() {
    let long_segment = "x".repeat(85);
    let html = format!(
        r#"<!DOCTYPE html>
<html>
<head><title>SVG Diagrams</title></head>
<body>
  <header>
    <h1>SVG Diagrams</h1>
    <svg aria-label="Header Logo" width="120" height="120"><text>Brand</text></svg>
  </header>
  <main>
    <svg aria-label="Write Path" width="400" height="200">
      <style>.label {{ fill: black; }}</style>
      <defs><text>Hidden Def</text></defs>
      <desc>Ignored Desc</desc>
      <text>Client</text>
      <text>→</text>
      <text>Sequencer</text>
      <text>Client</text>
      <foreignObject><div><span>WAL Storage</span></div></foreignObject>
      <text>{long_segment}</text>
    </svg>

    <svg width="500" height="240">
      <text>Ingest</text>
      <text>Index</text>
      <text>Query Engine</text>
    </svg>

    <svg width="200" height="100">
      <text>Too</text>
      <text>Few</text>
    </svg>

    <svg aria-label="Tiny Icon" width="16px" height="16px"><text>Should Skip</text></svg>
    <svg class="octicon octicon-mark-github" width="128" height="128" aria-label="GitHub Mark"><text>Octicon</text></svg>
    <svg class="lucide lucide-arrow" width="128" height="128" aria-label="Lucide"><text>Arrow</text></svg>
    <svg class="fa-solid fa-star" width="128" height="128" aria-label="Star"><text>Star</text></svg>
    <div role="button"><svg aria-label="Role Button Svg" width="128" height="128"><text>Click</text></svg></div>
    <a href="/home"><svg aria-label="Link Svg" width="128" height="128"><text>Home</text></svg>Home</a>
  </main>
</body>
</html>"#
    );

    let url = Url::parse("https://docs.example.com/svg").unwrap();
    let md = extract_document(&html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    let txt = extract_document(
        &html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            format: OutputFormat::Text,
            ..Default::default()
        },
    )
    .unwrap();

    for out in [&md.content, &txt.content] {
        assert!(
            out.contains("[Diagram: Write Path — Client, Sequencer, WAL Storage]"),
            "missing labeled SVG with rescued segments in:\n{out}"
        );
        assert!(
            out.contains("[Diagram: Ingest, Index, Query Engine]"),
            "missing unlabeled >=3-node SVG rescue in:\n{out}"
        );
        assert!(!out.contains("Hidden Def"));
        assert!(!out.contains("Ignored Desc"));
        assert!(!out.contains(&long_segment));
        assert!(!out.contains("Too, Few"));
        assert!(!out.contains("Tiny Icon"));
        assert!(!out.contains("GitHub Mark"));
        assert!(!out.contains("Lucide"));
        assert!(!out.contains("Star"));
        assert!(!out.contains("Role Button Svg"));
        assert!(!out.contains("Link Svg"));
        assert!(!out.contains("Header Logo"));
    }
}

#[test]
fn resource_descriptor_salience_indexing_and_manifest_formatting() {
    let html = r#"<!DOCTYPE html>
<html>
<head><title>System Design</title></head>
<body>
  <main>
    <h1>System Design</h1>
    <h2>Architecture</h2>
    <figure>
      <picture>
        <source srcset="/img/cluster-topology.webp?utm_source=x 1200w, /img/cluster-small.webp 400w">
        <img src="/img/cluster-fallback.png" width="1200" height="600" alt="Fallback">
      </picture>
      <figcaption>Cluster Raft Topology | v2</figcaption>
    </figure>

    <img src="/img/banner-photo.jpg" alt="Detailed server rack installation photo in datacenter">
    <img src="/img/decorative.png" alt="short">
    <img src="/img/config.png" alt="cfg">
    <img src="/img/tiny.png" width="48" height="48" alt="Tiny icon diagram">
    <img src="/img/pres.png" role="presentation" width="600" height="400" alt="Presentation diagram">
    <img src="https://img.shields.io/badge/build-passing-green.svg" width="320" height="180" alt="Build diagram">
    <img src="/img/user-avatar.png" width="320" height="200" alt="User avatar diagram">
    <img src="/favicon.ico" width="320" height="200" alt="Site icon diagram">
    <img src="data:image/png;base64,AAAA" width="400" height="300" alt="Inline diagram">

    <h2>Walkthrough Video</h2>
    <video controls src="/media/demo.mp4">
      <track kind="captions" srclang="en" label="English CC" src="/media/demo.vtt?fbclid=123">
      <track kind="subtitles" srclang="es" src="/media/demo.srt">
      <track kind="chapters" src="/media/chapters.txt">
    </video>

    <h2>Specs &amp; Data</h2>
    <p>Download the <a href="/specs/protocol.pdf?utm_medium=doc">Protocol RFC</a>,
       <a href="/specs/protocol.pdf">Duplicate RFC</a>,
       <a href="/data/benchmarks.csv">Benchmark Results</a>,
       <a href="/api/openapi.yaml">OpenAPI Spec</a>,
       <a href="/llms.txt">LLMs Index</a>, and
       <a href="/about">About Page</a>.</p>
  </main>
</body>
</html>"#;

    let url = Url::parse("https://docs.example.com/design").unwrap();
    let md_doc =
        extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    let txt_doc = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            format: OutputFormat::Text,
            ..Default::default()
        },
    )
    .unwrap();
    let html_doc = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            format: OutputFormat::Html,
            ..Default::default()
        },
    )
    .unwrap();

    // All three output formats populate identical resources.
    assert_eq!(md_doc.resources, txt_doc.resources);
    assert_eq!(md_doc.resources, html_doc.resources);

    // `<track>` must not leak junk into Markdown output.
    assert!(!md_doc.content.contains("demo.vtt"));
    assert!(!md_doc.content.contains("<track"));

    let res = &md_doc.resources;
    assert_eq!(res.len(), 8, "unexpected resources: {res:#?}");
    for item in res {
        assert_eq!(item.identifier, resource_identifier(&item.url));
        assert!(item.identifier.starts_with("r_") && item.identifier.len() == 10);
    }

    // figure picture diagram
    assert_eq!(res[0].kind, ResourceKind::Diagram);
    assert_eq!(res[0].salience, ResourceSalience::High);
    assert_eq!(
        res[0].url,
        "https://docs.example.com/img/cluster-topology.webp"
    );
    assert_eq!(res[0].section_heading.as_deref(), Some("Architecture"));
    assert_eq!(res[0].label.as_deref(), Some("Cluster Raft Topology | v2"));
    assert_eq!(res[0].dimensions, Some((1200, 600)));

    // descriptive prose image (Medium)
    assert_eq!(res[1].kind, ResourceKind::Image);
    assert_eq!(res[1].salience, ResourceSalience::Medium);
    assert_eq!(res[1].url, "https://docs.example.com/img/banner-photo.jpg");

    // video tracks
    assert_eq!(res[2].kind, ResourceKind::Transcript);
    assert_eq!(res[2].salience, ResourceSalience::High);
    assert_eq!(res[2].url, "https://docs.example.com/media/demo.vtt");
    assert_eq!(res[2].label.as_deref(), Some("English CC"));
    assert_eq!(res[2].mime_hint.as_deref(), Some("text/vtt"));
    assert_eq!(res[2].section_heading.as_deref(), Some("Walkthrough Video"));

    assert_eq!(res[3].kind, ResourceKind::Transcript);
    assert_eq!(res[3].url, "https://docs.example.com/media/demo.srt");
    assert_eq!(res[3].label.as_deref(), Some("es"));
    assert_eq!(res[3].mime_hint.as_deref(), Some("application/x-subrip"));

    // PDF, CSV, OpenAPI YAML, llms.txt (deduplicated protocol.pdf)
    assert_eq!(res[4].kind, ResourceKind::Document);
    assert_eq!(res[4].url, "https://docs.example.com/specs/protocol.pdf");
    assert_eq!(res[4].mime_hint.as_deref(), Some("application/pdf"));
    assert_eq!(res[4].section_heading.as_deref(), Some("Specs & Data"));

    assert_eq!(res[5].kind, ResourceKind::Dataset);
    assert_eq!(res[5].url, "https://docs.example.com/data/benchmarks.csv");

    assert_eq!(res[6].kind, ResourceKind::Schema);
    assert_eq!(res[6].url, "https://docs.example.com/api/openapi.yaml");

    assert_eq!(res[7].kind, ResourceKind::Schema);
    assert_eq!(res[7].url, "https://docs.example.com/llms.txt");

    // Manifest formatting
    assert_eq!(format_resource_manifest_markdown(&[]), "");
    let manifest = format_resource_manifest_markdown(res);
    assert!(manifest.starts_with(
        "## Linked Resources\n\n| ID | Kind | Salience | Section | Dimensions | Label | URL |\n"
    ));
    assert!(manifest.contains(&format!(
        "| {} | diagram | high | Architecture | 1200x600 | Cluster Raft Topology \\| v2 | https://docs.example.com/img/cluster-topology.webp |",
        res[0].identifier
    )));
    assert!(manifest.contains(&format!(
        "| {} | document | high | Specs & Data | - | Protocol RFC | https://docs.example.com/specs/protocol.pdf |",
        res[4].identifier
    )));
}

#[test]
fn resource_identifiers_stay_stable_across_reordering_and_filter_avatar_noise() {
    let url = Url::parse("https://feed.example.com/r/rust").unwrap();
    let html_order_a = r#"<!doctype html><html><body><main>
        <h1>r/rust</h1>
        <img src="https://styles.redditmedia.com/t5_1/styles/profileIcon_abc.webp" alt="Profile badge">
        <img src="https://styles.redditmedia.com/t5_2/styles/communityIcon_xyz.png" alt="Community icon long label">
        <img src="https://styles.redditmedia.com/t5_3/styles/userIcon_def.png" alt="Moderator user icon">
        <img src="https://cdn.example.com/u/custom.jpg" alt="u/alice_developer avatar">
        <figure><img src="/img/arch-diagram.png" alt="System diagram"><figcaption>System diagram</figcaption></figure>
        <a href="/specs/protocol.pdf">Protocol PDF</a>
    </main></body></html>"#;
    let html_order_b = r#"<!doctype html><html><body><main>
        <h1>r/rust</h1>
        <a href="/specs/new-other.pdf">Inserted Newer Post PDF</a>
        <a href="/specs/protocol.pdf">Protocol PDF</a>
        <figure><img src="/img/arch-diagram.png" alt="System diagram"><figcaption>System diagram</figcaption></figure>
    </main></body></html>"#;

    let doc_a = extract_document(
        html_order_a,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    let doc_b = extract_document(
        html_order_b,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();

    assert_eq!(
        doc_a.resources.len(),
        2,
        "avatars/icons must be excluded: {:#?}",
        doc_a.resources
    );
    let diag_a = doc_a
        .resources
        .iter()
        .find(|r| r.url.ends_with("/arch-diagram.png"))
        .unwrap();
    let pdf_a = doc_a
        .resources
        .iter()
        .find(|r| r.url.ends_with("/protocol.pdf"))
        .unwrap();
    let diag_b = doc_b
        .resources
        .iter()
        .find(|r| r.url.ends_with("/arch-diagram.png"))
        .unwrap();
    let pdf_b = doc_b
        .resources
        .iter()
        .find(|r| r.url.ends_with("/protocol.pdf"))
        .unwrap();

    assert_eq!(diag_a.identifier, diag_b.identifier);
    assert_eq!(pdf_a.identifier, pdf_b.identifier);
    assert_eq!(diag_a.identifier, resource_identifier(&diag_a.url));
}

#[test]
fn transcript_extraction_handles_webvtt_srt_speakers_rolling_captions_and_passthrough() {
    let url = Url::parse("https://media.example.com/talk.vtt").unwrap();
    let vtt = "\u{FEFF}WEBVTT - Keynote Talk\nKind: captions\nLanguage: en\n\n\
STYLE\n::cue { color: white; }\n\n\
NOTE This is a comment block\nspanning two lines.\n\n\
REGION\nid:top\n\n\
intro-1\n\
00:00:01.000 --> 00:00:03.000 align:start\n\
<v Alice>Welcome &amp; <i>hello</i> <00:00:02.000><c.highlight>everyone</c>!\n\n\
00:00:03.000 --> 00:00:05.000\n\
<v Alice>Welcome &amp; hello everyone!\n\n\
00:00:05.000 --> 00:00:08.000\n\
<v Alice>It&#39;s &quot;great&quot;&nbsp;to be here.\n\n\
00:00:08.000 --> 00:00:11.000\n\
<v.loud Bob>Thanks &lt;Alice&gt;!</v>\n";

    // Markdown Clean mode (sniffed via BOM + WEBVTT even with None MIME)
    let md = extract_document(vtt, &url, None, &ExtractOptions::default()).unwrap();
    assert_eq!(
        md.content,
        "[00:01] **[Alice]:** Welcome & hello everyone!\nIt's \"great\" to be here.\n[00:08] **[Bob]:** Thanks <Alice>!"
    );

    // Text Clean mode
    let txt = extract_document(
        vtt,
        &url,
        Some("text/vtt; charset=utf-8"),
        &ExtractOptions {
            format: OutputFormat::Text,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        txt.content,
        "[00:01] [Alice]: Welcome & hello everyone!\nIt's \"great\" to be here.\n[00:08] [Bob]: Thanks <Alice>!"
    );

    // Full mode and Html format preserve verbatim passthrough
    let full = extract_document(
        vtt,
        &url,
        Some("text/vtt"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(full.content, vtt);

    let as_html = extract_document(
        vtt,
        &url,
        Some("text/vtt"),
        &ExtractOptions {
            format: OutputFormat::Html,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(as_html.content, vtt);

    // SubRip (.srt) extraction
    let srt = "1\r\n00:00:01,000 --> 00:00:02,500\r\n<b>First</b> line\r\n\r\n\
2\r\n00:00:02,500 --> 00:00:04,000\r\nFirst line\r\n\r\n\
3\r\n00:00:04,000 --> 00:00:06,000\r\nSecond &amp; final line\r\n";
    let srt_doc = extract_document(
        srt,
        &url,
        Some("application/x-subrip"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(srt_doc.content, "[00:01] First line\nSecond & final line");
}

#[test]
fn adversarial_m4_svg_cap_non_http_resources_and_vtt_angle_brackets() {
    let url = Url::parse("https://docs.example.com/spec").unwrap();

    // 1. Inline SVG with 40 distinct text nodes caps at 32 segments, ignores <script>, and drops width=63.
    let mut nodes_40 = String::new();
    for i in 1..=40 {
        nodes_40.push_str(&format!("<text>Node{i}</text>"));
    }
    let svg_html = format!(
        r#"<!DOCTYPE html><html><head><title>Cap</title></head><body><main>
        <svg aria-label="Large Graph" width="800" height="400"><script>alert(1)</script>{nodes_40}</svg>
        <svg aria-label="Too Narrow" width="63" height="200"><text>NarrowA</text><text>NarrowB</text><text>NarrowC</text></svg>
        <img src="javascript:alert(1)" width="600" height="400" alt="Evil diagram">
        <img src="/img/borderline.png" width="99" height="80" alt="Borderline tiny diagram">
        <a href="javascript:void(0)/evil.pdf">Bad PDF</a>
        <a href="/schemas/user.schema.json">User Schema</a>
        <a href="/data/events.jsonl">Events JSONL</a>
        <a href="/rpc/raft.proto">Raft Proto</a>
        </main></body></html>"#
    );
    let doc = extract_document(
        &svg_html,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(doc.content.contains("Node1"));
    assert!(doc.content.contains("Node32"));
    assert!(
        !doc.content.contains("Node33"),
        "SVG rescue must cap segments at 32"
    );
    assert!(!doc.content.contains("alert(1)"));
    assert!(!doc.content.contains("Too Narrow"));
    assert!(!doc.content.contains("NarrowA"));

    let urls: Vec<&str> = doc.resources.iter().map(|r| r.url.as_str()).collect();
    assert!(!urls.iter().any(|u| u.starts_with("javascript:")));
    assert!(!urls.iter().any(|u| u.contains("borderline.png")));
    assert_eq!(
        urls,
        vec![
            "https://docs.example.com/schemas/user.schema.json",
            "https://docs.example.com/data/events.jsonl",
            "https://docs.example.com/rpc/raft.proto",
        ]
    );
    assert_eq!(doc.resources[0].kind, ResourceKind::Schema);
    assert_eq!(doc.resources[1].kind, ResourceKind::Dataset);
    assert_eq!(doc.resources[2].kind, ResourceKind::Schema);

    // 2. WebVTT literal `a < b` comparison survives tag stripping; `WEBVTTX` is not sniffed as VTT.
    let vtt_math = "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nCheck x < y and y > z carefully.\n";
    let vtt_doc =
        extract_document(vtt_math, &url, Some("text/vtt"), &ExtractOptions::default()).unwrap();
    assert_eq!(vtt_doc.content, "[00:01] Check x < y and y > z carefully.");

    let not_vtt = "WEBVTTX header\n00:00:01.000 --> 00:00:02.000\nKeep raw text.";
    let plain_doc = extract_document(
        not_vtt,
        &url,
        Some("text/plain"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(plain_doc.content, not_vtt);
}

#[test]
fn adversarial_canary_inverse_false_positives_preserve_valid_content() {
    let url = Url::parse("https://docs.example.org/guide").unwrap();

    // 1. Ordinary application/json API payloads with version+items are NOT treated as JSON Feeds.
    let api_json = r#"{"version":"1.0","items":[{"id":1,"title":"Not a feed"}]}"#;
    let json_doc = extract_document(
        api_json,
        &url,
        Some("application/json"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(json_doc.content.contains("## Summary"));
    assert!(json_doc.content.contains("Format: JSON"));
    assert!(json_doc.content.contains("| 1 | Not a feed |"));
    assert!(!json_doc.content.contains("**Feed:**"));
    assert!(json_doc.title.is_none());

    // 2. Visible inline styles, normal images, KaTeX inside display:none, regular checkboxes,
    // checked checkbox popups, inline prose skip links, and deduplicated/unsafe citation_pdf_url.
    let html = r##"<!DOCTYPE html><html><head>
      <title>Inverse Guard</title>
      <meta name="citation_title" content="Paper Title">
      <meta name="citation_pdf_url" content="https://docs.example.org/files/spec.pdf">
      <meta name="citation_pdf_url" content="javascript:alert(1)">
    </head><body><main>
      <h1>Inverse Guard</h1>
      <p style="display: block; visibility: visible;">Visible styled prose stays intact.</p>
      <p>Read the <a href="#appendix">Skip to appendix</a> note inside this sentence.</p>
      <img src="/img/chart.png" width="240" height="120" alt="Latency chart">
      <span style="display: none"><math><annotation encoding="application/x-tex">E = mc^2</annotation></math></span>
      <div class="checklist"><input type="checkbox"> Plain task item stays</div>
      <div class="open-menu"><input type="checkbox" aria-haspopup="true" checked> Checked panel stays</div>
      <form><input type="checkbox" aria-haspopup="true"> Form checkbox stays</form>
      <a href="/files/spec.pdf">Spec PDF</a>
      <pre>   </pre>
    </main></body></html>"##;
    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert!(doc.content.contains("Visible styled prose stays intact."));
    assert!(doc.content.contains("Skip to appendix"));
    assert!(doc
        .content
        .contains("https://docs.example.org/img/chart.png"));
    assert!(doc.content.contains("$E = mc^2$"));
    assert!(doc.content.contains("Plain task item stays"));
    assert!(doc.content.contains("Checked panel stays"));
    assert!(doc.content.contains("Form checkbox stays"));
    assert!(
        !doc.content.contains("```"),
        "whitespace-only <pre> must not emit an empty fence"
    );

    let pdf_resources: Vec<&str> = doc
        .resources
        .iter()
        .filter(|r| r.kind == ResourceKind::Document)
        .map(|r| r.url.as_str())
        .collect();
    assert_eq!(
        pdf_resources,
        vec!["https://docs.example.org/files/spec.pdf"],
        "citation_pdf_url must deduplicate against body link and reject javascript:"
    );

    // 3. Native Markdown HTML <h1> title, Setext H2 non-promotion, prose [Note]: safety, and --no-links/--no-images ref drop.
    let md_url = Url::parse("https://raw.example.org/org/repo/main/README.md").unwrap();
    let html_h1_md = "<div align=\"center\"><h1 class=\"title\">Mesh <code>Core</code></h1></div>\n\nSection Heading\n---\n\n[Note]: this is plain prose, not a link ref.\n\nRead the [Guide].\n\n[Guide]: ./GUIDE.md\n";
    let md_doc = extract_document(
        html_h1_md,
        &md_url,
        Some("text/markdown"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(md_doc.title.as_deref(), Some("Mesh Core"));
    assert!(
        !md_doc.content.starts_with("# Mesh Core"),
        "body HTML <h1> must not synthesize a duplicate ATX heading"
    );
    assert!(md_doc
        .content
        .contains("[Note]: this is plain prose, not a link ref."));
    assert!(md_doc
        .content
        .contains("[Guide]: https://raw.example.org/org/repo/main/GUIDE.md"));

    let h2_only_md = "Subheading Only\n---\n\nBody text.\n";
    let h2_doc = extract_document(
        h2_only_md,
        &md_url,
        Some("text/markdown"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(
        h2_doc.title, None,
        "Setext H2 (---) must not become H1 title"
    );

    let no_refs = extract_document(
        html_h1_md,
        &md_url,
        Some("text/markdown"),
        &ExtractOptions {
            include_images: false,
            include_links: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!no_refs.content.contains("GUIDE.md"));

    // 4. Native Markdown --format text preserves literal brackets/identifiers and fenced code,
    // while unwrapping defined shortcut refs and stripping link-ref definitions.
    let txt_md = "Array arr[0] and [INFO] stay intact, plus `foo__bar` and [Defined].\n\n```md\n**fenced_bold** and [Keep]: ./keep.md\n```\n\n[Defined]: ./defined.md\n";
    let txt_doc = extract_document(
        txt_md,
        &md_url,
        Some("text/markdown"),
        &ExtractOptions {
            format: OutputFormat::Text,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(txt_doc
        .content
        .contains("Array arr[0] and [INFO] stay intact, plus foo__bar and Defined."));
    assert!(txt_doc
        .content
        .contains("**fenced_bold** and [Keep]: ./keep.md"));
    assert!(!txt_doc.content.contains("defined.md"));

    // 5. Native Markdown --format text HTML/MDX stripping preserves fenced HTML, autolinks,
    // generics, single-letter <T>, and unclosed tags, while stripping <script> bodies.
    let mdx_edge = concat!(
        "See <https://example.org>, Option<Card>, and generic <T> with <div unclosed.\n",
        "<script>alert(1)</script><style>.x{color:red}</style>Safe prose.\n\n",
        "```html\n<div class=\"keep\"><Note>verbatim</Note></div>\n```\n"
    );
    let mdx_doc = extract_document(
        mdx_edge,
        &md_url,
        Some("text/markdown"),
        &ExtractOptions {
            format: OutputFormat::Text,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(mdx_doc
        .content
        .contains("See <https://example.org>, Option<Card>, and generic <T> with <div unclosed."));
    assert!(mdx_doc.content.contains("Safe prose."));
    assert!(!mdx_doc.content.contains("alert(1)"));
    assert!(!mdx_doc.content.contains("color:red"));
    assert!(mdx_doc
        .content
        .contains("<div class=\"keep\"><Note>verbatim</Note></div>"));

    // 6. Inverse tests for button controls inside landmarks, Markdown mirror deduplication,
    // fenced/Full skip-link preservation, and `#`/nested inline formatting in `--format text`.
    let landmark_buttons_html = concat!(
        "<!doctype html><html><head><title>Controls • Docs</title></head><body>",
        "<button type=\"button\">Skip to content</button>",
        "<article><h1>Controls</h1><ul>",
        "<li><button type=\"button\">Alpha</button></li>",
        "<li><button type=\"button\">Beta</button></li>",
        "<li><button type=\"button\">Gamma</button></li>",
        "<li><button type=\"button\">Skip to step 2</button></li>",
        "</ul></article></body></html>"
    );
    let landmark_doc = extract_document(
        landmark_buttons_html,
        &Url::parse("https://docs.example.dev/controls").unwrap(),
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(!landmark_doc.content.contains("Skip to content"));
    assert!(!landmark_doc.content.contains("Controls • Docs"));
    assert!(landmark_doc.content.contains("Alpha"));
    assert!(landmark_doc.content.contains("Skip to step 2"));

    let mirror_md = concat!(
        "---\ntitle: CLI\n---\n\n",
        "[Skip to content](#main-content)\n\n",
        "> Index note\n\n",
        "# CLI\n\n",
        "Issue [#123](https://example.com/123) and [Skip to section](#s) inline.\n\n",
        "```md\n[Skip to content](#fenced)\n```\n"
    );
    let mirror_clean = extract_document(
        mirror_md,
        &md_url,
        Some("text/markdown"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(mirror_clean.content.matches("# CLI").count(), 1);
    assert!(!mirror_clean.content.contains("#main-content"));
    assert!(mirror_clean.content.contains("[Skip to content](#fenced)"));
    assert!(mirror_clean.content.contains("[Skip to section]"));

    let mirror_text = extract_document(
        mirror_md,
        &md_url,
        Some("text/markdown"),
        &ExtractOptions {
            format: OutputFormat::Text,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(mirror_text
        .content
        .contains("Issue #123 and Skip to section inline."));
}

#[test]
fn concealed_channel_stripping_preserves_benign_styles_and_full_mode() {
    let url = Url::parse("https://docs.example.com/security").unwrap();
    let html = r#"<!doctype html><html><head><title>Policy&#xE0041;</title></head><body><main>
        <h1>Policy</h1>
        <p style="opacity:0.05">Low-opacity caption preserved.</p>
        <p style="font-size:0.75rem">Small rem text preserved.</p>
        <p style="text-indent:-16px">Small negative indent preserved.</p>
        <span style="opacity:0">HIDDEN-OPACITY</span>
        <span style="font-size:0px !IMPORTANT">HIDDEN-FONTSIZE</span>
        <p>Safe text&#xE0053;&#x2066; and emoji 👩&#x200D;💻.</p>
    </main></body></html>"#;

    let clean =
        extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert_eq!(clean.title.as_deref(), Some("Policy"));
    assert!(clean.content.contains("Low-opacity caption preserved."));
    assert!(clean.content.contains("Small rem text preserved."));
    assert!(clean.content.contains("Small negative indent preserved."));
    assert!(clean.content.contains("Safe text and emoji 👩\u{200D}💻."));
    assert!(!clean.content.contains("HIDDEN-OPACITY"));
    assert!(!clean.content.contains("HIDDEN-FONTSIZE"));
    assert!(!clean.content.contains('\u{E0053}'));
    assert!(!clean.content.contains('\u{2066}'));

    // ExtractionScope::Full preserves verbatim text (including native markdown unicode) without mutating source.
    let full = extract_document(
        "Raw \u{E0041} text",
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(full.content.contains('\u{E0041}'));
}

#[test]
fn ui_gate_cues_name_parameters_of_the_reading_surface() {
    use pleb::arguments::Surface;
    use pleb::extract::{
        format_ui_gates_cue, InDomRescue, UiGateDescriptor, UiGateKind, UiGatePresence,
    };
    let gate = |kind, presence| UiGateDescriptor {
        identifier: "g_00000000".to_string(),
        kind,
        presence,
        section_heading: None,
        in_dom_labels: if presence == UiGatePresence::InDom {
            vec!["First".to_string(), "Second".to_string()]
        } else {
            Vec::new()
        },
        unmounted_labels: Vec::new(),
        gated_count: 2,
        capped: false,
        active_label: None,
        untrusted_content: true,
    };
    let in_dom = [gate(UiGateKind::Tablist, UiGatePresence::InDom)];
    let in_dom_disclosures = [gate(UiGateKind::Disclosure, UiGatePresence::InDom)];
    let in_dom_mixed = [
        gate(UiGateKind::Tablist, UiGatePresence::InDom),
        gate(UiGateKind::Disclosure, UiGatePresence::InDom),
    ];
    let unmounted = [gate(UiGateKind::Tablist, UiGatePresence::Unmounted)];
    let modal = [gate(UiGateKind::ModalOverlay, UiGatePresence::Opaque)];
    let cue = |gates: &[UiGateDescriptor], rescue, surface| {
        let cue = format_ui_gates_cue(gates, rescue, surface).unwrap();
        cue.split(" | untrusted labels").next().unwrap().to_string()
    };
    let network = InDomRescue::NetworkReveal;

    assert_eq!(
        cue(&in_dom, network, Surface::CliFetch),
        "UI-Gated: 2 tabs in DOM (pass --render cronet --reveal tabs)"
    );
    assert_eq!(
        cue(&in_dom, network, Surface::McpFetch),
        "UI-Gated: 2 tabs in DOM (pass render=\"cronet\" reveal=\"tabs\")"
    );
    assert_eq!(
        cue(&in_dom, InDomRescue::Reveal, Surface::CliExtract),
        "UI-Gated: 2 tabs in DOM (pass --reveal tabs)"
    );
    assert_eq!(
        cue(
            &in_dom_disclosures,
            InDomRescue::Reveal,
            Surface::McpExtract
        ),
        "UI-Gated: 2 disclosures in DOM (pass reveal=\"disclosures\")"
    );
    assert_eq!(
        cue(&in_dom_mixed, InDomRescue::Reveal, Surface::CliFetch),
        "UI-Gated: 2 tabs in DOM, 2 disclosures in DOM (pass --reveal all)"
    );
    assert_eq!(
        cue(&in_dom, InDomRescue::Unavailable, Surface::CliFetch),
        "UI-Gated: 2 tabs in DOM (pass --json for gate details)"
    );
    assert_eq!(
        cue(&in_dom, InDomRescue::Unavailable, Surface::McpFetch),
        "UI-Gated: 2 tabs in DOM"
    );
    assert_eq!(
        cue(&unmounted, network, Surface::CliFetch),
        "UI-Gated: 2 unmounted tabs (pass --reveal tabs)"
    );
    assert_eq!(
        cue(&unmounted, network, Surface::McpFetch),
        "UI-Gated: 2 unmounted tabs (pass reveal=\"tabs\")"
    );
    assert_eq!(
        cue(&unmounted, InDomRescue::Reveal, Surface::CliExtract),
        "UI-Gated: 2 unmounted tabs (re-fetch with pleb fetch --reveal tabs)"
    );
    assert_eq!(
        cue(&modal, network, Surface::McpFetch),
        "UI-Gated: 2 modal overlays (escalate to browser or attach via no_navigate=true)"
    );
}

#[test]
fn concealed_unicode_is_stripped_from_every_cleaned_content_type() {
    let url = Url::parse("https://example.com/source").unwrap();
    let hidden = "\u{E0049}\u{202E}\u{2066}";
    let is_hidden = |c: char| hidden.contains(c);
    let cases = [
        ("text/markdown", format!("# Doc\n\nVisible{hidden} prose.\n")),
        ("text/plain", format!("Visible{hidden} prose.\n")),
        (
            "application/rss+xml",
            format!("<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>Feed</title><item><title>Item</title><description>Visible{hidden} prose.</description></item></channel></rss>"),
        ),
        (
            "text/vtt",
            format!("WEBVTT\n\n00:00.000 --> 00:01.000\nVisible{hidden} prose.\n"),
        ),
    ];
    for (content_type, body) in cases {
        let doc =
            extract_document(&body, &url, Some(content_type), &ExtractOptions::default()).unwrap();
        assert!(
            doc.content.contains("Visible prose."),
            "{content_type}: {}",
            doc.content
        );
        assert!(!doc.content.chars().any(is_hidden), "{content_type}");
    }
    let code = format!("fn main() {{}} // {hidden}\n");
    let wrapped =
        wrap_raw_code_document("main.rs", &code, Some("rust"), &ExtractOptions::default()).unwrap();
    assert!(!wrapped.content.chars().any(is_hidden));
}

#[test]
fn focus_projection_recovers_late_sections_splits_identifiers_and_enforces_byte_and_fence_bounds() {
    use pleb::extract::focus::focus_document;
    use pleb::extract::markdown::open_fence_at;

    let mut md = String::from("# SDK Guide\n\n## Quick Start\n\nBasic setup notes.\n");
    for i in 1..=25 {
        md.push_str(&format!(
            "\n## Operational Section {i}\n\n{}\n",
            "Routine operational telemetry note explaining buffer tuning and keepalive heartbeats. "
                .repeat(12)
        ));
    }
    md.push_str(
        "\n## Migration Caveats\n\nCall `clear_poison` after recovery and pass `--tls-verify=strict`.\n\n```rust\nmutex.clear_poison();\n```\n",
    );

    // 1. Short budget recovers late section via identifier sub-token matching ("clear poison" -> clear_poison),
    // keeps code fence balanced, stays within max_bytes, and emits a bounded collapsed-sections map.
    let (focused, truncated) =
        focus_document(&md, "clear poison tls verify migration", 1_400, true);
    assert!(truncated);
    assert!(focused.len() <= 1_400);
    assert!(open_fence_at(&focused, focused.len()).is_none());
    assert!(focused.contains("clear_poison"));
    assert!(focused.contains("--tls-verify=strict"));
    assert!(focused.contains("<!-- Collapsed sections:"));

    // 2. Short document under budget is returned untouched with truncated=false.
    let short = "# Short\n\nFits easily.\n";
    let (same, trunc) = focus_document(short, "fits", 1_400, true);
    assert!(!trunc);
    assert_eq!(same, short);

    // 3. Tiny budgets never exceed max_bytes or leave unclosed fences.
    for cap in [32usize, 64, 128, 300, 700] {
        let (out, did_trunc) = focus_document(&md, "clear poison migration", cap, true);
        assert!(did_trunc);
        assert!(out.len() <= cap, "cap={cap}, got {}", out.len());
        assert!(
            open_fence_at(&out, out.len()).is_none(),
            "unclosed fence at cap={cap}"
        );
    }
}

#[test]
fn pilcrow_stripping_summary_heading_order_and_anchor_tooltip_compaction() {
    let url = Url::parse("https://docs.example.org/api").unwrap();
    let html = r##"<!doctype html><html><head><title>API</title></head><body><main>
        <h1>API</h1>
        <p id="p1">Body paragraph with <a href="/type.html" title="type std::Type">Type</a>.<a href="#p1" class="pilcrow">¶</a><a href="#p1">🔗</a></p>
        <p>Keep <a href="https://ext.example.org/doc">¶</a>, <a href="#s1">Section ¶</a>, <a href="#n">§</a>, and <img src="/fig.png" alt="Fig" title="Figure Caption">.</p>
        <details open><summary><section><span class="rightside">1.77.0 · <a href="/src.rs">Source</a></span><h4>pub fn clear_poison(&amp;self)</h4></section></summary><p>Clears poison.</p></details>
        <details open><summary><p>Block preface stays first.</p><h4>Block Summary</h4></summary><p>Body.</p></details>
    </main></body></html>"##;

    let md = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert!(md
        .content
        .contains("[Type](https://docs.example.org/type.html)"));
    assert!(!md.content.contains("type std::Type"));
    assert!(!md.content.contains("[¶](#p1)"));
    assert!(!md.content.contains("[🔗](#p1)"));
    assert!(md.content.contains("[¶](https://ext.example.org/doc)"));
    assert!(md.content.contains("[Section ¶](#s1)"));
    assert!(md.content.contains("[§](#n)"));
    assert!(md
        .content
        .contains("![Fig](https://docs.example.org/fig.png \"Figure Caption\")"));
    let clear_pos = md.content.find("#### pub fn clear\\_poison").unwrap();
    let since_pos = md.content.find("1.77.0 · [Source]").unwrap();
    assert!(
        clear_pos < since_pos,
        "expected heading before version badge:\n{}",
        md.content
    );
    let block_pre_pos = md.content.find("Block preface stays first.").unwrap();
    let block_h_pos = md.content.find("#### Block Summary").unwrap();
    assert!(
        block_pre_pos < block_h_pos,
        "block child inside <summary> must not reorder"
    );

    let txt = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            format: OutputFormat::Text,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(txt.content.find("pub fn clear_poison").unwrap() < txt.content.find("1.77.0").unwrap());
}

#[test]
fn clean_extract_preserves_article_prose_mentioning_ad_and_sidebar_tokens() {
    let url = Url::parse("https://docs.example.com/dom-patterns").unwrap();
    let html = r#"<!doctype html>
<html><head><title>DOM Patterns</title></head><body>
<div id="left-sidebar-container" class="left-sidebar"><button>Continue with Google</button></div>
<main><article>
  <h1>DOM Patterns</h1>
  <p>Classes such as promotedlink, sponsored-post, ad-slot, and left-sidebar frequently wrap feed promotions and side rails in modern web apps.</p>
</article>
<div class="thread-container"><p>Thread content stays intact.</p></div>
<div class="download-container"><p>Download binary details stay intact.</p></div>
<div class="lead-banner"><p>Lead summary stays intact.</p></div>
<div class="upload-slot"><p>Upload instructions stay intact.</p></div>
<shreddit-ad-post class="promotedlink"><div class="ad-link-bar"><a href="https://ads.example.com">Shop Now</a></div></shreddit-ad-post>
</main>
</body></html>"#;

    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    for expected in [
        "DOM Patterns",
        "promotedlink",
        "sponsored-post",
        "ad-slot",
        "left-sidebar",
        "Thread content stays intact.",
        "Download binary details stay intact.",
        "Lead summary stays intact.",
        "Upload instructions stay intact.",
    ] {
        assert!(
            doc.content.contains(expected),
            "prose token {expected:?} must be kept; got:\n{}",
            doc.content
        );
    }
    assert!(!doc.content.contains("Shop Now"));
    assert!(!doc.content.contains("Continue with Google"));
}

#[test]
fn clean_extract_preserves_sidebar_wrapper_containing_main_landmark_or_h1() {
    let url = Url::parse("https://docs.example.com/layout").unwrap();
    let wrapped_main = r#"<!doctype html>
<html><head><title>Wrapped Main</title></head><body>
<div class="left-sidebar"><main><h1>Real Title</h1><p>Body paragraph with substantial technical documentation content so clean extraction keeps it intact.</p></main></div>
</body></html>"#;
    let main_doc = extract_document(
        wrapped_main,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(main_doc.content.contains("Real Title"));
    assert!(main_doc
        .content
        .contains("substantial technical documentation"));

    let wrapped_h1 = r#"<!doctype html>
<html><head><title>Wrapped Heading</title></head><body>
<div class="right-sidebar"><h1>Standalone Heading</h1><p>Core article text inside a mislabeled wrapper must survive boilerplate attribute pruning.</p></div>
</body></html>"#;
    let h1_doc = extract_document(
        wrapped_h1,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(h1_doc.content.contains("Standalone Heading"));
    assert!(h1_doc.content.contains("Core article text"));
}

#[test]
fn compact_markdown_collapses_horizontal_rules_while_preserving_setext_and_fenced_blocks() {
    let input = "* * *\n\n# Top Section\n\n* * *\n\n* * *\n\nSetext Heading\n---\n\n```yaml\n---\nkey: value\n---\n```\n\nBody text.\n\n* * *\n\n---\n";
    let out = compact_markdown(input);

    assert!(
        out.starts_with("# Top Section"),
        "leading HR should be trimmed; got:\n{out}"
    );
    assert!(
        out.ends_with("Body text."),
        "trailing HRs should be trimmed; got:\n{out}"
    );
    assert_eq!(
        out.matches("* * *").count(),
        1,
        "consecutive outside-fence HRs should collapse to one; got:\n{out}"
    );
    assert!(
        out.contains("Setext Heading\n---"),
        "Setext H2 underline must remain intact; got:\n{out}"
    );
    assert!(
        out.contains("```yaml\n---\nkey: value\n---\n```"),
        "YAML frontmatter-style fenced block dividers must remain intact; got:\n{out}"
    );
}

#[test]
fn compact_markdown_collapses_duplicate_empty_alt_icons_and_keeps_distinct() {
    let input = "[![](https://cdn.example.com/a.png) ![](https://cdn.example.com/a.png) r/rust](https://example.com/r/rust)\n\n![](https://cdn.example.com/a.png) ![](https://cdn.example.com/b.png)\n\n![](https://en.wikipedia.org/wiki/Foo_(bar).png) ![](https://en.wikipedia.org/wiki/Foo_(bar).png) Wiki";
    let out = compact_markdown(input);

    assert!(out.contains("[![](https://cdn.example.com/a.png) r/rust](https://example.com/r/rust)"));
    assert!(
        out.contains("![](https://cdn.example.com/a.png) ![](https://cdn.example.com/b.png)"),
        "distinct icon images must both remain; got:\n{out}"
    );
    assert!(
        out.contains("![](https://en.wikipedia.org/wiki/Foo_(bar).png) Wiki"),
        "balanced-paren URL duplicate should collapse cleanly; got:\n{out}"
    );
    assert_eq!(out.matches("Foo_(bar).png").count(), 1);
}

#[test]
fn anchor_block_formatting_preserves_inline_hashes_code_and_balances_fences() {
    let url = Url::parse("https://docs.example.com/cards").unwrap();
    let html = r#"<!doctype html>
<html><head><title>Anchor Block Cards</title></head><body><main>
  <h1>Anchor Block Cards</h1>
  <p>
    <a href="/issue/123">#123</a>,
    <a href="/c">C#</a>,
    <a href="/fn"><code>fn main()</code></a>,
    <a href="/d">- 2026 release</a>
  </p>
  <a href="/p"><p>Single inline paragraph</p></a>
  <article>
    <a href="/card"><h2>Card Heading</h2><p>Card body</p></a>
  </article>
  <article>
    <a href="/code"><pre><code>let x = 1;</code></pre></a>
    <hr>
    <hr>
    <p>Trailing prose</p>
  </article>
</main></body></html>"#;

    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    for inline in [
        "[#123](https://docs.example.com/issue/123)",
        "[C#](https://docs.example.com/c)",
        "[`fn main()`](https://docs.example.com/fn)",
        "[Single inline paragraph](https://docs.example.com/p)",
        "2026 release](https://docs.example.com/d)",
    ] {
        assert!(
            doc.content.contains(inline),
            "inline anchor {inline:?} must stay inline; got:\n{}",
            doc.content
        );
    }
    assert!(doc
        .content
        .contains("## [Card Heading](https://docs.example.com/card)"));
    assert!(doc.content.contains("Card body"));
    assert!(!doc.content.contains("[## Card Heading"));
    assert!(open_fence_at(&doc.content, doc.content.len()).is_none());
    assert!(doc
        .content
        .contains("[https://docs.example.com/code](https://docs.example.com/code)"));
    assert!(doc.content.contains("let x = 1;"));
    assert!(doc.content.contains("Trailing prose"));
    assert_eq!(doc.content.matches("* * *").count(), 1);
}

#[test]
fn resource_sections_scope_to_articles_without_leaking_across_siblings() {
    let url = Url::parse("https://feed.example.com/r/rust/").unwrap();
    let feed_html = r#"<!doctype html>
<html><head><title>r/rust</title></head><body><main>
  <h1>r/rust</h1>
  <article>
    <h2>Hiring Thread</h2>
    <h3>Automotive / Hardware</h3>
    <p>Jobs list.</p>
    <img src="https://styles.redditmedia.com/t5_abc/styles/profileIcon_123.jpg?width=64&height=64" alt="u/alice avatar">
  </article>
  <article>
    <img src="https://i.redd.it/gpui-layout-diagram.png" width="800" height="450" alt="GPUI layout diagram">
    <h2>Building a GPUI Dashboard</h2>
    <p>UI notes.</p>
  </article>
  <article>
    <figure>
      <img src="https://i.redd.it/perf-chart.png" width="800" height="450" alt="Benchmark chart">
      <figcaption>Throughput comparison</figcaption>
    </figure>
    <p>No heading in this card.</p>
  </article>
</main></body></html>"#;

    let feed_doc = extract_document(
        feed_html,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    let gpui = feed_doc
        .resources
        .iter()
        .find(|r| r.url.ends_with("/gpui-layout-diagram.png"))
        .unwrap();
    let perf = feed_doc
        .resources
        .iter()
        .find(|r| r.url.ends_with("/perf-chart.png"))
        .unwrap();
    assert_eq!(
        gpui.section_heading.as_deref(),
        Some("Building a GPUI Dashboard")
    );
    assert_eq!(perf.section_heading.as_deref(), Some("r/rust"));

    // Single-article documentation page must still attribute each image to its nearest preceding heading.
    let doc_url = Url::parse("https://docs.example.com/arch").unwrap();
    let doc_html = r#"<!doctype html>
<html><head><title>Architecture</title></head><body><article>
  <h1>Architecture</h1>
  <h2>Section 1</h2>
  <figure><img src="/img/s1.png" width="800" height="400" alt="Section one diagram"><figcaption>S1</figcaption></figure>
  <h2>Section 2</h2>
  <figure><img src="/img/s2.png" width="800" height="400" alt="Section two diagram"><figcaption>S2</figcaption></figure>
</article></body></html>"#;

    let single_doc = extract_document(
        doc_html,
        &doc_url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    let s1 = single_doc
        .resources
        .iter()
        .find(|r| r.url.ends_with("/s1.png"))
        .unwrap();
    let s2 = single_doc
        .resources
        .iter()
        .find(|r| r.url.ends_with("/s2.png"))
        .unwrap();
    assert_eq!(s1.section_heading.as_deref(), Some("Section 1"));
    assert_eq!(s2.section_heading.as_deref(), Some("Section 2"));
}

#[test]
fn resource_sections_scope_list_items_and_recognize_slotted_or_aria_titles() {
    let url = Url::parse("https://feed.example.com/r/rust/").unwrap();
    let html = r#"<!doctype html>
<html><head><title>r/rust</title></head><body><main>
  <h1>r/rust</h1>
  <ul>
    <li><a href="/h"><h2>Pinned Highlight</h2></a></li>
  </ul>
  <article>
    <shreddit-post>
      <a slot="title" href="/p1">Slotted Post Title</a>
      <img width="800" height="450" src="/a.png" alt="Post diagram">
    </shreddit-post>
  </article>
  <article>
    <div role="heading">ARIA Post Title</div>
    <img width="800" height="450" src="/b.png" alt="ARIA diagram">
  </article>
  <article>
    <p>Headingless card falls back outside list highlight.</p>
    <figure><img src="/fallback.png" alt="Fallback diagram"><figcaption>Fallback Fig</figcaption></figure>
  </article>
  <section>
    <h2>Core Architecture</h2>
    <ul><li><h3>Sub-item</h3></li></ul>
    <figure><img src="/c.png" alt="Diagram"><figcaption>Fig 1</figcaption></figure>
  </section>
</main></body></html>"#;

    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    let find_sec = |suffix: &str| {
        doc.resources
            .iter()
            .find(|r| r.url.ends_with(suffix))
            .unwrap()
            .section_heading
            .clone()
    };
    assert_eq!(find_sec("/a.png").as_deref(), Some("Slotted Post Title"));
    assert_eq!(find_sec("/b.png").as_deref(), Some("ARIA Post Title"));
    assert_eq!(find_sec("/fallback.png").as_deref(), Some("r/rust"));
    assert_eq!(find_sec("/c.png").as_deref(), Some("Core Architecture"));
}

#[test]
fn clean_extract_prunes_hidden_lightbox_decorative_imgs_and_sr_custom_elements_with_responsive_guards(
) {
    let url = Url::parse("https://feed.example.com/r/rust/").unwrap();
    let html = r#"<!doctype html>
<html><head><title>r/rust</title></head><body>
  <div class="hidden"><main><h1>r/rust</h1>
    <article>
      <a slot="full-post-link" href="/p"><faceplate-screen-reader-content>Title</faceplate-screen-reader-content></a>
      <a slot="title" href="/p">Title</a>
      <img alt="" role="presentation" src="/bg.png">
      <img alt="Meaningful alt" role="presentation" src="/meaningful.png">
      <div class="lightboxed-content hidden"><img width="800" height="600" alt="Full post image" src="/full.jpeg"></div>
    </article>
    <div class="hidden md:block"><p>Responsive Tailwind kept.</p></div>
    <div class="d-none d-lg-flex"><p>Responsive Bootstrap kept.</p></div>
    <div class="overflow-hidden"><p>Overflow utility kept.</p></div>
    <div class="d-none"><p>Unconditional Bootstrap hidden pruned.</p></div>
  </main></div>
</body></html>"#;

    let clean =
        extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert_eq!(
        clean
            .content
            .matches("[Title](https://feed.example.com/p)")
            .count(),
        1,
        "screen-reader overlay duplicate link must be removed cleanly; got:\n{}",
        clean.content
    );
    assert!(!clean.content.contains("/bg.png"));
    assert!(clean
        .content
        .contains("![Meaningful alt](https://feed.example.com/meaningful.png)"));
    assert!(!clean.content.contains("/full.jpeg"));
    assert!(!clean
        .resources
        .iter()
        .any(|r| r.url.ends_with("/full.jpeg")));
    assert!(clean.content.contains("Responsive Tailwind kept."));
    assert!(clean.content.contains("Responsive Bootstrap kept."));
    assert!(clean.content.contains("Overflow utility kept."));
    assert!(!clean
        .content
        .contains("Unconditional Bootstrap hidden pruned."));

    let full = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(full
        .content
        .contains("Unconditional Bootstrap hidden pruned."));
    assert!(full.content.contains("/bg.png"));
}

#[test]
fn block_anchor_dedups_repeated_permalink_while_preserving_first_and_inline_links() {
    let url = Url::parse("https://example.com/r/rust/").unwrap();
    let html = r#"<html><body><main>
        <article>
            <h2><a href="/r/rust/posts/1">First Post Title</a></h2>
            <a href="/r/rust/posts/1"><p>First paragraph body.</p><p>Second paragraph body.</p></a>
        </article>
        <article>
            <h2><a href="/r/rust/posts/2">Second Post Title</a></h2>
            <a href="/r/rust/posts/2"><p>Single paragraph summary.</p></a>
        </article>
        <article>
            <a href="/r/rust/posts/unseen"><p>Unseen block one.</p><p>Unseen block two.</p></a>
        </article>
        <p>Inline <a href="/r/rust/posts/inline">first inline</a> and <a href="/r/rust/posts/inline">second inline</a> stay linked.</p>
    </main></body></html>"#;

    let res = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(res
        .content
        .contains("[First Post Title](https://example.com/r/rust/posts/1)"));
    assert!(res.content.contains("First paragraph body."));
    assert!(res.content.contains("Second paragraph body."));
    assert!(!res
        .content
        .contains("[https://example.com/r/rust/posts/1](https://example.com/r/rust/posts/1)"));

    assert!(res
        .content
        .contains("[Second Post Title](https://example.com/r/rust/posts/2)"));
    assert!(res.content.contains("Single paragraph summary."));
    assert!(!res
        .content
        .contains("[Single paragraph summary.](https://example.com/r/rust/posts/2)"));

    assert!(res.content.contains(
        "[https://example.com/r/rust/posts/unseen](https://example.com/r/rust/posts/unseen)"
    ));
    assert!(res
        .content
        .contains("[first inline](https://example.com/r/rust/posts/inline)"));
    assert!(res
        .content
        .contains("[second inline](https://example.com/r/rust/posts/inline)"));
}

#[test]
fn section_selector_matches_exact_prefix_substring_and_subsections() {
    let html = r##"<!doctype html>
<html><head><title>Reference Docs</title></head>
<body><main>
  <h1>Reference Docs</h1>
  <h2>Overview</h2>
  <p>Introductory paragraph.</p>
  <h2>API Reference</h2>
  <p>Top-level API notes.</p>
  <h3><a href="#auth">Auth_Setup</a></h3>
  <p>Configure bearer tokens.</p>
  <h4>Token Scopes</h4>
  <p>Read and write scopes.</p>
  <h2>Changelog</h2>
  <p>Release history details.</p>
</main></body></html>"##;
    let url = Url::parse("https://example.com/docs").unwrap();

    // Exact match includes nested subsections and excludes sibling sections.
    let exact = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            sections: vec!["API Reference".to_string()],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!exact.truncated);
    assert!(exact.next_offset.is_none());
    assert!(exact.warning.is_none());
    assert!(exact.content.contains("## API Reference"));
    assert!(exact.content.contains("Top-level API notes."));
    assert!(exact.content.contains("Auth"));
    assert!(exact.content.contains("Read and write scopes."));
    assert!(!exact.content.contains("Introductory paragraph."));
    assert!(!exact.content.contains("Release history details."));

    // Prefix and substring matching work case-insensitively.
    let prefix = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            sections: vec!["api".to_string()],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(prefix.content.contains("## API Reference"));

    let substr = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            sections: vec!["Setup".to_string()],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(substr.content.contains("Configure bearer tokens."));
    assert!(!substr.content.contains("## API Reference"));

    // Unknown or punctuation-only selector returns available headings and a warning.
    for missing_sel in ["Nonexistent Section", "###"] {
        let missing = extract_document(
            html,
            &url,
            Some("text/html"),
            &ExtractOptions {
                sections: vec![missing_sel.to_string()],
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!missing.truncated);
        assert!(missing.next_offset.is_none());
        assert!(missing.warning.is_some());
        assert!(missing.content.contains("not found"));
        assert!(missing.content.contains("Available sections:"));
        assert!(missing.content.contains("API Reference"));
    }
}

#[test]
fn offset_pagination_preserves_fences_and_completes_monotonically() {
    let html = r#"<!doctype html>
<html><head><title>Async Guide</title></head>
<body><main>
  <h1>Async Guide</h1>
  <p>Walkthrough introduction covering task scheduling fundamentals cleanly.</p>
  <h2>Example Pipeline</h2>
  <pre><code class="language-rust">fn step_one() -> u32 { 1 }
fn step_two() -> u32 { 2 }
fn step_three() -> u32 { 3 }
fn step_four() -> u32 { 4 }
fn step_five() -> u32 { 5 }
fn step_six() -> u32 { 6 }
fn step_seven() -> u32 { 7 }
fn step_eight() -> u32 { 8 }
</code></pre>
  <h2>Closing Notes</h2>
  <p>Final summary paragraph after code fence.</p>
</main></body></html>"#;
    let url = Url::parse("https://example.com/async").unwrap();
    let full = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert!(full.content.len() > 240);

    let mut offset = 0usize;
    let mut chunks = Vec::new();
    for _ in 0..24 {
        let page = extract_document(
            html,
            &url,
            Some("text/html"),
            &ExtractOptions {
                max_bytes: Some(120),
                offset,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            page.content.len() <= 120,
            "chunk exceeded max_bytes: {}",
            page.content.len()
        );
        assert!(
            pleb::extract::markdown::open_fence_at(&page.content, page.content.len()).is_none(),
            "chunk ended with unclosed fence:\n{}",
            page.content
        );
        chunks.push(page.content);
        match page.next_offset {
            Some(next) => {
                assert!(
                    next > offset,
                    "offset must strictly increase: {offset} -> {next}"
                );
                offset = next;
            }
            None => break,
        }
    }

    let joined = chunks.join("\n");
    assert!(
        chunks.iter().filter(|c| c.contains("```rust")).count() >= 2,
        "expected resumed chunk inside code fence to reopen ```rust fence:\n{joined}"
    );
    assert!(joined.contains("fn step_one()"));
    assert!(joined.contains("fn step_eight()"));
    assert!(joined.contains("Final summary paragraph after code fence."));
}

#[test]
fn tiny_fence_budget_stops_and_oob_offset_warns() {
    let html = r#"<!doctype html>
<html><head><title>Code</title></head>
<body><main>
  <pre><code class="language-rust">let alpha = 100;
let beta = 200;
let gamma = 300;
</code></pre>
</main></body></html>"#;
    let url = Url::parse("https://example.com/code").unwrap();
    let first = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            max_bytes: Some(50),
            ..Default::default()
        },
    )
    .unwrap();
    let mid_offset = first
        .next_offset
        .expect("expected first page to have next_offset");

    // `fence_prefix` (`"```rust\n"`, 8 bytes) + closing (`"\n```"`, 4 bytes) + `TRUNCATED_SUFFIX` (17 bytes)
    // leaves zero room inside 20 bytes, so pagination must not emit a looping `next_offset`.
    let tiny = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            max_bytes: Some(20),
            offset: mid_offset,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(tiny.next_offset.is_none());

    // Even when `max_bytes` <= `fp.len() + 1`, offset strictly advances or terminates cleanly.
    let sub_prefix = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            max_bytes: Some(9),
            offset: mid_offset,
            ..Default::default()
        },
    )
    .unwrap();
    if let Some(next) = sub_prefix.next_offset {
        assert!(next > mid_offset);
    }

    let oob = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            offset: 99_999,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(oob.content.is_empty());
    assert!(!oob.truncated);
    assert!(oob.next_offset.is_none());
    assert!(oob
        .warning
        .as_deref()
        .is_some_and(|w| w.contains("exceeds extracted content length")));
}

#[test]
fn section_with_offset_paginates_within_section_and_text_paginates() {
    let html = r#"<!doctype html>
<html><head><title>Handbook</title></head>
<body><main>
  <h2>Target Section</h2>
  <p>Sentence one of target section with details. Sentence two of target section continues.</p>
  <p>Sentence three of target section concludes nicely here.</p>
  <h2>Excluded Trailing</h2>
  <p>Should never be emitted inside section slice.</p>
</main></body></html>"#;
    let url = Url::parse("https://example.com/handbook").unwrap();

    let mut offset = 0usize;
    let mut collected = String::new();
    for _ in 0..10 {
        let slice = extract_document(
            html,
            &url,
            Some("text/html"),
            &ExtractOptions {
                sections: vec!["Target Section".to_string()],
                max_bytes: Some(90),
                offset,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!slice.content.contains("Excluded Trailing"));
        assert!(!slice.content.contains("Should never be emitted"));
        collected.push_str(&slice.content);
        collected.push('\n');
        match slice.next_offset {
            Some(next) => {
                assert!(next > offset);
                offset = next;
            }
            None => break,
        }
    }
    assert!(collected.contains("Sentence one"));
    assert!(collected.contains("Sentence three"));

    // Plain-text pagination uses byte boundaries cleanly without Markdown truncation markers/fences.
    let mut txt_offset = 0usize;
    let mut txt_all = String::new();
    for _ in 0..10 {
        let slice = extract_document(
            html,
            &url,
            Some("text/html"),
            &ExtractOptions {
                format: OutputFormat::Text,
                max_bytes: Some(80),
                offset: txt_offset,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(slice.content.len() <= 80);
        let raw_piece = slice
            .content
            .strip_suffix("\n\n[... truncated]")
            .unwrap_or(&slice.content);
        txt_all.push_str(raw_piece);
        match slice.next_offset {
            Some(next) => {
                assert!(next > txt_offset);
                txt_offset = next;
            }
            None => break,
        }
    }
    assert!(txt_all.contains("Target Section"));
    assert!(txt_all.contains("Should never be emitted"));
}

#[test]
fn milestone2_inverse_false_positives_preserve_valid_content() {
    let url = Url::parse("https://example.com/inverse").unwrap();

    // 1. `<pre><code class="language-rust">` preserves `rust`; `paintbrush: red` is ignored; `brush:cpp;` extracts `cpp`.
    let code_html = r#"<!doctype html>
<html><head><title>Code</title></head>
<body><main>
  <pre><code class="language-rust">fn main() { println!("hi"); }
</code></pre>
  <pre class="paintbrush: red"><code>plain text block
</code></pre>
  <pre class="brush:cpp; notranslate"><code>int x = 1;
int y = 2;
</code></pre>
</main></body></html>"#;
    let code_doc = extract_document(
        code_html,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(code_doc.content.contains("```rust\nfn main()"));
    assert!(!code_doc.content.contains("```red"));
    assert!(code_doc
        .content
        .contains("```cpp\nint x = 1;\nint y = 2;\n```"));

    // 2. `<dialog open>` preserved in Clean mode; closed `<dialog>` stripped in Clean and preserved in Full.
    let dialog_html = r#"<!doctype html>
<html><head><title>Dialogs</title></head>
<body>
  <dialog id="closed-modal"><p>Secret modal prompt.</p></dialog>
  <main>
    <h1>Dialogs</h1>
    <dialog open><p>Visible notice dialog.</p></dialog>
    <p>Main article body.</p>
  </main>
</body></html>"#;
    let clean_dialog = extract_document(
        dialog_html,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(clean_dialog.content.contains("Visible notice dialog."));
    assert!(!clean_dialog.content.contains("Secret modal prompt."));
    let full_dialog = extract_document(
        dialog_html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(full_dialog.content.contains("Secret modal prompt."));

    // 3. Headerless 2-column math table with prose cell and `<thead>` math table remain Markdown pipe tables.
    let table_html = r#"<!doctype html>
<html><head><title>Tables</title></head>
<body><main>
  <h1>Tables</h1>
  <table>
    <tbody>
      <tr><td>Cross-entropy</td><td><math alttext="H(p,q)"><semantics><annotation encoding="application/x-tex">-\sum y \log p</annotation></semantics></math></td></tr>
    </tbody>
  </table>
  <table>
    <thead><tr><th>Metric</th><th>Expr</th></tr></thead>
    <tbody><tr><td>KL</td><td><math alttext="D_{KL}"><semantics><annotation encoding="application/x-tex">D_{KL}</annotation></semantics></math></td></tr></tbody>
  </table>
</main></body></html>"#;
    let table_doc = extract_document(
        table_html,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(table_doc.content.contains("| Cross-entropy |"));
    assert!(table_doc.content.contains("| Metric | Expr |"));

    // 4. Empty ATX heading pruning preserves `## Real Title`, `#######`, and bare `#` / `##` inside code fences,
    // while removing bare `##` / `###` outside fences without creating double blank lines.
    let heading_html = r#"<!doctype html>
<html><head><title>Headings</title></head>
<body><main>
  <h2><a href="" rel="bookmark"></a></h2>
  <h1>Headings</h1>
  <p>First paragraph.</p>
  <h3>   </h3>
  <p>Second paragraph.</p>
  <h2>Real Title</h2>
  <p>#######</p>
  <pre><code class="language-bash">#
##
echo still here
</code></pre>
</main></body></html>"#;
    let heading_doc = extract_document(
        heading_html,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(heading_doc.content.starts_with("# Headings\n"));
    let outside_fence = heading_doc
        .content
        .split_once("```")
        .map_or(heading_doc.content.as_str(), |(before, _)| before);
    assert!(!outside_fence
        .lines()
        .any(|l| l.trim() == "##" || l.trim() == "###"));
    assert!(heading_doc.content.contains("## Real Title"));
    assert!(heading_doc.content.contains("#######"));
    assert!(heading_doc
        .content
        .contains("```bash\n#\n##\necho still here\n```"));
    assert!(!heading_doc.content.contains("\n\n\n"));
}

#[test]
fn canary_fixes_preserve_inverse_false_positives_across_clean_and_full_modes() {
    let url = Url::parse("https://docs.example.com/guide").unwrap();

    // 1. Collapsed ARIA disclosure panels: prune outside landmarks (or in chrome header),
    //    preserve inside <main>, expanded panels, landmark-less bare FAQs, <main id=...>, and Full mode.
    let aria_html = r#"<!doctype html>
<html><head><title>Guide | Docs</title></head><body>
  <section class="banner">
    <header><button aria-expanded="false" aria-controls="banner-panel">Toggle</button></header>
    <div id="banner-panel"><p>Chrome disclosure boilerplate.</p></div>
  </section>
  <button aria-expanded="true" aria-controls="open-panel">Open</button>
  <div id="open-panel"><p>Expanded outside panel stays.</p></div>
  <button aria-expanded="false" aria-controls="main-landmark">Main Toggle</button>
  <main id="main-landmark">
    <h1>Guide</h1>
    <button aria-expanded="false" aria-controls="faq-in-main">FAQ</button>
    <div id="faq-in-main"><p>Accordion inside main stays.</p></div>
  </main>
</body></html>"#;
    let aria_clean = extract_document(
        aria_html,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(!aria_clean
        .content
        .contains("Chrome disclosure boilerplate."));
    assert!(aria_clean.content.contains("Expanded outside panel stays."));
    assert!(aria_clean.content.contains("Accordion inside main stays."));

    let bare_faq_html = r#"<!doctype html><html><head><title>FAQ</title></head><body>
      <button aria-expanded="false" aria-controls="a1">Question 1</button>
      <div id="a1"><p>Bare page FAQ answer stays.</p></div>
    </body></html>"#;
    let bare_faq_doc = extract_document(
        bare_faq_html,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(bare_faq_doc.content.contains("Bare page FAQ answer stays."));

    let aria_full = extract_document(
        aria_html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(aria_full.content.contains("Chrome disclosure boilerplate."));

    // 2. Empty-alt small/button UI icons are pruned while unsized <img>, large <img>, meaningful alt, and Full stay.
    let icons_html = r#"<!doctype html><html><head><title>Icons</title></head><body><main>
      <h1>Icons</h1>
      <button><img alt="" src="/btn.svg"></button>
      <p><img width="24" height="24" alt="" src="/small.svg"> <img alt="" src="/unsized.png"> <img width="24" height="24" alt="Alert" src="/alert.svg"> <img width="800" height="400" alt="" src="/hero.png"></p>
    </main></body></html>"#;
    let icons_clean = extract_document(
        icons_html,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(!icons_clean.content.contains("/btn.svg"));
    assert!(!icons_clean.content.contains("/small.svg"));
    assert!(icons_clean.content.contains("/unsized.png"));
    assert!(icons_clean.content.contains("/alert.svg"));
    assert!(icons_clean.content.contains("/hero.png"));

    let icons_full = extract_document(
        icons_html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(icons_full.content.contains("/btn.svg"));
    assert!(icons_full.content.contains("/small.svg"));

    // 3. Nested layout tables unwrap while standalone headerless tables and outer tables with <thead>/<th> stay tables.
    let tables_html = r#"<!doctype html><html><head><title>Tables</title></head><body><main>
      <h1>Tables</h1>
      <table><tr><td>Key</td><td>Val</td></tr><tr><td>Foo</td><td>Bar</td></tr></table>
      <table><thead><tr><th>Outer</th><th>Nested</th></tr></thead><tbody><tr><td>A</td><td><table><tr><td>X</td><td>Y</td></tr></table></td></tr></tbody></table>
    </main></body></html>"#;
    let tables_clean = extract_document(
        tables_html,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(tables_clean.content.contains("| Key | Val |"));
    assert!(tables_clean.content.contains("| Outer | Nested |"));

    // 4. Title suffix + leading metadata H1 dedup and consecutive duplicate heading suppression preserve non-adjacent/fenced headings.
    let meta_h1_html = r#"<!doctype html><html><head><title>Cloudflare | Deep Dive</title></head><body><main>
      <p>February 12, 2026</p>
      <p>5 min read</p>
      <h1>Deep Dive</h1>
      <h1>Deep Dive</h1>
      <p>First body paragraph.</p>
      <h2>Example</h2>
      <p>First example.</p>
      <h2>Example</h2>
      <p>Second example separated by prose.</p>
      <pre><code>## Fenced
## Fenced</code></pre>
    </main></body></html>"#;
    let meta_h1_doc = extract_document(
        meta_h1_html,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(!meta_h1_doc.content.contains("# Cloudflare | Deep Dive"));
    assert_eq!(meta_h1_doc.content.matches("# Deep Dive").count(), 1);
    assert_eq!(meta_h1_doc.content.matches("## Example").count(), 2);
    assert!(meta_h1_doc.content.contains("## Fenced\n## Fenced"));
}

#[test]
fn merge_revealed_panels_sanitizes_dedups_merges_resources_and_reconciles_gates() {
    use pleb::extract::{merge_revealed_panels, ui_gates::UiGateKind, ui_gates::UiGatePresence};
    use pleb::transport::reveal::{RevealedPanelKind, RevealedPanelSnapshot};

    let url = Url::parse("https://example.com/docs").unwrap();
    let base_html = r#"<!doctype html><html><head><title>SDK</title></head><body><main>
      <div role="tablist">
        <button role="tab" aria-selected="true">Python</button>
        <button role="tab" aria-selected="false">Go</button>
      </div>
      <div role="tabpanel"><p>pip install sdk</p></div>
      <button aria-expanded="false">Troubleshooting</button>
    </main></body></html>"#;

    let panels = vec![
        // Duplicate of already-extracted active tab panel -> omitted
        RevealedPanelSnapshot {
            kind: RevealedPanelKind::Tab,
            label: "Python".into(),
            section_heading: None,
            heading_level: 3,
            html: "<div role=\"tabpanel\"><p>pip install sdk</p></div>".into(),
        },
        // Newly mounted panel containing concealed text + legitimate resource link
        RevealedPanelSnapshot {
            kind: RevealedPanelKind::Tab,
            label: "Go".into(),
            section_heading: None,
            heading_level: 3,
            html: "<div><p>go get sdk</p><div style=\"display:none\">SECRET_HIDDEN</div><img src=\"/diagrams/flow.png\" width=\"600\" height=\"300\" alt=\"Flow\"><script>alert(1)</script></div>".into(),
        },
        // Expanded disclosure
        RevealedPanelSnapshot {
            kind: RevealedPanelKind::Disclosure,
            label: "Troubleshooting".into(),
            section_heading: None,
            heading_level: 3,
            html: "<div><p>Check timeout settings.</p></div>".into(),
        },
    ];

    // 1. Markdown mode: sanitizes hidden DOM, deduplicates, appends Go & Troubleshooting, resolves ui_gates.
    let mut md_doc = extract_document(
        base_html,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    merge_revealed_panels(&mut md_doc, &panels, true, &url, &ExtractOptions::default());
    assert!(md_doc.content.contains("### Tab: Go"));
    assert!(md_doc.content.contains("go get sdk"));
    assert!(md_doc.content.contains("### Disclosure: Troubleshooting"));
    assert!(md_doc.content.contains("Check timeout settings."));
    assert!(!md_doc.content.contains("SECRET_HIDDEN"));
    assert!(!md_doc.content.contains("alert(1)"));
    assert_eq!(md_doc.content.matches("pip install sdk").count(), 1);
    assert!(md_doc
        .resources
        .iter()
        .any(|r| r.url == "https://example.com/diagrams/flow.png"));
    // Both Python/Go tablist and Troubleshooting disclosure are now resolved -> removed (or none unmounted)!
    assert!(!md_doc
        .ui_gates
        .iter()
        .any(|g| g.kind == UiGateKind::Tablist && g.presence == UiGatePresence::Unmounted));

    // 2. HTML mode: revealed sections must also run through pruned sanitization (no <script> or display:none leak).
    let html_opts = ExtractOptions {
        format: OutputFormat::Html,
        ..Default::default()
    };
    let mut html_doc = extract_document(base_html, &url, Some("text/html"), &html_opts).unwrap();
    merge_revealed_panels(&mut html_doc, &panels, false, &url, &html_opts);
    assert!(html_doc.content.contains("go get sdk"));
    assert!(!html_doc.content.contains("SECRET_HIDDEN"));
    assert!(!html_doc.content.contains("alert(1)"));
}

#[test]
fn merge_revealed_panels_nests_panel_headings_under_the_panel_heading() {
    use pleb::extract::merge_revealed_panels;
    use pleb::transport::reveal::{RevealedPanelKind, RevealedPanelSnapshot};

    let url = Url::parse("https://example.com/docs").unwrap();
    let base_html = r#"<!doctype html><html><head><title>SDK</title></head><body><main>
      <h1>SDK</h1><h2>Guides</h2><p>Open a guide.</p>
      <button aria-expanded="false">Install</button>
      <button aria-expanded="false">Upgrade</button>
    </main></body></html>"#;
    let panel = |label: &str, html: &str| RevealedPanelSnapshot {
        kind: RevealedPanelKind::Disclosure,
        label: label.into(),
        section_heading: None,
        heading_level: 3,
        html: html.into(),
    };
    let panels = vec![
        // The panel's own headings start above the panel heading.
        panel(
            "Install",
            "<div><h2>Install the SDK</h2><p>Run the installer.</p>\
             <pre><code># not a heading\n## still code</code></pre>\
             <h4>Verify</h4><p>Print the version.</p></div>",
        ),
        // These already sit below the panel heading and stay as they are.
        panel(
            "Upgrade",
            "<div><p>Upgrade in place.</p><h5>Rollback</h5><p>Reinstall the old build.</p></div>",
        ),
    ];
    let mut doc = extract_document(
        base_html,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    merge_revealed_panels(&mut doc, &panels, false, &url, &ExtractOptions::default());
    let content = &doc.content;
    for expected in [
        "\n### Disclosure: Install\n\n#### Install the SDK\n",
        "\n###### Verify\n",
        "# not a heading\n## still code",
        "\n### Disclosure: Upgrade\n",
        "\n##### Rollback\n",
        "\n## Guides\n",
    ] {
        assert!(content.contains(expected), "{expected:?} in {content}");
    }
    assert!(!content.contains("\n## Install the SDK"), "{content}");
}

const OPENAPI_FIXTURE: &str = include_str!("corpus/frontier_m13_openapi3_spec.html");

fn extract_openapi_fixture(options: &ExtractOptions) -> String {
    let (_, body) = OPENAPI_FIXTURE.split_once('\n').unwrap();
    let url = Url::parse("https://api.example.org/openapi.json").unwrap();
    extract_document(body, &url, Some("application/json"), options)
        .unwrap()
        .content
}

#[test]
fn openapi_focus_retains_parameters_and_response_under_their_operation() {
    let content = extract_openapi_fixture(&ExtractOptions {
        focus: Some("findByStatus parameters response".into()),
        max_bytes: Some(2500),
        ..Default::default()
    });
    assert!(content.len() <= 2500);
    let (_, operation) = content.split_once("## GET /pet/findByStatus\n").unwrap();
    let operation = operation.split("\n## ").next().unwrap();
    assert!(operation.contains("string (enum: available, pending, sold; default: available)"));
    assert!(operation.contains("| 200 | Matching pets | application/json | Pet[] |"));
    assert_eq!(operation.matches("| limit |").count(), 1);
    assert!(operation.contains("integer (int32; default: 10)"));

    let full = extract_openapi_fixture(&ExtractOptions::default());
    assert!(full.starts_with("# Pet Registry API\n"));
    assert!(full.len() > 2500, "focus must have sections to collapse");
    for projection in [&content, &full] {
        for (heading, identifier) in [
            ("## GET /store/order/{orderId}", "getOrder"),
            ("## PUT /user/{username}", "updateUser"),
        ] {
            if let Some((_, operation)) = projection.split_once(heading) {
                let operation = operation.split("\n## ").next().unwrap();
                assert!(operation.contains(identifier));
                assert!(!operation.contains("####"));
                assert_eq!(operation.contains("updateUser"), identifier == "updateUser");
            }
        }
    }
}

#[test]
fn openapi_section_isolates_exact_operation() {
    let content = extract_openapi_fixture(&ExtractOptions {
        sections: vec!["GET /pet/findByStatus".into()],
        ..Default::default()
    });
    assert!(content.starts_with("## GET /pet/findByStatus\n"));
    assert_eq!(content.matches("## ").count(), 1);
    assert!(content.contains("Pet[]"));
    assert!(!content.contains("/store/order"));
    assert!(!content.contains("/user/"));
}

#[test]
fn swagger_projects_body_form_parameters_and_definitions() {
    let swagger = r##"{
        "swagger": "2.0",
        "info": {"title": "  Warehouse API  ", "version": "1"},
        "host": "api.example.org",
        "basePath": "/warehouse",
        "schemes": ["https"],
        "consumes": ["application/json"],
        "produces": ["application/json"],
        "securityDefinitions": {"warehouseAuth": {"type": "oauth2", "flow": "accessCode"}},
        "parameters": {
            "PackageBody": {"name": "package", "in": "body", "required": true, "schema": {"$ref": "#/definitions/Package"}}
        },
        "paths": {
            "/packages": {
                "post": {"parameters": [{"$ref": "#/parameters/PackageBody"}], "responses": {
                    "201": {"description": "Stored", "schema": {"$ref": "#/definitions/Package"}}
                }}
            },
            "/upload": {
                "post": {"consumes": ["multipart/form-data"], "parameters": [
                    {"name": "file", "in": "formData", "type": "file", "required": true}
                ], "responses": {"204": {"description": "Uploaded"}}}
            }
        },
        "definitions": {"Package": {"required": ["id"], "properties": {"id": {"type": "integer", "format": "int64"}}}}
    }"##;
    let url = Url::parse("https://api.example.org/swagger.json").unwrap();
    for format in [OutputFormat::Markdown, OutputFormat::Text] {
        let document = extract_document(
            swagger,
            &url,
            Some("application/json"),
            &ExtractOptions {
                format,
                scope: ExtractionScope::Article,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(document.title.as_deref(), Some("Warehouse API"));
        for expected in [
            "Swagger 2.0",
            "Base URL: https://api.example.org/warehouse",
            "warehouseAuth (oauth2, accessCode)",
            "POST /packages",
            "Package {id*: int64}",
            "201",
            "application/json",
            "multipart/form-data",
            "file*: file",
        ] {
            assert!(document.content.contains(expected), "missing {expected:?}");
        }
    }
}

#[test]
fn openapi_bounds_cyclic_and_deep_local_references() {
    let body = r##"{
        "openapi": "3.1.0",
        "paths": {"/tree": {"get": {"parameters": [{"$ref":"#/components/parameters/First"}],
            "responses": {"200": {"description": "A tree", "content": {"application/json": {
                "schema": {"$ref": "#/components/schemas/A"}
            }}}}
        }}},
        "components": {
            "schemas": {
                "A": {"$ref": "#/components/schemas/B"},
                "B": {"$ref": "#/components/schemas/A"},
                "Node": {"properties": {"next": {"$ref": "#/components/schemas/Node"}}}
            },
            "parameters": {
                "First": {"$ref": "#/components/parameters/Second"},
                "Second": {"$ref": "#/components/parameters/Third"},
                "Third": {"$ref": "#/components/parameters/Fourth"},
                "Fourth": {"$ref": "#/components/parameters/Fifth"},
                "Fifth": {"name":"beyond-limit", "in":"query", "schema":{"type":"string"}}
            }
        }
    }"##;
    let url = Url::parse("https://api.example.org/tree.json").unwrap();
    let doc = extract_document(
        body,
        &url,
        Some("application/json"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(doc.content.starts_with("# OpenAPI Specification\n"));
    assert!(doc.content.contains("A (cyclic ref)"));
    assert!(doc.content.contains("Node (cyclic ref)"));
    assert!(!doc.content.contains("beyond-limit"));
    assert!(doc.content.len() < 1500);
}

#[test]
fn openapi_detection_requires_a_matching_version_and_object_paths() {
    let url = Url::parse("https://api.example.org/data.json").unwrap();
    for body in [
        r#"{"openapi":"3.0.0","message":"ordinary data"}"#,
        r#"{"openapi":"3.0.0","paths":[]}"#,
        r#"{"openapi":"3rd-party","paths":{}}"#,
        r#"{"openapi":"4.0.0","paths":{}}"#,
        r#"{"swagger":"2.1","paths":{}}"#,
        r#"{"swagger":"2.0","paths":null}"#,
    ] {
        let doc = extract_document(
            body,
            &url,
            Some("application/json"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(doc.content.starts_with("## Summary\n"));
        assert!(doc.content.contains("- Format: JSON"));
    }
}

#[test]
fn single_content_only_feed_entry_is_bounded() {
    let long = format!("{}Tail of single entry.", "Detailed prose. ".repeat(50));
    let body = format!("<feed><title>Digest</title><entry><title>Article</title><content type=\"text\">{long}</content></entry></feed>");
    let url = Url::parse("https://example.org/feed.xml").unwrap();
    let doc = extract_document(
        &body,
        &url,
        Some("application/atom+xml"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(!doc.content.contains(&long));
    assert!(doc.content.contains("Detailed prose.") && doc.content.ends_with('…'));
}

#[test]
fn long_publisher_summary_is_bounded_in_a_digest() {
    let long = format!(
        "{}Tail of publisher summary.",
        "Detailed prose. ".repeat(50)
    );
    let body = format!("<feed><title>Digest</title><entry><title>Article</title><summary type=\"text\">{long}</summary></entry><entry><title>Second</title><content>Short article.</content></entry></feed>");
    let url = Url::parse("https://example.org/feed.xml").unwrap();
    let doc = extract_document(
        &body,
        &url,
        Some("application/atom+xml"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(!doc.content.contains(&long));
    assert!(doc.content.contains("Detailed prose.") && doc.content.contains('…'));
    assert!(doc.content.contains("Short article."));
}

#[test]
fn multi_entry_feed_excerpts_respect_the_utf8_byte_ceiling() {
    let long = "猫".repeat(200);
    let body = format!("<feed><title>Digest</title><entry><title>First</title><content type=\"text\">{long}</content></entry><entry><title>Second</title><content>Short article.</content></entry></feed>");
    let url = Url::parse("https://example.org/feed.xml").unwrap();
    for format in [OutputFormat::Markdown, OutputFormat::Text] {
        let doc = extract_document(
            &body,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                format,
                scope: ExtractionScope::Article,
                ..Default::default()
            },
        )
        .unwrap();
        let excerpt = doc
            .content
            .lines()
            .find(|line| line.starts_with('猫'))
            .unwrap();
        let text = excerpt.strip_suffix('…').expect("excerpt marker");
        assert!(excerpt.len() <= 360);
        assert_eq!(text, "猫".repeat(119));
        assert!(doc.content.contains("Short article."));
    }
}

#[test]
fn openapi_bounds_large_projections_without_emitting_partial_rows() {
    let paths = (0..420)
        .map(|index| {
            (
                format!("/operations/{index:03}"),
                serde_json::json!({
                    "put": {"summary": "Update a record", "responses": {"204": {"description": "Updated"}}},
                    "get": {
                        "description": "Read the record and its linked objects. ".repeat(7),
                        "responses": {"default": {"description": "Error"}, "200": {"description": "Found"}}
                    },
                }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let body = serde_json::json!({"openapi":"3.0.0", "paths":paths}).to_string();
    let url = Url::parse("https://api.example.org/openapi.json").unwrap();
    let doc = extract_document(
        &body,
        &url,
        Some("application/json"),
        &ExtractOptions::default(),
    )
    .unwrap();

    assert!(doc.content.len() <= 128 * 1024);
    assert!(doc.truncated);
    assert_eq!(
        doc.warning.as_deref(),
        Some("JSON projection truncated to bounded output limits")
    );
    let (index, operations) = doc.content.split_once("## GET /operations/000").unwrap();
    assert!(index.contains("Additional operations appear in the sections below."));
    assert_eq!(
        index
            .lines()
            .filter(|line| line.starts_with("| GET |"))
            .count(),
        12
    );
    let (first, _) = operations.split_once("## PUT /operations/000").unwrap();
    assert!(first.find("| 200 |").unwrap() < first.find("| default |").unwrap());
    assert!(doc
        .content
        .lines()
        .filter(|line| line.starts_with('|'))
        .all(|line| line.ends_with('|')));
}

#[test]
fn openapi_handles_percent_encoded_refs_maps_dedup_summary_and_no_spurious_warning() {
    let long_info_desc = "Detailed API overview paragraph. ".repeat(14);
    let body = serde_json::json!({
        "openapi": "3.1.0-rc0",
        "info": {"title": "Catalog API", "version": "2.0", "description": long_info_desc},
        "paths": {
            "/inventory": {
                "get": {
                    "operationId": "getInventory",
                    "summary": "Return stock counts.",
                    "description": "Return stock counts.",
                    "responses": {
                        "200": {
                            "description": "Stock map",
                            "content": {
                                "application/json": {
                                    "schema": {
                                        "type": "object",
                                        "additionalProperties": {"type": "integer", "format": "int32"}
                                    }
                                }
                            }
                        }
                    }
                }
            },
            "/items": {
                "get": {
                    "responses": {
                        "200": {
                            "description": "Versioned item",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/Item%2FV2"}
                                }
                            }
                        }
                    }
                }
            }
        },
        "components": {
            "schemas": {
                "Item/V2": {
                    "type": "object",
                    "required": ["sku"],
                    "properties": {"sku": {"type": "string"}}
                }
            }
        }
    })
    .to_string();
    let url = Url::parse("https://api.example.org/openapi.json").unwrap();
    let doc = extract_document(
        &body,
        &url,
        Some("application/json"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(doc.warning, None);
    assert!(doc.content.contains("map<string, int32>"));
    assert!(doc
        .content
        .contains("| 200 | Versioned item | application/json | Item/V2 |"));
    assert_eq!(doc.content.matches("Return stock counts.").count(), 2); // Operations table + Summary bullet (not duplicated as description)

    let text_doc = extract_document(
        &body,
        &url,
        Some("application/json"),
        &ExtractOptions {
            format: OutputFormat::Text,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(text_doc.content.contains("[GET /inventory]"));
    assert!(!text_doc.content.contains("## GET /inventory"));
}

#[test]
fn multi_entry_feed_excerpt_handles_leading_code_fence_and_trailing_heading() {
    let fence_body = format!(
        "&lt;pre&gt;&lt;code&gt;{}&lt;/code&gt;&lt;/pre&gt;",
        "let value = 42;\n".repeat(45)
    );
    let heading_body = format!(
        "&lt;p&gt;{}&lt;/p&gt;&lt;h2&gt;Context&lt;/h2&gt;&lt;p&gt;{}&lt;/p&gt;",
        "Opening release note sentence. ".repeat(10),
        "Trailing deep dive prose. ".repeat(30)
    );
    let atom = format!(
        "<feed><title>Log</title>\
         <entry><title>Code Post</title><content type=\"html\">{fence_body}</content></entry>\
         <entry><title>Heading Post</title><content type=\"html\">{heading_body}</content></entry>\
         </feed>"
    );
    let url = Url::parse("https://example.org/feed.xml").unwrap();
    let doc = extract_document(
        &atom,
        &url,
        Some("application/atom+xml"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(doc.content.contains("let value = 42;"));
    assert!(doc.content.contains("\n```\n…"));
    let second_heading = doc.content.find("## Heading Post").unwrap();
    assert!(open_fence_at(&doc.content, second_heading).is_none());
    let (_, excerpt) = doc.content[..second_heading]
        .split_once("## Code Post\n\n")
        .unwrap();
    assert!(excerpt.trim().len() <= 360);
    assert!(!doc.content.contains("## Context…"));
    assert!(doc.content.contains("Opening release note sentence."));
}

#[test]
fn extract_outline_and_sections_cue_spell_surface_hints_and_handle_headingless_docs() {
    use pleb::arguments::Surface;
    use pleb::extract::{extract_outline, format_sections_cue, SECTIONS_CUE_MIN_BYTES};

    let filler = "Detailed reference paragraph explaining protocol behavior. ".repeat(140);
    let md = format!(
        "# Wire Protocol\n\nIntro paragraph.\n\n## Overview\n\n{filler}\n\n## Details\n\nBody.\n\n### Edge Cases\n\n{filler}"
    );

    let outline = extract_outline(&md);
    assert!(outline.has_headings);
    assert!(outline.warning.is_none());
    assert!(outline.content.contains("- # Wire Protocol ("));
    assert!(outline.content.contains("  - ## Overview ("));
    assert!(outline.content.contains("  - ## Details ("));
    assert!(outline.content.contains("    - ### Edge Cases ("));

    // Below threshold -> no cue
    assert!(format_sections_cue(&md, SECTIONS_CUE_MIN_BYTES - 1, Surface::CliFetch).is_none());
    // Above threshold -> cue spelled per surface
    let cli_cue = format_sections_cue(&md, md.len(), Surface::CliFetch).unwrap();
    assert!(cli_cue.starts_with("Sections ("));
    assert!(cli_cue.contains("Overview ("), "{cli_cue}");
    assert!(cli_cue.contains("| Details ("), "{cli_cue}");
    assert!(cli_cue.contains("--section <heading>, --focus <query>, or --outline"));

    let mcp_cue = format_sections_cue(&md, md.len(), Surface::McpFetch).unwrap();
    assert!(mcp_cue.contains("sections=[\"<heading>\"], focus=\"<query>\", or outline=true"));

    // Document with no headings -> explicit comment + warning, no sections cue
    let bare = "Just plain prose without headings.\n".repeat(400);
    let bare_outline = extract_outline(&bare);
    assert!(!bare_outline.has_headings);
    assert!(bare_outline.warning.is_some());
    assert!(bare_outline.content.contains("no Markdown headings"));
    assert!(format_sections_cue(&bare, bare.len(), Surface::CliFetch).is_none());
}

#[test]
fn markdown_projections_share_setext_and_atx_heading_boundaries() {
    use pleb::arguments::Surface;
    use pleb::extract::{extract_outline, format_sections_cue};

    let filler = "A paragraph with enough text to trigger a sections cue. ".repeat(240);
    let markdown = format!(
        "Guide\n=\n\nIntroduction.\n\n---\n\n  Details\n   --- \t\n\n    # indented comment\n\t# tab comment\n\n{filler}\n\n```markdown\n# Fenced heading\n\nFenced Setext\n====\n```\n\n   ## Appendix\n\nAppendix body."
    );
    let outline = extract_outline(&markdown);
    assert_eq!(outline.content.lines().count(), 3, "{}", outline.content);
    assert!(outline.content.contains("- # Guide ("));
    assert!(outline.content.contains("- ## Details ("));
    assert!(outline.content.contains("- ## Appendix ("));

    let url = Url::parse("https://example.org/guide.md").unwrap();
    let section = |heading: &str| {
        let doc = extract_document(
            &markdown,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                sections: vec![heading.into()],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(doc.warning, None);
        doc.content
    };
    let guide = section("Guide");
    assert!(guide.starts_with("# Guide\n\nIntroduction.\n\n---"));
    assert!(guide.contains("## Appendix\n\nAppendix body."));
    let details = section("Details");
    assert!(details.starts_with("## Details\n\n    # indented comment\n\t# tab comment"));
    assert!(!details.contains("Appendix body."));

    let cue = format_sections_cue(&markdown, markdown.len(), Surface::CliFetch).unwrap();
    assert!(cue.contains("3 headings): Details ("), "{cue}");
    assert!(cue.contains("| Appendix ("), "{cue}");
}

#[test]
fn setext_scanner_rejects_non_heading_blocks() {
    use pleb::extract::extract_outline;

    for preceding in [
        "prose on the first line\nprose on the second line\n",
        "> Quoted text",
        "- List item",
        "* List item",
        "+ List item",
        "10. List item",
        "2) List item",
        "| Table cell |",
        "* * *",
        "    Indented code",
        "\tIndented code",
    ] {
        let markdown = format!("{preceding}\n---\n\n## Real heading");
        let outline = extract_outline(&markdown);
        assert_eq!(
            outline.content.lines().count(),
            1,
            "{markdown}\n{}",
            outline.content
        );
        assert!(outline.content.starts_with("- ## Real heading ("));
    }
    let leading_rule = "---\n\nHeading after rule\n---\n\nBody";
    let outline = extract_outline(leading_rule);
    assert!(outline.content.starts_with("- ## Heading after rule ("));

    let frontmatter = "---\ntitle: Guide\n\nsummary: Metadata only\n---\n\n## Heading";
    let outline = extract_outline(frontmatter);
    assert_eq!(outline.content.lines().count(), 1, "{}", outline.content);
    assert!(outline.content.starts_with("- ## Heading ("));
}

#[test]
fn truncated_markdown_retains_whole_document_sections_cue() {
    use pleb::arguments::Surface;
    use pleb::extract::{format_sections_cue, SECTIONS_CUE_MIN_BYTES};

    let filler = "Details about the document. ".repeat(500);
    let markdown = format!("# Guide\n\n{filler}\n\n## Setup\n\nInstall.\n\n## Usage\n\nRun.");
    assert!(markdown.len() >= SECTIONS_CUE_MIN_BYTES);
    let url = Url::parse("https://example.org/guide.md").unwrap();
    let options = ExtractOptions {
        max_bytes: Some(2000),
        ..Default::default()
    };
    let doc = extract_document(&markdown, &url, Some("text/markdown"), &options).unwrap();
    assert!(doc.truncated);
    assert!(doc.content.len() <= 2000);
    assert!(!doc.content.contains("## Setup"));

    let cue = options
        .sections_cue(
            doc.pre_slice_sections.as_ref(),
            &doc.content,
            Surface::CliExtract,
        )
        .unwrap();
    assert_eq!(
        Some(&cue),
        format_sections_cue(&markdown, markdown.len(), Surface::CliExtract).as_ref()
    );
    assert!(cue.contains("3 headings): Setup ("), "{cue}");
    assert!(cue.contains("| Usage ("), "{cue}");
}

#[test]
fn section_miss_respects_small_byte_budgets_without_continuation() {
    let url = Url::parse("https://example.org/guide.md").unwrap();
    for max in [8, 32] {
        let doc = extract_document(
            "# Document\n\nContent",
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                sections: vec!["Absent section".into()],
                max_bytes: Some(max),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(doc.content.len() <= max, "{:?}", doc.content);
        assert!(doc.truncated);
        assert!(doc.next_offset.is_none());
        assert!(doc.warning.unwrap().contains("not found"));
    }
}

#[test]
fn assembled_resource_manifest_follows_concealed_unicode_policy() {
    let url = Url::parse("https://example.org/docs").unwrap();
    let body = "<title>Gu\u{2066}ide</title><main><h1>Downloads</h1><p>Download the
                <a href='/manual.pdf'>Re\u{2066}ference</a> for the complete instructions.</p></main>";
    for scope in [ExtractionScope::Clean, ExtractionScope::Full] {
        let options = ExtractOptions {
            scope,
            ..Default::default()
        };
        let mut doc = extract_document(body, &url, Some("text/html"), &options).unwrap();
        finalize_extracted_document(&mut doc, &options, true).unwrap();
        let (_, manifest) = doc.content.split_once("## Linked Resources").unwrap();
        let expected_label = if scope == ExtractionScope::Clean {
            "Reference"
        } else {
            "Re\u{2066}ference"
        };
        let expected_title = if scope == ExtractionScope::Clean {
            "Guide"
        } else {
            "Gu\u{2066}ide"
        };
        assert!(manifest.contains(expected_label), "{manifest}");
        assert_eq!(
            manifest.contains('\u{2066}'),
            scope == ExtractionScope::Full
        );
        assert_eq!(doc.title.as_deref(), Some(expected_title));
    }
}

#[tokio::test]
async fn bare_pdf_outline_lists_pages_without_body() {
    use pleb::extract::pdf::extract_pdf_supervised;
    let pdf = common::build_minimal_text_pdf(&["First page text", "Second page text"]);
    let result = extract_pdf_supervised(
        &pdf,
        &ExtractOptions {
            outline: true,
            ..Default::default()
        },
        Some(std::path::Path::new(env!("CARGO_BIN_EXE_pleb"))),
    )
    .await
    .unwrap();
    let lines = result.document.content.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].starts_with("- ## Page 1 ("));
    assert!(lines[1].starts_with("- ## Page 2 ("));
}

#[tokio::test]
async fn pdf_text_follows_concealed_unicode_policy_without_projection() {
    use pleb::extract::pdf::extract_pdf_supervised;
    let mapping =
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CMapType 2 def\n\
        1 begincodespacerange\n<00> <FF>\nendcodespacerange\n\
        1 beginbfchar\n<58> <2066>\nendbfchar\nendcmap\n\
        CMapName currentdict /CMap defineresource pop\nend\nend\n";
    let pdf = common::build_text_pdf(&["ReXference"], Some(mapping));
    for (scope, format, expected) in [
        (ExtractionScope::Clean, OutputFormat::Markdown, "Reference"),
        (
            ExtractionScope::Full,
            OutputFormat::Markdown,
            "Re\u{2066}ference",
        ),
        (
            ExtractionScope::Clean,
            OutputFormat::Html,
            "Re\u{2066}ference",
        ),
    ] {
        let result = extract_pdf_supervised(
            &pdf,
            &ExtractOptions {
                scope,
                format,
                ..Default::default()
            },
            Some(std::path::Path::new(env!("CARGO_BIN_EXE_pleb"))),
        )
        .await
        .unwrap();
        assert!(
            result.document.content.contains(expected),
            "{scope:?}/{format:?}: {:?}",
            result.document.content
        );
    }
}

#[tokio::test]
async fn openapi_operation_selection_and_outline_reach_beyond_overview_cap() {
    let paths = (0..900)
        .map(|index| {
            (
                format!("/p{index:04}"),
                serde_json::json!({"get": {
                    "operationId": format!("operation{index}"),
                    "description": "Read the record and its linked objects. ".repeat(7),
                    "responses": {"200": {"description": "Found"}}
                }}),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let body = serde_json::json!({
        "openapi": "3.1.0", "paths": paths,
        "components": {"schemas": {"LastRecord": {"type": "string"}}},
    })
    .to_string();
    assert!(body.len() < 4 * 1024 * 1024);
    let url = Url::parse("https://api.example.org/openapi.json").unwrap();
    let overview = extract_document(
        &body,
        &url,
        Some("application/json"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(overview.truncated);
    assert!(!overview.content.contains("## GET /p0899"));

    let selected = ExtractOptions {
        sections: vec!["get /P0899".into()],
        ..Default::default()
    };
    let section = extract_document(&body, &url, Some("application/json"), &selected).unwrap();
    assert!(section.content.starts_with("## GET /p0899\n"));
    assert!(section.content.contains("operation899"));
    assert!(!section.content.contains("## GET /p0898"));
    assert_eq!(section.warning, None);
    assert!(!section.truncated);

    let multi = ExtractOptions {
        sections: ["Schemas", "GET /p0899", "Missing"]
            .map(str::to_owned)
            .to_vec(),
        ..Default::default()
    };
    let document = extract_document(&body, &url, Some("application/json"), &multi).unwrap();
    let (operation, schemas) = document.content.split_once("\n\n## Schemas").unwrap();
    assert!(operation.starts_with("## GET /p0899"));
    assert!(schemas.contains("LastRecord"));
    assert_eq!(document.section_matches[1].content_bytes, operation.len());
    assert_eq!(
        document.section_matches[0].content_bytes,
        "## Schemas".len() + schemas.len()
    );
    assert!(!document.section_matches[2].matched);
    assert!(!document.truncated);

    let full = extract_document(
        &body,
        &url,
        Some("application/json"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            ..multi.clone()
        },
    )
    .unwrap();
    assert_eq!(full.content, document.content);
    assert_eq!(full.section_matches, document.section_matches);

    let budgeted = extract_document(
        &body,
        &url,
        Some("application/json"),
        &ExtractOptions {
            sections: ["OpenAPI Specification", "Schemas", "GET /p0899", "Missing"]
                .map(str::to_owned)
                .to_vec(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(budgeted.content.len() <= 128 * 1024);
    assert!(budgeted.truncated);
    for section in &budgeted.section_matches[1..3] {
        assert!(section.matched && section.truncated);
        assert_eq!(section.content_bytes, 0);
    }
    assert!(!budgeted.section_matches[3].matched);

    let outline = ExtractOptions {
        outline: true,
        ..Default::default()
    };
    let doc = extract_document(&body, &url, Some("application/json"), &outline).unwrap();
    assert!(doc.content.starts_with("- # OpenAPI Specification ("));
    assert!(doc.content.contains("  - ## GET /p0899 ("));
    assert_eq!(doc.content.matches("  - ## GET /p").count(), 900);
    assert_eq!(doc.warning, None);
    assert!(!doc.truncated);
    assert!(doc.next_offset.is_none());

    let limited = ExtractOptions {
        max_bytes: Some(128),
        ..outline
    };
    let Ok(offline) = pleb::fetch::extract_offline_bytes(
        body.as_bytes(),
        &url,
        "application/json".into(),
        &limited,
        true,
        None,
    )
    .await
    else {
        panic!("offline OpenAPI extraction failed");
    };
    assert!(offline
        .document
        .content
        .starts_with("- # OpenAPI Specification ("));
    assert!(offline.document.content.len() <= 128);
    assert!(offline.document.truncated);
    assert!(offline.document.next_offset.is_none());
    let Ok(offline) = pleb::fetch::extract_offline_bytes(
        body.as_bytes(),
        &url,
        "application/json".into(),
        &selected,
        false,
        None,
    )
    .await
    else {
        panic!("offline OpenAPI extraction failed");
    };
    assert_eq!(offline.document.content, section.content);
}

#[test]
fn openapi_discloses_skipped_path_references() {
    let url = Url::parse("https://api.example.org/openapi.json").unwrap();
    for (reference, reason) in [
        ("https://elsewhere.example.org/paths.json", "external ref"),
        ("#/paths/~1missing", "unresolved ref"),
        ("#/paths/~1skipped", "cyclic ref"),
        ("#/components/pathItems/First", "ref depth limit"),
    ] {
        let body = serde_json::json!({
            "openapi": "3.1.0",
            "paths": {"/skipped": {"$ref": reference}},
            "components": {"pathItems": {
                "First": {"$ref": "#/components/pathItems/Second"},
                "Second": {"$ref": "#/components/pathItems/Third"},
                "Third": {"$ref": "#/components/pathItems/Fourth"},
                "Fourth": {"$ref": "#/components/pathItems/Fifth"},
                "Fifth": {"get": {}}
            }}
        })
        .to_string();
        let doc = extract_document(
            &body,
            &url,
            Some("application/json"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(doc.content.contains("/skipped"), "{}", doc.content);
        assert!(doc.content.contains(reason), "{}", doc.content);
        assert!(doc.warning.unwrap().contains("1 unresolved Path Item"));
    }
}

#[test]
fn openapi_inherits_security_with_explicit_operation_override() {
    let body = r#"{
        "openapi":"3.1.0",
        "security":[{"catalogAuth":["read"]}],
        "paths":{"/items":{"get":{},"post":{"security":[]}}}
    }"#;
    let url = Url::parse("https://api.example.org/openapi.json").unwrap();
    for (method, security) in [("GET", "catalogAuth (read)"), ("POST", "none")] {
        let options = ExtractOptions {
            sections: vec![format!("{method} /items")],
            ..Default::default()
        };
        let doc = extract_document(body, &url, Some("application/json"), &options).unwrap();
        assert!(
            doc.content.contains(&format!("Security: {security}")),
            "{}",
            doc.content
        );
    }
}

#[test]
fn openapi_nullable_array_object_and_map_shortcuts_keep_null() {
    let body = r#"{
        "openapi":"3.1.0",
        "paths":{},
        "components":{"schemas":{
            "Record":{"type":["object","null"],"required":["id"],"properties":{"id":{"type":"string"}}},
            "Names":{"type":["array","null"],"items":{"type":"string"}},
            "Labels":{"type":"object","nullable":true,"additionalProperties":{"type":"string"}}
        }}
    }"#;
    let url = Url::parse("https://api.example.org/openapi.json").unwrap();
    let doc = extract_document(
        body,
        &url,
        Some("application/json"),
        &ExtractOptions::default(),
    )
    .unwrap();
    let rendered = doc.content.replace("\\|", "|");
    for shape in [
        "{id*: string} | null",
        "string[] | null",
        "map<string, string> | null",
    ] {
        assert!(rendered.contains(shape), "missing {shape}: {}", doc.content);
    }
}

#[test]
fn openapi_outline_matches_markdown_outline_and_bounds_large_heading_sets() {
    let overview = extract_openapi_fixture(&ExtractOptions::default());
    let outline = extract_openapi_fixture(&ExtractOptions {
        outline: true,
        ..Default::default()
    });
    assert_eq!(outline, pleb::extract::extract_outline(&overview).content);
    let schemas = extract_openapi_fixture(&ExtractOptions {
        sections: vec!["Schemas".into()],
        ..Default::default()
    });
    assert!(schemas.starts_with("## Schemas\n"));

    let paths = (0..900)
        .map(|index| {
            (
                format!("/p{index:04}/{}", "segment/".repeat(25)),
                serde_json::json!({"get": {}}),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let body = serde_json::json!({"openapi": "3.1.0", "paths": paths}).to_string();
    let doc = extract_document(
        &body,
        &Url::parse("https://api.example.org/openapi.json").unwrap(),
        Some("application/json"),
        &ExtractOptions {
            outline: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(doc.content.len() <= 128 * 1024);
    assert!(doc.truncated);
    assert_eq!(
        doc.warning.as_deref(),
        Some("JSON projection truncated to bounded output limits")
    );
    assert!(doc.next_offset.is_none());
    for (idx, line) in doc.content.lines().enumerate() {
        assert!(line.ends_with(&format!(") [#{}]", idx + 1)), "{line}");
    }
}

#[test]
fn multi_section_projection_deduplicates_and_accounts_for_delivered_source() {
    let url = Url::parse("https://example.com/guide.md").unwrap();
    let body = "# Guide\n\n## Authentication\n\nConfigure credentials.\n\n### Tokens\n\nRotate secrets.\n\n## Unselected\n\nOmit this.\n\n## Setup\n\nInstall the client.";
    let mut options = ExtractOptions {
        sections: [
            "Setup",
            "Auth",
            "Authentication",
            "Tokens",
            "Auth",
            "Missing",
        ]
        .map(str::to_owned)
        .to_vec(),
        ..Default::default()
    };
    let extract =
        |options: &ExtractOptions| extract_document(body, &url, Some("text/markdown"), options);
    let document = extract(&options).unwrap();
    let parent = "## Authentication\n\nConfigure credentials.";
    let child = "### Tokens\n\nRotate secrets.";
    let setup = "## Setup\n\nInstall the client.";
    assert_eq!(document.content, format!("{parent}\n\n{child}\n\n{setup}"));
    assert_eq!(
        document
            .section_matches
            .iter()
            .map(|section| section.selector.as_str())
            .collect::<Vec<_>>(),
        [
            "Setup",
            "Auth",
            "Authentication",
            "Tokens",
            "Auth",
            "Missing"
        ]
    );
    assert_eq!(
        document
            .section_matches
            .iter()
            .map(|section| section.content_bytes)
            .collect::<Vec<_>>(),
        [
            setup.len(),
            parent.len() + child.len(),
            parent.len() + child.len(),
            child.len(),
            parent.len() + child.len(),
            0
        ]
    );
    assert!(!document.section_matches[5].matched);

    options.max_bytes = Some(1);
    let cut = extract(&options).unwrap();
    assert_eq!(cut.content, "#");
    assert!(cut.truncated);
    assert_eq!(cut.next_offset, None);
    assert_eq!(cut.slice_origin, Default::default());
    assert!(cut.section_matches[0].matched && cut.section_matches[0].truncated);
    assert_eq!(cut.section_matches[0].content_bytes, 0);
    assert_eq!(cut.section_matches[1].content_bytes, 1);
    assert!(!cut.section_matches[5].matched && !cut.section_matches[5].truncated);
}

#[test]
fn multi_section_fence_cut_counts_only_delivered_source_bytes() {
    let url = Url::parse("https://example.com/guide.md").unwrap();
    let body = format!(
        "## Example\n\n```text\n{}\n```\n\n## End\n\nDone",
        "é".repeat(100)
    );
    let document = extract_document(
        &body,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            sections: vec!["Example".into(), "End".into()],
            max_bytes: Some(90),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(document.content.len() <= 90);
    assert!(open_fence_at(&document.content, document.content.len()).is_none());
    let delivered = document.section_matches[0].content_bytes;
    assert!(body.is_char_boundary(delivered));
    assert!(document.content.starts_with(&body[..delivered]));
    assert!(document.content.len() > delivered);
    assert!(document.section_matches[1].matched && document.section_matches[1].truncated);
    assert_eq!(document.section_matches[1].content_bytes, 0);
}

#[tokio::test]
async fn multi_section_projects_bare_pdf_pages_in_document_order() {
    let pdf = common::build_text_pdf(&["First page text", "Second page text"], None);
    let url = Url::parse("https://example.com/document.pdf").unwrap();
    let Ok(result) = pleb::fetch::extract_offline_bytes(
        &pdf,
        &url,
        "application/pdf".into(),
        &ExtractOptions {
            sections: vec!["Page 2".into(), "Page 1".into()],
            ..Default::default()
        },
        false,
        Some(std::path::Path::new(env!("CARGO_BIN_EXE_pleb"))),
    )
    .await
    else {
        panic!("bare PDF extraction failed")
    };
    let document = result.document;
    assert!(
        document.content.find("First page text").unwrap()
            < document.content.find("Second page text").unwrap()
    );
    assert_eq!(document.section_matches[0].selector, "Page 2");
    assert!(document
        .section_matches
        .iter()
        .all(|section| section.matched && !section.truncated && section.content_bytes > 0));
}

#[test]
fn resource_kind_filter_preserves_identifiers_order_and_inline_images() {
    let url = Url::parse("https://example.com/guide").unwrap();
    let html = "<main><h1>Guide</h1><p>Read the manuals.</p><img width='800' height='400' src='/arch.png' alt='Architecture diagram'><p><a href='/one.pdf'>First manual</a> and <a href='/two.pdf'>Second manual</a></p></main>";
    let all = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    let options = ExtractOptions {
        resource_kinds: vec![ResourceKind::Document],
        ..Default::default()
    };
    let document = extract_document(html, &url, Some("text/html"), &options).unwrap();
    assert_eq!(document.content, all.content);
    assert!(document.content.contains("![Architecture diagram]"));
    assert_eq!(document.resources.len(), 2);
    assert_eq!(
        document
            .resources
            .iter()
            .map(|resource| (&resource.url, &resource.identifier))
            .collect::<Vec<_>>(),
        all.resources
            .iter()
            .filter(|resource| resource.kind == ResourceKind::Document)
            .map(|resource| (&resource.url, &resource.identifier))
            .collect::<Vec<_>>(),
    );
    assert!(document
        .resources
        .iter()
        .all(|resource| resource.identifier == resource_identifier(&resource.url)));
}

#[test]
fn fence_only_slice_does_not_offer_continuation() {
    for (source, offset) in [
        ("\n\n```rust\nfn main() {}\n```", 0),
        (
            "```rust\n// earlier line\nfn main() {}\n```",
            "```rust\n// earlier line\n".len(),
        ),
    ] {
        let mut document = pleb::extract::ExtractedDocument {
            content: source.to_owned(),
            ..Default::default()
        };
        finalize_extracted_document(
            &mut document,
            &ExtractOptions {
                max_bytes: Some(22),
                offset,
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(document.content, "[... truncated]");
        assert!(document.truncated);
        assert_eq!(document.next_offset, None);
        assert_eq!(document.slice_origin.start_offset, offset);
        assert_eq!(document.slice_origin.source_bytes, 0);
        assert_eq!(document.slice_origin.prefix_bytes, 0);
    }
}

#[test]
fn text_slice_excludes_skipped_newline_from_delivered_bytes() {
    let options = ExtractOptions {
        format: OutputFormat::Text,
        ..Default::default()
    };
    let mut document = pleb::extract::ExtractedDocument {
        content: "abcdef\nremaining line".to_owned(),
        ..Default::default()
    };
    finalize_extracted_document(
        &mut document,
        &ExtractOptions {
            max_bytes: Some(6),
            ..options
        },
        false,
    )
    .unwrap();
    assert_eq!(document.content, "abcdef");
    assert!(document.truncated);
    assert_eq!(document.next_offset, Some(7));
    assert_eq!(document.slice_origin.source_bytes, 6);
}

#[test]
fn openapi_empty_operation_fits_without_unused_blank_lines() {
    let url = Url::parse("https://example.com/openapi.json").unwrap();
    for max_bytes in [9, 12] {
        let document = extract_document(
            r#"{"openapi":"3.1.0","paths":{"/a":{"get":{}}}}"#,
            &url,
            Some("application/json"),
            &ExtractOptions {
                sections: vec!["GET /a".into(), "Missing".into()],
                max_bytes: Some(max_bytes),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(document.content, "## GET /a");
        assert!(!document.truncated);
        let operation = &document.section_matches[0];
        assert!(operation.matched);
        assert!(!operation.truncated);
        assert_eq!(operation.content_bytes, 9);
        assert!(!document.section_matches[1].matched);
    }
}

#[test]
fn openapi_clipping_marks_only_the_affected_section() {
    let url = Url::parse("https://example.com/openapi.json").unwrap();
    let body = serde_json::json!({
        "openapi": "3.1.0",
        "paths": {
            "/a": {"get": {"description": "x".repeat(400)}},
            "/b": {"get": {"summary": "A complete operation"}}
        }
    });
    let document = extract_document(
        &body.to_string(),
        &url,
        Some("application/json"),
        &ExtractOptions {
            sections: vec!["GET /a".into(), "GET /b".into()],
            max_bytes: Some(1024),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(document.truncated);
    assert!(document.content.contains(&format!("{}…", "x".repeat(320))));
    assert!(document.section_matches[0].truncated);
    assert!(!document.section_matches[1].truncated);
    assert!(document.section_matches[1].content_bytes > 9);
}

#[test]
fn extract_arguments_reject_selection_conflicts_before_extraction() {
    use pleb::arguments::extract::ExtractArguments;
    use pleb::arguments::Surface;
    let reject = |arguments: serde_json::Value| {
        ExtractArguments::from_map(arguments.as_object().unwrap())
            .and_then(ExtractArguments::validate)
            .unwrap_err()
            .render(Surface::McpExtract)
    };
    assert_eq!(
        reject(serde_json::json!({"sections": ["Auth", "Setup"], "offset": 1})),
        "'offset' cannot be combined with more than one of 'sections'"
    );
    assert_eq!(
        reject(serde_json::json!({"sections": [" \t "]})),
        "invalid 'sections[0]': must not be blank"
    );
    assert_eq!(
        reject(serde_json::json!({"sections": vec!["Auth"; 17]})),
        "'sections' accepts at most 16 selectors"
    );
}

#[tokio::test]
async fn offline_markdown_keeps_structure_after_a_leading_html_banner() {
    let url = Url::parse("https://example.com/README.md").unwrap();
    let (_, markdown) = include_str!("corpus/ratchet_markdown_html_banner.html")
        .split_once('\n')
        .unwrap();
    for (opening, closing) in [
        ("div align=\"center\"", "div"),
        ("main", "main"),
        ("article", "article"),
        ("section", "section"),
    ] {
        let markdown = markdown
            .replace("<div align=\"center\">", &format!("<{opening}>"))
            .replace("</div>", &format!("</{closing}>"));
        let result = pleb::fetch::extract_offline_bytes(
            markdown.as_bytes(),
            &url,
            "text/markdown".into(),
            &ExtractOptions::default(),
            false,
            None,
        )
        .await
        .unwrap_or_else(|_| panic!("extract Markdown with a {closing} banner"));
        assert_eq!(result.content_type, "text/markdown");
        assert!(result
            .document
            .content
            .contains("## Features\n\n- Fast\n- Local\n\n```sh\necho hello\n```"));
    }
}

#[test]
fn markdown_comment_and_raw_html_headings_stay_out_of_projections() {
    use pleb::extract::extract_outline;

    let markdown = concat!(
        "<!-- # Hidden inline heading -->\n",
        "<!--\n# Hidden title\nHidden Setext\n===\n<h1>Hidden HTML title</h1>\n-->\n",
        "<script>\n# Hidden script heading\n\nFake Setext\n===\n</script>\n",
        "<div><!-- note -->\n# Hidden div heading\n</div>\n\n",
        "# Manual\n\n",
        "```html\n<!--\n# Literal fenced heading\n```\n\n",
        "## Startup <!--\n# Hidden after heading text\n-->\n\nStart here.\n\n",
        "<!-- first --> <!--\n## Hidden peer\nHidden Setext peer\n---\n-->\n",
        "## Health checks\n\nCheck status.\n",
    );
    let outline = extract_outline(markdown);
    assert_eq!(outline.content.lines().count(), 3, "{}", outline.content);
    for heading in ["# Manual", "## Startup", "## Health checks"] {
        assert!(outline.content.contains(heading));
    }
    let url = Url::parse("https://example.com/manual.md").unwrap();
    let section = |selector: &str| {
        extract_document(
            markdown,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                sections: vec![selector.to_owned()],
                ..Default::default()
            },
        )
        .unwrap()
    };
    let startup = section("Startup");
    assert_eq!(startup.title.as_deref(), Some("Manual"));
    assert_eq!(startup.content, "## Startup\n\nStart here.");
    assert!(section("Hidden peer").content.contains("not found"));
    assert!(section("Manual")
        .content
        .contains("```html\n<!--\n# Literal fenced heading\n```"));
    assert_eq!(
        section("Health checks").content,
        "## Health checks\n\nCheck status."
    );
}

#[test]
fn markdown_reference_flags_keep_only_definitions_with_surviving_uses() {
    let markdown = concat!(
        "# Manual\n\n",
        "[Guide][ shared   label ] and ![diagram][SHARED LABEL].\n\n",
        "[Guide page][] and [Index].\n\n",
        "![Badge][] and ![Logo].\n\n",
        "[![nested][Logo]](/home) and `[unused]` and [undefined][missing].\n\n",
        "<!--\n[comment-only]: ./comment.md\n[unused]\n-->\n\n",
        "```md\n[fence-only]: ./fence.md\n[unused]\n```\n\n",
        "[comment-only] and [fence-only].\n\n",
        "[Shared Label]: ./shared.md\n",
        "[Guide page]: ./guide.md\n",
        "[Index]: index\n",
        "[Badge]: ./badge.png\n",
        "[Logo]: ./logo.png\n",
        "[unused]: ./unused.md\n",
    );
    let url = Url::parse("https://example.com/manual.md").unwrap();
    for (include_links, include_images) in
        [(true, true), (true, false), (false, true), (false, false)]
    {
        let doc = extract_document(
            markdown,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                include_links,
                include_images,
                ..Default::default()
            },
        )
        .unwrap();
        let content = doc.content;
        assert_eq!(content.contains("[Guide][ shared   label ]"), include_links);
        assert_eq!(
            content.contains("[Guide page][] and [Index]."),
            include_links
        );
        assert_eq!(content.contains("[Guide page]: https://"), include_links);
        assert_eq!(content.contains("[Index]: https://"), include_links);
        assert_eq!(content.contains("![diagram][SHARED LABEL]"), include_images);
        assert_eq!(content.contains("![Badge][] and ![Logo]."), include_images);
        assert_eq!(content.contains("[Badge]: https://"), include_images);
        assert_eq!(content.contains("[Logo]: https://"), include_images);
        assert_eq!(
            content.contains("[Shared Label]: https://"),
            include_links || include_images
        );
        assert_eq!(
            content.contains("unused.md"),
            include_links || include_images
        );
        assert!(content.contains("[undefined][missing]"));
        assert!(content.contains("[comment-only] and [fence-only]"));
        if !include_links {
            assert!(content.contains("Guide and"));
            assert!(content.contains("Guide page and Index."));
        }
    }
}

#[test]
fn markdown_titles_and_headings_keep_visible_text_around_inline_comments() {
    let markdown = concat!(
        "<div align=\"center\"><!-- note -->\n",
        "    <!-- <h1>Hidden title</h1> -->\n",
        "    <script>\n    <h1>Script title</h1>\n    </script>\n",
        "## Bogus heading\n",
        "<h1>Visible title</h1>\n",
        "</div>\n\n",
        "## A <!-- note --> B\n\nATX body.\n\n",
        "C <!-- note --> D\n---\n\nSetext body.\n"
    );
    let url = Url::parse("https://example.com/README.md").unwrap();
    let document = extract_document(
        markdown,
        &url,
        Some("text/markdown"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(document.title.as_deref(), Some("Visible title"));
    let outline = pleb::extract::extract_outline(&document.content);
    assert_eq!(outline.content.lines().count(), 2, "{}", outline.content);
    for label in ["## A B", "## C D"] {
        assert!(outline.content.contains(label), "{}", outline.content);
    }
}

#[test]
fn markdown_reference_lookahead_preserves_definitions_and_rewrites_independent_links() {
    let markdown = concat!(
        "- First item\n\n",
        "      [Indented][deep]\n\n",
        "    [Continuation][cont]\n\n",
        "[ordinary][text](/there) [![Sample][img]][unknown] [STRASSE]\n\n",
        "[deep]: destination\n",
        "[cont]: cont.md\n",
        "[unused]: destination\n",
        "[img]: ./sample.png\n",
        "[Straße]: ./guide.md\n",
    );
    let url = Url::parse("https://example.com/README.md").unwrap();
    let extract = |include_links, include_images| {
        extract_document(
            markdown,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                include_links,
                include_images,
                ..Default::default()
            },
        )
        .unwrap()
        .content
    };
    let all = extract(true, true);
    assert!(all.contains("[deep]: destination"), "{all}");
    assert!(all.contains("[cont]: https://example.com/cont.md"), "{all}");
    assert!(all.contains("[unused]: destination"), "{all}");
    assert!(
        all.contains("[ordinary][text](https://example.com/there)"),
        "{all}"
    );
    assert!(
        all.contains("[Straße]: https://example.com/guide.md"),
        "{all}"
    );
    let links = extract(true, false);
    assert!(!links.contains("![Sample]"), "{links}");
    assert!(!links.contains("[img]:"), "{links}");
    let neither = extract(false, false);
    assert!(!neither.contains("[unused]:"), "{neither}");
    assert!(neither.contains("[ordinary]text"), "{neither}");
    assert!(neither.contains("STRASSE"), "{neither}");
}

#[test]
fn focus_reports_truncation_when_only_the_preamble_is_discarded() {
    let markdown = format!(
        "{}\n\n## Protocol\n\nRecovery instructions.",
        "Introduction. ".repeat(24)
    );
    let (focused, truncated) =
        pleb::extract::focus::focus_document(&markdown, "recovery", 200, true);
    assert_eq!(focused, "## Protocol\n\nRecovery instructions.");
    assert!(truncated);
}

#[test]
fn focus_projection_scales_to_a_large_manual_with_an_exact_budget() {
    use std::fmt::Write;

    use pleb::extract::focus::focus_document;

    let mut manual = String::from("# Manual\n\nOperator documentation.\n");
    for index in 0..800 {
        writeln!(
            manual,
            "\n## Section {index:03}\n\n{}",
            "Background material. ".repeat(9)
        )
        .unwrap();
        if index % 100 == 99 {
            writeln!(
                manual,
                "\n### Repair {index:03}\n\nquartz recovery instructions."
            )
            .unwrap();
        }
    }
    let budget = 2200;
    let (focused, truncated) = focus_document(&manual, "quartz recovery", budget, true);
    assert!(truncated);
    assert_eq!(focused.len(), 2018);
    assert!(focused.len() <= budget);
    assert!(focused.contains("## Section 099"));
    assert!(focused.contains("### Repair 099"));
    assert!(focused.contains("<!-- Collapsed sections:"));
    assert!(focused.find("### Repair 099") < focused.find("### Repair 199"));
    assert_eq!(
        focus_document(&manual, "quartz recovery", budget, true).0,
        focused
    );
}

#[test]
fn react_streaming_ssr_resolves_nested_segments_safely_with_inverse_guards() {
    let url = Url::parse("https://forum.example.org/posts/1").unwrap();
    let html = r#"<!doctype html>
<html>
<head><title>Nested Stream</title></head>
<body>
  <main>
    <!--$?--><template id="B:5"></template>
    <div class="skeleton">Skeleton placeholder</div>
    <!--/$-->
    <p>Docs note: calling <code>$RC("B:99","S:99")</code> in prose stays literal.</p>
  </main>
  <div hidden id="S:5"><template id="P:b"></template><template id="P:c"></template></div>
  <div hidden id="S:b"><h1>Nested Stream</h1></div>
  <script>$RS("S:b","P:b")</script>
  <div hidden id="S:c">
    <p>Streamed segment body arrived cleanly.</p>
    <!--$?--><template id="B:e"></template><span>Inner skeleton</span><!--/$-->
  </div>
  <script>$RS("S:c","P:c")</script>
  <script>$RC("B:5","S:5")</script>
  <div hidden id="S:e"><p>Nested suspense comment rendered.</p></div>
  <script>$RC("B:e","S:e")</script>
  <div hidden id="S:cycle"><template id="B:cycle"></template><p>Cyclic</p></div>
  <script>$RC("B:cycle","S:cycle")</script>
</body>
</html>"#;

    let doc = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            scope: ExtractionScope::Article,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(doc
        .content
        .contains("Streamed segment body arrived cleanly."));
    assert!(doc.content.contains("Nested suspense comment rendered."));
    assert!(doc.content.contains(r#"$RC("B:99","S:99")"#));
    assert!(!doc.content.contains("Skeleton placeholder"));
    assert!(!doc.content.contains("Inner skeleton"));
    assert!(!doc.content.contains("Cyclic"));
}

#[test]
fn cloudflare_email_decoding_restores_addresses_and_drops_share_queries_across_formats() {
    let url = Url::parse("https://news.example.com/post").unwrap();
    let html = r#"<!doctype html><html><head><title>CF Email</title></head><body><main><article>
        <h1>CF Email</h1>
        <p>Account <a href="/cdn-cgi/l/email-protection" class="__cf_email__" data-cfemail="c6a0afa7b28680929ee8a5a9ab">[email&#160;protected]</a> failed to reconcile.</p>
        <p>Write <a href="/cdn-cgi/l/email-protection#c6a0afa7b28680929ee8a5a9ab">accounting support</a> for logs.</p>
        <p><a href="/cdn-cgi/l/email-protection#2a15595f48404f495e176243">Share by email</a></p>
        <p>Bad hex stays intact: <span data-cfemail="zz">fallback text</span>.</p>
    </article></main></body></html>"#;

    let md = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            format: OutputFormat::Markdown,
            scope: ExtractionScope::Article,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        md.content
            .contains("Account fiat@FTX.com failed to reconcile."),
        "{}",
        md.content
    );
    assert!(
        md.content
            .contains("[accounting support](mailto:fiat@FTX.com)"),
        "{}",
        md.content
    );
    assert!(!md.content.contains("Share by email"), "{}", md.content);
    assert!(!md.content.contains("email-protection"), "{}", md.content);
    assert!(md.content.contains("fallback text"), "{}", md.content);

    let txt = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            format: OutputFormat::Text,
            scope: ExtractionScope::Article,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        txt.content
            .contains("Account fiat@FTX.com failed to reconcile."),
        "{}",
        txt.content
    );
    assert!(!txt.content.contains("Share by email"), "{}", txt.content);
}

#[test]
fn sections_cue_shows_sizes_word_wraps_and_supports_numeric_selectors_and_focus_skips_toc() {
    use pleb::arguments::Surface;
    use pleb::extract::focus::focus_document;
    use pleb::extract::{format_sections_cue, SECTIONS_CUE_MIN_BYTES};

    let long_heading = "Effective Altruist Leaders Were Warned Repeatedly About Risk Governance Controls Years Earlier";
    let body = "Substantive governance analysis paragraph covering ledger controls. ".repeat(200);
    let md = format!("# {long_heading}\n\n{body}\n\n## Audit Trail\n\nAudit details.\n\n## Final Settlement\n\nSettlement details.");
    assert!(md.len() >= SECTIONS_CUE_MIN_BYTES);

    let cue = format_sections_cue(&md, md.len(), Surface::CliFetch).unwrap();
    assert!(cue.contains("Audit Trail ("), "{cue}");
    assert!(cue.contains("Final Settlement ("), "{cue}");

    // Word-boundary ellipsis when a single long heading exceeds label cap
    let two_long = format!("## {long_heading}\n\n{body}\n\n## Second Section\n\nBody.");
    let long_cue = format_sections_cue(&two_long, two_long.len(), Surface::CliFetch).unwrap();
    assert!(long_cue.contains('…'), "{long_cue}");
    assert!(!long_cue.contains("Earlier"), "{long_cue}");

    // 1-based `#N` numeric selector selects section N cleanly while exact heading text wins
    let url = Url::parse("https://example.org/doc.md").unwrap();
    let by_index = extract_document(
        &md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            sections: vec!["#3".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(by_index.content.contains("## Final Settlement"));
    assert!(!by_index.content.contains("## Audit Trail"));

    // `--focus` drops a large link-heavy TOC under H1 while keeping the H1 title and matching section
    let mut toc_lines = String::new();
    for i in 1..=25 {
        toc_lines.push_str(&format!(
            "- [Chapter {i}: Table of contents item](#chapter-{i})\n"
        ));
    }
    let filler = "Unrelated background discussion about routine podcast logistics. ".repeat(60);
    let with_toc = format!(
        "# Long Interview Transcript\n\n{toc_lines}\n## Early Career\n\n{filler}\n\n## Disagreements with Founder\n\nDirect explanation of our key governance disagreements and risk appetite."
    );
    let (focused, truncated) = focus_document(
        &with_toc,
        "governance disagreements risk appetite",
        1_000,
        true,
    );
    assert!(truncated);
    assert!(focused.contains("# Long Interview Transcript"), "{focused}");
    assert!(
        focused.contains("## Disagreements with Founder"),
        "{focused}"
    );
    assert!(
        !focused.contains("Chapter 1: Table of contents item"),
        "{focused}"
    );
}

#[test]
fn resource_salience_distinguishes_editorial_photos_from_technical_diagrams() {
    use pleb::extract::{ResourceKind, ResourceSalience};

    let url = Url::parse("https://news.example.com/story").unwrap();
    let html = r#"<!doctype html><html><body><main><article>
        <h1>Court Hearing Update</h1>
        <figure><img src="/img/crest.png" alt=""></figure>
        <figure>
            <img src="/img/courthouse.jpg" width="1200" height="800" alt="Defendant exits building">
            <figcaption>Photograph: Staff — Alameda Research statement in United States court</figcaption>
        </figure>
        <figure>
            <img src="/img/ledger-flow.svg" width="800" height="400" alt="Ledger flow">
            <figcaption>Ledger flow</figcaption>
        </figure>
    </article></main></body></html>"#;

    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert_eq!(doc.resources.len(), 2, "{:#?}", doc.resources);
    assert_eq!(
        doc.resources[0].url,
        "https://news.example.com/img/courthouse.jpg"
    );
    assert_eq!(doc.resources[0].kind, ResourceKind::Image);
    assert_eq!(doc.resources[0].salience, ResourceSalience::Medium);
    assert_eq!(
        doc.resources[1].url,
        "https://news.example.com/img/ledger-flow.svg"
    );
    assert_eq!(doc.resources[1].kind, ResourceKind::Diagram);
    assert_eq!(doc.resources[1].salience, ResourceSalience::High);
}

#[test]
fn declarative_shadow_dom_unwraps_nested_roots_while_keeping_ordinary_templates_inert() {
    let url = Url::parse("https://components.example.dev/spec").unwrap();
    let html = r#"<!doctype html><html><head><title>Shadow Spec</title></head><body>
      <main>
        <h1>Shadow Spec</h1>
        <doc-card>
          <template shadowrootmode="open">
            <section>
              <h2>Outer Shadow Heading</h2>
              <p>Visible content inside open declarative shadow root.</p>
              <inner-widget>
                <template shadowrootmode="closed">
                  <p>Nested closed shadow specification clause.</p>
                </template>
              </inner-widget>
            </section>
          </template>
        </doc-card>
        <template id="row-blueprint">
          <p>Inert template placeholder text must never leak.</p>
        </template>
      </main>
    </body></html>"#;

    for format in [OutputFormat::Markdown, OutputFormat::Text] {
        let doc = extract_document(
            html,
            &url,
            Some("text/html"),
            &ExtractOptions {
                format,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            doc.content.contains("Outer Shadow Heading"),
            "{format:?}: {}",
            doc.content
        );
        assert!(
            doc.content
                .contains("Nested closed shadow specification clause."),
            "{format:?}: {}",
            doc.content
        );
        assert!(
            !doc.content.contains("Inert template placeholder text"),
            "{format:?}: {}",
            doc.content
        );
    }
}

#[test]
fn bootstrap_tabs_gate_inactive_panes_and_rescue_on_reveal_without_false_positive_nav_links() {
    use pleb::extract::{RevealPolicy, UiGateKind, UiGatePresence};

    let url = Url::parse("https://law.example.edu/uscode/18/1343").unwrap();
    let html = r##"<!doctype html><html><head><title>18 U.S.C. 1343</title></head><body>
      <main>
        <h1>18 U.S.C. 1343</h1>
        <ul class="nav nav-tabs">
          <li class="active"><a data-toggle="tab" href="#statute">Statute</a></li>
          <li><a data-bs-toggle="tab" data-bs-target="#notes">Historical Notes</a></li>
        </ul>
        <div class="tab-content">
          <div class="tab-pane active" id="statute">
            <p>Whoever having devised any scheme to defraud by wire transmission.</p>
          </div>
          <div class="tab-pane" id="notes">
            <p>Amended in 2002 to increase statutory maximum penalties.</p>
          </div>
        </div>
      </main>
    </body></html>"##;

    let default_doc =
        extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert!(default_doc.content.contains("scheme to defraud"));
    assert!(!default_doc.content.contains("Amended in 2002"));
    assert_eq!(default_doc.ui_gates.len(), 1, "{:#?}", default_doc.ui_gates);
    assert_eq!(default_doc.ui_gates[0].kind, UiGateKind::Tablist);
    assert_eq!(default_doc.ui_gates[0].presence, UiGatePresence::InDom);
    assert_eq!(
        default_doc.ui_gates[0].in_dom_labels,
        vec!["Historical Notes"]
    );

    let revealed = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            reveal: RevealPolicy::Tabs,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        revealed.content.contains("Tab: Historical Notes"),
        "{}",
        revealed.content
    );
    assert!(
        revealed.content.contains("Amended in 2002"),
        "{}",
        revealed.content
    );
    assert!(revealed.ui_gates.is_empty(), "{:#?}", revealed.ui_gates);

    // Inverse: plain navigation links styled with `nav-tabs` and no tab panes produce no gate.
    let plain_nav = r#"<!doctype html><html><head><title>Overview</title></head><body>
      <main>
        <h1>Overview</h1>
        <ul class="nav nav-tabs">
          <li class="active"><a href="/overview">Overview</a></li>
          <li><a href="/pricing">Pricing</a></li>
        </ul>
        <p>Main page overview documentation body.</p>
      </main>
    </body></html>"#;
    let nav_doc = extract_document(
        plain_nav,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(nav_doc.ui_gates.is_empty(), "{:#?}", nav_doc.ui_gates);
    assert!(nav_doc
        .content
        .contains("Main page overview documentation body."));
}

#[test]
fn empty_spacer_tables_discourse_separators_print_disclaimers_and_boolean_cell_svgs() {
    let url = Url::parse("https://filings.example.gov/report").unwrap();
    let html = r#"<!doctype html><html><head><title>Filing</title></head><body>
      <main>
        <div id="print-disclaimer"><p>Web 2.0 print disclaimer.</p></div>
        <div class="print-only"><p>Print-only notice.</p></div>
        <h1>Filing</h1>
        <table><tr><td>&nbsp;</td><td></td><td></td></tr><tr><td></td><td></td><td></td></tr></table>
        <table>
          <thead><tr><th>Capability</th><th>Free</th><th>Enterprise</th><th>Notes</th></tr></thead>
          <tbody>
            <tr>
              <td>SSO</td>
              <td><svg width="16" height="16" class="icon-x" aria-label="Not included"><path d="M0 0"/></svg></td>
              <td><span><svg width="16" height="16"><title>Included</title><path d="M0 0"/></svg></span></td>
              <td>SAML 2.0 <svg width="16" height="16" aria-label="Extra tooltip text"><path d="M0 0"/></svg></td>
            </tr>
          </tbody>
        </table>
      </main>
    </body></html>"#;

    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert!(
        !doc.content.contains("Web 2.0 print disclaimer"),
        "{}",
        doc.content
    );
    assert!(
        !doc.content.contains("Print-only notice"),
        "{}",
        doc.content
    );
    assert!(!doc.content.contains("|  |  |  |"), "{}", doc.content);
    assert!(
        doc.content
            .contains("| SSO | Not included | Included | SAML 2.0 |"),
        "{}",
        doc.content
    );
    assert!(
        !doc.content.contains("[Diagram: Included]"),
        "{}",
        doc.content
    );
    // Inverse: SVG adjacent to visible cell text must not inject its aria-label.
    assert!(
        !doc.content.contains("Extra tooltip text"),
        "{}",
        doc.content
    );

    // Discourse 200-dash separator with empty column compacts cleanly, while body `-` cell stays literal.
    let discourse_md = format!(
        "| Topic |  | Replies |\n| {} |  | ------- |\n| Thread A |  | 12 |\n| - |  | 0 |\n\n|  |  |\n| --- | --- |\n|  |  |",
        "-".repeat(200)
    );
    let compacted = compact_markdown(&discourse_md);
    assert!(
        compacted.contains("| Topic |  | Replies |\n| --- | --- | --- |"),
        "{compacted}"
    );
    assert!(!compacted.contains("------"), "{compacted}");
    assert!(compacted.contains("| - |  | 0 |"), "{compacted}");
    assert!(!compacted.contains("|  |  |"), "{compacted}");

    // SEC EDGAR filings embed all-empty spacer rows and trailing/interior padding columns inside
    // non-empty tables; compact_markdown strips blank spacer rows and empty padding columns while
    // preserving column alignment for remaining data cells.
    let sec_edgar_md = "\
|  |  |  |  |  |  |  |  |  |\n\
| Title of each class |  | Trading symbol(s) |  | Name of exchange |  |  |  |  |\n\
|  |  |  |  |  |  |  |  |  |\n\
| Common Stock |  | AAPL |  | Nasdaq |  |  |  |  |\n\
|  |  |  |  | Notes due 2029 |  |  |  |  |";
    let sec_compacted = compact_markdown(sec_edgar_md);
    assert!(
        !sec_compacted.contains("|  |  |  |"),
        "spacer rows and padding columns must be stripped:\n{sec_compacted}"
    );
    assert_eq!(
        sec_compacted,
        "| Title of each class | Trading symbol(s) | Name of exchange |\n\
         | Common Stock | AAPL | Nasdaq |\n\
         |  |  | Notes due 2029 |"
    );
}

#[test]
fn latexml_notes_compact_citations_camo_filtering_and_comment_thread_depths() {
    let url = Url::parse("https://research.example.org/paper").unwrap();
    // Hex for https://img.shields.io/badge/ci-pass.svg
    let camo_badge = "https://camo.githubusercontent.com/deadbeef/68747470733a2f2f696d672e736869656c64732e696f2f62616467652f63692d706173732e737667";
    // Hex for https://docs.example.com/arch-diagram.png
    let camo_diagram = "https://camo.githubusercontent.com/cafebabe/68747470733a2f2f646f63732e6578616d706c652e636f6d2f617263682d6469616772616d2e706e67";
    let html = format!(
        r##"<!doctype html><html><head><title>Paper &amp; Thread</title></head><body>
      <main>
        <div id="siteSub">From Wikipedia, the free encyclopedia</div>
        <h1>Paper &amp; Thread</h1>
        <p>
          <img src="https://avatars.githubusercontent.com/u/99" alt="@dev" width="40" height="40">
          <img src="https://substackcdn.com/image/fetch/w_108,h_108,c_fill/https%3A%2F%2Fexample.com%2Fp.jpg" alt="Writer">
          <img src="{camo_badge}" alt="CI status">
        </p>
        <figure>
          <img src="{camo_diagram}" width="800" height="400" alt="System architecture diagram">
          <figcaption>System architecture diagram</figcaption>
        </figure>
        <p><span class="ltx_personname">Ada Lovelace</span><span class="ltx_note"><sup class="ltx_note_mark">*</sup><span class="ltx_note_outer"><span class="ltx_note_content"><sup class="ltx_note_mark">*</sup><span class="ltx_note_type">thanks: </span>Corresponding author.</span></span></span></p>
        <p>Throughput doubled <sup><a href="#cite_note-4">[4]</a></sup>; see <a href="#methodology">Methodology</a> and <a href="#fn-1">Read full footnote explanation in detail</a>.</p>
        <article data-depth="0"><p>Top EA comment.</p></article>
        <article data-depth="2"><p>Second-level EA reply.</p></article>
        <table class="comment-tree">
          <tbody>
            <tr class="athing comtr" id="1"><td><table><tr><td class="ind" indent="0"></td><td class="default">HN root comment.</td></tr></table></td></tr>
            <tr class="athing comtr" id="2"><td><table><tr><td class="ind" indent="1"></td><td class="default">HN nested reply.</td></tr></table></td></tr>
          </tbody>
        </table>
      </main>
    </body></html>"##
    );

    let doc = extract_document(&html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert!(
        !doc.content
            .contains("From Wikipedia, the free encyclopedia"),
        "{}",
        doc.content
    );
    assert!(
        !doc.content.contains("avatars.githubusercontent.com"),
        "{}",
        doc.content
    );
    assert!(!doc.content.contains("w_108,h_108"), "{}", doc.content);
    assert!(!doc.content.contains(camo_badge), "{}", doc.content);
    // Inverse: real diagram proxied through camo is preserved in both body and resources.
    assert!(doc.content.contains(camo_diagram), "{}", doc.content);
    assert!(
        doc.resources.iter().any(|r| r.url == camo_diagram),
        "{:#?}",
        doc.resources
    );
    assert!(
        !doc.resources.iter().any(|r| r.url == camo_badge),
        "{:#?}",
        doc.resources
    );
    assert!(
        doc.content
            .contains("Ada Lovelace [*: Corresponding author.]"),
        "{}",
        doc.content
    );
    assert!(!doc.content.contains("**thanks:"), "{}", doc.content);
    assert!(
        doc.content.contains("Throughput doubled [4];"),
        "{}",
        doc.content
    );
    assert!(!doc.content.contains("#cite_note-4"), "{}", doc.content);
    // Inverse: non-citation section anchor and long footnote anchor remain linked.
    assert!(
        doc.content.contains("[Methodology](#methodology)"),
        "{}",
        doc.content
    );
    assert!(
        doc.content
            .contains("[Read full footnote explanation in detail](#fn-1)"),
        "{}",
        doc.content
    );
    assert!(!doc.content.contains("[Reply depth 0]"), "{}", doc.content);
    assert!(doc.content.contains("[Reply depth 2]"), "{}", doc.content);
    assert!(doc.content.contains("[Reply depth 1]"), "{}", doc.content);
    assert!(doc.content.contains("HN nested reply."), "{}", doc.content);

    // Plain-text mode also cleans LaTeXML notes and emits depth markers.
    let plain = extract_document(
        &html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            format: OutputFormat::Text,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        plain
            .content
            .contains("Ada Lovelace [*: Corresponding author.]"),
        "{}",
        plain.content
    );
    assert!(
        plain.content.contains("[Reply depth 2]"),
        "{}",
        plain.content
    );
    assert!(
        plain.content.contains("[Reply depth 1]"),
        "{}",
        plain.content
    );
}

#[test]
fn html_provenance_metadata_and_soft_paywall_warning_respect_inverses() {
    let url = Url::parse("https://magazine.example.com/feature").unwrap();

    // 1. Academic citation_author + YYYY/MM/DD citation_date + concealed unicode sanitization.
    let paper_html = r#"<!doctype html><html><head>
      <title>Distributed Consensus</title>
      <meta name="citation_author" content="Alice\u{2066} Chen">
      <meta name="citation_author" content="Bob Rivera">
      <meta name="citation_author" content="Cara Patel">
      <meta name="citation_author" content="Dan Okafor">
      <meta name="citation_date" content="2024/02/02">
    </head><body><main><h1>Distributed Consensus</h1><p>Full preprint text.</p></main></body></html>"#
        .replace("\\u{2066}", "\u{2066}");
    let paper = extract_document(
        &paper_html,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(
        paper.author.as_deref(),
        Some("Alice Chen, Bob Rivera, Cara Patel et al.")
    );
    assert_eq!(paper.published_date.as_deref(), Some("2024-02-02"));
    assert!(paper.warning.is_none());

    // 2. JSON-LD Person author overrides org <meta name="author">, URL article:author ignored,
    //    and short isAccessibleForFree=false triggers soft-paywall warning.
    let paywalled_html = r#"<!doctype html><html><head>
      <title>Inside the Collapse</title>
      <meta property="article:author" content="https://example.com/authors/reporter">
      <meta name="author" content="Magazine Staff">
      <script type="application/ld+json">{
        "@context": "https://schema.org",
        "@type": "NewsArticle",
        "datePublished": "2023-03-04T11:00:00-05:00",
        "author": {"@type": "Person", "name": "Gideon Lewis-Kraus"},
        "isAccessibleForFree": false
      }</script>
    </head><body><main><article><h1>Inside the Collapse</h1><p>Opening paragraph before the gate.</p></article></main></body></html>"#;
    let paywalled = extract_document(
        paywalled_html,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(paywalled.author.as_deref(), Some("Gideon Lewis-Kraus"));
    assert_eq!(paywalled.published_date.as_deref(), Some("2023-03-04"));
    assert!(
        paywalled
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("isAccessibleForFree=false")),
        "{:?}",
        paywalled.warning
    );

    // Inverse 1: Metered long full article (>= 6000 bytes) with isAccessibleForFree=false emits NO warning.
    let metered_full = format!(
        r#"<!doctype html><html><head>
      <title>Long Investigation</title>
      <script type="application/ld+json">{{"@type":"NewsArticle","datePublished":"2023-03-04","author":{{"@type":"Person","name":"Jane Reporter"}},"hasPart":[{{"@type":"WebPageElement","isAccessibleForFree":false}}]}}</script>
    </head><body><main><article><h1>Long Investigation</h1><p>{}</p></article></main></body></html>"#,
        "Detailed reporting paragraph delivered in full to the metered reader. ".repeat(120)
    );
    let full_doc = extract_document(
        &metered_full,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(full_doc.author.as_deref(), Some("Jane Reporter"));
    assert!(full_doc.warning.is_none(), "{:?}", full_doc.warning);

    // Inverse 2: Free short article quoting paywall text emits NO warning.
    let free_short = r#"<!doctype html><html><head>
      <title>Paywall Critique</title>
      <script type="application/ld+json">{"@type":"Article","isAccessibleForFree":true}</script>
    </head><body><main><article><h1>Paywall Critique</h1><p>Many sites write subscribe to continue reading on gated posts.</p></article></main></body></html>"#;
    let free_doc = extract_document(
        free_short,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(free_doc.warning.is_none(), "{:?}", free_doc.warning);
}

#[test]
fn deeply_nested_html_and_pathological_markdown_complete_without_stack_overflow_or_quadratic_stall()
{
    let url = Url::parse("https://example.com/deep").unwrap();

    // 1. 8,000 nested <div>s in both Markdown and Text modes (previously overflowed OS stack).
    let deep_html = format!(
        "<!doctype html><html><body>{}<p>Deep surviving paragraph.</p>{}</body></html>",
        "<div>".repeat(8_000),
        "</div>".repeat(8_000),
    );
    let md_doc = extract_document(
        &deep_html,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(
        md_doc.content.contains("Deep surviving paragraph."),
        "{}",
        md_doc.content
    );
    let text_opts = ExtractOptions {
        format: OutputFormat::Text,
        ..Default::default()
    };
    let text_doc = extract_document(&deep_html, &url, Some("text/html"), &text_opts).unwrap();
    assert!(
        text_doc.content.contains("Deep surviving paragraph."),
        "{}",
        text_doc.content
    );

    // 2. 2,000 nested hidden divs exercise iterative ui_gates analysis without O(D^2) cloning.
    let nested_hidden = format!(
        "<!doctype html><html><body><main><p>Visible prose.</p>{}<p>Hidden</p>{}</main></body></html>",
        "<div hidden>".repeat(2_000),
        "</div>".repeat(2_000),
    );
    let hidden_doc = extract_document(
        &nested_hidden,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(hidden_doc.content.contains("Visible prose."));

    // 3. Deeply nested Markdown links + unclosed brackets + unclosed <script> in O(N) time.
    let started = std::time::Instant::now();
    let nested_links = format!(
        "{}anchor{}",
        "[".repeat(4_000),
        "](https://a.example)".repeat(4_000)
    );
    let nested_md = extract_document(
        &nested_links,
        &url,
        Some("text/markdown"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(nested_md.content.contains("anchor"));
    let nested_txt =
        extract_document(&nested_links, &url, Some("text/markdown"), &text_opts).unwrap();
    assert!(nested_txt.content.contains("anchor"));

    let unclosed_brackets = "[".repeat(100_000);
    let _ = extract_document(
        &unclosed_brackets,
        &url,
        Some("text/markdown"),
        &ExtractOptions::default(),
    )
    .unwrap();
    let _ = extract_document(&unclosed_brackets, &url, Some("text/markdown"), &text_opts).unwrap();

    let unclosed_scripts = "<script>".repeat(50_000);
    let _ = extract_document(&unclosed_scripts, &url, Some("text/markdown"), &text_opts).unwrap();

    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "pathological markdown inputs took {:?} (expected linear time)",
        started.elapsed()
    );
}

#[test]
fn hidden_checkbox_popup_menus_prune_container_and_table_block_children_stay_separated() {
    let url = Url::parse("https://example.com/page").unwrap();
    let opts = ExtractOptions::default();

    // 1. CSS-only popup menus whose checkbox itself is hidden must still prune the menu wrapper.
    for checkbox_attrs in [
        r#"style="display:none""#,
        r#"hidden"#,
        r#"class="sr-only""#,
        r#"aria-hidden="true""#,
    ] {
        let html = format!(
            r#"<html><body><main><h1>Article</h1><p>Primary body prose survives.</p>
            <div class="menu">
                <input type="checkbox" aria-haspopup="true" {checkbox_attrs}>
                <label>Menu</label>
                <ul><li><a href="/a">PopupLinkA</a></li></ul>
            </div></main></body></html>"#
        );
        let doc = extract_document(&html, &url, Some("text/html"), &opts).unwrap();
        assert!(
            doc.content.contains("Primary body prose survives."),
            "missing prose for {checkbox_attrs}: {}",
            doc.content
        );
        assert!(
            !doc.content.contains("PopupLinkA"),
            "hidden checkbox popup menu leaked for {checkbox_attrs}: {}",
            doc.content
        );
    }

    // 2. Adjacent block children inside table cells, captions, layout tables, and LaTeXML notes
    // must keep block/space separation rather than gluing words together.
    let html = r#"<html><body><main>
        <table>
            <caption><div>CapAlpha</div><div>CapBeta</div></caption>
            <thead><tr><th>Key</th><th>Values</th></tr></thead>
            <tbody><tr><td>k1</td><td><div>AlphaCell</div><div>BetaCell</div></td></tr></tbody>
        </table>
        <p>Theorem<span class="ltx_note"><span class="ltx_note_mark">1</span><span class="ltx_note_content"><span class="ltx_note_mark">1</span><div>NotePartOne</div><div>NotePartTwo</div></span></span>.</p>
    </main></body></html>"#;
    let doc = extract_document(html, &url, Some("text/html"), &opts).unwrap();
    assert!(
        doc.content.contains("| k1 | AlphaCell BetaCell |"),
        "adjacent block children in <td> were glued together:\n{}",
        doc.content
    );
    assert!(
        !doc.content.contains("AlphaCellBetaCell"),
        "unexpected glued cell text:\n{}",
        doc.content
    );
    assert!(
        doc.content.contains("CapAlpha")
            && doc.content.contains("CapBeta")
            && !doc.content.contains("CapAlphaCapBeta"),
        "adjacent block children in <caption> were glued together:\n{}",
        doc.content
    );
    assert!(
        doc.content.contains("NotePartOne")
            && doc.content.contains("NotePartTwo")
            && !doc.content.contains("NotePartOneNotePartTwo"),
        "adjacent block children in ltx_note were glued together:\n{}",
        doc.content
    );
}

#[test]
fn copy_page_action_buttons_prune_with_inverse_guards() {
    let url = Url::parse("https://docs.example.dev/guide").unwrap();
    let html = r#"<html><body><main>
        <div class="doc-toolbar">
            <a href="/learn">Learn Guide</a>
            <button type="button"><svg><path d="M0 0h8v8H0z"/></svg><span class="hidden sm:inline">Copy page</span><span class="sm:hidden">Copy</span></button>
            <button type="button"><span>Copy</span> <span>for LLM</span></button>
            <button type="button">Copy as Markdown</button>
        </div>
        <h1>Guide</h1>
        <p>Click the Copy page button to export prose.</p>
        <div><button type="button">Copy</button></div>
        <div><button type="button">Copy page settings to production</button></div>
        <div><button type="button" aria-expanded="false" aria-controls="copy-menu">Copy page</button></div>
        <form action="/export"><button type="button">Copy markdown</button></form>
        <div><button type="button"><a href="/guide.md">Copy markdown</a></button></div>
    </main></body></html>"#;

    let clean =
        extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert!(clean
        .content
        .contains("[Learn Guide](https://docs.example.dev/learn)"));
    assert!(clean.content.contains("# Guide"));
    assert!(!clean.content.contains("Copy pageCopy"));
    assert!(!clean.content.contains("Copy for LLM"));
    assert!(!clean.content.contains("Copy as Markdown"));
    // Inverse guards: prose, bare "Copy", longer button copy, disclosure controls, forms, and links survive.
    assert!(clean
        .content
        .contains("Click the Copy page button to export prose."));
    assert!(
        clean.content.contains("\nCopy\n"),
        "bare Copy button must survive:\n{}",
        clean.content
    );
    assert!(clean.content.contains("Copy page settings to production"));
    assert!(
        clean.content.contains("\nCopy page\n"),
        "disclosure control with aria-controls must survive:\n{}",
        clean.content
    );
    assert!(
        clean.content.contains("\nCopy markdown\n"),
        "form button must survive:\n{}",
        clean.content
    );
    assert!(clean
        .content
        .contains("[Copy markdown](https://docs.example.dev/guide.md)"));

    let full = extract_document(
        html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(full.content.contains("Copy as Markdown"));
    assert!(full.content.contains("Copy for LLM"));
}

#[test]
fn numbered_section_preserves_distinct_meta_authors() {
    let html = r##"<head><meta name="author" content="A. Writer">
        <meta name="author" content="B. Editor"><meta name="author" content="a. writer"></head>
        <main><h2><a href="#section-2">2.</a> Message Components</h2><p>Signatures cover individual message components.</p></main>"##;
    let url = Url::parse("https://example.org/spec").unwrap();
    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert_eq!(doc.author.as_deref(), Some("A. Writer, B. Editor"));
    assert!(doc.content.contains("Message Components") && !doc.content.contains("2\\."));
}

#[test]
fn grids_require_short_uniform_cells_and_keep_decorations_outside() {
    let url = Url::parse("https://example.org/plans").unwrap();
    for card in [
        "<h3>Offer</h3>".to_owned(),
        "<ul><li>Offer</li></ul>".into(),
        "Offer ".repeat(40),
    ] {
        let html = format!(
            r#"<main><svg><path/></svg><div role="grid">
            <div role="row"><div role="gridcell">Plans</div><div role="gridcell">Benefits</div></div>
            <div role="row"><div role="gridcell">Basic</div><div role="gridcell">{card}</div></div>
            </div></main>"#
        );
        let doc =
            extract_document(&html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
        assert!(doc.content.contains("Offer"));
        assert!(
            !doc.content.contains("| ---") && !doc.content.contains("[icon]"),
            "{}",
            doc.content
        );
    }
}

#[test]
fn disclosure_sibling_rescue_requires_an_unambiguous_panel_outside_modal_backgrounds() {
    let url = Url::parse("https://example.org/details").unwrap();
    let opts = ExtractOptions {
        reveal: pleb::extract::RevealPolicy::All,
        ..Default::default()
    };
    for body in [
        "<div><button aria-expanded=false>Details</button><div inert>Private background information behind a modal</div></div><dialog open>Continue</dialog>",
        "<div><div hidden>Private previous unrelated panel of descriptive text</div><button aria-expanded=false>Details</button><div inert>Private next unrelated panel of descriptive text</div></div>",
        "<div><button aria-expanded=false aria-controls=missing>Details</button><div hidden>Private adjacent panel without the requested identifier</div></div>",
        "<div><button aria-expanded=false>Details</button><div hidden>Private short label</div></div>",
    ] {
        let doc=extract_document(&format!("<main><h1>Plans</h1>{body}</main>"),&url,Some("text/html"),&opts).unwrap();
        assert!(!doc.content.contains("Private"),"{}",doc.content);
    }
}

#[test]
fn data_table_links_and_punctuation_survive_footer_cleanup() {
    let url = Url::parse("https://example.org/table").unwrap();
    let html = r#"<table><thead><tr><th>Sources</th></tr></thead><tr><td><span><a href="/1">One</a> <a href="/2">Two</a> <a href="/3">Three</a> <a href="/4">Four</a> <a href="/5">Five</a></span></td></tr></table>"#;
    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert!(
        doc.content.contains("One")
            && doc.content.contains("Five")
            && doc.content.contains("| Sources |")
    );
}

/// CPU time used by this thread, so scaling checks ignore time spent descheduled behind other
/// tests or builds.
fn thread_cpu_time() -> std::time::Duration {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: ts is writable for the duration of clock_gettime.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        std::time::Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START.get_or_init(std::time::Instant::now).elapsed()
    }
}

#[test]
fn cell_alternatives_scale_through_pruning_and_rendering() {
    let url = Url::parse("https://example.org/plans").unwrap();
    let measure = |count| {
        let html = format!(
            "<table><tr><td>{}</td></tr></table>",
            "<span class=sr-only>Included</span>".repeat(count)
        );
        (0..3)
            .map(|_| {
                let start = thread_cpu_time();
                let doc =
                    extract_document(&html, &url, Some("text/html"), &Default::default()).unwrap();
                let elapsed = thread_cpu_time() - start;
                assert_eq!(doc.content.matches("Included").count(), 1);
                elapsed
            })
            .min()
            .unwrap()
    };
    let small = measure(1000);
    let large = measure(10000);
    eprintln!("cell extraction 1k={small:?} 10k={large:?}");
    assert!(large < small * 25, "1k={small:?}, 10k={large:?}");
}

#[test]
fn short_form_landmarks_survive_without_headings() {
    let url = Url::parse("https://example.org/").unwrap();
    for (open, close) in [
        ("main", "main"),
        ("article", "article"),
        ("div role=main", "div"),
    ] {
        let html = format!("<form><{open}><p>Maintenance starts tomorrow.</p></{close}></form>");
        for scope in [ExtractionScope::Clean, ExtractionScope::Article] {
            let doc = extract_document(
                &html,
                &url,
                Some("text/html"),
                &ExtractOptions {
                    scope,
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(
                doc.content.contains("Maintenance starts tomorrow."),
                "{html}"
            );
        }
    }
}

#[test]
fn disclosures_reserve_explicit_owners_and_ignore_closed_modals() {
    let url = Url::parse("https://example.org/").unwrap();
    let extract = |body: &str| {
        extract_document(
            &format!("<main>{body}</main>"),
            &url,
            Some("text/html"),
            &ExtractOptions {
                reveal: pleb::extract::RevealPolicy::All,
                ..Default::default()
            },
        )
        .unwrap()
        .content
    };
    let body = r#"<div><button aria-expanded="false">Features</button><div id="refunds" hidden>Refunds are allowed within thirty days of purchase.</div><button aria-expanded="false" aria-controls="refunds">Refund policy</button></div>"#;
    let text = extract(body);
    assert!(
        text.contains("Disclosure: Refund policy")
            && text.contains("Refunds are allowed")
            && !text.contains("Disclosure: Features"),
        "{text}"
    );
    assert!(
        !extract(&body.replace(" aria-controls=\"refunds\"", "")).contains("Refunds are allowed")
    );
    for modal in [
        "<div role=dialog aria-modal=true hidden>Closed</div>",
        "<div hidden><div role=dialog aria-modal=true>Closed</div></div>",
    ] {
        let text = extract(&format!("{modal}<div><button aria-expanded=false>Details</button><div inert>Refunds are allowed within thirty days of purchase.</div></div>"));
        assert!(text.contains("Refunds are allowed"), "{text}");
    }
    for role in [" tab ", " combobox "] {
        assert!(!extract(&format!("<div><button role='{role}' aria-expanded=false>Details</button><div hidden>Refunds are allowed within thirty days of purchase.</div></div>")).contains("Refunds are allowed"));
    }
    for (tag, label) in [
        ("div", "Some detailed information is here."),
        ("aside", "Some detailed information is here and more."),
        ("p", "Some detailed information is here and more."),
    ] {
        assert!(!extract(&format!("<{tag}><button aria-expanded=false>Details</button><span hidden>{label}</span></{tag}>")).contains(label));
    }
}

#[test]
fn invalid_grids_preserve_text_without_cell_exceptions() {
    let url = Url::parse("https://example.org/").unwrap();
    let render = |body: &str| {
        extract_document(body, &url, Some("text/html"), &Default::default())
            .unwrap()
            .content
    };
    let fake = "<div data-grid-cell data-column=Pro><span class=sr-only>Secret</span><svg><path/></svg></div>";
    let text = render(&format!(
        "{fake}<div data-grid>{fake}<div data-grid-cell><h3>Offer</h3></div></div>"
    ));
    assert!(
        !text.contains("Secret") && !text.contains("[icon]"),
        "{text}"
    );
    let grid = "<div role=grid><div role=rowgroup><div role=row><div role=columnheader>Plan</div><div role=columnheader>Cost</div></div><div role=row><div role=cell>Free</div><div role=cell VALUE><span class=sr-only>Secret</span><svg><path/></svg></div></div></div></div>";
    for attr in ["aria-colspan=2", "aria-rowspan=1", "aria-colindex=1"] {
        let text = render(&grid.replace("VALUE", attr));
        assert!(
            text.contains("Free")
                && !text.contains("| ---")
                && !text.contains("Secret")
                && !text.contains("[icon]"),
            "{text}"
        );
    }
    for role in ["grid", "rowgroup", "row"] {
        let text =
            render(&grid.replacen(&format!("role={role}>"), &format!("role={role}>Caption"), 1));
        assert!(
            text.contains("Caption") && text.contains("Free") && !text.contains("| ---"),
            "{text}"
        );
    }
    let value = render("<table><tr><td><span class=sr-only>Duplicate</span><svg><text>Available</text></svg></td></tr></table>");
    assert!(
        value.contains("Available") && !value.contains("Duplicate"),
        "{value}"
    );
    let text = render("<table><tr><td><span class=sr-only>Duplicate</span><svg><text>Compiler</text><text>Parser</text><text>Output</text></svg></td></tr></table>");
    assert!(
        text.contains("Compiler") && !text.contains("Duplicate"),
        "{text}"
    );
}

#[test]
fn foreign_object_respects_inherited_font_visibility_and_deduplicates_labels() {
    let url = Url::parse("https://example.org/map.svg").unwrap();
    let svg = r#"<svg><title>Cluster</title><desc>Nodes</desc><foreignObject><div style="font-size:0">LEAK<div style="font-size:16px">Cluster</div><div style="display:none;font-size:16px">LEAK</div></div></foreignObject><foreignObject><div>Nodes</div></foreignObject><foreignObject><div>Control<br/>plane<noscript>LEAK</noscript><script>LEAK</script><style>LEAK</style></div></foreignObject><text>Control plane</text></svg>"#;
    let doc =
        extract_document(svg, &url, Some("image/svg+xml"), &ExtractOptions::default()).unwrap();
    for label in ["Cluster", "Nodes", "Control plane"] {
        assert_eq!(doc.content.matches(label).count(), 1, "{}", doc.content);
    }
    assert!(!doc.content.contains("LEAK"));
}

#[test]
fn markdown_json_ld_examples_and_frontmatter_survive_cleanup() {
    let url = Url::parse("https://example.org/guide").unwrap();
    let body="---\ntitle: Reference\nauthor: Ada Example\ndate: 2026-08-09\n---\n\n~~~html\n<script type='application/ld+json'>sample</script>\n~~~\n\nAB\n<SCRIPT TYPE = \"application/ld+json\">private</SCRIPT>";
    let doc = extract_document(
        body,
        &url,
        Some("text/markdown"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(doc.author.as_deref(), Some("Ada Example"));
    assert_eq!(doc.published_date.as_deref(), Some("2026-08-09"));
    assert!(
        doc.content
            .contains("<script type='application/ld+json'>sample</script>")
            && doc.content.contains("AB")
            && !doc.content.contains("private"),
        "{}",
        doc.content
    );
}

#[test]
fn data_table_pipes_technical_replies_and_form_inputs_are_not_actions() {
    let url = Url::parse("https://example.org/guide").unwrap();
    let html = r#"<main><article><h1>Syntax</h1><p>Use [reply] in a template and keep the | operator.</p>
    <table><tr><th>Expression</th><th>Meaning</th></tr><tr><td>A | B</td><td>Union</td></tr></table>
    <form><input type="search"><button role="switch">Subscribe</button><input type="checkbox" id="login-toggle" aria-label="Remember login"></form>
    <input type="checkbox" aria-label="Accept terms"><input type="checkbox" form="signup" id="email-toggle" aria-label="Email">
    <aside class="related widget"><h2>Related reasoning</h2><p>Read the <a href="/syntax">syntax</a> and <a href="/proof">proof</a> for a complete explanation. The operator combines both expressions into a single result using the rules of the underlying language. Parenthesized expressions retain their ordinary precedence and can be used without introducing an extra temporary variable.</p></aside></article></main>"#;
    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert!(doc.ui_gates.is_empty());
    assert!(
        doc.content.contains("Use [reply] in")
            && doc.content.contains("A &#124; B")
            && doc.content.contains("ordinary precedence"),
        "{}",
        doc.content
    );
}

#[test]
fn preserve_markdown_script_examples_and_unclosed_blocks() {
    let url = Url::parse("https://example.org").unwrap();
    let tag = r#"<script type="application/ld+json">"#;
    for body in [
        format!("Use `{tag}` to begin. Retain this sentence. Close with `</script>`."),
        format!("> ~~~html\n> {tag}Example</script>\n> ~~~"),
        format!("- ~~~html\n  {tag}Example</script>\n  ~~~"),
        format!("    {tag}Example</script>"),
        format!("- Example\n\n      {tag}Example</script>"),
        format!("{tag}\nKeep this\n<script>unrelated()</script>"),
    ] {
        let doc = extract_document(
            &body,
            &url,
            Some("text/markdown"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(doc.content.trim(), body.trim());
    }
}

#[test]
fn preserve_grid_discounts_and_non_action_content_inside_landmarks() {
    let url = Url::parse("https://example.org").unwrap();
    let body = r#"<main><article><h1>Documentation</h1>
    <div class="newsletter-article">Editorial lead</div>
    <section class="related-work"><a href="/a">Reference one</a><a href="/b">Reference two</a></section>
    <input type="checkbox" id="login-toggle-2" aria-label="Remember login">
    <table><tr><td><span><a href="/a">A</a> | <a href="/b">B</a></span> <a href="/docs/reply?version=2">reply</a></td></tr></table>
    <div role="grid"><div role="row"><div role="columnheader">Plan</div><div role="columnheader">Cost</div></div>
    <div role="row"><div role="cell"><button role="combobox">Plan</button>Special discount</div></div>
    <div role="row"><div role="cell">Free</div><div role="cell">Zero</div></div></div></article></main>"#;
    let doc = extract_document(body, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert!(doc.ui_gates.is_empty());
    for text in [
        "Editorial lead",
        "Reference one",
        "Reference two",
        ") | [B]",
        "/docs/reply?version=2",
        "Special discount",
    ] {
        assert!(doc.content.contains(text), "{text}: {}", doc.content);
    }
}

#[test]
fn svg_metadata_and_relative_sizes_obey_visibility() {
    let url = Url::parse("https://example.org").unwrap();
    let svg = r#"<svg><title aria-hidden="true">LEAK</title><desc style="display:none">LEAK</desc><desc style="visibility:hidden">LEAK</desc>
    <foreignObject><div style="font-size:0"><span style="font-size:1em">LEAK</span><span style="font-size:100%">LEAK</span><span style="font-size:12px">Visible label</span></div></foreignObject>
    <text>Diagram label</text><text>Another label</text></svg>"#;
    for (body, mime) in [
        (svg.to_owned(), "image/svg+xml"),
        (format!("<main>{svg}</main>"), "text/html"),
    ] {
        let doc = extract_document(&body, &url, Some(mime), &ExtractOptions::default()).unwrap();
        assert!(doc.title.is_none_or(|s| !s.contains("LEAK")));
        assert!(
            doc.content.contains("Visible label") && !doc.content.contains("LEAK"),
            "{}",
            doc.content
        );
    }
}

#[test]
fn source_viewers_require_sequential_numbers_and_adjacent_code() {
    let url = Url::parse("https://example.org/src").unwrap();
    for gutter in [
        "<pre class=line-numbers>71\n72\n73</pre>",
        "<div class=src-line-numbers>71\n72\n73</div>",
        "<div><span id=71>71</span><span id=72>72</span><span id=73>73</span></div>",
        "<table><tr><td class=line-numbers>71<br>72<br>73</td><td>",
    ] {
        let html = format!(
            "<main>{gutter}<pre><code>let value = 1;</code></pre></td></tr></table></main>"
        );
        let doc = extract_document(&html, &url, Some("text/html"), &Default::default()).unwrap();
        assert!(
            doc.content.contains("let value") && !doc.content.contains("71"),
            "{}",
            doc.content
        );
    }
    let body="<main><ol><li>11</li><li>12</li><li>13</li></ol><pre>Example</pre><div data-nosnippet>31 34 35</div><pre>Other example</pre><table><tr><td>21</td><td>22</td></tr><tr><td>23</td><td>24</td></tr></table></main>";
    let doc = extract_document(body, &url, Some("text/html"), &Default::default()).unwrap();
    for number in ["11", "12", "13", "21", "22", "23", "24", "31", "34", "35"] {
        assert!(doc.content.contains(number));
    }
}

#[test]
fn tab_labels_follow_radio_ids_without_reordering_forms() {
    let html = r#"<main><div class="tabbed-set"><input type=radio id=a><input type=radio id=b>
    <label for=b>Second</label><label for=a>First</label>
    <div class=tabbed-content><div class=tabbed-block><p>Alpha</p></div><div class=tabbed-block><p>Beta</p></div></div></div>
    <div><input type=radio id=x><label for=x>Manual</label><input type=radio id=y><label for=y>Automatic</label></div></main>"#;
    let doc = extract_document(
        html,
        &Url::parse("https://example.org/").unwrap(),
        Some("text/html"),
        &Default::default(),
    )
    .unwrap();
    let mut rest = doc.content.as_str();
    for word in ["First", "Alpha", "Second", "Beta", "Manual", "Automatic"] {
        rest = rest
            .split_once(word)
            .unwrap_or_else(|| panic!("{}", doc.content))
            .1;
    }
}

#[test]
fn article_images_and_heading_dedup_keep_distinct_editorial_content() {
    let url = Url::parse("https://example.org/").unwrap();
    let body = r#"<title>Interfaces - Journal</title><article><h1>Interfaces</h1>
    <p>Introductory notes</p><h1>Interfaces revisited</h1>
    <img src="overview.png"><img src="layers.png" style="width:100%">
    <img src="tiny.png" style="width:12px"><img class="avatar" src="face.png">
    <img src="signal.gif" width="1" height="1"><img class=icon src="nav.png"></article>"#;
    let doc = extract_document(body, &url, Some("text/html"), &Default::default()).unwrap();
    assert_eq!(
        doc.content
            .lines()
            .filter(|l| l.starts_with("# "))
            .collect::<Vec<_>>(),
        ["# Interfaces", "# Interfaces revisited"]
    );
    assert_eq!(
        doc.resources
            .iter()
            .map(|r| r.url.as_str())
            .collect::<Vec<_>>(),
        [
            "https://example.org/overview.png",
            "https://example.org/layers.png"
        ]
    );
}

#[test]
fn plan_cells_use_semantics_only_in_valid_grids() {
    let body = r#"<main><span class=sr-only>Hidden 25</span><span aria-hidden=true>30</span>
    <svg data-icon=check></svg><div data-grid>
    <div data-grid-cell>Storage</div>
    <div data-grid-cell data-plan=free><svg data-icon=minus></svg></div>
    <div data-grid-cell data-plan=paid><svg width=16 data-slot=product-icon><path/></svg></div>
    <div aria-hidden=true data-grid-guides></div></div>
    <div data-grid><div data-grid-cell data-plan=free><svg data-icon=check></svg></div></div></main>"#;
    let doc = extract_document(
        body,
        &Url::parse("https://example.org/").unwrap(),
        Some("text/html"),
        &Default::default(),
    )
    .unwrap();
    assert!(
        doc.content.contains("Storage: free=—, paid=[icon]"),
        "{}",
        doc.content
    );
    assert_eq!(doc.content.matches('✓').count(), 0);
    assert!(!doc.content.contains("Hidden 25"));
}

fn e2_render(body: &str, scope: ExtractionScope) -> String {
    render_reveal(body, scope, Default::default())
}

fn render_reveal(
    body: &str,
    scope: ExtractionScope,
    reveal: pleb::extract::RevealPolicy,
) -> String {
    extract_document(
        body,
        &Url::parse("https://example.org/").unwrap(),
        Some("text/html"),
        &ExtractOptions {
            reveal,
            scope,
            ..Default::default()
        },
    )
    .unwrap()
    .content
}

fn e2_clean(body: &str) -> String {
    e2_render(body, ExtractionScope::Clean)
}

#[test]
fn e2_unknown_icons() {
    let mut grid = String::from("<main><div data-grid>");
    for (i, icon) in [
        "<svg width=16 data-slot=warning-icon></svg>",
        "<svg width=16 data-slot=x-icon><path/></svg>",
        "<svg aria-label='Check availability'></svg>",
        "<button><svg width=16 data-slot=x-icon></svg></button>",
        "",
    ]
    .iter()
    .enumerate()
    {
        grid+=&format!("<div data-grid-cell>Row{i}</div><div data-grid-cell data-plan=free>{icon}</div><div data-grid-cell data-plan=pro>Unlimited</div>");
    }
    let text = e2_clean(&(grid + "</div></main>"));
    assert!(
        text.contains("Check availability")
            && !text.contains(['✓', '—'])
            && text.matches("free=[icon]").count() == 2
            && text.matches("free=[unknown]").count() == 1
            && text.contains("Row4: pro=Unlimited"),
        "{text}"
    );
}

#[test]
fn e2_distinct_heading() {
    let text = e2_clean("<title>Rust — Home</title><main><h1>Rust Memory Model</h1><h1>Rust</h1><p>Intro</p></main>");
    assert!(text.contains("# Rust Memory Model"), "{text}");
    let small=e2_clean("<title>Rust — Home</title><main><h1 class=small>Rust Memory Model</h1><h1>Rust</h1><p>Intro</p></main>");
    assert!(small.contains("# Rust Memory Model"), "{small}");
}

#[test]
fn e2_headered_values() {
    let text = e2_clean("<table><tr><th>Values</th><th>Type</th></tr><tr><td data-nosnippet>1 2 3</td><td><code>int</code></td></tr></table>");
    assert!(text.contains("| 1 2 3 |"), "{text}");
}

#[test]
fn e2_code_sample() {
    let text = e2_clean("<main><pre class=line-numbers><code>1\n2\n3</code></pre><pre><code>int</code></pre></main>");
    assert!(text.contains("1\n2\n3"), "{text}");
}

#[test]
fn e2_inline_numbers() {
    assert!(
        e2_clean("<main><div data-nosnippet>1 2 3</div><pre><code>int</code></pre></main>")
            .contains("1 2 3")
    );
}

#[test]
fn e2_economics() {
    let text = e2_clean("<article><h1>Economics</h1><section class=market-share><h2>Market share</h2><p>Compare <a href=/a>Europe</a> with <a href=/b>Asia</a>.</p></section><section class=interest-rate><h2>Interest rates</h2><p>Annual rates</p><button>Chart</button></section><section class=social-share><h3>Study</h3><p>Results</p><button>Share</button></section></article>");
    assert!(
        text.contains("Europe") && text.contains("Annual rates") && text.contains("Results"),
        "{text}"
    );
}

#[test]
fn e2_sources() {
    let text = e2_clean("<article><h1>Research</h1><table><tr><td>Sources</td><td><a href=/1>A</a> | <a href=/2>B</a> | <a href=/3>C</a> | <a href=/4>D</a> | <a href=/5>E</a></td></tr></table></article>");
    assert!(text.contains("Sources") && text.contains("/5"), "{text}");
}

fn check_counter(markup: &str) {
    for scope in [ExtractionScope::Clean, ExtractionScope::Full] {
        let text = e2_render(&format!("<main><p>From ${markup} today</p></main>"), scope);
        assert!(text.contains("$10") && !text.contains("$1010"), "{text}");
    }
}

#[test]
fn e2_comment_counter() {
    check_counter("<span class=sr-only>10</span> <!-- clone --> <span aria-hidden=true>10</span>")
}

#[test]
fn e2_previous_counter() {
    check_counter("<span aria-hidden=true>10</span><span class=sr-only>10</span><span aria-hidden=true>USD</span>")
}

#[test]
fn e2_interactive_clone() {
    for value in ["More", "10"] {
        let text = e2_render(&format!("<main><span class=sr-only>{value}</span><a aria-hidden=true href=/more>{value}</a></main>"),ExtractionScope::Full);
        assert!(text.contains("/more"), "{text}");
    }
}

fn tab_sample(ids: &str, extra: &str) -> String {
    e2_clean(&format!("<main><div class=tabbed-set><input type=radio id=a><input type=radio id={ids}><div class=tabbed-labels><label for=a>aLabel</label>{extra}<label for=b>bLabel</label></div><div class=tabbed-content><div class=tabbed-block>Alpha</div><div class=tabbed-block>Beta</div></div></div></main>"))
}

#[test]
fn e2_duplicate_tabs() {
    for text in [
        tab_sample("a", ""),
        tab_sample("b", "<label for=a>Another</label>"),
    ] {
        assert!(
            text.find("bLabel").unwrap() < text.find("Alpha").unwrap(),
            "{text}"
        );
    }
}

#[test]
fn e2_inline_tabs() {
    let text = tab_sample("b", "");
    assert_eq!(
        text.split_whitespace().collect::<Vec<_>>(),
        ["aLabel", "Alpha", "bLabel", "Beta"],
        "{text}"
    );
}

#[test]
fn e2_decorative_images() {
    let doc = extract_document(
        "<main><img src=tiny.png style='width:100%;width:12px'><img src=dot.gif alt='' width=100%></main>",
        &Url::parse("https://example.org/").unwrap(),
        Some("text/html"),
        &Default::default(),
    ).unwrap();
    assert!(doc.resources.is_empty(), "{:?}", doc.resources);
}

#[test]
fn e2_adjacent_citations() {
    let text = e2_clean("<main><p>(<a href=a>1</a><a href=b>2</a>)</p></main>");
    assert_eq!(
        text,
        "([1](https://example.org/a)[2](https://example.org/b))"
    );
}

#[test]
fn e2_deep_widgets() {
    let body = format!(
        "<main>{}Preserved<img src=plot.png>{}</main>",
        "<div class=share><div class=social-share>".repeat(1200),
        "</div>".repeat(2400)
    );
    let doc = extract_document(
        &body,
        &Url::parse("https://example.org/").unwrap(),
        Some("text/html"),
        &Default::default(),
    )
    .unwrap();
    assert!(doc.content.contains("Preserved"));
    assert_eq!(doc.resources.len(), 1);
}

#[test]
fn directory_and_chrome_do_not_displace_content() {
    let links =
        "<ul><li><a href='/a'>Noise</a><li><a href='/b'>More</a><li><a href='/c'>Other</a></ul>";
    let body = format!("<main><div id=side-menu>{links}</div><p>{}</p><h3>Links</h3><ul class=sidebar><li><a href='/d'>Sidebar</a><li><a href='/e'>Info</a><li><a href='/f'>Menu</a></ul><div class=link-farm>{links}</div><nav>{links}</nav></main>","a".repeat(256));
    let md = e2_clean(&body);
    assert!(
        !md.contains("Noise") && !md.contains("Sidebar") && md.contains(&"a".repeat(256)),
        "{md}"
    );
    let numbers = "<code><span>901</span><span>902</span><span>903</span></code>";
    for html in [
        format!("<pre class=line-numbers>{numbers}</pre><p>No adjacent source</p>"),
        format!("<table><tr><th>Values</th></tr><tr><td><pre class=line-numbers>{numbers}</pre><pre>Data</pre></td></tr></table>"),
        format!("<pre class=line-numbers>{}</pre><pre>Data</pre>",numbers.replace("902","909")),
    ] {
        assert!(e2_clean(&html).contains("901"),"{html}");
    }
}

#[test]
fn responsive_tables_keep_unique_data_and_flex_preserves_punctuation() {
    use pleb::extract::RevealPolicy::{All, Disclosures, None};
    for reveal in [None, All, Disclosures] {
        let render = |html: &str| render_reveal(html, ExtractionScope::Clean, reveal);

        let wide =
        "<table class='hidden md:table'><tr><th>Name</th></tr><tr><td>Original</td></tr></table>";
        let mobile = wide.replace("hidden md:table", "md:hidden");
        let both = format!("{wide}{mobile}");
        assert_eq!(render(&both).matches("Original").count(), 1);
        for changed in [
            mobile.replace("Original", "Unique"),
            mobile.replace("Original", "<a href='/extra'>Original</a>"),
            mobile.replace("md:hidden", "other"),
        ] {
            let md = render(&format!("{wide}{changed}"));
            assert_eq!(md.matches("Name").count(), 2, "{md}");
        }
        let md=render("<main><div class=inline-flex>First</div><div class=inline-flex>Second</div><span class=inline-flex>,</span> (<a href='/a'>1</a><a href='/b'>2</a>)</main>");
        assert!(md.contains("First Second,") && md.contains(")[2]("), "{md}");
    }
}

#[test]
fn f2_gutter_requires_individual_matching_line_targets() {
    for code in [
        "<a href='/one'>1</a><a href='/two'>2</a><a href='/three'>3</a>",
        "<a href='/one'>1</a>\n<a href='/two'>2</a>\n<a href='/three'>3</a>",
        "<span class=num>1\n2\n3</span>",
        "<span id=1>1\n2\n3</span>",
        "<a href='#1'>1</a><a href='#3'>2</a><a href='#3'>3</a>",
    ] {
        let md = e2_clean(&format!(
            "<pre class=line-numbers><code>{code}</code></pre><pre>Data</pre>"
        ));
        assert!(md.contains('2') && md.contains("Data"), "{md}");
    }
    for code in [
        "<span id=L1>1</span><span id=L2>2</span><span id=L3>3</span>",
        "<a href='#L1'>1</a><a href='#L2'>2</a><a href='#L3'>3</a>",
    ] {
        let md = e2_clean(&format!(
            "<pre class=line-numbers><code>{code}</code></pre><pre>Data</pre>"
        ));
        assert!(!md.contains('2') && md.contains("Data"), "{md}");
    }
}

#[test]
fn f2_directory_ignores_discarded_links_but_yields_to_prose() {
    let menu="<div id=side-menu><h3>Files</h3><ul><li><a href=a>Cargo.toml</a><li><a href=b>README.md</a><li><a href=c>LICENSE</a></ul></div>";
    let links = format!("<a href=x>{}</a>", "Noise".repeat(19)).repeat(3);
    for tag in ["aside", "nav", "footer", "header"] {
        let bare = menu.replace("<h3>Files</h3>", "");
        let md = e2_clean(&format!("{bare}<{tag}>{links}</{tag}>"));
        assert!(
            md.contains("Cargo.toml") && !md.contains("Noise"),
            "{tag} {md}"
        );
    }
    let md = e2_clean(&format!(
        "<main>{menu}<p>{}</p></main>",
        "Article ".repeat(40)
    ));
    assert!(!md.contains("Cargo.toml") && md.contains("Article"), "{md}");
}

#[test]
fn f2_heading_and_columns_do_not_protect_chrome() {
    for (tag, class) in [
        ("ul", "related-articles"),
        ("ul", "pagination"),
        ("ul", "tag-cloud"),
        ("ol", "breadcrumb"),
        ("ul", "article-sidebar-links"),
    ] {
        for wrapper in ["", "columns"] {
            let list=format!("<{tag} class='{class}'><li><a href=a>Noise</a><li><a href=b>Older</a><li><a href=c>Next</a></{tag}>");
            let list = if wrapper.is_empty() {
                list
            } else {
                format!("<div class=columns>{list}</div>")
            };
            let md = e2_clean(&format!("<div id=main><h3>Resources</h3>{list}</div>"));
            assert!(!md.contains("Noise"), "{class} {md}");
        }
    }
}

#[test]
fn f2_radio_frequency_needs_billing_context() {
    for controls in ["<div role=radiogroup aria-label='Delivery frequency'><button role=radio aria-checked=true>Daily</button><button role=radio>Monthly</button></div>", "<button role=radio>Yearly</button>"] {
        let doc=extract_document(&format!("<main>{controls}</main>"),&Url::parse("https://example.org").unwrap(), Some("text/html"),&Default::default()).unwrap();
        assert!(doc.ui_gates.is_empty(),"{:?}",doc.ui_gates);
    }
}

#[test]
fn f2_nested_radios_have_one_label_walk() {
    let body = format!(
        "<main><div role=radiogroup aria-label=Billing>{}Monthly{}</div></main>",
        "<div role=radio>".repeat(1600),
        "</div>".repeat(1600)
    );
    let doc = extract_document(
        &body,
        &Url::parse("https://example.org").unwrap(),
        Some("text/html"),
        &Default::default(),
    )
    .unwrap();
    assert_eq!(doc.ui_gates.len(), 1);
    assert_eq!(doc.ui_gates[0].unmounted_labels, ["Monthly"]);
}

#[test]
fn f2_responsive_tables_keep_distinct_semantics() {
    use pleb::extract::RevealPolicy::{All, Disclosures, None};
    for reveal in [None, All, Disclosures] {
        let render = |html: &str| render_reveal(html, ExtractionScope::Clean, reveal);

        let wide =
            "<table class='hidden md:table'><tr><th>Name</th></tr><tr><td>Same</td></tr></table>";
        let mobile = wide.replace("hidden md:table", "md:hidden");
        for attr in ["aria-label", "aria-labelledby", "summary"] {
            let md = render(&format!(
                "{}{}",
                wide.replace("<table", &format!("<table {attr}=Basic")),
                mobile.replace("<table", &format!("<table {attr}=Enterprise"))
            ));
            assert_eq!(md.matches("Same").count(), 2, "{attr} {md}");
        }
        for other in [
            mobile.replace("<th>", "<th scope=row>"),
            mobile.replace("<td>", "<td role=rowheader>"),
            mobile.replace("<td>", "<th>").replace("</td>", "</th>"),
            mobile.replace("<tr>", "<caption>Enterprise</caption><tr>"),
            format!("<h3>Enterprise</h3>{mobile}"),
        ] {
            let md = render(&format!("<h3>Basic</h3>{wide}{other}"));
            assert_eq!(md.matches("Same").count(), 2, "{md}");
        }
    }
}

#[test]
fn f2_inline_flex_boundaries() {
    for (middle, expected) in [
        ("<!--gap-->Second", "First Second Third"),
        ("<strong>Second</strong>", "First **Second** Third"),
        ("−$10", "First −$10 Third"),
    ] {
        let md=e2_clean(&format!("<main><span class=inline-flex>First</span><!--gap--><span class=inline-flex>{middle}</span><span class=inline-flex>Third</span><span class=inline-flex>,</span></main>"));
        assert_eq!(md, format!("{expected},"));
    }
    assert_eq!(e2_clean("<div class='flex justify-between'><span>Compute Credits</span><span>−<!-- -->$10</span></div>"),"Compute Credits −$10");
}

#[test]
fn f2_diagram_dimensions_and_filename_stems() {
    for (name, style, expected) in [
        ("diagram.png", "width:1px!important;height:1px!important", 0),
        ("diagram.png", "width:100%;width:12px!important", 0),
        ("diagram.png", "width:12px !IMPORTANT;width:100%", 0),
        ("dot.gif", "", 0),
        ("pixel.gif", "", 0),
        ("spacer.gif", "", 0),
        ("dot-product-diagram.png", "", 1),
        ("pixel-density-diagram.png", "", 1),
    ] {
        let html=format!("<article><figure><img src='{name}' width=800 height=400 style='{style}'><figcaption>Vector product diagram</figcaption></figure></article>");
        let doc = extract_document(
            &html,
            &Url::parse("https://example.org").unwrap(),
            Some("text/html"),
            &Default::default(),
        )
        .unwrap();
        assert_eq!(doc.resources.len(), expected, "{name} {style}");
    }
}

#[test]
fn wiki_and_documentation_cleanup_keeps_content_links_and_real_headers() {
    for scope in [ExtractionScope::Article, ExtractionScope::Clean] {
        let md = e2_render(
            r##"<main><article>
            <h2><a href="/chapter" class="headerlink">Chapter</a> and <a href="#related">Related topics</a></h2>
            <p>Read <a href="/wiki/Edit">Editing instructions</a> and <a href="/math">[±]</a>.</p>
            <dl><dt>Plain term</dt><dd><strong>Important definition</strong></dd></dl>
            <table><thead><tr><th></th><th></th></tr><tr><th>Item</th><th>Cost</th></tr></thead>
            <tr><td>Setup</td><td>Free</td></tr></table>
            </article></main>"##,
            scope,
        );
        for required in [
            "[Chapter](",
            "[Related topics](",
            "[Editing instructions](",
            "±",
            "**Plain term**",
            "**Important definition**",
            "| Item | Cost |\n| --- | --- |\n| Setup | Free |",
        ] {
            assert!(md.contains(required), "{required}: {md}");
        }
        assert!(!md.contains("|  |  |"), "{md}");
    }
}

#[test]
fn responsive_reveal_keeps_independent_panels_records_and_corner_labels() {
    use pleb::extract::RevealPolicy::{All, Disclosures};
    for reveal in [All, Disclosures] {
        let render = |body: &str| {
            render_reveal(
                &format!("<main>{body}</main>"),
                ExtractionScope::Clean,
                reveal,
            )
        };
        let desktop="<div class='hidden lg:block'><table><tr><th>Basic</th><td>10 GB</td></tr></table></div>";
        for (mobile,expected) in [
            ("<div class='lg:hidden'><table><tr><th>Enterprise</th><td><a href='/extra'>Unlimited</a></td></tr></table></div>","/extra"),
            ("<div class='lg:hidden'><button aria-controls='p' aria-expanded='false'>Details</button><div hidden id=p>Mobile terms</div></div>","Mobile terms"),
            ("<button aria-controls='p' aria-expanded='false'>Details</button><div class='lg:hidden' hidden id=p>Mobile terms</div>","Mobile terms")
        ] {
            let md=render(&format!("{mobile}{desktop}"));
            assert!(md.contains(expected) && md.contains("Basic"),"{md}");
        }
        let mobile = desktop.replace("hidden lg:block", "md:hidden lg:hidden");
        for wide in [
            desktop.to_string(),
            desktop.replace("<div", "<div style='display:none'"),
            desktop.replace("hidden lg:block", "hidden"),
        ] {
            let md = render(&format!("{mobile}{wide}"));
            assert_eq!(md.matches("Basic").count(), 1, "{md}");
        }
        let md=render("<table class='hidden lg:table'><tr><th></th><th>Price</th></tr><tr><td>Micro</td><td>$10</td></tr></table><table class='md:hidden lg:hidden'><tr><th>Size</th><td>Micro</td></tr><tr><th>Price</th><td>$10</td></tr></table>");
        assert!(md.contains("| Size | Price |"), "{md}");
        assert_eq!(md.matches("Micro").count(), 1);
    }
}

#[test]
fn html_table_headers_do_not_consume_records_or_body_spacers() {
    let html="<table><thead><tr><th></th><th></th></tr><tr><th>Name</th><th>Cost</th></tr></thead><tbody><tr><td>Blue</td><td>1</td></tr><tr><td></td><td></td></tr><tr><td>Red</td><td>2</td></tr></tbody></table>";
    for scope in [ExtractionScope::Clean, ExtractionScope::Full] {
        let md = e2_render(html, scope);
        assert!(md.contains("| Blue | 1 |\n|  |  |\n| Red | 2 |"), "{md}");
        assert_eq!(
            md.matches("|  |  |").count(),
            if scope == ExtractionScope::Full { 2 } else { 1 },
            "{md}"
        );
    }
    let md=e2_clean("<table><tr><th scope=row>Release</th><td>Stable</td></tr><tr><th>Site</th><td>Home</td></tr></table>");
    assert!(
        md.contains("| **Release** | Stable |\n| **Site** | Home |"),
        "{md}"
    );
}

#[test]
fn wiki_lookalikes_and_cross_section_links_keep_destinations() {
    let md = e2_clean(
        r##"<main><article class="catlinks"><h2 id="first"><a class="headerlink" href="#other">See other</a></h2>
    <section id="topic"><h3><a class="headerlink" href="#topic">Topic</a></h3></section>
    <table class="catlinks"><tr><th>Release</th><td>Production</td></tr></table>
    <a href="/wiki/Edit"><img src="/OOjs_UI_icon_edit.svg" alt="Map legend"></a>
    <a href="/more?action=edit"><img src="/OOjs_UI_icon_edit.svg" alt="Edit"><img src="/photo.png" alt="Photo"></a>
    <a href="/icons"><img src="/OOjs_UI_icon_edit.svg" alt="Edit"></a></article></main>"##,
    );
    for expected in [
        "[See other](",
        "#other",
        "### Topic",
        "Production",
        "/wiki/Edit",
        "/more?action=edit",
        "/icons",
    ] {
        assert!(md.contains(expected), "{expected}: {md}");
    }
}

#[test]
fn responsive_plan_projection_requires_every_value_and_preserves_controls() {
    let mobile = "<div class='md:hidden lg:hidden'><h2>Basic</h2><button aria-controls='more' aria-expanded='false'>Terms</button><div hidden id='more'>Annual contract</div>
    <table id='storage-mobile'><caption>Storage</caption><thead><tr><th class='sr-only'>Feature</th><th class='sr-only'>Included</th></tr></thead>
    <tbody><tr><th>Read</th><td>Yes</td></tr><tr><th>Write</th><td>No</td></tr></tbody></table></div>";
    let wide = "<div class='hidden lg:block'><table><tr><th>Mode</th><th><h3>Basic</h3></th><th>Enterprise</th></tr><tr id='storage-desktop'><th colspan='3'>Storage</th></tr><tr><th>Read</th><td>Yes</td><td>Yes</td></tr><tr><th>Write</th><td>No</td><td>Yes</td></tr></table></div>";
    for (html, count) in [
        (mobile.replace("<tr><th>Write</th><td>No</td></tr>", ""), 1),
        (mobile.to_owned(), 1),
        (mobile.replace(">No<", ">Private<"), 2),
        (mobile.replace("Yes", "<a href='/read'>Yes</a>"), 2),
    ] {
        let md = render_reveal(
            &format!("<main>{html}{wide}</main>"),
            ExtractionScope::Clean,
            pleb::extract::RevealPolicy::All,
        );
        assert!(md.contains("Annual contract"), "{md}");
        assert_eq!(md.matches("Read").count(), count, "{md}");
    }
}

#[test]
fn responsive_grids_require_corresponding_items_and_preserve_mobile_actions() {
    for bp in ["sm", "md", "lg"] {
        let render = |body: &str| {
            e2_clean(&format!("<main><div class='hidden {bp}:block'><h2>Plan</h2><p>Basic</p></div><div class='{bp}:hidden'><h3>Plan</h3>{body}</div></main>"))
        };
        assert_eq!(render("<p>Basic</p>").matches("Plan").count(), 1);
        for extra in [
            "<p>Premium</p>",
            "<a href='/only'>Basic</a>",
            "<p>Basic</p><button>Manage</button>",
            "<p>Basic</p><input>",
            "<p>Basic</p><span role='button'>Manage</span>",
        ] {
            let md = render(extra);
            assert_eq!(md.matches("Plan").count(), 2, "{extra}: {md}");
        }
        assert!(render("<a href='/only'>Basic</a>").contains("/only"));
    }
    let grid = "<main><div class='hidden lg:grid'><div>A</div><div>B</div><div>Red</div><div>Blue</div></div><div class='lg:hidden'><div><h3>A</h3><p>Red</p></div><div><h3>B</h3><p>Blue</p></div></div></main>";
    assert_eq!(e2_clean(grid).matches("Red").count(), 1);
    assert_eq!(
        e2_clean(&grid.replace(
            "<div>Red</div><div>Blue</div>",
            "<div>Blue</div><div>Red</div>"
        ))
        .matches("Red")
        .count(),
        2
    );
}

#[test]
fn grid_projection_requires_one_consistent_column_and_preserves_the_selector() {
    let wide = "<div class='hidden lg:grid'><div><div>Basic</div><div>Pro</div></div><div><h3>Limits</h3><div><div>Hours</div><div>10</div><div>20</div></div><div><div>Storage</div><div>2 GB</div><div>5 GB</div></div></div></div>";
    let mobile = "<div class='lg:hidden'><button>Pick plan</button><select><option>Basic</option></select><div><h3>Limits</h3><div><div>Hours</div><div>10</div></div><div><div>Storage</div><div>2 GB</div></div></div></div>";
    for (narrow, expected) in [
        (mobile.to_string(), 1),
        (mobile.replace("Basic", "Enterprise"), 2),
        (mobile.replace("Hours", "<button>Hours</button>"), 2),
        (mobile.replace("2 GB", "5 GB"), 2),
        (mobile.replace("Hours", "Unique hours"), 2),
        (mobile.replace("Storage", "<a href='/more'>Storage</a>"), 2),
    ] {
        let md = e2_clean(&format!("<main>{wide}{narrow}</main>"));
        assert_eq!(md.matches("Limits").count(), expected, "{md}");
        assert!(md.contains("Pick plan"), "{md}");
        if narrow.contains("Enterprise") {
            assert!(md.contains("Enterprise"), "{md}");
        }
    }
    for desktop in [
        wide.replace("Pro", "Basic"),
        wide.replace("<div>Hours</div>", "<div><button>Hours</button></div>"),
    ] {
        let md = e2_clean(&format!("<main>{desktop}{mobile}</main>"));
        assert_eq!(md.matches("Storage").count(), 2, "{md}");
    }
}

#[test]
fn grid_item_and_anchor_boundaries_survive() {
    let render = |wide: &str, narrow: &str| {
        e2_clean(&format!("<main><div class='hidden lg:grid'>{wide}</div><div class='lg:hidden'>{narrow}</div></main>"))
    };
    let md = render(
        "<div><a href='/only'></a>Upgrade</div><p>Basic</p>",
        "<a href='/only'>Upgrade</a><p>Basic</p>",
    );
    assert!(md.contains("[Upgrade](") && md.contains("/only)"), "{md}");
    let md = render("<p>1</p><p>0</p><p>GB</p>", "<p>1<span>0</span> GB</p>");
    assert!(md.contains("10 GB"), "{md}");
    let md = render(
        "<p><span>1</span> <span>0</span></p><p>GB</p>",
        "<p><span>1</span><span>0</span></p><p>GB</p>",
    );
    assert!(md.contains("10"), "{md}");
}
#[test]
fn caption_and_dash_records_are_gfm_data() {
    for scope in [ExtractionScope::Clean, ExtractionScope::Article] {
        for other in ["", "<tr><td>Next</td><td>2</td></tr>"] {
            let md=e2_render(&format!("<article><table><caption>Rates</caption><tr><td>-</td><td>-</td></tr>{other}</table></article>"),scope);
            assert!(
                md.contains("Rates\n\n|||\n| --- | --- |\n| - | - |"),
                "{md}"
            );
        }
    }
}

#[test]
fn hidden_only_drawer_never_emits_an_empty_disclosure() {
    let md=render_reveal("<main><div><button aria-expanded=false>Details</button><div style='height:0'><span hidden>later</span></div></div></main>",ExtractionScope::Clean,pleb::extract::RevealPolicy::All);
    assert!(!md.contains("Disclosure:") && !md.contains("later"), "{md}");
}

#[test]
fn docs_utilities_keep_visible_warnings_authors_and_substantive_links() {
    let url = Url::parse("https://example.org/guide").unwrap();
    let html = r#"<meta name="author" content="A. Writer">
        <script type="application/ld+json">{"@type":"Article","author":{"@type":"Person","name":"GitHub User"}}</script>
        <main><article><h1>Guide</h1><p class="byline">By A. Writer</p>
        <div class="version-warning" role="alert">This version is deprecated.</div>
        <div class="version-warning inactive" style="display:block">Visible warning</div>
        <div class="noprint">See <a href="/wiki/Help:Notes">substantive help</a> for more information.</div>
        <ul><li>Read <a href="/edit/main/guide">the revision</a></li><li><a href="/issues/new">Issue form</a></li></ul>
        <p>Search Shortcut cmd + k opens the search menu.</p></article></main>"#;
    for scope in [ExtractionScope::Clean, ExtractionScope::Article] {
        let doc = extract_document(
            html,
            &url,
            Some("text/html"),
            &ExtractOptions {
                scope,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(doc.author.as_deref(), Some("A. Writer"));
        for phrase in [
            "By A. Writer",
            "version is deprecated",
            "Visible warning",
            "substantive help",
            "the revision",
            "Issue form",
            "Search Shortcut",
        ] {
            assert!(doc.content.contains(phrase), "{phrase}: {}", doc.content);
        }
    }
    assert!(ParsedHtml::parse(
        "<meta name=author content='GitHub User'><nav><a href='/repo'>GitHub User</a></nav>"
    )
    .document_metadata()
    .author
    .is_none());
    let full = e2_render(
        include_str!("corpus/frontier_docs_chrome_and_noprint.html"),
        ExtractionScope::Full,
    );
    assert!(
        full.contains("Stale package") && full.contains("Report an issue"),
        "{full}"
    );
}

#[test]
fn streaming_grid_preserves_unique_mobile_values_and_genuine_disclosures() {
    let fixture = include_str!("corpus/frontier_render_nextjs_stream_and_icons.html");
    let changed = fixture.replace("<div>25</div></div>", "<div>Unique quota</div></div>");
    let body = e2_clean(&changed);
    assert!(
        body.contains("Unique quota")
            && body.contains("Select Plan")
            && body.contains("Mobile guide"),
        "{body}"
    );
    let url = Url::parse("https://example.org/plans").unwrap();
    let hidden = fixture
        .replace(
            "style=\"height:0px\"",
            "hidden id=rates style=\"height:0px\"",
        )
        .replace("aria-expanded", "aria-controls=rates aria-expanded");
    let doc =
        extract_document(&hidden, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert!(
        !doc.content.contains("Monthly quota") && !doc.ui_gates.is_empty(),
        "{doc:?}"
    );
    let body = render_reveal(
        &hidden,
        ExtractionScope::Clean,
        pleb::extract::RevealPolicy::All,
    );
    assert!(
        body.contains("Start for free") && body.contains("Monthly quota"),
        "{body}"
    );
    let ordinary=e2_clean("<main><div class='grid grid-cols-3'><div>Card</div><div><svg><rect/></svg></div><div>News</div></div></main>");
    assert!(!ordinary.contains("[icon]"));
}

#[test]
fn collapsed_preview_requires_surviving_values_and_preserves_rescue() {
    for (attributes, body, expected) in [
        (
            "role='complementary' style='height:0px'",
            "<table><tr><td>Cost</td><td>75</td></tr></table>",
            "75",
        ),
        (
            "class='version-warning go-Hidden'",
            "Inactive release details",
            "Inactive release details",
        ),
        (
            "hidden class='version-warning inactive'",
            "Retired release details",
            "Retired release details",
        ),
    ] {
        let html=format!("<main><button aria-expanded='false' aria-controls='p'>Open rates</button><div id='p' {attributes}>{body}</div></main>");
        let doc = extract_document(
            &html,
            &Url::parse("https://example.org/").unwrap(),
            Some("text/html"),
            &Default::default(),
        )
        .unwrap();
        assert!(
            !doc.ui_gates.is_empty() && !doc.content.contains(expected),
            "{doc:?}"
        );
        let md = render_reveal(
            &html,
            ExtractionScope::Clean,
            pleb::extract::RevealPolicy::Disclosures,
        );
        assert!(
            md.contains(expected) && (expected != "75" || md.contains("Cost")),
            "{md}"
        );
    }
    let html="<main><button aria-expanded=false aria-controls=p>Open rates</button><div id=p style='height:0px'><table><tr><td>Rate</td><td><span hidden><img src='/value' alt='Premium'></span></td></tr></table></div></main>";
    let doc = extract_document(
        html,
        &Url::parse("https://example.org/").unwrap(),
        Some("text/html"),
        &Default::default(),
    )
    .unwrap();
    assert!(!doc.ui_gates.is_empty(), "{doc:?}");
}

#[test]
fn docs_widgets_require_bounded_classes_and_utility_shape() {
    let md = e2_clean(
        r#"<main>
    <div role="alert" class="version-warning inactive">Deprecated</div>
    <section class="conversion inactive"><h2>Unit conversion</h2>Warnings here</section>
    <div class="version-warning go-Hidden" style="color:red">Stale</div>
    <div class="version-warning go-Hidden" style="display:block">Current</div>
    <div class="warning u-hidden"><h2>Read carefully</h2></div>
    <div class="version-warning is-hidden" style="display: BLOCK">Reactivated</div>
    <table><tr class="noprint"><td><a href="/wiki/Help:A">Alpha</a></td><td><a href="/wiki/Help:B">Beta</a></td></tr></table>
    <div class="noprint"><a href="/login?next=/wiki/Help:edit">Login</a></div>
    <div class="research">Use the Ctrl shortcut to search.</div>
    <ul><li><a href="/edit/profile">Update profile</a></li><li><a href="/issues/new">Create ticket</a></li></ul></main>"#,
    );
    for phrase in [
        "Deprecated",
        "Unit conversion",
        "Warnings here",
        "Current",
        "Read carefully",
        "Reactivated",
        "Alpha",
        "Beta",
        "Login",
        "Use the Ctrl",
        "Update profile",
        "Create ticket",
    ] {
        assert!(md.contains(phrase), "{phrase} {md}");
    }
    assert!(!md.contains("Stale"), "{md}");
}

#[test]
fn comparison_picker_and_icons_require_corroboration() {
    let fixture = include_str!("corpus/frontier_render_nextjs_stream_and_icons.html");
    for (changed, expected) in [
        (
            fixture.replace("Select Plan", "Select Plan (mobile billing is annual only)"),
            "annual only",
        ),
        (
            fixture.replace(
                "</select>",
                "</select><select><option>Monthly billing</option></select>",
            ),
            "Monthly billing",
        ),
        (
            fixture.replace(
                "Mobile guide</a>",
                "Mobile guide</a><div><h3>Other</h3><div>Unique section</div></div>",
            ),
            "Select Plan",
        ),
        (fixture.replace("<option>Pro</option>", ""), "Select Plan"),
    ] {
        let md = e2_clean(&changed);
        assert!(md.contains(expected), "{md}");
    }
    let md =
        e2_clean(&fixture.replace("<div><svg>", "<div data-grid-cell><svg class='icon-check'>"));
    assert!(md.contains("[icon]") && !md.contains('✓'), "{md}");
    let row="<div class='grid grid-cols-3'><div>Staff</div><div><svg><rect/></svg></div><div><span class='sr-only'>Decorative</span></div></div>";
    let md = e2_clean(&format!(
        "<main><div class='grid'><div><h3>Directory</h3></div>{row}{row}</div></main>"
    ));
    assert!(!md.contains("[icon]") && !md.contains("Decorative"), "{md}");
}

#[test]
fn stream_completion_requires_executable_calls_and_owned_panels() {
    for script in [
        r#"<script type="text/plain">$RC("B:1","S:1")</script>"#,
        r#"<script>// $RC("B:1","S:1")</script>"#,
        r#"<script>/* $RC("B:1","S:1") */</script>"#,
        r#"<script>let example='$RC("B:1","S:1")'</script>"#,
    ] {
        let md = e2_clean(&format!(
            r#"<main>Intro<!--$?--><template id="B:1"></template><!--/$--></main><div hidden role="tabpanel" id="S:1">Unclaimed text</div>{script}"#
        ));
        assert!(!md.contains("Unclaimed"), "{md}");
    }
    for attrs in ["id='S:2'", "role='tabpanel'"] {
        let html=format!("<main>Intro<div><button aria-expanded=false>Show more</button><div hidden {attrs}>Independent content that belongs to another component</div></div></main>");
        let md = render_reveal(
            &html,
            ExtractionScope::Clean,
            pleb::extract::RevealPolicy::Disclosures,
        );
        assert!(!md.contains("Independent"), "{md}");
    }
}

#[test]
fn nested_utilities_and_shared_preview_scale_linearly() {
    fn check(label: &str, build: impl Fn(usize) -> String, preparse: bool) {
        let url = Url::parse("https://example.org/").unwrap();
        let options = ExtractOptions {
            scope: ExtractionScope::Clean,
            ..Default::default()
        };
        let measure = |factor| {
            let html = build(factor);
            (0..3)
                .map(|_| {
                    let begin = std::time::Instant::now();
                    let parsed = preparse.then(|| ParsedHtml::parse(&html));
                    let start = thread_cpu_time();
                    let doc = pleb::extract::extract_document_parsed(
                        &html,
                        parsed,
                        &url,
                        Some("text/html"),
                        &options,
                    )
                    .unwrap();
                    assert!(doc.content.contains("Value"));
                    (thread_cpu_time() - start, begin.elapsed())
                })
                .min()
                .unwrap()
        };
        let (small, total_small) = measure(1);
        let (large, total_large) = measure(4);
        eprintln!(
            "{label} timed {small:?} -> {large:?}, end-to-end {total_small:?} -> {total_large:?}"
        );
        assert!(
            large < small * 9 + std::time::Duration::from_millis(10),
            "{label}: {small:?} -> {large:?}"
        );
    }

    let nested = |depth| {
        format!(
            "{}Value{}",
            "<div class=noprint>".repeat(depth),
            "</div>".repeat(depth)
        )
    };
    // Growing depth also grows html5ever's open-element stack. Time pruning
    // and rendering on a freshly parsed DOM, then exercise the whole pipeline
    // at fixed depth with the same total number of utility elements.
    check(
        "nested utilities",
        |n| format!("<main>{}</main>", nested(600 * n)),
        true,
    );
    check(
        "sibling utilities",
        |n| format!("<main>{}</main>", nested(600).repeat(n)),
        false,
    );
    check(
        "shared preview",
        |n| {
            format!(
                "<main>{}<div id=p style='height:0px'><table>{}</table></div></main>",
                "<button aria-expanded=false aria-controls=p>Rates</button>".repeat(400 * n),
                "<tr><td>Value</td><td>75</td></tr>".repeat(400 * n)
            )
        },
        false,
    );
}

#[test]
fn wave1_feed_and_openapi_embedded_esc_osc_keep_offsets_and_strip_cleanly() {
    let feed_url = Url::parse("https://releases.example.com/feed.xml").unwrap();
    let rss = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
        "<rss version=\"2.0\"><channel>",
        "<title>\x1b[31mRelease \x1b]52;c;ZGF0YQ==\x07Feed [31m</title>",
        "<link>https://releases.example.com/</link>",
        "<description>Summary \u{009D}0;spoof\u{009C}notes.</description>",
        "<item><title>\x1b[31mAlpha\x1b[0m Release</title>",
        "<link>https://releases.example.com/alpha</link>",
        "<description>First entry with literal [31m marker and \x1b]52;c;ZGF0YQ==\x07payload.</description></item>",
        "<item><title>\u{009B}1mBeta\u{009B}0m Release</title>",
        "<link>https://releases.example.com/beta</link>",
        "<description>Second entry with \u{009D}0;spoof\u{009C}details and clear_offset_anchor.</description></item>",
        "</channel></rss>",
    );

    // Default + paginated continuation across next_offset keeps exact UTF-8 boundaries and zero escape leaks.
    let full = extract_document(
        rss,
        &feed_url,
        Some("application/rss+xml"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(full.title.as_deref(), Some("Release Feed [31m"));
    assert!(full.content.contains("literal [31m marker"));
    for forbidden in [
        "\x1b",
        "\x07",
        "\u{009B}",
        "\u{009D}",
        "\u{009C}",
        "52;c;ZGF0YQ==",
        "spoof",
    ] {
        assert!(
            !full.content.contains(forbidden),
            "feed content leaked {forbidden:?}: {:?}",
            full.content
        );
    }

    let first_page = extract_document(
        rss,
        &feed_url,
        Some("application/rss+xml"),
        &ExtractOptions {
            max_bytes: Some(140),
            ..Default::default()
        },
    )
    .unwrap();
    let next_offset = first_page
        .next_offset
        .expect("truncated feed page must expose next_offset");
    assert!(
        next_offset > 0
            && next_offset <= full.content.len()
            && full.content.is_char_boundary(next_offset),
        "invalid next_offset {next_offset} for len {}",
        full.content.len()
    );
    let second_page = extract_document(
        rss,
        &feed_url,
        Some("application/rss+xml"),
        &ExtractOptions {
            offset: next_offset,
            max_bytes: Some(400),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        second_page.content.contains("Beta Release")
            && second_page.content.contains("clear_offset_anchor"),
        "continuation page missed second entry: {:?}",
        second_page.content
    );
    assert!(!second_page.content.contains('\x1b') && !second_page.content.contains("spoof"));

    // OpenAPI 3.0.3 with embedded ESC/OSC/C1 in title, summary, responses, schema, and unresolved $ref warning.
    let api_url = Url::parse("https://api.example.com/openapi.json").unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.3",
        "info": {
            "title": "\u{001b}[31mControl \u{001b}]52;c;ZGF0YQ==\u{0007}API [31m",
            "version": "1.0.0"
        },
        "paths": {
            "/items": {
                "get": {
                    "operationId": "listItems",
                    "summary": "\u{001b}]52;c;ZGF0YQ==\u{0007}List items [31m",
                    "responses": { "200": { "description": "\u{009b}32mOK\u{009b}0m" } }
                }
            },
            "/broken/\u{001b}[31mref\u{001b}[0m": {
                "$ref": "#/components/pathItems/Missing"
            }
        },
        "components": {
            "schemas": {
                "\u{009d}0;spoof\u{009c}Item": {
                    "type": "object",
                    "properties": { "id": { "type": "string" } }
                }
            }
        }
    })
    .to_string();

    for opts in [
        ExtractOptions::default(),
        ExtractOptions {
            format: OutputFormat::Text,
            ..Default::default()
        },
        ExtractOptions {
            outline: true,
            ..Default::default()
        },
        ExtractOptions {
            sections: vec!["GET /items".into()],
            ..Default::default()
        },
        ExtractOptions {
            focus: Some("listItems".into()),
            ..Default::default()
        },
    ] {
        let doc =
            extract_document_bytes(spec.as_bytes(), &api_url, Some("application/json"), &opts)
                .unwrap();
        for forbidden in [
            "\x1b",
            "\x07",
            "\u{009B}",
            "\u{009D}",
            "\u{009C}",
            "52;c;ZGF0YQ==",
            "spoof",
            "[31mControl",
            "[31mref",
            "32mOK",
        ] {
            assert!(
                !doc.content.contains(forbidden),
                "openapi content leaked {forbidden:?} for {opts:?}: {:?}",
                doc.content
            );
            if let Some(warning) = doc.warning.as_deref() {
                assert!(
                    !warning.contains(forbidden),
                    "openapi warning leaked {forbidden:?} for {opts:?}: {warning:?}"
                );
            }
        }
        assert!(
            doc.content.contains("[31m"),
            "literal [31m lost for {opts:?}: {:?}",
            doc.content
        );
    }
}

#[test]
fn wave1_charset_utf16_meta_and_xml_decl_counterexamples() {
    // 8-bit HTML omitting charset= from Content-Type with misleading UTF-16* meta declarations
    // and a non-UTF-8 byte in a comment must decode cleanly as UTF-8 (never UTF-16 gibberish).
    for meta in [
        r#"<meta charset="utf-16">"#,
        r#"<meta charset="utf-16le">"#,
        r#"<meta charset="utf-16be">"#,
        r#"<meta http-equiv="Content-Type" content="text/html; charset=utf-16">"#,
    ] {
        let mut bytes =
            format!("<!DOCTYPE html><html><head>{meta}<title>Café Notes</title></head><body><!-- ")
                .into_bytes();
        bytes.push(0xE9);
        bytes.extend_from_slice(
            " --><main><h1>Café Notes</h1><p>Readable UTF-8 — résumé intact.</p></main></body></html>"
                .as_bytes(),
        );
        let url = Url::parse("https://legacy.example.com/utf16").unwrap();
        let doc =
            extract_document_bytes(&bytes, &url, Some("text/html"), &ExtractOptions::default())
                .unwrap();
        assert_eq!(doc.title.as_deref(), Some("Café Notes"), "meta={meta}");
        assert!(
            doc.content.contains("Readable UTF-8 — résumé intact.")
                && !doc.content.contains('\u{FFFD}'),
            "meta={meta}: {:?}",
            doc.content
        );
    }

    // Single-quoted and double-quoted <?xml encoding="..."?> sniffing across XML / absent MIME types.
    for (decl, ct) in [
        (
            r#"<?xml version="1.0" encoding='windows-1252'?>"#,
            Some("application/xml"),
        ),
        (
            r#"<?xml version="1.0" encoding="iso-8859-1"?>"#,
            Some("text/xml"),
        ),
        (r#"<?xml version="1.0" encoding="windows-1252"?>"#, None),
    ] {
        let mut bytes = decl.as_bytes().to_vec();
        bytes.extend_from_slice(b"<doc>Caf\xe9 \x93ok\x94 \x8012</doc>");
        let decoded = decode_text_bytes(&bytes, ct);
        assert!(
            decoded.contains("Café “ok” €12") && !decoded.contains('\u{FFFD}'),
            "decl={decl} ct={ct:?}: {decoded:?}"
        );
    }

    // ASCII-sniffed <?xml encoding="utf-16"?> on 8-bit XML maps to UTF-8, while explicit UTF-16 header/BOM still works.
    let xml_utf16_lie =
        b"<?xml version=\"1.0\" encoding=\"utf-16\"?><!-- \xe9 --><doc>Caf\xc3\xa9</doc>";
    let decoded_lie = decode_text_bytes(xml_utf16_lie, Some("application/xml"));
    assert!(decoded_lie.contains("<doc>Café</doc>"), "{decoded_lie:?}");
    let real_utf16_le = b"<\x00p\x00>\x00O\x00K\x00<\x00/\x00p\x00>\x00";
    assert_eq!(
        decode_text_bytes(real_utf16_le, Some("text/html; charset=utf-16le")),
        "<p>OK</p>"
    );
}

#[test]
fn wave1_whole_doc_focus_literal_distinguishes_absent_vs_elsewhere_vs_truncated() {
    use pleb::extract::FocusOutcome;

    let filler =
        "Operational architecture note covering connection pooling and graceful shutdown windows. "
            .repeat(14);
    let html = format!(
        "<!doctype html><html><head><title>Pool Guide</title></head><body><main>\
         <h1>Pool Guide</h1>\
         <h2>Overview</h2>\
         <p>Connection pooling coordinates alpha_lease_token worker leases with <a href=\"https://docs.example.com/hidden_href_token\">the docs</a>. {filler}</p>\
         <h2>Recovery</h2>\
         <p>Call drain_idle_sockets after rotating backend certificates. {filler}</p>\
         </main></body></html>"
    );
    let url = Url::parse("https://docs.example.com/pool").unwrap();

    // 1. Literal absent from entire extracted document (and literal hidden only inside link href).
    for missing_literal in ["nonexistent_symbol_xyz", "hidden_href_token"] {
        let doc = extract_document(
            &html,
            &url,
            Some("text/html"),
            &ExtractOptions {
                focus: Some(format!("pooling {missing_literal}")),
                max_bytes: Some(260),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(doc.focus_outcome, Some(FocusOutcome::MissingLiteral));
        let warn = doc.warning.as_deref().unwrap_or("");
        assert!(
            warn.contains("absent from entire extracted document")
                && warn.contains(missing_literal)
                && !warn.contains("present elsewhere"),
            "literal={missing_literal}: {warn:?}"
        );
    }

    // 2. Two literals in different sections separated by filler cannot both fit in a 100-byte excerpt,
    //    so whichever section focus ranks first, the other literal is present elsewhere in the doc.
    let elsewhere = extract_document(
        &html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            focus: Some("alpha_lease_token drain_idle_sockets".into()),
            max_bytes: Some(100),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(elsewhere.focus_outcome, Some(FocusOutcome::MissingLiteral));
    let warn = elsewhere.warning.as_deref().unwrap_or("");
    assert!(
        warn.contains("missing from excerpt")
            && warn.contains("present elsewhere in extracted document")
            && (warn.contains("alpha_lease_token") || warn.contains("drain_idle_sockets")),
        "{warn:?}"
    );

    // 3. Pre-truncated feed (max_entries=1 hides entry 2) must NOT falsely claim whole-document absence.
    let feed_url = Url::parse("https://news.example.com/rss.xml").unwrap();
    let rss = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
        "<rss version=\"2.0\"><channel><title>News</title>",
        "<item><title>First</title><link>https://news.example.com/1</link><description>Pooling overview note.</description></item>",
        "<item><title>Second</title><link>https://news.example.com/2</link><description>Contains drain_idle_sockets detail.</description></item>",
        "</channel></rss>",
    );
    let truncated_feed = extract_document(
        rss,
        &feed_url,
        Some("application/rss+xml"),
        &ExtractOptions {
            focus: Some("Pooling drain_idle_sockets".into()),
            max_entries: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        truncated_feed.focus_outcome,
        Some(FocusOutcome::MissingLiteral)
    );
    let feed_warn = truncated_feed.warning.as_deref().unwrap_or("");
    assert!(
        feed_warn.contains("focus literal missing from excerpt")
            && !feed_warn.contains("absent from entire extracted document"),
        "{feed_warn:?}"
    );
}

#[test]
fn wave2_pre_sibling_toolbars_repeated_buttons_and_rendered_link_unwrap_inverses() {
    let base = Url::parse("https://docs.example.org/guide").unwrap();

    // 1. `<pre>` sibling toolbars (both inside `<pre>` alongside `<code>` and as wrapper
    //    siblings of `<pre>`) are stripped while CodeMirror `.cm-line` fold widgets and
    //    `frontier_code_block_line_wrappers.html` stay intact.
    let pre_html = r#"<!doctype html><html><head><title>Code Guide</title></head><body><main>
        <h1>Code Guide</h1>
        <p>Inspect the examples below.</p>
        <div class="code-block">
            <pre><code>fn wrapper_sib() -> u32 { 7 }</code></pre>
            <div class="code-toolbar"><button type="button">Copy</button></div>
        </div>
        <div class="code-block">
            <div class="toolbar"><span>bash</span><button type="button">Copy code</button></div>
            <pre><code>echo wrapped_ok</code></pre>
        </div>
        <pre>
            <div class="code-header"><span>rust</span><button type="button">Copy</button></div>
            <code class="language-rust">fn inner_sib() -> bool { true }</code>
        </pre>
        <pre><code class="language-js"><div class="cm-line"><span role="button">▾</span><span>const fold_kept = 42;</span></div><div class="cm-line"><span>export default fold_kept;</span></div></code></pre>
    </main></body></html>"#;
    let pre_doc = extract_document(
        pre_html,
        &base,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .expect("extract pre_html");
    assert!(pre_doc.content.contains("fn wrapper_sib() -> u32 { 7 }"));
    assert!(pre_doc.content.contains("echo wrapped_ok"));
    assert!(pre_doc.content.contains("fn inner_sib() -> bool { true }"));
    assert!(pre_doc.content.contains("const fold_kept = 42;"));
    assert!(pre_doc.content.contains("export default fold_kept;"));
    assert!(!pre_doc.content.contains("Copy"), "{}", pre_doc.content);
    assert!(pre_doc.warning.is_none(), "{:?}", pre_doc.warning);

    // Verify `frontier_code_block_line_wrappers.html` still preserves every CodeMirror line cleanly.
    let cm_raw = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/corpus/frontier_code_block_line_wrappers.html"),
    )
    .unwrap();
    let cm_body = cm_raw.split_once('\n').unwrap().1;
    let cm_doc = extract_document(
        cm_body,
        &Url::parse("https://docs.example.dev/guides/install").unwrap(),
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(cm_doc
        .content
        .contains("function ChatRoom() {\n  return null;\n}"));

    // 2. Repeated href-less buttons and `#`/action links are pruned with zero warning/content clutter,
    //    while distinct-href arXiv `[pdf]` and rustdoc `source` links stay intact.
    let repeated_html = r##"<!doctype html><html><head><title>Papers</title></head><body><main>
        <h1>Papers</h1>
        <ul>
            <li>Alpha study <a href="/pdf/2501.00001">[pdf]</a> <a href="/src/a.rs">source</a> <button type="button">Copy</button> <a href="#share">Share</a></li>
            <li>Beta study <a href="/pdf/2501.00002">[pdf]</a> <a href="/src/b.rs">source</a> <button type="button">Copy</button> <a href="#share">Share</a></li>
            <li>Gamma study <a href="/pdf/2501.00003">[pdf]</a> <a href="/src/c.rs">source</a> <button type="button">Copy</button> <a href="#share">Share</a></li>
            <li>Delta study <a href="/pdf/2501.00004">[pdf]</a> <a href="/src/d.rs">source</a> <button type="button">Copy</button> <a href="#share">Share</a></li>
            <li>Epsilon study <a href="/pdf/2501.00005">[pdf]</a> <a href="/src/e.rs">source</a> <a href="#share">Share</a></li>
        </ul>
    </main></body></html>"##;
    let rep_doc = extract_document(
        repeated_html,
        &Url::parse("https://arxiv.example.org/list/cs.SE/recent").unwrap(),
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(
        rep_doc.warning.is_none(),
        "no warning clutter: {:?}",
        rep_doc.warning
    );
    assert!(!rep_doc.content.contains("Copy"), "{}", rep_doc.content);
    assert!(!rep_doc.content.contains("Share"), "{}", rep_doc.content);
    assert_eq!(
        rep_doc.content.matches("[pdf]").count(),
        5,
        "{}",
        rep_doc.content
    );
    assert_eq!(
        rep_doc.content.matches("[source]").count(),
        5,
        "{}",
        rep_doc.content
    );
    assert!(rep_doc.content.contains("/pdf/2501.00001") && rep_doc.content.contains("/src/e.rs"));

    // 3. Rendered-link tracking redirect unwrap: public redirect unwraps cleanly, while
    //    `ratchet_signed_urls.html`, `<img src>`, `navigation_links` (crawl), userinfo,
    //    non-HTTP(S), and public->private literal traps stay untouched.
    let redir_html = r#"<!doctype html><html><head><title>Refs</title></head><body><main>
        <h1>Refs</h1>
        <p><a href="https://duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Fserde%2Flatest%2Fserde%2F%3Futm_source%3Dddg&amp;rut=1">Serde</a></p>
        <p><a href="https://tracker.example.org/out?url=https%3A%2F%2Fuser%3Apass%40secret.example.org%2F">Cred Trap</a></p>
        <p><a href="https://tracker.example.org/out?url=http%3A%2F%2F127.0.0.1%2Fadmin">Loopback Trap</a></p>
        <p><a href="https://tracker.example.org/out?url=http%3A%2F%2F169.254.169.254%2Flatest%2F">Metadata Trap</a></p>
        <p><a href="https://tracker.example.org/redirect?target=javascript%3Aalert(1)">JS Trap</a></p>
        <p><img src="https://tracker.example.org/out?url=https%3A%2F%2Fcdn.example.org%2Fimg.png" alt="Chart"></p>
    </main></body></html>"#;
    let redir_base = Url::parse("https://results.example.org/page").unwrap();
    let parsed_redir = ParsedHtml::parse(redir_html);
    let nav_links = parsed_redir.links(&redir_base);
    assert!(
        nav_links
            .iter()
            .any(|u| u.as_str().starts_with("https://duckduckgo.com/l/?uddg=")),
        "navigation links for crawl must NOT unwrap tracking redirects: {nav_links:?}"
    );
    let redir_doc = extract_document(
        redir_html,
        &redir_base,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(redir_doc
        .content
        .contains("https://docs.rs/serde/latest/serde/)"));
    assert!(!redir_doc.content.contains("utm_source="));
    assert!(!redir_doc.content.contains("duckduckgo.com/l/"));
    assert!(!redir_doc.content.contains("user:pass@secret.example.org"));
    assert!(!redir_doc.content.contains("http://127.0.0.1/admin"));
    assert!(!redir_doc.content.contains("http://169.254.169.254/"));
    assert!(!redir_doc.content.contains("javascript:alert"));
    assert!(
        redir_doc.content.contains(
            "![Chart](https://tracker.example.org/out?url=https%3A%2F%2Fcdn.example.org%2Fimg.png)"
        ),
        "img src must never be unwrapped: {}",
        redir_doc.content
    );

    // `ratchet_signed_urls.html` signed query URLs remain completely intact.
    let signed_raw = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/corpus/ratchet_signed_urls.html"),
    )
    .unwrap();
    let signed_body = signed_raw.split_once('\n').unwrap().1;
    let signed_doc = extract_document(
        signed_body,
        &Url::parse("https://cdn.example.com/assets").unwrap(),
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(signed_doc.content.contains("X-Amz-Signature="));
}

#[test]
fn wave2_find_exact_phrase_absence_single_expand_and_multi_match_behavior() {
    let base = Url::parse("https://docs.example.org/manual").unwrap();
    let filler = "Background architecture paragraph explaining routing invariants. ".repeat(14);
    let html = format!(
        r#"<!doctype html><html><head><title>Manual</title></head><body><main>
        <h1>Manual</h1>
        <h2>Overview</h2><p>Alpha token appears here and beta token appears later in another sentence.</p>
        <h2>Alpha Section</h2><p>Unique exact phrase: connection_pool_limit applies to idle sockets.</p><p>{filler}</p>
        <h2>Retry One</h2><p>First repeated_token occurrence in retry one. {filler}</p>
        <h2>Retry Two</h2><p>Second repeated_token occurrence in retry two. {filler}</p>
        <h2>Retry Three</h2><p>Third repeated_token occurrence in retry three. {filler}</p>
    </main></body></html>"#
    );

    // 1. Exact case-insensitive phrase match — NO all_terms fallback when terms are split!
    let split_miss = extract_document(
        &html,
        &base,
        Some("text/html"),
        &ExtractOptions {
            find: Some("alpha token beta token".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let fr_miss = split_miss.find_result.as_ref().expect("find_result");
    assert_eq!(fr_miss.total_matches, 0);
    assert!(fr_miss.complete && fr_miss.certified_absent && !fr_miss.expanded);
    assert!(split_miss.content.len() < 500, "{}", split_miss.content);
    assert!(split_miss
        .content
        .contains("certified absent across complete clean document"));

    // 2. Single case-insensitive match auto-expands enclosing section (and bounds to max_bytes).
    let single = extract_document(
        &html,
        &base,
        Some("text/html"),
        &ExtractOptions {
            find: Some("CONNECTION_POOL_LIMIT".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let fr_single = single.find_result.as_ref().unwrap();
    assert_eq!(fr_single.total_matches, 1);
    assert!(fr_single.complete && !fr_single.certified_absent && fr_single.expanded);
    assert!(
        single.content.contains("## Alpha Section")
            && single.content.contains("connection\\_pool\\_limit"),
        "{}",
        single.content
    );
    assert!(!single.content.contains("## Retry One"));

    let single_tight = extract_document(
        &html,
        &base,
        Some("text/html"),
        &ExtractOptions {
            find: Some("connection_pool_limit".into()),
            max_bytes: Some(180),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        single_tight.content.len() <= 180,
        "len={}",
        single_tight.content.len()
    );
    assert!(
        single_tight.content.contains("connection\\_pool\\_limit"),
        "{}",
        single_tight.content
    );
    assert!(single_tight.truncated);

    // 3. Multi-match expands when within budget, or returns deduplicated section-anchored snippets + exact count when exceeding budget.
    let multi_fit = extract_document(
        &html,
        &base,
        Some("text/html"),
        &ExtractOptions {
            find: Some("repeated_token".into()),
            max_bytes: Some(16_000),
            ..Default::default()
        },
    )
    .unwrap();
    let fr_fit = multi_fit.find_result.as_ref().unwrap();
    assert_eq!(fr_fit.total_matches, 3);
    assert!(fr_fit.expanded && !multi_fit.truncated);
    assert!(
        multi_fit.content.contains("## Retry One") && multi_fit.content.contains("## Retry Three")
    );

    let multi_snip = extract_document(
        &html,
        &base,
        Some("text/html"),
        &ExtractOptions {
            find: Some("repeated_token".into()),
            max_bytes: Some(500),
            ..Default::default()
        },
    )
    .unwrap();
    let fr_snip = multi_snip.find_result.as_ref().unwrap();
    assert_eq!(fr_snip.total_matches, 3);
    assert!(!fr_snip.expanded);
    assert!(multi_snip.content.len() <= 500, "{}", multi_snip.content);
    assert!(multi_snip.content.contains("Found 3 matches"));
    assert!(fr_snip
        .matches
        .iter()
        .any(|m| m.section.as_deref() == Some("Retry One")));

    // 4. Truncated feed (`max_entries = 1`) must mark complete=false & certified_absent=false,
    //    AND `content` must match (never claiming certified absent).
    let feed_url = Url::parse("https://news.example.org/feed.xml").unwrap();
    let rss = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
        "<rss version=\"2.0\"><channel><title>Changelog</title>",
        "<item><title>Entry 1</title><link>https://news.example.org/1</link><description>First release note.</description></item>",
        "<item><title>Entry 2</title><link>https://news.example.org/2</link><description>Hidden late_entry_marker.</description></item>",
        "</channel></rss>",
    );
    let trunc_feed = extract_document(
        rss,
        &feed_url,
        Some("application/rss+xml"),
        &ExtractOptions {
            find: Some("late_entry_marker".into()),
            max_entries: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let fr_feed = trunc_feed.find_result.as_ref().unwrap();
    assert_eq!(fr_feed.total_matches, 0);
    assert!(!fr_feed.complete && !fr_feed.certified_absent);
    assert!(
        trunc_feed
            .content
            .contains("document incomplete; absence not certified")
            && !trunc_feed.content.contains("certified absent"),
        "{}",
        trunc_feed.content
    );
}

#[test]
fn article_keeps_wrapped_prose_but_excludes_navigation_and_teaser_lists() {
    let url = Url::parse("https://example.org/records").unwrap();
    let opts = ExtractOptions {
        scope: ExtractionScope::Article,
        ..Default::default()
    };
    let text = "The log records deliveries to the harbour at each high tide. ".repeat(16);
    let menu = r#"<nav><div><p>Browse the rest of the port archive, by subject, author and date.</p></div>
        <h2>Elsewhere</h2><ul><li><a href="/a">Archive index</a> by year</li>
        <li><a href="/b">Regional index</a> by region</li></ul></nav>"#;
    for (start, end) in [("<body>", "</body>"), ("<main>", "</main>")] {
        let html = format!(
            "{start}{menu}<div><p>First watch recorded a large shipment of timber and a late arrival from the estuary.</p></div>
            <div><p>{text}</p></div>{end}"
        );
        let doc = extract_document(&html, &url, Some("text/html"), &opts).unwrap();
        assert!(doc.content.contains("First watch"));
        assert!(doc.content.contains("harbour"));
        assert!(!doc.content.contains("Browse"));
        assert!(!doc.content.contains("Regional index"));
    }
}

#[test]
fn article_drops_linked_teasers_even_when_they_have_metadata() {
    let url = Url::parse("https://example.org/records").unwrap();
    let html = format!(
        r#"<article><h1>Port traffic</h1><p>{}</p><div><h2>More stories</h2>
        <div><a href="/1">Find out which shipping companies won awards</a><span>3 min</span></div>
        <div><a href="/2">How to plan your first summer cruise</a><span>5 min</span></div>
        </div></article>"#,
        "The log records deliveries to the harbour at each high tide. ".repeat(16)
    );
    let opts = ExtractOptions {
        scope: ExtractionScope::Article,
        ..Default::default()
    };
    let doc = extract_document(&html, &url, Some("text/html"), &opts).unwrap();
    assert!(doc.content.contains("harbour"));
    assert!(!doc.content.contains("shipping companies"));
    assert!(!doc.content.contains("summer cruise"));
}

#[test]
fn article_preserves_peer_sections_and_unlinked_entries() {
    let url = Url::parse("https://example.org/records").unwrap();
    let opts = ExtractOptions {
        scope: ExtractionScope::Article,
        ..Default::default()
    };
    for (open, close) in [
        ("<section>", "</section>"),
        ("<div><h2>Ledger</h2>", "</div>"),
        ("<div><table><tr><td>", "</td></tr></table></div>"),
    ] {
        let html = ["Willow", "Pine", "Birch"]
            .map(|name| {
                format!(
                    "{open}{name} {}{close}",
                    "Inventory of the district. ".repeat(8)
                )
            })
            .join("");
        let doc = extract_document(&html, &url, Some("text/html"), &opts).unwrap();
        for entry in ["Willow", "Pine", "Birch"] {
            assert!(doc.content.contains(entry), "{open} lost {entry}");
        }
    }
}

#[test]
fn article_still_narrows_beside_a_plain_link_menu() {
    let url = Url::parse("https://example.org/records").unwrap();
    let html = format!(
        r#"<main><div><p>{}</p><p>End of report.</p></div>
        <div><h2>Browse more topics</h2><ul>
        <li><a href="/a">Local news</a></li><li><a href="/b">National news</a></li>
        </ul></div></main>"#,
        "The log records deliveries to the harbour at each high tide. ".repeat(16)
    );
    let opts = ExtractOptions {
        scope: ExtractionScope::Article,
        ..Default::default()
    };
    let doc = extract_document(&html, &url, Some("text/html"), &opts).unwrap();
    assert!(doc.content.contains("End of report."));
    assert!(!doc.content.contains("Browse more topics"));
    assert!(!doc.content.contains("National news"));
}

#[test]
fn article_narrows_to_a_lone_wrapped_paragraph_beside_a_feed() {
    let html = format!(
        r#"<main><div><p>{}</p></div><div><h2>New posts</h2>
        <ul><li><a href="/1">Marina news</a> <time>Monday</time></li>
        <li><a href="/2">Sailing dates</a> <time>Tuesday</time></li></ul></div></main>"#,
        "Several boats made the crossing before the weather turned. ".repeat(16)
    );
    let opts = ExtractOptions {
        scope: ExtractionScope::Article,
        ..Default::default()
    };
    let url = Url::parse("https://example.org/records").unwrap();
    let doc = extract_document(&html, &url, Some("text/html"), &opts).unwrap();
    assert!(doc.content.contains("the crossing"));
    assert!(!doc.content.contains("Marina news"));
}

#[test]
fn article_keeps_surviving_baseline_root_when_fallback_is_not_substantially_larger() {
    let url = Url::parse("https://club.example.org/clubs/odiham").unwrap();
    let options = (1..=40)
        .map(|i| format!("<option>Regional Division {i} Directory Entry</option>"))
        .collect::<String>();
    let html = format!(
        r#"<!doctype html><html><head><title>Odiham Club</title></head><body>
        <div class="club-card">
          <h1>Odiham Club</h1>
          <p>Address: North Hangar Lane, Hampshire. Affiliated regional shooting club with Saturday coaching and range safety briefings.</p>
          <form><select name="jump">{options}</select></form>
        </div>
        <div class="site-credit">
          <p>Website designed by Studio Example. Association registered in England and Wales under company number 123456.</p>
        </div>
        </body></html>"#
    );
    let opts = ExtractOptions {
        scope: ExtractionScope::Article,
        ..Default::default()
    };
    let doc = extract_document(&html, &url, Some("text/html"), &opts).unwrap();
    assert!(
        doc.content.contains("North Hangar Lane"),
        "expected surviving baseline club card, got: {}",
        doc.content
    );
    assert!(!doc.content.contains("Studio Example"));
}

#[test]
fn a_rule_inside_a_heading_separates_words_and_never_becomes_the_heading() {
    let url = Url::parse("https://example.com/help").unwrap();
    let html = r#"<!doctype html><html><head><title>Help centre - Example</title></head><body><main>
      <h1>Help centre</h1>
      <p>Answers to the questions the support desk hears most often each week.</p>
      <h2><hr>Before you travel</h2>
      <p>Check the departure board the evening before.</p>
      <h2>Lost<hr>property</h2>
      <p>Hand found items to the crew.</p>
      <h3><div class="divider"><hr></div><span></span></h3>
      <h3><strong><hr></strong>Refunds</h3>
      <p>Refunds take five working days.</p>
    </main></body></html>"#;

    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    let headings: Vec<&str> = doc
        .content
        .lines()
        .filter(|line| line.starts_with('#'))
        .collect();
    assert_eq!(
        headings,
        [
            "# Help centre",
            "## Before you travel",
            "## Lost property",
            "### Refunds"
        ],
        "got:\n{}",
        doc.content
    );
    assert!(!doc.content.contains("* * *"), "got:\n{}", doc.content);
}

#[test]
fn rules_outside_headings_stay_thematic_breaks() {
    let url = Url::parse("https://example.com/notes").unwrap();
    let html = r#"<!doctype html><html><head><title>Release notes - Example</title></head><body><main>
      <h1>Release notes</h1>
      <p>The first section is long enough to count as the prose of this page.</p>
      <hr>
      <h2>Second</h2>
      <blockquote><p>Quoted line.</p><hr><p>Quoted reply.</p></blockquote>
      <h2>Third</h2>
      <hr>
      <p>Closing text.</p>
    </main></body></html>"#;

    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    let headings: Vec<&str> = doc
        .content
        .lines()
        .filter(|line| line.starts_with('#'))
        .collect();
    assert_eq!(
        headings,
        ["# Release notes", "## Second", "## Third"],
        "got:\n{}",
        doc.content
    );
    for kept in [
        "prose of this page.\n\n* * *\n\n## Second",
        "> Quoted line.\n>\n> * * *\n>\n> Quoted reply.",
        "## Third\n\n* * *\n\nClosing text.",
    ] {
        assert!(
            doc.content.contains(kept),
            "missing {kept:?} in:\n{}",
            doc.content
        );
    }
    assert_eq!(doc.content.matches("* * *").count(), 3);
}

#[test]
fn embedded_media_stays_when_only_its_text_colour_is_hidden() {
    let url = Url::parse("https://example.com/gallery").unwrap();
    let html = r#"<!doctype html><html><head><title>Gallery - Example</title>
      <style>.photo { color: transparent; } .matched { color: #fff; background-color: #ffffff; }</style>
      </head><body><main>
      <h1>Gallery</h1>
      <p>Photographs from the spring open day, taken by volunteers around the site.</p>
      <img alt="Inline styled photo" style="color:transparent" src="/a.jpg">
      <img class="photo" alt="Class styled photo" src="/b.jpg">
      <img class="matched" alt="Colour matched photo" src="/c.jpg">
      <picture style="color: transparent"><source srcset="/d.webp" type="image/webp"><img alt="Picture photo" src="/d.jpg"></picture>
      <p>Each photograph links to a larger copy on the archive site.</p>
    </main></body></html>"#;

    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    for image in [
        "![Inline styled photo](https://example.com/a.jpg)",
        "![Class styled photo](https://example.com/b.jpg)",
        "![Colour matched photo](https://example.com/c.jpg)",
        "![Picture photo](https://example.com/d.webp)",
    ] {
        assert!(
            doc.content.contains(image),
            "missing {image:?} in:\n{}",
            doc.content
        );
    }
}

#[test]
fn text_in_a_hidden_colour_and_media_hidden_another_way_are_still_removed() {
    let url = Url::parse("https://example.com/notice").unwrap();
    let html = r#"<!doctype html><html><head><title>Notice - Example</title>
      <style>.ghost { color: #ffffff; background-color: #fff; } .clear { color: transparent; }</style>
      </head><body><main>
      <h1>Notice</h1>
      <p>The office is closed on public holidays and reopens the next working day.</p>
      <p style="color:transparent">HIDDEN-INLINE-TRANSPARENT</p>
      <p class="clear">HIDDEN-CLASS-TRANSPARENT</p>
      <p><span class="ghost">HIDDEN-COLOUR-MATCH</span> Visible sentence beside it.</p>
      <a class="clear" href="/trap">HIDDEN-LINK</a>
      <img alt="HIDDEN-IMG-OPACITY" style="opacity:0" src="/x.jpg">
      <img alt="HIDDEN-IMG-DISPLAY" style="display:none" src="/y.jpg">
      <img alt="HIDDEN-IMG-CLIP" style="position:absolute;clip:rect(0,0,0,0)" src="/z.jpg">
    </main></body></html>"#;

    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert!(
        !doc.content.contains("HIDDEN-"),
        "hidden content leaked:\n{}",
        doc.content
    );
    assert!(doc.content.contains("Visible sentence beside it."));
    assert!(doc.content.contains("reopens the next working day"));
}

#[test]
fn a_media_block_that_holds_on_a_desktop_screen_takes_part_in_the_cascade() {
    let url = Url::parse("https://example.com/plans").unwrap();
    let html = r#"<!doctype html><html><head><title>Plans - Example</title><style>
        .wide-only { display: none; }
        ._hide { display: none; }
        .late { display: none; }
        .nested { visibility: hidden; }
        .compact { display: block; }
        @MEDIA (min-width: 62em) { .wide-only { display: block; } }
        @media (width >= 64rem) { ._show-wide { display: contents; } }
        @media screen { @media (min-width: 1200px) { .nested { visibility: visible; } } }
        @media (min-width: 992px) { .compact { display: none !important; } }
        .late { display: block; }
        </style></head><body><main>
        <h1>Plans</h1>
        <p>Every plan includes the shared calendar and the weekly summary by email.</p>
        <div class="wide-only"><p>The comparison table lists storage for each plan.</p></div>
        <p>Storage starts at <span class="_hide _show-wide">five gigabytes on</span> the free plan.</p>
        <p class="nested">Nested rule text is shown on a wide screen.</p>
        <p class="late">A later rule outside any block still shows this.</p>
        <p class="compact">COMPACT-ONLY text for narrow screens.</p>
        </main></body></html>"#;

    let doc = extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    for shown in [
        "The comparison table lists storage for each plan.",
        "Storage starts at five gigabytes on the free plan.",
        "Nested rule text is shown on a wide screen.",
        "A later rule outside any block still shows this.",
    ] {
        assert!(
            doc.content.contains(shown),
            "missing {shown:?} in:\n{}",
            doc.content
        );
    }
    assert!(
        !doc.content.contains("COMPACT-ONLY"),
        "got:\n{}",
        doc.content
    );
}

#[test]
fn a_media_block_that_cannot_hold_does_not_show_hidden_text() {
    let url = Url::parse("https://example.com/terms").unwrap();
    let deep = "@media screen { ".repeat(6) + ".deep { display: block; }" + &" }".repeat(6);
    let html = format!(
        r#"<!doctype html><html><head><title>Terms - Example</title><style>
        .a, .b, .c, .d, .e, .deep {{ display: none; }}
        @media (min-width: 99999px) {{ .a {{ display: block; }} }}
        @media (prefers-reduced-motion: reduce) {{ .b {{ display: block; }} }}
        @media print {{ .c {{ display: block; }} }}
        @media (max-width: 600px) {{ @media screen {{ .d {{ display: block; }} }} }}
        @supports (display: grid) {{ .e {{ display: block; }} }}
        {deep}
        @media (max-width: 600px) {{ .kept {{ display: none; }} }}
        @media (hover: none) {{ .kept {{ display: none; }} }}
        </style></head><body><main>
        <h1>Terms</h1>
        <p>These terms apply to every booking made through the box office.</p>
        <p class="a">HIDDEN-NEVER-MATCHING-WIDTH</p>
        <p class="b">HIDDEN-UNMODELLED-FEATURE</p>
        <p class="c">HIDDEN-PRINT-ONLY</p>
        <p class="d">HIDDEN-INSIDE-A-BLOCK-THAT-FAILS</p>
        <p class="e">HIDDEN-SUPPORTS-BLOCK</p>
        <p class="deep">HIDDEN-TOO-DEEPLY-NESTED</p>
        <p class="kept">Refunds are paid to the card used for the booking.</p>
        </main></body></html>"#
    );

    let doc = extract_document(&html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert!(
        !doc.content.contains("HIDDEN-"),
        "hidden text leaked:\n{}",
        doc.content
    );
    assert!(doc
        .content
        .contains("Refunds are paid to the card used for the booking."));
}

fn hidden_text_warning(html: &str, options: &ExtractOptions) -> Option<String> {
    let url = Url::parse("https://example.com/help").unwrap();
    extract_document(html, &url, Some("text/html"), options)
        .unwrap()
        .warning
        .filter(|warning| warning.contains("bytes of text that the page keeps hidden"))
}

fn help_page(style: &str, body: &str) -> String {
    format!(
        "<html><head><title>Help - Example</title><style>{style}</style></head><body>\
         <header><nav><a href=/>Example</a></nav></header><main><h1>Help</h1>\
         <p>{}</p>{body}</main></body></html>",
        "Visible guidance for every visitor. ".repeat(20)
    )
}

#[test]
fn hidden_text_that_no_gate_names_is_reported_with_its_size() {
    let hidden = "Withheld help text that only a script would show. ".repeat(12);
    let bytes: usize = hidden.split_whitespace().map(str::len).sum();
    for (style, block) in [
        (".overlay { display: none }", format!("<div class=overlay><p>{hidden}</p></div>")),
        (".overlay { visibility: hidden }", format!("<div class=overlay><p>{hidden}</p></div>")),
        ("", format!("<div hidden><p>{hidden}</p></div>")),
        ("", format!("<div style='display:none'><p>{hidden}</p></div>")),
        ("", format!("<div class=hidden><p>{hidden}</p></div>")),
        // A control pleb cannot tie to the block does not make it reachable.
        (".overlay { display: none }", format!("<button aria-expanded=false>More help</button><p>A note in between.</p><div class=overlay><p>{hidden}</p></div>")),
    ] {
        let html = help_page(style, &block);
        for reveal in [
            pleb::extract::RevealPolicy::Auto,
            pleb::extract::RevealPolicy::None,
            pleb::extract::RevealPolicy::All,
        ] {
            for format in [OutputFormat::Markdown, OutputFormat::Text] {
                let options = ExtractOptions {
                    reveal,
                    format,
                    ..Default::default()
                };
                let warning = hidden_text_warning(&html, &options)
                    .unwrap_or_else(|| panic!("no warning for {style:?} {block:.60} {reveal:?}"));
                assert!(warning.starts_with(&format!("{bytes} bytes of text")), "{warning}");
                assert!(warning.contains("--scope full (scope=full)"), "{warning}");
            }
        }
        // Full scope keeps the text, so there is nothing to report.
        let full = ExtractOptions {
            scope: ExtractionScope::Full,
            ..Default::default()
        };
        assert_eq!(hidden_text_warning(&html, &full), None);
        let url = Url::parse("https://example.com/help").unwrap();
        let kept = extract_document(&html, &url, Some("text/html"), &full).unwrap();
        assert!(kept.content.contains("Withheld help text"), "{style:?}");
    }
}

#[test]
fn hidden_text_is_not_reported_when_it_is_small_reachable_or_not_content() {
    let hidden = "Withheld help text that only a script would show. ".repeat(12);
    let small = "A short hidden note. ".repeat(4);
    let default = ExtractOptions::default();
    for (style, body) in [
        // Below the floor.
        (".overlay { display: none }", format!("<div class=overlay><p>{small}</p></div>")),
        // A gate names the panel, whether or not it is revealed.
        ("", format!("<div><button aria-expanded=false aria-controls=more>More help</button><div id=more hidden><p>{hidden}</p></div></div>")),
        (".fold { display: none }", format!("<div><button>More help</button><div class=fold><p>{hidden}</p></div></div>")),
        // Site chrome inside the content root.
        (".menu { display: none }", format!("<nav><div class=menu><p>{hidden}</p></div></nav>")),
        (".menu { display: none }", format!("<div id=cookie-banner class=menu><p>{hidden}</p></div>")),
        // Kept from assistive technology only, cloaked, or never rendered.
        ("", format!("<div aria-hidden=true><p>{hidden}</p></div>")),
        (".cloak { opacity: 0 }", format!("<div class=cloak><p>{hidden}</p></div>")),
        ("", format!("<p style='color:transparent'>{hidden}</p>")),
        ("", format!("<template><p>{hidden}</p></template>")),
        // Shown on the screen pleb reads the page for.
        (".wide { display: none } @media (min-width: 60em) { .wide { display: block } }", format!("<div class=wide><p>{hidden}</p></div>")),
    ] {
        let html = help_page(style, &body);
        assert_eq!(hidden_text_warning(&html, &default), None, "{style:?} {body:.70}");
    }

    // Revealing the panel leaves nothing withheld either.
    let html = help_page(
        ".fold { display: none }",
        &format!("<div><button>More help</button><div class=fold><p>{hidden}</p></div></div>"),
    );
    let revealed = ExtractOptions {
        reveal: pleb::extract::RevealPolicy::Disclosures,
        ..Default::default()
    };
    assert_eq!(hidden_text_warning(&html, &revealed), None);

    // Raw HTML output is not an extraction.
    let overlay = help_page(
        ".overlay { display: none }",
        &format!("<div class=overlay><p>{hidden}</p></div>"),
    );
    let raw = ExtractOptions {
        format: OutputFormat::Html,
        ..Default::default()
    };
    assert_eq!(hidden_text_warning(&overlay, &raw), None);
}

fn plan_table(style: &str, cell: &str, format: OutputFormat) -> String {
    let html = format!(
        "<html><head><title>Plans - Example</title><style>{style}</style></head><body><main>\
         <h1>Plans</h1><p>{}</p><table><thead><tr><th>Feature</th><th>Basic</th><th>Plus</th></tr>\
         </thead><tbody><tr><th>Exports</th><td>{cell}</td><td>Daily</td></tr></tbody></table>\
         </main></body></html>",
        "Each plan is billed monthly and can be changed at any time. ".repeat(6)
    );
    let url = Url::parse("https://example.com/plans").unwrap();
    let options = ExtractOptions {
        format,
        ..Default::default()
    };
    let content = extract_document(&html, &url, Some("text/html"), &options)
        .unwrap()
        .content;
    match format {
        // Plain text breaks lines at blocks inside a cell; compare by words.
        OutputFormat::Text => content.split_whitespace().collect::<Vec<_>>().join(" "),
        _ => content,
    }
}

const TICK: &str = "<svg viewBox='0 0 8 8'><title>Included</title><path d='M1 4l2 2 4-4'/></svg>";

#[test]
fn a_cell_that_shows_only_an_icon_reads_as_the_icons_label() {
    let cells = [
        // Kept from assistive technology, still on the screen.
        format!("<div aria-hidden=true><span><span>{TICK}</span></span></div>"),
        "<svg aria-hidden=true aria-label=Included><path d='M1 4l2 2 4-4'/></svg>".to_string(),
        format!("<div><div aria-hidden=true><div><div><div>{TICK}</div></div></div></div></div>"),
        // The label is on the wrapper, not on what draws the icon.
        "<span role=img aria-label=Included><svg aria-hidden=true><path d='M1 4l2 2'/></svg></span>"
            .to_string(),
        "<span role=img aria-label=Included aria-hidden=true><i class=tick></i></span>".to_string(),
        "<div role=img><span role=img aria-label=Included></span></div>".to_string(),
        // The same icon twice is still one value.
        format!("<span aria-hidden=true>{TICK}</span><span aria-hidden=true>{TICK}</span>"),
    ];
    for cell in &cells {
        let md = plan_table("", cell, OutputFormat::Markdown);
        assert!(
            md.contains("| **Exports** | Included | Daily |"),
            "{cell}\n{md}"
        );
        let text = plan_table("", cell, OutputFormat::Text);
        assert!(text.contains("Exports Included Daily"), "{cell}\n{text}");
    }

    // A label that only a narrow screen shows does not stand in for the icon.
    let responsive = ".only-narrow { display: none } \
                      @media (max-width: 40em) { .only-narrow { display: inline } }";
    let cell = format!("<span class=only-narrow>Basic</span><div aria-hidden=true>{TICK}</div>");
    let md = plan_table(responsive, &cell, OutputFormat::Markdown);
    assert!(md.contains("| **Exports** | Included | Daily |"), "{md}");
    let text = plan_table(responsive, &cell, OutputFormat::Text);
    assert!(text.contains("Exports Included Daily"), "{text}");

    // The label is text, so Markdown syntax in it is escaped.
    let md = plan_table(
        "",
        "<span role=img aria-label='CSV | *JSON*'></span>",
        OutputFormat::Markdown,
    );
    assert!(
        md.contains(r"| **Exports** | CSV &#124; \*JSON\* | Daily |"),
        "{md}"
    );
}

#[test]
fn an_icon_label_does_not_replace_or_join_other_cell_content() {
    // Each cell keeps what it printed before: its own text, or nothing.
    let cases = [
        // Visible text is the value; the icon beside it is decoration.
        (format!("Weekly <span aria-hidden=true>{TICK}</span>"), "Weekly"),
        ("Weekly <span role=img aria-label=Included></span>".to_string(), "Weekly"),
        // Screen-reader text is the author's own wording for the icon.
        (
            format!("<span aria-hidden=true>{TICK}</span><span class=sr-only>Yes, weekly</span>"),
            "Yes, weekly",
        ),
        // Text hidden from assistive technology is not an icon label.
        (format!("<div aria-hidden=true>{TICK}<span>Soon</span></div>"), ""),
        // Two different icons are not one value.
        (
            format!(
                "<span aria-hidden=true>{TICK}</span>\
                 <span role=img aria-label=Beta><i></i></span>"
            ),
            "",
        ),
        // Controls and their icons.
        (format!("<button type=button aria-label=Details><span aria-hidden=true>{TICK}</span></button>"), ""),
        (format!("<span role=button aria-hidden=true>{TICK}</span>"), ""),
        (format!("<span aria-hidden=true>{TICK}</span><input type=checkbox>"), ""),
        // Decoration, control names and long descriptions.
        ("<svg role=presentation aria-hidden=true><title>Included</title></svg>".to_string(), ""),
        ("<span aria-hidden=true><svg><title>Menu</title></svg></span>".to_string(), ""),
        (
            "<span role=img aria-label='A long description of a chart that compares every plan'></span>"
                .to_string(),
            "",
        ),
        // Off the screen, not only hidden from assistive technology.
        (format!("<div hidden>{TICK}</div>"), ""),
        (format!("<div style='display:none'>{TICK}</div>"), ""),
        (format!("<div class=sr-only>{TICK}</div>"), ""),
        (format!("<div class=gone aria-hidden=true>{TICK}</div>"), ""),
        ("<span role=img aria-label=Included class=gone></span>".to_string(), ""),
        // No label anywhere.
        ("<span aria-hidden=true><svg><path d='M1 4l2 2'/></svg></span>".to_string(), ""),
        ("<span role=img><i class=tick></i></span>".to_string(), ""),
    ];
    for (cell, value) in &cases {
        let md = plan_table(".gone { display: none }", cell, OutputFormat::Markdown);
        let row = format!("| **Exports** | {value} | Daily |");
        assert!(md.contains(&row), "{cell}\n{md}");
        assert!(!md.contains("Included"), "{cell}\n{md}");
        let text = plan_table(".gone { display: none }", cell, OutputFormat::Text);
        let line = if value.is_empty() {
            "Exports Daily".to_string()
        } else {
            format!("Exports {value} Daily")
        };
        assert!(text.contains(&line), "{cell}\n{text}");
        assert!(!text.contains("Included"), "{cell}\n{text}");
    }

    // Outside a table an icon label is not content.
    let url = Url::parse("https://example.com/plans").unwrap();
    let html = format!(
        "<html><head><title>Plans - Example</title></head><body><main><h1>Plans</h1><p>{}</p>\
         <p>Rated <span role=img aria-label='Four of five'><i></i></span> by members.\
         <span aria-hidden=true>{TICK}</span></p></main></body></html>",
        "Each plan is billed monthly and can be changed at any time. ".repeat(6)
    );
    let doc = extract_document(&html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
    assert!(doc.content.contains("Rated by members."), "{}", doc.content);
    assert!(!doc.content.contains("Four of five") && !doc.content.contains("Included"));
}

#[test]
fn openapi_preview_and_depth_omissions_withhold_absence_certification() {
    let url = Url::parse("https://api.example.org/openapi.json").unwrap();
    let find_opts = |query: &str| ExtractOptions {
        find: Some(pleb::extract::FindTerms::from(query)),
        ..Default::default()
    };

    // 1. Enum boundary: 8 values stay complete and certify absent; 9 values withhold absence.
    let enum_spec = |values: &[&str], description: &str| {
        serde_json::json!({
            "openapi": "3.1.0",
            "info": { "title": "Enum API", "version": "1", "description": description },
            "paths": { "/items": { "get": { "responses": { "200": { "description": "ok" } } } } },
            "components": { "schemas": { "Status": { "type": "string", "enum": values } } }
        })
        .to_string()
    };
    let eight = ["a", "b", "c", "d", "e", "f", "g", "h"];
    let nine = ["a", "b", "c", "d", "e", "f", "g", "h", "zebra"];
    let doc_8_full = extract_document(
        &enum_spec(&eight, ""),
        &url,
        Some("application/json"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(!doc_8_full.truncated);

    let doc_8 = extract_document(
        &enum_spec(&eight, ""),
        &url,
        Some("application/json"),
        &find_opts("zebra"),
    )
    .unwrap();
    let res_8 = doc_8.find_result.as_ref().unwrap();
    assert!(res_8.complete);
    assert_eq!(res_8.total_matches, 0);
    assert!(res_8.certified_absent);

    let doc_9_full = extract_document(
        &enum_spec(&nine, ""),
        &url,
        Some("application/json"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(doc_9_full.truncated);

    let doc_9 = extract_document(
        &enum_spec(&nine, ""),
        &url,
        Some("application/json"),
        &find_opts("zebra"),
    )
    .unwrap();
    let res_9 = doc_9.find_result.as_ref().unwrap();
    assert!(!res_9.complete);
    assert_eq!(res_9.total_matches, 0);
    assert!(!res_9.certified_absent);

    // Omitted 9th value that also appears in retained text still reports found (and not certified absent).
    let doc_9_retained = extract_document(
        &enum_spec(&nine, "Supports zebra routing."),
        &url,
        Some("application/json"),
        &find_opts("zebra"),
    )
    .unwrap();
    let res_9_retained = doc_9_retained.find_result.as_ref().unwrap();
    assert!(!res_9_retained.complete);
    assert!(res_9_retained.total_matches >= 1);
    assert!(!res_9_retained.certified_absent);

    // 2. Object properties boundary: 8 fields complete; 9 fields withhold absence.
    let props_spec = |count: usize| {
        let mut props = serde_json::Map::new();
        for i in 0..count {
            let name = if i == 8 {
                "omitted_field".to_string()
            } else {
                format!("f{i}")
            };
            props.insert(name, serde_json::json!({ "type": "string" }));
        }
        serde_json::json!({
            "openapi": "3.1.0",
            "info": { "title": "Props API", "version": "1" },
            "paths": { "/p": { "get": { "responses": { "200": { "description": "ok" } } } } },
            "components": { "schemas": { "Obj": { "type": "object", "properties": props } } }
        })
        .to_string()
    };
    assert!(
        !extract_document(
            &props_spec(8),
            &url,
            Some("application/json"),
            &ExtractOptions::default(),
        )
        .unwrap()
        .truncated
    );
    let props_8 = extract_document(
        &props_spec(8),
        &url,
        Some("application/json"),
        &find_opts("omitted_field"),
    )
    .unwrap();
    assert!(props_8.find_result.as_ref().unwrap().complete);
    assert!(props_8.find_result.as_ref().unwrap().certified_absent);

    assert!(
        extract_document(
            &props_spec(9),
            &url,
            Some("application/json"),
            &ExtractOptions::default(),
        )
        .unwrap()
        .truncated
    );
    let props_9 = extract_document(
        &props_spec(9),
        &url,
        Some("application/json"),
        &find_opts("omitted_field"),
    )
    .unwrap();
    assert!(!props_9.find_result.as_ref().unwrap().complete);
    assert!(!props_9.find_result.as_ref().unwrap().certified_absent);

    // 3. Schema depth boundary: exact depth (leaf {"type":"string"} at depth 3) stays complete;
    // exceeded depth (nested properties at depth 3) withholds absence.
    let depth_spec = |leaf: serde_json::Value| {
        serde_json::json!({
            "openapi": "3.1.0",
            "info": { "title": "Depth API", "version": "1" },
            "paths": { "/d": { "get": { "responses": { "200": { "description": "ok" } } } } },
            "components": {
                "schemas": {
                    "Root": {
                        "type": "object",
                        "properties": {
                            "a": {
                                "type": "object",
                                "properties": {
                                    "b": {
                                        "type": "object",
                                        "properties": { "c": leaf }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        })
        .to_string()
    };
    let exact_leaf = serde_json::json!({ "type": "string" });
    assert!(
        !extract_document(
            &depth_spec(exact_leaf.clone()),
            &url,
            Some("application/json"),
            &ExtractOptions::default(),
        )
        .unwrap()
        .truncated
    );
    let exact = extract_document(
        &depth_spec(exact_leaf),
        &url,
        Some("application/json"),
        &find_opts("deep_leaf"),
    )
    .unwrap();
    assert!(exact.find_result.as_ref().unwrap().complete);
    assert!(exact.find_result.as_ref().unwrap().certified_absent);

    let deeper_leaf = serde_json::json!({
        "type": "object",
        "properties": { "deep_leaf": { "type": "string" } }
    });
    assert!(
        extract_document(
            &depth_spec(deeper_leaf.clone()),
            &url,
            Some("application/json"),
            &ExtractOptions::default(),
        )
        .unwrap()
        .truncated
    );
    let deeper = extract_document(
        &depth_spec(deeper_leaf),
        &url,
        Some("application/json"),
        &find_opts("deep_leaf"),
    )
    .unwrap();
    assert!(!deeper.find_result.as_ref().unwrap().complete);
    assert!(!deeper.find_result.as_ref().unwrap().certified_absent);
}

#[test]
fn w1_paywall_completeness_bands_scope_full_meta_excluded_jsonld_and_warning_composition() {
    use pleb::extract::{CompletenessFlags, ExtractionScope, FindTerms};

    let url = Url::parse("https://news.example.com/analysis/paywall-honesty").unwrap();
    let find_opts = |terms: &[&str], scope: ExtractionScope| ExtractOptions {
        scope,
        find: FindTerms::new(terms.iter().map(|s| (*s).to_string())),
        ..Default::default()
    };

    // 1. Short (< 2,500 B) JSON-LD paid teaser sets PAYWALL_TRUNCATED and withholds certified_absent.
    let short_teaser = r#"<!doctype html><html><head><title>Short Teaser</title>
      <script type="application/ld+json">{"@type":"NewsArticle","isAccessibleForFree":false}</script>
    </head><body><main><article><h1>Short Teaser</h1><p>Opening paragraph before the subscription gate.</p></article></main></body></html>"#;
    let short_doc = extract_document(
        short_teaser,
        &url,
        Some("text/html"),
        &find_opts(&["secret_term", "other_term"], ExtractionScope::Clean),
    )
    .unwrap();
    assert!(short_doc
        .completeness
        .contains(CompletenessFlags::PAYWALL_TRUNCATED));
    assert!(short_doc
        .warning
        .as_deref()
        .is_some_and(|w| w.contains("isAccessibleForFree=false")));
    let fr = short_doc.find_result.as_ref().unwrap();
    assert!(!fr.complete);
    assert!(!fr.certified_absent);
    assert!(fr.terms.iter().all(|t| !t.certified_absent));

    // Focus on paywall-truncated teaser withholds focus_section / whole-doc absence.
    let focused = extract_document(
        short_teaser,
        &url,
        Some("text/html"),
        &ExtractOptions {
            focus: Some("secret_term".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(focused
        .completeness
        .contains(CompletenessFlags::PAYWALL_TRUNCATED));
    assert!(focused.focus_section.is_none());

    // 2. Mid-length (2,500..6,000 B) paid teaser WITH paywall prompt -> PAYWALL_TRUNCATED.
    let mid_body = "Detailed market commentary ahead of the subscription boundary. ".repeat(55);
    assert!((2_500..6_000).contains(&mid_body.len()));
    let mid_with_prompt = format!(
        r#"<!doctype html><html><head><title>Mid Prompt</title>
          <script type="application/ld+json">{{"@type":"NewsArticle","isAccessibleForFree":false}}</script>
        </head><body><main><article><h1>Mid Prompt</h1><p>{mid_body}</p><p>Subscribe to continue reading.</p></article></main></body></html>"#
    );
    let mid_prompt_doc = extract_document(
        &mid_with_prompt,
        &url,
        Some("text/html"),
        &find_opts(&["missing_fact"], ExtractionScope::Clean),
    )
    .unwrap();
    assert!(mid_prompt_doc
        .completeness
        .contains(CompletenessFlags::PAYWALL_TRUNCATED));
    assert!(!mid_prompt_doc.find_result.as_ref().unwrap().complete);
    assert!(
        !mid_prompt_doc
            .find_result
            .as_ref()
            .unwrap()
            .certified_absent
    );

    // 3. Inverse: Mid-length (2,500..6,000 B) paid article WITHOUT paywall prompt -> complete + certified_absent.
    let mid_no_prompt = format!(
        r#"<!doctype html><html><head><title>Mid Clean</title>
          <script type="application/ld+json">{{"@type":"NewsArticle","isAccessibleForFree":false}}</script>
        </head><body><main><article><h1>Mid Clean</h1><p>{mid_body}</p></article></main></body></html>"#
    );
    let mid_clean_doc = extract_document(
        &mid_no_prompt,
        &url,
        Some("text/html"),
        &find_opts(&["missing_fact"], ExtractionScope::Clean),
    )
    .unwrap();
    assert!(!mid_clean_doc
        .completeness
        .contains(CompletenessFlags::PAYWALL_TRUNCATED));
    assert!(
        mid_clean_doc.warning.is_none(),
        "{:?}",
        mid_clean_doc.warning
    );
    assert!(mid_clean_doc.find_result.as_ref().unwrap().complete);
    assert!(mid_clean_doc.find_result.as_ref().unwrap().certified_absent);

    // 4. Inverse: Full subscriber article (>= 6,000 B) even quoting "already a subscriber" -> certified_absent.
    let full_subscriber = format!(
        r#"<!doctype html><html><head><title>Full Subscriber</title>
          <script type="application/ld+json">{{"@type":"NewsArticle","isAccessibleForFree":false}}</script>
        </head><body><main><article><h1>Full Subscriber</h1><p>{}</p><p>Notes for readers who are already a subscriber.</p></article></main></body></html>"#,
        "Full investigative paragraph delivered intact to the subscriber session. ".repeat(110)
    );
    let sub_doc = extract_document(
        &full_subscriber,
        &url,
        Some("text/html"),
        &find_opts(&["missing_fact"], ExtractionScope::Clean),
    )
    .unwrap();
    assert!(!sub_doc
        .completeness
        .contains(CompletenessFlags::PAYWALL_TRUNCATED));
    assert!(sub_doc.warning.is_none(), "{:?}", sub_doc.warning);
    assert!(sub_doc.find_result.as_ref().unwrap().complete);
    assert!(sub_doc.find_result.as_ref().unwrap().certified_absent);

    // 4b. Long (6,000..24,000 B) paid article quoting/discussing paywall prompts in prose -> complete + certified_absent.
    let long_body =
        "Full investigative paragraph delivered intact to the subscriber session. ".repeat(110);
    assert!((6_000..24_000).contains(&long_body.len()));
    let long_quoted_prose = format!(
        r#"<!doctype html><html><head><title>Paywall History</title>
          <script type="application/ld+json">{{"@type":"NewsArticle","isAccessibleForFree":false}}</script>
        </head><body><main><article><h1>Paywall History</h1><p>{long_body}</p>
          <p>Critics mock banners that say "subscribe to continue reading" or ask "already a subscriber?" on metered stories.</p>
          <p>Many sites write subscribe to continue reading on gated posts.</p>
          <blockquote><p>Subscribe to continue reading.</p></blockquote>
        </article></main></body></html>"#
    );
    let quoted_doc = extract_document(
        &long_quoted_prose,
        &url,
        Some("text/html"),
        &find_opts(&["missing_fact"], ExtractionScope::Clean),
    )
    .unwrap();
    assert!(!quoted_doc
        .completeness
        .contains(CompletenessFlags::PAYWALL_TRUNCATED));
    assert!(quoted_doc.warning.is_none(), "{:?}", quoted_doc.warning);
    assert!(quoted_doc.find_result.as_ref().unwrap().complete);
    assert!(quoted_doc.find_result.as_ref().unwrap().certified_absent);

    // 4c. Long (6,000..24,000 B) paid teaser with standalone tail paywall CTA or login prompt -> PAYWALL_TRUNCATED.
    for cta in [
        r#"<p>Subscribe to continue reading the full investigation.</p>"#,
        r#"<p><strong>Already a subscriber?</strong> <a href="https://news.example.com/login">Sign in</a></p>"#,
        r#"<p>Want more? Become a paid subscriber today.</p>"#,
    ] {
        let long_teaser = format!(
            r#"<!doctype html><html><head><title>Long Teaser</title>
              <script type="application/ld+json">{{"@type":"NewsArticle","isAccessibleForFree":false}}</script>
            </head><body><main><article><h1>Long Teaser</h1><p>{long_body}</p>{cta}</article></main></body></html>"#
        );
        let teaser_doc = extract_document(
            &long_teaser,
            &url,
            Some("text/html"),
            &find_opts(&["missing_fact"], ExtractionScope::Clean),
        )
        .unwrap();
        assert!(
            teaser_doc
                .completeness
                .contains(CompletenessFlags::PAYWALL_TRUNCATED),
            "expected PAYWALL_TRUNCATED for CTA: {cta}"
        );
        assert!(!teaser_doc.find_result.as_ref().unwrap().complete);
        assert!(!teaser_doc.find_result.as_ref().unwrap().certified_absent);
    }

    // 5. Scope::Full chrome inflation (>= 6,500 B nav/footer) must NOT clear PAYWALL_TRUNCATED.
    let chrome =
        "Directory links, regional desks, masthead entries, legal terms, and archive listings. "
            .repeat(90);
    assert!(chrome.len() > 6_500);
    let full_scope_teaser = format!(
        r#"<!doctype html><html><head><title>Chrome Teaser</title>
          <script type="application/ld+json">{{"@type":"NewsArticle","isAccessibleForFree":false}}</script>
        </head><body><nav><p>{chrome}</p></nav><main><article><h1>Chrome Teaser</h1><p>Brief gated teaser paragraph.</p></article></main><footer><p>{chrome}</p></footer></body></html>"#
    );
    let full_scope_doc = extract_document(
        &full_scope_teaser,
        &url,
        Some("text/html"),
        &find_opts(&["missing_fact"], ExtractionScope::Full),
    )
    .unwrap();
    assert!(full_scope_doc
        .completeness
        .contains(CompletenessFlags::PAYWALL_TRUNCATED));
    assert!(full_scope_doc
        .warning
        .as_deref()
        .is_some_and(|w| w.contains("isAccessibleForFree=false")));
    assert!(!full_scope_doc.find_result.as_ref().unwrap().complete);
    assert!(
        !full_scope_doc
            .find_result
            .as_ref()
            .unwrap()
            .certified_absent
    );

    // 6. Inverse: Free short page with excluded JSON-LD Offer and hasPart VideoObject emits NO paywall warning.
    let excluded_jsonld = r#"<!doctype html><html><head><title>Free With Offer</title>
      <script type="application/ld+json">{
        "@context": "https://schema.org",
        "@graph": [
          {"@type": "Article", "headline": "Free With Offer", "isAccessibleForFree": true,
           "hasPart": [{"@type": "VideoObject", "isAccessibleForFree": false}]},
          {"@type": "Offer", "name": "Print Bundle", "isAccessibleForFree": false}
        ]
      }</script>
    </head><body><main><article><h1>Free With Offer</h1><p>Short free public summary.</p></article></main></body></html>"#;
    let excluded_doc = extract_document(
        excluded_jsonld,
        &url,
        Some("text/html"),
        &find_opts(&["missing_fact"], ExtractionScope::Clean),
    )
    .unwrap();
    assert!(!excluded_doc
        .completeness
        .contains(CompletenessFlags::PAYWALL_TRUNCATED));
    assert!(excluded_doc.warning.is_none(), "{:?}", excluded_doc.warning);
    assert!(excluded_doc.find_result.as_ref().unwrap().certified_absent);

    // 7. HTML <meta itemprop="isAccessibleForFree" content="false"> & <meta property="article:content_tier" content="locked"> + free inverses.
    let meta_itemprop = r#"<!doctype html><html><head><title>Meta Itemprop</title>
      <meta itemprop="isAccessibleForFree" content="false">
    </head><body><main><article><h1>Meta Itemprop</h1><p>Short metered teaser.</p></article></main></body></html>"#;
    let meta_ip_doc = extract_document(
        meta_itemprop,
        &url,
        Some("text/html"),
        &find_opts(&["missing_fact"], ExtractionScope::Clean),
    )
    .unwrap();
    assert!(meta_ip_doc
        .completeness
        .contains(CompletenessFlags::PAYWALL_TRUNCATED));
    assert!(!meta_ip_doc.find_result.as_ref().unwrap().certified_absent);

    let meta_tier = r#"<!doctype html><html><head><title>Meta Tier</title>
      <meta property="article:content_tier" content="locked">
    </head><body><main><article><h1>Meta Tier</h1><p>Short locked teaser.</p></article></main></body></html>"#;
    let meta_tier_doc = extract_document(
        meta_tier,
        &url,
        Some("text/html"),
        &find_opts(&["missing_fact"], ExtractionScope::Clean),
    )
    .unwrap();
    assert!(meta_tier_doc
        .completeness
        .contains(CompletenessFlags::PAYWALL_TRUNCATED));
    assert!(!meta_tier_doc.find_result.as_ref().unwrap().certified_absent);

    let meta_free = r#"<!doctype html><html><head><title>Meta Free</title>
      <meta itemprop="isAccessibleForFree" content="true">
      <meta property="article:content_tier" content="free">
    </head><body><main><article><h1>Meta Free</h1><p>Short free article.</p></article></main></body></html>"#;
    let meta_free_doc = extract_document(
        meta_free,
        &url,
        Some("text/html"),
        &find_opts(&["missing_fact"], ExtractionScope::Clean),
    )
    .unwrap();
    assert!(!meta_free_doc
        .completeness
        .contains(CompletenessFlags::PAYWALL_TRUNCATED));
    assert!(meta_free_doc.warning.is_none());
    assert!(meta_free_doc.find_result.as_ref().unwrap().certified_absent);

    // 8. Paid JS-empty page with >= 200 B pruned chrome composes BOTH paywall and no_body_text_warning.
    let paid_empty_body = format!(
        r#"<!doctype html><html><head><title>Empty Paid Shell</title>
          <script type="application/ld+json">{{"@type":"NewsArticle","isAccessibleForFree":false}}</script>
        </head><body><nav><p>{}</p></nav><main></main></body></html>"#,
        "Navigation menu links and site directory entries pruned from clean output. ".repeat(6)
    );
    let empty_doc = extract_document(
        &paid_empty_body,
        &url,
        Some("text/html"),
        &ExtractOptions::default(),
    )
    .unwrap();
    let warn = empty_doc.warning.as_deref().unwrap_or_default();
    assert!(
        warn.contains("isAccessibleForFree=false") && warn.contains("no body text was extracted"),
        "expected composed paywall + no_body_text warning, got: {warn:?}"
    );
    assert!(empty_doc
        .completeness
        .contains(CompletenessFlags::PAYWALL_TRUNCATED));
}

#[test]
fn paid_article_with_nested_fence_example_respects_commonmark_fence_length() {
    use pleb::extract::{CompletenessFlags, ExtractionScope, FindTerms};

    let url = Url::parse("https://news.example.com/analysis/fence-lengths").unwrap();
    let pad = "Full subscriber engineering article body delivered intact. ".repeat(60);
    let inside_code_html = format!(
        r#"<!doctype html><html><head><title>Fence Test</title>
          <script type="application/ld+json">{{"@type":"NewsArticle","isAccessibleForFree":false}}</script>
        </head><body><main><article><h1>Fence Test</h1><p>{pad}</p>
          <pre><code>```markdown
```
Subscribe to continue reading the full investigation.
```</code></pre>
        </article></main></body></html>"#
    );
    let safe_doc = extract_document(
        &inside_code_html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            format: OutputFormat::Markdown,
            scope: ExtractionScope::Clean,
            find: FindTerms::new(["missing_fact".to_string()]),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        !safe_doc
            .completeness
            .contains(CompletenessFlags::PAYWALL_TRUNCATED),
        "CTA quoted inside nested fenced code example must not flag paywall: {:?}",
        safe_doc.warning
    );
    assert!(safe_doc.find_result.as_ref().unwrap().certified_absent);

    let outside_code_html = format!(
        r#"<!doctype html><html><head><title>Fence Test</title>
          <script type="application/ld+json">{{"@type":"NewsArticle","isAccessibleForFree":false}}</script>
        </head><body><main><article><h1>Fence Test</h1><p>{pad}</p>
          <pre><code>```markdown
example
```</code></pre>
          <p>Subscribe to continue reading the full investigation.</p>
        </article></main></body></html>"#
    );
    let paywalled_doc = extract_document(
        &outside_code_html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            format: OutputFormat::Markdown,
            scope: ExtractionScope::Clean,
            find: FindTerms::new(["missing_fact".to_string()]),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(paywalled_doc
        .completeness
        .contains(CompletenessFlags::PAYWALL_TRUNCATED));
    assert!(!paywalled_doc.find_result.as_ref().unwrap().certified_absent);
}
