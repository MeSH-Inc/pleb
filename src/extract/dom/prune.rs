use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use url::Url;

use crate::contains_ascii_ci;
use crate::extract::html_tree::{Element, Html, Node, NodeId, NodeRef, Text};
use crate::extract::resources::is_prunable_avatar_or_camo_badge_src;
use crate::extract::ExtractionScope;

use super::*;

#[derive(Clone, Copy, Default)]
struct PruneAncestors {
    cell: Option<NodeId>,
    in_layout: bool,
    in_table: bool,
    in_headered_table: bool,
    in_foreign_object: bool,
    in_pre: bool,
    in_heading: bool,
    in_landmark: bool,
    in_button: bool,
    in_figure: bool,
    in_form: bool,
}

/// Single iterative enter/exit pass that gathers both collapsed `aria-controls` panel IDs
/// and utility node IDs without materializing an element list or per-node summary map.
fn collect_collapsed_and_utility_nodes<'a>(
    root: NodeRef<'a>,
) -> (HashSet<&'a str>, HashSet<NodeId>) {
    enum Step<'a> {
        Enter {
            node: NodeRef<'a>,
            in_chrome: bool,
            parent_acc: usize,
        },
        Exit {
            node: NodeRef<'a>,
            acc: usize,
            parent_acc: usize,
        },
    }

    let base = wiki_base_url();
    let mut doc_has_landmark = false;
    let mut candidates: Vec<(&'a str, bool)> = Vec::new();
    let mut removed = HashSet::new();
    let mut accs = vec![UtilitySummary::default()];
    let mut stack = vec![Step::Enter {
        node: root,
        in_chrome: false,
        parent_acc: 0,
    }];

    while let Some(step) = stack.pop() {
        match step {
            Step::Exit {
                node,
                acc,
                parent_acc,
            } => {
                let mut info = accs.pop().expect("balanced utility accumulator");
                debug_assert_eq!(accs.len(), acc);
                let el = node.value().as_element().expect("exit node is element");
                let tag = el.name();
                info.heading |= is_heading_tag(tag);
                info.cells += usize::from(matches!(tag, "td" | "th"));
                info.rich |= matches!(
                    tag,
                    "img"
                        | "input"
                        | "button"
                        | "select"
                        | "video"
                        | "audio"
                        | "p"
                        | "article"
                        | "section"
                );
                if tag == "a" {
                    info.links += 1;
                    info.outside_text = false;
                    info.other_link |= !el
                        .attr("href")
                        .filter(|h| {
                            h.contains("Help:")
                                || h.contains("Template:")
                                || h.bytes().any(|b| matches!(b, b'\t' | b'\r' | b'\n'))
                        })
                        .and_then(|h| base.join(h).ok())
                        .is_some_and(|u| {
                            matches!(u.scheme(), "http" | "https")
                                && (u.path().starts_with("/wiki/Help:")
                                    || u.path().starts_with("/wiki/Template:"))
                        });
                }
                if !info.heading
                    && !info.rich
                    && !info.outside_text
                    && info.cells <= 1
                    && info.links > 0
                    && !info.other_link
                    && matches!(tag, "div" | "span" | "aside" | "ul" | "tr")
                    && has_class_token(el, "noprint")
                {
                    removed.insert(node.id());
                }
                if !info.heading
                    && matches!(tag, "div" | "span" | "aside" | "section")
                    && hidden_warning(el)
                {
                    removed.insert(node.id());
                }
                // Only direct keycaps, never arbitrary nested search results.
                if matches!(tag, "div" | "span" | "label" | "button")
                    && el
                        .classes()
                        .any(|c| matches!(c, "search" | "search-shortcut" | "searchShortcut"))
                    && node.child_elements().next().is_some()
                    && node.child_elements().all(|c| {
                        c.value().as_element().unwrap().name() == "kbd"
                            && c.child_elements().next().is_none()
                    })
                    && collapsed_node_text(node).is_some_and(|t| {
                        let t = t.to_ascii_lowercase();
                        t.len() < 96
                            && t.starts_with("search shortcut")
                            && (t.contains("cmd") || t.contains("ctrl") || t.contains('⌘'))
                    })
                {
                    removed.insert(node.id());
                }
                if matches!(tag, "ul" | "div" | "aside")
                    && !info.outside_text
                    && !info.rich
                    && !info.heading
                    && (2..=3).contains(&info.links)
                    && repo_actions(node, base)
                {
                    removed.insert(node.id());
                }
                let parent = &mut accs[parent_acc];
                parent.heading |= info.heading;
                parent.cells += info.cells;
                parent.links += info.links;
                parent.other_link |= info.other_link;
                parent.outside_text |= info.outside_text;
                parent.rich |= info.rich;
            }
            Step::Enter {
                node,
                in_chrome,
                parent_acc,
            } => match node.value() {
                Node::Text(t) => {
                    accs[parent_acc].outside_text |= t.chars().any(char::is_alphanumeric);
                }
                Node::Element(el) => {
                    let tag = el.name();
                    if !doc_has_landmark && is_landmark_element(el) {
                        doc_has_landmark = true;
                    }
                    if el.attr("aria-expanded") == Some("false") {
                        if let Some(controls) = el.attr("aria-controls") {
                            candidates.push((controls, in_chrome));
                        }
                    }
                    let child_chrome =
                        in_chrome || matches!(tag, "header" | "nav" | "aside" | "footer");
                    let acc_idx = accs.len();
                    accs.push(UtilitySummary::default());
                    stack.push(Step::Exit {
                        node,
                        acc: acc_idx,
                        parent_acc,
                    });
                    for child in node.children().rev() {
                        stack.push(Step::Enter {
                            node: child,
                            in_chrome: child_chrome,
                            parent_acc: acc_idx,
                        });
                    }
                }
                _ => {}
            },
        }
    }

    let mut collapsed_ids = HashSet::new();
    for (controls, in_chrome) in candidates {
        if doc_has_landmark || in_chrome {
            collapsed_ids.extend(controls.split_whitespace());
        }
    }
    (collapsed_ids, removed)
}

fn is_aria_boilerplate_element(el: &Element, tag: &str) -> bool {
    has_role_token(
        el,
        &[
            "navigation",
            "search",
            "banner",
            "contentinfo",
            "complementary",
            "menu",
            "menubar",
            "tooltip",
        ],
    ) || is_aria_hidden_true(el)
        || el.attr("hidden").is_some()
        || (tag == "dialog" && el.attr("open").is_none())
}

fn is_prunable_img(el: &Element, in_button: bool, in_figure: bool) -> bool {
    let has_max_dim = |limit: u32| {
        ["width", "height"].iter().any(|a| {
            el.attr(a)
                .and_then(parse_html_dimension)
                .is_some_and(|n| n <= limit)
        })
    };
    if has_max_dim(1) {
        return true;
    }
    let empty_alt = el.attr("alt").is_some_and(|a| a.trim().is_empty());
    let decorative_empty = has_role_token(el, &["presentation", "none"])
        && el.attr("alt").is_none_or(|a| a.trim().is_empty());
    if decorative_empty {
        return true;
    }
    let small_icon = empty_alt && (has_max_dim(32) || in_button);
    if small_icon {
        return true;
    }
    let large_dims = el
        .attr("width")
        .and_then(parse_html_dimension)
        .is_some_and(|w| w >= 200)
        && el
            .attr("height")
            .and_then(parse_html_dimension)
            .is_some_and(|h| h >= 150);
    !in_figure
        && !large_dims
        && (resolve_img_src(el).is_some_and(|src| is_prunable_avatar_or_camo_badge_src(&src))
            || el
                .attr("alt")
                .is_some_and(|a| ends_with_ascii_ci(a.trim(), " avatar")))
}

fn is_chrome_header(node: NodeRef<'_>, landmarks: &mut HashMap<NodeId, Option<bool>>) -> bool {
    // A hero can contain navigation alongside the article's only headline and byline.
    let Some(parent) = node.parent() else {
        return false;
    };
    let Some(has_headline) = *landmarks.entry(parent.id()).or_insert_with(|| {
        parent
            .children()
            .find(|n| n.value().as_element().is_some_and(is_landmark_element))
            .map(has_h1_descendant)
    }) else {
        return false;
    };
    if !has_headline
        && node
            .descendants()
            .any(|n| matches!(n.value(), Node::Element(e) if e.name() == "p"))
    {
        return false;
    }
    let mut links = 0;
    let mut prose = 0;
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        match n.value() {
            Node::Element(e)
                if e.name() == "nav" || (e.name() == "form" && has_role_token(e, &["search"])) =>
            {
                return true;
            }
            Node::Element(e) if e.name() == "a" && e.attr("href").is_some() => links += 1,
            Node::Text(t) => prose += t.trim().len(),
            _ => stack.extend(n.children()),
        }
    }
    links >= 3 && prose < 120
}

fn is_control_form(node: NodeRef<'_>, in_landmark: bool) -> bool {
    if node
        .descendants()
        .any(|n| n.value().as_element().is_some_and(is_landmark_element))
    {
        return false;
    }
    // Keep labelled actions and task checkboxes embedded in article prose.
    let mut article_control = false;
    let mut search_or_picker = false;
    let mut stack = vec![node];
    let mut bytes = 0;
    while let Some(n) = stack.pop() {
        match n.value() {
            Node::Element(e) => match e.name() {
                "table" | "pre" | "h1" | "h2" | "h3" => return false,
                "select" | "datalist" => search_or_picker = true,
                "input" => match e.attr("type") {
                    Some("search") => search_or_picker = true,
                    Some("checkbox") => article_control = true,
                    _ => {}
                },
                "button" | "label" => article_control = true,
                "option" | "optgroup" | "textarea" => {}
                tag if is_inert_tag(tag) => {}
                _ => stack.extend(n.children()),
            },
            Node::Text(t) => {
                bytes += t.trim().len();
                if bytes >= 80 {
                    return false;
                }
            }
            _ => {}
        }
    }
    search_or_picker || !in_landmark || !article_control
}

pub(in crate::extract) fn grid_column(el: &Element) -> Option<&str> {
    ["data-column", "data-plan", "aria-colindex"]
        .into_iter()
        .find_map(|key| el.attr(key))
        .map(str::trim)
}

pub(in crate::extract) fn is_table_root(el: &Element) -> bool {
    el.name() == "table" || has_role_token(el, &["table", "grid", "treegrid"])
}

pub(in crate::extract) fn is_table_cell(el: &Element) -> bool {
    matches!(el.name(), "th" | "td")
        || (el.attr("data-grid-cell").is_some() && grid_column(el).is_some())
        || has_role_token(el, &["columnheader", "rowheader", "cell", "gridcell"])
}

#[derive(Default)]
pub(in crate::extract) struct RenderHints {
    pub(in crate::extract) math_only_nodes: HashSet<NodeId>,
    /// The document loads MathJax or KaTeX, so raw TeX between math delimiters
    /// in text nodes is source the page would typeset, not prose.
    pub(in crate::extract) tex_typesetter: bool,
    pub(super) cells: HashSet<NodeId>,
    pub(super) empty_cells: HashSet<NodeId>,
    pub(super) comparison_cells: HashSet<NodeId>,
    /// The label of the one icon a cell shows, for a cell that renders nothing.
    pub(in crate::extract) cell_icon_labels: HashMap<NodeId, String>,
}

fn orphan_navigation(node: NodeRef<'_>) -> bool {
    let mut stack: Vec<_> = node.children().collect();
    while let Some(child) = stack.pop() {
        match child.value() {
            Node::Text(t)
                if t.chars().all(|c| c.is_whitespace() || "|·•/-".contains(c))
                    || matches!(t.trim(), "[-]" | "[–]" | "[+]") => {}
            Node::Element(e)
                if matches!(e.name(), "a" | "button")
                    && collapsed_node_text(child)
                        .is_some_and(|s| matches!(s.as_str(), "[-]" | "[–]" | "[+]")) => {}
            Node::Element(e) if matches!(e.name(), "span" | "i" | "b") => {
                stack.extend(child.children())
            }
            Node::Comment(_) => {}
            _ => return false,
        }
    }
    true
}

pub(in crate::extract) fn separate_action_links(node: NodeRef<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    if in_action_bar(node)
        || parent.value().as_element().is_some_and(|e| {
            matches!(e.name(), "nav" | "header" | "th") || has_role_token(e, &["navigation"])
        })
    {
        return true;
    }
    // A link-only action row can end with a labelled count. Bare numbers
    // in an inline citation do not establish an action row.
    parent.value().as_element().is_some_and(|e| e.name() == "p")
        && parent.first_child() == node.prev_sibling()
        && node.next_sibling().is_none()
        && collapsed_node_text(node).is_some_and(|s| {
            s.split_once(' ').is_some_and(|(n, label)| {
                n.parse::<u32>().is_ok() && label.chars().any(char::is_alphabetic)
            })
        })
}

fn in_action_bar(node: NodeRef<'_>) -> bool {
    node.ancestors()
        .filter_map(|n| n.value().as_element())
        .take_while(|el| el.name() != "table")
        .any(|el| {
            [
                "actions",
                "votelinks",
                "subline",
                "subtext",
                "comhead",
                "reply",
                "comment-meta",
            ]
            .iter()
            .any(|class| has_class_token(el, class))
        })
}

