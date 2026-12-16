use std::collections::HashMap;

use crate::extract::html_tree::{Html, Node, NodeId, NodeRef};
use crate::extract::ExtractionScope;

use super::*;

pub(crate) fn select_root_id(
    doc: &Html,
    mode: ExtractionScope,
    metrics: &HashMap<NodeId, NodeMetrics>,
) -> NodeId {
    let body_id = body_or_root_id(doc);

    if mode != ExtractionScope::Article {
        return body_id;
    }
    select_article_landmark_id(doc, metrics, body_id)
}

/// A div wrapping one paragraph contributes the same direct prose as the
/// paragraph itself. Whitespace and comments do not make it a section.
fn wraps_paragraph(node: NodeRef<'_>) -> bool {
    if !matches!(node.value(), Node::Element(el) if el.name() == "div") {
        return false;
    }
    let mut children = node.children().filter(|c| match c.value() {
        Node::Text(t) => !t.trim().is_empty(),
        Node::Element(_) => true,
        _ => false,
    });
    matches!(children.next().map(|c| c.value()), Some(Node::Element(el)) if el.name() == "p")
        && children.next().is_none()
}

/// A heading introduces a list of records with distinct linked names
/// and metadata. A sidebar containing unrelated headings and links does
/// not make its parent a directory.
fn headed_records(node: NodeRef<'_>, metrics: &HashMap<NodeId, NodeMetrics>) -> bool {
    let mut siblings = node.child_elements();
    if !siblings.any(|c| matches!(c.value(), Node::Element(el) if is_heading_tag(el.name()))) {
        return false;
    }
    siblings.any(|section| {
        section.elements().any(|(list, el)| {
            matches!(el.name(), "ul" | "ol")
                && list
                    .child_elements()
                    .filter(|item| {
                        matches!(item.value(), Node::Element(e) if e.name() == "li")
                            && item.child_elements().any(|row| {
                                matches!(row.value(), Node::Element(e) if e.name() == "div")
                                    && linked_fields(row, metrics) > 0
                            })
                    })
                    .nth(1)
                    .is_some()
        })
    })
}

/// Descends from the landmark root while one container child holds the dominant
/// share of its parent's non-link prose, shedding minor sibling containers such
/// as share bars, comment forms and recirculation blocks. Stops where prose is
/// split or where the parent has block content of its own.
pub(super) fn narrow_article_root(
    doc: &Html,
    root_id: NodeId,
    metrics: &HashMap<NodeId, NodeMetrics>,
) -> NodeId {
    let content = |id: NodeId| {
        metrics
            .get(&id)
            .map(|m| (m.prose_bytes + m.code_bytes).saturating_sub(m.link_text_bytes))
            .unwrap_or(0)
    };
    let mut current = root_id;
    while let Some(node) = doc.tree.get(current) {
        let containers = || {
            node.child_elements().filter(|child| {
                matches!(child.value(), Node::Element(el)
                if matches!(el.name(), "div" | "section" | "article" | "main"))
            })
        };
        let Some(best) = containers().max_by_key(|c| content(c.id())) else {
            break;
        };
        let id = best.id();
        let bytes = content(id);
        // The winning paragraph may be the whole article. Count *other*
        // wrapped paragraphs as direct prose, just like bare siblings.
        let nested: usize = containers()
            .filter(|c| c.id() == id || !wraps_paragraph(*c))
            .map(|c| content(c.id()))
            .sum();
        let direct = content(current).saturating_sub(nested);
        if bytes < ARTICLE_NARROW_MIN_BYTES
            || bytes * 100 < content(current) * ARTICLE_NARROW_SHARE_PERCENT
            || direct * 100 > content(current) * ARTICLE_NARROW_DIRECT_PERCENT
            || node
                .child_elements()
                .any(|c| c.id() != id && headed_records(c, metrics))
        {
            break;
        }
        current = id;
    }
    current
}

/// An `<article>` must hold at least 1/4 of the body prose to be the root.
pub(super) const ARTICLE_MIN_BODY_SHARE: usize = 4;
const ARTICLE_NARROW_MIN_BYTES: usize = 600;
const ARTICLE_NARROW_SHARE_PERCENT: usize = 80;
/// Above this share of direct block content the parent is itself the body.
const ARTICLE_NARROW_DIRECT_PERCENT: usize = 5;

