use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::Write;

use serde_json::Value;

use super::{
    floor_char_boundary, longest_backtick_run, ExtractOptions, ExtractedDocument,
    ExtractedDocumentDraft, ExtractionScope, OutputFormat,
};

pub const MAX_DATA_EXTRACT_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_DATA_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_DATA_TABLE_ROWS: usize = 200;
pub const MAX_DATA_TABLE_COLS: usize = 32;
pub const MAX_DATA_TOP_KEYS: usize = 128;
pub const MAX_DATA_CELL_CHARS: usize = 512;
pub const MAX_DATA_NESTING_DEPTH: usize = 16;

const MAX_FALLBACK_EXCERPT_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataFormat {
    Json,
    Ndjson,
    Csv,
    Tsv,
}

impl DataFormat {
    pub fn label(self) -> &'static str {
        match self {
            Self::Json => "JSON",
            Self::Ndjson => "NDJSON",
            Self::Csv => "CSV",
            Self::Tsv => "TSV",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataWarningKind {
    MalformedFallback,
    PartialMalformedSkipped,
    OutputTruncated,
    InputTooLarge,
}

impl DataWarningKind {
    pub fn message(self, format: DataFormat) -> String {
        let lbl = format.label();
        match self {
            Self::MalformedFallback => format!("malformed {lbl} payload; returning bounded raw excerpt"),
            Self::PartialMalformedSkipped => format!("some {lbl} records were malformed and skipped"),
            Self::OutputTruncated => format!("{lbl} projection truncated to bounded output limits"),
            Self::InputTooLarge => format!("{lbl} payload exceeded {MAX_DATA_EXTRACT_BYTES} byte structured extraction limit; returning bounded projection"),
        }
    }
}

/// Detect structured data MIME types (called strictly after HTML, PDF, and syndication feed checks).
pub fn detect_data_format(mime: Option<&str>) -> Option<DataFormat> {
    match mime? {
        "application/json" | "text/json" => Some(DataFormat::Json),
        "application/x-ndjson" | "application/ndjson" | "application/jsonl" => {
            Some(DataFormat::Ndjson)
        }
        "text/csv" => Some(DataFormat::Csv),
        "text/tab-separated-values" => Some(DataFormat::Tsv),
        m if m.starts_with("application/")
            && m.ends_with("+json")
            && m != "application/feed+json" =>
        {
            Some(DataFormat::Json)
        }
        _ => None,
    }
}

pub fn compute_fence_delimiter(content: &str) -> String {
    "`".repeat((longest_backtick_run(content) + 1).max(3))
}

pub(super) struct BoundedWriter {
    buf: String,
    limit: usize,
    truncated: bool,
    omission_count: usize,
    track_outline: bool,
    outline_notes: HashMap<usize, String>,
}

impl BoundedWriter {
    fn new(limit: usize) -> Self {
        Self::new_with_outline(limit, false)
    }
    fn new_with_outline(limit: usize, track_outline: bool) -> Self {
        Self {
            buf: String::new(),
            limit,
            truncated: false,
            omission_count: 0,
            track_outline,
            outline_notes: HashMap::new(),
        }
    }
    fn insert_str_shifting_notes(&mut self, pos: usize, text: &str) {
        self.buf.insert_str(pos, text);
        if self.track_outline && !self.outline_notes.is_empty() && !text.is_empty() {
            let d = text.len();
            self.outline_notes = self
                .outline_notes
                .drain()
                .map(|(k, v)| (k + if k >= pos { d } else { 0 }, v))
                .collect();
        }
    }
    fn new_for(options: &ExtractOptions) -> Self {
        Self::new_with_outline(
            MAX_DATA_OUTPUT_BYTES,
            options.outline && options.format == OutputFormat::Markdown,
        )
    }
    fn push_noted_heading(&mut self, line: &str, note: Option<String>) {
        let offset = self.buf.len();
        if self.push_line(line) {
            if let Some(note) = note.filter(|n| self.track_outline && !n.is_empty()) {
                self.outline_notes.insert(offset, note);
            }
        }
        self.push_line("");
    }
    pub(super) fn mark_truncated(&mut self) {
        self.truncated = true;
        self.omission_count += 1;
    }
    fn mark_structural_truncation(&mut self) {
        self.omission_count += 1;
    }
    pub(super) fn record_structural_omissions(&mut self, count: usize) {
        self.omission_count += count;
    }
    pub(super) fn omission_count(&self) -> usize {
        self.omission_count
    }
    pub(super) fn is_truncated(&self) -> bool {
        self.omission_count > 0
    }
    pub(super) fn len(&self) -> usize {
        self.buf.len()
    }
    pub(super) fn section_range_since(&self, start: usize) -> std::ops::Range<usize> {
        let s = &self.buf[start..];
        let a = (start + s.len() - s.trim_start().len())
            .saturating_sub(self.buf.len() - self.buf.trim_start().len());
        a..a + s.trim().len()
    }
    pub(super) fn is_full(&self) -> bool {
        self.truncated || self.buf.len() >= self.limit
    }
    fn check_full_before_item(&mut self) -> bool {
        let full = self.is_full();
        self.omission_count += usize::from(full);
        full
    }
    fn push_str(&mut self, s: &str) -> bool {
        if self.truncated {
            if !s.is_empty() {
                self.mark_truncated();
            }
            return false;
        }
        let rem = self.limit.saturating_sub(self.buf.len());
        if s.len() <= rem {
            self.buf.push_str(s);
            return true;
        }
        self.buf.push_str(&s[..floor_char_boundary(s, rem)]);
        self.mark_truncated();
        false
    }
    pub(super) fn push_complete_line(&mut self, line: &str) {
        if line.len() >= self.limit.saturating_sub(self.buf.len()) {
            self.mark_truncated();
        } else {
            self.push_line(line);
        }
    }
    pub(super) fn push_complete(&mut self, prefix: &str, line: &str) {
        if self.truncated || prefix.len() + line.len() > self.limit.saturating_sub(self.buf.len()) {
            self.mark_truncated();
        } else {
            self.buf.push_str(prefix);
            self.buf.push_str(line);
        }
    }
    fn push_line(&mut self, s: &str) -> bool {
        self.push_str(s) && self.push_str("\n")
    }
    fn record_escape(&mut self, (cell, trunc): (String, bool)) -> String {
        self.omission_count += usize::from(trunc);
        cell
    }
    pub(super) fn escape_md_cell(&mut self, raw: &str, max_chars: usize) -> String {
        self.record_escape(escape_md_cell(raw, max_chars))
    }
    pub(super) fn escape_text_cell(&mut self, raw: &str, max_chars: usize) -> String {
        self.record_escape(escape_text_cell(raw, max_chars))
    }
    fn escape_cell(&mut self, raw: &str, max_chars: usize, is_md: bool) -> String {
        self.record_escape(escape_cell_inner(raw, max_chars, is_md))
    }
    fn escape_md_heading(&mut self, raw: &str, max_chars: usize) -> String {
        let cell = self.escape_md_cell(raw, max_chars);
        let t = cell
            .strip_prefix("\\#")
            .map_or(cell.as_str(), |r| r.trim_start_matches('#'))
            .trim();
        if t.is_empty() { "field" } else { t }.to_owned()
    }
    fn push_kv(&mut self, is_md: bool, key: &str, val: &str) {
        self.push_line(&if is_md {
            format!("- **{key}**: {val}")
        } else {
            format!("{key}: {val}")
        });
    }
    fn push_note(&mut self, is_md: bool, text: &str) {
        self.push_line(&if is_md {
            format!("_{text}._")
        } else {
            format!("[{text}]")
        });
    }
    fn push_key_heading_noted(
        &mut self,
        hashes: &str,
        key: &str,
        is_md: bool,
        note: Option<String>,
    ) {
        if is_md {
            let h = self.escape_md_heading(key, 128);
            self.push_noted_heading(&format!("{hashes} {h}"), note);
        } else {
            let k = self.escape_text_cell(key, 128);
            self.push_line(&format!("[{k}]"));
        }
    }
    fn push_escaped_kv(&mut self, is_md: bool, k: &str, v: &str) -> bool {
        if self.check_full_before_item() {
            return false;
        }
        let ek = self.escape_cell(k, MAX_DATA_CELL_CHARS, is_md);
        let ev = self.escape_cell(v, MAX_DATA_CELL_CHARS, is_md);
        self.push_kv(is_md, &ek, &ev);
        true
    }
    fn push_overflow_note(&mut self, is_md: bool, total: usize, unit: &str, blank_md: bool) {
        if total > MAX_DATA_TABLE_ROWS && !self.is_full() {
            if is_md && blank_md {
                self.push_line("");
            }
            self.push_note(
                is_md,
                &format!("Showing {MAX_DATA_TABLE_ROWS} of {total} {unit}"),
            );
        }
    }
    fn push_summary_header_noted(&mut self, is_md: bool, entries: &[String], note: Option<String>) {
        if is_md {
            self.push_noted_heading("## Summary", note);
        } else {
            self.push_line("[Summary]");
        }
        let b = if is_md { "- " } else { "" };
        for e in entries {
            self.push_line(&format!("{b}{e}"));
        }
    }
    fn write_focus_pair(
        &mut self,
        is_md: bool,
        budget: usize,
        label: &str,
        key_hit: Option<&str>,
        text: &str,
        hit: &str,
    ) -> bool {
        let mut lab = self.escape_cell(label, key_hit.map_or(128, |_| MAX_DATA_CELL_CHARS), is_md);
        let val = self.escape_cell(text, MAX_DATA_CELL_CHARS, is_md);
        let show_sep = key_hit.is_some() || !lab.is_empty();
        if self.len() + val.len() + if show_sep { lab.len() + 2 } else { 0 } <= budget {
            if show_sep {
                lab.push_str(": ");
            }
            lab.push_str(&val);
            return self.push_line(&lab);
        }
        if !self.buf.is_empty() {
            return false;
        }
        let line = match key_hit {
            Some(_) if lab.len() <= budget => lab,
            Some(raw) => self.escape_cell(raw, MAX_DATA_CELL_CHARS, is_md),
            None => {
                let h = self.escape_cell(hit, MAX_DATA_CELL_CHARS, is_md);
                if !lab.is_empty() && lab.len() + 2 + h.len() <= budget {
                    format!("{lab}: {h}")
                } else {
                    h
                }
            }
        };
        self.push_line(&line)
    }
    fn escape_col(&mut self, path: DistilledPath<'_>, is_md: bool, max_chars: usize) -> String {
        self.escape_cell(path.to_bounded_cow(max_chars).as_ref(), max_chars, is_md)
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> (String, bool) {
    let mut out = String::with_capacity(s.len().min(max_chars + 3));
    let mut chars = s.chars();
    for _ in 0..max_chars {
        let Some(ch) = chars.next() else {
            return (out, false);
        };
        out.push(ch);
    }
    if chars.any(|c| !c.is_whitespace()) {
        out.push('…');
        (out, true)
    } else {
        (out, false)
    }
}

fn adj_visible(s: &str, pos: usize, rev: bool) -> Option<char> {
    if rev {
        s[..pos]
            .chars()
            .rev()
            .find(|&c| !super::is_concealed_unicode(c))
    } else {
        s[pos..].chars().find(|&c| !super::is_concealed_unicode(c))
    }
}

fn escape_md_emphasis_in_cell(s: &str) -> Cow<'_, str> {
    if !s.contains(['*', '_']) {
        return Cow::Borrowed(s);
    }
    let bytes = s.as_bytes();
    let (mut out, mut last, mut i, mut saw_star_open) = (None::<String>, 0usize, 0usize, false);
    let mut emit = |start: usize, end: usize, rep: &str, count: usize| {
        let buf = out.get_or_insert_with(|| String::with_capacity(s.len() + 4));
        buf.push_str(&s[last..start]);
        for _ in 0..count {
            buf.push_str(rep);
        }
        last = end;
    };
    while i < bytes.len() {
        let start = i;
        match bytes[i] {
            b'*' => {
                while i < bytes.len() && bytes[i] == b'*' {
                    i += 1;
                }
                let (prev, next) = (adj_visible(s, start, true), adj_visible(s, i, false));
                let (prev_ws, next_ws) = (
                    prev.is_none_or(char::is_whitespace),
                    next.is_none_or(char::is_whitespace),
                );
                let (prev_p, next_p) = (
                    prev.is_some_and(super::focus::is_md_emphasis_punct),
                    next.is_some_and(super::focus::is_md_emphasis_punct),
                );
                let left = !next_ws && (!next_p || prev_ws || prev_p);
                let right = !prev_ws && (!prev_p || next_ws || next_p);
                saw_star_open |= left;
                if left || (right && saw_star_open) {
                    emit(start, i, "\\*", i - start);
                }
            }
            b'_' => {
                i += 1;
                if !(adj_visible(s, start, true).is_some_and(char::is_alphanumeric)
                    && adj_visible(s, i, false).is_some_and(char::is_alphanumeric))
                {
                    emit(start, i, "\\_", 1);
                }
            }
            // `b'*'` and `b'_'` are ASCII and never occur inside multi-byte UTF-8 sequences.
            _ => i += 1,
        }
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&s[last..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(s),
    }
}

fn escape_cell_inner(raw: &str, max_chars: usize, is_md: bool) -> (String, bool) {
    let mapped =
        (!is_md && raw.bytes().any(|b| matches!(b, 0x0B | 0x0C | 0x1C..=0x1F))).then(|| {
            raw.replace(
                [
                    '\u{000B}', '\u{000C}', '\u{001C}', '\u{001D}', '\u{001E}', '\u{001F}',
                ],
                "\t",
            )
        });
    let raw = super::strip_terminal_escapes_and_controls_cow(
        mapped.as_deref().unwrap_or(raw),
        super::BareControlMode::WsSpace,
    );
    let raw = raw.as_ref();
    let mut cleaned = String::with_capacity(raw.len().min(max_chars + if is_md { 16 } else { 8 }));
    let (mut count, mut last_space, mut truncated) = (0usize, false, false);
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if count >= max_chars {
            if !ch.is_whitespace() || chars.any(|c| !c.is_whitespace()) {
                cleaned.push('…');
                truncated = true;
            }
            break;
        }
        if matches!(ch, '\n' | '\r' | '\t') || ch.is_control() || (is_md && ch == ' ') {
            if !cleaned.is_empty() && !last_space {
                cleaned.push(' ');
                count += 1;
                last_space = true;
            }
            continue;
        }
        last_space = ch == ' ';
        if is_md {
            match ch {
                '|' => cleaned.push_str("\\|"),
                '`' => cleaned.push_str("\\`"),
                '\\' => cleaned.push_str("\\\\"),
                c => cleaned.push(c),
            }
        } else {
            cleaned.push(ch);
        }
        count += 1;
    }
    let trimmed = cleaned.trim();
    if trimmed.len() != cleaned.len() {
        cleaned = trimmed.to_owned();
    }
    if !is_md {
        return (cleaned, truncated);
    }
    let mut s = Cow::Borrowed(cleaned.as_str());
    for f in [
        escape_html_tags_in_md_cell as fn(&str) -> Cow<'_, str>,
        super::escape_md_link_brackets,
        escape_md_emphasis_in_cell,
    ] {
        if let Cow::Owned(next) = f(&s) {
            s = Cow::Owned(next);
        }
    }
    let mut result = s.into_owned();
    if let Some((first_vis, first_ch)) = result
        .char_indices()
        .find(|&(_, c)| !super::is_concealed_unicode(c))
    {
        if first_ch == '#'
            || (first_ch == '['
                && super::cmark::is_non_bare_ref_def(
                    super::strip_concealed_unicode_cow(&result[first_vis..]).as_ref(),
                ))
        {
            result.insert(first_vis, '\\');
        }
    }
    (result, truncated)
}

pub(super) fn escape_md_cell(raw: &str, max_chars: usize) -> (String, bool) {
    escape_cell_inner(raw, max_chars, true)
}

fn escape_text_cell(raw: &str, max_chars: usize) -> (String, bool) {
    escape_cell_inner(raw, max_chars, false)
}

fn escape_html_bounded(raw: &str, budget: usize) -> (String, bool) {
    let mut out = String::with_capacity(raw.len().min(budget));
    let mut tmp = [0u8; 4];
    for ch in raw.chars() {
        let s = match ch {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            _ => ch.encode_utf8(&mut tmp),
        };
        if out.len().saturating_add(s.len()) > budget {
            return (out, true);
        }
        out.push_str(s);
    }
    (out, false)
}

struct BoundedIoWriter {
    buf: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl BoundedIoWriter {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            limit,
            truncated: false,
        }
    }
}

impl std::io::Write for BoundedIoWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let rem = self.limit.saturating_sub(self.buf.len());
        if data.len() <= rem {
            self.buf.extend_from_slice(data);
            Ok(data.len())
        } else {
            self.buf.extend_from_slice(&data[..rem]);
            self.truncated = true;
            Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "bounded writer limit reached",
            ))
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn write_json_indent(w: &mut impl Write, depth: usize) -> std::io::Result<()> {
    const SPACES: &[u8] = &[b' '; 64];
    let mut rem = depth.saturating_mul(2);
    while rem > 0 {
        let n = rem.min(SPACES.len());
        w.write_all(&SPACES[..n])?;
        rem -= n;
    }
    Ok(())
}

struct StreamingArrayPretty<'a> {
    w: &'a mut BoundedIoWriter,
    depth: usize,
    budget: &'a mut usize,
}

impl<'de> serde::de::DeserializeSeed<'de> for StreamingArrayPretty<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> serde::de::Visitor<'de> for StreamingArrayPretty<'_> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON array")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        use serde::de::Error as _;
        let mut idx = 0usize;
        while let Some(elem) = seq.next_element::<&'de serde_json::value::RawValue>()? {
            let sep = if idx == 0 { "[\n" } else { ",\n" };
            self.w.write_all(sep.as_bytes()).map_err(A::Error::custom)?;
            write_json_indent(self.w, self.depth + 1).map_err(A::Error::custom)?;
            pretty_raw_json(elem.get(), self.w, self.depth + 1, self.budget)
                .map_err(A::Error::custom)?;
            idx += 1;
        }
        if idx == 0 {
            return self.w.write_all(b"[]").map_err(A::Error::custom);
        }
        self.w.write_all(b"\n").map_err(A::Error::custom)?;
        write_json_indent(self.w, self.depth).map_err(A::Error::custom)?;
        self.w.write_all(b"]").map_err(A::Error::custom)
    }
}

const MAX_RAW_JSON_DEPTH: usize = 128;

// Stream validated RFC 8259 JSON into a bounded writer via `serde_json::value::RawValue`:
// arrays stream element-by-element, objects emit canonical sorted keys, and raw numeric
// tokens (`1.2300`, `2.3599e1`, `-0`) stay verbatim. Bounding `&RawValue` re-scanning by
// `budget` keeps pathological deep nesting strictly O(N).
fn write_json_bytes(w: &mut BoundedIoWriter, data: &[u8]) -> serde_json::Result<()> {
    w.write_all(data).map_err(serde_json::Error::io)
}

fn pretty_raw_json(
    raw: &str,
    w: &mut BoundedIoWriter,
    depth: usize,
    budget: &mut usize,
) -> serde_json::Result<()> {
    let s = raw.trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n'));
    if depth >= MAX_RAW_JSON_DEPTH && matches!(s.as_bytes().first(), Some(b'[' | b'{')) {
        return Err(serde_json::Error::io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "JSON nesting depth limit exceeded",
        )));
    }
    match s.as_bytes().first().copied() {
        Some(b'[') if s.len() <= *budget => {
            *budget -= s.len();
            let mut de = serde_json::Deserializer::from_str(s);
            serde::de::DeserializeSeed::deserialize(
                StreamingArrayPretty { w, depth, budget },
                &mut de,
            )
        }
        Some(b'{') if s.len() <= *budget => {
            *budget -= s.len();
            let map: std::collections::BTreeMap<String, &serde_json::value::RawValue> =
                serde_json::from_str(s)?;
            if map.is_empty() {
                return write_json_bytes(w, b"{}");
            }
            write_json_bytes(w, b"{\n")?;
            for (idx, (k, v)) in map.iter().enumerate() {
                if idx > 0 {
                    write_json_bytes(w, b",\n")?;
                }
                write_json_indent(w, depth + 1).map_err(serde_json::Error::io)?;
                write_json_bytes(w, serde_json::to_string(k)?.as_bytes())?;
                write_json_bytes(w, b": ")?;
                pretty_raw_json(v.get(), w, depth + 1, budget)?;
            }
            write_json_bytes(w, b"\n")?;
            write_json_indent(w, depth).map_err(serde_json::Error::io)?;
            write_json_bytes(w, b"}")
        }
        Some(b'"') if s.as_bytes().contains(&b'\\') => {
            let decoded: String = serde_json::from_str(s)?;
            write_json_bytes(w, serde_json::to_string(&decoded)?.as_bytes())
        }
        Some(b'[' | b'{') => {
            // Budget exhausted: validate RFC 8259 syntax, lone surrogates, and cumulative depth
            // without allocating a Value tree or unbounded pretty String, then stream raw bytes.
            let mut de = serde_json::Deserializer::from_str(s);
            serde::de::DeserializeSeed::deserialize(
                DepthCheckSeed(MAX_RAW_JSON_DEPTH.saturating_sub(depth)),
                &mut de,
            )?;
            de.end()?;
            write_json_bytes(w, s.as_bytes())
        }
        _ => write_json_bytes(w, s.as_bytes()),
    }
}

struct DepthCheckSeed(usize);

impl<'de> serde::de::DeserializeSeed<'de> for DepthCheckSeed {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<(), D::Error> {
        de.deserialize_any(self)
    }
}

macro_rules! ok_visit {
    ($($name:ident($ty:ty)),* $(,)?) => {
        $(fn $name<E>(self, _: $ty) -> Result<(), E> { Ok(()) })*
    };
}

impl<'de> serde::de::Visitor<'de> for DepthCheckSeed {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a valid JSON value within nesting depth limit")
    }
    ok_visit!(
        visit_bool(bool),
        visit_i64(i64),
        visit_u64(u64),
        visit_f64(f64),
        visit_str(&str),
    );
    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        use serde::de::Error as _;
        if self.0 == 0 {
            return Err(A::Error::custom("JSON nesting depth limit exceeded"));
        }
        while seq.next_element_seed(DepthCheckSeed(self.0 - 1))?.is_some() {}
        Ok(())
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        use serde::de::Error as _;
        if self.0 == 0 {
            return Err(A::Error::custom("JSON nesting depth limit exceeded"));
        }
        while map.next_key::<serde::de::IgnoredAny>()?.is_some() {
            map.next_value_seed(DepthCheckSeed(self.0 - 1))?;
        }
        Ok(())
    }
}

fn is_short_scalar_array(arr: &[Value]) -> bool {
    arr.len() <= 8 && arr.iter().all(is_scalar)
}

fn scalar_summary_cow(val: &Value) -> Cow<'_, str> {
    match val {
        Value::Null => Cow::Borrowed("null"),
        Value::Bool(true) => Cow::Borrowed("true"),
        Value::Bool(false) => Cow::Borrowed("false"),
        Value::Number(n) => Cow::Owned(n.to_string()),
        Value::String(s) => Cow::Borrowed(s.as_str()),
        Value::Array(arr) if arr.is_empty() => Cow::Borrowed("[]"),
        Value::Array(arr) if is_short_scalar_array(arr) => Cow::Owned(
            arr.iter()
                .map(scalar_summary_cow)
                .collect::<Vec<_>>()
                .join(", "),
        ),
        Value::Array(arr) => Cow::Owned(format!("[{} items]", arr.len())),
        Value::Object(map) if map.is_empty() => Cow::Borrowed("{}"),
        Value::Object(map) => Cow::Owned(format!("{{{} keys}}", map.len())),
    }
}

fn scalar_summary(val: &Value) -> String {
    scalar_summary_cow(val).into_owned()
}

fn is_scalar(val: &Value) -> bool {
    matches!(
        val,
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
    )
}

fn is_inline_json_value(val: &Value) -> bool {
    is_scalar(val) || matches!(val, Value::Array(a) if is_short_scalar_array(a))
}

fn is_lossy_scalar_summary(val: &Value) -> bool {
    matches!(val, Value::Array(a) if !a.is_empty() && !is_short_scalar_array(a))
        || matches!(val, Value::Object(m) if !m.is_empty())
}

fn render_raw_output(
    source: &str,
    format: DataFormat,
    output_format: OutputFormat,
) -> (String, bool) {
    match output_format {
        OutputFormat::Html => {
            let (escaped, trunc) = escape_html_bounded(
                source,
                MAX_DATA_OUTPUT_BYTES.saturating_sub("<pre><code></code></pre>".len()),
            );
            (format!("<pre><code>{escaped}</code></pre>"), trunc)
        }
        OutputFormat::Text if source.len() > MAX_DATA_OUTPUT_BYTES => (
            source[..floor_char_boundary(source, MAX_DATA_OUTPUT_BYTES)].to_owned(),
            true,
        ),
        OutputFormat::Text => (source.to_owned(), false),
        OutputFormat::Markdown => {
            let trimmed = source.trim_end_matches('\n');
            let lang = match format {
                DataFormat::Json | DataFormat::Ndjson => "json",
                DataFormat::Csv => "csv",
                DataFormat::Tsv => "tsv",
            };
            let body_budget = MAX_DATA_OUTPUT_BYTES
                .saturating_sub(compute_fence_delimiter(trimmed).len() * 2 + lang.len() + 2);
            let (slice, trunc) = if trimmed.len() > body_budget {
                (&trimmed[..floor_char_boundary(trimmed, body_budget)], true)
            } else {
                (trimmed, false)
            };
            let f = compute_fence_delimiter(slice);
            (format!("{f}{lang}\n{slice}\n{f}"), trunc)
        }
    }
}

fn focus_budget(options: &ExtractOptions) -> usize {
    options
        .max_bytes
        .unwrap_or(super::focus::DEFAULT_FOCUS_MAX_BYTES)
}

fn render_malformed_fallback(
    body: &str,
    format: DataFormat,
    options: &ExtractOptions,
    input_too_large: bool,
) -> ExtractedDocument {
    let warning_kind = if input_too_large {
        DataWarningKind::InputTooLarge
    } else {
        DataWarningKind::MalformedFallback
    };
    let cut = floor_char_boundary(body, body.len().min(MAX_FALLBACK_EXCERPT_BYTES));
    let excerpt = &body[..cut];
    let (rendered, _) = render_raw_output(excerpt, format, options.format);
    let content = if options.format == OutputFormat::Markdown {
        format!(
            "## Summary\n\n- Format: {} (malformed; raw excerpt)\n- Input bytes: {}\n\n{rendered}",
            format.label(),
            body.len()
        )
    } else {
        rendered
    };
    let mut doc = ExtractedDocument::plain(None, content, cut < body.len())
        .with_warning(Some(warning_kind.message(format)));
    doc.mark_incomplete(super::CompletenessFlags::MALFORMED_RECORD);
    doc
}

fn data_warning(
    format: DataFormat,
    input_too_large: bool,
    partial_malformed: bool,
    output_truncated: bool,
) -> Option<String> {
    let kind = match (input_too_large, partial_malformed, output_truncated) {
        (true, _, _) => DataWarningKind::InputTooLarge,
        (_, true, _) => DataWarningKind::PartialMalformedSkipped,
        (_, _, true) => DataWarningKind::OutputTruncated,
        _ => return None,
    };
    Some(kind.message(format))
}

fn render_full_mode(
    body: &str,
    format: DataFormat,
    options: &ExtractOptions,
    input_too_large: bool,
) -> ExtractedDocument {
    let pretty_buf: String;
    let (source, pretty_truncated) = if format == DataFormat::Json {
        let mut out = BoundedIoWriter::new(MAX_DATA_OUTPUT_BYTES);
        let mut budget = body.len().saturating_mul(16).max(65_536);
        let valid = serde_json::from_str::<serde::de::IgnoredAny>(body).is_ok()
            && (pretty_raw_json(body, &mut out, 0, &mut budget).is_ok() || out.truncated);
        if !valid {
            return render_malformed_fallback(body, format, options, input_too_large);
        }
        // Trim any incomplete trailing UTF-8 sequence created at the byte boundary.
        while !out.buf.is_empty() && std::str::from_utf8(&out.buf).is_err() {
            out.buf.pop();
        }
        pretty_buf = String::from_utf8(out.buf).unwrap_or_default();
        (pretty_buf.as_str(), out.truncated)
    } else {
        (body, false)
    };
    let (content, raw_truncated) = render_raw_output(source, format, options.format);
    let truncated = raw_truncated || pretty_truncated || input_too_large;
    ExtractedDocument::plain(None, content, truncated).with_warning(data_warning(
        format,
        input_too_large,
        false,
        truncated,
    ))
}

