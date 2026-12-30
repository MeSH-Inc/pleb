//! Reads pages in time that grows with their size, however many of their elements are open at once.
//!
//! At nearly every tag, html5ever goes through the elements that are open, as the standard says. With a megabyte of
//! `<div>` that took a minute. So when many are open, another tree builder goes on inside of the last one. It does
//! not know about those around it. When something ends that is not open there, the one before takes over again.
//!
//! Pages with fewer open elements than `MANY` have one tree builder, and come out as html5ever makes them.

use std::cell::{Cell, Ref, RefCell};
use std::collections::HashMap;

use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{
    BufferQueue, CommentToken, EndTag, StartTag, TagToken, Token, TokenSink, TokenSinkResult,
    Tokenizer, TokenizerOpts,
};
use html5ever::tree_builder::{create_element, Tracer, TreeBuilder, TreeBuilderOpts, TreeSink};
use html5ever::{local_name, LocalName, TokenizerResult};

use super::{Current, Html, HtmlTreeSink, Node, NodeId};

type Builder = TreeBuilder<NodeId, HtmlTreeSink>;

const MANY: usize = 1024;

struct Layer {
    builder: Builder,
    /// What was open in it when the next one took over.
    names: Names,
}

/// How many elements of each name there are.
#[derive(Default)]
struct Names {
    /// Most pages have few names. Looking through these is faster than a map, and it is done often.
    first: Vec<(LocalName, usize)>,
    others: HashMap<LocalName, usize>,
}

impl Names {
    fn add(&mut self, name: &LocalName, count: usize) {
        if let Some((_, sum)) = self.first.iter_mut().find(|(first, _)| first == name) {
            *sum += count;
        } else if self.first.len() < 8 {
            self.first.push((name.clone(), count));
        } else {
            *self.others.entry(name.clone()).or_default() += count;
        }
    }

    fn iter(&self) -> impl Iterator<Item = (&LocalName, usize)> {
        let first = self.first.iter().map(|(name, count)| (name, *count));
        first.chain(self.others.iter().map(|(name, count)| (name, *count)))
    }

    fn len(&self) -> usize {
        self.iter().map(|(_, count)| count).sum()
    }
}

struct Layers {
    sink: HtmlTreeSink,
    /// Each inside of the one before. Only the last one is at work.
    layers: RefCell<Vec<Layer>>,
    /// How often each name is open in those before the last.
    outside: RefCell<HashMap<LocalName, usize>>,
    /// About how many elements the last one has open, or more.
    open: Cell<usize>,
}

pub(super) fn parse(sink: HtmlTreeSink, builder: Builder, text: &str) -> Html {
    let layers = Layers {
        sink: sink.clone(),
        layers: RefCell::new(vec![Layer {
            builder,
            names: Names::default(),
        }]),
        outside: RefCell::default(),
        open: Cell::new(0),
    };
    let tokenizer = Tokenizer::new(layers, TokenizerOpts::default());
    let input = BufferQueue::default();
    input.push_back(StrTendril::from(text));
    while !matches!(tokenizer.feed(&input), TokenizerResult::Done) {}
    tokenizer.end();
    drop(tokenizer);
    sink.finish()
}

#[derive(Default)]
struct Handles(RefCell<Vec<NodeId>>);

impl Tracer for Handles {
    type Handle = NodeId;

    fn trace_handle(&self, node: &NodeId) {
        self.0.borrow_mut().push(*node);
    }
}

/// Whether html5ever looks no further than this element for the one that an end tag closes.
fn hides(open: &str, end: &str) -> bool {
    let of_table = matches!(
        end,
        "table" | "caption" | "thead" | "tbody" | "tfoot" | "tr" | "td" | "th"
    );
    match open {
        "template" => true,
        "table" => end != "template",
        "td" | "th" | "caption" | "button" | "object" | "marquee" | "applet" => {
            !of_table && end != "template"
        }
        _ => false,
    }
}

