//! Repairs made before pruning, for pages that keep their main text where
//! the pruner expects boilerplate.

use std::collections::HashMap;

use crate::extract::html_tree::{Html, Node, NodeId, NodeRef};

use super::*;

/// The least visible text that counts as a page's content. A block below it
/// is not repaired, and a main landmark that shows this much without its
/// script-off fallback does not need the fallback.
const CONTENT_TEXT_BYTES: usize = 200;
/// Most blocks of each kind that are measured or parsed in one document.
const MAX_REPAIR_CANDIDATES: usize = 8;

/// Fixes two misplacements inside the main landmark:
///
/// - A `contentinfo` role there that holds most of the landmark's text. The
///   role belongs to the page footer, so here it is a mislabelled container.
/// - A `<noscript>` there whose fallback is the only real text. A script-off
///   reader is the audience that fallback was written for.
pub(super) fn repair_misplaced_content(doc: &mut Html) {
    let mut mislabelled = Vec::new();
    let mut fallbacks = Vec::new();
    let (mut measured, mut parsed) = (0, 0);
    let mut sparse_mains: HashMap<NodeId, bool> = HashMap::new();
    for (node, el) in doc.elements() {
        let footer_role = measured < MAX_REPAIR_CANDIDATES
            && el.name() != "footer"
            && has_role_token(el, &["contentinfo"]);
        let noscript = parsed < MAX_REPAIR_CANDIDATES && el.name() == "noscript";
        if !footer_role && !noscript {
            continue;
        }
        let Some(main) = visible_main_landmark(node) else {
            continue;
        };
        if footer_role {
            measured += 1;
            let own = visible_text_len(node, usize::MAX);
            if own >= CONTENT_TEXT_BYTES && !shows_at_least(main, own.saturating_mul(2)) {
                mislabelled.push(node.id());
            }
            continue;
        }
        let sparse = *sparse_mains
            .entry(main.id())
            .or_insert_with(|| !shows_at_least(main, CONTENT_TEXT_BYTES));
        // The parser keeps `<noscript>` content as raw text.
        let raw: String = node.text().collect();
        if !sparse || text_outside_tags(&raw) < CONTENT_TEXT_BYTES {
            continue;
        }
        parsed += 1;
        let fragment = Html::parse_fragment(&raw);
        if shows_at_least(fragment.root_element(), CONTENT_TEXT_BYTES) {
            fallbacks.push((node.id(), fragment));
        }
    }

    for id in mislabelled {
        if let Some(mut node) = doc.tree.get_mut(id) {
            if let Node::Element(el) = node.value() {
                el.remove_attr("role");
            }
        }
    }
    for (noscript, fragment) in fallbacks {
        graft_before(doc, noscript, fragment.root_element());
        if let Some(mut node) = doc.tree.get_mut(noscript) {
            node.detach();
        }
    }
}

