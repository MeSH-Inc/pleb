#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    pleb::transport::cdp::ws::fuzz_decode_ws_frame(data, true);
    pleb::transport::cdp::ws::fuzz_decode_ws_frame(data, false);
});
