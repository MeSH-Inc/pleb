# Fuzzing `pleb` Parsers

This standalone `cargo-fuzz` package targets every untrusted-input parser boundary in `pleb`:

| Target | Surface Exercised |
| :--- | :--- |
| `fuzz_http1_head` | HTTP/1.1 response status line, header parsing (bare CR/LF rejection), RFC 9112 framing selection, chunk-size parser, `Content-Encoding` parser |
| `fuzz_encoding` | `StreamingDecoder` / `decode_single_layer` / `parse_content_encodings` across `gzip`, `deflate`, stacked layers, and unsupported `br`/`zstd` fail-closed caps |
| `fuzz_ws_frame` | RFC 6455 WebSocket frame header decoding (§5.2 minimal-length + §5.5 control-frame conformance), masking, and encode → decode round-trip |
| `fuzz_html_extract` | HTML5 DOM parsing, readability/markdown extraction, charset decoding, structured data (JSON/CSV/NDJSON), response classification |
| `fuzz_feed_and_sitemap` | RSS/Atom XML feed extraction, XML sitemap parser + URL admission, RFC 9309 `robots.txt` matcher |
| `fuzz_citation_and_cache` | `cite:` URI & UTF-8 byte-slice resolution against `PassageUnit` ranges, passage unit indexing, outline/section focus selectors, `HttpCacheEvidence` merge monotonicity |
| `fuzz_pdf_worker` | Pure-safe `hayro-syntax` PDF parsing and page/outline text extraction |
| `fuzz_markdown_and_data` | `pulldown-cmark` Markdown extraction/focus/`--find`/`--offset`, `serde_json` `raw_value` JSON/NDJSON/CSV distillation, and VTT/SRT/`quick-xml` TimedText transcripts |

## Generated Pages (Stable Rust)

[`tests/generated_pages.rs`](../tests/generated_pages.rs) reads about a million pages made from pleb's own rules and checks that each ends in time and without a panic. `cargo test` takes about one in a hundred. After a change to `src/extract/`, or to the version of html5ever, run all of them, which takes a minute or two:

```bash
cargo test --profile preview --test generated_pages -- --ignored
```

## Running Locally (Nightly Rust + `cargo-fuzz`)

```bash
cargo install cargo-fuzz
cargo +nightly fuzz run fuzz_http1_head -- -max_total_time=60
cargo +nightly fuzz run fuzz_encoding -- -max_total_time=60
cargo +nightly fuzz run fuzz_ws_frame -- -max_total_time=60
cargo +nightly fuzz run fuzz_html_extract -- -max_total_time=60
cargo +nightly fuzz run fuzz_feed_and_sitemap -- -max_total_time=60
cargo +nightly fuzz run fuzz_citation_and_cache -- -max_total_time=60
cargo +nightly fuzz run fuzz_pdf_worker -- -max_total_time=60
cargo +nightly fuzz run fuzz_markdown_and_data -- -max_total_time=60
```

Tracked regression seed corpora for every target live in `tests/fixtures/fuzz_regressions/` and are replayed on every `cargo test` in `tests/extract_tests/parser_fuzz_regression.rs` (alongside `src/transport/encoding.rs` unit tests and `tests/cef_protocol_tests.rs`).