/// The nearest main landmark above `node`, unless something on the way up
/// is hidden.
fn visible_main_landmark(node: NodeRef<'_>) -> Option<NodeRef<'_>> {
    let parent = node.parent()?;
    if is_hidden_or_inert(parent) {
        return None;
    }
    std::iter::once(parent)
        .chain(parent.ancestors())
        .find(|n| n.value().as_element().is_some_and(is_main_landmark))
}

fn visible_text_len(node: NodeRef<'_>, max_bytes: usize) -> usize {
    let mut text = String::new();
    walk_bounded_visible_text(node, max_bytes, &mut text, None, |_| false);
    text.len()
}

/// The walk can stop up to three bytes short of its limit, so it gets slack.
fn shows_at_least(node: NodeRef<'_>, bytes: usize) -> bool {
    visible_text_len(node, bytes.saturating_add(4)) >= bytes
}

/// A cheap upper bound on the text in raw markup, so that an image or
/// tracking fallback is passed over without being parsed.
fn text_outside_tags(raw: &str) -> usize {
    let mut in_tag = false;
    raw.bytes()
        .filter(|&byte| match byte {
            b'<' => {
                in_tag = true;
                false
            }
            b'>' => {
                in_tag = false;
                false
            }
            _ => !in_tag && !byte.is_ascii_whitespace(),
        })
        .count()
}

/// Copies the children of `source`, which lives in another tree, into `doc`
/// as siblings before `anchor`.
fn graft_before(doc: &mut Html, anchor: NodeId, source: NodeRef<'_>) {
    let mut stack: Vec<(NodeRef<'_>, Option<NodeId>)> =
        source.children().rev().map(|child| (child, None)).collect();
    while let Some((node, parent)) = stack.pop() {
        if !matches!(node.value(), Node::Element(_) | Node::Text(_)) {
            continue;
        }
        let id = doc.tree.orphan(node.value().clone()).id();
        match parent {
            Some(parent) => {
                if let Some(mut parent) = doc.tree.get_mut(parent) {
                    parent.append_id(id);
                }
            }
            None => {
                if let Some(mut anchor) = doc.tree.get_mut(anchor) {
                    anchor.insert_id_before(id);
                }
            }
        }
        for child in node.children().rev() {
            stack.push((child, Some(id)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::ExtractionScope;

    fn clean_text(html: &str) -> String {
        ParsedHtml::parse(html).into_plain_text(ExtractionScope::Clean)
    }

    #[test]
    fn footer_role_in_main_is_kept_only_when_it_holds_most_of_the_text() {
        let body = "The harbour tram runs every eight minutes. ".repeat(12);
        let page = |main: &str, after: &str| {
            format!("<html><body><main><h1>Getting around</h1>{main}</main>{after}</body></html>")
        };

        let kept = clean_text(&page(
            &format!(
                "<div role=contentinfo><p>{body}</p></div>\
                 <div role=contentinfo><p>Was this page helpful?</p></div>"
            ),
            "<div role=contentinfo><p>Press office</p></div>",
        ));
        assert!(kept.contains("harbour tram"), "{kept}");
        assert!(!kept.contains("Was this page helpful"), "{kept}");
        assert!(!kept.contains("Press office"), "{kept}");

        // The role is trusted at page level, on a footer element, and when hidden.
        for dropped in [
            page(
                "<p>Short.</p>",
                &format!("<div role=contentinfo><p>{body}</p></div>"),
            ),
            page(
                &format!("<footer role=contentinfo><p>{body}</p></footer>"),
                "",
            ),
            page(
                &format!("<div role=contentinfo hidden><p>{body}</p></div>"),
                "",
            ),
            // Too little text to be the page.
            page("<div role=contentinfo><p>The harbour tram.</p></div>", ""),
            page(
                &format!(
                    "<p>{}</p><div role=contentinfo><p>{body}</p></div>",
                    "Ferries leave from Pier 4 at ten past each hour. ".repeat(12)
                ),
                "",
            ),
        ] {
            let text = clean_text(&dropped);
            assert!(!text.contains("harbour tram"), "{dropped}\n{text}");
        }
    }

    #[test]
    fn script_off_fallback_is_used_only_when_main_shows_nothing_else() {
        let policy = "You have 21 days from delivery to send an item back. ".repeat(6);
        let notice = "Turn on JavaScript to track an order and to save a cart. ".repeat(6);
        let fallback = format!("<h2>Returns</h2><p>{policy}</p><ul><li>Opened earbuds</li></ul>");

        let used = clean_text(&format!(
            "<html><body><nav>Shop</nav><div role=main><noscript>{fallback}</noscript></div>\
             <footer>Terms</footer></body></html>"
        ));
        assert!(used.contains("21 days from delivery"), "{used}");
        assert!(used.contains("Opened earbuds"), "{used}");

        let pixel = format!(
            "<img height=1 width=1 alt='' src='https://metrics.example.com/px?{}'>",
            "e=noscript&".repeat(30)
        );
        for unused in [
            // Main already has its text, so the notice is not content.
            format!("<main><p>{policy}</p><noscript><p>{notice}</p></noscript></main>"),
            // Outside the main landmark.
            format!("<noscript><p>{notice}</p></noscript><main></main>"),
            format!("<div><noscript><p>{notice}</p></noscript></div>"),
            // Too short to be the page.
            "<main><noscript><p>Turn on JavaScript to see comments.</p></noscript></main>".into(),
            // Long markup that shows no text.
            format!("<main><noscript>{pixel}</noscript></main>"),
            // A hidden landmark stays hidden.
            format!("<main hidden><noscript><p>{notice}</p></noscript></main>"),
        ] {
            let text = clean_text(&format!("<html><body>{unused}</body></html>"));
            assert!(!text.contains("Turn on JavaScript"), "{unused}\n{text}");
            assert!(!text.contains("metrics.example.com"), "{unused}\n{text}");
        }
    }

    #[test]
    fn script_off_fallback_does_not_change_shell_detection() {
        let notice = "This application needs a browser with scripting turned on. ".repeat(6);
        let shell = format!(
            "<html><body><main id=root><noscript><p>{notice}</p></noscript></main>\
             <script src=/app.js></script></body></html>"
        );
        assert_eq!(ParsedHtml::parse(&shell).text_metrics().visible_text_len, 0);
        assert!(crate::classify::detect_js_shell(&shell).is_some());
        // The reader of an unrendered shell still gets what the page says.
        assert!(clean_text(&shell).contains("needs a browser with scripting"));
    }
}
