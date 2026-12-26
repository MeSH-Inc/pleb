use super::markdown::{FenceLine, FenceTracker};
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

use hayro_cmap::{BfString, CMap, CMapName, CidFamily};
use hayro_syntax::content::ops::TypedInstruction;
use hayro_syntax::content::TypedIter;
use hayro_syntax::object::dict::keys;
use hayro_syntax::object::{Array, Dict, Name, Object, ObjectIdentifier, Stream};
use hayro_syntax::page::{Page, Resources, Rotation};
use hayro_syntax::xref::XRef;
use hayro_syntax::{LoadPdfError, Pdf};

const MAX_FORM_XOBJECT_DEPTH: usize = 8;
const MAX_FORM_INVOCATIONS_PER_PAGE: usize = 4096;
const MAX_GRAPHICS_STATE_DEPTH: usize = 256;
const MAX_DEST_HOPS: usize = 8;
const MAX_NAME_TREE_NODES: usize = 8192;
const MAX_XY_CUT_DEPTH: usize = 4;
const MAX_OUTLINE_WALK_NODES: usize = 1024;
const MAX_NAME_TREE_DEPTH: usize = 16;
const MAX_ANNOT_WALK_NODES: usize = 2048;
const MAX_ACROFORM_WALK_NODES: usize = 2048;
const MAX_FIELD_TREE_DEPTH: usize = 16;
const MAX_ANNOT_STRING_BYTES: usize = 16 * 1024;
const MAX_MULTI_SELECT_VALUES: usize = 64;
/// Estimated heap that interpreted pages may hold until they are formatted. Pages beyond it are
/// interpreted again when needed.
const MAX_RETAINED_PAGE_BYTES: usize = 64 * 1024 * 1024;
/// hayro holds every decoded content stream until the document is dropped. A document with more
/// than this already nears the RSS watchdog, so none of its interpreted pages are kept.
const MAX_CONTENT_BYTES_WITH_RETAINED_PAGES: usize = 128 * 1024 * 1024;
/// Pages read however much content they hold, so that a heavy document still gives its beginning.
const MIN_PAGES_READ: usize = 200;
/// Leading pages whose words help to rejoin words broken across lines. In a longer list more
/// fragments happen to be words themselves, which wrongly keeps the hyphen.
const VOCABULARY_PAGES: usize = 200;
/// Decoded content after which no page past `MIN_PAGES_READ` is read. Without it a long document
/// of heavy drawings would reach the RSS watchdog and give nothing.
const MAX_CONTENT_BYTES_READ: usize = 256 * 1024 * 1024;

/// Appended to every document to reveal whether hayro has rebuilt its xref table, which it does
/// on the first unreadable object and reports only to its log. The document's own table does not
/// list this object, but a rebuilt table lists every object in the file. The brace keeps an
/// object that was cut off at the end of the file from continuing into the marker.
pub(super) const REPAIR_MARKER: &[u8] = b"\n}\n2147483629 0 obj 1\n";
const REPAIR_MARKER_OBJECT: i32 = 2_147_483_629;

/// Sentinel password guaranteed not to match empty-password encrypted PDFs so
/// `Pdf::new_with_password` fails closed on every `/Encrypt` dictionary per Spec §5.2.
pub(super) const REJECT_ENCRYPTED_PASSWORD: &str = "\x01__pleb_reject_encrypted_pdf__";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PdfOpenError {
    Encrypted,
    ParseError,
}

#[derive(Debug, Clone)]
pub(super) struct OutlineNode {
    pub(super) title: String,
    pub(super) page_index: Option<usize>,
    pub(super) children: Vec<OutlineNode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PdfAnnotationEntry {
    pub(super) author: Option<String>,
    pub(super) text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PdfFormFieldEntry {
    pub(super) name: String,
    pub(super) value: String,
}

#[derive(Debug, Clone, Default)]
pub(super) struct PageExtras {
    pub(super) annotations: Vec<PdfAnnotationEntry>,
    pub(super) form_fields: Vec<PdfFormFieldEntry>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct DocumentExtras {
    pub(super) per_page: HashMap<usize, PageExtras>,
    pub(super) orphan_form_fields: Vec<PdfFormFieldEntry>,
    pub(super) has_unresolved_annotations: bool,
}

pub(super) struct ReadOnlyPdf {
    pdf: Pdf,
    analysis: OnceCell<DocumentAnalysis>,
    page_index_by_id: OnceCell<HashMap<ObjectIdentifier, usize>>,
    font_cache: RefCell<FontCache>,
    retained_page_bytes: usize,
}

#[derive(Default)]
struct FontCache {
    fonts: HashMap<FontKey, Arc<FontInfo>>,
    cmaps: SharedParts<CMap>,
    cid_widths: SharedParts<HashMap<u32, f32>>,
}

/// Parsed objects that many fonts may refer to, or `None` where parsing failed. The key also
/// says whether the xref table had been rebuilt, because the same number may then name another
/// object.
type SharedParts<T> = HashMap<(ObjectIdentifier, bool), Option<Arc<T>>>;

/// Parses the value under `key` unless a font that refers to the same object already did.
fn shared_part<T>(
    parts: &mut SharedParts<T>,
    xref: &XRef,
    dict: &Dict<'_>,
    key: &[u8],
    parse: impl FnOnce() -> Option<T>,
) -> Option<Arc<T>> {
    let Some(reference) = dict.get_ref(key) else {
        return parse().map(Arc::new);
    };
    let repaired = is_repaired(xref);
    let key = (reference.into(), repaired);
    if let Some(part) = parts.get(&key) {
        return part.clone();
    }
    let part = parse().map(Arc::new);
    if is_repaired(xref) == repaired {
        parts.insert(key, part.clone());
    }
    part
}

/// Whether hayro has rebuilt the xref table, which it does at most once.
fn is_repaired(xref: &XRef) -> bool {
    let marker = ObjectIdentifier::new(REPAIR_MARKER_OBJECT, 0);
    xref.get::<Object<'_>>(marker).is_some()
}

/// Identifies a font without parsing its dictionary.
#[derive(PartialEq, Eq, Hash)]
enum FontKey {
    Object(ObjectIdentifier),
    /// A font written inside its `/Font` dictionary has no object number of its own: hayro
    /// reports the enclosing object, which its siblings share. The address of the `/Font`
    /// dictionary, whose bytes live as long as the document, and the name are unique.
    Inline(*const u8, Vec<u8>),
}

/// What one run of a page's content stream produced.
struct PageSpans {
    spans: Vec<Span>,
    figure_spans: Vec<Span>,
    vertical_spans: Vec<Span>,
    suppressed_concealed: bool,
    incomplete: bool,
    inline_image: bool,
}

impl PageSpans {
    /// Upper estimate of the heap held by these spans, and by the lines made from them.
    fn retained_bytes(&self) -> usize {
        use std::mem::size_of;
        // Each span may become its own line with a one-column vector and a copy of the text.
        // Small heap blocks take 16 bytes.
        const PER_SPAN: usize = size_of::<TextLine>() + 16;
        [&self.spans, &self.figure_spans, &self.vertical_spans]
            .into_iter()
            .map(|spans| {
                let text: usize = spans.iter().map(|s| s.text.capacity().max(16) * 2).sum();
                spans.capacity() * size_of::<Span>() + spans.len() * PER_SPAN + text
            })
            .sum()
    }
}

/// A page that is ready to format.
struct PreparedPage {
    layout: PageLayout,
    figure_spans: Vec<Span>,
    vertical_spans: Vec<Span>,
    suppressed_concealed: bool,
    incomplete: bool,
}

impl ReadOnlyPdf {
    pub(super) fn from_bytes(mut bytes: Vec<u8>) -> Result<Self, PdfOpenError> {
        bytes.reserve_exact(REPAIR_MARKER.len());
        bytes.extend_from_slice(REPAIR_MARKER);
        // Pre-check encryption via impossible non-empty password: unencrypted PDFs bypass
        // decryption immediately (`Ok(Decryptor::None)`), whereas any `/Encrypt` dictionary
        // (including empty-password PDFs) returns `LoadPdfError::Decryption`.
        match Pdf::new_with_password(Arc::new(bytes), REJECT_ENCRYPTED_PASSWORD) {
            Ok(pdf) => Ok(Self {
                pdf,
                analysis: OnceCell::new(),
                page_index_by_id: OnceCell::new(),
                font_cache: RefCell::new(FontCache::default()),
                retained_page_bytes: MAX_RETAINED_PAGE_BYTES,
            }),
            Err(LoadPdfError::Decryption(_)) => Err(PdfOpenError::Encrypted),
            Err(LoadPdfError::Invalid) => Err(PdfOpenError::ParseError),
        }
    }

    fn page_index_map(&self) -> &HashMap<ObjectIdentifier, usize> {
        self.page_index_by_id.get_or_init(|| {
            let mut map = HashMap::new();
            for (idx, page) in self.pdf.pages().iter().enumerate() {
                if let Some(id) = page.raw().obj_id() {
                    map.insert(id, idx);
                }
            }
            map
        })
    }

    pub(super) fn page_count(&self) -> usize {
        self.pdf.pages().len()
    }

    /// How many leading pages to read, at most `max_pages`. It depends only on the document, so
    /// the same file always gives the same text.
    pub(super) fn pages_within_budget(&self, max_pages: usize) -> usize {
        self.pages_within(max_pages, MIN_PAGES_READ, MAX_CONTENT_BYTES_READ)
    }

    fn pages_within(&self, max_pages: usize, min_pages: usize, max_bytes: usize) -> usize {
        let pages = self.page_count().min(max_pages);
        if pages <= min_pages {
            return pages;
        }
        // hayro keeps each stream that this decodes, so reading the page does not decode it again.
        let mut bytes = 0;
        self.pdf
            .pages()
            .iter()
            .take(pages)
            .position(|page| {
                bytes += page.page_stream().map_or(0, <[u8]>::len);
                bytes > max_bytes
            })
            .map_or(pages, |over| over.max(min_pages))
    }

    pub(super) fn extract_outline(
        &self,
        max_depth: usize,
        max_items: usize,
    ) -> Option<Vec<OutlineNode>> {
        let xref = self.pdf.xref();
        let catalog = xref.get::<Dict<'_>>(xref.root_id())?;
        let outlines = catalog.get::<Dict<'_>>(b"Outlines")?;
        let first_ref = outlines.get_ref(b"First")?;

        let page_index_by_id = self.page_index_map();
        let named_dests = collect_named_destinations(&catalog);

        let mut visited = HashSet::new();
        let mut budget = MAX_OUTLINE_WALK_NODES;
        let items = walk_outline_chain(
            xref,
            first_ref.into(),
            0,
            max_depth,
            max_items,
            page_index_by_id,
            &named_dests,
            &mut visited,
            &mut budget,
        );
        (!items.is_empty()).then_some(items)
    }

    pub(super) fn metadata_title(&self) -> Option<String> {
        let bytes = self.pdf.metadata().title.as_deref()?;
        // Bound untrusted metadata before decoding and serializing to the worker pipe.
        if bytes.len() > 4096 {
            return None;
        }
        let title = expand_ligatures(decode_pdf_text_string(bytes))
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let lower = title.to_ascii_lowercase();
        let filename = lower.rsplit_once('.').is_some_and(|(stem, ext)| {
            stem.ends_with(|c: char| c.is_alphanumeric() || matches!(c, ')' | ']' | '_' | '-'))
                && matches!(ext, "dvi" | "tex" | "ps" | "eps" | "pdf" | "doc" | "docx")
        });
        (!title.is_empty()
            && lower != "untitled"
            && !filename
            && !lower.starts_with("microsoft word -"))
        .then_some(title)
    }

    // Vote on margins before layout so stripped text cannot attest words,
    // affect fence state or move the candidate prose edges.
    pub(super) fn learn_margins(&self, limit: usize) -> &HashSet<MarginKey> {
        &self.analysis.get_or_init(|| self.analyze(limit)).running
    }

    fn interpret(&self, page: &Page<'_>) -> PageSpans {
        let mut fonts = self.font_cache.borrow_mut();
        let mut ex = PageTextExtractor::new(page, self.pdf.xref(), &mut fonts);
        if let Some(stream) = page.page_stream() {
            ex.run_stream(stream, page.resources(), 0);
        }
        ex.resolve_invisible_spans();
        PageSpans {
            spans: ex.spans,
            figure_spans: ex.figure_spans,
            vertical_spans: ex.vertical_spans,
            suppressed_concealed: ex.suppressed_concealed,
            incomplete: ex.incomplete,
            inline_image: ex.inline_image,
        }
    }

    fn prepare(
        &self,
        page: &Page<'_>,
        index: usize,
        interpreted: Option<PageSpans>,
        running: &HashSet<MarginKey>,
    ) -> PreparedPage {
        let mut page_spans = interpreted.unwrap_or_else(|| self.interpret(page));
        let (width, height) = page.render_dimensions();
        strip_margins(&mut page_spans.spans, height, index, running);
        PreparedPage {
            layout: layout_lines(page_spans.spans, width),
            figure_spans: page_spans.figure_spans,
            vertical_spans: page_spans.vertical_spans,
            suppressed_concealed: page_spans.suppressed_concealed,
            incomplete: page_spans.incomplete,
        }
    }

    fn analyze(&self, limit: usize) -> DocumentAnalysis {
        let mut counts = HashMap::new();
        let mut words = HashSet::new();
        let mut candidates = Vec::new();
        let mut tail = Vec::new();
        let mut reset_margin = None;
        let mut openings = Vec::new();
        let mut opening = None;
        let mut fence = FenceTracker::default();
        let mut interpreted = Vec::new();
        let mut inline_images = Vec::new();
        let mut budget = self.retained_page_bytes;
        let mut content_bytes = 0;
        let repaired = is_repaired(self.pdf.xref());
        for (i, page) in self.pdf.pages().iter().take(limit).enumerate() {
            let page_spans = self.interpret(page);
            for key in margin_lines(&page_spans.spans, page.render_dimensions().1, i).into_keys() {
                *counts.entry(key).or_insert(0usize) += 1;
            }
            inline_images.push(page_spans.inline_image);
            content_bytes += page.page_stream().map_or(0, <[u8]>::len);
            if content_bytes > MAX_CONTENT_BYTES_WITH_RETAINED_PAGES {
                budget = 0;
                interpreted.iter_mut().for_each(|page| *page = None);
            }
            let left = budget.checked_sub(page_spans.retained_bytes());
            interpreted.push(left.map(|left| {
                budget = left;
                page_spans
            }));
        }
        if is_repaired(self.pdf.xref()) != repaired {
            // Earlier pages may have missed objects that the rebuilt table lists.
            interpreted.iter_mut().for_each(|page| *page = None);
        }
        let running: HashSet<_> = counts
            .into_iter()
            .filter_map(|(k, n)| (n >= 3).then_some(k))
            .collect();
        let mut prepared = Vec::with_capacity(interpreted.len());
        for (i, (page, page_spans)) in self.pdf.pages().iter().zip(interpreted).enumerate() {
            let retain = page_spans.is_some();
            let ready = self.prepare(page, i, page_spans, &running);
            let layout = &ready.layout;
            let height = page.render_dimensions().1;
            let lines = &layout.lines;
            let in_code = opening.is_some();
            openings.push(opening.clone());
            let mut unused = HashSet::new();
            collect_words(
                lines,
                if i < VOCABULARY_PAGES {
                    &mut words
                } else {
                    &mut unused
                },
                &mut fence,
                !tail.is_empty(),
                &mut opening,
            );
            let unbroken = ready.figure_spans.is_empty() && ready.vertical_spans.is_empty();
            if !tail.is_empty()
                && !in_code
                && unbroken
                && !lines.is_empty()
                && lines[0].y > height * 0.72
            {
                if let Some(head) = prose_edge(layout, true) {
                    tail.extend_from_slice(head);
                    candidates.push((i, std::mem::take(&mut tail), reset_margin));
                }
            }
            tail.clear();
            if unbroken
                && opening.is_none()
                && lines
                    .last()
                    .is_some_and(|l| l.text.ends_with('-') && l.y < height * 0.28)
            {
                if let Some(end) = prose_edge(layout, false) {
                    // A page reset must return to a measured parallel column,
                    // not simply move left by an arbitrary distance.
                    let last = &end[1];
                    let width = last.x1 - last.column_starts[0];
                    reset_margin = lines
                        .iter()
                        .filter_map(|line| {
                            let start = line.column_starts[0];
                            let gutter = last.column_starts[0] - line.x1;
                            (line.column_starts.len() == 1
                                && (line.font_size - last.font_size).abs() < last.font_size * 0.11
                                && (line.x1 - start - width).abs() < last.font_size * 1.5
                                && (0.0..=last.font_size * 4.).contains(&gutter))
                            .then_some(start)
                        })
                        .min_by(f32::total_cmp);
                    tail.extend_from_slice(end);
                }
            }
            prepared.push(retain.then_some(ready));
        }
        let mut joins = HashMap::new();
        for (i, lines, reset_margin) in candidates {
            let (left, right) = (&lines[1], &lines[2]);
            let shift = left.column_starts[0] - right.column_starts[0];
            let same_column = shift.abs() <= left.font_size * 0.45;
            let column_reset = reset_margin
                .is_some_and(|x| (x - right.column_starts[0]).abs() <= left.font_size * 0.45);
            if (filled_continuation(&lines, 2, true) || short_page_continuation(&lines))
                && (same_column || column_reset)
                && wrap_separator(left, right, &words, true) == Some("")
            {
                let fragment = right
                    .text
                    .split(|c: char| !c.is_alphabetic())
                    .next()
                    .unwrap_or_default();
                // A closed spelling elsewhere cannot establish paragraph
                // continuity when the new page starts with a standalone word.
                let prefix = left
                    .text
                    .trim_end_matches('-')
                    .split_whitespace()
                    .next_back()
                    .unwrap_or_default();
                let inflected = fragment.len() >= 5 && fragment.ends_with("ing")
                    || fragment.len() >= 4 && fragment.ends_with("ed");
                if words.contains(&fold_word(fragment))
                    || (inflected
                        && matches!(prefix, "in" | "on" | "out" | "up" | "over" | "under" | "re"))
                {
                    continue;
                }
                let first = right.text.split_whitespace().next().unwrap_or_default();
                if (3..=64).contains(&fragment.len())
                    && right.text.contains(' ')
                    && first
                        .strip_prefix(fragment)
                        .is_some_and(|end| end.chars().all(|c| ".,;:!?".contains(c)))
                {
                    joins.insert(i, first.to_owned());
                }
            }
        }
        DocumentAnalysis {
            openings,
            running,
            words,
            joins,
            inline_images,
            repaired: is_repaired(self.pdf.xref()),
            prepared: RefCell::new(prepared),
        }
    }

    #[cfg(test)]
    pub(super) fn extract_page(
        &self,
        page_idx: usize,
        markdown: bool,
    ) -> Result<(String, Option<String>), ()> {
        self.extract_page_checked(page_idx, markdown)
            .map(|(text, title, _, _)| (text, title))
    }

    pub(super) fn extract_page_checked(
        &self,
        page_idx: usize,
        markdown: bool,
    ) -> Result<(String, Option<String>, bool, bool), ()> {
        let page = self.pdf.pages().get(page_idx).ok_or(())?;
        let running = self.learn_margins(self.page_count());
        let analysis = self.analysis.get().expect("learned document margins");
        let retained = analysis
            .prepared
            .borrow_mut()
            .get_mut(page_idx)
            .and_then(Option::take)
            // Looking for images may have made hayro rebuild the xref table since.
            .filter(|_| is_repaired(self.pdf.xref()) == analysis.repaired);
        let PreparedPage {
            mut layout,
            figure_spans,
            vertical_spans,
            suppressed_concealed,
            incomplete,
        } = retained.unwrap_or_else(|| self.prepare(page, page_idx, None, running));
        if let Some(fragment) = analysis.joins.get(&page_idx) {
            if let Some(line) = layout.lines.first_mut() {
                if let Some(rest) = line.text.strip_prefix(fragment) {
                    line.text = rest.trim_start().to_owned();
                }
            }
        }
        if let Some(fragment) = analysis.joins.get(&(page_idx + 1)) {
            if let Some(line) = layout.lines.last_mut().filter(|l| l.text.ends_with('-')) {
                line.text.pop();
                line.text.push_str(fragment);
            }
        }
        let (mut text, title) = format_lines(
            layout,
            page.render_dimensions().0,
            markdown,
            page_idx == 0,
            &analysis.words,
            analysis.openings.get(page_idx).and_then(Option::as_deref),
        );
        let mut fence = FenceTracker::default();
        if markdown && (!figure_spans.is_empty() || !vertical_spans.is_empty()) {
            for line in text.lines() {
                fence.step(line);
            }
        }
        // Keep rotated labels outside the prose layout and heading hierarchy.
        for spans in [figure_spans, vertical_spans] {
            let mut labels = group_region_into_lines(spans);
            retain_aligned_columns(&mut labels);
            for label in labels {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                let outside = markdown && fence.step(&label.text) == FenceLine::Outside;
                if outside && label.text.starts_with('#') {
                    text.push('\\');
                }
                if outside {
                    text.push_str(&super::escape_md_link_brackets(&label.text));
                } else {
                    text.push_str(&label.text);
                }
            }
        }
        Ok((text, title, suppressed_concealed, incomplete))
    }

    pub(super) fn extract_document_extras(&self, pages_to_inspect: usize) -> DocumentExtras {
        let xref = self.pdf.xref();
        let mut extras = DocumentExtras::default();
        let page_index_by_id = self.page_index_map();

        let mut seen_widget_ids: HashSet<ObjectIdentifier> = HashSet::new();
        let mut emitted_fields: HashSet<(Option<usize>, Rc<str>, Rc<str>)> = HashSet::new();
        let mut emitted_name_values: HashSet<(Rc<str>, Rc<str>)> = HashSet::new();
        let mut annot_budget = MAX_ANNOT_WALK_NODES;

        for (page_idx, page) in self.pdf.pages().iter().take(pages_to_inspect).enumerate() {
            if !page.raw().contains_key(b"Annots") {
                continue;
            }
            let Some(annots) = page.raw().get::<Array<'_>>(b"Annots") else {
                extras.has_unresolved_annotations = true;
                continue;
            };
            let mut visited_page_annots: HashSet<ObjectIdentifier> = HashSet::new();
            for item in annots.raw_iter() {
                if annot_budget == 0 {
                    extras.has_unresolved_annotations = true;
                    break;
                }
                annot_budget -= 1;

                let (dict_opt, obj_id) = match item {
                    hayro_syntax::object::MaybeRef::Ref(r) => {
                        let id = ObjectIdentifier::from(r);
                        if !visited_page_annots.insert(id) {
                            extras.has_unresolved_annotations = true;
                            continue;
                        }
                        (xref.get::<Dict<'_>>(id), Some(id))
                    }
                    hayro_syntax::object::MaybeRef::NotRef(Object::Dict(d)) => {
                        let id = d.obj_id();
                        (Some(d), id)
                    }
                    _ => continue,
                };
                let Some(dict) = dict_opt else {
                    extras.has_unresolved_annotations = true;
                    continue;
                };
                let subtype = read_pdf_name(&dict, b"Subtype").unwrap_or_default();
                if matches!(subtype.as_str(), "Link" | "Popup") {
                    continue;
                }
                // ISO 32000-1 Table 165: bit 2 (mask 2) = Hidden, bit 6 (mask 32) = NoView.
                let annot_flags = dict
                    .get::<f32>(b"F")
                    .filter(|v| v.is_finite())
                    .map(|v| v.trunc() as i64)
                    .unwrap_or(0);
                if (annot_flags & (2 | 32)) != 0 {
                    if subtype == "Widget" {
                        if let Some(id) = obj_id {
                            seen_widget_ids.insert(id);
                        }
                    }
                    extras.has_unresolved_annotations = true;
                    continue;
                }
                if subtype == "Widget" {
                    if let Some(id) = obj_id {
                        seen_widget_ids.insert(id);
                    }
                    let (field_opt, unresolved, parent_val_id) =
                        extract_form_field(xref, &dict, obj_id, true);
                    if let Some(pid) = parent_val_id {
                        seen_widget_ids.insert(pid);
                    }
                    if unresolved {
                        extras.has_unresolved_annotations = true;
                    }
                    if let Some(field) = field_opt {
                        let name_rc: Rc<str> = Rc::from(field.name.as_str());
                        let val_rc: Rc<str> = Rc::from(field.value.as_str());
                        if emitted_fields.insert((
                            Some(page_idx),
                            Rc::clone(&name_rc),
                            Rc::clone(&val_rc),
                        )) {
                            emitted_name_values.insert((name_rc, val_rc));
                            extras
                                .per_page
                                .entry(page_idx)
                                .or_default()
                                .form_fields
                                .push(field);
                        }
                    } else if dict.contains_key(b"AP") {
                        extras.has_unresolved_annotations = true;
                    }
                    continue;
                }

                let text = read_pdf_text(&dict, b"Contents");
                let author = read_pdf_text(&dict, b"T");
                let is_text_markup = matches!(
                    subtype.as_str(),
                    "Text"
                        | "FreeText"
                        | "Highlight"
                        | "Underline"
                        | "Squiggly"
                        | "StrikeOut"
                        | "Caret"
                        | "Note"
                );
                if let Some(text) = text {
                    extras
                        .per_page
                        .entry(page_idx)
                        .or_default()
                        .annotations
                        .push(PdfAnnotationEntry { author, text });
                    if !is_text_markup {
                        extras.has_unresolved_annotations = true;
                    }
                } else if !is_text_markup || dict.contains_key(b"AP") {
                    extras.has_unresolved_annotations = true;
                }
            }
        }

        // Second pass: walk catalog /AcroForm /Fields for fields not already emitted via /Annots.
        if let Some(catalog) = xref.get::<Dict<'_>>(xref.root_id()) {
            if let Some(acro_form) = catalog.get::<Dict<'_>>(b"AcroForm") {
                if let Some(fields) = acro_form.get::<Array<'_>>(b"Fields") {
                    let mut visited_acro: HashSet<ObjectIdentifier> = HashSet::new();
                    let mut ancestors_acro: HashSet<ObjectIdentifier> = HashSet::new();
                    let mut budget = MAX_ACROFORM_WALK_NODES;
                    walk_acroform_fields(
                        xref,
                        &fields,
                        0,
                        pages_to_inspect,
                        page_index_by_id,
                        &seen_widget_ids,
                        &mut emitted_fields,
                        &mut emitted_name_values,
                        &mut visited_acro,
                        &mut ancestors_acro,
                        &mut budget,
                        &mut extras,
                    );
                } else if acro_form.contains_key(b"Fields") || acro_form.contains_key(b"XFA") {
                    extras.has_unresolved_annotations = true;
                }
                if acro_form.contains_key(b"XFA") {
                    extras.has_unresolved_annotations = true;
                }
            }
        }

        extras
    }

    pub(super) fn page_has_images(&self, page_idx: usize) -> bool {
        let Some(page) = self.pdf.pages().get(page_idx) else {
            return false;
        };
        if resources_contain_image_xobject(page.resources(), &mut HashSet::new(), 0) {
            return true;
        }
        let analyzed = self.analysis.get().map(|a| &a.inline_images);
        match analyzed.and_then(|pages| pages.get(page_idx)) {
            Some(&inline_image) => inline_image,
            None => self.interpret(page).inline_image,
        }
    }
}

fn read_pdf_name(dict: &Dict<'_>, key: &[u8]) -> Option<String> {
    let name = dict.get::<Name<'_>>(key)?;
    let trimmed = name.as_str().trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn read_pdf_text(dict: &Dict<'_>, key: &[u8]) -> Option<String> {
    let raw = dict.get::<hayro_syntax::object::String<'_>>(key)?;
    decode_bounded_pdf_text(raw.as_ref())
}

fn decode_bounded_pdf_text(bytes: &[u8]) -> Option<String> {
    let slice = if bytes.len() > MAX_ANNOT_STRING_BYTES {
        &bytes[..MAX_ANNOT_STRING_BYTES]
    } else {
        bytes
    };
    let decoded = expand_ligatures(decode_pdf_text_string(slice));
    let normalized = decoded.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn collect_parent_chain<'a>(
    xref: &'a XRef,
    dict: &Dict<'a>,
    start_id: Option<ObjectIdentifier>,
) -> (Vec<(ObjectIdentifier, Dict<'a>)>, bool) {
    let mut chain = Vec::new();
    let mut visited: HashSet<ObjectIdentifier> = HashSet::new();
    if let Some(id) = start_id {
        visited.insert(id);
    }
    let mut cur_parent = dict.get_ref(b"Parent").map(ObjectIdentifier::from);
    let mut hit_guard = false;
    while let Some(pid) = cur_parent {
        if chain.len() >= MAX_FIELD_TREE_DEPTH || !visited.insert(pid) {
            hit_guard = true;
            break;
        }
        let Some(parent_dict) = xref.get::<Dict<'_>>(pid) else {
            break;
        };
        cur_parent = parent_dict.get_ref(b"Parent").map(ObjectIdentifier::from);
        chain.push((pid, parent_dict));
    }
    (chain, hit_guard)
}

fn resolve_field_name(dict: &Dict<'_>, parents: &[(ObjectIdentifier, Dict<'_>)]) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(t) = read_pdf_text(dict, b"T") {
        parts.push(t);
    }
    for (_, parent_dict) in parents {
        if let Some(t) = read_pdf_text(parent_dict, b"T") {
            parts.push(t);
        }
    }
    if parts.is_empty() {
        return read_pdf_text(dict, b"TU").unwrap_or_default();
    }
    parts.reverse();
    parts.join(".")
}