fn is_layout_action(node: NodeRef<'_>, el: &Element) -> bool {
    let Some((path, _)) = el.attr("href").and_then(|h| h.split_once('?')) else {
        return false;
    };
    if !in_action_bar(node) {
        return false;
    }
    let action = path.trim_start_matches('/');
    matches!(
        action,
        "fave" | "favorite" | "vote" | "upvote" | "downvote" | "reply" | "flag" | "hide" | "unvote"
    ) && collapsed_node_text(node).is_none_or(|label| {
        matches!(
            label.trim_matches(['[', ']']).to_ascii_lowercase().as_str(),
            "favorite"
                | "unfavorite"
                | "vote"
                | "upvote"
                | "downvote"
                | "reply"
                | "flag"
                | "hide"
                | "unvote"
        )
    })
}

fn source_gutter(node: NodeRef<'_>, el: &Element) -> bool {
    if !matches!(el.name(), "div" | "pre" | "td" | "span") {
        return false;
    }
    let numbered_span = node
        .children()
        .find_map(|n| n.value().as_element())
        .is_some_and(|e| {
            e.name() == "span" && e.attr("id").is_some_and(|id| id.parse::<u32>().is_ok())
        });
    if !(numbered_span
        || el.attr("data-nosnippet").is_some()
        || has_gutter_marker(el)
        || has_class_token(el, "line-numbers")
        || has_class_token(el, "src-line-numbers"))
    {
        return false;
    }
    let mut previous = None;
    let mut count = 0;
    // Only a shallow gutter grammar is valid. In particular, code must
    // contain wrapped numbers, never bare lines from a numeric example.
    let mut stack = vec![(node.children(), false)];
    while let Some((children, in_code)) = stack.last_mut() {
        let Some(n) = children.next() else {
            stack.pop();
            continue;
        };
        let in_code = *in_code;
        match n.value() {
            Node::Element(e) => {
                if stack.len() > 4
                    || !(matches!(e.name(), "span" | "a")
                        || (!in_code && matches!(e.name(), "br" | "pre"))
                        || (e.name() == "code"
                            && matches!(n.parent().map(|p|p.value()),Some(Node::Element(p)) if p.name()=="pre")))
                {
                    return false;
                }
                if in_code {
                    let target = match e.name() {
                        "a" => e.attr("href").and_then(|href| href.strip_prefix('#')),
                        "span" => e.attr("id"),
                        _ => None,
                    };
                    let Some(target) = target else { return false };
                    let Some(child) = n.first_child() else {
                        return false;
                    };
                    let number = target.strip_prefix('L').unwrap_or(target);
                    if child.next_sibling().is_some()
                        || !number.bytes().all(|b| b.is_ascii_digit())
                        || child.value().as_text().is_none_or(|t| t.trim() != number)
                    {
                        return false;
                    }
                }
                stack.push((n.children(), e.name() == "code"));
            }
            Node::Text(t) if in_code && !t.trim().is_empty() => return false,
            Node::Text(t) => {
                for word in t.lines().map(str::trim).filter(|s| !s.is_empty()) {
                    let Ok(number) = word.parse::<u32>() else {
                        return false;
                    };
                    if previous.is_some_and(|p: u32| p.checked_add(1) != Some(number)) {
                        return false;
                    }
                    previous = Some(number);
                    count += 1;
                }
            }
            _ => {}
        }
    }
    if count < 3 {
        return false;
    }
    let Some(source) = node.next_siblings().find(|n| n.value().is_element()) else {
        return false;
    };
    match source.value().as_element().map(|e| e.name()) {
        Some("pre" | "code") => true,
        Some("td" | "div") => source.children().any(|c| {
            c.value()
                .as_element()
                .is_some_and(|e| matches!(e.name(), "pre" | "code"))
        }),
        _ => false,
    }
}

// Move labels before rendering, so code fences and nested panels follow the
// ordinary renderer. Incomplete or ambiguous tab sets retain their source order.
fn tab_pairs(set: NodeRef<'_>) -> Vec<(NodeId, NodeId)> {
    let mut radios = Vec::new();
    let mut ids = HashSet::new();
    let mut labels = HashMap::new();
    let mut panels = Vec::new();
    for n in set.children() {
        let Some(e) = n.value().as_element() else {
            continue;
        };
        if e.name() == "input" && e.attr("type") == Some("radio") {
            let Some(id) = e.attr("id") else {
                return vec![];
            };
            if !ids.insert(id) {
                return vec![];
            }
            radios.push(id);
        } else if has_class_token(e, "tabbed-content") {
            panels.extend(
                n.children()
                    .filter(|p| {
                        p.value()
                            .as_element()
                            .is_some_and(|e| has_class_token(e, "tabbed-block"))
                    })
                    .map(|p| p.id()),
            );
        } else if e.name() == "label" || has_class_token(e, "tabbed-labels") {
            for label in std::iter::once(n).chain(n.children()) {
                if let Node::Element(l) = label.value() {
                    if l.name() == "label" {
                        if let Some(id) = l.attr("for") {
                            if labels.insert(id, label.id()).is_some() {
                                return vec![];
                            }
                        }
                    }
                }
            }
        }
    }
    if radios.len() < 2 || radios.len() != panels.len() || labels.len() != panels.len() {
        return vec![];
    }
    radios
        .into_iter()
        .zip(panels)
        .map(|(id, p)| Some((labels.remove(id)?, p)))
        .collect::<Option<_>>()
        .unwrap_or_default()
}

fn counter_pair(node: NodeRef<'_>) -> Option<NodeId> {
    let significant = |n: &NodeRef<'_>| {
        !matches!(n.value(), Node::Comment(_))
            && !matches!(n.value(),Node::Text(t) if t.trim().is_empty())
    };
    let digits = |root: NodeRef<'_>| {
        let mut value = String::new();
        for (i, n) in root.descendants().enumerate() {
            if i >= 128 {
                return None;
            }
            match n.value() {
                Node::Element(e)
                    if matches!(
                        e.name(),
                        "a" | "button" | "input" | "select" | "textarea" | "summary" | "label"
                    ) || e.attr("tabindex").is_some()
                        || has_role_token(e, &["button", "link", "checkbox", "switch"]) =>
                {
                    return None;
                }
                Node::Text(t) => {
                    if value.len() + t.len() > 64 {
                        return None;
                    }
                    value.extend(t.chars().filter(|c| !c.is_whitespace()));
                }
                _ => {}
            }
        }
        (value.bytes().any(|b| b.is_ascii_digit())
            && value
                .chars()
                .all(|c| c.is_ascii_digit() || "$£€¥₹.,+-%−".contains(c)))
        .then_some(value)
    };
    let value = digits(node)?;
    [
        node.next_siblings().find(significant),
        node.prev_siblings().find(significant),
    ]
    .into_iter()
    .flatten()
    .find(|n| {
        matches!(n.value(), Node::Element(e) if is_aria_hidden_true(e))
            && digits(*n).as_ref() == Some(&value)
    })
    .map(|n| n.id())
}

fn editorial_widget(node: NodeRef<'_>, el: &Element) -> bool {
    if !matches!(el.name(), "div" | "section" | "ul" | "form" | "aside") {
        return false;
    }
    if el.attr("class").is_none() && el.attr("aria-label").is_none() {
        return false;
    }
    const RATING: u32 = 1 << 0;
    const STAR: u32 = 1 << 1;
    const ARTICLE: u32 = 1 << 2;
    const RELATED: u32 = 1 << 3;
    const NOCONTENT: u32 = 1 << 4;
    const CARDS: u32 = 1 << 5;
    const NOTICE: u32 = 1 << 6;
    const CTA: u32 = 1 << 7;
    const SPONSORSHIP: u32 = 1 << 8;
    const SPONSOR: u32 = 1 << 9;
    const PROMO: u32 = 1 << 10;
    const WIDGET: u32 = 1 << 11;
    const NEWSLETTER: u32 = 1 << 12;
    const SUBSCRIBE: u32 = 1 << 13;
    const SIGNUP: u32 = 1 << 14;
    const ACTIONS: u32 = 1 << 15;
    const SHARE: u32 = 1 << 16;
    const BUTTONS: u32 = 1 << 17;
    const SOCIAL: u32 = 1 << 18;
    const LINKS: u32 = 1 << 19;
    const RATINGWIDGET: u32 = 1 << 20;

    let mut flags = 0u32;
    for s in [el.attr("class"), el.attr("aria-label")]
        .into_iter()
        .flatten()
    {
        if contains_ascii_ci(s.as_bytes(), b"ratingwidget") {
            flags |= RATINGWIDGET;
        }
        for tok in s.split([' ', '-', '_']) {
            if tok.eq_ignore_ascii_case("rating") {
                flags |= RATING;
            } else if tok.eq_ignore_ascii_case("star") {
                flags |= STAR;
            } else if tok.eq_ignore_ascii_case("article") {
                flags |= ARTICLE;
            } else if tok.eq_ignore_ascii_case("related") {
                flags |= RELATED;
            } else if tok.eq_ignore_ascii_case("nocontent") {
                flags |= NOCONTENT;
            } else if tok.eq_ignore_ascii_case("cards") {
                flags |= CARDS;
            } else if tok.eq_ignore_ascii_case("notice") {
                flags |= NOTICE;
            } else if tok.eq_ignore_ascii_case("cta") {
                flags |= CTA;
            } else if tok.eq_ignore_ascii_case("sponsorship") {
                flags |= SPONSORSHIP;
            } else if tok.eq_ignore_ascii_case("sponsor") {
                flags |= SPONSOR;
            } else if tok.eq_ignore_ascii_case("promo") {
                flags |= PROMO;
            } else if tok.eq_ignore_ascii_case("widget") {
                flags |= WIDGET;
            } else if tok.eq_ignore_ascii_case("newsletter") {
                flags |= NEWSLETTER;
            } else if tok.eq_ignore_ascii_case("subscribe") {
                flags |= SUBSCRIBE;
            } else if tok.eq_ignore_ascii_case("signup") {
                flags |= SIGNUP;
            } else if tok.eq_ignore_ascii_case("actions") {
                flags |= ACTIONS;
            } else if tok.eq_ignore_ascii_case("share") {
                flags |= SHARE;
            } else if tok.eq_ignore_ascii_case("buttons") {
                flags |= BUTTONS;
            } else if tok.eq_ignore_ascii_case("social") {
                flags |= SOCIAL;
            } else if tok.eq_ignore_ascii_case("links") {
                flags |= LINKS;
            }
        }
    }
    let has = |m: u32| flags & m != 0;
    let rating = has(RATINGWIDGET) || (has(RATING) && (has(STAR) || has(ARTICLE)));
    let promo = (has(RELATED) && has(NOCONTENT) && has(CARDS))
        || (el.attr("data-nosnippet").is_some() && (has(NOTICE) || has(CTA)))
        || (has(RELATED) && has(SPONSORSHIP))
        || (has(SPONSOR) && (has(PROMO) || has(WIDGET)));
    let subscribe = has(NEWSLETTER) && (has(WIDGET) || has(SUBSCRIBE) || has(SIGNUP));
    let social = (has(ARTICLE) && has(ACTIONS))
        || (has(SHARE) && has(BUTTONS))
        || (has(SOCIAL) && (has(LINKS) || has(BUTTONS) || has(SHARE)));
    if !(rating || promo || subscribe || social) {
        return false;
    }
    // Bound both structural and text work even for deeply nested empty widgets.
    let (mut links, mut control, mut bytes, mut heading, mut prose) = (0, false, 0, false, false);
    for (i, n) in node.descendants().enumerate() {
        if i >= 128 {
            return false;
        }
        match n.value() {
            Node::Text(t) => {
                bytes += t.len();
                if bytes >= 600 {
                    return false;
                }
            }
            Node::Element(e) => match e.name() {
                "article" | "main" | "pre" | "table" | "h1" => return false,
                "h2" | "h3" => heading = true,
                "p" => prose = true,
                "a" => links += 1,
                "input" | "button" | "select" | "textarea" => control = true,
                _ => {}
            },
            _ => {}
        }
    }
    !(heading && prose)
        && (((subscribe || rating) && control)
            || (promo && links > 0)
            || (social && (links >= 2 || control)))
}

pub(super) fn navigation_table(node: NodeRef<'_>, ranking: bool) -> bool {
    let mut current = node;
    loop {
        let mut previous = current.prev_siblings().filter(|n| {
            n.value().is_element() || n.value().as_text().is_some_and(|t| !t.trim().is_empty())
        });
        if let Some(logo) = previous.next() {
            if previous.next().is_some()
                || !logo.value().as_element().is_some_and(|e| {
                    matches!(e.name(), "header" | "img")
                        || has_role_token(e, &["banner"])
                        || has_class_token(e, "logo")
                        || has_class_token(e, "banner")
                        || (e.name() == "a"
                            && logo.child_elements().any(
                                |n| matches!(n.value(),Node::Element(img) if img.name()=="img"),
                            ))
                })
            {
                return false;
            }
        }
        let Some(parent) = current.parent() else {
            return false;
        };
        match parent.value().as_element().map(Element::name) {
            Some("main" | "body" | "header" | "nav" | "td") => break,
            Some("div" | "center") if ranking => current = parent,
            _ => return false,
        }
    }
    let mut cells = 0;
    let mut account_link = false;
    let (mut rows, mut links, mut pipes) = (0, 0, 0);
    for n in node.descendants().skip(1) {
        match n.value() {
            Node::Element(e) => match e.name() {
                "td" => cells += 1,
                "table" | "th" | "caption" | "pre" | "code" => return false,
                "tr" => {
                    rows += 1;
                    if rows > 1 {
                        return false;
                    }
                }
                "a" if e.attr("href").is_some() => {
                    links += 1;
                    account_link |= n.children().any(|c| {
                        c.value().as_text().is_some_and(|t| {
                            eq_any_ci(
                                t.trim(),
                                &["login", "log in", "sign in", "logout", "log out"],
                            )
                        })
                    });
                }
                _ => {}
            },
            Node::Text(t) if t.trim() == "|" => pipes += 1,
            Node::Text(t) if t.trim().len() > 40 => return false,
            _ => {}
        }
    }
    // Ranking can demote a link strip without the stronger account-menu
    // evidence required to remove a table from extracted content.
    if ranking {
        rows == 1 && links >= 3 && (pipes >= 2 || links == cells)
    } else {
        account_link && rows == 1 && links >= 5 && pipes >= 3
    }
}

