#![no_main]

use libfuzzer_sys::fuzz_target;

// Exercises `StreamingDecoder`, `decode_single_layer`, and `parse_content_encodings` across
// `gzip`, `deflate`, stacked layers, and unsupported (`br`/`zstd`) headers via HTTP/1.1 framing.
// Once `src/transport/mod.rs` re-exports `fuzz_decode_encoding` after Wave 1 `arch-cache` lands,
// this target can also invoke `pleb::transport::fuzz_decode_encoding(data)` directly.
fuzz_target!(|data: &[u8]| {
    if data.len() > 128 * 1024 {
        return;
    }
    for enc in ["gzip", "deflate", "gzip, deflate", "br", "zstd"] {
        let mut raw = Vec::with_capacity(64 + data.len());
        raw.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Encoding: ");
        raw.extend_from_slice(enc.as_bytes());
        raw.extend_from_slice(b"\r\n\r\n");
        raw.extend_from_slice(data);
        pleb::transport::fuzz_parse_http1_bytes(&raw);
    }
});
