//! Frozen, offline perturbation panel from docs/45. All inputs are local HTML.
use super::*;
use pleb::extract::html_tree::{Html, NodeRef};
use pleb::fetch::{extract_offline_utf8, sha256_hex, OfflineExtractResult};
use pulldown_cmark::{Event, Parser, Tag};
use std::collections::BTreeMap;

const PANEL: &str = include_str!("wave2.txt");
const NAV: &str =
    r#"<nav aria-label="Site"><a href="/wave2-nav">WAVE2NAV</a> <a href="/map">Map</a></nav>"#;
const CHROME: &str = r#"<footer><p>WAVE2FOOTER</p><a href="/policy">Site policy</a></footer>"#;
const LEDGER: &str = "frontier_article_nested_sheets_kept";
const REVIEW: &str = "frontier_article_bare_body_not_hijacked_by_box_div";
const MEMBERS: &str = "frontier_article_member_list_beside_description";
const RESULTS: &str = "frontier_article_linked_result_rows_kept";

// Check edit sites against the parsed trees. A literal "<p>" in script text,
// an implicitly closed paragraph or HTML5 reparenting must not masquerade as a loss.
fn check_wrappers(before: NodeRef<'_>, mut after: NodeRef<'_>) {
    if before.value().as_element().is_some_and(|e| e.name() == "p") {
        assert_eq!(after.value().as_element().unwrap().name(), "div");
        assert_eq!(after.children().count(), 1);
        after = after.first_child().unwrap();
    }
    assert_eq!(before.value(), after.value());
    assert_eq!(before.children().count(), after.children().count());
    for (old, new) in before.children().zip(after.children()) {
        check_wrappers(old, new);
    }
}

fn variants(html: &str, scope: ExtractionScope) -> Vec<(&'static str, String)> {
    let mut cases = vec![("original", html.to_owned())];
    // Deliberately restricted to the balanced, lower-case markup in the frozen panel.
    let wrapped = html
        .replace("<p>", "<div><p>")
        .replace("<p ", "<div><p ")
        .replace("</p>", "</p></div>");
    if wrapped != html {
        check_wrappers(
            Html::parse_document(html).tree.root(),
            Html::parse_document(&wrapped).tree.root(),
        );
        cases.push(("paragraphs", wrapped));
    }
    // Full scope may intentionally retain navigation and unrelated chrome.
    if scope != ExtractionScope::Full {
        let start = html
            .find("<body")
            .map_or(0, |pos| pos + html[pos..].find('>').unwrap() + 1);
        let end = html.rfind("</body>").unwrap_or(html.len());
        assert!(start < end && !html.contains("WAVE2"));
        for (name, at, block) in [
            ("nav_before", start, NAV),
            ("nav_after", end, NAV),
            ("footer", end, CHROME),
        ] {
            let mut changed = html.to_owned();
            changed.insert_str(at, block);
            cases.push((name, changed));
        }
    }
    cases
}

// Keep the resolved destination as well as its label, and source bytes for
// whitespace-sensitive code. A reference definition can change outside the span.
fn structure(md: &str) -> Vec<(Event<'_>, &str)> {
    Parser::new(md)
        .into_offset_iter()
        .filter(|(event, _)| {
            matches!(
                event,
                Event::Start(
                    Tag::Heading { .. }
                        | Tag::List(_)
                        | Tag::Item
                        | Tag::Link { .. }
                        | Tag::Image { .. }
                        | Tag::CodeBlock(_)
                ) | Event::Code(_)
            )
        })
        .map(|(event, span)| (event, &md[span]))
        .collect()
}

// Return (any change, change outside the recorded loss). The wrapped review
// loses one real H1 even though its synthesized page title survives.
fn compare_structure(base: &str, output: &str, allow_review_h1: bool) -> (bool, bool) {
    let mut expected = structure(base);
    let actual = structure(output);
    if expected == actual {
        return (false, false);
    }
    if allow_review_h1 {
        expected.retain(|(_, source)| source.trim() != "# Timber Bridges of the Upper Valley");
    }
    (true, expected != actual)
}