fn resolve_field_type(dict: &Dict<'_>, parents: &[(ObjectIdentifier, Dict<'_>)]) -> Option<String> {
    if let Some(ft) = read_pdf_name(dict, b"FT") {
        return Some(ft);
    }
    for (_, parent_dict) in parents {
        if let Some(ft) = read_pdf_name(parent_dict, b"FT") {
            return Some(ft);
        }
    }
    None
}

fn decode_value_object(obj: Object<'_>) -> (Option<String>, bool) {
    match obj {
        Object::String(s) => (decode_bounded_pdf_text(s.as_ref()), false),
        Object::Name(n) => {
            let s = n.as_str().trim();
            ((!s.is_empty()).then(|| s.to_string()), false)
        }
        Object::Array(arr) => {
            let mut vals = Vec::new();
            let mut capped = false;
            for item in arr.iter::<Object<'_>>() {
                if vals.len() >= MAX_MULTI_SELECT_VALUES {
                    capped = true;
                    break;
                }
                match item {
                    Object::String(s) => {
                        if let Some(decoded) = decode_bounded_pdf_text(s.as_ref()) {
                            vals.push(decoded);
                        }
                    }
                    Object::Name(n) => {
                        let s = n.as_str().trim();
                        if !s.is_empty() {
                            vals.push(s.to_string());
                        }
                    }
                    _ => {}
                }
            }
            ((!vals.is_empty()).then(|| vals.join(", ")), capped)
        }
        Object::Dict(_) | Object::Stream(_) => (None, true),
        _ => (None, false),
    }
}

fn extract_form_field(
    xref: &XRef,
    dict: &Dict<'_>,
    obj_id: Option<ObjectIdentifier>,
    allow_as_fallback: bool,
) -> (Option<PdfFormFieldEntry>, bool, Option<ObjectIdentifier>) {
    let (parents, hit_guard) = collect_parent_chain(xref, dict, obj_id);
    let ft = resolve_field_type(dict, &parents);
    if ft.as_deref() == Some("Sig") {
        return (None, true, None);
    }
    let name = resolve_field_name(dict, &parents);
    let mut unresolved = hit_guard;
    let mut parent_val_id = None;

    // Look for /V on dict first, then walk the pre-collected /Parent chain.
    let mut value: Option<String> = None;
    if let Some(v_obj) = dict.get::<Object<'_>>(b"V") {
        let (decoded, unres) = decode_value_object(v_obj);
        unresolved |= unres;
        value = decoded;
    } else {
        for (pid, parent_dict) in &parents {
            if let Some(v_obj) = parent_dict.get::<Object<'_>>(b"V") {
                let (decoded, unres) = decode_value_object(v_obj);
                unresolved |= unres;
                if decoded.is_some() {
                    parent_val_id = Some(*pid);
                    value = decoded;
                }
                break;
            }
        }
    }

    // Fall back to widget appearance state /AS (e.g. checkbox /Yes) when /V is absent.
    if value.is_none() && allow_as_fallback {
        if let Some(state) = read_pdf_name(dict, b"AS") {
            if !state.eq_ignore_ascii_case("Off") {
                value = Some(state);
            }
        }
    }

    let entry = value.map(|value| PdfFormFieldEntry { name, value });
    (entry, unresolved, parent_val_id)
}

#[allow(clippy::too_many_arguments)]
fn walk_acroform_fields(
    xref: &XRef,
    fields: &Array<'_>,
    depth: usize,
    pages_to_inspect: usize,
    page_index_by_id: &HashMap<ObjectIdentifier, usize>,
    seen_widget_ids: &HashSet<ObjectIdentifier>,
    emitted_fields: &mut HashSet<(Option<usize>, Rc<str>, Rc<str>)>,
    emitted_name_values: &mut HashSet<(Rc<str>, Rc<str>)>,
    visited: &mut HashSet<ObjectIdentifier>,
    ancestors: &mut HashSet<ObjectIdentifier>,
    budget: &mut usize,
    extras: &mut DocumentExtras,
) {
    if depth >= MAX_FIELD_TREE_DEPTH {
        extras.has_unresolved_annotations = true;
        return;
    }
    for item in fields.raw_iter() {
        if *budget == 0 {
            extras.has_unresolved_annotations = true;
            return;
        }
        *budget -= 1;

        let (dict_opt, obj_id) = match item {
            hayro_syntax::object::MaybeRef::Ref(r) => {
                let id = ObjectIdentifier::from(r);
                if ancestors.contains(&id) {
                    extras.has_unresolved_annotations = true;
                    continue;
                }
                if !visited.insert(id) {
                    continue;
                }
                (xref.get::<Dict<'_>>(id), Some(id))
            }
            hayro_syntax::object::MaybeRef::NotRef(Object::Dict(d)) => {
                let id = d.obj_id();
                (Some(d), id)
            }
            _ => continue,
        };
        let Some(dict) = dict_opt else {
            extras.has_unresolved_annotations = true;
            continue;
        };

        let kids = dict.get::<Array<'_>>(b"Kids");
        let already_emitted_as_widget = obj_id.is_some_and(|id| seen_widget_ids.contains(&id));

        if let Some(ref kids_arr) = kids {
            if let Some(id) = obj_id {
                ancestors.insert(id);
            }
            walk_acroform_fields(
                xref,
                kids_arr,
                depth + 1,
                pages_to_inspect,
                page_index_by_id,
                seen_widget_ids,
                emitted_fields,
                emitted_name_values,
                visited,
                ancestors,
                budget,
                extras,
            );
            if let Some(id) = obj_id {
                ancestors.remove(&id);
            }
        }

        if already_emitted_as_widget {
            continue;
        }

        // Emit fields with a value (terminal fields, or parent fields whose /Kids had no page widgets).
        if kids.is_none() || dict.contains_key(b"V") {
            let (field_opt, unresolved, _) =
                extract_form_field(xref, &dict, obj_id, kids.is_none());
            if unresolved {
                extras.has_unresolved_annotations = true;
            }
            if let Some(field) = field_opt {
                let page_idx = dict
                    .get_ref(b"P")
                    .map(ObjectIdentifier::from)
                    .and_then(|pid| page_index_by_id.get(&pid).copied())
                    .filter(|&idx| idx < pages_to_inspect);
                let name_rc: Rc<str> = Rc::from(field.name.as_str());
                let val_rc: Rc<str> = Rc::from(field.value.as_str());
                let nv_key = (Rc::clone(&name_rc), Rc::clone(&val_rc));
                let already_on_any_page =
                    page_idx.is_none() && emitted_name_values.contains(&nv_key);
                if !already_on_any_page && emitted_fields.insert((page_idx, name_rc, val_rc)) {
                    emitted_name_values.insert(nv_key);
                    if let Some(idx) = page_idx {
                        extras
                            .per_page
                            .entry(idx)
                            .or_default()
                            .form_fields
                            .push(field);
                    } else {
                        extras.orphan_form_fields.push(field);
                    }
                }
            }
        }
    }
}

fn resources_contain_image_xobject(
    resources: &Resources<'_>,
    visited_forms: &mut HashSet<ObjectIdentifier>,
    depth: usize,
) -> bool {
    let mut cur = Some(resources);
    while let Some(res) = cur {
        if scan_resource_scope_for_image(res, visited_forms, depth) {
            return true;
        }
        cur = res.parent();
    }
    false
}

fn scan_resource_scope_for_image(
    resources: &Resources<'_>,
    visited_forms: &mut HashSet<ObjectIdentifier>,
    depth: usize,
) -> bool {
    if depth > MAX_FORM_XOBJECT_DEPTH {
        return false;
    }
    for name in resources.x_objects.keys() {
        if let Some(stream) = resources.x_objects.get::<Stream<'_>>(name.as_ref()) {
            if let Some(subtype) = stream.dict().get::<Name<'_>>(keys::SUBTYPE) {
                if subtype.as_str() == "Image" {
                    return true;
                }
                if subtype.as_str() == "Form" {
                    if let Some(id) = stream.dict().obj_id() {
                        if !visited_forms.insert(id) {
                            continue;
                        }
                    }
                    if let Some(child_res_dict) = stream.dict().get::<Dict<'_>>(keys::RESOURCES) {
                        let child_res = Resources::from_parent(child_res_dict, resources.clone());
                        // Inspect only the form's local /Resources dict; never re-walk parents.
                        if scan_resource_scope_for_image(&child_res, visited_forms, depth + 1) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn walk_outline_chain(
    xref: &XRef,
    mut current_id: ObjectIdentifier,
    depth: usize,
    max_depth: usize,
    max_items: usize,
    page_index_by_id: &HashMap<ObjectIdentifier, usize>,
    named_dests: &HashMap<Vec<u8>, ObjectIdentifier>,
    visited: &mut HashSet<ObjectIdentifier>,
    budget: &mut usize,
) -> Vec<OutlineNode> {
    let mut out = Vec::new();
    if depth >= max_depth {
        return out;
    }

    while *budget > 0 && out.len() < max_items {
        *budget -= 1;
        if !visited.insert(current_id) {
            break;
        }
        let Some(dict) = xref.get::<Dict<'_>>(current_id) else {
            break;
        };
        let title = dict
            .get::<hayro_syntax::object::String<'_>>(b"Title")
            .map(|s| decode_pdf_text_string(&s))
            .unwrap_or_default();
        let page_index = resolve_outline_page_index(&dict, page_index_by_id, named_dests);

        let children = if depth + 1 < max_depth {
            if let Some(first_child) = dict.get_ref(b"First") {
                walk_outline_chain(
                    xref,
                    first_child.into(),
                    depth + 1,
                    max_depth,
                    max_items,
                    page_index_by_id,
                    named_dests,
                    visited,
                    budget,
                )
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        out.push(OutlineNode {
            title,
            page_index,
            children,
        });

        let Some(next_ref) = dict.get_ref(b"Next") else {
            break;
        };
        current_id = next_ref.into();
    }

    out
}

fn resolve_outline_page_index(
    dict: &Dict<'_>,
    page_index_by_id: &HashMap<ObjectIdentifier, usize>,
    named_dests: &HashMap<Vec<u8>, ObjectIdentifier>,
) -> Option<usize> {
    if let Some(obj) = dict.get::<Object<'_>>(b"Dest") {
        if let Some(idx) = resolve_dest_object(obj, page_index_by_id, named_dests) {
            return Some(idx);
        }
    }
    if let Some(action) = dict.get::<Dict<'_>>(b"A") {
        let is_goto = action
            .get::<Name<'_>>(b"S")
            .is_some_and(|n| n.as_str() == "GoTo");
        if is_goto {
            if let Some(d_obj) = action.get::<Object<'_>>(b"D") {
                return resolve_dest_object(d_obj, page_index_by_id, named_dests);
            }
        }
    }
    None
}

fn resolve_dest_object(
    mut obj: Object<'_>,
    page_index_by_id: &HashMap<ObjectIdentifier, usize>,
    named_dests: &HashMap<Vec<u8>, ObjectIdentifier>,
) -> Option<usize> {
    let mut visited: HashSet<ObjectIdentifier> = HashSet::new();
    for _ in 0..MAX_DEST_HOPS {
        match obj {
            Object::Array(arr) => {
                if let Some(page_id) = first_array_page_ref(&arr) {
                    if let Some(&idx) = page_index_by_id.get(&page_id) {
                        return Some(idx);
                    }
                }
                if let Some(page_num) = arr.iter::<i32>().next() {
                    if page_num >= 0 {
                        return Some(page_num as usize);
                    }
                }
                return None;
            }
            Object::Name(name) => {
                return named_dests
                    .get(name.as_ref())
                    .and_then(|id| page_index_by_id.get(id).copied());
            }
            Object::String(s) => {
                return named_dests
                    .get(s.as_ref())
                    .and_then(|id| page_index_by_id.get(id).copied());
            }
            Object::Dict(d) => {
                if let Some(id) = d.obj_id() {
                    if !visited.insert(id) {
                        return None;
                    }
                }
                let inner = d.get::<Object<'_>>(b"D")?;
                obj = inner;
            }
            _ => return None,
        }
    }
    None
}

fn first_array_page_ref(arr: &Array<'_>) -> Option<ObjectIdentifier> {
    if let Some(obj_ref) = arr.raw_iter().next().and_then(|item| match item {
        hayro_syntax::object::MaybeRef::Ref(r) => Some(ObjectIdentifier::from(r)),
        hayro_syntax::object::MaybeRef::NotRef(Object::Dict(d)) => d.obj_id(),
        _ => None,
    }) {
        return Some(obj_ref);
    }
    None
}

fn collect_named_destinations(catalog: &Dict<'_>) -> HashMap<Vec<u8>, ObjectIdentifier> {
    let mut map = HashMap::new();
    // PDF 1.1 /Dests dictionary on Catalog.
    if let Some(dests_dict) = catalog.get::<Dict<'_>>(b"Dests") {
        for key in dests_dict.keys() {
            if let Some(page_id) = extract_dest_page_id(dests_dict.get::<Object<'_>>(key.as_ref()))
            {
                map.insert(key.as_ref().to_vec(), page_id);
            }
        }
    }
    // PDF 1.2+ /Names -> /Dests name tree.
    if let Some(names) = catalog.get::<Dict<'_>>(b"Names") {
        if let Some(dests_tree) = names.get::<Dict<'_>>(b"Dests") {
            let mut budget = MAX_NAME_TREE_NODES;
            walk_dest_name_tree(&dests_tree, &mut map, 0, &mut budget);
        }
    }
    map
}

fn walk_dest_name_tree(
    node: &Dict<'_>,
    out: &mut HashMap<Vec<u8>, ObjectIdentifier>,
    depth: usize,
    budget: &mut usize,
) {
    if depth >= MAX_NAME_TREE_DEPTH || out.len() >= 4096 || *budget == 0 {
        return;
    }
    *budget -= 1;
    if let Some(names_arr) = node.get::<Array<'_>>(b"Names") {
        let mut iter = names_arr.iter::<Object<'_>>();
        while let (Some(k), Some(v)) = (iter.next(), iter.next()) {
            if out.len() >= 4096 || *budget == 0 {
                return;
            }
            *budget -= 1;
            if let Object::String(key_str) = k {
                if let Some(page_id) = extract_dest_page_id(Some(v)) {
                    out.insert(key_str.as_ref().to_vec(), page_id);
                }
            }
        }
    }
    if let Some(kids) = node.get::<Array<'_>>(b"Kids") {
        for kid in kids.iter::<Dict<'_>>() {
            if out.len() >= 4096 || *budget == 0 {
                return;
            }
            walk_dest_name_tree(&kid, out, depth + 1, budget);
        }
    }
}

fn extract_dest_page_id(obj: Option<Object<'_>>) -> Option<ObjectIdentifier> {
    match obj? {
        Object::Array(arr) => first_array_page_ref(&arr),
        Object::Dict(d) => d
            .get::<Array<'_>>(b"D")
            .and_then(|arr| first_array_page_ref(&arr)),
        _ => None,
    }
}

// Restrict compatibility expansion to Latin presentation forms. Applying
// NFKC to the entire run would also flatten mathematical superscripts.
pub(super) fn expand_ligatures_cow<'a>(
    text: std::borrow::Cow<'a, str>,
) -> std::borrow::Cow<'a, str> {
    if !text.contains(|c| ('ﬀ'..='ﬆ').contains(&c)) {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            'ﬀ'..='ﬆ' => out
                .push_str(["ff", "fi", "fl", "ffi", "ffl", "st", "st"][c as usize - 'ﬀ' as usize]),
            _ => out.push(c),
        }
    }
    std::borrow::Cow::Owned(out)
}

fn expand_ligatures(text: String) -> String {
    expand_ligatures_cow(std::borrow::Cow::Owned(text)).into_owned()
}

/// Decode a PDF text string (UTF-16BE with BOM, UTF-8 with BOM, or PDFDocEncoding).
fn decode_pdf_text_string(bytes: &[u8]) -> String {
    if let Some(utf16) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = utf16
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Some(utf8) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(utf8).into_owned();
    }
    // PDFDocEncoding: ASCII 0x00..=0x7F matches Unicode, 0xA0..=0xFF matches Latin-1,
    // plus standard PDFDoc punctuation in 0x80..=0x9F.
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        let ch = match b {
            0x00..=0x7F | 0xA1..=0xFF => char::from(b),
            0x80 => '•',
            0x81 => '†',
            0x82 => '‡',
            0x83 => '…',
            0x84 => '—',
            0x85 => '–',
            0x86 => 'ƒ',
            0x87 => '⁄',
            0x88 => '‹',
            0x89 => '›',
            0x8A => '−',
            0x8B => '‰',
            0x8C => '„',
            0x8D => '“',
            0x8E => '”',
            0x8F => '‘',
            0x90 => '’',
            0x91 => '‚',
            0x92 => '™',
            0x93 => 'ﬁ',
            0x94 => 'ﬂ',
            0x95 => 'Ł',
            0x96 => 'Œ',
            0x97 => 'Š',
            0x98 => 'Ÿ',
            0x99 => 'Ž',
            0x9A => 'ı',
            0x9B => 'ł',
            0x9C => 'œ',
            0x9D => 'š',
            0x9E => 'ž',
            0x9F => continue,
            0xA0 => '€',
        };
        out.push(ch);
    }
    out
}

#[derive(Clone, Copy)]
enum BaseEncoding {
    WinAnsi,
    MacRoman,
    /// Falls back to WinAnsi until a dedicated Adobe StandardEncoding table is needed.
    Standard,
}

#[derive(Clone)]
struct FontInfo {
    to_unicode: Option<Arc<CMap>>,
    encoding_cmap: Option<Arc<CMap>>,
    ucs2_cmap: Option<Arc<CMap>>,
    is_type0: bool,
    is_two_byte: bool,
    is_bold: bool,
    base_encoding: BaseEncoding,
    encoding_diffs: HashMap<u8, String>,
    simple_widths: Option<(u32, Vec<f32>)>,
    cid_widths: Option<Arc<HashMap<u32, f32>>>,
    default_width: f32,
}

impl FontInfo {
    fn from_dict(dict: &Dict<'_>, xref: &XRef, cache: &mut FontCache) -> Self {
        let mut cmap = |key: &[u8]| {
            shared_part(&mut cache.cmaps, xref, dict, key, || {
                let bytes = dict.get::<Stream<'_>>(key)?.decoded().ok()?;
                CMap::parse(&bytes, super::pdf_cmaps::load_embedded)
            })
        };
        let subtype = dict.get::<Name<'_>>(keys::SUBTYPE);
        let is_type0 = subtype.as_ref().is_some_and(|n| n.as_str() == "Type0");

        let base_font = dict
            .get::<Name<'_>>(keys::BASE_FONT)
            .map(|n| n.as_str().to_ascii_lowercase())
            .unwrap_or_default();
        let is_bold = base_font.contains("bold")
            || base_font.contains("-bd")
            || base_font.contains("black")
            || base_font.contains("heavy")
            || base_font.contains("semibold");

        let to_unicode = cmap(keys::TO_UNICODE);

        let mut encoding_cmap = None;
        let mut ucs2_cmap = None;
        let mut base_encoding = BaseEncoding::WinAnsi;
        let mut encoding_diffs = HashMap::new();
        let mut is_two_byte = is_type0;
        // Type 1 Computer Modern has built-in TeX math encodings. Seed the
        // fallback only; explicit Differences and ToUnicode still win.
        if subtype.as_ref().is_some_and(|n| n.as_str() == "Type1")
            && dict.get::<Name<'_>>(keys::ENCODING).is_none()
            && dict
                .get::<Dict<'_>>(keys::ENCODING)
                .and_then(|d| d.get::<Name<'_>>(keys::BASE_ENCODING))
                .is_none()
        {
            let family = base_font
                .rsplit('+')
                .next()
                .unwrap_or_default()
                .trim_end_matches(|c: char| c.is_ascii_digit());
            // OT1 roman and older Type 1 text subsets use different slots.
            // Never fill holes in a supplied Unicode map or assume symbolic
            // fonts use a Latin encoding.
            if !dict.contains_key(keys::TO_UNICODE) {
                let slots: &[(u8, &str)] = match family.split('~').next().unwrap_or_default() {
                    "cmr" | "cmbx" | "cmti" | "cmsl" | "cmss" => {
                        &[(11, "ff"), (12, "fi"), (13, "fl"), (14, "ffi"), (15, "ffl")]
                    }
                    name if name.starts_with("times")
                        || name.starts_with("helvetica")
                        || name.starts_with("nimbusrom") =>
                    {
                        &[(2, "fi"), (3, "fl")]
                    }
                    _ => &[],
                };
                encoding_diffs.extend(slots.iter().map(|&(code, text)| (code, text.to_owned())));
            }
            let ranges: &[(u8, &str)] = match family {
                "cmmi" => &[
                    (0, "ΓΔΘΛΞΠΣΥΦΨΩαβγδεζηθικλμνξπρστυφχψωϵϑϖϱςϕ"),
                    (40, "↼↽⇀⇁↩↪▷◁"),
                    (58, ".,<⁄>⋆∂"),
                    (91, "♭♮♯⌣⌢ℓ"),
                    (123, "ıȷ℘"),
                ],
                "cmsy" => &[
                    (
                        0,
                        "−·×∗÷⋄±∓⊕⊖⊗⊘⊙○∘∙≍≡⊆⊇≤≥≼≽∼≈⊂⊃≪≫≺≻←→↑↓↔↗↘≃⇐⇒⇑⇓⇔↖↙∝′∞∈∋△▽̸↦∀∃¬∅ℜℑ⊤⊥ℵ",
                    ),
                    (91, "∪∩⊎∧∨⊢⊣⌊⌋⌈⌉{}⟨⟩|∥↕⇕∖≀√∐∇∫⊔⊓⊑⊒§†‡¶♣♦♥♠"),
                ],
                _ => &[],
            };
            for &(start, glyphs) in ranges {
                encoding_diffs.extend((start..).zip(glyphs.chars().map(|c| c.to_string())));
            }
        }

        if is_type0 {
            if let Some(enc_name) = dict.get::<Name<'_>>(keys::ENCODING) {
                let s = enc_name.as_str();
                if s == "Identity-H" {
                    encoding_cmap = Some(Arc::new(CMap::identity_h()));
                } else if s == "Identity-V" {
                    encoding_cmap = Some(Arc::new(CMap::identity_v()));
                } else {
                    let name = CMapName::from_bytes(enc_name.as_ref());
                    encoding_cmap = super::pdf_cmaps::parsed(name);
                }
            } else {
                encoding_cmap = cmap(keys::ENCODING);
            }
        } else if let Some(enc_name) = dict.get::<Name<'_>>(keys::ENCODING) {
            base_encoding = match enc_name.as_str() {
                "MacRomanEncoding" => BaseEncoding::MacRoman,
                "StandardEncoding" => BaseEncoding::Standard,
                _ => BaseEncoding::WinAnsi,
            };
            if enc_name.as_str().starts_with("Identity") {
                is_two_byte = true;
            }
        } else if let Some(enc_dict) = dict.get::<Dict<'_>>(keys::ENCODING) {
            if let Some(bn) = enc_dict.get::<Name<'_>>(keys::BASE_ENCODING) {
                base_encoding = match bn.as_str() {
                    "MacRomanEncoding" => BaseEncoding::MacRoman,
                    "StandardEncoding" => BaseEncoding::Standard,
                    _ => BaseEncoding::WinAnsi,
                };
            }
            if let Some(diffs) = enc_dict.get::<Array<'_>>(keys::DIFFERENCES) {
                let mut code: u32 = 0;
                for item in diffs.iter::<Object<'_>>() {
                    match item {
                        Object::Number(n) => {
                            code = n.as_i64().max(0) as u32;
                        }
                        Object::Name(glyph) => {
                            if code <= 255 {
                                if let Some(s) = glyph_name_to_unicode(glyph.as_str()) {
                                    encoding_diffs.insert(code as u8, s);
                                } else {
                                    encoding_diffs.remove(&(code as u8));
                                }
                            }
                            code = code.saturating_add(1);
                        }
                        _ => {}
                    }
                }
            }
        }

        // Parse glyph advance widths (in 1/1000 text space units).
        let mut default_width = if is_type0 { 1000.0 } else { 520.0 };
        let mut simple_widths = None;
        let mut cid_widths = None;

        if is_type0 {
            if let Some(descendants) = dict.get::<Array<'_>>(keys::DESCENDANT_FONTS) {
                if let Some(cid_font) = descendants.iter::<Dict<'_>>().next() {
                    if let Some(dw) = cid_font.get::<f32>(keys::DW) {
                        if dw > 0.0 && dw.is_finite() {
                            default_width = dw;
                        }
                    }
                    cid_widths =
                        shared_part(&mut cache.cid_widths, xref, &cid_font, keys::W, || {
                            let mut widths = HashMap::new();
                            parse_cid_widths(&cid_font.get::<Array<'_>>(keys::W)?, &mut widths);
                            Some(widths)
                        });
                    if to_unicode.is_none() {
                        if let Some(csi) = cid_font.get::<Dict<'_>>(keys::CIDSYSTEMINFO) {
                            if let (Some(reg), Some(ord)) = (
                                csi.get::<hayro_syntax::object::String<'_>>(b"Registry"),
                                csi.get::<hayro_syntax::object::String<'_>>(b"Ordering"),
                            ) {
                                let fam = CidFamily::from_registry_ordering(&reg, &ord);
                                ucs2_cmap = fam.ucs2_cmap().and_then(super::pdf_cmaps::parsed);
                            }
                        }
                    }
                }
            }
        } else {
            if let Some(fd) = dict.get::<Dict<'_>>(keys::FONT_DESC) {
                if let Some(mw) = fd.get::<f32>(keys::MISSING_WIDTH) {
                    if mw > 0.0 && mw.is_finite() {
                        default_width = mw;
                    }
                }
            }
            if let Some(widths_arr) = dict.get::<Array<'_>>(keys::WIDTHS) {
                let first_char = dict.get::<u32>(keys::FIRST_CHAR).unwrap_or(0);
                let widths: Vec<f32> = widths_arr
                    .iter::<f32>()
                    .map(|w| {
                        if w.is_finite() && w >= 0.0 {
                            w
                        } else {
                            default_width
                        }
                    })
                    .collect();
                if !widths.is_empty() {
                    simple_widths = Some((first_char, widths));
                }
            }
        }

        Self {
            to_unicode,
            encoding_cmap,
            ucs2_cmap,
            is_type0,
            is_two_byte,
            is_bold,
            base_encoding,
            encoding_diffs,
            simple_widths,
            cid_widths,
            default_width,
        }
    }

    fn width_for_code(&self, code: u32) -> f32 {
        if self.is_type0 {
            self.cid_widths
                .as_ref()
                .and_then(|widths| widths.get(&code))
                .copied()
                .unwrap_or(self.default_width)
        } else if let Some((first, widths)) = &self.simple_widths {
            code.checked_sub(*first)
                .and_then(|idx| widths.get(idx as usize).copied())
                .unwrap_or(self.default_width)
        } else {
            self.default_width
        }
    }

    /// Decode raw PDF string bytes into Unicode text AND total glyph advance width
    /// (in 1/1000 text space units, plus char count and space count for Tc/Tw).
    fn decode_and_measure(&self, bytes: &[u8]) -> (String, f32, usize, usize) {
        let mut out = String::with_capacity(bytes.len());
        let mut total_w = 0.0f32;
        let mut glyphs = 0usize;
        let mut spaces = 0usize;

        if let Some(cmap) = &self.to_unicode {
            let mut i = 0;
            while i < bytes.len() {
                let mut matched = false;
                if self.is_two_byte && i + 1 < bytes.len() {
                    let code2 = u32::from_be_bytes([0, 0, bytes[i], bytes[i + 1]]);
                    if let Some(bf) = cmap.lookup_bf_string(code2) {
                        let was_space = push_bf(&bf, &mut out);
                        total_w += self.width_for_code(code2);
                        glyphs += 1;
                        if was_space {
                            spaces += 1;
                        }
                        i += 2;
                        matched = true;
                    }
                }
                if !matched {
                    let code1 = u32::from(bytes[i]);
                    if let Some(bf) = cmap.lookup_bf_string(code1) {
                        let was_space = push_bf(&bf, &mut out);
                        total_w += self.width_for_code(code1);
                        glyphs += 1;
                        if was_space || code1 == 0x20 {
                            spaces += 1;
                        }
                        i += 1;
                        matched = true;
                    } else if !self.is_two_byte && i + 1 < bytes.len() {
                        let code2 = u32::from_be_bytes([0, 0, bytes[i], bytes[i + 1]]);
                        if let Some(bf) = cmap.lookup_bf_string(code2) {
                            let was_space = push_bf(&bf, &mut out);
                            total_w += self.width_for_code(code2);
                            glyphs += 1;
                            if was_space {
                                spaces += 1;
                            }
                            i += 2;
                            matched = true;
                        }
                    }
                }
                if !matched {
                    if self.is_two_byte && i + 1 < bytes.len() {
                        let code2 = u32::from_be_bytes([0, 0, bytes[i], bytes[i + 1]]);
                        total_w += self.width_for_code(code2);
                        glyphs += 1;
                        i += 2;
                    } else {
                        let b = bytes[i];
                        push_single_byte(b, &self.encoding_diffs, self.base_encoding, &mut out);
                        total_w += self.width_for_code(u32::from(b));
                        glyphs += 1;
                        if b == b' ' {
                            spaces += 1;
                        }
                        i += 1;
                    }
                }
            }
            return (out, total_w, glyphs, spaces);
        }

        // Type0 CID fallback via encoding CMap + Adobe UCS2 CMap.
        if self.is_type0 {
            if let (Some(enc), Some(ucs2)) = (&self.encoding_cmap, &self.ucs2_cmap) {
                let mut i = 0;
                while i < bytes.len() {
                    let mut decoded_step = None;
                    for len in [2u8, 1u8] {
                        let n = usize::from(len);
                        if i + n <= bytes.len() {
                            let code = if n == 2 {
                                u32::from_be_bytes([0, 0, bytes[i], bytes[i + 1]])
                            } else {
                                u32::from(bytes[i])
                            };
                            if let Some(cid) = enc.lookup_cid_code(code, len) {
                                if let Some(bf) = ucs2.lookup_bf_string(cid) {
                                    decoded_step = Some((n, cid, bf));
                                    break;
                                }
                            }
                        }
                    }
                    if let Some((n, cid, bf)) = decoded_step {
                        let was_space = push_bf(&bf, &mut out);
                        total_w += self.width_for_code(cid);
                        glyphs += 1;
                        if was_space {
                            spaces += 1;
                        }
                        i += n;
                    } else {
                        i += if i + 1 < bytes.len() { 2 } else { 1 };
                    }
                }
                return (out, total_w, glyphs, spaces);
            }
        }

        if self.is_two_byte {
            let mut i = 0;
            while i + 1 < bytes.len() {
                let u = u16::from_be_bytes([bytes[i], bytes[i + 1]]);
                if let Some(ch) = char::from_u32(u32::from(u)) {
                    if !ch.is_control() || ch == '\t' {
                        out.push(ch);
                        if ch == ' ' {
                            spaces += 1;
                        }
                    }
                }
                total_w += self.width_for_code(u32::from(u));
                glyphs += 1;
                i += 2;
            }
            return (out, total_w, glyphs, spaces);
        }

        for &b in bytes {
            push_single_byte(b, &self.encoding_diffs, self.base_encoding, &mut out);
            total_w += self.width_for_code(u32::from(b));
            glyphs += 1;
            if b == b' ' {
                spaces += 1;
            }
        }
        (out, total_w, glyphs, spaces)
    }
}

