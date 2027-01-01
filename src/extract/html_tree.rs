//! Compact, zero-`unsafe`, `Send + Sync` HTML DOM arena backed by `html5ever`.
//!
//! Replaces `scraper`, `ego-tree`, `selectors`, `cssparser`, `servo_arc`, and `tendril::Atomic`.
//! `html5ever`'s `QualName` / `StrTendril` types live only inside the transient `HtmlTreeSink`
//! during parsing and are dropped before `parse_document` / `parse_fragment` returns.

use std::borrow::Cow;
use std::cell::{Ref, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroU32;
use std::ops::Deref;
use std::rc::Rc;

use html5ever::tendril::StrTendril;
use html5ever::tree_builder::{
    create_element, ElementFlags, NodeOrText, QuirksMode, TreeBuilder, TreeBuilderOpts, TreeSink,
};
use html5ever::{expanded_name, local_name, ns, Attribute, QualName};

mod depth;
mod layers;

/// Compact 4-byte node identifier (`Option<NodeId>` is also 4 bytes via niche optimization).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(NonZeroU32);

impl NodeId {
    #[inline]
    fn from_index(index: usize) -> Self {
        let raw = u32::try_from(index + 1).expect("HTML DOM exceeded u32::MAX nodes");
        Self(NonZeroU32::new(raw).expect("index + 1 is non-zero"))
    }

    #[inline]
    fn index(self) -> usize {
        (self.0.get() - 1) as usize
    }
}

/// Owned UTF-8 comment payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    pub comment: String,
}

impl Deref for Comment {
    type Target = str;

    #[inline]
    fn deref(&self) -> &str {
        &self.comment
    }
}

/// Owned UTF-8 text node payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    pub text: String,
}

impl Deref for Text {
    type Target = str;

    #[inline]
    fn deref(&self) -> &str {
        &self.text
    }
}

/// Owned HTML element with interned static tag/attribute names and zero global locks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    name: Cow<'static, str>,
    attrs: Vec<(Cow<'static, str>, String)>,
}

impl Element {
    pub(in crate::extract) fn new(name: &str, attrs: Vec<Attribute>) -> Self {
        let mut pairs: Vec<(Cow<'static, str>, String)> = Vec::with_capacity(attrs.len());
        if attrs.len() <= 16 {
            for attr in &attrs {
                let key = intern_attr_name(attr.name.local.as_ref());
                if !pairs
                    .iter()
                    .any(|(existing, _)| existing.as_ref() == key.as_ref())
                {
                    pairs.push((key, attr.value.to_string()));
                }
            }
        } else {
            let mut seen = std::collections::HashSet::with_capacity(attrs.len());
            for attr in &attrs {
                let raw = attr.name.local.as_ref();
                if seen.insert(raw) {
                    pairs.push((intern_attr_name(raw), attr.value.to_string()));
                }
            }
        }
        Self {
            name: intern_tag_name(name),
            attrs: pairs,
        }
    }

    #[inline]
    pub fn name(&self) -> &str {
        self.name.as_ref()
    }

    #[inline]
    pub fn attr(&self, attr: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(name, _)| name.as_ref() == attr)
            .map(|(_, val)| val.as_str())
    }

    #[inline]
    pub fn id(&self) -> Option<&str> {
        self.attr("id")
    }

    #[inline]
    pub fn attrs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.attrs.iter().map(|(k, v)| (k.as_ref(), v.as_str()))
    }

    #[inline]
    pub fn classes(&self) -> impl Iterator<Item = &str> {
        self.attr("class")
            .into_iter()
            .flat_map(str::split_ascii_whitespace)
    }

    #[inline]
    pub fn has_class(&self, class: &str) -> bool {
        self.classes().any(|c| c == class)
    }

    pub(crate) fn remove_attr(&mut self, name: &str) {
        self.attrs.retain(|(existing, _)| existing.as_ref() != name);
    }

    pub(crate) fn set_attr(&mut self, name: &str, value: String) {
        if let Some((_, existing_val)) = self
            .attrs
            .iter_mut()
            .find(|(existing, _)| existing.as_ref() == name)
        {
            *existing_val = value;
        } else {
            self.attrs.push((intern_attr_name(name), value));
        }
    }

    fn add_attr_if_missing(&mut self, name: &str, value: &str) {
        if !self
            .attrs
            .iter()
            .any(|(existing, _)| existing.as_ref() == name)
        {
            self.attrs.push((intern_attr_name(name), value.to_owned()));
        }
    }

    fn add_attrs_if_missing(&mut self, attrs: Vec<Attribute>) {
        if self.attrs.len().saturating_add(attrs.len()) <= 16 {
            for attr in &attrs {
                self.add_attr_if_missing(attr.name.local.as_ref(), &attr.value);
            }
            return;
        }
        let mut seen: std::collections::HashSet<Cow<'static, str>> =
            std::collections::HashSet::with_capacity(self.attrs.len() + attrs.len());
        for (existing, _) in &self.attrs {
            seen.insert(existing.clone());
        }
        for attr in &attrs {
            let key = intern_attr_name(attr.name.local.as_ref());
            if seen.insert(key.clone()) {
                self.attrs.push((key, attr.value.to_string()));
            }
        }
    }
}

/// A DOM node stored in `HtmlTree`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Document,
    Fragment,
    Doctype,
    Comment(Comment),
    Text(Text),
    Element(Element),
    ProcessingInstruction,
}

impl Node {
    #[inline]
    pub fn is_element(&self) -> bool {
        matches!(self, Self::Element(_))
    }

    #[inline]
    pub fn as_element(&self) -> Option<&Element> {
        match self {
            Self::Element(el) => Some(el),
            _ => None,
        }
    }

