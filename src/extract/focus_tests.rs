use super::super::find::{
    apply_find, find_all_folded_spans, markdown_visible_text_cow, phrase_span, FindOutcome,
    LineBoundsScanner, MAX_FIND_SECTION_CHARS,
};
use super::super::{
    apply_projection_or_slice, extract_document, format_markdown_inline_code, truncate_markdown,
    ExtractOptions, ExtractedDocument, ExtractedDocumentDraft, ExtractionScope, FocusOutcome,
    OutputFormat, ProjectionContext,
};
use super::*;

fn md_find(md: &str, q: &str, max_bytes: Option<usize>) -> FindOutcome {
    apply_find(md, q, ExtractionScope::Clean, true, max_bytes, false)
}
fn o_find(q: &str, max_bytes: Option<usize>) -> ExtractOptions {
    ExtractOptions {
        find: Some(q.into()),
        max_bytes,
        ..Default::default()
    }
}
fn o_focus(q: &str, max_bytes: Option<usize>) -> ExtractOptions {
    ExtractOptions {
        focus: Some(q.into()),
        max_bytes,
        ..Default::default()
    }
}
fn pd(body: &str, url: &url::Url, mime: &str, opts: &ExtractOptions) -> ExtractedDocument {
    extract_document(body, url, Some(mime), opts).unwrap()
}
fn finish_plain(md: &str, opts: &ExtractOptions, auth: bool) -> ExtractedDocument {
    ExtractedDocumentDraft::from(ExtractedDocument::plain(None, md.to_string(), false))
        .finish(opts, &ProjectionContext::local(false, auth))
}

#[test]
fn page_context_does_not_credit_child_sections() {
    let md = "## Page 1\n\nintro\n\n### Alpha\n\nA\n\n### Beta\n\nB";
    let selectors = ["Alpha".into(), "Beta".into()];
    let (out, cut, hits) = extract_sections(md, &selectors, Some(9), true, false);
    assert_eq!(out, "## Page 1");
    assert!(
        cut && hits.iter().all(|h| h.matched
            && h.truncated
            && h.content_bytes == 0
            && h.delivered_ranges.is_empty())
    );
    let (out, cut, hits) = extract_sections(md, &selectors, None, true, false);
    assert_eq!(out, md.replace("intro\n\n", ""));
    assert!(!cut);
    assert_eq!(hits[0].content_bytes, "### Alpha\n\nA".len());
    assert_eq!(hits[1].content_bytes, "### Beta\n\nB".len());
}

#[test]
fn heading_label_only_removes_paired_formatting() {
    assert_eq!(
        normalize_heading_label(r"**A** *B* __C__ a__b__c char\*"),
        "A B C a__b__c char*"
    );
    assert_eq!(
        normalize_heading_label(r"``a`b\* __init__ [c](d)``"),
        r"a`b\* __init__ [c](d)"
    );
    assert_eq!(
        normalize_heading_label(r"a*b *open `literal"),
        "a*b *open `literal"
    );
}

#[test]
fn bare_version_in_a_query_matches_only_its_own_label() {
    let terms = ["pool".to_string(), "3.2".to_string()];
    let index = QueryTermIndex::new(&terms);
    let version = index.lookup("3.2");
    assert_eq!(version, Some(1));
    assert_eq!(index.lookup("v3.2"), version);
    for other in [
        "v3.1", "v3.20", "v13.2", "v3.2.1", "3.2.1", "v3", "3", "vpool",
    ] {
        assert_eq!(index.lookup(other), None, "{other}");
    }

    // An explicit label stays exact. A dotted name is not a version.
    let terms = ["v3.2".to_string(), "node.js".to_string()];
    let index = QueryTermIndex::new(&terms);
    assert_eq!(index.lookup("v3.2"), Some(0));
    for other in ["3.2", "vv3.2", "vnode.js"] {
        assert_eq!(index.lookup(other), None, "{other}");
    }

    // Naming the release both ways counts it once.
    let terms = ["3.2".to_string(), "v3.2".to_string()];
    let index = QueryTermIndex::new(&terms);
    assert_eq!(index.lookup("3.2"), index.lookup("v3.2"));
    assert_eq!(index.weights.len(), 1);
}

#[test]
fn sparse_scores_scale_with_actual_matches() {
    let terms: Vec<_> = (0..5000).map(|i| format!("term{i}")).collect();
    let mut blocks = vec![String::from("other"); 50000];
    blocks[49999] = terms[4999].clone();
    let scores = bm25_block_scores(&blocks, &terms);
    assert_eq!(scores.iter().filter(|&&v| v > 0.).count(), 1);
    assert!(scores[49999] > 0.);
    let sections: Vec<_> = blocks
        .iter()
        .map(|heading| SectionBlock {
            heading: Cow::Borrowed(heading),
            level: 1,
            body: Cow::Borrowed(""),
            start: 0,
            parent: None,
            subtree_end: 0,
        })
        .collect();
    let index = QueryTermIndex::new(&terms);
    let (boosted, term_sets) = bm25_scores_with_terms(
        sections
            .iter()
            .zip(&blocks)
            .map(|(s, heading)| (heading.as_str(), s.body.as_ref())),
        &index,
        true,
    );
    assert_eq!(boosted[49999], scores[49999] * 1.6);
    assert_eq!(term_sets[49999], vec![4999]);
}

#[test]
fn heading_destinations_are_not_focus_hits() {
    for budget in [32, 500] {
        assert!(focused_projection(
            "# [Title](https://example.org/needle)\n\nordinary words",
            "needle",
            budget,
            true
        )
        .is_none());
    }
}

#[test]
fn focus_keeps_empty_page_headings_only_with_selected_children() {
    let input = format!("## Page 1\n\n### Background\n\n{}\n\n## Page 2\n\n### Results\n\nBLEU improved.\n\n## Page 3\n\n### Appendix\n\n{}", "history ".repeat(200), "extra ".repeat(200));
    let (text, _) = focus_document(&input, "BLEU", 300, true);
    assert!(text.contains("## Page 2\n\n### Results"), "{text}");
    assert!(
        !text.contains("## Page 1") && !text.contains("## Page 3"),
        "{text}"
    );
}

#[test]
fn compressed_and_fallback_focus_keep_page_attribution() {
    let input = format!(
        "## Page 1\n\n### Background\n\n{}\n\n## Page 2\n\n### Results\n\nBLEU improved.\n\n{}",
        "history ".repeat(200),
        "extra ".repeat(200)
    );
    for budget in [660, 180] {
        let (text, truncated) = focus_document(&input, "BLEU", budget, true);
        assert!(
            truncated
                && text.len() <= budget
                && text.contains("## Page 2\n\n### Results\n\nBLEU improved."),
            "{text}"
        );
    }
}

#[test]
fn focus_code_finds_late_identifiers_and_merges_overlapping_windows() {
    let mut md = String::from("# mutex.rs\n\n````rust\n");
    for n in 1..=900 {
        if matches!(n, 700 | 710 | 800) {
            md.push_str("pub fn clear_poison() {}\n");
        } else {
            md.push_str(&format!("// poison λ {n}\n"));
        }
    }
    md.push_str("````");
    let (text, truncated) = focus_document(&md, "clear_poison", 1600, true);
    assert!(truncated && text.len() <= 1600);
    assert!(text.starts_with("# mutex.rs\n\n````rust\n// ... lines 1..684 ...\n"));
    assert_eq!(text.matches("pub fn clear_poison").count(), 3);
    assert_eq!(text.matches("// poison λ 705\n").count(), 1);
    assert!(text.contains("// poison λ 725\n// ... lines 726..784 ...\n// poison λ 785"));
    assert!(text.ends_with("// poison λ 815\n[... truncated]\n````"));
    for budget in [80, 125, 500] {
        let (text, _) = focus_document(&md, "clear_poison", budget, true);
        assert!(text.len() <= budget && text.contains("pub fn clear_poison"));
        assert!(open_fence_at(&text, text.len()).is_none());
    }
}

#[test]
fn focus_projection_distinguishes_omissions_from_resumable_prefixes() {
    let md = format!(
        "## Background\n\n{}\n\n## Repair\n\nRestore state.\n\n## Appendix\n\nUnrelated paragraph.",
        "filler ".repeat(100)
    );
    let mut options = o_focus("restore", Some(300));
    let hit = apply_projection_or_slice(&md, &options);
    assert!(!hit.truncated && hit.next_offset.is_none());
    assert!(hit.content.contains("Restore state."));
    assert!(hit
        .content
        .contains("Collapsed sections: Background | Appendix"));
    assert!(!hit.content.contains("Unrelated paragraph."));
    options.focus = Some("absent".into());
    for input in [md, format!("```rust\n{}```", "let n = 42;\n".repeat(100))] {
        let miss = apply_projection_or_slice(&input, &options);
        let prefix = apply_projection_or_slice(
            &input,
            &ExtractOptions {
                focus: None,
                ..options.clone()
            },
        );
        assert!(miss.truncated && miss.next_offset.is_some());
        assert!(miss.warning.unwrap().contains("matched no sections"));
        let stub = apply_projection_or_slice(
            &input,
            &ExtractOptions {
                condense_focus_misses: true,
                ..options.clone()
            },
        );
        assert_eq!(stub.content, "[No focus matches]");
        assert!(stub.next_offset.is_none() && stub.warning.is_none());
        assert_eq!(miss.content, prefix.content);
        assert_eq!(miss.next_offset, prefix.next_offset);
    }
}

#[test]
fn focus_windows_oversized_code_between_prose_and_headings() {
    let body = format!(
        "First paragraph.\n~~~rust\n{}pub fn clear_poison() {{}}\n{}~~~\nLast paragraph.",
        "let x = 0;\n".repeat(700),
        "let y = 1;\n".repeat(200)
    );
    for input in [
        body.clone(),
        format!("# Guide\n\n## Source\n\n{body}\n\n## More\n\nAppendix."),
    ] {
        let (text, _) = focus_document(&input, "clear_poison", 650, true);
        assert!(
            text.len() <= 650 && text.contains("pub fn clear_poison"),
            "{text}"
        );
        assert!(text.contains("~~~rust\n// ... lines"));
        assert!(open_fence_at(&text, text.len()).is_none());
    }
    let code = "~~~\nvery long previous line\nneedle\n~~~";
    let terms = tokenize_query_terms("needle");
    let index = QueryTermIndex::new(&terms);
    assert_eq!(
        focus_code(code, "needle", &index, 21).as_deref(),
        Some("~~~\n// ...\nneedle\n~~~")
    );
    assert!(focus_code(code, "needle", &index, 20).is_none());
}

#[test]
fn focus_repairs_unclosed_fences_before_collapsed_sections() {
    for fence in ["```", "~~~"] {
        let md = format!(
            "## Background\n\n{}\n\n## Target\n\n{fence}rust\nneedle",
            "x ".repeat(200)
        );
        let (text, _) = focused_projection(&md, "needle", 200, true).unwrap();
        assert!(
            text.contains(&format!("needle\n{fence}\n\n<!-- Collapsed sections:")),
            "{text}"
        );
        assert!(fits_safely(&text, 200, true));
    }
}
#[test]
fn focus_skips_long_hits_and_tracks_relevant_omissions() {
    let code = format!(
        "# main.rs\n\n```rust\n{}needle {}\nneedle short\n{}\nneedle last\n```",
        "x\n".repeat(150),
        "a".repeat(400),
        "b".repeat(500)
    );
    let (text, _) = focused_projection(&code, "needle", 150, true).unwrap();
    assert!(
        text.contains("needle short") && text.contains("needle last"),
        "{text}"
    );
    assert!(focused_projection(
        &code
            .replace("needle short", "short")
            .replace("needle last", "last"),
        "needle",
        150,
        true
    )
    .unwrap()
    .0
    .contains("needle"));
    let preamble = format!("needle {}\n\n## Section\n\nneedle", "x ".repeat(200));
    assert!(
        focused_projection(&preamble, "needle", 150, true)
            .unwrap()
            .1
    );
    let parent = format!(
        "## Unrelated\n\n{}\n\n## Needle\n\n### Child\n\nOther",
        "x ".repeat(200)
    );
    assert!(focused_projection(&parent, "needle", 150, true)
        .unwrap()
        .0
        .starts_with("## Needle"));
    let brackets = "[".repeat(100000);
    assert_eq!(markdown_visible_text_cow(&brackets), brackets);
}

#[test]
fn oversized_matches_keep_late_unicode_and_compound_terms() {
    let md = format!(
        "# Overview\n\n![logo](logo)\n\n## Details\n\n{}雪山{}\n\n- spare",
        "説明".repeat(600),
        "本文".repeat(600)
    );
    for budget in [20, 80, 800] {
        let (text, _) = focus_document(&md, "雪山", budget, true);
        assert!(text.len() <= budget && text.contains("雪山"), "{text}");
    }
    let blocks = vec!["markdown tokens ".repeat(8), "X-Markdown-Tokens: 20".into()];
    let scores = bm25_block_scores(&blocks, &tokenize_query_terms("x-markdown-tokens"));
    assert!(scores[1] > scores[0]);
}

#[test]
fn declarations_keep_contiguous_docs_and_attributes_up_to_48_lines() {
    let md = format!(
        "```rust\n{}/// earliest\n{}/// repair();\n#[inline]\npub fn repair() {{}}\n```",
        "let x = 0;\n".repeat(150),
        "/// example\n".repeat(40)
    );
    let (text, _) = focus_document(&md, "repair", 600, true);
    assert!(
        text.contains("/// earliest") && text.contains("#[inline]"),
        "{text}"
    );
    assert!(fits_safely(&text, 600, true));
}

#[test]
fn phrases_and_identifiers_beat_scattered_words_in_long_blocks() {
    for (query, noise) in [
        ("Table 2", "2"),
        ("Figure 2", "Figure"),
        ("read-only", "read"),
        ("requires-python", "python"),
        ("UV_PYTHON", "python"),
    ] {
        let body = format!(
            "{} {query} has a full description and more information.",
            format!("{noise} ").repeat(200)
        );
        let (text, _) = focus_document(&body, query, 44, true);
        assert!(text.contains(query) && text.len() <= 44, "{text}");
    }
    let input =
        "needle cannot run to completion [details](https://example.org/a(long)link) thereafter";
    assert_eq!(
        focus_document(input, "needle", 24, true).0,
        "needle cannot run to"
    );
    assert_eq!(
        focus_document(input, "needle", 58, true).0,
        "needle cannot run to completion"
    );
}

#[test]
fn timestamp_blocks_and_nested_pdf_headings_keep_context() {
    let body = format!(
        "[00:00] {}\n[01:00] relevant point\n[02:00] {}",
        "before ".repeat(90),
        "after ".repeat(90)
    );
    assert_eq!(
        focus_document(&body, "relevant", 60, true).0,
        "[01:00] relevant point"
    );
    let pdf = format!(
        "## Page 17\n\n{}\n\n### Results\n\n#### Benchmarks\n\nrelevant point",
        "intro ".repeat(150)
    );
    let (text, _) = focus_document(&pdf, "relevant", 180, true);
    assert!(
        text.contains("## Page 17") && text.contains("relevant point"),
        "{text}"
    );
}

#[test]
fn window_keeps_link_when_the_label_is_the_hit() {
    let text = "prefix [label](https://example.org/) after";
    let (start, end) = snap_window(text, 0, 30, 8, 13, 30);
    assert_eq!(&text[start..end], "[label](https://example.org/)");
}

#[test]
fn fenced_phrases_win_and_modifiers_keep_doc_context() {
    for (prefix, query) in [("Figure other", "Figure 2"), ("fn other", "fn repair")] {
        let text = format!("```rust\n{}{query}\n```", format!("{prefix}\n").repeat(80));
        assert!(focus_document(&text, query, 120, true).0.contains(query));
    }
    for line in [
        "pub async fn x",
        "pub(crate) fn x",
        "async def x",
        "export async function x",
    ] {
        assert!(is_declaration(line));
    }
}

#[test]
fn page_breadcrumb_can_expand_and_fit_tight_budgets() {
    let text = format!(
        "## Page 8\n\nunique needle lost here\n\n### needle\n\nChild\n\n## Page 9\n\n{}",
        "noise ".repeat(200)
    );
    assert!(focus_document(&text, "needle", 900, true)
        .0
        .contains("unique needle lost here"));
    let text = format!(
        "## Page 8\n\n{}\n\n### Child\n\nneedle is here",
        "noise ".repeat(200)
    );
    let out = focus_document(&text, "needle", 48, true).0;
    assert!(out.contains("## Page 8") && out.contains("needle"), "{out}");
}

#[test]
fn prose_and_invalid_timestamps_stay_in_one_block() {
    let captions = "[00:00] First\ncontinuation\n[01:00] Second";
    assert_eq!(
        split_subblocks(captions, TimestampMode::Captions, true),
        ["[00:00] First\ncontinuation", "[01:00] Second"]
    );
    for prose in [
        "Do not perform the following steps:\n[00:01] delete backups\n[00:02] stop",
        "[00:99] invalid\n[00:10] next",
    ] {
        assert_eq!(split_subblocks(prose, TimestampMode::Detect, true), [prose]);
    }
}

#[test]
fn link_at_eof_uses_the_whole_budget() {
    let link = "[really long informative label with needle](https://example.org/a)";
    let text = format!("{}{link}", "before ".repeat(20));
    for budget in [66, 67, 76] {
        assert!(focus_document(&text, "needle", budget, true)
            .0
            .contains(link));
    }
}

#[test]
fn exact_preamble_beats_partial_heading_hits() {
    for (query, noise, limits) in [
        ("ブランチテストカバレッジ", "スト ラン", [36, 64]),
        ("UV_PYTHON", "python", [20, 36]),
    ] {
        let input = format!("{query}\n\n## Other\n\n{noise} {}", "text ".repeat(100));
        for limit in limits {
            let text = focus_document(&input, query, limit, true).0;
            assert!(text.contains(query) && text.len() <= limit, "{text}");
        }
    }
}

#[test]
fn focus_preserves_link_punctuation_in_truncated_context() {
    let link = "[see](https://example.org/doc)";
    let doc = format!("needle one two three {link} {}", "more text ".repeat(100));
    let text = focus_document(&doc, "needle", 55, true).0;
    assert!(text.contains(link), "{text}");
}

#[test]
fn focus_removes_orphan_final_lines() {
    for orphan in ["V", "r", "data", "-"] {
        let doc = format!("## Best\n\nneedle needle needle is here.\n\n## Tail\n\nneedle one two three\n{orphan} {}", "more text ".repeat(100));
        let text = focus_document(&doc, "needle", 52, true).0;
        assert!(
            text.len() <= 52 && text.ends_with("## Tail\n\nneedle one two three…"),
            "{text}"
        );
    }
}