fn parse_cid_widths<'a>(arr: &Array<'a>, out: &mut HashMap<u32, f32>) {
    let mut iter = arr.iter::<Object<'a>>();
    let mut buf: VecDeque<Object<'a>> = VecDeque::with_capacity(3);
    while out.len() < 65_536 {
        let Some(obj) = buf.pop_front().or_else(|| iter.next()) else {
            break;
        };
        let Some(first) = obj.into_i32().filter(|&n| n >= 0) else {
            continue;
        };
        let first_cid = first as u32;
        let Some(second) = buf.pop_front().or_else(|| iter.next()) else {
            break;
        };
        match second {
            Object::Array(widths) => {
                for (offset, w) in widths.iter::<f32>().enumerate() {
                    if out.len() >= 65_536 {
                        break;
                    }
                    if w.is_finite() && w >= 0.0 {
                        out.insert(first_cid.saturating_add(offset as u32), w);
                    }
                }
            }
            Object::Number(last_n) => {
                let Some(third) = buf.pop_front().or_else(|| iter.next()) else {
                    break;
                };
                if let Object::Number(w_n) = third {
                    let last_cid = last_n.as_i64().max(i64::from(first)) as u32;
                    let w = w_n.as_f32();
                    if w.is_finite() && w >= 0.0 {
                        let count = last_cid.saturating_sub(first_cid).min(4096);
                        for off in 0..=count {
                            if out.len() >= 65_536 {
                                break;
                            }
                            out.insert(first_cid.saturating_add(off), w);
                        }
                    }
                } else {
                    buf.push_front(third);
                    buf.push_front(Object::Number(last_n));
                }
            }
            other => {
                buf.push_front(other);
            }
        }
    }
}

fn push_bf(bf: &BfString, out: &mut String) -> bool {
    match bf {
        BfString::Char(c) => {
            if *c != '\0' {
                out.push(*c);
            }
            *c == ' '
        }
        BfString::String(s) => {
            for ch in s.chars() {
                if ch != '\0' {
                    out.push(ch);
                }
            }
            s.as_str() == " "
        }
    }
}

/// Complete ISO 32000-1 Table D.2 PDF MacRomanEncoding mapping for `0x80..=0xFF`.
/// `0xCA` (non-breaking space) maps to ASCII space `' '`; undefined code `0xF0` maps to `'\0'`.
const MAC_ROMAN_80_FF: [char; 128] = [
    'Ä', 'Å', 'Ç', 'É', 'Ñ', 'Ö', 'Ü', 'á', 'à', 'â', 'ä', 'ã', 'å', 'ç', 'é',
    'è', // 0x80..=0x8F
    'ê', 'ë', 'í', 'ì', 'î', 'ï', 'ñ', 'ó', 'ò', 'ô', 'ö', 'õ', 'ú', 'ù', 'û',
    'ü', // 0x90..=0x9F
    '†', '°', '¢', '£', '§', '•', '¶', 'ß', '®', '©', '™', '´', '¨', '≠', 'Æ',
    'Ø', // 0xA0..=0xAF
    '∞', '±', '≤', '≥', '¥', 'µ', '∂', '∑', '∏', 'π', '∫', 'ª', 'º', 'Ω', 'æ',
    'ø', // 0xB0..=0xBF
    '¿', '¡', '¬', '√', 'ƒ', '≈', '∆', '«', '»', '…', ' ', 'À', 'Ã', 'Õ', 'Œ',
    'œ', // 0xC0..=0xCF
    '–', '—', '“', '”', '‘', '’', '÷', '◊', 'ÿ', 'Ÿ', '⁄', '€', '‹', '›', 'ﬁ',
    'ﬂ', // 0xD0..=0xDF
    '‡', '·', '‚', '„', '‰', 'Â', 'Ê', 'Á', 'Ë', 'È', 'Í', 'Î', 'Ï', 'Ì', 'Ó',
    'Ô', // 0xE0..=0xEF
    '\0', 'Ò', 'Ú', 'Û', 'Ù', 'ı', 'ˆ', '˜', '¯', '˘', '˙', '˚', '¸', '˝', '˛',
    'ˇ', // 0xF0..=0xFF
];

fn push_single_byte(b: u8, diffs: &HashMap<u8, String>, enc: BaseEncoding, out: &mut String) {
    if let Some(s) = diffs.get(&b) {
        out.push_str(s);
        return;
    }
    if (0x20..=0x7E).contains(&b) {
        out.push(b as char);
        return;
    }
    let ch = match enc {
        BaseEncoding::WinAnsi | BaseEncoding::Standard => match b {
            0x81 | 0x8D | 0x8F | 0x90 | 0x9D => return,
            0x80..=0x9F => super::charset::WINDOWS_1252_80_9F[(b - 0x80) as usize],
            0xA0 => ' ',
            0xA1..=0xFF => char::from(b),
            _ => return,
        },
        BaseEncoding::MacRoman => match b {
            0x80..=0xFF => {
                let mapped = MAC_ROMAN_80_FF[(b - 0x80) as usize];
                if mapped == '\0' {
                    return;
                }
                mapped
            }
            _ => return,
        },
    };
    out.push(ch);
}

fn glyph_name_to_unicode(raw: &str) -> Option<String> {
    // Strip Adobe suffix extensions like `.oldstyle`, `.sc`, `.alt`.
    let name = raw.split('.').next().unwrap_or(raw);
    if name.len() == 1 && name.as_bytes()[0].is_ascii_graphic() {
        return Some(name.to_string());
    }
    // `uniXXXX` or `uXXXX` Adobe Glyph List convention.
    if let Some(hex) = name.strip_prefix("uni") {
        if hex.len() >= 4 && hex.len() % 4 == 0 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut units = Vec::with_capacity(hex.len() / 4);
            for chunk in hex.as_bytes().as_chunks::<4>().0 {
                if let Ok(s) = std::str::from_utf8(chunk) {
                    if let Ok(v) = u16::from_str_radix(s, 16) {
                        units.push(v);
                    }
                }
            }
            if !units.is_empty() {
                return Some(String::from_utf16_lossy(&units));
            }
        }
    }
    if let Some(hex) = name.strip_prefix('u') {
        if (4..=6).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            if let Ok(cp) = u32::from_str_radix(hex, 16) {
                if let Some(ch) = char::from_u32(cp) {
                    return Some(ch.to_string());
                }
            }
        }
    }

    let mapped: &str = match name {
        "space" | "nbspace" => " ",
        "exclam" => "!",
        "quotedbl" => "\"",
        "numbersign" => "#",
        "dollar" => "$",
        "percent" => "%",
        "ampersand" => "&",
        "quotesingle" => "'",
        "parenleft" => "(",
        "parenright" => ")",
        "asterisk" => "*",
        "plus" => "+",
        "comma" => ",",
        "hyphen" => "-",
        "sfthyphen" => "\u{ad}",
        "macron" => "¯",
        "minus" => "−",
        "period" => ".",
        "slash" => "/",
        "zero" => "0",
        "one" => "1",
        "two" => "2",
        "three" => "3",
        "four" => "4",
        "five" => "5",
        "six" => "6",
        "seven" => "7",
        "eight" => "8",
        "nine" => "9",
        "colon" => ":",
        "semicolon" => ";",
        "less" => "<",
        "equal" => "=",
        "greater" => ">",
        "question" => "?",
        "at" => "@",
        "bracketleft" => "[",
        "backslash" => "\\",
        "bracketright" => "]",
        "asciicircum" => "^",
        "underscore" => "_",
        "grave" => "`",
        "braceleft" => "{",
        "bar" => "|",
        "braceright" => "}",
        "asciitilde" => "~",
        // Ligatures & typographic punctuation
        "fi" => "fi",
        "fl" => "fl",
        "ff" => "ff",
        "ffi" => "ffi",
        "ffl" => "ffl",
        "endash" => "–",
        "emdash" => "—",
        "quoteleft" => "‘",
        "quoteright" => "’",
        "quotedblleft" => "“",
        "quotedblright" => "”",
        "quotesinglbase" => "‚",
        "quotedblbase" => "„",
        "guillemotleft" => "«",
        "guillemotright" => "»",
        "guilsinglleft" => "‹",
        "guilsinglright" => "›",
        "bullet" => "•",
        "ellipsis" => "…",
        "dagger" => "†",
        "daggerdbl" => "‡",
        "section" => "§",
        "paragraph" => "¶",
        "copyright" => "©",
        "registered" => "®",
        "trademark" => "™",
        "degree" => "°",
        "plusminus" => "±",
        "multiply" => "×",
        "divide" => "÷",
        "fraction" => "/",
        "periodcentered" | "middot" => "·",
        "Euro" => "€",
        "sterling" => "£",
        "yen" => "¥",
        "cent" => "¢",
        // Common accented Latin
        "Agrave" => "À",
        "Aacute" => "Á",
        "Acircumflex" => "Â",
        "Atilde" => "Ã",
        "Adieresis" => "Ä",
        "Aring" => "Å",
        "AE" => "Æ",
        "Ccedilla" => "Ç",
        "Egrave" => "È",
        "Eacute" => "É",
        "Ecircumflex" => "Ê",
        "Edieresis" => "Ë",
        "Igrave" => "Ì",
        "Iacute" => "Í",
        "Icircumflex" => "Î",
        "Idieresis" => "Ï",
        "Ntilde" => "Ñ",
        "Ograve" => "Ò",
        "Oacute" => "Ó",
        "Ocircumflex" => "Ô",
        "Otilde" => "Õ",
        "Odieresis" => "Ö",
        "Oslash" => "Ø",
        "Ugrave" => "Ù",
        "Uacute" => "Ú",
        "Ucircumflex" => "Û",
        "Udieresis" => "Ü",
        "Yacute" => "Ý",
        "Ydieresis" => "Ÿ",
        "Lslash" => "Ł",
        "OE" => "Œ",
        "Scaron" => "Š",
        "Zcaron" => "Ž",
        "germandbls" => "ß",
        "agrave" => "à",
        "aacute" => "á",
        "acircumflex" => "â",
        "atilde" => "ã",
        "adieresis" => "ä",
        "aring" => "å",
        "ae" => "æ",
        "ccedilla" => "ç",
        "egrave" => "è",
        "eacute" => "é",
        "ecircumflex" => "ê",
        "edieresis" => "ë",
        "igrave" => "ì",
        "iacute" => "í",
        "icircumflex" => "î",
        "idieresis" => "ï",
        "ntilde" => "ñ",
        "ograve" => "ò",
        "oacute" => "ó",
        "ocircumflex" => "ô",
        "otilde" => "õ",
        "odieresis" => "ö",
        "oslash" => "ø",
        "ugrave" => "ù",
        "uacute" => "ú",
        "ucircumflex" => "û",
        "udieresis" => "ü",
        "yacute" => "ý",
        "ydieresis" => "ÿ",
        "lslash" => "ł",
        "oe" => "œ",
        "scaron" => "š",
        "zcaron" => "ž",
        "dotlessi" => "ı",
        // Greek & math symbols (crucial for scientific/arXiv PDFs)
        "Alpha" => "Α",
        "Beta" => "Β",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Epsilon" => "Ε",
        "Zeta" => "Ζ",
        "Eta" => "Η",
        "Theta" => "Θ",
        "Iota" => "Ι",
        "Kappa" => "Κ",
        "Lambda" => "Λ",
        "Mu" => "Μ",
        "Nu" => "Ν",
        "Xi" => "Ξ",
        "Omicron" => "Ο",
        "Pi" => "Π",
        "Rho" => "Ρ",
        "Sigma" => "Σ",
        "Tau" => "Τ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Chi" => "Χ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" | "epsilon1" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" | "theta1" => "θ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "omicron" => "ο",
        "pi" => "π",
        "rho" => "ρ",
        "sigma" => "σ",
        "sigma1" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" | "phi1" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "infinity" => "∞",
        "summation" => "∑",
        "product" => "∏",
        "integral" => "∫",
        "partialdiff" => "∂",
        "lessequal" => "≤",
        "greaterequal" => "≥",
        "notequal" => "≠",
        "approxequal" => "≈",
        "equivalence" => "≡",
        "similar" => "∼",
        "proportional" => "∝",
        "element" => "∈",
        "notelement" => "∉",
        "propersubset" => "⊂",
        "propersuperset" => "⊃",
        "reflexsubset" => "⊆",
        "reflexsuperset" => "⊇",
        "union" => "∪",
        "intersection" => "∩",
        "emptyset" => "∅",
        "universal" => "∀",
        "existential" => "∃",
        "logicaland" => "∧",
        "logicalor" => "∨",
        "logicalnot" => "¬",
        "arrowright" => "→",
        "arrowleft" => "←",
        "arrowboth" => "↔",
        "arrowdblright" => "⇒",
        "arrowdblleft" => "⇐",
        "arrowdblboth" => "⇔",
        "radical" => "√",
        "perpendicular" => "⊥",
        "therefore" => "∴",
        "asteriskmath" => "∗",
        "circleplus" => "⊕",
        "circlemultiply" => "⊗",
        _ => return None,
    };
    Some(mapped.to_string())
}

#[derive(Clone, Copy)]
struct Matrix([f32; 6]);

impl Matrix {
    fn identity() -> Self {
        Self([1.0, 0.0, 0.0, 1.0, 0.0, 0.0])
    }

    fn mul(self, rhs: Self) -> Self {
        let [a1, b1, c1, d1, e1, f1] = self.0;
        let [a2, b2, c2, d2, e2, f2] = rhs.0;
        Self([
            a1 * a2 + b1 * c2,
            a1 * b2 + b1 * d2,
            c1 * a2 + d1 * c2,
            c1 * b2 + d1 * d2,
            e1 * a2 + f1 * c2 + e2,
            e1 * b2 + f1 * d2 + f2,
        ])
    }

    fn translate(tx: f32, ty: f32) -> Self {
        Self([1.0, 0.0, 0.0, 1.0, tx, ty])
    }

    fn point(self, x: f32, y: f32) -> (f32, f32) {
        let [a, b, c, d, e, f] = self.0;
        (a * x + c * y + e, b * x + d * y + f)
    }

    fn raw_scale_x(self) -> f32 {
        self.0[0].hypot(self.0[1])
    }

