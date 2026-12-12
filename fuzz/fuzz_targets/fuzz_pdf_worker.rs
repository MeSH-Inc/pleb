#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    pleb::extract::pdf::fuzz_parse_pdf_bytes(data);
});