fn wiki_edit_link(node: NodeRef<'_>, el: &Element) -> bool {
    let href = el.attr("href").unwrap_or_default();
    let edit = href
        .split_once('?')
        .is_some_and(|(_, query)| query.split('&').any(|p| p == "action=edit"));
    let mut icon = false;
    for (_, image) in node.elements().skip(1) {
        if image.name() == "span" {
            continue;
        }
        if image.name() != "img" || icon {
            return false;
        }
        let src = image.attr("src").unwrap_or_default();
        let file = src
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .rsplit('/')
            .next()
            .unwrap_or_default();
        let name = file.split_once("px-").map_or(file, |(_, name)| name);
        let alt = image.attr("alt").unwrap_or_default().trim();
        if !name.starts_with("OOjs_UI_icon_edit")
            || !(edit || href.ends_with("/wiki/Edit") || has_class_token(image, "mw-file-element"))
            || !(alt.is_empty()
                || eq_any_ci(
                    alt,
                    &[
                        "edit",
                        "edit data",
                        "edit section",
                        "edit on wikidata",
                        "ウィキデータを編集",
                    ],
                ))
        {
            return false;
        }
        icon = true;
    }
    (icon || edit)
        && matches!(
            (icon, node_raw_text(node).trim()),
            (true, "") | (false, "[±]")
        )
}

fn wiki_categories(node: NodeRef<'_>, el: &Element) -> bool {
    matches!(el.name(), "div" | "aside" | "nav")
        && has_class_token(el, "catlinks")
        && (el.attr("id") == Some("catlinks")
            || node.elements().any(|(_, e)| {
                has_class_token(e, "mw-normal-catlinks")
                    || (e.name() == "a"
                        && e.attr("href")
                            .is_some_and(|h| h == "/category" || h.contains("/wiki/Category:")))
            }))
        && !node
            .elements()
            .any(|(_, e)| matches!(e.name(), "table" | "article" | "main" | "p"))
}

#[derive(Default)]
struct UtilitySummary {
    heading: bool,
    cells: usize,
    links: usize,
    other_link: bool,
    outside_text: bool,
    rich: bool,
}

// Fold child summaries in postorder. Nested wrappers never rescan their text.
fn wiki_base_url() -> &'static Url {
    static BASE: OnceLock<Url> = OnceLock::new();
    BASE.get_or_init(|| Url::parse("https://example.invalid/wiki/").unwrap())
}

pub(super) fn warning_class(el: &Element) -> bool {
    el.classes().any(|c| {
        c.split(['-', '_'])
            .any(|w| matches!(w, "version" | "warning"))
    })
}

pub(super) fn hidden_warning(el: &Element) -> bool {
    warning_class(el)
        && (el.classes().any(|c| matches!(c, "go-Hidden" | "u-hidden"))
            || el.attr("class").is_some_and(has_disclosure_hidden_class))
        && !has_role_token(el, &["alert"])
        && el.attr("aria-hidden") != Some("false")
        && !el.attr("style").is_some_and(|style| {
            style
                .split(';')
                .filter_map(|s| s.split_once(':'))
                .any(|(k, v)| {
                    let value = v.to_ascii_lowercase();
                    let v = value.trim().trim_end_matches("!important").trim();
                    match k.trim().to_ascii_lowercase().as_str() {
                        "display" => matches!(
                            v,
                            "block" | "inline" | "inline-block" | "flex" | "grid" | "contents"
                        ),
                        "visibility" => v.eq_ignore_ascii_case("visible"),
                        _ => false,
                    }
                })
        })
}

fn repo_actions(node: NodeRef<'_>, base: &Url) -> bool {
    let (mut edit, mut issue) = (false, false);
    for item in node.child_elements() {
        let link = if item.value().as_element().unwrap().name() == "li" {
            let mut children = item.child_elements();
            let Some(first) = children.next() else {
                return false;
            };
            if children.next().is_some() {
                return false;
            }
            first
        } else {
            item
        };
        let e = link.value().as_element().unwrap();
        if e.name() != "a" {
            return false;
        }
        let Some(url) = e
            .attr("href")
            .filter(|h| {
                h.contains("issues/new")
                    || h.contains(".md")
                    || h.bytes().any(|b| matches!(b, b'\t' | b'\r' | b'\n'))
            })
            .and_then(|h| base.join(h).ok())
        else {
            return false;
        };
        let path = url.path();
        if path.ends_with("/issues/new") {
            issue = true
        } else if path.ends_with(".md") || path.ends_with(".mdx") {
            edit |= path.contains("/edit/")
        } else {
            return false;
        }
    }
    edit && issue
}

// Run ordinary pruning once. Propagate missing rows and accessible values
// to every enclosing panel, including nested previews.
pub(in crate::extract) fn surviving_preview_nodes(
    doc: &Html,
    mode: ExtractionScope,
    root: NodeId,
    stylesheet: &StaticStylesheet,
) -> HashSet<NodeId> {
    let mut clean = doc.clone();
    prune_dom(
        &mut clean,
        mode,
        &HashSet::new(),
        &mut RenderHints::default(),
        None,
        stylesheet,
    );
    let Some(root) = clean.root_element().descendants().find(|n| n.id() == root) else {
        return HashSet::new();
    };
    let mut attached: HashSet<_> = root.descendants().map(|n| n.id()).collect();
    let mut missing = HashSet::new();
    for n in doc
        .root_element()
        .descendants()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let id = n.id();
        if !attached.contains(&id)
            && match n.value() {
                Node::Text(t) => !t.trim().is_empty(),
                Node::Element(e) => {
                    matches!(e.name(), "table" | "tr" | "td" | "th" | "img" | "svg")
                        || e.attr("aria-label").is_some()
                }
                _ => false,
            }
        {
            missing.insert(id);
        }
        if missing.contains(&id) {
            if let Some(parent) = n.parent() {
                missing.insert(parent.id());
            }
        }
    }
    attached.retain(|id| !missing.contains(id));
    attached
}

const PRE_TOOLBAR_MAX_NON_CONTROL_BYTES: usize = 32;
const MICRO_CONTROL_MAX_LABEL_CHARS: usize = 25;
const MICRO_BUTTON_MIN_REPEATS: usize = 3;
const MICRO_ANCHOR_MIN_REPEATS: usize = 5;

pub(super) fn is_discourse_generator_content(content: &str) -> bool {
    let trimmed = content.trim();
    trimmed
        .as_bytes()
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"discourse"))
        && trimmed
            .as_bytes()
            .get(9)
            .is_none_or(|b| !b.is_ascii_alphabetic())
}

pub(super) fn discourse_topic_target(page_url: &Url) -> Option<(&str, Option<u64>)> {
    for (k, v) in page_url.query_pairs() {
        if k.eq_ignore_ascii_case("page") && v.trim() != "1" {
            return None;
        }
    }
    let path = page_url.path();
    let trimmed = path.strip_suffix('/').unwrap_or(path);
    let rest = trimmed.strip_prefix('/')?;
    let mut parts = rest.split('/');
    if parts.next()? != "t" {
        return None;
    }
    let is_numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let parse_post_num = |s: &str| -> Option<u64> {
        if !is_numeric(s) {
            return None;
        }
        let num = s.parse::<u64>().ok()?;
        (num >= 1).then_some(num)
    };
    let first = parts.next()?;
    if first.is_empty() {
        return None;
    }
    let Some(second) = parts.next() else {
        // `/t/<numeric_id>`
        return is_numeric(first).then_some((first, None));
    };
    if second.is_empty() {
        return None;
    }
    let Some(third) = parts.next() else {
        // `/t/<numeric_id>/<post_num>` or `/t/<slug>/<numeric_id>`
        if is_numeric(first) && is_numeric(second) {
            return parse_post_num(second).map(|post| (first, Some(post)));
        }
        if !is_numeric(first) && is_numeric(second) {
            return Some((second, None));
        }
        return None;
    };
    if parts.next().is_some() || third.is_empty() {
        return None;
    }
    // `/t/<slug>/<numeric_id>/<post_num>`
    if is_numeric(second) {
        parse_post_num(third).map(|post| (second, Some(post)))
    } else {
        None
    }
}

#[derive(Clone, Copy, Default)]
struct NonControlTextStats {
    bytes: usize,
    starts_ws: bool,
    ends_ws: bool,
    has_non_ws: bool,
}

impl NonControlTextStats {
    fn from_text(s: &str) -> Self {
        let starts_ws = s.chars().next().is_some_and(char::is_whitespace);
        let ends_ws = s.chars().next_back().is_some_and(char::is_whitespace);
        let mut bytes = 0usize;
        let mut count = 0usize;
        for word in s.split_whitespace() {
            if count > 0 {
                bytes += 1;
            }
            bytes += word.len();
            count += 1;
        }
        Self {
            bytes,
            starts_ws,
            ends_ws,
            has_non_ws: count > 0,
        }
    }

    fn merge(&mut self, other: Self) {
        if !self.has_non_ws {
            self.bytes = other.bytes;
            self.starts_ws = self.starts_ws || other.starts_ws;
            self.ends_ws = other.ends_ws;
            self.has_non_ws = other.has_non_ws;
        } else if !other.has_non_ws {
            self.ends_ws = self.ends_ws || other.ends_ws;
        } else {
            let need_space = self.ends_ws || other.starts_ws;
            self.bytes = self
                .bytes
                .saturating_add(usize::from(need_space))
                .saturating_add(other.bytes);
            self.ends_ws = other.ends_ws;
        }
    }
}

#[derive(Clone, Copy, Default)]
struct PreSubtreeStats {
    has_code: bool,
    has_control: bool,
    has_protected: bool,
    non_control_text: NonControlTextStats,
}

fn is_pre_interactive_control(el: &Element) -> bool {
    matches!(el.name(), "button" | "input" | "select" | "textarea")
        || has_role_token(el, &["button"])
}

fn is_pre_toolbar_block_tag(tag: &str) -> bool {
    const TAGS: &[&str] = &[
        "aside",
        "dd",
        "details",
        "div",
        "dl",
        "dt",
        "fieldset",
        "figcaption",
        "figure",
        "footer",
        "form",
        "header",
        "li",
        "menu",
        "nav",
        "ol",
        "p",
        "section",
        "summary",
        "ul",
    ];
    TAGS.binary_search(&tag).is_ok()
}

/// Collect block children inside `<pre>` that are siblings of a `<code>` subtree
/// (never an ancestor of `<code>`, never inside `<code>`, never a line wrapper),
/// contain at least one interactive control, and have `<= 32` bytes of non-control text.
fn collect_pre_sibling_toolbar_ids(pre: NodeRef<'_>, out: &mut HashSet<NodeId>) {
    enum Step<'a> {
        Enter { node: NodeRef<'a>, in_control: bool },
        Exit,
    }

    let mut frames: Vec<(NodeId, bool, PreSubtreeStats)> =
        vec![(pre.id(), false, PreSubtreeStats::default())];
    let mut candidates: Vec<NodeId> = Vec::new();
    let mut stack: Vec<Step<'_>> = pre
        .children()
        .rev()
        .map(|child| Step::Enter {
            node: child,
            in_control: false,
        })
        .collect();

    while let Some(step) = stack.pop() {
        match step {
            Step::Exit => {
                let Some((id, is_candidate, stats)) = frames.pop() else {
                    continue;
                };
                if is_candidate
                    && !stats.has_code
                    && !stats.has_protected
                    && stats.has_control
                    && stats.non_control_text.bytes <= PRE_TOOLBAR_MAX_NON_CONTROL_BYTES
                {
                    candidates.push(id);
                }
                if let Some((_, _, parent)) = frames.last_mut() {
                    parent.has_code |= stats.has_code;
                    parent.has_control |= stats.has_control;
                    parent.has_protected |= stats.has_protected;
                    parent.non_control_text.merge(stats.non_control_text);
                }
            }
            Step::Enter { node, in_control } => match node.value() {
                Node::Text(text) => {
                    if !in_control {
                        if let Some((_, _, cur)) = frames.last_mut() {
                            cur.non_control_text
                                .merge(NonControlTextStats::from_text(text));
                        }
                    }
                }
                Node::Element(el) => {
                    let tag = el.name();
                    if is_inert_tag(tag) {
                        continue;
                    }
                    if tag == "pre" {
                        if let Some((_, _, cur)) = frames.last_mut() {
                            cur.has_protected = true;
                        }
                        continue;
                    }
                    if tag == "code" {
                        if let Some((_, _, cur)) = frames.last_mut() {
                            cur.has_code = true;
                            cur.has_protected = true;
                        }
                        continue;
                    }
                    let is_protected = is_codemirror_line_or_gutter(el);
                    let is_ctrl = is_pre_interactive_control(el);
                    let child_in_control = in_control || is_ctrl;
                    let is_candidate =
                        !in_control && !is_ctrl && !is_protected && is_pre_toolbar_block_tag(tag);
                    let init = PreSubtreeStats {
                        has_control: is_ctrl,
                        has_protected: is_protected,
                        ..PreSubtreeStats::default()
                    };
                    frames.push((node.id(), is_candidate, init));
                    stack.push(Step::Exit);
                    for child in node.children().rev() {
                        stack.push(Step::Enter {
                            node: child,
                            in_control: child_in_control,
                        });
                    }
                }
                _ => {}
            },
        }
    }

    if frames.first().is_some_and(|(_, _, stats)| stats.has_code) {
        out.extend(candidates);
    }
}

