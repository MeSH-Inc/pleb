#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() > 128 * 1024 {
        return;
    }
    // Decode oracle: enforces RFC 6455 §5.2 minimal-length encoding and §5.5 control-frame rules.
    pleb::transport::cdp::ws::fuzz_decode_ws_frame(data, true);
    pleb::transport::cdp::ws::fuzz_decode_ws_frame(data, false);

    // Round-trip oracle: encode -> decode equality for client (masked) and server (unmasked) frames.
    if let Some((&selector, payload)) = data.split_first() {
        pleb::transport::cdp::ws::fuzz_roundtrip_ws_frame(selector, payload, true);
        pleb::transport::cdp::ws::fuzz_roundtrip_ws_frame(selector, payload, false);
    }
});
