mod fonts;
mod geometry;
mod layout;
mod metadata;

pub(in crate::extract) use self::fonts::expand_ligatures_cow;
use self::fonts::*;
pub(in crate::extract) use self::geometry::{Mark, PageMarks};
use self::layout::*;
use self::metadata::*;
pub(in crate::extract) use self::metadata::{OutlineNode, PdfAnnotationEntry, PdfFormFieldEntry};
use super::cmark::{FenceLine, FenceTracker};
use hayro_syntax::content::ops::TypedInstruction;
use hayro_syntax::content::TypedIter;
use hayro_syntax::object::dict::keys;
use hayro_syntax::object::{Array, Dict, Name, Object, ObjectIdentifier};
use hayro_syntax::page::{Page, Resources, Rotation};
use hayro_syntax::xref::XRef;
use hayro_syntax::{LoadPdfError, Pdf};
use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const MAX_FORM_XOBJECT_DEPTH: usize = 8;
const MAX_FORM_INVOCATIONS_PER_PAGE: usize = 4096;
const MAX_GRAPHICS_STATE_DEPTH: usize = 256;
/// Estimated heap that interpreted pages may hold until they are formatted. Pages beyond it are
/// interpreted again when needed.
const MAX_RETAINED_PAGE_BYTES: usize = 64 * 1024 * 1024;
/// hayro holds every decoded content stream until the document is dropped. A document with more
/// than this already nears the RSS watchdog, so none of its interpreted pages are kept.
const MAX_CONTENT_BYTES_WITH_RETAINED_PAGES: usize = 128 * 1024 * 1024;
/// Pages read however much content they hold, so that a heavy document still gives its beginning.
const MIN_PAGES_READ: usize = 200;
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

pub(super) struct ReadOnlyPdf {
    pub(super) pdf: Pdf,
    analysis: OnceCell<DocumentAnalysis>,
    page_index_by_id: OnceCell<HashMap<ObjectIdentifier, usize>>,
    font_cache: RefCell<FontCache>,
    retained_page_bytes: usize,
}

/// Whether hayro has rebuilt the xref table, which it does at most once.
fn is_repaired(xref: &XRef) -> bool {
    let marker = ObjectIdentifier::new(REPAIR_MARKER_OBJECT, 0);
    xref.get::<Object<'_>>(marker).is_some()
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

    pub(super) fn page_index_map(&self) -> &HashMap<ObjectIdentifier, usize> {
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
                && wrap_separator(left, right, &words, true) == Some(WordBreak::Join)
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

    #[cfg(test)]
    pub(super) fn extract_page_checked(
        &self,
        page_idx: usize,
        markdown: bool,
    ) -> Result<(String, Option<String>, bool, bool), ()> {
        self.extract_page_with_marks(page_idx, markdown, &mut PageMarks::default())
    }

    pub(super) fn extract_page_with_marks(
        &self,
        page_idx: usize,
        markdown: bool,
        marks: &mut PageMarks,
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
        let (mut text, title) = format_page(
            layout,
            page.render_dimensions().0,
            markdown,
            page_idx == 0,
            &analysis.words,
            analysis.openings.get(page_idx).and_then(Option::as_deref),
            marks,
        );
        let mut fence = FenceTracker::default();
        if markdown && (!figure_spans.is_empty() || !vertical_spans.is_empty()) {
            marks.partial = true;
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
    pub(super) spans: Vec<Span>,
    pub(super) vertical_spans: Vec<Span>,
    pub(super) figure_spans: Vec<Span>,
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
    pub(super) invisible_spans: Vec<InvisibleSpan>,
    pub(super) raster_grid: [bool; RASTER_GRID_DIM * RASTER_GRID_DIM],
    pub(super) raster_rects: Vec<(f32, f32, f32, f32)>,
    painted_rects: Vec<((f32, f32, f32, f32), bool)>,
    pending_rect: Option<(f32, f32, f32, f32)>,
    pub(super) suppressed_concealed: bool,
    incomplete: bool,
    form_invocations: usize,
    /// The page's own content stream or an invoked Form XObject contains an inline image.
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
        let (text, width_thousandths, glyphs, spaces, is_bold, had_unmapped_glyph) =
            if let Some(font) = &self.state.current_font {
                let decoded = font.decode_and_measure(bytes);
                (
                    decoded.text,
                    decoded.width_thousandths,
                    decoded.glyphs,
                    decoded.spaces,
                    font.is_bold,
                    decoded.had_unmapped_glyph || font.incomplete_widths(),
                )
            } else {
                let t: String = bytes
                    .iter()
                    .filter(|&&b| (0x20..=0x7E).contains(&b))
                    .map(|&b| b as char)
                    .collect();
                let had_loss = t.len() < bytes.len();
                let g = t.chars().count();
                let sp = t.bytes().filter(|&b| b == b' ').count();
                (t, g as f32 * 520.0, g, sp, false, had_loss)
            };
        self.incomplete |= had_unmapped_glyph;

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
                    self.inline_image = true;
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
                            } else {
                                self.incomplete = true;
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

struct DocumentAnalysis {
    openings: Vec<Option<String>>,
    running: HashSet<MarginKey>,
    words: HashSet<String>,
    joins: HashMap<usize, String>,
    inline_images: Vec<bool>,
    /// Whether hayro had rebuilt the xref table when the pages were prepared.
    repaired: bool,
    /// Pages kept from the analysis, each taken once by `extract_page_with_marks`.
    prepared: RefCell<Vec<Option<PreparedPage>>>,
}

#[cfg(test)]
#[path = "../pdf_engine_tests.rs"]
mod tests;