const PRE_TOOLBAR_LANDMARK_ROLES: &[&str] = &[
    "main",
    "navigation",
    "banner",
    "contentinfo",
    "complementary",
    "region",
];

fn is_excluded_code_wrapper_parent(el: &Element) -> bool {
    const TAGS: &[&str] = &[
        "article",
        "aside",
        "blockquote",
        "body",
        "dialog",
        "dl",
        "footer",
        "form",
        "header",
        "html",
        "main",
        "nav",
        "ol",
        "section",
        "table",
        "tbody",
        "td",
        "tfoot",
        "th",
        "thead",
        "tr",
        "ul",
    ];
    TAGS.binary_search(&el.name()).is_ok() || has_role_token(el, PRE_TOOLBAR_LANDMARK_ROLES)
}

fn is_codemirror_line_or_gutter(el: &Element) -> bool {
    const CLASSES: &[&str] = &[
        "cm-line",
        "line",
        "cm-gutters",
        "cm-gutter",
        "cm-foldGutter",
        "cm-activeLineGutter",
    ];
    CLASSES.iter().any(|c| has_class_token(el, c))
}

fn is_disallowed_external_toolbar_element(el: &Element) -> bool {
    const TAGS: &[&str] = &[
        "article",
        "aside",
        "caption",
        "code",
        "figcaption",
        "footer",
        "form",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "header",
        "label",
        "main",
        "nav",
        "pre",
        "section",
        "table",
    ];
    TAGS.binary_search(&el.name()).is_ok()
        || is_codemirror_line_or_gutter(el)
        || has_role_token(el, PRE_TOOLBAR_LANDMARK_ROLES)
        || has_role_token(el, &["tablist", "tab", "tabpanel"])
}

fn is_navigable_anchor(el: &Element) -> bool {
    if el.name() != "a" {
        return false;
    }
    el.attr("href")
        .map(str::trim)
        .is_some_and(|href| !href.is_empty() && !href.starts_with('#') && !is_javascript_href(href))
}

fn immediate_element_sibling<'a>(
    siblings: impl Iterator<Item = NodeRef<'a>>,
) -> Option<NodeRef<'a>> {
    for sib in siblings {
        match sib.value() {
            Node::Element(_) => return Some(sib),
            Node::Text(t) if t.trim().is_empty() => continue,
            Node::Comment(_) => continue,
            _ => return None,
        }
    }
    None
}

fn external_pre_sibling_toolbar_targets(
    sib: NodeRef<'_>,
    rescued_ids: &HashSet<NodeId>,
) -> Vec<NodeId> {
    let Node::Element(sib_el) = sib.value() else {
        return Vec::new();
    };
    if rescued_ids.contains(&sib.id())
        || is_inert_tag(sib_el.name())
        || is_disallowed_external_toolbar_element(sib_el)
        || is_navigable_anchor(sib_el)
    {
        return Vec::new();
    }

    let sib_is_control = is_pre_interactive_control(sib_el);
    if sib_is_control
        && collapsed_node_text(sib).is_some_and(|t| t.len() > PRE_TOOLBAR_MAX_NON_CONTROL_BYTES)
    {
        return Vec::new();
    }

    let mut has_control = sib_is_control;
    let mut has_oversized_control = false;
    let mut controls: Vec<NodeId> = Vec::new();
    let mut non_control_text = NonControlTextStats::default();
    let mut stack: Vec<(NodeRef<'_>, bool)> = sib
        .children()
        .rev()
        .map(|child| (child, sib_is_control))
        .collect();

    while let Some((node, in_control)) = stack.pop() {
        if rescued_ids.contains(&node.id()) {
            return Vec::new();
        }
        match node.value() {
            Node::Text(text) => {
                if !in_control {
                    non_control_text.merge(NonControlTextStats::from_text(text));
                    if non_control_text.bytes > PRE_TOOLBAR_MAX_NON_CONTROL_BYTES {
                        return Vec::new();
                    }
                }
            }
            Node::Element(el) => {
                if is_inert_tag(el.name()) {
                    continue;
                }
                if is_disallowed_external_toolbar_element(el) || is_navigable_anchor(el) {
                    return Vec::new();
                }
                let is_ctrl = is_pre_interactive_control(el);
                if is_ctrl {
                    has_control = true;
                    if !in_control {
                        if collapsed_node_text(node)
                            .is_some_and(|t| t.len() > PRE_TOOLBAR_MAX_NON_CONTROL_BYTES)
                        {
                            has_oversized_control = true;
                        } else {
                            controls.push(node.id());
                        }
                    }
                }
                let child_in_control = in_control || is_ctrl;
                for child in node.children().rev() {
                    stack.push((child, child_in_control));
                }
            }
            _ => {}
        }
    }

    if !has_control || non_control_text.bytes > PRE_TOOLBAR_MAX_NON_CONTROL_BYTES {
        return Vec::new();
    }
    if sib_is_control
        || (non_control_text.bytes == 0 && !controls.is_empty() && !has_oversized_control)
    {
        vec![sib.id()]
    } else {
        controls
    }
}

/// Collect immediate element siblings of `<pre>` inside a non-root code wrapper container
/// (such as Prism/Docusaurus/VitePress `<div class="code-block"><pre>...</pre><div class="code-toolbar">...</div></div>`).
fn collect_external_pre_sibling_toolbar_ids(
    pre: NodeRef<'_>,
    rescued_ids: &HashSet<NodeId>,
    pre_toolbars: &mut HashSet<NodeId>,
    to_detach: &mut Vec<NodeId>,
) {
    let Some(parent) = pre.parent() else {
        return;
    };
    let Some(parent_el) = parent.value().as_element() else {
        return;
    };
    if is_excluded_code_wrapper_parent(parent_el) {
        return;
    }
    for sib in [
        immediate_element_sibling(pre.prev_siblings()),
        immediate_element_sibling(pre.next_siblings()),
    ]
    .into_iter()
    .flatten()
    {
        for target in external_pre_sibling_toolbar_targets(sib, rescued_ids) {
            if pre_toolbars.insert(target) {
                to_detach.push(target);
            }
        }
    }
}

enum MicroAnchorKind {
    ActionOrPlaceholder,
    Fragment(String),
}

fn is_javascript_href(raw: &str) -> bool {
    const TARGET: &[u8; 11] = b"javascript:";
    let mut matched = 0usize;
    for ch in raw.chars() {
        if ch.is_ascii_control() || ch.is_ascii_whitespace() {
            continue;
        }
        if !ch.is_ascii() || (ch as u8).to_ascii_lowercase() != TARGET[matched] {
            return false;
        }
        matched += 1;
        if matched == TARGET.len() {
            return true;
        }
    }
    false
}

fn is_shared_micro_action_token(token: &str) -> bool {
    const TOKENS: &[&str] = &[
        "block",
        "bookmark",
        "collapse",
        "copy",
        "delete",
        "dismiss",
        "downvote",
        "edit",
        "expand",
        "fave",
        "favorite",
        "flag",
        "follow",
        "helpful",
        "hide",
        "like",
        "mute",
        "permalink",
        "pin",
        "quote",
        "react",
        "remove",
        "reply",
        "report",
        "save",
        "share",
        "star",
        "subscribe",
        "thank",
        "toggle",
        "unblock",
        "unbookmark",
        "unfavorite",
        "unfollow",
        "unhide",
        "unlike",
        "unmute",
        "unpin",
        "unsave",
        "unstar",
        "unsubscribe",
        "unvote",
        "unwatch",
        "upvote",
        "vote",
        "watch",
    ];
    TOKENS.binary_search(&token).is_ok()
}

fn is_action_only_query<'a>(
    pairs: impl Iterator<Item = (Cow<'a, str>, Cow<'a, str>)>,
    base_pairs: &HashSet<(Cow<'a, str>, Cow<'a, str>)>,
) -> bool {
    const META_KEYS: &[&str] = &[
        "_wpnonce",
        "auth",
        "cid",
        "comment",
        "comment_id",
        "commentid",
        "csrf",
        "csrf_token",
        "dir",
        "goto",
        "how",
        "id",
        "item",
        "item_id",
        "itemid",
        "next",
        "node",
        "nonce",
        "pid",
        "post",
        "post_id",
        "postid",
        "reason",
        "redirect",
        "ref",
        "return",
        "sig",
        "t",
        "target",
        "tid",
        "token",
        "uid",
    ];
    let mut has_action = false;
    for (k, v) in pairs {
        if !base_pairs.is_empty()
            && base_pairs.contains(&(Cow::Borrowed(k.as_ref()), Cow::Borrowed(v.as_ref())))
        {
            continue;
        }
        let key = k.to_ascii_lowercase();
        if is_shared_micro_action_token(&key)
            || matches!(
                key.as_str(),
                "replyto" | "replytocom" | "reaction" | "thanks"
            )
        {
            has_action = true;
        } else if matches!(
            key.as_str(),
            "action" | "do" | "op" | "act" | "cmd" | "verb"
        ) {
            let val = v.to_ascii_lowercase();
            if is_shared_micro_action_token(&val)
                || matches!(val.as_str(), "mark" | "close" | "reopen" | "comment")
            {
                has_action = true;
            } else {
                return false;
            }
        } else if META_KEYS.binary_search(&key.as_str()).is_err() {
            return false;
        }
    }
    has_action
}

fn cached_base_pairs<'a, 'u>(
    cache: &'a mut Option<HashSet<(Cow<'u, str>, Cow<'u, str>)>>,
    page_url: Option<&'u Url>,
) -> &'a HashSet<(Cow<'u, str>, Cow<'u, str>)> {
    cache.get_or_insert_with(|| {
        page_url
            .map(|u| u.query_pairs().collect())
            .unwrap_or_default()
    })
}

fn classify_micro_control_anchor<'u>(
    el: &Element,
    page_url: Option<&'u Url>,
    base_pairs_cache: &mut Option<HashSet<(Cow<'u, str>, Cow<'u, str>)>>,
) -> Option<MicroAnchorKind> {
    let raw = el.attr("href").unwrap_or("").trim();
    if raw.is_empty() || raw == "#" || is_javascript_href(raw) {
        return Some(MicroAnchorKind::ActionOrPlaceholder);
    }
    if raw.starts_with('#') {
        return Some(MicroAnchorKind::Fragment(raw.to_owned()));
    }
    if !raw.contains('?') {
        return None;
    }
    if let Some(query_part) = raw.strip_prefix('?') {
        let query_only = query_part.split('#').next().unwrap_or(query_part);
        if !query_only.is_empty()
            && is_action_only_query(
                ::url::form_urlencoded::parse(query_only.as_bytes()),
                cached_base_pairs(base_pairs_cache, page_url),
            )
        {
            return Some(MicroAnchorKind::ActionOrPlaceholder);
        }
        return None;
    }
    let base = page_url.filter(|u| matches!(u.scheme(), "http" | "https"))?;
    let resolved = base.join(raw).ok()?;
    if resolved.scheme() != base.scheme()
        || resolved.host_str() != base.host_str()
        || resolved.port_or_known_default() != base.port_or_known_default()
        || resolved.path().trim_end_matches('/') != base.path().trim_end_matches('/')
    {
        return None;
    }
    let query = resolved.query().filter(|q| !q.is_empty())?;
    if is_action_only_query(
        ::url::form_urlencoded::parse(query.as_bytes()),
        cached_base_pairs(base_pairs_cache, page_url),
    ) {
        return Some(MicroAnchorKind::ActionOrPlaceholder);
    }
    None
}

fn is_inline_phrasing_wrapper(tag: &str) -> bool {
    matches!(
        tag,
        "span"
            | "em"
            | "strong"
            | "b"
            | "i"
            | "u"
            | "s"
            | "small"
            | "sub"
            | "sup"
            | "mark"
            | "cite"
            | "q"
            | "abbr"
            | "del"
            | "ins"
            | "code"
            | "kbd"
            | "samp"
            | "var"
            | "dfn"
            | "bdi"
            | "bdo"
            | "time"
    )
}

fn inline_node_has_alphanumeric_prose(node: NodeRef<'_>, budget: &mut usize) -> bool {
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        match cur.value() {
            Node::Text(t) => {
                if t.chars().any(char::is_alphanumeric) {
                    return true;
                }
            }
            Node::Element(el) => {
                let name = el.name();
                if matches!(name, "a" | "button") || !is_inline_phrasing_wrapper(name) {
                    continue;
                }
                for child in cur.children() {
                    stack.push(child);
                }
            }
            _ => {}
        }
    }
    false
}

