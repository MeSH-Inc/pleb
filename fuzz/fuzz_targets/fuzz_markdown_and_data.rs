#![no_main]

use libfuzzer_sys::fuzz_target;
use pleb::extract::transcript::extract_transcript;
use pleb::extract::{
    extract_document_bytes, ExtractOptions, ExtractedDocument, FindTerms, OutputFormat,
};
use url::Url;

#[path = "../../tests/corpus_fuzz/structured.rs"]
mod structured;

const FIND_PRESENT_SENTINEL: &str = "PLEB_FUZZ_FIND_SENTINEL_9421";
const FIND_DEST_ONLY_SENTINEL: &str = "PLEB_FUZZ_DEST_ONLY_7319";

fn is_fence_marker(trimmed: &str) -> Option<(u8, usize)> {
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|&b| b == first).count();
    (len >= 3).then_some((first, len))
}

fn is_ref_link_definition(line: &str) -> bool {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return false;
    }
    let rest = &line[indent..];
    let Some(after_open) = rest.strip_prefix('[') else {
        return false;
    };
    let Some((_, after_close)) = after_open.split_once("]:") else {
        return false;
    };
    after_close
        .bytes()
        .next()
        .is_none_or(|b| b.is_ascii_whitespace())
}

fn strip_inline_link_destinations(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            let marker = &line[i..i + run];
            out.push_str(marker);
            i += run;
            if let Some(close_rel) = line[i..].find(marker) {
                let end = i + close_rel + run;
                out.push_str(&line[i..end]);
                i = end;
            }
            continue;
        }
        if bytes[i] == b']' && bytes.get(i + 1) == Some(&b'(') {
            let backslashes = bytes[..i].iter().rev().take_while(|&&b| b == b'\\').count();
            if backslashes % 2 == 0 {
                out.push(']');
                let mut j = i + 2;
                let mut depth = 1usize;
                let mut in_angles = false;
                while j < bytes.len() && depth > 0 {
                    match bytes[j] {
                        b'\\' if j + 1 < bytes.len() => j += 2,
                        b'<' if depth == 1 && !in_angles => {
                            in_angles = true;
                            j += 1;
                        }
                        b'>' if in_angles => {
                            in_angles = false;
                            j += 1;
                        }
                        b'(' if !in_angles => {
                            depth += 1;
                            j += 1;
                        }
                        b')' if !in_angles => {
                            depth -= 1;
                            j += 1;
                        }
                        _ => j += 1,
                    }
                }
                if depth == 0 {
                    i = j;
                    continue;
                }
            }
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn searchable_markdown_source(markdown: &str) -> String {
    let mut out = Vec::new();
    let mut open_fence: Option<(u8, usize)> = None;
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if let Some((fence_ch, fence_len)) = open_fence {
            if is_fence_marker(trimmed).is_some_and(|(ch, len)| {
                ch == fence_ch
                    && len >= fence_len
                    && trimmed[len..].bytes().all(|b| b.is_ascii_whitespace())
            }) {
                open_fence = None;
            } else {
                out.push(line.to_owned());
            }
            continue;
        }
        if let Some(marker) = is_fence_marker(trimmed) {
            open_fence = Some(marker);
            continue;
        }
        if is_ref_link_definition(line) {
            continue;
        }
        out.push(strip_inline_link_destinations(line));
    }
    out.join("\n")
}