    #[inline]
    pub fn as_text(&self) -> Option<&Text> {
        match self {
            Self::Text(t) => Some(t),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ArenaNode {
    parent: Option<NodeId>,
    prev_sibling: Option<NodeId>,
    next_sibling: Option<NodeId>,
    first_child: Option<NodeId>,
    last_child: Option<NodeId>,
    value: Node,
}

impl ArenaNode {
    fn new(value: Node) -> Self {
        Self {
            parent: None,
            prev_sibling: None,
            next_sibling: None,
            first_child: None,
            last_child: None,
            value,
        }
    }
}

/// Compact `u32`-indexed DOM tree arena.
#[derive(Clone, PartialEq, Eq)]
pub struct HtmlTree {
    nodes: Vec<ArenaNode>,
}

impl fmt::Debug for HtmlTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HtmlTree")
            .field("len", &self.nodes.len())
            .finish()
    }
}

impl HtmlTree {
    /// Whether that node is a text, which then has this at its end.
    fn add_to_text(&mut self, node: Option<NodeId>, more: &str) -> bool {
        let value = node.map(|id| &mut self.nodes[id.index()].value);
        let Some(Node::Text(text)) = value else {
            return false;
        };
        text.text.push_str(more);
        true
    }
}

impl HtmlTree {
    pub fn new(root: Node) -> Self {
        Self {
            nodes: vec![ArenaNode::new(root)],
        }
    }

    #[inline]
    pub fn root(&self) -> NodeRef<'_> {
        self.node_ref(NodeId::from_index(0))
    }

    #[inline]
    pub fn root_mut(&mut self) -> NodeMut<'_> {
        NodeMut {
            id: NodeId::from_index(0),
            tree: self,
        }
    }

    #[inline]
    pub fn get(&self, id: NodeId) -> Option<NodeRef<'_>> {
        self.nodes.get(id.index()).map(|node| NodeRef {
            id,
            tree: self,
            node,
        })
    }

    #[inline]
    pub fn get_mut(&mut self, id: NodeId) -> Option<NodeMut<'_>> {
        (id.index() < self.nodes.len()).then_some(NodeMut { id, tree: self })
    }

    #[inline]
    pub fn orphan(&mut self, value: Node) -> NodeMut<'_> {
        let id = NodeId::from_index(self.nodes.len());
        self.nodes.push(ArenaNode::new(value));
        NodeMut { id, tree: self }
    }

    #[inline]
    fn node_ref(&self, id: NodeId) -> NodeRef<'_> {
        NodeRef {
            id,
            tree: self,
            node: &self.nodes[id.index()],
        }
    }
}

/// Immutable handle to a node in `HtmlTree`.
#[derive(Debug)]
pub struct NodeRef<'a> {
    id: NodeId,
    tree: &'a HtmlTree,
    node: &'a ArenaNode,
}

impl Copy for NodeRef<'_> {}
impl Clone for NodeRef<'_> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl PartialEq for NodeRef<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && std::ptr::eq(self.tree, other.tree)
    }
}

impl Eq for NodeRef<'_> {}

impl<'a> NodeRef<'a> {
    #[inline]
    pub fn id(self) -> NodeId {
        self.id
    }

    #[inline]
    pub fn tree(self) -> &'a HtmlTree {
        self.tree
    }

    #[inline]
    pub fn value(self) -> &'a Node {
        &self.node.value
    }

    #[inline]
    pub fn parent(self) -> Option<NodeRef<'a>> {
        self.node.parent.map(|id| self.tree.node_ref(id))
    }

    #[inline]
    pub fn prev_sibling(self) -> Option<NodeRef<'a>> {
        self.node.prev_sibling.map(|id| self.tree.node_ref(id))
    }

    #[inline]
    pub fn next_sibling(self) -> Option<NodeRef<'a>> {
        self.node.next_sibling.map(|id| self.tree.node_ref(id))
    }

    #[inline]
    pub fn first_child(self) -> Option<NodeRef<'a>> {
        self.node.first_child.map(|id| self.tree.node_ref(id))
    }

    #[inline]
    pub fn last_child(self) -> Option<NodeRef<'a>> {
        self.node.last_child.map(|id| self.tree.node_ref(id))
    }

    #[inline]
    pub fn children(self) -> Children<'a> {
        Children {
            tree: self.tree,
            front: self.node.first_child,
            back: self.node.last_child,
        }
    }

    #[inline]
    pub fn child_elements(self) -> impl Iterator<Item = NodeRef<'a>> {
        self.children().filter(|n| n.value().is_element())
    }

    #[inline]
    pub fn ancestors(self) -> Ancestors<'a> {
        Ancestors {
            tree: self.tree,
            next: self.node.parent,
        }
    }

    #[inline]
    pub fn prev_siblings(self) -> PrevSiblings<'a> {
        PrevSiblings {
            tree: self.tree,
            next: self.node.prev_sibling,
        }
    }

    #[inline]
    pub fn next_siblings(self) -> NextSiblings<'a> {
        NextSiblings {
            tree: self.tree,
            next: self.node.next_sibling,
        }
    }

    /// Iterative preorder traversal of `self` and all attached descendants.
    #[inline]
    pub fn descendants(self) -> Descendants<'a> {
        Descendants {
            root: self.id,
            next: Some(self),
        }
    }

    /// Iterator over descendant element nodes (excluding `self` if `self` is not an element,
    /// including `self` if `self` is an element).
    #[inline]
    pub fn elements(self) -> impl Iterator<Item = (NodeRef<'a>, &'a Element)> {
        self.descendants()
            .filter_map(|n| n.value().as_element().map(|el| (n, el)))
    }

    /// Iterator over all descendant text slices in document order.
    #[inline]
    pub fn text(self) -> impl Iterator<Item = &'a str> {
        self.descendants()
            .filter_map(|n| n.value().as_text().map(|t| t.text.as_str()))
    }
}

pub struct Children<'a> {
    tree: &'a HtmlTree,
    front: Option<NodeId>,
    back: Option<NodeId>,
}

impl<'a> Iterator for Children<'a> {
    type Item = NodeRef<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let id = self.front?;
        let node = self.tree.node_ref(id);
        if self.front == self.back {
            self.front = None;
            self.back = None;
        } else {
            self.front = node.node.next_sibling;
        }
        Some(node)
    }
}

impl DoubleEndedIterator for Children<'_> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        let id = self.back?;
        let node = self.tree.node_ref(id);
        if self.front == self.back {
            self.front = None;
            self.back = None;
        } else {
            self.back = node.node.prev_sibling;
        }
        Some(node)
    }
}

pub struct Ancestors<'a> {
    tree: &'a HtmlTree,
    next: Option<NodeId>,
}