/// Returns true when a named `#fragment` anchor is an inline cross-reference
/// (wraps inline code such as Sphinx/Rustdoc symbols, or sits inline beside
/// alphanumeric prose words in the same block run) rather than a standalone
/// repeated UI micro-control (`#top`, `#share`).
fn is_inline_prose_fragment_anchor(node: NodeRef<'_>) -> bool {
    let mut desc_budget = 16usize;
    let mut stack: Vec<NodeRef<'_>> = node.children().collect();
    while let Some(cur) = stack.pop() {
        if desc_budget == 0 {
            break;
        }
        desc_budget -= 1;
        if let Node::Element(el) = cur.value() {
            if matches!(el.name(), "code" | "kbd" | "samp" | "var") {
                return true;
            }
            for child in cur.children() {
                stack.push(child);
            }
        }
    }

    let scan_side = |siblings: &mut dyn Iterator<Item = NodeRef<'_>>| {
        let mut budget = 32usize;
        let mut saw_clause_punct = false;
        for sib in siblings {
            if budget == 0 {
                return false;
            }
            match sib.value() {
                Node::Text(t) => {
                    budget = budget.saturating_sub(1);
                    if t.chars().any(char::is_alphanumeric) {
                        return true;
                    }
                    if t.bytes()
                        .any(|b| matches!(b, b',' | b';' | b':' | b'(' | b')' | b'[' | b']'))
                    {
                        saw_clause_punct = true;
                    }
                }
                Node::Element(el) => {
                    let name = el.name();
                    if name == "button" {
                        return false;
                    }
                    if name == "a" {
                        // Space-separated link chains (`[pdf] [source] [Share]`) are action bars,
                        // whereas comma/parenthesis-joined lists (`(HTTP, STRUCTURED-FIELDS)`) stay prose.
                        if !saw_clause_punct {
                            return false;
                        }
                        saw_clause_punct = false;
                        budget = budget.saturating_sub(1);
                        continue;
                    }
                    if !is_inline_phrasing_wrapper(name) {
                        return false;
                    }
                    if inline_node_has_alphanumeric_prose(sib, &mut budget) {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    };

    let mut cur = node;
    for _ in 0..=4 {
        if scan_side(&mut cur.prev_siblings()) || scan_side(&mut cur.next_siblings()) {
            return true;
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        if !parent
            .value()
            .as_element()
            .is_some_and(|e| is_inline_phrasing_wrapper(e.name()))
        {
            break;
        }
        cur = parent;
    }
    false
}

fn is_attached_to_root(
    doc: &Html,
    root_id: NodeId,
    id: NodeId,
    memo: &mut HashMap<NodeId, bool>,
) -> bool {
    if let Some(&attached) = memo.get(&id) {
        return attached;
    }
    let mut path = Vec::new();
    let mut cur = id;
    let attached = loop {
        if cur == root_id {
            break true;
        }
        if let Some(&cached) = memo.get(&cur) {
            break cached;
        }
        path.push(cur);
        match doc.tree.get(cur).and_then(|node| node.parent()) {
            Some(parent) => cur = parent.id(),
            None => break false,
        }
    };
    for node_id in path {
        memo.insert(node_id, attached);
    }
    attached
}

pub(super) fn prune_dom(
    doc: &mut Html,
    mode: ExtractionScope,
    rescued_ids: &HashSet<NodeId>,
    hints: &mut RenderHints,
    page_url: Option<&Url>,
    stylesheet: &StaticStylesheet,
) -> HashMap<NodeId, NodeMetrics> {
    let clean_or_article = matches!(mode, ExtractionScope::Clean | ExtractionScope::Article);
    let mut to_detach: Vec<NodeId> = Vec::new();
    let mut orphan_candidates = HashSet::new();
    let mut selectors = Vec::new();
    let mut pre_toolbars: HashSet<NodeId> = HashSet::new();
    let mut btn_groups: HashMap<String, Vec<NodeId>> = HashMap::new();
    let mut anchor_groups: HashMap<String, Vec<(NodeId, Option<String>)>> = HashMap::new();
    let mut base_pairs_cache: Option<HashSet<(Cow<'_, str>, Cow<'_, str>)>> = None;
    let (comparison_cells, tex_typesetter) = crate::extract::html_markdown::scan_render_hints(doc);
    hints.comparison_cells = comparison_cells;
    hints.tex_typesetter = tex_typesetter;
    hints.cells.extend(&hints.comparison_cells);
    let mut landmarks = HashMap::new();
    let mut protected_desc_memo: HashMap<NodeId, bool> = HashMap::new();
    let mut h1_desc_memo: HashMap<NodeId, bool> = HashMap::new();
    let mut tabs = Vec::new();
    let doc_root_id = doc.root_element().id();

    if let Some(root) = doc.tree.get(doc.root_element().id()) {
        let (collapsed_ids, utilities) = if clean_or_article {
            collect_collapsed_and_utility_nodes(root)
        } else {
            (HashSet::new(), HashSet::new())
        };
        let mut table_facts: Option<TableFacts> = None;
        let mut stack = vec![(root, PruneAncestors::default())];
        while let Some((node, ctx)) = stack.pop() {
            if ctx.in_layout
                && matches!(node.value(), Node::Text(t) if t.trim()=="|")
                && in_action_bar(node)
                && node
                    .parent()
                    .and_then(|p| p.value().as_element())
                    .is_some_and(|e| matches!(e.name(), "span" | "font" | "small" | "div"))
                && [node.prev_sibling(), node.next_sibling()]
                    .iter()
                    .flatten()
                    .any(|n| matches!(n.value(),Node::Element(e) if e.name()=="a"))
            {
                to_detach.push(node.id());
                continue;
            }
            let Node::Element(el) = node.value() else {
                for child in node.children().rev() {
                    stack.push((child, ctx));
                }
                continue;
            };

            let tag = el.name();
            let id = node.id();

            if has_class_token(el, "tabbed-set") {
                tabs.extend(tab_pairs(node));
            }
            let counter = el
                .attr("class")
                .filter(|s| has_sr_only_class(s))
                .and_then(|_| counter_pair(node));
            if let Some(id) = counter {
                to_detach.push(id);
            }
            if (!ctx.in_headered_table && source_gutter(node, el))
                || (clean_or_article
                    && ((tag == "table" && navigation_table(node, false))
                        || editorial_widget(node, el)
                        || wiki_categories(node, el)
                        || (!rescued_ids.contains(&id) && utilities.contains(&id))
                        || has_class_token(el, "mw-editsection")
                        || (tag == "a" && wiki_edit_link(node, el))))
            {
                to_detach.push(id);
                continue;
            }
            crate::extract::html_markdown::register_cells(node, el, &mut hints.cells);
            let cell = if hints.cells.contains(&id) {
                if !cell_has_visible_text(node) {
                    hints.empty_cells.insert(id);
                }
                if let Some(label) = lone_cell_icon_label(node, stylesheet) {
                    hints.cell_icon_labels.insert(id, label);
                }
                Some(id)
            } else if is_table_cell(el) {
                None
            } else {
                ctx.cell
            };

            // Always strip inert elements and pre/heading noise controls.
            if is_inert_tag(tag)
                || pre_toolbars.contains(&id)
                || (ctx.in_pre
                    && (tag == "button"
                        || has_role_token(el, &["button"])
                        || has_class_token(el, "line-numbers-rows")))
                || (ctx.in_heading && tag == "button")
            {
                to_detach.push(id);
                continue;
            }
            if tag == "pre" && !ctx.in_pre {
                collect_pre_sibling_toolbar_ids(node, &mut pre_toolbars);
                if clean_or_article {
                    collect_external_pre_sibling_toolbar_ids(
                        node,
                        rescued_ids,
                        &mut pre_toolbars,
                        &mut to_detach,
                    );
                }
            }

            if clean_or_article {
                // Plan selectors identify projected columns before clean-mode removal.
                if tag == "select" {
                    selectors.push(id);
                    continue;
                }
                let is_root_tag = matches!(tag, "html" | "body");
                let mut detach_self =
                    matches!(tag, "nav" | "footer" | "option" | "optgroup" | "datalist")
                        || (tag == "form" && is_control_form(node, ctx.in_landmark))
                        || (!is_root_tag
                            && el.attr("inert").is_some()
                            && !rescued_ids.contains(&id))
                        || (tag == "header"
                            && (!subtree_has_memo(node, &mut h1_desc_memo, |e| e.name() == "h1")
                                || (!ctx.in_landmark && is_chrome_header(node, &mut landmarks))));

                let mut mark_math_only = false;
                let mut is_sr_rescued = false;
                let is_rescued = !detach_self && rescued_ids.contains(&id);

                if !detach_self
                    && !is_root_tag
                    && !is_rescued
                    && is_aria_boilerplate_element(el, tag)
                {
                    let vis = classify_element_visibility(el);
                    if vis != ElementVisibility::HardExcluded && find_tex_annotation(node).is_some()
                    {
                        mark_math_only = true;
                    } else {
                        detach_self = true;
                    }
                }

                if !detach_self
                    && !is_root_tag
                    && !is_rescued
                    && !is_landmark_element(el)
                    && (el.attr("id").is_some() || el.attr("class").is_some())
                {
                    let has_sr = el.attr("class").is_some_and(has_sr_only_class);
                    // Consume the empty slot once, in document order.
                    if has_sr {
                        if counter.is_some()
                            || cell.is_some_and(|id| {
                                hints.empty_cells.contains(&id)
                                    && collapsed_node_text(node).is_some_and(|s| s.len() <= 64)
                                    && hints.empty_cells.remove(&id)
                            })
                        {
                            is_sr_rescued = true;
                        } else if is_math_container(el) && find_tex_annotation(node).is_some() {
                            mark_math_only = true;
                        } else {
                            detach_self = true;
                        }
                    } else {
                        let has_bp_pattern =
                            has_boilerplate_pattern_attr(el.attr("id"), el.attr("class"));
                        let has_disc_hidden =
                            el.attr("class").is_some_and(has_disclosure_hidden_class)
                                && (!warning_class(el) || hidden_warning(el));
                        let is_collapsed_panel = !collapsed_ids.is_empty()
                            && !ctx.in_landmark
                            && el
                                .attr("id")
                                .is_some_and(|id_attr| collapsed_ids.contains(id_attr));
                        if (has_bp_pattern || has_disc_hidden || is_collapsed_panel)
                            && !subtree_has_memo(
                                node,
                                &mut protected_desc_memo,
                                is_heading_or_landmark,
                            )
                        {
                            if !has_bp_pattern && find_tex_annotation(node).is_some() {
                                mark_math_only = true;
                            } else {
                                detach_self = true;
                            }
                        }
                    }
                }

                if !detach_self && !is_root_tag && !is_sr_rescued {
                    let eff_vis = stylesheet
                        .classify_element(el, ctx.in_foreign_object)
                        .or_else(|| {
                            el.attr("style")
                                .map(|style| style_visibility(el, style, ctx.in_foreign_object))
                        });
                    match eff_vis {
                        None | Some(ElementVisibility::Visible) => {}
                        Some(ElementVisibility::HardExcluded) => {
                            if is_math_container(el) && find_tex_annotation(node).is_some() {
                                mark_math_only = true;
                            } else {
                                detach_self = true;
                            }
                        }
                        Some(ElementVisibility::StructuralDisclosureHidden) if !is_rescued => {
                            if find_tex_annotation(node).is_some() {
                                mark_math_only = true;
                            } else {
                                detach_self = true;
                            }
                        }
                        Some(ElementVisibility::StructuralDisclosureHidden) => {}
                    }
                }

                if !detach_self && tag == "img" && is_prunable_img(el, ctx.in_button, ctx.in_figure)
                {
                    detach_self = true;
                }

                if !detach_self
                    && tag.contains('-')
                    && contains_ascii_ci(tag.as_bytes(), b"screen-reader")
                    && !subtree_has_memo(node, &mut protected_desc_memo, is_heading_or_landmark)
                {
                    detach_self = true;
                }

                if !detach_self
                    && !matches!(tag, "html" | "body" | "main" | "article")
                    && is_ad_wrapper_element(el)
                    && !subtree_has_memo(node, &mut protected_desc_memo, is_heading_or_landmark)
                    && collapsed_node_text(node).is_none_or(|t| t.len() <= 60)
                {
                    detach_self = true;
                }

                // Evaluate parent-detaching rules even when the trigger node itself is
                // already marked `detach_self` (e.g. a CSS-only popup menu whose checkbox
                // has `style="display:none"`, `hidden`, `sr-only`, or `aria-hidden="true"`).
                if tag == "input"
                    && el
                        .attr("type")
                        .is_some_and(|t| t.eq_ignore_ascii_case("checkbox"))
                    && el.attr("aria-haspopup") == Some("true")
                    && el.attr("checked").is_none()
                {
                    if let Some(parent) = node.parent() {
                        let is_safe_box = matches!(
                            parent.value(),
                            Node::Element(p) if !matches!(p.name(), "html" | "body" | "main" | "article" | "header" | "form" | "section")
                        );
                        if is_safe_box
                            && !subtree_has_memo(
                                parent,
                                &mut protected_desc_memo,
                                is_heading_or_landmark,
                            )
                        {
                            to_detach.push(parent.id());
                        }
                    }
                }

                if tag == "a" && el.attr("href").is_some() {
                    if !detach_self
                        && ((ctx.in_layout && is_layout_action(node, el))
                            || is_heading_permalink_anchor(node)
                            || matches!(extract_cf_email(el), Some(CfEmailDecoded::ShareQuery)))
                    {
                        detach_self = true;
                    } else if let Some(skip_target) = standalone_skip_link_detach_target(node) {
                        if skip_target == id {
                            detach_self = true;
                        } else {
                            to_detach.push(skip_target);
                        }
                    }
                }

                if !detach_self
                    && tag == "button"
                    && ((!ctx.in_landmark && is_skip_text(node))
                        || (!ctx.in_form && is_copy_page_action_button(node, el)))
                {
                    detach_self = true;
                }

                if detach_self {
                    if is_aria_hidden_true(el) {
                        if let Some(parent) = node.parent().filter(|p| {
                            p.value()
                                .as_element()
                                .is_some_and(|el| matches!(el.name(), "span" | "div"))
                        }) {
                            orphan_candidates.insert(parent.id());
                        }
                    }
                    to_detach.push(id);
                    continue;
                }
                if !ctx.in_pre && !ctx.in_table && !ctx.in_heading && !rescued_ids.contains(&id) {
                    if tag == "button"
                        && !ctx.in_form
                        && el.attr("href").is_none()
                        && el.attr("formaction").is_none()
                        && !el
                            .attr("type")
                            .is_some_and(|t| t.trim().eq_ignore_ascii_case("submit"))
                    {
                        if let Some(label) = collapsed_node_text(node)
                            .filter(|s| s.chars().count() <= MICRO_CONTROL_MAX_LABEL_CHARS)
                        {
                            btn_groups.entry(label).or_default().push(id);
                        }
                    } else if tag == "a" {
                        if let Some(kind) =
                            classify_micro_control_anchor(el, page_url, &mut base_pairs_cache)
                        {
                            if !(matches!(kind, MicroAnchorKind::Fragment(_))
                                && is_inline_prose_fragment_anchor(node))
                            {
                                if let Some(label) = collapsed_node_text(node)
                                    .filter(|s| s.chars().count() <= MICRO_CONTROL_MAX_LABEL_CHARS)
                                {
                                    let frag = match kind {
                                        MicroAnchorKind::Fragment(f) => Some(f),
                                        MicroAnchorKind::ActionOrPlaceholder => None,
                                    };
                                    anchor_groups.entry(label).or_default().push((id, frag));
                                }
                            }
                        }
                    }
                }
                if mark_math_only {
                    hints.math_only_nodes.insert(id);
                }
            }

            let (headered, is_layout_table) = if tag == "table" && clean_or_article {
                let facts = table_facts.get_or_insert_with(|| TableFacts::from_root(root, hints));
                let h = facts.get(id).is_some_and(|f| f.has_header_or_caption);
                (h, is_nested_layout_table(node, Some(facts)))
            } else if tag == "table" {
                let facts = table_facts.get_or_insert_with(|| TableFacts::from_root(root, hints));
                (
                    facts.get(id).is_some_and(|f| f.has_header_or_caption),
                    false,
                )
            } else {
                (false, false)
            };
            let child_ctx = PruneAncestors {
                cell,
                in_foreign_object: ctx.in_foreign_object
                    || tag.eq_ignore_ascii_case("foreignObject"),
                in_table: ctx.in_table || is_table_root(el),
                in_headered_table: ctx.in_headered_table || headered,
                in_layout: if clean_or_article && tag == "table" {
                    is_layout_table || (ctx.in_layout && !headered)
                } else {
                    ctx.in_layout
                },
                in_pre: ctx.in_pre || tag == "pre",
                in_heading: ctx.in_heading || is_heading_tag(tag),
                in_landmark: ctx.in_landmark || is_landmark_element(el),
                in_button: ctx.in_button || tag == "button",
                in_figure: ctx.in_figure || tag == "figure",
                in_form: ctx.in_form || tag == "form",
            };
            for child in node.children().rev() {
                stack.push((child, child_ctx));
            }
        }
    }

    for (label, panel) in tabs {
        if let Some(mut panel) = doc.tree.get_mut(panel) {
            panel.prepend(Node::Text(Text { text: " ".into() }));
            panel.prepend_id(label);
        }
    }
    detach_nodes(doc, to_detach);
    let orphans = orphan_candidates
        .into_iter()
        .filter(|id| doc.tree.get(*id).is_some_and(orphan_navigation))
        .collect();
    detach_nodes(doc, orphans);

    // Full scope never runs link-density pruning or metric-based root selection.
    if !clean_or_article {
        return HashMap::new();
    }

    if !btn_groups.is_empty() || !anchor_groups.is_empty() {
        let mut attached_memo: HashMap<NodeId, bool> = HashMap::new();
        let mut micro_detach: Vec<NodeId> = Vec::new();
        let mut suppressed_buttons = 0usize;
        let mut suppressed_anchors = 0usize;

        for mut ids in btn_groups.into_values() {
            if ids.len() < MICRO_BUTTON_MIN_REPEATS {
                continue;
            }
            ids.retain(|&id| is_attached_to_root(doc, doc_root_id, id, &mut attached_memo));
            if ids.len() >= MICRO_BUTTON_MIN_REPEATS {
                suppressed_buttons += ids.len();
                micro_detach.extend(ids);
            }
        }

        for entries in anchor_groups.into_values() {
            if entries.len() < MICRO_ANCHOR_MIN_REPEATS {
                continue;
            }
            let mut live_ids = Vec::with_capacity(entries.len());
            let mut first_frag: Option<String> = None;
            let mut distinct_frags = false;
            for (id, frag) in entries {
                if !is_attached_to_root(doc, doc_root_id, id, &mut attached_memo) {
                    continue;
                }
                if let Some(f) = frag {
                    if let Some(first) = &first_frag {
                        if first != &f {
                            distinct_frags = true;
                            break;
                        }
                    } else {
                        first_frag = Some(f);
                    }
                }
                live_ids.push(id);
            }
            if !distinct_frags && live_ids.len() >= MICRO_ANCHOR_MIN_REPEATS {
                suppressed_anchors += live_ids.len();
                micro_detach.extend(live_ids);
            }
        }

        if !micro_detach.is_empty() {
            detach_nodes(doc, micro_detach);
            crate::log::debug!(
                "pruned {} repeated micro-controls ({} buttons, {} anchors)",
                suppressed_buttons + suppressed_anchors,
                suppressed_buttons,
                suppressed_anchors
            );
        }
    }

    crate::extract::html_markdown::dedup_responsive_tables(doc, rescued_ids, &mut selectors);
    detach_nodes(doc, selectors);

    // Single-pass O(N) metrics for landmark-protected link-density pruning & root selection.
    let (mut metrics, _) = collect_doc_metrics(doc);

    let mut density_detach = Vec::new();
    if let Some(root) = doc.tree.get(doc.root_element().id()) {
        collect_link_density_prune_ids(root, &metrics, &mut density_detach);
        if mode == ExtractionScope::Article {
            collect_article_recirculation_prune_ids(root, &metrics, &mut density_detach);
            collect_article_link_led_prune_ids(root, &metrics, &mut density_detach);
        }
    }
    if !density_detach.is_empty() {
        detach_nodes(doc, density_detach);
        // Article mode narrows its root on post-prune metrics.
        if mode == ExtractionScope::Article {
            metrics = collect_doc_metrics(doc).0;
        }
    }

    metrics
}

pub(super) fn detach_nodes(doc: &mut Html, ids: Vec<NodeId>) {
    for id in ids {
        if let Some(mut node) = doc.tree.get_mut(id) {
            if node.parent().is_some() {
                node.detach();
            }
        }
    }
}

fn is_link_chrome(el: &Element, compounds: bool) -> bool {
    [el.attr("class"), el.attr("id")]
        .into_iter()
        .flatten()
        .any(|value| {
            value.split_ascii_whitespace().any(|token| {
                let token = token.to_ascii_lowercase().replace('_', "-");
                if !compounds {
                    return matches!(
                        token.as_str(),
                        "widget" | "newsletter" | "related" | "sidebar" | "link-farm"
                    );
                }
                token.contains("tag-cloud")
                    || token.contains("link-farm")
                    || token.split('-').any(|part| {
                        matches!(
                            part,
                            "widget"
                                | "newsletter"
                                | "related"
                                | "sidebar"
                                | "pagination"
                                | "breadcrumb"
                                | "breadcrumbs"
                                | "tagcloud"
                        )
                    })
            })
        })
}

/// Minimum non-link prose bytes required for a sibling block to survive beside a
/// link-dense child container (short menu titles like "Quick links" or "Resources"
/// remain below this floor and stay pruned with their box).
const NON_LINK_SIBLING_MIN_BYTES: usize = 32;

fn is_generic_link_dense(m: &NodeMetrics, min_links: usize, allow_headings: bool) -> bool {
    !m.has_landmark
        && (m.heading_count == 0 || allow_headings)
        && m.code_bytes == 0
        && m.link_count >= min_links
        && m.prose_bytes > 0
        && m.link_text_bytes * 100 > m.prose_bytes * 65
        && m.link_text_chars <= 32 * m.link_count
}

/// Returns `true` when a generic wrapper (`div`/`section`) only trips link-density
/// because of one or more independently prunable link-dense sub-containers sitting
/// beside substantial non-link prose (such as a version/effective-date notice beside
/// an archive chip toolbar). Descending prunes the link-dense child(ren) while
/// preserving the non-link sibling.
fn has_separable_prose_sibling(
    mut node: NodeRef<'_>,
    metrics: &HashMap<NodeId, NodeMetrics>,
    min_links: usize,
    memo: &mut HashMap<(NodeId, usize), bool>,
) -> bool {
    let mut chain = Vec::new();
    let branch = loop {
        if let Some(&cached) = memo.get(&(node.id(), min_links)) {
            for id in chain {
                memo.insert((id, min_links), cached);
            }
            return cached;
        }
        let Some(el) = node.value().as_element() else {
            memo.insert((node.id(), min_links), false);
            for id in chain {
                memo.insert((id, min_links), false);
            }
            return false;
        };
        if !matches!(el.name(), "div" | "section") || is_link_chrome(el, true) {
            memo.insert((node.id(), min_links), false);
            for id in chain {
                memo.insert((id, min_links), false);
            }
            return false;
        }
        let mut child_els = node.child_elements().filter(|child| {
            metrics
                .get(&child.id())
                .is_some_and(|m| m.prose_bytes > 0 || m.link_count > 0)
        });
        let Some(first) = child_els.next() else {
            memo.insert((node.id(), min_links), false);
            for id in chain {
                memo.insert((id, min_links), false);
            }
            return false;
        };
        if child_els.next().is_none() {
            let parent_bytes = metrics.get(&node.id()).map_or(0, |m| m.prose_bytes);
            let first_bytes = metrics.get(&first.id()).map_or(0, |m| m.prose_bytes);
            if parent_bytes == first_bytes {
                chain.push(node.id());
                node = first;
                continue;
            }
        }
        break node;
    };

    let mut valid = true;
    let mut has_prose_sibling = false;
    let mut has_prunable_link_child = false;
    let mut child_prose_sum = 0usize;
    for child in branch.child_elements() {
        let Some(cm) = metrics.get(&child.id()) else {
            continue;
        };
        child_prose_sum += cm.prose_bytes;
        if cm.prose_bytes == 0 && cm.link_count == 0 {
            continue;
        }
        let Some(child_el) = child.value().as_element() else {
            valid = false;
            break;
        };
        if cm.link_count == 0 {
            if !is_link_chrome(child_el, true) && cm.prose_bytes >= NON_LINK_SIBLING_MIN_BYTES {
                has_prose_sibling = true;
            }
        } else if !matches!(child_el.name(), "html" | "body" | "head" | "header")
            && child_el.attr("id") != Some("side-menu")
            && is_generic_link_dense(cm, min_links, false)
        {
            has_prunable_link_child = true;
        } else {
            valid = false;
            break;
        }
    }
    if valid {
        let branch_prose = metrics.get(&branch.id()).map_or(0, |m| m.prose_bytes);
        if branch_prose.saturating_sub(child_prose_sum) >= NON_LINK_SIBLING_MIN_BYTES {
            has_prose_sibling = true;
        }
    }
    let result = valid && has_prose_sibling && has_prunable_link_child;
    memo.insert((branch.id(), min_links), result);
    for id in chain {
        memo.insert((id, min_links), result);
    }
    result
}

fn collect_link_density_prune_ids(
    root: NodeRef<'_>,
    metrics: &HashMap<NodeId, NodeMetrics>,
    out: &mut Vec<NodeId>,
) {
    let removable_aside = |node: NodeRef<'_>| {
        node.value()
            .as_element()
            .is_some_and(|e| e.name() == "aside")
            && metrics.get(&node.id()).is_none_or(|m| {
                !m.has_landmark
                    && !m.has_h1
                    && !m.has_table_header
                    && m.code_bytes == 0
                    && (m.prose_bytes.saturating_sub(m.link_text_bytes) < 180
                        || (m.link_count >= 5 && m.link_text_bytes * 100 >= m.prose_bytes * 65))
            })
    };
    // A directory index may be the only content of an otherwise empty
    // source viewer. Protect its enclosing layout, but not adjacent menus.
    let mut layouts = HashSet::new();
    let directory = root
        .descendants()
        .find(|n| matches!(n.value(),Node::Element(e) if e.attr("id")==Some("side-menu")))
        .filter(|menu| {
            let Some(body) = root
                .child_elements()
                .find(|n| matches!(n.value(),Node::Element(e) if e.name()=="body"))
                .and_then(|n| metrics.get(&n.id()))
            else {
                return false;
            };
            metrics.get(&menu.id()).is_some_and(|m| {
                if m.link_count == 0 || body.code_bytes != 0 {
                    return false;
                }
                // Nav, footer and boilerplate headers are already detached.
                // Discount only outermost discarded asides, never the menu twice.
                let mut remaining = body.prose_bytes.saturating_sub(m.prose_bytes);
                let mut pending = vec![root];
                while let Some(n) = pending.pop() {
                    if n.id() == menu.id() {
                        continue;
                    }
                    if removable_aside(n) {
                        if let Some(aside) = metrics.get(&n.id()) {
                            remaining = remaining.saturating_sub(aside.prose_bytes);
                        }
                    } else {
                        pending.extend(n.child_elements());
                    }
                }
                remaining < 256
            })
        })
        .map(|menu| {
            layouts.extend(menu.ancestors().map(|n| n.id()));
            menu.id()
        });
    let mut separable_memo: HashMap<(NodeId, usize), bool> = HashMap::new();
    let mut stack = vec![(root, false, false, false)];
    while let Some((node, in_protected, in_header, in_content)) = stack.pop() {
        let Node::Element(el) = node.value() else {
            for child in node.children().rev() {
                stack.push((child, in_protected, in_header, in_content));
            }
            continue;
        };

        let tag = el.name();
        let now_protected =
            in_protected || is_protected_container(el) || directory == Some(node.id());
        let now_header = in_header || tag == "header";
        let content = in_content
            || matches!(el.attr("id"), Some("main" | "content" | "main-content"))
            || is_landmark_element(el)
            || (tag == "table" && metrics.get(&node.id()).is_some_and(|m| m.has_table_header));
        // A substantial explanatory aside is part of the article. Evaluate
        // it after stripping forms and hidden chrome, with the other widgets.
        if removable_aside(node) {
            out.push(node.id());
            continue;
        }
        if matches!(tag, "div" | "section" | "ul" | "ol")
            && metrics.get(&node.id()).is_some_and(|m| {
                !m.has_landmark
                    && !m.has_h1
                    && m.code_bytes == 0
                    && !m.has_table_header
                    && ((m.prose_bytes.saturating_sub(m.link_text_bytes) < 240
                        && ((m.link_count >= 2 && m.link_text_bytes * 100 >= m.prose_bytes * 40)
                            || (el.attr("class").is_some_and(|c| c.contains("newsletter"))
                                && (m.link_count > 0 || m.prose_bytes < 100))))
                        || (m.link_count >= 5 && m.link_text_bytes * 100 >= m.prose_bytes * 65))
            })
            // Editorial sections such as "related-work" can contain
            // citations. Inside content, expand matching only on lists.
            && is_link_chrome(
                el,
                !content || matches!(tag, "ul" | "ol") || has_class_token(el, "columns"),
            )
        {
            out.push(node.id());
            continue;
        }
        if !content
            && matches!(tag, "center" | "span")
            && metrics.get(&node.id()).is_some_and(|m| {
                m.link_count >= 5
                    && m.link_text_chars <= 20 * m.link_count
                    && m.link_text_bytes * 100 > m.prose_bytes * 80
                    && m.heading_count == 0
                    && m.code_bytes == 0
            })
            && collapsed_node_text(node).is_some_and(|text| !text.contains(['.', '!', '?']))
        {
            out.push(node.id());
            continue;
        }

        if (!now_protected || (el.attr("id") == Some("side-menu") && directory != Some(node.id())))
            && !layouts.contains(&node.id())
            && !matches!(tag, "html" | "body" | "head" | "header")
        {
            if let Some(m) = metrics.get(&node.id()) {
                let min_links = if in_header { 2 } else { 3 };
                let is_side_menu = el.attr("id") == Some("side-menu");
                if is_generic_link_dense(m, min_links, is_side_menu)
                    && (in_header
                        || is_side_menu
                        || !has_separable_prose_sibling(
                            node,
                            metrics,
                            min_links,
                            &mut separable_memo,
                        ))
                {
                    out.push(node.id());
                    continue;
                }
            }
        }

        // A heading can introduce a standalone list, or an API index
        // with an intervening explanatory paragraph (including bare body).
        let mut heading = false;
        for child in node.child_elements() {
            let e = child.value().as_element().unwrap();
            let columns = e.name() == "div"
                && has_class_token(e, "columns")
                && child.child_elements().any(|c| {
                    c.value()
                        .as_element()
                        .is_some_and(|l| matches!(l.name(), "ul" | "ol"))
                });
            let primary = heading
                && !now_header
                && tag != "aside"
                && !is_link_chrome(e, true)
                && (columns || (content && matches!(e.name(), "ul" | "ol")));
            heading = is_heading_tag(e.name()) || (heading && e.name() == "p");
            stack.push((child, now_protected || primary, now_header, content));
        }
    }
}

const RECIRCULATION_ATTR_PATTERNS: &[&str] = &[
    "related-articles",
    "related-stories",
    "related-posts",
    "related-episodes",
    "related-content",
    "most-popular",
    "popular-posts",
    "trending-posts",
    "recommended-posts",
    "more-stories",
    "more-from",
    "article-recommendations",
];

fn is_ad_wrapper_element(el: &Element) -> bool {
    const AD_DATA_ATTRS: &[&str] = &[
        "data-ad-wrapper",
        "data-ad-slot",
        "data-ad-container",
        "data-ad-unit",
        "data-ad-region",
        "data-google-query-id",
    ];
    if AD_DATA_ATTRS.iter().any(|attr| el.attr(attr).is_some()) {
        return true;
    }
    el.attr("aria-label")
        .is_some_and(|label| contains_ascii_ci(label.as_bytes(), b"advertisement"))
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::extract) enum CfEmailDecoded {
    InlineAddress(String),
    ShareQuery,
}

fn decode_cf_email_hex(raw_hex: &str) -> Option<String> {
    let hex = raw_hex.trim();
    let raw = hex.as_bytes();
    if raw.len() < 4 || raw.len() > 2048 || !raw.len().is_multiple_of(2) {
        return None;
    }
    let (pairs, _) = raw.as_chunks::<2>();
    let (&first, rest) = pairs.split_first()?;
    let key = crate::extract::url::hex_byte(first[0], first[1])?;
    let mut bytes = Vec::with_capacity(rest.len());
    for &pair in rest {
        bytes.push(crate::extract::url::hex_byte(pair[0], pair[1])? ^ key);
    }
    let decoded = String::from_utf8(bytes).ok()?;
    let trimmed = decoded.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    Some(trimmed.to_string())
}

pub(in crate::extract) fn extract_cf_email(el: &Element) -> Option<CfEmailDecoded> {
    let raw_hex = if let Some(cf) = el.attr("data-cfemail") {
        cf
    } else if el.name() == "a" {
        let href = el.attr("href")?;
        let marker = "/cdn-cgi/l/email-protection#";
        let pos = href.find(marker)?;
        let rest = &href[pos + marker.len()..];
        rest.split(['?', '&', ' ', '\t', '\r', '\n']).next()?
    } else {
        return None;
    };
    let decoded = decode_cf_email_hex(raw_hex)?;
    if decoded.starts_with('?') || decoded.to_ascii_lowercase().starts_with("mailto:?") {
        Some(CfEmailDecoded::ShareQuery)
    } else {
        Some(CfEmailDecoded::InlineAddress(decoded))
    }
}

pub(in crate::extract) fn is_cf_email_placeholder(node: NodeRef<'_>) -> bool {
    let Some(text) = collapsed_node_text(node) else {
        return true;
    };
    let lower = text.to_ascii_lowercase();
    lower == "[email protected]" || lower == "email protected"
}

fn has_recirculation_attr(id: Option<&str>, class: Option<&str>) -> bool {
    let check = |val: &str| {
        RECIRCULATION_ATTR_PATTERNS
            .iter()
            .any(|pat| contains_word_prefix_ci(val, pat))
    };
    id.is_some_and(check) || class.is_some_and(check)
}

fn is_recirculation_heading_text(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "related stories"
            | "related articles"
            | "related posts"
            | "related episodes"
            | "most popular"
            | "popular stories"
            | "trending now"
            | "recommended stories"
            | "recommended for you"
    ) || (lower.starts_with("more from ") && lower.len() <= 40)
}

#[derive(Clone, Copy, Default)]
struct RecircSummary {
    first_event: Option<bool>,
    article_cards: u8,
    linked_headings: u8,
    has_link: bool,
}

fn collect_recirc_summaries(root: NodeRef<'_>) -> HashMap<NodeId, RecircSummary> {
    enum Step<'a> {
        Enter {
            node: NodeRef<'a>,
            parent: usize,
        },
        Exit {
            node: NodeRef<'a>,
            acc: usize,
            parent: usize,
        },
    }

    let mut out = HashMap::new();
    let mut accs = vec![RecircSummary::default()];
    let mut stack = vec![Step::Enter {
        node: root,
        parent: 0,
    }];
    while let Some(step) = stack.pop() {
        match step {
            Step::Exit { node, acc, parent } => {
                let info = accs.pop().expect("balanced recirc accumulator");
                debug_assert_eq!(accs.len(), acc);
                let el = node.value().as_element().expect("exit node is element");
                let tag = el.name();
                let is_recirc_container = matches!(tag, "div" | "section" | "aside" | "ul");
                if is_recirc_container {
                    out.insert(node.id(), info);
                }
                let is_link_here = tag == "a" && el.attr("href").is_some();
                let self_has_link = is_link_here || info.has_link;
                let p = &mut accs[parent];
                p.has_link |= self_has_link;
                p.article_cards = p
                    .article_cards
                    .saturating_add(info.article_cards)
                    .saturating_add(u8::from(tag == "article"))
                    .min(2);
                let is_recirc_heading = matches!(tag, "h2" | "h3" | "h4");
                p.linked_headings = p
                    .linked_headings
                    .saturating_add(info.linked_headings)
                    .saturating_add(u8::from(is_recirc_heading && self_has_link))
                    .min(2);
                if p.first_event.is_none() {
                    if is_recirc_heading {
                        p.first_event = Some(
                            collapsed_node_text(node)
                                .is_some_and(|text| is_recirculation_heading_text(&text)),
                        );
                    } else {
                        p.first_event = info.first_event;
                    }
                }
            }
            Step::Enter { node, parent } => match node.value() {
                Node::Text(t) => {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() && accs[parent].first_event.is_none() {
                        accs[parent].first_event = Some(is_recirculation_heading_text(trimmed));
                    }
                }
                Node::Element(_) => {
                    let acc_idx = accs.len();
                    accs.push(RecircSummary::default());
                    stack.push(Step::Exit {
                        node,
                        acc: acc_idx,
                        parent,
                    });
                    for child in node.children().rev() {
                        stack.push(Step::Enter {
                            node: child,
                            parent: acc_idx,
                        });
                    }
                }
                _ => {}
            },
        }
    }
    out
}

fn collect_article_recirculation_prune_ids(
    root: NodeRef<'_>,
    metrics: &HashMap<NodeId, NodeMetrics>,
    out: &mut Vec<NodeId>,
) {
    let mut summaries: Option<HashMap<NodeId, RecircSummary>> = None;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let Node::Element(el) = node.value() else {
            for child in node.children().rev() {
                stack.push(child);
            }
            continue;
        };

        let tag = el.name();
        if matches!(tag, "div" | "section" | "aside" | "ul") {
            if let Some(m) = metrics.get(&node.id()) {
                if !m.has_h1 && m.code_bytes == 0 {
                    let non_link_prose = m.prose_bytes.saturating_sub(m.link_text_bytes);
                    let link_heavy = m.link_count >= 1
                        && m.prose_bytes > 0
                        && m.link_text_bytes * 100 >= m.prose_bytes * 40;
                    let attr_match = has_recirculation_attr(el.attr("id"), el.attr("class"));
                    let mut info = || {
                        summaries
                            .get_or_insert_with(|| collect_recirc_summaries(root))
                            .get(&node.id())
                            .copied()
                            .unwrap_or_default()
                    };
                    let heading_match = if attr_match {
                        true
                    } else {
                        info().first_event == Some(true)
                    };
                    if heading_match {
                        let card_grid = if non_link_prose <= 80 || link_heavy {
                            false
                        } else {
                            let s = info();
                            s.article_cards >= 2 || s.linked_headings >= 2
                        };
                        if non_link_prose <= 80 || link_heavy || card_grid {
                            out.push(node.id());
                            continue;
                        }
                    }
                }
            }
        }

        for child in node.children().rev() {
            stack.push(child);
        }
    }
}