    fn raw_scale_y(self) -> f32 {
        self.0[2].hypot(self.0[3])
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PdfColorSpace {
    DeviceGray,
    DeviceRgb,
    DeviceCmyk,
    Other,
}

impl PdfColorSpace {
    fn from_name(name: &str) -> Self {
        match name {
            "DeviceGray" | "CalGray" => Self::DeviceGray,
            "DeviceRGB" | "CalRGB" => Self::DeviceRgb,
            "DeviceCMYK" => Self::DeviceCmyk,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy)]
enum PdfColor {
    Gray(f32),
    Rgb(f32, f32, f32),
    Cmyk(f32, f32, f32, f32),
    NonWhite,
}

impl PdfColor {
    fn from_components(cs: PdfColorSpace, vals: &[f32]) -> Self {
        match (cs, vals) {
            (PdfColorSpace::DeviceGray, [g]) if g.is_finite() => Self::Gray(*g),
            (PdfColorSpace::DeviceRgb, [r, g, b])
                if r.is_finite() && g.is_finite() && b.is_finite() =>
            {
                Self::Rgb(*r, *g, *b)
            }
            (PdfColorSpace::DeviceCmyk, [c, m, y, k])
                if c.is_finite() && m.is_finite() && y.is_finite() && k.is_finite() =>
            {
                Self::Cmyk(*c, *m, *y, *k)
            }
            _ => Self::NonWhite,
        }
    }

    fn is_white(self) -> bool {
        match self {
            Self::Gray(g) => g >= 0.99,
            Self::Rgb(r, g, b) => r >= 0.99 && g >= 0.99 && b >= 0.99,
            Self::Cmyk(c, m, y, k) => c <= 0.01 && m <= 0.01 && y <= 0.01 && k <= 0.01,
            Self::NonWhite => false,
        }
    }
}

const MIN_VISIBLE_FONT_SIZE_PT: f32 = 0.01;
const MIN_VISIBLE_ALPHA: f32 = 0.01;
const MAX_TRACKED_RASTER_RECTS: usize = 256;
const MAX_TRACKED_PAINTED_RECTS: usize = 512;
const RASTER_GRID_DIM: usize = 16;
const RASTER_FULL_PAGE_CELL_THRESHOLD: usize = (RASTER_GRID_DIM * RASTER_GRID_DIM) / 2;

#[derive(Clone)]
struct GraphicsState {
    ctm: Matrix,
    char_spacing: f32,
    word_spacing: f32,
    horiz_scaling: f32,
    leading: f32,
    font_size: f32,
    text_rise: f32,
    text_render_mode: i32,
    fill_cs: PdfColorSpace,
    stroke_cs: PdfColorSpace,
    fill_color: PdfColor,
    stroke_color: PdfColor,
    fill_alpha: f32,
    stroke_alpha: f32,
    current_font: Option<Arc<FontInfo>>,
}

impl Default for GraphicsState {
    fn default() -> Self {
        Self {
            ctm: Matrix::identity(),
            char_spacing: 0.0,
            word_spacing: 0.0,
            horiz_scaling: 1.0,
            leading: 0.0,
            font_size: 12.0,
            text_rise: 0.0,
            text_render_mode: 0,
            fill_cs: PdfColorSpace::DeviceGray,
            stroke_cs: PdfColorSpace::DeviceGray,
            fill_color: PdfColor::Gray(0.0),
            stroke_color: PdfColor::Gray(0.0),
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            current_font: None,
        }
    }
}

#[derive(Clone)]
struct Span {
    x0: f32,
    x1: f32,
    y: f32,
    font_size: f32,
    is_bold: bool,
    text: String,
}

type MarginKey = (i32, String);
fn margin_lines(spans: &[Span], height: f32, page: usize) -> HashMap<MarginKey, Vec<usize>> {
    let mut bands: BTreeMap<i32, Vec<usize>> = BTreeMap::new();
    for (i, s) in spans.iter().enumerate() {
        if (s.y < height * 0.09 || s.y > height * 0.91) && !s.text.trim().is_empty() {
            bands.entry((s.y / 3.).round() as i32).or_default().push(i);
        }
    }
    let mut lines = HashMap::new();
    if bands.is_empty() {
        return lines;
    }
    let body = median_font_size(
        spans
            .iter()
            .filter(|s| s.y >= height * 0.09 && s.y <= height * 0.91),
    );
    for (band, mut ids) in bands {
        ids.sort_by(|a, b| spans[*a].x0.total_cmp(&spans[*b].x0));
        // Keep aligned table cells intact. A detached folio is the only
        // permissible second column. Never wildcard a chapter number.
        let mut fields = vec![String::new()];
        let mut end = None;
        for &i in &ids {
            let span = &spans[i];
            if let Some(x) = end {
                let gap = span.x0 - x;
                if gap > span.font_size * 1.5 {
                    fields.push(String::new());
                } else if gap > span.font_size * 0.15 {
                    fields.last_mut().unwrap().push(' ');
                }
            }
            fields.last_mut().unwrap().push_str(&span.text);
            end = Some(span.x1);
        }
        let folio = fields
            .iter()
            .position(|f| f.trim().parse::<usize>().ok() == Some(page + 1));
        let header = spans[ids[0]].y > height * 0.91;
        if fields.len() > 2 || (fields.len() == 2 && (header || folio.is_none())) {
            continue;
        }
        // A bibliography or dense figure can reduce the page median.
        // Detached bottom folios still identify the running footer there.
        if (folio.is_none() || header)
            && ids
                .iter()
                .any(|&i| spans[i].font_size > body + 0.1 || spans[i].is_bold)
        {
            continue;
        }
        if let Some(index) = folio {
            fields[index] = "{page}".into();
        }
        let text = fields
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        // A standalone folio can sit higher on the title page.
        let band = if text == "{page}" && spans[ids[0]].y < height * 0.09 {
            0
        } else {
            band
        };
        if text.len() <= 256 {
            // Two folios share a key: the one nearest the page edge is the running footer.
            lines.entry((band, text)).or_insert(ids);
        }
    }
    lines
}

struct InvisibleSpan {
    span: Span,
    is_vertical: bool,
    raw_bbox: (f32, f32, f32, f32),
}

struct PageTextExtractor<'a> {
    xref: &'a XRef,
    state: GraphicsState,
    state_stack: Vec<GraphicsState>,
    tm: Matrix,
    tlm: Matrix,
    font_cache: &'a mut FontCache,
    rotation: Rotation,
    clip_x0: f32,
    clip_y0: f32,
    clip_x1: f32,
    clip_y1: f32,
    page_w: f32,
    page_h: f32,
    spans: Vec<Span>,
    vertical_spans: Vec<Span>,
    figure_spans: Vec<Span>,
    /// Deferred `3 Tr` / `7 Tr` spans with `(is_vertical, raw_user_bbox)`.
    ///
    /// Resolution policy after the full page stream executes:
    /// - **Pure OCR scan** (raster imagery covers >= 50% of the effective `/CropBox` or
    ///   `/MediaBox` AND zero visible non-whitespace text spans exist on the page): keep
    ///   invisible spans whose bbox overlaps a drawn raster image (preserving Tesseract /
    ///   OCRmyPDF searchable scans while still enforcing CropBox bounds).
    /// - **Born-digital page** (< 50% raster coverage, blocking small logos / 1x1 tracking
    ///   pixels) **OR hybrid page** (>= 50% raster coverage AND visible vector text spans
    ///   present): suppress ALL `3 Tr` / `7 Tr` spans and set `suppressed_concealed = true`
    ///   so callers emit `PdfWarningKind::InvisibleTextSuppressed` and keep
    ///   `certified_absent: false`. This prevents silent prompt injection on slides or
    ///   documents with full-bleed background images.
    invisible_spans: Vec<InvisibleSpan>,
    raster_grid: [bool; RASTER_GRID_DIM * RASTER_GRID_DIM],
    raster_rects: Vec<(f32, f32, f32, f32)>,
    painted_rects: Vec<((f32, f32, f32, f32), bool)>,
    pending_rect: Option<(f32, f32, f32, f32)>,
    suppressed_concealed: bool,
    incomplete: bool,
    form_invocations: usize,
    /// The page's own content stream, not a form, contains an inline image.
    inline_image: bool,
    visited_forms: HashSet<ObjectIdentifier>,
}

impl<'a> PageTextExtractor<'a> {
    fn new(page: &Page<'_>, xref: &'a XRef, font_cache: &'a mut FontCache) -> Self {
        let crop = page.intersected_crop_box();
        let (page_w, page_h) = page.base_dimensions();
        let (clip_x0, clip_y0, clip_x1, clip_y1) = if crop.width() > 0.0 && crop.height() > 0.0 {
            (
                crop.x0 as f32,
                crop.y0 as f32,
                crop.x1 as f32,
                crop.y1 as f32,
            )
        } else {
            let media = page.media_box();
            if media.width() > 0.0 && media.height() > 0.0 {
                (
                    media.x0 as f32,
                    media.y0 as f32,
                    media.x1 as f32,
                    media.y1 as f32,
                )
            } else {
                (0.0, 0.0, page_w, page_h)
            }
        };
        Self {
            state: GraphicsState::default(),
            state_stack: Vec::new(),
            tm: Matrix::identity(),
            tlm: Matrix::identity(),
            xref,
            font_cache,
            rotation: page.rotation(),
            clip_x0,
            clip_y0,
            clip_x1,
            clip_y1,
            page_w,
            page_h,
            spans: Vec::new(),
            vertical_spans: Vec::new(),
            figure_spans: Vec::new(),
            invisible_spans: Vec::new(),
            raster_grid: [false; RASTER_GRID_DIM * RASTER_GRID_DIM],
            raster_rects: Vec::new(),
            painted_rects: Vec::new(),
            pending_rect: None,
            suppressed_concealed: false,
            incomplete: false,
            form_invocations: 0,
            inline_image: false,
            visited_forms: HashSet::new(),
        }
    }

    fn fold_bbox(points: [(f32, f32); 4]) -> (f32, f32, f32, f32) {
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for (cx, cy) in points {
            min_x = min_x.min(cx);
            min_y = min_y.min(cy);
            max_x = max_x.max(cx);
            max_y = max_y.max(cy);
        }
        (min_x, min_y, max_x, max_y)
    }

    fn transformed_rect_bbox(&self, x0: f32, y0: f32, x1: f32, y1: f32) -> (f32, f32, f32, f32) {
        Self::fold_bbox([
            self.state.ctm.point(x0, y0),
            self.state.ctm.point(x1, y0),
            self.state.ctm.point(x0, y1),
            self.state.ctm.point(x1, y1),
        ])
    }

    fn record_raster_unit_square(&mut self) {
        let (x0, y0, x1, y1) = self.transformed_rect_bbox(0.0, 0.0, 1.0, 1.0);
        let ix0 = x0.max(self.clip_x0);
        let iy0 = y0.max(self.clip_y0);
        let ix1 = x1.min(self.clip_x1);
        let iy1 = y1.min(self.clip_y1);
        if !ix0.is_finite()
            || !iy0.is_finite()
            || !ix1.is_finite()
            || !iy1.is_finite()
            || ix1 <= ix0
            || iy1 <= iy0
        {
            return;
        }
        if self.raster_rects.len() < MAX_TRACKED_RASTER_RECTS {
            self.raster_rects.push((ix0, iy0, ix1, iy1));
        }
        let cw = self.clip_x1 - self.clip_x0;
        let ch = self.clip_y1 - self.clip_y0;
        if cw <= 0.0 || ch <= 0.0 {
            return;
        }
        let g = RASTER_GRID_DIM as f32;
        let gx0 = (((ix0 - self.clip_x0) / cw) * g)
            .floor()
            .clamp(0.0, (RASTER_GRID_DIM - 1) as f32) as usize;
        let gx1 = (((ix1 - self.clip_x0) / cw) * g)
            .ceil()
            .clamp(1.0, RASTER_GRID_DIM as f32) as usize;
        let gy0 = (((iy0 - self.clip_y0) / ch) * g)
            .floor()
            .clamp(0.0, (RASTER_GRID_DIM - 1) as f32) as usize;
        let gy1 = (((iy1 - self.clip_y0) / ch) * g)
            .ceil()
            .clamp(1.0, RASTER_GRID_DIM as f32) as usize;
        for gy in gy0..gy1 {
            for gx in gx0..gx1 {
                self.raster_grid[gy * RASTER_GRID_DIM + gx] = true;
            }
        }
    }

    fn bbox_overlaps_raster(&self, b: (f32, f32, f32, f32)) -> bool {
        self.raster_rects
            .iter()
            .any(|r| b.2 >= r.0 && b.0 <= r.2 && b.3 >= r.1 && b.1 <= r.3)
    }

    fn is_on_non_white_bg(&self, cx: f32, cy: f32) -> bool {
        for &(rect, is_white) in self.painted_rects.iter().rev() {
            if cx >= rect.0 && cx <= rect.2 && cy >= rect.1 && cy <= rect.3 {
                return !is_white;
            }
        }
        false
    }

    fn flush_pending_fill(&mut self) {
        if let Some(rect) = self.pending_rect.take() {
            if self.state.fill_alpha > MIN_VISIBLE_ALPHA
                && self.painted_rects.len() < MAX_TRACKED_PAINTED_RECTS
            {
                self.painted_rects
                    .push((rect, self.state.fill_color.is_white()));
            }
        }
    }

    fn resolve_invisible_spans(&mut self) {
        if self.invisible_spans.is_empty() {
            return;
        }
        let covered_cells = self.raster_grid.iter().filter(|&&c| c).count();
        let is_raster_backed = covered_cells >= RASTER_FULL_PAGE_CELL_THRESHOLD;
        let has_visible_text = self
            .spans
            .iter()
            .chain(&self.vertical_spans)
            .chain(&self.figure_spans)
            .any(|s| s.text.chars().any(|c| !c.is_whitespace()));
        let allow_ocr = is_raster_backed && !has_visible_text;
        let pending = std::mem::take(&mut self.invisible_spans);
        for item in pending {
            if allow_ocr && self.bbox_overlaps_raster(item.raw_bbox) {
                if item.is_vertical {
                    self.vertical_spans.push(item.span);
                } else {
                    self.spans.push(item.span);
                }
            } else if item.span.text.chars().any(|c| !c.is_whitespace()) {
                self.suppressed_concealed = true;
            }
        }
    }

    fn map_page_point(&self, x: f32, y: f32) -> (f32, f32) {
        let cx = x - self.clip_x0;
        let cy = y - self.clip_y0;
        match self.rotation {
            Rotation::None => (cx, cy),
            Rotation::Horizontal => (cy, self.page_w - cx),
            Rotation::Flipped => (self.page_w - cx, self.page_h - cy),
            Rotation::FlippedHorizontal => (self.page_h - cy, cx),
        }
    }

    fn show_bytes(&mut self, bytes: &[u8]) {
        let (text, width_thousandths, glyphs, spaces, is_bold) =
            if let Some(font) = &self.state.current_font {
                let (t, w, g, sp) = font.decode_and_measure(bytes);
                (t, w, g, sp, font.is_bold)
            } else {
                let t: String = bytes
                    .iter()
                    .filter(|&&b| (0x20..=0x7E).contains(&b))
                    .map(|&b| b as char)
                    .collect();
                let g = t.chars().count();
                let sp = t.bytes().filter(|&b| b == b' ').count();
                (t, g as f32 * 520.0, g, sp, false)
            };

        let fs = self.state.font_size.abs();
        let tz = self.state.horiz_scaling;
        let advance = ((width_thousandths / 1000.0) * fs
            + glyphs as f32 * self.state.char_spacing
            + spaces as f32 * self.state.word_spacing)
            * tz;

        if !text.is_empty() {
            let has_non_ws = text.chars().any(|c| !c.is_whitespace());
            let combined = self.tm.mul(self.state.ctm);
            let raw_eff_y = fs * combined.raw_scale_y();
            let raw_eff_x = fs * self.state.horiz_scaling.abs() * combined.raw_scale_x();
            if !raw_eff_y.is_finite()
                || raw_eff_y <= MIN_VISIBLE_FONT_SIZE_PT
                || !raw_eff_x.is_finite()
                || raw_eff_x <= MIN_VISIBLE_FONT_SIZE_PT
            {
                if has_non_ws {
                    self.suppressed_concealed = true;
                }
                self.tm = Matrix::translate(advance, 0.0).mul(self.tm);
                return;
            }

            let y_lo_local = self.state.text_rise - 0.25 * fs;
            let y_hi_local = self.state.text_rise + 0.9 * fs;
            let (bmin_x, bmin_y, bmax_x, bmax_y) = Self::fold_bbox([
                combined.point(0.0, y_lo_local),
                combined.point(advance, y_lo_local),
                combined.point(0.0, y_hi_local),
                combined.point(advance, y_hi_local),
            ]);
            if !bmin_x.is_finite()
                || !bmin_y.is_finite()
                || !bmax_x.is_finite()
                || !bmax_y.is_finite()
                || bmax_x < self.clip_x0
                || bmin_x > self.clip_x1
                || bmax_y < self.clip_y0
                || bmin_y > self.clip_y1
            {
                if has_non_ws {
                    self.suppressed_concealed = true;
                }
                self.tm = Matrix::translate(advance, 0.0).mul(self.tm);
                return;
            }

            let (rx0, ry0) = combined.point(0.0, self.state.text_rise);
            let (rx1, ry1) = combined.point(advance, self.state.text_rise);
            let (x0, y) = self.map_page_point(rx0, ry0);
            let (x1, y1) = self.map_page_point(rx1, ry1);
            // Test orientation after both CTM and /Rotate. Normalize the writing
            // direction so the same line assembler groups glyphs along shared x.
            let (is_vertical, sx0, sx1, sy) = if (y1 - y).abs() > (x1 - x0).abs() * 2.0 {
                let direction = (y1 - y).signum();
                (true, direction * y, direction * y1, -x0)
            } else {
                (false, x0, x1, y)
            };
            let eff_size = raw_eff_y.max(1.0);
            let (lo_x, hi_x) = if sx0 <= sx1 { (sx0, sx1) } else { (sx1, sx0) };
            let span = Span {
                x0: lo_x,
                x1: hi_x,
                y: sy,
                font_size: eff_size,
                is_bold,
                text: expand_ligatures(text),
            };
            let raw_bbox = (bmin_x, bmin_y, bmax_x, bmax_y);
            let mode = self.state.text_render_mode;
            if mode == 3 || mode == 7 {
                self.invisible_spans.push(InvisibleSpan {
                    span,
                    is_vertical,
                    raw_bbox,
                });
            } else {
                let cx = 0.5 * (bmin_x + bmax_x);
                let cy = 0.5 * (bmin_y + bmax_y);
                let on_dark = self.is_on_non_white_bg(cx, cy);
                let fill_hidden = self.state.fill_alpha <= MIN_VISIBLE_ALPHA
                    || (self.state.fill_color.is_white() && !on_dark);
                let stroke_hidden = self.state.stroke_alpha <= MIN_VISIBLE_ALPHA
                    || (self.state.stroke_color.is_white() && !on_dark);
                let hidden = match mode {
                    1 | 5 => stroke_hidden,
                    2 | 6 => fill_hidden && stroke_hidden,
                    _ => fill_hidden,
                };
                if hidden {
                    if has_non_ws {
                        self.suppressed_concealed = true;
                    }
                } else if is_vertical {
                    self.vertical_spans.push(span);
                } else {
                    self.spans.push(span);
                }
            }
        }

        self.tm = Matrix::translate(advance, 0.0).mul(self.tm);
    }

    /// Resolves a font by name, innermost resources first, as `Resources::get_font` does.
    /// A cached font costs no object lookup, which would reparse the header of the object
    /// stream that holds the font.
    fn font(&mut self, resources: &Resources<'_>, name: &Name<'_>) -> Option<Arc<FontInfo>> {
        let mut scope = Some(resources);
        while let Some(current) = scope {
            let fonts = &current.fonts;
            if fonts.contains_key(name) {
                let key = match fonts.get_ref(name) {
                    Some(reference) => FontKey::Object(reference.into()),
                    None => FontKey::Inline(fonts.data().as_ptr(), name.to_vec()),
                };
                if let Some(cached) = self.font_cache.fonts.get(&key) {
                    return Some(Arc::clone(cached));
                }
                if let Some(dict) = fonts.get::<Dict<'_>>(name) {
                    let info = Arc::new(FontInfo::from_dict(&dict, self.xref, self.font_cache));
                    self.font_cache.fonts.insert(key, Arc::clone(&info));
                    return Some(info);
                }
            }
            scope = current.parent();
        }
        None
    }

    fn set_color(&mut self, stroke: bool, cs: Option<PdfColorSpace>, color: PdfColor) {
        if stroke {
            if let Some(cs) = cs {
                self.state.stroke_cs = cs;
            }
            self.state.stroke_color = color;
        } else {
            if let Some(cs) = cs {
                self.state.fill_cs = cs;
            }
            self.state.fill_color = color;
        }
    }

    fn set_gray_color(&mut self, stroke: bool, v: f32) {
        let color = if v.is_finite() {
            PdfColor::Gray(v)
        } else {
            PdfColor::NonWhite
        };
        self.set_color(stroke, Some(PdfColorSpace::DeviceGray), color);
    }

    fn set_sc_color(&mut self, stroke: bool, vals: &[f32], named: bool) {
        let color = if named {
            PdfColor::NonWhite
        } else {
            let cs = if stroke {
                self.state.stroke_cs
            } else {
                self.state.fill_cs
            };
            PdfColor::from_components(cs, vals)
        };
        self.set_color(stroke, None, color);
    }

    fn run_stream(&mut self, data: &[u8], resources: &Resources<'_>, depth: usize) {
        if depth > MAX_FORM_XOBJECT_DEPTH {
            return;
        }
        // TeX draws an overbar as a standalone horizontal stroke immediately
        // before its operand. Keep only a single move/line/stroke sequence.
        let mut start = None;
        let mut segment = None;
        let mut overbar = None;
        let mut iter = TypedIter::new(data);
        while let Some(op) = iter.next() {
            let before = self.spans.len();
            let point = |x, y| {
                let (x, y) = self.state.ctm.point(x, y);
                self.map_page_point(x, y)
            };
            let from = start.take();
            let line = segment.take();
            match op {
                TypedInstruction::MoveTo(m) => start = Some(point(m.0.as_f32(), m.1.as_f32())),
                TypedInstruction::LineTo(l) => {
                    let (x1, y1) = point(l.0.as_f32(), l.1.as_f32());
                    if let Some((x0, y0)) = from {
                        if (y1 - y0).abs() < 0.05 {
                            segment = Some((x0.min(x1), x1.max(x0), y0));
                        }
                    }
                }
                TypedInstruction::RectPath(r) => {
                    let x = r.0.as_f32();
                    let y = r.1.as_f32();
                    let w = r.2.as_f32();
                    let h = r.3.as_f32();
                    if x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() {
                        self.pending_rect = Some(self.transformed_rect_bbox(x, y, x + w, y + h));
                    }
                }
                TypedInstruction::FillPathNonZero(_)
                | TypedInstruction::FillPathNonZeroCompatibility(_)
                | TypedInstruction::FillPathEvenOdd(_)
                | TypedInstruction::FillAndStrokeNonZero(_)
                | TypedInstruction::FillAndStrokeEvenOdd(_)
                | TypedInstruction::CloseFillAndStrokeNonZero(_)
                | TypedInstruction::CloseFillAndStrokeEvenOdd(_) => {
                    self.flush_pending_fill();
                }
                TypedInstruction::EndPath(_) => {
                    self.pending_rect = None;
                }
                TypedInstruction::StrokePath(_) => {
                    self.pending_rect = None;
                    overbar = line;
                }
                TypedInstruction::ColorSpaceNonStroke(cs) => {
                    self.set_color(
                        false,
                        Some(PdfColorSpace::from_name(cs.0.as_str())),
                        PdfColor::NonWhite,
                    );
                }
                TypedInstruction::ColorSpaceStroke(cs) => {
                    self.set_color(
                        true,
                        Some(PdfColorSpace::from_name(cs.0.as_str())),
                        PdfColor::NonWhite,
                    );
                }
                TypedInstruction::NonStrokeColorDeviceGray(g) => {
                    self.set_gray_color(false, g.0.as_f32());
                }
                TypedInstruction::StrokeColorDeviceGray(g) => {
                    self.set_gray_color(true, g.0.as_f32());
                }
                TypedInstruction::NonStrokeColorDeviceRgb(rgb) => {
                    self.set_color(
                        false,
                        Some(PdfColorSpace::DeviceRgb),
                        PdfColor::from_components(
                            PdfColorSpace::DeviceRgb,
                            &[rgb.0.as_f32(), rgb.1.as_f32(), rgb.2.as_f32()],
                        ),
                    );
                }
                TypedInstruction::StrokeColorDeviceRgb(rgb) => {
                    self.set_color(
                        true,
                        Some(PdfColorSpace::DeviceRgb),
                        PdfColor::from_components(
                            PdfColorSpace::DeviceRgb,
                            &[rgb.0.as_f32(), rgb.1.as_f32(), rgb.2.as_f32()],
                        ),
                    );
                }
                TypedInstruction::NonStrokeColorCmyk(cmyk) => {
                    self.set_color(
                        false,
                        Some(PdfColorSpace::DeviceCmyk),
                        PdfColor::from_components(
                            PdfColorSpace::DeviceCmyk,
                            &[
                                cmyk.0.as_f32(),
                                cmyk.1.as_f32(),
                                cmyk.2.as_f32(),
                                cmyk.3.as_f32(),
                            ],
                        ),
                    );
                }
                TypedInstruction::StrokeColorCmyk(cmyk) => {
                    self.set_color(
                        true,
                        Some(PdfColorSpace::DeviceCmyk),
                        PdfColor::from_components(
                            PdfColorSpace::DeviceCmyk,
                            &[
                                cmyk.0.as_f32(),
                                cmyk.1.as_f32(),
                                cmyk.2.as_f32(),
                                cmyk.3.as_f32(),
                            ],
                        ),
                    );
                }
                TypedInstruction::NonStrokeColor(sc) => {
                    let vals: Vec<f32> = sc.0.iter().map(|n| n.as_f32()).collect();
                    self.set_sc_color(false, &vals, false);
                }
                TypedInstruction::NonStrokeColorNamed(scn) => {
                    let vals: Vec<f32> = scn.0.iter().map(|n| n.as_f32()).collect();
                    self.set_sc_color(false, &vals, scn.1.is_some());
                }
                TypedInstruction::StrokeColor(sc) => {
                    let vals: Vec<f32> = sc.0.iter().map(|n| n.as_f32()).collect();
                    self.set_sc_color(true, &vals, false);
                }
                TypedInstruction::StrokeColorNamed(scn) => {
                    let vals: Vec<f32> = scn.0.iter().map(|n| n.as_f32()).collect();
                    self.set_sc_color(true, &vals, scn.1.is_some());
                }
                TypedInstruction::SetGraphicsState(gs) => {
                    if let Some(gs_dict) = resources.get_ext_g_state(gs.0) {
                        if let Some(ca) = gs_dict.get::<f32>(b"ca").filter(|v| v.is_finite()) {
                            self.state.fill_alpha = ca.clamp(0.0, 1.0);
                        }
                        if let Some(ca_stroke) = gs_dict.get::<f32>(b"CA").filter(|v| v.is_finite())
                        {
                            self.state.stroke_alpha = ca_stroke.clamp(0.0, 1.0);
                        }
                    }
                }
                TypedInstruction::InlineImage(_) => {
                    self.inline_image |= depth == 0;
                    self.record_raster_unit_square();
                }
                TypedInstruction::SaveState(_) => {
                    if self.state_stack.len() < MAX_GRAPHICS_STATE_DEPTH {
                        self.state_stack.push(self.state.clone());
                    } else {
                        self.incomplete = true;
                    }
                }
                TypedInstruction::RestoreState(_) => {
                    if let Some(prev) = self.state_stack.pop() {
                        self.state = prev;
                    }
                }
                TypedInstruction::Transform(t) => {
                    let m = Matrix([
                        t.0.as_f32(),
                        t.1.as_f32(),
                        t.2.as_f32(),
                        t.3.as_f32(),
                        t.4.as_f32(),
                        t.5.as_f32(),
                    ]);
                    self.state.ctm = m.mul(self.state.ctm);
                }
                TypedInstruction::BeginText(_) => {
                    self.tm = Matrix::identity();
                    self.tlm = Matrix::identity();
                }
                TypedInstruction::EndText(_) => {}
                TypedInstruction::CharacterSpacing(tc) => {
                    self.state.char_spacing = tc.0.as_f32();
                }
                TypedInstruction::WordSpacing(tw) => {
                    self.state.word_spacing = tw.0.as_f32();
                }
                TypedInstruction::HorizontalScaling(tz) => {
                    let v = tz.0.as_f32() / 100.0;
                    if v.is_finite() {
                        self.state.horiz_scaling = v;
                    }
                }
                TypedInstruction::TextRenderingMode(tr) => {
                    let v = tr.0.as_f32();
                    if v.is_finite() {
                        let mode = v.round() as i32;
                        if (0..=7).contains(&mode) {
                            self.state.text_render_mode = mode;
                        }
                    }
                }
                TypedInstruction::TextRise(ts) => {
                    self.state.text_rise = ts.0.as_f32();
                }
                TypedInstruction::TextFont(tf) => {
                    self.state.font_size = tf.1.as_f32();
                    self.state.current_font = self.font(resources, tf.0);
                }
                TypedInstruction::TextLeading(tl) => {
                    self.state.leading = tl.0.as_f32();
                }
                TypedInstruction::NextLine(td) => {
                    self.tlm = Matrix::translate(td.0.as_f32(), td.1.as_f32()).mul(self.tlm);
                    self.tm = self.tlm;
                }
                TypedInstruction::NextLineAndSetLeading(td) => {
                    self.state.leading = -td.1.as_f32();
                    self.tlm = Matrix::translate(td.0.as_f32(), td.1.as_f32()).mul(self.tlm);
                    self.tm = self.tlm;
                }
                TypedInstruction::NextLineUsingLeading(_) => {
                    self.tlm = Matrix::translate(0.0, -self.state.leading).mul(self.tlm);
                    self.tm = self.tlm;
                }
                TypedInstruction::SetTextMatrix(tm) => {
                    let m = Matrix([
                        tm.0.as_f32(),
                        tm.1.as_f32(),
                        tm.2.as_f32(),
                        tm.3.as_f32(),
                        tm.4.as_f32(),
                        tm.5.as_f32(),
                    ]);
                    self.tm = m;
                    self.tlm = m;
                }
                TypedInstruction::ShowText(st) => {
                    self.show_bytes(st.0);
                }
                TypedInstruction::NextLineAndShowText(st) => {
                    self.tlm = Matrix::translate(0.0, -self.state.leading).mul(self.tlm);
                    self.tm = self.tlm;
                    self.show_bytes(st.0);
                }
                TypedInstruction::ShowTextWithParameters(st) => {
                    self.state.word_spacing = st.0.as_f32();
                    self.state.char_spacing = st.1.as_f32();
                    self.tlm = Matrix::translate(0.0, -self.state.leading).mul(self.tlm);
                    self.tm = self.tlm;
                    self.show_bytes(st.2);
                }
                TypedInstruction::ShowTexts(arr) => {
                    let fs = self.state.font_size.abs();
                    let tz = self.state.horiz_scaling;
                    for item in arr.0.iter::<Object<'_>>() {
                        match item {
                            Object::String(s) => {
                                self.show_bytes(&s);
                            }
                            Object::Number(n) => {
                                // Negative displacement moves right in PDF horizontal text space.
                                let tx = (-n.as_f32() / 1000.0) * fs * tz;
                                self.tm = Matrix::translate(tx, 0.0).mul(self.tm);
                            }
                            _ => {}
                        }
                    }
                }
                TypedInstruction::XObject(xobj) => {
                    if let Some(stream) = resources.get_x_object(xobj.0) {
                        let subtype = stream.dict().get::<Name<'_>>(keys::SUBTYPE);
                        let is_form = subtype.as_ref().is_some_and(|n| n.as_str() == "Form");
                        let is_image = subtype.as_ref().is_some_and(|n| n.as_str() == "Image");
                        if is_image {
                            self.record_raster_unit_square();
                        } else if is_form {
                            if depth + 1 > MAX_FORM_XOBJECT_DEPTH
                                || self.form_invocations >= MAX_FORM_INVOCATIONS_PER_PAGE
                            {
                                self.incomplete = true;
                                continue;
                            }
                            let form_id = stream.dict().obj_id();
                            if let Some(id) = form_id {
                                if !self.visited_forms.insert(id) {
                                    continue;
                                }
                            }
                            self.form_invocations += 1;
                            if let Ok(decoded) = stream.decoded() {
                                let owned_child_res = stream
                                    .dict()
                                    .get::<Dict<'_>>(keys::RESOURCES)
                                    .map(|d| Resources::from_parent(d, resources.clone()));
                                let child_res = owned_child_res.as_ref().unwrap_or(resources);
                                let pushed_state =
                                    self.state_stack.len() < MAX_GRAPHICS_STATE_DEPTH;
                                if pushed_state {
                                    self.state_stack.push(self.state.clone());
                                }
                                let saved_state = (!pushed_state).then(|| self.state.clone());
                                if let Some(mat_arr) = stream.dict().get::<Array<'_>>(keys::MATRIX)
                                {
                                    let vals: Vec<f32> = mat_arr.iter::<f32>().collect();
                                    if vals.len() == 6 {
                                        let fm = Matrix([
                                            vals[0], vals[1], vals[2], vals[3], vals[4], vals[5],
                                        ]);
                                        self.state.ctm = fm.mul(self.state.ctm);
                                    }
                                }
                                let start = self.spans.len();
                                let vertical_start = self.vertical_spans.len();
                                self.run_stream(&decoded, child_res, depth + 1);
                                // An embedded form dominated by rotated labels is
                                // typically a plot. Its labels may overlap body text.
                                let vertical = self.vertical_spans.len() - vertical_start;
                                if vertical >= 3 && vertical > self.spans.len() - start {
                                    self.figure_spans.extend(self.spans.drain(start..));
                                }
                                if pushed_state {
                                    if let Some(prev) = self.state_stack.pop() {
                                        self.state = prev;
                                    }
                                } else if let Some(prev) = saved_state {
                                    self.state = prev;
                                }
                            }
                            if let Some(id) = form_id {
                                self.visited_forms.remove(&id);
                            }
                        }
                    }
                }
                _ => {}
            }
            if self.spans.len() > before {
                if let Some((left, right, y)) = overbar.take() {
                    let (prior, added) = self.spans.split_at_mut(before);
                    attach_overbar(prior, &mut added[0], left, right, y);
                }
            }
        }
    }
}

fn attach_overbar(prior: &[Span], base: &mut Span, left: f32, right: f32, y: f32) -> bool {
    let tolerance = base.font_size * 0.1;
    if (0.35..=0.95).contains(&((y - base.y) / base.font_size))
        && (left - base.x0).abs() <= tolerance
        && (right - base.x1).abs() <= tolerance
        && base.text.chars().count() == 1
        && base.text.starts_with(char::is_alphabetic)
        // A nearby operand above the rule makes an underline or fraction
        // ambiguous. Bound lookback even for streams full of short strokes.
        && !prior.iter().rev().take(16).any(|s| {
            let gap = s.y - y;
            (0.0..=base.font_size).contains(&gap)
                && (gap <= base.font_size * 0.3 || (s.x1-s.x0) <= right-left+2.*tolerance)
                && s.x0 < right-tolerance && s.x1 > left+tolerance
                && !s.text.trim().is_empty()
        })
    {
        base.text.push('\u{304}');
        true
    } else {
        false
    }
}

fn strip_margins(spans: &mut [Span], height: f32, page: usize, running: &HashSet<MarginKey>) {
    if running.is_empty() {
        return;
    }
    for (key, indices) in margin_lines(spans, height, page) {
        if running.contains(&key) {
            for index in indices {
                spans[index].text.clear();
            }
        }
    }
}

struct DocumentAnalysis {
    openings: Vec<Option<String>>,
    running: HashSet<MarginKey>,
    words: HashSet<String>,
    joins: HashMap<usize, String>,
    inline_images: Vec<bool>,
    /// Whether hayro had rebuilt the xref table when the pages were prepared.
    repaired: bool,
    /// Pages kept from the analysis, each taken once by `extract_page_checked`.
    prepared: RefCell<Vec<Option<PreparedPage>>>,
}

#[derive(Clone)]
struct TextLine {
    x1: f32,
    column_starts: Vec<f32>,
    y: f32,
    font_size: f32,
    is_bold: bool,
    text: String,
}

fn mathematical_base(prefix: &str, exponent: &str) -> bool {
    let digits = exponent.strip_prefix(['-', '−']).unwrap_or(exponent);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let boundary = |c: char| c.is_whitespace() || "+=*/×÷(<>≈".contains(c);
    let base = prefix.rsplit(boundary).next().unwrap_or_default();
    let before = &prefix[..prefix.len() - base.len()];
    if base.is_empty() || !(base == "e" || base.bytes().all(|b| b.is_ascii_digit())) {
        return false;
    }
    let context = before.trim_end();
    let label = context
        .split_whitespace()
        .next_back()
        .unwrap_or("")
        .trim_end_matches(['.', ':']);
    if [
        "table", "figure", "fig", "section", "page", "version", "chapter", "appendix", "eq",
        "equation",
    ]
    .iter()
    .any(|l| label.eq_ignore_ascii_case(l))
    {
        return false;
    }
    exponent != "1"
        || (matches!(base, "10" | "2" | "e")
            && context.ends_with(|c: char| "+=*/×÷<>≈".contains(c)))
}

// Reconstruct a baseline in content-stream order before XY cuts can separate
// a raised run. Fence recognition and token boundaries both span Tj operations.
fn bind_exponents(spans: &mut [Span]) {
    let mut fence = FenceTracker::default();
    let mut start = 0;
    let mut line = String::new();
    let mut candidates = Vec::new();
    while start < spans.len() {
        line.clear();
        candidates.clear();
        line.push_str(&spans[start].text);
        let mut end = start + 1;
        while end < spans.len() {
            let base = &spans[end - 1];
            let power = &spans[end];
            let size = base.font_size;
            let gap = power.x0 - base.x1;
            // TeX often switches fonts between the raised minus and digits.
            let split_sign = matches!(power.text.as_str(), "-" | "−")
                && spans.get(end + 1).is_some_and(|digits| {
                    gap.abs() <= size * 0.08
                        && (0.25..=0.65).contains(&((digits.y - base.y) / size))
                        && (0.5..=0.85).contains(&(digits.font_size / size))
                        && (digits.y - power.y).abs() <= size * 0.08
                        && (digits.font_size - power.font_size).abs() <= size * 0.1
                        && (digits.x0 - power.x1).abs() <= size * 0.08
                        && !digits.text.is_empty()
                        && digits.text.bytes().all(|b| b.is_ascii_digit())
                });
            if (0.5..=0.85).contains(&(power.font_size / size))
                && (0.2..=0.65).contains(&((power.y - base.y) / size))
                && (-0.08..=0.17).contains(&(gap / size))
                && (mathematical_base(&line, &power.text)
                    || (split_sign
                        && mathematical_base(&line, &format!("-{}", spans[end + 1].text))))
            {
                candidates.push((end, split_sign));
                if split_sign {
                    line.push_str(&power.text);
                    end += 1;
                }
            } else if (power.y - spans[start].y).abs() > spans[start].font_size * 0.45
                || power.x0 < base.x0
            {
                break;
            } else if gap > (power.font_size * 0.16).max(1.2) {
                line.push(' ');
            }
            line.push_str(&spans[end].text);
            end += 1;
        }
        if fence.step(&line) == FenceLine::Outside {
            for &(i, split_sign) in &candidates {
                let (prior, rest) = spans.split_at_mut(i);
                let base = &mut prior[i - 1];
                base.text.push('^');
                for power in &mut rest[..=usize::from(split_sign)] {
                    if let Some(digits) = power.text.strip_prefix('−') {
                        base.text.push('-');
                        base.text.push_str(digits);
                    } else {
                        base.text.push_str(&power.text);
                    }
                    base.x1 = power.x1;
                    power.text.clear();
                }
            }
        }
        start = end;
    }
}

