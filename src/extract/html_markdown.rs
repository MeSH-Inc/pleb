use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use super::html_tree::{Element, Node, NodeId, NodeRef};
use url::Url;

use super::dom::{
    article_reply_depth, collapsed_node_text, collect_pre_code_text, extract_cell_svg_label,
    extract_cf_email, extract_eqno_tag_inner, extract_svg_diagram_summary, find_code_lang,
    find_ltx_note_parts, find_tex_annotation, for_each_ordered_child, for_each_ordered_child_rev,
    has_class_token, has_role_token, hn_comment_depth, is_cf_email_placeholder,
    is_css_breadcrumb_container, is_display_math, is_inert_tag, is_nested_layout_table,
    is_svg_chrome_ancestor, is_valid_eqno_inner, ltx_note_body, parse_table_span_attr,
    resolve_img_src, resolve_picture_image, should_emit_rescued_heading,
    try_extract_code_gutter_table, try_extract_equation_layout_table, CfEmailDecoded,
    RescuedPanelKind, RescuedPanelMeta, TableFacts,
};
use super::markdown::{
    clean_alt_text, format_anchor_markdown, format_destination, format_title,
    is_compact_citation_anchor, split_document_whitespace,
};
use super::url::{resolve_and_clean_anchor_url, resolve_and_clean_url, ResolvedUrl};

fn heading_backlink(node: NodeRef<'_>, el: &Element) -> bool {
    let Some(fragment) = el.attr("href").and_then(|h| h.strip_prefix('#')) else {
        return false;
    };
    let toc = has_class_token(el, "toc-backref");
    if !toc && !has_class_token(el, "headerlink") {
        return false;
    }
    let Some((heading, tag)) = node.ancestors().find_map(|n| {
        n.value()
            .as_element()
            .filter(|e| super::dom::is_heading_tag(e.name()))
            .map(|e| (n, e))
    }) else {
        return false;
    };
    toc || tag.attr("id") == Some(fragment)
        || heading
            .ancestors()
            .filter_map(|n| n.value().as_element())
            .find(|e| e.name() == "section")
            .and_then(|e| e.attr("id"))
            == Some(fragment)
}

/// Formatting frames open at once, across a table cell and everything around it. Each frame
/// rewrites all the text inside it, so without a limit nested wrappers grow quadratically.
const MAX_FRAME_DEPTH: usize = 96;

#[derive(Clone, Copy)]
pub(crate) struct MarkdownRenderOptions<'a> {
    pub(crate) full: bool,
    pub(crate) base_url: &'a Url,
    pub(crate) include_images: bool,
    pub(crate) include_links: bool,
}

impl MarkdownRenderOptions<'_> {
    fn sanitize_text<'s>(&self, text: &'s str) -> Cow<'s, str> {
        if self.full {
            Cow::Borrowed(text)
        } else {
            super::strip_concealed_unicode_cow(text)
        }
    }

    fn sanitize_in_place(&self, text: &mut String) {
        if !self.full {
            super::strip_concealed_unicode(text);
        }
    }
}

#[derive(Clone, Copy)]
struct PrunedHooks<'a> {
    rescued: &'a HashMap<NodeId, RescuedPanelMeta>,
    hints: &'a super::dom::RenderHints,
    captions: &'a std::cell::RefCell<HashMap<NodeId, Option<String>>>,
    table_facts: &'a TableFacts,
}

/// Render a pruned `HtmlTree` DOM subtree directly into Markdown in one pass,
/// without serializing to intermediate HTML or re-parsing.
pub(crate) fn render_pruned_dom_to_markdown(
    root: NodeRef<'_>,
    rescued: &HashMap<NodeId, RescuedPanelMeta>,
    hints: &super::dom::RenderHints,
    opts: MarkdownRenderOptions<'_>,
    out: &mut String,
) {
    let mut seen_hrefs = HashSet::new();
    let table_facts = TableFacts::from_root(root, hints);
    let hooks = PrunedHooks {
        rescued,
        hints,
        captions: &Default::default(),
        table_facts: &table_facts,
    };
    let rendered = render_subtree(root, false, false, hooks, opts, &mut seen_hrefs);
    if out.is_empty() {
        *out = rendered;
    } else {
        out.push_str(&rendered);
    }
}

enum FrameKind {
    Root,
    Paragraph,
    Heading(u8),
    Blockquote,
    Bold,
    Strike,
    Term,
    Italic,
    InlineCode,
    Anchor { href: Option<String> },
    List { parent_is_li: bool },
    ListItem { ordered_prefix: Option<String> },
}

struct Frame {
    kind: FrameKind,
    buf: String,
    is_block: bool,
    trim_leading_spaces: bool,
    is_pre: bool,
    pending_block_break: bool,
    write_epoch: usize,
}

impl Frame {
    fn new(kind: FrameKind, is_block: bool, is_pre: bool) -> Self {
        Self {
            kind,
            buf: String::new(),
            is_block,
            trim_leading_spaces: !is_pre && is_block,
            is_pre,
            pending_block_break: false,
            write_epoch: 0,
        }
    }

    fn flush_pending_block_break(&mut self) {
        if !self.pending_block_break {
            return;
        }
        self.pending_block_break = false;
        if !self.is_pre {
            trim_end_spaces(&mut self.buf);
        }
        if !self.buf.is_empty() || !self.is_block {
            append_normalized(&mut self.buf, "\n\n", self.is_pre);
        }
    }
}