const LINK_LED_MIN_PROSE: usize = 300;
const LINK_LED_PROSE_MULTIPLE: usize = 2;
const LINK_LED_COMMA_FLOOR: usize = 10;
const LINK_LED_LIST_SHARE_PERCENT: usize = 50;

/// A `div` or `section` with several links whose text is at least half link text.
fn link_led_block(
    node: NodeRef<'_>,
    metrics: &HashMap<NodeId, NodeMetrics>,
) -> Option<NodeMetrics> {
    let el = node.value().as_element()?;
    let m = *metrics.get(&node.id())?;
    (matches!(el.name(), "div" | "section")
        && !(m.has_landmark || m.has_h1 || m.has_table_header || m.code_bytes > 0)
        && m.link_count >= 2
        && m.link_text_bytes * 2 >= m.prose_bytes.max(1))
    .then_some(m)
}

/// Count linked fields only if the row also has an independent text
/// field. One anchor wrapping the whole row supplies no such evidence.
pub(super) fn linked_fields(row: NodeRef<'_>, metrics: &HashMap<NodeId, NodeMetrics>) -> usize {
    let mut links = 0;
    let mut label = false;
    for field in row.child_elements().filter_map(|c| metrics.get(&c.id())) {
        if field.link_count > 0 {
            links += 1;
        } else if field.prose_bytes > 0 {
            label = true;
        }
    }
    if label {
        links
    } else {
        0
    }
}