#[test]
fn exact_terms_suppress_split_only_sections_and_tiny_tails() {
    let ja = "ブランチテストカバレッジ";
    let input = format!("## テストと信頼性\n\n{}の{ja}が100%。", "スト".repeat(200));
    for limit in [20, 36, 40, 44, 48, 64] {
        let text = focus_document(&input, ja, limit, true).0;
        assert!(
            text.contains(&ja[..ja.floor_char_boundary(limit.min(ja.len()))]),
            "{text}"
        );
    }
    for (query, noise) in [
        ("ブランチテストカバレッジ", "スト ラン"),
        ("UV_PYTHON", "python"),
        ("requires-python", "python"),
        ("read-only", "read"),
    ] {
        let doc = format!(
            "## Noise\n\n{}\n\n## Match\n\nThe {query} setting is useful.\n\n## Tail\n\n{query} {}",
            noise.repeat(100),
            "word ".repeat(300)
        );
        let (result, _) = focus_document(&doc, query, 140, true);
        assert!(
            result.contains(query) && !result.contains("## Noise"),
            "{result}"
        );
    }
    let doc = format!(
        "## Best\n\nneedle needle needle is here.\n\n## Tail\n\nneedle {}",
        "word ".repeat(100)
    );
    for budget in 50..75 {
        let (s, _) = focus_document(&doc, "needle", budget, true);
        assert!(
            !s.ends_with("## Tail\n\nneedle") && s.contains("needle"),
            "{s}"
        );
    }
}

#[test]
fn html_source_before_headings_keeps_declaration_and_earlier_match_notice() {
    let html=format!(
    "<main><pre><code class='language-rust'>repair();\n{}/// fix it\npub fn repair() {{}}\n{}</code></pre>\
     <h2>Other</h2><p>Call repair here.</p></main>",
    "x();\n".repeat(100),"y();\n".repeat(100)
);
    let url = url::Url::parse("https://example.org/code").unwrap();
    let options = o_focus("repair", Some(400));
    let text = pd(&html, &url, "text/html", &options).content;
    assert!(
        text.contains("earlier matches omitted")
            && text.contains("/// fix it\npub fn repair")
            && text.matches("y();").count() == 15,
        "{text}"
    );
}

#[test]
fn matching_intro_leaves_room_for_sections() {
    for query in ["TT.now", "Table 2"] {
        let doc = format!(
            "{query}\n\n## Example\n\nAnother useful {query} example.\n\n## More\n\nOther body"
        );
        for budget in [DEFAULT_FOCUS_MAX_BYTES, doc.find("\n\n## More").unwrap()] {
            let (text, truncated) = focused_projection(&doc, query, budget, true).unwrap();
            assert!(
                text.starts_with(query)
                    && text.contains("## Example")
                    && text.matches(query).count() == 2
                    && !truncated,
                "{text}"
            );
        }
    }
}

#[test]
fn dotted_path_and_assignment_hits_beat_extended_compounds() {
    for (query, hit, noise) in [
        ("1.2", "value=1.2", "1.2.3"),
        (
            ".python-version",
            "configs/.python-version",
            ".python-version-old",
        ),
    ] {
        let doc = format!(
            "## Noise\n\n{}\n\n## Result\n\n{hit}",
            format!("{noise} ").repeat(12)
        );
        let text = focused_projection(&doc, query, 16000, true).unwrap().0;
        assert!(text.contains(hit) && !text.contains(noise), "{text}");
        assert_eq!(phrase_span(noise, Some(query)), None);
    }
}

#[test]
fn short_focus_selects_atomic_tokens_and_context_before_splits() {
    for (query, noise) in [
        ("23.599", "23 599 23.599.1"),
        ("TT.now", "TT now"),
        (".python-version", "python-version"),
        ("1.100.1", "1 100 1"),
    ] {
        assert!(tokenize_query_terms(query).contains(&query.to_ascii_lowercase()));
        let doc = format!("## uv add\n\n### Options\n\n{noise}\n\n## uv run\n\n### Options\n\nSet {query}.\n\n### Usage\n\nUnique example");
        let text = focus_document(&doc, query, 16000, true).0;
        assert!(
            text.contains("### uv run > Options") && !text.contains("## uv add"),
            "{text}"
        );
        assert!(!text.contains("Unique example"));
        let unique = focus_document(&doc, "Unique", 16000, true).0;
        assert!(unique.contains("### Usage") && !unique.contains("> ### Usage"));
        for limit in [12, 28, 60, 100] {
            let small = focus_document(&doc, query, limit, true).0;
            assert!(
                small.len() <= limit && small.contains(&query[..limit.min(query.len())]),
                "{query} {limit} {small}"
            );
        }
    }
    let doc = "## One\n\nUseful details\n\n## Two\n\nOther details";
    assert!(apply_projection_or_slice(doc, &o_focus("absent", None))
        .warning
        .unwrap()
        .contains("matched no sections"));
    assert!(focused_projection(doc, "Useful.now", 128, true).is_none());
}

#[test]
fn contiguous_focus_beats_scattered_heading_hits() {
    for query in ["Table 2", "Election Safety"] {
        let scattered = query.replace(' ', " unrelated ");
        let doc = format!(
            "## {scattered}\n\n{}\n\n## Result\n\n{query} is here.",
            scattered.repeat(50)
        );
        let text = focus_document(&doc, query, 64, true).0;
        assert!(text.contains(query), "{text}");
    }
}

#[test]
fn umbrella_sections_cue_includes_child_headings() {
    let cue = |a: usize, b: usize| {
        let md = format!(
            "## Intro\n\n{}\n\n## Reference\n\n### Detail\n\n{}",
            "a".repeat(a),
            "b".repeat(b)
        );
        format_sections_cue(&md, md.len(), Surface::CliFetch).unwrap()
    };
    for root in ["# Manual\n\n## Reference", "## Reference"] {
        for percent in [74, 75] {
            let prefix = format!("{root}\n\n### Detail\n\n");
            let subtree = format!("{prefix}{}", "b".repeat(160 * percent - prefix.len()));
            let suffix = "\n\n# Other\n\n## Intro\n\n### Outside\n\n";
            let md = format!(
                "{subtree}{suffix}{}",
                "a".repeat(16000 - subtree.len() - suffix.len())
            );
            let summary = format_sections_cue(&md, md.len(), Surface::CliFetch).unwrap();
            assert_eq!(summary.contains("Detail"), percent == 75, "{summary}");
            assert!(!summary.contains("Outside"));
        }
    }
    assert!(cue(1000, 12000).contains("Detail"));
    assert!(!cue(7000, 7000).contains("Detail"));
}

#[test]
fn nested_section_only_adds_page_context_for_pdf_documents() {
    let md = "## Page 1\n\n### Other\n\n## Page 2\n\nUnselected prose\n\n### Parent\n\n#### Types\n\nDetails\n\n### More\n\nNext";
    let select = |pdf| extract_section_with_redaction(md, "Types", pdf, false).content;
    assert_eq!(select(true), "## Page 2\n\n#### Types\n\nDetails");
    assert_eq!(select(false), "#### Types\n\nDetails");
    let (both, _, matches) =
        extract_sections(md, &["Types".into(), "More".into()], None, true, false);
    assert_eq!(
        both,
        "## Page 2\n\n#### Types\n\nDetails\n\n### More\n\nNext"
    );
    assert!(matches.iter().all(|m| m.matched && !m.truncated));
    assert!(extract_section_with_redaction(md, "Page 2", true, false)
        .content
        .contains("Unselected prose"));
}

#[test]
fn dotted_misses_do_not_fall_back_to_components() {
    let doc = "## Python version\n\nTT now 23 599 asyncio TaskGroup\n\n## Versions\n\n23.599.1";
    for query in [".python-version", "TT.now", "23.599", "asyncio.TaskGroup"] {
        for content in [doc, "Python version TT now 23 599 asyncio TaskGroup"] {
            let projection = apply_projection_or_slice(content, &o_focus(query, Some(32)));
            assert!(projection.warning.unwrap().contains("matched no sections"));
            assert!(projection.content.len() <= 32);
        }
    }
    assert!(focused_projection(doc, "TT.now version", 200, true).is_some());
}

#[test]
fn opening_definitions_and_single_atx_breadcrumbs_survive_compression() {
    for (heading, query, opening) in [
        (
            "## 2.1. Checkpointing",
            "Checkpointing",
            "A snapshot saves the current state.",
        ),
        (
            "## Task groups",
            "asyncio.TaskGroup",
            "class asyncio.TaskGroup()\n\nA group waits for all its tasks.",
        ),
        (
            "## Task groups",
            "asyncio.TaskGroup",
            "A group waits for all its tasks.\n\nclass asyncio.TaskGroup()",
        ),
    ] {
        let doc = format!(
            "{heading}\n\n{opening}\n\n{}",
            format!("{query} example. ").repeat(100)
        );
        let text = focus_document(&doc, query, 160, true).0;
        assert!(text.len() <= 160 && text.contains(opening), "{text}");
    }
    let doc = format!("## 2.1. Checkpointing\n\nA snapshot saves the current state. {}\n\n## Other information and further reading\n\nMore", "Details. ".repeat(100));
    let text = focus_document(&doc, "Checkpointing", 100, true).0;
    assert!(
        text.contains("A snapshot saves the current state.") && text.len() <= 100,
        "{text}"
    );
    let doc = "#### model\\_copy\n\n##### Parameters\n\nneedle\n\n#### model\\_dump\n\n##### Parameters\n\nother";
    for budget in [42, 256] {
        let text = focus_document(doc, "needle", budget, true).0;
        assert!(
            text.starts_with("##### model\\_copy > Parameters\n\nneedle"),
            "{text}"
        );
    }
}

#[test]
fn repeated_breadcrumbs_only_store_parent_indices() {
    let parent = "X".repeat(65536);
    let doc = format!("## {parent}\n\n{}", "### Options\n\nitem\n\n".repeat(10000));
    let (_, sections) = split_sections(&doc);
    let selection = FocusSelection::new(&sections, "", 0);
    assert_eq!(sections.len(), 10001);
    for metadata in &selection.metadata[1..] {
        assert_eq!(metadata.breadcrumb, Some(0usize));
        assert_eq!(
            metadata.heading_bytes,
            parent.len() + "###  > Options".len()
        );
    }
    let mut heading = String::new();
    selection.metadata[1].push_heading(&mut heading, &sections, 1);
    assert_eq!(heading, format!("### {parent} > Options"));
}

#[test]
fn atomic_spans_respect_source_boundaries() {
    assert_eq!(phrase_span("-23.599", Some("23.599")), None);
    assert_eq!(phrase_span("-23.599", Some("-23.599")), Some((0, 7)));
    assert_eq!(phrase_span("模型.版本.后缀", Some("模型.版本")), None);
    let text = r"前\_ test foo.bar\_baz.";
    let (a, b) = phrase_span(text, Some("foo.bar_baz")).unwrap();
    assert_eq!(&text[a..b], r"foo.bar\_baz");
    assert!(focused_projection(text, "foo.bar_baz", 128, true).is_some());
}

#[test]
fn opening_prose_does_not_displace_later_match() {
    for middle in ["\n\nUnrelated background for a long and uninteresting historical overview of the project.\n\n".to_owned()," Background.".repeat(80)] {
    let doc=format!("## Checkpointing\n\nA snapshot saves state.{middle} Checkpointing stores a snapshot.");
    let text=focus_document(&doc,"Checkpointing",128,true).0;
    assert!(text.len()<=128 && text.contains("A snapshot saves state.") && text.contains("Checkpointing stores a snapshot.") && !text.contains("Unrelated"),"{text}");
}
}

#[test]
fn atomic_identifier_misses_and_escaped_hits() {
    let noise = "## Overview\n\nWith cancel cause task group union by name model validate JSON";
    for q in [
        "union_by_name",
        "model_validate_json",
        "WithCancelCause",
        "TaskGroup",
    ] {
        assert!(focused_projection(noise, q, 512, true).is_none(), "{q}");
        let escaped = q.replace('_', r"\_");
        let doc = format!("{noise}\n\n## Definition\n\nUse {escaped} here.");
        for limit in [escaped.len(), 64, 512] {
            let text = focus_document(&doc, q, limit, true).0;
            assert!(
                text.len() <= limit && text.contains(&escaped) && !text.contains("## Overview"),
                "{text}"
            );
        }
    }
    assert!(focused_projection(noise, "TaskGroup cause", 512, true).is_some());
}

#[test]
fn visible_atomic_identifiers_and_multi_token_queries() {
    for q in ["TaskGroup", "union_by_name", "GitHub", "PostgreSQL"] {
        for delim in ["_", "*", "**"] {
            let text = format!("{delim}{q}{delim}");
            let (a, b) = phrase_span(&text, Some(q)).unwrap();
            assert_eq!(&text[a..b], q);
            assert!(focused_projection(&text, q, 128, true).is_some());
        }
    }
    for text in [
        "other_TaskGroup_suffix",
        "`_TaskGroup_`",
        "```\n_TaskGroup_\n```",
    ] {
        assert!(
            focused_projection(text, "TaskGroup", 512, true).is_none(),
            "{text}"
        );
    }
    assert_eq!(literal_span("_TaskGroup_", "TaskGroup"), None);
    assert_eq!(phrase_span("ÉTAT_UNI", Some("état_uni")), Some((0, 9)));
    assert_eq!(
        phrase_span("ß Straße_id", Some("STRASSE_ID")),
        Some((3, 13))
    );
    assert!(focused_projection("other_TaskGroup_suffix", "TaskGroup glob", 512, true).is_none());
    assert!(focused_projection("_TaskGroup_", "union_by_name TaskGroup", 512, true).is_some());
    for q in ["hive_partitioning union_by_name glob", "TaskGroup glob"] {
        assert!(focused_projection(
            "## CSV Loading\n\nUse the file's name or task group.",
            q,
            512,
            true
        )
        .is_none());
        assert!(focused_projection("## CSV Loading\n\nUse glob.", q, 512, true).is_some());
    }
}

#[test]
fn winning_hit_and_tail_precede_optional_heading() {
    for limit in 16..=24 {
        for final_hit in [false, true] {
            let tail = "Tail. ".repeat(50);
            let doc = if final_hit {
                format!("## Def\n\n{tail}\n\nTaskGroup")
            } else {
                format!("## Def\n\nTaskGroup\n\n{tail}")
            };
            let text = focus_document(&doc, "TaskGroup", limit, true).0;
            assert!(
                text.len() <= limit && text.contains("TaskGroup"),
                "{limit} {text}"
            );
            assert_eq!(text.ends_with("[...]"), !final_hit, "{limit} {text}");
        }
    }
}

#[test]
fn oversized_definition_and_winner_keep_first_sentence() {
    let doc = format!(
        "## Def\n\n**class TaskGroup**\n\nWait for children. {}\n\n{}\n\nTail.",
        "Details. ".repeat(80),
        "TaskGroup winner. ".repeat(80)
    );
    let text = focus_document(&doc, "TaskGroup", 120, true).0;
    assert!(
        text.len() <= 120
            && text.contains("**class TaskGroup**\n\nWait for children.")
            && text.contains("TaskGroup winner.")
            && text.ends_with("[...]"),
        "{text}"
    );
}

#[test]
fn sphinx_definition_and_omitted_tail_share_the_budget() {
    for signature in ["**class asyncio.TaskGroup**", "**asyncio.TaskGroup**()"] {
        let pair = format!("{signature}\n\nWait for all child tasks.");
        let doc = format!("## Task groups\n\nCreation API.\n\n{pair}\n\n{}\n\nasyncio.TaskGroup asyncio.TaskGroup winner.\n\n{}", "Middle. ".repeat(200),"End. ".repeat(200));
        let text = focus_document(&doc, "asyncio.TaskGroup", 180, true).0;
        assert!(
            text.len() <= 180
                && text.contains(&pair)
                && text.contains("winner.")
                && text.ends_with("[...]"),
            "{text}"
        );
        let long = doc
            .replace("Creation API.", "Creation API.\n\nMore context.")
            .replace(
                "child tasks.",
                &format!("child tasks. {}", "Long explanation. ".repeat(80)),
            );
        let text = focus_document(&long, "asyncio.TaskGroup", 180, true).0;
        assert!(
            text.contains(&pair) && text.contains("winner.") && text.ends_with("[...]"),
            "{text}"
        );
        for limit in 1..180 {
            let text = focus_document(&doc, "asyncio.TaskGroup", limit, true).0;
            assert!(text.len() <= limit, "{limit} {text}");
        }
    }
}

#[test]
fn cue_counts_filtered_headings_and_collapsed_labels_show_parents() {
    let doc = format!(
        "# Manual\n\n## One\n\n### Options\n\n{}\n\n## Two\n\n### Options\n\n{}",
        "a".repeat(7000),
        "b".repeat(7000)
    );
    let cue = format_sections_cue(&doc, doc.len(), Surface::CliFetch).unwrap();
    assert!(
        cue.contains("5 headings") && cue.contains("(+1 more)"),
        "{cue}"
    );
    let text = focus_document(
        &format!("## Selected\n\nneedle\n\n{doc}"),
        "needle",
        2000,
        true,
    )
    .0;
    let (_, labels) = text.split_once(COLLAPSED_PREFIX).unwrap();
    assert!(
        labels.contains("One > Options") && labels.contains("Two > Options"),
        "{labels}"
    );
}

#[test]
fn multi_identifier_focus_preserves_code_windows_and_excerpt_context() {
    let filler = "// filler comment line for padding beyond focus budget\n".repeat(25);
    let source = format!(
    "# stretch.h\n\n```c\n{filler}void presetDefault(int nChannels) {{\n    configure(nChannels, 5760);\n}}\nvoid presetCheaper(int nChannels) {{\n    configure(nChannels, 4800);\n}}\n{filler}```\n"
);
    let (focused, truncated) = focus_document(&source, "presetDefault presetCheaper", 1600, true);
    assert!(
        truncated
            && focused.contains("void presetDefault(int nChannels)")
            && focused.contains("configure(nChannels, 5760);")
            && focused.contains("void presetCheaper(int nChannels)")
            && focused.contains("configure(nChannels, 4800);")
            && open_fence_at(&focused, focused.len()).is_none(),
        "{focused}"
    );

    // Tight budget falling back to matching_excerpt keeps full matching line, not just bare identifier.
    let (tight, _) = focus_document(&source, "presetDefault presetCheaper", 95, true);
    assert!(
        tight.len() <= 95
            && tight.contains("void presetDefault(")
            && open_fence_at(&tight, tight.len()).is_none(),
        "{tight}"
    );

    // Prose multi-identifier excerpt preserves leading context rather than chopping at the hit.
    let prose = format!(
        "## API\n\n{} Call presetDefault(2) before presetCheaper(2) for low latency. {}",
        "Background prose sentence. ".repeat(15),
        "Trailing prose sentence. ".repeat(15)
    );
    let (prose_excerpt, _) = focus_document(&prose, "presetDefault presetCheaper", 160, true);
    assert!(
        prose_excerpt.len() <= 160
            && prose_excerpt.contains("Call presetDefault(2) before presetCheaper(2)"),
        "{prose_excerpt}"
    );

    // Inverse false-positive check: substring-embedded identifiers must not match.
    let embedded = format!("# noise.h\n\n```c\n{filler}int other_presetDefault_suffix = 1;\n```\n");
    assert!(
        focused_projection(&embedded, "presetDefault presetCheaper", 900, true).is_none(),
        "compound identifier must not match bounded multi-identifier query"
    );
}

#[test]
fn outline_indices_round_trip_duplicates_and_literal_numeric_titles() {
    let md = "# Guide\n\n## Errors\n\nFirst\n\n## Errors\n\nSecond\n\n## 3\n\nLiteral";
    let outline = extract_outline(md);
    assert!(outline.content.contains("[#03]"), "{}", outline.content);
    let select = |selector| extract_section_with_redaction(md, selector, false, false).content;
    assert!(select("#3").contains("Literal"));
    let second = select("#03");
    assert!(second.contains("Second") && !second.contains("First"));
}