fn collect_object_columns(items: &[&serde_json::Map<String, Value>]) -> (Vec<String>, bool) {
    let mut cols: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for map in items.iter().take(MAX_DATA_TABLE_ROWS) {
        for key in map.keys() {
            if seen.insert(key.as_str()) {
                if cols.len() >= MAX_DATA_TABLE_COLS {
                    return (cols, true);
                }
                cols.push(key.clone());
            }
        }
    }
    (cols, false)
}

impl BoundedWriter {
    fn write_table_fn(
        &mut self,
        headers: &[&str],
        row_count: usize,
        total_rows: usize,
        is_md: bool,
        mut fill_row: impl FnMut(usize, &mut Vec<String>),
    ) {
        if headers.is_empty() || self.check_full_before_item() {
            return;
        }
        let emit = |w: &mut Self, cells: &[String]| {
            w.push_line(&if is_md {
                format!("| {} |", cells.join(" | "))
            } else {
                cells.join("\t")
            });
        };
        let hcells: Vec<_> = headers
            .iter()
            .map(|h| self.escape_cell(h, MAX_DATA_CELL_CHARS, is_md))
            .collect();
        emit(self, &hcells);
        if is_md {
            self.push_line(&format!("| {} |", vec!["---"; headers.len()].join(" | ")));
        }
        let mut raw = Vec::with_capacity(headers.len());
        for idx in 0..row_count.min(MAX_DATA_TABLE_ROWS) {
            if self.check_full_before_item() {
                break;
            }
            raw.clear();
            fill_row(idx, &mut raw);
            let cells: Vec<_> = (0..headers.len())
                .map(|c| {
                    self.escape_cell(
                        raw.get(c).map_or("", String::as_str),
                        MAX_DATA_CELL_CHARS,
                        is_md,
                    )
                })
                .collect();
            emit(self, &cells);
        }
        self.push_overflow_note(is_md, total_rows, "rows", true);
    }

    fn write_record_blocks(
        &mut self,
        count: usize,
        total_rows: usize,
        heading_level: usize,
        is_md: bool,
        mut emit_fields: impl FnMut(&mut Self, usize),
    ) {
        let hashes = is_md.then(|| "#".repeat(heading_level.clamp(2, 6)));
        for idx in 0..count.min(MAX_DATA_TABLE_ROWS) {
            if self.check_full_before_item() {
                break;
            }
            self.push_line(&match hashes.as_deref() {
                Some(h) => format!("{h} Record {}\n", idx + 1),
                None => format!("[Record {}]", idx + 1),
            });
            emit_fields(self, idx);
            self.push_line("");
        }
        self.push_overflow_note(is_md, total_rows, "records", false);
    }

    fn write_json_table(
        &mut self,
        obj_refs: &[&serde_json::Map<String, Value>],
        cols: &[&DistilledCol<'_>],
        total_rows: usize,
        is_md: bool,
    ) {
        let owned: Vec<_> = cols
            .iter()
            .map(|c| c.path.to_bounded_cow(MAX_DATA_CELL_CHARS))
            .collect();
        let headers: Vec<_> = owned.iter().map(Cow::as_ref).collect();
        let mut lossy = false;
        self.write_table_fn(&headers, obj_refs.len(), total_rows, is_md, |i, out| {
            for c in cols {
                out.push(c.path.get(obj_refs[i]).map_or_else(String::new, |v| {
                    lossy |= is_lossy_scalar_summary(v);
                    format_json_scalar_with_date(c.is_date, v)
                }));
            }
        });
        self.omission_count += usize::from(lossy);
    }

    fn write_json_object_rows(
        &mut self,
        obj_refs: &[&serde_json::Map<String, Value>],
        precomputed_cols: Option<(Vec<String>, bool)>,
        is_md: bool,
        heading_level: usize,
    ) {
        let (cols, wide) = precomputed_cols.unwrap_or_else(|| collect_object_columns(obj_refs));
        if !cols.is_empty() && !wide {
            let dcols: Vec<_> = cols
                .iter()
                .map(|c| DistilledCol {
                    path: DistilledPath::Top(c),
                    is_date: false,
                })
                .collect();
            let refs: Vec<_> = dcols.iter().collect();
            self.omission_count += usize::from(obj_refs.len() > MAX_DATA_TABLE_ROWS);
            return self.write_json_table(obj_refs, &refs, obj_refs.len(), is_md);
        }
        self.omission_count += usize::from(
            obj_refs.len() > MAX_DATA_TABLE_ROWS
                || obj_refs.iter().take(MAX_DATA_TABLE_ROWS).any(|m| {
                    m.len() > MAX_DATA_TOP_KEYS
                        || m.values()
                            .take(MAX_DATA_TOP_KEYS)
                            .any(is_lossy_scalar_summary)
                }),
        );
        self.write_record_blocks(
            obj_refs.len(),
            obj_refs.len(),
            heading_level,
            is_md,
            |w, idx| {
                for (k, v) in obj_refs[idx].iter().take(MAX_DATA_TOP_KEYS) {
                    if !w.push_escaped_kv(is_md, k, &scalar_summary_cow(v)) {
                        break;
                    }
                }
            },
        );
    }

    fn write_json_array_with_objs(
        &mut self,
        arr: &[Value],
        obj_refs: &[&serde_json::Map<String, Value>],
        is_md: bool,
        heading_level: usize,
        depth: usize,
    ) {
        if arr.is_empty() {
            self.push_line(if is_md { "_Empty array._" } else { "(empty)" });
            return;
        }
        if depth >= MAX_DATA_NESTING_DEPTH {
            self.mark_structural_truncation();
            let em = if is_md { "_" } else { "" };
            self.push_line(&format!(
                "{em}[{} items; max nesting depth reached]{em}",
                arr.len()
            ));
            return;
        }
        if !obj_refs.is_empty() && obj_refs.len() == arr.len() {
            return self.write_json_object_rows(obj_refs, None, is_md, heading_level);
        }
        for (idx, item) in arr.iter().take(MAX_DATA_TABLE_ROWS).enumerate() {
            if self.check_full_before_item() {
                break;
            }
            self.omission_count += usize::from(is_lossy_scalar_summary(item));
            let cell = self.escape_cell(&scalar_summary(item), MAX_DATA_CELL_CHARS, is_md);
            self.push_line(&if is_md {
                format!("- {cell}")
            } else {
                format!("{}. {cell}", idx + 1)
            });
        }
        if arr.len() > MAX_DATA_TABLE_ROWS {
            self.mark_structural_truncation();
            self.push_overflow_note(is_md, arr.len(), "items", true);
        }
    }
}

fn write_table(
    w: &mut BoundedWriter,
    headers: &[String],
    rows: &[Vec<String>],
    total_rows: usize,
    is_md: bool,
) {
    let hdrs: Vec<&str> = headers.iter().map(String::as_str).collect();
    w.write_table_fn(&hdrs, rows.len(), total_rows, is_md, |i, out| {
        out.extend(rows[i].iter().cloned())
    });
}

const JSON_WIDE_COL_THRESHOLD: usize = 4;
const JSON_DISTILL_MIN_HOIST_ROWS: usize = 3;
const JSON_DISTILL_MAX_TABLE_COLS: usize = 8;
const JSON_DISTILL_MAX_VERTICAL_COLS: usize = 12;
const JSON_DISTILL_MAX_FLATTEN_SUBKEYS: usize = 32;
const JSON_DISTILL_MAX_RAW_KEYS: usize = 512;
const MAX_OMITTED_COL_FOOTER_BYTES: usize = 2048;
const MAX_OMITTED_COL_CANDIDATES: usize = 700;
const MAX_EMBEDDED_HTML_BYTES: usize = 4096;

const PRIMARY_TITLE_KEYS: &[&str] = &[
    "title",
    "name",
    "headline",
    "subject",
    "full_name",
    "display_name",
];

const ENVELOPE_CONTAINER_KEYS: &[&str] = &[
    "items", "data", "results", "hits", "records", "rows", "entries", "nodes", "edges", "docs",
    "list", "children", "values",
];

const HTML_BOOL_ATTRS: &str = "async checked controls defer disabled download hidden inert ismap itemscope loop multiple muted noshade nowrap open playsinline readonly required reversed selected";
const EMBEDDED_HTML_TAGS: &str = "a b blockquote br code dd div dl dt em h1 h2 h3 h4 h5 h6 hr i img li ol p pre span strong table td th tr ul";
const EXTRA_GFM_TAGS: &str = "abbr article aside audio base body button canvas caption center cite col colgroup del details dialog embed fieldset figcaption figure font footer form head header html iframe input ins kbd label legend link main mark marquee math meta nav noscript object option q s samp script section select small source style sub summary sup svg tbody template textarea tfoot thead title u var video";

fn word_in(list: &str, word: &str) -> bool {
    !word.is_empty() && list.split(' ').any(|w| w.eq_ignore_ascii_case(word))
}

fn is_date_key(key: &str) -> bool {
    const EXACT: &str = "created date datetime deleted edited epoch exp expires expiry iat issued modified nbf published time timestamp ts updated utc";
    const EXCLUDED_TAIL: &str = "count duration id ids index limit offset size timeout ttl";
    const TOKENS: &str =
        "created date datetime epoch expires expiry modified published time timestamp updated";
    let leaf = key
        .rsplit("->")
        .next()
        .unwrap_or(key)
        .rsplit('.')
        .next()
        .unwrap_or(key);
    if word_in(EXACT, leaf) {
        return true;
    }
    let (mut cur, mut last, mut count, mut has_date, mut prev_lower) =
        (String::new(), String::new(), 0usize, false, false);
    for ch in leaf.chars().chain(std::iter::once('_')) {
        if matches!(ch, '_' | '-' | ' ') || (ch.is_ascii_uppercase() && prev_lower) {
            if !cur.is_empty() {
                has_date |= word_in(TOKENS, &cur);
                count += 1;
                std::mem::swap(&mut last, &mut cur);
                cur.clear();
            }
            prev_lower = false;
        }
        if !matches!(ch, '_' | '-' | ' ') {
            cur.push(ch.to_ascii_lowercase());
            prev_lower = ch.is_ascii_lowercase();
        }
    }
    !word_in(EXCLUDED_TAIL, &last)
        && (has_date || (count >= 2 && matches!(last.as_str(), "at" | "ts")))
}

fn format_json_scalar_with_date(is_date: bool, val: &Value) -> String {
    if is_date {
        if let Some(raw) = val.as_i64() {
            let secs = if (1_000_000_000..=4_000_000_000).contains(&raw) {
                Some(raw)
            } else if (1_000_000_000_000..=4_000_000_000_000).contains(&raw) {
                Some(raw / 1_000)
            } else {
                None
            };
            if let Some(secs) = secs {
                let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
                let (y, m, d) = crate::calendar::civil_from_days(days);
                return format!(
                    "{raw} ({y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC)",
                    rem / 3_600,
                    (rem % 3_600) / 60,
                    rem % 60
                );
            }
        }
    }
    scalar_summary(val)
}

fn format_json_scalar(key: &str, val: &Value) -> String {
    format_json_scalar_with_date(val.is_i64() && is_date_key(key), val)
}

struct ParsedHtmlTag<'a> {
    end: usize,
    name: &'a str,
    is_closing: bool,
    is_self_closing: bool,
    has_attrs: bool,
    has_src_attr: bool,
    preceded_by_ident: bool,
}

fn is_known_html_bool_attr(name: &str) -> bool {
    let b = name.as_bytes();
    (b.len() >= 5
        && (b[..5].eq_ignore_ascii_case(b"data-") || b[..5].eq_ignore_ascii_case(b"aria-")))
        || word_in(HTML_BOOL_ATTRS, name)
}

fn scan_while(bytes: &[u8], mut i: usize, pred: impl Fn(u8) -> bool) -> usize {
    while i < bytes.len() && pred(bytes[i]) {
        i += 1;
    }
    i
}

fn is_unquoted_attr_byte(b: u8) -> bool {
    !matches!(
        b,
        b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'=' | b'<' | b'>' | b'`'
    )
}

// Strict span-preserving tag parser used by cell escaping and embedded-HTML detection.
// `html5ever::tokenizer` cannot replace this directly because it emits no byte offsets,
// collapses bare unknown attributes with `attr=""` (breaking bool-attr rejection), and
// consumes unclosed `<!--` to EOF. Full embedded-HTML rendering still delegates to `html5ever`.
fn parse_html_tag_at(s: &str, lt: usize) -> Option<ParsedHtmlTag<'_>> {
    let bytes = s.as_bytes();
    if bytes.get(lt) != Some(&b'<') {
        return None;
    }
    let preceded_by_ident =
        lt > 0 && (bytes[lt - 1].is_ascii_alphanumeric() || matches!(bytes[lt - 1], b'_' | b':'));
    let mut i = lt + 1;
    let is_closing = bytes.get(i) == Some(&b'/');
    i += usize::from(is_closing);
    if !bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    let name_end = scan_while(bytes, i + 1, |b| b.is_ascii_alphanumeric());
    let name = &s[i..name_end];
    i = name_end;
    let (mut has_attrs, mut has_src_attr, mut is_self_closing) = (false, false, false);
    if is_closing {
        i = scan_while(bytes, i, |b| b.is_ascii_whitespace());
        if bytes.get(i) != Some(&b'>') {
            return None;
        }
    } else {
        loop {
            let ws_start = i;
            i = scan_while(bytes, i, |b| b.is_ascii_whitespace());
            match bytes.get(i).copied()? {
                b'>' => break,
                b'/' if bytes.get(i + 1) == Some(&b'>') => {
                    i += 1;
                    is_self_closing = true;
                    break;
                }
                b if i > ws_start && (b.is_ascii_alphabetic() || matches!(b, b'_' | b':')) => {
                    let attr_end = scan_while(bytes, i + 1, |c| {
                        c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b':' | b'-')
                    });
                    let attr_name = &s[i..attr_end];
                    let after_ws = scan_while(bytes, attr_end, |c| c.is_ascii_whitespace());
                    if bytes.get(after_ws) == Some(&b'=') {
                        let val_start =
                            scan_while(bytes, after_ws + 1, |c| c.is_ascii_whitespace());
                        i = match bytes.get(val_start).copied()? {
                            q @ (b'"' | b'\'') => {
                                val_start + 1 + memchr::memchr(q, &bytes[val_start + 1..])? + 1
                            }
                            v if is_unquoted_attr_byte(v) => {
                                scan_while(bytes, val_start, is_unquoted_attr_byte)
                            }
                            _ => return None,
                        };
                        has_src_attr |= attr_name.eq_ignore_ascii_case("src");
                    } else if !is_known_html_bool_attr(attr_name) {
                        return None;
                    } else {
                        i = attr_end;
                    }
                    has_attrs = true;
                }
                _ => return None,
            }
        }
    }
    Some(ParsedHtmlTag {
        end: i,
        name,
        is_closing,
        is_self_closing,
        has_attrs,
        has_src_attr,
        preceded_by_ident,
    })
}

enum HtmlToken<'a> {
    Comment(usize, usize),
    Tag(usize, ParsedHtmlTag<'a>),
}

fn scan_html_tokens(
    s: &str,
    include_comments: bool,
) -> (Vec<HtmlToken<'_>>, HashMap<unicase::Ascii<&'_ str>, usize>) {
    let (mut tokens, mut closes) = (Vec::new(), HashMap::new());
    let (mut comment_close_missing, mut i) = (false, 0usize);
    while let Some(rel) = s[i..].find('<') {
        let lt = i + rel;
        if include_comments && s[lt..].starts_with("<!--") {
            let end = if comment_close_missing {
                lt + 3
            } else if let Some(off) = s[lt + 4..].find("-->") {
                lt + 6 + off
            } else {
                comment_close_missing = true;
                lt + 3
            };
            tokens.push(HtmlToken::Comment(lt, end));
            i = end + 1;
        } else if let Some(tag) = parse_html_tag_at(s, lt)
            .filter(|t| word_in(EMBEDDED_HTML_TAGS, t.name) || word_in(EXTRA_GFM_TAGS, t.name))
        {
            i = tag.end + 1;
            if tag.is_closing {
                closes.insert(unicase::Ascii::new(tag.name), lt);
            }
            tokens.push(HtmlToken::Tag(lt, tag));
        } else {
            i = lt + 1;
        }
    }
    (tokens, closes)
}

fn is_void_br_hr(tag: &ParsedHtmlTag<'_>) -> bool {
    (tag.name.eq_ignore_ascii_case("br") || tag.name.eq_ignore_ascii_case("hr"))
        && (tag.is_self_closing
            || !tag.preceded_by_ident
            || tag.name.bytes().all(|b| b.is_ascii_lowercase()))
}

fn has_later_close(tag: &ParsedHtmlTag<'_>, closes: &HashMap<unicase::Ascii<&str>, usize>) -> bool {
    closes
        .get(&unicase::Ascii::new(tag.name))
        .is_some_and(|&pos| pos > tag.end)
}

fn escape_html_tags_in_md_cell(s: &str) -> Cow<'_, str> {
    if !s.contains('<') {
        return Cow::Borrowed(s);
    }
    let (stripped, byte_map) = if s.chars().any(super::is_concealed_unicode) {
        let (mut clean, mut map) = (String::with_capacity(s.len()), Vec::with_capacity(s.len()));
        for (idx, ch) in s.char_indices() {
            if !super::is_concealed_unicode(ch) {
                clean.push(ch);
                map.extend(idx..idx + ch.len_utf8());
            }
        }
        (Some(clean), Some(map))
    } else {
        (None, None)
    };
    let (tokens, closes) = scan_html_tokens(stripped.as_deref().unwrap_or(s), true);
    let (mut out, mut cursor) = (None::<String>, 0usize);
    for tok in tokens {
        let (start, end) = match tok {
            HtmlToken::Comment(start, end) => (start, end),
            HtmlToken::Tag(start, tag)
                if tag.is_closing
                    || tag.has_attrs
                    || tag.is_self_closing
                    || has_later_close(&tag, &closes)
                    || (tag.name.len() > 1
                        && (is_void_br_hr(&tag)
                            || (!tag.preceded_by_ident
                                && tag.name.bytes().all(|b| b.is_ascii_lowercase())))) =>
            {
                (start, tag.end)
            }
            _ => continue,
        };
        let (start, end) = byte_map
            .as_deref()
            .map_or((start, end), |m| (m[start], m[end]));
        if start < cursor {
            continue;
        }
        let buf = out.get_or_insert_with(|| String::with_capacity(s.len() + 12));
        buf.push_str(&s[cursor..start]);
        let span_end = (end + 1).min(s.len());
        buf.push_str(&s[start..span_end].replace('<', "&lt;").replace('>', "&gt;"));
        cursor = span_end;
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&s[cursor..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(s),
    }
}

fn looks_like_embedded_html(s: &str) -> bool {
    if s.len() > MAX_EMBEDDED_HTML_BYTES || !s.contains('<') || !s.contains('>') {
        return false;
    }
    let (tokens, closes) = scan_html_tokens(s, false);
    let (mut structural, mut anchored_lower_p) = (0usize, 0usize);
    for token in tokens {
        let HtmlToken::Tag(_, tag) = token else {
            continue;
        };
        if tag.is_closing || !word_in(EMBEDDED_HTML_TAGS, tag.name) {
            continue;
        }
        if has_later_close(&tag, &closes)
            || is_void_br_hr(&tag)
            || (tag.name.eq_ignore_ascii_case("img") && tag.has_src_attr)
        {
            return true;
        }
        if tag.name.len() >= 2 && (tag.has_attrs || !tag.preceded_by_ident) {
            structural += 1;
        } else if tag.name.eq_ignore_ascii_case("p") {
            let is_lower = tag.name.bytes().all(|b| b.is_ascii_lowercase());
            if tag.has_attrs || (!tag.preceded_by_ident && is_lower) {
                structural += 1;
            } else if is_lower {
                anchored_lower_p += 1;
            }
        }
    }
    structural >= 2 || (structural >= 1 && structural + anchored_lower_p >= 2)
}

#[derive(Clone, Copy)]
struct JsonRenderFlags {
    is_md: bool,
    include_images: bool,
    include_links: bool,
}

fn render_embedded_html(fragment: &str, render: JsonRenderFlags) -> String {
    let parsed = super::dom::ParsedHtml::parse(&format!("<html><body>{fragment}</body></html>"));
    let mut raw = if render.is_md {
        let base =
            ::url::Url::parse(super::url::OFFLINE_NO_BASE_URL).expect("valid offline sentinel URL");
        let md = parsed.into_markdown_fragment(
            ExtractionScope::Clean,
            &base,
            render.include_images,
            render.include_links,
        );
        super::markdown::demote_nested_headings(md.trim())
    } else {
        parsed
            .into_plain_text(ExtractionScope::Clean)
            .trim()
            .to_owned()
    };
    super::strip_terminal_escapes_and_controls(&mut raw);
    raw
}

fn detect_single_array_envelope<'a>(
    map: &'a serde_json::Map<String, Value>,
) -> Option<(&'a str, &'a [Value])> {
    if map
        .keys()
        .any(|k| PRIMARY_TITLE_KEYS.iter().any(|t| k.eq_ignore_ascii_case(t)))
    {
        return None;
    }
    let mut candidate: Option<(&'a str, &'a [Value])> = None;
    for (k, v) in map {
        if let Value::Array(arr) = v {
            // Non-container arrays (`included: []`, `errors: []`) or a second array prevent unwrap.
            if arr.is_empty() || !arr.iter().all(Value::is_object) || candidate.is_some() {
                return None;
            }
            candidate = Some((k.as_str(), arr.as_slice()));
        } else if !is_scalar(v)
            && !matches!(v, Value::Object(sub) if sub.len() <= 16 && sub.values().all(|sv| is_inline_json_value(sv) || matches!(sv, Value::Object(inner) if inner.len() <= 8 && inner.values().all(is_scalar))))
        {
            return None;
        }
    }
    let (key, arr) = candidate?;
    ENVELOPE_CONTAINER_KEYS
        .iter()
        .any(|c| key.eq_ignore_ascii_case(c))
        .then_some((key, arr))
}

impl BoundedWriter {
    fn write_envelope_metadata(
        &mut self,
        map: &serde_json::Map<String, Value>,
        skip: Option<&str>,
        prefix: &str,
        depth: usize,
        is_md: bool,
    ) {
        for (key, val) in map {
            if skip == Some(key.as_str()) {
                continue;
            }
            let full = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            if let Value::Object(sub) = val {
                if !sub.is_empty() && depth < 2 {
                    self.write_envelope_metadata(sub, None, &full, depth + 1, is_md);
                    continue;
                }
            }
            if self.check_full_before_item() {
                return;
            }
            if is_lossy_scalar_summary(val) {
                self.mark_structural_truncation();
            }
            let ek = self.escape_cell(&full, 128, is_md);
            let ev = self.escape_cell(&format_json_scalar(&full, val), MAX_DATA_CELL_CHARS, is_md);
            self.push_line(&format!("{}{ek}: {ev}", if is_md { "- " } else { "" }));
        }
    }
}

/// Borrowed column path and disambiguated display name avoiding quadratic
/// string cloning when flattening nested sub-keys under large parent keys.
#[derive(Clone, Copy)]
enum DistilledPath<'a> {
    Top(&'a str),
    Nested {
        parent: &'a str,
        sub: &'a str,
        arrow: bool,
        suffix: u32,
    },
}

fn format_suffix_bytes(mut val: u32, buf: &mut [u8; 12]) -> &[u8] {
    let mut pos = buf.len();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (val % 10) as u8;
        val /= 10;
        if val == 0 {
            buf[pos - 1] = b'#';
            return &buf[pos - 1..];
        }
    }
}

impl<'a> DistilledPath<'a> {
    fn is_nested(self) -> bool {
        matches!(self, Self::Nested { .. })
    }

    fn get(self, map: &'a serde_json::Map<String, Value>) -> Option<&'a Value> {
        match self {
            Self::Top(k) => map.get(k),
            Self::Nested { parent, sub, .. } => map.get(parent)?.as_object()?.get(sub),
        }
    }

    fn as_slices<'b>(self, suffix_buf: &'b mut [u8; 12]) -> [&'b [u8]; 4]
    where
        'a: 'b,
    {
        match self {
            Self::Top(s) => [s.as_bytes(), b"", b"", b""],
            Self::Nested {
                parent,
                sub,
                arrow,
                suffix,
            } => [
                parent.as_bytes(),
                if arrow { b"->" } else { b"." },
                sub.as_bytes(),
                if suffix > 0 {
                    format_suffix_bytes(suffix, suffix_buf)
                } else {
                    b""
                },
            ],
        }
    }

    fn is_date_key(self) -> bool {
        match self {
            Self::Top(k) => is_date_key(k),
            Self::Nested { sub, .. } => is_date_key(sub),
        }
    }

    fn to_bounded_cow(self, max_chars: usize) -> Cow<'a, str> {
        let Self::Nested {
            parent,
            sub,
            arrow,
            suffix,
        } = self
        else {
            let Self::Top(k) = self else { unreachable!() };
            return Cow::Borrowed(k);
        };
        let need = max_chars.saturating_add(1);
        if parent.len() >= need {
            let (mut visible, mut pending_sp) = (0usize, false);
            for (idx, ch) in parent.char_indices() {
                if matches!(
                    ch,
                    '\x1b'
                        | '\u{0090}'
                        | '\u{0098}'
                        | '\u{009B}'
                        | '\u{009D}'
                        | '\u{009E}'
                        | '\u{009F}'
                ) {
                    break;
                }
                if ch.is_whitespace()
                    || matches!(ch, '\u{000B}' | '\u{000C}' | '\u{001C}'..='\u{001F}')
                {
                    pending_sp = visible > 0;
                } else if !ch.is_control() {
                    visible += 1 + usize::from(pending_sp);
                    pending_sp = false;
                    if visible >= need {
                        return Cow::Borrowed(&parent[..idx + ch.len_utf8()]);
                    }
                }
            }
        }
        let sep = if arrow { "->" } else { "." };
        let mut out = format!("{parent}{sep}{sub}");
        if suffix > 0 {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "#{suffix}");
        }
        Cow::Owned(out)
    }
}

impl PartialEq for DistilledPath<'_> {
    fn eq(&self, other: &Self) -> bool {
        if let (Self::Top(a), Self::Top(b)) = (*self, *other) {
            return a == b;
        }
        let (mut ba, mut bb) = ([0u8; 12], [0u8; 12]);
        let (a, b) = (self.as_slices(&mut ba), other.as_slices(&mut bb));
        a.iter().map(|s| s.len()).sum::<usize>() == b.iter().map(|s| s.len()).sum::<usize>()
            && a.iter()
                .rev()
                .flat_map(|s| s.iter().rev())
                .eq(b.iter().rev().flat_map(|s| s.iter().rev()))
    }
}

impl Eq for DistilledPath<'_> {}

impl std::hash::Hash for DistilledPath<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        const HALF: usize = 64;
        const CAP: usize = HALF * 2;
        let mut sbuf = [0u8; 12];
        let slices = self.as_slices(&mut sbuf);
        let total: usize = slices.iter().map(|s| s.len()).sum();
        let (head, used) = (if total <= CAP { total } else { HALF }, total.min(CAP));
        let (mut buf, mut pos) = ([0u8; CAP], 0usize);
        for s in slices {
            let n = s.len().min(head - pos);
            buf[pos..pos + n].copy_from_slice(&s[..n]);
            pos += n;
            if pos == head {
                break;
            }
        }
        if total > CAP {
            let mut end = CAP;
            for s in slices.iter().rev() {
                let n = s.len().min(end - HALF);
                end -= n;
                buf[end..end + n].copy_from_slice(&s[s.len() - n..]);
                if end == HALF {
                    break;
                }
            }
        }
        state.write_usize(total);
        state.write(&buf[..used]);
    }
}

struct DistilledCol<'a> {
    path: DistilledPath<'a>,
    is_date: bool,
}