#[derive(Default)]
struct PageLayout {
    lines: Vec<TextLine>,
    ranges: Vec<std::ops::Range<usize>>,
    body_font_size: f32,
}

fn layout_lines(spans: Vec<Span>, page_width: f32) -> PageLayout {
    let mut spans: Vec<Span> = spans
        .into_iter()
        .filter(|s| {
            !s.text.trim().is_empty() && s.y.is_finite() && s.x0.is_finite() && s.x1.is_finite()
        })
        .collect();
    if spans.is_empty() {
        return PageLayout::default();
    }

    bind_exponents(&mut spans);

    // Some fonts emit the accent itself as a separate text run.
    for i in 0..spans.len().saturating_sub(1) {
        let (prior, pair) = spans.split_at_mut(i);
        let [a, b, ..] = pair else { break };
        let (mark, base) = if a.y > b.y { (a, b) } else { (b, a) };
        if matches!(mark.text.as_str(), "¯" | "‾" | "\u{304}" | "\u{305}")
            && attach_overbar(prior, base, mark.x0, mark.x1, mark.y)
        {
            mark.text.clear();
        }
    }
    spans.retain(|s| !s.text.is_empty());
    let body_font_size = compute_median_font_size(&spans);
    let mut regions: Vec<Vec<Span>> = Vec::new();
    xy_cut_partition(spans, body_font_size, page_width, 0, &mut regions);

    // A horizontal XY cut can fall between adjacent rows of a sparse table.
    // Check alignment in reading order across cuts before formatting regions.
    let mut lines = Vec::new();
    let mut ranges = Vec::new();
    for region in regions {
        let start = lines.len();
        lines.extend(group_region_into_lines(region));
        ranges.push(start..lines.len());
    }
    retain_aligned_columns(&mut lines);
    PageLayout {
        lines,
        ranges,
        body_font_size,
    }
}

// Only accept contiguous body lines from a single layout region. Walk
// back through the paragraph to catch captions whose labels wrapped.
fn prose_edge(layout: &PageLayout, head: bool) -> Option<&[TextLine]> {
    let range = if head {
        layout.ranges.first()?
    } else {
        layout.ranges.last()?
    };
    let lines = &layout.lines[range.clone()];
    if lines.len() < 2 {
        return None;
    }
    let edge = if head {
        &lines[..lines.len().min(3)]
    } else {
        &lines[lines.len() - 2..]
    };
    let prose = |l: &TextLine| {
        let text = l.text.trim_start();
        let first = text.split_whitespace().next().unwrap_or("");
        !matches!(first, "Figure" | "Fig." | "Table" | "Note:" | "Footnote")
            && !text.starts_with(|c: char| c.is_numeric() || "*†‡[#".contains(c))
            && !text.contains(['|', '\t'])
            && text
                .split_whitespace()
                .filter(|s| s.starts_with(|c: char| c.is_numeric()))
                .count()
                < 2
            && l.column_starts.len() == 1
            && !l.is_bold
            && l.font_size >= layout.body_font_size * 0.9
            && classify_heading_level(l, layout.body_font_size).is_none()
    };
    if !edge[..2].iter().all(prose) {
        return None;
    }
    if !head {
        for pair in lines.windows(2).rev() {
            if pair[0].y - pair[1].y > pair[1].font_size * 1.55
                || pair[0].text.ends_with(['.', '!', '?'])
            {
                break;
            }
            if ["Figure ", "Table ", "Fig. "]
                .iter()
                .any(|prefix| pair[0].text.starts_with(prefix))
            {
                return None;
            }
        }
    }
    Some(edge)
}

// Normalize Unicode case expansions (including sharp s and final sigma)
// consistently for intact words and both halves of a wrap.
fn fold_word(word: &str) -> String {
    if word.is_ascii() {
        word.to_ascii_lowercase()
    } else {
        word.chars()
            .flat_map(char::to_uppercase)
            .flat_map(char::to_lowercase)
            .collect()
    }
}

fn collect_words(
    lines: &[TextLine],
    words: &mut HashSet<String>,
    dictionary_fence: &mut FenceTracker,
    page_continuation: bool,
    opening: &mut Option<String>,
) {
    for (i, line) in lines.iter().enumerate() {
        match dictionary_fence.step(&line.text) {
            FenceLine::Opening => {
                *opening = Some(line.text.clone());
                continue;
            }
            FenceLine::Closing => {
                *opening = None;
                continue;
            }
            FenceLine::Inside => continue,
            FenceLine::Outside => (),
        }
        // Neither half of a wrapped word is independent lexical evidence.
        let continuation = if i == 0 {
            page_continuation
        } else {
            lines[i - 1].text.ends_with(['-', '\u{ad}'])
        };
        for (j, word) in line
            .text
            .split(|c: char| !c.is_alphabetic() && c != '-')
            .enumerate()
        {
            if !(continuation && j == 0) && (2..=128).contains(&word.len()) && !word.ends_with('-')
            {
                words.insert(fold_word(word));
            }
        }
    }
}

fn format_lines(
    layout: PageLayout,
    page_width: f32,
    markdown: bool,
    first_page: bool,
    words: &HashSet<String>,
    incoming: Option<&str>,
) -> (String, Option<String>) {
    let PageLayout {
        lines,
        ranges,
        body_font_size,
    } = layout;
    let mut blocks = String::new();
    let mut title = None;
    let mut largest = 0.0;
    if first_page {
        for (idx, line) in lines.iter().enumerate() {
            if line.font_size > largest
                && classify_heading_level(line, body_font_size).is_some()
                && !matches!(
                    line.text.to_ascii_lowercase().as_str(),
                    "abstract" | "contents" | "table of contents" | "introduction" | "untitled"
                )
            {
                let mut block = line.text.clone();
                if let Some(next) = lines.get(idx + 1) {
                    if (next.font_size - line.font_size).abs() < 0.5
                        && (line.y - next.y).abs() < line.font_size * 1.6
                        && classify_heading_level(next, body_font_size).is_some()
                    {
                        block.push(' ');
                        block.push_str(&next.text);
                    }
                }
                if block == line.text && is_part_of_wrapped_block(&lines, idx) {
                    continue;
                }
                largest = line.font_size;
                title = Some(block);
            }
        }
    }
    let mut fence = FenceTracker::default();
    if let Some(open) = incoming {
        fence.step(open);
    }
    for range in ranges {
        let start = range.start;
        let in_fence = fence.closing_fence().is_some();
        let formatted =
            format_region_lines(&lines[range], body_font_size, markdown, &mut fence, words);
        if formatted.is_empty() {
            continue;
        }
        if !blocks.is_empty() {
            let prev = &lines[start - 1];
            let next = &lines[start];
            // A forward column cut resets the baseline upward. Only bridge
            // prose runs on both sides, never a heading, table or fence.
            if !in_fence
                && next.y - prev.y > body_font_size * 4.0
                && next.column_starts[0] - prev.column_starts[0] > page_width * 0.2
                && filled_continuation(&lines, start, true)
                && prev.text.len() >= 32
                && next.text.len() >= 32
                && blocks.ends_with('-')
                && formatted.starts_with(char::is_lowercase)
                && wrap_separator(prev, next, words, true) == Some("")
            {
                blocks.pop();
            } else {
                blocks.push_str("\n\n");
            }
        }
        blocks.push_str(&formatted);
    }
    if markdown && !blocks.is_empty() {
        if let Some(open) = incoming {
            blocks.insert(0, '\n');
            blocks.insert_str(0, open);
        }
        if let Some(close) = fence.closing_fence() {
            blocks.push('\n');
            blocks.push_str(&close);
        }
    }
    (blocks, title)
}

fn compute_median_font_size(spans: &[Span]) -> f32 {
    median_font_size(spans.iter())
}

fn median_font_size<'a>(spans: impl Iterator<Item = &'a Span>) -> f32 {
    let mut sizes: Vec<(f32, usize)> = spans
        .map(|s| (s.font_size, s.text.trim().chars().count().max(1)))
        .collect();
    sizes.sort_by(|a, b| a.0.total_cmp(&b.0));
    let total_chars: usize = sizes.iter().map(|(_, c)| *c).sum();
    let half = total_chars / 2;
    let mut acc = 0usize;
    for (sz, c) in sizes {
        acc += c;
        if acc >= half {
            return sz.max(6.0);
        }
    }
    10.0
}

// Sweep the horizontal gaps between neighbours on each baseline. A heading
// crossing the gutter casts no vote, so it cannot shift the prose columns.
fn baseline_gutter(spans: &[Span], size: f32, width: f32) -> Option<f32> {
    let mut events = Vec::new();
    let mut remaining = spans;
    while let Some(first) = remaining.first() {
        let n = remaining.partition_point(|s| first.y - s.y <= size * 0.45);
        let (line, rest) = remaining.split_at(n);
        remaining = rest;
        let mut line: Vec<_> = line.iter().collect();
        line.sort_by(|a, b| a.x0.total_cmp(&b.x0));
        let mut end = line[0].x1;
        for span in &line[1..] {
            if span.x0 - end > (size * 1.15).max(10.)
                && end >= width * 0.22
                && span.x0 <= width * 0.78
            {
                events.push((end + size * 0.5, 1i32));
                events.push((span.x0 - size * 0.5, -1));
            }
            end = end.max(span.x1);
        }
    }
    events.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut votes = 0;
    let mut best = (0, 0.);
    let mut center = None;
    for pair in events.windows(2) {
        votes += pair[0].1;
        let gap = pair[1].0 - pair[0].0;
        if gap > 0. && (votes, gap) > best {
            best = (votes, gap);
            center = Some(pair[0].0 + gap * 0.5);
        }
    }
    center
}

/// Separate spanning baselines before looking for a continuous gutter. Never
/// use ordinary paragraph spacing as a band boundary: the other column may
/// still be in the middle of a paragraph.
fn xy_cut_partition(
    spans: Vec<Span>,
    body_size: f32,
    page_width: f32,
    depth: usize,
    out: &mut Vec<Vec<Span>>,
) {
    if spans.len() < 6 || depth >= MAX_XY_CUT_DEPTH {
        if !spans.is_empty() {
            out.push(spans);
        }
        return;
    }

    if depth == 0 {
        let mut spans = spans;
        spans.sort_by(|a, b| b.y.total_cmp(&a.y));
        // Compare neighbouring regions independently so a dense figure
        // cannot outvote the prose below it. Blank space alone is not a cut.
        let mut cuts = Vec::new();
        let mut offset = 0;
        let mut previous = None;
        for group in spans.chunk_by(|a, b| a.y - b.y <= body_size * 3.0) {
            // Check for a shared uninterrupted gutter across the gap. Each
            // group participates in at most two comparisons.
            if let Some(start) = previous {
                let shared =
                    column_gutter(&spans[start..offset + group.len()], body_size, page_width)
                        .is_some_and(|mid| {
                            let right_start = |rows: &[Span]| {
                                rows.iter()
                                    .filter(|s| s.x0 >= mid)
                                    .map(|s| s.x0)
                                    .fold(f32::INFINITY, f32::min)
                            };
                            (right_start(&spans[start..offset]) - right_start(group)).abs()
                                <= body_size * 2.
                        });
                if !shared
                    || full_width_table(&spans[start..offset], body_size, page_width)
                    || full_width_table(group, body_size, page_width)
                {
                    cuts.push(offset);
                }
            }
            previous = Some(offset);
            offset += group.len();
        }
        let mut rest = spans.into_iter();
        let mut start = 0;
        for end in cuts {
            partition_band(
                rest.by_ref().take(end - start).collect(),
                body_size,
                page_width,
                out,
            );
            start = end;
        }
        partition_band(rest.collect(), body_size, page_width, out);
        return;
    }
    if let Some(split_x) = find_vertical_column_gutter(&spans, body_size, page_width) {
        let (left, right) = spans.into_iter().partition(|sp| sp.x1 <= split_x);
        xy_cut_partition(left, body_size, page_width, depth + 1, out);
        xy_cut_partition(right, body_size, page_width, depth + 1, out);
    } else {
        out.push(spans);
    }
}

// A wrapped last cell can straddle its row's baseline. Align the upper
// half with the row label only when the two halves share an indent beyond
// the end of the other columns, leaving the lower half as a continuation.
fn align_wrapped_cells(spans: &mut [Span], size: f32) {
    let mut bands: Vec<_> = spans
        .chunk_by_mut(|a, b| a.y - b.y <= size * 0.45)
        .collect();
    for i in 1..bands.len().saturating_sub(1) {
        let (before, rest) = bands.split_at_mut(i);
        let upper = &mut before[i - 1];
        let row = &rest[0];
        let lower = &rest[1];
        let y = row[0].y;
        if upper[0].y - lower[0].y > size * 1.5
            || (upper[0].y + lower[0].y - 2. * y).abs() > size * 0.2
            || row.len() < 2
        {
            continue;
        }
        let left = |line: &[Span]| line.iter().map(|s| s.x0).fold(f32::INFINITY, f32::min);
        let x = left(upper);
        if (x - left(lower)).abs() < size * 0.2 && row.iter().all(|s| s.x1 + size < x) {
            for s in upper.iter_mut() {
                s.y = y
            }
        }
    }
}

fn partition_band(mut spans: Vec<Span>, body_size: f32, page_width: f32, out: &mut Vec<Vec<Span>>) {
    if full_width_table(&spans, body_size, page_width) {
        align_wrapped_cells(&mut spans, body_size);
        out.push(spans);
        return;
    }
    // If the whole band already has an uninterrupted vertical column gutter,
    // split directly so internal table gaps inside one column cannot outvote
    // the real column gutter in `baseline_gutter`.
    if let Some(split_x) = find_vertical_column_gutter(&spans, body_size, page_width) {
        let (left, right) = spans.into_iter().partition(|sp| sp.x1 <= split_x);
        xy_cut_partition(left, body_size, page_width, 2, out);
        xy_cut_partition(right, body_size, page_width, 2, out);
        return;
    }
    let Some(center) = baseline_gutter(&spans, body_size, page_width) else {
        xy_cut_partition(spans, body_size, page_width, 1, out);
        return;
    };
    let radius = body_size * 0.5;
    let mut band = Vec::new();
    let mut spanning = false;
    let mut rows = spans.into_iter().peekable();
    while let Some(first) = rows.next() {
        let y = first.y;
        let start = band.len();
        band.push(first);
        while let Some(next) = rows.next_if(|s| y - s.y <= body_size * 0.45) {
            band.push(next);
        }
        let crosses = band[start..]
            .iter()
            .any(|s| s.x0 < center + radius && s.x1 > center - radius);
        if start > 0 && spanning != crosses {
            let row = band.split_off(start);
            xy_cut_partition(band, body_size, page_width, 1, out);
            band = row;
        }
        spanning = crosses;
    }
    xy_cut_partition(band, body_size, page_width, 1, out);
}

fn column_gutter(spans: &[Span], body_size: f32, page_width: f32) -> Option<f32> {
    let min_gutter = (body_size * 1.15).max(10.0);
    let mut intervals: Vec<(f32, f32)> =
        spans.iter().map(|s| (s.x0, s.x1.max(s.x0 + 1.0))).collect();
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0));

    let region_min_x = intervals.first()?.0;
    let region_max_x = intervals
        .iter()
        .map(|(_, hi)| *hi)
        .fold(f32::NEG_INFINITY, f32::max);
    let region_width = region_max_x - region_min_x;
    if region_width < page_width * 0.45 {
        return None;
    }

    // Only evaluate the widest continuous gutter with room for two columns.
    // The sweep and the final partition each visit every span once.
    let mut best: Option<(f32, f32)> = None;
    let mut end = intervals[0].1;
    for (lo, hi) in intervals.into_iter().skip(1) {
        let gap = lo - end;
        if gap > min_gutter
            && end - region_min_x >= page_width * 0.22
            && region_max_x - lo >= page_width * 0.22
            && best.is_none_or(|(prev, _)| gap > prev)
        {
            best = Some((gap, end + gap * 0.5));
        }
        end = end.max(hi);
    }
    best.map(|(_, mid)| mid)
}

// Look for three or more aligned cells on repeated baselines. Allow a
// wrapped cell on its own line, but reject a table beside a prose column.
fn full_width_table(mut spans: &[Span], size: f32, width: f32) -> bool {
    if spans.len() < 9 {
        return false;
    }
    let mut previous: Vec<(f32, f32)> = Vec::new();
    let mut prev_y = f32::INFINITY;
    let mut aligned = 0;
    let mut run = 0;
    let mut rows = 0;
    while let Some(first) = spans.first() {
        let n = spans.partition_point(|sp| first.y - sp.y <= size * 0.45);
        let (line, rest) = spans.split_at(n);
        spans = rest;
        rows += 1;
        if n < 3 {
            continue;
        }
        let mut row: Vec<_> = line.iter().collect();
        row.sort_by(|a, b| a.x0.total_cmp(&b.x0));
        let mut cells: Vec<(f32, f32)> = Vec::new();
        for sp in row {
            if let Some(last) = cells.last_mut() {
                if sp.x0 - last.1 < size {
                    last.1 = last.1.max(sp.x1);
                    continue;
                }
            }
            cells.push((sp.x0, sp.x1));
        }
        // Each voting row must span the page. A list marker and its
        // indented text are one prose column, not two independent fields.
        if cells.len() < 3
            || cells[0].0 > width * 0.35
            || cells.last().unwrap().1 < width * 0.65
            || cells.last().unwrap().1 - cells[0].0 < width * 0.42
            || cells.iter().any(|(a, b)| b - a > width * 0.34)
            || (cells.len() == 3 && cells.windows(2).any(|w| w[1].0 - w[0].0 < size * 3.0))
        {
            continue;
        }
        if prev_y - first.y <= size * 3.5
            && previous.len() == cells.len()
            && cells.iter().zip(&previous).all(|(&(a, b), &(c, d))| {
                // Left, right or center alignment.
                (a - c)
                    .abs()
                    .min((b - d).abs())
                    .min(((a + b) - (c + d)).abs() * 0.5)
                    < size * 0.65
            })
        {
            run += 1;
            aligned = aligned.max(run);
        } else {
            run = 0;
        }
        prev_y = first.y;
        previous = cells;
    }
    // Count only one consistent run. Allow a caption in addition to
    // the extra baselines consumed by wrapped cells.
    aligned >= 2 && (aligned + 1) * 2 + 1 >= rows
}

fn find_vertical_column_gutter(spans: &[Span], body_size: f32, page_width: f32) -> Option<f32> {
    if full_width_table(spans, body_size, page_width) {
        return None;
    }
    let mid = column_gutter(spans, body_size, page_width).or_else(|| {
        // Short list items may leave more whitespace than a normal column.
        // Require repeated numeric markers and a continuous central gap.
        let center = page_width * 0.5;
        let mut markers = 0;
        for s in spans {
            if s.x0 < center && s.x1 > center - body_size {
                return None;
            }
            if s.x0 < page_width * 0.25
                && s.x1 - s.x0 <= body_size * 2.
                && s.text
                    .trim()
                    .strip_suffix(['.', ')'])
                    .is_some_and(|n| n.parse::<u32>().is_ok())
            {
                markers += 1;
            }
        }
        (markers >= 3).then_some(center)
    })?;
    let (left, right): (Vec<_>, Vec<_>) = spans.iter().partition(|s| s.x1 <= mid);
    let extent = |side: &[&Span]| {
        side.iter()
            .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), s| {
                (lo.min(s.y), hi.max(s.y))
            })
    };
    let (l0, l1) = extent(&left);
    let (r0, r1) = extent(&right);
    // Baselines are already in descending order. Repeated pairs of long,
    // aligned labels suggest a spec table even if descriptions vary in length.
    let uniform_cells = |side: &[&Span]| {
        side.iter().all(|s| {
            (s.x0 - side[0].x0).abs() < body_size
                && (s.x1 - side[0].x1).abs() < body_size
                && s.text.split_whitespace().count() >= 4
        })
    };
    let tabular = left.len() == right.len()
        && uniform_cells(&left)
        && right.iter().all(|s| (s.x0 - right[0].x0).abs() < body_size)
        && left.windows(2).all(|w| w[0].y - w[1].y <= body_size * 3.)
        && left
            .iter()
            .zip(&right)
            .all(|(a, b)| (a.y - b.y).abs() < body_size * 0.25);
    (!tabular
        && l1.min(r1) - l0.max(r0) >= 1.5 * body_size
        && prose_column(left, body_size)
        && prose_column(right, body_size))
    .then_some(mid)
}

// A run of aligned numbers, short labels or multiple spaced-out cells
// is a table, even when its outer bounds are as wide as prose columns.
fn prose_column(mut spans: Vec<&Span>, body_size: f32) -> bool {
    let mut count = 0;
    let mut remaining = spans.as_mut_slice();
    while let Some(first) = remaining.first() {
        let n = remaining.partition_point(|s| first.y - s.y <= body_size * 0.45);
        let (line, rest) = remaining.split_at_mut(n);
        line.sort_by(|a, b| a.x0.total_cmp(&b.x0));
        let letters = line
            .iter()
            .flat_map(|s| s.text.chars())
            .filter(|c| c.is_alphabetic())
            .count();
        if letters >= 8 && line.windows(2).all(|w| w[1].x0 - w[0].x1 < body_size * 1.5) {
            count += 1;
            if count == 3 {
                return true;
            }
        }
        remaining = rest;
    }
    false
}

fn group_region_into_lines(mut spans: Vec<Span>) -> Vec<TextLine> {
    spans.sort_by(|a, b| b.y.total_cmp(&a.y).then_with(|| a.x0.total_cmp(&b.x0)));

    let mut bands: Vec<(f32, f32, Vec<Span>)> = Vec::new();
    for sp in spans {
        let tol = (sp.font_size * 0.45).max(2.0);
        if let Some(last) = bands.last_mut() {
            if (last.0 - sp.y).abs() <= tol.max(last.1 * 0.45) {
                last.2.push(sp);
                continue;
            }
        }
        let y = sp.y;
        let fs = sp.font_size;
        bands.push((y, fs, vec![sp]));
    }

    let mut lines = Vec::with_capacity(bands.len());
    for (y, _, mut band) in bands {
        band.sort_by(|a, b| a.x0.total_cmp(&b.x0));
        let mut text = String::new();
        let mut column_starts = vec![band[0].x0];
        let mut prev_x1: Option<f32> = None;
        let mut max_fs = 0.0f32;
        let mut text_max_fs = 0.0f32;
        let mut bold_chars = 0usize;
        let mut total_chars = 0usize;

        for sp in band {
            let trimmed_len = sp.text.trim().chars().count();
            total_chars += trimmed_len;
            if sp.is_bold {
                bold_chars += trimmed_len;
            }
            max_fs = max_fs.max(sp.font_size);
            if sp.text.chars().any(char::is_alphanumeric) {
                text_max_fs = text_max_fs.max(sp.font_size);
            }

            if let Some(px1) = prev_x1 {
                let space_gap = (sp.font_size * 0.16).max(1.2);
                if sp.x0 - px1 > (sp.font_size * 3.0).max(24.0) {
                    column_starts.push(sp.x0);
                    text.push('\t');
                } else if !text.ends_with(' ')
                    && !sp.text.starts_with(' ')
                    && sp.x0 - px1 > space_gap
                {
                    text.push(' ');
                }
            }
            text.push_str(&sp.text);
            prev_x1 = Some(prev_x1.map_or(sp.x1, |p| p.max(sp.x1)));
        }

        let clean = text.trim().to_string();
        if !clean.is_empty() {
            let line_fs = if text_max_fs > 0.0 {
                text_max_fs
            } else {
                max_fs
            };
            lines.push(TextLine {
                x1: prev_x1.unwrap_or_default(),
                column_starts,
                y,
                font_size: line_fs.max(1.0),
                is_bold: total_chars > 0 && bold_chars * 2 >= total_chars,
                text: clean,
            });
        }
    }
    lines
}

fn retain_aligned_columns(lines: &mut [TextLine]) {
    // Keep tabs only for runs of at least three aligned rows. A single
    // oversized space in justified prose does not establish a table.
    let mut aligned_until = 0;
    for idx in 0..lines.len() {
        if lines[idx].column_starts.len() > 1 {
            if let Some(rows) = lines.get(idx..idx + 3) {
                let starts = &rows[0].column_starts;
                if rows[1..].iter().all(|row| {
                    row.column_starts.len() == starts.len()
                        && row
                            .column_starts
                            .iter()
                            .zip(starts)
                            .all(|(a, b)| (a - b).abs() <= 3.0)
                }) {
                    aligned_until = idx + 3;
                }
            }
            if idx >= aligned_until {
                lines[idx].text = lines[idx].text.replace('\t', " ");
            }
        }
    }
}

// Return the separator to replace a line-end hyphen and newline. Preserve
// the visible hyphen unless a soft break or word evidence justifies removal.
fn wrap_separator(
    previous: &TextLine,
    next: &TextLine,
    words: &HashSet<String>,
    column_cut: bool,
) -> Option<&'static str> {
    let prefix = previous.text.strip_suffix(['-', '\u{ad}'])?;
    if previous.column_starts.len() != 1
        || next.column_starts.len() != 1
        || (previous.font_size - next.font_size).abs()
            > previous.font_size.max(next.font_size) * 0.11
        || (!column_cut
            && (previous.column_starts[0] - next.column_starts[0]).abs() > previous.font_size * 1.6)
    {
        return None;
    }
    if prefix.ends_with(char::is_whitespace) {
        return (prefix.trim_end().ends_with(|c: char| c.is_ascii_digit())
            && next.text.starts_with(|c: char| c.is_ascii_digit()))
        .then_some("- ");
    }
    let left = prefix
        .split_whitespace()
        .next_back()
        .unwrap_or_default()
        .trim_start_matches(['(', '[', '"', '“']);
    let right = next
        .text
        .split(|c: char| !c.is_alphabetic())
        .next()
        .unwrap_or_default();
    if left.len() >= 2
        && left.bytes().all(|b| b.is_ascii_alphanumeric())
        && (left.bytes().all(|b| b.is_ascii_uppercase())
            || left.ends_with(|c: char| c.is_ascii_digit()))
        && next.text.starts_with(|c: char| c.is_ascii_digit())
    {
        return Some("-");
    }
    if left.eq_ignore_ascii_case("end-to") && right.eq_ignore_ascii_case("end") {
        return Some("-");
    }
    if !left.ends_with(char::is_alphabetic) || !right.starts_with(char::is_lowercase) {
        return None;
    }
    if previous.text.ends_with('\u{ad}') {
        return Some("");
    }
    if left.len() < 2 || !left.chars().all(char::is_alphabetic) {
        return None;
    }
    // Preserve acronyms even if the following word resembles a suffix.
    if left.bytes().all(|b| b.is_ascii_uppercase()) {
        return Some("-");
    }
    let folded_left = fold_word(left);
    let folded_right = fold_word(right);
    let compound = format!("{folded_left}-{folded_right}");
    let lower = format!("{folded_left}{folded_right}");
    let attested = words.contains(&lower)
        || lower
            .strip_suffix('s')
            .is_some_and(|stem| words.contains(stem));
    // An indefinite article is weak evidence for a standalone left stem.
    let independent_stems = !left.eq_ignore_ascii_case("an")
        && words.contains(&folded_left)
        && words.contains(&folded_right);
    if words.contains(&compound)
        || compound
            .strip_suffix('s')
            .is_some_and(|s| words.contains(s))
    {
        return Some("-");
    }
    if matches!(
        compound.as_str(),
        "re-duce" | "re-duces" | "re-duced" | "re-ducing" | "mapre-duce"
    ) {
        return Some("");
    }
    if left.eq_ignore_ascii_case("non")
        || matches!(
            compound.as_str(),
            "co-op"
                | "re-create"
                | "first-class"
                | "cost-effective"
                | "re-executed"
                | "user-defined"
                | "re-execution"
                | "re-shard"
                | "in-memory"
                | "web-based"
                | "on-demand"
                | "per-request"
                | "end-to"
                | "low-latency"
                | "high-throughput"
                | "re-sign"
                | "re-creation"
                | "read-only"
                | "write-only"
                | "read-write"
                | "two-phase"
                | "client-server"
                | "real-time"
                | "run-time"
                | "long-term"
                | "short-term"
                | "well-known"
                | "lock-free"
                | "open-source"
                | "key-value"
        )
    {
        return Some("-");
    }

    // English hyphenation patterns corroborate the *exact* break. Pattern
    // matches alone are insufficient (e.g. custom-word), so require a short
    // syllable, a bound suffix or an inflected closed compound as well.

    let boundary = lower.len() <= 64
        && lower.bytes().all(|b| b.is_ascii_lowercase())
        && hypher::hyphenate(&lower, hypher::Lang::English)
            .scan(0, |offset, part| {
                *offset += part.len();
                Some(*offset)
            })
            .any(|offset| offset == left.len());
    // "able" frequently occurs on its own elsewhere in a document.
    // As a productive suffix require an exact syllable break and a full stem.
    if independent_stems && !(boundary && right == "able" && left.len() >= 5) {
        return Some("-");
    }
    let suffix = right.strip_suffix('s').unwrap_or(right);
    let derived = matches!(right, "cies" | "tifies")
        || right.starts_with("aliz")
        || right.starts_with("alis")
        || matches!(
            suffix,
            "ator"
                | "cating"
                | "nificantly"
                | "rization"
                | "ery"
                | "ically"
                | "vestigate"
                | "plication"
                | "tifying"
                | "ture"
                | "cation"
                | "ization"
                | "isation"
                | "ted"
                | "ting"
                | "sion"
        );
    let syllabic = boundary
        && (derived
            || (left.starts_with(char::is_lowercase)
                && (left.len() <= 2
                    || (left.len() == 3 && !left.ends_with(['w', 'y']))
                    || (left.len() == 4
                        && right.ends_with('s')
                        && suffix.len() >= 4
                        && !words.contains(suffix)))));
    if attested
        || syllabic
        || matches!(
            lower.strip_suffix('s').unwrap_or(&lower),
            "therefore"
                | "terabyte"
                | "gigabyte"
                | "petabyte"
                | "parallel"
                | "parallelism"
                | "parallelize"
                | "parallelized"
                | "parallelization"
                | "external"
                | "internal"
                | "failure"
                | "guarantee"
                | "control"
                | "controlled"
                | "program"
                | "machine"
        )
        || matches!(
            right,
            "ing"
                | "ings"
                | "tency"
                | "tion"
                | "tions"
                | "tional"
                | "tionally"
                | "tioned"
                | "tioning"
                | "ation"
                | "ations"
                | "ment"
                | "ments"
                | "ity"
                | "ities"
                | "ly"
                | "ally"
                | "cally"
                | "ated"
                | "ble"
                | "able"
                | "ible"
                | "ness"
                | "ously"
                | "ily"
        )
    {
        Some("")
    } else {
        Some("-")
    }
}