#[test]
fn structure_controls() {
    let md = "# Report\n\n## Data\n\n- [Table][a]\n  - ![Plot](/img)\n\n~~~py\n  run()\n~~~\n\n[a]: /data\n";
    for (from, to) in [
        ("## Data", "### Data"),
        ("  - !", "- !"),
        ("/data", "/other"),
        ("/img", "/other"),
        ("  run", " run"),
    ] {
        assert_ne!(structure(md), structure(&md.replace(from, to)), "{from}");
    }
    assert_eq!(structure(md), structure(&format!("Intro.\n\n{md}")));
    let review = format!("# Timber Bridges of the Upper Valley\n\n{md}");
    assert_eq!(compare_structure(&review, md, true), (true, false));
    assert_eq!(compare_structure(&review, md, false), (true, true));
    assert_eq!(
        compare_structure(&review, &md.replace("/img", "/other"), true),
        (true, true)
    );
}

// Zero-based positions in the frozen fixture contracts. These are still
// scored as losses. Remove the corresponding allowance at promotion.
fn known_missing(id: &str, scope: ExtractionScope, change: &str) -> &'static [usize] {
    if scope != ExtractionScope::Article {
        return &[];
    }
    match (id, change) {
        (LEDGER, "paragraphs") => &[0, 1, 2, 3],
        (REVIEW, "paragraphs") => &[0, 1, 3],
        (RESULTS, "original" | "paragraphs" | "nav_before" | "nav_after" | "footer") => {
            &[1, 2, 3, 4, 5, 6]
        }
        (MEMBERS, "original" | "paragraphs" | "nav_before" | "nav_after" | "footer") => &[2, 3, 4],
        _ => &[],
    }
}

#[derive(Default, serde::Serialize)]
struct Counts {
    attempts: usize,
    accepted: usize,
    silent: usize,
    needless: usize,
    flagged: usize,
}

impl Counts {
    fn observe(&mut self, accept: bool, lost: bool) {
        self.attempts += 1;
        self.accepted += usize::from(accept);
        self.silent += usize::from(accept && lost);
        self.needless += usize::from(!accept && !lost);
        self.flagged += usize::from(!accept && lost);
    }
}

async fn extract(html: &str, spec: &FixtureSpec, opts: &ExtractOptions) -> OfflineExtractResult {
    let url = Url::parse(spec.final_url.as_ref().unwrap_or(&spec.url)).unwrap();
    extract_offline_utf8(
        html,
        &url,
        spec.content_type.clone().unwrap(),
        opts,
        false,
        false,
        None,
    )
    .await
    .unwrap_or_else(|_| panic!("offline extraction failed for {url}"))
}