#[derive(Clone, Copy)]
enum ColHtmlScan {
    Unknown,
    Clean,
    FirstHit(usize),
}

struct CollectedDistilledCols<'a> {
    cols: Vec<DistilledCol<'a>>,
    dropped_cols: Vec<DistilledPath<'a>>,
    dropped_overflow: usize,
    truncated_keys: bool,
    seen_raw: HashSet<DistilledPath<'a>>,
    flattened_subkeys: HashMap<&'a str, HashSet<&'a str>>,
}

impl<'a> DistilledCol<'a> {
    fn new(path: DistilledPath<'a>) -> Self {
        Self {
            path,
            is_date: path.is_date_key(),
        }
    }
}

fn allocate_flattened_col_path<'a>(
    parent: &'a str,
    sub: &'a str,
    seen_raw: &HashSet<DistilledPath<'a>>,
    used: &mut HashSet<DistilledPath<'a>>,
) -> DistilledPath<'a> {
    let mut suffix = 0u32;
    loop {
        let candidate = DistilledPath::Nested {
            parent,
            sub,
            arrow: suffix != 0,
            suffix: if suffix <= 1 { 0 } else { suffix },
        };
        if !seen_raw.contains(&candidate) && used.insert(candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

fn collect_distilled_columns<'a>(
    items: &[&'a serde_json::Map<String, Value>],
) -> CollectedDistilledCols<'a> {
    let sample = &items[..items.len().min(MAX_DATA_TABLE_ROWS)];
    let (mut raw_keys, mut seen_raw, mut truncated_keys) = (Vec::new(), HashSet::new(), false);
    'k: for map in sample {
        for key in map.keys() {
            if seen_raw.insert(DistilledPath::Top(key.as_str())) {
                if raw_keys.len() >= JSON_DISTILL_MAX_RAW_KEYS {
                    truncated_keys = true;
                    break 'k;
                }
                raw_keys.push(key.as_str());
            }
        }
    }
    let (mut used, mut cols, mut dropped_cols, mut dropped_overflow, mut flattened_subkeys) = (
        HashSet::new(),
        Vec::new(),
        Vec::new(),
        0usize,
        HashMap::new(),
    );
    let flatten = raw_keys.len() > JSON_WIDE_COL_THRESHOLD;
    for key in raw_keys {
        if !flatten {
            cols.push(DistilledCol::new(DistilledPath::Top(key)));
            continue;
        }
        let (mut has_obj, mut all_obj, mut local_overflow) = (false, true, 0usize);
        let (mut subkeys, mut seen_sub, mut dropped) = (Vec::new(), HashSet::new(), Vec::new());
        let (mut non_scalar, mut seen_ns) = (Vec::new(), HashSet::new());
        let rem = MAX_OMITTED_COL_CANDIDATES.saturating_sub(dropped_cols.len());
        for map in sample {
            match map.get(key) {
                None | Some(Value::Null) => {}
                Some(Value::Object(sub)) => {
                    has_obj = true;
                    for (sk, sv) in sub {
                        let sk = sk.as_str();
                        if !is_inline_json_value(sv) {
                            if seen_ns.insert(sk) {
                                non_scalar.push(sk);
                            }
                        } else if seen_sub.insert(sk) {
                            if subkeys.len() < JSON_DISTILL_MAX_FLATTEN_SUBKEYS {
                                subkeys.push(sk);
                            } else if dropped.len() < rem {
                                dropped.push(sk);
                            } else {
                                local_overflow += 1;
                            }
                        }
                    }
                }
                Some(_) => {
                    all_obj = false;
                    break;
                }
            }
        }
        if has_obj && all_obj && !subkeys.is_empty() {
            flattened_subkeys.insert(key, subkeys.iter().copied().collect());
            cols.extend(subkeys.into_iter().map(|sk| {
                DistilledCol::new(allocate_flattened_col_path(key, sk, &seen_raw, &mut used))
            }));
            for sk in dropped
                .into_iter()
                .chain(non_scalar.into_iter().filter(|sk| !seen_sub.contains(sk)))
            {
                truncated_keys = true;
                if dropped_cols.len() < MAX_OMITTED_COL_CANDIDATES {
                    dropped_cols.push(allocate_flattened_col_path(key, sk, &seen_raw, &mut used));
                } else {
                    dropped_overflow += 1;
                }
            }
            truncated_keys |= local_overflow > 0;
            dropped_overflow += local_overflow;
        } else {
            let path = DistilledPath::Top(key);
            used.insert(path);
            cols.push(DistilledCol::new(path));
        }
    }
    CollectedDistilledCols {
        cols,
        dropped_cols,
        dropped_overflow,
        truncated_keys,
        seen_raw,
        flattened_subkeys,
    }
}

impl BoundedWriter {
    fn write_omitted_columns_footer(
        &mut self,
        omitted: &[DistilledPath<'_>],
        extra: usize,
        is_md: bool,
    ) {
        let total = omitted.len() + extra;
        if total == 0 || self.check_full_before_item() {
            return;
        }
        let cap = MAX_OMITTED_COL_FOOTER_BYTES.min(if self.truncated {
            0
        } else {
            self.limit.saturating_sub(self.buf.len())
        });
        let (mut body, mut emitted) = (String::new(), 0usize);
        for &path in omitted {
            let esc = self.escape_col(path, is_md, 128);
            if emitted > 0 && body.len() + 2 + esc.len() > cap {
                break;
            }
            if emitted > 0 {
                body.push_str(", ");
            }
            body.push_str(&esc);
            emitted += 1;
        }
        if total > emitted {
            self.mark_structural_truncation();
            body.push_str(&format!(
                "{}... (+{} more)",
                if emitted > 0 { ", " } else { "" },
                total - emitted
            ));
        }
        if is_md {
            self.push_line("");
        }
        self.push_note(is_md, &format!("Omitted columns: {body}"));
    }

    fn write_distilled_json_array_with_objs(
        &mut self,
        arr: &[Value],
        obj_refs: &[&serde_json::Map<String, Value>],
        typed_arr: Option<&[Value]>,
        render: JsonRenderFlags,
        heading_level: usize,
        depth: usize,
    ) {
        let is_md = render.is_md;
        let is_empty = |v: Option<&Value>| {
            matches!(v, None | Some(Value::Null))
                || matches!(v, Some(Value::String(s)) if s.trim().is_empty())
        };
        let Some(collected) = (!arr.is_empty()
            && depth < MAX_DATA_NESTING_DEPTH
            && !obj_refs.is_empty()
            && obj_refs.len() == arr.len())
        .then(|| collect_distilled_columns(obj_refs))
        .filter(|c| !c.cols.is_empty()) else {
            return self.write_json_array_with_objs(arr, obj_refs, is_md, heading_level, depth);
        };
        let sample_len = obj_refs.len().min(MAX_DATA_TABLE_ROWS);
        let structural_omission = collected.truncated_keys
            || !collected.dropped_cols.is_empty()
            || collected.dropped_overflow > 0
            || obj_refs.len() > sample_len;
        let all_cols = &collected.cols;
        let mut varying_indices = Vec::new();
        if obj_refs.len() >= JSON_DISTILL_MIN_HOIST_ROWS && all_cols.len() > JSON_WIDE_COL_THRESHOLD
        {
            let (mut constants, mut empties) = (Vec::new(), Vec::new());
            let typed_objs: Option<Vec<_>> = typed_arr
                .filter(|ta| ta.len() == arr.len())
                .and_then(|ta| ta.iter().map(Value::as_object).collect());
            for (idx, col) in all_cols.iter().enumerate() {
                let first = col.path.get(obj_refs[0]);
                let first_t = typed_objs.as_deref().map(|to| col.path.get(to[0]));
                let same = obj_refs[1..].iter().enumerate().all(|(i, m)| {
                    col.path.get(m) == first
                        && typed_objs
                            .as_deref()
                            .zip(first_t)
                            .is_none_or(|(to, ft)| col.path.get(to[i + 1]) == ft)
                });
                match (
                    same,
                    is_empty(first),
                    first.filter(|v| !is_lossy_scalar_summary(v)),
                ) {
                    (true, true, _) => empties.push(col.path),
                    (true, false, Some(v)) => {
                        constants.push((col.path, format_json_scalar_with_date(col.is_date, v)))
                    }
                    _ => varying_indices.push(idx),
                }
            }
            if (!constants.is_empty() || !empties.is_empty()) && !self.check_full_before_item() {
                self.push_line(&if is_md {
                    format!("{} Shared fields\n", "#".repeat(heading_level.clamp(2, 6)))
                } else {
                    "[Shared fields]".into()
                });
                for (k, v) in &constants {
                    if !self.push_escaped_kv(is_md, &k.to_bounded_cow(MAX_DATA_CELL_CHARS), v) {
                        break;
                    }
                }
                if !empties.is_empty() && !self.check_full_before_item() {
                    let names: Vec<_> = empties
                        .iter()
                        .map(|&n| self.escape_col(n, is_md, 128))
                        .collect();
                    self.push_kv(is_md, "Empty/null in all records", &names.join(", "));
                }
                self.push_line("");
            }
            if varying_indices.is_empty() {
                let unseen_tail = obj_refs.len() > sample_len
                    && obj_refs[sample_len..].iter().any(|map| {
                        map.iter().any(|(k, v)| {
                            !collected.seen_raw.contains(&DistilledPath::Top(k.as_str()))
                                || collected.flattened_subkeys.get(k.as_str()).is_some_and(|subs| {
                                    matches!(v, Value::Object(sub) if sub.keys().any(|sk| !subs.contains(sk.as_str())))
                                        || !matches!(v, Value::Null | Value::Object(_))
                                })
                        })
                    });
                let msg = match (arr.len() > sample_len, unseen_tail, structural_omission) {
                    (true, true, _) => format!(
                        "Showing shared fields for first {sample_len} of {} records; later records contain additional fields",
                        arr.len()
                    ),
                    (true, false, _) => {
                        format!("Showing {sample_len} of {} records (shared fields above)", arr.len())
                    }
                    (false, _, true) => {
                        format!("All {} records share the scalar fields above", arr.len())
                    }
                    (false, _, false) => {
                        self.push_note(
                            is_md,
                            &format!("All {} records share the fields above", arr.len()),
                        );
                        return;
                    }
                };
                self.mark_structural_truncation();
                self.push_note(is_md, &msg);
                return self.write_omitted_columns_footer(
                    &collected.dropped_cols,
                    collected.dropped_overflow,
                    is_md,
                );
            }
        } else {
            varying_indices.extend(0..all_cols.len());
        }
        let mut scans = vec![ColHtmlScan::Unknown; all_cols.len()];
        let mut use_vertical = false;
        for &idx in &varying_indices {
            if let Some(r) = obj_refs[..sample_len].iter().position(|m| matches!(all_cols[idx].path.get(m), Some(Value::String(s)) if looks_like_embedded_html(s))) {
                scans[idx] = ColHtmlScan::FirstHit(r);
                use_vertical = true;
                break;
            }
            scans[idx] = ColHtmlScan::Clean;
        }
        let max_cols = if use_vertical {
            JSON_DISTILL_MAX_VERTICAL_COLS
        } else {
            JSON_DISTILL_MAX_TABLE_COLS
        };
        let (selected, mut omitted) = if varying_indices.len() > max_cols {
            let mut scored: Vec<_> = varying_indices
                .iter()
                .map(|&idx| {
                    let col = &all_cols[idx];
                    let (mut present, mut width, mut distinct) = (0usize, 0usize, HashSet::new());
                    for m in &obj_refs[..sample_len] {
                        if let Some(v) = col.path.get(m).filter(|v| !is_empty(Some(v))) {
                            let txt = scalar_summary_cow(v);
                            present += 1;
                            width += txt.chars().count();
                            distinct.insert(txt);
                        }
                    }
                    let base = if present == 0 {
                        0.0
                    } else {
                        (distinct.len() as f64 / present as f64)
                            / (width as f64 / present as f64).max(1.0)
                    };
                    (
                        idx,
                        if col.path.is_nested() {
                            base * 0.25
                        } else {
                            base
                        },
                    )
                })
                .collect();
            scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let mut kept: Vec<_> = scored.iter().take(max_cols).map(|&(i, _)| i).collect();
            kept.sort_unstable();
            let omitted = varying_indices
                .iter()
                .filter(|i| !kept.contains(i))
                .map(|&i| all_cols[i].path)
                .collect();
            (kept, omitted)
        } else {
            (varying_indices, Vec::new())
        };
        omitted.extend_from_slice(&collected.dropped_cols);
        self.omission_count += usize::from(
            structural_omission || !omitted.is_empty() || collected.dropped_overflow > 0,
        );
        if use_vertical {
            let rcols: Vec<_> = selected
                .iter()
                .take(MAX_DATA_TOP_KEYS)
                .map(|&i| {
                    (
                        &all_cols[i],
                        scans[i],
                        self.escape_col(all_cols[i].path, is_md, MAX_DATA_CELL_CHARS),
                    )
                })
                .collect();
            self.write_record_blocks(obj_refs.len(), arr.len(), heading_level, is_md, |w, idx| {
                for (col, scan, ek) in &rcols {
                    if w.check_full_before_item() {
                        break;
                    }
                    let val = col.path.get(obj_refs[idx]);
                    if let Some(Value::String(s)) = val {
                        if match *scan {
                            ColHtmlScan::Clean => false,
                            ColHtmlScan::FirstHit(h) => {
                                idx == h || (idx > h && looks_like_embedded_html(s))
                            }
                            ColHtmlScan::Unknown => looks_like_embedded_html(s),
                        } {
                            let rendered = render_embedded_html(s, render);
                            if !rendered.contains('\n') {
                                w.push_kv(is_md, ek, &rendered);
                            } else {
                                w.push_line(&if is_md {
                                    format!("- **{ek}**:\n\n{rendered}\n")
                                } else {
                                    format!("{ek}:\n{rendered}")
                                });
                            }
                            continue;
                        }
                    }
                    let text = val.map_or_else(String::new, |v| {
                        w.omission_count += usize::from(is_lossy_scalar_summary(v));
                        format_json_scalar_with_date(col.is_date, v)
                    });
                    let ev = w.escape_cell(&text, MAX_DATA_CELL_CHARS, is_md);
                    w.push_kv(is_md, ek, &ev);
                }
            });
        } else {
            let cols: Vec<_> = selected.iter().map(|&i| &all_cols[i]).collect();
            self.write_json_table(obj_refs, &cols, arr.len(), is_md);
        }
        self.write_omitted_columns_footer(&omitted, collected.dropped_overflow, is_md);
    }

    fn write_json_object(
        &mut self,
        map: &serde_json::Map<String, Value>,
        typed_map: Option<&serde_json::Map<String, Value>>,
        render: JsonRenderFlags,
        heading_level: usize,
        depth: usize,
        distill: bool,
    ) {
        let is_md = render.is_md;
        if map.is_empty() {
            self.push_line(if is_md { "_Empty object._" } else { "(empty)" });
            return;
        }
        if depth >= MAX_DATA_NESTING_DEPTH {
            self.mark_structural_truncation();
            let em = if is_md { "_" } else { "" };
            self.push_line(&format!(
                "{em}{{{} keys; max nesting depth reached}}{em}",
                map.len()
            ));
            return;
        }
        let (mut scalar_rows, mut html_fields, mut nested) = (Vec::new(), Vec::new(), Vec::new());
        for (key, val) in map.iter().take(MAX_DATA_TOP_KEYS) {
            match val {
                Value::String(s) if distill && looks_like_embedded_html(s) => {
                    html_fields.push((key, s.as_str()))
                }
                v if is_inline_json_value(v) => scalar_rows.push((
                    key.as_str(),
                    if distill {
                        format_json_scalar(key, v)
                    } else {
                        scalar_summary(v)
                    },
                )),
                v => nested.push((key, v)),
            }
        }
        if !scalar_rows.is_empty() {
            if is_md {
                self.write_table_fn(
                    &["Key", "Value"],
                    scalar_rows.len(),
                    scalar_rows.len(),
                    true,
                    |i, out| out.extend([scalar_rows[i].0.to_owned(), scalar_rows[i].1.clone()]),
                );
            } else {
                for (k, v) in &scalar_rows {
                    if !self.push_escaped_kv(false, k, v) {
                        break;
                    }
                }
            }
            self.push_line("");
        }
        let hashes = "#".repeat(heading_level.clamp(2, 6));
        for (key, raw_html) in html_fields {
            if self.check_full_before_item() {
                break;
            }
            self.push_key_heading_noted(
                &hashes,
                key,
                is_md,
                self.track_outline.then(|| "string (HTML)".into()),
            );
            self.push_line(&render_embedded_html(raw_html, render));
            self.push_line("");
        }
        for (key, val) in nested {
            if self.check_full_before_item() {
                break;
            }
            self.push_key_heading_noted(
                &hashes,
                key,
                is_md,
                self.track_outline
                    .then(|| json_value_outline_note(val))
                    .flatten(),
            );
            let (next_h, typed_v) = (
                (heading_level + 1).min(6),
                typed_map.and_then(|tm| tm.get(key)),
            );
            match val {
                Value::Array(arr) => {
                    let objs: Vec<_> = arr.iter().filter_map(Value::as_object).collect();
                    if distill {
                        self.write_distilled_json_array_with_objs(
                            arr,
                            &objs,
                            typed_v.and_then(Value::as_array).map(Vec::as_slice),
                            render,
                            next_h,
                            depth + 1,
                        );
                    } else {
                        self.write_json_array_with_objs(arr, &objs, is_md, next_h, depth + 1);
                    }
                }
                Value::Object(sub) => self.write_json_object(
                    sub,
                    typed_v.and_then(Value::as_object),
                    render,
                    next_h,
                    depth + 1,
                    distill,
                ),
                _ => {}
            }
            self.push_line("");
        }
        if map.len() > MAX_DATA_TOP_KEYS {
            self.mark_structural_truncation();
            if !self.is_full() {
                self.push_note(
                    is_md,
                    &format!("Showing {MAX_DATA_TOP_KEYS} of {} keys", map.len()),
                );
            }
        }
    }
}

fn project_json(
    body: &str,
    options: &ExtractOptions,
    input_too_large: bool,
) -> ExtractedDocumentDraft {
    use super::openapi::{Selection, Specification, MAX_OPENAPI_OUTPUT_BYTES};

    let val: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => {
            return render_malformed_fallback(body, DataFormat::Json, options, input_too_large)
                .into()
        }
    };
    if let Some(api) = Specification::detect(&val) {
        let selection = Selection::from_options(options);
        let limit = if matches!(selection, Selection::Sections(_)) {
            options
                .max_bytes
                .unwrap_or(MAX_OPENAPI_OUTPUT_BYTES)
                .min(MAX_OPENAPI_OUTPUT_BYTES)
        } else {
            MAX_OPENAPI_OUTPUT_BYTES
        };
        let mut writer = BoundedWriter::new(limit);
        let (selection, refs_warn, open_api_spans) = api.render(&mut writer, options, selection);
        let out_warn = data_warning(DataFormat::Json, input_too_large, false, writer.truncated);
        let warning = match (out_warn, refs_warn) {
            (Some(a), Some(b)) => Some(format!("{a}; {b}")),
            (a, b) => a.or(b),
        };
        let document = ExtractedDocument::plain(
            api.title().map(str::to_owned),
            writer.buf.trim().to_owned(),
            writer.is_truncated() || input_too_large,
        )
        .with_warning(warning);
        return ExtractedDocumentDraft {
            document,
            selection,
            open_api_spans,
        };
    }
    if options.scope == ExtractionScope::Full {
        drop(val);
        return render_full_mode(body, DataFormat::Json, options, input_too_large).into();
    }
    let root_type = match val {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    let allow_distill = options.focus.is_none();
    let (val, typed_val) = match query_wants_raw_numbers(options)
        .then(|| preserve_numbers_rewritten(body))
        .flatten()
    {
        Some(preserved) => (preserved, allow_distill.then_some(val)),
        None => (val, None),
    };
    let is_md = options.format == OutputFormat::Markdown;
    let render = JsonRenderFlags {
        is_md,
        include_images: options.include_images,
        include_links: options.include_links,
    };
    let mut w = BoundedWriter::new_for(options);
    w.push_summary_header_noted(
        is_md,
        &["Format: JSON".into(), format!("Root type: {root_type}")],
        w.track_outline
            .then(|| json_root_outline_note(&val, root_type, allow_distill)),
    );
    let res = match (&val, typed_val.as_ref()) {
        (Value::Object(map), tv) => {
            if let Some((ck, arr)) = detect_single_array_envelope(map) {
                let ta = tv
                    .and_then(Value::as_object)
                    .and_then(|tm| tm.get(ck))
                    .and_then(Value::as_array)
                    .map(Vec::as_slice);
                Some(project_json_array(
                    &mut w,
                    arr,
                    ta,
                    options,
                    render,
                    Some((map, ck)),
                ))
            } else {
                w.push_line(&format!(
                    "{}Top-level keys: {}",
                    if is_md { "- " } else { "" },
                    map.len()
                ));
                w.push_line("");
                w.write_json_object(
                    map,
                    tv.and_then(Value::as_object),
                    render,
                    2,
                    0,
                    allow_distill,
                );
                None
            }
        }
        (Value::Array(arr), tv) => Some(project_json_array(
            &mut w,
            arr,
            tv.and_then(Value::as_array).map(Vec::as_slice),
            options,
            render,
            None,
        )),
        _ => {
            w.push_line("");
            if is_md {
                w.push_noted_heading("## Value", w.track_outline.then(|| root_type.to_owned()));
            } else {
                w.push_line("[Value]");
            }
            let cell = w.escape_cell(&scalar_summary(&val), MAX_DATA_CELL_CHARS, is_md);
            w.push_line(&cell);
            None
        }
    };
    let mut selection = res.unwrap_or(super::AppliedSelection::None);
    // Validate decoded matches and recover nested hits hidden behind lossy previews.
    if matches!(selection, super::AppliedSelection::None) && options.focus.is_some() {
        let focus = RowFocus::<()>::new(options);
        let phrase = options
            .focus
            .as_deref()
            .and_then(super::focus::priority_phrase);
        let has_val = focus.best_json_hit(&val, phrase.as_deref()).is_some();
        let has_key = !has_val && focus.key_hit(&val).is_some();
        if !has_val && !has_key && (!focus.atomic.is_empty() || w.is_truncated()) {
            selection = super::AppliedSelection::Rows { matched: false };
        } else if (has_val || has_key) && w.is_truncated() {
            w.write_json_focus_cells(
                &focus,
                std::iter::once(&val),
                has_val,
                phrase.as_deref(),
                is_md,
                focus_budget(options),
            );
            selection = super::AppliedSelection::Rows { matched: true };
        }
    }
    finish_projection(
        w,
        DataFormat::Json,
        ProjFlags {
            input_too_large,
            ..Default::default()
        },
        selection,
        options,
    )
}

#[derive(Default, Clone, Copy)]
struct ProjFlags {
    input_too_large: bool,
    bad_lines: bool,
    row_cap: bool,
    extra_truncated: bool,
}

fn finish_projection(
    mut w: BoundedWriter,
    format: DataFormat,
    flags: ProjFlags,
    mut selection: super::AppliedSelection,
    options: &ExtractOptions,
) -> ExtractedDocumentDraft {
    let warning = data_warning(format, flags.input_too_large, flags.bad_lines, w.truncated);
    let truncated = w.is_truncated()
        || flags.input_too_large
        || flags.row_cap
        || flags.extra_truncated
        || flags.bad_lines;
    let mut content = std::mem::take(&mut w.buf);
    content.truncate(content.trim_end().len());
    let mut document = ExtractedDocument::plain(None, content, truncated).with_warning(warning);
    document.mark_incomplete_if(
        flags.input_too_large,
        super::CompletenessFlags::UPSTREAM_CLIPPED,
    );
    document.mark_incomplete_if(flags.bad_lines, super::CompletenessFlags::MALFORMED_RECORD);
    document.mark_incomplete_if(flags.row_cap, super::CompletenessFlags::ROW_CAP_TRUNCATED);
    if options.outline
        && options.format == OutputFormat::Markdown
        && matches!(selection, super::AppliedSelection::None)
    {
        let outline = super::focus::extract_outline_with_notes(&document.content, &w.outline_notes);
        document.content = outline.content;
        if let Some(ow) = outline.warning {
            document.warning = Some(
                document
                    .warning
                    .take()
                    .map_or(ow.clone(), |p| format!("{p}; {ow}")),
            );
        }
        selection = super::AppliedSelection::Outline;
    }
    ExtractedDocumentDraft {
        selection,
        ..document.into()
    }
}

fn plural<'a>(count: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 {
        singular
    } else {
        plural
    }
}

fn format_outline_label_preview(labels: &[String], has_more: bool, max_preview: usize) -> String {
    let mut out: Vec<String> = labels
        .iter()
        .take(max_preview)
        .map(|l| escape_md_cell(l, 48).0)
        .collect();
    if has_more || labels.len() > max_preview {
        out.push("…".to_string());
    }
    out.join(", ")
}

fn outline_table_note(
    count: usize,
    unit: &str,
    cols: &[String],
    has_more: bool,
    max: usize,
) -> String {
    let base = format!("{count} {unit}");
    if cols.is_empty() {
        base
    } else {
        format!(
            "{base}; cols: {}",
            format_outline_label_preview(cols, has_more, max)
        )
    }
}

fn json_value_outline_note(val: &Value) -> Option<String> {
    match val {
        Value::Object(sub) => Some(format!(
            "object ({} {})",
            sub.len(),
            plural(sub.len(), "key", "keys")
        )),
        Value::Array(arr) => {
            let (cols, wide) = if !arr.is_empty() && arr.iter().all(Value::is_object) {
                let objs: Vec<_> = arr.iter().filter_map(Value::as_object).collect();
                collect_object_columns(&objs)
            } else {
                (Vec::new(), false)
            };
            Some(format!(
                "array ({})",
                outline_table_note(
                    arr.len(),
                    plural(arr.len(), "item", "items"),
                    &cols,
                    wide,
                    6
                )
            ))
        }
        _ => None,
    }
}

fn json_root_outline_note(val: &Value, root_type: &str, distill: bool) -> String {
    match val {
        Value::Object(map) => {
            if let Some((ck, arr)) = detect_single_array_envelope(map) {
                let mut meta_it = map.keys().filter(|k| k.as_str() != ck);
                let meta: Vec<_> = meta_it.by_ref().take(4).cloned().collect();
                let base = format!("{} {}", arr.len(), plural(arr.len(), "item", "items"));
                let inner = if meta.is_empty() {
                    base
                } else {
                    format!(
                        "{base}; meta: {}",
                        format_outline_label_preview(&meta, meta_it.next().is_some(), 4)
                    )
                };
                return format!("JSON object, {} ({inner})", escape_md_cell(ck, 48).0);
            }
            let scalars: Vec<_> = map
                .iter()
                .take(MAX_DATA_TOP_KEYS)
                .filter(|(_, v)| {
                    !(distill && matches!(v, Value::String(s) if looks_like_embedded_html(s)))
                        && is_inline_json_value(v)
                })
                .map(|(k, _)| k.clone())
                .collect();
            let base = format!(
                "JSON object, {} {}",
                map.len(),
                plural(map.len(), "key", "keys")
            );
            if scalars.is_empty() {
                base
            } else {
                format!(
                    "{base} (scalars: {})",
                    format_outline_label_preview(&scalars, false, 6)
                )
            }
        }
        Value::Array(arr) => format!(
            "JSON array ({} {})",
            arr.len(),
            plural(arr.len(), "item", "items")
        ),
        _ => format!("JSON {root_type}"),
    }
}