/// Repeated rows with a status and multiple linked columns are data.
fn has_linked_rows(node: NodeRef<'_>, metrics: &HashMap<NodeId, NodeMetrics>) -> bool {
    node.child_elements()
        .filter(|row| {
            matches!(row.value(), Node::Element(el) if el.name() == "div")
                && linked_fields(*row, metrics) >= 2
        })
        .nth(1)
        .is_some()
}

/// Comma-rich text is annotated prose (citations, credits); a block that is
/// mostly list items is a link list the author placed in the body.
fn link_led_block_is_content(
    node: NodeRef<'_>,
    block: &NodeMetrics,
    metrics: &HashMap<NodeId, NodeMetrics>,
) -> bool {
    let (mut commas, mut list_bytes) = (0usize, 0usize);
    let mut pending = vec![node];
    while let Some(n) = pending.pop() {
        match n.value() {
            Node::Text(text) => commas += text.matches([',', '，', '、']).count(),
            Node::Element(el) if matches!(el.name(), "ul" | "ol" | "dl") => {
                list_bytes += metrics.get(&n.id()).map_or(0, |m| m.prose_bytes);
            }
            Node::Element(_) if has_linked_rows(n, metrics) => return true,
            _ => pending.extend(n.children()),
        }
    }
    commas >= LINK_LED_COMMA_FLOOR
        || list_bytes * 100 >= block.prose_bytes * LINK_LED_LIST_SHARE_PERCENT
}

