#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() > 128 * 1024 {
        return;
    }
    // Directly exercises `StreamingDecoder`, `decode_single_layer`, and `parse_content_encodings`
    // across `gzip`, `deflate`, `br`, `zstd` (including RFC 9659 §3 8 MiB window & RLE bomb caps),
    // stacked heavy-layer limits, and unsupported encodings.
    pleb::transport::fuzz_decode_encoding(data);
});
