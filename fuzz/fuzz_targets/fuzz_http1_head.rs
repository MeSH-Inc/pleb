#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() > 128 * 1024 {
        return;
    }
    // Exercises head parsing, bare CR/LF rejection, RFC 9112 framing selection
    // (HEAD/bodyless, Transfer-Encoding precedence, conflicting Content-Length rejection),
    // Content-Encoding decoding, and chunk-size parsing with semantic oracles.
    pleb::transport::fuzz_parse_http1_bytes(data);

    // Also prepend a valid HTTP/1.1 status line so random fuzzer bytes immediately reach
    // header parsing and framing selection without having to discover "HTTP/1.1 200 OK\r\n".
    let mut with_status = Vec::with_capacity(17 + data.len());
    with_status.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
    with_status.extend_from_slice(data);
    pleb::transport::fuzz_parse_http1_bytes(&with_status);
});