enum Step<'a> {
    Enter {
        node: NodeRef<'a>,
        in_interactive: bool,
        in_math_only: bool,
        ordered_li_prefix: Option<String>,
    },
    CloseFrame,
    EndBlock {
        start_epoch: usize,
        prev_pending: bool,
        prev_trim: bool,
    },
    Literal(&'static str),
    Block(String),
    LayoutRows {
        node: NodeRef<'a>,
        in_interactive: bool,
    },
    Compose(Box<Composite<'a>>),
}

/// Nodes whose rendered text a composite needs on its own, outside the active frames.
enum Part<'a> {
    Node(NodeRef<'a>),
    Children(NodeRef<'a>),
    NoteBody(NodeRef<'a>),
}

/// A construct that formats other nodes' rendered text. Its parts render one at a time
/// on `render_steps`' heap stack, so page nesting never grows the native stack.
struct Composite<'a> {
    parts: std::vec::IntoIter<Part<'a>>,
    rendered: Vec<String>,
    in_interactive: bool,
    kind: CompositeKind<'a>,
}

enum CompositeKind<'a> {
    LtxNote {
        mark: Option<String>,
        follows_sibling: bool,
    },
    GridLabel,
    GridRow(Vec<NodeRef<'a>>),
    Table(TableRows<'a>),
    LayoutCell,
    LayoutOther,
}

impl<'a> Part<'a> {
    fn into_work(self, in_interactive: bool) -> Vec<Step<'a>> {
        let enter = |node| Step::Enter {
            node,
            in_interactive,
            in_math_only: false,
            ordered_li_prefix: None,
        };
        match self {
            Part::Node(node) => vec![enter(node)],
            Part::Children(node) => node.children().rev().map(enter).collect(),
            Part::NoteBody(node) => ltx_note_body(node).rev().map(enter).collect(),
        }
    }
}

fn push_composite<'a>(
    work: &mut Vec<Step<'a>>,
    parts: Vec<Part<'a>>,
    in_interactive: bool,
    kind: CompositeKind<'a>,
) {
    work.push(Step::Compose(Box::new(Composite {
        rendered: Vec::with_capacity(parts.len()),
        parts: parts.into_iter(),
        in_interactive,
        kind,
    })));
}

fn finish_composite(
    composite: Composite<'_>,
    hooks: PrunedHooks<'_>,
    opts: MarkdownRenderOptions<'_>,
    frames: &mut [Frame],
) {
    let mut rendered = composite.rendered.into_iter();
    match composite.kind {
        CompositeKind::LtxNote {
            mark,
            follows_sibling,
        } => {
            let body = rendered.next().unwrap_or_default();
            let trimmed = body.trim();
            if trimmed.is_empty() {
                return;
            }
            let top = frames.last_mut().expect("active frame");
            top.flush_pending_block_break();
            if follows_sibling && !top.buf.is_empty() && !top.buf.ends_with(char::is_whitespace) {
                top.buf.push(' ');
            }
            let note = match mark {
                Some(m) => format!("[{m}: {trimmed}]"),
                None => format!("[{trimmed}]"),
            };
            append_normalized(&mut top.buf, &note, top.is_pre);
            top.write_epoch += 1;
            top.trim_leading_spaces = false;
        }
        CompositeKind::GridLabel => {
            let feature = normalize_table_cell_owned(rendered.next().unwrap_or_default());
            push_block_output(frames, &format!("\n\n{feature}\n\n"));
        }
        CompositeKind::GridRow(row) => {
            let mut cells = row.iter().zip(rendered).map(|(cell, value)| {
                let value = normalize_table_cell_owned(value);
                let el = cell.value().as_element();
                match el.and_then(super::dom::grid_column) {
                    Some(label)
                        if value.is_empty()
                            && el.is_some_and(|e| e.attr("data-plan").is_some()) =>
                    {
                        format!("{label}=[unknown]")
                    }
                    Some(label) => format!("{label}={value}"),
                    None => value,
                }
            });
            let feature = cells.next().expect("validated grid row");
            let values = cells.collect::<Vec<_>>().join(", ");
            push_block_output(frames, &format!("\n\n{feature}: {values}\n\n"));
        }
        CompositeKind::Table(table) => {
            push_block_output(
                frames,
                &format_markdown_table(&table, rendered, hooks, opts),
            );
        }
        CompositeKind::LayoutCell => {
            let inner = rendered.next().unwrap_or_default();
            let trimmed = inner.trim();
            if !trimmed.is_empty() {
                push_block_output(frames, &format!("\n\n{trimmed}\n\n"));
            }
        }
        CompositeKind::LayoutOther => {
            let piece = rendered.next().unwrap_or_default();
            if !piece.is_empty() {
                let top = frames.last_mut().expect("active frame");
                top.flush_pending_block_break();
                append_normalized(&mut top.buf, &piece, top.is_pre);
                top.write_epoch += 1;
            }
        }
    }
}

fn render_subtree(
    root: NodeRef<'_>,
    in_interactive: bool,
    in_math_only: bool,
    hooks: PrunedHooks<'_>,
    opts: MarkdownRenderOptions<'_>,
    seen_hrefs: &mut HashSet<String>,
) -> String {
    let work = vec![Step::Enter {
        node: root,
        in_interactive,
        in_math_only,
        ordered_li_prefix: None,
    }];
    render_steps(work, hooks, opts, seen_hrefs)
}

fn render_steps<'a>(
    mut work: Vec<Step<'a>>,
    hooks: PrunedHooks<'_>,
    opts: MarkdownRenderOptions<'_>,
    seen_hrefs: &mut HashSet<String>,
) -> String {
    let mut frames = vec![Frame::new(FrameKind::Root, true, false)];
    // Renders waiting for a part. Each one's composite is on top of its own work stack.
    let mut suspended: Vec<(Vec<Step<'a>>, Vec<Frame>)> = Vec::new();
    // Frames open in the suspended renders, without their roots.
    let mut outer_depth = 0usize;

    loop {
        let Some(step) = work.pop() else {
            let mut text = frames.pop().expect("root frame").buf;
            text.truncate(trim_end_doc_ws(&text).len());
            let Some((outer_work, outer_frames)) = suspended.pop() else {
                return text;
            };
            work = outer_work;
            frames = outer_frames;
            outer_depth -= frames.len() - 1;
            let Some(Step::Compose(composite)) = work.last_mut() else {
                unreachable!("a suspended render waits on its composite");
            };
            composite.rendered.push(text);
            continue;
        };
        match step {
            Step::Compose(mut composite) => match composite.parts.next() {
                Some(part) => {
                    let part_work = part.into_work(composite.in_interactive);
                    if part_work.is_empty() {
                        composite.rendered.push(String::new());
                        work.push(Step::Compose(composite));
                        continue;
                    }
                    work.push(Step::Compose(composite));
                    outer_depth += frames.len() - 1;
                    suspended.push((
                        std::mem::replace(&mut work, part_work),
                        std::mem::replace(
                            &mut frames,
                            vec![Frame::new(FrameKind::Root, true, false)],
                        ),
                    ));
                }
                None => finish_composite(*composite, hooks, opts, &mut frames),
            },
            Step::Block(text) => push_block_output(&mut frames, &text),
            Step::LayoutRows {
                node,
                in_interactive,
            } => push_layout_rows(node, in_interactive, &mut work),
            Step::Literal(lit) => push_inline_output(&mut frames, lit),
            Step::EndBlock {
                start_epoch,
                prev_pending,
                prev_trim,
            } => {
                let top = frames.last_mut().expect("root frame");
                if top.write_epoch != start_epoch {
                    if !top.is_pre {
                        trim_end_spaces(&mut top.buf);
                    }
                    if !top.buf.is_empty() {
                        append_normalized(&mut top.buf, "\n\n", top.is_pre);
                    }
                    top.pending_block_break = false;
                    top.trim_leading_spaces = !top.is_pre;
                } else {
                    top.pending_block_break = prev_pending;
                    top.trim_leading_spaces = prev_trim;
                }
            }
            Step::CloseFrame => {
                let finished = frames.pop().expect("matching frame");
                let parent = frames.last_mut().expect("parent frame");
                let formatted = finalize_frame(finished, opts, seen_hrefs);
                if let Some(text) = formatted {
                    if !text.is_empty() {
                        parent.flush_pending_block_break();
                        append_normalized(&mut parent.buf, &text, parent.is_pre);
                        parent.write_epoch += 1;
                        parent.trim_leading_spaces =
                            !parent.is_pre && (text.ends_with('\n') || text.ends_with('\r'));
                    }
                }
            }
            Step::Enter {
                node,
                in_interactive,
                in_math_only,
                ordered_li_prefix,
            } => {
                if in_math_only {
                    handle_math_only_node(node, in_interactive, &mut frames, &mut work);
                    continue;
                }
                if hooks.hints.math_only_nodes.contains(&node.id()) {
                    for child in node.children().rev() {
                        work.push(Step::Enter {
                            node: child,
                            in_interactive,
                            in_math_only: true,
                            ordered_li_prefix: None,
                        });
                    }
                    continue;
                }

                match node.value() {
                    Node::Text(text) => {
                        emit_text_node(text, &mut frames, hooks.hints.tex_typesetter, opts);
                    }
                    Node::Element(el) => {
                        handle_element(
                            node,
                            el,
                            in_interactive,
                            ordered_li_prefix,
                            hooks,
                            opts,
                            outer_depth,
                            &mut frames,
                            &mut work,
                        );
                    }
                    _ => {
                        for child in node.children().rev() {
                            work.push(Step::Enter {
                                node: child,
                                in_interactive,
                                in_math_only: false,
                                ordered_li_prefix: None,
                            });
                        }
                    }
                }
            }
        }
    }
}

fn handle_math_only_node<'a>(
    node: NodeRef<'a>,
    in_interactive: bool,
    frames: &mut [Frame],
    work: &mut Vec<Step<'a>>,
) {
    match node.value() {
        Node::Text(_) => {}
        Node::Element(el) => {
            if is_inert_tag(el.name()) || el.name() == "track" {
                return;
            }
            if el.name() == "math" {
                if let Some(tex) = find_tex_annotation(node) {
                    let rendered = format_math_markdown(&tex, is_display_math(node, el));
                    if !rendered.is_empty() {
                        let top = frames.last_mut().expect("active frame");
                        top.flush_pending_block_break();
                        append_normalized(&mut top.buf, &rendered, top.is_pre);
                        top.write_epoch += 1;
                        top.trim_leading_spaces = rendered.ends_with('\n');
                    }
                }
                return;
            }
            for child in node.children().rev() {
                work.push(Step::Enter {
                    node: child,
                    in_interactive,
                    in_math_only: true,
                    ordered_li_prefix: None,
                });
            }
        }
        _ => {
            for child in node.children().rev() {
                work.push(Step::Enter {
                    node: child,
                    in_interactive,
                    in_math_only: true,
                    ordered_li_prefix: None,
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_element<'a>(
    node: NodeRef<'a>,
    el: &Element,
    in_interactive: bool,
    ordered_li_prefix: Option<String>,
    hooks: PrunedHooks<'_>,
    opts: MarkdownRenderOptions<'_>,
    outer_depth: usize,
    frames: &mut Vec<Frame>,
    work: &mut Vec<Step<'a>>,
) {
    let tag = el.name();

    if is_inert_tag(tag)
        || matches!(
            tag,
            "track" | "head" | "title" | "meta" | "link" | "base" | "colgroup" | "col" | "param"
        )
    {
        return;
    }
    if tag == "img" {
        if let Some(tex) = tex_image_alt(el) {
            push_inline_output(frames, &format_math_markdown(tex, false));
            return;
        }
    }
    if !opts.include_images && matches!(tag, "img" | "picture" | "source") {
        return;
    }

    // SVG diagrams & table-cell icon labels.
    if tag == "svg" {
        if !in_interactive {
            if let Some(cell_label) = extract_cell_svg_label(node, el, hooks.hints) {
                if cell_label == "[icon]" {
                    push_inline_output(frames, &cell_label);
                } else {
                    emit_text_node(&cell_label, frames, false, opts);
                }
            } else if let Some(summary) = extract_svg_diagram_summary(node, el) {
                let cleaned = opts.sanitize_text(&summary);
                let trimmed = cleaned.trim();
                if !trimmed.is_empty() {
                    push_inline_output(frames, &format!("[Diagram: {trimmed}]"));
                }
            }
        }
        return;
    }

    // Pruned-DOM Cloudflare email decoding.
    if let Some(cf) = extract_cf_email(el) {
        match cf {
            CfEmailDecoded::ShareQuery => return,
            CfEmailDecoded::InlineAddress(addr) => {
                if el.attr("data-cfemail").is_some() || is_cf_email_placeholder(node) {
                    emit_text_node(&addr, frames, false, opts);
                    return;
                }
                if tag == "a" {
                    let child_interactive = in_interactive || is_svg_chrome_ancestor(el);
                    push_frame_and_children(
                        node,
                        el,
                        Frame::new(
                            FrameKind::Anchor {
                                href: Some(format!("mailto:{addr}")),
                            },
                            false,
                            false,
                        ),
                        child_interactive,
                        hooks,
                        frames,
                        work,
                    );
                    return;
                }
            }
        }
    }

    // Pruned-DOM LaTeXML footnotes (`ltx_note`).
    if has_class_token(el, "ltx_note") {
        if let Some((mark, content)) = find_ltx_note_parts(node) {
            push_composite(
                work,
                vec![Part::NoteBody(content)],
                in_interactive,
                CompositeKind::LtxNote {
                    mark,
                    follows_sibling: node.prev_sibling().is_some(),
                },
            );
            return;
        }
    }

    // MathML / TeX annotations.
    if tag == "math" {
        if let Some(tex) = find_tex_annotation(node) {
            let rendered = format_math_markdown(&tex, is_display_math(node, el));
            if rendered.starts_with('\n') {
                push_block_output(frames, &rendered);
            } else {
                push_inline_output(frames, &rendered);
            }
            return;
        }
    }

    // Images and <picture>.
    if tag == "picture" {
        if let Some((src, alt, title)) = resolve_picture_image(node) {
            if let Some(md) = format_image_markdown(&src, alt.as_deref(), title.as_deref(), opts) {
                push_inline_output(frames, &md);
            }
        }
        return;
    }
    if matches!(tag, "object" | "embed") {
        if let Some(src) = super::resources::embedded_svg_src(el, opts.base_url) {
            if opts.include_images {
                let mut captions = hooks.captions.borrow_mut();
                let figure = node.ancestors().find(|n| {
                    n.value()
                        .as_element()
                        .is_some_and(|e| e.name() == "figure" || has_class_token(e, "figure"))
                });
                let caption = figure.and_then(|figure| {
                    captions
                        .entry(figure.id())
                        .or_insert_with(|| super::resources::find_figcaption_text(figure))
                        .as_deref()
                });
                let label = super::resources::embedded_svg_label(el, caption);
                if let Some(md) = format_image_markdown(
                    src,
                    Some(label.as_deref().unwrap_or("diagram")),
                    None,
                    opts,
                ) {
                    push_inline_output(frames, &md);
                }
            }
            return;
        }
    }
    if tag == "img" {
        if let Some(raw_src) = resolve_img_src(el) {
            if let Some(md) =
                format_image_markdown(&raw_src, el.attr("alt"), el.attr("title"), opts)
            {
                push_inline_output(frames, &md);
            }
        }
        return;
    }

    // Preformatted code blocks.
    if tag == "pre" {
        let mut code = String::new();
        collect_pre_code_text(node, &mut code);
        opts.sanitize_in_place(&mut code);
        if !code.trim().is_empty() {
            let lang = find_code_lang(
                node,
                node.descendants()
                    .filter(|n| matches!(n.value(), Node::Element(e) if e.name() == "code")),
            );
            let fenced = format_fenced_code_block(lang.as_deref(), &code);
            push_block_output(frames, &fenced);
            return;
        }
    }

    if el.attr("data-grid").is_some() && el.attr("role").is_none() {
        if let Some(rows) = labelled_grid_rows(node) {
            // Rows push in reverse, so the first row renders and prints first.
            for row in rows.into_iter().rev() {
                // Empty plan slots on a group label aren't boolean values.
                let (cells, kind) = if row[1..].iter().copied().all(empty_grid_cell) {
                    (vec![row[0]], CompositeKind::GridLabel)
                } else {
                    let cells: Vec<_> = row
                        .into_iter()
                        .filter(|cell| {
                            !matches!(cell.value(), Node::Element(e) if e.attr("data-plan").is_some())
                                || !empty_grid_cell(*cell)
                        })
                        .collect();
                    (cells.clone(), CompositeKind::GridRow(cells))
                };
                let parts = cells.into_iter().map(Part::Children).collect();
                push_composite(work, parts, in_interactive, kind);
            }
            return;
        }
    }

    // Tables (code gutters, equation layout, nested layout, and normalized GFM pipe tables).
    if tag != "table"
        && super::dom::is_table_root(el)
        && push_markdown_table(node, in_interactive, work)
    {
        return;
    }
    if tag == "table" {
        if !hooks
            .table_facts
            .get(node.id())
            .is_some_and(|f| f.has_content)
        {
            return;
        }
        if let Some((lang, mut code)) = try_extract_code_gutter_table(node, Some(hooks.table_facts))
        {
            opts.sanitize_in_place(&mut code);
            let fenced = format_fenced_code_block(lang.as_deref(), &code);
            push_block_output(frames, &fenced);
            return;
        }
        if let Some(equations) = try_extract_equation_layout_table(node, Some(hooks.table_facts)) {
            for (tex, eqno) in equations {
                let tagged = match eqno.as_deref() {
                    Some(raw_eq) if !tex.contains("\\tag") => {
                        let (_, inner) = extract_eqno_tag_inner(raw_eq);
                        if is_valid_eqno_inner(inner) {
                            Cow::Owned(format!("{tex} \\tag{{{inner}}}"))
                        } else {
                            Cow::Borrowed(tex.as_str())
                        }
                    }
                    _ => Cow::Borrowed(tex.as_str()),
                };
                let rendered = format_math_markdown(tagged.as_ref(), true);
                push_block_output(frames, &rendered);
            }
            return;
        }
        if is_nested_layout_table(node, Some(hooks.table_facts)) {
            work.push(Step::LayoutRows {
                node,
                in_interactive,
            });
            return;
        }
        if push_markdown_table(node, in_interactive, work) {
            return;
        }
        // Fallback: table without cells/columns — render children as a block.
    }

    if tag == "br" {
        let top = frames.last_mut().expect("active frame");
        top.flush_pending_block_break();
        append_normalized(&mut top.buf, "  \n", top.is_pre);
        top.write_epoch += 1;
        top.trim_leading_spaces = !top.is_pre;
        return;
    }

    if tag == "hr" {
        if in_heading(frames) {
            // A heading is one line of text. As a block, a rule nested in one
            // becomes the heading and pushes the title into a paragraph, so
            // there it only separates words.
            emit_text_node(" ", frames, false, opts);
        } else {
            push_block_output(frames, "\n\n* * *\n\n");
        }
        return;
    }

    // Emit rescued tab/disclosure heading and reply-depth cue into current/child context.
    let mut prefix_blocks: Vec<String> = Vec::new();
    if let Some(meta) = hooks.rescued.get(&node.id()) {
        if should_emit_rescued_heading(node, meta) {
            let lvl = usize::from(level_within_rescued_panels(
                meta.heading_level.clamp(2, 6),
                node,
                hooks.rescued,
            ));
            let kind_label = match meta.kind {
                RescuedPanelKind::Tab => "Tab",
                RescuedPanelKind::Disclosure => "Disclosure",
            };
            let hashes = "#".repeat(lvl);
            let label = opts.sanitize_text(meta.label.trim());
            let escaped_label = escape_markdown_text(label, false, true);
            prefix_blocks.push(format!("\n\n{hashes} {kind_label}: {escaped_label}\n\n"));
        }
    }
    if let Some(depth) = article_reply_depth(el) {
        prefix_blocks.push(format!("\n\n[Reply depth {depth}]\n\n"));
    }

    let child_interactive = in_interactive || is_svg_chrome_ancestor(el);
    let flex_item = |e: &Element| {
        matches!(e.name(), "span" | "div" | "button") && has_class_token(e, "inline-flex")
    };
    let block_el = is_block_element(tag) && !flex_item(el);
    if matches!(tag, "div" | "span" | "button")
        && node
            .prev_siblings()
            .find(|n| !matches!(n.value(), Node::Comment(_)))
            .and_then(|p| p.value().as_element())
            .is_some_and(|prev| {
                (flex_item(el) && flex_item(prev))
                    || (tag == "span"
                        && prev.name() == "span"
                        && node
                            .parent()
                            .and_then(|p| p.value().as_element())
                            .is_some_and(|p| {
                                p.attr("class").is_some_and(|c| c.len() <= 512)
                                    && has_class_token(p, "flex")
                                    && has_class_token(p, "justify-between")
                            }))
            })
        && frames.last().is_some_and(|f| {
            f.buf
                .trim_end_matches(['*', '_', '~', '`'])
                .ends_with(char::is_alphanumeric)
        })
        && node
            .descendants()
            .take(8)
            .find_map(|n| n.value().as_text())
            .is_some_and(|t| t.starts_with(|c: char| c.is_alphanumeric() || "$£€−".contains(c)))
    {
        push_inline_output(frames, " ");
    }

    // Handle <ol> specially so each direct <li> gets its sequential number prefix.
    if tag == "ol" {
        let parent_is_li = node
            .parent()
            .and_then(|p| p.value().as_element())
            .is_some_and(|pe| pe.name() == "li");
        if outer_depth + frames.len() < MAX_FRAME_DEPTH {
            trim_end_spaces(&mut frames.last_mut().expect("active frame").buf);
            let mut frame = Frame::new(FrameKind::List { parent_is_li }, true, false);
            for pb in prefix_blocks {
                append_normalized(&mut frame.buf, &pb, false);
                frame.write_epoch += 1;
            }
            frames.push(frame);
            work.push(Step::CloseFrame);
        } else {
            enter_streaming_block(frames, work);
            for pb in prefix_blocks {
                push_block_output(frames, &pb);
            }
        }
        let start = el
            .attr("start")
            .and_then(|v| v.trim().parse::<isize>().ok())
            .unwrap_or(1);
        let mut idx = start;
        let mut ordered_children = Vec::new();
        for_each_ordered_child(node, tag, |child| ordered_children.push(child));
        let mut steps = Vec::with_capacity(ordered_children.len());
        for child in ordered_children {
            let is_li = matches!(child.value(), Node::Element(cel) if cel.name() == "li");
            let prefix = if is_li {
                let p = format!("{idx}. ");
                idx = idx.saturating_add(1);
                Some(p)
            } else {
                None
            };
            steps.push(Step::Enter {
                node: child,
                in_interactive: child_interactive,
                in_math_only: false,
                ordered_li_prefix: prefix,
            });
        }
        for s in steps.into_iter().rev() {
            work.push(s);
        }
        return;
    }

    if tag == "a"
        && el.attr("href").is_some()
        && matches!(node.prev_sibling().map(|p|p.value()),Some(Node::Element(e)) if e.name()=="a" && e.attr("href").is_some())
        && super::dom::separate_action_links(node)
    {
        push_inline_output(frames, " ");
    }
    if tag == "span"
        && matches!(node.parent().map(|p| p.value()), Some(Node::Element(p)) if p.name() == "figcaption")
        && matches!(node.prev_sibling().map(|p| p.value()), Some(Node::Element(p)) if p.name() == "span")
        && frames
            .last()
            .is_some_and(|f| f.buf.ends_with(char::is_alphanumeric))
        && node
            .descendants()
            .find_map(|n| n.value().as_text())
            .is_some_and(|t| t.starts_with(char::is_alphanumeric))
    {
        push_inline_output(frames, " ");
    }

    // Classify remaining elements into FrameKind.
    let frame_kind = match tag {
        "p" => Some((FrameKind::Paragraph, true, false)),
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            let level = level_within_rescued_panels(tag.as_bytes()[1] - b'0', node, hooks.rescued);
            Some((FrameKind::Heading(level), true, false))
        }
        "blockquote" => Some((FrameKind::Blockquote, true, false)),
        "s" | "del" | "strike" => Some((FrameKind::Strike, false, false)),
        "dt" => Some((FrameKind::Term, true, false)),
        "strong" | "b" if matches!(frames.last().map(|f| &f.kind), Some(FrameKind::Term)) => None,
        "strong" | "b" => Some((FrameKind::Bold, false, false)),
        "em" | "i" => Some((FrameKind::Italic, false, false)),
        "code" => Some((FrameKind::InlineCode, false, true)),
        "a" if heading_backlink(node, el) => None,
        "a" => Some((
            FrameKind::Anchor {
                href: el.attr("href").map(str::to_string),
            },
            false,
            false,
        )),
        "ul" => {
            let parent_is_li = node
                .parent()
                .and_then(|p| p.value().as_element())
                .is_some_and(|pe| pe.name() == "li");
            Some((FrameKind::List { parent_is_li }, true, false))
        }
        "li" => Some((
            FrameKind::ListItem {
                ordered_prefix: ordered_li_prefix,
            },
            true,
            false,
        )),
        _ => None,
    };

    // Generic block containers (`div`, `section`, `article`, ...) stream directly into the active
    // frame via `Step::EndBlock` so deeply nested wrappers stay O(N) time and O(1) buffer copies.
    let use_frame = frame_kind.is_some() && outer_depth + frames.len() < MAX_FRAME_DEPTH;

    if use_frame {
        let (kind, is_blk, is_pre) = frame_kind.unwrap();
        if is_blk {
            trim_end_spaces(&mut frames.last_mut().expect("active frame").buf);
        }
        let mut frame = Frame::new(kind, is_blk, is_pre);
        for pb in prefix_blocks {
            append_normalized(&mut frame.buf, &pb, is_pre);
            frame.write_epoch += 1;
        }
        frames.push(frame);
        work.push(Step::CloseFrame);
    } else {
        if block_el && !matches!(tag, "html" | "body" | "td" | "th") {
            enter_streaming_block(frames, work);
        }
        for pb in prefix_blocks {
            push_block_output(frames, &pb);
        }
    }

    push_ordered_children(node, el, child_interactive, hooks, work);
}

fn enter_streaming_block<'a>(frames: &mut [Frame], work: &mut Vec<Step<'a>>) {
    let top = frames.last_mut().expect("active frame");
    work.push(Step::EndBlock {
        start_epoch: top.write_epoch,
        prev_pending: top.pending_block_break,
        prev_trim: top.trim_leading_spaces,
    });
    top.pending_block_break = true;
    top.trim_leading_spaces = !top.is_pre;
}

fn push_frame_and_children<'a>(
    node: NodeRef<'a>,
    el: &Element,
    frame: Frame,
    child_interactive: bool,
    hooks: PrunedHooks<'_>,
    frames: &mut Vec<Frame>,
    work: &mut Vec<Step<'a>>,
) {
    frames.push(frame);
    work.push(Step::CloseFrame);
    push_ordered_children(node, el, child_interactive, hooks, work);
}

fn push_ordered_children<'a>(
    node: NodeRef<'a>,
    el: &Element,
    child_interactive: bool,
    _hooks: PrunedHooks<'_>,
    work: &mut Vec<Step<'a>>,
) {
    let tag = el.name();
    let separate_breadcrumbs = is_css_breadcrumb_container(el);
    if !separate_breadcrumbs {
        for_each_ordered_child_rev(node, tag, |child| {
            work.push(Step::Enter {
                node: child,
                in_interactive: child_interactive,
                in_math_only: false,
                ordered_li_prefix: None,
            });
        });
        return;
    }

    let mut child_steps: Vec<Step<'a>> = Vec::new();
    let mut saw_breadcrumb_item = false;
    let mut saw_text_since_breadcrumb_item = false;

    for_each_ordered_child(node, tag, |child| {
        match child.value() {
            Node::Text(t) if !t.trim().is_empty() => {
                saw_text_since_breadcrumb_item = true;
            }
            Node::Element(child_el)
                if matches!(child_el.name(), "span" | "a" | "li")
                    && collapsed_node_text(child).is_some() =>
            {
                if saw_breadcrumb_item && !saw_text_since_breadcrumb_item {
                    child_steps.push(Step::Literal(" / "));
                }
                saw_breadcrumb_item = true;
                saw_text_since_breadcrumb_item = false;
            }
            _ => {}
        }
        child_steps.push(Step::Enter {
            node: child,
            in_interactive: child_interactive,
            in_math_only: false,
            ordered_li_prefix: None,
        });
    });

    for step in child_steps.into_iter().rev() {
        work.push(step);
    }
}

/// A heading's level once every rescued panel around it has nested its headings.
fn level_within_rescued_panels(
    level: u8,
    node: NodeRef<'_>,
    rescued: &HashMap<NodeId, RescuedPanelMeta>,
) -> u8 {
    if rescued.is_empty() {
        return level;
    }
    node.ancestors()
        .filter_map(|ancestor| rescued.get(&ancestor.id()))
        .fold(level, |level, panel| {
            level.saturating_add(panel.inner_heading_shift)
        })
        .min(6)
}

fn finalize_frame(
    frame: Frame,
    opts: MarkdownRenderOptions<'_>,
    seen_hrefs: &mut HashSet<String>,
) -> Option<String> {
    let content = frame.buf;
    match frame.kind {
        FrameKind::Root => Some(content),
        FrameKind::Paragraph => {
            let trimmed = content.trim_matches('\n');
            if trimmed.is_empty() {
                None
            } else {
                Some(format!("\n\n{trimmed}\n\n"))
            }
        }
        FrameKind::Heading(level) => {
            let trimmed = trim_doc_ws(&content).trim_matches('\n');
            if trimmed.is_empty() {
                return None;
            }
            let hashes = "#".repeat(usize::from(level));
            Some(format!("\n\n{hashes} {trimmed}\n\n"))
        }
        FrameKind::Blockquote => {
            let trimmed = trim_end_doc_ws(content.trim_start_matches('\n'));
            if trimmed.is_empty() {
                return None;
            }
            let mut out = String::from("\n\n");
            for (idx, line) in trimmed.lines().enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                out.push_str("> ");
                out.push_str(line);
            }
            out.push_str("\n\n");
            Some(out)
        }
        FrameKind::Strike => format_emphasis(&content, "~~"),
        FrameKind::Term => format_emphasis(content.trim(), "**").map(|t| format!("\n\n{t}\n\n")),
        FrameKind::Bold => format_emphasis(&content, "**"),
        FrameKind::Italic => format_emphasis(&content, "*"),
        FrameKind::InlineCode => format_inline_code(&content),
        FrameKind::Anchor { href } => Some(format_anchor_frame(
            &content,
            href.as_deref(),
            opts,
            seen_hrefs,
        )),
        FrameKind::List { parent_is_li } => {
            let trimmed = content.trim_matches('\n');
            if trimmed.is_empty() {
                return None;
            }
            if parent_is_li {
                Some(format!("\n{trimmed}\n"))
            } else {
                Some(format!("\n\n{trimmed}\n\n"))
            }
        }
        FrameKind::ListItem { ordered_prefix } => {
            let trimmed = trim_start_doc_ws(&content);
            if trimmed.is_empty() {
                return None;
            }
            let marker = ordered_prefix.as_deref().unwrap_or("- ");
            let indent = " ".repeat(marker.len());
            let mut out = String::with_capacity(trimmed.len() + marker.len() + 4);
            out.push('\n');
            out.push_str(marker);
            for (idx, line) in trimmed.lines().enumerate() {
                if idx > 0 {
                    out.push('\n');
                    if !line.is_empty() {
                        out.push_str(&indent);
                    }
                }
                out.push_str(line);
            }
            Some(out)
        }
    }
}