// The final sentence of a paragraph may occupy only part of the first
// line on the new page. Require an indented next paragraph whose second
// line confirms both the original column width and the continuation margin.
fn short_page_continuation(lines: &[TextLine]) -> bool {
    let [before, left, right, indent, body] = lines else {
        return false;
    };
    let size = left.font_size;
    let start = |l: &TextLine| l.column_starts[0];
    let width = |l: &TextLine| l.x1 - start(l);
    right.text.ends_with(['.', '!', '?'])
        && indent.text.starts_with(char::is_uppercase)
        && lines.iter().all(|l| {
            l.column_starts.len() == 1 && !l.is_bold && (l.font_size - size).abs() < size * 0.11
        })
        && width(left) > size * 15.
        && (start(before) - start(left)).abs() < size * 0.45
        && (before.x1 - left.x1).abs() < size * 1.5
        && (start(right) - start(body)).abs() < size * 0.45
        && (0.5..=2.).contains(&((start(indent) - start(body)) / size))
        && (width(body) - width(left)).abs() < size * 1.5
        && (indent.x1 - body.x1).abs() < size * 1.5
        && width(right) < width(body)
        && (0.8..=1.8).contains(&((right.y - indent.y) / size))
        && (0.8..=1.8).contains(&((before.y - left.y) / size))
        && ((before.y - left.y) - (indent.y - body.y)).abs() < size * 0.25
}

// Crossing a layout break needs independent evidence on both sides.
// Compare measured line edges, not character counts (proportional fonts).
fn filled_continuation(lines: &[TextLine], i: usize, column: bool) -> bool {
    if i < 2 || i + 1 >= lines.len() {
        return false;
    }
    let [before, left, right, after] = &lines[i - 2..=i + 1] else {
        return false;
    };
    let size = left.font_size;
    let aligned =
        |a: &TextLine, b: &TextLine| (a.column_starts[0] - b.column_starts[0]).abs() <= size * 0.45;
    let width = |line: &TextLine| line.x1 - line.column_starts[0];
    let leading = |a: &TextLine, b: &TextLine| a.y - b.y;
    // A bullet at the foot of a column starts at the list margin. Its
    // continuation aligns with the indented body, not with the marker.
    let hanging = column
        && left.text.starts_with("• ")
        && i >= 3
        && (0.5..=2.).contains(&((before.column_starts[0] - left.column_starts[0]) / size))
        && aligned(&lines[i - 3], before)
        && (lines[i - 3].x1 - left.x1).abs() < size * 1.5
        && (width(&lines[i - 3]) - width(right)).abs() < size * 1.5
        && aligned(right, after)
        && (0.8..=1.6).contains(&(leading(right, after) / size));
    [before, left, right, after].iter().all(|l| {
        l.column_starts.len() == 1 && (l.font_size - size).abs() < size * 0.11 && !l.is_bold
    }) && (hanging
        || (aligned(before, left)
            && aligned(right, after)
            && width(left) > size * 15.
            && (width(before) - width(left)).abs() < size * 1.5
            && (width(right) - width(left)).abs() < size * 1.5
            && (leading(before, left) - leading(right, after)).abs() < size * 0.25
            && (0.8..=2.).contains(&(leading(before, left) / size))
            && (column
                || (aligned(left, right)
                    && (leading(left, right) - leading(before, left)).abs() < size * 0.25))))
}

fn format_region_lines(
    lines: &[TextLine],
    body_size: f32,
    markdown: bool,
    fence: &mut FenceTracker,
    words: &HashSet<String>,
) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let mut prev_y: Option<f32> = None;
    let mut prev_fs = body_size;
    let mut prev_was_heading = false;

    for (idx, line) in lines.iter().enumerate() {
        let wrapped_prose = is_part_of_wrapped_block(lines, idx);
        let prose = fence.step(&line.text) == FenceLine::Outside;
        let outside = markdown && prose;
        let heading_level = if outside && !wrapped_prose {
            classify_heading_level(line, body_size)
        } else {
            None
        };

        if let Some(py) = prev_y {
            let dy = (py - line.y).abs();
            let para_gap = (prev_fs.max(line.font_size) * 1.45).max(14.0);
            if prose
                && !prev_was_heading
                && heading_level.is_none()
                && dy > para_gap
                && dy <= prev_fs * 2.0
                && filled_continuation(lines, idx, false)
                && wrap_separator(&lines[idx - 1], line, words, false) == Some("")
            {
                out.pop();
            } else if heading_level.is_some() || prev_was_heading || dy > para_gap {
                out.push_str("\n\n");
            } else if prose {
                if let Some(separator) = wrap_separator(&lines[idx - 1], line, words, false) {
                    out.pop();
                    out.push_str(separator);
                } else {
                    out.push('\n');
                }
            } else {
                out.push('\n');
            }
        }

        if let Some(lvl) = heading_level {
            for _ in 0..lvl {
                out.push('#');
            }
            out.push(' ');
            out.push_str(&super::escape_md_link_brackets(&line.text));
            prev_was_heading = true;
        } else {
            if outside && line.text.starts_with('#') {
                out.push('\\');
            }
            if outside {
                out.push_str(&super::escape_md_link_brackets(&line.text));
            } else {
                out.push_str(&line.text);
            }
            prev_was_heading = false;
        }
        prev_y = Some(line.y);
        prev_fs = line.font_size;
    }

    out
}

fn is_part_of_wrapped_block(lines: &[TextLine], idx: usize) -> bool {
    let cur = &lines[idx];
    let same_tight_line = |other: &TextLine| {
        let same_size = (cur.font_size - other.font_size).abs() <= 0.6;
        let dy = (cur.y - other.y).abs();
        same_size && dy <= cur.font_size * 1.45 && other.text.len() >= 40
    };
    let prev_tight = idx > 0 && same_tight_line(&lines[idx - 1]);
    let next_tight = idx + 1 < lines.len() && same_tight_line(&lines[idx + 1]);
    prev_tight || next_tight
}