impl BoundedWriter {
    fn write_matched_json_rows<T>(
        &mut self,
        focus: &RowFocus<T>,
        rows: &[&Value],
        total: usize,
        has_val_phrase: (bool, Option<&str>),
        options: &ExtractOptions,
        wide_ndjson: (bool, bool),
    ) -> bool {
        let (has_value_hits, phrase) = has_val_phrase;
        let (wide, is_ndjson) = wide_ndjson;
        let is_md = options.format == OutputFormat::Markdown;
        let budget = focus_budget(options);
        let selected_objs: Vec<_> = rows.iter().filter_map(|v| v.as_object()).collect();
        let max_cols = if is_ndjson {
            MAX_DATA_TOP_KEYS
        } else {
            MAX_DATA_TABLE_COLS
        };
        let mut use_focus = selected_objs.len() != rows.len()
            || (!is_ndjson && wide)
            || selected_objs
                .iter()
                .any(|m| m.len() > max_cols || m.values().any(value_has_preview_loss));
        if !use_focus {
            let pre = (!is_ndjson).then(|| collect_object_columns(&selected_objs));
            if pre.as_ref().is_some_and(|&(_, w)| w) {
                use_focus = true;
            } else {
                self.push_line(&format!(
                    "Showing {} matching rows of {total} total",
                    selected_objs.len()
                ));
                if is_ndjson {
                    self.push_line("");
                }
                self.write_json_object_rows(&selected_objs, pre, is_md, 3);
                use_focus = self.truncated || self.len() > budget;
            }
        }
        if use_focus {
            self.write_json_focus_cells(
                focus,
                rows.iter().copied(),
                has_value_hits,
                phrase,
                is_md,
                budget,
            );
        }
        use_focus
    }

    fn write_json_focus_cells<'a, T>(
        &mut self,
        focus: &RowFocus<T>,
        rows: impl IntoIterator<Item = &'a Value>,
        has_value_hits: bool,
        phrase: Option<&str>,
        is_md: bool,
        budget: usize,
    ) {
        *self = Self::new(MAX_DATA_OUTPUT_BYTES);
        for row in rows {
            let keep = if has_value_hits {
                let Some((path, value, a, b)) = focus.best_json_hit(row, phrase) else {
                    continue;
                };
                self.write_focus_pair(
                    is_md,
                    budget,
                    &path,
                    None,
                    &focused_cell(&value, a, b),
                    &value[a..b],
                )
            } else {
                let Some((path, value, span)) = focus.key_hit(row) else {
                    continue;
                };
                self.write_focus_pair(
                    is_md,
                    budget,
                    &focused_cell(&path, span.start, span.end),
                    Some(&path[span]),
                    scalar_summary_cow(value).as_ref(),
                    "",
                )
            };
            if !keep {
                break;
            }
        }
        self.mark_structural_truncation();
    }
}

fn project_json_array(
    w: &mut BoundedWriter,
    arr: &[Value],
    typed_arr: Option<&[Value]>,
    options: &ExtractOptions,
    render: JsonRenderFlags,
    envelope: Option<(&serde_json::Map<String, Value>, &str)>,
) -> super::AppliedSelection {
    let is_md = render.is_md;
    let obj_refs: Vec<&serde_json::Map<String, Value>> =
        arr.iter().filter_map(Value::as_object).collect();
    let all_objects = !obj_refs.is_empty() && obj_refs.len() == arr.len();
    let has_cols = all_objects && (envelope.is_none() || options.focus.is_some());
    let (cols, wide) = if has_cols {
        collect_object_columns(&obj_refs)
    } else {
        (Vec::new(), false)
    };
    let emit_stats = envelope.is_none()
        && !wide
        && (options.focus.is_some() || cols.len() <= JSON_WIDE_COL_THRESHOLD);
    let mut summary = String::new();
    let mut focus = RowFocus::new(options);
    let phrase = options
        .focus
        .as_deref()
        .and_then(super::focus::priority_phrase);
    let (mut preferred, mut key_hits) = (Vec::new(), Vec::new());
    let focused = options.focus.is_some()
        && (arr.len() > MAX_DATA_TABLE_ROWS
            || !focus.atomic.is_empty()
            || json_rows_have_preview_loss(arr, all_objects, wide));
    if emit_stats || focused {
        let mut stats: Vec<ColumnStats> = cols.iter().map(|_| ColumnStats::default()).collect();
        for row in arr {
            if focused {
                focus.observe_json(
                    row,
                    phrase.as_deref(),
                    &mut preferred,
                    &mut key_hits,
                    || row,
                );
            }
            if emit_stats {
                if let Some(obj) = row.as_object() {
                    for (col, stat) in cols.iter().zip(&mut stats) {
                        if let Some(v) = obj.get(col).filter(|v| !v.is_null()) {
                            stat.observe(&scalar_summary_cow(v));
                        }
                    }
                }
            }
        }
        if emit_stats {
            for (col, stat) in cols.iter().zip(stats) {
                summary.push_str(&stat.summary(col, arr.len(), is_md));
                summary.push('\n');
            }
        }
    }
    let budget = focus_budget(options);
    let has_value_hits = focus.finish_json(preferred, key_hits);
    let matched = focused && !focus.hits.is_empty();
    let envelope_meta_matched = !matched
        && focused
        && envelope.is_some_and(|(map, ck)| {
            map.iter().any(|(k, v)| {
                k != ck
                    && (focus.hit(k).is_some()
                        || focus.json_rank(v).0 > 0
                        || focus.key_hit(v).is_some())
            })
        });
    let selection = if focused && !envelope_meta_matched {
        super::AppliedSelection::Rows { matched }
    } else {
        super::AppliedSelection::None
    };

    let summary_at = w.len();
    let records_note = (w.track_outline && is_md).then(|| {
        let (oc, ow) = if !cols.is_empty() {
            (Cow::Borrowed(cols.as_slice()), wide)
        } else if all_objects {
            let (c, w) = collect_object_columns(&obj_refs);
            (Cow::Owned(c), w)
        } else {
            (Cow::Borrowed([].as_slice()), false)
        };
        outline_table_note(arr.len(), plural(arr.len(), "item", "items"), &oc, ow, 8)
    });
    if let Some((map, container_key)) = envelope {
        let escaped_key = w.escape_cell(container_key, 128, is_md);
        w.push_line(&format!(
            "{}Container: {escaped_key} ({} items)",
            if is_md { "- " } else { "" },
            arr.len()
        ));
        w.write_envelope_metadata(map, Some(container_key), "", 0, is_md);
        w.push_line("");
    } else if is_md {
        w.push_line(&format!("- Items: {}", arr.len()));
        if !cols.is_empty() {
            w.push_line(&format!(
                "- Columns: {}",
                format_outline_label_preview(&cols, wide, 12)
            ));
        }
        w.push_line("");
    } else {
        w.push_line(&format!("Items: {}", arr.len()));
        w.push_line("");
    }
    if is_md {
        w.push_noted_heading("## Records", records_note);
    }

    if matched {
        if w.write_matched_json_rows(
            &focus,
            &focus.hits,
            arr.len(),
            (has_value_hits, phrase.as_deref()),
            options,
            (wide, false),
        ) {
            summary.clear();
        }
        w.mark_structural_truncation();
    } else if options.focus.is_none() {
        w.write_distilled_json_array_with_objs(arr, &obj_refs, typed_arr, render, 3, 0);
    } else if all_objects {
        w.write_json_object_rows(&obj_refs, has_cols.then_some((cols, wide)), is_md, 3);
    } else {
        w.write_json_array_with_objs(arr, &obj_refs, is_md, 3, 0);
    }
    if !summary.is_empty()
        && (!matched || (budget >= 512 && w.len() + summary.len() <= budget))
        && w.len() + summary.len() <= MAX_DATA_OUTPUT_BYTES
    {
        w.insert_str_shifting_notes(summary_at, &summary);
    }
    selection
}

fn value_has_preview_loss(v: &Value) -> bool {
    match v {
        Value::String(s) => {
            s.len() > MAX_DATA_CELL_CHARS && s.chars().count() > MAX_DATA_CELL_CHARS
        }
        Value::Array(arr) => {
            is_lossy_scalar_summary(v)
                || (!arr.is_empty() && scalar_summary(v).chars().count() > MAX_DATA_CELL_CHARS)
        }
        Value::Object(map) => !map.is_empty(),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

fn json_rows_have_preview_loss(rows: &[Value], all_objects: bool, wide: bool) -> bool {
    if all_objects {
        wide || rows.iter().any(|row| {
            row.as_object().is_some_and(|m| {
                m.len() > MAX_DATA_TOP_KEYS || m.values().any(value_has_preview_loss)
            })
        })
    } else {
        rows.iter().any(value_has_preview_loss)
    }
}

fn join_json_path(prefix: &str, suffix: &str) -> String {
    format!(
        "{prefix}{}{suffix}",
        if suffix.is_empty() || suffix.starts_with('[') {
            ""
        } else {
            "."
        }
    )
}

// Search decoded leaves and reconstruct the winning path on the way out.
fn json_hit(
    value: &Value,
    find: &impl Fn(&str) -> Option<(usize, usize)>,
) -> Option<(String, String, usize, usize)> {
    match value {
        Value::Object(map) => map.iter().find_map(|(k, v)| {
            json_hit(v, find).map(|(p, c, a, b)| (join_json_path(k, &p), c, a, b))
        }),
        Value::Array(arr) => arr.iter().enumerate().find_map(|(i, v)| {
            json_hit(v, find).map(|(p, c, a, b)| (join_json_path(&format!("[{i}]"), &p), c, a, b))
        }),
        _ => {
            let cell = scalar_summary(value);
            find(&cell).map(|(a, b)| (String::new(), cell, a, b))
        }
    }
}

struct RowFocus<T> {
    atomic: Vec<String>,
    ranks: Vec<(usize, usize)>,
    terms: HashSet<String>,
    hits: Vec<T>,
}

#[derive(Default)]
struct RowScore<'a> {
    literals: HashSet<usize>,
    words: HashSet<&'a str>,
}

impl<'a> RowScore<'a> {
    fn rank(&self) -> (usize, usize) {
        (self.literals.len() + self.words.len(), self.literals.len())
    }
    fn observe<T>(&mut self, focus: &'a RowFocus<T>, text: &str) -> Option<(usize, usize)> {
        let mut winner = None;
        for (i, p) in focus.atomic.iter().enumerate() {
            if let Some(span) = super::focus::literal_span(text, p) {
                if self.literals.is_empty() {
                    winner = Some(span);
                }
                self.literals.insert(i);
            }
        }
        if !focus.terms.is_empty() {
            super::focus::for_each_term_span(text, |a, b, t| {
                if let Some(term) = focus.terms.get(t) {
                    if self.literals.is_empty() && self.words.is_empty() {
                        winner = Some((a, b));
                    }
                    self.words.insert(term);
                }
            });
        }
        winner
    }
    fn observe_json<T>(&mut self, focus: &'a RowFocus<T>, value: &Value) {
        match value {
            Value::Object(map) => map.values().for_each(|v| self.observe_json(focus, v)),
            Value::Array(items) => items.iter().for_each(|v| self.observe_json(focus, v)),
            Value::String(text) => {
                self.observe(focus, text);
            }
            primitive => {
                self.observe(focus, &primitive.to_string());
            }
        }
    }
}

impl<T> RowFocus<T> {
    fn new(options: &ExtractOptions) -> Self {
        let (mut atomic, mut terms) = (Vec::new(), HashSet::new());
        for word in options
            .focus
            .as_deref()
            .unwrap_or_default()
            .trim()
            .trim_matches('"')
            .split_whitespace()
        {
            if let Some(p) =
                super::focus::priority_phrase(word).filter(|p| super::focus::atomic_identifier(p))
            {
                if !atomic.contains(&p) {
                    atomic.push(p);
                }
            } else {
                terms.extend(super::focus::tokenize_query_terms(word));
            }
        }
        Self {
            atomic,
            terms,
            ranks: Vec::new(),
            hits: Vec::new(),
        }
    }
    fn scanning(&self) -> bool {
        (!self.terms.is_empty() || !self.atomic.is_empty())
            && (self.hits.len() < MAX_DATA_TABLE_ROWS
                || self
                    .ranks
                    .last()
                    .is_some_and(|&(n, _)| n < self.atomic.len() + self.terms.len()))
    }
    // Stable top-k by distinct query components, preferring literal dotted matches on ties.
    fn insert(&mut self, row: T, rank: (usize, usize)) -> Option<usize> {
        let i = self.ranks.partition_point(|&r| r >= rank);
        if i >= MAX_DATA_TABLE_ROWS {
            return None;
        }
        self.ranks.insert(i, rank);
        self.hits.insert(i, row);
        self.ranks.truncate(MAX_DATA_TABLE_ROWS);
        self.hits.truncate(MAX_DATA_TABLE_ROWS);
        Some(i)
    }
    fn atomic_hit(&self, text: &str) -> Option<(usize, usize)> {
        self.atomic
            .iter()
            .find_map(|p| super::focus::literal_span(text, p))
    }
    fn hit(&self, text: &str) -> Option<(usize, usize)> {
        self.atomic_hit(text).or_else(|| {
            if self.terms.is_empty() {
                return None;
            }
            let mut hit = None;
            super::focus::for_each_term_span(text, |a, b, t| {
                if hit.is_none() && self.terms.contains(t) {
                    hit = Some((a, b));
                }
            });
            hit
        })
    }
    fn best_json_hit(
        &self,
        row: &Value,
        phrase: Option<&str>,
    ) -> Option<(String, String, usize, usize)> {
        phrase
            .and_then(|p| json_hit(row, &|s| super::focus::literal_span(s, p)))
            .or_else(|| {
                (!self.atomic.is_empty())
                    .then(|| json_hit(row, &|s| self.atomic_hit(s)))
                    .flatten()
            })
            .or_else(|| json_hit(row, &|s| self.hit(s)))
    }
    fn json_rank(&self, value: &Value) -> (usize, usize) {
        let mut score = RowScore::default();
        score.observe_json(self, value);
        score.rank()
    }
    fn key_hit<'a>(&self, value: &'a Value) -> Option<(String, &'a Value, std::ops::Range<usize>)> {
        let lift =
            |prefix: String, (path, matched, span): (String, &'a Value, std::ops::Range<usize>)| {
                let full = join_json_path(&prefix, &path);
                let shift = full.len() - path.len();
                (full, matched, (span.start + shift)..(span.end + shift))
            };
        match value {
            Value::Object(map) => map.iter().find_map(|(k, v)| {
                self.hit(k)
                    .map(|(a, b)| (k.clone(), v, a..b))
                    .or_else(|| self.key_hit(v).map(|h| lift(k.clone(), h)))
            }),
            Value::Array(items) => items
                .iter()
                .enumerate()
                .find_map(|(i, v)| self.key_hit(v).map(|h| lift(format!("[{i}]"), h))),
            _ => None,
        }
    }
    fn observe_json<F: FnOnce() -> T>(
        &mut self,
        val: &Value,
        phrase: Option<&str>,
        preferred: &mut Vec<T>,
        key_hits: &mut Vec<T>,
        make: F,
    ) {
        if preferred.len() >= MAX_DATA_TABLE_ROWS {
            return;
        }
        if phrase.is_some_and(|p| json_hit(val, &|s| super::focus::literal_span(s, p)).is_some()) {
            key_hits.clear();
            preferred.push(make());
        } else if self.scanning() {
            let rank = self.json_rank(val);
            if rank.0 > 0 {
                key_hits.clear();
                self.insert(make(), rank);
            } else if preferred.is_empty()
                && self.hits.is_empty()
                && key_hits.len() < MAX_DATA_TABLE_ROWS
                && self.key_hit(val).is_some()
            {
                key_hits.push(make());
            }
        }
    }
    fn finish_json(&mut self, mut preferred: Vec<T>, key_hits: Vec<T>) -> bool {
        let take = MAX_DATA_TABLE_ROWS.saturating_sub(preferred.len());
        preferred.extend(self.hits.drain(..).take(take));
        let has_value_hits = !preferred.is_empty();
        self.hits = if has_value_hits { preferred } else { key_hits };
        has_value_hits
    }
    fn select(
        &mut self,
        rows: &mut Vec<T>,
        total: usize,
        options: &ExtractOptions,
        preview_lossy: bool,
        fallback_on_miss: bool,
    ) -> super::AppliedSelection {
        if options.focus.is_none()
            || (self.atomic.is_empty()
                && total <= MAX_DATA_TABLE_ROWS
                && (!preview_lossy || (fallback_on_miss && self.hits.is_empty())))
        {
            return super::AppliedSelection::None;
        }
        let matched = !self.hits.is_empty();
        if matched {
            *rows = std::mem::take(&mut self.hits);
        }
        super::AppliedSelection::Rows { matched }
    }
}

fn is_normalizable_json_number(token: &str) -> bool {
    let rest = token.strip_prefix('-').unwrap_or(token);
    rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && rest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'.' | b'-' | b'+' | b'e' | b'E'))
        && (token == "-0"
            || token.len() >= 19
            || rest.bytes().any(|b| matches!(b, b'.' | b'e' | b'E')))
}

// Quote normalized JSON numbers (`1.2300`, `2.3599e1`, `-0`, huge ints) for display/search only.
fn preserve_numbers_rewritten(raw: &str) -> Option<Value> {
    let (mut bytes, mut out, mut copied) = (raw.bytes().enumerate().peekable(), String::new(), 0);
    while let Some((i, b)) = bytes.next() {
        match b {
            b'"' => {
                while let Some((_, ch)) = bytes.next() {
                    if ch == b'\\' {
                        bytes.next();
                    } else if ch == b'"' {
                        break;
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                while bytes
                    .next_if(|&(_, c)| matches!(c, b'0'..=b'9' | b'.' | b'-' | b'+' | b'e' | b'E'))
                    .is_some()
                {}
                let end = bytes.peek().map_or(raw.len(), |&(j, _)| j);
                let num = &raw[i..end];
                if is_normalizable_json_number(num) {
                    if out.is_empty() {
                        out.reserve(raw.len() + 16);
                    }
                    out.push_str(&raw[copied..i]);
                    out.push('"');
                    out.push_str(num);
                    out.push('"');
                    copied = end;
                }
            }
            _ => {}
        }
    }
    if copied == 0 {
        return None;
    }
    out.push_str(&raw[copied..]);
    serde_json::from_str(&out).ok()
}

fn query_wants_raw_numbers(options: &ExtractOptions) -> bool {
    options.find.is_some()
        || options.focus.as_deref().is_some_and(|q| {
            q.split_whitespace().any(|w| {
                is_normalizable_json_number(w.trim_matches(|c: char| {
                    matches!(c, '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']')
                }))
            })
        })
}

fn project_ndjson(
    body: &str,
    options: &ExtractOptions,
    input_too_large: bool,
) -> ExtractedDocumentDraft {
    let raw_body = body;
    let body = if input_too_large {
        if body.ends_with(['\n', '\r']) {
            body
        } else if let Some(pos) = body.rfind('\n') {
            &body[..=pos]
        } else {
            ""
        }
    } else {
        body
    };
    let mut focus = RowFocus::new(options);
    let preserve_raw_numbers = query_wants_raw_numbers(options);
    let phrase = options
        .focus
        .as_deref()
        .and_then(super::focus::priority_phrase);
    let mut preferred: Vec<Value> = Vec::new();
    let mut parsed: Vec<Value> = Vec::new();
    let mut key_hits = Vec::new();
    let mut total_lines = 0usize;
    let mut bad_lines = 0usize;

    for raw_line in body.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        total_lines += 1;
        let under_cap = preferred.len() < MAX_DATA_TABLE_ROWS;
        let want_phrase = under_cap && phrase.is_some();
        let want_rank = under_cap && focus.scanning();
        if parsed.len() < MAX_DATA_TABLE_ROWS || want_rank || want_phrase {
            match serde_json::from_str::<Value>(trimmed) {
                Ok(v) => {
                    let v = if preserve_raw_numbers {
                        preserve_numbers_rewritten(trimmed).unwrap_or(v)
                    } else {
                        v
                    };
                    if want_phrase || want_rank {
                        focus.observe_json(
                            &v,
                            phrase.as_deref().filter(|_| want_phrase),
                            &mut preferred,
                            &mut key_hits,
                            || v.clone(),
                        );
                    }
                    if parsed.len() < MAX_DATA_TABLE_ROWS {
                        parsed.push(v);
                    }
                }
                Err(_) => bad_lines += 1,
            }
        }
    }

    if (total_lines > 0 && parsed.is_empty())
        || (input_too_large && total_lines == 0 && !raw_body.trim().is_empty())
    {
        return render_malformed_fallback(raw_body, DataFormat::Ndjson, options, input_too_large)
            .into();
    }

    let is_md = options.format == OutputFormat::Markdown;
    let mut w = BoundedWriter::new_for(options);
    let mut summary = vec!["Format: NDJSON".into(), format!("Lines: {total_lines}")];
    if bad_lines > 0 {
        summary.push(format!("Malformed lines skipped: {bad_lines}"));
    }
    let summary_note = w.track_outline.then(|| {
        let unit = plural(total_lines, "line", "lines");
        if bad_lines > 0 {
            format!("NDJSON, {total_lines} {unit} ({bad_lines} malformed)")
        } else {
            format!("NDJSON, {total_lines} {unit}")
        }
    });
    w.push_summary_header_noted(is_md, &summary, summary_note);
    w.push_line("");
    let want_focus_cols = options.focus.is_some()
        && options.scope != ExtractionScope::Full
        && total_lines <= MAX_DATA_TABLE_ROWS;
    let ndjson_all_objects = !parsed.is_empty() && parsed.iter().all(Value::is_object);
    let precomputed_cols = (ndjson_all_objects && ((is_md && w.track_outline) || want_focus_cols))
        .then(|| {
            let refs: Vec<_> = parsed.iter().filter_map(Value::as_object).collect();
            collect_object_columns(&refs)
        });
    if is_md {
        let (cols, wide) = precomputed_cols
            .as_ref()
            .map_or(([].as_slice(), false), |(c, w)| (c.as_slice(), *w));
        w.push_noted_heading(
            "## Records",
            w.track_outline.then(|| {
                outline_table_note(
                    total_lines,
                    plural(total_lines, "line", "lines"),
                    cols,
                    wide,
                    8,
                )
            }),
        );
    }
    // Keys are useful only if no decoded value matched anywhere.
    let has_value_hits = focus.finish_json(preferred, key_hits);
    let precomputed_cols = precomputed_cols.filter(|_| want_focus_cols);
    let ndjson_wide = precomputed_cols.as_ref().is_some_and(|&(_, wide)| wide);
    let preview_lossy = options.focus.is_some()
        && (options.scope == ExtractionScope::Full
            || json_rows_have_preview_loss(&parsed, ndjson_all_objects, ndjson_wide));
    let selection = focus.select(
        &mut parsed,
        total_lines,
        options,
        preview_lossy,
        options.scope == ExtractionScope::Full,
    );
    let ndjson_matched = matches!(selection, super::AppliedSelection::Rows { matched: true });
    if ndjson_matched {
        let row_refs: Vec<&Value> = parsed.iter().collect();
        w.write_matched_json_rows(
            &focus,
            &row_refs,
            total_lines,
            (has_value_hits, phrase.as_deref()),
            options,
            (ndjson_wide, true),
        );
    } else {
        let obj_refs: Vec<&serde_json::Map<String, Value>> =
            parsed.iter().filter_map(Value::as_object).collect();
        if ndjson_all_objects {
            w.write_json_object_rows(&obj_refs, precomputed_cols, is_md, 3);
        } else {
            w.write_json_array_with_objs(&parsed, &obj_refs, is_md, 3, 0);
        }
    }
    if !ndjson_matched && total_lines > MAX_DATA_TABLE_ROWS && !w.is_full() {
        w.push_line("");
        w.push_note(
            is_md,
            &format!("Showing {} of {total_lines} lines", parsed.len()),
        );
    }
    finish_projection(
        w,
        DataFormat::Ndjson,
        ProjFlags {
            input_too_large,
            bad_lines: bad_lines > 0,
            row_cap: total_lines > MAX_DATA_TABLE_ROWS,
            extra_truncated: false,
        },
        selection,
        options,
    )
}

/// Streaming RFC 4180 delimited scanner (`csv`/`tsv`) supporting quoted fields,
/// doubled-quote escapes (`""`), embedded newlines, flexible row widths, and
/// borrowed fields for summaries past the table row cap.
struct DelimitedScanner<'a> {
    body: &'a str,
    pos: usize,
    delim: u8,
    terminated: bool,
}

impl<'a> DelimitedScanner<'a> {
    fn new(body: &'a str, delim: u8) -> Self {
        Self {
            body,
            pos: 0,
            delim,
            terminated: false,
        }
    }

    fn scan_to_sep(&mut self) -> usize {
        let bytes = self.body.as_bytes();
        while self.pos < bytes.len()
            && bytes[self.pos] != self.delim
            && !matches!(bytes[self.pos], b'\n' | b'\r')
        {
            self.pos += 1;
        }
        self.pos
    }

    fn next_record(
        &mut self,
        materialize_cols: usize,
        summary_only: bool,
        scratch: &mut String,
        mut on_field: impl FnMut(usize, &str),
    ) -> Option<usize> {
        let bytes = self.body.as_bytes();
        let len = bytes.len();
        while self.pos < len && matches!(bytes[self.pos], b'\n' | b'\r') {
            self.pos += 1;
        }
        if self.pos >= len {
            return None;
        }
        self.terminated = false;
        let mut col = 0usize;
        loop {
            let (start, end, tail_start, tail_end, escaped) = if bytes.get(self.pos) == Some(&b'"')
            {
                self.pos += 1;
                let (s, mut esc, mut closed) = (self.pos, false, None);
                while self.pos < len {
                    if bytes[self.pos] == b'"' {
                        if bytes.get(self.pos + 1) == Some(&b'"') {
                            esc = true;
                            self.pos += 2;
                            continue;
                        }
                        closed = Some(self.pos);
                        self.pos += 1;
                        break;
                    }
                    self.pos += 1;
                }
                let e = closed.unwrap_or(self.pos);
                let ts = self.pos;
                (s, e, ts, self.scan_to_sep(), esc)
            } else {
                let s = self.pos;
                let e = self.scan_to_sep();
                (s, e, e, e, false)
            };
            if col < materialize_cols {
                let seg = &self.body[start..end];
                if !escaped && tail_start == tail_end {
                    on_field(col, seg);
                } else if summary_only
                    && (tail_end - start > MAX_DATA_CELL_CHARS * 4
                        || seg
                            .chars()
                            .chain(self.body[tail_start..tail_end].chars())
                            .nth(MAX_DATA_CELL_CHARS)
                            .is_some())
                {
                    on_field(col, &self.body[start..tail_end]);
                } else {
                    scratch.clear();
                    let mut rest = seg;
                    while let Some(i) = rest.find("\"\"") {
                        scratch.push_str(&rest[..=i]);
                        rest = &rest[i + 2..];
                    }
                    scratch.push_str(rest);
                    scratch.push_str(&self.body[tail_start..tail_end]);
                    on_field(col, scratch.as_str());
                }
            }
            col += 1;
            match bytes.get(self.pos) {
                Some(&b) if b == self.delim => self.pos += 1,
                Some(&b @ (b'\r' | b'\n')) => {
                    self.terminated = true;
                    self.pos +=
                        1 + usize::from(b == b'\r' && bytes.get(self.pos + 1) == Some(&b'\n'));
                    break;
                }
                _ => break,
            }
        }
        Some(col)
    }
}

#[derive(Default)]
struct ColumnStats {
    present: usize,
    numeric: usize,
    integers: Option<(i64, i64)>,
    range: Option<(f64, f64)>,
    counts: std::collections::BTreeMap<String, usize>,
    overflow: bool,
}

impl ColumnStats {
    fn observe(&mut self, cell: &str) {
        let value = cell.trim();
        if value.is_empty() {
            return;
        }
        self.present += 1;
        if let (None, Ok(n)) = (self.range, value.parse::<i64>()) {
            let (lo, hi) = self.integers.unwrap_or((n, n));
            self.integers = Some((lo.min(n), hi.max(n)));
            self.numeric += 1;
        } else if let Some(n) = value.parse::<f64>().ok().filter(|n| n.is_finite()) {
            self.numeric += 1;
            let (low, high) = self
                .range
                .or_else(|| self.integers.take().map(|(lo, hi)| (lo as f64, hi as f64)))
                .unwrap_or((n, n));
            self.range = Some((low.min(n), high.max(n)));
        }
        // Never report partial frequencies as exact counts for high-cardinality columns.
        if !self.overflow {
            if let Some(count) = self.counts.get_mut(value) {
                *count += 1;
            } else if self.counts.len() >= 16 || value.len() > 128 {
                self.overflow = true;
            } else {
                self.counts.insert(value.to_owned(), 1);
            }
        }
    }