fn format_emphasis(content: &str, marker: &str) -> Option<String> {
    if content.is_empty() {
        return None;
    }
    let trimmed_start = content.trim_start();
    let leading = &content[..content.len() - trimmed_start.len()];
    let core = trimmed_start.trim_end();
    if core.is_empty() {
        return None;
    }
    let trailing = &trimmed_start[core.len()..];
    Some(format!("{leading}{marker}{core}{marker}{trailing}"))
}

fn format_inline_code(raw: &str) -> Option<String> {
    let trimmed = trim_doc_ws(raw);
    if trimmed.is_empty() {
        return None;
    }
    Some(super::format_markdown_inline_code(trimmed))
}

fn format_fenced_code_block(lang: Option<&str>, raw_code: &str) -> String {
    let code = raw_code.strip_suffix('\n').unwrap_or(raw_code);
    let fence_len = (super::longest_backtick_run(code) + 1).max(3);
    let fence = "`".repeat(fence_len);
    let mut out = String::with_capacity(code.len() + fence_len * 2 + 16);
    out.push_str("\n\n");
    out.push_str(&fence);
    if let Some(l) = lang.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(l);
    }
    out.push('\n');
    out.push_str(code);
    out.push('\n');
    out.push_str(&fence);
    out.push_str("\n\n");
    out
}

/// TeX source of a formula that the page shows as a server-rendered image: the
/// `alt` of an `<img>` whose class list has the token `latex`, or whose `src`
/// is a TeX renderer endpoint (WordPress `latex.php`, CodeCogs). An `alt` that
/// already holds a `$` cannot be wrapped as a span and stays an image.
fn tex_image_alt(el: &Element) -> Option<&str> {
    let class = el.attr("class").unwrap_or_default();
    let src = el.attr("src").unwrap_or_default();
    let renders_tex = class.split_ascii_whitespace().any(|c| c == "latex")
        || src.contains("latex.php?")
        || src.contains("latex.codecogs.com/");
    let usable = |alt: &&str| renders_tex && !alt.is_empty() && !alt.contains('$');
    el.attr("alt").map(str::trim).filter(usable)
}

fn format_math_markdown(tex: &str, display: bool) -> String {
    let tex = tex.trim();
    if tex.is_empty() {
        return String::new();
    }
    if display {
        format!("\n\n$$\n{tex}\n$$\n\n")
    } else {
        format!("${tex}$")
    }
}

fn format_image_markdown(
    raw_src: &str,
    alt: Option<&str>,
    title: Option<&str>,
    opts: MarkdownRenderOptions<'_>,
) -> Option<String> {
    if !opts.include_images {
        return None;
    }
    match resolve_and_clean_url(raw_src, opts.base_url) {
        ResolvedUrl::Resolved(dest) => {
            let clean_alt = alt
                .map(|raw| clean_alt_text(&opts.sanitize_text(raw)))
                .unwrap_or_default();
            let formatted_dest = format_destination(&dest);
            let sanitized_title = title.map(|raw| opts.sanitize_text(raw));
            let formatted_title = format_title(sanitized_title.as_deref());
            Some(format!("![{clean_alt}]({formatted_dest}{formatted_title})"))
        }
        ResolvedUrl::Drop | ResolvedUrl::UnwrapText => None,
    }
}

fn format_anchor_frame(
    inner: &str,
    href: Option<&str>,
    opts: MarkdownRenderOptions<'_>,
    seen_hrefs: &mut HashSet<String>,
) -> String {
    let (leading_ws, core, trailing_ws) = split_document_whitespace(inner);
    if core.is_empty() {
        return String::new();
    }
    if !opts.include_links {
        return inner.to_string();
    }
    let Some(raw_href) = href else {
        return inner.to_string();
    };
    if is_compact_citation_anchor(raw_href, core) {
        let unescaped = core.replace("\\[", "[").replace("\\]", "]");
        return format!("{leading_ws}{unescaped}{trailing_ws}");
    }
    match resolve_and_clean_anchor_url(raw_href, opts.base_url) {
        ResolvedUrl::Drop | ResolvedUrl::UnwrapText => inner.to_string(),
        ResolvedUrl::Resolved(dest) => {
            let wraps_block = leading_ws.contains("\n\n") || trailing_ws.contains("\n\n");
            let already_linked = !seen_hrefs.insert(dest.clone());
            let body = format_anchor_markdown(
                core,
                &dest,
                &format_destination(&dest),
                wraps_block,
                already_linked,
            );
            format!("{leading_ws}{body}{trailing_ws}")
        }
    }
}

/// Queue a layout table's cells as blocks, first cell on top.
fn push_layout_rows<'a>(node: NodeRef<'a>, in_interactive: bool, work: &mut Vec<Step<'a>>) {
    for child in node.children().rev() {
        let Some(tag) = child.value().as_element().map(|e| e.name()) else {
            continue;
        };
        match tag {
            "tbody" => work.push(Step::LayoutRows {
                node: child,
                in_interactive,
            }),
            "tr" => {
                work.push(Step::LayoutRows {
                    node: child,
                    in_interactive,
                });
                if let Some(depth) = hn_comment_depth(child) {
                    work.push(Step::Block(format!("\n\n[Reply depth {depth}]\n\n")));
                }
            }
            "td" => push_composite(
                work,
                vec![Part::Children(child)],
                in_interactive,
                CompositeKind::LayoutCell,
            ),
            "colgroup" | "col" => {}
            _ => push_composite(
                work,
                vec![Part::Node(child)],
                in_interactive,
                CompositeKind::LayoutOther,
            ),
        }
    }
}

// Flat CSS matrices have one unlabelled feature followed by the same
// explicit, ordered column names in every row. Validate before rendering.
fn empty_grid_cell(cell: NodeRef<'_>) -> bool {
    cell.descendants().skip(1).all(|n| match n.value() {
        Node::Comment(_) => true,
        Node::Text(t) => t.trim().is_empty(),
        Node::Element(e) => {
            matches!(e.name(), "div" | "span" | "p" | "br")
                && e.attr("role").is_none()
                && e.attr("aria-label").is_none()
        }
        _ => false,
    })
}