impl Layers {
    /// The one at work.
    fn builder(&self) -> Ref<'_, Builder> {
        Ref::map(self.layers.borrow(), |layers| {
            &layers.last().unwrap().builder
        })
    }

    /// The names of all that is open in a tree builder, and of formatting that it may open again.
    fn names(&self, builder: &Builder) -> Names {
        let handles = Handles::default();
        builder.trace_handles(&handles);
        let state = self.sink.0.borrow();
        // The document, and the root and the context of a later tree builder, are in nothing.
        let handles = handles.0.into_inner().into_iter();
        let in_page = handles.filter(|node| state.html.tree.nodes[node.index()].parent.is_some());
        let mut names = Names::default();
        for name in in_page.filter_map(|node| state.qual_names.get(node.index())?.as_ref()) {
            if !matches!(name.local, local_name!("html") | local_name!("body")) {
                names.add(&name.local, 1);
            }
        }
        names
    }

    /// Lets another tree builder go on in the current node.
    fn go_in(&self, names: Names) {
        let mut layers = self.layers.borrow_mut();
        let last = layers.last_mut().unwrap();
        self.sink.0.borrow_mut().current = Some(Current::Asked);
        let comment = CommentToken(StrTendril::new());
        let _ = last.builder.process_token(comment, 1);
        let mut state = self.sink.0.borrow_mut();
        let Some(Current::Is(place)) = state.current.take() else {
            return;
        };
        let node = &state.html.tree.nodes[place.index()];
        // The name of a template is not at its content.
        let element = match node.value {
            Node::Fragment => node.parent,
            _ => Some(place),
        };
        let name = element.and_then(|id| state.qual_names.get(id.index())?.clone());
        drop(state);
        let Some(name) = name.filter(|name| name.local != local_name!("html")) else {
            return;
        };

        for (name, count) in names.iter() {
            *self.outside.borrow_mut().entry(name.clone()).or_default() += count;
        }
        last.names = names;
        let context = create_element(&self.sink, name, Vec::new());
        let opts = TreeBuilderOpts::default();
        let builder = TreeBuilder::new_for_fragment(self.sink.clone(), context, None, opts);
        layers.push(Layer {
            builder,
            names: Names::default(),
        });
        // It has put its root at the end of the document.
        let mut state = self.sink.0.borrow_mut();
        let tree = &mut state.html.tree;
        let root = tree.root().last_child().unwrap().id();
        tree.get_mut(root).unwrap().detach();
        state.roots.insert(root, place);
        self.open.set(0);
    }

    /// Goes back to the tree builder in which this is open, if there is one.
    fn go_out(&self, name: &LocalName) {
        let mut outside = self.outside.borrow_mut();
        while outside.get(name).is_some_and(|count| *count > 0) {
            let open = self.names(&self.builder());
            if open
                .iter()
                .any(|(open, _)| open == name || hides(open, name))
            {
                return;
            }
            let mut layers = self.layers.borrow_mut();
            layers.pop();
            for (name, count) in std::mem::take(&mut layers.last_mut().unwrap().names).iter() {
                *outside.get_mut(name).unwrap() -= count;
            }
            self.open.set(MANY);
        }
    }
}

impl TokenSink for Layers {
    type Handle = NodeId;

    fn process_token(&self, token: Token, line: u64) -> TokenSinkResult<NodeId> {
        let mut starts = false;
        if let TagToken(tag) = &token {
            starts = tag.kind == StartTag;
            match tag.name.as_ref() {
                _ if tag.kind == EndTag => self.go_out(&tag.name),
                "caption" | "colgroup" | "col" | "thead" | "tbody" | "tfoot" | "tr" | "td"
                | "th" => self.go_out(&LocalName::from("table")),
                "a" => self.go_out(&tag.name),
                _ => {}
            }
        }
        let result = self.builder().process_token(token, line);
        // After others, html5ever waits for the end of a text.
        if starts && matches!(result, TokenSinkResult::Continue) {
            self.open.set(self.open.get() + 1);
            if self.open.get() >= MANY {
                let names = self.names(&self.builder());
                self.open.set(names.len());
                if self.open.get() >= MANY {
                    self.go_in(names);
                }
            }
        }
        result
    }

    fn adjusted_current_node_present_but_not_in_html_namespace(&self) -> bool {
        self.builder()
            .adjusted_current_node_present_but_not_in_html_namespace()
    }
}