    fn summary(&self, name: &str, rows: usize, markdown: bool) -> String {
        let escape = if markdown {
            escape_md_cell
        } else {
            escape_text_cell
        };
        let kind = match (self.numeric, self.present) {
            (_, 0) => "empty",
            (0, _) => "text",
            (n, total) if n == total => "numeric",
            _ => "mixed",
        };
        let mut line = format!(
            "{}{}: {kind}, non-empty {}, missing {}",
            if markdown { "- " } else { "" },
            escape(name, 128).0,
            self.present,
            rows - self.present
        );
        if let Some(ext) = self
            .integers
            .map(|(a, b)| format!(", min {a}, max {b}"))
            .or_else(|| self.range.map(|(a, b)| format!(", min {a}, max {b}")))
        {
            line.push_str(&ext);
        }
        if !self.overflow && !self.counts.is_empty() {
            let mut counts: Vec<_> = self.counts.iter().collect();
            counts.sort_by_key(|(_, count)| std::cmp::Reverse(**count));
            line.push_str(&format!(", {} distinct", counts.len()));
            for (value, count) in counts.into_iter().take(8) {
                line.push_str(&format!(", {} ({count})", escape(value, 128).0));
            }
        }
        line
    }
}

fn focused_cell(cell: &str, start: usize, end: usize) -> String {
    let spare = MAX_DATA_CELL_CHARS.saturating_sub(cell[start..end].chars().count() + 1);
    let left = cell[..start]
        .char_indices()
        .rev()
        .nth(spare / 2)
        .map_or(0, |(i, c)| i + c.len_utf8());
    if left == 0 {
        return truncate_chars(cell, MAX_DATA_CELL_CHARS).0;
    }
    format!(
        "…{}",
        truncate_chars(&cell[left..], MAX_DATA_CELL_CHARS - 1).0
    )
}

fn col_label(headers: &[String], idx: usize) -> Cow<'_, str> {
    headers.get(idx).map_or_else(
        || Cow::Owned(format!("col_{}", idx + 1)),
        |h| Cow::Borrowed(h.as_str()),
    )
}

fn project_delimited(
    body: &str,
    format: DataFormat,
    options: &ExtractOptions,
    input_too_large: bool,
) -> ExtractedDocumentDraft {
    let mut focus = RowFocus::new(options);
    let delim = if format == DataFormat::Tsv {
        b'\t'
    } else {
        b','
    };
    let raw_body = body.strip_prefix('\u{feff}').unwrap_or(body);
    let mut scratch = String::new();
    // Locate the last complete CSV boundary without decoding any fields.
    let body = if input_too_large {
        let (mut scan, mut end) = (DelimitedScanner::new(raw_body, delim), 0);
        while scan.next_record(0, true, &mut scratch, |_, _| {}).is_some() {
            if scan.terminated {
                end = scan.pos;
            }
        }
        &raw_body[..end]
    } else {
        raw_body
    };
    let (mut scanner, mut cell_truncated, mut headers) =
        (DelimitedScanner::new(body, delim), false, Vec::new());
    let mut header_hit = None;
    let header_limit = if focus.atomic.is_empty() {
        MAX_DATA_TOP_KEYS
    } else {
        usize::MAX
    };
    let Some(mut total_cols) = scanner.next_record(header_limit, false, &mut scratch, |i, raw| {
        let t = raw.trim();
        if header_hit.is_none() && focus.atomic.iter().any(|p| unicase::eq(t, p)) {
            header_hit = Some((i, t.to_owned()));
        }
        if i < MAX_DATA_TOP_KEYS {
            if t.is_empty() {
                headers.push(format!("col_{}", i + 1));
            } else {
                let (tr, did_trunc) = truncate_chars(t, 128);
                cell_truncated |= did_trunc;
                headers.push(tr);
            }
        }
    }) else {
        return render_malformed_fallback(raw_body, format, options, input_too_large).into();
    };

    let (mut rows, mut total_rows, mut dropped_extra_cols) =
        (Vec::new(), 0usize, total_cols > MAX_DATA_TOP_KEYS);
    let (mut current_row, mut header_values) = (Vec::new(), Vec::new());
    let mut stats = Vec::new();
    if total_cols <= MAX_DATA_TABLE_COLS {
        stats.resize_with(MAX_DATA_TABLE_COLS, ColumnStats::default);
    }
    loop {
        let keep_row = rows.len() < MAX_DATA_TABLE_ROWS || focus.scanning();
        let (mut hit, mut score) = (None, RowScore::default());
        let mat = if focus.scanning() {
            usize::MAX
        } else if keep_row {
            MAX_DATA_TOP_KEYS
        } else {
            stats.len()
        };
        current_row.clear();
        let Some(cc) = scanner.next_record(mat, !keep_row, &mut scratch, |idx, cell| {
            if let Some(c) = stats.get_mut(idx) {
                c.observe(cell);
            }
            if !keep_row {
                return;
            }
            if focus.scanning() {
                if let Some((a, b)) = score.observe(&focus, cell) {
                    hit = Some((idx, focused_cell(cell, a, b), cell[a..b].to_owned()));
                }
            }
            if rows.len() < MAX_DATA_TABLE_ROWS
                && header_hit.as_ref().is_some_and(|(col, _)| idx == *col)
            {
                header_values.resize(total_rows, String::new());
                header_values.push(truncate_chars(cell, MAX_DATA_CELL_CHARS).0);
            }
            if idx < MAX_DATA_TOP_KEYS {
                let (tr, did_trunc) = truncate_chars(cell, MAX_DATA_CELL_CHARS);
                cell_truncated |= did_trunc;
                current_row.push(tr);
            }
        }) else {
            break;
        };
        total_rows += 1;
        if cc > total_cols {
            total_cols = cc;
            if total_cols > MAX_DATA_TABLE_COLS {
                stats.clear();
            }
        }
        dropped_extra_cols |= cc > MAX_DATA_TOP_KEYS;
        if keep_row {
            while headers.len() < cc.min(MAX_DATA_TOP_KEYS) {
                headers.push(format!("col_{}", headers.len() + 1));
            }
            if let Some((idx, preview, literal)) = hit {
                let mut row = current_row.clone();
                if idx < row.len() {
                    row[idx] = preview.clone();
                }
                focus.insert((row, (idx, preview, literal)), score.rank());
            }
            if rows.len() < MAX_DATA_TABLE_ROWS {
                rows.push(std::mem::take(&mut current_row));
            }
        }
    }
    if headers.is_empty() && rows.is_empty() {
        return render_malformed_fallback(raw_body, format, options, input_too_large).into();
    }

    let is_md = options.format == OutputFormat::Markdown;
    let mut w = BoundedWriter::new_for(options);
    let wide = total_cols > MAX_DATA_TABLE_COLS;
    w.push_summary_header_noted(
        is_md,
        &[
            format!("Format: {}", format.label()),
            format!("Columns: {total_cols}"),
            format!("Rows: {total_rows}"),
        ],
        w.track_outline.then(|| {
            format!(
                "{}, {total_rows} {}, {total_cols} {}",
                format.label(),
                plural(total_rows, "row", "rows"),
                plural(total_cols, "col", "cols")
            )
        }),
    );
    w.push_line("");

    let budget = focus_budget(options);
    let mut matched_rows: Vec<(Vec<String>, (usize, String, String))> = Vec::new();
    let selection = focus.select(
        &mut matched_rows,
        total_rows,
        options,
        wide || cell_truncated || body.len() > budget,
        true,
    );
    let matched = matches!(selection, super::AppliedSelection::Rows { matched: true });
    let matching_columns: Vec<_> = if matched {
        let (r, c): (Vec<_>, Vec<_>) = matched_rows.into_iter().unzip();
        rows = r;
        c
    } else {
        Vec::new()
    };
    // A schema hit describes the column, not matching values; project it directly past the schema cap.
    if !matched {
        if let Some((_, name)) = header_hit {
            header_values.resize(rows.len(), String::new());
            let values: Vec<_> = header_values.into_iter().map(|v| vec![v]).collect();
            write_table(&mut w, &[name], &values, total_rows, is_md);
            return finish_projection(
                w,
                format,
                ProjFlags {
                    input_too_large,
                    extra_truncated: total_rows > MAX_DATA_TABLE_ROWS || cell_truncated,
                    ..Default::default()
                },
                super::AppliedSelection::Rows { matched: true },
                options,
            );
        }
    }
    if !wide && !matched {
        for (idx, column) in stats.iter().take(total_cols).enumerate() {
            w.push_line(&column.summary(&col_label(&headers, idx), total_rows, is_md));
        }
        w.push_line("");
    }
    let displayed_total = if matched {
        w.push_line(&format!(
            "Showing {} matching rows of {total_rows} total",
            rows.len()
        ));
        w.push_line("");
        rows.len()
    } else {
        total_rows
    };
    let row_budget = budget.saturating_sub(1024) / 2;
    let large_row = matched
        && rows
            .first()
            .is_some_and(|r| r.iter().chain(&headers).map(String::len).sum::<usize>() > row_budget);
    let rows_cols_note = (w.track_outline && is_md).then(|| {
        outline_table_note(
            total_rows,
            plural(total_rows, "row", "rows"),
            &headers,
            total_cols > headers.len(),
            8,
        )
    });
    if (wide || large_row) && is_md && !matched {
        w.push_noted_heading(
            "## Schema",
            w.track_outline
                .then(|| format!("{total_cols} {}", plural(total_cols, "column", "columns"))),
        );
        for (idx, col) in headers.iter().take(MAX_DATA_TOP_KEYS).enumerate() {
            if w.check_full_before_item() {
                break;
            }
            let cell = w.escape_md_cell(col, MAX_DATA_CELL_CHARS);
            w.push_line(&format!("- col_{}: {cell}", idx + 1));
        }
        w.push_line("");
    }
    if is_md {
        let h = if wide || large_row {
            "## Records"
        } else {
            "## Table"
        };
        w.push_noted_heading(h, rows_cols_note);
    }
    if wide || large_row {
        w.write_record_blocks(rows.len(), displayed_total, 3, is_md, |w, number| {
            let r = &rows[number];
            let first = matched.then(|| &matching_columns[number]);
            if let Some((idx, value, _)) = first {
                if !w.push_escaped_kv(is_md, &col_label(&headers, *idx), value) {
                    return;
                }
            }
            for (idx, h) in headers.iter().enumerate() {
                if first.is_none_or(|(col, ..)| idx != *col)
                    && !w.push_escaped_kv(is_md, h, r.get(idx).map_or("", String::as_str))
                {
                    break;
                }
            }
        });
    } else {
        write_table(&mut w, &headers, &rows, displayed_total, is_md);
    }
    if matched && (w.len() > budget || w.truncated) {
        w = BoundedWriter::new(MAX_DATA_OUTPUT_BYTES);
        for (idx, preview, literal) in matching_columns {
            let (value, start) = preview
                .find(&literal)
                .map_or((&literal, 0), |i| (&preview, i));
            let text = focused_cell(value, start, start + literal.len());
            if !w.write_focus_pair(
                is_md,
                budget,
                &col_label(&headers, idx),
                None,
                &text,
                &value[start..start + literal.len()],
            ) {
                break;
            }
        }
        w.mark_structural_truncation();
    }
    finish_projection(
        w,
        format,
        ProjFlags {
            input_too_large,
            bad_lines: false,
            row_cap: total_rows > MAX_DATA_TABLE_ROWS,
            extra_truncated: dropped_extra_cols || cell_truncated,
        },
        selection,
        options,
    )
}

/// Extract and finalize a structured document independently of the HTML extraction pipeline.
pub fn extract_structured_data(
    body: &str,
    format: DataFormat,
    options: &ExtractOptions,
) -> ExtractedDocument {
    extract_structured_data_draft(body, format, options).finalize(options, false)
}

pub(super) fn extract_structured_data_draft(
    body: &str,
    format: DataFormat,
    options: &ExtractOptions,
) -> ExtractedDocumentDraft {
    extract_structured_data_draft_with_clip(body, format, options, false)
}

