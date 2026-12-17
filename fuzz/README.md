# Fuzzing `pleb` Parsers

This standalone `cargo-fuzz` package targets every untrusted-input parser boundary in `pleb`:

| Target | Surface Exercised |
| :--- | :--- |
| `fuzz_http1_head` | HTTP/1.1 response status line, header parsing, chunk-size parser, `Content-Encoding` parser |
| `fuzz_ws_frame` | RFC 6455 WebSocket frame header decoding (client + server) and payload masking |
| `fuzz_html_extract` | HTML5 DOM parsing, readability/markdown extraction, charset decoding, structured data (JSON/CSV/NDJSON), response classification |
| `fuzz_feed_and_sitemap` | RSS/Atom XML feed extraction, XML sitemap parser, `robots.txt` matcher |
| `fuzz_citation_and_cache` | `cite:` URI & range parser, passage unit indexing, outline/section focus selectors |
| `fuzz_pdf_worker` | Pure-safe `hayro-syntax` PDF parsing and page/outline text extraction |
| `fuzz_markdown_and_data` | `pulldown-cmark` Markdown extraction/focus/`--find`/`--offset`, `serde_json` `raw_value` JSON/NDJSON/CSV distillation, and VTT/SRT/`quick-xml` TimedText transcripts |

## Running Locally (Nightly Rust + `cargo-fuzz`)

```bash
cargo install cargo-fuzz
cargo +nightly fuzz run fuzz_http1_head -- -max_total_time=60
cargo +nightly fuzz run fuzz_ws_frame -- -max_total_time=60
cargo +nightly fuzz run fuzz_html_extract -- -max_total_time=60
cargo +nightly fuzz run fuzz_feed_and_sitemap -- -max_total_time=60
cargo +nightly fuzz run fuzz_citation_and_cache -- -max_total_time=60
cargo +nightly fuzz run fuzz_pdf_worker -- -max_total_time=60
cargo +nightly fuzz run fuzz_markdown_and_data -- -max_total_time=60
```

Fast deterministic regression tests covering all seven surfaces plus C `cef/protocol.h` JSON parsing also run on every `cargo test` in `tests/extract_tests/parser_fuzz_regression.rs` and `tests/cef_protocol_tests.rs`.