fn labelled_grid_rows(node: NodeRef<'_>) -> Option<Vec<Vec<NodeRef<'_>>>> {
    let mut rows: Vec<Vec<_>> = Vec::new();
    let mut columns = Vec::new();
    for cell in node.children() {
        if matches!(cell.value(), Node::Text(t) if !t.trim().is_empty()) {
            return None;
        }
        let Some(el) = cell.value().as_element() else {
            continue;
        };
        if el.attr("aria-hidden") == Some("true") && el.attr("data-grid-cell").is_none() {
            continue;
        }
        el.attr("data-grid-cell")?;
        if !is_short_grid_cell(cell) {
            return None;
        }
        if let Some(label) = super::dom::grid_column(el) {
            let index = rows.last()?.len() - 1;
            if index >= 7
                || label.is_empty()
                || label.len() > 48
                || !label
                    .chars()
                    .all(|c| c.is_alphanumeric() || " -_.".contains(c))
            {
                return None;
            }
            if rows.len() == 1 {
                if columns.contains(&label) {
                    return None;
                }
                columns.push(label);
            } else if columns.get(index) != Some(&label) {
                return None;
            }
            rows.last_mut()?.push(cell);
        } else {
            collapsed_node_text(cell)?;
            rows.push(vec![cell]);
        }
    }
    let plan_row = rows.first().is_some_and(|row| {
        row.iter()
            .skip(1)
            .all(|n| matches!(n.value(),Node::Element(e) if e.attr("data-plan").is_some()))
    });
    ((rows.len() >= 2 || plan_row)
        && columns.len() >= 2
        && rows.iter().all(|row| row.len() == columns.len() + 1))
    .then_some(rows)
}

fn is_short_grid_cell(cell: NodeRef<'_>) -> bool {
    !cell
        .descendants()
        .filter_map(|n| n.value().as_element())
        .any(|e| {
            e.attr("data-grid").is_some()
                || super::dom::is_heading_tag(e.name())
                || super::dom::is_table_root(e)
                || matches!(e.name(), "ul" | "ol" | "dl")
                || has_role_token(e, &["heading", "list"])
        })
        && collapsed_node_text(cell).is_none_or(|t| t.len() <= 200)
}

#[derive(PartialEq)]
struct ResponsiveCell {
    text: String,
    header: bool,
}

// Compare plain responsive tables only. Stop on nested tables, controls,
// links or icons whose semantics would be lost in a text comparison.
fn responsive_rows(table: NodeRef<'_>, wide: bool) -> Option<Vec<Vec<ResponsiveCell>>> {
    for n in table.descendants() {
        if let Node::Element(e) = n.value() {
            if [
                "id",
                "aria-controls",
                "aria-expanded",
                "aria-label",
                "aria-labelledby",
                "summary",
                "title",
                "role",
                "scope",
                "headers",
            ]
            .iter()
            .any(|attr| e.attr(attr).is_some())
            {
                return None;
            }
            if super::dom::is_element_hidden_or_inert(e) {
                return None;
            }
            if n.id() != table.id()
                && !(wide && e.name() == "a")
                && !matches!(
                    e.name(),
                    "thead"
                        | "tbody"
                        | "div"
                        | "tfoot"
                        | "tr"
                        | "td"
                        | "th"
                        | "span"
                        | "br"
                        | "strong"
                        | "b"
                        | "small"
                )
            {
                return None;
            }
        }
    }
    let table = table_rows(table)?;
    if table.has_spans || table.caption_node.is_some() {
        return None;
    }
    Some(
        table
            .rows
            .iter()
            .map(|r| {
                r.cells
                    .iter()
                    .map(|c| {
                        let mut text = String::new();
                        for n in c.node.descendants() {
                            match n.value() {
                                Node::Text(t) => text.push_str(t),
                                Node::Element(e) if e.name() == "br" => text.push('\n'),
                                _ => {}
                            }
                        }
                        ResponsiveCell {
                            text: text.trim().to_owned(),
                            header: c.is_th,
                        }
                    })
                    .collect()
            })
            .collect(),
    )
}

// Mobile tables often repeat the column name next to each value. Match
// every pair in row-major order, retaining any missing corner heading.
enum HeaderEdit {
    Move(NodeId, NodeId),
    Append(NodeId, String),
}
fn responsive_clone(desktop: NodeRef<'_>, mobile: NodeRef<'_>) -> Option<Vec<HeaderEdit>> {
    let wide = responsive_rows(desktop, true)?;
    let narrow = responsive_rows(mobile, false)?;
    if wide == narrow {
        return Some(Vec::new());
    }
    let (header, rows) = wide.split_first()?;
    let width = header.len();
    // Some matrices put a shared note immediately before the first record.
    let (note, rows) = match rows.split_first()? {
        (note, rest) if note.len() == 1 && !note[0].header => (Some(&note[0].text), rest),
        _ => (None, rows),
    };
    if width < 2 || rows.is_empty() || rows.len().checked_mul(width)? != narrow.len() {
        return None;
    }
    let targets = table_rows(desktop)?;
    let corner = header[0].text.is_empty();
    let mut moves = Vec::new();
    for (index, (row, pairs)) in rows.iter().zip(narrow.chunks_exact(width)).enumerate() {
        if row.len() != width {
            return None;
        }
        for (i, pair) in pairs.iter().enumerate() {
            let [key, value] = pair.as_slice() else {
                return None;
            };
            let missing = i == 0 && corner;
            if !key.header || value.header || row[i].header || !header[i].header {
                return None;
            }
            if index > 1 && key != &narrow[width + i][0] {
                return None;
            }
            let expected = if missing { &narrow[0][0] } else { &header[i] };
            if key != expected {
                // A repeated alternate label is still information. Carry it
                // into the wide heading only when all remaining records agree.
                if index == 0 || rows.len() < 3 || key.text.is_empty() || missing || note.is_none()
                {
                    return None;
                }
                if index == 1 {
                    let target = targets.rows[0].cells[i].node.id();
                    let suffix = key
                        .text
                        .strip_prefix(&expected.text)
                        .filter(|s| s.starts_with(" ("))
                        .map_or_else(|| format!(" / {}", key.text), str::to_owned);
                    moves.push(HeaderEdit::Append(target, suffix));
                }
            }
            if index == 0
                && i == 0
                && note.is_some_and(|text| {
                    value.text.strip_prefix(&row[i].text) == Some(text.as_str())
                })
            {
                continue;
            }
            // A desktop row label may include a second descriptive line.
            if value != &row[i]
                && !(missing
                    && !value.text.is_empty()
                    && row[i]
                        .text
                        .strip_prefix(&value.text)
                        .is_some_and(|s| s.starts_with('\n')))
            {
                return None;
            }
        }
    }
    if corner {
        let target = targets.rows[0].cells[0].node.id();
        let source = table_rows(mobile)?.rows[0].cells[0].node;
        moves.extend(source.children().map(|n| HeaderEdit::Move(target, n.id())));
    }
    Some(moves)
}

fn complementary(mobile: &Element, desktop: &Element) -> bool {
    !has_class_token(mobile, "hidden")
        && has_class_token(desktop, "hidden")
        && !super::dom::is_element_hidden_or_inert(desktop)
        && desktop
            .classes()
            .filter_map(|c| c.split_once(':'))
            .any(|(bp, display)| {
                matches!(bp, "xs" | "sm" | "md" | "lg" | "xl" | "2xl")
                    && matches!(
                        display,
                        "block"
                            | "table"
                            | "flex"
                            | "grid"
                            | "inline"
                            | "inline-block"
                            | "inline-flex"
                            | "contents"
                    )
                    && has_class_token(mobile, &format!("{bp}:hidden"))
            })
}

// A narrow comparison may show a single plan from a grouped matrix.
// Require the same named section, column and every label/value pair.
fn projected_column(
    rows: &[RawRow<'_>],
    column: usize,
    mobile: NodeRef<'_>,
    plan: &str,
) -> Option<()> {
    let mut rows = rows.iter();
    let heading = rows.next()?;
    if mobile
        .value()
        .as_element()?
        .attrs()
        .any(|(key, _)| !matches!(key, "id" | "class"))
        || mobile.elements().skip(1).any(|(_, e)| {
            e.attr("id").is_some()
                || e.attr("role").is_some()
                || e.attr("aria-controls").is_some()
                || e.attr("aria-label").is_some()
                || e.attr("title").is_some()
                || (e.name() == "svg" && e.attr("aria-hidden") != Some("true"))
                || !matches!(
                    e.name(),
                    "caption"
                        | "thead"
                        | "tbody"
                        | "tr"
                        | "th"
                        | "td"
                        | "span"
                        | "div"
                        | "p"
                        | "br"
                        | "svg"
                        | "path"
                        | "circle"
                        | "rect"
                )
        })
    {
        return None;
    }
    let narrow = table_rows(mobile)?;
    let caption = collapsed_node_text(narrow.caption_node?)?;
    if narrow.has_spans || narrow.rows.len() < 2 {
        return None;
    }
    if collapsed_node_text(heading.cells.first()?.node)? != caption {
        return None;
    }
    let (header, body) = narrow.rows.split_first()?;
    if !header.from_thead
        || !header.cells.iter().all(|c| {
            c.is_th
                && c.node
                    .value()
                    .as_element()
                    .is_some_and(super::dom::is_element_hidden_or_inert)
        })
    {
        return None;
    }
    for row in body {
        let [key, value] = row.cells.as_slice() else {
            return None;
        };
        let other = rows.next()?;
        let label = collapsed_node_text(key.node)?;
        let name = other.cells.first()?.node;
        if !key.is_th
            || value.is_th
            || !(collapsed_node_text(name).as_ref() == Some(&label)
                || name
                    .child_elements()
                    .any(|n| collapsed_node_text(n).as_ref() == Some(&label)))
        {
            return None;
        }
        let expected = collapsed_node_text(other.cells.get(column)?.node)?;
        let actual = collapsed_node_text(value.node)?;
        if actual != expected && !actual.eq_ignore_ascii_case(&format!("{expected} {plan}")) {
            return None;
        }
    }
    Some(())
}

// Index the wide table once, even with many narrow section tables.
fn projected_tables(wide: NodeRef<'_>, mobile: NodeRef<'_>, plan: &str) -> Vec<NodeId> {
    let Some(matrix) = table_rows(wide) else {
        return Vec::new();
    };
    let Some(column) = matrix.rows[0]
        .cells
        .iter()
        .position(|c| {
            c.node.elements().any(|(n, e)| {
                super::dom::is_heading_tag(e.name())
                    && collapsed_node_text(n).as_deref() == Some(plan)
            })
        })
        .filter(|&i| i != 0)
    else {
        return Vec::new();
    };
    let mut sections = HashMap::new();
    for (index, row) in matrix.rows.iter().enumerate() {
        if let Some(id) = row
            .cells
            .first()
            .and_then(|c| c.node.parent())
            .and_then(|n| n.value().as_element())
            .and_then(|e| e.attr("id"))
            .and_then(|s| s.strip_suffix("-desktop"))
        {
            sections.insert(id, index);
        }
    }
    mobile
        .child_elements()
        .filter_map(|table| {
            let el = table.value().as_element()?;
            if el.name() != "table" {
                return None;
            }
            let id = el.attr("id")?.strip_suffix("-mobile")?;
            let index = *sections.get(id)?;
            projected_column(&matrix.rows[index..], column, table, plan)?;
            Some(table.id())
        })
        .collect()
}

fn single_table(node: NodeRef<'_>) -> Option<NodeRef<'_>> {
    if node.value().as_element()?.name() == "table" {
        return Some(node);
    }
    if direct_text(node)
        || node
            .value()
            .as_element()?
            .attrs()
            .any(|(name, _)| name != "class")
    {
        return None;
    }
    let mut children = node.child_elements();
    let first = children.next()?;
    (children.next().is_none() && first.value().as_element()?.name() == "table").then_some(first)
}

#[derive(PartialEq)]
enum GridRun<'a> {
    Text(&'a str),
    Link(&'a str, String),
    EndItem,
    IconButton,
    Vector(&'a str),
    Attribute(&'a str, &'a str),
}

// Compare complete runs, including link destinations, in reading order.
// Never discard a mobile control, named anchor or rescued panel.
fn grid_runs<'a>(node: NodeRef<'a>, rescued: &HashSet<NodeId>) -> Option<Vec<GridRun<'a>>> {
    comparison_runs(node, rescued, false)
}

fn comparison_runs<'a>(
    node: NodeRef<'a>,
    rescued: &HashSet<NodeId>,
    projection: bool,
) -> Option<Vec<GridRun<'a>>> {
    let mut runs = Vec::new();
    let inline = |n: NodeRef<'_>| {
        n.value()
            .as_element()
            .is_some_and(|e| matches!(e.name(), "span" | "strong" | "em" | "b" | "a"))
    };
    let mut stack = vec![(node, false)];
    while let Some((n, exit)) = stack.pop() {
        let block = n.value().as_element().is_some_and(|e| {
            matches!(e.name(), "div" | "section" | "p" | "li" | "ul")
                || super::dom::is_heading_tag(e.name())
        });
        if block && !runs.is_empty() && !matches!(runs.last(), Some(GridRun::EndItem)) {
            runs.push(GridRun::EndItem);
        }
        if exit {
            continue;
        }
        if block {
            stack.push((n, true));
        }
        stack.extend(n.children().rev().map(|c| (c, false)));
        if rescued.contains(&n.id()) {
            return None;
        }
        match n.value() {
            Node::Text(t) if !t.trim().is_empty() => runs.push(GridRun::Text(t)),
            Node::Text(_)
                if n.prev_sibling().is_some_and(inline) && n.next_sibling().is_some_and(inline) =>
            {
                runs.push(GridRun::Text(" "))
            }
            Node::Element(e)
                if matches!(e.name(), "svg" | "rect" | "path")
                    && e.attrs().all(|(k, _)| {
                        matches!(
                            k,
                            "class"
                                | "x"
                                | "y"
                                | "width"
                                | "height"
                                | "fill"
                                | "xmlns"
                                | "viewBox"
                                | "stroke"
                                | "stroke-width"
                                | "d"
                        )
                    }) =>
            {
                // Compare vector markup verbatim, without assigning meaning to icons.
                runs.push(GridRun::Vector(e.name()));
                runs.extend(e.attrs().map(|(k, v)| GridRun::Attribute(k, v)));
            }
            Node::Element(e) => {
                // Only a corresponding, unlabelled SVG-only button may repeat
                // in a projected key. Keep named or stateful actions intact.
                if projection
                    && e.name() == "button"
                    && e.attr("type") == Some("button")
                    && e.attr("data-state") == Some("closed")
                    && e.attrs()
                        .all(|(k, _)| matches!(k, "class" | "type" | "data-state"))
                    && n.child_elements().count() == 1
                    && n.child_elements().next()?.value().as_element()?.name() == "svg"
                    && !direct_text(n)
                {
                    runs.push(GridRun::IconButton);
                    continue;
                }
                if super::dom::is_element_hidden_or_inert(e)
                    || !matches!(
                        e.name(),
                        "div"
                            | "section"
                            | "p"
                            | "span"
                            | "strong"
                            | "em"
                            | "b"
                            | "ul"
                            | "li"
                            | "a"
                            | "h1"
                            | "h2"
                            | "h3"
                            | "h4"
                            | "h5"
                            | "h6"
                    )
                    || e.attrs()
                        .any(|(k, _)| !matches!(k, "class" | "style" | "href" | "target" | "rel"))
                {
                    return None;
                }
                if e.name() == "a" {
                    runs.push(GridRun::Link(
                        e.attr("href")?,
                        collapsed_node_text(n).unwrap_or_default(),
                    ));
                }
            }
            _ => {}
        }
    }
    Some(runs)
}