impl<'a> Iterator for Ancestors<'a> {
    type Item = NodeRef<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let id = self.next?;
        let node = self.tree.node_ref(id);
        self.next = node.node.parent;
        Some(node)
    }
}

pub struct PrevSiblings<'a> {
    tree: &'a HtmlTree,
    next: Option<NodeId>,
}

impl<'a> Iterator for PrevSiblings<'a> {
    type Item = NodeRef<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let id = self.next?;
        let node = self.tree.node_ref(id);
        self.next = node.node.prev_sibling;
        Some(node)
    }
}

pub struct NextSiblings<'a> {
    tree: &'a HtmlTree,
    next: Option<NodeId>,
}

impl<'a> Iterator for NextSiblings<'a> {
    type Item = NodeRef<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let id = self.next?;
        let node = self.tree.node_ref(id);
        self.next = node.node.next_sibling;
        Some(node)
    }
}

pub struct Descendants<'a> {
    root: NodeId,
    next: Option<NodeRef<'a>>,
}

impl<'a> Iterator for Descendants<'a> {
    type Item = NodeRef<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let current = self.next?;
        if let Some(child) = current.first_child() {
            self.next = Some(child);
        } else if current.id == self.root {
            self.next = None;
        } else {
            let mut cursor = current;
            self.next = loop {
                if let Some(sib) = cursor.next_sibling() {
                    break Some(sib);
                }
                match cursor.parent() {
                    Some(parent) if parent.id != self.root => cursor = parent,
                    _ => break None,
                }
            };
        }
        Some(current)
    }
}

/// Mutable handle to a node in `HtmlTree`.
pub struct NodeMut<'a> {
    id: NodeId,
    tree: &'a mut HtmlTree,
}

impl NodeMut<'_> {
    #[inline]
    pub fn id(&self) -> NodeId {
        self.id
    }

    #[inline]
    pub fn value(&mut self) -> &mut Node {
        &mut self.tree.nodes[self.id.index()].value
    }

    #[inline]
    pub fn parent(&self) -> Option<NodeId> {
        self.tree.nodes[self.id.index()].parent
    }

    pub fn prepend(&mut self, value: Node) -> NodeId {
        let child_id = self.tree.orphan(value).id();
        self.prepend_id(child_id);
        child_id
    }

    pub fn prepend_id(&mut self, child_id: NodeId) {
        assert_ne!(self.id, child_id, "cannot prepend node as child of itself");
        let first_child = self.tree.nodes[self.id.index()].first_child;
        if first_child == Some(child_id) {
            return;
        }
        if let Some(mut child) = self.tree.get_mut(child_id) {
            child.detach();
        }
        let child = &mut self.tree.nodes[child_id.index()];
        child.parent = Some(self.id);
        child.prev_sibling = None;
        child.next_sibling = first_child;

        if let Some(first_id) = first_child {
            self.tree.nodes[first_id.index()].prev_sibling = Some(child_id);
        } else {
            self.tree.nodes[self.id.index()].last_child = Some(child_id);
        }
        self.tree.nodes[self.id.index()].first_child = Some(child_id);
    }

    pub fn detach(&mut self) {
        let node_idx = self.id.index();
        let Some(parent_id) = self.tree.nodes[node_idx].parent else {
            return;
        };
        let prev = self.tree.nodes[node_idx].prev_sibling;
        let next = self.tree.nodes[node_idx].next_sibling;

        self.tree.nodes[node_idx].parent = None;
        self.tree.nodes[node_idx].prev_sibling = None;
        self.tree.nodes[node_idx].next_sibling = None;

        if let Some(prev_id) = prev {
            self.tree.nodes[prev_id.index()].next_sibling = next;
        }
        if let Some(next_id) = next {
            self.tree.nodes[next_id.index()].prev_sibling = prev;
        }

        let parent = &mut self.tree.nodes[parent_id.index()];
        if parent.first_child == Some(self.id) {
            parent.first_child = next;
        }
        if parent.last_child == Some(self.id) {
            parent.last_child = prev;
        }
    }

    pub fn append(&mut self, value: Node) -> NodeId {
        let child_id = self.tree.orphan(value).id();
        self.append_id(child_id);
        child_id
    }

    pub fn append_id(&mut self, child_id: NodeId) {
        assert_ne!(self.id, child_id, "cannot append node as child of itself");
        let last_child = self.tree.nodes[self.id.index()].last_child;
        if last_child == Some(child_id) {
            return;
        }
        if let Some(mut child) = self.tree.get_mut(child_id) {
            child.detach();
        }
        let child = &mut self.tree.nodes[child_id.index()];
        child.parent = Some(self.id);
        child.prev_sibling = last_child;
        child.next_sibling = None;

        if let Some(last_id) = last_child {
            self.tree.nodes[last_id.index()].next_sibling = Some(child_id);
        } else {
            self.tree.nodes[self.id.index()].first_child = Some(child_id);
        }
        self.tree.nodes[self.id.index()].last_child = Some(child_id);
    }

    pub fn insert_before(&mut self, value: Node) -> NodeId {
        let sibling_id = self.tree.orphan(value).id();
        self.insert_id_before(sibling_id);
        sibling_id
    }

    pub fn insert_id_before(&mut self, new_sibling_id: NodeId) {
        assert_ne!(
            self.id, new_sibling_id,
            "cannot insert node as sibling of itself"
        );
        let Some(parent_id) = self.tree.nodes[self.id.index()].parent else {
            return;
        };
        if let Some(mut sib) = self.tree.get_mut(new_sibling_id) {
            sib.detach();
        }
        let prev = self.tree.nodes[self.id.index()].prev_sibling;
        {
            let new_sib = &mut self.tree.nodes[new_sibling_id.index()];
            new_sib.parent = Some(parent_id);
            new_sib.prev_sibling = prev;
            new_sib.next_sibling = Some(self.id);
        }
        if let Some(prev_id) = prev {
            self.tree.nodes[prev_id.index()].next_sibling = Some(new_sibling_id);
        }
        self.tree.nodes[self.id.index()].prev_sibling = Some(new_sibling_id);

        let parent = &mut self.tree.nodes[parent_id.index()];
        if parent.first_child == Some(self.id) {
            parent.first_child = Some(new_sibling_id);
        }
    }
}

