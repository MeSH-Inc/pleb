#![no_main]

use libfuzzer_sys::fuzz_target;
use pleb::evidence::citation::{CitationHandle, CitationLocator, SnippetCitation};
use pleb::extract::focus::{extract_outline, focus_document};

fuzz_target!(|data: &[u8]| {
    if data.len() > 128 * 1024 {
        return;
    }
    let text = String::from_utf8_lossy(data);
    let _ = CitationHandle::parse(&text);
    let _ = SnippetCitation::parse(&text);
    let _ = CitationLocator::parse(&text);
    let _ = extract_outline(&text);
    let _ = focus_document(&text, "summary authentication", 4096, true);
    let _ = focus_document(&text, "summary authentication", 4096, false);
});