fn grid_clone(wide: NodeRef<'_>, narrow: NodeRef<'_>, rescued: &HashSet<NodeId>) -> bool {
    let Some(mobile) = grid_runs(narrow, rescued).filter(|v| v.len() >= 2) else {
        return false;
    };
    let Some(desktop) = grid_runs(wide, rescued) else {
        return false;
    };
    if desktop.starts_with(&mobile)
        && mobile
            .iter()
            .filter(|run| matches!(run, GridRun::Text(_)))
            .count()
            >= 2
    {
        return true;
    }
    // A desktop grid may be row-major (names, descriptions, links)
    // while the mobile cards are column-major. Require every column to
    // agree, with no skipped or reordered values within a card.
    let mut wrapper = narrow;
    while let Some(child) = wrapper.child_elements().next() {
        if wrapper.child_elements().nth(1).is_some() {
            break;
        }
        wrapper = child;
    }
    let cards: Vec<_> = wrapper
        .child_elements()
        .filter_map(|n| grid_runs(n, rescued))
        .collect();
    if cards.len() < 2
        || cards.iter().any(|c| c.len() < 2)
        || !cards.iter().flatten().eq(mobile.iter())
    {
        return false;
    }
    let mut offsets = vec![0; cards.len()];
    let mut remaining = mobile.len();
    for (i, cell) in wide
        .child_elements()
        .filter_map(|n| grid_runs(n, rescued))
        .filter(|c| !c.is_empty())
        .enumerate()
    {
        let col = i % cards.len();
        if !cards[col][offsets[col]..].starts_with(&cell) {
            return false;
        }
        offsets[col] += cell.len();
        remaining -= cell.len();
        if col + 1 == cards.len() && remaining == 0 {
            return true;
        }
    }
    false
}

// Compare each named section of a mobile two-cell projection with the
// corresponding desktop grid. Keep selectors and interactive rows in place.
fn projected_grid_rows(
    wide: NodeRef<'_>,
    narrow: NodeRef<'_>,
    rescued: &HashSet<NodeId>,
    preserved: &mut HashSet<NodeId>,
) -> Vec<NodeId> {
    let section = |n: NodeRef<'_>| {
        let first = n.child_elements().next()?;
        let (heading, _) = first
            .elements()
            .find(|(_, e)| super::dom::is_heading_tag(e.name()))?;
        collapsed_node_text(heading)
    };
    // A single-select defaults to its first option. Never infer the plan
    // from values, which may be identical for several tiers.
    let selectors: Vec<_> = narrow
        .elements()
        .filter(|(_, e)| e.name() == "select")
        .collect();
    preserved.extend(selectors.iter().map(|(n, _)| n.id()));
    let &[(select, el)] = selectors.as_slice() else {
        return Vec::new();
    };
    if el.attr("multiple").is_some() {
        return Vec::new();
    }
    let options: Vec<_> = select
        .elements()
        .filter(|(_, e)| e.name() == "option")
        .collect();
    let mut selected = options.iter().filter(|(_, e)| e.attr("selected").is_some());
    let Some(&(option, _)) = selected
        .next()
        .or_else(|| options.iter().find(|(_, e)| e.attr("disabled").is_none()))
    else {
        return Vec::new();
    };
    if selected.next().is_some()
        || super::dom::is_element_hidden_or_inert(el)
        || option.child_elements().next().is_some()
    {
        return Vec::new();
    }
    let Some(plan) =
        super::dom::extract_bounded_visible_text(option, 256).filter(|p| p.len() < 256)
    else {
        return Vec::new();
    };
    let span = |n: NodeRef<'_>| {
        n.value()
            .as_element()?
            .classes()
            .find_map(|c| c.strip_prefix("col-span-")?.parse::<usize>().ok())
    };
    let mut headings = wide
        .child_elements()
        .take_while(|n| {
            section(*n).is_none() || n.child_elements().all(|c| c.child_elements().count() <= 1)
        })
        .filter_map(|n| {
            let cells: Vec<_> = n.child_elements().collect();
            let mut indices = cells
                .iter()
                .enumerate()
                .filter(|(_, c)| collapsed_node_text(**c).as_ref() == Some(&plan));
            let (index, _) = indices.next()?;
            let total_span = cells
                .iter()
                .try_fold(0usize, |sum, cell| sum.checked_add(span(*cell)?));
            Some((index, cells.len(), indices.next().is_some(), total_span, n))
        });
    let Some((index, count, false, total_span, header_row)) = headings.next() else {
        return Vec::new();
    };
    if headings.next().is_some() || count < 2 {
        return Vec::new();
    }
    let mut sections = HashMap::new();
    for block in wide.child_elements() {
        if let Some(label) = section(block) {
            let rows: Vec<_> = block.child_elements().skip(1).collect();

            let width = rows
                .iter()
                .map(|row| row.child_elements().count())
                .max()
                .unwrap_or_default();
            // Header rows sometimes include a leading feature-name cell.
            if width < 3 || (width != count && width != count + 1) {
                continue;
            }
            let col = index + width - count;
            if col == 0 {
                continue;
            }
            let projected = rows
                .iter()
                .map(|row| {
                    let cells: Vec<_> = row.child_elements().collect();
                    let value = if cells.len() == width {
                        cells[col]
                    } else if cells.len() == 2
                        && width == count + 1
                        && total_span.is_some()
                        && span(cells[1]) == total_span
                    {
                        cells[1]
                    } else {
                        return None;
                    };
                    let key = comparison_runs(cells[0], rescued, true)?;
                    let value = grid_runs(value, rescued)?;
                    (!key.is_empty() && !value.is_empty()).then_some((key, value))
                })
                .collect::<Option<Vec<_>>>();
            let header = block
                .child_elements()
                .next()
                .and_then(|n| grid_runs(n, rescued));
            sections
                .entry(label)
                .and_modify(|slot| *slot = None)
                .or_insert(header.zip(projected));
        }
    }
    let mut clones = Vec::new();
    for block in narrow
        .child_elements()
        .flat_map(|n| std::iter::once(n).chain(n.child_elements()))
    {
        let Some((header, desktop)) =
            section(block).and_then(|label| sections.get(&label)?.as_ref())
        else {
            continue;
        };
        let mut children = block.child_elements();
        if desktop.len() < 2
            || children.next().and_then(|n| grid_runs(n, rescued)).as_ref() != Some(header)
            || direct_text(block)
            || comparison_runs(block, rescued, true).is_none()
        {
            continue;
        }
        let mobile: Vec<_> = children.collect();
        if mobile.len() == desktop.len()
            && mobile.iter().zip(desktop).all(|(row, (key, value))| {
                let cells: Vec<_> = row.child_elements().collect();
                cells.len() == 2
                    && !direct_text(*row)
                    && comparison_runs(cells[0], rescued, true).as_ref() == Some(key)
                    && grid_runs(cells[1], rescued).as_ref() == Some(value)
            })
        {
            clones.push(block.id())
        }
    }
    // Only the picker and its associated label are redundant. Adjacent
    // calls to action, links and unrelated controls remain independent.
    let header_names: Vec<_> = header_row
        .child_elements()
        .filter_map(collapsed_node_text)
        .collect();
    let cloned: HashSet<_> = clones.iter().copied().collect();
    let labels: Vec<_> = narrow
        .elements()
        .filter(|(_, e)| {
            e.name() == "label" && e.attr("for").is_some() && e.attr("for") == el.attr("id")
        })
        .collect();
    if let [(label, _)] = labels.as_slice() {
        if !cloned.is_empty()
            && cloned.len() == sections.len()
            && header_names.len() == options.len()
            && header_names.len() >= 2
            && header_names.iter().collect::<HashSet<_>>().len() == options.len()
            && options
                .iter()
                .zip(header_names)
                .all(|((opt, _), name)| collapsed_node_text(*opt) == Some(name))
            && label.child_elements().next().is_none()
            && !rescued.contains(&label.id())
            && collapsed_node_text(*label).is_some_and(|s| {
                matches!(
                    s.to_ascii_lowercase().as_str(),
                    "select plan" | "choose plan" | "select a plan" | "choose a plan"
                )
            })
            && narrow
                .child_elements()
                .flat_map(|n| std::iter::once(n).chain(n.child_elements()))
                .filter(|n| section(*n).is_some() && n.child_elements().count() >= 2)
                .all(|n| cloned.contains(&n.id()))
        {
            preserved.remove(&select.id());
            clones.push(label.id());
        }
    }
    clones
}

pub(super) fn dedup_responsive_tables(
    doc: &mut super::html_tree::Html,
    rescued: &HashSet<NodeId>,
    selectors: &mut Vec<NodeId>,
) {
    let mut clones = Vec::new();
    let mut preserved = HashSet::new();
    for (mobile, el) in doc.elements() {
        if !el.classes().any(|c| c.ends_with(":hidden"))
            || rescued.contains(&mobile.id())
            || super::dom::is_element_hidden_or_inert(el)
        {
            continue;
        }
        for sibling in [
            mobile.prev_siblings().find(|n| n.value().is_element()),
            mobile.next_siblings().find(|n| n.value().is_element()),
        ]
        .into_iter()
        .flatten()
        {
            if sibling
                .value()
                .as_element()
                .is_none_or(super::dom::is_element_hidden_or_inert)
            {
                continue;
            }
            let Some(desktop) = std::iter::once(sibling)
                .chain(sibling.child_elements())
                .find(|n| n.value().as_element().is_some_and(|d| complementary(el, d)))
            else {
                continue;
            };
            let d = desktop.value().as_element().unwrap();
            if matches!(el.name(), "div" | "section") && matches!(d.name(), "div" | "section") {
                if grid_clone(desktop, mobile, rescued) {
                    clones.push((mobile.id(), Vec::new()));
                    break;
                }
                clones.extend(
                    projected_grid_rows(desktop, mobile, rescued, &mut preserved)
                        .into_iter()
                        .map(|id| (id, Vec::new())),
                );
            }
            if matches!(el.name(), "div" | "p" | "span")
                && d.name() == el.name()
                && el.attrs().all(|(key, _)| key == "class")
                && mobile.child_elements().next().is_none()
                && desktop.child_elements().next().is_none()
                && mobile.text().eq(desktop.text())
            {
                clones.push((mobile.id(), Vec::new()));
                break;
            }
            if let (Some(wide), Some(narrow)) = (single_table(desktop), single_table(mobile)) {
                if rescued.contains(&narrow.id()) {
                    continue;
                }
                if let Some(moves) = responsive_clone(wide, narrow) {
                    clones.push((narrow.id(), moves));
                    break;
                }
            } else if let Some(plan) = mobile
                .descendants()
                .find(|n| {
                    n.value()
                        .as_element()
                        .is_some_and(|e| super::dom::is_heading_tag(e.name()))
                })
                .and_then(collapsed_node_text)
            {
                let Some(wide) = desktop
                    .child_elements()
                    .find(|n| matches!(n.value(),Node::Element(e) if e.name()=="table"))
                else {
                    continue;
                };
                for id in projected_tables(wide, mobile, &plan) {
                    if !rescued.contains(&id) {
                        clones.push((id, Vec::new()));
                    }
                }
            }
        }
    }
    selectors.retain(|id| !preserved.contains(id));
    for (id, moves) in clones {
        for edit in moves {
            match edit {
                HeaderEdit::Move(parent, child) => {
                    doc.tree.get_mut(parent).unwrap().append_id(child)
                }
                HeaderEdit::Append(parent, text) => {
                    doc.tree
                        .get_mut(parent)
                        .unwrap()
                        .append(Node::Text(super::html_tree::Text { text }));
                }
            }
        }
        doc.tree.get_mut(id).unwrap().detach();
    }
}

struct RawCell<'a> {
    node: NodeRef<'a>,
    is_th: bool,
    is_scope_row: bool,
    colspan: usize,
    rowspan: usize,
}
struct RawRow<'a> {
    from_thead: bool,
    cells: Vec<RawCell<'a>>,
}

impl RawRow<'_> {
    fn column_header(&self) -> bool {
        (self.from_thead || self.cells.iter().all(|c| c.is_th))
            && !self.cells.iter().any(|c| c.is_scope_row)
    }
}

struct TableRows<'a> {
    rows: Vec<RawRow<'a>>,
    caption_node: Option<NodeRef<'a>>,
    has_any_th: bool,
    has_any_thead: bool,
    has_spans: bool,
}

fn direct_text(node: NodeRef<'_>) -> bool {
    node.children()
        .any(|n| matches!(n.value(),Node::Text(t) if !t.trim().is_empty()))
}