/// Parsed HTML document or fragment backed by `HtmlTree`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Html {
    pub tree: HtmlTree,
}

#[cfg(test)]
thread_local! {
    pub(crate) static DOCUMENT_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Html {
    fn new_document() -> Self {
        Self {
            tree: HtmlTree::new(Node::Document),
        }
    }

    fn new_fragment() -> Self {
        Self {
            tree: HtmlTree::new(Node::Fragment),
        }
    }

    pub fn parse_document(document: &str) -> Self {
        #[cfg(test)]
        DOCUMENT_PARSES.set(DOCUMENT_PARSES.get() + 1);
        let sink = HtmlTreeSink::new(Self::new_document());
        let builder = TreeBuilder::new(sink.clone(), TreeBuilderOpts::default());
        layers::parse(sink, builder, document)
    }

    pub fn parse_fragment(fragment: &str) -> Self {
        let sink = HtmlTreeSink::new(Self::new_fragment());
        let body = QualName::new(None, ns!(html), local_name!("body"));
        let body = create_element(&sink, body, Vec::new());
        let opts = TreeBuilderOpts::default();
        let builder = TreeBuilder::new_for_fragment(sink.clone(), body, None, opts);
        layers::parse(sink, builder, fragment)
    }

    /// Moves up what is too deep. Hidden text stays hidden.
    pub(in crate::extract) fn limit_depth(&mut self) {
        depth::limit(self);
    }

    /// Returns the root `<html>` element (falling back to the tree root if none exists).
    #[inline]
    pub fn root_element(&self) -> NodeRef<'_> {
        self.tree
            .root()
            .children()
            .find(|child| child.value().is_element())
            .unwrap_or_else(|| self.tree.root())
    }

    /// Preorder iterator over all attached elements in the document.
    #[inline]
    pub fn elements(&self) -> impl Iterator<Item = (NodeRef<'_>, &Element)> {
        self.tree.root().elements()
    }
}

/// Transient `html5ever::TreeSink` that drops all `QualName` / `string_cache` handles on `finish`.
/// The tree builders of [`layers`] share one.
#[derive(Clone)]
struct HtmlTreeSink(Rc<RefCell<SinkState>>);

struct SinkState {
    html: Html,
    /// Of the elements among the nodes. html5ever asks for no others.
    qual_names: Vec<Option<QualName>>,
    /// The roots of the later tree builders, and the nodes of the page that they stand for.
    roots: HashMap<NodeId, NodeId>,
    /// Set while a tree builder is asked for its current node.
    current: Option<Current>,
    /// Whether there is a `<template shadowrootmode>`.
    has_components: bool,
}

enum Current {
    Asked,
    Is(NodeId),
}

impl SinkState {
    fn in_page(&self, node: NodeId) -> NodeId {
        if self.roots.is_empty() {
            return node;
        }
        *self.roots.get(&node).unwrap_or(&node)
    }
}

impl HtmlTreeSink {
    fn new(html: Html) -> Self {
        Self(Rc::new(RefCell::new(SinkState {
            html,
            qual_names: Vec::new(),
            roots: HashMap::new(),
            current: None,
            has_components: false,
        })))
    }
}

impl TreeSink for HtmlTreeSink {
    type Output = Html;
    type Handle = NodeId;
    type ElemName<'a> = Ref<'a, QualName>;