#[test]
fn title_only_retry_requires_one_public_child_and_never_asserts_an_answer() {
    let opts = o_focus("warranty duration exclusions", Some(400));
    let md = "# Product warranty\n\n## 2\n\nDelivery takes three days.";
    let doc = finish_plain(md, &opts, false);
    assert_eq!(doc.focus_outcome, Some(FocusOutcome::Ranked));
    assert_eq!(doc.focus_section.as_deref(), Some("#02"), "{doc:?}");
    assert!(doc.warning.as_deref().unwrap().contains("--section '#02'"));
    assert!(!doc.content.contains("three days"));
    assert!(extract_section_with_redaction(md, "#02", false, false)
        .content
        .contains("Delivery takes three days."));
    let auth = finish_plain(md, &opts, true);
    assert!(auth.focus_section.is_none() && auth.warning.is_none());
    let incomplete = ExtractedDocumentDraft::from(ExtractedDocument::plain(None, md.into(), false))
        .finish(
            &opts,
            &ProjectionContext {
                acquisition_complete: false,
                ..Default::default()
            },
        );
    assert!(incomplete.focus_section.is_none());
    for text in [
        "# Product warranty\n\n## Terms\n\nThirty days.\n\n## Shipping\n\nNext day.",
        "# Product warranty\n\nA claim requires proof.\n\n## Terms\n\nThirty days.",
        "# Product warranty\n\n## Terms\n\nWarranty duration is 24 months.",
        "# Product warranty\n\n# Contact\n\nNext day.",
        "# Product warranty\n\n<!-- Collapsed sections: invented -->",
    ] {
        let other = finish_plain(text, &opts, false);
        assert!(other.focus_section.is_none(), "{other:?}");
    }
}

#[test]
fn focus_section_requires_one_known_omission_and_one_unambiguous_heading() {
    let annotate = |source: &str, query: &str, complete, authenticated| {
        let mut doc = ExtractedDocument::plain(None, "# Guide".into(), true);
        let opts = o_focus(query, None);
        annotate_with_whole_doc(&mut doc, &opts, authenticated, Some(source), complete, true);
        assert_eq!(doc.focus_outcome, Some(FocusOutcome::MissingLiteral));
        doc
    };
    let source = "# Guide\n\n## close_queue()\n\nRule\n\n## 2\n\nOther";
    let doc = annotate(source, "close_queue", true, false);
    let selector = doc.focus_section.as_deref().unwrap();
    assert_eq!(selector, "#02");
    assert!(doc.warning.as_ref().unwrap().contains("--section '#02'"));
    let result = extract_section_with_redaction(source, selector, false, false);
    assert!(result.content.contains("Rule") && !result.content.contains("Other"));
    let incomplete = annotate(source, "close_queue", false, false);
    assert!(incomplete.focus_section.is_none());
    assert!(!incomplete.warning.unwrap().contains("#02"));
    assert_eq!(
        annotate(source, "close_queue missing_api", true, false)
            .focus_section
            .as_deref(),
        Some("#02")
    );
    for (md, query, complete, auth) in [
        (source, "close_queue", false, false),
        (source, "close_queue", true, true),
        (source, "missing_api", true, false),
        ("# Guide\n\nUse close_queue().", "close_queue", true, false),
        (
            "# close_queue\n\n## close_queue",
            "close_queue",
            true,
            false,
        ),
        (
            "# close_queue\n\n## open_queue",
            "open_queue close_queue",
            true,
            false,
        ),
    ] {
        assert!(
            annotate(md, query, complete, auth).focus_section.is_none(),
            "{md}"
        );
    }
}

#[test]
fn collapsed_headings_are_not_literal_evidence() {
    let mut doc = ExtractedDocument::plain(
        None,
        format!("Sample\n\n{COLLAPSED_PREFIX}secret_key{COLLAPSED_SUFFIX}"),
        false,
    );
    annotate(&mut doc, &o_focus("Sample secret_key", None), false);
    assert_eq!(doc.focus_outcome, Some(FocusOutcome::MissingLiteral));
}

#[test]
fn date_ranking_preserves_spelling_locations_and_calendar_precision() {
    let text = "Résumé 1 April 2025 — fees";
    let mut hits = vec![];
    for_each_term_span(text, |start, end, key| {
        if key == "2025-04-01" || key == "fees" {
            hits.push(&text[start..end]);
        }
    });
    assert_eq!(hits, ["1 April 2025", "fees"]);
    assert_eq!(tokenize_query_terms("April 1, 2025"), ["2025-04-01"]);
    assert!(literal_span(text, "2025-04-01").is_none());
}

#[test]
fn whole_document_literal_verification_distinguishes_absent_vs_elsewhere() {
    let filler =
        "Routine operational telemetry note explaining buffer tuning and keepalive heartbeats. "
            .repeat(12);
    let full_md = format!(
    "# Mutex Guide\n\n## Overview\n\nMutex locking via into_inner coordinates shared state across worker threads. {filler}\n\n## Recovery\n\nCall clear_poison after handling a panicked guard.\n"
);

    // 1. Literal absent from the entire extracted document.
    let opts_absent = o_focus("Mutex nonexistent_method", Some(256));
    let doc_absent = finish_plain(&full_md, &opts_absent, false);
    assert_eq!(doc_absent.focus_outcome, Some(FocusOutcome::MissingLiteral));
    let warn_absent = doc_absent.warning.as_deref().unwrap();
    assert!(
        warn_absent.contains("absent from entire extracted document")
            && warn_absent.contains("nonexistent_method")
            && warn_absent.contains("Verify before citing"),
        "{warn_absent}"
    );
    assert!(!warn_absent.contains("present elsewhere"), "{warn_absent}");

    // 2. Literal missing from excerpt because of tight budget, but present elsewhere in document.
    let opts_elsewhere = o_focus("Mutex into_inner clear_poison", Some(140));
    let doc_elsewhere = finish_plain(&full_md, &opts_elsewhere, false);
    assert_eq!(
        doc_elsewhere.focus_outcome,
        Some(FocusOutcome::MissingLiteral)
    );
    let warn_elsewhere = doc_elsewhere.warning.as_deref().unwrap();
    assert!(
        warn_elsewhere.contains("missing from excerpt")
            && warn_elsewhere.contains("present elsewhere in extracted document")
            && warn_elsewhere.contains("clear_poison")
            && warn_elsewhere.contains("Verify before citing")
            && warn_elsewhere.contains("--outline"),
        "{warn_elsewhere}"
    );

    // 3. Mixed query: one literal absent from entire document, one present elsewhere outside excerpt.
    let opts_mixed = o_focus(
        "Mutex into_inner nonexistent_method clear_poison",
        Some(140),
    );
    let doc_mixed = finish_plain(&full_md, &opts_mixed, false);
    assert_eq!(doc_mixed.focus_outcome, Some(FocusOutcome::MissingLiteral));
    let warn_mixed = doc_mixed.warning.as_deref().unwrap();
    assert!(
    warn_mixed.contains("absent from entire extracted document: [\"nonexistent_method\"]")
        && warn_mixed.contains("missing from excerpt (present elsewhere in extracted document): [\"clear_poison\"]"),
    "{warn_mixed}"
);

    // Authenticated redaction hides literals in both absent and mixed warnings.
    let doc_mixed_auth = finish_plain(&full_md, &opts_mixed, true);
    let warn_mixed_auth = doc_mixed_auth.warning.as_deref().unwrap();
    assert!(
        !warn_mixed_auth.contains("nonexistent_method")
            && !warn_mixed_auth.contains("clear_poison"),
        "{warn_mixed_auth}"
    );

    // 4. Pre-truncated document never claims whole-document absence.
    let doc_partial = ExtractedDocumentDraft::from(ExtractedDocument::plain(None, full_md, true))
        .finish(&opts_absent, &ProjectionContext::default());
    assert_eq!(
        doc_partial.focus_outcome,
        Some(FocusOutcome::MissingLiteral)
    );
    let warn_partial = doc_partial.warning.as_deref().unwrap();
    assert!(
        warn_partial.contains("focus literal missing from excerpt")
            && !warn_partial.contains("entire extracted document"),
        "{warn_partial}"
    );
}

#[test]
fn quoted_and_exact_phrase_focus_prunes_background_sections_and_long_unmatched_intro() {
    let lead = format!(
        "Claude is a family of models initially released in March 2023. {}",
        "Background overview text about the broader product family. ".repeat(10)
    );
    let doc = format!(
    "# Claude (language model)\n\n{lead}\n\n\
     ## Claude 1\n\nClaude 1 launched in March 2023 with general code assistance.\n\n\
     ## Claude Code\n\nClaude Code is a command-line coding agent.\n\n\
     ### Release history\n\nPreview launched February 2025; general availability followed in May 2025 for code workflows.\n\n\
     ## Benchmarks\n\nClaude scores well on code benchmarks."
);
    let (focused, truncated) = focused_projection(&doc, "Claude Code", 16_000, true).unwrap();
    assert!(!truncated, "{focused}");
    assert!(focused.starts_with("# Claude (language model)\n\n## Claude Code"));
    assert!(focused.contains("February 2025") && focused.contains("May 2025"));
    assert!(
        !focused.contains("March 2023") && !focused.contains("## Benchmarks"),
        "{focused}"
    );
    assert!(focused.contains("Collapsed sections: Claude 1 | Benchmarks"));

    let wal = format!(
    "# SQLite WAL\n\n{}\n\n\
     ## Checkpointing\n\nSQLite WAL checkpoints move frames back into the database.\n\n\
     ## Read-Only Databases\n\nSQLite WAL supports read-only media via the immutable query parameter.\n\n\
     ## Concurrency\n\nSQLite WAL allows concurrent readers and one writer.",
    "General WAL architecture introduction. ".repeat(15)
);
    let (quoted, _) = focused_projection(
        &wal,
        r#"SQLite WAL "immutable query parameter""#,
        16_000,
        true,
    )
    .unwrap();
    assert!(
        quoted.contains("## Read-Only Databases")
            && quoted.contains("immutable query parameter")
            && !quoted.contains("## Checkpointing")
            && !quoted.contains("## Concurrency"),
        "{quoted}"
    );
}

#[test]
fn short_anchor_queries_suppress_sibling_noise_while_preserving_missing_literal_fallback() {
    let doc = "# Struct Mutex\n\n\
    ## fn lock\n\nMutex lock returns a poison error if panicked.\n\n\
    ## fn try_lock\n\nMutex try_lock fails if poisoned.\n\n\
    ## fn clear_poison\n\nMutex clear_poison clears the poisoned state since 1.77.0.";
    let (present, truncated) =
        focused_projection(doc, "Mutex poison clear_poison", 16_000, true).unwrap();
    assert!(!truncated, "{present}");
    assert!(
        present.contains("## fn clear_poison")
            && !present.contains("## fn lock")
            && !present.contains("## fn try_lock"),
        "{present}"
    );

    // Inverse check: when the anchor is absent, BM25 still returns matching context so
    // `annotate()` can emit `MissingLiteral` rather than falling back to `NoMatch`.
    let (absent, _) = focused_projection(doc, "Mutex poison repair_panic", 16_000, true).unwrap();
    assert!(absent.contains("poison"), "{absent}");
}

#[test]
fn bm25_tail_pruning_drops_redundant_tails_but_keeps_new_term_coverage() {
    let filler = "unrelated context sentence here. ".repeat(60);
    let doc = format!(
        "## Primary\n\nsparse slots sparse slots sparse slots sparse slots.\n\n\
     ## Second Facet\n\n{filler}callback preserves indices.\n\n\
     ## Weak Noise\n\n{filler}sparse once in passing."
    );
    let (focused, _) =
        focused_projection(&doc, "sparse slots callback indices", 16_000, true).unwrap();
    assert!(
        focused.contains("## Primary") && focused.contains("## Second Facet"),
        "secondary section covering new query terms must survive tail pruning:\n{focused}"
    );
    assert!(
        !focused.contains("## Weak Noise"),
        "redundant weak single-term tail should be collapsed:\n{focused}"
    );
}

#[test]
fn focus_cost_keeps_explicit_anchors_ahead_of_compact_distractors() {
    let doc = format!(
        "# Formats\n\n## Record grammar\n\n~~~bnf\nrecord = name\n~~~\n\n\
     ## Decoder\n\nUse decode_record for the extended record grammar.\n\n{}",
        "The next paragraph describes older files. ".repeat(60),
    );
    for query in [
        "decode_record",
        "extended record grammar",
        r#"Which record grammar uses "extended record"?"#,
    ] {
        let (out, _) = focused_projection(&doc, query, 160, true).unwrap();
        assert!(out.len() <= 160);
        assert!(out.contains("Use decode_record"), "{query}: {out}");
        assert!(!out.contains("record = name"), "{query}: {out}");
    }
}

#[test]
fn focus_grammar_requires_a_matching_closed_fence() {
    let terms = scoring_terms("grammar");
    for body in [
        "~~~text\n```abnf\nword = digit\n```\n~~~",
        "```bnf\nword = digit",
        "```ebnf-example\nword = digit\n```",
    ] {
        assert_eq!(grammar_start(body, &terms), None, "{body}");
    }
    let body = "```bnf\nold\n```\n\n~~~EBNF\nnew\n~~~";
    assert_eq!(grammar_start(body, &terms), Some(0));
    assert_eq!(grammar_start(body, &scoring_terms("syntax")), Some(0));
    assert_eq!(grammar_start(body, &scoring_terms("encoding")), None);
    assert_eq!(
        grammar_start(body, &scoring_terms("ebnf")),
        body.find("~~~")
    );
    assert_eq!(grammar_start(body, &scoring_terms("abnf")), None);
}

#[test]
fn qualifiers_are_reserved_together_only_if_the_entire_group_fits() {
    let source = "# Guide\n\nBackground.\n\nFor members only:\n\nGuests may export reports.\n\nExcept when locked.\n\nMore on reports and guests and their other options.";
    let query = "Can guests export reports?";
    let render = |text: &str, n| {
        focused_projection_with_source(text, query, n, true, false)
            .unwrap()
            .0
    };
    let tight = render(source, 94);
    assert!(
        tight.contains("For members only:\n\nGuests may export reports.\n\nExcept when locked."),
        "{tight}"
    );
    for cap in [44, 58, 69] {
        let result = render(source, cap);
        assert!(
            result.len() <= cap && result.contains("Guests may export reports."),
            "{cap}: {result}"
        );
    }
    let other = source
        .replace("For members only:", "A new approach:")
        .replace("Except when locked.", "Usually in spring.");
    let result = render(&other, 94);
    assert!(
        !result.contains("A new approach") && !result.contains("Usually in spring"),
        "{result}"
    );
}

#[test]
fn answer_aware_ranking_respects_independent_version_constraints() {
    let question = "When do reserved rooms expire and what changed under v6.2?";
    let current = "## Changes under v6.2\n\nNew bookings can use a sponsor.";
    let rule = "Reserved rooms expire after 14 days.";
    let read = |prefix: &str, query: &str| {
        let doc = format!("# Rooms\n\n{prefix}\n\n{rule}\n\n{current}");
        let (text, _) = focused_projection(&doc, query, 800, true).unwrap();
        assert!(text.contains(current), "{text}");
        text.contains(rule)
    };
    let nested = format!("# Reserved rooms\n\n## Guidelines\n\n### Expiry\n\n{rule}\n\n#{current}");
    let (text, _) = focused_projection(&nested, question, 800, true).unwrap();
    assert!(
        text.starts_with("# Reserved rooms\n\n## Guidelines")
            && text.contains(current)
            && text.contains(rule),
        "{text}"
    );
    assert!(read("## Expiry", question));
    assert!(read(
        "## Expiry",
        "What changed under v6.2 and when do reserved rooms expire?"
    ));
    assert!(!read("## Expiry v6.1", question));
    assert!(!read("## Expiry\n\nEdition v6.1", question));
    assert!(!read("## Historical\n\n### Expiry", question));
    assert!(!read(
        "## Expiry",
        "When do reserved rooms expire under v6.2?"
    ));
    assert!(!read(
        "## Expiry",
        r#"When do reserved rooms expire and what changed under "v6.2"?"#
    ));
}