#[tokio::test]
async fn wave2_silent_losses() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
    let mut scores = BTreeMap::<String, Counts>::new();
    let mut identities = HashSet::new();
    let mut unexpected = Vec::new();
    let mut inputs = String::new();
    for line in PANEL.lines() {
        let (id, name) = line.split_once(' ').unwrap();
        let path = root.join(format!("{id}.html"));
        let raw = fs::read(&path).unwrap();
        inputs.push_str(&format!("{line} {}\n", sha256_hex(&raw)));
        let (spec, bytes) = parse_fixture(&raw);
        let html = decode_text_bytes(bytes, spec.content_type.as_deref());
        let mut matches = spec.variants.iter().filter(|v| v.name == name);
        let v = matches.next().unwrap_or_else(|| panic!("missing {line}"));
        assert!(matches.next().is_none(), "ambiguous {line}");
        let mut opts = variant_options(v, &path);
        let scopes = if matches!(id, LEDGER | REVIEW | MEMBERS | RESULTS) {
            vec![
                ExtractionScope::Article,
                ExtractionScope::Clean,
                ExtractionScope::Full,
            ]
        } else {
            vec![opts.scope]
        };
        for scope in scopes {
            opts.scope = scope;
            let mut original = None;
            for (change, input) in variants(&html, scope) {
                let key = format!("{id}/{name}/{}/{change}", scope.as_str());
                assert!(identities.insert(key.clone()), "duplicate {key}");
                let output = extract(&input, &spec, &opts).await;
                let repeated = extract(&input, &spec, &opts).await;
                let doc = &output.document;
                assert_eq!(doc.content, repeated.document.content, "{key}");
                assert_eq!(output.content_outcome, repeated.content_outcome, "{key}");
                assert_eq!(doc.warning, repeated.document.warning, "{key}");
                assert_eq!(doc.truncated, repeated.document.truncated, "{key}");
                assert_eq!(doc.title, repeated.document.title, "{key}");
                assert_eq!(doc.ui_gates, repeated.document.ui_gates, "{key}");
                let (missing, _) = ordered_facts(doc, opts.format, &v.expected_substrings);
                let base = original.get_or_insert_with(|| doc.content.clone());
                let allowed = known_missing(id, scope, change);
                let (structural, unexpected_structure) = if opts.format == OutputFormat::Markdown {
                    compare_structure(
                        base,
                        &doc.content,
                        id == REVIEW && allowed.contains(&0) && missing.contains(&0),
                    )
                } else {
                    (false, false)
                };
                let text = normalize_ws(&doc.content).to_ascii_lowercase();
                let combined = combined_outputs(doc, opts.format, scope);
                let leaked = combined.contains("wave2")
                    || v.forbidden_substrings
                        .iter()
                        .any(|s| text.contains(&normalize_ws(s).to_ascii_lowercase()))
                    || v.forbidden_all_outputs_substrings
                        .iter()
                        .any(|s| combined.contains(&s.to_ascii_lowercase()));
                let lost = !missing.is_empty() || structural || leaked;
                let complete = output.content_outcome == ContentOutcome::Complete;
                let clear = complete && !doc.truncated && doc.warning.is_none();
                // Diagnostic policy only. Charge a second extraction per article.
                let agrees = if scope == ExtractionScope::Article {
                    let clean = ExtractOptions {
                        scope: ExtractionScope::Clean,
                        ..opts.clone()
                    };
                    doc.content == extract(&input, &spec, &clean).await.document.content
                } else {
                    true
                };
                let policies = [
                    ("complete", complete),
                    ("clear", clear),
                    ("no_ui", clear && doc.ui_gates.is_empty()),
                    ("agree", clear && agrees),
                ];
                // Omitted rows pass every policy and preserve the protected evidence.
                if lost || policies.iter().any(|(_, accept)| !accept) {
                    eprintln!("[WAVE2-CASE] {key} lost={lost} {policies:?}");
                }
                for (rule, accept) in policies {
                    for slice in ["all", scope.as_str(), change] {
                        scores
                            .entry(format!("{rule}/{slice}"))
                            .or_default()
                            .observe(accept, lost);
                    }
                }
                if lost {
                    let loss =
                        format!("{key} missing={missing:?} structural={structural} leak={leaked}");
                    eprintln!("[WAVE2-LOSS] {loss}");
                    if leaked
                        || unexpected_structure
                        || missing.iter().any(|i| !allowed.contains(i))
                    {
                        unexpected.push(loss);
                    }
                }
            }
        }
    }
    assert_eq!(
        identities.len(),
        579,
        "rebaseline changed panel before comparison"
    );
    let fingerprint = sha256_hex(inputs.as_bytes());
    eprintln!("[WAVE2-INPUTS] {fingerprint}");
    assert_eq!(
        fingerprint, "78f3729e5b7275e95a951d7ace33507b51ee634b7a74a7c154f96a38395535de",
        "changed fixtures or contracts require a paired rebaseline (docs/45 §2)"
    );
    eprintln!("[WAVE2] {}", serde_json::to_string(&scores).unwrap());
    assert!(unexpected.is_empty(), "{}", unexpected.join("\n"));
}