pub(super) fn extract_structured_data_draft_with_clip(
    body: &str,
    format: DataFormat,
    options: &ExtractOptions,
    upstream_clipped: bool,
) -> ExtractedDocumentDraft {
    let input_too_large = upstream_clipped || body.len() > MAX_DATA_EXTRACT_BYTES;
    let slice = if input_too_large {
        let cut = floor_char_boundary(body, MAX_DATA_EXTRACT_BYTES);
        &body[..cut]
    } else {
        body
    };
    let selected_json = format == DataFormat::Json
        && options.format == OutputFormat::Markdown
        && !options.sections.is_empty();
    let focused_table = options.focus.is_some() && format != DataFormat::Json;
    if options.format == OutputFormat::Html
        || (options.scope == ExtractionScope::Full && !selected_json && !focused_table)
    {
        return render_full_mode(slice, format, options, input_too_large).into();
    }

    let draft = match format {
        DataFormat::Json => project_json(slice, options, input_too_large),
        DataFormat::Ndjson => project_ndjson(slice, options, input_too_large),
        DataFormat::Csv | DataFormat::Tsv => {
            project_delimited(slice, format, options, input_too_large)
        }
    };
    if focused_table
        && options.scope == ExtractionScope::Full
        && matches!(draft.selection, super::AppliedSelection::None)
    {
        return render_full_mode(slice, format, options, input_too_large).into();
    }
    draft
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_modes_project_summary_tables_scalars_full_fences_and_html() {
        let body =
            r#"{"status":"healthy","protocol_version":1,"regions":["us-west","eu-central"]}"#;
        let clean = extract_structured_data(body, DataFormat::Json, &ExtractOptions::default());
        assert!(clean.content.contains("## Summary"));
        assert!(clean.content.contains("healthy"));
        assert!(clean.content.contains("us-west, eu-central"));
        assert!(clean.warning.is_none());

        let scalar =
            extract_structured_data(r#""hello""#, DataFormat::Json, &ExtractOptions::default());
        assert!(scalar.content.contains("## Value"));
        assert!(scalar.content.contains("hello"));

        let backtick_json = r#"{"code":"```rust\nfn main() {}\n```"}"#;
        let full = extract_structured_data(
            backtick_json,
            DataFormat::Json,
            &ExtractOptions {
                scope: ExtractionScope::Full,
                ..Default::default()
            },
        );
        assert!(full.content.starts_with("````json\n"));
        assert!(full.content.ends_with("\n````"));

        let html = extract_structured_data(
            r#"{"tag":"<script>x</script>"}"#,
            DataFormat::Json,
            &ExtractOptions {
                format: OutputFormat::Html,
                ..Default::default()
            },
        );
        assert!(html.content.starts_with("<pre><code>"));
        assert!(html.content.contains("&lt;script&gt;"));
    }

    #[test]
    fn csv_escapes_pipes_headings_and_projects_wide_schemas_vertically() {
        let csv_body = "name,note\nAlice,\"a | b\n# fake heading\"\nBob,`code`\n";
        let doc = extract_structured_data(csv_body, DataFormat::Csv, &ExtractOptions::default());
        assert!(doc.content.contains("## Table"));
        assert!(doc.content.contains("a \\| b # fake heading"));
        assert!(doc.content.contains("\\`code\\`"));

        let wide_hdr = (1..=35)
            .map(|i| format!("c{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let wide_row = (1..=35)
            .map(|i| format!("v{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let wide_csv = format!("{wide_hdr}\n{wide_row}\n");
        let wide_doc =
            extract_structured_data(&wide_csv, DataFormat::Csv, &ExtractOptions::default());
        assert!(wide_doc.content.contains("## Schema"));
        assert!(wide_doc.content.contains("### Record 1"));
        assert!(wide_doc.content.contains("**c35**: v35"));
    }

    #[test]
    fn column_summary_includes_rows_beyond_table_and_ragged_missing_cells() {
        let body = format!(
            "species,mass,id\n{}Gentoo,99,21\nAdelie\n",
            (0..200)
                .map(|i| format!("Adelie,2,{i}\n"))
                .collect::<String>()
        );
        let doc = extract_structured_data(&body, DataFormat::Csv, &ExtractOptions::default());
        let (summary, table) = doc.content.split_once("## Table").unwrap();
        assert!(summary.contains(
            "species: text, non-empty 202, missing 0, 2 distinct, Adelie (201), Gentoo (1)"
        ));
        assert!(summary.contains("mass: numeric, non-empty 201, missing 1, min 2, max 99"));
        assert!(!summary
            .lines()
            .find(|l| l.contains("id:"))
            .unwrap()
            .contains("distinct"));
        assert!(!table.contains("Gentoo"));
    }

    #[test]
    fn delimited_scanner_handles_quotes_crlf_ragged_tsv_and_row_cap() {
        let crlf_csv = "a,b,\r\n\"x\"\"y\",\"line1\r\nline2\",\r\n1,2,3,4\r\n\r\n";
        let doc = extract_structured_data(crlf_csv, DataFormat::Csv, &ExtractOptions::default());
        assert!(doc.content.contains("- Columns: 4"));
        assert!(doc.content.contains("- Rows: 2"));
        assert!(doc.content.contains("| a | b | col_3 | col_4 |"));
        assert!(doc.content.contains("| x\"y | line1 line2 |  |  |"));
        assert!(doc.content.contains("| 1 | 2 | 3 | 4 |"));

        let tsv = "k\tv\nalpha\t\"tab\there\"\n";
        let tsv_doc = extract_structured_data(tsv, DataFormat::Tsv, &ExtractOptions::default());
        assert!(tsv_doc.content.contains("- Format: TSV"));
        assert!(tsv_doc.content.contains("| alpha | tab here |"));

        let bom_doc = extract_structured_data(
            "\u{feff}a,b\n1,2\n",
            DataFormat::Csv,
            &ExtractOptions::default(),
        );
        assert!(bom_doc.content.contains("| a | b |"));
        assert!(!bom_doc.content.contains('\u{feff}'));

        let empty_doc =
            extract_structured_data("\r\n\n", DataFormat::Csv, &ExtractOptions::default());
        assert!(empty_doc
            .warning
            .as_deref()
            .unwrap_or("")
            .contains("malformed CSV"));

        let mut many = String::from("id,val\n");
        for i in 0..(MAX_DATA_TABLE_ROWS + 25) {
            many.push_str(&format!("{i},row_{i}\n"));
        }
        let many_doc = extract_structured_data(&many, DataFormat::Csv, &ExtractOptions::default());
        assert!(many_doc.truncated);
        assert!(many_doc
            .content
            .contains(&format!("- Rows: {}", MAX_DATA_TABLE_ROWS + 25)));
    }

    #[test]
    fn ndjson_and_malformed_json_respect_bounds_and_typed_warnings() {
        let ndjson = "{\"id\":1,\"name\":\"alpha\"}\n{\"id\":2,\"name\":\"beta\"}\n";
        let doc = extract_structured_data(ndjson, DataFormat::Ndjson, &ExtractOptions::default());
        assert!(doc.content.contains("- Format: NDJSON"));
        assert!(doc.content.contains("| id | name |"));
        assert!(doc.content.contains("| 1 | alpha |"));

        let broken = "{not valid json ```";
        let fb = extract_structured_data(broken, DataFormat::Json, &ExtractOptions::default());
        assert!(fb
            .warning
            .as_deref()
            .unwrap_or("")
            .contains("malformed JSON"));
        assert!(fb.content.contains("````json\n"));
    }
}

#[test]
fn csv_exact_extrema_complete_records_and_bounded_scratch() {
    let csv = "id,label\n9007199254740992,a\n9007199254740993,b\n12";
    let doc = project_delimited(csv, DataFormat::Csv, &ExtractOptions::default(), true).document;
    assert!(doc
        .content
        .contains("min 9007199254740992, max 9007199254740993"));
    assert!(doc.content.contains("Rows: 2"));
    let large = format!("\"{}\"\n", "\"\"".repeat(100000));
    let mut scratch = String::new();
    DelimitedScanner::new(&large, b',').next_record(1, true, &mut scratch, |_, _| {});
    assert_eq!(scratch.capacity(), 0);
}

#[test]
fn focus_scans_all_rows_and_warns_on_miss() {
    for (format, header, row, hit) in [
        (DataFormat::Csv, "name,id\n", "other,1\n", "Nvidia,2\n"),
        (DataFormat::Tsv, "name\tid\n", "other\t1\n", "Nvidia\t2\n"),
        (
            DataFormat::Ndjson,
            "",
            "{\"name\":\"other\"}\n",
            "{\"name\":\"Nvidia\"}\n",
        ),
    ] {
        let body = format!("{header}{}{hit}", row.repeat(502));
        let mut options = ExtractOptions {
            focus: Some("nvidia".into()),
            ..Default::default()
        };
        let doc = extract_structured_data(&body, format, &options);
        for required in [
            "## Summary",
            "name",
            "Nvidia",
            "Showing 1 matching rows of 503 total",
        ] {
            assert!(doc.content.contains(required), "{}", doc.content);
        }
        assert!(!doc.content.contains("| other"));
        options.focus = Some("absent".into());
        let miss = extract_structured_data(&body, format, &options);
        assert!(miss.warning.unwrap().contains("matched no rows"));
        assert!(miss.content.contains("other"));
    }
}

#[test]
fn full_json_focus_closes_fence_around_late_hit() {
    let body = format!(
        r#"{{"first":"{}", "needle":123, "tail":"{}"}}"#,
        "a".repeat(2000),
        "z".repeat(2000)
    );
    let doc = extract_structured_data(
        &body,
        DataFormat::Json,
        &ExtractOptions {
            scope: ExtractionScope::Full,
            focus: Some("needle".into()),
            max_bytes: Some(160),
            ..Default::default()
        },
    );
    assert!(
        doc.content.contains("needle") && doc.content.ends_with("```"),
        "{}",
        doc.content
    );
}

#[test]
fn focused_rows_keep_late_values_and_wide_columns() {
    let options = ExtractOptions {
        focus: Some("needle".into()),
        scope: ExtractionScope::Full,
        ..Default::default()
    };
    for cols in [1, 32, 150] {
        let header = vec!["界".repeat(128); cols].join(",");
        // Eight frequent long values per column make the unbounded summary
        // alone exceed the default focus budget in the 32-column case.
        let rows = (0..201)
            .map(|i| {
                vec![format!("{}{}", i % 8, "a".repeat(if cols > 32 { 2 } else { 110 })); cols]
                    .join(",")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let body = format!(
            "{header}\n{rows}\n{}{} needle tail\n",
            ",".repeat(cols - 1),
            "猫".repeat(900)
        );
        if cols == 32 {
            let plain = extract_structured_data(&body, DataFormat::Csv, &ExtractOptions::default());
            assert!(plain.content.find("## Table").unwrap() > 16000);
        }
        let doc = extract_structured_data(&body, DataFormat::Csv, &options);
        assert!(
            doc.content.contains("needle tail") && doc.content.len() <= 16000,
            "{cols}"
        );
        if cols == 150 {
            assert!(doc.content.contains("col_150"));
        }
    }
}

#[test]
fn focused_ndjson_prefers_decoded_values_over_common_keys() {
    let body = format!(
        "{}{}\n",
        "{\"needle\":\"unrelated\"}\n".repeat(250),
        r#"{"needle":"\u006eeedle","id":"late"}"#
    );
    let doc = extract_structured_data(
        &body,
        DataFormat::Ndjson,
        &ExtractOptions {
            focus: Some("needle".into()),
            ..Default::default()
        },
    );
    assert!(
        doc.content.contains("late") && !doc.content.contains("unrelated"),
        "{}",
        doc.content
    );
}

#[test]
fn tight_json_focus_preserves_hit_and_fences() {
    let body = format!(
        r#"{{"a":"{} needle {}"}}"#,
        "猫".repeat(500),
        "x".repeat(400)
    );
    // Include the 20, 32, 40 and 60 byte regressions and every adjacent cut.
    for budget in 1..=64 {
        let doc = extract_structured_data(
            &body,
            DataFormat::Json,
            &ExtractOptions {
                scope: ExtractionScope::Full,
                focus: Some("needle".into()),
                max_bytes: Some(budget),
                ..Default::default()
            },
        );
        assert!(doc.content.len() <= budget);
        if budget >= 14 {
            assert!(
                doc.content.starts_with("```")
                    && doc.content.contains("needle")
                    && doc.content.ends_with("```"),
                "{budget}: {}",
                doc.content
            );
        }
    }
}

#[test]
fn array_focus_precedes_cap_and_summary_counts_all_rows() {
    let rows: Vec<_> = (0..344)
        .map(|i| serde_json::json!({"species":if i<220{"Adelie"}else{"Gentoo"},"id":i}))
        .collect();
    let body = serde_json::to_string(&rows).unwrap();
    for budget in [120, 16000] {
        let doc = extract_structured_data(
            &body,
            DataFormat::Json,
            &ExtractOptions {
                focus: Some("Gentoo".into()),
                max_bytes: Some(budget),
                ..Default::default()
            },
        );
        assert!(doc.content.contains("Gentoo") && doc.content.len() <= budget);
        if budget == 16000 {
            assert!(doc.content.contains("min 0, max 343"));
            assert_eq!(
                doc.content
                    .lines()
                    .filter(|s| s.starts_with('|') && s.contains("Gentoo"))
                    .count(),
                124
            );
        }
    }
}

#[test]
fn focused_array_preserves_decoded_winners_before_row_and_column_caps() {
    let wide = |n| {
        Value::Object(
            (0..n)
                .map(|i| {
                    (
                        format!("c{i:03}"),
                        Value::from(if i + 1 == n { "needle" } else { "filler" }),
                    )
                })
                .collect(),
        )
    };
    for (last, q, expected, budget) in [
        (
            serde_json::json!({"x":format!("{} needle","a".repeat(600))}),
            "needle",
            "needle",
            16000,
        ),
        (
            serde_json::json!({"x":{"data":"needle"}}),
            "needle",
            "x.data: needle",
            16000,
        ),
        (wide(129), "needle", "c128: needle", 16000),
        (wide(33), "needle", "c032: needle", 512),
        (
            serde_json::json!({"x":"UV_PYTHON"}),
            "UV_PYTHON",
            "UV_PYTHON",
            512,
        ),
    ] {
        let mut rows = vec![serde_json::json!({"x":"python"}); 200];
        rows.push(last);
        let doc = extract_structured_data(
            &serde_json::to_string(&rows).unwrap(),
            DataFormat::Json,
            &ExtractOptions {
                focus: Some(q.into()),
                max_bytes: Some(budget),
                ..Default::default()
            },
        );
        assert!(
            doc.content.contains(expected) && doc.content.len() <= budget,
            "{}",
            doc.content
        );
    }
}

#[test]
fn structured_identifiers_do_not_strip_markdown_delimiters() {
    for (format, body) in [
        (DataFormat::Json, r#"{"key":"_TaskGroup_"}"#),
        (DataFormat::Json, r#"[{"key":"_TaskGroup_"}]"#),
        (DataFormat::Ndjson, "{\"key\":\"_TaskGroup_\"}\n"),
        (DataFormat::Csv, "key,type\n_TaskGroup_,other\n"),
    ] {
        let doc = extract_structured_data(
            body,
            format,
            &ExtractOptions {
                focus: Some("TaskGroup".into()),
                ..Default::default()
            },
        );
        assert!(
            doc.warning
                .as_deref()
                .is_some_and(|w| w.contains("no rows")),
            "{doc:?}"
        );
    }
}

#[test]
fn delimited_headers_are_a_fallback_after_value_search() {
    for format in [DataFormat::Csv, DataFormat::Tsv] {
        for width in [0, MAX_DATA_TOP_KEYS + 2] {
            for count in [1, MAX_DATA_TABLE_ROWS + 5] {
                let prefix = "x,".repeat(width);
                let csv = format!(
                    "{prefix}union_by_name,type\n{}{prefix}2,yyy\n",
                    format!("{prefix}1,xxx\n").repeat(count)
                );
                let project = |csv: String| {
                    let body = if format == DataFormat::Tsv {
                        csv.replace(',', "\t")
                    } else {
                        csv
                    };
                    extract_structured_data(
                        &body,
                        format,
                        &ExtractOptions {
                            focus: Some("union_by_name".into()),
                            ..Default::default()
                        },
                    )
                };
                let doc = project(csv.clone());
                assert!(
                    doc.content.contains("union_by_name")
                        && !doc.warning.as_deref().unwrap_or("").contains("no rows"),
                    "{doc:?}"
                );
                let doc = project(format!("{csv}winner,union_by_name\n"));
                assert!(
                    doc.content.contains("winner")
                        && doc.content.contains("Showing 1 matching rows")
                        && !doc.content.contains("xxx"),
                    "{doc:?}"
                );
            }
        }
    }
}

#[test]
fn dotted_rows_match_bounded_values_before_and_after_preview_cap() {
    for format in [DataFormat::Csv, DataFormat::Tsv, DataFormat::Ndjson] {
        for (query, noise) in [
            ("23.599", "23 599 123.599 23.599.1"),
            ("82.603", "82 603 82.6030"),
            ("TT.now", "TT now TT.now.more"),
            ("union_by_name", "union by name"),
            ("TaskGroup", "task group"),
            (".python-version", "python version .python-version-old"),
        ] {
            for count in [1, 502] {
                let csv = format!(
                    "name,value\n{}winner,{query}\n",
                    format!("noise,{noise}\n").repeat(count)
                );
                let body = match format {
                    DataFormat::Csv => csv,
                    DataFormat::Tsv => csv.replace(',', "\t"),
                    DataFormat::Ndjson => format!(
                        "{}{{\"winner\":\"{query}\"}}\n",
                        format!("{{\"noise\":\"{noise}\"}}\n").repeat(count)
                    ),
                    _ => unreachable!(),
                };
                let doc = extract_structured_data(
                    &body,
                    format,
                    &ExtractOptions {
                        focus: Some(query.into()),
                        ..Default::default()
                    },
                );
                assert!(
                    doc.content.contains("winner")
                        && !doc.content.contains("noise")
                        && doc.content.contains("Showing 1 matching rows"),
                    "{}",
                    doc.content
                );
            }
        }
    }
    let body = "{\"TT.now\":42}\n{\"TT\":\"now\"}\n";
    let mut options = ExtractOptions {
        focus: Some("TT.now".into()),
        ..Default::default()
    };
    assert!(extract_structured_data(body, DataFormat::Ndjson, &options)
        .content
        .contains("Showing 1 matching rows"));
    options.focus = Some("TT.other".into());
    assert!(extract_structured_data(body, DataFormat::Ndjson, &options)
        .warning
        .unwrap()
        .contains("matched no rows"));
}

#[test]
fn atomic_rows_preserve_source_numbers_and_winning_cells() {
    let extract = |body: &str, format, q: &str, budget| {
        extract_structured_data(
            body,
            format,
            &ExtractOptions {
                focus: Some(q.into()),
                max_bytes: Some(budget),
                ..Default::default()
            },
        )
    };
    let nums = r#"{"a":-23.599}
{"b":23.5990}
{"c":2.3599e1}"#;
    let miss = extract(nums, DataFormat::Ndjson, "23.599", 512);
    assert!(miss.warning.unwrap().contains("matched no rows"));
    for q in ["23.5990", "-23.599", "2.3599e1"] {
        let doc = extract(nums, DataFormat::Ndjson, q, 512);
        assert!(
            doc.content.contains(q) && doc.content.contains("Showing 1 matching rows"),
            "{}",
            doc.content
        );
    }
    for (format, body, expected) in [
        (DataFormat::Csv, "country,value\nRwanda,23.599\n", "23.599"),
        (
            DataFormat::Ndjson,
            r#"{"n":{"value":"23.599"}}"#,
            "n.value: 23.599",
        ),
        (DataFormat::Ndjson, r#"{"value":23.599}"#, "23.599"),
    ] {
        for budget in [64, 16000] {
            let doc = extract(body, format, "23.599", budget);
            assert!(
                doc.content.len() <= budget && doc.content.contains(expected),
                "{}",
                doc.content
            );
        }
    }
}

#[test]
fn mixed_queries_rank_complete_rows_above_capped_partial_hits() {
    for (format, header, noise, partial, winner) in [
        (
            DataFormat::Csv,
            "value,name",
            "55.23,23",
            "56,Rwanda",
            "23.599,Rwanda",
        ),
        (
            DataFormat::Ndjson,
            "",
            r#"{"v":55.23,"name":"23"}"#,
            r#"{"v":56,"name":"Rwanda"}"#,
            r#"{"v":23.599,"name":"Rwanda"}"#,
        ),
    ] {
        for prefix in [noise, partial] {
            let body = format!("{header}\n{}{winner}\n", format!("{prefix}\n").repeat(210));
            let doc = extract_structured_data(
                &body,
                format,
                &ExtractOptions {
                    focus: Some("23.599 Rwanda".into()),
                    ..Default::default()
                },
            );
            assert!(
                doc.content.contains("23.599") && !doc.content.contains("55.23"),
                "{}",
                doc.content
            );
            assert!(
                doc.content.find("23.599") < doc.content.find("56") || prefix == noise,
                "{}",
                doc.content
            );
        }
    }
}

#[test]
fn json_single_array_envelope_unwraps_only_unambiguous_containers() {
    let envelope = r#"{
        "total_count": 42,
        "meta": {"page": 1, "per_page": 2},
        "items": [{"id": 1, "label": "alpha"}, {"id": 2, "label": "beta"}]
    }"#;
    let doc = extract_structured_data(envelope, DataFormat::Json, &ExtractOptions::default());
    assert!(
        doc.content.contains("- Container: items (2 items)"),
        "{}",
        doc.content
    );
    assert!(doc.content.contains("- total_count: 42"), "{}", doc.content);
    assert!(doc.content.contains("- meta.page: 1"), "{}", doc.content);
    assert!(doc.content.contains("| id | label |"), "{}", doc.content);

    // JSON:API `{data, included}` must stay intact (not unwrapped).
    let jsonapi = r#"{
        "data": [{"id": "1", "type": "articles"}],
        "included": [{"id": "9", "type": "people"}]
    }"#;
    let ja_doc = extract_structured_data(jsonapi, DataFormat::Json, &ExtractOptions::default());
    assert!(
        !ja_doc.content.contains("- Container:"),
        "{}",
        ja_doc.content
    );
    assert!(
        ja_doc.content.contains("## data") && ja_doc.content.contains("## included"),
        "{}",
        ja_doc.content
    );

    // Root object with primary resource title key (`title`/`full_name`) must NOT unwrap.
    let titled = r#"{
        "full_name": "org/repo",
        "items": [{"id": 1, "label": "a"}, {"id": 2, "label": "b"}]
    }"#;
    let titled_doc = extract_structured_data(titled, DataFormat::Json, &ExtractOptions::default());
    assert!(
        !titled_doc.content.contains("- Container:"),
        "{}",
        titled_doc.content
    );
    assert!(
        titled_doc.content.contains("## items"),
        "{}",
        titled_doc.content
    );
}

#[test]
fn json_distillation_hoists_constants_flattens_ranks_annotates_epochs_and_renders_html() {
    let payload = serde_json::json!({
        "has_more": false,
        "items": [
            {
                "id": 101,
                "site": "stackoverflow",
                "closed_reason": null,
                "empty_note": "",
                "score": 10,
                "created_at": 1_700_000_000_i64,
                "updated_ms": 1_700_000_000_000_i64,
                "owner": {"display_name": "Alice", "user_type": "registered", "bio": "x".repeat(120)},
                "c1": "v1", "c2": "a1", "c3": "b1",
                "long_blob": "z".repeat(220)
            },
            {
                "id": 102,
                "site": "stackoverflow",
                "closed_reason": null,
                "empty_note": "",
                "score": 25,
                "created_at": 1_700_003_600_i64,
                "updated_ms": 1_700_003_600_000_i64,
                "owner": {"display_name": "Bob", "user_type": "registered", "bio": "y".repeat(120)},
                "c1": "v2", "c2": "a2", "c3": "b2",
                "long_blob": "w".repeat(220)
            },
            {
                "id": 103,
                "site": "stackoverflow",
                "closed_reason": null,
                "empty_note": "",
                "score": 40,
                "created_at": 1_700_007_200_i64,
                "updated_ms": 1_700_007_200_000_i64,
                "owner": {"display_name": "Carol", "user_type": "registered", "bio": "q".repeat(120)},
                "c1": "v3", "c2": "a3", "c3": "b3",
                "long_blob": "m".repeat(220)
            }
        ]
    });
    let doc = extract_structured_data(
        &payload.to_string(),
        DataFormat::Json,
        &ExtractOptions::default(),
    );
    // Shared fields hoisted (constant non-empty + all-empty/null + constant flattened sub-key).
    assert!(doc.content.contains("### Shared fields"), "{}", doc.content);
    assert!(
        doc.content.contains("- **site**: stackoverflow"),
        "{}",
        doc.content
    );
    assert!(
        doc.content.contains("- **owner.user_type**: registered"),
        "{}",
        doc.content
    );
    assert!(
        doc.content.contains("Empty/null in all records")
            && doc.content.contains("closed_reason")
            && doc.content.contains("empty_note"),
        "{}",
        doc.content
    );
    // Additive epoch timestamps (seconds and milliseconds) preserve raw integer verbatim.
    assert!(
        doc.content.contains("1700000000 (2023-11-14 22:13:20 UTC)")
            && doc
                .content
                .contains("1700000000000 (2023-11-14 22:13:20 UTC)"),
        "{}",
        doc.content
    );
    // Flattened `owner.display_name` kept; wide `long_blob` & `owner.bio` omitted into footer.
    assert!(
        doc.content.contains("owner.display_name"),
        "{}",
        doc.content
    );
    assert!(
        doc.content.contains("_Omitted columns:")
            && doc.content.contains("long_blob")
            && doc.content.contains("owner.bio"),
        "{}",
        doc.content
    );
    assert!(
        doc.truncated,
        "omitted columns must mark doc.truncated=true"
    );

    // Verify 0.25x nested score penalty: equal-width top-level columns strictly beat nested sub-keys.
    let penalty_payload = serde_json::json!([
        {"a1": "x1", "a2": "x2", "a3": "x3", "a4": "x4", "a5": "x5", "a6": "x6", "a7": "x7", "a8": "x8", "nested": {"k": "n1"}},
        {"a1": "y1", "a2": "y2", "a3": "y3", "a4": "y4", "a5": "y5", "a6": "y6", "a7": "y7", "a8": "y8", "nested": {"k": "n2"}},
        {"a1": "z1", "a2": "z2", "a3": "z3", "a4": "z4", "a5": "z5", "a6": "z6", "a7": "z7", "a8": "z8", "nested": {"k": "n3"}}
    ]);
    let pen_doc = extract_structured_data(
        &penalty_payload.to_string(),
        DataFormat::Json,
        &ExtractOptions::default(),
    );
    assert!(
        pen_doc.content.contains("_Omitted columns: nested.k._"),
        "{}",
        pen_doc.content
    );

    // Embedded HTML renders cleanly ONLY in vertical layout (never inside GFM table cells),
    // decoding HTML entities strictly inside HTML-fragment values.
    let html_payload = serde_json::json!({
        "items": [
            {
                "id": 1,
                "title": "AT&amp;T Vec<String>",
                "body": "<p>Use <code>Arc&lt;T&gt;</code> &amp; <strong>Mutex</strong>.</p>"
            },
            {
                "id": 2,
                "title": "Plain &lt;text&gt;",
                "body": "<p>Second item</p>"
            }
        ]
    });
    let html_doc = extract_structured_data(
        &html_payload.to_string(),
        DataFormat::Json,
        &ExtractOptions::default(),
    );
    assert!(
        html_doc.content.contains("### Record 1"),
        "{}",
        html_doc.content
    );
    assert!(
        !html_doc.content.contains("| id | title | body |"),
        "{}",
        html_doc.content
    );
    // Non-HTML string keeps raw `&amp;` and `Vec<String>` verbatim.
    assert!(
        html_doc.content.contains("AT&amp;T Vec<String>"),
        "{}",
        html_doc.content
    );
    assert!(
        html_doc.content.contains("Plain &lt;text&gt;"),
        "{}",
        html_doc.content
    );
    // HTML fragment rendered cleanly with entities decoded.
    assert!(
        html_doc.content.contains("Use `Arc<T>` & **Mutex**."),
        "{}",
        html_doc.content
    );

    // NDJSON must NEVER apply constant-field hoisting or epoch annotation.
    let ndjson = concat!(
        r#"{"a":1,"b":1,"c":1,"d":1,"created_at":1700000000}"#,
        "\n",
        r#"{"a":2,"b":1,"c":1,"d":1,"created_at":1700000000}"#,
        "\n",
        r#"{"a":3,"b":1,"c":1,"d":1,"created_at":1700000000}"#,
        "\n",
    );
    let nd_doc = extract_structured_data(ndjson, DataFormat::Ndjson, &ExtractOptions::default());
    assert!(
        !nd_doc.content.contains("Shared fields"),
        "{}",
        nd_doc.content
    );
    assert!(!nd_doc.content.contains("2023-11-14"), "{}", nd_doc.content);
    assert!(
        nd_doc.content.contains("| a | b | c | created_at | d |"),
        "{}",
        nd_doc.content
    );
}

#[test]
fn json_and_ndjson_mark_truncation_on_lossy_summaries_dropped_subkeys_tail_rows_and_bad_lines() {
    // 1. Lossy `{N keys}` / `[N items]` cell summary sets `truncated = true` so `--find` never certifies absence.
    let nested_table = serde_json::json!([
        {"id": 1, "meta": {"secret": "hidden_obj_val"}, "tags": [1, 2, 3, 4, 5, 6, 7, 8, 9]},
        {"id": 2, "meta": {"secret": "other"}, "tags": [10]}
    ]);
    let nested_doc = extract_structured_data(
        &nested_table.to_string(),
        DataFormat::Json,
        &ExtractOptions::default(),
    );
    assert!(nested_doc.content.contains("{1 keys}") && nested_doc.content.contains("[9 items]"));
    assert!(
        nested_doc.truncated,
        "lossy scalar_summary must mark doc.truncated=true"
    );
    let nested_find = extract_structured_data(
        &nested_table.to_string(),
        DataFormat::Json,
        &ExtractOptions {
            find: Some("hidden_obj_val".into()),
            ..Default::default()
        },
    );
    let fr = nested_find.find_result.as_ref().expect("find_result");
    assert!(!fr.complete && !fr.certified_absent, "{fr:?}");

    // 2. 1-level flattening records nested non-scalar sub-keys (like `owner.addr`) in omitted columns
    //    AND marks structural truncation (both when varying rows exist and when scalars are homogeneous).
    let flat_drop = serde_json::json!([
        {"a": 1, "b": 1, "c": 1, "d": 1, "owner": {"name": "Alice", "addr": {"city": "HiddenCity"}}},
        {"a": 1, "b": 1, "c": 1, "d": 1, "owner": {"name": "Alice", "addr": {"city": "Boston"}}},
        {"a": 1, "b": 1, "c": 1, "d": 1, "owner": {"name": "Alice", "addr": {"city": "Denver"}}}
    ]);
    let flat_doc = extract_structured_data(
        &flat_drop.to_string(),
        DataFormat::Json,
        &ExtractOptions::default(),
    );
    assert!(
        flat_doc.content.contains("_Omitted columns: owner.addr._"),
        "{}",
        flat_doc.content
    );
    assert!(flat_doc.truncated);
    let flat_find = extract_structured_data(
        &flat_drop.to_string(),
        DataFormat::Json,
        &ExtractOptions {
            find: Some("HiddenCity".into()),
            ..Default::default()
        },
    );
    let fr_flat = flat_find.find_result.as_ref().expect("find_result");
    assert!(
        !fr_flat.complete && !fr_flat.certified_absent,
        "{fr_flat:?}"
    );

    // 2b. Hitting `JSON_DISTILL_MAX_FLATTEN_SUBKEYS` records dropped subkeys and marks truncation.
    let mut wide_owner = serde_json::Map::new();
    for i in 0..(JSON_DISTILL_MAX_FLATTEN_SUBKEYS + 3) {
        wide_owner.insert(format!("k{i:02}"), serde_json::json!(format!("v{i}")));
    }
    let cap_payload = serde_json::json!([
        {"a": 1, "b": 1, "c": 1, "d": 1, "owner": wide_owner.clone()},
        {"a": 2, "b": 1, "c": 1, "d": 1, "owner": wide_owner.clone()},
        {"a": 3, "b": 1, "c": 1, "d": 1, "owner": wide_owner}
    ]);
    let cap_doc = extract_structured_data(
        &cap_payload.to_string(),
        DataFormat::Json,
        &ExtractOptions::default(),
    );
    assert!(cap_doc.truncated);
    assert!(
        cap_doc.content.contains("owner.k32") && cap_doc.content.contains("_Omitted columns:"),
        "{}",
        cap_doc.content
    );

    // 3. Homogeneous wide JSON array with > 200 rows where row 201 introduces an unseen key
    //    must NOT return early claiming all records share the fields above, and must set `truncated=true`.
    let mut wide_201: Vec<Value> = (0..MAX_DATA_TABLE_ROWS)
        .map(|_| serde_json::json!({"a": 1, "b": 1, "c": 1, "d": 1, "e": 1}))
        .collect();
    wide_201
        .push(serde_json::json!({"a": 1, "b": 1, "c": 1, "d": 1, "e": 1, "extra": "late_needle"}));
    let wide_json = serde_json::to_string(&wide_201).unwrap();
    let wide_doc =
        extract_structured_data(&wide_json, DataFormat::Json, &ExtractOptions::default());
    assert!(
        wide_doc.truncated,
        "201-row homogeneous wide array must be truncated"
    );
    assert!(
        !wide_doc
            .content
            .contains("All 201 records share the fields above"),
        "{}",
        wide_doc.content
    );
    let wide_find = extract_structured_data(
        &wide_json,
        DataFormat::Json,
        &ExtractOptions {
            find: Some("late_needle".into()),
            ..Default::default()
        },
    );
    let fr_wide = wide_find.find_result.as_ref().expect("find_result");
    assert!(
        !fr_wide.complete && !fr_wide.certified_absent,
        "{fr_wide:?}"
    );

    // 4. NDJSON with skipped malformed lines sets `truncated = true` so `--find` never certifies absence.
    let ndjson_bad = "{\"id\":1,\"status\":\"ok\"}\n{malformed late_needle}\n";
    let nd_bad_doc =
        extract_structured_data(ndjson_bad, DataFormat::Ndjson, &ExtractOptions::default());
    assert!(
        nd_bad_doc.truncated,
        "NDJSON with bad_lines > 0 must set truncated=true"
    );
    let nd_find = extract_structured_data(
        ndjson_bad,
        DataFormat::Ndjson,
        &ExtractOptions {
            find: Some("late_needle".into()),
            ..Default::default()
        },
    );
    let fr_nd = nd_find.find_result.as_ref().expect("find_result");
    assert!(!fr_nd.complete && !fr_nd.certified_absent, "{fr_nd:?}");
}

#[test]
fn json_hoisting_respects_typed_values_and_flattening_disambiguates_column_collisions() {
    let payload = serde_json::json!([
        {
            "id": 1,
            "flag": false,
            "num_str": 1,
            "empty_mix": null,
            "big_arr": [1, 2, 3, 4, 5, 6, 7, 8, 9],
            "same_tag": "prod",
            "owner.name": "top_a",
            "owner": {"name": "nested_a"}
        },
        {
            "id": 2,
            "flag": "false",
            "num_str": "1",
            "empty_mix": "",
            "big_arr": [1, 2, 3, 4, 5, 6, 7, 8, 9],
            "same_tag": "prod",
            "owner.name": "top_b",
            "owner": {"name": "nested_b"}
        },
        {
            "id": 3,
            "flag": false,
            "num_str": 1,
            "big_arr": [1, 2, 3, 4, 5, 6, 7, 8, 9],
            "same_tag": "prod",
            "owner.name": "top_c",
            "owner": {"name": "nested_c"}
        }
    ]);
    let doc = extract_structured_data(
        &payload.to_string(),
        DataFormat::Json,
        &ExtractOptions::default(),
    );
    // `same_tag` is genuinely constant and hoisted.
    assert!(
        doc.content.contains("- **same_tag**: prod"),
        "{}",
        doc.content
    );
    // `flag` (bool false vs string "false"), `num_str` (1 vs "1"), `empty_mix` (null vs "" vs absent),
    // and lossy `big_arr` (`[9 items]`) must NOT be hoisted into Shared fields.
    let (shared, rest) = doc
        .content
        .split_once("## Records")
        .unwrap_or(("", &doc.content));
    let shared_block = rest.split_once("\n| ").map(|(s, _)| s).unwrap_or(shared);
    for not_hoisted in ["flag", "num_str", "empty_mix", "big_arr"] {
        assert!(
            !shared_block.contains(not_hoisted),
            "{not_hoisted} must not be hoisted:\n{}",
            doc.content
        );
    }
    // Colliding flattened column `owner.name` is disambiguated to `owner->name` so headers are unique.
    let header_line = doc
        .content
        .lines()
        .find(|l| l.starts_with("| ") && l.contains("| id |"))
        .expect("markdown table header");
    let headers: Vec<&str> = header_line
        .trim_matches('|')
        .split('|')
        .map(str::trim)
        .collect();
    let unique: HashSet<&str> = headers.iter().copied().collect();
    assert_eq!(
        headers.len(),
        unique.len(),
        "duplicate column headers: {headers:?}"
    );
    assert!(
        headers.contains(&"owner.name") && headers.contains(&"owner->name"),
        "expected both top-level and disambiguated nested column: {headers:?}"
    );
}

#[test]
fn embedded_html_heuristic_preserves_code_generics_and_math_while_rendering_real_html() {
    for not_html in [
        "Vec<B> and Option<I>",
        "fn get<a>(x: a)",
        "valid when 0<i && i>n",
        "if (0 < i and i > n)",
        "AT&amp;T Vec<String>",
        "Result<A, B>",
        "foo<p>bar",
        "x < a || a > y",
    ] {
        assert!(
            !looks_like_embedded_html(not_html),
            "must NOT classify as embedded HTML: {not_html}"
        );
    }

    for real_html in [
        "<p>Use <code>Arc&lt;T&gt;</code> &amp; <strong>Mutex</strong>.</p>",
        "Line 1<br>Line 2",
        "Line 1<br/>Line 2",
        "Section 1<hr>Section 2",
        "<a href=\"https://example.com\">Docs</a>",
        "<img src=\"https://example.com/a.png\" alt=\"A\">",
        "<p>First paragraph<p>Second paragraph",
        "<b>bold text</b>",
    ] {
        assert!(
            looks_like_embedded_html(real_html),
            "expected embedded HTML match: {real_html}"
        );
    }

    let payload = serde_json::json!([
        {"id": 1, "expr": "Vec<B> and Option<I>", "sig": "fn get<a>(x: a)", "cond": "valid when 0<i && i>n"},
        {"id": 2, "expr": "Box<T>", "sig": "fn id<T>(x: T)", "cond": "0 < n"}
    ]);
    let doc = extract_structured_data(
        &payload.to_string(),
        DataFormat::Json,
        &ExtractOptions::default(),
    );
    assert!(
        doc.content.contains("| cond | expr | id | sig |"),
        "{}",
        doc.content
    );
    assert!(
        doc.content.contains("Vec<B> and Option<I>"),
        "{}",
        doc.content
    );
    assert!(doc.content.contains("fn get<a>(x: a)"), "{}", doc.content);
    assert!(
        doc.content.contains("valid when 0<i && i>n"),
        "{}",
        doc.content
    );
}

#[test]
fn embedded_html_threads_link_image_flags_and_gfm_cells_escape_raw_html_tags() {
    let html_obj = serde_json::json!({
        "body": "<p>Read <a href=\"https://example.com/docs\">the guide</a> <img src=\"https://example.com/diagram.png\" alt=\"Diagram\"></p>"
    });
    let no_links_imgs = extract_structured_data(
        &html_obj.to_string(),
        DataFormat::Json,
        &ExtractOptions {
            include_images: false,
            include_links: false,
            ..Default::default()
        },
    );
    assert!(
        no_links_imgs.content.contains("Read the guide"),
        "{}",
        no_links_imgs.content
    );
    assert!(
        !no_links_imgs.content.contains("https://example.com/docs"),
        "include_links=false must strip link URLs in embedded HTML: {}",
        no_links_imgs.content
    );
    assert!(
        !no_links_imgs
            .content
            .contains("https://example.com/diagram.png"),
        "include_images=false must omit images in embedded HTML: {}",
        no_links_imgs.content
    );

    // Also verify vertical array records thread `include_images` / `include_links`.
    let html_arr = serde_json::json!({
        "items": [
            {"id": 1, "body": "<p>See <a href=\"https://example.com/a\">Alpha</a> <img src=\"https://example.com/x.png\" alt=\"X\"></p>"}
        ]
    });
    let arr_doc = extract_structured_data(
        &html_arr.to_string(),
        DataFormat::Json,
        &ExtractOptions {
            include_images: false,
            include_links: false,
            ..Default::default()
        },
    );
    assert!(arr_doc.content.contains("See Alpha"), "{}", arr_doc.content);
    assert!(
        !arr_doc.content.contains("https://example.com/a"),
        "{}",
        arr_doc.content
    );
    assert!(
        !arr_doc.content.contains("https://example.com/x.png"),
        "{}",
        arr_doc.content
    );

    // GFM table cells neutralize raw HTML tags (`<mark>`, `<script>`, `<img ...>`, comments)
    // while keeping code generics and arrow operators verbatim.
    let csv = "name,note\nalpha,<mark>important</mark>\nbeta,<script>alert(1)</script>\ngamma,\"Vec<B> and Option<I> map<string, int>\"\n";
    let csv_doc = extract_structured_data(csv, DataFormat::Csv, &ExtractOptions::default());
    assert!(
        csv_doc
            .content
            .contains("&lt;mark&gt;important&lt;/mark&gt;"),
        "{}",
        csv_doc.content
    );
    assert!(
        csv_doc
            .content
            .contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{}",
        csv_doc.content
    );
    assert!(
        csv_doc
            .content
            .contains("Vec<B> and Option<I> map<string, int>"),
        "{}",
        csv_doc.content
    );
    assert_eq!(
        escape_md_cell("<!-- hidden --> <img src=x onerror=1>", 128).0,
        "&lt;!-- hidden --&gt; &lt;img src=x onerror=1&gt;"
    );
    assert_eq!(escape_md_cell("owner->name", 128).0, "owner->name");
}

#[test]
fn date_epoch_keys_reject_non_date_suffixes_and_cells_preserve_bare_control_spacing() {
    for non_date in [
        "timestamp_id",
        "timestampId",
        "created_count",
        "createdCount",
        "updated_size",
        "date_index",
        "time_limit",
        "time_offset",
        "expiry_ttl",
        "created_duration",
        "updated_timeout",
        "owner.timestamp_id",
    ] {
        assert!(
            !is_date_key(non_date),
            "must NOT treat {non_date} as an epoch date key"
        );
    }
    for real_date in [
        "created_at",
        "updated_ms",
        "timestamp",
        "published_date",
        "owner.created_at",
        "owner->created_at",
    ] {
        assert!(is_date_key(real_date), "expected date key: {real_date}");
    }

    let payload = serde_json::json!({
        "timestamp_id": 1_700_000_000_i64,
        "created_count": 1_700_000_000_i64,
        "created_at": 1_700_000_000_i64
    });
    let doc = extract_structured_data(
        &payload.to_string(),
        DataFormat::Json,
        &ExtractOptions::default(),
    );
    assert!(
        doc.content.contains("| timestamp_id | 1700000000 |"),
        "{}",
        doc.content
    );
    assert!(
        doc.content.contains("| created_count | 1700000000 |"),
        "{}",
        doc.content
    );
    assert!(
        doc.content
            .contains("| created_at | 1700000000 (2023-11-14 22:13:20 UTC) |"),
        "{}",
        doc.content
    );

    // Bare VT/FF controls become spaces (`Chapter One`) while ESC/OSC/C1 sequences still strip cleanly.
    assert_eq!(escape_md_cell("Chapter\u{000C}One", 128).0, "Chapter One");
    assert_eq!(escape_text_cell("Chapter\u{000C}One", 128).0, "Chapter One");
    assert_eq!(escape_md_cell("Line\u{000B}Two", 128).0, "Line Two");
    assert_eq!(escape_text_cell("Line\u{000B}Two", 128).0, "Line Two");
    assert_eq!(
        escape_md_cell(
            "\x1b[31mChapter\u{000C}\x1b]52;c;ZGF0YQ==\x07One\x1b[0m \u{009B}32mTwo\u{009B}0m \u{009D}0;spoof\u{009C}End",
            128
        )
        .0,
        "Chapter One Two End"
    );
    assert_eq!(
        escape_text_cell(
            "\x1b[31mChapter\u{000C}\x1b]52;c;ZGF0YQ==\x07One\x1b[0m \u{009B}32mTwo\u{009B}0m \u{009D}0;spoof\u{009C}End",
            128
        )
        .0,
        "Chapter One Two End"
    );
}

#[test]
fn flattened_large_parent_key_with_many_subkeys_stays_bounded() {
    // Borrowed DistilledPath Hash/Eq must treat `Top("owner.name")` and `Nested("owner", "name")` equally.
    let mut set = HashSet::new();
    set.insert(DistilledPath::Top("owner.name"));
    assert!(set.contains(&DistilledPath::Nested {
        parent: "owner",
        sub: "name",
        arrow: false,
        suffix: 0,
    }));

    let huge_parent = "p".repeat(64 * 1024);
    let mut sub = serde_json::Map::new();
    for i in 0..4_000usize {
        sub.insert(format!("k{i:04}"), serde_json::json!(i));
    }
    let mut r1 = serde_json::Map::new();
    r1.insert("a".into(), serde_json::json!(1));
    r1.insert("b".into(), serde_json::json!(2));
    r1.insert("c".into(), serde_json::json!(3));
    r1.insert("d".into(), serde_json::json!(4));
    r1.insert(huge_parent.clone(), Value::Object(sub.clone()));
    let mut r2 = r1.clone();
    r2.insert("a".into(), serde_json::json!(2));

    let payload = serde_json::to_string(&Value::Array(vec![Value::Object(r1), Value::Object(r2)]))
        .expect("serialize payload");
    let doc = extract_structured_data(&payload, DataFormat::Json, &ExtractOptions::default());
    assert!(doc.truncated, "excess subkeys must mark doc.truncated=true");
    assert!(
        doc.content.contains("... (+") && doc.content.contains(" more)"),
        "omitted columns footer must cap and append (+N more):\n{}",
        doc.content
    );
    assert!(
        doc.content.len() < 32 * 1024,
        "output must remain tiny and bounded, got {} bytes",
        doc.content.len()
    );
}

#[test]
fn json_envelope_focus_finds_row_beyond_table_cap_and_reports_absent_cleanly() {
    let mut items = Vec::with_capacity(210);
    for i in 0..210usize {
        let note = if i == 205 {
            "exclusive_row_205_needle_xyz"
        } else {
            "routine_entry"
        };
        items.push(serde_json::json!({
            "id": i,
            "note": note
        }));
    }
    let payload = serde_json::json!({
        "meta": "v1",
        "items": items
    })
    .to_string();

    let hit_doc = extract_structured_data(
        &payload,
        DataFormat::Json,
        &ExtractOptions {
            focus: Some("exclusive_row_205_needle_xyz".into()),
            ..Default::default()
        },
    );
    assert!(
        hit_doc.content.contains("exclusive_row_205_needle_xyz"),
        "focus must surface row 205 inside single-array envelope:\n{}",
        hit_doc.content
    );
    assert!(
        hit_doc.content.contains("- meta: v1"),
        "envelope metadata should remain visible:\n{}",
        hit_doc.content
    );
    assert!(
        hit_doc
            .content
            .contains("Showing 1 matching rows of 210 total"),
        "{}",
        hit_doc.content
    );
    assert!(hit_doc.truncated);

    let miss_doc = extract_structured_data(
        &payload,
        DataFormat::Json,
        &ExtractOptions {
            focus: Some("definitely_missing_token_999".into()),
            ..Default::default()
        },
    );
    assert_eq!(
        miss_doc.focus_outcome,
        Some(super::FocusOutcome::NoMatch),
        "absent focus needle in envelope must report NoMatch"
    );
}

#[test]
fn embedded_html_parses_boolean_attributes_before_other_attributes() {
    let img = r#"<img hidden src="diagram.png">"#;
    let parsed = parse_html_tag_at(img, 0).expect("boolean attr followed by src must parse");
    assert_eq!(parsed.name, "img");
    assert!(parsed.has_attrs);
    assert!(parsed.has_src_attr);
    assert!(looks_like_embedded_html(img));
    assert_eq!(
        escape_md_cell(img, 128).0,
        r#"&lt;img hidden src="diagram.png"&gt;"#
    );

    // Boolean attribute at tag end / self-closing still works; unknown bare word is rejected.
    assert!(parse_html_tag_at("<img hidden>", 0).is_some());
    assert!(parse_html_tag_at("<img hidden/>", 0).is_some());
    assert!(parse_html_tag_at(r#"<img unknown src="diagram.png">"#, 0).is_none());
}

#[test]
fn exact_output_budget_exhaustion_marks_omitted_items_without_marking_exact_fit() {
    let headers = vec!["k".to_string(), "v".to_string()];
    let two_rows = vec![
        vec!["a".to_string(), "1".to_string()],
        vec!["b".to_string(), "2".to_string()],
    ];
    let mut measure = BoundedWriter::new(1024);
    write_table(&mut measure, &headers, &two_rows, two_rows.len(), true);
    let exact_len = measure.len();
    assert!(!measure.is_truncated());

    // Exact fit for 2 rows: must NOT be marked truncated.
    let mut exact = BoundedWriter::new(exact_len);
    write_table(&mut exact, &headers, &two_rows, two_rows.len(), true);
    assert_eq!(exact.len(), exact_len);
    assert!(
        !exact.is_truncated(),
        "exact-fitting final row must not be marked truncated"
    );

    // Exact budget filled by 2 rows with a 3rd row remaining: MUST mark structural truncation.
    let mut three_rows = two_rows.clone();
    three_rows.push(vec!["c".to_string(), "3".to_string()]);
    let mut overflow = BoundedWriter::new(exact_len);
    write_table(&mut overflow, &headers, &three_rows, three_rows.len(), true);
    assert!(
        overflow.is_truncated(),
        "unrendered remaining row after exact budget fill must mark structural truncation"
    );
    assert!(!overflow.buf.contains("| c | 3 |"));
}

#[test]
fn nested_json_key_focus_renders_matched_path_for_arrays_envelopes_and_ndjson() {
    let opts = ExtractOptions {
        focus: Some("needle_key".into()),
        ..Default::default()
    };
    for (format, body, expected_path) in [
        (
            DataFormat::Json,
            r#"[{"meta":{"needle_key":1}}]"#,
            "meta.needle_key: 1",
        ),
        (
            DataFormat::Json,
            r#"{"version":"1","items":[{"meta":{"needle_key":1}}]}"#,
            "meta.needle_key: 1",
        ),
        (
            DataFormat::Json,
            r#"[{"meta":[{"needle_key":2}]}]"#,
            "meta[0].needle_key: 2",
        ),
        (
            DataFormat::Ndjson,
            "{\"meta\":{\"needle_key\":3}}\n",
            "meta.needle_key: 3",
        ),
    ] {
        for output_format in [OutputFormat::Markdown, OutputFormat::Text] {
            let doc = extract_structured_data(
                body,
                format,
                &ExtractOptions {
                    format: output_format,
                    ..opts.clone()
                },
            );
            assert!(
                doc.content.contains(expected_path),
                "format={format:?} out={output_format:?} expected {expected_path:?} in:\n{}",
                doc.content
            );
            assert_ne!(
                doc.focus_outcome,
                Some(super::FocusOutcome::MissingLiteral),
                "nested key hit must not report MissingLiteral: {:?}",
                doc.warning
            );
        }
    }
}

#[test]
fn gfm_cell_escaping_neutralizes_nested_angle_brackets_and_cell_micro_edge_cases() {
    assert_eq!(
        escape_md_cell("<!-- a <br> b -->", 128).0,
        "&lt;!-- a &lt;br&gt; b --&gt;"
    );
    assert_eq!(
        escape_md_cell(r#"<span title="<br>">tag</span>"#, 128).0,
        r#"&lt;span title="&lt;br&gt;"&gt;tag&lt;/span&gt;"#
    );
    let custom_attr = escape_md_cell(r#"<custom title="<br>">ok"#, 128).0;
    assert!(!custom_attr.contains("<br>"), "{custom_attr}");
    assert_eq!(
        escape_md_cell("Vec<T> Result<A, B>", 128).0,
        "Vec<T> Result<A, B>"
    );

    // Trailing whitespace past `max_chars` must not falsely trigger truncation.
    assert_eq!(escape_md_cell("abc   ", 3), ("abc".to_string(), false));
    assert_eq!(escape_text_cell("abc   ", 3), ("abc".to_string(), false));
    assert_eq!(escape_md_cell("abc  d", 3), ("abc…".to_string(), true));

    // `escape_md_heading` strips only leading `\#`, keeping `\|`, `\``, and `\\`.
    let mut w = BoundedWriter::new(1024);
    assert_eq!(w.escape_md_heading("## Title", 64), "Title");
    assert_eq!(w.escape_md_heading("###", 64), "field");
    assert_eq!(w.escape_md_heading("|col", 64), r"\|col");
    assert_eq!(w.escape_md_heading("`code`", 64), r"\`code\`");
    assert_eq!(w.escape_md_heading(r"\foo", 64), r"\\foo");

    // Consecutive FF/VT controls collapse in text cells while explicit spaces survive.
    assert_eq!(
        escape_text_cell("Chapter\u{000C}\u{000C}One", 128),
        ("Chapter One".to_string(), false)
    );
    assert_eq!(
        escape_text_cell("Line\u{000B}\u{000B}Two", 128),
        ("Line Two".to_string(), false)
    );
    assert_eq!(
        escape_text_cell("Keep  spaces", 128),
        ("Keep  spaces".to_string(), false)
    );
}

#[test]
fn distilled_path_hash_eq_non_ascii_bounds_and_collision_date_semantics() {
    use std::hash::{Hash, Hasher};

    // Chunk-sensitive hasher: fails if Hash calls `write` with different chunk boundaries.
    struct ChunkSensitiveHasher(u64);
    impl Hasher for ChunkSensitiveHasher {
        fn finish(&self) -> u64 {
            self.0
        }
        fn write(&mut self, bytes: &[u8]) {
            self.0 = self.0.wrapping_mul(1_099_511_628_211) ^ (bytes.len() as u64);
            for &b in bytes {
                self.0 = self.0.wrapping_mul(1_099_511_628_211) ^ u64::from(b);
            }
        }
    }
    let chunk_hash = |p: DistilledPath<'_>| {
        let mut h = ChunkSensitiveHasher(0xcbf2_9ce4_8422_2325);
        p.hash(&mut h);
        h.finish()
    };

    for (parent, sub) in [("owner", "name"), (&"p".repeat(300 * 1024), "s739")] {
        let full = format!("{parent}.{sub}");
        let top = DistilledPath::Top(&full);
        let nested = DistilledPath::Nested {
            parent,
            sub,
            arrow: false,
            suffix: 0,
        };
        assert!(top == nested);
        assert_eq!(chunk_hash(top), chunk_hash(nested));
    }

    // Large ASCII (300 KiB) and non-ASCII (320 KiB UTF-8) parents with 740 subkeys stay fast and bounded.
    for huge_parent in ["p".repeat(300 * 1024), "é".repeat(160 * 1024)] {
        let mut sub = serde_json::Map::new();
        for i in 0..740usize {
            sub.insert(format!("s{i}"), serde_json::json!(1));
        }
        let mut row = serde_json::Map::new();
        row.insert(huge_parent, Value::Object(sub));
        row.insert("b".into(), serde_json::json!(1));
        row.insert("c".into(), serde_json::json!(2));
        row.insert("d".into(), serde_json::json!(3));
        row.insert("e".into(), serde_json::json!(4));
        let payload = serde_json::to_string(&Value::Array(vec![Value::Object(row)])).unwrap();

        let started = std::time::Instant::now();
        let doc = extract_structured_data(&payload, DataFormat::Json, &ExtractOptions::default());
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "expected fast flattening for oversized parent, took {elapsed:?}"
        );
        assert!(doc.truncated);
        assert!(doc.content.len() < 32 * 1024, "{}", doc.content.len());
    }

    // Collision suffix `#2` must preserve original `sub` date semantics.
    let colliding = serde_json::json!([
        {
            "owner.timestamp_id": 10,
            "owner->timestamp_id": 20,
            "owner.time": 30,
            "owner->time": 40,
            "owner": {
                "timestamp_id": 1_700_000_000_i64,
                "time": 1_700_000_000_i64
            }
        }
    ]);
    let doc = extract_structured_data(
        &colliding.to_string(),
        DataFormat::Json,
        &ExtractOptions::default(),
    );
    assert!(
        doc.content.contains("owner->timestamp_id#2"),
        "{}",
        doc.content
    );
    assert!(doc.content.contains("owner->time#2"), "{}", doc.content);
    // `owner->timestamp_id#2` is NOT a date; `owner->time#2` IS annotated as a date.
    assert_eq!(
        doc.content.matches("2023-11-14 22:13:20 UTC").count(),
        1,
        "only owner->time#2 (not owner->timestamp_id#2) should be annotated as UTC date:\n{}",
        doc.content
    );
    assert!(
        doc.content
            .contains("| 1700000000 (2023-11-14 22:13:20 UTC) | 1700000000 |"),
        "{}",
        doc.content
    );
}

#[test]
fn structured_markdown_emphasis_delimiters_remain_searchable_without_breaking_snake_case() {
    assert_eq!(escape_md_cell("__init__", 128).0, r"\_\_init\_\_");
    assert_eq!(escape_md_cell("_foo_", 128).0, r"\_foo\_");
    assert_eq!(escape_md_cell("*bar*", 128).0, r"\*bar\*");
    assert_eq!(escape_md_cell("**bold**", 128).0, r"\*\*bold\*\*");
    assert_eq!(escape_md_cell("foo*bar*baz", 128).0, r"foo\*bar\*baz");
    assert_eq!(
        escape_md_cell("User {name*: string}", 128).0,
        "User {name*: string}"
    );
    assert_eq!(escape_md_cell("2 * 3", 128).0, "2 * 3");
    assert_eq!(escape_md_cell("a__b", 128).0, r"a\_\_b");
    assert_eq!(escape_md_cell("foo_bar", 128).0, "foo_bar");
    assert_eq!(escape_md_cell("created_at", 128).0, "created_at");
    assert_eq!(escape_md_cell("foo_bar", 4), (r"foo\_…".to_string(), true));
    assert_eq!(escape_md_cell(r"foo\_bar", 128).0, r"foo\\\_bar");

    let csv = "name\n__init__\n_foo_\n*bar*\nfoo_bar\n";
    let json = r#"[{"name":"__init__"},{"name":"_foo_"},{"name":"*bar*"},{"name":"foo_bar"}]"#;
    for (format, body) in [(DataFormat::Csv, csv), (DataFormat::Json, json)] {
        for output_format in [OutputFormat::Markdown, OutputFormat::Text] {
            for needle in ["__init__", "_foo_", "*bar*", "foo_bar"] {
                let found = extract_structured_data(
                    body,
                    format,
                    &ExtractOptions {
                        format: output_format,
                        find: Some(needle.into()),
                        ..Default::default()
                    },
                );
                assert!(
                    found
                        .find_result
                        .as_ref()
                        .is_some_and(|r| r.total_matches >= 1),
                    "find {needle:?} failed for {format:?}/{output_format:?}: {:?}",
                    found.find_result
                );
            }
            for needle in ["__init__", "_foo_", "foo_bar"] {
                let focused = extract_structured_data(
                    body,
                    format,
                    &ExtractOptions {
                        format: output_format,
                        focus: Some(needle.into()),
                        ..Default::default()
                    },
                );
                assert_eq!(
                    focused.focus_outcome,
                    Some(super::FocusOutcome::Ranked),
                    "focus {needle:?} failed for {format:?}/{output_format:?}:\n{}",
                    focused.content
                );
            }
        }
    }
    let plain_md = extract_structured_data(json, DataFormat::Json, &ExtractOptions::default());
    assert!(
        plain_md.content.contains("| foo_bar |"),
        "ordinary snake_case must remain unescaped:\n{}",
        plain_md.content
    );
}

#[test]
fn tight_structured_focus_fallback_escapes_markdown_cells() {
    let json = r#"[{"meta":{"message":"see notes before alpha <br> foo_bar read more"}}]"#;
    let ndjson = "{\"meta\":{\"message\":\"see notes before alpha <br> foo_bar read more\"}}\n";
    for (format, body) in [(DataFormat::Json, json), (DataFormat::Ndjson, ndjson)] {
        let md = extract_structured_data(
            body,
            format,
            &ExtractOptions {
                format: OutputFormat::Markdown,
                focus: Some("alpha <br> foo_bar".into()),
                max_bytes: Some(30),
                ..Default::default()
            },
        );
        assert!(md.content.len() <= 30, "{format:?}: {}", md.content);
        assert!(
            !md.content.contains("<br>") && md.content.contains("alpha &lt;br&gt; foo_bar"),
            "{format:?} tight fallback must escape HTML tag:\n{}",
            md.content
        );

        let text = extract_structured_data(
            body,
            format,
            &ExtractOptions {
                format: OutputFormat::Text,
                focus: Some("alpha <br> foo_bar".into()),
                max_bytes: Some(30),
                ..Default::default()
            },
        );
        assert!(text.content.len() <= 30, "{format:?}: {}", text.content);
        assert!(
            text.content.contains("alpha <br> foo_bar"),
            "{format:?} text fallback:\n{}",
            text.content
        );
    }
}

#[test]
fn nested_json_and_ndjson_focus_surfaces_hidden_values_while_preserving_flat_tables() {
    for (format, body) in [
        (DataFormat::Json, r#"[{"meta":{"status":"approved"}}]"#),
        (
            DataFormat::Json,
            r#"{"version":"1","items":[{"meta":{"status":"approved"}}]}"#,
        ),
        (DataFormat::Ndjson, "{\"meta\":{\"status\":\"approved\"}}\n"),
    ] {
        for output_format in [OutputFormat::Markdown, OutputFormat::Text] {
            let doc = extract_structured_data(
                body,
                format,
                &ExtractOptions {
                    format: output_format,
                    focus: Some("approved".into()),
                    ..Default::default()
                },
            );
            assert_eq!(
                doc.focus_outcome,
                Some(super::FocusOutcome::Ranked),
                "{format:?}/{output_format:?}:\n{}",
                doc.content
            );
            assert!(
                doc.content.contains("meta.status: approved") && !doc.content.contains("{1 keys}"),
                "{format:?}/{output_format:?}:\n{}",
                doc.content
            );
        }

        let synthetic_miss = extract_structured_data(
            body,
            format,
            &ExtractOptions {
                focus: Some("keys".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            synthetic_miss.focus_outcome,
            Some(super::FocusOutcome::NoMatch),
            "{format:?} must not falsely match synthetic {{1 keys}} placeholder:\n{}",
            synthetic_miss.content
        );
    }

    // Flat tables without preview loss keep their ordinary Markdown table projection.
    for (format, body) in [
        (
            DataFormat::Json,
            r#"[{"id":1,"status":"approved"},{"id":2,"status":"pending"}]"#,
        ),
        (
            DataFormat::Ndjson,
            "{\"id\":1,\"status\":\"approved\"}\n{\"id\":2,\"status\":\"pending\"}\n",
        ),
    ] {
        let doc = extract_structured_data(
            body,
            format,
            &ExtractOptions {
                focus: Some("approved".into()),
                ..Default::default()
            },
        );
        assert!(
            doc.content.contains("| id | status |") && doc.content.contains("| 1 | approved |"),
            "{format:?} flat table should remain a table:\n{}",
            doc.content
        );
    }
}

#[test]
fn json_and_ndjson_rank_aware_leaf_selection_parity() {
    let json = r#"[{"a":"new","nested":{"k":"foo_bar"}}]"#;
    let ndjson = "{\"a\":\"new\",\"nested\":{\"k\":\"foo_bar\"}}\n";
    for output_format in [OutputFormat::Markdown, OutputFormat::Text] {
        let opts = ExtractOptions {
            format: output_format,
            focus: Some("new foo_bar".into()),
            ..Default::default()
        };
        let jdoc = extract_structured_data(json, DataFormat::Json, &opts);
        let ndoc = extract_structured_data(ndjson, DataFormat::Ndjson, &opts);
        for (label, doc) in [("json", &jdoc), ("ndjson", &ndoc)] {
            assert_eq!(
                doc.focus_outcome,
                Some(super::FocusOutcome::Ranked),
                "{label}/{output_format:?}:\n{}",
                doc.content
            );
            assert!(
                doc.content.contains("nested.k: foo_bar"),
                "{label}/{output_format:?}:\n{}",
                doc.content
            );
        }
        assert_eq!(jdoc.content, ndoc.content);
    }

    // Full-phrase hit beats an earlier atomic-only leaf in both JSON and NDJSON.
    let phrase_json = r#"[{"a":"foo_bar","nested":{"k":"new foo_bar"}}]"#;
    let phrase_ndjson = "{\"a\":\"foo_bar\",\"nested\":{\"k\":\"new foo_bar\"}}\n";
    let opts = ExtractOptions {
        focus: Some("new foo_bar".into()),
        ..Default::default()
    };
    let jdoc = extract_structured_data(phrase_json, DataFormat::Json, &opts);
    let ndoc = extract_structured_data(phrase_ndjson, DataFormat::Ndjson, &opts);
    assert!(
        jdoc.content.contains("nested.k: new foo_bar"),
        "{}",
        jdoc.content
    );
    assert_eq!(jdoc.content, ndoc.content);
}

#[test]
fn truncate_chars_ignores_trailing_whitespace_parity() {
    assert_eq!(truncate_chars("abc   ", 3), ("abc".to_string(), false));
    assert_eq!(truncate_chars("abc  d", 3), ("abc…".to_string(), true));

    let padded = format!("col\n\"{}   \"\n", "a".repeat(MAX_DATA_CELL_CHARS));
    let doc = extract_structured_data(&padded, DataFormat::Csv, &ExtractOptions::default());
    assert!(
        !doc.truncated && !doc.content.contains('…'),
        "trailing whitespace past cell cap must not truncate CSV cell:\n{}",
        doc.content
    );
}

#[test]
fn structured_markdown_cells_escape_link_brackets_while_preserving_plain_brackets() {
    assert_eq!(
        escape_md_cell("callbacks[i](payload)", 128).0,
        r"callbacks\[i\](payload)"
    );
    assert_eq!(
        escape_md_cell("[queue][pending]", 128).0,
        r"\[queue\][pending]"
    );
    assert_eq!(
        escape_md_cell("arr[0] = callbacks[i](payload)", 128).0,
        r"arr[0] = callbacks\[i\](payload)"
    );
    assert_eq!(escape_md_cell("[x [y](z)", 128).0, r"\[x \[y\](z)");
    assert_eq!(
        escape_md_cell("callbacks[*i*](payload)", 128).0,
        r"callbacks\[\*i\*\](payload)"
    );
    assert_eq!(
        escape_md_cell("[ref]: https://example.com/a", 128).0,
        r"\[ref]: https://example.com/a"
    );
    // Ordinary non-link brackets remain clean and unescaped.
    assert_eq!(escape_md_cell("[3 items]", 128).0, "[3 items]");
    assert_eq!(escape_md_cell("arr[0]", 128).0, "arr[0]");
    assert_eq!(escape_md_cell("[INFO]", 128).0, "[INFO]");

    let csv = "fn,note\ncallbacks[i](payload),[3 items]\n[queue][pending],arr[0]\nfoo [open,bar](cross_payload)\n";
    let json = r#"[{"fn":"callbacks[i](payload)","note":"[3 items]"},{"fn":"[queue][pending]","note":"arr[0]"},{"fn":"foo [open","note":"bar](cross_payload)"}]"#;
    for (format, body) in [(DataFormat::Csv, csv), (DataFormat::Json, json)] {
        for output_format in [OutputFormat::Markdown, OutputFormat::Text] {
            for needle in [
                "payload",
                "callbacks[i](payload)",
                "pending",
                "[queue][pending]",
                "cross_payload",
            ] {
                let found = extract_structured_data(
                    body,
                    format,
                    &ExtractOptions {
                        format: output_format,
                        find: Some(needle.into()),
                        ..Default::default()
                    },
                );
                assert!(
                    found
                        .find_result
                        .as_ref()
                        .is_some_and(|r| r.total_matches >= 1),
                    "find {needle:?} failed for {format:?}/{output_format:?}: {:?}",
                    found.find_result
                );
            }
        }
        let plain_md = extract_structured_data(body, format, &ExtractOptions::default());
        assert!(
            plain_md.content.contains("| [3 items] |") && plain_md.content.contains("| arr[0] |"),
            "{format:?} ordinary brackets must stay unescaped:\n{}",
            plain_md.content
        );
    }
}

#[test]
fn json_and_ndjson_focus_preserve_raw_numeric_spellings_identically() {
    let json = r#"[{"n":{"v":1.2300}}]"#;
    let ndjson = "{\"n\":{\"v\":1.2300}}\n";
    for output_format in [OutputFormat::Markdown, OutputFormat::Text] {
        let opts = ExtractOptions {
            format: output_format,
            focus: Some("1.2300".into()),
            ..Default::default()
        };
        let jdoc = extract_structured_data(json, DataFormat::Json, &opts);
        let ndoc = extract_structured_data(ndjson, DataFormat::Ndjson, &opts);
        assert_eq!(
            jdoc.focus_outcome,
            Some(super::FocusOutcome::Ranked),
            "json/{output_format:?}:\n{}",
            jdoc.content
        );
        assert_eq!(
            ndoc.focus_outcome,
            Some(super::FocusOutcome::Ranked),
            "ndjson/{output_format:?}:\n{}",
            ndoc.content
        );
        assert!(
            jdoc.content.contains("n.v: 1.2300"),
            "json/{output_format:?}:\n{}",
            jdoc.content
        );
        assert_eq!(jdoc.content, ndoc.content);
    }

    // Scientific notation, negative decimals, and non-matching normalized spelling match NDJSON parity.
    let nums_json = r#"[{"a":-23.599},{"b":23.5990},{"c":2.3599e1}]"#;
    let miss = extract_structured_data(
        nums_json,
        DataFormat::Json,
        &ExtractOptions {
            focus: Some("23.599".into()),
            ..Default::default()
        },
    );
    assert_eq!(
        miss.focus_outcome,
        Some(super::FocusOutcome::NoMatch),
        "23.599 must not falsely match 23.5990 or 2.3599e1:\n{}",
        miss.content
    );
    for q in ["23.5990", "-23.599", "2.3599e1"] {
        let doc = extract_structured_data(
            nums_json,
            DataFormat::Json,
            &ExtractOptions {
                focus: Some(q.into()),
                ..Default::default()
            },
        );
        assert_eq!(
            doc.focus_outcome,
            Some(super::FocusOutcome::Ranked),
            "query={q}:\n{}",
            doc.content
        );
        assert!(
            doc.content.contains(q) && doc.content.contains("Showing 1 matching rows"),
            "query={q}:\n{}",
            doc.content
        );
    }

    // Scalar number root keeps `- Root type: number` even under numeric focus, and
    // ordinary unfocused JSON rendering remains unchanged.
    let scalar_opts = ExtractOptions {
        focus: Some("1.2300".into()),
        ..Default::default()
    };
    let scalar_draft = extract_structured_data_draft("1.2300", DataFormat::Json, &scalar_opts);
    assert!(
        scalar_draft
            .document
            .content
            .contains("- Root type: number")
            && scalar_draft.document.content.contains("1.2300"),
        "{}",
        scalar_draft.document.content
    );
    let scalar_focused = extract_structured_data("1.2300", DataFormat::Json, &scalar_opts);
    assert_eq!(
        scalar_focused.focus_outcome,
        Some(super::FocusOutcome::Ranked),
        "{}",
        scalar_focused.content
    );
    assert!(
        scalar_focused.content.contains("1.2300"),
        "{}",
        scalar_focused.content
    );
    let ordinary = extract_structured_data(
        r#"[{"v":1.2300}]"#,
        DataFormat::Json,
        &ExtractOptions::default(),
    );
    assert!(
        ordinary.content.contains("| 1.23 |"),
        "{}",
        ordinary.content
    );
}

#[test]
fn full_scope_json_preserves_unquoted_numeric_spellings_for_focus_and_find_parity() {
    let json = r#"{"n":1.2300}"#;
    let ndjson = "{\"n\":1.2300}\n";
    for output_format in [OutputFormat::Markdown, OutputFormat::Text] {
        let focus_opts = ExtractOptions {
            scope: ExtractionScope::Full,
            format: output_format,
            focus: Some("1.2300".into()),
            ..Default::default()
        };
        let jfocus = extract_structured_data(json, DataFormat::Json, &focus_opts);
        let nfocus = extract_structured_data(ndjson, DataFormat::Ndjson, &focus_opts);
        assert_eq!(
            jfocus.focus_outcome,
            Some(super::FocusOutcome::Ranked),
            "json/{output_format:?}:\n{}",
            jfocus.content
        );
        assert_eq!(
            nfocus.focus_outcome,
            Some(super::FocusOutcome::Ranked),
            "ndjson/{output_format:?}:\n{}",
            nfocus.content
        );
        assert!(
            jfocus.content.contains("\"n\": 1.2300") && !jfocus.content.contains("\"1.2300\""),
            "full-scope JSON must keep 1.2300 unquoted:\n{}",
            jfocus.content
        );

        let find_opts = ExtractOptions {
            scope: ExtractionScope::Full,
            format: output_format,
            find: Some("1.2300".into()),
            ..Default::default()
        };
        let jfind = extract_structured_data(json, DataFormat::Json, &find_opts);
        let nfind = extract_structured_data(ndjson, DataFormat::Ndjson, &find_opts);
        assert_eq!(
            jfind.find_result.as_ref().map(|r| r.total_matches),
            Some(1),
            "json/{output_format:?}:\n{}",
            jfind.content
        );
        assert_eq!(
            nfind.find_result.as_ref().map(|r| r.total_matches),
            Some(1),
            "ndjson/{output_format:?}:\n{}",
            nfind.content
        );
        assert!(
            jfind.content.contains("\"n\": 1.2300") && !jfind.content.contains("\"1.2300\""),
            "full-scope JSON --find must keep 1.2300 unquoted:\n{}",
            jfind.content
        );

        // Clean-scope --find also preserves numeric spelling for both JSON and NDJSON.
        let clean_find = ExtractOptions {
            format: output_format,
            find: Some("1.2300".into()),
            ..Default::default()
        };
        assert_eq!(
            extract_structured_data(json, DataFormat::Json, &clean_find)
                .find_result
                .as_ref()
                .map(|r| r.total_matches),
            Some(1)
        );
        assert_eq!(
            extract_structured_data(ndjson, DataFormat::Ndjson, &clean_find)
                .find_result
                .as_ref()
                .map(|r| r.total_matches),
            Some(1)
        );
    }

    // Scientific notation, -0, escaped unicode strings, sorted keys, and empty containers stay valid RFC 8259 JSON.
    let raw = r#"{"z":1,"a":1.2300,"b":2.3599e1,"c":-0,"d":"\u006eeedle","obj":{},"arr":[]}"#;
    let full_text = extract_structured_data(
        raw,
        DataFormat::Json,
        &ExtractOptions {
            scope: ExtractionScope::Full,
            format: OutputFormat::Text,
            ..Default::default()
        },
    );
    assert!(
        full_text.content.contains("\"a\": 1.2300"),
        "{}",
        full_text.content
    );
    assert!(
        full_text.content.contains("\"b\": 2.3599e1"),
        "{}",
        full_text.content
    );
    assert!(
        full_text.content.contains("\"c\": -0"),
        "{}",
        full_text.content
    );
    assert!(
        full_text.content.contains("\"d\": \"needle\""),
        "{}",
        full_text.content
    );
    assert!(
        full_text.content.contains("\"obj\": {}"),
        "{}",
        full_text.content
    );
    assert!(
        full_text.content.contains("\"arr\": []"),
        "{}",
        full_text.content
    );
    assert!(
        full_text.content.find("\"a\": 1.2300") < full_text.content.find("\"z\": 1"),
        "full-scope pretty JSON must preserve canonical sorted key order:\n{}",
        full_text.content
    );
    assert!(
        serde_json::from_str::<Value>(&full_text.content).is_ok(),
        "pretty output must remain valid JSON:\n{}",
        full_text.content
    );

    // Non-matching normalized spelling must not falsely match preserved raw token in Full scope.
    let miss = extract_structured_data(
        r#"{"b":23.5990}"#,
        DataFormat::Json,
        &ExtractOptions {
            scope: ExtractionScope::Full,
            focus: Some("23.599".into()),
            ..Default::default()
        },
    );
    assert_eq!(
        miss.focus_outcome,
        Some(super::FocusOutcome::NoMatch),
        "23.599 must not falsely match preserved 23.5990:\n{}",
        miss.content
    );
}

#[test]
fn focused_non_envelope_json_object_recovers_hidden_nested_matches_and_blocks_synthetic_placeholders(
) {
    let body = r#"{"response":{"rows":[{"review":{"state":"approved"}}]}}"#;
    for output_format in [OutputFormat::Markdown, OutputFormat::Text] {
        let value_doc = extract_structured_data(
            body,
            DataFormat::Json,
            &ExtractOptions {
                format: output_format,
                focus: Some("approved".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            value_doc.focus_outcome,
            Some(super::FocusOutcome::Ranked),
            "{output_format:?}:\n{}",
            value_doc.content
        );
        assert!(
            value_doc
                .content
                .contains("response.rows[0].review.state: approved")
                && !value_doc.content.contains("{1 keys}"),
            "{output_format:?}:\n{}",
            value_doc.content
        );

        let key_doc = extract_structured_data(
            body,
            DataFormat::Json,
            &ExtractOptions {
                format: output_format,
                focus: Some("state".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            key_doc.focus_outcome,
            Some(super::FocusOutcome::Ranked),
            "{output_format:?}:\n{}",
            key_doc.content
        );
        assert!(
            key_doc
                .content
                .contains("response.rows[0].review.state: approved"),
            "{output_format:?}:\n{}",
            key_doc.content
        );
    }

    // Synthetic `{1 keys}` placeholder must not falsely match.
    let synthetic_miss = extract_structured_data(
        body,
        DataFormat::Json,
        &ExtractOptions {
            focus: Some("keys".into()),
            ..Default::default()
        },
    );
    assert_eq!(
        synthetic_miss.focus_outcome,
        Some(super::FocusOutcome::NoMatch),
        "non-envelope object must not falsely match synthetic {{1 keys}}:\n{}",
        synthetic_miss.content
    );

    // Tight budget fallback still surfaces the hidden nested value cleanly.
    let tight = extract_structured_data(
        body,
        DataFormat::Json,
        &ExtractOptions {
            focus: Some("approved".into()),
            max_bytes: Some(24),
            ..Default::default()
        },
    );
    assert!(tight.content.len() <= 24, "{}", tight.content);
    assert!(tight.content.contains("approved"), "{}", tight.content);
    assert_eq!(tight.focus_outcome, Some(super::FocusOutcome::Ranked));

    // Late row past the 200-row cap inside a non-envelope nested array is also recovered.
    let mut rows = vec![serde_json::json!({"state": "pending"}); MAX_DATA_TABLE_ROWS];
    rows.push(serde_json::json!({"state": "approved"}));
    let deep_body = serde_json::json!({"response": {"rows": rows}}).to_string();
    let late = extract_structured_data(
        &deep_body,
        DataFormat::Json,
        &ExtractOptions {
            focus: Some("approved".into()),
            ..Default::default()
        },
    );
    assert_eq!(late.focus_outcome, Some(super::FocusOutcome::Ranked));
    assert!(
        late.content.contains("response.rows[200].state: approved"),
        "{}",
        late.content
    );

    // Top-level long scalar string recovers late match without a stray leading colon.
    let long_scalar = serde_json::to_string(&format!("{} approved", "a".repeat(600))).unwrap();
    let scalar_hit = extract_structured_data(
        &long_scalar,
        DataFormat::Json,
        &ExtractOptions {
            focus: Some("approved".into()),
            ..Default::default()
        },
    );
    assert_eq!(scalar_hit.focus_outcome, Some(super::FocusOutcome::Ranked));
    assert!(
        scalar_hit.content.contains("approved") && !scalar_hit.content.starts_with(": "),
        "{}",
        scalar_hit.content
    );

    // Lossless non-envelope object keeps its ordinary Markdown section/table preview.
    let lossless = extract_structured_data(
        r#"{"response":{"status":"approved"}}"#,
        DataFormat::Json,
        &ExtractOptions {
            focus: Some("approved".into()),
            ..Default::default()
        },
    );
    assert_eq!(lossless.focus_outcome, Some(super::FocusOutcome::Ranked));
    assert!(
        lossless.content.contains("| status | approved |"),
        "{}",
        lossless.content
    );
}

#[test]
fn concealed_unicode_cannot_bypass_markdown_cell_escaping_after_clean_sanitization() {
    assert_eq!(
        escape_md_cell("callbacks[i]\u{2069}(payload)", 128).0,
        "callbacks\\[i\\]\u{2069}(payload)"
    );
    assert_eq!(
        escape_md_cell("[queue]\u{2069}[pending]", 128).0,
        "\\[queue\\]\u{2069}[pending]"
    );
    assert_eq!(
        escape_md_cell("<\u{2069}img src=x onerror=1>", 128).0,
        "&lt;\u{2069}img src=x onerror=1&gt;"
    );
    assert_eq!(
        escape_md_cell("\u{2069}# heading", 128).0,
        "\u{2069}\\# heading"
    );
    assert_eq!(
        escape_md_cell("\u{2069}[ref]\u{2069}: https://example.com/a", 128).0,
        "\u{2069}\\[ref]\u{2069}: https://example.com/a"
    );
    assert_eq!(
        escape_md_cell("*\u{2069}bold*", 128).0,
        "\\*\u{2069}bold\\*"
    );
    assert_eq!(escape_md_cell("_\u{2069}foo_", 128).0, "\\_\u{2069}foo\\_");
    // Benign intra-word underscore and generic angle brackets stay unescaped.
    assert_eq!(escape_md_cell("foo_\u{2069}bar", 128).0, "foo_\u{2069}bar");
    assert_eq!(escape_md_cell("Vec<\u{2069}T>", 128).0, "Vec<\u{2069}T>");

    let json = r#"{"fn":"callbacks[i]\u2069(payload)","tag":"<\u2069img src=x onerror=1>"}"#;
    let clean = extract_structured_data(json, DataFormat::Json, &ExtractOptions::default());
    assert!(
        clean.content.contains(r"callbacks\[i\](payload)")
            && clean.content.contains("&lt;img src=x onerror=1&gt;")
            && !clean.content.contains('\u{2069}'),
        "{}",
        clean.content
    );
    for needle in ["payload", "callbacks[i](payload)"] {
        let found = extract_structured_data(
            json,
            DataFormat::Json,
            &ExtractOptions {
                find: Some(needle.into()),
                ..Default::default()
            },
        );
        assert_eq!(
            found.find_result.as_ref().map(|r| r.total_matches),
            Some(1),
            "find {needle:?} failed:\n{}",
            found.content
        );
    }
}

#[test]
fn oversized_delimited_and_ndjson_bytes_drop_incomplete_final_record_end_to_end() {
    let csv = format!("amount,pad\n{}9876,B\n", "100,value\n".repeat(419_429));
    assert!(csv.len() > MAX_DATA_EXTRACT_BYTES);
    let csv_url = ::url::Url::parse("https://data.example.com/amounts.csv").unwrap();
    let csv_doc = super::extract_document_bytes(
        csv.as_bytes(),
        &csv_url,
        Some("text/csv; charset=utf-8"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(csv_doc.truncated);
    assert!(
        csv_doc
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("exceeded")),
        "{:?}",
        csv_doc.warning
    );
    assert!(
        csv_doc.content.contains("- Rows: 419429")
            && !csv_doc.content.contains("- Rows: 419430")
            && csv_doc.content.contains("min 100, max 100")
            && !csv_doc.content.contains("max 987"),
        "{}",
        csv_doc.content
    );

    let tsv = format!("amount\tpad\n{}9876\tB\n", "100\tvalue\n".repeat(419_429));
    assert!(tsv.len() > MAX_DATA_EXTRACT_BYTES);
    let tsv_url = ::url::Url::parse("https://data.example.com/amounts.tsv").unwrap();
    let tsv_doc = super::extract_document_bytes(
        tsv.as_bytes(),
        &tsv_url,
        Some("text/tab-separated-values; charset=utf-8"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(tsv_doc.truncated);
    assert!(
        tsv_doc.content.contains("- Rows: 419429")
            && !tsv_doc.content.contains("- Rows: 419430")
            && tsv_doc.content.contains("min 100, max 100")
            && !tsv_doc.content.contains("max 987"),
        "{}",
        tsv_doc.content
    );

    // Multi-byte UTF-8 character (`é` = 0xC3 0xA9) split right across the 4 MiB boundary.
    let utf8_csv = format!("amount,pad\n{}98é,B\n", "100,value\n".repeat(419_429));
    assert_eq!(utf8_csv.as_bytes()[MAX_DATA_EXTRACT_BYTES - 1], 0xC3);
    let utf8_doc = super::extract_document_bytes(
        utf8_csv.as_bytes(),
        &csv_url,
        Some("text/csv; charset=utf-8"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(utf8_doc.truncated);
    assert!(
        utf8_doc.content.contains("- Rows: 419429")
            && utf8_doc.content.contains("min 100, max 100")
            && !utf8_doc.content.contains("max 98"),
        "{}",
        utf8_doc.content
    );

    // Clipped NDJSON drops an incomplete trailing scalar or object line cleanly.
    let ndjson_url = ::url::Url::parse("https://data.example.com/events.ndjson").unwrap();
    let ndjson_many = format!("{}98765\n", "{\"amount\":100}\n".repeat(279_620));
    assert!(ndjson_many.len() > MAX_DATA_EXTRACT_BYTES);
    let ndjson_many_doc = super::extract_document_bytes(
        ndjson_many.as_bytes(),
        &ndjson_url,
        Some("application/x-ndjson"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(ndjson_many_doc.truncated);
    assert!(
        ndjson_many_doc.content.contains("- Lines: 279620")
            && !ndjson_many_doc.content.contains("- Lines: 279621")
            && !ndjson_many_doc.content.contains("Malformed lines skipped"),
        "{}",
        ndjson_many_doc.content
    );

    let big_line = format!("{{\"pad\":\"{}\"}}\n", "x".repeat(26_200));
    let ndjson_few = format!("{}{big_line}", big_line.repeat(160));
    assert!(ndjson_few.len() > MAX_DATA_EXTRACT_BYTES);
    let ndjson_few_doc = super::extract_document_bytes(
        ndjson_few.as_bytes(),
        &ndjson_url,
        Some("application/x-ndjson"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(ndjson_few_doc.truncated);
    assert!(
        ndjson_few_doc.content.contains("- Lines: 160")
            && !ndjson_few_doc.content.contains("Malformed lines skipped"),
        "{}",
        ndjson_few_doc.content
    );
}

#[test]
fn numeric_find_preserves_typed_equality_during_shared_field_hoisting() {
    let find_opts = ExtractOptions {
        find: Some("1.2300".into()),
        ..Default::default()
    };
    let mixed = r#"[
        {"id":1,"a":"same_a","b":"same_b","c":"same_c","n":1.2300},
        {"id":2,"a":"same_a","b":"same_b","c":"same_c","n":"1.2300"},
        {"id":3,"a":"same_a","b":"same_b","c":"same_c","n":1.2300}
    ]"#;
    let draft = extract_structured_data_draft(mixed, DataFormat::Json, &find_opts);
    let (shared, table) = draft
        .document
        .content
        .split_once("| id | n |")
        .unwrap_or_else(|| {
            panic!(
                "expected varying id/n table, got:\n{}",
                draft.document.content
            )
        });
    assert!(
        shared.contains("### Shared fields")
            && shared.contains("- **a**: same_a")
            && !shared.contains("- **n**:"),
        "mixed number/string column `n` must not hoist into shared fields:\n{}",
        draft.document.content
    );
    assert_eq!(
        table.matches("1.2300").count(),
        3,
        "all 3 occurrences of 1.2300 must remain in the table:\n{}",
        draft.document.content
    );
    let found = extract_structured_data(mixed, DataFormat::Json, &find_opts);
    assert_eq!(
        found.find_result.as_ref().map(|r| r.total_matches),
        Some(3),
        "{}",
        found.content
    );

    // Envelopes, nested arrays inside objects, flattened nested subkeys, and scalar arrays also stay typed.
    for body in [
        format!(r#"{{"items":{mixed}}}"#),
        format!(r#"{{"title":"Report","rows":{mixed}}}"#),
        r#"[
            {"id":1,"a":"x","b":"y","c":"z","meta":{"n":1.2300}},
            {"id":2,"a":"x","b":"y","c":"z","meta":{"n":"1.2300"}},
            {"id":3,"a":"x","b":"y","c":"z","meta":{"n":1.2300}}
        ]"#
        .to_string(),
        r#"[
            {"id":1,"a":"x","b":"y","c":"z","tags":[1.2300]},
            {"id":2,"a":"x","b":"y","c":"z","tags":["1.2300"]},
            {"id":3,"a":"x","b":"y","c":"z","tags":[1.2300]}
        ]"#
        .to_string(),
    ] {
        let doc = extract_structured_data(&body, DataFormat::Json, &find_opts);
        assert_eq!(
            doc.find_result.as_ref().map(|r| r.total_matches),
            Some(3),
            "all 3 occurrences must remain unhoisted for:\n{body}\ngot:\n{}",
            doc.content
        );
    }

    // Genuine all-numeric constant column still hoists cleanly with raw spelling preserved.
    let uniform = r#"[
        {"id":1,"a":"same_a","b":"same_b","c":"same_c","n":1.2300},
        {"id":2,"a":"same_a","b":"same_b","c":"same_c","n":1.2300},
        {"id":3,"a":"same_a","b":"same_b","c":"same_c","n":1.2300}
    ]"#;
    let uniform_draft = extract_structured_data_draft(uniform, DataFormat::Json, &find_opts);
    assert!(
        uniform_draft.document.content.contains("- **n**: 1.2300"),
        "{}",
        uniform_draft.document.content
    );
    let uniform_found = extract_structured_data(uniform, DataFormat::Json, &find_opts);
    assert_eq!(
        uniform_found.find_result.as_ref().map(|r| r.total_matches),
        Some(1),
        "{}",
        uniform_found.content
    );
}

#[test]
fn full_scope_json_streams_large_arrays_and_rejects_excess_depth_or_lone_surrogates() {
    // Large top-level array streams directly into the bounded writer without materializing a duplicate tree.
    let mut big_array = String::with_capacity(3_900_000);
    big_array.push('[');
    for i in 0..500_001 {
        if i > 0 {
            big_array.push(',');
        }
        big_array.push_str(&i.to_string());
    }
    big_array.push(']');
    assert!(big_array.len() < MAX_DATA_EXTRACT_BYTES);

    let full_text = extract_structured_data(
        &big_array,
        DataFormat::Json,
        &ExtractOptions {
            scope: ExtractionScope::Full,
            format: OutputFormat::Text,
            ..Default::default()
        },
    );
    assert!(full_text.truncated);
    assert!(full_text.content.len() <= MAX_DATA_OUTPUT_BYTES);
    assert!(
        full_text.content.starts_with("[\n  0,\n  1,\n  2,"),
        "{}",
        &full_text.content[..full_text.content.len().min(64)]
    );

    // Top-level array of objects keeps canonical sorted keys and verbatim numeric tokens.
    let arr_objs = r#"[{"z":1,"a":1.2300},{"b":2.3599e1,"a":-0}]"#;
    let rendered = extract_structured_data(
        arr_objs,
        DataFormat::Json,
        &ExtractOptions {
            scope: ExtractionScope::Full,
            format: OutputFormat::Text,
            ..Default::default()
        },
    );
    assert!(
        rendered.content.find("\"a\": 1.2300") < rendered.content.find("\"z\": 1")
            && rendered.content.contains("\"a\": -0")
            && rendered.content.contains("\"b\": 2.3599e1")
            && serde_json::from_str::<Value>(&rendered.content).is_ok(),
        "{}",
        rendered.content
    );

    // Excess nesting depth (> MAX_RAW_JSON_DEPTH) and lone UTF-16 surrogates fall back cleanly.
    let deep_arr = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let deep_obj = format!("{}1{}", "{\"a\":".repeat(200), "}".repeat(200));
    for bad in [
        deep_arr.as_str(),
        deep_obj.as_str(),
        r#"{"a":"\uD800"}"#,
        r#"["\uD800"]"#,
    ] {
        let doc = extract_structured_data(
            bad,
            DataFormat::Json,
            &ExtractOptions {
                scope: ExtractionScope::Full,
                ..Default::default()
            },
        );
        assert!(
            doc.warning
                .as_deref()
                .is_some_and(|w| w.contains("malformed JSON")),
            "expected malformed fallback for {bad:?}, got: {doc:?}"
        );
    }

    // Full-scope non-OpenAPI JSON with --section drops the OpenAPI probe Value before rendering.
    let sectioned = extract_structured_data(
        r#"{"z":1,"a":1.2300}"#,
        DataFormat::Json,
        &ExtractOptions {
            scope: ExtractionScope::Full,
            sections: vec!["Summary".into()],
            ..Default::default()
        },
    );
    assert!(
        sectioned.warning.is_some(),
        "unmatched section should warn, got: {sectioned:?}"
    );
}

#[test]
fn round10_json_and_ndjson_find_preserves_numeric_spellings_for_substring_queries() {
    let url = ::url::Url::parse("https://api.example.org/ledger").unwrap();
    let payload = r#"{"amount":1.2300,"id":123456789098765432109876543210}"#;

    for (mime, body) in [
        ("application/json", payload.to_string()),
        (
            "application/x-ndjson",
            format!("{payload}\n{{\"amount\":2,\"id\":99}}\n"),
        ),
    ] {
        for (query, expected) in [
            ("2300", 1),
            ("1.2300", 1),
            ("9876543210", 2),
            ("123456789098765432109876543210", 1),
        ] {
            let doc = super::extract_document(
                &body,
                &url,
                Some(mime),
                &ExtractOptions {
                    find: Some(query.into()),
                    ..Default::default()
                },
            )
            .unwrap();
            let fr = doc.find_result.as_ref().unwrap();
            assert_eq!(
                fr.total_matches, expected,
                "mime={mime} query={query:?} expected {expected} match(es):\n{doc:?}"
            );
            assert!(
                !fr.certified_absent,
                "mime={mime} query={query:?} must not be certified_absent"
            );
        }
    }
}

#[test]
fn enriched_outline_surfaces_shapes_and_round_trips_section_handles() {
    let url = ::url::Url::parse("https://api.example.org/data").unwrap();
    let outline_opts = ExtractOptions {
        outline: true,
        ..Default::default()
    };

    // 1. JSON object with scalars, embedded HTML, array of objects, and nested object.
    let obj_body = serde_json::json!({
        "status": "ok",
        "version": 2,
        "notes": "<p>Release <strong>notes</strong></p>",
        "users": [
            {"id": 1, "name": "Ada", "role": "admin"},
            {"id": 2, "name": "Grace", "role": "editor"}
        ],
        "config": {
            "timeout_ms": 5000,
            "limits": {"max": 100, "burst": 20}
        }
    })
    .to_string();
    let obj_outline =
        super::extract_document(&obj_body, &url, Some("application/json"), &outline_opts).unwrap();
    assert!(
        obj_outline
            .content
            .contains("- ## Summary — JSON object, 5 keys (scalars: status, version) (")
            && obj_outline.content.contains(") [#1]"),
        "{}",
        obj_outline.content
    );
    assert!(
        obj_outline.content.contains("- ## notes — string (HTML) (")
            && obj_outline
                .content
                .contains("- ## users — array (2 items; cols: id, name, role) (")
            && obj_outline
                .content
                .contains("- ## config — object (2 keys) (")
            && obj_outline
                .content
                .contains("  - ### limits — object (2 keys) ("),
        "{}",
        obj_outline.content
    );
    // Every printed [#N] handle must select its exact heading via --section.
    for line in obj_outline.content.lines() {
        let selector = line
            .rsplit_once('[')
            .and_then(|(_, rest)| rest.strip_suffix(']'))
            .expect("outline line must end with [#N]");
        let heading_label = line
            .split_once('#')
            .map(|(_, rest)| rest.trim_start_matches('#').trim())
            .and_then(|s| s.split(" — ").next().or_else(|| s.split(" (").next()))
            .unwrap();
        let sec = super::extract_document(
            &obj_body,
            &url,
            Some("application/json"),
            &ExtractOptions {
                sections: vec![selector.to_string()],
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            sec.warning.is_none() && sec.content.contains(heading_label),
            "selector {selector} failed to select {heading_label:?}: {:?}",
            sec
        );
    }

    // 2. Top-level JSON array and single-array envelope.
    let arr_body = serde_json::json!([
        {"id": 1, "sku": "A1", "price": 10},
        {"id": 2, "sku": "B2", "price": 20}
    ])
    .to_string();
    let arr_outline =
        super::extract_document(&arr_body, &url, Some("application/json"), &outline_opts).unwrap();
    assert!(
        arr_outline
            .content
            .contains("- ## Summary — JSON array (2 items) (")
            && arr_outline
                .content
                .contains("- ## Records — 2 items; cols: id, price, sku (")
            && arr_outline.content.contains("[#2]"),
        "{}",
        arr_outline.content
    );
    let arr_records = super::extract_document(
        &arr_body,
        &url,
        Some("application/json"),
        &ExtractOptions {
            sections: vec!["#2".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        arr_records.content.starts_with("## Records") && arr_records.content.contains("A1"),
        "{}",
        arr_records.content
    );

    let env_body = serde_json::json!({
        "total": 2,
        "next_cursor": "abc",
        "items": [
            {"id": 1, "title": "First"},
            {"id": 2, "title": "Second"}
        ]
    })
    .to_string();
    let env_outline =
        super::extract_document(&env_body, &url, Some("application/json"), &outline_opts).unwrap();
    assert!(
        env_outline
            .content
            .contains("JSON object, items (2 items; meta:")
            && env_outline
                .content
                .contains("- ## Records — 2 items; cols: id, title ("),
        "{}",
        env_outline.content
    );

    // 3. NDJSON with object lines + malformed line.
    let ndjson_body = "{\"id\":1,\"host\":\"a\"}\nnot-json\n{\"id\":2,\"host\":\"b\"}\n";
    let ndjson_outline = super::extract_document(
        ndjson_body,
        &url,
        Some("application/x-ndjson"),
        &outline_opts,
    )
    .unwrap();
    assert!(
        ndjson_outline
            .content
            .contains("- ## Summary — NDJSON, 3 lines (1 malformed) (")
            && ndjson_outline
                .content
                .contains("- ## Records — 3 lines; cols: host, id ("),
        "{}",
        ndjson_outline.content
    );

    // 4. Narrow CSV and wide TSV.
    let csv_body = "city,temp_c,humidity\nTokyo,22,60\nOsaka,24,55\n";
    let csv_outline =
        super::extract_document(csv_body, &url, Some("text/csv"), &outline_opts).unwrap();
    assert!(
        csv_outline
            .content
            .contains("- ## Summary — CSV, 2 rows, 3 cols (")
            && csv_outline
                .content
                .contains("- ## Table — 2 rows; cols: city, temp_c, humidity (")
            && csv_outline.content.contains("[#2]"),
        "{}",
        csv_outline.content
    );
    let csv_table = super::extract_document(
        csv_body,
        &url,
        Some("text/csv"),
        &ExtractOptions {
            sections: vec!["#2".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        csv_table.content.starts_with("## Table") && csv_table.content.contains("Tokyo"),
        "{}",
        csv_table.content
    );

    let wide_headers: Vec<String> = (1..=35).map(|i| format!("c{i}")).collect();
    let wide_vals: Vec<String> = (1..=35).map(|i| format!("v{i}")).collect();
    let wide_tsv = format!("{}\n{}\n", wide_headers.join("\t"), wide_vals.join("\t"));
    let tsv_outline = super::extract_document(
        &wide_tsv,
        &url,
        Some("text/tab-separated-values"),
        &outline_opts,
    )
    .unwrap();
    assert!(
        tsv_outline
            .content
            .contains("- ## Summary — TSV, 1 row, 35 cols (")
            && tsv_outline.content.contains("- ## Schema — 35 columns (")
            && tsv_outline
                .content
                .contains("- ## Records — 1 row; cols: c1, c2, c3, c4, c5, c6, c7, c8, … ("),
        "{}",
        tsv_outline.content
    );
}