    fn finish(self) -> Html {
        let state = Rc::try_unwrap(self.0).ok();
        let state = state.expect("a tree builder is left").into_inner();
        let mut html = state.html;
        if state.has_components {
            super::dom::settle_component_styles(&mut html);
        }
        html.limit_depth();
        html
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn set_quirks_mode(&self, _mode: QuirksMode) {}

    fn get_document(&self) -> Self::Handle {
        self.0.borrow().html.tree.root().id()
    }

    fn same_node(&self, x: &Self::Handle, y: &Self::Handle) -> bool {
        x == y
    }

    fn elem_name<'a>(&'a self, target: &Self::Handle) -> Ref<'a, QualName> {
        Ref::map(self.0.borrow(), |state| {
            state.qual_names[target.index()]
                .as_ref()
                .expect("elem_name called on non-element node")
        })
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<Attribute>,
        _flags: ElementFlags,
    ) -> Self::Handle {
        let is_template = name.expanded() == expanded_name!(html "template");
        let element = Element::new(name.local.as_ref(), attrs);

        let mut state = self.0.borrow_mut();
        state.has_components |= is_template && element.attr("shadowrootmode").is_some();
        let id = state.html.tree.orphan(Node::Element(element)).id();
        state.qual_names.resize(id.index(), None);
        state.qual_names.push(Some(name));

        if is_template {
            state.html.tree.get_mut(id).unwrap().append(Node::Fragment);
        }

        id
    }

    fn create_comment(&self, text: StrTendril) -> Self::Handle {
        let mut state = self.0.borrow_mut();
        if matches!(state.current, Some(Current::Asked)) {
            return state.html.tree.root().id();
        }
        let id = state
            .html
            .tree
            .orphan(Node::Comment(Comment {
                comment: text.to_string(),
            }))
            .id();
        id
    }

    fn create_pi(&self, _target: StrTendril, _data: StrTendril) -> Self::Handle {
        let mut state = self.0.borrow_mut();
        let id = state.html.tree.orphan(Node::ProcessingInstruction).id();
        id
    }

    fn append_doctype_to_document(
        &self,
        _name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
        let mut state = self.0.borrow_mut();
        let _ = state.html.tree.root_mut().append(Node::Doctype);
    }

    fn append(&self, parent: &Self::Handle, child: NodeOrText<Self::Handle>) {
        let mut state = self.0.borrow_mut();
        let parent = state.in_page(*parent);
        let tree = &mut state.html.tree;
        match child {
            // This is the comment that was not created. The document is never added to anything.
            NodeOrText::AppendNode(id) if id == tree.root().id() => {
                state.current = Some(Current::Is(parent));
            }
            NodeOrText::AppendNode(id) => tree.get_mut(parent).unwrap().append_id(id),
            NodeOrText::AppendText(text) => {
                let last = tree.nodes[parent.index()].last_child;
                if !tree.add_to_text(last, &text) {
                    let text = text.to_string();
                    tree.get_mut(parent)
                        .unwrap()
                        .append(Node::Text(Text { text }));
                }
            }
        }
    }

    fn append_before_sibling(&self, sibling: &Self::Handle, new_node: NodeOrText<Self::Handle>) {
        let tree = &mut self.0.borrow_mut().html.tree;
        if let NodeOrText::AppendNode(id) = new_node {
            tree.get_mut(id).unwrap().detach();
        }
        if tree.nodes[sibling.index()].parent.is_none() {
            return;
        }
        match new_node {
            NodeOrText::AppendNode(id) => tree.get_mut(*sibling).unwrap().insert_id_before(id),
            NodeOrText::AppendText(text) => {
                let previous = tree.nodes[sibling.index()].prev_sibling;
                if !tree.add_to_text(previous, &text) {
                    let text = text.to_string();
                    tree.get_mut(*sibling)
                        .unwrap()
                        .insert_before(Node::Text(Text { text }));
                }
            }
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &Self::Handle,
        prev_element: &Self::Handle,
        child: NodeOrText<Self::Handle>,
    ) {
        let has_parent = self.0.borrow().html.tree.nodes[element.index()]
            .parent
            .is_some();
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn remove_from_parent(&self, target: &Self::Handle) {
        self.0
            .borrow_mut()
            .html
            .tree
            .get_mut(*target)
            .unwrap()
            .detach();
    }

    fn reparent_children(&self, node: &Self::Handle, new_parent: &Self::Handle) {
        let tree = &mut self.0.borrow_mut().html.tree;
        while let Some(child) = tree.nodes[node.index()].first_child {
            tree.get_mut(*new_parent).unwrap().append_id(child);
        }
    }

    fn add_attrs_if_missing(&self, target: &Self::Handle, attrs: Vec<Attribute>) {
        let mut state = self.0.borrow_mut();
        if let Node::Element(ref mut el) = state.html.tree.nodes[target.index()].value {
            el.add_attrs_if_missing(attrs);
        }
    }

    fn get_template_contents(&self, target: &Self::Handle) -> Self::Handle {
        self.0.borrow().html.tree.nodes[target.index()]
            .first_child
            .expect("template element must have fragment child")
    }

    fn mark_script_already_started(&self, _node: &Self::Handle) {}
}

fn intern_tag_name(name: &str) -> Cow<'static, str> {
    match name {
        "a" => Cow::Borrowed("a"),
        "abbr" => Cow::Borrowed("abbr"),
        "address" => Cow::Borrowed("address"),
        "annotation" => Cow::Borrowed("annotation"),
        "article" => Cow::Borrowed("article"),
        "aside" => Cow::Borrowed("aside"),
        "audio" => Cow::Borrowed("audio"),
        "b" => Cow::Borrowed("b"),
        "base" => Cow::Borrowed("base"),
        "bdi" => Cow::Borrowed("bdi"),
        "bdo" => Cow::Borrowed("bdo"),
        "blockquote" => Cow::Borrowed("blockquote"),
        "body" => Cow::Borrowed("body"),
        "br" => Cow::Borrowed("br"),
        "button" => Cow::Borrowed("button"),
        "canvas" => Cow::Borrowed("canvas"),
        "caption" => Cow::Borrowed("caption"),
        "cite" => Cow::Borrowed("cite"),
        "code" => Cow::Borrowed("code"),
        "col" => Cow::Borrowed("col"),
        "colgroup" => Cow::Borrowed("colgroup"),
        "data" => Cow::Borrowed("data"),
        "datalist" => Cow::Borrowed("datalist"),
        "dd" => Cow::Borrowed("dd"),
        "del" => Cow::Borrowed("del"),
        "desc" => Cow::Borrowed("desc"),
        "details" => Cow::Borrowed("details"),
        "dfn" => Cow::Borrowed("dfn"),
        "dialog" => Cow::Borrowed("dialog"),
        "div" => Cow::Borrowed("div"),
        "dl" => Cow::Borrowed("dl"),
        "dt" => Cow::Borrowed("dt"),
        "em" => Cow::Borrowed("em"),
        "embed" => Cow::Borrowed("embed"),
        "fieldset" => Cow::Borrowed("fieldset"),
        "figcaption" => Cow::Borrowed("figcaption"),
        "figure" => Cow::Borrowed("figure"),
        "footer" => Cow::Borrowed("footer"),
        "form" => Cow::Borrowed("form"),
        "g" => Cow::Borrowed("g"),
        "h1" => Cow::Borrowed("h1"),
        "h2" => Cow::Borrowed("h2"),
        "h3" => Cow::Borrowed("h3"),
        "h4" => Cow::Borrowed("h4"),
        "h5" => Cow::Borrowed("h5"),
        "h6" => Cow::Borrowed("h6"),
        "head" => Cow::Borrowed("head"),
        "header" => Cow::Borrowed("header"),
        "hgroup" => Cow::Borrowed("hgroup"),
        "hr" => Cow::Borrowed("hr"),
        "html" => Cow::Borrowed("html"),
        "i" => Cow::Borrowed("i"),
        "iframe" => Cow::Borrowed("iframe"),
        "img" => Cow::Borrowed("img"),
        "input" => Cow::Borrowed("input"),
        "ins" => Cow::Borrowed("ins"),
        "kbd" => Cow::Borrowed("kbd"),
        "label" => Cow::Borrowed("label"),
        "legend" => Cow::Borrowed("legend"),
        "li" => Cow::Borrowed("li"),
        "link" => Cow::Borrowed("link"),
        "main" => Cow::Borrowed("main"),
        "mark" => Cow::Borrowed("mark"),
        "math" => Cow::Borrowed("math"),
        "menu" => Cow::Borrowed("menu"),
        "meta" => Cow::Borrowed("meta"),
        "meter" => Cow::Borrowed("meter"),
        "nav" => Cow::Borrowed("nav"),
        "noscript" => Cow::Borrowed("noscript"),
        "object" => Cow::Borrowed("object"),
        "ol" => Cow::Borrowed("ol"),
        "optgroup" => Cow::Borrowed("optgroup"),
        "option" => Cow::Borrowed("option"),
        "output" => Cow::Borrowed("output"),
        "p" => Cow::Borrowed("p"),
        "path" => Cow::Borrowed("path"),
        "picture" => Cow::Borrowed("picture"),
        "pre" => Cow::Borrowed("pre"),
        "progress" => Cow::Borrowed("progress"),
        "q" => Cow::Borrowed("q"),
        "rp" => Cow::Borrowed("rp"),
        "rt" => Cow::Borrowed("rt"),
        "ruby" => Cow::Borrowed("ruby"),
        "s" => Cow::Borrowed("s"),
        "samp" => Cow::Borrowed("samp"),
        "script" => Cow::Borrowed("script"),
        "search" => Cow::Borrowed("search"),
        "section" => Cow::Borrowed("section"),
        "select" => Cow::Borrowed("select"),
        "slot" => Cow::Borrowed("slot"),
        "small" => Cow::Borrowed("small"),
        "source" => Cow::Borrowed("source"),
        "span" => Cow::Borrowed("span"),
        "strong" => Cow::Borrowed("strong"),
        "style" => Cow::Borrowed("style"),
        "sub" => Cow::Borrowed("sub"),
        "summary" => Cow::Borrowed("summary"),
        "sup" => Cow::Borrowed("sup"),
        "svg" => Cow::Borrowed("svg"),
        "table" => Cow::Borrowed("table"),
        "tbody" => Cow::Borrowed("tbody"),
        "td" => Cow::Borrowed("td"),
        "template" => Cow::Borrowed("template"),
        "text" => Cow::Borrowed("text"),
        "textarea" => Cow::Borrowed("textarea"),
        "tfoot" => Cow::Borrowed("tfoot"),
        "th" => Cow::Borrowed("th"),
        "thead" => Cow::Borrowed("thead"),
        "time" => Cow::Borrowed("time"),
        "title" => Cow::Borrowed("title"),
        "tr" => Cow::Borrowed("tr"),
        "track" => Cow::Borrowed("track"),
        "tspan" => Cow::Borrowed("tspan"),
        "u" => Cow::Borrowed("u"),
        "ul" => Cow::Borrowed("ul"),
        "var" => Cow::Borrowed("var"),
        "video" => Cow::Borrowed("video"),
        "wbr" => Cow::Borrowed("wbr"),
        _ => Cow::Owned(name.to_owned()),
    }
}

