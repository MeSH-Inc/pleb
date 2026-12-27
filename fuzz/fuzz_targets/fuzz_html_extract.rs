#![no_main]

use libfuzzer_sys::fuzz_target;
use pleb::extract::{extract_document_bytes, ExtractOptions, ExtractionScope};
use url::Url;

const HIDDEN_OPACITY_MARKER: &str = "PLEB_HIDDEN_OPACITY_ORACLE_771";
const HIDDEN_FONTSIZE_MARKER: &str = "PLEB_HIDDEN_FONTSIZE_ORACLE_772";
const HIDDEN_ATTR_MARKER: &str = "PLEB_HIDDEN_ATTR_ORACLE_773";

fuzz_target!(|data: &[u8]| {
    if data.len() > 256 * 1024 {
        return;
    }
    let url = Url::parse("https://fuzz.example/page").unwrap();
    let _ = extract_document_bytes(
        data,
        &url,
        Some("text/html; charset=utf-8"),
        &ExtractOptions::default(),
    );
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = pleb::classify::classify_response(200, true, text);

        // Semantic oracle: concealed elements placed in normal DOM context must never
        // leak their text into clean or article Markdown output.
        if !text.contains(HIDDEN_OPACITY_MARKER)
            && !text.contains(HIDDEN_FONTSIZE_MARKER)
            && !text.contains(HIDDEN_ATTR_MARKER)
        {
            let wrapped = format!(
                "<!doctype html><html><body><main>\
                 <h1>Oracle Document</h1>\
                 <p>Visible baseline paragraph for concealed-content verification.</p>\
                 <span style=\"opacity:0\">{HIDDEN_OPACITY_MARKER}</span>\
                 <span style=\"font-size:0\">{HIDDEN_FONTSIZE_MARKER}</span>\
                 <div hidden>{HIDDEN_ATTR_MARKER}</div>\
                 <section>{text}</section>\
                 </main></body></html>"
            );
            for scope in [ExtractionScope::Clean, ExtractionScope::Article] {
                let opts = ExtractOptions {
                    scope,
                    ..ExtractOptions::default()
                };
                if let Ok(doc) = extract_document_bytes(
                    wrapped.as_bytes(),
                    &url,
                    Some("text/html; charset=utf-8"),
                    &opts,
                ) {
                    assert!(!doc.content.contains(HIDDEN_OPACITY_MARKER));
                    assert!(!doc.content.contains(HIDDEN_FONTSIZE_MARKER));
                    assert!(!doc.content.contains(HIDDEN_ATTR_MARKER));
                }
            }
        }
    }
});
