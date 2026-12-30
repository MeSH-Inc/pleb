//! Keeps pages from getting too deep, for the sake of all that goes through them later.
//!
//! html5ever moves elements around while it reads, with all that is in them. So how deep something is, is only
//! known at the end.

use super::{Element, HtmlTree, Node, NodeId};

pub(super) const MAX: usize = 512;

/// From here on, elements go next to their parents and not into them. Only what must not be read as text still goes
/// into each other, for which this leaves room.
const FULL: usize = MAX - 32;

/// From here on, even that goes next to each other. The rest is for one more of them, a `<template>`, its content, an
/// element, and its text.
const VERY_FULL: usize = MAX - 4;

/// What the elements below one still go into.
#[derive(Clone, Copy)]
enum Room {
    /// Their parents.
    Any,
    /// This one, unless they have attributes or are not to be read as text.
    Plain(NodeId),
    /// This one, unless they are not to be read as text.
    Attributes(NodeId),
    /// This one.
    None(NodeId),
}

#[derive(Clone, Copy)]
struct Place {
    depth: usize,
    room: Room,
    /// The child that was put here last.
    last: Option<NodeId>,
    /// Where its text goes on, if something from inside of it was put behind it.
    more: Option<NodeId>,
}

/// Elements whose text must not get out of them.
fn is_boundary(el: &Element) -> bool {
    matches!(
        el.name(),
        "script"
            | "style"
            | "noscript"
            | "template"
            | "button"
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
    ) || el.attr("hidden").is_some()
        || el.attr("inert").is_some()
        || el
            .attr("aria-hidden")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"))
        || el.attr("style").is_some()
        || el.attr("role").is_some()
        || el.has_class("hidden")
        || el.has_class("d-none")
        || el.has_class("is-hidden")
        || el.has_class("sr-only")
        || el.has_class("visually-hidden")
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

pub(super) fn limit(tree: &mut HtmlTree) {
    if deepest(tree) <= MAX {
        return;
    }
    let root = tree.root().id();
    let top = Place {
        depth: 0,
        room: Room::Any,
        last: None,
        more: None,
    };
    let mut places = vec![top; tree.nodes.len()];
    let mut waiting = vec![root];
    while let Some(node) = waiting.pop() {
        if node != root {
            put(tree, &mut places, node);
        }
        let mut child = tree.nodes[node.index()].last_child;
        while let Some(id) = child {
            waiting.push(id);
            child = tree.nodes[id.index()].prev_sibling;
        }
    }
}

/// Puts a node where there is room for it. All that comes before it in the page is in its place.
fn put(tree: &mut HtmlTree, places: &mut Vec<Place>, node: NodeId) {
    let old_parent = tree.nodes[node.index()].parent.expect("not the root");
    let room = places[old_parent.index()].room;
    let (parent, room) = match &tree.nodes[node.index()].value {
        Node::Element(element) => {
            let boundary = is_boundary(element);
            let attributes = !element.attrs.is_empty();
            let own = |parent: NodeId| match (boundary, attributes) {
                (true, _) => (parent, Room::None(node)),
                (_, true) => (parent, Room::Attributes(node)),
                _ => (parent, Room::Plain(node)),
            };
            match room {
                Room::Any if places[old_parent.index()].depth + 1 < FULL => (old_parent, room),
                Room::Any => own(old_parent),
                Room::Plain(outer) if boundary || attributes => own(outer),
                Room::Attributes(outer) if boundary => own(outer),
                Room::None(outer) if boundary && places[outer.index()].depth + 1 < VERY_FULL => {
                    own(outer)
                }
                Room::Plain(outer) | Room::Attributes(outer) | Room::None(outer) => (outer, room),
            }
        }
        Node::Fragment => match room {
            Room::Any => (old_parent, room),
            // Of templates in each other, all goes into the content of the first.
            Room::None(outer) if matches!(tree.nodes[outer.index()].value, Node::Fragment) => {
                (old_parent, room)
            }
            _ => (old_parent, Room::None(node)),
        },
        Node::Text(_) => {
            put_text(tree, places, node, old_parent);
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
fn put_text(tree: &mut HtmlTree, places: &mut Vec<Place>, text: NodeId, parent: NodeId) {
    let Place { room, more, .. } = places[parent.index()];
    let (Room::Plain(outer) | Room::Attributes(outer) | Room::None(outer)) = room else {
        return;
    };
    let Some(element) = tree.nodes[parent.index()].value.as_element() else {
        return;
    };
    // What is not to be read as text stays where it is, in whatever order.
    if outer == parent || is_boundary(element) {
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