/// Where a parent's running prose is at least twice the text of its link-led
/// child blocks, those blocks are teasers beside the body. Where they are a
/// larger share the page is a directory or gallery and they are its content.
fn collect_article_link_led_prune_ids(
    root: NodeRef<'_>,
    metrics: &HashMap<NodeId, NodeMetrics>,
    out: &mut Vec<NodeId>,
) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let m = metrics.get(&node.id()).copied().unwrap_or_default();
        let blocks: Vec<(NodeRef<'_>, NodeMetrics)> = node
            .child_elements()
            .filter_map(|child| Some((child, link_led_block(child, metrics)?)))
            .collect();
        let led: usize = blocks.iter().map(|(_, b)| b.prose_bytes).sum();
        let led_links: usize = blocks.iter().map(|(_, b)| b.link_text_bytes).sum();
        // Text outside the link-led blocks, with link text discounted throughout.
        let running = (m.prose_bytes + led_links).saturating_sub(m.link_text_bytes + led);
        let teasers = running >= LINK_LED_MIN_PROSE && led * LINK_LED_PROSE_MULTIPLE <= running;
        for (child, block) in &blocks {
            if teasers && !link_led_block_is_content(*child, block, metrics) {
                out.push(child.id());
            }
        }
        stack.extend(node.child_elements());
    }
}

fn is_skip_text(node: NodeRef<'_>) -> bool {
    collapsed_node_text(node)
        .is_some_and(|t| t.len() <= 48 && t.to_ascii_lowercase().starts_with("skip to "))
}

fn is_copy_page_action_label(label: &str) -> bool {
    eq_any_ci(
        label,
        &[
            "copy page",
            "copy markdown",
            "copy as markdown",
            "copy page as markdown",
            "copy for llm",
            "copy for llms",
            "copy url",
            "copy link",
            "copy page link",
            "copy to clipboard",
            "copy code",
        ],
    )
}

fn is_copy_page_action_button(node: NodeRef<'_>, el: &Element) -> bool {
    if el
        .attr("type")
        .is_some_and(|t| t.eq_ignore_ascii_case("submit"))
        || el.attr("aria-controls").is_some()
        || el.attr("aria-expanded").is_some()
        || has_role_token(el, &["tab"])
    {
        return false;
    }

    let mut parts: Vec<String> = Vec::new();
    let mut total_bytes = 0usize;
    let mut stack: Vec<NodeRef<'_>> = node.children().rev().collect();
    while let Some(cur) = stack.pop() {
        match cur.value() {
            Node::Text(t) => {
                if let Some(clean) = collapse_non_empty(t) {
                    total_bytes += clean.len();
                    if total_bytes > 64 || parts.len() >= 4 {
                        return false;
                    }
                    parts.push(clean);
                }
            }
            Node::Element(cel) => {
                let tag = cel.name();
                if is_inert_tag(tag) || tag == "svg" {
                    continue;
                }
                if tag == "a" || is_heading_tag(tag) || is_landmark_element(cel) {
                    return false;
                }
                for child in cur.children().rev() {
                    stack.push(child);
                }
            }
            _ => {}
        }
    }

    if parts.is_empty() {
        return false;
    }
    if parts.len() == 1 {
        return is_copy_page_action_label(&parts[0]);
    }
    let joined = parts.join(" ");
    if is_copy_page_action_label(&joined) {
        return true;
    }
    let mut saw_specific = false;
    for part in &parts {
        if is_copy_page_action_label(part) {
            saw_specific = true;
        } else if !part.eq_ignore_ascii_case("copy") {
            return false;
        }
    }
    saw_specific
}

fn is_skip_fragment_link(node: NodeRef<'_>) -> bool {
    let Node::Element(el) = node.value() else {
        return false;
    };
    el.attr("href")
        .is_some_and(|h| h.trim().starts_with('#') && h.trim().len() > 1)
        && is_skip_text(node)
}

fn container_only_skip_links(node: NodeRef<'_>) -> bool {
    let mut saw_skip = false;
    for desc in node.descendants() {
        match desc.value() {
            Node::Element(el) if el.name() == "a" => {
                if !is_skip_fragment_link(desc) {
                    return false;
                }
                saw_skip = true;
            }
            Node::Text(t)
                if !t.trim().is_empty()
                    && !desc
                        .ancestors()
                        .take_while(|a| a.id() != node.id())
                        .any(|a| matches!(a.value(), Node::Element(e) if e.name() == "a")) =>
            {
                return false;
            }
            _ => {}
        }
    }
    saw_skip
}

fn standalone_skip_link_detach_target(anchor: NodeRef<'_>) -> Option<NodeId> {
    if !is_skip_fragment_link(anchor) {
        return None;
    }
    let parent = anchor.parent()?;
    let Node::Element(parent_el) = parent.value() else {
        return None;
    };
    if container_only_skip_links(parent) {
        match parent_el.name() {
            "li" => {
                return parent
                    .parent()
                    .filter(|list| {
                        matches!(list.value(), Node::Element(e) if matches!(e.name(), "ul" | "ol"))
                            && container_only_skip_links(*list)
                    })
                    .map(|list| list.id())
                    .or_else(|| Some(parent.id()));
            }
            "div" | "p" | "span" => return Some(parent.id()),
            _ => {}
        }
    }
    let inside_landmark = anchor
        .ancestors()
        .any(|a| matches!(a.value(), Node::Element(e) if is_landmark_element(e)));
    if inside_landmark {
        return None;
    }
    let is_structural_parent = matches!(
        parent_el.name(),
        "body" | "div" | "header" | "nav" | "section" | "aside"
    ) || parent_el.name().contains('-');
    if !is_structural_parent {
        return None;
    }
    let has_sibling_prose = parent
        .children()
        .any(|c| matches!(c.value(), Node::Text(t) if !t.trim().is_empty()));
    if has_sibling_prose {
        return None;
    }
    Some(anchor.id())
}

fn is_heading_permalink_anchor(node: NodeRef<'_>) -> bool {
    let Node::Element(el) = node.value() else {
        return false;
    };
    let Some(href) = el.attr("href").map(str::trim) else {
        return false;
    };
    if !href.starts_with('#') {
        return false;
    }

    let has_permalink_class = el.attr("class").is_some_and(|cls| {
        cls.split_whitespace().any(|tok| {
            eq_any_ci(
                tok,
                &[
                    "headerlink",
                    "anchor",
                    "anchor-link",
                    "heading-anchor",
                    "pilcrow",
                    "permalink",
                    "self-link",
                    "section-anchor",
                ],
            )
        })
    });

    let inside_heading = node
        .ancestors()
        .any(|anc| matches!(anc.value(), Node::Element(e) if is_heading_tag(e.name())));

    let cleaned: String = node_raw_text(node)
        .chars()
        .filter(|&c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}' | '\u{2060}'
                )
        })
        .collect();
    if matches!(cleaned.as_str(), "¶" | "🔗") {
        return true;
    }
    (has_permalink_class || inside_heading) && matches!(cleaned.as_str(), "" | "#" | "§")
}

fn is_heading_or_landmark(el: &Element) -> bool {
    el.name() == "h1" || is_landmark_element(el)
}

fn subtree_has_memo(
    root: NodeRef<'_>,
    memo: &mut HashMap<NodeId, bool>,
    pred: fn(&Element) -> bool,
) -> bool {
    if let Some(&cached) = memo.get(&root.id()) {
        return cached;
    }
    let mut stack = vec![(root, false)];
    while let Some((node, expanded)) = stack.pop() {
        let id = node.id();
        if memo.contains_key(&id) {
            continue;
        }
        if expanded {
            let has = node
                .children()
                .any(|c| memo.get(&c.id()).copied().unwrap_or(false));
            memo.insert(id, has);
        } else if matches!(node.value(), Node::Element(e) if pred(e)) {
            memo.insert(id, true);
        } else {
            stack.push((node, true));
            for child in node.children() {
                if !matches!(child.value(), Node::Text(_) | Node::Comment(_))
                    && !memo.contains_key(&child.id())
                {
                    stack.push((child, false));
                }
            }
        }
    }
    memo.get(&root.id()).copied().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::html_tree::Html;
    use std::time::Instant;

    fn build_nested_wrapper_doc(wrappers: usize) -> Html {
        let mut doc = Html::parse_document("<!doctype html><html><body></body></html>");
        let body_id = doc
            .elements()
            .find(|(_, el)| el.name() == "body")
            .unwrap()
            .0
            .id();
        let mut parent_id = body_id;
        for _ in 0..wrappers {
            parent_id = doc
                .tree
                .get_mut(parent_id)
                .unwrap()
                .append(Node::Element(Element::new("div", Vec::new())));
        }
        let p_id = doc
            .tree
            .get_mut(parent_id)
            .unwrap()
            .append(Node::Element(Element::new("p", Vec::new())));
        doc.tree.get_mut(p_id).unwrap().append(Node::Text(Text {
            text: "Substantial non-link metadata prose exceeding thirty two bytes easily.".into(),
        }));
        let links_div = doc
            .tree
            .get_mut(parent_id)
            .unwrap()
            .append(Node::Element(Element::new("div", Vec::new())));
        for idx in 0..20 {
            let a_id = doc
                .tree
                .get_mut(links_div)
                .unwrap()
                .append(Node::Element(Element::new("a", Vec::new())));
            doc.tree.get_mut(a_id).unwrap().append(Node::Text(Text {
                text: format!("L{idx}"),
            }));
        }
        doc
    }

    #[test]
    fn collect_link_density_prune_ids_is_linear_on_deep_wrapper_chain() {
        let small = build_nested_wrapper_doc(500);
        let (small_metrics, _) = collect_doc_metrics(&small);
        let mut small_out = Vec::new();
        let t_small = Instant::now();
        collect_link_density_prune_ids(small.root_element(), &small_metrics, &mut small_out);
        let small_elapsed = t_small.elapsed();

        let large = build_nested_wrapper_doc(2_000);
        let (large_metrics, _) = collect_doc_metrics(&large);
        let mut large_out = Vec::new();
        let t_large = Instant::now();
        collect_link_density_prune_ids(large.root_element(), &large_metrics, &mut large_out);
        let large_elapsed = t_large.elapsed();

        // Only the inner link-dense container should be pruned; the prose sibling survives.
        assert_eq!(large_out.len(), 1, "expected only link-dense child pruned");
        assert!(
            large_elapsed.as_millis() < 50,
            "2,000 nested wrappers took {:?} (expected < 50ms)",
            large_elapsed
        );
        // Guard against quadratic blowup even on fast machines.
        let floor_us = small_elapsed.as_micros().max(250);
        assert!(
            large_elapsed.as_micros() <= floor_us * 12,
            "non-linear scaling detected: N=500 took {:?}, N=2000 took {:?}",
            small_elapsed,
            large_elapsed
        );
    }
}
