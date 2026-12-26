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

    fn fence_lang(self) -> &'static str {
        match self {
            Self::Json | Self::Ndjson => "json",
            Self::Csv => "csv",
            Self::Tsv => "tsv",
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
        match self {
            Self::MalformedFallback => format!(
                "malformed {} payload; returning bounded raw excerpt",
                format.label()
            ),
            Self::PartialMalformedSkipped => format!(
                "some {} records were malformed and skipped",
                format.label()
            ),
            Self::OutputTruncated => format!(
                "{} projection truncated to bounded output limits",
                format.label()
            ),
            Self::InputTooLarge => format!(
                "{} payload exceeded {} byte structured extraction limit; returning bounded projection",
                format.label(),
                MAX_DATA_EXTRACT_BYTES
            ),
        }
    }
}

/// Detect structured data MIME types (called strictly after HTML, PDF, and syndication feed checks).
pub fn detect_data_format(mime: Option<&str>) -> Option<DataFormat> {
    let m = mime?;
    match m {
        "application/json" | "text/json" => Some(DataFormat::Json),
        "application/x-ndjson" | "application/ndjson" | "application/jsonl" => {
            Some(DataFormat::Ndjson)
        }
        "text/csv" => Some(DataFormat::Csv),
        "text/tab-separated-values" => Some(DataFormat::Tsv),
        other if other.starts_with("application/") && other.ends_with("+json") => {
            if other == "application/feed+json" {
                None
            } else {
                Some(DataFormat::Json)
            }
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

    fn record_outline_note(&mut self, offset: usize, note: String) {
        if self.track_outline && !note.is_empty() {
            self.outline_notes.insert(offset, note);
        }
    }

    fn insert_str_shifting_notes(&mut self, pos: usize, text: &str) {
        self.buf.insert_str(pos, text);
        if self.track_outline && !self.outline_notes.is_empty() && !text.is_empty() {
            let delta = text.len();
            let shifted = self
                .outline_notes
                .drain()
                .map(|(k, v)| (if k >= pos { k + delta } else { k }, v))
                .collect();
            self.outline_notes = shifted;
        }
    }

    fn push_noted_heading(&mut self, line: &str, note: Option<String>) {
        let offset = self.buf.len();
        if self.push_line(line) {
            if let Some(note) = note {
                self.record_outline_note(offset, note);
            }
        }
    }

    pub(super) fn mark_truncated(&mut self) {
        self.truncated = true;
        self.omission_count += 1;
    }

    fn mark_structural_truncation(&mut self) {
        self.record_structural_omissions(1);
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
        let section = &self.buf[start..];
        let leading = section.len() - section.trim_start().len();
        let origin = self.buf.len() - self.buf.trim_start().len();
        let start = (start + leading).saturating_sub(origin);
        start..start + section.trim().len()
    }

    pub(super) fn is_full(&self) -> bool {
        self.truncated || self.buf.len() >= self.limit
    }

    fn remaining(&self) -> usize {
        if self.truncated {
            0
        } else {
            self.limit.saturating_sub(self.buf.len())
        }
    }

    /// Check whether the writer is full right before emitting a remaining item;
    /// if so, record structural truncation so exact-budget exhaustion never hides omissions.
    fn check_full_before_item(&mut self) -> bool {
        if self.is_full() {
            self.mark_structural_truncation();
            true
        } else {
            false
        }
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
            true
        } else {
            let cut = floor_char_boundary(s, rem);
            self.buf.push_str(&s[..cut]);
            self.mark_truncated();
            false
        }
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

    pub(super) fn escape_md_cell(&mut self, raw: &str, max_chars: usize) -> String {
        let (cell, trunc) = escape_md_cell(raw, max_chars);
        if trunc {
            self.mark_structural_truncation();
        }
        cell
    }

    fn escape_md_heading(&mut self, raw: &str, max_chars: usize) -> String {
        let (cell, trunc) = escape_md_cell(raw, max_chars);
        if trunc {
            self.mark_structural_truncation();
        }
        let trimmed = cell
            .strip_prefix("\\#")
            .map_or(cell.as_str(), |rest| rest.trim_start_matches('#'))
            .trim();
        if trimmed.is_empty() {
            "field".to_string()
        } else {
            trimmed.to_string()
        }
    }

    pub(super) fn escape_text_cell(&mut self, raw: &str, max_chars: usize) -> String {
        let (cell, trunc) = escape_text_cell(raw, max_chars);
        if trunc {
            self.mark_structural_truncation();
        }
        cell
    }

    fn push_kv(&mut self, is_md: bool, key: &str, val: &str) {
        if is_md {
            self.push_line(&format!("- **{key}**: {val}"));
        } else {
            self.push_line(&format!("{key}: {val}"));
        }
    }

    fn push_note(&mut self, is_md: bool, text: &str) {
        if is_md {
            self.push_line(&format!("_{text}._"));
        } else {
            self.push_line(&format!("[{text}]"));
        }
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
            self.push_line("");
        } else {
            let k = self.escape_text_cell(key, 128);
            self.push_line(&format!("[{k}]"));
        }
    }

    fn push_summary_header_noted(&mut self, is_md: bool, entries: &[String], note: Option<String>) {
        if is_md {
            self.push_noted_heading("## Summary", note);
            self.push_line("");
            for entry in entries {
                self.push_line(&format!("- {entry}"));
            }
        } else {
            self.push_line("[Summary]");
            for entry in entries {
                self.push_line(entry);
            }
        }
    }

    fn escape_cell(&mut self, raw: &str, max_chars: usize, is_md: bool) -> String {
        if is_md {
            self.escape_md_cell(raw, max_chars)
        } else {
            self.escape_text_cell(raw, max_chars)
        }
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

fn escape_md_emphasis_in_cell(s: &str) -> Cow<'_, str> {
    if !s.contains(['*', '_']) {
        return Cow::Borrowed(s);
    }
    let bytes = s.as_bytes();
    let mut out: Option<String> = None;
    let mut last = 0usize;
    let mut saw_star_open = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'*' => {
                let start = i;
                while i < bytes.len() && bytes[i] == b'*' {
                    i += 1;
                }
                let prev = s[..start]
                    .chars()
                    .rev()
                    .find(|&c| !super::is_concealed_unicode(c));
                let next = s[i..].chars().find(|&c| !super::is_concealed_unicode(c));
                let prev_ws = prev.is_none_or(char::is_whitespace);
                let next_ws = next.is_none_or(char::is_whitespace);
                let prev_punct = prev.is_some_and(super::focus::is_md_emphasis_punct);
                let next_punct = next.is_some_and(super::focus::is_md_emphasis_punct);
                let left_flanking = !next_ws && (!next_punct || prev_ws || prev_punct);
                let right_flanking = !prev_ws && (!prev_punct || next_ws || next_punct);
                if left_flanking {
                    saw_star_open = true;
                }
                if left_flanking || (right_flanking && saw_star_open) {
                    let buf = out.get_or_insert_with(|| String::with_capacity(s.len() + 4));
                    buf.push_str(&s[last..start]);
                    for _ in start..i {
                        buf.push_str("\\*");
                    }
                    last = i;
                }
            }
            b'_' => {
                let start = i;
                let prev = s[..start]
                    .chars()
                    .rev()
                    .find(|&c| !super::is_concealed_unicode(c));
                let next = s[start + 1..]
                    .chars()
                    .find(|&c| !super::is_concealed_unicode(c));
                i += 1;
                if !(prev.is_some_and(char::is_alphanumeric)
                    && next.is_some_and(char::is_alphanumeric))
                {
                    let buf = out.get_or_insert_with(|| String::with_capacity(s.len() + 4));
                    buf.push_str(&s[last..start]);
                    buf.push_str("\\_");
                    last = i;
                }
            }
            _ => {
                // `b'*'` and `b'_'` are ASCII and never occur inside multi-byte UTF-8 sequences.
                i += 1;
            }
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
    let mut count = 0usize;
    let mut last_space = false;
    let mut truncated = false;
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if count >= max_chars {
            if !ch.is_whitespace() || chars.any(|c| !c.is_whitespace()) {
                cleaned.push('…');
                truncated = true;
            }
            break;
        }
        let is_ws_ctrl = matches!(ch, '\n' | '\r' | '\t') || ch.is_control();
        if is_ws_ctrl || (is_md && ch == ' ') {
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
    cleaned.truncate(cleaned.trim_end().len());
    let lead = cleaned.len() - cleaned.trim_start().len();
    if lead > 0 {
        cleaned.drain(..lead);
    }
    if !is_md {
        return (cleaned, truncated);
    }
    let escaped_html = escape_html_tags_in_md_cell(&cleaned);
    let escaped_links = super::escape_md_link_brackets(escaped_html.as_ref());
    let escaped_emph = escape_md_emphasis_in_cell(escaped_links.as_ref());
    let mut result = match escaped_emph {
        Cow::Owned(s) => s,
        Cow::Borrowed(_) => match escaped_links {
            Cow::Owned(s) => s,
            Cow::Borrowed(_) => match escaped_html {
                Cow::Owned(s) => s,
                Cow::Borrowed(_) => cleaned,
            },
        },
    };
    if let Some((first_vis, first_ch)) = result
        .char_indices()
        .find(|&(_, c)| !super::is_concealed_unicode(c))
    {
        let is_ref_def = first_ch == '[' && {
            let tail = &result[first_vis..];
            let candidate: Cow<'_, str> = if tail.chars().any(super::is_concealed_unicode) {
                Cow::Owned(
                    tail.chars()
                        .filter(|&c| !super::is_concealed_unicode(c))
                        .collect(),
                )
            } else {
                Cow::Borrowed(tail)
            };
            super::cmark::is_non_bare_ref_def(candidate.as_ref())
        };
        if first_ch == '#' || is_ref_def {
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
    for ch in raw.chars() {
        let escaped: &str = match ch {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            _ => {
                let mut tmp = [0u8; 4];
                let s = ch.encode_utf8(&mut tmp);
                if out.len().saturating_add(s.len()) > budget {
                    return (out, true);
                }
                out.push_str(s);
                continue;
            }
        };
        if out.len().saturating_add(escaped.len()) > budget {
            return (out, true);
        }
        out.push_str(escaped);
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
        let Some(first) = seq.next_element::<&'de serde_json::value::RawValue>()? else {
            return self.w.write_all(b"[]").map_err(A::Error::custom);
        };
        self.w.write_all(b"[\n").map_err(A::Error::custom)?;
        let mut next = Some(first);
        let mut idx = 0usize;
        while let Some(elem) = next {
            if idx > 0 {
                self.w.write_all(b",\n").map_err(A::Error::custom)?;
            }
            write_json_indent(self.w, self.depth + 1).map_err(A::Error::custom)?;
            pretty_raw_json(elem.get(), self.w, self.depth + 1, self.budget)
                .map_err(A::Error::custom)?;
            idx += 1;
            next = seq.next_element::<&'de serde_json::value::RawValue>()?;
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
                return w.write_all(b"{}").map_err(serde_json::Error::io);
            }
            w.write_all(b"{\n").map_err(serde_json::Error::io)?;
            for (idx, (k, v)) in map.iter().enumerate() {
                if idx > 0 {
                    w.write_all(b",\n").map_err(serde_json::Error::io)?;
                }
                write_json_indent(w, depth + 1).map_err(serde_json::Error::io)?;
                w.write_all(serde_json::to_string(k)?.as_bytes())
                    .map_err(serde_json::Error::io)?;
                w.write_all(b": ").map_err(serde_json::Error::io)?;
                pretty_raw_json(v.get(), w, depth + 1, budget)?;
            }
            w.write_all(b"\n").map_err(serde_json::Error::io)?;
            write_json_indent(w, depth).map_err(serde_json::Error::io)?;
            w.write_all(b"}").map_err(serde_json::Error::io)
        }
        Some(b'"') if s.as_bytes().contains(&b'\\') => {
            let decoded: String = serde_json::from_str(s)?;
            w.write_all(serde_json::to_string(&decoded)?.as_bytes())
                .map_err(serde_json::Error::io)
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
            w.write_all(s.as_bytes()).map_err(serde_json::Error::io)
        }
        _ => w.write_all(s.as_bytes()).map_err(serde_json::Error::io),
    }
}

struct DepthCheckSeed(usize);

impl<'de> serde::de::DeserializeSeed<'de> for DepthCheckSeed {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<(), D::Error> {
        de.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for DepthCheckSeed {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a valid JSON value within nesting depth limit")
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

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

fn pretty_json_bounded(raw: &str, max_bytes: usize) -> Option<(String, bool)> {
    let mut w = BoundedIoWriter::new(max_bytes);
    let mut budget = raw.len().saturating_mul(16).max(65_536);
    if pretty_raw_json(raw, &mut w, 0, &mut budget).is_err() && !w.truncated {
        return None;
    }
    let mut bytes = w.buf;
    // Trim any incomplete trailing UTF-8 sequence created at the byte boundary.
    while !bytes.is_empty() && std::str::from_utf8(&bytes).is_err() {
        bytes.pop();
    }
    let text = String::from_utf8(bytes).unwrap_or_default();
    Some((text, w.truncated))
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

fn is_lossy_scalar_summary(val: &Value) -> bool {
    match val {
        Value::Array(arr) => !arr.is_empty() && !is_short_scalar_array(arr),
        Value::Object(map) => !map.is_empty(),
        _ => false,
    }
}

fn json_value_type_name(val: &Value) -> &'static str {
    match val {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn render_fenced_block(content: &str, lang: &str, limit: usize) -> (String, bool) {
    let trimmed = content.trim_end_matches('\n');
    let fence = compute_fence_delimiter(trimmed);
    let overhead = fence.len() * 2 + lang.len() + 2;
    let body_budget = limit.saturating_sub(overhead);
    let (slice, truncated) = if trimmed.len() > body_budget {
        let cut = floor_char_boundary(trimmed, body_budget);
        (&trimmed[..cut], true)
    } else {
        (trimmed, false)
    };
    let final_fence = compute_fence_delimiter(slice);
    (
        format!("{final_fence}{lang}\n{slice}\n{final_fence}"),
        truncated,
    )
}

fn render_malformed_fallback(
    body: &str,
    format: DataFormat,
    options: &ExtractOptions,
    prior_warning: Option<DataWarningKind>,
) -> ExtractedDocument {
    let warning_kind = prior_warning.unwrap_or(DataWarningKind::MalformedFallback);
    let excerpt_len = body.len().min(MAX_FALLBACK_EXCERPT_BYTES);
    let cut = floor_char_boundary(body, excerpt_len);
    let excerpt = &body[..cut];
    let truncated = cut < body.len();

    let content = match options.format {
        OutputFormat::Html => {
            let budget = MAX_DATA_OUTPUT_BYTES.saturating_sub("<pre><code></code></pre>".len());
            let (escaped, _) = escape_html_bounded(excerpt, budget);
            format!("<pre><code>{escaped}</code></pre>")
        }
        OutputFormat::Text => excerpt.to_string(),
        OutputFormat::Markdown => {
            let (fenced, _) =
                render_fenced_block(excerpt, format.fence_lang(), MAX_DATA_OUTPUT_BYTES);
            format!(
                "## Summary\n\n- Format: {} (malformed; raw excerpt)\n- Input bytes: {}\n\n{}",
                format.label(),
                body.len(),
                fenced
            )
        }
    };

    let mut doc = ExtractedDocument::plain(None, content, truncated)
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
    if input_too_large {
        Some(DataWarningKind::InputTooLarge.message(format))
    } else if partial_malformed {
        Some(DataWarningKind::PartialMalformedSkipped.message(format))
    } else if output_truncated {
        Some(DataWarningKind::OutputTruncated.message(format))
    } else {
        None
    }
}

fn render_full_mode(
    body: &str,
    format: DataFormat,
    options: &ExtractOptions,
    input_too_large: bool,
) -> ExtractedDocument {
    let pretty_buf: String;
    let mut pretty_truncated = false;
    let source = match format {
        DataFormat::Json => {
            let rendered = serde_json::from_str::<serde::de::IgnoredAny>(body)
                .ok()
                .and_then(|_| pretty_json_bounded(body, MAX_DATA_OUTPUT_BYTES));
            if let Some((rendered, trunc)) = rendered {
                pretty_buf = rendered;
                pretty_truncated = trunc;
                pretty_buf.as_str()
            } else {
                return render_malformed_fallback(
                    body,
                    format,
                    options,
                    input_too_large.then_some(DataWarningKind::InputTooLarge),
                );
            }
        }
        DataFormat::Ndjson | DataFormat::Csv | DataFormat::Tsv => body,
    };

    let (content, mut truncated) = match options.format {
        OutputFormat::Html => {
            let overhead = "<pre><code></code></pre>".len();
            let budget = MAX_DATA_OUTPUT_BYTES.saturating_sub(overhead);
            let (escaped, html_trunc) = escape_html_bounded(source, budget);
            (format!("<pre><code>{escaped}</code></pre>"), html_trunc)
        }
        OutputFormat::Text => {
            if source.len() > MAX_DATA_OUTPUT_BYTES {
                let cut = floor_char_boundary(source, MAX_DATA_OUTPUT_BYTES);
                (source[..cut].to_string(), true)
            } else {
                (source.to_string(), false)
            }
        }
        OutputFormat::Markdown => {
            render_fenced_block(source, format.fence_lang(), MAX_DATA_OUTPUT_BYTES)
        }
    };

    truncated |= pretty_truncated || input_too_large;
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

fn write_table(
    w: &mut BoundedWriter,
    headers: &[String],
    rows: &[Vec<String>],
    total_rows: usize,
    is_md: bool,
) {
    if headers.is_empty() || w.check_full_before_item() {
        return;
    }
    let header_cells: Vec<String> = headers
        .iter()
        .map(|h| w.escape_cell(h, MAX_DATA_CELL_CHARS, is_md))
        .collect();
    if is_md {
        let sep_cells: Vec<&str> = vec!["---"; headers.len()];
        w.push_line(&format!("| {} |", header_cells.join(" | ")));
        w.push_line(&format!("| {} |", sep_cells.join(" | ")));
    } else {
        w.push_line(&header_cells.join("\t"));
    }
    for row in rows.iter().take(MAX_DATA_TABLE_ROWS) {
        if w.check_full_before_item() {
            break;
        }
        let mut cells = Vec::with_capacity(headers.len());
        for idx in 0..headers.len() {
            let raw = row.get(idx).map(String::as_str).unwrap_or("");
            cells.push(w.escape_cell(raw, MAX_DATA_CELL_CHARS, is_md));
        }
        if is_md {
            w.push_line(&format!("| {} |", cells.join(" | ")));
        } else {
            w.push_line(&cells.join("\t"));
        }
    }
    if total_rows > MAX_DATA_TABLE_ROWS && !w.is_full() {
        if is_md {
            w.push_line("");
        }
        w.push_note(
            is_md,
            &format!("Showing {MAX_DATA_TABLE_ROWS} of {total_rows} rows"),
        );
    }
}

fn write_record_heading(w: &mut BoundedWriter, idx: usize, hashes: Option<&str>) {
    if let Some(hashes) = hashes {
        w.push_line(&format!("{hashes} Record {}", idx + 1));
        w.push_line("");
    } else {
        w.push_line(&format!("[Record {}]", idx + 1));
    }
}

fn write_records_overflow_note(w: &mut BoundedWriter, total_rows: usize, is_md: bool) {
    if total_rows > MAX_DATA_TABLE_ROWS && !w.is_full() {
        w.push_note(
            is_md,
            &format!("Showing {MAX_DATA_TABLE_ROWS} of {total_rows} records"),
        );
    }
}

fn write_vertical_record_iter<'a, I, P>(
    w: &mut BoundedWriter,
    records: I,
    total_rows: usize,
    heading_level: usize,
    is_md: bool,
) where
    I: IntoIterator<Item = P>,
    P: IntoIterator<Item = (Cow<'a, str>, Cow<'a, str>)>,
{
    let hashes = is_md.then(|| "#".repeat(heading_level.clamp(2, 6)));
    for (idx, pairs) in records.into_iter().take(MAX_DATA_TABLE_ROWS).enumerate() {
        if w.check_full_before_item() {
            break;
        }
        write_record_heading(w, idx, hashes.as_deref());
        for (k, v) in pairs.into_iter().take(MAX_DATA_TOP_KEYS) {
            if w.check_full_before_item() {
                break;
            }
            let ek = w.escape_cell(&k, MAX_DATA_CELL_CHARS, is_md);
            let ev = w.escape_cell(&v, MAX_DATA_CELL_CHARS, is_md);
            w.push_kv(is_md, &ek, &ev);
        }
        w.push_line("");
    }
    write_records_overflow_note(w, total_rows, is_md);
}

fn write_json_array(
    w: &mut BoundedWriter,
    arr: &[Value],
    is_md: bool,
    heading_level: usize,
    depth: usize,
) {
    let obj_refs: Vec<&serde_json::Map<String, Value>> =
        arr.iter().filter_map(Value::as_object).collect();
    write_json_array_with_objs(w, arr, &obj_refs, is_md, heading_level, depth);
}

fn write_json_object_rows(
    w: &mut BoundedWriter,
    obj_refs: &[&serde_json::Map<String, Value>],
    precomputed_cols: Option<(Vec<String>, bool)>,
    is_md: bool,
    heading_level: usize,
) {
    let (cols, wide) = precomputed_cols.unwrap_or_else(|| collect_object_columns(obj_refs));
    if !cols.is_empty() && !wide {
        let mut lossy = false;
        let rows: Vec<Vec<String>> = obj_refs
            .iter()
            .take(MAX_DATA_TABLE_ROWS)
            .map(|m| {
                cols.iter()
                    .map(|c| {
                        m.get(c)
                            .map(|v| {
                                if is_lossy_scalar_summary(v) {
                                    lossy = true;
                                }
                                scalar_summary(v)
                            })
                            .unwrap_or_default()
                    })
                    .collect()
            })
            .collect();
        if obj_refs.len() > MAX_DATA_TABLE_ROWS || lossy {
            w.mark_structural_truncation();
        }
        write_table(w, &cols, &rows, obj_refs.len(), is_md);
        return;
    }
    let records = obj_refs.iter().take(MAX_DATA_TABLE_ROWS).map(|m| {
        m.iter()
            .take(MAX_DATA_TOP_KEYS)
            .map(|(k, v)| (Cow::Borrowed(k.as_str()), scalar_summary_cow(v)))
    });
    if obj_refs.len() > MAX_DATA_TABLE_ROWS
        || obj_refs.iter().take(MAX_DATA_TABLE_ROWS).any(|m| {
            m.len() > MAX_DATA_TOP_KEYS
                || m.values()
                    .take(MAX_DATA_TOP_KEYS)
                    .any(is_lossy_scalar_summary)
        })
    {
        w.mark_structural_truncation();
    }
    write_vertical_record_iter(w, records, obj_refs.len(), heading_level, is_md);
}

fn write_json_array_with_objs(
    w: &mut BoundedWriter,
    arr: &[Value],
    obj_refs: &[&serde_json::Map<String, Value>],
    is_md: bool,
    heading_level: usize,
    depth: usize,
) {
    if arr.is_empty() {
        w.push_line(if is_md { "_Empty array._" } else { "(empty)" });
        return;
    }
    if depth >= MAX_DATA_NESTING_DEPTH {
        w.mark_structural_truncation();
        w.push_line(&format!(
            "{}[{} items; max nesting depth reached]{}",
            if is_md { "_" } else { "" },
            arr.len(),
            if is_md { "_" } else { "" }
        ));
        return;
    }
    if !obj_refs.is_empty() && obj_refs.len() == arr.len() {
        write_json_object_rows(w, obj_refs, None, is_md, heading_level);
        return;
    }

    for (idx, item) in arr.iter().take(MAX_DATA_TABLE_ROWS).enumerate() {
        if w.check_full_before_item() {
            break;
        }
        if is_lossy_scalar_summary(item) {
            w.mark_structural_truncation();
        }
        let summary = scalar_summary(item);
        if is_md {
            let cell = w.escape_md_cell(&summary, MAX_DATA_CELL_CHARS);
            w.push_line(&format!("- {cell}"));
        } else {
            let cell = w.escape_text_cell(&summary, MAX_DATA_CELL_CHARS);
            w.push_line(&format!("{}. {cell}", idx + 1));
        }
    }
    if arr.len() > MAX_DATA_TABLE_ROWS {
        w.mark_structural_truncation();
        if !w.is_full() {
            if is_md {
                w.push_line("");
            }
            w.push_note(
                is_md,
                &format!("Showing {MAX_DATA_TABLE_ROWS} of {} items", arr.len()),
            );
        }
    }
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

fn is_date_key(key: &str) -> bool {
    const EXACT: &[&str] = &[
        "created",
        "date",
        "datetime",
        "deleted",
        "edited",
        "epoch",
        "exp",
        "expires",
        "expiry",
        "iat",
        "issued",
        "modified",
        "nbf",
        "published",
        "time",
        "timestamp",
        "ts",
        "updated",
        "utc",
    ];
    const EXCLUDED_TAIL: &[&str] = &[
        "count", "duration", "id", "ids", "index", "limit", "offset", "size", "timeout", "ttl",
    ];
    const TOKENS: &[&str] = &[
        "created",
        "date",
        "datetime",
        "epoch",
        "expires",
        "expiry",
        "modified",
        "published",
        "time",
        "timestamp",
        "updated",
    ];
    let leaf = key
        .rsplit("->")
        .next()
        .unwrap_or(key)
        .rsplit('.')
        .next()
        .unwrap_or(key);
    if EXACT
        .binary_search(&leaf.to_ascii_lowercase().as_str())
        .is_ok()
    {
        return true;
    }
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for ch in leaf.chars() {
        if matches!(ch, '_' | '-' | ' ') {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
        } else if ch.is_ascii_uppercase() && prev_lower {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            cur.push(ch.to_ascii_lowercase());
            prev_lower = false;
        } else {
            cur.push(ch.to_ascii_lowercase());
            prev_lower = ch.is_ascii_lowercase();
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    if tokens
        .last()
        .is_some_and(|t| EXCLUDED_TAIL.binary_search(&t.as_str()).is_ok())
    {
        return false;
    }
    if tokens
        .iter()
        .any(|t| TOKENS.binary_search(&t.as_str()).is_ok())
    {
        return true;
    }
    tokens.len() >= 2 && matches!(tokens.last().map(String::as_str), Some("at" | "ts"))
}

fn format_epoch_annotation(raw: i64) -> Option<String> {
    let secs = if (1_000_000_000..=4_000_000_000).contains(&raw) {
        raw
    } else if (1_000_000_000_000..=4_000_000_000_000).contains(&raw) {
        raw / 1_000
    } else {
        return None;
    };
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let (year, month, day) = crate::calendar::civil_from_days(days);
    Some(format!(
        "{raw} ({year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC)"
    ))
}

fn format_json_scalar_with_date(is_date: bool, val: &Value) -> String {
    if is_date {
        if let Some(annotated) = val.as_i64().and_then(format_epoch_annotation) {
            return annotated;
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

fn lower_ascii_bytes<'a, const N: usize>(s: &str, buf: &'a mut [u8; N]) -> Option<&'a [u8]> {
    let len = s.len();
    if len == 0 || len > N {
        return None;
    }
    for (dst, &src) in buf.iter_mut().zip(s.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    Some(&buf[..len])
}

fn is_known_html_bool_attr(name: &str) -> bool {
    const BOOL_ATTRS: &[&[u8]] = &[
        b"async",
        b"checked",
        b"controls",
        b"defer",
        b"disabled",
        b"download",
        b"hidden",
        b"inert",
        b"ismap",
        b"itemscope",
        b"loop",
        b"multiple",
        b"muted",
        b"noshade",
        b"nowrap",
        b"open",
        b"playsinline",
        b"readonly",
        b"required",
        b"reversed",
        b"selected",
    ];
    if name.len() >= 5
        && (name.as_bytes()[..5].eq_ignore_ascii_case(b"data-")
            || name.as_bytes()[..5].eq_ignore_ascii_case(b"aria-"))
    {
        return true;
    }
    let mut buf = [0u8; 11];
    lower_ascii_bytes(name, &mut buf).is_some_and(|lower| BOOL_ATTRS.binary_search(&lower).is_ok())
}

fn parse_html_tag_at(s: &str, lt: usize) -> Option<ParsedHtmlTag<'_>> {
    let bytes = s.as_bytes();
    if bytes.get(lt) != Some(&b'<') {
        return None;
    }
    let preceded_by_ident = lt > 0 && {
        let b = bytes[lt - 1];
        b.is_ascii_alphanumeric() || matches!(b, b'_' | b':')
    };
    let mut i = lt + 1;
    if bytes.get(i) == Some(&b'/') {
        i += 1;
        let name_start = i;
        if !bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
            return None;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
            i += 1;
        }
        let name = &s[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'>') {
            return None;
        }
        return Some(ParsedHtmlTag {
            end: i,
            name,
            is_closing: true,
            is_self_closing: false,
            has_attrs: false,
            has_src_attr: false,
            preceded_by_ident,
        });
    }

    let name_start = i;
    if !bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    i += 1;
    while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
        i += 1;
    }
    let name = &s[name_start..i];
    let mut has_attrs = false;
    let mut has_src_attr = false;
    let mut is_self_closing = false;

    loop {
        let ws_start = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let had_ws = i > ws_start;
        match bytes.get(i).copied() {
            Some(b'>') => break,
            Some(b'/') => {
                if bytes.get(i + 1) == Some(&b'>') {
                    i += 1;
                    is_self_closing = true;
                    break;
                }
                return None;
            }
            None => return None,
            Some(b) => {
                if !had_ws || !(b.is_ascii_alphabetic() || matches!(b, b'_' | b':')) {
                    return None;
                }
                let attr_start = i;
                i += 1;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric()
                        || matches!(bytes[i], b'_' | b'.' | b':' | b'-'))
                {
                    i += 1;
                }
                let attr_name = &s[attr_start..i];
                let attr_end = i;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if bytes.get(i) == Some(&b'=') {
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    match bytes.get(i).copied() {
                        Some(q @ (b'"' | b'\'')) => {
                            i += 1;
                            while i < bytes.len() && bytes[i] != q {
                                i += 1;
                            }
                            if bytes.get(i) != Some(&q) {
                                return None;
                            }
                            i += 1;
                        }
                        Some(v)
                            if !matches!(
                                v,
                                b' ' | b'\t'
                                    | b'\n'
                                    | b'\r'
                                    | b'"'
                                    | b'\''
                                    | b'='
                                    | b'<'
                                    | b'>'
                                    | b'`'
                            ) =>
                        {
                            while i < bytes.len()
                                && !matches!(
                                    bytes[i],
                                    b' ' | b'\t'
                                        | b'\n'
                                        | b'\r'
                                        | b'"'
                                        | b'\''
                                        | b'='
                                        | b'<'
                                        | b'>'
                                        | b'`'
                                )
                            {
                                i += 1;
                            }
                        }
                        _ => return None,
                    }
                    has_attrs = true;
                    if attr_name.eq_ignore_ascii_case("src") {
                        has_src_attr = true;
                    }
                } else {
                    i = attr_end;
                    let valid_bool_end = match bytes.get(i).copied() {
                        Some(b'>') => true,
                        Some(b'/') => bytes.get(i + 1) == Some(&b'>'),
                        Some(c) if c.is_ascii_whitespace() => true,
                        _ => false,
                    };
                    if !valid_bool_end || !is_known_html_bool_attr(attr_name) {
                        return None;
                    }
                    has_attrs = true;
                }
            }
        }
    }

    Some(ParsedHtmlTag {
        end: i,
        name,
        is_closing: false,
        is_self_closing,
        has_attrs,
        has_src_attr,
        preceded_by_ident,
    })
}

fn is_embedded_html_tag(name: &str) -> bool {
    let mut buf = [0u8; 10];
    lower_ascii_bytes(name, &mut buf).is_some_and(is_embedded_html_tag_lower)
}

fn is_embedded_html_tag_lower(lower: &[u8]) -> bool {
    const TAGS: &[&[u8]] = &[
        b"a",
        b"b",
        b"blockquote",
        b"br",
        b"code",
        b"dd",
        b"div",
        b"dl",
        b"dt",
        b"em",
        b"h1",
        b"h2",
        b"h3",
        b"h4",
        b"h5",
        b"h6",
        b"hr",
        b"i",
        b"img",
        b"li",
        b"ol",
        b"p",
        b"pre",
        b"span",
        b"strong",
        b"table",
        b"td",
        b"th",
        b"tr",
        b"ul",
    ];
    TAGS.binary_search(&lower).is_ok()
}

fn is_gfm_html_tag(name: &str) -> bool {
    const EXTRA_TAGS: &[&[u8]] = &[
        b"abbr",
        b"article",
        b"aside",
        b"audio",
        b"base",
        b"body",
        b"button",
        b"canvas",
        b"caption",
        b"center",
        b"cite",
        b"col",
        b"colgroup",
        b"del",
        b"details",
        b"dialog",
        b"embed",
        b"fieldset",
        b"figcaption",
        b"figure",
        b"font",
        b"footer",
        b"form",
        b"head",
        b"header",
        b"html",
        b"iframe",
        b"input",
        b"ins",
        b"kbd",
        b"label",
        b"legend",
        b"link",
        b"main",
        b"mark",
        b"marquee",
        b"math",
        b"meta",
        b"nav",
        b"noscript",
        b"object",
        b"option",
        b"q",
        b"s",
        b"samp",
        b"script",
        b"section",
        b"select",
        b"small",
        b"source",
        b"style",
        b"sub",
        b"summary",
        b"sup",
        b"svg",
        b"tbody",
        b"template",
        b"textarea",
        b"tfoot",
        b"thead",
        b"title",
        b"u",
        b"var",
        b"video",
    ];
    let mut buf = [0u8; 10];
    let Some(lower) = lower_ascii_bytes(name, &mut buf) else {
        return false;
    };
    is_embedded_html_tag_lower(lower) || EXTRA_TAGS.binary_search(&lower).is_ok()
}

enum HtmlToken<'a> {
    Comment {
        start: usize,
        end: usize,
    },
    Tag {
        start: usize,
        tag: ParsedHtmlTag<'a>,
    },
}

fn scan_html_tokens(
    s: &str,
    include_comments: bool,
) -> (Vec<HtmlToken<'_>>, HashMap<unicase::Ascii<&'_ str>, usize>) {
    let mut tokens = Vec::new();
    let mut closing_positions: HashMap<unicase::Ascii<&str>, usize> = HashMap::new();
    let mut comment_close_missing = false;
    let mut i = 0;
    while let Some(rel) = s[i..].find('<') {
        let lt = i + rel;
        if include_comments && s[lt..].starts_with("<!--") {
            let end = if comment_close_missing {
                lt + 3
            } else {
                match s[lt + 4..].find("-->") {
                    Some(off) => lt + 4 + off + 2,
                    None => {
                        comment_close_missing = true;
                        lt + 3
                    }
                }
            };
            tokens.push(HtmlToken::Comment { start: lt, end });
            i = end + 1;
            continue;
        }
        if let Some(tag) = parse_html_tag_at(s, lt) {
            if is_gfm_html_tag(tag.name) {
                let next = tag.end + 1;
                if tag.is_closing {
                    closing_positions.insert(unicase::Ascii::new(tag.name), lt);
                }
                tokens.push(HtmlToken::Tag { start: lt, tag });
                i = next;
            } else {
                i = lt + 1;
            }
        } else {
            i = lt + 1;
        }
    }
    (tokens, closing_positions)
}

fn escape_html_tags_in_md_cell(s: &str) -> Cow<'_, str> {
    if !s.contains('<') {
        return Cow::Borrowed(s);
    }
    let (stripped, byte_map) = if s.chars().any(super::is_concealed_unicode) {
        let mut clean = String::with_capacity(s.len());
        let mut map = Vec::with_capacity(s.len());
        for (orig_idx, ch) in s.char_indices() {
            if !super::is_concealed_unicode(ch) {
                clean.push(ch);
                for off in 0..ch.len_utf8() {
                    map.push(orig_idx + off);
                }
            }
        }
        (Some(clean), Some(map))
    } else {
        (None, None)
    };
    let scan_src = stripped.as_deref().unwrap_or(s);
    let (tokens, closing_positions) = scan_html_tokens(scan_src, true);

    let mut escape_spans: Vec<(usize, usize)> = Vec::new();
    for token in tokens {
        match token {
            HtmlToken::Comment { start, end } => escape_spans.push((start, end)),
            HtmlToken::Tag { start, tag } => {
                let is_void_br_hr = (tag.name.eq_ignore_ascii_case("br")
                    || tag.name.eq_ignore_ascii_case("hr"))
                    && (tag.is_self_closing
                        || !tag.preceded_by_ident
                        || tag.name.bytes().all(|b| b.is_ascii_lowercase()));
                let has_matching_close = closing_positions
                    .get(&unicase::Ascii::new(tag.name))
                    .is_some_and(|&close_pos| close_pos > tag.end);
                let should_escape = if tag.is_closing {
                    true
                } else if tag.name.len() == 1 {
                    tag.has_attrs || tag.is_self_closing || has_matching_close
                } else {
                    tag.has_attrs
                        || tag.is_self_closing
                        || has_matching_close
                        || is_void_br_hr
                        || (!tag.preceded_by_ident
                            && tag.name.bytes().all(|b| b.is_ascii_lowercase()))
                };
                if should_escape {
                    escape_spans.push((start, tag.end));
                }
            }
        }
    }

    if escape_spans.is_empty() {
        return Cow::Borrowed(s);
    }

    let mut out = String::with_capacity(s.len() + escape_spans.len() * 6);
    let mut cursor = 0;
    for (start, end) in escape_spans {
        let (start, end) = match byte_map.as_deref() {
            Some(map) => (map[start], map[end]),
            None => (start, end),
        };
        if start < cursor {
            continue;
        }
        out.push_str(&s[cursor..start]);
        let span_end = (end + 1).min(s.len());
        for ch in s[start..span_end].chars() {
            match ch {
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                c => out.push(c),
            }
        }
        cursor = span_end;
    }
    out.push_str(&s[cursor..]);
    Cow::Owned(out)
}

fn looks_like_embedded_html(s: &str) -> bool {
    if s.len() > MAX_EMBEDDED_HTML_BYTES || !s.contains('<') || !s.contains('>') {
        return false;
    }
    let (tokens, closing_positions) = scan_html_tokens(s, false);
    let mut structural_count = 0usize;
    let mut anchored_lower_p_count = 0usize;

    for token in tokens {
        let HtmlToken::Tag { tag, .. } = token else {
            continue;
        };
        if tag.is_closing || !is_embedded_html_tag(tag.name) {
            continue;
        }
        if closing_positions
            .get(&unicase::Ascii::new(tag.name))
            .is_some_and(|&pos| pos > tag.end)
        {
            return true;
        }
        // Unambiguous void HTML tags (`<br>`, `<br/>`, `<hr>`, `<img src=...>`).
        if tag.name.eq_ignore_ascii_case("br") || tag.name.eq_ignore_ascii_case("hr") {
            let is_lower = tag.name.bytes().all(|b| b.is_ascii_lowercase());
            if tag.is_self_closing || !tag.preceded_by_ident || is_lower {
                return true;
            }
        }
        if tag.name.eq_ignore_ascii_case("img") && tag.has_src_attr {
            return true;
        }
        // Count unambiguous structural / multi-letter open tags (never bare single-letter
        // inline tokens like `Vec<B> and Option<I>` or `fn get<a>(x: a)`).
        if tag.name.len() >= 2 {
            if tag.has_attrs || !tag.preceded_by_ident {
                structural_count += 1;
            }
        } else if tag.name.eq_ignore_ascii_case("p") {
            let is_lower = tag.name.bytes().all(|b| b.is_ascii_lowercase());
            if tag.has_attrs || (!tag.preceded_by_ident && is_lower) {
                structural_count += 1;
            } else if is_lower {
                anchored_lower_p_count += 1;
            }
        }
    }

    structural_count >= 2
        || (structural_count >= 1 && structural_count + anchored_lower_p_count >= 2)
}

#[derive(Clone, Copy)]
struct JsonRenderFlags {
    is_md: bool,
    include_images: bool,
    include_links: bool,
}

fn render_embedded_html(fragment: &str, render: JsonRenderFlags) -> String {
    let wrapped = format!("<html><body>{fragment}</body></html>");
    let parsed = super::dom::ParsedHtml::parse(&wrapped);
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
            .to_string()
    };
    super::strip_terminal_escapes_and_controls(&mut raw);
    raw
}

fn is_small_metadata_object(val: &Value) -> bool {
    let Value::Object(sub) = val else {
        return false;
    };
    if sub.len() > 16 {
        return false;
    }
    sub.values().all(|v| {
        is_scalar(v)
            || matches!(v, Value::Array(a) if a.len() <= 8 && a.iter().all(is_scalar))
            || matches!(v, Value::Object(inner) if inner.len() <= 8 && inner.values().all(is_scalar))
    })
}

fn detect_single_array_envelope<'a>(
    map: &'a serde_json::Map<String, Value>,
) -> Option<(&'a str, &'a [Value])> {
    if map.keys().any(|k| {
        PRIMARY_TITLE_KEYS
            .iter()
            .any(|title_key| k.eq_ignore_ascii_case(title_key))
    }) {
        return None;
    }
    let mut candidate: Option<(&'a str, &'a [Value])> = None;
    for (k, v) in map {
        if let Value::Array(arr) = v {
            if !arr.is_empty() && arr.iter().all(Value::is_object) {
                if candidate.is_some() {
                    return None;
                }
                candidate = Some((k.as_str(), arr.as_slice()));
            } else {
                // Any non-container array (e.g. `included: []`, `errors: []`) prevents unwrap.
                return None;
            }
        } else if !is_scalar(v) && !is_small_metadata_object(v) {
            return None;
        }
    }
    let (key, arr) = candidate?;
    ENVELOPE_CONTAINER_KEYS
        .iter()
        .any(|c| key.eq_ignore_ascii_case(c))
        .then_some((key, arr))
}

fn write_envelope_metadata(
    w: &mut BoundedWriter,
    map: &serde_json::Map<String, Value>,
    container_key: &str,
    is_md: bool,
) {
    let mut emit_kv = |k: &str, v: &Value| {
        if w.check_full_before_item() {
            return;
        }
        if is_lossy_scalar_summary(v) {
            w.mark_structural_truncation();
        }
        let val = format_json_scalar(k, v);
        let ek = w.escape_cell(k, 128, is_md);
        let ev = w.escape_cell(&val, MAX_DATA_CELL_CHARS, is_md);
        if is_md {
            w.push_line(&format!("- {ek}: {ev}"));
        } else {
            w.push_line(&format!("{ek}: {ev}"));
        }
    };
    for (key, val) in map {
        if key == container_key {
            continue;
        }
        match val {
            Value::Object(sub) if !sub.is_empty() => {
                for (sk, sv) in sub {
                    let full_key = format!("{key}.{sk}");
                    match sv {
                        Value::Object(inner) if !inner.is_empty() => {
                            for (ik, iv) in inner {
                                let deep_key = format!("{full_key}.{ik}");
                                emit_kv(&deep_key, iv);
                            }
                        }
                        _ => emit_kv(&full_key, sv),
                    }
                }
            }
            _ => emit_kv(key, val),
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
            break;
        }
    }
    pos -= 1;
    buf[pos] = b'#';
    &buf[pos..]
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
            } => {
                let sep: &[u8] = if arrow { b"->" } else { b"." };
                let tail = if suffix > 0 {
                    format_suffix_bytes(suffix, suffix_buf)
                } else {
                    b""
                };
                [parent.as_bytes(), sep, sub.as_bytes(), tail]
            }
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
                    if visible > 0 {
                        pending_sp = true;
                    }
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
        let mut out = String::with_capacity(
            parent.len() + sep.len() + sub.len() + if suffix > 0 { 8 } else { 0 },
        );
        out.push_str(parent);
        out.push_str(sep);
        out.push_str(sub);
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
        let (mut buf_a, mut buf_b) = ([0u8; 12], [0u8; 12]);
        let (a, b) = (self.as_slices(&mut buf_a), other.as_slices(&mut buf_b));
        let len_a: usize = a.iter().map(|s| s.len()).sum();
        let len_b: usize = b.iter().map(|s| s.len()).sum();
        if len_a != len_b {
            return false;
        }
        let (mut ai, mut bi) = (a.len(), b.len());
        let (mut sa, mut sb): (&[u8], &[u8]) = (b"", b"");
        loop {
            while sa.is_empty() && ai > 0 {
                ai -= 1;
                sa = a[ai];
            }
            while sb.is_empty() && bi > 0 {
                bi -= 1;
                sb = b[bi];
            }
            if sa.is_empty() && sb.is_empty() {
                return true;
            }
            let k = sa.len().min(sb.len());
            if sa[sa.len() - k..] != sb[sb.len() - k..] {
                return false;
            }
            sa = &sa[..sa.len() - k];
            sb = &sb[..sb.len() - k];
        }
    }
}

impl Eq for DistilledPath<'_> {}

impl std::hash::Hash for DistilledPath<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        const HALF: usize = 64;
        const CAP: usize = HALF * 2;
        let mut suffix_buf = [0u8; 12];
        let slices = self.as_slices(&mut suffix_buf);
        let total_len: usize = slices.iter().map(|s| s.len()).sum();
        let mut buf = [0u8; CAP];
        let head_limit = if total_len <= CAP { total_len } else { HALF };
        let mut pos = 0usize;
        for s in slices {
            let take = s.len().min(head_limit - pos);
            if take > 0 {
                buf[pos..pos + take].copy_from_slice(&s[..take]);
                pos += take;
                if pos == head_limit {
                    break;
                }
            }
        }
        let used = if total_len <= CAP {
            total_len
        } else {
            let mut tail_pos = CAP;
            for s in slices.iter().rev() {
                let take = s.len().min(tail_pos - HALF);
                if take > 0 {
                    tail_pos -= take;
                    buf[tail_pos..tail_pos + take].copy_from_slice(&s[s.len() - take..]);
                    if tail_pos == HALF {
                        break;
                    }
                }
            }
            CAP
        };
        state.write_usize(total_len);
        state.write(&buf[..used]);
    }
}