// Flatten only structural wrappers. Unexpected text, nested grids, and
// non-cell controls must fall back to ordinary rendering without data loss.
fn table_children(parent: NodeRef<'_>, aria: bool, cells: bool) -> Option<Vec<NodeRef<'_>>> {
    if !aria {
        return Some(parent.children().collect());
    }
    let mut result = Vec::new();
    let mut stack: Vec<_> = parent.children().rev().collect();
    while let Some(child) = stack.pop() {
        let Some(el) = child.value().as_element() else {
            continue;
        };
        if el.attr("aria-hidden") == Some("true") {
            continue;
        }
        // A short section label between comparison rows spans the grid.
        let section = !cells
            && el.name() == "div"
            && el.attr("role").is_none()
            && child
                .children()
                .any(|n| matches!(n.value(),Node::Element(e) if e.name()=="span"))
            && child
                .children()
                .filter_map(|n| n.value().as_element())
                .all(|e| matches!(e.name(), "span" | "a"))
            && is_short_grid_cell(child);
        if section
            || (cells && super::dom::is_table_cell(el))
            || (!cells && has_role_token(el, &["row"]))
        {
            result.push(child);
        } else if ((!cells && has_role_token(el, &["rowgroup"]))
            || (el.name() == "div"
                && (el.attr("role").is_none() || has_role_token(el, &["none", "presentation"]))))
            && !direct_text(child)
            && !super::dom::is_element_hidden_or_inert(el)
        {
            stack.extend(child.children().rev());
        } else {
            return None;
        }
    }
    Some(result)
}

fn table_rows<'a>(table: NodeRef<'a>) -> Option<TableRows<'a>> {
    let mut caption_node: Option<NodeRef<'a>> = None;
    let mut rows: Vec<RawRow<'a>> = Vec::new();
    let mut has_any_th = false;
    let mut has_any_thead = false;
    let mut has_spans = false;

    let aria = table.value().as_element()?.name() != "table";
    if aria && direct_text(table) {
        return None;
    }
    let mut invalid_row = false;
    let mut push_tr = |tr: NodeRef<'a>, from_thead: bool| {
        if aria
            && tr
                .value()
                .as_element()
                .is_some_and(|e| e.attr("role").is_none())
        {
            rows.push(RawRow {
                from_thead: false,
                cells: vec![RawCell {
                    node: tr,
                    is_th: false,
                    is_scope_row: false,
                    colspan: 1,
                    rowspan: 1,
                }],
            });
            return;
        }
        let mut cells = Vec::new();
        if aria
            && (direct_text(tr)
                || tr
                    .value()
                    .as_element()
                    .is_some_and(|e| e.attr("aria-colindex").is_some_and(|i| i.trim() != "1")))
        {
            invalid_row = true;
        }
        let Some(children) = table_children(tr, aria, true) else {
            invalid_row = true;
            return;
        };
        for cell in children {
            if let Node::Element(cel) = cell.value() {
                if matches!(cel.name(), "th" | "td") || (aria && super::dom::is_table_cell(cel)) {
                    if aria
                        && (cel.attr("aria-colspan").is_some()
                            || cel.attr("aria-rowspan").is_some()
                            || cel.attr("aria-colindex").is_some_and(|i| {
                                i.trim().parse::<usize>().ok() != Some(cells.len() + 1)
                            }))
                    {
                        invalid_row = true;
                    }
                    let is_th =
                        cel.name() == "th" || (aria && has_role_token(cel, &["columnheader"]));
                    let is_scope_row = cel.attr("scope").is_some_and(|s| {
                        matches!(s.trim().to_ascii_lowercase().as_str(), "row" | "rowgroup")
                    });
                    let colspan = parse_table_span_attr(cel, "colspan");
                    let rowspan = parse_table_span_attr(cel, "rowspan");
                    has_any_th |= is_th;
                    has_spans |= colspan > 1 || rowspan > 1;
                    cells.push(RawCell {
                        node: cell,
                        is_th,
                        is_scope_row,
                        colspan,
                        rowspan,
                    });
                } else if aria {
                    invalid_row = true;
                }
            }
        }
        if cells.is_empty() {
            invalid_row = true;
        } else {
            rows.push(RawRow { from_thead, cells });
        }
    };

    for child in table_children(table, aria, false)? {
        let Node::Element(el) = child.value() else {
            continue;
        };
        if aria {
            push_tr(child, false);
            continue;
        }
        match el.name() {
            "caption" if caption_node.is_none() => caption_node = Some(child),
            "thead" => {
                has_any_thead = true;
                for tr in child.children() {
                    if matches!(tr.value(), Node::Element(e) if e.name() == "tr") {
                        push_tr(tr, true);
                    }
                }
            }
            "tbody" | "tfoot" => {
                for tr in child.children() {
                    if matches!(tr.value(), Node::Element(e) if e.name() == "tr") {
                        push_tr(tr, false);
                    }
                }
            }
            "tr" => push_tr(child, false),
            _ => {}
        }
    }

    if rows.is_empty() {
        return None;
    }

    if aria {
        // Responsive comparison tables duplicate the header as a plan picker.
        if rows[0].cells.len() > 1
            && rows[0].cells.iter().any(|c| c.is_th)
            && rows.get(1).is_some_and(|row| {
                row.cells.len() == 1
                    && collapsed_node_text(row.cells[0].node).is_some_and(|label| {
                        rows[0]
                            .cells
                            .iter()
                            .any(|header| collapsed_node_text(header.node).as_ref() == Some(&label))
                    })
                    && row.cells[0].node.descendants().any(|n| {
                        n.value()
                            .as_element()
                            .is_some_and(|el| has_role_token(el, &["combobox"]))
                    })
            })
        {
            rows.remove(1);
        }
        let cols = rows[0].cells.len();
        if rows[0].cells.iter().skip(1).all(|c| c.is_th) {
            rows[0].from_thead = true;
        }
        for row in &mut rows {
            if row.cells.len() == 1
                && (row.cells[0]
                    .node
                    .value()
                    .as_element()?
                    .attr("role")
                    .is_none()
                    || row.cells[0].node.descendants().any(|n| {
                        n.value()
                            .as_element()
                            .is_some_and(|e| has_role_token(e, &["combobox"]))
                    }))
            {
                row.cells[0].colspan = cols;
            }
        }
        if invalid_row
            || rows.len() < 2
            || !(2..=12).contains(&cols)
            || has_spans
            || rows.iter().any(|row| {
                row.cells.iter().map(|c| c.colspan).sum::<usize>() != cols
                    || row.cells.iter().any(|cell| !is_short_grid_cell(cell.node))
            })
        {
            return None;
        }
        has_any_th = true;
    }
    Some(TableRows {
        rows,
        caption_node,
        has_any_th,
        has_any_thead,
        has_spans,
    })
}

/// Single-pass pre-prune scan for plan-comparison cells and TeX typesetter scripts.
///
/// The boolean flag is true when the document loads MathJax or KaTeX, whose auto-render pass
/// typesets raw TeX found between `$…$`, `$$…$$`, `\(…\)` and `\[…\]` in text nodes.
pub(super) fn scan_render_hints(doc: &super::html_tree::Html) -> (HashSet<NodeId>, bool) {
    let mut plan_ids: HashSet<&str> = HashSet::new();
    let mut tex_typesetter = false;
    let is_tex_named = |s: &str| {
        crate::contains_ascii_ci(s.as_bytes(), b"mathjax")
            || crate::contains_ascii_ci(s.as_bytes(), b"katex")
    };

    for (node, el) in doc.elements() {
        match el.name() {
            "label" => {
                if node.child_elements().next().is_none()
                    && collapsed_node_text(node).is_some_and(|s| {
                        s.split(|c: char| !c.is_alphabetic())
                            .any(|w| w.eq_ignore_ascii_case("plan"))
                    })
                {
                    if let Some(for_id) = el.attr("for") {
                        plan_ids.insert(for_id);
                    }
                }
            }
            "script"
                if !tex_typesetter
                    && (["src", "id", "type"]
                        .iter()
                        .any(|a| el.attr(a).is_some_and(is_tex_named))
                        || node.text().any(is_tex_named)) =>
            {
                tex_typesetter = true;
            }
            _ => {}
        }
    }

    let cells = if plan_ids.is_empty() {
        HashSet::new()
    } else {
        comparison_cells_for_plan_ids(doc, &plan_ids)
    };
    (cells, tex_typesetter)
}

// A responsive desktop matrix must have a header matching a plan picker.
// Inspect only direct rows and shallow header labels, even for nested grids.
fn comparison_cells_for_plan_ids(
    doc: &super::html_tree::Html,
    plan_ids: &HashSet<&str>,
) -> HashSet<NodeId> {
    let pickers: HashSet<Vec<String>> = doc
        .elements()
        .filter(|(_, e)| {
            e.name() == "select" && e.attr("id").is_some_and(|id| plan_ids.contains(id))
        })
        .map(|(n, _)| {
            n.child_elements()
                .filter(|c| {
                    c.value().as_element().unwrap().name() == "option"
                        && c.child_elements().next().is_none()
                })
                .filter_map(collapsed_node_text)
                .collect::<Vec<_>>()
        })
        .filter(|names| names.len() >= 2)
        .collect();
    let mut cells = HashSet::new();
    if pickers.is_empty() {
        return cells;
    }
    for (wide, _) in doc
        .elements()
        .filter(|(_, e)| has_class_token(e, "hidden") && e.classes().any(|c| c.ends_with(":grid")))
    {
        let mut width = None;
        for block in wide.child_elements() {
            if !has_class_token(block.value().as_element().unwrap(), "grid") {
                continue;
            }
            let Some(first) = block.child_elements().next() else {
                continue;
            };
            if !std::iter::once(first)
                .chain(first.child_elements())
                .any(|h| super::dom::is_heading_tag(h.value().as_element().unwrap().name()))
            {
                let names = block
                    .child_elements()
                    .map(|c| {
                        if c.child_elements()
                            .any(|n| n.child_elements().next().is_some())
                        {
                            return None;
                        }
                        collapsed_node_text(c)
                    })
                    .collect::<Option<Vec<_>>>();
                if let Some(names) = names.filter(|v| pickers.contains(v)) {
                    width = Some(names.len() + 1);
                }
                continue;
            }
            let Some(width) = width else { continue };
            let rows = block.child_elements().skip(1).filter(|row| {
                let e = row.value().as_element().unwrap();
                has_class_token(e, "grid")
                    && e.classes().any(|c| c.starts_with("grid-cols-"))
                    && row.child_elements().count() == width
            });
            cells.extend(
                rows.flat_map(|row| row.child_elements().skip(1))
                    .map(|n| n.id()),
            );
        }
    }
    cells
}

pub(super) fn register_cells(node: NodeRef<'_>, el: &Element, cells: &mut HashSet<NodeId>) {
    if super::dom::is_table_root(el) {
        if let Some(table) = table_rows(node) {
            cells.extend(
                table
                    .rows
                    .into_iter()
                    .flat_map(|row| row.cells.into_iter().map(|cell| cell.node.id())),
            );
        }
    } else if el.attr("data-grid").is_some() && el.attr("role").is_none() {
        if let Some(rows) = labelled_grid_rows(node) {
            cells.extend(rows.into_iter().flatten().map(|n| n.id()));
        }
    }
}

/// Queue a table's cells, then its caption. Returns false when it has no usable rows.
fn push_markdown_table<'a>(
    node: NodeRef<'a>,
    in_interactive: bool,
    work: &mut Vec<Step<'a>>,
) -> bool {
    let Some(table) = table_rows(node) else {
        return false;
    };
    let parts = table
        .rows
        .iter()
        .flat_map(|row| row.cells.iter().map(|cell| cell.node))
        .chain(table.caption_node)
        .map(Part::Children)
        .collect();
    push_composite(work, parts, in_interactive, CompositeKind::Table(table));
    true
}

/// Lay out a table from its cells' rendered text, in row order, then its caption's.
fn format_markdown_table(
    table: &TableRows<'_>,
    mut rendered: impl Iterator<Item = String>,
    hooks: PrunedHooks<'_>,
    opts: MarkdownRenderOptions<'_>,
) -> String {
    let TableRows {
        rows,
        caption_node,
        has_any_th,
        has_any_thead,
        has_spans,
    } = table;
    let (has_any_th, has_any_thead, has_spans) = (*has_any_th, *has_any_thead, *has_spans);
    let row0 = &rows[0];
    let row0_col_header = row0.column_header();
    let ragged = rows.iter().any(|r| r.cells.len() != row0.cells.len());
    let normalized_header_table =
        (has_any_th || has_any_thead) && (has_spans || !row0_col_header || ragged);

    let mut grid: Vec<Vec<(bool, String)>> = Vec::with_capacity(rows.len());
    let mut active_rowspans: Vec<usize> = Vec::new();
    let mut max_cols = 0usize;

    for (row_idx, raw_row) in rows.iter().enumerate() {
        let column_header = raw_row.column_header();
        let mut out_row: Vec<(bool, String)> = Vec::new();
        let mut col = 0usize;

        let flush_active =
            |col: &mut usize, active: &[usize], out_row: &mut Vec<(bool, String)>| {
                while *col < active.len() && active[*col] > row_idx {
                    out_row.push((false, String::new()));
                    *col += 1;
                }
            };

        flush_active(&mut col, &active_rowspans, &mut out_row);
        for cell in &raw_row.cells {
            flush_active(&mut col, &active_rowspans, &mut out_row);
            let cell_md = rendered.next().unwrap_or_default();
            let mut normalized_cell = normalize_table_cell_owned(cell_md);
            if normalized_cell.is_empty() {
                // A cell that shows only an icon reads as the icon's label.
                if let Some(label) = hooks.hints.cell_icon_labels.get(&cell.node.id()) {
                    let label = opts.sanitize_text(label);
                    normalized_cell = match escape_prose_keeping_tex(&label, false, false) {
                        Cow::Owned(s) => normalize_table_cell_owned(s),
                        Cow::Borrowed(s) => normalize_table_cell(s),
                    };
                }
            }
            let bold_row_hdr = cell.is_th && !column_header;
            for offset in 0..cell.colspan {
                let text = if offset == 0 {
                    std::mem::take(&mut normalized_cell)
                } else {
                    String::new()
                };
                if col >= active_rowspans.len() {
                    active_rowspans.resize(col + 1, 0);
                }
                if cell.rowspan > 1 {
                    active_rowspans[col] =
                        active_rowspans[col].max(row_idx.saturating_add(cell.rowspan));
                }
                out_row.push((bold_row_hdr && offset == 0, text));
                col += 1;
            }
        }
        flush_active(&mut col, &active_rowspans, &mut out_row);
        max_cols = max_cols.max(out_row.len());
        grid.push(out_row);
    }

    let mut out = String::from("\n\n");
    if caption_node.is_some() {
        let cap_md = rendered.next().unwrap_or_default();
        let cap_trimmed = trim_doc_ws(&cap_md);
        if !cap_trimmed.is_empty() {
            if normalized_header_table {
                out.push_str("**");
                out.push_str(cap_trimmed);
                out.push_str("**\n\n");
            } else {
                out.push_str(cap_trimmed);
                out.push_str(if opts.full { "\n" } else { "\n\n" });
            }
        }
    }

    let push_row = |out: &mut String, cells: &[(bool, String)], width: usize| {
        out.push('|');
        for c in 0..width {
            out.push(' ');
            if let Some((bold, text)) = cells.get(c) {
                if *bold && !text.is_empty() {
                    out.push_str("**");
                    out.push_str(text);
                    out.push_str("**");
                } else {
                    out.push_str(text);
                }
            }
            out.push_str(" |");
        }
        out.push('\n');
    };

    let push_sep = |out: &mut String| {
        out.push('|');
        for _ in 0..max_cols {
            out.push_str(" --- |");
        }
        out.push('\n');
    };

    let mut first = 0;
    if !opts.full {
        while first < rows.len()
            && rows[first].column_header()
            && grid[first].iter().all(|(_, s)| s.is_empty())
        {
            first += 1;
        }
    }
    // GFM requires a header even for pure data. Keep the first record in the body.
    if (opts.full && (has_any_th || has_any_thead) && !row0_col_header)
        || (!opts.full && rows.get(first).is_some_and(|row| !row.column_header()))
    {
        push_row(&mut out, &[], max_cols);
        push_sep(&mut out);
    }
    for (idx, row) in grid.iter().enumerate().skip(first) {
        let is_header = idx == first && rows[idx].column_header();
        let width = if is_header {
            max_cols
        } else {
            row.len().max(1)
        };
        push_row(&mut out, row, width);
        if is_header {
            push_sep(&mut out);
        }
    }

    out.push('\n');
    out
}

