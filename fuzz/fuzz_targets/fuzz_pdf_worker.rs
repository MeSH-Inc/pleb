#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.is_empty() || data.len() > 2 * 1024 * 1024 {
        return;
    }
    // Exercises pure-safe hayro-syntax PDF worker extraction and its internal semantic invariants
    // (encrypted fail-closed, max_text_bytes ceiling, inspected pages <= max_pages, zero concealed
    // Unicode when enabled).
    pleb::extract::pdf::fuzz_parse_pdf_bytes(data);
});
