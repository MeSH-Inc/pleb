#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    pleb::transport::fuzz_parse_http1_bytes(data);
});