#[test]
fn answer_aware_ranking_preserves_each_requested_clause_and_direct_answers() {
    let question = "When do reserved rooms expire and how can I appeal?";
    let prompt = "How do reserved rooms expire and how can I appeal?";
    let lead = "A confirmed reservation remains on the calendar. ".repeat(9);
    let rule = "Reserved rooms expire after 14 days.";
    let caveat = "Except for rooms reserved by apprentices.";
    let appeal = "Send a signed appeal to the steward.";
    let doc = format!("# Reserved rooms\n\n## Help\n\n{prompt}\n\n## Expiry\n\n{lead}\n\n{rule}\n\n{caveat}\n\n## Appeals\n\n{appeal}");
    for query in [
        question,
        "How can I appeal and when do reserved rooms expire?",
        "WHEN DO RESERVED ROOMS EXPIRE AND HOW CAN I APPEAL",
        "How can I appeal and when do reserved rooms expire.",
    ] {
        let (text, truncated) = focused_projection(&doc, query, 800, true).unwrap();
        assert!(!truncated && text.len() <= 800, "{text}");
        for fact in [rule, caveat, appeal] {
            assert!(text.contains(fact), "{text}");
        }
    }
    let literal = format!(r#""{prompt}""#);
    assert!(focused_projection(&doc, &literal, 800, true)
        .unwrap()
        .0
        .contains(prompt));
    for separator in [" ", "\n\n"] {
        let inline = format!("# Rooms\n\n## Help\n\n{prompt}{separator}Staff hosts need no renewal.\n\n## Policy\n\n{rule}");
        let (text, _) = focused_projection(&inline, question, 800, true).unwrap();
        assert!(text.contains("Staff hosts need no renewal."), "{text}");
    }
    let unanswered = format!("## Questions\n\n{prompt}\n\n## Other\n\nUnrelated text.");
    assert!(focused_projection(&unanswered, question, 800, true)
        .unwrap()
        .0
        .contains(prompt));
}

#[test]
fn question_echo_defers_to_rules_and_their_own_exception_subtrees() {
    let question = "How long do invitation links last?";
    let intro = format!("# Invitation links\n\n## Help desk\n\n{question} See below.");
    let rule = "## Validity\n\nInvitation links expire after 21 days.";
    let rest = "## Parking\n\n### Exceptions\n\nNo permit needed.";
    for heading in ["Exceptions:", "Exemption", "Exceptions for alumni"] {
        let doc = format!("{intro}\n\n{rule}\n\n### History\n\nRevised in May.\n\n### {heading}\n\n#### Guests\n\nAlumni are exempt.\n\n### Exemptions\n\nStaff are exempt.\n\n{rest}");
        for q in [question, question.trim_end_matches('?')] {
            let (answer, _) = focused_projection(&doc, q, 800, true).unwrap();
            let text = answer.split(COLLAPSED_PREFIX).next().unwrap();
            for expected in ["21 days.", "Alumni are exempt.", "Staff are exempt."] {
                assert!(text.contains(expected), "{q}: {text}");
            }
            assert!(!text.contains("No permit needed."), "{text}");
        }
    }
    let doc = format!("{intro}\n\n{rule}\n\n### Exceptions\n\nAlumni are exempt.");
    let (answer, _) = focused_projection(&doc, question, 128, true).unwrap();
    assert!(
        answer.contains("21 days.") && answer.contains("Alumni are exempt."),
        "{answer}"
    );
    for echo in [
        format!("## {question}"),
        format!("## {question}\n\nConsult the terms below."),
        format!("## FAQ\n\n**{question}** See below."),
        format!("## FAQ\n\n{question} [See below](#expiry)."),
    ] {
        let doc = format!(
            "# Invitation links\n\n{echo}\n\n{rule}\n\n### Exceptions\n\nAlumni are exempt."
        );
        let (answer, _) = focused_projection(&doc, question, 128, true).unwrap();
        assert!(
            answer.contains("21 days.") && answer.contains("Alumni are exempt."),
            "{answer}"
        );
    }
    for next in [
        "See below.",
        "[See below](#expiry).",
        "See the policy below.",
        "They last 48 hours for guests.",
    ] {
        let doc = format!("# Invitation links\n\n## Help desk\n\n{question}\n\n{next}\n\n{rule}\n\n### Exceptions\n\nAlumni are exempt.");
        let (answer, _) = focused_projection(&doc, question, 800, true).unwrap();
        if next.starts_with("They") {
            assert!(answer.contains(next), "{answer}");
        } else {
            assert!(
                answer.contains("21 days.") && answer.contains("Alumni are exempt."),
                "{answer}"
            );
        }
    }
    for prefix in ["", "Q: ", "**Q:** ", "Question: ", "1. ", "- "] {
        let question_block = format!("## FAQ\n\n{prefix}{question}");
        let doc = format!("# Invitation links\n\n{question_block}\n\n{rule}\n\n### Special cases\n\nAlumni are exempt.");
        let (answer, _) = focused_projection(&doc, question, 128, true).unwrap();
        assert!(
            answer.contains("21 days.") && answer.contains("Alumni are exempt."),
            "{answer}"
        );
        let answered = format!("{question_block} A: They last 48 hours for guests.\n\n## Other\n\nOld invitation links.");
        let (answer, _) = focused_projection(&answered, question, 800, true).unwrap();
        assert!(answer.contains("48 hours for guests."), "{answer}");
    }
}

#[test]
fn focus_keeps_a_matching_procedure_with_its_low_overlap_exception() {
    let doc = format!(
        "# Record encoding\n\n~~~EBNF\nrecord = size, bytes\n~~~\n\n\
     1. Decode the record.\n\n   Reject a negative length.\n\n   Check the checksum.\n\n\
     2. Continue.\n\n{}",
        "Each record uses the same encoding. ".repeat(50),
    );
    let (out, _) = focused_projection(
        &doc,
        "How do I decode a record? Give its grammar.",
        190,
        true,
    )
    .unwrap();
    assert!(out.len() <= 190);
    assert!(out.contains("~~~EBNF\nrecord = size, bytes\n~~~"), "{out}");
    assert!(out.contains("Reject a negative length."), "{out}");
    assert!(out.contains("Check the checksum."), "{out}");
}

#[test]
fn focus_stopwords_and_light_stemming_lift_natural_questions_without_corrupting_literals() {
    // 1. Stopwords in natural-language questions must not let filler sections beat content matches.
    let doc = "# API Reference\n\n\
    ## Filler Section\n\n\
    Let the caller pass a value and give how it runs when invoked.\n\n\
    ## Recovery\n\n\
    ### Errors\n\n\
    If another worker panicked while holding the lock, an error is returned.\n\n\
    ## Unrelated\n\n\
    Status updates focus on class layouts and cached entries.";
    let (focused, _) = focused_projection(
        doc,
        "Which method handles a panic and let me inspect the error condition?",
        260,
        true,
    )
    .unwrap();
    assert!(
        focused.contains("### Errors") && focused.contains("panicked"),
        "inflected panic/error section should outrank stopword-dense filler:\n{focused}"
    );
    assert!(
        !focused.contains("## Filler Section"),
        "stopword filler must not crowd out the real match:\n{focused}"
    );

    // 2. Stemmer handles common English inflections while preserving -us/-ss/-is and identifiers.
    assert_eq!(light_stem("panicked").into_cow(), "panic");
    assert_eq!(light_stem("panicking").into_cow(), "panic");
    assert_eq!(light_stem("errors").into_cow(), "error");
    assert_eq!(light_stem("entries").into_cow(), "entry");
    assert_eq!(light_stem("dropped").into_cow(), "drop");
    assert_eq!(light_stem("calling").into_cow(), "call");
    assert_eq!(light_stem("matches").into_cow(), "match");
    assert_eq!(light_stem("status").into_cow(), "status");
    assert_eq!(light_stem("focus").into_cow(), "focus");
    assert_eq!(light_stem("class").into_cow(), "class");
    assert_eq!(light_stem("clear_poison").into_cow(), "clear_poison");
    assert_eq!(light_stem("v2.4").into_cow(), "v2.4");

    // 3. Inverse guards: all-stopword queries keep their terms, and quoted stopwords survive.
    assert_eq!(scoring_terms("to be or not to be").len(), 6);
    assert!(scoring_terms(r#"check "to be" status"#).contains(&String::from("to")));
    assert!(!scoring_terms("check the status").contains(&String::from("the")));
}

#[test]
fn whole_document_find_absence_single_expand_multi_and_incomplete_honesty() {
    let md = "# Struct Mutex\n\n\
    ## Overview\n\n\
    Mutex protects shared data across threads. See [docs](https://example.com/repair_panic).\n\n\
    ## Recovery\n\n\
    #### pub fn [clear\\_poison](#method.clear_poison)(&self)\n\n\
    Clears the poisoned state since 1.77.0.\n\n\
    ## Caveats\n\n\
    Always guard panics carefully; clear_poison resets the flag on recovery.";

    // 1. Complete 0-match absence check: ignores hidden link URL, no all_terms fallback, tiny output.
    let absent = md_find(md, "repair_panic", None);
    assert_eq!(absent.result.total_matches, 0);
    assert!(absent.result.complete);
    assert!(absent.result.certified_absent);
    assert!(!absent.result.expanded);
    assert!(absent.result.matches.is_empty());
    assert!(!absent.truncated);
    assert_eq!(
        absent.content,
        "No matches for \"repair_panic\" (certified absent across complete clean document)."
    );

    // No all_terms fallback: "Mutex" and "1.77.0" both appear, but not as an exact phrase.
    let no_fallback = md_find(md, "Mutex 1.77.0", None);
    assert_eq!(no_fallback.result.total_matches, 0);
    assert!(no_fallback.result.certified_absent);

    // 2. Incomplete 0-match check: refuses to certify absence.
    let incomplete = apply_find(md, "repair_panic", ExtractionScope::Clean, true, None, true);
    assert_eq!(incomplete.result.total_matches, 0);
    assert!(!incomplete.result.complete);
    assert!(!incomplete.result.certified_absent);
    assert_eq!(
        incomplete.content,
        "No matches for \"repair_panic\" (document incomplete; absence not certified)."
    );

    // 3. Single match auto-expands enclosing section cleanly.
    let single = md_find(md, "1.77.0", None);
    assert_eq!(single.result.total_matches, 1);
    assert!(single.result.expanded);
    assert!(!single.truncated);
    assert!(!single.result.certified_absent);
    assert_eq!(single.result.matches.len(), 1);
    assert!(
        single
            .content
            .contains("Clears the poisoned state since 1.77.0.")
            && !single.content.contains("## Overview")
            && !single.content.contains("## Caveats"),
        "{}",
        single.content
    );

    // 4. Single match inside a section larger than max_bytes trims cleanly and keeps match visible.
    let big_section = format!(
        "## Large Section\n\n{}\n\nTarget needle_token appears deep inside.\n\n{}",
        "Filler prose line for padding.\n".repeat(120),
        "Trailing text line.\n".repeat(40),
    );
    let bounded_single = md_find(&big_section, "NEEDLE_TOKEN", Some(512));
    assert_eq!(bounded_single.result.total_matches, 1);
    assert!(bounded_single.truncated);
    assert!(!bounded_single.result.expanded);
    assert!(
        bounded_single.content.len() <= 512,
        "{}",
        bounded_single.content.len()
    );
    assert!(
        bounded_single.content.contains("needle_token"),
        "{}",
        bounded_single.content
    );

    // 5. Markdown-escaped identifier `clear\_poison` matches once per visible occurrence (not twice via link dest).
    let multi = md_find(md, "CLEAR_POISON", None);
    assert_eq!(multi.result.total_matches, 2);
    assert!(multi.result.expanded);
    assert!(!multi.truncated);
    assert!(
        multi.content.contains("clear\\_poison")
            && multi.content.contains("## Caveats")
            && !multi.content.contains("## Overview"),
        "{}",
        multi.content
    );

    // 6. Many matches exceeding budget drop to deduplicated section-anchored snippets with exact count.
    let mut many = String::from("# Big Manual\n\n");
    for i in 1..=25 {
        many.push_str(&format!(
            "## Section {i}\n\n{}Match target_phrase in section {i}.\n\n",
            "Long background paragraph to exceed section expansion budget. ".repeat(12)
        ));
    }
    let snippets = md_find(&many, "target_phrase", Some(600));
    assert_eq!(snippets.result.total_matches, 25);
    assert!(!snippets.result.expanded);
    assert!(snippets.truncated);
    assert!(snippets.content.len() <= 600, "{}", snippets.content.len());
    assert!(
        snippets
            .content
            .starts_with("Found 25 matches for \"target_phrase\" across 25 section(s):"),
        "{}",
        snippets.content
    );
    assert!(!snippets.result.matches.is_empty());
    assert_eq!(
        snippets.result.matches[0].section.as_deref(),
        Some("Section 1")
    );
}

#[test]
fn find_single_match_fence_opener_and_trailing_unclosed_fence_never_panic_or_leak() {
    // C1 reproducer: hit lands inside a Markdown fence opener line (`~~~rust extra`).
    let doc = format!(
        "{}\n\n~~~rust extra\n{}\n~~~",
        "a".repeat(200),
        "b".repeat(200)
    );
    for budget in [12, 24, 48, 64, 96, 128] {
        let out = md_find(&doc, "rust", Some(budget));
        assert_eq!(out.result.total_matches, 1);
        assert!(
            out.content.len() <= budget,
            "budget={budget}: len={}",
            out.content.len()
        );
        assert!(
            open_fence_at(&out.content, out.content.len()).is_none(),
            "budget={budget}: unclosed fence in {:?}",
            out.content
        );
    }

    // Astra M4 / Opus L1: window ends after a subsequent opening fence without reaching its closer.
    let trailing_fence = format!(
        "{}\n\nTarget marker_before_fence appears here.\n\n~~~python\n{}\n~~~",
        "Intro prose line.\n".repeat(30),
        "print('code line')\n".repeat(40),
    );
    for budget in [80, 120, 160, 220] {
        let out = md_find(&trailing_fence, "marker_before_fence", Some(budget));
        assert_eq!(out.result.total_matches, 1);
        assert!(
            out.content.len() <= budget,
            "budget={budget}: {}",
            out.content
        );
        assert!(
            out.content.contains("marker_before_fence"),
            "budget={budget}: {}",
            out.content
        );
        assert!(
            open_fence_at(&out.content, out.content.len()).is_none(),
            "budget={budget}: unclosed fence in {:?}",
            out.content
        );
    }
}

#[test]
fn find_markdown_unescaping_visible_emphasis_code_spans_and_raw_targets() {
    // Escaped paths, preprocessor `#` lines, inline emphasis, and inline code spans all match!
    let md = "# Config\n\n\
    Path: /etc/my\\_app/config\\_file.toml\n\n\
    Macro: \\#define MAX\\_SIZE 1024\n\n\
    Read the **important** note and *subtle* detail and __bold__ word and _italic_ cue.\n\n\
    Run `cargo` build on `my_var` and `` `quoted` ``.\n\n\
    Identifiers my_app and clear_poison keep underscores intact.\n\n\
    Link: [API Guide](https://docs.example.org/v2/my_endpoint) and [Local](/var/log/app.log).\n";

    for query in [
        "/etc/my_app/config_file.toml",
        "#define MAX_SIZE",
        "important note",
        "subtle detail",
        "bold word",
        "italic cue",
        "cargo build",
        "my_var",
        "my_app and clear_poison",
        "https://docs.example.org/v2/my_endpoint",
        "/var/log/app.log",
    ] {
        let out = md_find(md, query, None);
        assert_eq!(
            out.result.total_matches, 1,
            "query={query:?} got {}",
            out.result.total_matches
        );
    }

    // Hidden link destination still does NOT match ordinary non-URL identifier queries.
    let hidden = md_find(md, "my_endpoint", None);
    assert_eq!(hidden.result.total_matches, 0);
    assert!(hidden.result.certified_absent);

    // URL query appearing in BOTH visible text and raw text deduplicates to 1 match.
    let url_md = "Visit https://example.com/status today.";
    let url_out = md_find(url_md, "https://example.com/status", None);
    assert_eq!(url_out.result.total_matches, 1);

    // End-to-end HTML rendering for escaped path, strong, and code tags.
    let url = url::Url::parse("https://example.org/docs").unwrap();
    let html = r#"<html><body><main>
    <p>/etc/my_app/config_file.toml</p>
    <p>#define MAX_SIZE 64</p>
    <p><strong>important</strong> note</p>
    <p>Run <code>cargo</code> build</p>
</main></body></html>"#;
    for q in [
        "/etc/my_app/config_file.toml",
        "#define MAX_SIZE",
        "important note",
        "cargo build",
    ] {
        let doc = pd(html, &url, "text/html", &o_find(q, None));
        assert_eq!(
            doc.find_result.as_ref().unwrap().total_matches,
            1,
            "html query={q:?} content={:?}",
            doc.content
        );
    }
}

#[test]
fn find_unicode_case_fold_expansion_does_not_skip_aligned_match() {
    // `"sß"` folds to `"sss"`: `0..2` ends mid-`ß` and must advance by 1 char to find `1..3` (`"ß"`).
    assert_eq!(find_all_folded_spans("sß", "ss"), vec![(1, 3)]);
    assert_eq!(find_all_folded_spans("sß", "ß"), vec![(1, 3)]);
    assert_eq!(find_all_folded_spans("sß", "s"), vec![(0, 1)]);
    assert_eq!(find_all_folded_spans("ßs", "ss"), vec![(0, 2)]);
    assert_eq!(find_all_folded_spans("ßß", "ss"), vec![(0, 2), (2, 4)]);
    assert_eq!(find_all_folded_spans("fﬁ", "fi"), vec![(1, 4)]);

    let out = md_find("Prefix sß suffix", "ss", None);
    assert_eq!(out.result.total_matches, 1);
    assert!(out.content.contains("sß"));
}

#[test]
fn find_exact_newlines_duplicate_sections_default_budget_and_plain_text_focus() {
    // M3: exact newline semantics (no synthetic `\n\n` injected between heading and body).
    let single_nl = "# Alpha\nBeta line";
    assert_eq!(
        md_find(single_nl, "# Alpha\nBeta", None)
            .result
            .total_matches,
        1
    );
    assert_eq!(
        md_find(single_nl, "# Alpha\n\nBeta", None)
            .result
            .total_matches,
        0
    );

    // L2: duplicate section names (`## Details` twice) count as 2 sections and keep both snippets.
    let filler = "Padding prose to push output into snippet fallback mode. ".repeat(10);
    let dup_sections = format!(
    "# Guide\n\n## Details\n\n{filler}\nretry_limit = 3\n\n## Details\n\n{filler}\nretry_limit = 3"
);
    let dup_out = md_find(&dup_sections, "retry_limit", Some(400));
    assert_eq!(dup_out.result.total_matches, 2);
    assert!(
        dup_out
            .content
            .starts_with("Found 2 matches for \"retry_limit\" across 2 section(s):"),
        "{}",
        dup_out.content
    );
    assert_eq!(dup_out.result.matches.len(), 2);

    // L3: default 8 KiB budget applies even on huge absence queries when `max_bytes` is `None`.
    let huge_query = "x".repeat(DEFAULT_FIND_MAX_BYTES + 2048);
    let huge_absent = md_find("Short doc", &huge_query, None);
    assert_eq!(huge_absent.result.total_matches, 0);
    assert!(huge_absent.truncated);
    assert!(huge_absent.content.len() <= DEFAULT_FIND_MAX_BYTES);

    // H11: single gigantic line with thousands of hits stays fast (O(N)) with exact total_matches.
    let mega_line = "foo ".repeat(25_000);
    let mega_out = apply_find(
        &mega_line,
        "foo",
        ExtractionScope::Clean,
        false,
        Some(512),
        false,
    );
    assert_eq!(mega_out.result.total_matches, 25_000);
    assert!(mega_out.content.len() <= 512);

    // M2: plain-text `--focus` must NOT strip Markdown `[text](url)` destinations.
    let plain = "Call matrix[idx](foo_bar) to inspect values.";
    let plain_opts = ExtractOptions {
        format: OutputFormat::Text,
        focus: Some("matrix foo_bar".into()),
        ..Default::default()
    };
    let plain_doc = finish_plain(plain, &plain_opts, false);
    assert_eq!(plain_doc.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(plain_doc.warning.is_none(), "{:?}", plain_doc.warning);
}

#[test]
fn find_and_focus_handle_literal_backslashes_without_hanging() {
    let md = "# Paths\n\nWindows path C:\\Users\\alice and TeX \\alpha and trailing \\";
    for query in [r"C:\Users\alice", r"\alpha", r"trailing \"] {
        let out = md_find(md, query, None);
        assert_eq!(
            out.result.total_matches, 1,
            "query={query:?} content={:?}",
            out.content
        );
    }
    let focus_doc = finish_plain(md, &o_focus(r#""C:\Users\alice" "\alpha""#, None), false);
    assert_eq!(focus_doc.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(focus_doc.warning.is_none(), "{:?}", focus_doc.warning);
}

#[test]
fn find_single_match_does_not_match_synthetic_truncated_suffix() {
    let doc = format!(
        "## Long Section\n\n{}\n\nReal truncated marker is past max_bytes.\n",
        "Routine filler prose line for budget padding.\n".repeat(40),
    );
    for is_markdown in [true, false] {
        let out = apply_find(
            &doc,
            "truncated",
            ExtractionScope::Clean,
            is_markdown,
            Some(180),
            false,
        );
        assert_eq!(out.result.total_matches, 1);
        assert!(out.truncated && !out.result.expanded);
        assert!(out.content.len() <= 180, "{}", out.content.len());
        assert!(
            out.content.contains("Real truncated marker"),
            "is_markdown={is_markdown}: {:?}",
            out.content
        );
    }
}

#[test]
fn find_multi_match_cross_section_extends_running_range() {
    let md = "# a\nb\n# a\nb\n# a";
    let out = md_find(md, "b\n# a", None);
    assert_eq!(out.result.total_matches, 2);
    assert!(out.result.expanded && !out.truncated);
    assert_eq!(out.content, md);
}

#[test]
fn focus_visible_markdown_matches_emphasis_and_escaped_links() {
    let md = "# Notes\n\nRead **important** note and literal \\[x\\](foo\\_bar) plus [guide](https://example.org/hidden_dest) and `_TaskGroup_`.";
    let hit = finish_plain(
        md,
        &o_focus(r#"Read "important note" foo_bar"#, None),
        false,
    );
    assert_eq!(hit.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(hit.warning.is_none(), "{:?}", hit.warning);

    // Inverse false-positive checks: link destination and code-span `_TaskGroup_` must NOT match.
    for absent_lit in ["hidden_dest", "TaskGroup"] {
        let miss =
            ExtractedDocumentDraft::from(ExtractedDocument::plain(None, md.to_string(), false))
                .finish(
                    &ExtractOptions {
                        focus: Some(format!("Read {absent_lit}")),
                        ..Default::default()
                    },
                    &ProjectionContext::default(),
                );
        assert_eq!(
            miss.focus_outcome,
            Some(FocusOutcome::MissingLiteral),
            "absent_lit={absent_lit}: {:?}",
            miss.warning
        );
    }
}

#[test]
fn find_pathological_unmatched_brackets_and_nested_links_stay_linear() {
    let unmatched = format!("{}]( needle", "[".repeat(20_000));
    let out = md_find(&unmatched, "needle", Some(512));
    assert_eq!(out.result.total_matches, 1);

    let nested = format!(
        "{}deep_needle{}",
        "[".repeat(40),
        "](https://e.co)".repeat(40)
    );
    let nested_out = md_find(&nested, "deep_needle", None);
    assert_eq!(nested_out.result.total_matches, 1);
    assert!(nested_out.content.contains("deep_needle"));
}

#[test]
fn find_round2_linear_pathologies_and_unicode_cursor() {
    // 1. Dense single-line hits stay O(N) via `LineBoundsScanner` fast path.
    let single_line = "x".repeat(500_000);
    let dense = apply_find(
        &single_line,
        "x",
        ExtractionScope::Clean,
        false,
        Some(4096),
        false,
    );
    assert_eq!(dense.result.total_matches, 500_000);
    assert!(!dense.result.expanded && dense.content.len() <= 4096);

    let unique_single_line: String = (0..20_000).map(|i| format!("x{i:05} ")).collect();
    let dense_unique = apply_find(
        &unique_single_line,
        "x",
        ExtractionScope::Clean,
        false,
        Some(1024),
        false,
    );
    assert_eq!(dense_unique.result.total_matches, 20_000);
    assert!(dense_unique.truncated && !dense_unique.result.expanded);

    // Multiline spans still track exact single-line cache boundaries.
    let multi = "aa\nbb\ncc\ndd";
    let mut scanner = LineBoundsScanner::new_slice(multi, true);
    assert_eq!(scanner.bounds_for((1, 4)), (0, 5)); // spans "a\nb" -> lines 0..1
    assert_eq!(scanner.bounds_for((4, 5)), (3, 5)); // second "b" on line 1 (O(1) cache hit)
    assert_eq!(scanner.bounds_for((6, 8)), (6, 8)); // "cc" on line 2

    // 2. KMP linear Unicode folded matcher handles overlapping boundary rejection in O(N + M).
    let eszett_text = "ß".repeat(4_000);
    let eszett_needle = "s".repeat(4_001);
    assert!(find_all_folded_spans(&eszett_text, &eszett_needle).is_empty());

    // Zero-alloc `FoldedSourceCursor` handles multi-script text (`İ`, `ß`, `ﬀ`, Japanese, Cyrillic, accented Latin).
    let multi_script = "日本語 テスト Привет мир Äpfel Straße ﬀ İstan";
    assert_eq!(find_all_folded_spans(multi_script, "テスト").len(), 1);
    assert_eq!(find_all_folded_spans(multi_script, "привет мир").len(), 1);
    assert_eq!(find_all_folded_spans(multi_script, "äpfel").len(), 1);
    assert_eq!(find_all_folded_spans(multi_script, "strasse").len(), 1);
    assert_eq!(find_all_folded_spans(multi_script, "ff").len(), 1);
    let istan = find_all_folded_spans(multi_script, "i\u{0307}stan");
    assert_eq!(istan.len(), 1);
    assert_eq!(&multi_script[istan[0].0..istan[0].1], "İstan");
    assert!(find_all_folded_spans("İ", "i").is_empty());

    // 3. Unmatched backtick runs `1..=k` stay linear via `LineBacktickIndex`.
    let mut backticks = String::new();
    for k in 1..=250 {
        for _ in 0..k {
            backticks.push('`');
        }
        backticks.push(' ');
    }
    backticks.push_str("needle");
    let bt_out = md_find(&backticks, "needle", Some(512));
    assert_eq!(bt_out.result.total_matches, 1);
    assert!(bt_out.content.contains("needle"));

    // 4. Pathological unclosed quotes/angles/parens in link destinations stay linear.
    for prefix in [
        "[a]( \"".repeat(10_000),
        format!("{} )x ", "[a](u (".repeat(10_000)),
        format!("{}>x ", "[a](<".repeat(10_000)),
        "[a]((".repeat(10_000),
    ] {
        let doc = format!("{prefix} needle");
        let out = md_find(&doc, "needle", Some(512));
        assert_eq!(out.result.total_matches, 1);
    }
}

#[test]
fn find_round2_link_grammar_cross_heading_long_url_and_heading_cap() {
    // Quoted link title containing unmatched `(` is recognized as a valid link; URL is hidden.
    let quoted_link = r#"Read [docs](https://example.org/abc "chapter (one") now"#;
    let found = md_find(quoted_link, "docs now", None);
    assert_eq!(found.result.total_matches, 1);
    let hidden_url = md_find(quoted_link, "abc", None);
    assert_eq!(hidden_url.result.total_matches, 0);
    assert!(hidden_url.result.certified_absent);

    // Non-link `[one](not a link)` is NOT treated as a link, so its text remains searchable.
    let non_link = "Just [one](not a link) here.";
    let non_link_out = md_find(non_link, "not a link", None);
    assert_eq!(non_link_out.result.total_matches, 1);

    // Cross-heading multi-match with empty heading body rejects block expansion and preserves evidence.
    let cross_md = format!(
        "# token\n## More\n{}\n\n# token\n## More\n{}\n",
        "x".repeat(150),
        "x".repeat(150)
    );
    let cross_tight = md_find(&cross_md, "token\n## More", Some(100));
    assert_eq!(cross_tight.result.total_matches, 2);
    assert!(!cross_tight.result.expanded && cross_tight.truncated);
    assert!(cross_tight.content.len() <= 100);
    assert!(!cross_tight.content.contains("# token\n\n# token"));

    let cross_fit = md_find(&cross_md, "token\n## More", Some(128));
    assert_eq!(cross_fit.result.total_matches, 2);
    assert!(!cross_fit.result.expanded && !cross_fit.truncated);
    assert!(cross_fit.content.len() <= 128);
    assert!(!cross_fit.content.contains("# token\n\n# token"));
    assert_eq!(cross_fit.result.matches.len(), 2);

    let cross_out = md_find(&cross_md, "token\n## More", Some(200));
    assert_eq!(cross_out.result.total_matches, 2);
    assert!(!cross_out.result.expanded);
    assert!(cross_out.content.len() <= 200);
    assert_eq!(cross_out.result.matches.len(), 2);
    assert!(
        cross_out
            .result
            .matches
            .iter()
            .all(|m| m.snippet.contains("token") && m.snippet.contains("## More")),
        "{:?}",
        cross_out.result.matches
    );

    // Short visible match spanning a 500-byte URL delivers complete visible phrase within budget.
    let long_url_md = format!("Read [alpha](https://example.org/{}) beta", "x".repeat(500));
    let long_url_out = md_find(&long_url_md, "alpha beta", Some(64));
    assert_eq!(long_url_out.result.total_matches, 1);
    assert!(long_url_out.content.len() <= 64, "{}", long_url_out.content);
    assert!(
        long_url_out.content.contains("alpha beta"),
        "content={:?}",
        long_url_out.content
    );
    assert!(
        long_url_out.result.matches[0]
            .snippet
            .contains("alpha beta"),
        "snippet={:?}",
        long_url_out.result.matches[0].snippet
    );

    // Oversized 70 KB heading is capped in `FindMatch.section`.
    let huge_heading_md = format!("# {}\n\nfirst needle\n\nsecond needle", "H".repeat(70_000));
    let cap_out = md_find(&huge_heading_md, "needle", Some(1024));
    assert_eq!(cap_out.result.total_matches, 2);
    assert!(!cap_out.result.matches.is_empty());
    for m in &cap_out.result.matches {
        let sec = m.section.as_deref().unwrap();
        assert!(sec.chars().count() <= MAX_FIND_SECTION_CHARS + 1);
        assert!(sec.ends_with('…'));
    }
}

#[test]
fn focus_round2_unified_visible_phrase_span_and_plain_text_bypass() {
    // Intraword emphasis `foo**Bar**` matches `--focus fooBar`.
    let emphasis_doc = "## Intro\n\nBackground text.\n\n## Test\n\nThis is foo**Bar** in prose.";
    let (focused, _) = focus_document(emphasis_doc, "fooBar", 512, true);
    assert!(
        focused.contains("## Test") && focused.contains("foo**Bar**"),
        "{focused}"
    );

    // Hidden URL identifier `foo_bar` does NOT select that section as a literal hit in Markdown.
    let url_only = "## Wrong\n\nSee [the docs](https://example.com/foo_bar) for details.\n\n## Other\n\nUnrelated prose.";
    assert!(focused_projection(url_only, "foo_bar", 512, true).is_none());

    // Plain text (`is_markdown = false`) bypasses Markdown link stripping.
    assert!(phrase_span_for_mode(
        "See [the docs](https://example.com/foo_bar)",
        Some("foo_bar"),
        false
    )
    .is_some());
    assert!(phrase_span_for_mode(
        "See [the docs](https://example.com/foo_bar)",
        Some("foo_bar"),
        true
    )
    .is_none());
}

#[test]
fn find_round3_wide_markdown_matches_stay_linear_and_cache_line_projection() {
    let unit = format!("[alpha](https://example.org/{}) beta", "x".repeat(256));

    // 1. 2,000 wide Markdown lines stay linear (monotonic fence tracking instead of O(N^2) rescans).
    let multiline = format!("{unit}\n").repeat(2_000);
    let out = md_find(&multiline, "alpha beta", Some(1024));
    assert_eq!(out.result.total_matches, 2_000);
    assert!(!out.result.matches.is_empty());
    assert!(
        out.result.matches[0].snippet.contains("alpha beta"),
        "{:?}",
        out.result.matches
    );

    // 2. Repeated wide hits on a single huge line reuse cached visible projection.
    let single_line = format!("{unit} ").repeat(1_000);
    let single = md_find(&single_line, "alpha beta", Some(1024));
    assert_eq!(single.result.total_matches, 1_000);
    assert!(
        single.result.matches[0].snippet.contains("alpha beta"),
        "{:?}",
        single.result.matches
    );

    // 3. Monotonic fence tracking respects open/closed code blocks accurately.
    let fenced_mix = format!("```md\n{unit}\n```\n{unit}\n");
    let fenced_out = md_find(&fenced_mix, "alpha beta", Some(256));
    assert_eq!(fenced_out.result.total_matches, 1);
    assert!(fenced_out.result.matches[0].snippet.contains("alpha beta"));

    // 4. Per-line paren parsing stays bounded to each line (no cross-line rescan to EOF).
    let unclosed_quotes = format!("{}needle\n", "[a](x \"\n".repeat(10_000));
    let unclosed_out = md_find(&unclosed_quotes, "needle", Some(256));
    assert_eq!(unclosed_out.result.total_matches, 1);
}

#[test]
fn find_and_focus_round3_reference_style_markdown_links() {
    let url = url::Url::parse("https://example.org/page.md").unwrap();
    let full_ref = "Read [the docs][d] now.\n\n[d]: https://example.org/guide";

    let found = md_find(full_ref, "the docs now", None);
    assert_eq!(found.result.total_matches, 1);

    let hidden = md_find(full_ref, "guide", None);
    assert_eq!(hidden.result.total_matches, 0);
    assert!(hidden.result.certified_absent);

    let raw_url = md_find(full_ref, "https://example.org/guide", None);
    assert_eq!(raw_url.result.total_matches, 1);

    // Collapsed `[the docs][]` and shortcut `[the docs]` reference links.
    for md in [
        "Read [the docs][] now.\n\n[THE DOCS]: https://example.org/guide",
        "Read [the docs] now.\n\n[the docs]: https://example.org/guide",
    ] {
        let hit = md_find(md, "the docs now", None);
        assert_eq!(hit.result.total_matches, 1, "{md}");
        let miss = md_find(md, "guide", None);
        assert_eq!(miss.result.total_matches, 0, "{md}");
        assert!(miss.result.certified_absent, "{md}");
    }

    // Unresolved `[unknown][missing]` stays visible prose.
    let unresolved = "Keep [unknown][missing] visible.\n\n[d]: https://example.org/guide";
    let unres_hit = md_find(unresolved, "[unknown][missing]", None);
    assert_eq!(unres_hit.result.total_matches, 1);

    // Reference definition inside a fenced code block remains literal code, not a hidden definition.
    let fenced_def = "Read [the docs][d] now.\n\n```md\n[d]: https://example.org/guide\n```";
    assert_eq!(md_find(fenced_def, "guide", None).result.total_matches, 1);

    // Cross-section `--focus` resolves reference links without false missing-literal warnings.
    let cross_section = "## Intro\n\nUnrelated.\n\n## Guide\n\nRead [the docs][d] now.\n\n## Refs\n\n[d]: https://example.org/guide";
    let focused = pd(
        cross_section,
        &url,
        "text/markdown",
        &o_focus("\"the docs now\"", Some(128)),
    );
    assert_eq!(focused.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(focused.warning.is_none(), "{:?}", focused.warning);
    assert!(
        focused.content.contains("[the docs][d]"),
        "{}",
        focused.content
    );
}

#[test]
fn focus_round3_url_literal_parity_with_find() {
    let url = url::Url::parse("https://example.com/docs.md").unwrap();
    let md = "Read the [install docs](https://example.com/guide/install) before starting.";

    let doc = pd(
        md,
        &url,
        "text/markdown",
        &o_focus("\"https://example.com/guide/install\"", None),
    );
    assert_eq!(doc.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(doc.warning.is_none(), "{:?}", doc.warning);
    assert!(doc.content.contains("https://example.com/guide/install"));

    // Multi-section URL literal selects the right section and avoids missing-literal warnings.
    let multi = "## Intro\n\nBackground text.\n\n## Links\n\nSee [install docs](https://example.com/guide/install) and [anchor](#setup-steps) and [api](/v1/items).";
    for query in [
        "\"https://example.com/guide/install\"",
        "\"#setup-steps\"",
        "\"/v1/items\"",
    ] {
        let out = pd(multi, &url, "text/markdown", &o_focus(query, Some(256)));
        assert_eq!(out.focus_outcome, Some(FocusOutcome::Ranked), "{query}");
        assert!(out.warning.is_none(), "{query}: {:?}", out.warning);
        assert!(out.content.contains("## Links"), "{query}: {}", out.content);
    }
}

#[test]
fn focus_round3_tight_budget_preserves_phrase_spanning_hidden_url() {
    let url = url::Url::parse("https://example.org/doc.md").unwrap();
    let long_url = "x".repeat(500);
    for md in [
        format!("Read [alpha](https://example.org/{long_url}) beta now."),
        format!("## Guide\n\nRead [alpha](https://example.org/{long_url}) beta now."),
    ] {
        let doc = pd(
            &md,
            &url,
            "text/markdown",
            &o_focus("\"alpha beta\"", Some(64)),
        );
        assert!(
            doc.content.len() <= 64,
            "len={} content={:?}",
            doc.content.len(),
            doc.content
        );
        assert!(
            doc.content.contains("alpha beta"),
            "content={:?}",
            doc.content
        );
        assert_eq!(
            doc.focus_outcome,
            Some(FocusOutcome::Ranked),
            "{:?}",
            doc.warning
        );
        assert!(doc.warning.is_none(), "{:?}", doc.warning);
    }
}

#[test]
fn round4_linear_comments_nested_brackets_indented_code_and_raw_target_priority() {
    use std::time::{Duration, Instant};

    let url = url::Url::parse("https://example.org/doc.md").unwrap();

    // 1. O(N) inline comment scanning with trailing or interleaved backticks.
    let many_comments = format!("Title\n\n{} tail `code`", "a<!--x-->".repeat(20_000));
    let many_ranges = cmark::html_comment_ranges(&many_comments);
    let t0 = Instant::now();
    let stripped = section_text_with_comments(&many_comments, &many_ranges);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "many_comments took {:?}",
        t0.elapsed()
    );
    assert!(stripped.ends_with(" tail `code`"));

    let interleaved = format!("Title\n\n{}", "word<!-- ref -->`code` ".repeat(2_000));
    let interleaved_ranges = cmark::html_comment_ranges(&interleaved);
    let t1 = Instant::now();
    let stripped_inter = section_text_with_comments(&interleaved, &interleaved_ranges);
    assert!(
        t1.elapsed() < Duration::from_secs(2),
        "interleaved took {:?}",
        t1.elapsed()
    );
    assert!(!stripped_inter.contains("<!--"));
    assert!(stripped_inter.contains("word`code`"));

    // 2. O(N) nested brackets with defined ref, plus preserved nested display text `[![alt](img)][d]`.
    let nested = format!(
        "{}inner{}\n\n[d]: /ref",
        "[".repeat(8_000),
        "]".repeat(8_000)
    );
    let t2 = Instant::now();
    let nested_find = md_find(&nested, "inner", None);
    assert!(
        t2.elapsed() < Duration::from_secs(2),
        "nested brackets took {:?}",
        t2.elapsed()
    );
    assert_eq!(nested_find.result.total_matches, 1);

    let badge = "See [![alt](/pic.png)][d] now.\n\n[d]: https://example.org/secret";
    assert_eq!(md_find(badge, "alt", None).result.total_matches, 1);
    let badge_hidden = md_find(badge, "secret", None);
    assert_eq!(badge_hidden.result.total_matches, 0);
    assert!(badge_hidden.result.certified_absent);

    // 3. Indented Markdown code blocks preserve literal search content; paragraph continuations do not.
    let indented_inline = "A guide\n\n    callbacks[i](payload)";
    let hit_inline = md_find(indented_inline, "payload", None);
    assert_eq!(hit_inline.result.total_matches, 1);

    let indented_ref = "A guide\n\n    [queue][pending]\n\n[pending]: /ok";
    let hit_ref = md_find(indented_ref, "pending", None);
    assert_eq!(hit_ref.result.total_matches, 1);

    let tab_code = "A guide\n\n\tcallbacks[i](tabpayload)";
    assert_eq!(
        md_find(tab_code, "tabpayload", None).result.total_matches,
        1
    );

    // Inverse false-positive: 4-space continuation line inside a paragraph is NOT indented code.
    let continuation = "Read the docs\n    [click here](https://example.org/hidden_target)";
    let cont_miss = md_find(continuation, "hidden_target", None);
    assert_eq!(cont_miss.result.total_matches, 0);
    assert!(cont_miss.result.certified_absent);

    // 4. Raw-target `priority_phrase` parity under tight focus budgets.
    let endpoints = format!(
        "## Endpoints\n\nv1 routes. {}[inventory](/v1/items)",
        "words ".repeat(32)
    );
    let (direct_focused, _) = focus_document(&endpoints, "\"/v1/items\"", 64, true);
    assert!(
        direct_focused.len() <= 64 && direct_focused.contains("[inventory](/v1/items)"),
        "direct_focused={direct_focused:?}"
    );
    for query in ["\"/v1/items\"", "endpoints \"/v1/items\""] {
        let focused = pd(&endpoints, &url, "text/markdown", &o_focus(query, Some(64)));
        assert!(
            focused.content.len() <= 64,
            "{query}: len={} content={:?}",
            focused.content.len(),
            focused.content
        );
        assert!(
            focused
                .content
                .contains("[inventory](https://example.org/v1/items)"),
            "{query}: content={:?}",
            focused.content
        );
        assert_eq!(
            focused.focus_outcome,
            Some(FocusOutcome::Ranked),
            "{query}: {:?}",
            focused.warning
        );
        assert!(focused.warning.is_none(), "{query}: {:?}", focused.warning);
    }
}

#[test]
fn round5_list_aware_indented_code_and_wide_line_code_cache() {
    use std::time::{Duration, Instant};

    let url = url::Url::parse("https://example.org/guide").unwrap();

    // 1. HTML `<ol>` with 11 multi-paragraph items: 4-space continuation under `10. ` / `11. `
    //    is a list paragraph (NOT indented code), so visible text matches and link URLs stay hidden.
    let mut ol_html = String::from("<html><body><main><h1>Setup</h1><ol>");
    for k in 1..=11 {
        ol_html.push_str(&format!(
        "<li><p>Step {k} intro.</p><p>Then open the <a href=\"/s{k}\">settings panel{k}</a> now.</p></li>"
    ));
    }
    ol_html.push_str("</ol></main></body></html>");

    let panel10 = pd(
        &ol_html,
        &url,
        "text/html; charset=utf-8",
        &o_find("open the settings panel10", None),
    );
    let fr10 = panel10.find_result.as_ref().unwrap();
    assert_eq!(fr10.total_matches, 1, "{panel10:?}");
    assert!(fr10.complete && !fr10.certified_absent);

    let all_steps = pd(
        &ol_html,
        &url,
        "text/html; charset=utf-8",
        &o_find("Then open the settings", None),
    );
    assert_eq!(all_steps.find_result.as_ref().unwrap().total_matches, 11);

    let hidden_url = pd(
        &ol_html,
        &url,
        "text/html; charset=utf-8",
        &o_find("example.org/s10", None),
    );
    let fr_url = hidden_url.find_result.as_ref().unwrap();
    assert_eq!(fr_url.total_matches, 0);
    assert!(fr_url.complete && fr_url.certified_absent);

    // 2. Native Markdown list continuation under `- ` (content indent 2, line indent 4 < 2 + 4).
    let list_md = "- Install the tool.\n\n    Then run *quick start* with [the wizard](https://example.org/hidden_wiz) today.";
    let wiz_hit = md_find(list_md, "with the wizard today", None);
    assert_eq!(wiz_hit.result.total_matches, 1);
    let wiz_hidden = md_find(list_md, "hidden_wiz", None);
    assert_eq!(wiz_hidden.result.total_matches, 0);
    assert!(wiz_hidden.result.certified_absent);

    // Inverse guards: 6 spaces under `- `, 8 spaces under `10. `, and 4 spaces after exiting list
    // ARE genuine indented code blocks.
    for code_md in [
        "- Install the tool.\n\n      callbacks[i](payload)",
        "10. Step ten.\n\n        callbacks[i](payload)",
        "10. Step ten.\n\nOutside.\n\n    callbacks[i](payload)",
        "10. Step ten.\n# Next\n    callbacks[i](payload)",
    ] {
        let hit = md_find(code_md, "payload", None);
        assert_eq!(hit.result.total_matches, 1, "code_md={code_md:?}");
    }

    // Link-ref-shaped line inside an active paragraph does not end the paragraph, and inline
    // triple-backtick spans (` ```code``` `) are not fenced code openers.
    let ref_in_para =
        "Read this\n[note]: https://example.org/a\n    [click](https://example.org/hidden_ref)";
    let ref_miss = md_find(ref_in_para, "hidden_ref", None);
    assert_eq!(ref_miss.result.total_matches, 0);
    assert!(ref_miss.result.certified_absent);

    let inline_bt = "```code``` [click](https://example.org/hidden_bt)";
    assert_eq!(
        md_find(inline_bt, "code click", None).result.total_matches,
        1
    );
    assert_eq!(
        md_find(inline_bt, "hidden_bt", None).result.total_matches,
        0
    );

    // Section starting with indented code preserves its 4-space indent in subblock fallback,
    // whereas list continuation subblocks do not retain spurious 4-space code indentation.
    let code_sec = format!(
        "## Code\n\n    callbacks[i](payload)\n\n{}\n\n    other[j](payload)",
        "filler ".repeat(400)
    );
    let subblock_code = md_find(&code_sec, "payload", Some(512));
    assert_eq!(subblock_code.result.total_matches, 2);
    assert!(
        subblock_code.content.contains("    callbacks[i](payload)"),
        "{}",
        subblock_code.content
    );

    // Oversized URL inside a list continuation still renders a visible snippet using full list state.
    let long_list_url = format!(
        "10. Step ten.\n\n    Open [settings panel](https://example.org/{}) now.",
        "x".repeat(300)
    );
    let long_list_out = md_find(&long_list_url, "Open settings panel now", Some(120));
    assert_eq!(long_list_out.result.total_matches, 1);
    assert!(
        long_list_out.content.contains("Open settings panel now"),
        "{}",
        long_list_out.content
    );

    // 3. Wide single-line regression (Astra P0-1): 4,000 wide matches on a single 1.16 MB line
    //    must cache code classification per `line_start` and finish well under 2s.
    let unit = format!("[alpha](https://example.org/{}) beta ", "x".repeat(256));
    let huge_line = unit.repeat(4_000);
    let t0 = Instant::now();
    let wide_out = md_find(&huge_line, "alpha beta", Some(1024));
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "wide single-line --find took {:?}",
        t0.elapsed()
    );
    assert_eq!(wide_out.result.total_matches, 4_000);
    assert!(wide_out.content.len() <= 1024);
    assert!(wide_out.content.contains("alpha beta"));

    // Also exercise cached `in_code == true` on a single huge indented code line.
    let huge_code_line = format!("    {}", unit.repeat(4_000));
    let t1 = Instant::now();
    let wide_code_out = md_find(&huge_code_line, &unit, Some(1024));
    assert!(
        t1.elapsed() < Duration::from_secs(2),
        "wide indented code single-line --find took {:?}",
        t1.elapsed()
    );
    assert_eq!(wide_code_out.result.total_matches, 4_000);
}

#[test]
fn round6_blockquote_code_unified_fences_and_literal_focus() {
    use std::time::{Duration, Instant};

    let url = url::Url::parse("https://example.org/docs").unwrap();

    // 1. HTML `<blockquote><pre><code>` preserves literal code identifiers, underscores, and
    //    `[name](arg)` expressions for `--find`.
    let bq_py = "<html><body><main><blockquote><pre><code>class Foo:\n    def __init__(self, *args, **kwargs):\n        cb = handlers[name](self)</code></pre></blockquote></main></body></html>";
    for query in ["__init__", "(self)"] {
        let out = pd(
            bq_py,
            &url,
            "text/html; charset=utf-8",
            &o_find(query, None),
        );
        let fr = out.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1, "query={query:?} out={out:?}");
        assert!(fr.complete && !fr.certified_absent);
    }

    let bq_js = "<html><body><main><blockquote><pre><code class=\"language-js\">callbacks[i](payload)</code></pre></blockquote></main></body></html>";
    let js_out = pd(
        bq_js,
        &url,
        "text/html; charset=utf-8",
        &o_find("payload", None),
    );
    assert_eq!(js_out.find_result.as_ref().unwrap().total_matches, 1);

    // Inverse guard: prose link URLs inside blockquotes remain hidden, and non-`>` lines close
    // an unclosed blockquote fence.
    let bq_prose =
        "<blockquote><p>Read <a href=\"https://example.org/hidden_q\">docs</a></p></blockquote>";
    let prose_miss = pd(
        bq_prose,
        &url,
        "text/html; charset=utf-8",
        &o_find("hidden_q", None),
    );
    assert_eq!(prose_miss.find_result.as_ref().unwrap().total_matches, 0);
    assert!(prose_miss.find_result.as_ref().unwrap().certified_absent);

    let bq_indented = ">     callbacks[i](payload)";
    assert_eq!(
        md_find(bq_indented, "payload", None).result.total_matches,
        1
    );

    let bq_unclosed_then_prose =
        "> ```js\n> callbacks[i](payload)\nOutside [link](https://example.org/hidden_out)";
    assert_eq!(
        md_find(bq_unclosed_then_prose, "payload", None)
            .result
            .total_matches,
        1
    );
    let outside_miss = md_find(bq_unclosed_then_prose, "hidden_out", None);
    assert_eq!(outside_miss.result.total_matches, 0);
    assert!(outside_miss.result.certified_absent);
    assert!(open_fence_at(bq_unclosed_then_prose, bq_unclosed_then_prose.len()).is_none());

    // Astra P2: deeply nested list and quote markers stay strictly linear once depth limit hits.
    let deep_lists = format!("{}end", "- ".repeat(20_000));
    let deep_quotes = format!("{}end", "> ".repeat(20_000));
    let t0 = Instant::now();
    assert_eq!(md_find(&deep_lists, "end", None).result.total_matches, 1);
    assert_eq!(md_find(&deep_quotes, "end", None).result.total_matches, 1);
    assert!(open_fence_at(&deep_lists, deep_lists.len()).is_none());
    assert!(open_fence_at(&deep_quotes, deep_quotes.len()).is_none());
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "deep marker scan took {:?}",
        t0.elapsed()
    );

    // 2. Unified CommonMark fence grammar: list-nested fence closes cleanly on `--find --max-bytes 85`,
    //    inline triple-backticks and 4-space indented backticks never open fences.
    let list_fence = "- ```js\n  callbacks[i](payload)\n  ```\n\nDone.";
    let list_find = pd(
        list_fence,
        &url,
        "text/markdown",
        &o_find("payload", Some(85)),
    );
    let lfr = list_find.find_result.as_ref().unwrap();
    assert_eq!(lfr.total_matches, 1, "{list_find:?}");
    assert!(!list_find.truncated, "{list_find:?}");
    assert_eq!(list_find.content.matches("```").count(), 2, "{list_find:?}");
    assert!(open_fence_at(&list_find.content, list_find.content.len()).is_none());

    let inline_bt_doc = format!(
    "# Guide\n\n```npm install pleb``` is the install command.\n\n## Usage\n\n{}\n\n## Config\n\nSet the config value here.",
    "Run the command with standard flags to inspect pages cleanly. ".repeat(14)
);
    let sliced = pd(
        &inline_bt_doc,
        &url,
        "text/markdown",
        &ExtractOptions {
            max_bytes: Some(600),
            ..Default::default()
        },
    );
    assert!(sliced.truncated);
    assert_eq!(
        sliced.content.matches("```").count(),
        2,
        "{}",
        sliced.content
    );
    assert!(!sliced.content.contains("\n```\n"), "{}", sliced.content);
    assert!(open_fence_at(&sliced.content, sliced.content.len()).is_none());

    let resumed = pd(
        &inline_bt_doc,
        &url,
        "text/markdown",
        &ExtractOptions {
            offset: sliced.next_offset.unwrap(),
            max_bytes: Some(600),
            ..Default::default()
        },
    );
    assert!(!resumed.content.starts_with("```"), "{}", resumed.content);
    assert!(!resumed.content.contains("\n```"), "{}", resumed.content);
    assert!(open_fence_at(&resumed.content, resumed.content.len()).is_none());

    // Mid-line offset inside inline triple-backtick code span never reopens a bogus fence.
    let mid_inline = inline_bt_doc.find("install pleb").unwrap();
    let mid_resumed = pd(
        &inline_bt_doc,
        &url,
        "text/markdown",
        &ExtractOptions {
            offset: mid_inline,
            max_bytes: Some(200),
            ..Default::default()
        },
    );
    assert!(
        mid_resumed.content.starts_with("install pleb"),
        "{}",
        mid_resumed.content
    );
    assert!(open_fence_at(&mid_resumed.content, mid_resumed.content.len()).is_none());

    let focused_inline = pd(
        &inline_bt_doc,
        &url,
        "text/markdown",
        &o_focus("config value", Some(400)),
    );
    assert_eq!(focused_inline.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(
        focused_inline
            .content
            .contains("Set the config value here."),
        "{}",
        focused_inline.content
    );
    assert_eq!(
        focused_inline.content.matches("```").count(),
        2,
        "{}",
        focused_inline.content
    );
    assert!(
        !focused_inline.content.contains("\n```\n"),
        "{}",
        focused_inline.content
    );
    assert!(open_fence_at(&focused_inline.content, focused_inline.content.len()).is_none());

    // 4-space indented triple backticks are indented code, not a fence opener.
    let indented_bt = "Intro\n\n    ```\n    code\n\nAfter.";
    assert!(open_fence_at(indented_bt, indented_bt.len()).is_none());

    // Exhaustive byte sweep over blockquote, list-nested, and list+blockquote fenced code blocks.
    for container_md in [
        "> ```js\n> callbacks[i](payload)\n> ```\n\nAfter.",
        "- ```js\n  callbacks[i](payload)\n  ```\n\nDone.",
        "- > ```js\n  > callbacks[i](payload)\n  > ```\n\nDone.",
    ] {
        for max_bytes in 0..=container_md.len() {
            let (out, truncated) = truncate_markdown(container_md, max_bytes);
            assert!(
                out.len() <= max_bytes,
                "max_bytes={max_bytes}: len={} out={out:?}",
                out.len()
            );
            assert_eq!(truncated, max_bytes < container_md.len());
            assert!(
                open_fence_at(&out, out.len()).is_none(),
                "unclosed fence at max_bytes={max_bytes} for {container_md:?}: {out:?}"
            );
        }
    }

    // 6. Literal-source (`text/plain`) `--focus` preserves HTML comments just like `--find`,
    //    and preserves transcript timestamp splitting.
    let plain_cfg = "# Config\ncfg = '<!-- needle -->'\n\n# Next\nsomething";
    let plain_find = pd(plain_cfg, &url, "text/plain", &o_find("needle", None));
    assert_eq!(plain_find.find_result.as_ref().unwrap().total_matches, 1);

    let plain_focus = pd(plain_cfg, &url, "text/plain", &o_focus("needle", None));
    assert_eq!(
        plain_focus.focus_outcome,
        Some(FocusOutcome::Ranked),
        "{plain_focus:?}"
    );
    assert!(plain_focus.warning.is_none(), "{:?}", plain_focus.warning);
    assert!(
        plain_focus.content.contains("<!-- needle -->"),
        "{}",
        plain_focus.content
    );

    let vtt_doc = "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\n# Opening intro\n\n00:00:05.000 --> 00:00:08.000\ncfg = '<!-- cue_needle -->'\n\n00:00:10.000 --> 00:00:12.000\nclosing words\n";
    let vtt_focus = pd(
        vtt_doc,
        &url::Url::parse("https://example.org/talk.vtt").unwrap(),
        "text/vtt",
        &o_focus("cue_needle", Some(120)),
    );
    assert_eq!(vtt_focus.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(
        vtt_focus.content.contains("cue_needle"),
        "{}",
        vtt_focus.content
    );
}

#[test]
fn round7_container_fences_and_list_underindent_termination() {
    let url = url::Url::parse("https://example.org/doc.md").unwrap();

    // 1. Quoted fence `--focus payload --max-bytes 160` preserves `> ` on every synthetic marker,
    //    keeps fences balanced, and keeps `callbacks[i](payload)` code-protected.
    let mut quoted_focus_md = String::from("# Guide\n\n> ~~~js\n");
    for i in 0..24 {
        quoted_focus_md.push_str(&format!("> const before_{i} = {i};\n"));
    }
    quoted_focus_md.push_str("> callbacks[i](payload);\n");
    for i in 0..24 {
        quoted_focus_md.push_str(&format!("> const after_{i} = {i};\n"));
    }
    quoted_focus_md.push_str("> ~~~");

    let focused = pd(
        &quoted_focus_md,
        &url,
        "text/markdown",
        &o_focus("payload", Some(160)),
    );
    assert!(
        focused.content.len() <= 160,
        "len={} content={:?}",
        focused.content.len(),
        focused.content
    );
    assert!(
        open_fence_at(&focused.content, focused.content.len()).is_none(),
        "unbalanced fence: {:?}",
        focused.content
    );
    assert!(
        focused.content.contains("callbacks[i](payload)"),
        "expected code match in standalone top-level fence: {:?}",
        focused.content
    );
    assert!(
        markdown_visible_text_cow(&focused.content).contains("callbacks[i](payload)"),
        "code protection lost: {:?}",
        focused.content
    );

    // 2. Quoted fence `--find payload --max-bytes 400` on a long code line emits a balanced
    //    standalone top-level fence and preserves code protection.
    let quoted_long_md = format!(
    "# Guide\n\n> ```js\n> const pad = \"{}\"; callbacks[i](payload); const tail = \"{}\";\n> ```",
    "a".repeat(500),
    "b".repeat(500),
);
    let found = pd(
        &quoted_long_md,
        &url,
        "text/markdown",
        &o_find("payload", Some(400)),
    );
    let fr = found.find_result.as_ref().unwrap();
    assert_eq!(fr.total_matches, 1, "{found:?}");
    assert!(found.content.len() <= 400, "{}", found.content.len());
    assert!(
        open_fence_at(&found.content, found.content.len()).is_none(),
        "unbalanced fence: {:?}",
        found.content
    );
    assert!(
        found.content.contains("```js\n"),
        "missing standalone top-level fence: {:?}",
        found.content
    );
    assert!(
        markdown_visible_text_cow(&found.content).contains("callbacks[i](payload)"),
        "code protection lost: {:?}",
        found.content
    );

    // 3. Ordered and unordered list-item fences paginated mid-line via `--offset` emit
    //    standalone top-level fences and balance closing fences cleanly.
    for list_md in [
        format!(
            "- ```js\n  const pad = \"{}\"; callbacks[i](payload);\n  ```\n\nDone.",
            "x".repeat(80)
        ),
        format!(
            "1. ```js\n   const pad = \"{}\"; callbacks[i](payload);\n   ```\n\nDone.",
            "x".repeat(80)
        ),
    ] {
        let mid = list_md.find("callbacks[i](payload)").unwrap();
        let page = pd(
            &list_md,
            &url,
            "text/markdown",
            &ExtractOptions {
                offset: mid,
                ..Default::default()
            },
        );
        assert!(
            page.content.starts_with("```js\n"),
            "expected standalone top-level fence, got {:?}",
            page.content
        );
        assert!(
            open_fence_at(&page.content, page.content.len()).is_none(),
            "unbalanced list fence: {:?}",
            page.content
        );
        assert!(
            markdown_visible_text_cow(&page.content).contains("callbacks[i](payload)"),
            "code protection lost: {:?}",
            page.content
        );

        let paged = pd(
            &list_md,
            &url,
            "text/markdown",
            &ExtractOptions {
                offset: mid,
                max_bytes: Some(55),
                ..Default::default()
            },
        );
        assert!(paged.content.len() <= 55, "{:?}", paged.content);
        assert!(
            open_fence_at(&paged.content, paged.content.len()).is_none(),
            "unbalanced truncated list fence: {:?}",
            paged.content
        );
    }

    // 4. List-scoped fence terminates on non-blank underindent (Astra P1-1) so subsequent
    //    headings and top-level fences are recognized properly, while blank lines remain inside
    //    valid list-owned fences.
    let underindent_md = "- ~~~js\n  a\n\n## Next\n\n~~~\nhandlers[i](payload)\n~~~";
    let ui_find = pd(
        underindent_md,
        &url,
        "text/markdown",
        &o_find("payload", None),
    );
    let ui_fr = ui_find.find_result.as_ref().unwrap();
    assert_eq!(ui_fr.total_matches, 1, "{ui_find:?}");
    assert!(!ui_fr.certified_absent, "{ui_fr:?}");

    let ui_nolinks = pd(
        underindent_md,
        &url,
        "text/markdown",
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    );
    assert!(
        ui_nolinks.content.contains("handlers[i](payload)"),
        "{:?}",
        ui_nolinks.content
    );
    assert!(open_fence_at(&ui_nolinks.content, ui_nolinks.content.len()).is_none());

    let valid_blank_in_list_fence = "- ~~~js\n  a\n\n  handlers[i](payload)\n  ~~~";
    let blank_find = pd(
        valid_blank_in_list_fence,
        &url,
        "text/markdown",
        &o_find("payload", None),
    );
    assert_eq!(blank_find.find_result.as_ref().unwrap().total_matches, 1);
    let blank_nolinks = pd(
        valid_blank_in_list_fence,
        &url,
        "text/markdown",
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    );
    assert!(
        blank_nolinks.content.contains("handlers[i](payload)"),
        "{:?}",
        blank_nolinks.content
    );
}

#[test]
fn round8_list_continuation_fence_reopen_preserves_code_container() {
    let url = url::Url::parse("https://example.org/guide.md").unwrap();
    let list_cont = "1. Install\n\n    ~~~js\n    doSetup();\n    callbacks[i](payload);\n    ~~~";

    // 1. Astra P1-1 via `--offset 41` (mid-line inside list-continuation fence).
    let by_offset = pd(
        list_cont,
        &url,
        "text/markdown",
        &ExtractOptions {
            offset: 41,
            ..Default::default()
        },
    );
    assert!(
        open_fence_at(&by_offset.content, by_offset.content.len()).is_none(),
        "unbalanced reopened list-continuation fence: {:?}",
        by_offset.content
    );
    let offset_reextracted = pd(
        &by_offset.content,
        &url,
        "text/markdown",
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    );
    assert!(
        offset_reextracted.content.contains("callbacks[i](payload)"),
        "code protection lost after --offset 41:\nraw={:?}\nreextracted={:?}",
        by_offset.content,
        offset_reextracted.content
    );

    // 2. Astra P1-1 via `--find payload --max-bytes 45`.
    let by_find = pd(
        list_cont,
        &url,
        "text/markdown",
        &o_find("payload", Some(45)),
    );
    let fr = by_find.find_result.as_ref().unwrap();
    assert_eq!(fr.total_matches, 1, "{by_find:?}");
    assert!(by_find.content.len() <= 45, "{:?}", by_find.content);
    assert!(
        open_fence_at(&by_find.content, by_find.content.len()).is_none(),
        "unbalanced reopened find fence: {:?}",
        by_find.content
    );
    let find_reextracted = pd(
        &by_find.content,
        &url,
        "text/markdown",
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    );
    assert!(
        find_reextracted.content.contains("payload"),
        "code protection lost after --find --max-bytes 45:\nraw={:?}\nreextracted={:?}",
        by_find.content,
        find_reextracted.content
    );
    assert!(
        markdown_visible_text_cow(&by_find.content).contains("payload"),
        "visible text lost payload: {:?}",
        by_find.content
    );

    // 3. Blockquote-nested list-continuation fence (`> 1. Install\n>\n>     ~~~js\n...`).
    let quoted_list_cont =
        "> 1. Install\n>\n>     ~~~js\n>     doSetup();\n>     callbacks[i](payload);\n>     ~~~";
    let mid = quoted_list_cont.find("callbacks[i](payload)").unwrap();
    let q_offset = pd(
        quoted_list_cont,
        &url,
        "text/markdown",
        &ExtractOptions {
            offset: mid,
            ..Default::default()
        },
    );
    assert!(
        open_fence_at(&q_offset.content, q_offset.content.len()).is_none(),
        "unbalanced quoted list-continuation fence: {:?}",
        q_offset.content
    );
    let q_reextracted = pd(
        &q_offset.content,
        &url,
        "text/markdown",
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    );
    assert!(
        q_reextracted.content.contains("callbacks[i](payload)"),
        "code protection lost in quoted list-continuation fence:\nraw={:?}\nreextracted={:?}",
        q_offset.content,
        q_reextracted.content
    );

    let q_find = pd(
        quoted_list_cont,
        &url,
        "text/markdown",
        &o_find("payload", Some(70)),
    );
    assert!(q_find.content.len() <= 70, "{:?}", q_find.content);
    assert!(
        open_fence_at(&q_find.content, q_find.content.len()).is_none(),
        "{:?}",
        q_find.content
    );
    let q_find_reextracted = pd(
        &q_find.content,
        &url,
        "text/markdown",
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    );
    assert!(
        q_find_reextracted.content.contains("[i](payload)"),
        "raw={:?}\nreextracted={:?}",
        q_find.content,
        q_find_reextracted.content
    );
    assert_eq!(q_find_reextracted.content, q_find.content);
}

#[test]
fn round8_multi_match_find_snippets_preserve_code_protection() {
    let url = url::Url::parse("https://example.org/code.md").unwrap();
    let mut md = String::from("```js\ncallbacks[i](payload);\n");
    for _ in 0..30 {
        md.push_str("let p = 1;\n");
    }
    md.push_str("handlers[i](payload);\n```");

    let doc = pd(
        &md,
        &url,
        "text/markdown",
        &ExtractOptions {
            include_links: false,
            find: Some("payload".into()),
            max_bytes: Some(250),
            ..Default::default()
        },
    );
    let fr = doc.find_result.as_ref().unwrap();
    assert_eq!(fr.total_matches, 2, "{doc:?}");
    assert!(!fr.expanded, "{doc:?}");
    assert!(
        doc.content.contains("`callbacks[i](payload);`"),
        "expected inline code wrapping for first snippet:\n{}",
        doc.content
    );
    assert!(
        doc.content.contains("`handlers[i](payload);`"),
        "expected inline code wrapping for second snippet:\n{}",
        doc.content
    );

    // Re-extracting the Markdown snippet output with `--no-links` must preserve both occurrences.
    let reextracted = pd(
        &doc.content,
        &url,
        "text/markdown",
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    );
    assert!(
        reextracted.content.contains("callbacks[i](payload);")
            && reextracted.content.contains("handlers[i](payload);"),
        "code snippets stripped as links on re-extraction:\n{}",
        reextracted.content
    );

    // CommonMark §6.1 backtick-containing snippets use longer delimiters + boundary space padding.
    assert_eq!(format_markdown_inline_code("`payload`"), "`` `payload` ``");
    assert_eq!(
        format_markdown_inline_code("let s = `a ${payload}`;"),
        "``let s = `a ${payload}`;``"
    );
}

#[test]
fn round8_full_scope_yaml_frontmatter_is_literal_for_markdown_search() {
    let url = url::Url::parse("https://example.org/post.md").unwrap();

    let md = "---\ntitle: 'Using callbacks[i](payload)'\n---\n\nBody instructions.";

    // Clean Markdown (promotes title to escaped `# Using callbacks\[i\](payload)`).
    let clean = pd(
        md,
        &url,
        "text/markdown",
        &ExtractOptions {
            scope: ExtractionScope::Clean,
            find: Some("payload".into()),
            ..Default::default()
        },
    );
    assert_eq!(clean.find_result.as_ref().unwrap().total_matches, 1);

    // Full-scope text mode.
    let full_text = pd(
        md,
        &url,
        "text/markdown",
        &ExtractOptions {
            scope: ExtractionScope::Full,
            format: OutputFormat::Text,
            find: Some("payload".into()),
            ..Default::default()
        },
    );
    assert_eq!(full_text.find_result.as_ref().unwrap().total_matches, 1);

    // Full-scope Markdown mode (unbounded AND bounded `--max-bytes 120`).
    for max_bytes in [None, Some(120)] {
        let full_md = pd(
            md,
            &url,
            "text/markdown",
            &ExtractOptions {
                scope: ExtractionScope::Full,
                find: Some("payload".into()),
                max_bytes,
                ..Default::default()
            },
        );
        let fr = full_md.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1, "max_bytes={max_bytes:?} {full_md:?}");
        assert!(!fr.certified_absent, "max_bytes={max_bytes:?} {fr:?}");
        assert!(
            full_md.content.contains("callbacks[i](payload)"),
            "max_bytes={max_bytes:?} {:?}",
            full_md.content
        );
    }

    // Long body forcing bounded windowing (`--max-bytes 120`) + YAML literal fence-like line
    // must not poison body code tracking or strip frontmatter links.
    let long_md = format!(
        "---\ntitle: 'Using callbacks[i](payload)'\nnote: |\n    ```\n---\n\n{}",
        "Body instructions with [docs](https://example.org/docs). ".repeat(20)
    );
    let bounded = pd(
        &long_md,
        &url,
        "text/markdown",
        &ExtractOptions {
            scope: ExtractionScope::Full,
            find: Some("payload".into()),
            max_bytes: Some(120),
            ..Default::default()
        },
    );
    let bfr = bounded.find_result.as_ref().unwrap();
    assert_eq!(bfr.total_matches, 1, "{bounded:?}");
    assert!(!bfr.certified_absent, "{bfr:?}");
    assert!(bounded.content.len() <= 120, "{:?}", bounded.content);
    assert!(
        bounded.content.contains("callbacks[i](payload)"),
        "{:?}",
        bounded.content
    );
    // Body link destination is still hidden from visible search even after frontmatter with ```.
    let body_url = pd(
        &long_md,
        &url,
        "text/markdown",
        &ExtractOptions {
            scope: ExtractionScope::Full,
            find: Some("example.org".into()),
            ..Default::default()
        },
    );
    assert_eq!(
        body_url.find_result.as_ref().unwrap().total_matches,
        0,
        "YAML frontmatter triple backticks must not open a Markdown code fence: {body_url:?}"
    );
}

#[test]
fn round9_optimistic_snippet_packing_frontmatter_protection_and_literal_spaces() {
    let url = url::Url::parse("https://example.org/code.md").unwrap();

    // 1. Astra P1-3: Round 8 2-match code fixture fits completely inside `--max-bytes 100`
    //    without false footer truncation.
    let mut two_match_md = String::from("```js\ncallbacks[i](payload);\n");
    for _ in 0..30 {
        two_match_md.push_str("let p = 1;\n");
    }
    two_match_md.push_str("handlers[i](payload);\n```");
    let tight = pd(
        &two_match_md,
        &url,
        "text/markdown",
        &ExtractOptions {
            include_links: false,
            find: Some("payload".into()),
            max_bytes: Some(100),
            ..Default::default()
        },
    );
    let tight_fr = tight.find_result.as_ref().unwrap();
    assert_eq!(tight_fr.total_matches, 2, "{tight:?}");
    assert!(!tight_fr.expanded, "{tight:?}");
    assert!(
        !tight.truncated,
        "84-byte result must not falsely truncate under 100-byte budget:\n{}",
        tight.content
    );
    assert!(tight.content.len() <= 100, "len={}", tight.content.len());
    assert!(
        tight.content.contains("`callbacks[i](payload);`")
            && tight.content.contains("`handlers[i](payload);`"),
        "{}",
        tight.content
    );
    assert_eq!(tight_fr.matches.len(), 2, "{tight_fr:?}");

    // When a 3rd match genuinely overflows budget, rollback trims just enough lines so the
    // accurate truncation footer fits within budget.
    let mut three_match_md = String::from("```js\ncallbacks[i](payload);\n");
    for _ in 0..20 {
        three_match_md.push_str("let p = 1;\n");
    }
    three_match_md.push_str("handlers[i](payload);\n");
    for _ in 0..20 {
        three_match_md.push_str("let q = 2;\n");
    }
    three_match_md.push_str(&format!(
        "const long_handler_{} = handlers[j](payload);\n```",
        "x".repeat(60)
    ));
    let rolled = pd(
        &three_match_md,
        &url,
        "text/markdown",
        &ExtractOptions {
            include_links: false,
            find: Some("payload".into()),
            max_bytes: Some(140),
            ..Default::default()
        },
    );
    let rolled_fr = rolled.find_result.as_ref().unwrap();
    assert!(rolled.truncated, "{rolled:?}");
    assert!(
        rolled.content.len() <= 140,
        "len={}: {}",
        rolled.content.len(),
        rolled.content
    );
    assert!(
        rolled
            .content
            .contains("_Showing 1 of 3 snippets (3 total matches; truncated to 140 bytes)._"),
        "expected rollback to 1 snippet + accurate footer:\n{}",
        rolled.content
    );
    assert_eq!(rolled_fr.matches.len(), 1, "{rolled_fr:?}");

    // 2. Astra P1-4: Multi-field YAML frontmatter snippets are protected as inline code so
    //    re-extracting with `--no-links` retains both `payload` occurrences.
    let fm_md = format!(
    "---\ntitle: \"Using callbacks[i](payload)\"\ndescription: \"Try handlers[j](payload)\"\nnotes: \"{}\"\n---\n\nBody text.",
    "n".repeat(500)
);
    let fm_doc = pd(
        &fm_md,
        &url,
        "text/markdown",
        &ExtractOptions {
            scope: ExtractionScope::Full,
            find: Some("payload".into()),
            max_bytes: Some(220),
            ..Default::default()
        },
    );
    let fm_fr = fm_doc.find_result.as_ref().unwrap();
    assert_eq!(fm_fr.total_matches, 2, "{fm_doc:?}");
    assert!(!fm_fr.expanded, "{fm_doc:?}");
    assert!(!fm_doc.truncated, "{fm_doc:?}");
    assert!(
        fm_doc
            .content
            .contains("`title: \"Using callbacks[i](payload)\"`")
            && fm_doc
                .content
                .contains("`description: \"Try handlers[j](payload)\"`"),
        "YAML frontmatter snippets must be protected in backticks:\n{}",
        fm_doc.content
    );
    let fm_reextracted = pd(
        &fm_doc.content,
        &url,
        "text/markdown",
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    );
    assert!(
        fm_reextracted.content.contains("callbacks[i](payload)")
            && fm_reextracted.content.contains("handlers[j](payload)"),
        "re-extracting YAML frontmatter snippets under --no-links lost payload:\n{}",
        fm_reextracted.content
    );

    // 3. Astra P2-1: Code snippets matching `"two  spaces"` preserve consecutive spaces.
    let mut spaces_md = String::from("```txt\nalpha two  spaces one\n");
    for _ in 0..30 {
        spaces_md.push_str("filler line\n");
    }
    spaces_md.push_str("beta two  spaces two\n```");
    let spaces_doc = pd(
        &spaces_md,
        &url,
        "text/markdown",
        &o_find("two  spaces", Some(150)),
    );
    let spaces_fr = spaces_doc.find_result.as_ref().unwrap();
    assert_eq!(spaces_fr.total_matches, 2, "{spaces_doc:?}");
    assert!(!spaces_fr.expanded, "{spaces_doc:?}");
    assert!(
        spaces_doc.content.contains("`alpha two  spaces one`")
            && spaces_doc.content.contains("`beta two  spaces two`"),
        "literal code snippets must preserve consecutive spaces:\n{}",
        spaces_doc.content
    );
}

#[test]
fn round10_exact_snippet_budgeting_and_inline_code_snippet_protection() {
    let url = url::Url::parse("https://example.org/log").unwrap();

    // 1. 800 `ERR 000..799` lines + 200 normal lines under `text/plain` total 8,029 rendered bytes,
    //    which fit completely inside an 8,192-byte budget without false truncation.
    let mut log_body = String::new();
    for i in 0..800 {
        log_body.push_str(&format!("ERR {i:03}\n"));
    }
    for i in 0..200 {
        log_body.push_str(&format!("normal line {i:03} with extra padding text\n"));
    }
    let log_doc = pd(&log_body, &url, "text/plain", &o_find("ERR", Some(8192)));
    let log_fr = log_doc.find_result.as_ref().unwrap();
    assert_eq!(log_fr.total_matches, 800, "{log_fr:?}");
    assert!(!log_doc.truncated, "len={}", log_doc.content.len());
    assert!(log_doc.content.len() <= 8192);
    assert_eq!(log_doc.content.matches("\n- ERR ").count(), 800);
    assert!(log_doc.content.contains("- ERR 799"));

    // 2. Inline code spans on prose lines preserve interior multi-space runs in snippet fallback.
    let mut inline_spaces = String::from("Lead `alpha two  spaces one` end.\n");
    for _ in 0..15 {
        inline_spaces.push_str("Filler prose line inside the same paragraph block.\n");
    }
    inline_spaces.push_str("Tail `beta two  spaces two` end.\n");
    let inline_spaces_doc = pd(
        &inline_spaces,
        &url,
        "text/markdown",
        &o_find("two  spaces", Some(150)),
    );
    let inline_spaces_fr = inline_spaces_doc.find_result.as_ref().unwrap();
    assert_eq!(inline_spaces_fr.total_matches, 2, "{inline_spaces_doc:?}");
    assert!(!inline_spaces_fr.expanded, "{inline_spaces_doc:?}");
    assert!(!inline_spaces_doc.truncated, "{inline_spaces_doc:?}");
    assert!(
        inline_spaces_doc
            .content
            .contains("`alpha two  spaces one`")
            && inline_spaces_doc.content.contains("`beta two  spaces two`"),
        "inline code spans in prose snippets must preserve multi-space runs:\n{}",
        inline_spaces_doc.content
    );

    // 3. Long inline-code spans exceeding `MAX_FIND_SNIPPET_BYTES` whose snippet window clips
    //    opening/closing backticks must rewrap in backticks so `--no-links` keeps both hits.
    let pad = "x".repeat(160);
    let long_inline = format!(
    "See `{pad} callbacks[i](payload) {pad}` first.\n\nSee `{pad} handlers[j](payload) {pad}` second.\n"
);
    let clipped_doc = pd(
        &long_inline,
        &url,
        "text/markdown",
        &ExtractOptions {
            include_links: false,
            find: Some("payload".into()),
            max_bytes: Some(600),
            ..Default::default()
        },
    );
    let clipped_fr = clipped_doc.find_result.as_ref().unwrap();
    assert_eq!(clipped_fr.total_matches, 2, "{clipped_doc:?}");
    assert!(!clipped_fr.expanded, "{clipped_doc:?}");
    assert!(!clipped_doc.truncated, "{clipped_doc:?}");
    let clipped_reextracted = pd(
        &clipped_doc.content,
        &url,
        "text/markdown",
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    );
    assert!(
        clipped_reextracted
            .content
            .contains("callbacks[i](payload)")
            && clipped_reextracted.content.contains("handlers[j](payload)"),
        "re-extracting clipped inline-code snippets under --no-links lost payload:\n{}",
        clipped_reextracted.content
    );

    // 4. An earlier inline-code span straddled by `win_start` must not leave a stray closing
    //    backtick that inverts backtick parity around `callbacks[i](payload)` / `handlers[j](payload)`.
    let earlier_code = "z".repeat(220);
    let straddled = format!(
    "`{earlier_code}` prose `lead callbacks[i](payload) tail`\n\n`{earlier_code}` prose `lead handlers[j](payload) tail`\n"
);
    let prose_clipped = pd(
        &straddled,
        &url,
        "text/markdown",
        &ExtractOptions {
            include_links: false,
            find: Some("payload".into()),
            max_bytes: Some(250),
            ..Default::default()
        },
    );
    assert_eq!(prose_clipped.find_result.as_ref().unwrap().total_matches, 2);
    assert!(!prose_clipped.truncated, "{prose_clipped:?}");
    let prose_reextracted = pd(
        &prose_clipped.content,
        &url,
        "text/markdown",
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    );
    assert!(
        prose_reextracted.content.contains("callbacks[i](payload)")
            && prose_reextracted.content.contains("handlers[j](payload)"),
        "re-extracting straddled inline-code snippets lost payload:\n{}",
        prose_reextracted.content
    );
}

#[test]
fn find_surfaces_enclosing_parent_heading_context_and_respects_budget() {
    let md = "\
# Struct HashMap

## Methods

### impl<K, V> HashMap<K, V>

#### fn reserve(&mut self, additional: usize)

Reserves capacity for at least `additional` more elements.

#### fn try_reserve(&mut self, additional: usize)

Tries to reserve capacity without aborting on OOM.

### impl<K, V> Extend<(K, V)> for HashMap<K, V>

#### fn extend_reserve(&mut self, additional: usize)

Reserves space before extending the map with unique_marker_extend.

## Flat Overview

Top-level section mentioning flat_only_marker once.
";

    // 1. Single match in deep subsection includes enclosing level>=2 parent heading and parent > leaf label.
    let single = md_find(md, "unique_marker_extend", Some(4096));
    assert!(single.result.expanded);
    assert!(!single.truncated);
    assert!(
        single.content.starts_with(
            "### impl<K, V> Extend<(K, V)> for HashMap<K, V>\n\n#### fn extend_reserve"
        ),
        "expected enclosing impl heading above expanded leaf:\n{}",
        single.content
    );
    assert_eq!(
    single.result.matches[0].section.as_deref(),
    Some("impl<K, V> Extend<(K, V)> for HashMap<K, V> > fn extend_reserve(&mut self, additional: usize)")
);

    // 2. Multi-match across sibling methods deduplicates shared parent heading and surfaces distinct impl blocks.
    let multi = md_find(md, "reserve", Some(4096));
    assert!(multi.result.expanded);
    assert!(!multi.truncated);
    assert_eq!(
        multi
            .content
            .matches("### impl<K, V> HashMap<K, V>")
            .count(),
        1,
        "shared parent heading should appear once:\n{}",
        multi.content
    );
    assert_eq!(
        multi
            .content
            .matches("### impl<K, V> Extend<(K, V)> for HashMap<K, V>")
            .count(),
        1,
        "distinct parent heading should appear once:\n{}",
        multi.content
    );

    // 3. Tight budget where leaf fits without parent gracefully omits parent without truncating.
    let leaf_only = "#### fn extend_reserve(&mut self, additional: usize)\n\nReserves space before extending the map with unique_marker_extend.";
    let tight = md_find(md, "unique_marker_extend", Some(leaf_only.len() + 4));
    assert!(tight.result.expanded, "{}", tight.content);
    assert!(!tight.truncated, "{}", tight.content);
    assert!(tight.content.contains("unique_marker_extend"));
    assert!(tight.content.len() <= leaf_only.len() + 4);

    // 4. Flat ## under # H1 does not prepend redundant H1 document title.
    let flat = md_find(md, "flat_only_marker", Some(4096));
    assert!(
        !flat.content.contains("# Struct HashMap"),
        "{}",
        flat.content
    );
    assert_eq!(
        flat.result.matches[0].section.as_deref(),
        Some("Flat Overview")
    );
}

#[test]
fn joint_definitions_require_a_shared_scope_and_complete_clauses() {
    let doc = "# Disk\n\n## read_record\n\nReads a record.\n\n# Cache\n\n## take_record\n\nRemoves a record.";
    let (_, sections) = split_sections(doc);
    assert!(FocusSelection::joint_definitions(
        &sections,
        &[3, 1],
        &[false, true, false, true],
        "",
        64,
        512
    )
    .is_none());

    let doc = format!("# Records\n\n## read_record\n\nSince v2.1.\n\n{}\n\n### Errors\n\nAn invalid cursor ends the transaction.\n\n## take_record\n\nRemove the record and take ownership.\n\n### Errors\n\nA missing record returns ownership to the caller.", "More about the storage format. ".repeat(10));
    for cap in (350..=610).step_by(5) {
        let (text, _) = focused_projection(
            &doc,
            "read_record v2.1 take_record missing record returns ownership",
            cap,
            true,
        )
        .unwrap();
        let shown = text.split(COLLAPSED_PREFIX).next().unwrap();
        assert!(text.len() <= cap);
        assert!(
            shown.contains("## read_record\n\nSince v2.1.")
                && shown.contains(
                    "### take_record > Errors\n\nA missing record returns ownership to the caller."
                ),
            "{cap}: {text}"
        );
    }
}

#[test]
fn joint_definitions_do_not_trade_away_an_escaped_literal() {
    let doc = r"# Storage operations

Methods available on an open database handle.

## read\_record()

Since v2.1.

Read a record without changing its owner.

The archive\_tag field means the caller can continue to use the same transaction after inspecting the result. Keep the transaction open until the last outstanding read completes. A read operation observes a consistent database snapshot and callers may share this snapshot with other outstanding operations.

### Errors

An invalid cursor ends the transaction.

## take\_record()

Remove the record and take ownership.

### Errors

A missing record returns ownership to the caller.";
    let query = "read_record v2.1 take_record missing record returns ownership archive_tag";
    let (text, shortened) = focused_projection(doc, query, 545, true).unwrap();
    assert!(shortened && text.len() <= 545);
    assert!(
        text.split(COLLAPSED_PREFIX)
            .next()
            .unwrap()
            .contains(r"archive\_tag"),
        "{text}"
    );
}

#[test]
fn pass4_comment_frontmatter_leaks_wide_backticks_and_tokenizer_parity() {
    use std::time::{Duration, Instant};

    // 1. Section body starting with `---\nVersion: 2\n<!-- hidden -->\n---` must strip comment.
    let md_hr = "## Startup\n\n---\nVersion: 2\n<!-- hidden -->\n---";
    let (_, secs_hr) = split_sections(md_hr);
    assert_eq!(secs_hr.len(), 1);
    assert!(
        !secs_hr[0].body.contains("hidden"),
        "hidden comment leaked: {:?}",
        secs_hr[0].body
    );
    assert!(
        secs_hr[0].body.contains("Version: 2"),
        "{:?}",
        secs_hr[0].body
    );

    // 2. Comment spanning heading into fake frontmatter block must be stripped completely.
    let md_span = "## Topic <!--\n---\nkey: concealed\n---\n-->\n\nVisible prose.";
    let (_, secs_span) = split_sections(md_span);
    assert_eq!(secs_span.len(), 1);
    assert!(
        !secs_span[0].body.contains("concealed"),
        "concealed comment leaked: {:?}",
        secs_span[0].body
    );
    assert!(
        secs_span[0].body.contains("Visible prose."),
        "{:?}",
        secs_span[0].body
    );

    // 3. Wide line with inline backticks and many hits stays linear.
    let wide = format!("{} `note`", "x ".repeat(25_000));
    let t0 = Instant::now();
    let res = md_find(&wide, "x", Some(512));
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "wide backtick find took {:?}",
        t0.elapsed()
    );
    assert!(res.result.total_matches >= 25_000);

    // 4. Huge parent heading with many matching children normalizes parent once.
    let mut big_doc = format!("## {}\n", "ParentWord ".repeat(300));
    for i in 0..40 {
        big_doc.push_str(&format!("\n### Child {i}\n\nmatch_token here\n"));
    }
    let out = md_find(&big_doc, "match_token", Some(512));
    assert_eq!(out.result.total_matches, 40);
    assert!(out.result.matches.iter().all(|m| m
        .section
        .as_deref()
        .is_some_and(|s| s.contains("ParentWord"))));

    // 5. Differential test: ASCII fast path in `scan_words` matches Unicode `char_indices` path.
    let samples = [
        "hello world foo_bar baz-qux camelCase HTTPServer",
        "don't can't user@example.com https://a.b/c?x=1&y=2",
        "v1.2.3 ./.config .hidden 2024-05-06 --flag=val a::b/c+d",
        "UPPER lower MiXeD 123 4567890 ___ --- ... :::",
        "日本語とEnglishの混在 café résumé naïve",
    ];
    let reference_scan_words = |text: &str, query: bool| -> Vec<(usize, usize, String)> {
        let mut out = Vec::new();
        let mut lower_buf = String::new();
        let mut emit = |s: usize, e: usize, term: &str| {
            out.push((s, e, term.to_owned()));
            ControlFlow::Continue(())
        };
        let mut start = None;
        for (index, ch) in text.char_indices() {
            if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':' | '/' | '+' | '=') {
                start.get_or_insert(index);
            } else if let Some(begin) = start.take() {
                let _ = emit_identifier_tokens(
                    &text[begin..index],
                    begin,
                    query,
                    &mut lower_buf,
                    &mut emit,
                );
            }
        }
        if let Some(begin) = start {
            let _ = emit_identifier_tokens(&text[begin..], begin, query, &mut lower_buf, &mut emit);
        }
        out
    };
    for sample in samples {
        for query in [false, true] {
            let mut fast = Vec::new();
            let mut lower_buf = String::new();
            let _ = scan_words(sample, 0, query, &mut lower_buf, &mut |s, e, t| {
                fast.push((s, e, t.to_owned()));
                ControlFlow::Continue(())
            });
            assert_eq!(
                fast,
                reference_scan_words(sample, query),
                "sample={sample:?} query={query}"
            );
        }
    }
}

#[test]
fn technical_compound_queries_stay_anchored_without_over_anchoring_prose() {
    // Scoped identifiers and CLI flags are intentionally NOT strict atomic literals:
    // real docs (rustdoc/Doxygen/Sphinx/MDN/CLI manuals) frequently split `Type` from
    // `method` or `--flag <mode>` from its value across headings and prose.
    for non_atomic in [
        "--tls-verify=strict",
        "--filter",
        "--config=/etc/app.conf",
        "--threshold=0.5",
        "--max_bytes=1024",
        "--color-bg",
        "PoolOptions::with_idle_timeout",
        "std::sync::Mutex",
        "_internal::helper",
        "---",
        "--",
        "--=",
        "--foo=",
        "--a",
        "--foo-",
        "--foo--bar",
        "--filter='tag'",
        "foo--bar",
        "-v",
        "sync-index",
        "non-technical",
        "note:",
        "note:foo",
        "12:30",
        "fe80::1",
        "2001::db8",
        "::",
        "foo::",
        "::foo",
        "a::::b",
        "a::b/c+d",
        "PoolOptions::with_idle_timeout(x)",
        "https://example.com",
    ] {
        assert!(
            !atomic_identifier(non_atomic),
            "unexpected atomic: {non_atomic}"
        );
    }

    let (_, extracted) = extract_query_literals(
        "note: foo --tls-verify=strict PoolOptions::with_idle_timeout --- --foo= non-technical 2001::1",
    );
    assert!(extracted.is_empty(), "unexpected literals: {extracted:?}");

    // Positive: compound technical query stays anchored via existing atomic literals
    // (`ClientType`, `v1.2`) and `unexpanded_scoring_term_count <= MAX_ANCHOR_TERMS`,
    // dropping unrelated subword sections even when the H1 title contains `ClientType`.
    let doc = "# ClientType Reference\n\n\
        ## Worker Pool Group 1\n\n\
        Pool options control worker timeout, strict verification, and alpha scheduling.\n\n\
        ## Worker Pool Group 2\n\n\
        TLS verify settings govern listener pools and beta gamma epsilon queues.\n\n\
        ## Target Migration\n\n\
        ClientType v1.2 requires --mode=strict and Mod::configure_timeout.";
    for query in [
        "ClientType v1.2 --mode=strict Mod::configure_timeout",
        "alpha-beta gamma-delta epsilon-zeta ClientType v1.2 --mode=strict Mod::configure_timeout",
    ] {
        if query.starts_with("alpha-beta") {
            assert!(
                scoring_terms(query).len() > MAX_ANCHOR_TERMS,
                "precondition: subword expansion should exceed MAX_ANCHOR_TERMS"
            );
        }
        let (focused, truncated) = focused_projection(doc, query, 16_000, true).unwrap();
        assert!(!truncated, "{query}: {focused}");
        assert!(
            focused.contains("## Target Migration")
                && focused.contains("--mode=strict")
                && focused.contains("Mod::configure_timeout")
                && !focused.contains("## Worker Pool Group 1")
                && !focused.contains("## Worker Pool Group 2"),
            "{query}: {focused}"
        );
    }

    // Inverse for H1 umbrella guard: when no descendant holds a direct anchor match,
    // an H1 anchor still retains matching child subsections.
    let h1_only_doc = "# ClientType Reference\n\n\
        ## Worker Pool Group 1\n\n\
        Pool options control worker timeout.\n\n\
        ## Worker Pool Group 2\n\n\
        Listener pools control queue depth.";
    let (h1_child, h1_trunc) =
        focused_projection(h1_only_doc, "ClientType pool", 16_000, true).unwrap();
    assert!(!h1_trunc, "{h1_child}");
    assert!(
        h1_child.contains("## Worker Pool Group 1") && h1_child.contains("## Worker Pool Group 2"),
        "expected matching children under H1 anchor when no child is anchored:\n{h1_child}"
    );

    // Split-doc positive: rustdoc-style scoped symbol and CLI flag/value separated in docs
    // must still rank cleanly instead of returning NoMatch or MissingLiteral.
    let rustdoc = "# Struct OnceLock\n\n\
        A synchronization primitive which can nominally be written to only once.\n\n\
        ## pub fn new() -> OnceLock<T>\n\n\
        Creates a new empty cell.\n\n\
        ## pub fn get_or_init<F>(&self, f: F) -> &T\n\n\
        Gets the contents of the cell, initializing it with `f` if empty.";
    let rustdoc_res = finish_plain(
        rustdoc,
        &o_focus("OnceLock::get_or_init", Some(16_000)),
        false,
    );
    assert_eq!(rustdoc_res.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(rustdoc_res.warning.is_none());
    assert!(
        rustdoc_res.content.contains("pub fn get_or_init"),
        "expected get_or_init section:\n{}",
        rustdoc_res.content
    );

    let cli_doc = "# Options\n\n\
        ## --retries <n>\n\n\
        Number of retry attempts before failing.\n\n\
        ## --tls-verify <mode>\n\n\
        Controls TLS verification. Pass strict to reject untrusted certificates.";
    let cli_res = finish_plain(
        cli_doc,
        &o_focus("--tls-verify=strict", Some(16_000)),
        false,
    );
    assert_eq!(cli_res.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(cli_res.warning.is_none());
    assert!(
        cli_res.content.contains("--tls-verify <mode>") && cli_res.content.contains("strict"),
        "expected --tls-verify section:\n{}",
        cli_res.content
    );

    // Inverse: prose queries with > 6 ordinary words or ordinary punctuation never trigger
    // spurious MissingLiteral or over-anchor away relevant sections.
    let prose_doc = "## Overview\n\n\
        Note explains scheduling across multiple regions and ordinary migration trade-offs.\n\n\
        ## Client Section\n\n\
        ClientPool handles retries across multiple regions and migration schedules.";
    let punctuation_prose = finish_plain(
        prose_doc,
        &o_focus(
            "See note:foo at 12:30 with non-technical --- notes -- and 2001::1",
            Some(16_000),
        ),
        false,
    );
    assert_eq!(punctuation_prose.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(punctuation_prose.warning.is_none());

    let long_prose = finish_plain(
        prose_doc,
        &o_focus(
            "note: explain how non-technical prose handles ClientPool retries across multiple regions and schedules",
            Some(16_000),
        ),
        false,
    );
    assert_eq!(long_prose.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(
        long_prose.content.contains("## Client Section")
            && long_prose.content.contains("## Overview"),
        "long prose query should remain unanchored:\n{}",
        long_prose.content
    );
}

#[test]
fn breadcrumb_section_selectors_resolve_find_paths_and_disambiguate_duplicates() {
    let url = url::Url::parse("https://example.org/datasheet.pdf").unwrap();
    let md = "\
# LPC1769 Product Data Sheet

## Page 45

### 9. Limiting values

Storage temperature: -65 to +150 C.

### Table 6

Page 45 limiting table body.

## Page 72

### Table 6

Page 72 electrical table body.

## Literal A > B Heading

Literal greater-than heading body.
";

    // 1. Breadcrumb emitted by `--find` (`Page 45 > 9. Limiting values`) matches directly.
    let direct = pd(
        md,
        &url,
        "text/markdown",
        &ExtractOptions {
            sections: vec!["Page 45 > 9. Limiting values".to_string()],
            ..Default::default()
        },
    );
    assert!(direct.section_matches[0].matched, "{direct:?}");
    assert!(direct
        .content
        .contains("Storage temperature: -65 to +150 C."));
    assert!(!direct.content.contains("Page 72 electrical table body."));

    // 2. Duplicate subheading (`Table 6`) disambiguated cleanly by parent breadcrumb.
    let p72 = pd(
        md,
        &url,
        "text/markdown",
        &ExtractOptions {
            sections: vec!["Page 72 > Table 6".to_string()],
            ..Default::default()
        },
    );
    assert!(p72.section_matches[0].matched, "{p72:?}");
    assert!(p72.content.contains("Page 72 electrical table body."));
    assert!(!p72.content.contains("Page 45 limiting table body."));

    // 3. Ellipsis-truncated breadcrumb from `--find` (`Page 45 > 9. Limiting…`) matches by prefix.
    let trunc = pd(
        md,
        &url,
        "text/markdown",
        &ExtractOptions {
            sections: vec!["Page 45 > 9. Limiting…".to_string()],
            ..Default::default()
        },
    );
    assert!(trunc.section_matches[0].matched, "{trunc:?}");
    assert!(trunc
        .content
        .contains("Storage temperature: -65 to +150 C."));

    // 4. Literal heading containing ` > ` still matches directly with top priority.
    let literal = pd(
        md,
        &url,
        "text/markdown",
        &ExtractOptions {
            sections: vec!["Literal A > B Heading".to_string()],
            ..Default::default()
        },
    );
    assert!(literal.section_matches[0].matched, "{literal:?}");
    assert!(literal
        .content
        .contains("Literal greater-than heading body."));

    // 5. Inverse: non-existent parent breadcrumb fails cleanly instead of returning wrong page.
    let wrong_parent = pd(
        md,
        &url,
        "text/markdown",
        &ExtractOptions {
            sections: vec!["Page 99 > Table 6".to_string()],
            ..Default::default()
        },
    );
    assert!(!wrong_parent.section_matches[0].matched, "{wrong_parent:?}");
    assert!(wrong_parent.warning.is_some());
}