fn escape_col_name(
    w: &mut BoundedWriter,
    path: DistilledPath<'_>,
    is_md: bool,
    max_chars: usize,
) -> String {
    w.escape_cell(path.to_bounded_cow(max_chars).as_ref(), max_chars, is_md)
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

fn allocate_flattened_col_path<'a>(
    parent: &'a str,
    sub: &'a str,
    seen_raw: &HashSet<DistilledPath<'a>>,
    used: &mut HashSet<DistilledPath<'a>>,
) -> DistilledPath<'a> {
    for (arrow, suffix) in [(false, 0u32), (true, 0u32)] {
        let candidate = DistilledPath::Nested {
            parent,
            sub,
            arrow,
            suffix,
        };
        if !seen_raw.contains(&candidate) && !used.contains(&candidate) {
            used.insert(candidate);
            return candidate;
        }
    }
    let mut suffix = 2u32;
    loop {
        let candidate = DistilledPath::Nested {
            parent,
            sub,
            arrow: true,
            suffix,
        };
        if !seen_raw.contains(&candidate) && !used.contains(&candidate) {
            used.insert(candidate);
            return candidate;
        }
        suffix += 1;
    }
}

fn collect_distilled_columns<'a>(
    items: &[&'a serde_json::Map<String, Value>],
) -> CollectedDistilledCols<'a> {
    let sample_len = items.len().min(MAX_DATA_TABLE_ROWS);
    let mut raw_keys: Vec<&'a str> = Vec::new();
    let mut seen_raw: HashSet<DistilledPath<'a>> = HashSet::new();
    let mut truncated_keys = false;
    'collect_keys: for map in &items[..sample_len] {
        for key in map.keys() {
            let top = DistilledPath::Top(key.as_str());
            if !seen_raw.contains(&top) {
                if raw_keys.len() >= JSON_DISTILL_MAX_RAW_KEYS {
                    truncated_keys = true;
                    break 'collect_keys;
                }
                seen_raw.insert(top);
                raw_keys.push(key.as_str());
            }
        }
    }

    if raw_keys.len() <= JSON_WIDE_COL_THRESHOLD {
        let cols = raw_keys
            .into_iter()
            .map(|k| {
                let path = DistilledPath::Top(k);
                DistilledCol {
                    path,
                    is_date: path.is_date_key(),
                }
            })
            .collect();
        return CollectedDistilledCols {
            cols,
            dropped_cols: Vec::new(),
            dropped_overflow: 0,
            truncated_keys,
            seen_raw,
            flattened_subkeys: HashMap::new(),
        };
    }

    let mut used_names: HashSet<DistilledPath<'a>> = HashSet::new();
    let mut cols = Vec::new();
    let mut dropped_cols: Vec<DistilledPath<'a>> = Vec::new();
    let mut dropped_overflow = 0usize;
    let mut flattened_subkeys: HashMap<&'a str, HashSet<&'a str>> = HashMap::new();

    for key in raw_keys {
        let mut has_object = false;
        let mut all_object_or_null = true;
        let mut subkeys: Vec<&'a str> = Vec::new();
        let mut seen_sub: HashSet<&'a str> = HashSet::new();
        let mut dropped_cap_subs: Vec<&'a str> = Vec::new();
        let mut local_dropped_overflow = 0usize;
        let mut non_scalar_subs: Vec<&'a str> = Vec::new();
        let mut seen_non_scalar: HashSet<&'a str> = HashSet::new();
        let remaining_dropped_cap = MAX_OMITTED_COL_CANDIDATES.saturating_sub(dropped_cols.len());
        for map in &items[..sample_len] {
            match map.get(key) {
                None | Some(Value::Null) => {}
                Some(Value::Object(sub)) => {
                    has_object = true;
                    for (sk, sv) in sub {
                        let sk = sk.as_str();
                        if is_scalar(sv)
                            || matches!(sv, Value::Array(a) if a.len() <= 8 && a.iter().all(is_scalar))
                        {
                            if seen_sub.insert(sk) {
                                if subkeys.len() < JSON_DISTILL_MAX_FLATTEN_SUBKEYS {
                                    subkeys.push(sk);
                                } else if dropped_cap_subs.len() < remaining_dropped_cap {
                                    dropped_cap_subs.push(sk);
                                } else {
                                    local_dropped_overflow += 1;
                                }
                            }
                        } else if seen_non_scalar.insert(sk) {
                            non_scalar_subs.push(sk);
                        }
                    }
                }
                Some(_) => {
                    all_object_or_null = false;
                    break;
                }
            }
        }
        if has_object && all_object_or_null && !subkeys.is_empty() {
            let subkey_set: HashSet<&'a str> = subkeys.iter().copied().collect();
            for sk in subkeys {
                let path = allocate_flattened_col_path(key, sk, &seen_raw, &mut used_names);
                cols.push(DistilledCol {
                    path,
                    is_date: path.is_date_key(),
                });
            }
            if !dropped_cap_subs.is_empty() || local_dropped_overflow > 0 {
                truncated_keys = true;
            }
            for sk in dropped_cap_subs.into_iter().chain(
                non_scalar_subs
                    .into_iter()
                    .filter(|sk| !seen_sub.contains(sk)),
            ) {
                truncated_keys = true;
                if dropped_cols.len() < MAX_OMITTED_COL_CANDIDATES {
                    dropped_cols.push(allocate_flattened_col_path(
                        key,
                        sk,
                        &seen_raw,
                        &mut used_names,
                    ));
                } else {
                    dropped_overflow += 1;
                }
            }
            dropped_overflow += local_dropped_overflow;
            flattened_subkeys.insert(key, subkey_set);
        } else {
            let path = DistilledPath::Top(key);
            used_names.insert(path);
            cols.push(DistilledCol {
                path,
                is_date: path.is_date_key(),
            });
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

fn write_omitted_columns_footer(
    w: &mut BoundedWriter,
    omitted_names: &[DistilledPath<'_>],
    extra_omitted: usize,
    is_md: bool,
) {
    let total = omitted_names.len() + extra_omitted;
    if total == 0 || w.check_full_before_item() {
        return;
    }
    let footer_cap = MAX_OMITTED_COL_FOOTER_BYTES.min(w.remaining());
    let mut body = String::new();
    let mut emitted = 0usize;
    for &path in omitted_names {
        let escaped = escape_col_name(w, path, is_md, 128);
        let sep_len = if emitted == 0 { 0 } else { 2 };
        if emitted > 0 && body.len() + sep_len + escaped.len() > footer_cap {
            break;
        }
        if emitted > 0 {
            body.push_str(", ");
        }
        body.push_str(&escaped);
        emitted += 1;
    }
    let remaining = total.saturating_sub(emitted);
    if remaining > 0 {
        w.mark_structural_truncation();
        if emitted > 0 {
            body.push_str(", ");
        }
        body.push_str(&format!("... (+{remaining} more)"));
    }
    if is_md {
        w.push_line("");
    }
    w.push_note(is_md, &format!("Omitted columns: {body}"));
}

fn is_empty_json_cell(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.trim().is_empty(),
        _ => false,
    }
}

fn write_shared_fields_block(
    w: &mut BoundedWriter,
    constant_fields: &[(DistilledPath<'_>, String)],
    empty_fields: &[DistilledPath<'_>],
    is_md: bool,
    heading_level: usize,
) {
    if (constant_fields.is_empty() && empty_fields.is_empty()) || w.check_full_before_item() {
        return;
    }
    if is_md {
        let hashes = "#".repeat(heading_level.clamp(2, 6));
        w.push_line(&format!("{hashes} Shared fields"));
        w.push_line("");
    } else {
        w.push_line("[Shared fields]");
    }
    for (k, v) in constant_fields {
        if w.check_full_before_item() {
            break;
        }
        let ek = escape_col_name(w, *k, is_md, MAX_DATA_CELL_CHARS);
        let ev = w.escape_cell(v, MAX_DATA_CELL_CHARS, is_md);
        w.push_kv(is_md, &ek, &ev);
    }
    if !empty_fields.is_empty() && !w.check_full_before_item() {
        let names: Vec<String> = empty_fields
            .iter()
            .map(|&name| escape_col_name(w, name, is_md, 128))
            .collect();
        w.push_kv(is_md, "Empty/null in all records", &names.join(", "));
    }
    w.push_line("");
}

fn write_distilled_vertical_records<'a>(
    w: &mut BoundedWriter,
    items: &[&'a serde_json::Map<String, Value>],
    cols: &[(&DistilledCol<'a>, ColHtmlScan)],
    total_rows: usize,
    render: JsonRenderFlags,
    heading_level: usize,
) {
    if items.is_empty() || w.check_full_before_item() {
        return;
    }
    let is_md = render.is_md;
    let hashes = is_md.then(|| "#".repeat(heading_level.clamp(2, 6)));
    let rendered_cols: Vec<(&DistilledCol<'a>, ColHtmlScan, String)> = cols
        .iter()
        .take(MAX_DATA_TOP_KEYS)
        .map(|&(col, html_scan)| {
            let escaped = escape_col_name(w, col.path, is_md, MAX_DATA_CELL_CHARS);
            (col, html_scan, escaped)
        })
        .collect();
    for (idx, map) in items.iter().take(MAX_DATA_TABLE_ROWS).enumerate() {
        if w.check_full_before_item() {
            break;
        }
        write_record_heading(w, idx, hashes.as_deref());
        for (col, html_scan, ek) in &rendered_cols {
            if w.check_full_before_item() {
                break;
            }
            let val = col.path.get(map);
            if let Some(Value::String(raw_html)) = val {
                let is_html = match *html_scan {
                    ColHtmlScan::Clean => false,
                    ColHtmlScan::FirstHit(hit_row) if idx < hit_row => false,
                    ColHtmlScan::FirstHit(hit_row) if idx == hit_row => true,
                    ColHtmlScan::FirstHit(_) | ColHtmlScan::Unknown => {
                        looks_like_embedded_html(raw_html)
                    }
                };
                if is_html {
                    let rendered = render_embedded_html(raw_html, render);
                    if is_md {
                        if rendered.contains('\n') {
                            w.push_line(&format!("- **{ek}**:"));
                            w.push_line("");
                            w.push_line(&rendered);
                            w.push_line("");
                        } else {
                            w.push_line(&format!("- **{ek}**: {rendered}"));
                        }
                    } else if rendered.contains('\n') {
                        w.push_line(&format!("{ek}:"));
                        w.push_line(&rendered);
                    } else {
                        w.push_line(&format!("{ek}: {rendered}"));
                    }
                    continue;
                }
            }
            let formatted = val
                .map(|v| {
                    if is_lossy_scalar_summary(v) {
                        w.mark_structural_truncation();
                    }
                    format_json_scalar_with_date(col.is_date, v)
                })
                .unwrap_or_default();
            let ev = w.escape_cell(&formatted, MAX_DATA_CELL_CHARS, is_md);
            w.push_kv(is_md, ek, &ev);
        }
        w.push_line("");
    }
    write_records_overflow_note(w, total_rows, is_md);
}

fn write_distilled_json_array(
    w: &mut BoundedWriter,
    arr: &[Value],
    typed_arr: Option<&[Value]>,
    render: JsonRenderFlags,
    heading_level: usize,
    depth: usize,
) {
    let obj_refs: Vec<&serde_json::Map<String, Value>> =
        arr.iter().filter_map(Value::as_object).collect();
    write_distilled_json_array_with_objs(
        w,
        arr,
        &obj_refs,
        typed_arr,
        render,
        heading_level,
        depth,
    );
}

fn write_distilled_json_array_with_objs(
    w: &mut BoundedWriter,
    arr: &[Value],
    obj_refs: &[&serde_json::Map<String, Value>],
    typed_arr: Option<&[Value]>,
    render: JsonRenderFlags,
    heading_level: usize,
    depth: usize,
) {
    let is_md = render.is_md;
    if arr.is_empty()
        || depth >= MAX_DATA_NESTING_DEPTH
        || obj_refs.is_empty()
        || obj_refs.len() != arr.len()
    {
        write_json_array_with_objs(w, arr, obj_refs, is_md, heading_level, depth);
        return;
    }

    let collected = collect_distilled_columns(obj_refs);
    let all_cols = collected.cols;
    if all_cols.is_empty() {
        write_json_array_with_objs(w, arr, obj_refs, is_md, heading_level, depth);
        return;
    }

    let sample_len = obj_refs.len().min(MAX_DATA_TABLE_ROWS);
    let mut dropped_cols = collected.dropped_cols;
    let dropped_overflow = collected.dropped_overflow;
    let mut structural_omission =
        collected.truncated_keys || !dropped_cols.is_empty() || dropped_overflow > 0;
    let mut has_unseen_tail_keys = false;
    if obj_refs.len() > sample_len {
        structural_omission = true;
        'tail: for map in &obj_refs[sample_len..] {
            for (k, v) in *map {
                if !collected.seen_raw.contains(&DistilledPath::Top(k.as_str())) {
                    has_unseen_tail_keys = true;
                    break 'tail;
                }
                if let Some(sub_set) = collected.flattened_subkeys.get(k.as_str()) {
                    match v {
                        Value::Null => {}
                        Value::Object(sub) => {
                            if sub.keys().any(|sk| !sub_set.contains(sk.as_str())) {
                                has_unseen_tail_keys = true;
                                break 'tail;
                            }
                        }
                        _ => {
                            has_unseen_tail_keys = true;
                            break 'tail;
                        }
                    }
                }
            }
        }
    }

    let hoist =
        obj_refs.len() >= JSON_DISTILL_MIN_HOIST_ROWS && all_cols.len() > JSON_WIDE_COL_THRESHOLD;
    let mut constant_fields: Vec<(DistilledPath<'_>, String)> = Vec::new();
    let mut empty_fields: Vec<DistilledPath<'_>> = Vec::new();
    let mut varying_indices: Vec<usize> = Vec::new();

    if hoist {
        let typed_objs: Option<Vec<&serde_json::Map<String, Value>>> = typed_arr
            .filter(|ta| ta.len() == arr.len())
            .map(|ta| ta.iter().filter_map(Value::as_object).collect())
            .filter(|to: &Vec<_>| to.len() == obj_refs.len());
        for (idx, col) in all_cols.iter().enumerate() {
            let first_raw = col.path.get(obj_refs[0]);
            let first_typed = typed_objs.as_deref().map(|to| col.path.get(to[0]));
            let all_same_typed = obj_refs[1..].iter().enumerate().all(|(i, map)| {
                col.path.get(map) == first_raw
                    && typed_objs
                        .as_deref()
                        .zip(first_typed)
                        .is_none_or(|(to, ft)| col.path.get(to[i + 1]) == ft)
            });
            if !all_same_typed {
                varying_indices.push(idx);
                continue;
            }
            if is_empty_json_cell(first_raw) {
                empty_fields.push(col.path);
            } else if let Some(v) = first_raw {
                if is_lossy_scalar_summary(v) {
                    varying_indices.push(idx);
                } else {
                    constant_fields.push((col.path, format_json_scalar_with_date(col.is_date, v)));
                }
            } else {
                varying_indices.push(idx);
            }
        }
        write_shared_fields_block(w, &constant_fields, &empty_fields, is_md, heading_level);
        if varying_indices.is_empty() {
            if structural_omission || arr.len() > sample_len {
                w.mark_structural_truncation();
                let msg = if arr.len() > sample_len {
                    if has_unseen_tail_keys {
                        format!("Showing shared fields for first {sample_len} of {} records; later records contain additional fields", arr.len())
                    } else {
                        format!(
                            "Showing {sample_len} of {} records (shared fields above)",
                            arr.len()
                        )
                    }
                } else {
                    format!("All {} records share the scalar fields above", arr.len())
                };
                w.push_note(is_md, &msg);
                write_omitted_columns_footer(w, &dropped_cols, dropped_overflow, is_md);
            } else {
                w.push_note(
                    is_md,
                    &format!("All {} records share the fields above", arr.len()),
                );
            }
            return;
        }
    } else {
        varying_indices.extend(0..all_cols.len());
    }

    let mut col_html_scan = vec![ColHtmlScan::Unknown; all_cols.len()];
    let mut use_vertical = false;
    for &idx in &varying_indices {
        let col = &all_cols[idx];
        let mut hit_row = None;
        for (row_idx, map) in obj_refs[..sample_len].iter().enumerate() {
            if matches!(col.path.get(map), Some(Value::String(s)) if looks_like_embedded_html(s)) {
                hit_row = Some(row_idx);
                break;
            }
        }
        if let Some(row_idx) = hit_row {
            col_html_scan[idx] = ColHtmlScan::FirstHit(row_idx);
            use_vertical = true;
            break;
        }
        col_html_scan[idx] = ColHtmlScan::Clean;
    }

    let max_display_cols = if use_vertical {
        JSON_DISTILL_MAX_VERTICAL_COLS
    } else {
        JSON_DISTILL_MAX_TABLE_COLS
    };

    let (selected_indices, mut omitted_names): (Vec<usize>, Vec<DistilledPath<'_>>) =
        if varying_indices.len() > max_display_cols {
            let mut scored: Vec<(usize, f64)> = varying_indices
                .iter()
                .map(|&idx| {
                    let col = &all_cols[idx];
                    let mut present = 0usize;
                    let mut total_width = 0usize;
                    let mut distinct: HashSet<Cow<'_, str>> = HashSet::new();
                    for map in &obj_refs[..sample_len] {
                        let raw_v = col.path.get(map);
                        if !is_empty_json_cell(raw_v) {
                            let raw_text = scalar_summary_cow(raw_v.unwrap());
                            present += 1;
                            total_width += raw_text.chars().count();
                            distinct.insert(raw_text);
                        }
                    }
                    let base_score = if present == 0 {
                        0.0
                    } else {
                        let avg_width = (total_width as f64 / present as f64).max(1.0);
                        (distinct.len() as f64 / present as f64) / avg_width
                    };
                    let score = if col.path.is_nested() {
                        base_score * 0.25
                    } else {
                        base_score
                    };
                    (idx, score)
                })
                .collect();
            scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let mut kept: Vec<usize> = scored
                .iter()
                .take(max_display_cols)
                .map(|&(idx, _)| idx)
                .collect();
            kept.sort_unstable();
            let kept_set: HashSet<usize> = kept.iter().copied().collect();
            let omitted: Vec<DistilledPath<'_>> = varying_indices
                .iter()
                .filter(|idx| !kept_set.contains(idx))
                .map(|&idx| all_cols[idx].path)
                .collect();
            (kept, omitted)
        } else {
            (varying_indices, Vec::new())
        };

    omitted_names.append(&mut dropped_cols);

    if structural_omission
        || arr.len() > MAX_DATA_TABLE_ROWS
        || !omitted_names.is_empty()
        || dropped_overflow > 0
    {
        w.mark_structural_truncation();
    }

    if use_vertical {
        let selected_cols: Vec<(&DistilledCol<'_>, ColHtmlScan)> = selected_indices
            .iter()
            .map(|&i| (&all_cols[i], col_html_scan[i]))
            .collect();
        write_distilled_vertical_records(
            w,
            obj_refs,
            &selected_cols,
            arr.len(),
            render,
            heading_level,
        );
    } else {
        let selected_cols: Vec<&DistilledCol<'_>> =
            selected_indices.iter().map(|&i| &all_cols[i]).collect();
        let headers: Vec<String> = selected_cols
            .iter()
            .map(|c| c.path.to_bounded_cow(MAX_DATA_CELL_CHARS).into_owned())
            .collect();
        let mut lossy = false;
        let rows: Vec<Vec<String>> = obj_refs
            .iter()
            .take(MAX_DATA_TABLE_ROWS)
            .map(|m| {
                selected_cols
                    .iter()
                    .map(|c| {
                        c.path
                            .get(m)
                            .map(|v| {
                                if is_lossy_scalar_summary(v) {
                                    lossy = true;
                                }
                                format_json_scalar_with_date(c.is_date, v)
                            })
                            .unwrap_or_default()
                    })
                    .collect()
            })
            .collect();
        if lossy {
            w.mark_structural_truncation();
        }
        write_table(w, &headers, &rows, arr.len(), is_md);
    }

    write_omitted_columns_footer(w, &omitted_names, dropped_overflow, is_md);
}

fn write_json_object(
    w: &mut BoundedWriter,
    map: &serde_json::Map<String, Value>,
    typed_map: Option<&serde_json::Map<String, Value>>,
    render: JsonRenderFlags,
    heading_level: usize,
    depth: usize,
    distill: bool,
) {
    let is_md = render.is_md;
    if map.is_empty() {
        w.push_line(if is_md { "_Empty object._" } else { "(empty)" });
        return;
    }
    if depth >= MAX_DATA_NESTING_DEPTH {
        w.mark_structural_truncation();
        w.push_line(&format!(
            "{}{{{} keys; max nesting depth reached}}{}",
            if is_md { "_" } else { "" },
            map.len(),
            if is_md { "_" } else { "" }
        ));
        return;
    }

    let mut scalar_rows: Vec<Vec<String>> = Vec::new();
    let mut html_fields: Vec<(&String, &str)> = Vec::new();
    let mut nested: Vec<(&String, &Value)> = Vec::new();
    for (key, val) in map.iter().take(MAX_DATA_TOP_KEYS) {
        if distill {
            if let Value::String(s) = val {
                if looks_like_embedded_html(s) {
                    html_fields.push((key, s.as_str()));
                    continue;
                }
            }
        }
        if is_scalar(val)
            || matches!(val, Value::Array(a) if a.len() <= 8 && a.iter().all(is_scalar))
        {
            let formatted = if distill {
                format_json_scalar(key, val)
            } else {
                scalar_summary(val)
            };
            scalar_rows.push(vec![key.clone(), formatted]);
        } else {
            nested.push((key, val));
        }
    }

    if !scalar_rows.is_empty() {
        let headers = vec!["Key".to_string(), "Value".to_string()];
        if is_md {
            write_table(w, &headers, &scalar_rows, scalar_rows.len(), true);
        } else {
            for row in &scalar_rows {
                if w.check_full_before_item() {
                    break;
                }
                let k = w.escape_text_cell(&row[0], MAX_DATA_CELL_CHARS);
                let v = w.escape_text_cell(&row[1], MAX_DATA_CELL_CHARS);
                w.push_line(&format!("{k}: {v}"));
            }
        }
        w.push_line("");
    }

    let hashes = "#".repeat(heading_level.clamp(2, 6));
    for (key, raw_html) in html_fields {
        if w.check_full_before_item() {
            break;
        }
        let rendered = render_embedded_html(raw_html, render);
        let note = w.track_outline.then(|| "string (HTML)".to_string());
        w.push_key_heading_noted(&hashes, key, is_md, note);
        w.push_line(&rendered);
        w.push_line("");
    }

    for (key, val) in nested {
        if w.check_full_before_item() {
            break;
        }
        let note = w
            .track_outline
            .then(|| json_value_outline_note(val))
            .flatten();
        w.push_key_heading_noted(&hashes, key, is_md, note);
        match val {
            Value::Array(arr) => {
                if distill {
                    let typed_arr = typed_map
                        .and_then(|tm| tm.get(key))
                        .and_then(Value::as_array)
                        .map(Vec::as_slice);
                    write_distilled_json_array(
                        w,
                        arr,
                        typed_arr,
                        render,
                        (heading_level + 1).min(6),
                        depth + 1,
                    );
                } else {
                    write_json_array(w, arr, is_md, (heading_level + 1).min(6), depth + 1);
                }
            }
            Value::Object(sub) => {
                let typed_sub = typed_map
                    .and_then(|tm| tm.get(key))
                    .and_then(Value::as_object);
                write_json_object(
                    w,
                    sub,
                    typed_sub,
                    render,
                    (heading_level + 1).min(6),
                    depth + 1,
                    distill,
                );
            }
            _ => {}
        }
        w.push_line("");
    }

    if map.len() > MAX_DATA_TOP_KEYS {
        w.mark_structural_truncation();
        if !w.is_full() {
            w.push_note(
                is_md,
                &format!("Showing {MAX_DATA_TOP_KEYS} of {} keys", map.len()),
            );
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
            return render_malformed_fallback(
                body,
                DataFormat::Json,
                options,
                input_too_large.then_some(DataWarningKind::InputTooLarge),
            )
            .into();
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
        let (selection, references_warning, open_api_spans) =
            api.render(&mut writer, options, selection);
        let truncated = writer.is_truncated() || input_too_large;
        let output_warning =
            data_warning(DataFormat::Json, input_too_large, false, writer.truncated);
        let warning = match (output_warning, references_warning) {
            (Some(output), Some(references)) => Some(format!("{output}; {references}")),
            (output, references) => output.or(references),
        };
        return ExtractedDocumentDraft {
            document: ExtractedDocument::plain(
                api.title().map(str::to_owned),
                writer.buf.trim().to_owned(),
                truncated,
            )
            .with_warning(warning),
            selection,
            open_api_spans,
        };
    }
    if options.scope == ExtractionScope::Full {
        drop(val);
        return render_full_mode(body, DataFormat::Json, options, input_too_large).into();
    }
    let root_type = json_value_type_name(&val);
    let allow_distill = options.focus.is_none();
    let (val, typed_val) = if query_wants_raw_numbers(options) {
        match preserve_numbers_rewritten(body) {
            Some(preserved) => (preserved, allow_distill.then_some(val)),
            None => (val, None),
        }
    } else {
        (val, None)
    };
    let is_md = options.format == OutputFormat::Markdown;
    let render = JsonRenderFlags {
        is_md,
        include_images: options.include_images,
        include_links: options.include_links,
    };
    let mut w = BoundedWriter::new_with_outline(MAX_DATA_OUTPUT_BYTES, options.outline && is_md);

    w.push_summary_header_noted(
        is_md,
        &["Format: JSON".into(), format!("Root type: {root_type}")],
        w.track_outline
            .then(|| json_root_outline_note(&val, root_type, allow_distill)),
    );

    let mut selection = super::AppliedSelection::None;
    match &val {
        Value::Object(map) => {
            let typed_map = typed_val.as_ref().and_then(Value::as_object);
            if let Some((container_key, arr)) = detect_single_array_envelope(map) {
                let typed_arr = typed_map
                    .and_then(|tm| tm.get(container_key))
                    .and_then(Value::as_array)
                    .map(Vec::as_slice);
                selection = project_json_array(
                    &mut w,
                    arr,
                    typed_arr,
                    options,
                    render,
                    Some((map, container_key)),
                );
            } else {
                let bullet = if is_md { "- " } else { "" };
                w.push_line(&format!("{bullet}Top-level keys: {}", map.len()));
                w.push_line("");
                write_json_object(&mut w, map, typed_map, render, 2, 0, allow_distill);
            }
        }
        Value::Array(arr) => {
            let typed_arr = typed_val
                .as_ref()
                .and_then(Value::as_array)
                .map(Vec::as_slice);
            selection = project_json_array(&mut w, arr, typed_arr, options, render, None);
        }
        _ => {
            let s = scalar_summary(&val);
            w.push_line("");
            if is_md {
                let note = w.track_outline.then(|| root_type.to_string());
                w.push_noted_heading("## Value", note);
                w.push_line("");
            } else {
                w.push_line("[Value]");
            }
            let cell = w.escape_cell(&s, MAX_DATA_CELL_CHARS, is_md);
            w.push_line(&cell);
        }
    }

    // Rendered JSON previews can look like Markdown emphasis or summarize nested
    // containers (`{1 keys}` / `[1 items]`). Validate decoded matches and recover
    // nested hits hidden behind lossy previews via `write_json_focus_cells`.
    if matches!(selection, super::AppliedSelection::None) && options.focus.is_some() {
        let focus = RowFocus::<()>::new(options);
        let phrase = options
            .focus
            .as_deref()
            .and_then(super::focus::priority_phrase);
        let has_value_hit = focus.best_json_hit(&val, phrase.as_deref()).is_some();
        let has_key_hit = !has_value_hit && focus.key_hit(&val).is_some();
        if !has_value_hit && !has_key_hit {
            if !focus.atomic.is_empty() || w.is_truncated() {
                selection = super::AppliedSelection::Rows { matched: false };
            }
        } else if w.is_truncated() {
            let budget = options
                .max_bytes
                .unwrap_or(super::focus::DEFAULT_FOCUS_MAX_BYTES);
            write_json_focus_cells(
                &mut w,
                &focus,
                std::iter::once(&val),
                has_value_hit,
                phrase.as_deref(),
                is_md,
                budget,
            );
            selection = super::AppliedSelection::Rows { matched: true };
        }
    }
    finish_projection(
        w,
        DataFormat::Json,
        input_too_large,
        false,
        false,
        false,
        selection,
        options,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_projection(
    mut w: BoundedWriter,
    format: DataFormat,
    input_too_large: bool,
    bad_lines: bool,
    row_cap_truncated: bool,
    extra_truncated: bool,
    mut selection: super::AppliedSelection,
    options: &ExtractOptions,
) -> ExtractedDocumentDraft {
    let warning = data_warning(format, input_too_large, bad_lines, w.truncated);
    let truncated =
        w.is_truncated() || input_too_large || row_cap_truncated || extra_truncated || bad_lines;
    let mut content = std::mem::take(&mut w.buf);
    content.truncate(content.trim_end().len());
    let mut document = ExtractedDocument::plain(None, content, truncated).with_warning(warning);
    document.mark_incomplete_if(input_too_large, super::CompletenessFlags::UPSTREAM_CLIPPED);
    document.mark_incomplete_if(bad_lines, super::CompletenessFlags::MALFORMED_RECORD);
    document.mark_incomplete_if(
        row_cap_truncated,
        super::CompletenessFlags::ROW_CAP_TRUNCATED,
    );
    finalize_data_outline(&w, &mut document, &mut selection, options);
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
        .map(|label| escape_md_cell(label, 48).0)
        .collect();
    if has_more || labels.len() > max_preview {
        out.push("…".to_string());
    }
    out.join(", ")
}

fn json_value_outline_note(val: &Value) -> Option<String> {
    match val {
        Value::Object(sub) => Some(format!(
            "object ({} {})",
            sub.len(),
            plural(sub.len(), "key", "keys")
        )),
        Value::Array(arr) => {
            let unit = plural(arr.len(), "item", "items");
            if !arr.is_empty() && arr.iter().all(Value::is_object) {
                let objs: Vec<&serde_json::Map<String, Value>> =
                    arr.iter().filter_map(Value::as_object).collect();
                let (cols, wide) = collect_object_columns(&objs);
                if !cols.is_empty() {
                    return Some(format!(
                        "array ({} {unit}; cols: {})",
                        arr.len(),
                        format_outline_label_preview(&cols, wide, 6)
                    ));
                }
            }
            Some(format!("array ({} {unit})", arr.len()))
        }
        _ => None,
    }
}

fn json_root_outline_note(val: &Value, root_type: &str, distill: bool) -> String {
    match val {
        Value::Object(map) => {
            if let Some((container_key, arr)) = detect_single_array_envelope(map) {
                let key = escape_md_cell(container_key, 48).0;
                let unit = plural(arr.len(), "item", "items");
                let mut meta_iter = map.keys().filter(|k| k.as_str() != container_key);
                let meta_keys: Vec<String> = meta_iter.by_ref().take(4).cloned().collect();
                if !meta_keys.is_empty() {
                    let has_more = meta_iter.next().is_some();
                    return format!(
                        "JSON object, {key} ({} {unit}; meta: {})",
                        arr.len(),
                        format_outline_label_preview(&meta_keys, has_more, 4)
                    );
                }
                return format!("JSON object, {key} ({} {unit})", arr.len());
            }
            let scalar_keys: Vec<String> = map
                .iter()
                .take(MAX_DATA_TOP_KEYS)
                .filter(|(_, v)| {
                    if distill {
                        if let Value::String(s) = v {
                            if looks_like_embedded_html(s) {
                                return false;
                            }
                        }
                    }
                    is_scalar(v) || matches!(v, Value::Array(a) if is_short_scalar_array(a))
                })
                .map(|(k, _)| k.clone())
                .collect();
            let key_unit = plural(map.len(), "key", "keys");
            if !scalar_keys.is_empty() {
                format!(
                    "JSON object, {} {key_unit} (scalars: {})",
                    map.len(),
                    format_outline_label_preview(&scalar_keys, false, 6)
                )
            } else {
                format!("JSON object, {} {key_unit}", map.len())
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

fn finalize_data_outline(
    w: &BoundedWriter,
    document: &mut ExtractedDocument,
    selection: &mut super::AppliedSelection,
    options: &ExtractOptions,
) {
    if options.outline
        && options.format == OutputFormat::Markdown
        && matches!(selection, super::AppliedSelection::None)
    {
        let outline = super::focus::extract_outline_with_notes(&document.content, &w.outline_notes);
        document.content = outline.content;
        if let Some(ow) = outline.warning {
            document.warning = Some(match document.warning.take() {
                Some(prev) => format!("{prev}; {ow}"),
                None => ow,
            });
        }
        *selection = super::AppliedSelection::Outline;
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
    let allow_distill = options.focus.is_none();
    let obj_refs: Vec<&serde_json::Map<String, Value>> =
        arr.iter().filter_map(Value::as_object).collect();
    let all_objects = !obj_refs.is_empty() && obj_refs.len() == arr.len();
    let (cols, wide) = if all_objects && (envelope.is_none() || options.focus.is_some()) {
        collect_object_columns(&obj_refs)
    } else {
        (Vec::new(), false)
    };
    let emit_column_stats = envelope.is_none()
        && !wide
        && (options.focus.is_some() || cols.len() <= JSON_WIDE_COL_THRESHOLD);
    let mut summary = String::new();
    let mut focus = RowFocus::new(options);
    let phrase = options
        .focus
        .as_deref()
        .and_then(super::focus::priority_phrase);
    let mut preferred = Vec::new();
    let focused = options.focus.is_some()
        && (arr.len() > MAX_DATA_TABLE_ROWS
            || !focus.atomic.is_empty()
            || json_rows_have_preview_loss(arr, all_objects, wide));
    if emit_column_stats || focused {
        let mut stats: Vec<ColumnStats> = cols.iter().map(|_| ColumnStats::default()).collect();
        for row in arr {
            if focused && preferred.len() < MAX_DATA_TABLE_ROWS {
                if row_matches_phrase(row, phrase.as_deref()) {
                    preferred.push(row);
                } else if focus.scanning() {
                    let rank = focus.json_rank(row);
                    if rank.0 > 0 {
                        focus.insert(row, rank);
                    }
                }
            }
            if emit_column_stats {
                if let Some(obj) = row.as_object() {
                    for (col, stat) in cols.iter().zip(&mut stats) {
                        if let Some(value) = obj.get(col).filter(|v| !v.is_null()) {
                            stat.observe(&scalar_summary_cow(value));
                        }
                    }
                }
            }
        }
        if emit_column_stats {
            for (col, stat) in cols.iter().zip(stats) {
                summary.push_str(&stat.summary(col, arr.len(), is_md));
                summary.push('\n');
            }
        }
    }
    let budget = options
        .max_bytes
        .unwrap_or(super::focus::DEFAULT_FOCUS_MAX_BYTES);
    let has_value_hits = focus.merge_preferred(preferred);
    if focused && !has_value_hits {
        for row in arr {
            if focus.key_hit(row).is_some() {
                focus.hits.push(row);
                if focus.hits.len() >= MAX_DATA_TABLE_ROWS {
                    break;
                }
            }
        }
    }
    let matched = focused && !focus.hits.is_empty();
    let envelope_meta_matched = !matched
        && focused
        && envelope.is_some_and(|(map, container_key)| {
            map.iter().any(|(k, v)| {
                k != container_key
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
        let unit = plural(arr.len(), "item", "items");
        let (outline_cols, outline_wide) = if !cols.is_empty() {
            (cols.clone(), wide)
        } else if all_objects {
            collect_object_columns(&obj_refs)
        } else {
            (Vec::new(), false)
        };
        if !outline_cols.is_empty() {
            format!(
                "{} {unit}; cols: {}",
                arr.len(),
                format_outline_label_preview(&outline_cols, outline_wide, 8)
            )
        } else {
            format!("{} {unit}", arr.len())
        }
    });
    if let Some((map, container_key)) = envelope {
        let escaped_key = w.escape_cell(container_key, 128, is_md);
        let prefix = if is_md { "- " } else { "" };
        w.push_line(&format!(
            "{prefix}Container: {escaped_key} ({} items)",
            arr.len()
        ));
        write_envelope_metadata(w, map, container_key, is_md);
        w.push_line("");
        if is_md {
            w.push_noted_heading("## Records", records_note);
            w.push_line("");
        }
    } else if is_md {
        w.push_line(&format!("- Items: {}", arr.len()));
        if !cols.is_empty() {
            let preview: Vec<String> = cols
                .iter()
                .take(12)
                .map(|c| escape_md_cell(c, 64).0)
                .collect();
            let extra = if wide || cols.len() > 12 { ", …" } else { "" };
            w.push_line(&format!("- Columns: {}{}", preview.join(", "), extra));
        }
        w.push_line("");
        w.push_noted_heading("## Records", records_note);
        w.push_line("");
    } else {
        w.push_line(&format!("Items: {}", arr.len()));
        w.push_line("");
    }

    if matched {
        // Keep full small tables. Switch to matching path/value pairs when
        // the table would summarize a nested hit or bury it beyond the cap.
        let selected_objs: Vec<&serde_json::Map<String, Value>> =
            focus.hits.iter().filter_map(|v| v.as_object()).collect();
        let mut use_focus_cells = selected_objs.len() != focus.hits.len()
            || wide
            || selected_objs
                .iter()
                .any(|m| row_exceeds_table_cells(m, MAX_DATA_TABLE_COLS));
        if !use_focus_cells {
            let (sel_cols, sel_wide) = collect_object_columns(&selected_objs);
            if sel_wide {
                use_focus_cells = true;
            } else {
                w.push_line(&format!(
                    "Showing {} matching rows of {} total",
                    selected_objs.len(),
                    arr.len()
                ));
                write_json_object_rows(w, &selected_objs, Some((sel_cols, false)), is_md, 3);
                use_focus_cells = w.truncated || w.len() > budget;
            }
        }
        if use_focus_cells {
            summary.clear();
            write_json_focus_cells(
                w,
                &focus,
                focus.hits.iter().copied(),
                has_value_hits,
                phrase.as_deref(),
                is_md,
                budget,
            );
        }
        w.mark_structural_truncation();
    } else if allow_distill {
        write_distilled_json_array_with_objs(w, arr, &obj_refs, typed_arr, render, 3, 0);
    } else if all_objects {
        let pre = (envelope.is_none() || options.focus.is_some()).then_some((cols, wide));
        write_json_object_rows(w, &obj_refs, pre, is_md, 3);
    } else {
        write_json_array_with_objs(w, arr, &obj_refs, is_md, 3, 0);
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

fn row_exceeds_table_cells(m: &serde_json::Map<String, Value>, max_cols: usize) -> bool {
    m.len() > max_cols || m.values().any(value_has_preview_loss)
}

fn write_json_focus_cells<'a, T>(
    w: &mut BoundedWriter,
    focus: &RowFocus<T>,
    rows: impl IntoIterator<Item = &'a Value>,
    has_value_hits: bool,
    phrase: Option<&str>,
    is_md: bool,
    budget: usize,
) {
    *w = BoundedWriter::new(MAX_DATA_OUTPUT_BYTES);
    if has_value_hits {
        for row in rows {
            if let Some((path, value, start, end)) = focus.best_json_hit(row, phrase) {
                if !write_focus_cell(w, is_md, budget, &path, &value, start..end) {
                    break;
                }
            }
        }
    } else {
        for row in rows {
            if let Some((path, value, span)) = focus.key_hit(row) {
                if !write_focus_key(w, is_md, budget, &path, value, span) {
                    break;
                }
            }
        }
    }
    w.mark_structural_truncation();
}

fn write_focus_pair(
    w: &mut BoundedWriter,
    budget: usize,
    left: &str,
    right: &str,
    fallback: impl FnOnce(&mut BoundedWriter) -> String,
) -> bool {
    if w.len() + left.len() + right.len() + 2 <= budget {
        w.push_line(&format!("{left}: {right}"))
    } else if w.buf.is_empty() {
        let line = fallback(w);
        w.push_line(&line)
    } else {
        false
    }
}

fn write_focus_cell(
    w: &mut BoundedWriter,
    is_md: bool,
    budget: usize,
    path: &str,
    value: &str,
    span: std::ops::Range<usize>,
) -> bool {
    let cell = w.escape_cell(
        &focused_cell(value, span.start, span.end),
        MAX_DATA_CELL_CHARS,
        is_md,
    );
    let path = w.escape_cell(path, 128, is_md);
    if path.is_empty() {
        return if w.len() + cell.len() <= budget {
            w.push_line(&cell)
        } else if w.buf.is_empty() {
            let hit = w.escape_cell(&value[span], MAX_DATA_CELL_CHARS, is_md);
            w.push_line(&hit)
        } else {
            false
        };
    }
    write_focus_pair(w, budget, &path, &cell, |w| {
        let hit = w.escape_cell(&value[span], MAX_DATA_CELL_CHARS, is_md);
        if path.len() + 2 + hit.len() <= budget {
            format!("{path}: {hit}")
        } else {
            hit
        }
    })
}

fn write_focus_key(
    w: &mut BoundedWriter,
    is_md: bool,
    budget: usize,
    path: &str,
    value: &Value,
    span: std::ops::Range<usize>,
) -> bool {
    let focused_path = w.escape_cell(
        &focused_cell(path, span.start, span.end),
        MAX_DATA_CELL_CHARS,
        is_md,
    );
    let cell = w.escape_cell(
        scalar_summary_cow(value).as_ref(),
        MAX_DATA_CELL_CHARS,
        is_md,
    );
    write_focus_pair(w, budget, &focused_path, &cell, |w| {
        if focused_path.len() <= budget {
            focused_path.clone()
        } else {
            w.escape_cell(&path[span], MAX_DATA_CELL_CHARS, is_md)
        }
    })
}

// Search decoded leaves and reconstruct the winning path on the way out.
fn json_hit(
    value: &Value,
    find: &impl Fn(&str) -> Option<(usize, usize)>,
) -> Option<(String, String, usize, usize)> {
    match value {
        Value::Object(map) => map.iter().find_map(|(key, v)| {
            let (path, cell, start, end) = json_hit(v, find)?;
            let sep = if path.is_empty() || path.starts_with('[') {
                ""
            } else {
                "."
            };
            Some((format!("{key}{sep}{path}"), cell, start, end))
        }),
        Value::Array(arr) => arr.iter().enumerate().find_map(|(i, v)| {
            let (path, cell, start, end) = json_hit(v, find)?;
            let sep = if path.is_empty() || path.starts_with('[') {
                ""
            } else {
                "."
            };
            Some((format!("[{i}]{sep}{path}"), cell, start, end))
        }),
        _ => {
            let cell = scalar_summary(value);
            let (start, end) = find(&cell)?;
            Some((String::new(), cell, start, end))
        }
    }
}

// Keep a bounded prefix for small tables and misses while scanning past it for hits.
fn row_matches_phrase(row: &Value, phrase: Option<&str>) -> bool {
    phrase.is_some_and(|p| json_hit(row, &|s| super::focus::literal_span(s, p)).is_some())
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

    // Report a new winning cell only on the first hit or an upgrade
    // from an ordinary word to a complete dotted component.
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
        let mut atomic = Vec::new();
        let mut terms = HashSet::new();
        let query = options
            .focus
            .as_deref()
            .unwrap_or_default()
            .trim()
            .trim_matches('"');
        for word in query.split_whitespace() {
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
                    .is_some_and(|&(count, _)| count < self.atomic.len() + self.terms.len()))
    }

    // Stable top-k by distinct query components, preferring literal dotted
    // matches on ties. A full set of partial hits never stops the scan.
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
        self.atomic_hit(text).or_else(|| self.word_hit(text))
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
            .or_else(|| json_hit(row, &|s| self.word_hit(s)))
    }

    fn word_hit(&self, text: &str) -> Option<(usize, usize)> {
        if self.terms.is_empty() {
            return None;
        }
        let mut hit = None;
        super::focus::for_each_term_span(text, |start, end, term| {
            if hit.is_none() && self.terms.contains(term) {
                hit = Some((start, end));
            }
        });
        hit
    }

    fn json_rank(&self, value: &Value) -> (usize, usize) {
        let mut score = RowScore::default();
        score.observe_json(self, value);
        score.rank()
    }

    fn key_hit<'a>(&self, value: &'a Value) -> Option<(String, &'a Value, std::ops::Range<usize>)> {
        match value {
            Value::Object(map) => map.iter().find_map(|(k, v)| {
                if let Some((start, end)) = self.hit(k) {
                    return Some((k.clone(), v, start..end));
                }
                let (path, matched, span) = self.key_hit(v)?;
                let sep = if path.starts_with('[') { "" } else { "." };
                let shift = k.len() + sep.len();
                Some((
                    format!("{k}{sep}{path}"),
                    matched,
                    (span.start + shift)..(span.end + shift),
                ))
            }),
            Value::Array(items) => items.iter().enumerate().find_map(|(i, v)| {
                let (path, matched, span) = self.key_hit(v)?;
                let sep = if path.starts_with('[') { "" } else { "." };
                let prefix = format!("[{i}]{sep}");
                let shift = prefix.len();
                Some((
                    format!("{prefix}{path}"),
                    matched,
                    (span.start + shift)..(span.end + shift),
                ))
            }),
            _ => None,
        }
    }

    fn merge_preferred(&mut self, mut preferred: Vec<T>) -> bool {
        let take = MAX_DATA_TABLE_ROWS.saturating_sub(preferred.len());
        preferred.extend(self.hits.drain(..).take(take));
        self.hits = preferred;
        !self.hits.is_empty()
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

fn query_has_numeric_literal(query: &str) -> bool {
    query.split_whitespace().any(|word| {
        let token = word
            .trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']'));
        is_normalizable_json_number(token)
    })
}

// serde_json normalizes floats, exponents, `-0`, and huge integers. On validated
// focused JSON/NDJSON inputs with numeric queries, quote those numeric tokens for
// the display/search projection only. Skip entire JSON strings, including escapes.
fn preserve_numbers_rewritten(raw: &str) -> Option<Value> {
    let mut bytes = raw.bytes().enumerate().peekable();
    let mut out = String::new();
    let mut copied = 0;
    while let Some((i, b)) = bytes.next() {
        match b {
            b'"' => {
                while let Some((_, ch)) = bytes.next() {
                    match ch {
                        b'\\' => {
                            bytes.next();
                        }
                        b'"' => break,
                        _ => {}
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

fn preserve_numbers(raw: &str, parsed: Value) -> Value {
    preserve_numbers_rewritten(raw).unwrap_or(parsed)
}

fn query_wants_raw_numbers(options: &ExtractOptions) -> bool {
    options.find.is_some()
        || options
            .focus
            .as_deref()
            .is_some_and(query_has_numeric_literal)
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
                        preserve_numbers(trimmed, v)
                    } else {
                        v
                    };
                    if want_phrase && row_matches_phrase(&v, phrase.as_deref()) {
                        key_hits.clear();
                        preferred.push(v.clone());
                    } else if want_rank {
                        let rank = focus.json_rank(&v);
                        if rank.0 > 0 {
                            key_hits.clear();
                            focus.insert(v.clone(), rank);
                        } else if preferred.is_empty()
                            && focus.hits.is_empty()
                            && key_hits.len() < MAX_DATA_TABLE_ROWS
                            && focus.key_hit(&v).is_some()
                        {
                            key_hits.push(v.clone());
                        }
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
        return render_malformed_fallback(
            raw_body,
            DataFormat::Ndjson,
            options,
            input_too_large.then_some(DataWarningKind::InputTooLarge),
        )
        .into();
    }

    let is_md = options.format == OutputFormat::Markdown;
    let mut w = BoundedWriter::new_with_outline(MAX_DATA_OUTPUT_BYTES, options.outline && is_md);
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
    let ndjson_all_objects = !parsed.is_empty() && parsed.iter().all(Value::is_object);
    let ndjson_obj_refs: Vec<&serde_json::Map<String, Value>> = if ndjson_all_objects {
        parsed.iter().filter_map(Value::as_object).collect()
    } else {
        Vec::new()
    };
    let precomputed_cols = (ndjson_all_objects
        && ((is_md && w.track_outline)
            || (options.focus.is_some()
                && options.scope != ExtractionScope::Full
                && total_lines <= MAX_DATA_TABLE_ROWS)))
        .then(|| collect_object_columns(&ndjson_obj_refs));
    if is_md {
        let records_note = w.track_outline.then(|| {
            let unit = plural(total_lines, "line", "lines");
            if let Some((cols, wide)) = precomputed_cols.as_ref() {
                if !cols.is_empty() {
                    return format!(
                        "{total_lines} {unit}; cols: {}",
                        format_outline_label_preview(cols, *wide, 8)
                    );
                }
            }
            format!("{total_lines} {unit}")
        });
        w.push_noted_heading("## Records", records_note);
        w.push_line("");
    }

    let has_value_hits = focus.merge_preferred(preferred);
    // Keys are useful only if no decoded value matched anywhere.
    if !has_value_hits {
        focus.hits = key_hits;
    }
    let precomputed_cols = (options.focus.is_some()
        && options.scope != ExtractionScope::Full
        && ndjson_all_objects
        && total_lines <= MAX_DATA_TABLE_ROWS)
        .then_some(precomputed_cols)
        .flatten();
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
    let budget = options
        .max_bytes
        .unwrap_or(super::focus::DEFAULT_FOCUS_MAX_BYTES);
    let ndjson_matched = matches!(selection, super::AppliedSelection::Rows { matched: true });
    let mut use_focus_cells = ndjson_matched
        && parsed.iter().any(|row| {
            row.as_object()
                .is_none_or(|m| row_exceeds_table_cells(m, MAX_DATA_TOP_KEYS))
        });
    if !use_focus_cells {
        if ndjson_matched {
            w.push_line(&format!(
                "Showing {} matching rows of {total_lines} total",
                parsed.len()
            ));
            w.push_line("");
            write_json_array(&mut w, &parsed, is_md, 3, 0);
        } else if ndjson_all_objects {
            let obj_refs: Vec<&serde_json::Map<String, Value>> =
                parsed.iter().filter_map(Value::as_object).collect();
            write_json_object_rows(&mut w, &obj_refs, precomputed_cols, is_md, 3);
        } else {
            write_json_array(&mut w, &parsed, is_md, 3, 0);
        }
        use_focus_cells = ndjson_matched && (w.len() > budget || w.truncated);
    }
    if use_focus_cells {
        write_json_focus_cells(
            &mut w,
            &focus,
            parsed.iter(),
            has_value_hits,
            phrase.as_deref(),
            is_md,
            budget,
        );
    }
    if !matches!(selection, super::AppliedSelection::Rows { matched: true })
        && total_lines > MAX_DATA_TABLE_ROWS
        && !w.is_full()
    {
        w.push_line("");
        w.push_note(
            is_md,
            &format!("Showing {} of {total_lines} lines", parsed.len()),
        );
    }

    finish_projection(
        w,
        DataFormat::Ndjson,
        input_too_large,
        bad_lines > 0,
        total_lines > MAX_DATA_TABLE_ROWS,
        false,
        selection,
        options,
    )
}

/// Streaming RFC 4180 delimited scanner (`csv`/`tsv`) supporting quoted fields,
/// doubled-quote escapes (`""`), embedded newlines, flexible row widths, and
/// borrowed fields for summaries past the table row cap.
struct DelimitedScanner<'a> {
    body: &'a str,
    bytes: &'a [u8],
    pos: usize,
    delim: u8,
    terminated: bool,
}

impl<'a> DelimitedScanner<'a> {
    fn new(body: &'a str, delim: u8) -> Self {
        Self {
            body,
            bytes: body.as_bytes(),
            pos: 0,
            delim,
            terminated: false,
        }
    }

    fn next_record(
        &mut self,
        materialize_cols: usize,
        summary_only: bool,
        scratch: &mut String,
        mut on_field: impl FnMut(usize, &str),
    ) -> Option<usize> {
        let len = self.bytes.len();
        while self.pos < len && matches!(self.bytes[self.pos], b'\n' | b'\r') {
            self.pos += 1;
        }
        if self.pos >= len {
            return None;
        }

        self.terminated = false;
        let mut col = 0usize;
        loop {
            let emit_field = col < materialize_cols;
            if self.pos < len && self.bytes[self.pos] == b'"' {
                self.pos += 1;
                let start = self.pos;
                let mut has_escaped_quote = false;
                let mut closed_end = None;
                while self.pos < len {
                    if self.bytes[self.pos] == b'"' {
                        if self.pos + 1 < len && self.bytes[self.pos + 1] == b'"' {
                            has_escaped_quote = true;
                            self.pos += 2;
                            continue;
                        }
                        closed_end = Some(self.pos);
                        self.pos += 1;
                        break;
                    }
                    self.pos += 1;
                }
                let end = closed_end.unwrap_or(self.pos);
                let tail_start = self.pos;
                while self.pos < len
                    && self.bytes[self.pos] != self.delim
                    && !matches!(self.bytes[self.pos], b'\n' | b'\r')
                {
                    self.pos += 1;
                }
                let tail_end = self.pos;
                if emit_field {
                    let segment = &self.body[start..end];
                    if !has_escaped_quote && tail_start == tail_end {
                        on_field(col, segment);
                    } else if summary_only
                        && (segment.len() + tail_end - tail_start > MAX_DATA_CELL_CHARS * 4
                            || segment
                                .chars()
                                .chain(self.body[tail_start..tail_end].chars())
                                .nth(MAX_DATA_CELL_CHARS)
                                .is_some())
                    {
                        // The encoded segment includes a literal quote. It is text,
                        // and too large for the frequency map even after unescaping.
                        on_field(col, &self.body[start..tail_end]);
                    } else {
                        scratch.clear();
                        unescape_quoted_segment(&self.body[start..end], scratch);
                        if tail_start < tail_end {
                            scratch.push_str(&self.body[tail_start..tail_end]);
                        }
                        on_field(col, scratch.as_str());
                    }
                }
            } else {
                let start = self.pos;
                while self.pos < len
                    && self.bytes[self.pos] != self.delim
                    && !matches!(self.bytes[self.pos], b'\n' | b'\r')
                {
                    self.pos += 1;
                }
                if emit_field {
                    on_field(col, &self.body[start..self.pos]);
                }
            }

            col += 1;
            match self.bytes.get(self.pos) {
                Some(&b) if b == self.delim => {
                    self.pos += 1;
                }
                Some(b'\r') => {
                    self.terminated = true;
                    self.pos += 1;
                    if self.bytes.get(self.pos) == Some(&b'\n') {
                        self.pos += 1;
                    }
                    break;
                }
                Some(b'\n') => {
                    self.terminated = true;
                    self.pos += 1;
                    break;
                }
                _ => break,
            }
        }
        Some(col)
    }
}

fn unescape_quoted_segment(segment: &str, out: &mut String) {
    out.reserve(segment.len());
    let mut rest = segment;
    while let Some(idx) = rest.find("\"\"") {
        out.push_str(&rest[..idx + 1]);
        rest = &rest[idx + 2..];
    }
    out.push_str(rest);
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
        if let Some((min, max)) = self.integers {
            line.push_str(&format!(", min {min}, max {max}"));
        } else if let Some((min, max)) = self.range {
            line.push_str(&format!(", min {min}, max {max}"));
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
        let mut scan = DelimitedScanner::new(raw_body, delim);
        let mut end = 0;
        while scan.next_record(0, true, &mut scratch, |_, _| {}).is_some() {
            if scan.terminated {
                end = scan.pos;
            }
        }
        &raw_body[..end]
    } else {
        raw_body
    };
    let mut scanner = DelimitedScanner::new(body, delim);
    let mut cell_truncated = false;
    let mut headers: Vec<String> = Vec::new();

    let mut header_hit = None;
    let header_limit = if focus.atomic.is_empty() {
        MAX_DATA_TOP_KEYS
    } else {
        usize::MAX
    };
    let Some(mut total_cols) =
        scanner.next_record(header_limit, false, &mut scratch, |col_idx, raw| {
            let trimmed = raw.trim();
            if header_hit.is_none() && focus.atomic.iter().any(|p| unicase::eq(trimmed, p)) {
                header_hit = Some((col_idx, trimmed.to_owned()));
            }
            if col_idx >= MAX_DATA_TOP_KEYS {
                return;
            }
            if trimmed.is_empty() {
                headers.push(format!("col_{}", col_idx + 1));
            } else {
                let (tr, did_trunc) = truncate_chars(trimmed, 128);
                cell_truncated |= did_trunc;
                headers.push(tr);
            }
        })
    else {
        return render_malformed_fallback(
            raw_body,
            format,
            options,
            input_too_large.then_some(DataWarningKind::InputTooLarge),
        )
        .into();
    };

    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut total_rows = 0usize;
    let mut dropped_extra_cols = total_cols > MAX_DATA_TOP_KEYS;
    let mut current_row: Vec<String> = Vec::new();
    let mut header_values = Vec::new();
    let mut matching_columns = Vec::new();
    let mut stats = Vec::<ColumnStats>::new();
    if total_cols <= MAX_DATA_TABLE_COLS {
        stats.resize_with(MAX_DATA_TABLE_COLS, ColumnStats::default);
    }

    loop {
        let keep_row = rows.len() < MAX_DATA_TABLE_ROWS || focus.scanning();
        let mut hit = None;
        let mut score = RowScore::default();
        let materialize_cols = if focus.scanning() {
            usize::MAX
        } else if keep_row {
            MAX_DATA_TOP_KEYS
        } else {
            stats.len()
        };
        current_row.clear();
        let Some(col_count) =
            scanner.next_record(materialize_cols, !keep_row, &mut scratch, |idx, cell| {
                if let Some(column) = stats.get_mut(idx) {
                    column.observe(cell);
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
                if idx >= MAX_DATA_TOP_KEYS {
                    return;
                }
                let (tr, did_trunc) = truncate_chars(cell, MAX_DATA_CELL_CHARS);
                cell_truncated |= did_trunc;
                current_row.push(tr);
            })
        else {
            break;
        };

        total_rows += 1;
        if col_count > total_cols {
            total_cols = col_count;
            if total_cols > MAX_DATA_TABLE_COLS {
                stats.clear();
            }
        }
        if col_count > MAX_DATA_TOP_KEYS {
            dropped_extra_cols = true;
        }
        if keep_row {
            let kept_len = col_count.min(MAX_DATA_TOP_KEYS);
            while headers.len() < kept_len {
                let next_idx = headers.len() + 1;
                headers.push(format!("col_{next_idx}"));
            }
            if let Some((idx, preview, literal)) = hit {
                let mut row = current_row.clone();
                if idx < row.len() {
                    row[idx] = preview.clone();
                }
                if let Some(i) = focus.insert(row, score.rank()) {
                    matching_columns.insert(i, (idx, preview, literal));
                    matching_columns.truncate(MAX_DATA_TABLE_ROWS);
                }
            }
            if rows.len() < MAX_DATA_TABLE_ROWS {
                rows.push(std::mem::take(&mut current_row));
            }
        }
    }

    if headers.is_empty() && rows.is_empty() {
        return render_malformed_fallback(
            raw_body,
            format,
            options,
            input_too_large.then_some(DataWarningKind::InputTooLarge),
        )
        .into();
    }

    let is_md = options.format == OutputFormat::Markdown;
    let mut w = BoundedWriter::new_with_outline(MAX_DATA_OUTPUT_BYTES, options.outline && is_md);
    let wide = total_cols > MAX_DATA_TABLE_COLS;

    let summary_note = w.track_outline.then(|| {
        format!(
            "{}, {total_rows} {}, {total_cols} {}",
            format.label(),
            plural(total_rows, "row", "rows"),
            plural(total_cols, "col", "cols")
        )
    });
    w.push_summary_header_noted(
        is_md,
        &[
            format!("Format: {}", format.label()),
            format!("Columns: {total_cols}"),
            format!("Rows: {total_rows}"),
        ],
        summary_note,
    );
    w.push_line("");

    let budget = options
        .max_bytes
        .unwrap_or(super::focus::DEFAULT_FOCUS_MAX_BYTES);
    let selection = focus.select(
        &mut rows,
        total_rows,
        options,
        wide || cell_truncated || body.len() > budget,
        true,
    );
    let matched = matches!(selection, super::AppliedSelection::Rows { matched: true });
    // A schema hit describes the column, not a set of matching values.
    // Project it directly so even columns beyond the schema cap are visible.
    if !matched {
        if let Some((_, name)) = header_hit {
            let column = [name];
            header_values.resize(rows.len(), String::new());
            let values: Vec<_> = header_values.into_iter().map(|v| vec![v]).collect();
            write_table(&mut w, &column, &values, total_rows, is_md);
            return finish_projection(
                w,
                format,
                input_too_large,
                false,
                false,
                total_rows > MAX_DATA_TABLE_ROWS || cell_truncated,
                super::AppliedSelection::Rows { matched: true },
                options,
            );
        }
    }
    if !wide && !matched {
        for (idx, column) in stats.iter().take(total_cols).enumerate() {
            let name = headers
                .get(idx)
                .cloned()
                .unwrap_or_else(|| format!("col_{}", idx + 1));
            w.push_line(&column.summary(&name, total_rows, is_md));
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

    // A wide schema or a single large row can consume the entire focus budget.
    // Allow for Markdown escapes doubling the byte count and for table syntax.
    let row_budget = budget.saturating_sub(1024) / 2;
    let large_row = matched
        && rows.first().is_some_and(|row| {
            row.iter().chain(&headers).map(String::len).sum::<usize>() > row_budget
        });
    let rows_cols_note = (w.track_outline && is_md).then(|| {
        let row_unit = plural(total_rows, "row", "rows");
        if headers.is_empty() {
            format!("{total_rows} {row_unit}")
        } else {
            format!(
                "{total_rows} {row_unit}; cols: {}",
                format_outline_label_preview(&headers, total_cols > headers.len(), 8)
            )
        }
    });
    if wide || large_row {
        if is_md && !matched {
            let schema_note = w
                .track_outline
                .then(|| format!("{total_cols} {}", plural(total_cols, "column", "columns")));
            w.push_noted_heading("## Schema", schema_note);
            w.push_line("");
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
            w.push_noted_heading("## Records", rows_cols_note);
            w.push_line("");
        }
        let records = rows.iter().enumerate().map(|(number, r)| {
            let first = matched.then(|| &matching_columns[number]);
            let leading = first.map(|(idx, value, _)| {
                let name = headers
                    .get(*idx)
                    .map(|h| Cow::Borrowed(h.as_str()))
                    .unwrap_or_else(|| Cow::Owned(format!("col_{}", idx + 1)));
                (name, Cow::Borrowed(value.as_str()))
            });
            leading.into_iter().chain(
                headers
                    .iter()
                    .enumerate()
                    .filter(move |(idx, _)| first.is_none_or(|(col, ..)| idx != col))
                    .map(move |(idx, h)| {
                        (
                            Cow::Borrowed(h.as_str()),
                            Cow::Borrowed(r.get(idx).map(String::as_str).unwrap_or("")),
                        )
                    }),
            )
        });
        write_vertical_record_iter(&mut w, records, displayed_total, 3, is_md);
    } else {
        if is_md {
            w.push_noted_heading("## Table", rows_cols_note);
            w.push_line("");
        }
        write_table(&mut w, &headers, &rows, displayed_total, is_md);
    }

    if matched && (w.len() > budget || w.truncated) {
        w = BoundedWriter::new(MAX_DATA_OUTPUT_BYTES);
        for (idx, preview, literal) in matching_columns {
            let path = headers
                .get(idx)
                .cloned()
                .unwrap_or_else(|| format!("col_{}", idx + 1));
            let (value, start) = preview
                .find(&literal)
                .map_or((&literal, 0), |i| (&preview, i));
            if !write_focus_cell(
                &mut w,
                is_md,
                budget,
                &path,
                value,
                start..start + literal.len(),
            ) {
                break;
            }
        }
        w.mark_structural_truncation();
    }
    finish_projection(
        w,
        format,
        input_too_large,
        false,
        total_rows > MAX_DATA_TABLE_ROWS,
        dropped_extra_cols || cell_truncated,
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
