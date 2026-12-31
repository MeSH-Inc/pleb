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

pub use crate::surface::DataFormat;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataWarningKind {
    MalformedFallback,
    PartialMalformedSkipped,
    OutputTruncated,
    InputTooLarge,
}

impl DataWarningKind {
    pub fn message(self, format: DataFormat) -> String {
        self.message_for(format.label())
    }
    fn message_for(self, lbl: &str) -> String {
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
struct JsonRenderFlags<'a> {
    expansion: &'a super::dom::ExpansionBudget,
    is_md: bool,
    include_images: bool,
    include_links: bool,
    expand_branches: bool,
}

const BRANCH_COLLAPSE_MAP_KEYS: usize = 16;
const BRANCH_COLLAPSE_ARRAY_ITEMS: usize = 8;

fn approx_json_size_bounded(val: &Value, budget: &mut usize) -> usize {
    if *budget == 0 {
        return 0;
    }
    *budget -= 1;
    match val {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => s.len() + 2,
        Value::Array(arr) => {
            let mut sum = 2usize;
            for item in arr {
                if *budget == 0 {
                    // Extrapolate remaining items linearly from sample.
                    break;
                }
                sum = sum.saturating_add(approx_json_size_bounded(item, budget) + 1);
            }
            sum
        }
        Value::Object(map) => {
            let mut sum = 2usize;
            for (k, v) in map {
                if *budget == 0 {
                    break;
                }
                sum = sum
                    .saturating_add(k.len() + 4)
                    .saturating_add(approx_json_size_bounded(v, budget));
            }
            sum
        }
    }
}

fn format_approx_bytes(bytes: usize, extrapolated: bool) -> String {
    let prefix = if extrapolated { ">=" } else { "~" };
    if bytes >= 1024 * 1024 {
        format!("{prefix}{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{prefix}{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{prefix}{bytes} B")
    }
}

fn is_complex_object_array(arr: &[Value]) -> bool {
    arr.len() > BRANCH_COLLAPSE_ARRAY_ITEMS
        && arr.iter().take(8).all(|item| {
            item.as_object().is_some_and(|m| {
                m.len() > 6
                    || m.values()
                        .any(|v| matches!(v, Value::Object(_) | Value::Array(_)))
            })
        })
}

fn render_embedded_html(fragment: &str, render: JsonRenderFlags<'_>) -> String {
    let parsed = super::dom::ParsedHtml::parse(&format!("<html><body>{fragment}</body></html>"));
    let mut raw = if render.is_md {
        let base =
            ::url::Url::parse(super::url::OFFLINE_NO_BASE_URL).expect("valid offline sentinel URL");
        let md = parsed.into_markdown_fragment(
            ExtractionScope::Clean,
            &base,
            render.include_images,
            render.include_links,
            render.expansion,
        );
        super::markdown::demote_nested_headings(md.trim())
    } else {
        parsed.into_plain_text(ExtractionScope::Clean)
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
        render: JsonRenderFlags<'_>,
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
        render: JsonRenderFlags<'_>,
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
        let sibling_count = nested.len();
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
            let collapse_eligible = distill && !self.track_outline && !render.expand_branches;
            match val {
                Value::Array(arr)
                    if collapse_eligible && sibling_count > 1 && is_complex_object_array(arr) =>
                {
                    self.mark_structural_truncation();
                    let mut budget = 2048usize;
                    let approx = approx_json_size_bounded(val, &mut budget);
                    let weight = format_approx_bytes(approx, budget == 0);
                    let sample_keys: Vec<String> = arr
                        .first()
                        .and_then(Value::as_object)
                        .map(|m| m.keys().take(6).cloned().collect())
                        .unwrap_or_default();
                    let fields_note = if sample_keys.is_empty() {
                        String::new()
                    } else {
                        format!(" — fields: {}", sample_keys.join(", "))
                    };
                    let safe_key = self.escape_cell(key, 128, is_md);
                    self.push_line(&format!(
                        "{}array ({} items, {weight}){fields_note}; inspect section \"{safe_key}\"",
                        if is_md { "- " } else { "" },
                        arr.len()
                    ));
                }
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
                Value::Object(sub) if collapse_eligible && sub.len() > BRANCH_COLLAPSE_MAP_KEYS => {
                    self.mark_structural_truncation();
                    let mut budget = 2048usize;
                    let approx = approx_json_size_bounded(val, &mut budget);
                    let weight = format_approx_bytes(approx, budget == 0);
                    let keys: Vec<&str> = sub.keys().map(String::as_str).collect();
                    let preview = if keys.len() > 5 {
                        format!(
                            "{}, {}, {}, ..., {}, {}",
                            keys[0],
                            keys[1],
                            keys[2],
                            keys[keys.len() - 2],
                            keys[keys.len() - 1]
                        )
                    } else {
                        keys.join(", ")
                    };
                    let safe_key = self.escape_cell(key, 128, is_md);
                    let safe_preview = self.escape_cell(&preview, 200, is_md);
                    self.push_line(&format!(
                        "{}object ({} keys, {weight}) — keys: {safe_preview}; inspect section \"{safe_key}\"",
                        if is_md { "- " } else { "" },
                        sub.len()
                    ));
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

pub(super) fn project_openapi(
    api: super::openapi::Specification<'_>,
    options: &ExtractOptions,
    label: &str,
    input_too_large: bool,
) -> ExtractedDocumentDraft {
    use super::openapi::{Selection, MAX_OPENAPI_OUTPUT_BYTES};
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
    let out_warn = if input_too_large {
        Some(DataWarningKind::InputTooLarge.message_for(label))
    } else if writer.truncated {
        Some(DataWarningKind::OutputTruncated.message_for(label))
    } else {
        None
    };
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
    ExtractedDocumentDraft {
        selection,
        open_api_spans,
        ..document.into()
    }
}

fn project_json(
    body: &str,
    options: &ExtractOptions,
    input_too_large: bool,
) -> ExtractedDocumentDraft {
    let val: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => {
            return render_malformed_fallback(body, DataFormat::Json, options, input_too_large)
                .into()
        }
    };
    if !options.fields.is_empty() {
        return super::fields::project_json_fields(&val, options, input_too_large);
    }
    if let Some(api) = super::openapi::Specification::detect(&val) {
        return project_openapi(api, options, "JSON", input_too_large);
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
    let expansion = super::dom::ExpansionBudget::default();
    let render = JsonRenderFlags {
        expansion: &expansion,
        is_md,
        include_images: options.include_images,
        include_links: options.include_links,
        expand_branches: !options.sections.is_empty() || options.find.is_some(),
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
    let mut draft = finish_projection(
        w,
        DataFormat::Json,
        ProjFlags {
            input_too_large,
            ..Default::default()
        },
        selection,
        options,
    );
    expansion.note_limits(&mut draft.document);
    draft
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
    selection: super::AppliedSelection,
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
    let outline_notes = (options.outline
        && options.format == OutputFormat::Markdown
        && matches!(selection, super::AppliedSelection::None))
    .then_some(w.outline_notes);
    ExtractedDocumentDraft {
        selection,
        outline_notes,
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
    render: JsonRenderFlags<'_>,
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
#[path = "data_tests.rs"]
mod tests;