fn intern_attr_name(name: &str) -> Cow<'static, str> {
    match name {
        "inComponent" => Cow::Borrowed("inComponent"),
        "action" => Cow::Borrowed("action"),
        "alt" => Cow::Borrowed("alt"),
        "aria-controls" => Cow::Borrowed("aria-controls"),
        "aria-current" => Cow::Borrowed("aria-current"),
        "aria-describedby" => Cow::Borrowed("aria-describedby"),
        "aria-expanded" => Cow::Borrowed("aria-expanded"),
        "aria-hidden" => Cow::Borrowed("aria-hidden"),
        "aria-label" => Cow::Borrowed("aria-label"),
        "aria-labelledby" => Cow::Borrowed("aria-labelledby"),
        "aria-selected" => Cow::Borrowed("aria-selected"),
        "charset" => Cow::Borrowed("charset"),
        "checked" => Cow::Borrowed("checked"),
        "cite" => Cow::Borrowed("cite"),
        "class" => Cow::Borrowed("class"),
        "colspan" => Cow::Borrowed("colspan"),
        "content" => Cow::Borrowed("content"),
        "datetime" => Cow::Borrowed("datetime"),
        "dir" => Cow::Borrowed("dir"),
        "disabled" => Cow::Borrowed("disabled"),
        "download" => Cow::Borrowed("download"),
        "encoding" => Cow::Borrowed("encoding"),
        "for" => Cow::Borrowed("for"),
        "height" => Cow::Borrowed("height"),
        "hidden" => Cow::Borrowed("hidden"),
        "href" => Cow::Borrowed("href"),
        "http-equiv" => Cow::Borrowed("http-equiv"),
        "id" => Cow::Borrowed("id"),
        "inert" => Cow::Borrowed("inert"),
        "itemprop" => Cow::Borrowed("itemprop"),
        "itemscope" => Cow::Borrowed("itemscope"),
        "itemtype" => Cow::Borrowed("itemtype"),
        "kind" => Cow::Borrowed("kind"),
        "label" => Cow::Borrowed("label"),
        "lang" => Cow::Borrowed("lang"),
        "loading" => Cow::Borrowed("loading"),
        "media" => Cow::Borrowed("media"),
        "method" => Cow::Borrowed("method"),
        "name" => Cow::Borrowed("name"),
        "open" => Cow::Borrowed("open"),
        "placeholder" => Cow::Borrowed("placeholder"),
        "poster" => Cow::Borrowed("poster"),
        "property" => Cow::Borrowed("property"),
        "rel" => Cow::Borrowed("rel"),
        "required" => Cow::Borrowed("required"),
        "role" => Cow::Borrowed("role"),
        "rowspan" => Cow::Borrowed("rowspan"),
        "scope" => Cow::Borrowed("scope"),
        "selected" => Cow::Borrowed("selected"),
        "shadowrootmode" => Cow::Borrowed("shadowrootmode"),
        "sizes" => Cow::Borrowed("sizes"),
        "src" => Cow::Borrowed("src"),
        "srcset" => Cow::Borrowed("srcset"),
        "start" => Cow::Borrowed("start"),
        "style" => Cow::Borrowed("style"),
        "tabindex" => Cow::Borrowed("tabindex"),
        "target" => Cow::Borrowed("target"),
        "title" => Cow::Borrowed("title"),
        "type" => Cow::Borrowed("type"),
        "value" => Cow::Borrowed("value"),
        "width" => Cow::Borrowed("width"),
        _ => Cow::Owned(name.to_owned()),
    }
}

/// Checks whether `node` has an ancestor element whose tag name equals `tag`
/// without crossing a `<template>` `Node::Fragment` boundary.
#[inline]
pub fn has_ancestor_tag(node: NodeRef<'_>, tag: &str) -> bool {
    node.ancestors()
        .take_while(|anc| anc.value().is_element())
        .any(|anc| anc.value().as_element().is_some_and(|el| el.name() == tag))
}

