//! Keeps pages from getting too deep, for the sake of all that goes through them later.
//!
//! html5ever moves elements around while it reads, with all that is in them. So how deep something is, is only
//! known at the end.

use super::{Element, Html, HtmlTree, Node, NodeId};
use crate::extract::dom::{is_element_hidden_or_inert, StaticStylesheet};

pub(super) const MAX: usize = 512;

/// From here on, elements go next to their parents and not into them. Only what must stay apart still goes into each
/// other, for which this leaves room.
const FULL: usize = MAX - 32;

/// From here on, even that goes next to each other. The rest is for something hidden, a `<template>`, its content, an
/// element, and its text.
const VERY_FULL: usize = MAX - 4;

/// How far apart what is in an element has to stay from what is around it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Apart {
    No,
    /// It has attributes, which may matter to the rules for pages.
    Attributes,
    /// The rules for pages often leave out such elements, or read them in their own way.
    Box,
    /// Nobody is to see it.
    Hidden,
}

fn apart(element: &Element, sheet: &StaticStylesheet) -> Apart {
    if is_element_hidden_or_inert(element) || sheet.hides(element) {
        Apart::Hidden
    } else if is_box(element) {
        Apart::Box
    } else if !element.attrs.is_empty() {
        Apart::Attributes
    } else {
        Apart::No
    }
}

fn is_box(element: &Element) -> bool {
    matches!(
        element.name(),
        "button"
            | "nav"
            | "header"
            | "footer"
            | "aside"
            | "form"
            | "dialog"
            | "textarea"
            | "title"
            | "select"
            | "option"
            | "optgroup"
            | "svg"
            | "math"
            | "iframe"
            | "object"
            | "embed"
            | "noframes"
            | "noembed"
            | "xmp"
            | "plaintext"
            | "menu"
    ) || element.attr("style").is_some()
        || element.attr("role").is_some()
}

/// Where the elements below one go, if not into their parents.
#[derive(Clone, Copy)]
struct Room {
    /// All that does not have to stay further apart than this goes in here.
    apart: Apart,
    of: NodeId,
}

#[derive(Clone, Copy)]
struct Place {
    depth: usize,
    room: Option<Room>,
    /// The child that was put here last.
    last: Option<NodeId>,
    /// Where its text goes on, if something from inside of it was put behind it.
    more: Option<NodeId>,
}

fn deepest(tree: &HtmlTree) -> usize {
    let (mut depth, mut deepest) = (0, 0);
    let mut node = &tree.nodes[tree.root().id().index()];
    loop {
        if let Some(child) = node.first_child {
            node = &tree.nodes[child.index()];
            depth += 1;
            deepest = deepest.max(depth);
            continue;
        }
        while node.next_sibling.is_none() {
            let Some(parent) = node.parent else {
                return deepest;
            };
            node = &tree.nodes[parent.index()];
            depth -= 1;
        }
        node = &tree.nodes[node.next_sibling.unwrap().index()];
    }
}

pub(super) fn limit(html: &mut Html) {
    if deepest(&html.tree) <= MAX {
        return;
    }
    let sheet = StaticStylesheet::from_doc(html);
    let tree = &mut html.tree;
    let root = tree.root().id();
    let top = Place {
        depth: 0,
        room: None,
        last: None,
        more: None,
    };
    let mut places = vec![top; tree.nodes.len()];
    let mut waiting = vec![root];
    while let Some(node) = waiting.pop() {
        if node != root {
            put(tree, &mut places, &sheet, node);
        }
        let mut child = tree.nodes[node.index()].last_child;
        while let Some(id) = child {
            waiting.push(id);
            child = tree.nodes[id.index()].prev_sibling;
        }
    }
}

/// Puts a node where there is room for it. All that comes before it in the page is in its place.
fn put(tree: &mut HtmlTree, places: &mut Vec<Place>, sheet: &StaticStylesheet, node: NodeId) {
    let old_parent = tree.nodes[node.index()].parent.expect("not the root");
    let Place { depth, room, .. } = places[old_parent.index()];
    let (parent, room) = match &tree.nodes[node.index()].value {
        Node::Element(_) if room.is_none() && depth + 1 < FULL => (old_parent, None),
        Node::Element(element) => {
            let apart = apart(element, sheet);
            let own = Room { apart, of: node };
            match room {
                None => (old_parent, Some(own)),
                Some(room) => {
                    let further = apart > room.apart;
                    let fits = places[room.of.index()].depth + 1 < VERY_FULL;
                    if further || (apart >= Apart::Box && fits) {
                        (room.of, Some(own))
                    } else {
                        (room.of, Some(room))
                    }
                }
            }
        }
        Node::Fragment => match room {
            None => (old_parent, None),
            // Of templates in each other, all goes into the content of the first.
            Some(room) if matches!(tree.nodes[room.of.index()].value, Node::Fragment) => {
                (old_parent, Some(room))
            }
            _ => {
                let apart = Apart::Hidden;
                (old_parent, Some(Room { apart, of: node }))
            }
        },
        Node::Text(_) => {
            put_text(tree, places, sheet, node, old_parent);
            return;
        }
        // Nobody reads these.
        _ => return,
    };
    if parent != old_parent {
        append(tree, places, parent, node);
    }
    places[parent.index()].last = Some(node);
    places[node.index()] = Place {
        depth: places[parent.index()].depth + 1,
        room,
        last: None,
        more: None,
    };
}

/// Puts a node behind all that is in its place in the parent, and before what is not yet.
fn append(tree: &mut HtmlTree, places: &[Place], parent: NodeId, node: NodeId) {
    let last = places[parent.index()].last.expect("has a child");
    match tree.nodes[last.index()].next_sibling {
        Some(next) => tree.get_mut(next).unwrap().insert_id_before(node),
        None => tree.get_mut(parent).unwrap().append_id(node),
    }
}

/// If something before a text in its parent was put behind that parent, the text has to get behind it too. It goes
/// into another element of that name, as if the first had been closed and opened again.
fn put_text(
    tree: &mut HtmlTree,
    places: &mut Vec<Place>,
    sheet: &StaticStylesheet,
    text: NodeId,
    parent: NodeId,
) {
    let Place { room, more, .. } = places[parent.index()];
    let Some(Room { of: outer, .. }) = room else {
        return;
    };
    let Some(element) = tree.nodes[parent.index()].value.as_element() else {
        return;
    };
    // What has to stay apart stays where it is, in whatever order.
    if outer == parent || apart(element, sheet) >= Apart::Box {
        return;
    }
    let mut to = more.unwrap_or(parent);
    if places[outer.index()].last != Some(to) {
        let name = element.name.clone();
        let again = Element::new(&name, Vec::new());
        to = tree.orphan(Node::Element(again)).id();
        append(tree, places, outer, to);
        places.push(places[parent.index()]);
        places[outer.index()].last = Some(to);
        places[parent.index()].more = Some(to);
    }
    if to != parent {
        tree.get_mut(to).unwrap().append_id(text);
    }
}