fn trim_doc_ws_in_place(s: &mut String) {
    let end = trim_end_doc_ws(s).len();
    s.truncate(end);
    let start = s.len() - trim_doc_ws(s).len();
    if start > 0 {
        s.drain(..start);
    }
}

fn normalize_table_cell_dirty(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut start = 0usize;
    for (idx, b) in raw.bytes().enumerate() {
        let replacement = match b {
            b'\n' => " ",
            b'\r' => "",
            b'|' => "&#124;",
            _ => continue,
        };
        if idx > start {
            out.push_str(&raw[start..idx]);
        }
        out.push_str(replacement);
        start = idx + 1;
    }
    if start < raw.len() {
        out.push_str(&raw[start..]);
    }
    trim_doc_ws_in_place(&mut out);
    out
}

fn normalize_table_cell_owned(mut raw: String) -> String {
    if raw.bytes().any(|b| matches!(b, b'\n' | b'\r' | b'|')) {
        return normalize_table_cell_dirty(&raw);
    }
    trim_doc_ws_in_place(&mut raw);
    raw
}

fn normalize_table_cell(raw: &str) -> String {
    if raw.bytes().any(|b| matches!(b, b'\n' | b'\r' | b'|')) {
        return normalize_table_cell_dirty(raw);
    }
    trim_doc_ws(raw).to_string()
}

fn push_inline_output(frames: &mut [Frame], s: &str) {
    if s.is_empty() {
        return;
    }
    let top = frames.last_mut().expect("active frame");
    top.flush_pending_block_break();
    append_normalized(&mut top.buf, s, top.is_pre);
    top.write_epoch += 1;
    top.trim_leading_spaces = false;
}

fn push_block_output(frames: &mut [Frame], s: &str) {
    if s.is_empty() {
        return;
    }
    let top = frames.last_mut().expect("active frame");
    top.flush_pending_block_break();
    trim_end_spaces(&mut top.buf);
    append_normalized(&mut top.buf, s, top.is_pre);
    top.write_epoch += 1;
    top.trim_leading_spaces = !top.is_pre;
}

fn in_heading(frames: &[Frame]) -> bool {
    frames
        .iter()
        .rev()
        .any(|frame| matches!(frame.kind, FrameKind::Heading(_)))
}

fn emit_text_node(
    text: &str,
    frames: &mut [Frame],
    keep_tex: bool,
    opts: MarkdownRenderOptions<'_>,
) {
    let text = opts.sanitize_text(text);
    let text = text.as_ref();
    if text.is_empty() {
        return;
    }
    let heading = text.as_bytes().first().is_some_and(u8::is_ascii_digit) && in_heading(frames);
    let frame = frames.last_mut().expect("active frame");
    if frame.is_pre {
        frame.flush_pending_block_break();
        frame.buf.push_str(text);
        frame.write_epoch += 1;
        return;
    }
    let last_ends_with_space = !frame.pending_block_break && frame.buf.ends_with(' ');
    let escaped = escape_prose_keeping_tex(text, heading, keep_tex);
    let compressed = compress_ascii_whitespace(&escaped);
    let to_add =
        if frame.trim_leading_spaces || (compressed.starts_with(' ') && last_ends_with_space) {
            compressed.trim_start_matches(' ')
        } else {
            compressed.as_ref()
        };
    if !to_add.is_empty() {
        frame.flush_pending_block_break();
        if frame.buf.ends_with(']') && !frame.buf.ends_with("\\]") && to_add.starts_with(['(', ':'])
        {
            frame.buf.push('\\');
        }
        frame.buf.push_str(to_add);
        frame.write_epoch += 1;
        frame.trim_leading_spaces = false;
    }
}

fn append_normalized(output: &mut String, content: &str, is_pre: bool) {
    if content.is_empty() {
        return;
    }
    if output.is_empty() {
        output.push_str(content);
        return;
    }

    let last_newlines = output.bytes().rev().take_while(|&b| b == b'\n').count();
    let content_newlines = content.bytes().take_while(|&b| b == b'\n').count();
    let total_newlines = last_newlines + content_newlines;

    let slice = if total_newlines > 2 {
        let to_remove = (total_newlines - 2).min(content_newlines);
        &content[to_remove..]
    } else {
        content
    };

    let slice = if !is_pre
        && last_newlines == 0
        && content_newlines == 0
        && output.ends_with(' ')
        && slice.starts_with(' ')
    {
        &slice[1..]
    } else {
        slice
    };

    output.push_str(slice);
}

/// Byte ranges of TeX math in one text node, delimiters included.
///
/// `\(…\)`, `\[…\]` and a run of two or more `$` closed by the same run are
/// taken as written. A single `$` opens math only when the next byte is not
/// whitespace, and the next `$` closes it only when it follows a
/// non-whitespace byte and is not followed by a digit or another `$`; this
/// keeps prices such as `$5 and $10` as prose.
fn tex_math_spans(text: &str) -> Vec<std::ops::Range<usize>> {
    let b = text.as_bytes();
    let (mut spans, mut i) = (Vec::new(), 0);
    let mut no_paren_close = false;
    let mut no_bracket_close = false;
    while i < b.len() {
        let close = match (b[i], b.get(i + 1)) {
            (b'\\', Some(b'(')) => {
                if no_paren_close {
                    i += 2;
                    continue;
                }
                "\\)"
            }
            (b'\\', Some(b'[')) => {
                if no_bracket_close {
                    i += 2;
                    continue;
                }
                "\\]"
            }
            (b'$', _) => &text[i..i + b[i..].iter().take_while(|c| **c == b'$').count()],
            (other, _) => {
                i += 1 + usize::from(other == b'\\');
                continue;
            }
        };
        let body = i + close.len();
        let inline_ok = |at: usize| {
            close != "$"
                || !(b[body].is_ascii_whitespace()
                    || b[at - 1].is_ascii_whitespace()
                    || matches!(b.get(at + 1), Some(b'0'..=b'9' | b'$')))
        };
        let end = text[body..].find(close).map(|at| body + at);
        if end.is_none() {
            if close == "\\)" {
                no_paren_close = true;
            } else if close == "\\]" {
                no_bracket_close = true;
            }
        }
        i = body;
        if let Some(at) = end.filter(|&at| at > body && inline_ok(at)) {
            i = at + close.len();
            spans.push(body - close.len()..i);
        }
    }
    spans
}

/// Escapes Markdown in prose and, when `keep_tex`, copies TeX math spans
/// verbatim so `\frac` and `x_i` reach the reader as the page wrote them.
fn escape_prose_keeping_tex(text: &str, heading: bool, keep_tex: bool) -> Cow<'_, str> {
    let mut spans = tex_math_spans(if keep_tex { text } else { "" });
    if spans.is_empty() {
        return escape_markdown_text(Cow::Borrowed(text), heading, true);
    }
    spans.push(text.len()..text.len());
    let (mut out, mut last) = (String::with_capacity(text.len() + 8), 0);
    for span in spans {
        let prose = Cow::Borrowed(&text[last..span.start]);
        out.push_str(&escape_markdown_text(prose, heading, last == 0));
        out.push_str(&text[span.clone()]);
        last = span.end;
    }
    Cow::Owned(out)
}

/// `line_start` is false for prose that continues after a math span, where a
/// leading `-`, `#` or digit cannot begin a Markdown block.
fn escape_markdown_text(text: Cow<'_, str>, heading: bool, line_start: bool) -> Cow<'_, str> {
    let src = text.as_ref();
    let Some(first) = src.chars().next() else {
        return text;
    };

    let need_leading = line_start && matches!(first, '=' | '~' | '>' | '-' | '+' | '#' | '0'..='9');
    let need_inline = src
        .bytes()
        .any(|b| matches!(b, b'\\' | b'*' | b'_' | b'`' | b'[' | b']'));

    let escaped: Cow<'_, str> = if !need_leading && !need_inline {
        text
    } else {
        let literal = literal_bracket_pairs(src);
        let mut lit_idx = 0usize;
        let mut out = String::with_capacity(src.len() + 8);
        for (at, ch) in src.char_indices() {
            match ch {
                '[' | ']' => {
                    while lit_idx < literal.len() && literal[lit_idx] < at {
                        lit_idx += 1;
                    }
                    if literal.get(lit_idx) == Some(&at) {
                        out.push(ch);
                        lit_idx += 1;
                    } else {
                        out.push('\\');
                        out.push(ch);
                    }
                }
                '\\' => out.push_str("\\\\"),
                '*' => out.push_str("\\*"),
                '_' => out.push_str("\\_"),
                '`' => out.push_str("\\`"),
                _ => out.push(ch),
            }
        }
        match first {
            _ if !line_start => {}
            '=' | '~' | '>' => out.insert(0, '\\'),
            '-' | '+' if out.as_bytes().get(1) == Some(&b' ') => out.insert(0, '\\'),
            '#' if is_markdown_atx_prefix(&out) => out.insert(0, '\\'),
            '0'..='9' if !heading => {
                if let Some(dot_idx) = ordered_item_dot_index(&out) {
                    out.replace_range(dot_idx..=dot_idx, "\\.");
                }
            }
            _ => {}
        }
        Cow::Owned(out)
    };

    escape_html_like_tags(escaped)
}

/// Byte offsets of `[`…`]` pairs a CommonMark reader leaves as literal text: an
/// innermost pair that is not followed by `(` or `:` (inline link, reference
/// definition) and whose content is not a footnote, alert or task-box marker.
fn literal_bracket_pairs(src: &str) -> Vec<usize> {
    let (bytes, mut literal, mut open) = (src.as_bytes(), Vec::new(), None);
    for (at, byte) in bytes.iter().enumerate() {
        match (byte, open) {
            (b'[', _) => open = Some(at),
            (b']', Some(start)) => {
                let inner = &src[start + 1..at];
                if !matches!(bytes.get(at + 1), Some(b'(' | b':'))
                    && !inner.starts_with(['^', '!'])
                    && !matches!(inner, "" | " " | "x" | "X")
                {
                    literal.extend([start, at]);
                }
                open = None;
            }
            _ => {}
        }
    }
    literal
}

fn escape_html_like_tags(text: Cow<'_, str>) -> Cow<'_, str> {
    let src = text.as_ref();
    if !src.contains('<') {
        return text;
    }
    let mut out = String::with_capacity(src.len() + 4);
    let mut modified = false;
    let mut last = 0usize;
    for (idx, ch) in src.char_indices() {
        if ch != '<' {
            continue;
        }
        if is_html_like_start(&src[idx..]) {
            out.push_str(&src[last..idx]);
            out.push_str("\\<");
            last = idx + 1;
            modified = true;
        }
    }
    if !modified {
        return text;
    }
    out.push_str(&src[last..]);
    Cow::Owned(out)
}

fn is_html_like_start(fragment: &str) -> bool {
    let mut chars = fragment.chars();
    if chars.next() != Some('<') {
        return false;
    }
    match chars.next() {
        Some('!') => {
            let rest = chars.as_str();
            !(rest.starts_with("[CDATA[") || rest.starts_with("\\[CDATA\\["))
        }
        Some('?') => true,
        Some('/') => chars.next().is_some_and(|c| c.is_ascii_alphabetic()),
        Some(c) if c.is_ascii_alphabetic() => true,
        _ => false,
    }
}

fn is_markdown_atx_prefix(s: &str) -> bool {
    let hashes = s.bytes().take_while(|&b| b == b'#').count();
    hashes > 0 && s.as_bytes().get(hashes) == Some(&b' ')
}

fn ordered_item_dot_index(s: &str) -> Option<usize> {
    let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0
        && s.as_bytes().get(digits) == Some(&b'.')
        && s.as_bytes().get(digits + 1) == Some(&b' ')
    {
        Some(digits)
    } else {
        None
    }
}

fn compress_ascii_whitespace(input: &str) -> Cow<'_, str> {
    if input.is_empty() {
        return Cow::Borrowed(input);
    }
    let mut out: Option<String> = None;
    let mut in_ws = false;

    for (idx, ch) in input.char_indices() {
        if ch.is_ascii_whitespace() {
            if in_ws {
                if out.is_none() {
                    let mut s = String::with_capacity(input.len());
                    s.push_str(&input[..idx]);
                    out = Some(s);
                }
            } else {
                in_ws = true;
                if ch == ' ' {
                    if let Some(s) = &mut out {
                        s.push(' ');
                    }
                } else {
                    let s = out.get_or_insert_with(|| {
                        let mut s = String::with_capacity(input.len());
                        s.push_str(&input[..idx]);
                        s
                    });
                    s.push(' ');
                }
            }
        } else {
            in_ws = false;
            if let Some(s) = &mut out {
                s.push(ch);
            }
        }
    }

    match out {
        Some(s) => Cow::Owned(s),
        None => Cow::Borrowed(input),
    }
}

fn is_doc_ws(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\u{000C}')
}

fn trim_doc_ws(s: &str) -> &str {
    s.trim_matches(is_doc_ws)
}

fn trim_start_doc_ws(s: &str) -> &str {
    s.trim_start_matches(is_doc_ws)
}

fn trim_end_doc_ws(s: &str) -> &str {
    s.trim_end_matches(is_doc_ws)
}

use super::dom::trim_trailing_spaces as trim_end_spaces;

fn is_block_element(tag: &str) -> bool {
    const BLOCK_ELEMENTS: &[&str] = &[
        "address",
        "article",
        "aside",
        "base",
        "basefont",
        "blockquote",
        "body",
        "caption",
        "center",
        "col",
        "colgroup",
        "dd",
        "details",
        "dialog",
        "dir",
        "div",
        "dl",
        "dt",
        "fieldset",
        "figcaption",
        "figure",
        "footer",
        "form",
        "frame",
        "frameset",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "head",
        "header",
        "hr",
        "html",
        "iframe",
        "legend",
        "li",
        "link",
        "main",
        "menu",
        "menuitem",
        "nav",
        "noframes",
        "ol",
        "optgroup",
        "option",
        "p",
        "param",
        "pre",
        "script",
        "search",
        "section",
        "style",
        "summary",
        "table",
        "tbody",
        "td",
        "textarea",
        "tfoot",
        "th",
        "thead",
        "title",
        "tr",
        "track",
        "ul",
    ];
    BLOCK_ELEMENTS.binary_search(&tag).is_ok()
}