/// Checks whether `node` has an ancestor element carrying `class`
/// without crossing a `<template>` `Node::Fragment` boundary.
#[inline]
pub fn has_ancestor_class(node: NodeRef<'_>, class: &str) -> bool {
    node.ancestors()
        .take_while(|anc| anc.value().is_element())
        .any(|anc| {
            anc.value()
                .as_element()
                .is_some_and(|el| el.has_class(class))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_arena_is_send_sync_and_handles_templates_and_mutations() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Html>();

        let mut doc = Html::parse_document(
            "<html><head><title>Hi</title></head><body><div id='a'><template shadowrootmode='open'><p>Shadow</p></template><span class='x y'>Text</span></div></body></html>",
        );
        let root = doc.root_element();
        assert_eq!(root.value().as_element().unwrap().name(), "html");

        let template_id = root
            .elements()
            .find(|(_, el)| el.name() == "template")
            .unwrap()
            .0
            .id();
        let frag = doc.tree.get(template_id).unwrap().first_child().unwrap();
        assert!(matches!(frag.value(), Node::Fragment));
        let p_id = frag.first_child().unwrap().id();
        doc.tree
            .get_mut(template_id)
            .unwrap()
            .insert_id_before(p_id);
        doc.tree.get_mut(template_id).unwrap().detach();

        let text: String = doc.root_element().text().collect();
        assert_eq!(text, "HiShadowText");
    }

    #[test]
    fn parse_fragment_exposes_root_child_elements() {
        let frag = Html::parse_fragment(r#"<script type="application/ld+json">"#);
        assert!(frag.root_element().child_elements().any(|n| {
            n.value().as_element().is_some_and(|el| {
                el.name() == "script" && el.attr("type") == Some("application/ld+json")
            })
        }));
    }

    fn depth(html: &Html) -> usize {
        let mut depths = std::collections::HashMap::new();
        for node in html.tree.root().descendants() {
            let depth = node.parent().map_or(0, |parent| depths[&parent.id()] + 1);
            depths.insert(node.id(), depth);
        }
        depths.into_values().max().unwrap()
    }

    #[test]
    fn no_page_gets_deeper_than_the_limit() {
        let units = [
            // Elements that html5ever moves, with others below them.
            &format!("<b>{}</b>", "<div>".repeat(9)),
            &format!("<a>1{}<nobr>2</a>3</nobr>", "<div>".repeat(12)),
            "<table><b><tr>x",
            "<template>",
            "<template><div>",
            "<div hidden><template><p>x",
            "<div class=a>x",
            "<nav><ul><li>",
            "<svg><g><desc>",
            "<x>,",
        ];
        for unit in units {
            for before in ["", "<div hidden>", "<template>"] {
                let page = format!("{before}{}", unit.repeat(1_500));
                let depth = depth(&Html::parse_document(&page));
                assert!(depth <= depth::MAX, "{before}{unit} gets {depth} deep");
            }
        }
    }

    #[test]
    fn what_is_too_deep_keeps_its_order() {
        for tower in [
            "<div>",
            "<x y=z>",
            "<svg><g>",
            "<ul><li>",
            "<table><tr><td>",
        ] {
            for height in [100, 400, 495, 500, 505, 510, 900, 1_100] {
                let html = Html::parse_document(&format!(
                    "{}1<div>2<i>3<b class=x>4<span>5</span>6</b>7</i>8<p>9<!--x-->a<u>b</u>c</p>d</div>e<button>f<b>g</b></button>h",
                    tower.repeat(height)
                ));
                let text: String = html.tree.root().text().collect();
                assert_eq!(text, "123456789abcdefgh", "{height} of {tower}");
            }
        }
    }

    #[test]
    fn what_is_too_deep_stays_in_its_box() {
        for height in [100, 470, 480, 490, 500, 508, 512, 520, 1_100] {
            let html = Html::parse_document(&format!(
                "{}<nav><b>1</b><object>2<div hidden><i>3<b>4</b></i>5</div>6<button><u>7</u></button></object>8</nav>9",
                "<div>".repeat(height)
            ));
            for (text, expected) in [
                ("1", 1),
                ("2", 2),
                ("3", 3),
                ("4", 3),
                ("5", 3),
                ("6", 2),
                ("7", 3),
                ("8", 1),
                ("9", 0),
            ] {
                let node = html.tree.root().descendants();
                let node = { node }.find(|n| n.value().as_text().is_some_and(|t| *t.text == *text));
                let boxes = node.unwrap().ancestors().filter(|node| {
                    let element = node.value().as_element();
                    element.is_some_and(|e| {
                        matches!(e.name(), "nav" | "object" | "button")
                            || e.attr("hidden").is_some()
                    })
                });
                assert_eq!(boxes.count(), expected, "{text} in {height}");
            }
        }
    }

    #[test]
    fn what_is_hidden_stays_hidden_however_deep() {
        let boxes = [
            "<div hidden>",
            "<div inert>",
            "<div aria-hidden=' True '>",
            "<div style='color: red; display: none'>",
            "<div class='x SR-only'>",
            "<div class=screen-reader-text>",
            "<div class=tab-pane>",
            "<div class=off>",
            "<div id=off>",
            "<dialog>",
        ];
        let towers = [
            "<div>",
            "<div class=w>",
            "<div style='color: red'>",
            "<div role=group>",
            "<section>",
        ];
        let url = url::Url::parse("https://example.invalid/").unwrap();
        let options = crate::extract::ExtractOptions {
            format: crate::extract::OutputFormat::Text,
            scope: crate::extract::ExtractionScope::Clean,
            ..Default::default()
        };
        for hidden in boxes {
            let end = if hidden == "<dialog>" {
                "</dialog>"
            } else {
                "</div>"
            };
            for tower in towers {
                for height in [5, 478, 500, 506, 509, 600, 1_100] {
                    let page = format!(
                        "<title>t</title><style>.off, #off {{ display: none }}</style><main>{}<p class=a>One <b class=k>two</b> three.</p>{hidden}SECRET <b class=k>SECRET</b><template><i>SECRET</i></template><p>SECRET <u>SECRET</u> SECRET</p>{end}<p>Four <i>five</i> six.</p>",
                        tower.repeat(height)
                    );
                    let depth = depth(&Html::parse_document(&page));
                    assert!(depth <= depth::MAX, "{height} {tower} {hidden}: {depth}");
                    let read = crate::extract::extract_document(&page, &url, None, &options);
                    let text = read.unwrap().content;
                    let words: Vec<_> = text.split_whitespace().collect();
                    let words = words.join(" ");
                    assert_eq!(
                        words, "One two three. Four five six.",
                        "{hidden} in {height} {tower}"
                    );
                }
            }
        }
    }

    #[test]
    fn open_elements_do_not_slow_each_other_down() {
        // Each of these made html5ever go through all that is open at every tag.
        for (open, then) in [
            ("<div>,", ""),
            ("<main>,", ""),
            ("<b><div>", ""),
            ("<ul><li><i>1", ""),
            ("<div>", "</x>"),
            ("<div>", "<form>"),
            ("<svg><g>", "</x>"),
            ("<div><span>", "</p>"),
        ] {
            let page = open.repeat(200_000 / open.len()) + &then.repeat(30_000);
            let started = std::time::Instant::now();
            let _ = Html::parse_document(&page);
            let time = started.elapsed();
            assert!(time.as_secs() < 5, "{open} and {then:?} take {time:?}");
        }
    }

    /// The elements around the first text that has this in it, from the inside out, without `<div>`.
    fn around(html: &Html, text: &str) -> Vec<String> {
        let found = |node: &NodeRef<'_>| node.value().as_text().is_some_and(|t| t.contains(text));
        let node = html.tree.root().descendants().find(found).unwrap();
        let names = node
            .ancestors()
            .filter_map(|node| node.value().as_element());
        let names = names.map(|element| element.name().to_owned());
        names.filter(|name| name != "div").collect()
    }

    #[test]
    fn what_follows_a_deep_box_is_not_in_it() {
        let switch = 1_014..1_028;
        for count in switch.chain([100, 600, 2_045, 2_500, 5_000]) {
            let deep = format!(
                "{}<p>inside</p><table><tr><td>cell</div>rest</td></tr></table>{}",
                "<div>".repeat(count),
                "</div>".repeat(count)
            );
            let html = Html::parse_document(&format!(
                "<main><nav><ul><li><a href=/x>{deep}after a</a>after li</li></ul></nav>after nav</main>after main"
            ));
            for (text, expected) in [
                (
                    "after a",
                    &["a", "li", "ul", "nav", "main", "body", "html"][..],
                ),
                ("after li", &["li", "ul", "nav", "main", "body", "html"]),
                ("after nav", &["main", "body", "html"]),
                ("after main", &["body", "html"]),
            ] {
                assert_eq!(around(&html, text), expected, "{text} of {count}");
            }
            assert_eq!(around(&html, "cell"), around(&html, "rest"), "{count}");
            let all: String = html.tree.root().text().collect();
            assert_eq!(
                all, "insidecellrestafter aafter liafter navafter main",
                "{count}"
            );
        }
    }

    #[test]
    fn parse_document_caps_deep_nesting_and_preserves_prose() {
        let depth = 2_000usize;
        let mut html = String::with_capacity(depth * 11 + 128);
        html.push_str("<!doctype html><html><body>");
        for _ in 0..depth {
            html.push_str("<div>");
        }
        html.push_str("<p>Deep prose preserved safely.</p>");
        for _ in 0..depth {
            html.push_str("</div>");
        }
        html.push_str("</body></html>");

        let doc = Html::parse_document(&html);
        let mut max_depth = 0usize;
        let mut stack = vec![(doc.tree.root(), 0usize)];
        while let Some((node, d)) = stack.pop() {
            if d > max_depth {
                max_depth = d;
            }
            for child in node.children() {
                stack.push((child, d + 1));
            }
        }
        assert!(
            max_depth <= depth::MAX,
            "expected DOM depth <= {}, got {max_depth}",
            depth::MAX
        );
        let text: String = doc.root_element().text().collect();
        assert!(text.contains("Deep prose preserved safely."));
    }

    #[test]
    fn deep_nesting_never_leaks_script_style_noscript_button_or_hidden_text() {
        use crate::extract::dom::ParsedHtml;
        use crate::extract::{ExtractionScope, RevealPolicy};
        use url::Url;

        let base = Url::parse("https://deep.example.org/guard").unwrap();
        for wrapper in ["<div>", r#"<div class="w">"#] {
            let depth = 600usize;
            let mut html = String::with_capacity(depth * (wrapper.len() + 6) + 512);
            html.push_str("<!doctype html><html><body><main>");
            for _ in 0..depth {
                html.push_str(wrapper);
            }
            html.push_str("<p>Visible target prose survives cleanly.</p>");
            html.push_str("<script>window.x = 'LEAK_SCRIPT';</script>");
            html.push_str("<style>.x { content: 'LEAK_STYLE'; }</style>");
            html.push_str("<noscript>LEAK_NOSCRIPT</noscript>");
            html.push_str("<template><p>LEAK_TEMPLATE</p></template>");
            html.push_str(r#"<button type="button"><span><b>LEAK_BUTTON</b></span></button>"#);
            html.push_str(r#"<div hidden><p>LEAK_HIDDEN</p></div>"#);
            html.push_str(r#"<div style="display:none"><p>LEAK_STYLE_HIDDEN</p></div>"#);
            for _ in 0..depth {
                html.push_str("</div>");
            }
            html.push_str("</main></body></html>");

            let parsed = ParsedHtml::parse(&html);
            let (md, _, _, _) = parsed.into_markdown_with_gates(
                ExtractionScope::Clean,
                RevealPolicy::None,
                &base,
                true,
                true,
            );
            assert!(
                md.contains("Visible target prose survives cleanly."),
                "wrapper={wrapper}: missing prose: {md}"
            );
            for marker in [
                "LEAK_SCRIPT",
                "LEAK_STYLE",
                "LEAK_NOSCRIPT",
                "LEAK_TEMPLATE",
                "LEAK_BUTTON",
                "LEAK_HIDDEN",
                "LEAK_STYLE_HIDDEN",
            ] {
                assert!(
                    !md.contains(marker),
                    "wrapper={wrapper}: leaked {marker} across depth cap: {md}"
                );
            }
        }
    }
}