fn select_article_landmark_id(
    doc: &Html,
    metrics: &HashMap<NodeId, NodeMetrics>,
    body_id: NodeId,
) -> NodeId {
    let node_text_len = |id: NodeId| {
        metrics
            .get(&id)
            .map(|m| m.prose_bytes + m.code_bytes)
            .unwrap_or(0)
    };

    let body_text_len = node_text_len(body_id);
    let articles: Vec<(NodeId, usize)> = doc
        .elements()
        .filter(|&(_, el)| el.name() == "article")
        .map(|(node, _)| (node.id(), node_text_len(node.id())))
        .filter(|(_, len)| *len >= 100)
        .collect();

    // A lone or dominant teaser card marked up as <article> is not the page's article.
    if let [(id, len)] = articles[..] {
        if len * ARTICLE_MIN_BODY_SHARE >= body_text_len {
            return id;
        }
    }
    if articles.len() > 1 {
        let total: usize = articles.iter().map(|(_, l)| *l).sum();
        if let Some((best_id, best_len)) = articles.iter().max_by_key(|(_, l)| *l) {
            if *best_len * 100 >= total * 65 && *best_len * ARTICLE_MIN_BODY_SHARE >= body_text_len
            {
                return *best_id;
            }
        }
    }

    if let Some((main_node, main_len)) = doc
        .elements()
        .filter(|&(_, el)| is_main_landmark(el))
        .map(|(node, _)| (node, node_text_len(node.id())))
        .filter(|&(_, len)| len >= 100)
        .max_by_key(|&(_, len)| len)
    {
        if main_len * ARTICLE_MIN_BODY_SHARE >= body_text_len || has_h1_descendant(main_node) {
            return main_node.id();
        }
    }

    let non_link_score = |id: NodeId| {
        metrics
            .get(&id)
            .map(|m| (m.prose_bytes + m.code_bytes).saturating_sub(m.link_text_bytes))
            .unwrap_or(0)
    };
    let body_score = non_link_score(body_id);
    let body_layout_score: usize = doc
        .tree
        .get(body_id)
        .map(|body| {
            // A collection of sections, headed entries or table wrappers
            // cannot lend its combined weight to one minority block.
            body.child_elements()
                .filter(|c| {
                    matches!(c.value(), Node::Element(el) if el.name() == "div")
                        && !wraps_paragraph(*c)
                        && !metrics
                            .get(&c.id())
                            .is_some_and(|m| m.heading_count > 0 && m.link_count == 0)
                        && !c
                            .child_elements()
                            .any(|n| matches!(n.value(), Node::Element(e) if e.name() == "table"))
                })
                .map(|c| non_link_score(c.id()))
                .sum()
        })
        .unwrap_or(0);
    let mut best: Option<(NodeId, usize)> = None;
    for (node, el) in doc.elements() {
        if !matches!(el.name(), "section" | "div") {
            continue;
        }
        let score = non_link_score(node.id());
        if score >= 150 && best.is_none_or(|(_, b)| score > b) {
            best = Some((node.id(), score));
        }
    }
    if let Some((id, score)) = best {
        if doc.tree.get(id).is_some_and(|winner| {
            wraps_paragraph(winner)
                && winner.parent().is_some_and(|parent| {
                    parent
                        .child_elements()
                        .any(|c| c.id() != id && wraps_paragraph(c))
                })
        }) {
            return body_id;
        }
        if score * 2 >= body_score || body_layout_score * 2 >= body_score {
            return id;
        }
    }

    body_id
}

fn summary_heading_reordered_children<'a>(
    node: NodeRef<'a>,
    tag: &str,
) -> Option<Vec<NodeRef<'a>>> {
    let in_summary_header = tag == "summary"
        || (matches!(tag, "section" | "div" | "header")
            && node
                .parent()
                .is_some_and(|p| matches!(p.value(), Node::Element(e) if e.name() == "summary")));
    if !in_summary_header {
        return None;
    }
    let children: Vec<_> = node.children().collect();
    let h_idx = children
        .iter()
        .position(|c| matches!(c.value(), Node::Element(e) if is_heading_tag(e.name())))?;
    if h_idx == 0 {
        return None;
    }
    let is_inline_meta = |t: &str| {
        matches!(
            t,
            "span"
                | "a"
                | "small"
                | "time"
                | "code"
                | "em"
                | "strong"
                | "sup"
                | "sub"
                | "b"
                | "i"
                | "kbd"
                | "abbr"
                | "mark"
        )
    };
    let mut has_visible = false;
    for &prefix in &children[..h_idx] {
        match prefix.value() {
            Node::Text(t) => has_visible |= !t.trim().is_empty(),
            Node::Element(e) if is_inline_meta(e.name()) => {
                if prefix.descendants().any(|d| {
                    d != prefix
                        && matches!(d.value(), Node::Element(de) if !is_inline_meta(de.name()))
                }) {
                    return None;
                }
                has_visible |= !node_raw_text(prefix).trim().is_empty();
            }
            Node::Comment(_) => {}
            _ => return None,
        }
    }
    has_visible.then(|| {
        std::iter::once(children[h_idx])
            .chain(children[..h_idx].iter().copied())
            .chain(children[h_idx + 1..].iter().copied())
            .collect()
    })
}

pub(in crate::extract) fn for_each_ordered_child<'a>(
    node: NodeRef<'a>,
    tag: &str,
    mut f: impl FnMut(NodeRef<'a>),
) {
    if let Some(ordered) = summary_heading_reordered_children(node, tag) {
        for child in ordered {
            f(child);
        }
    } else {
        for child in node.children() {
            f(child);
        }
    }
}

pub(in crate::extract) fn for_each_ordered_child_rev<'a>(
    node: NodeRef<'a>,
    tag: &str,
    mut f: impl FnMut(NodeRef<'a>),
) {
    if let Some(ordered) = summary_heading_reordered_children(node, tag) {
        for child in ordered.into_iter().rev() {
            f(child);
        }
    } else {
        for child in node.children().rev() {
            f(child);
        }
    }
}

pub(in crate::extract) fn should_emit_rescued_heading(
    node: NodeRef<'_>,
    meta: &RescuedPanelMeta,
) -> bool {
    if meta.was_hidden {
        return true;
    }
    let Some(first_el) = node.children().find(|c| c.value().is_element()) else {
        return true;
    };
    let Some(el) = first_el.value().as_element() else {
        return true;
    };
    if !is_heading_tag(el.name()) {
        return true;
    }
    !extract_bounded_visible_text(first_el, 128).is_some_and(|text| {
        text.to_ascii_lowercase()
            .contains(&meta.label.to_ascii_lowercase())
    })
}