#[cfg(test)]
mod tests {
    use super::super::{extract_document, ExtractOptions, OutputFormat};
    use url::Url;

    /// Every shape that once rendered by native recursion, on a stack too small for that.
    #[test]
    fn deeply_nested_markup_renders_on_a_small_stack() {
        const DEPTH: usize = 600;
        let note = "<span class=ltx_note><span class=ltx_note_mark>1</span>\
                    <span class=ltx_note_content>word ";
        let shapes = [
            ("layout table", "<table><tr><td>word ".repeat(DEPTH)),
            ("header table", "<table><tr><th>word ".repeat(DEPTH)),
            ("two columns", "<table><tr><td>a<td>word ".repeat(DEPTH)),
            (
                "table footer",
                "<table><tr><td>word</td></tr><tfoot><tr><td>".repeat(DEPTH),
            ),
            (
                "comment rows",
                "<table class=comment-tree><tr class=comtr><td class=ind indent=1><td>word "
                    .repeat(DEPTH),
            ),
            ("note", format!("<p>{}", note.repeat(DEPTH))),
            (
                "elements in a cell",
                format!("<table><tr><td>{}word", "<div>".repeat(4 * DEPTH)),
            ),
            (
                "formula in a cell",
                format!(
                    "<table><tr><td>{}<math><annotation encoding='application/x-tex'>word\
                     </annotation></math>",
                    "<span>".repeat(4 * DEPTH)
                ),
            ),
        ];
        for (name, html) in shapes {
            for format in [OutputFormat::Markdown, OutputFormat::Text] {
                let html = html.clone();
                let content = std::thread::Builder::new()
                    .stack_size(256 * 1024)
                    .spawn(move || {
                        let base = Url::parse("https://example.org/nested").unwrap();
                        let options = ExtractOptions {
                            format,
                            ..Default::default()
                        };
                        extract_document(&html, &base, Some("text/html"), &options)
                            .expect("extract nested markup")
                            .content
                    })
                    .unwrap()
                    .join()
                    .unwrap();
                assert!(content.contains("word"), "{name} lost its text");
            }
        }
    }

    #[test]
    fn wrappers_nested_through_cells_do_not_multiply_output() {
        let base = Url::parse("https://example.org/nested").unwrap();
        for unit in [
            "<blockquote>x<table><tr><td>y<td>z ",
            "<table><tr><td>1<td><code>x ",
            "<ul><li>x<table><tr><td>y<td>z ",
        ] {
            let size = |depth: usize| {
                let html = unit.repeat(depth);
                extract_document(&html, &base, Some("text/html"), &ExtractOptions::default())
                    .expect("extract nested wrappers")
                    .content
                    .len()
            };
            let (small, large) = (size(200), size(800));
            assert!(large < 5 * small, "{unit}: {small} bytes grew to {large}");
        }
    }

    #[test]
    fn rendered_links_preserve_signed_outer_redirect_and_signed_unwrapped_destination() {
        let base = Url::parse("https://docs.example.org/downloads").unwrap();
        let html = concat!(
            "<!doctype html><html><head><title>Downloads</title></head><body><main>",
            "<h1>Downloads</h1>",
            "<p><a href=\"https://files.example/link?url=https%3A%2F%2Fdest.example%2Fa&amp;utm_source=x&amp;X-Amz-Signature=demo\">Signed Outer</a></p>",
            "<p><a href=\"https://duckduckgo.com/l/?uddg=https%3A%2F%2Fs3.example.com%2Fobj%3Futm_source%3Dmail%26X-Amz-Signature%3Da%252Bb%253Dc&amp;rut=1\">Signed Target</a></p>",
            "</main></body></html>"
        );
        let doc = extract_document(html, &base, Some("text/html"), &ExtractOptions::default())
            .expect("extract downloads");
        assert!(
            doc.content.contains(
                "[Signed Outer](https://files.example/link?url=https%3A%2F%2Fdest.example%2Fa&utm_source=x&X-Amz-Signature=demo)"
            ),
            "signed outer redirect-shaped URL must remain intact:\n{}",
            doc.content
        );
        assert!(
            doc.content.contains(
                "[Signed Target](https://s3.example.com/obj?utm_source=mail&X-Amz-Signature=a%2Bb%3Dc)"
            ),
            "signed unwrapped destination URL must keep exact query including utm_source:\n{}",
            doc.content
        );
    }

    #[test]
    fn large_transcript_paragraph_with_literal_brackets_escapes_in_linear_time() {
        let base = Url::parse("https://transcript.example.org/episode").unwrap();
        let mut body = String::with_capacity(140_000);
        for i in 0..6_000usize {
            let mm = i / 60;
            let ss = i % 60;
            if i > 0 {
                body.push(' ');
            }
            body.push_str(&format!("[{mm:02}:{ss:02}] line {i}"));
        }
        let html = format!("<!doctype html><html><body><main><p>{body}</p></main></body></html>");

        let started = std::time::Instant::now();
        let doc = extract_document(&html, &base, Some("text/html"), &ExtractOptions::default())
            .expect("extract transcript");
        let elapsed = started.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "expected linear-time escaping for 6,000 bracketed transcript segments, took {elapsed:?}"
        );
        assert!(doc.content.contains("[00:00] line 0"));
        assert!(doc.content.contains("[99:59] line 5999"));
        assert!(!doc.content.contains("\\[00:00\\]"));
    }

    #[test]
    fn aria_table_roles_handle_padded_and_mixed_case_tokens_consistently() {
        let base = Url::parse("https://docs.example.org/pricing").unwrap();
        let html = concat!(
            "<!doctype html><html><body><main>",
            "<div role=\" table \">",
            "<div role=\" rowgroup \">",
            "<div role=\" row \">",
            "<div role=\" columnheader \">Col</div>",
            "<div role=\" COLUMNHEADER \">Plan</div>",
            "</div>",
            "<div role=\" row \">",
            "<div role=\" cell \"><button role=\" combobox \">Plan</button></div>",
            "</div>",
            "</div>",
            "<div role=\" presentation \">",
            "<div role=\" row \">",
            "<div role=\" cell \">Sync</div>",
            "<div role=\" cell \">Included</div>",
            "</div>",
            "</div>",
            "</div>",
            "</main></body></html>"
        );
        let doc = extract_document(html, &base, Some("text/html"), &ExtractOptions::default())
            .expect("extract padded aria table");
        assert!(
            doc.content
                .contains("| Col | Plan |\n| --- | --- |\n| Sync | Included |"),
            "padded ARIA roles must produce a standard header-backed pipe table and drop duplicate combobox picker:\n{}",
            doc.content
        );
    }

    #[test]
    fn sparse_html_table_scales_linearly_without_trailing_empty_cell_padding() {
        let base = Url::parse("https://docs.example.org/sparse").unwrap();
        let render_sparse = |n: usize| -> String {
            let mut html = String::from("<!doctype html><html><body><main><table><tr>");
            for i in 0..n {
                html.push_str(&format!("<th>col{i}</th>"));
            }
            html.push_str("</tr>");
            for i in 0..n {
                html.push_str(&format!("<tr><td>item{i}</td></tr>"));
            }
            html.push_str("</table></main></body></html>");
            extract_document(&html, &base, Some("text/html"), &ExtractOptions::default())
                .expect("extract sparse table")
                .content
        };

        let out_128 = render_sparse(128);
        let out_256 = render_sparse(256);

        assert!(
            out_256.len() < 25_000,
            "sparse 256-col table expanded unexpectedly to {} bytes",
            out_256.len()
        );
        // Doubling N should scale roughly linearly (~2x), nowhere near quadratic (~4x).
        assert!(
            out_256.len() < out_128.len() * 3,
            "expected linear scaling: len(128)={}, len(256)={}",
            out_128.len(),
            out_256.len()
        );
        assert!(out_256.contains("| item0 |\n"));
        assert!(out_256.contains("| item255 |"));
        assert!(out_256.contains("| col0 | col1 |"));
    }

    #[test]
    fn round9_inline_code_with_mixed_backtick_runs_uses_longer_delimiter() {
        let base = Url::parse("https://docs.example.org/code").unwrap();
        let html = "<!doctype html><html><body><main><p>Try <code>x=`one`; y=``; callbacks[i](payload);</code>.</p></main></body></html>";

        let md = extract_document(html, &base, Some("text/html"), &ExtractOptions::default())
            .expect("extract markdown");
        assert!(
            md.content
                .contains("```x=`one`; y=``; callbacks[i](payload);```"),
            "inline code containing both single and double backticks must use triple backticks:\n{}",
            md.content
        );

        for format in [
            crate::extract::OutputFormat::Markdown,
            crate::extract::OutputFormat::Text,
        ] {
            let found = extract_document(
                html,
                &base,
                Some("text/html"),
                &ExtractOptions {
                    format,
                    find: Some("payload".into()),
                    ..Default::default()
                },
            )
            .expect("find payload");
            let fr = found.find_result.as_ref().unwrap();
            assert_eq!(fr.total_matches, 1, "format={format:?} {found:?}");
            assert!(!fr.certified_absent, "format={format:?} {fr:?}");
        }
    }

    #[test]
    fn round10_inline_code_normalizes_br_and_newlines_without_fake_headings_or_fences() {
        let base = Url::parse("https://docs.example.org/setup").unwrap();

        // 1. `<br>` inside inline `<code>` before `# start the service` must not emit a fake heading.
        let html_heading = "<!doctype html><html><body><main>\
            <p><code>sudo apt update<br>sudo apt install nginx<br># start the service<br>sudo systemctl start nginx</code></p>\
            <h2>Configure</h2><p>Edit nginx.conf.</p>\
            </main></body></html>";
        let outline = extract_document(
            html_heading,
            &base,
            Some("text/html"),
            &ExtractOptions {
                outline: true,
                ..Default::default()
            },
        )
        .expect("extract outline");
        assert!(
            !outline.content.contains("start the service"),
            "inline <code><br># ...</code> must not create a fake outline heading:\n{}",
            outline.content
        );
        assert!(
            outline.content.contains("Configure"),
            "real <h2>Configure</h2> must survive in outline:\n{}",
            outline.content
        );

        // 2. `<br>` + triple backticks inside inline `<code>` must stay single-line and never emit an unclosed fence.
        let html_fence = "<!doctype html><html><body><main>\
            <p><code>#!/bin/bash<br>```<br>echo done</code></p>\
            <h2>Next</h2><p>Continue setup.</p>\
            </main></body></html>";
        let md_fence = extract_document(
            html_fence,
            &base,
            Some("text/html"),
            &ExtractOptions::default(),
        )
        .expect("extract fence html");
        assert!(
            md_fence
                .content
                .contains("````#!/bin/bash ``` echo done````"),
            "expected single-line 4-backtick inline code:\n{}",
            md_fence.content
        );
        assert!(
            md_fence.content.contains("## Next"),
            "following heading must survive:\n{}",
            md_fence.content
        );
        let fence_outline = extract_document(
            html_fence,
            &base,
            Some("text/html"),
            &ExtractOptions {
                outline: true,
                ..Default::default()
            },
        )
        .expect("extract fence outline");
        assert!(
            fence_outline.content.contains("Next"),
            "real <h2>Next</h2> must not be swallowed by an unclosed fence:\n{}",
            fence_outline.content
        );

        // 3. Multiline literal newline inside HTML `<code>` preserves both `payload` occurrences
        //    in Markdown, Text, and re-extraction under `--no-links`.
        let html_multi = "<!doctype html><html><body><main>\
            <p>Use <code>callbacks[i](payload)\n and handlers[j](payload)</code> now.</p>\
            </main></body></html>";
        for format in [
            crate::extract::OutputFormat::Markdown,
            crate::extract::OutputFormat::Text,
        ] {
            let found = extract_document(
                html_multi,
                &base,
                Some("text/html"),
                &ExtractOptions {
                    format,
                    find: Some("payload".into()),
                    ..Default::default()
                },
            )
            .expect("find payload");
            let fr = found.find_result.as_ref().unwrap();
            assert_eq!(fr.total_matches, 2, "format={format:?} {found:?}");
            assert!(!fr.certified_absent, "format={format:?} {fr:?}");
        }
        let md_multi = extract_document(
            html_multi,
            &base,
            Some("text/html"),
            &ExtractOptions::default(),
        )
        .expect("extract markdown");
        let reextracted = extract_document(
            &md_multi.content,
            &base,
            Some("text/markdown"),
            &ExtractOptions {
                include_links: false,
                ..Default::default()
            },
        )
        .expect("reextract --no-links");
        assert!(
            reextracted.content.contains("callbacks[i](payload)")
                && reextracted.content.contains("handlers[j](payload)"),
            "re-extracting with --no-links must preserve both code calls:\n{}",
            reextracted.content
        );
    }

    #[test]
    fn round10_short_row_does_not_freeze_trailing_column_rowspan_expiration() {
        let base = Url::parse("https://docs.example.org/table").unwrap();
        let html = "<!doctype html><html><body><main><table>\
            <thead><tr><th>Item</th><th>Owner</th><th>Status</th></tr></thead>\
            <tbody>\
              <tr><td>A</td><td>Alice</td><td rowspan=\"2\">Pending</td></tr>\
              <tr><td>B</td></tr>\
              <tr><td>C</td><td>Chris</td><td>Due</td></tr>\
            </tbody></table></main></body></html>";

        let doc = extract_document(html, &base, Some("text/html"), &ExtractOptions::default())
            .expect("extract table");
        assert!(
            doc.content.contains("| C | Chris | Due |"),
            "row 3 must stay aligned under Status without shifting into a 4th column:\n{}",
            doc.content
        );
        assert!(
            !doc.content.contains("| C | Chris |  | Due |"),
            "expired rowspan must not leave a phantom empty column:\n{}",
            doc.content
        );
    }

    #[test]
    fn normalize_table_cell_owned_reuses_clean_buffer_and_matches_dirty_rules() {
        use super::{normalize_table_cell, normalize_table_cell_owned};
        let clean = String::from("plain cell");
        let clean_ptr = clean.as_ptr();
        let out = normalize_table_cell_owned(clean);
        assert_eq!(out, "plain cell");
        assert_eq!(out.as_ptr(), clean_ptr);

        assert_eq!(
            normalize_table_cell_owned(String::from("  padded\u{00a0}value  ")),
            normalize_table_cell("  padded\u{00a0}value  ")
        );
        assert_eq!(
            normalize_table_cell_owned(String::from(" a\r\nb|c\n ")),
            "a b&#124;c"
        );
        assert_eq!(normalize_table_cell(" a\r\nb|c\n "), "a b&#124;c");
    }
}
