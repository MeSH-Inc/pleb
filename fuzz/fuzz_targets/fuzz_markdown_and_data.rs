#![no_main]

use libfuzzer_sys::fuzz_target;
use pleb::extract::transcript::extract_transcript;
use pleb::extract::{extract_document_bytes, ExtractOptions, ExtractedDocument, OutputFormat};
use url::Url;

const FIND_PRESENT_SENTINEL: &str = "PLEB_FUZZ_FIND_SENTINEL_9421";

fn assert_find_soundness(doc: &ExtractedDocument, needle: &str) {
    let Some(ref find) = doc.find_result else {
        return;
    };
    if find.certified_absent {
        assert_eq!(
            find.total_matches, 0,
            "certified_absent must imply zero matches"
        );
        assert!(
            find.complete,
            "certified_absent must never be true when extraction is incomplete"
        );
        if !needle.is_empty()
            && needle
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            assert!(
                !doc.content
                    .to_ascii_lowercase()
                    .contains(&needle.to_ascii_lowercase()),
                "certified_absent claimed absence despite literal present in output"
            );
        }
    }
}

fuzz_target!(|data: &[u8]| {
    if data.is_empty() || data.len() > 64 * 1024 {
        return;
    }
    let mode = data[0] % 8;
    let payload = &data[1..];
    let url = Url::parse("https://fuzz.example/doc").unwrap();

    match mode {
        0 => {
            let _ = extract_document_bytes(
                payload,
                &url,
                Some("text/markdown; charset=utf-8"),
                &ExtractOptions::default(),
            );
            let stripped = ExtractOptions {
                include_links: false,
                include_images: false,
                offset: payload.len() / 2,
                max_bytes: Some(512),
                ..ExtractOptions::default()
            };
            let _ = extract_document_bytes(
                payload,
                &url,
                Some("text/markdown; charset=utf-8"),
                &stripped,
            );
        }
        1 => {
            let find_opts = ExtractOptions {
                find: Some("token".to_string()),
                max_bytes: Some(512),
                ..ExtractOptions::default()
            };
            let _ = extract_document_bytes(
                payload,
                &url,
                Some("text/markdown; charset=utf-8"),
                &find_opts,
            );
            let focus_opts = ExtractOptions {
                focus: Some("token \"exact phrase\"".to_string()),
                max_bytes: Some(512),
                ..ExtractOptions::default()
            };
            let _ = extract_document_bytes(
                payload,
                &url,
                Some("text/markdown; charset=utf-8"),
                &focus_opts,
            );
        }
        2 => {
            let text_opts = ExtractOptions {
                format: OutputFormat::Text,
                ..ExtractOptions::default()
            };
            let _ = extract_document_bytes(
                payload,
                &url,
                Some("text/markdown; charset=utf-8"),
                &text_opts,
            );
            let outline_opts = ExtractOptions {
                outline: true,
                ..ExtractOptions::default()
            };
            let _ = extract_document_bytes(
                payload,
                &url,
                Some("text/markdown; charset=utf-8"),
                &outline_opts,
            );
        }
        3 => {
            let _ = extract_document_bytes(
                payload,
                &url,
                Some("application/json"),
                &ExtractOptions::default(),
            );
            let find_opts = ExtractOptions {
                find: Some("42".to_string()),
                ..ExtractOptions::default()
            };
            let _ = extract_document_bytes(payload, &url, Some("application/json"), &find_opts);
            let focus_opts = ExtractOptions {
                focus: Some("name".to_string()),
                max_bytes: Some(1024),
                ..ExtractOptions::default()
            };
            let _ = extract_document_bytes(payload, &url, Some("application/json"), &focus_opts);
        }
        4 => {
            let _ = extract_document_bytes(
                payload,
                &url,
                Some("application/x-ndjson"),
                &ExtractOptions::default(),
            );
            let find_opts = ExtractOptions {
                find: Some("42".to_string()),
                ..ExtractOptions::default()
            };
            let _ = extract_document_bytes(payload, &url, Some("application/x-ndjson"), &find_opts);
        }
        5 => {
            let _ =
                extract_document_bytes(payload, &url, Some("text/csv"), &ExtractOptions::default());
            let find_opts = ExtractOptions {
                find: Some("a".to_string()),
                ..ExtractOptions::default()
            };
            let _ = extract_document_bytes(payload, &url, Some("text/csv"), &find_opts);
        }
        6 => {
            let text = String::from_utf8_lossy(payload);
            let _ = extract_transcript(&text, &ExtractOptions::default());
            let find_opts = ExtractOptions {
                find: Some("cue".to_string()),
                ..ExtractOptions::default()
            };
            let _ = extract_transcript(&text, &find_opts);
        }
        _ => {
            let text = String::from_utf8_lossy(payload);
            let (needle, body) = match text.split_once('\n') {
                Some((n, b)) => (n.chars().take(32).collect::<String>(), b),
                None => (text.chars().take(16).collect::<String>(), text.as_ref()),
            };
            if !needle.trim().is_empty() {
                let find_opts = ExtractOptions {
                    find: Some(needle.clone()),
                    max_bytes: Some(512),
                    ..ExtractOptions::default()
                };
                if let Ok(doc) = extract_document_bytes(
                    body.as_bytes(),
                    &url,
                    Some("text/markdown; charset=utf-8"),
                    &find_opts,
                ) {
                    assert_find_soundness(&doc, &needle);
                }
                if let Ok(doc) = extract_document_bytes(
                    body.as_bytes(),
                    &url,
                    Some("application/json"),
                    &find_opts,
                ) {
                    assert_find_soundness(&doc, &needle);
                }
            }
            // Positive control: a clean paragraph containing a unique sentinel must never
            // be certified absent even when preceded by fuzzed Markdown.
            let anchored = format!("# Sentinel\n\n{FIND_PRESENT_SENTINEL}\n\n{text}");
            let sentinel_opts = ExtractOptions {
                find: Some(FIND_PRESENT_SENTINEL.to_string()),
                max_bytes: Some(512),
                ..ExtractOptions::default()
            };
            if let Ok(doc) = extract_document_bytes(
                anchored.as_bytes(),
                &url,
                Some("text/markdown; charset=utf-8"),
                &sentinel_opts,
            ) {
                assert_find_soundness(&doc, FIND_PRESENT_SENTINEL);
                if let Some(ref find) = doc.find_result {
                    assert!(
                        !find.certified_absent,
                        "present sentinel must never be certified_absent"
                    );
                }
            }
        }
    }
});