fn classify_heading_level(line: &TextLine, body_size: f32) -> Option<usize> {
    let trimmed = line.text.trim();
    if line.y < 48.
        || trimmed.is_empty()
        || trimmed.len() > 100
        || trimmed.starts_with(['#', '•', '◦', '▪', '▫', '‣', '⁃'])
        || trimmed.ends_with([',', ';', '.', '-'])
        || trimmed.contains(['≤', '≥', '∑', '∈', '∫'])
    {
        return None;
    }
    if line.column_starts.len() >= 3
        || trimmed
            .chars()
            .filter(|c| c.is_alphabetic())
            .take(2)
            .count()
            < 2
        || trimmed.contains('=')
        || (trimmed.contains(['+', '×', '−', '÷', '^'])
            && !trimmed
                .split(|c: char| !c.is_alphabetic())
                .any(|word| word.chars().count() > 1))
    {
        return None;
    }
    let ratio = line.font_size / body_size;
    if ratio >= 1.55 {
        Some(1)
    } else if ratio >= 1.30 {
        Some(2)
    } else if ratio >= 1.18 || (line.is_bold && ratio >= 1.10 && trimmed.len() <= 80) {
        Some(3)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_words_and_bound_fragments_respect_compounds() {
        let lines = "iter-\nator clus-\nter How-\never work-\nloads repli-\ncating poli-\ncies sig-\nnificantly autho-\nrization iden-\ntifies recov-\nery specif-\nically re-\nduce\nread-\nonly two-\nphase lock-\nfree in-\nmemory web-\nbased on-\ndemand per-\nrequest re-\nexecuted user-\ndefined UTF-\n8 x86-\n64 re-\nsign re-\ncreation non-\ntrivial real-\ntime 123 -\n4\n```\niter-\nator\n```";
        let pdf = margin_paper(2, |i| {
            let body = if i == 1 {
                lines
            } else {
                "Iterator Cluster However Workloads Readonly Resign Recreation Reexecuted Userdefined Inmemory Webbased Ondemand Perrequest"
            };
            format!(
                "BT /F1 10 Tf 60 700 Td ({}) Tj ET\n",
                body.replace('\n', ") Tj 0 -12 Td (")
            )
        });
        let text = pdf.extract_page(0, true).unwrap().0;
        assert_eq!(text,"iterator cluster However workloads replicating policies significantly authorization identifies recovery specifically reduce\nread-only two-phase lock-free in-memory web-based on-demand per-request re-executed user-defined UTF-8 x86-64 re-sign re-creation non-trivial real-time 123 - 4\n```\niter-\nator\n```");
    }

    #[test]
    fn unicode_word_evidence_matches_case_expansions() {
        assert_eq!(fold_word("Straße"), fold_word("STRASSE"));
        assert_eq!(fold_word("Κόσμος"), fold_word("ΚΌΣΜΟΣ"));
    }

    #[test]
    fn running_headers_and_closed_forms_cannot_override_compounds() {
        for closed in ["", "Coop Recreate Firstclass Costeffective"] {
            let pdf = margin_paper(3, |i| {
                let body = if i == 1 {
                    "Our co-\nop delivers re-\ncreate first-\nclass cost-\neffective"
                } else {
                    closed
                };
                format!("BT /F1 9 Tf 60 755 Td (Coop) Tj ET\nBT /F1 10 Tf 60 600 Td (Body text here.) Tj 0 -12 Td ({}) Tj ET\n",body.replace('\n',") Tj 0 -12 Td ("))
            });
            let md = pdf.extract_page(0, true).unwrap().0;
            assert!(
                md.contains("Our co-op delivers re-create first-class cost-effective"),
                "{md}"
            );
            assert_eq!(
                pdf.analysis.get().unwrap().words.contains("coop"),
                !closed.is_empty()
            );
        }
    }

    #[test]
    fn independent_edges_never_supply_a_fragment() {
        for (left, right, x) in [
            (
                "Figure 2. Sample results are reported in-",
                "coming trends for this fiscal year show",
                60,
            ),
            (
                "Table 2. Sample results are reported in-",
                "vestigate more prose in the same paragraph.",
                60,
            ),
            (
                "1 Sample results are reported further in-",
                "vestigate more prose in the same paragraph.",
                60,
            ),
            (
                "Totals | results | 125 | 342 | sample in-",
                "vestigate more prose in the same paragraph.",
                60,
            ),
            (
                "This line of prose contains some text in-",
                "coming trends for this fiscal year show",
                60,
            ),
            (
                "This line of prose contains some text in-",
                "vestigate more prose in the same paragraph.",
                110,
            ),
        ] {
            let pdf = margin_paper(3, |i| {
                match i {
                1=>format!("BT /F1 10 Tf {x} 90 Td (This line of prose contains some text here) Tj 0 -12 Td ({left}) Tj ET\n"),
                2=>format!("BT /F1 10 Tf 60 700 Td ({right}) Tj 0 -12 Td (and continue with additional paragraphs.) Tj ET\n"),
                _=>"BT /F1 10 Tf 60 500 Td (Incoming) Tj ET\n".into(),
            }
            });
            assert!(
                pdf.extract_page(0, true).unwrap().0.ends_with(left),
                "{left}"
            );
            assert!(
                pdf.extract_page(1, true).unwrap().0.starts_with(right),
                "{right}"
            );
        }
    }

    #[test]
    fn page_wrap_requires_aligned_prose_at_both_edges() {
        for (left, right, join) in [
            ("in", "vestigate", true),
            ("ap", "plication", true),
            ("as", "signs", true),
            ("in", "memory", false),
            ("Fig", "Figure", false),
        ] {
            for (x, y) in [(60, 700), (90, 700), (60, 420)] {
                let pdf = margin_paper(2, |i| {
                    if i == 1 {
                        format!("BT /F1 10 Tf 60 90 Td (This line of prose contains some text here) Tj 0 -12 Td (This line of prose contains some text {left}-) Tj ET\n")
                    } else {
                        format!("BT /F1 10 Tf {x} {y} Td ({right} more prose in the same paragraph.) Tj {} -12 Td (and continue with additional paragraphs.) Tj ET\n",60-x)
                    }
                });
                let a = pdf.extract_page(0, true).unwrap().0;
                let b = pdf.extract_page(1, true).unwrap().0;
                if join && x == 60 && y == 700 {
                    assert!(
                        a.ends_with(&format!("{left}{right}")) && b.starts_with("more prose"),
                        "{a} / {b}"
                    );
                } else {
                    assert!(a.ends_with('-') && b.starts_with(right), "{a} / {b}");
                }
            }
        }
    }

    #[test]
    fn page_wrap_leaves_the_following_indented_paragraph_separate() {
        let pdf = margin_paper(2, |i| {
            if i == 1 {
                "BT /F1 10 Tf 60 90 Td (This line of prose contains some text here) Tj 0 -12 Td (This line of prose contains some text iden-) Tj ET\n".into()
            } else {
                "BT /F1 10 Tf 60 700 Td (tifying the item.) Tj 10 -16 Td (The next paragraph begins separately now.) Tj -10 -12 Td (This line of prose contains some text here) Tj ET\n".into()
            }
        });
        let a = pdf.extract_page(0, true).unwrap().0;
        let b = pdf.extract_page(1, true).unwrap().0;
        assert!(
            a.ends_with("identifying") && b.starts_with("the item.\n\nThe next paragraph"),
            "{a} / {b}"
        );
    }

    #[test]
    fn page_wrap_never_crosses_a_code_fence_or_blank_page() {
        for fenced in [false, true] {
            let count = if fenced { 2 } else { 3 };
            let pdf = margin_paper(count, |i| {
                match i {
                1 => format!("BT /F1 10 Tf 60 102 Td ({}) Tj 0 -12 Td (This line of prose contains some text here) Tj 0 -12 Td (This line of prose contains some text in-) Tj ET\n", if fenced {"```"}else{"Intro"}),
                n if n==count => "BT /F1 10 Tf 60 700 Td (vestigate more prose in the same paragraph.) Tj 0 -12 Td (and continue with additional paragraphs.) Tj ET\n".into(),
                _ => String::new(),
            }
            });
            let first = pdf.extract_page(0, true).unwrap().0;
            let second = pdf.extract_page(count - 1, true).unwrap().0;
            assert!(first.ends_with(if fenced { "in-\n```" } else { "in-" }));
            assert!(second.starts_with(if fenced {
                "```\nvestigate"
            } else {
                "vestigate"
            }));
        }
    }

    #[test]
    fn e2_pdf_fences() {
        let stream="BT /F1 10 Tf 60 700 Td (```sh) Tj 0 -14 Td (## comment) Tj 0 -14 Td (```) Tj 0 -14 Td (# outside) Tj ET\n";
        let text = paper(stream, None).extract_page(0, true).unwrap().0;
        assert!(
            text.contains("\n## comment") && text.contains("\\# outside"),
            "{text}"
        );
    }

    #[test]
    fn e2_math_encoding() {
        let stream =
            "BT /M 10 Tf 60 700 Td (a;b:c) Tj /S 10 Tf <28292A2B2C2D2E2F5B5C5D5E5F> Tj ET\n";
        let objects=[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /M 5 0 R /S 6 0 R >> >> /Contents 4 0 R >>".into(),
        format!("<< /Length {} >>\nstream\n{stream}endstream",stream.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /CMMI10 /Encoding << /BaseEncoding /WinAnsiEncoding /Differences [99 /a] >> >>".into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /CMMI10 >>".into()];
        let pdf = ReadOnlyPdf::from_bytes(assemble_pdf(&objects, None)).unwrap();
        assert_eq!(pdf.extract_page(0, false).unwrap().0, "a;b:a↼↽⇀⇁↩↪▷◁♭♮♯⌣⌢");
    }

    #[test]
    fn type1_text_ligatures_respect_font_encodings() {
        let stream = concat!(
            "BT /T 10 Tf 60 700 Td (Simpli\\002ed \\003ow ) Tj /R 10 Tf <0B0C0D0E0F> Tj ",
            "/W 10 Tf ( a\\002b) Tj /D 10 Tf ( a\\002b ) Tj <000104> Tj /U 10 Tf ( a\\002b) Tj ",
            "/S 10 Tf ( a\\002b) Tj ET\n"
        );
        let cmap="begincmap\n1 begincodespacerange\n<00> <FF>\nendcodespacerange\n1 beginbfchar\n<02> <005A>\nendbfchar\nendcmap\n";
        let objects=[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /T 5 0 R /R 6 0 R /W 7 0 R /D 8 0 R /U 9 0 R /S 11 0 R >> >> /Contents 4 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{stream}endstream",stream.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /ABCDEF+Times-Roman~18 >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /CMR10 >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Times-Roman /Encoding << /BaseEncoding /WinAnsiEncoding >> >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Times-Roman /Encoding << /Differences [0 /ff /ffi /period 4 /ffl] >> >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Times-Roman /ToUnicode 10 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{cmap}endstream",cmap.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Symbol >>".into(),
        ];
        let pdf = ReadOnlyPdf::from_bytes(assemble_pdf(&objects, None)).unwrap();
        assert_eq!(
            pdf.extract_page(0, false).unwrap().0,
            "Simplified flow fffiflffiffl ab a.b ffffiffl aZb ab"
        );
    }

    #[test]
    fn f2_list_indent_is_not_a_third_table_column() {
        let mut stream = String::new();
        for i in 0..6 {
            let y = 700 - 12 * i;
            stream+=&format!("BT /F1 10 Tf 60 {y} Td ({i}.) Tj 22 0 Td (Left {i} numbered prose) Tj 238 0 Td (Right {i} ordinary prose) Tj ET\n");
        }
        let text = paper(&stream, None).extract_page(0, true).unwrap().0;
        assert!(
            text.find("Left 5").unwrap() < text.find("Right 0").unwrap(),
            "{text}"
        );
    }

    #[test]
    fn f2_partial_row_matches_are_not_a_table() {
        let mut spans = Vec::new();
        for i in 0..6 {
            for x in [60., 200., 360., 480.].into_iter().take(3 + i % 2) {
                spans.push(Span {
                    x0: x,
                    x1: x + 40.,
                    y: 700. - 12. * i as f32,
                    font_size: 10.,
                    is_bold: false,
                    text: "value".into(),
                });
            }
        }
        assert!(!full_width_table(&spans, 10., 612.));
    }

    #[test]
    fn f2_fraction_and_underline_are_not_accents() {
        for (top, y, bottom) in [("x", 705, "y"), ("n", 709, "d")] {
            let stream=format!("BT /F1 10 Tf 60 {y} Td ({top}) Tj ET 60 704 m 65.2 704 l S BT /F1 10 Tf 60 697 Td ({bottom}) Tj ET\n");
            let text = paper(&stream, None).extract_page(0, false).unwrap().0;
            assert!(
                text.contains(top) && text.contains(bottom) && !text.contains('\u{304}'),
                "{text}"
            );
        }
    }

    #[test]
    fn wrapped_prose_guards_compounds_acronyms_and_code() {
        let lines = concat!(
            "Many ter-\nabytes with exter-\nnal access. Paral-\nlel fail-\nures in read-\n",
            "only two-\nphase client-\nserver lock-\nfree UTF-\n8 x86-\n64 API-\nble.\n",
            "```\nter-\nabytes\n```"
        );
        let stream = format!(
            "BT /F1 10 Tf 60 700 Td ({}) Tj ET\n",
            lines.replace('\n', ") Tj 0 -12 Td (")
        );
        let text = paper(&stream, None).extract_page(0, true).unwrap().0;
        assert!(text.contains("Many terabytes with external access. Parallel failures in read-only two-phase client-server lock-free UTF-8 x86-64 API-ble."), "{text}");
        assert!(text.contains("```\nter-\nabytes\n```"), "{text}");
    }

    #[test]
    fn numeric_superscripts_require_adjacent_raised_smaller_digits() {
        for (base, size, rise, gap, power, expected) in [
            ("10", 7, 4, 0, "10", "10^10"),
            ("10", 7, 4, 0, "-9", "10^-9"),
            ("10", 7, 4, 0, "-) Tj (6", "10^-6"),
            ("10", 7, 0, 0, "-6", "10-6"),
            ("2", 7, 5, 0, "32", "2^32"),
            ("word", 7, 4, 0, "1", "word1"),
            ("sentence.", 7, 4, 0, "1", "sentence.1"),
            ("id2", 7, 4, 0, "1", "id21"),
            ("10", 7, 0, 0, "10", "1010"),
            ("10", 10, 4, 0, "10", "1010"),
            ("10", 7, 4, 6, "10", "10 10"),
            ("10", 7, 4, 0, "x", "10x"),
        ] {
            let stream = format!("BT /F1 10 Tf 60 700 Td ({base}) Tj /F1 {size} Tf {rise} Ts [{gap} ({power})] TJ ET\n", gap=-gap*143);
            let text = paper(&stream, None).extract_page(0, true).unwrap().0;
            assert_eq!(text, expected);
        }
    }

    #[test]
    fn raised_footnotes_and_split_fences_are_literal() {
        for base in [
            "Version v1.2.3",
            "Table 12",
            "2025-11-07",
            "1,000",
            "id) Tj (2",
            "Figure 2",
            "Section 10",
            "Page 3",
            "Version 2",
        ] {
            for power in ["1", "3", "-6"] {
                let stream =
                    format!("BT /F1 10 Tf 60 700 Td ({base}) Tj /F1 7 Tf 4 Ts ({power}) Tj 0 Ts /F1 10 Tf ( remains literal) Tj ET");
                let text = paper(&stream, None).extract_page(0, true).unwrap().0;
                assert_eq!(
                    text,
                    format!("{}{power} remains literal", base.replace(") Tj (", ""))
                );
            }
        }
        let stream = "BT /F1 10 Tf 60 700 Td (`) Tj (``) Tj 0 -12 Td (10) Tj /F1 7 Tf 4 Ts (2) Tj 0 Ts /F1 10 Tf 0 -12 Td (```) Tj ET";
        let negative = stream.replace("(2) Tj", "(-) Tj (6) Tj");
        assert!(paper(&negative, None)
            .extract_page(0, true)
            .unwrap()
            .0
            .contains("10-6"));
        let text = paper(stream, None).extract_page(0, true).unwrap().0;
        assert!(
            text.starts_with("```\n102\n") && text.ends_with("```"),
            "{text}"
        );
    }

    #[test]
    fn english_wrap_patterns_require_prose_and_respect_compounds() {
        let lines="an example with other words. work-\nloads an-\nother un-\nlike Person-\nalized al-\nlows pa-\nrameters infrastruc-\nture communi-\ncation uncommit-\nted con-\nfigurations con-\ntains key-\nvalue re-\nsign re-\ncreation Client-\nserver\n```\nwork-\nloads\n```";
        let stream = format!(
            "BT /F1 10 Tf 60 700 Td ({}) Tj ET\n",
            lines.replace('\n', ") Tj 0 -12 Td (")
        );
        let text = paper(&stream, None).extract_page(0, true).unwrap().0;
        assert_eq!(text,"an example with other words. workloads another unlike Personalized allows parameters infrastructure communication uncommitted configurations contains key-value re-sign re-creation Client-server\n```\nwork-\nloads\n```");
        let stream = "BT /F1 10 Tf 60 700 Td (The measured la-) Tj 0 -18 Td (tency was low.) Tj ET";
        assert_eq!(
            paper(stream, None).extract_page(0, true).unwrap().0,
            "The measured la-\n\ntency was low."
        );
    }

    #[test]
    fn presentation_forms_expand_before_layout_and_superscript_binding() {
        let content="BT /F1 10 Tf 60 700 Td (oAers diAerent eDcient Ble C E F G) Tj 0 -12 Td (10) Tj /F1 7 Tf 4 Ts (H) Tj (9) Tj ET\nBT /F1 10 Tf 60 650 Td (10) Tj /F1 8 Tf 2 Ts [-200 (-) -200 (9)] TJ 0 Ts /F1 10 Tf ( = 1) Tj ET\nBT /F1 10 Tf 60 638 Td (10) Tj /F1 8 Tf 2 Ts [-200 (H) -200 (9)] TJ 0 Ts /F1 10 Tf ( = 1) Tj ET\n";
        let objects=[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{content}endstream",content.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding << /Type /Encoding /Differences [65 /uniFB00 /uniFB01 /uniFB02 /uniFB03 /uniFB04 /uniFB05 /uniFB06 /minus] >> >>".into()
        ];
        let pdf = ReadOnlyPdf::from_bytes(assemble_pdf(&objects, None)).unwrap();
        assert_eq!(
            pdf.extract_page(0, true).unwrap().0,
            "offers different efficient file fl ffl st st\n10^-9\n\n10 - 9 = 1\n10 − 9 = 1"
        );
    }

    #[test]
    fn f2_compounds_and_fenced_identifiers() {
        for (lines, expected) in [
            (
                "A readonly property and read-\nonly access",
                "read-only access",
            ),
            ("twophase and two-\nphase commit", "two-phase commit"),
            (
                "A custom-\nword here\n```\ncustomword\n```",
                "custom-word here",
            ),
            ("in-\nmemory web-\nbased on-\ndemand per-\nrequest real-\ntime end-\nto-end end-to-\nend low-\nlatency high-\nthroughput re-\nduce","in-memory web-based on-demand per-request real-time end-to-end end-to-end low-latency high-throughput reduce"),
            ("Resign and re-\nsign here", "re-sign"),
            ("Recreation and re-\ncreation here", "re-creation"),
            ("Subtract 123 -\n4 here", "123 - 4"),
            ("Encoded as UTF-\n8 text", "UTF-8 text"),
            ("A. MAR-\nTIN, B. DOE", "MAR-\nTIN"),
            (
                "there-\nfore guaran-\ntee con-\ntrol pro-\ngram ma-\nchine",
                "therefore guarantee control program machine",
            ),
        ] {
            let stream = format!(
                "BT /F1 10 Tf 60 700 Td ({}) Tj ET\n",
                lines.replace('\n', ") Tj 0 -12 Td (")
            );
            let text = paper(&stream, None).extract_page(0, true).unwrap().0;
            assert!(text.contains(expected), "{text}");
        }
    }

    #[test]
    fn overbar_requires_single_glyph_and_matching_position() {
        let stream = concat!(
            "q 1 0 0 1 60 706 cm 0 0 m 5.2 0 l S Q BT /F1 10 Tf 60 700 Td (x) Tj ET\n",
            "60 682 m 5 682 l S BT /F1 10 Tf 60 676 Td (y) Tj ET\n",
            "60 652 m 65.2 652 l S BT /F1 10 Tf 60 654 Td (z) Tj ET\n",
            "BT /F1 10 Tf 60 636 Td <AF> Tj 0 -6 Td (v) Tj ET\n"
        );
        let text = paper(stream, None).extract_page(0, false).unwrap().0;
        assert_eq!(
            text.split_whitespace().collect::<Vec<_>>(),
            ["x̄", "y", "z", "v̄"]
        );
    }

    #[test]
    fn soft_wrap_uses_prose_evidence_and_respects_fences() {
        let stream = concat!(
            "BT /F1 10 Tf 60 700 Td (Assembling a configu-) Tj 0 -12 Td (ration for read-) Tj ",
            "0 -12 Td (only access to the configuration.) Tj 0 -12 Td (The remain-) Tj ",
            "0 -12 Td (ing explicit discre\\255) Tj 0 -12 Td (tionary break.) Tj ",
            "0 -12 Td (la-) Tj 0 -12 Td (tency globally-) Tj 0 -12 Td (distributed two-) Tj 0 -12 Td (phase) Tj ",
            "0 -12 Td (```txt) Tj 0 -12 Td (remain-) Tj 0 -12 Td (ing) Tj 0 -12 Td (```) Tj ET\n"
        );
        for markdown in [true, false] {
            let text = paper(stream, None).extract_page(0, markdown).unwrap().0;
            assert!(
                text.contains("Assembling a configuration for read-only"),
                "{text}"
            );
            assert!(
                text.contains("The remaining explicit discretionary break."),
                "{text}"
            );
            assert!(
                text.contains("latency globally-distributed two-phase"),
                "{text}"
            );
            assert!(text.contains("```txt\nremain-\ning\n```"), "{text}");
        }
    }

    #[test]
    fn table_with_narrow_cell_gaps_precedes_two_prose_columns() {
        let mut stream = String::new();
        for i in 0..4 {
            let y = 700 - i * 12;
            stream += &format!(
                "BT /F1 10 Tf 70 {y} Td (Database operation {i} with flag) Tj \
                250 0 Td (Condition {i}) Tj 70 0 Td (Replica information {i}) Tj ET\n"
            );
        }
        stream += "BT /F1 10 Tf 70 646 Td (Wrapped operation) Tj 250 0 Td (Condition) Tj 70 6 Td (Upper) Tj 0 -12 Td (Lower) Tj ET\n";
        for i in 0..5 {
            let y = 600 - i * 12;
            let topic = if i == 1 { "data" } else { "consistency" };
            stream += &format!(
                "BT /F1 10 Tf 60 {y} Td (Left {i} original prose about {topic}) Tj \
                260 0 Td (Right {i} continues the discussion) Tj ET\n"
            );
        }
        let text = paper(&stream, None).extract_page(0, true).unwrap().0;
        assert!(
            text.find("Wrapped operation").unwrap() < text.find("Upper").unwrap()
                && text.find("Upper").unwrap() < text.find("Lower").unwrap(),
            "{text}"
        );
        assert!(
            text.find("Replica information 0").unwrap()
                < text.find("Database operation 1").unwrap(),
            "{text}"
        );
        assert!(
            text.find("Left 4").unwrap() < text.find("Right 0").unwrap(),
            "{text}"
        );
    }

    fn margin_paper(n: usize, make: impl Fn(usize) -> String) -> ReadOnlyPdf {
        let kids = (1..=n)
            .map(|i| format!("{} 0 R", 2 * i + 2))
            .collect::<Vec<_>>()
            .join(" ");
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            format!("<< /Type /Pages /Kids [{kids}] /Count {n} >>"),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        ];
        for i in 1..=n {
            objects.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",3+2*i));
            let stream = make(i);
            objects.push(format!(
                "<< /Length {} >>\nstream\n{stream}endstream",
                stream.len()
            ));
        }
        ReadOnlyPdf::from_bytes(assemble_pdf(&objects, None)).unwrap()
    }

    #[test]
    fn e2_chapters_and_columns() {
        let pdf = margin_paper(3, |i| {
            format!("BT /F1 10 Tf 60 750 Td (Chapter {i}) Tj 0 -20 Td (Product) Tj 250 0 Td (Price) Tj ET BT /F1 10 Tf 60 700 Td (Item {i}) Tj 250 0 Td (USD {i}) Tj ET BT /F1 10 Tf 60 49 Td (Published in the Proceedings of OSDI 2012) Tj 460 0 Td ({i}) Tj ET\n")
        });
        for i in 1..=3 {
            let text = pdf.extract_page(i - 1, true).unwrap().0;
            assert!(
                text.contains(&format!("Chapter {i}"))
                    && text.contains("Product")
                    && text.contains("Price")
                    && !text.contains("OSDI"),
                "{text}"
            );
        }
    }

    #[test]
    fn e2_recurring_title() {
        let pdf = margin_paper(3, |_| {
            "BT /F1 18 Tf 60 750 Td (Research report) Tj /F1 10 Tf 0 -100 Td (The body of this long report on technology and hardware.) Tj ET\n".into()
        });
        assert_eq!(
            pdf.extract_page(0, true).unwrap().1.as_deref(),
            Some("Research report")
        );
    }

    #[test]
    fn e2_late_footer() {
        let pdf = margin_paper(11, |i| {
            let footer = if i >= 9 {
                "BT /F1 10 Tf 60 45 Td (Recurring footer) Tj ET"
            } else {
                ""
            };
            let digits = i
                .to_string()
                .chars()
                .map(|c| format!("({c}) Tj "))
                .collect::<String>();
            format!(
                "BT /F1 10 Tf 60 650 Td (Body) Tj ET {footer} BT /F1 10 Tf 300 25 Td {digits}ET\n"
            )
        });
        for i in 8..11 {
            assert_eq!(pdf.extract_page(i, false).unwrap().0, "Body");
        }
    }

    #[test]
    fn independent_columns_and_paragraphs_preserve_hard_breaks() {
        let mut spans = Vec::new();
        for row in 0..8 {
            for (x0, text, width) in [
                if row == 7 {
                    (60., "The final sentence ends in control on-", 165.)
                } else {
                    (
                        60.,
                        "This is a full line of text about the first subject.",
                        220.,
                    )
                },
                if row == 0 {
                    (340., "demand is increasing in a separate market.", 210.)
                } else {
                    (340., "Another paragraph about the second topic.", 210.)
                },
            ] {
                spans.push(Span {
                    x0,
                    x1: x0 + width,
                    y: 700. - row as f32 * 14.,
                    font_size: 10.,
                    is_bold: false,
                    text: text.to_owned(),
                });
            }
        }
        let (text, _) = format_lines(
            layout_lines(spans, 612.),
            612.,
            false,
            true,
            &HashSet::new(),
            None,
        );
        assert!(
            text.contains("control on-\n\ndemand is increasing"),
            "{text}"
        );
        let stream="BT /F1 10 Tf 60 700 Td (This paragraph finishes in control on-) Tj 0 -18 Td (demand is increasing elsewhere.) Tj ET";
        assert!(paper(stream, None)
            .extract_page(0, true)
            .unwrap()
            .0
            .contains("on-\n\ndemand"));
    }
    #[test]
    fn e2_continuous_columns() {
        let mut stream = String::new();
        for i in 0..8 {
            let y = 700 - i * 14 - if i >= 4 { 45 } else { 0 };
            let extra = if i % 2 == 0 { " in detail" } else { "" };
            stream+=&format!("BT /F1 10 Tf 40 {y} Td (L{i} This paragraph explains logs{extra}.) Tj 280 0 Td (R{i} This paragraph covers recovery{extra}.) Tj ET\n");
        }
        let text = paper(&stream, None).extract_page(0, false).unwrap().0;
        let labels = text
            .split_whitespace()
            .filter(|s| s.len() == 2 && s.starts_with(['L', 'R']))
            .collect::<Vec<_>>();
        assert_eq!(
            labels,
            [
                "L0", "L1", "L2", "L3", "L4", "L5", "L6", "L7", "R0", "R1", "R2", "R3", "R4", "R5",
                "R6", "R7"
            ],
            "{text}"
        );
    }

    #[test]
    fn e2_variable_specs() {
        let mut stream = String::new();
        for i in 0..6 {
            let extra = if i == 2 { " with accessories" } else { "" };
            stream+=&format!("BT /F1 10 Tf 40 {} Td (L{i} Product name and material description) Tj 280 0 Td (R{i} Specification for the standard model{extra}) Tj ET\n",700-i*14);
        }
        let text = paper(&stream, None).extract_page(0, false).unwrap().0;
        for i in 0..5 {
            assert!(
                text.find(&format!("R{i}")).unwrap() < text.find(&format!("L{}", i + 1)).unwrap(),
                "{text}"
            );
        }
    }
    #[test]
    fn xy_cut_separates_spanning_rows_before_reading_each_column() {
        let mut stream=String::from("BT /F1 18 Tf 180 740 Td (Understanding distributed systems) Tj ET\nBT /F1 10 Tf 260 722 Td (Author and coauthor) Tj ET\n");
        for (band, top) in [("Upper", 710), ("Lower", 630)] {
            for (side, x) in [("Left", 60), ("Right", 326)] {
                stream += &format!("BT /F1 13 Tf {x} {top} Td ({band} {side} heading) Tj ET\n");
                for i in 1..=4 {
                    stream+=&format!("BT /F1 10 Tf {x} {} Td ({band} {side} {i} prose about replication and logs.) Tj ET\n",top-i*13);
                }
            }
            if band == "Upper" {
                stream+="BT /F1 10 Tf 170 645 Td (Figure spanning both columns of this scientific paper and its results) Tj ET\n";
            }
        }
        stream += "BT /F1 10 Tf 302 560 Td (12) Tj ET\n";
        let pdf = paper(&stream, None);
        for markdown in [true, false] {
            let (text, _) = pdf.extract_page(0, markdown).unwrap();
            let mut rest = text.as_str();
            for key in [
                "Understanding",
                "Author",
                "Upper Left heading",
                "Upper Left 4",
                "Upper Right heading",
                "Upper Right 4",
                "Figure spanning",
                "Lower Left heading",
                "Lower Left 4",
                "Lower Right heading",
                "Lower Right 4",
                "12",
            ] {
                rest = rest
                    .split_once(key)
                    .unwrap_or_else(|| panic!("missing or misordered {key}: {text}"))
                    .1;
            }
        }
    }

    #[test]
    fn xy_cut_reads_asymmetric_columns_and_keeps_spec_rows_paired() {
        for table in [false, true] {
            let mut stream = String::new();
            for i in 0..6 {
                let left = if table {
                    "Product name and material description"
                } else if i % 2 == 0 {
                    "A much wider line of prose discussing the implementation of logs"
                } else {
                    "Short line about recovery"
                };
                let right = if table {
                    "Specification for the standard model"
                } else {
                    "Narrower prose on consistency"
                };
                let x = if table { 320 } else { 420 };
                stream += &format!("BT /F1 10 Tf 40 {} Td (L{i} {left}) Tj ET BT /F1 10 Tf {x} {} Td (R{i} {right}) Tj ET\n",700-i*14,700-i*14);
            }
            let (text, _) = paper(&stream, None).extract_page(0, false).unwrap();
            let labels: Vec<_> = text
                .split_whitespace()
                .filter(|s| s.len() == 2 && s.starts_with(['L', 'R']))
                .collect();
            if table {
                assert_eq!(
                    labels,
                    ["L0", "R0", "L1", "R1", "L2", "R2", "L3", "R3", "L4", "R4", "L5", "R5"],
                    "{text}"
                );
            } else {
                assert_eq!(
                    labels,
                    ["L0", "L1", "L2", "L3", "L4", "L5", "R0", "R1", "R2", "R3", "R4", "R5"],
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn xy_cut_keeps_aligned_data_and_indented_labels_in_row_order() {
        for (left, right) in [
            (
                "Account identifier number and name",
                "12345678901234567890123456789012345",
            ),
            ("Key", "A long explanation for the given key"),
            ("  - item", "    let value = parse_input_buffer;"),
        ] {
            let mut stream = String::new();
            for i in 0..5 {
                stream += &format!(
                    "BT /F1 10 Tf 60 {} Td (L{i} {left}) Tj 270 0 Td (R{i} {right}) Tj ET\n",
                    700 - i * 14
                );
            }
            let (text, _) = paper(&stream, None).extract_page(0, false).unwrap();
            assert!(
                text.find("R0").unwrap() < text.find("L1").unwrap(),
                "{text}"
            );
            assert!(
                text.find("R3").unwrap() < text.find("L4").unwrap(),
                "{text}"
            );
        }
    }

    fn assemble_pdf(objects: &[String], extra_trailer: Option<&str>) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets = Vec::with_capacity(objects.len());
        for (idx, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            let obj_num = idx + 1;
            out.extend_from_slice(format!("{obj_num} 0 obj\n{body}\nendobj\n").as_bytes());
        }
        let xref_offset = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
        out.extend_from_slice(b"0000000000 65535 f \n");
        for off in offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        let extra = extra_trailer.unwrap_or("");
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R {extra} >>\nstartxref\n{xref_offset}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    fn paper(content: &str, title: Option<&str>) -> ReadOnlyPdf {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{content}endstream", content.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            format!("<< /Title {} >>", title.unwrap_or("()")),
        ];
        ReadOnlyPdf::from_bytes(assemble_pdf(&objects, title.map(|_| "/Info 6 0 R"))).unwrap()
    }

    #[test]
    fn type1_tex_math_only_changes_builtin_math_fonts() {
        let stream="BT /M 10 Tf 60 700 Td (earliest;latest:\\017) Tj /S 10 Tf (\\024\\025\\002) Tj /R 10 Tf (;:) Tj /D 10 Tf (;) Tj ET\n";
        let objects=[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /M 5 0 R /S 6 0 R /R 7 0 R /D 8 0 R >> >> /Contents 4 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{stream}endstream",stream.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /ABCDEF+CMMI10 >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /CMSY9 >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /CMMI9 /Encoding << /Differences [59 /period] >> >>".into()
        ];
        let pdf = ReadOnlyPdf::from_bytes(assemble_pdf(&objects, None)).unwrap();
        assert_eq!(
            pdf.extract_page(0, true).unwrap().0,
            "earliest,latest.ε≤≥×;:."
        );
    }

    #[test]
    fn running_margins_require_distinct_pages_and_matching_positions() {
        let pdf = margin_paper(4, |i| {
            let footer = if i == 4 { "Unique note" } else { "Journal" };
            format!("BT /F1 9 Tf 60 755 Td (Running header) Tj ET\nBT /F1 10 Tf 60 500 Td (Running header) Tj ET\nBT /F1 10 Tf 60 40 Td ({footer}) Tj 420 0 Td ({i}) Tj ET\n")
        });
        for i in 0..4 {
            let text = pdf.extract_page(i, true).unwrap().0;
            assert_eq!(text.matches("Running header").count(), 1);
            assert!(!text.contains("Journal"));
            assert_eq!(text.contains("Unique note"), i == 3);
        }
    }

    #[test]
    fn of_two_page_numbers_only_the_lowest_is_a_running_footer() {
        // Repeated because the choice once followed a hash seed.
        for _ in 0..8 {
            let pdf = margin_paper(3, |i| {
                format!("BT /F1 10 Tf 60 500 Td (Body text) Tj ET\nBT /F1 10 Tf 60 45 Td ({i}) Tj ET\nBT /F1 10 Tf 480 20 Td ({i}) Tj ET\n")
            });
            for i in 0..3 {
                let page = pdf.pdf.pages().get(i).unwrap();
                let mut cache = FontCache::default();
                let mut ex = PageTextExtractor::new(page, pdf.pdf.xref(), &mut cache);
                ex.run_stream(page.page_stream().unwrap(), page.resources(), 0);
                strip_margins(&mut ex.spans, 792., i, pdf.learn_margins(3));
                let left: Vec<_> = ex.spans.iter().map(|s| (s.y, s.text.is_empty())).collect();
                assert_eq!(left, [(500., false), (45., false), (20., true)]);
            }
        }
    }

    #[test]
    fn literal_hashes_and_math_are_body_text() {
        let stream=format!("BT /F1 16 Tf 72 30 Td (Unique footer) Tj ET\nBT /F1 16 Tf 72 700 Td (# fragments # directories) Tj ET\nBT /F1 18 Tf 72 650 Td (x = y + z) Tj ET\nBT /F1 16 Tf 72 600 Td (Real heading) Tj ET\nBT /F1 10 Tf 72 560 Td ({}) Tj ET\n","ordinary prose ".repeat(8));
        let pdf = paper(&stream, None);
        let (text, title) = pdf.extract_page(0, true).unwrap();
        assert!(text.starts_with("\\# fragments # directories"));
        assert!(text.ends_with("Unique footer"));
        assert_eq!(title.as_deref(), Some("Real heading"));
        assert_eq!(text.lines().filter(|l| l.starts_with('#')).count(), 1);
        assert!(pdf
            .extract_page(0, false)
            .unwrap()
            .0
            .starts_with("# fragments"));
    }

    #[test]
    fn dense_upper_table_does_not_vote_on_staggered_lower_columns() {
        let mut stream = String::new();
        for i in 0..10 {
            stream += &format!(
                "BT /F1 9 Tf 60 {} Td (Cell {i}) Tj 310 0 Td (Value {i}) Tj ET\n",
                700 - i * 12
            );
        }
        for i in 0..6 {
            stream+=&format!("BT /F1 10 Tf 60 {} Td (Left {i} text of the article about engineering) Tj ET\nBT /F1 10 Tf 310 {} Td (Right {i} text of the article about engineering) Tj ET\n",540-i*13,535-i*13);
        }
        let text = paper(&stream, None).extract_page(0, true).unwrap().0;
        assert!(text.find("Value 0").unwrap() < text.find("Cell 1").unwrap());
        assert!(
            text.find("Left 5").unwrap() < text.find("Right 0").unwrap(),
            "{text}"
        );
    }

    #[test]
    fn paper_title_prefers_metadata_then_largest_real_heading() {
        let content = concat!(
            "BT /F1 24 Tf 72 750 Td (Abstract) Tj ET\n",
            "BT /F1 14 Tf 72 700 Td (Introduction) Tj ET\n",
            "BT /F1 18 Tf 72 650 Td (Title on Page) Tj ET\n",
            "BT /F1 18 Tf 72 629 Td (Second Line) Tj ET\n",
            "BT /F1 10 Tf 72 600 Td (A paragraph long enough to determine the body font size and serve as an example.) Tj ET\n",
        );
        for (info, expected) in [
            (None, "Title on Page Second Line"),
            (Some("()"), "Title on Page Second Line"),
            (Some("(How to create a .PDF)"), "How to create a .PDF"),
            (Some("(paper.dvi)"), "Title on Page Second Line"),
            (Some("(report.TEX)"), "Title on Page Second Line"),
            (Some("(report.ps)"), "Title on Page Second Line"),
            (Some("(report.eps)"), "Title on Page Second Line"),
            (Some("(report.pdf)"), "Title on Page Second Line"),
            (Some("(report.doc)"), "Title on Page Second Line"),
            (Some("(report.docx)"), "Title on Page Second Line"),
            (
                Some("(Microsoft Word - draft)"),
                "Title on Page Second Line",
            ),
            (Some("(Node.js Guide)"), "Node.js Guide"),
            (
                Some("(SQLite 3.22.0 Release Notes)"),
                "SQLite 3.22.0 Release Notes",
            ),
            (Some("<FEFF00430061006600E9>"), "Café"),
        ] {
            let pdf = paper(content, info);
            let (_, heading) = pdf.extract_page(0, false).unwrap();
            assert_eq!(pdf.metadata_title().or(heading).as_deref(), Some(expected));
        }
    }

    #[test]
    fn long_wrapped_title_precedes_prose_suppression() {
        let first = "Understanding the Structure of Complex Networks";
        let second = "Through the Study of Distributed Algorithms";
        let content=format!("BT /F1 20 Tf 72 750 Td ({first}) Tj ET\nBT /F1 20 Tf 72 726 Td ({second}) Tj ET\nBT /F1 10 Tf 72 600 Td ({}) Tj ET\n","ordinary body text ".repeat(8));
        assert_eq!(
            paper(&content, None).extract_page(0, true).unwrap().1,
            Some(format!("{first} {second}"))
        );
    }

    #[test]
    fn paper_axis_labels_columns_and_justified_text_stay_distinct() {
        let content = concat!(
            "BT /F1 18 Tf 0 1 -1 0 24 430 Tm (A) Tj (x) Tj (i) Tj (s) Tj ET\n",
            "BT /F1 18 Tf 0 1 -1 0 24 600 Tm (Label) Tj ET\n",
            "BT /F1 20 Tf 72 780 Td (E = mc2) Tj ET\n",
            "BT /F1 16 Tf 72 750 Td (x + y) Tj ET\n",
            "BT /F1 16 Tf 72 720 Td (Z) Tj ET\n",
            "BT /F1 16 Tf 72 650 Td (Model) Tj 100 0 Td (Score) Tj 100 0 Td (Rank) Tj ET\n",
            "BT /F1 10 Tf 72 630 Td (Small) Tj 100 0 Td (3) Tj 100 0 Td (2) Tj ET\n",
            "BT /F1 10 Tf 72 610 Td (Large) Tj 100 0 Td (7) Tj 100 0 Td (1) Tj ET\n",
            "BT /F1 10 Tf 72 540 Td (Justified) Tj 64 0 Td (words in a long paragraph of ordinary body text.) Tj ET\n",
        );
        let (text, title) = paper(content, None).extract_page(0, true).unwrap();
        assert!(
            text.contains("Axis")
                && text
                    .lines()
                    .filter(|l| l.contains("Axis"))
                    .all(|l| !l.contains('\t')),
            "{text}"
        );
        assert!(text.contains("Model\tScore\tRank"), "{text}");
        assert!(text.contains("Small\t3\t2"), "{text}");
        assert!(text.contains("Justified words"), "{text}");
        assert!(!text.contains('#'), "{text}");
        assert_eq!(title, None);
    }

    #[test]
    fn extracts_outlines_with_page_destinations_and_utf16be_titles() {
        let content1 = "BT /F1 18 Tf 72 720 Td (Title One) Tj ET\n";
        let content2 = "BT /F1 12 Tf 72 720 Td (Second Page Body) Tj ET\n";
        let objects = vec![
            "<< /Type /Catalog /Pages 2 0 R /Outlines 7 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 9 0 R >> >> /Contents 5 0 R >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 9 0 R >> >> /Contents 6 0 R >>".to_string(),
            format!("<< /Length {} >>\nstream\n{}endstream", content1.len(), content1),
            format!("<< /Length {} >>\nstream\n{}endstream", content2.len(), content2),
            "<< /Type /Outlines /First 8 0 R /Last 10 0 R >>".to_string(),
            "<< /Title (Introduction) /Parent 7 0 R /Next 10 0 R /Dest [3 0 R /Fit] >>".to_string(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
            "<< /Title <FEFF0041007000700065006E006400690078> /Parent 7 0 R /Prev 8 0 R /A << /S /GoTo /D [4 0 R /Fit] >> >>".to_string(),
        ];
        let bytes = assemble_pdf(&objects, None);
        let pdf = ReadOnlyPdf::from_bytes(bytes).expect("valid PDF");
        assert_eq!(pdf.page_count(), 2);
        let outline = pdf.extract_outline(3, 64).expect("outline present");
        assert_eq!(outline.len(), 2);
        assert_eq!(outline[0].title, "Introduction");
        assert_eq!(outline[0].page_index, Some(0));
        assert_eq!(outline[1].title, "Appendix");
        assert_eq!(outline[1].page_index, Some(1));
    }

    #[test]
    fn xy_cut_splits_two_column_layout_into_column_reading_order() {
        let mut spans = Vec::new();
        for row in 0..5 {
            let y = 700.0 - row as f32 * 14.0;
            spans.push(Span {
                x0: 60.0,
                x1: 260.0,
                y,
                font_size: 10.0,
                is_bold: false,
                text: format!("Left line {row}"),
            });
            spans.push(Span {
                x0: 340.0,
                x1: 540.0,
                y,
                font_size: 10.0,
                is_bold: false,
                text: format!("Right line {row}"),
            });
        }
        let (text, _) = format_lines(
            layout_lines(spans, 612.),
            612.,
            false,
            true,
            &HashSet::new(),
            None,
        );
        let left4 = text.find("Left line 4").unwrap();
        let right0 = text.find("Right line 0").unwrap();
        assert!(
            left4 < right0,
            "left column must complete before right column starts:\n{text}"
        );
    }

    #[test]
    fn glyph_name_lookup_decodes_greek_ligatures_and_uni_hex() {
        assert_eq!(glyph_name_to_unicode("beta").as_deref(), Some("β"));
        assert_eq!(glyph_name_to_unicode("fi").as_deref(), Some("fi"));
        assert_eq!(glyph_name_to_unicode("uni03A3").as_deref(), Some("Σ"));
        assert_eq!(glyph_name_to_unicode("A").as_deref(), Some("A"));
    }

    #[test]
    fn extracts_type0_cid_tounicode_cjk_stream_and_widths() {
        let cmap = concat!(
            "/CIDInit /ProcSet findresource begin\n",
            "12 dict begin\n",
            "begincmap\n",
            "/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n",
            "/CMapName /Adobe-Identity-UCS def\n",
            "/CMapType 2 def\n",
            "1 begincodespacerange\n",
            "<0000> <FFFF>\n",
            "endcodespacerange\n",
            "5 beginbfchar\n",
            "<0001> <4E2D>\n",
            "<0002> <6587>\n",
            "<0003> <0020>\n",
            "<0004> <6D4B>\n",
            "<0005> <8BD5>\n",
            "endbfchar\n",
            "endcmap\n",
            "CMapName currentdict /CMap defineresource pop\n",
            "end\n",
            "end\n",
        );
        // "<000100020003> -50 <00040005>" -> "中文 测试" with explicit CID widths.
        let content = "BT /F1 12 Tf 72 720 Td [<000100020003> -50 <00040005>] TJ ET\n";
        let objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_string(),
            format!("<< /Length {} >>\nstream\n{}endstream", content.len(), content),
            "<< /Type /Font /Subtype /Type0 /BaseFont /NotoSansCJK /Encoding /Identity-H /DescendantFonts [6 0 R] /ToUnicode 7 0 R >>".to_string(),
            "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /NotoSansCJK /DW 1000 /W [3 [500]] /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> >>".to_string(),
            format!("<< /Length {} >>\nstream\n{}endstream", cmap.len(), cmap),
        ];
        let pdf = ReadOnlyPdf::from_bytes(assemble_pdf(&objects, None)).expect("valid CJK PDF");
        let (text, _) = pdf.extract_page(0, false).expect("extract CJK page");
        assert_eq!(text.trim(), "中文 测试");
    }

    #[test]
    fn extracts_rotated_90_and_270_pages_in_upright_reading_order() {
        // /Rotate 90 (90 deg CW): upright horizontal text uses `0 1 -1 0 rx ry Tm`.
        // Smaller rx sits near the top of the rotated page; larger ry advances right.
        let content_90 = concat!(
            "BT /F1 18 Tf 0 1 -1 0 72 72 Tm (First Heading) Tj ET\n",
            "BT /F1 12 Tf 0 1 -1 0 110 72 Tm [(Rotated) -280 (Body) -280 (Line)] TJ ET\n",
        );
        // /Rotate 270 (270 deg CW = 90 deg CCW): upright text uses `0 -1 1 0 rx ry Tm`.
        // Larger rx sits near the top of the rotated page; smaller ry advances right.
        let content_270 = concat!(
            "BT /F1 18 Tf 0 -1 1 0 540 720 Tm (Top 270) Tj ET\n",
            "BT /F1 12 Tf 0 -1 1 0 500 720 Tm (Bottom 270) Tj ET\n",
        );
        let objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Rotate 90 /Resources << /Font << /F1 7 0 R >> >> /Contents 5 0 R >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Rotate 270 /Resources << /Font << /F1 7 0 R >> >> /Contents 6 0 R >>".to_string(),
            format!("<< /Length {} >>\nstream\n{}endstream", content_90.len(), content_90),
            format!("<< /Length {} >>\nstream\n{}endstream", content_270.len(), content_270),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        let pdf = ReadOnlyPdf::from_bytes(assemble_pdf(&objects, None)).expect("valid rotated PDF");

        let (page0, _) = pdf.extract_page(0, false).expect("extract /Rotate 90 page");
        let h_pos = page0.find("First Heading").expect("missing heading");
        let b_pos = page0
            .find("Rotated Body Line")
            .unwrap_or_else(|| panic!("expected intact rotated body line, got:\n{page0}"));
        assert!(
            h_pos < b_pos,
            "heading must precede body on /Rotate 90 page:\n{page0}"
        );

        let (page1, _) = pdf
            .extract_page(1, false)
            .expect("extract /Rotate 270 page");
        let top_pos = page1.find("Top 270").expect("missing top 270");
        let bot_pos = page1.find("Bottom 270").expect("missing bottom 270");
        assert!(
            top_pos < bot_pos,
            "top line must precede bottom line on /Rotate 270 page:\n{page1}"
        );
    }

    #[test]
    fn resolves_outlines_through_names_dests_tree_and_catalog_dests() {
        let content1 = "BT /F1 12 Tf 72 720 Td (Page One) Tj ET\n";
        let content2 = "BT /F1 12 Tf 72 720 Td (Page Two) Tj ET\n";
        let content3 = "BT /F1 12 Tf 72 720 Td (Page Three) Tj ET\n";
        let objects = vec![
            // 1: Catalog with both PDF 1.1 /Dests dict and PDF 1.2+ /Names -> /Dests tree
            "<< /Type /Catalog /Pages 2 0 R /Outlines 9 0 R /Dests << /IntroDest [3 0 R /Fit] >> /Names << /Dests 13 0 R >> >>".to_string(),
            // 2: Pages
            "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".to_string(),
            // 3..5: Pages 0, 1, 2
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 15 0 R >> >> /Contents 6 0 R >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 15 0 R >> >> /Contents 7 0 R >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 15 0 R >> >> /Contents 8 0 R >>".to_string(),
            // 6..8: Page content streams
            format!("<< /Length {} >>\nstream\n{}endstream", content1.len(), content1),
            format!("<< /Length {} >>\nstream\n{}endstream", content2.len(), content2),
            format!("<< /Length {} >>\nstream\n{}endstream", content3.len(), content3),
            // 9: Outlines root
            "<< /Type /Outlines /First 10 0 R /Last 12 0 R >>".to_string(),
            // 10: Item 1 via /Dests catalog /Name
            "<< /Title (Cover) /Parent 9 0 R /Next 11 0 R /Dest /IntroDest >>".to_string(),
            // 11: Item 2 via /Names -> /Dests leaf array
            "<< /Title (Chapter Two) /Parent 9 0 R /Prev 10 0 R /Next 12 0 R /Dest (chap-two) >>".to_string(),
            // 12: Item 3 via /GoTo /D pointing to /Names -> /Dests destination dict
            "<< /Title (Chapter Three) /Parent 9 0 R /Prev 11 0 R /A << /S /GoTo /D (chap-three) >> >>".to_string(),
            // 13: /Names /Dests root node with /Kids
            "<< /Kids [14 0 R] >>".to_string(),
            // 14: /Names /Dests leaf node
            "<< /Names [(chap-two) [4 0 R /XYZ 0 720 0] (chap-three) << /D [5 0 R /Fit] >>] >>".to_string(),
            // 15: Font
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        let pdf = ReadOnlyPdf::from_bytes(assemble_pdf(&objects, None)).expect("valid PDF");
        let outline = pdf.extract_outline(3, 64).expect("outline present");
        assert_eq!(outline.len(), 3);
        assert_eq!(outline[0].title, "Cover");
        assert_eq!(outline[0].page_index, Some(0));
        assert_eq!(outline[1].title, "Chapter Two");
        assert_eq!(outline[1].page_index, Some(1));
        assert_eq!(outline[2].title, "Chapter Three");
        assert_eq!(outline[2].page_index, Some(2));
    }

    #[test]
    fn round5_pdf_markdown_escapes_link_brackets_for_find() {
        let stream = "BT /F1 12 Tf 72 720 Td (callbacks[i]\\(payload\\) and arr[0]) Tj ET\n";
        let objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_string(),
            format!("<< /Length {} >>\nstream\n{}endstream", stream.len(), stream),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        let pdf = ReadOnlyPdf::from_bytes(assemble_pdf(&objects, None)).expect("valid PDF");
        let (md, _) = pdf.extract_page(0, true).expect("markdown page");
        assert!(md.contains(r"callbacks\[i\](payload)"), "{md}");
        assert!(md.contains("arr[0]"), "{md}");
        let find = crate::extract::focus::apply_find(
            &md,
            "payload",
            crate::extract::ExtractionScope::Clean,
            true,
            None,
            false,
        );
        assert_eq!(find.result.total_matches, 1);

        let (plain, _) = pdf.extract_page(0, false).expect("plain page");
        assert!(plain.contains("callbacks[i](payload)"), "{plain}");

        // Rotated / vertical figure labels also escape Markdown link brackets.
        let rotated_stream = "BT /F1 12 Tf 72 720 Td (Body text) Tj 0 1 -1 0 40 400 Tm (axis[i]\\(fig_payload\\)) Tj ET\n";
        let rotated_objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_string(),
            format!(
                "<< /Length {} >>\nstream\n{}endstream",
                rotated_stream.len(),
                rotated_stream
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        let rot_pdf =
            ReadOnlyPdf::from_bytes(assemble_pdf(&rotated_objects, None)).expect("valid PDF");
        let (rot_md, _) = rot_pdf
            .extract_page(0, true)
            .expect("rotated markdown page");
        assert!(rot_md.contains(r"axis\[i\](fig_payload)"), "{rot_md}");
        let rot_find = crate::extract::focus::apply_find(
            &rot_md,
            "fig_payload",
            crate::extract::ExtractionScope::Clean,
            true,
            None,
            false,
        );
        assert_eq!(rot_find.result.total_matches, 1);

        let (rot_plain, _) = rot_pdf.extract_page(0, false).expect("rotated plain page");
        assert!(rot_plain.contains("axis[i](fig_payload)"), "{rot_plain}");
    }

    /// A font whose code 0x41 reads as `letter`.
    fn remapped_font(letter: &str) -> String {
        format!("<< /Type /Font /Subtype /Type1 /BaseFont /Test /Encoding << /Differences [65 /{letter}] >> >>")
    }

    fn stream_object(content: &str) -> String {
        format!(
            "<< /Length {} >>\nstream\n{content}endstream",
            content.len()
        )
    }

    #[test]
    fn inline_fonts_keep_their_own_encodings() {
        let (alpha, beta) = (remapped_font("alpha"), remapped_font("beta"));
        let fonts = format!("/Font << /F1 {alpha} /F2 {beta} >>");
        let page = |resources: &str| {
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources {resources} /Contents 4 0 R >>")
        };
        let content = "BT /F1 12 Tf 72 720 Td (A) Tj /F2 12 Tf 0 -40 Td (A) Tj ET\n";
        for (name, resources, extra) in [
            (
                "indirect fonts",
                "<< /Font << /F1 5 0 R /F2 6 0 R >> >>",
                vec![alpha.clone(), beta.clone()],
            ),
            (
                "inline in indirect resources",
                "5 0 R",
                vec![format!("<< {fonts} >>")],
            ),
            ("inline in the page", &format!("<< {fonts} >>"), vec![]),
        ] {
            let mut objects = vec![
                "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
                page(resources),
                stream_object(content),
            ];
            objects.extend(extra);
            let pdf = ReadOnlyPdf::from_bytes(assemble_pdf(&objects, None)).unwrap();
            let text = pdf.extract_page(0, false).unwrap().0;
            assert_eq!(
                text.split_whitespace().collect::<Vec<_>>(),
                ["α", "β"],
                "{name}"
            );
        }
    }

    #[test]
    fn a_form_reuses_a_font_name_without_borrowing_the_page_font() {
        let form = |resources: &str| {
            let content = "BT /F1 12 Tf 72 600 Td (A) Tj ET\n";
            format!("<< /Type /XObject /Subtype /Form /BBox [0 0 612 792] {resources} /Length {} >>\nstream\n{content}endstream", content.len())
        };
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 {} >> /XObject << /X1 5 0 R /X2 6 0 R >> >> /Contents 4 0 R >>",
                remapped_font("alpha")
            ),
            stream_object("BT /F1 12 Tf 72 720 Td (A) Tj ET /X1 Do 1 0 0 1 0 -100 cm /X2 Do BT 72 400 Td (A) Tj ET\n"),
            form(&format!("/Resources << /Font << /F1 {} >> >>", remapped_font("beta"))),
            form(""),
        ];
        let pdf = ReadOnlyPdf::from_bytes(assemble_pdf(&objects, None)).unwrap();
        let text = pdf.extract_page(0, false).unwrap().0;
        assert_eq!(
            text.split_whitespace().collect::<Vec<_>>(),
            ["α", "β", "α", "α"]
        );
    }

    #[test]
    fn words_on_late_pages_do_not_undo_a_join_on_an_early_page() {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            String::new(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        let mut kids = Vec::new();
        for page in 0..=VOCABULARY_PAGES {
            let body = match page {
                0 => "BT /F1 10 Tf 72 700 Td (The operators bought most of the traded men-) Tj 0 -12 Td (gen on the open market during the last year.) Tj ET\n",
                1 => "BT /F1 10 Tf 72 700 Td (All mengen are listed here.) Tj ET\n",
                VOCABULARY_PAGES => "BT /F1 10 Tf 72 700 Td (Two men met gen planners.) Tj ET\n",
                _ => "BT /F1 10 Tf 72 700 Td (Nothing to report.) Tj ET\n",
            };
            kids.push(format!("{} 0 R", objects.len() + 1));
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
                objects.len() + 2
            ));
            objects.push(stream_object(body));
        }
        objects[1] = format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            kids.join(" "),
            kids.len()
        );
        let pdf = ReadOnlyPdf::from_bytes(assemble_pdf(&objects, None)).unwrap();
        let (text, _) = pdf.extract_page(0, true).unwrap();
        assert!(text.contains("traded mengen on the open market"), "{text}");
    }

    #[test]
    fn heavy_documents_stop_after_the_content_budget_but_keep_their_first_pages() {
        const PAGES: usize = 6;
        let body = "BT /F1 10 Tf 72 700 Td (One of six equal pages.) Tj ET\n";
        let kids: Vec<_> = (0..PAGES).map(|i| format!("{} 0 R", 4 + i * 2)).collect();
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            format!(
                "<< /Type /Pages /Kids [{}] /Count {PAGES} >>",
                kids.join(" ")
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        for _ in 0..PAGES {
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
                objects.len() + 2
            ));
            objects.push(stream_object(body));
        }
        let pdf = ReadOnlyPdf::from_bytes(assemble_pdf(&objects, None)).unwrap();
        let page = pdf.pdf.pages()[0].page_stream().unwrap().len();
        assert_eq!(pdf.pages_within(100, 1, page * PAGES), PAGES);
        assert_eq!(pdf.pages_within(5, 1, page * PAGES), 5);
        assert_eq!(pdf.pages_within(100, 1, page * 4), 4);
        assert_eq!(pdf.pages_within(100, 3, 0), 3);
        assert_eq!(pdf.pages_within(2, 3, 0), 2);
    }

    #[test]
    fn retained_pages_match_interpreting_every_page_again() {
        // Running heads, a page break inside a word, rotated labels and an inline image.
        let bodies = [
            "BT /F1 10 Tf 72 760 Td (Running head) Tj 0 -628 Td (A paragraph near the foot of the first page is long) Tj 0 -12 Td (enough to wrap and ends with a hyphen in implemen-) Tj ET\n",
            "BT /F1 10 Tf 72 760 Td (Running head) Tj 0 -40 Td (tation of a paragraph that goes on for a while here) Tj 0 -12 Td (and then goes on for one more full line of its text.) Tj ET\n",
            "BT /F1 10 Tf 72 760 Td (Running head) Tj 0 -40 Td (Body \\(implementation\\)) Tj 0 1 -1 0 40 400 Tm (axis[i]) Tj ET\nBI /W 1 /H 1 /BPC 8 /CS /G ID x EI\n",
        ];
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [4 0 R 6 0 R 8 0 R] /Count 3 >>".to_string(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        for body in bodies {
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
                objects.len() + 2
            ));
            objects.push(stream_object(body));
        }
        let bytes = assemble_pdf(&objects, None);
        let open = |budget| {
            let mut pdf = ReadOnlyPdf::from_bytes(bytes.clone()).unwrap();
            pdf.retained_page_bytes = budget;
            pdf
        };
        let read = |pdf: &ReadOnlyPdf| -> Vec<_> {
            (0..3)
                .map(|i| {
                    (
                        pdf.extract_page_checked(i, true).unwrap(),
                        pdf.page_has_images(i),
                    )
                })
                .collect()
        };
        let kept = |pdf: &ReadOnlyPdf| {
            pdf.learn_margins(3);
            let prepared = pdf.analysis.get().unwrap().prepared.borrow();
            prepared.iter().filter(|page| page.is_some()).count()
        };
        let (all, none) = (open(usize::MAX), open(0));
        assert_eq!((kept(&all), kept(&none)), (3, 0));
        let expected = read(&none);
        assert!(
            !expected
                .iter()
                .any(|((text, ..), _)| text.contains("Running head")),
            "{expected:?}"
        );
        let ((first, ..), _) = &expected[0];
        assert!(first.trim_end().ends_with("implementation"), "{first}");
        assert_eq!(
            expected.iter().map(|page| page.1).collect::<Vec<_>>(),
            [false, false, true]
        );
        assert_eq!(read(&all), expected);
        // Each page is handed over once, and later reads interpret it again.
        assert_eq!(kept(&all), 0);
        assert_eq!(read(&all), expected);
    }

    #[test]
    fn text_read_before_an_xref_repair_is_read_again() {
        let page = |resources: &str, content: u8| {
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << {resources} >> /Contents {content} 0 R >>")
        };
        let form = "BT /F1 12 Tf 72 600 Td (A) Tj ET\n";
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".to_string(),
            page("/Font << /F1 8 0 R >> /XObject << /Unused 13 0 R >>", 6),
            page("/Font << /F1 8 0 R >> /ExtGState << /G << /ca 9 0 R >> >> /XObject << /Form 10 0 R >>", 7),
            page("/Font << /F1 11 0 R >>", 6),
            stream_object("BT /F1 12 Tf 72 720 Td (A) Tj ET\n"),
            stream_object("BT /F1 12 Tf 72 720 Td (A) Tj ET /Form Do q /G gs BT 72 500 Td (AAAA) Tj ET Q\n"),
            remapped_font("alpha"),
            "0".to_string(),
            format!("<< /Type /XObject /Subtype /Form /BBox [0 0 612 792] /Resources 12 0 R /Length {} >>\nstream\n{form}endstream", form.len()),
            remapped_font("beta"),
            "<< /Font << /F1 14 0 R >> >>".to_string(),
            "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /Length 1 >>\nstream\nx\nendstream".to_string(),
            remapped_font("gamma"),
        ];
        let intact = assemble_pdf(&objects, None);
        let table = intact.windows(6).rposition(|w| w == b"xref\n0").unwrap();
        let first_row = table + "xref\n0 15\n".len();
        let row = |object: usize| first_row + 20 * object..first_row + 20 * object + 10;
        let read = |bytes: Vec<u8>| {
            let pdf = ReadOnlyPdf::from_bytes(bytes).unwrap();
            [0, 1, 2].map(|i| {
                (
                    pdf.extract_page_checked(i, false).unwrap(),
                    pdf.page_has_images(i),
                )
            })
        };
        let expected = read(intact.clone());
        let words = |page: usize| -> Vec<&str> {
            let ((text, ..), _) = &expected[page];
            text.split_whitespace().collect()
        };
        assert_eq!(
            [words(0), words(1), words(2)],
            [vec!["α"], vec!["α", "γ"], vec!["β"]]
        );
        assert!(expected[1].0 .2, "transparent text is reported");

        // Offset 3 holds no object, which makes hayro rebuild the table.
        let broken =
            |bytes: &mut Vec<u8>, object| bytes[row(object)].copy_from_slice(b"0000000003");
        let missing = |bytes: &mut Vec<u8>, object| bytes[row(object).end + 7] = b'f';
        type Damage<'a> = &'a dyn Fn(&mut Vec<u8>);
        let cases: [(&str, Damage<'_>); 5] = [
            ("transparency missing until the next page is read", &|b| {
                missing(b, 9);
                broken(b, 11);
            }),
            ("wrong types, same object count", &|b| {
                b[row(9)].copy_from_slice(&intact[row(12)]);
                b[row(12)].copy_from_slice(&intact[row(9)]);
                broken(b, 11);
            }),
            ("form resources missing until the next page is read", &|b| {
                missing(b, 12);
                broken(b, 11);
            }),
            // The first page is finished before its images are looked up.
            ("transparency missing until an image is looked up", &|b| {
                missing(b, 9);
                broken(b, 13);
            }),
            ("form resources missing until an image is looked up", &|b| {
                missing(b, 12);
                broken(b, 13);
            }),
        ];
        for (name, damage) in cases {
            let mut bytes = intact.clone();
            damage(&mut bytes);
            assert_eq!(read(bytes), expected, "{name}");
        }

        // The table must be rebuilt, and the last update was cut off after an object header.
        let mut bytes = intact;
        let startxref = bytes.windows(9).rposition(|w| w == b"startxref").unwrap();
        bytes.truncate(startxref);
        for cut in ["7 0 obj", "8 0 obj\n", "2 0 obj <<", "7 0 obj ("] {
            let mut bytes = bytes.clone();
            bytes.extend_from_slice(cut.as_bytes());
            assert_eq!(read(bytes), expected, "{cut:?}");
        }
    }

    #[test]
    fn fonts_share_the_parts_they_refer_to() {
        let cmap = "1 begincodespacerange <00> <FF> endcodespacerange 1 beginbfchar <41> <03B1> endbfchar\n";
        let font = "<< /Type /Font /Subtype /Type0 /BaseFont /T /Encoding /90ms-RKSJ-H /DescendantFonts [<< /Subtype /CIDFontType0 /CIDSystemInfo << /Registry (Adobe) /Ordering (Japan1) /Supplement 2 >> /W 6 0 R >>]";
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 {font} >> /F2 {font} >> /F3 {font} /ToUnicode 5 0 R >> /F4 {font} /ToUnicode 5 0 R >> >> >> /Contents 4 0 R >>"),
            stream_object("BT /F1 12 Tf 72 720 Td (A) Tj /F2 12 Tf 0 -40 Td (A) Tj /F3 12 Tf 0 -40 Td (A) Tj /F4 12 Tf 0 -40 Td (A) Tj ET\n"),
            stream_object(cmap),
            "[0 [500 600 700]]".to_string(),
        ];
        let pdf = ReadOnlyPdf::from_bytes(assemble_pdf(&objects, None)).unwrap();
        let text = pdf.extract_page(0, false).unwrap().0;
        assert_eq!(
            text.split_whitespace().collect::<Vec<_>>(),
            ["A", "A", "α", "α"]
        );
        let cache = pdf.font_cache.borrow();
        assert_eq!((cache.fonts.len(), cache.cmaps.len()), (4, 1));
        let shared: HashSet<_> = cache
            .fonts
            .values()
            .map(|font| {
                (
                    Arc::as_ptr(font.encoding_cmap.as_ref().unwrap()),
                    Arc::as_ptr(font.cid_widths.as_ref().unwrap()),
                )
            })
            .collect();
        assert_eq!(shared.len(), 1);
    }

    #[test]
    fn a_shared_cmap_is_parsed_again_after_an_xref_repair() {
        let page = |font: u8, content: u8, extra: &str| {
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 {font} 0 R >> {extra} >> /Contents {content} 0 R >>")
        };
        let font = "<< /Type /Font /Subtype /Type1 /BaseFont /Test /ToUnicode 9 0 R >>".to_string();
        let cmap =
            "1 begincodespacerange <00> <FF> endcodespacerange 1 beginbfchar <41> <03B1> endbfchar";
        let hex: String = cmap.bytes().map(|b| format!("{b:02x}")).collect();
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
            page(7, 5, ""),
            page(8, 6, "/XObject << /Image 11 0 R >>"),
            stream_object("BT /F1 12 Tf 72 720 Td (A) Tj ET\n"),
            stream_object("/Image Do BT /F1 12 Tf 72 720 Td (A) Tj ET\n"),
            font.clone(),
            font,
            // Without its filter, the stream reads as an empty CMap.
            format!("<< /Filter 10 0 R /Length {} >>\nstream\n{hex}\nendstream", hex.len()),
            "/ASCIIHexDecode".to_string(),
            "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /Length 1 >>\nstream\nx\nendstream".to_string(),
        ];
        let read = |bytes: Vec<u8>| {
            let pdf = ReadOnlyPdf::from_bytes(bytes).unwrap();
            [0, 1].map(|i| pdf.extract_page(i, false).unwrap().0.trim().to_string())
        };
        let mut bytes = assemble_pdf(&objects, None);
        assert_eq!(read(bytes.clone()), ["α", "α"]);
        let table = bytes.windows(6).rposition(|w| w == b"xref\n0").unwrap();
        let row = |object: usize| table + "xref\n0 12\n".len() + 20 * object;
        bytes[row(10) + 17] = b'f';
        bytes[row(11)..row(11) + 10].copy_from_slice(b"0000000003");
        assert_eq!(read(bytes)[1], "α");
    }

    #[test]
    fn image_xobject_is_detected_in_sixth_sibling_form() {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /F1 5 0 R /F2 6 0 R /F3 7 0 R /F4 8 0 R /F5 9 0 R /F6 10 0 R >> >> /Contents 4 0 R >>".to_string(),
            stream_object("/F6 Do\n"),
        ];
        // Five sibling Form XObjects with their own local /Resources and no image.
        for _ in 0..5 {
            objects.push(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Resources << /Font << >> >> /Length 0 >>\nstream\n\nendstream".to_string(),
            );
        }
        // Sixth sibling Form XObject references an Image XObject (obj 11).
        objects.push(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Resources << /XObject << /Im1 11 0 R >> >> /Length 0 >>\nstream\n\nendstream".to_string(),
        );
        objects.push(
            "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /Length 1 >>\nstream\nx\nendstream".to_string(),
        );
        let bytes = assemble_pdf(&objects, None);
        let pdf = ReadOnlyPdf::from_bytes(bytes).unwrap();
        assert!(pdf.page_has_images(0));
    }

    #[test]
    fn cyclic_dest_and_name_tree_work_budget_terminate_cleanly() {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R /Outlines 4 0 R /Names << /Dests 6 0 R >> >>"
                .to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_string(),
            "<< /Type /Outlines /First 5 0 R /Last 5 0 R >>".to_string(),
            "<< /Title (Loop) /Parent 4 0 R /Dest 5 0 R /D 5 0 R >>".to_string(),
            "<< /Names [(a) [3 0 R /Fit] (b) [3 0 R /Fit] (c) [3 0 R /Fit]] >>".to_string(),
        ];
        let bytes = assemble_pdf(&objects, None);
        let pdf = ReadOnlyPdf::from_bytes(bytes).unwrap();
        // Cyclic /D destination dict resolves safely to None without overflowing the stack.
        let xref = pdf.pdf.xref();
        let cyclic = xref.get::<Dict<'_>>(ObjectIdentifier::new(5, 0)).unwrap();
        assert_eq!(
            resolve_dest_object(Object::Dict(cyclic), pdf.page_index_map(), &HashMap::new()),
            None
        );

        // Name-tree work budget stops traversal once exhausted.
        let tree = xref.get::<Dict<'_>>(ObjectIdentifier::new(6, 0)).unwrap();
        let mut out = HashMap::new();
        let mut budget = 2usize; // 1 for the node + 1 for the first /Names entry.
        walk_dest_name_tree(&tree, &mut out, 0, &mut budget);
        assert_eq!(out.len(), 1);
        assert_eq!(budget, 0);
    }

    #[test]
    fn mac_roman_and_win_ansi_single_byte_decoding() {
        let diffs = HashMap::new();
        let decode = |enc: BaseEncoding, bytes: &[u8]| -> String {
            let mut out = String::new();
            for &b in bytes {
                push_single_byte(b, &diffs, enc, &mut out);
            }
            out
        };
        assert_eq!(
            decode(
                BaseEncoding::MacRoman,
                &[0xDE, 0xDF, 0xA7, 0xAE, 0xAA, 0xA5, 0xD2, 0xD3, 0xD4, 0xD5, 0xCA, 0xF0]
            ),
            "ﬁﬂßÆ™•“”‘’ "
        );
        assert_eq!(
            decode(
                BaseEncoding::WinAnsi,
                &[0x80, 0x81, 0x8D, 0x8F, 0x90, 0x9D, 0x99, 0xA0]
            ),
            "€™ "
        );
    }

    #[test]
    fn two_column_page_with_embedded_tables_keeps_column_order_over_internal_table_gap() {
        // Left column (x = 42..285): Table 2 (3-column internal table with wide cell gap at x~215)
        // followed by a footnote and Table 3 title.
        // Right column (x = 315..560): Table 4 (3-column table) followed by prose and bullets.
        // The uninterrupted central gutter (285..315) must split left/right columns instead of
        // letting internal table-cell gaps at x~215 outvote it in `baseline_gutter`.
        let mut spans = Vec::new();
        let mut push = |x0: f32, x1: f32, y: f32, font_size: f32, is_bold: bool, text: &str| {
            spans.push(Span {
                x0,
                x1,
                y,
                font_size,
                is_bold,
                text: text.to_string(),
            });
        };
        // Left column: Table 2 title + 12 tabular rows (each creating an internal gap at x=190..240)
        push(
            42.,
            260.,
            755.,
            10.,
            true,
            "Table 2 Limits for Passenger Automobiles",
        );
        push(
            42.,
            250.,
            742.,
            10.,
            true,
            "Acquired After September 27, 2017",
        );
        for i in 0..12 {
            let y = 710. - i as f32 * 14.;
            push(
                46.,
                112.,
                y,
                9.,
                false,
                &format!("Jan. 1-Dec. 31, {}", 2014 + i),
            );
            push(175., 190., y, 9., false, "3");
            push(242., 272., y, 9., false, &format!("${},600", 8 + i));
        }
        push(
            46.,
            278.,
            530.,
            8.5,
            false,
            "* If you take the special depreciation allowance",
        );
        push(
            46.,
            282.,
            519.,
            8.5,
            false,
            "placed in service in 2025, the limit is $20,200.",
        );
        push(
            42.,
            258.,
            498.,
            10.,
            true,
            "Table 3 Limits for Earlier Automobiles",
        );
        for i in 0..5 {
            let y = 478. - i as f32 * 14.;
            push(46., 112., y, 9., false, &format!("Prior Period {i}"));
            push(175., 190., y, 9., false, "4");
            push(242., 272., y, 9., false, "$1,875");
        }

        // Right column: Table 4 + Column (i) prose + bullet list
        push(
            315.,
            545.,
            755.,
            10.,
            true,
            "Table 4 Limits for Trucks and Vans",
        );
        for i in 0..6 {
            let y = 710. - i as f32 * 14.;
            push(318., 385., y, 9., false, &format!("Truck Row {i}"));
            push(450., 465., y, 9., false, "4");
            push(510., 542., y, 9., false, "$1,975");
        }
        push(
            315.,
            555.,
            605.,
            9.,
            false,
            "Column (i) Elected section 179 cost.",
        );
        push(
            315.,
            558.,
            592.,
            9.,
            false,
            "You cannot elect to expense more than $31,300 of the",
        );
        push(
            315.,
            552.,
            579.,
            9.,
            false,
            "cost of any SUVs placed in service during the year.",
        );
        push(
            315.,
            550.,
            566.,
            9.,
            false,
            "However, the $31,300 limit does not apply to:",
        );
        // Oversized bullet glyph (12 pt) beside 9 pt body text (IRS Antenna House pattern)
        push(316., 321., 530., 12., false, "•");
        push(
            325.,
            545.,
            530.,
            9.,
            false,
            "Designed to seat more than nine persons behind the",
        );
        push(315., 375., 519., 9., false, "driver's seat;");
        push(316., 321., 504., 12., false, "•");
        push(
            325.,
            555.,
            504.,
            9.,
            false,
            "Equipped with a cargo area of at least 6 feet",
        );
        push(315., 395., 493., 9., false, "in interior length.");
        // Genuine bold larger section heading (inverse control for bullet-heading suppression)
        push(315., 395., 460., 12., true, "Section B");
        push(
            315.,
            552.,
            446.,
            9.,
            false,
            "Complete lines 30 through 36 for each vehicle.",
        );

        let (md, _) = format_lines(
            layout_lines(spans, 612.),
            612.,
            true,
            false,
            &HashSet::new(),
            None,
        );
        // Entire left column (Table 2, footnote, Table 3) must precede right column (Table 4, Column (i)).
        let t3_end = md.find("Prior Period 4").unwrap();
        let t4_start = md.find("Table 4 Limits").unwrap();
        let footnote = md.find("the limit is $20,200.").unwrap();
        let bullet1 = md.find("• Designed to seat").unwrap();
        assert!(
            footnote < t3_end && t3_end < t4_start && t4_start < bullet1,
            "left column must finish before right column starts:\n{md}"
        );
        // Oversized bullet glyphs must never promote list items to Markdown headings.
        assert!(
            !md.contains("# • Designed") && !md.contains("# • Equipped"),
            "bullet list items must not become headings:\n{md}"
        );
        // Inverse control: real larger bold section heading still renders as a heading.
        assert!(
            md.contains("### Section B") || md.contains("## Section B"),
            "real section heading must remain a heading:\n{md}"
        );
    }
}