fn assert_find_soundness(doc: &ExtractedDocument, needle: &str, searchable_source: &str) {
    let find = doc
        .find_result
        .as_ref()
        .expect("find extraction must populate find_result");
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
                !searchable_source
                    .to_ascii_lowercase()
                    .contains(&needle.to_ascii_lowercase()),
                "certified_absent claimed absence despite literal present in searchable source"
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
    match mode {
        3 => structured::check(payload, 3),
        4 | 5 => structured::check(payload, 1),
        6 => structured::check(payload, 2),
        _ => {}
    }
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
                find: Some(FindTerms::from("token")),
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
                find: Some(FindTerms::from("42")),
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
                find: Some(FindTerms::from("42")),
                ..ExtractOptions::default()
            };
            let _ = extract_document_bytes(payload, &url, Some("application/x-ndjson"), &find_opts);
        }
        5 => {
            let _ =
                extract_document_bytes(payload, &url, Some("text/csv"), &ExtractOptions::default());
            let find_opts = ExtractOptions {
                find: Some(FindTerms::from("a")),
                ..ExtractOptions::default()
            };
            let _ = extract_document_bytes(payload, &url, Some("text/csv"), &find_opts);
        }
        6 => {
            let text = String::from_utf8_lossy(payload);
            let _ = extract_transcript(&text, &ExtractOptions::default());
            let find_opts = ExtractOptions {
                find: Some(FindTerms::from("cue")),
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
            if let Some(terms) = FindTerms::new([needle.clone()]) {
                let find_opts = ExtractOptions {
                    find: Some(terms),
                    max_bytes: Some(512),
                    ..ExtractOptions::default()
                };
                if let (Ok(baseline), Ok(doc)) = (
                    extract_document_bytes(
                        body.as_bytes(),
                        &url,
                        Some("text/markdown; charset=utf-8"),
                        &ExtractOptions::default(),
                    ),
                    extract_document_bytes(
                        body.as_bytes(),
                        &url,
                        Some("text/markdown; charset=utf-8"),
                        &find_opts,
                    ),
                ) {
                    let searchable = searchable_markdown_source(&baseline.content);
                    assert_find_soundness(&doc, &needle, &searchable);
                }
                if let (Ok(baseline), Ok(doc)) = (
                    extract_document_bytes(
                        body.as_bytes(),
                        &url,
                        Some("application/json"),
                        &ExtractOptions::default(),
                    ),
                    extract_document_bytes(
                        body.as_bytes(),
                        &url,
                        Some("application/json"),
                        &find_opts,
                    ),
                ) {
                    assert_find_soundness(&doc, &needle, &baseline.content);
                }
            }
            // Positive control: a clean paragraph containing a unique sentinel must never
            // be certified absent even when preceded by fuzzed Markdown.
            let anchored = format!("# Sentinel\n\n{FIND_PRESENT_SENTINEL}\n\n{text}");
            let sentinel_opts = ExtractOptions {
                find: Some(FindTerms::from(FIND_PRESENT_SENTINEL)),
                max_bytes: Some(512),
                ..ExtractOptions::default()
            };
            if let Ok(doc) = extract_document_bytes(
                anchored.as_bytes(),
                &url,
                Some("text/markdown; charset=utf-8"),
                &sentinel_opts,
            ) {
                assert_find_soundness(&doc, FIND_PRESENT_SENTINEL, &anchored);
                let find = doc
                    .find_result
                    .as_ref()
                    .expect("positive control must populate find_result");
                assert!(
                    !find.certified_absent,
                    "present sentinel must never be certified_absent"
                );
            }
            // Destination-only witness: ordinary identifiers exclusively inside a Markdown link
            // destination are intentionally outside visible-text find and certify absent.
            let dest_doc =
                format!("[API Guide](https://docs.example.org/v2/{FIND_DEST_ONLY_SENTINEL})");
            let dest_opts = ExtractOptions {
                find: Some(FindTerms::from(FIND_DEST_ONLY_SENTINEL)),
                max_bytes: Some(512),
                ..ExtractOptions::default()
            };
            if let Ok(doc) = extract_document_bytes(
                dest_doc.as_bytes(),
                &url,
                Some("text/markdown; charset=utf-8"),
                &dest_opts,
            ) {
                let searchable = searchable_markdown_source(&dest_doc);
                assert_find_soundness(&doc, FIND_DEST_ONLY_SENTINEL, &searchable);
                let find = doc
                    .find_result
                    .as_ref()
                    .expect("destination-only witness must populate find_result");
                assert_eq!(find.total_matches, 0);
                assert!(find.certified_absent);
            }
        }
    }
});
