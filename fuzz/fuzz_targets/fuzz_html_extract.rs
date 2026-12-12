#![no_main]

use libfuzzer_sys::fuzz_target;
use pleb::extract::{extract_document_bytes, ExtractOptions};
use url::Url;

fuzz_target!(|data: &[u8]| {
    if data.len() > 256 * 1024 {
        return;
    }
    let url = Url::parse("https://fuzz.example/page").unwrap();
    let _ = extract_document_bytes(data, &url, Some("text/html; charset=utf-8"), &ExtractOptions::default());
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = pleb::policy::classify_response(200, true, text);
    }
});
