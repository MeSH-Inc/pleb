use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{CitationLocator, EvidenceError};
use crate::extract::{
    floor_char_boundary,
    focus::{normalize_heading_label, MarkdownAnalysis},
};
use crate::fetch::{sha256_hex, ProjectionUnitsHint};

pub const MAX_UNITS_PER_SNAPSHOT: usize = 4_096;
pub(super) const MAX_HEADING_METADATA_BYTES: usize = 256;
const MAX_INLINE_HEADING_BYTES: usize = 8 * 1024;
const MAX_HEADING_PATH_DEPTH: usize = 16;
const MAX_UNIT_METADATA_BYTES: usize = 2_048;

#[derive(schemars::JsonSchema, Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UnitKind {
    Document,
    Preamble,
    MarkdownSection,
    PdfContents,
    PdfPage,
    OpenApiUnit,
    OverflowTail,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PassageUnit {
    pub locator: String,
    pub kind: UnitKind,
    pub heading: String,
    pub heading_path: Vec<String>,
    pub alignment_key: String,
    pub occurrence: u32,
    pub byte_start: usize,
    pub byte_end: usize,
    pub unit_sha256: String,
}

impl PassageUnit {
    fn start(locator: CitationLocator, kind: UnitKind, byte_start: usize) -> Self {
        let locator = locator.to_string();
        Self {
            alignment_key: locator.clone(),
            locator,
            kind,
            heading: String::new(),
            heading_path: Vec::new(),
            occurrence: 0,
            byte_start,
            byte_end: byte_start,
            unit_sha256: String::new(),
        }
    }
}

pub fn index_projection(
    markdown: &str,
    hint: &ProjectionUnitsHint,
) -> Result<Vec<PassageUnit>, EvidenceError> {
    if markdown.is_empty() {
        return Ok(vec![PassageUnit {
            unit_sha256: sha256_hex(b""),
            ..PassageUnit::start(CitationLocator::Doc, UnitKind::Document, 0)
        }]);
    }
    let mut units = match hint {
        ProjectionUnitsHint::Markdown => markdown_units(markdown),
        ProjectionUnitsHint::Pdf {
            pages,
            document_tail_start,
        } => {
            let mut units = Vec::new();
            if markdown.starts_with("## Contents\n") {
                let mut unit = PassageUnit::start(CitationLocator::Toc, UnitKind::PdfContents, 0);
                unit.heading = "Contents".into();
                unit.heading_path.push(unit.heading.clone());
                units.push(unit);
            }
            for &(page, start) in pages.iter().take(MAX_UNITS_PER_SNAPSHOT + 1) {
                let mut unit =
                    PassageUnit::start(CitationLocator::Page(page), UnitKind::PdfPage, start);
                unit.heading = format!("Page {page}");
                let expected = format!("## {}", unit.heading);
                if markdown
                    .get(start..)
                    .and_then(|suffix| suffix.lines().next())
                    != Some(expected.as_str())
                {
                    return Err(EvidenceError::IntegrityMismatch(format!(
                        "missing emitted PDF heading for {}",
                        unit.locator
                    )));
                }
                unit.heading_path.push(unit.heading.clone());
                units.push(unit);
            }
            if let Some(tail_start) = *document_tail_start {
                if markdown
                    .get(tail_start..)
                    .and_then(|suffix| suffix.lines().next())
                    != Some("## Form Fields")
                {
                    return Err(EvidenceError::IntegrityMismatch(
                        "missing emitted PDF heading for tail".into(),
                    ));
                }
                let mut unit =
                    PassageUnit::start(CitationLocator::Tail, UnitKind::Document, tail_start);
                unit.heading = "Form Fields".into();
                unit.heading_path.push(unit.heading.clone());
                units.push(unit);
            }
            // A capped output can consist entirely of a truncated page marker.
            if units.is_empty() {
                units.push(PassageUnit::start(
                    CitationLocator::Doc,
                    UnitKind::Document,
                    0,
                ));
            }
            units
        }
        ProjectionUnitsHint::OpenApi { spans } => spans
            .iter()
            .take(MAX_UNITS_PER_SNAPSHOT + 1)
            .enumerate()
            .map(|(index, span)| {
                let mut unit = PassageUnit::start(
                    CitationLocator::Section(index),
                    UnitKind::OpenApiUnit,
                    span.byte_start,
                );
                unit.heading = heading_label(&span.heading);
                unit.heading_path.push(unit.heading.clone());
                unit.alignment_key = bounded_key(
                    &span.alignment_key,
                    MAX_UNIT_METADATA_BYTES - 2 * unit.heading.len(),
                );
                unit
            })
            .collect(),
    };
    if units.len() > MAX_UNITS_PER_SNAPSHOT {
        units.truncate(MAX_UNITS_PER_SNAPSHOT);
        let tail = units.last_mut().expect("unit cap is positive");
        *tail = PassageUnit::start(
            CitationLocator::Tail,
            UnitKind::OverflowTail,
            tail.byte_start,
        );
    }
    let mut end = markdown.len();
    for unit in units.iter_mut().rev() {
        unit.byte_end = end;
        let content = markdown.get(unit.byte_start..end).ok_or_else(|| {
            EvidenceError::IntegrityMismatch(format!("invalid byte span for {}", unit.locator))
        })?;
        unit.unit_sha256 = sha256_hex(content.as_bytes());
        end = unit.byte_start;
    }
    validate_partition(markdown, &units, false)?;
    Ok(units)
}

fn markdown_units(markdown: &str) -> Vec<PassageUnit> {
    let analysis = MarkdownAnalysis::new(markdown);
    let headings = analysis.headings();
    let mut units = Vec::new();
    let mut meta = Vec::<(String, String)>::new();
    let mut occurrences = BTreeMap::<String, u32>::new();
    for (idx, boundary) in headings.iter().enumerate() {
        let line_start = boundary.start;
        // Bound inline Markdown parsing independently from the stored label.
        let raw = &boundary.label;
        let clean =
            normalize_heading_label(&raw[..floor_char_boundary(raw, MAX_INLINE_HEADING_BYTES)]);
        let heading = heading_label(&clean);
        let escaped = heading
            .to_lowercase()
            .replace('%', "%25")
            .replace('/', "%2f")
            .replace('#', "%23");
        let identity =
            if raw.len() > MAX_INLINE_HEADING_BYTES || clean.len() > MAX_HEADING_METADATA_BYTES {
                format!("{escaped}%{}", sha256_hex(raw.as_bytes()))
            } else {
                escaped
            };
        if units.is_empty() && line_start != 0 {
            units.push(PassageUnit::start(
                CitationLocator::Section(0),
                UnitKind::Preamble,
                0,
            ));
        }
        meta.push((heading.clone(), identity));
        let mut chain = Vec::with_capacity(MAX_HEADING_PATH_DEPTH);
        let mut cur = Some(idx);
        while let Some(i) = cur.filter(|_| chain.len() < MAX_HEADING_PATH_DEPTH) {
            chain.push(i);
            cur = headings[i].parent;
        }
        chain.reverse();
        let heading_path: Vec<_> = chain.iter().map(|&i| meta[i].0.clone()).collect();
        let path = chain
            .iter()
            .map(|&i| meta[i].1.as_str())
            .collect::<Vec<_>>()
            .join("/");
        let path_budget = MAX_UNIT_METADATA_BYTES
            - heading.len()
            - heading_path.iter().map(String::len).sum::<usize>()
            - 16; // Alignment prefix, separator, and occurrence.
        let path = bounded_key(&path, path_budget);
        let occurrence = occurrences.entry(path.clone()).or_default();
        let mut unit = PassageUnit::start(
            CitationLocator::Section(units.len()),
            UnitKind::MarkdownSection,
            line_start,
        );
        unit.alignment_key = format!("h:{path}#{occurrence}");
        unit.occurrence = *occurrence;
        *occurrence += 1;
        unit.heading = heading;
        unit.heading_path = heading_path;
        units.push(unit);
        if units.len() > MAX_UNITS_PER_SNAPSHOT {
            break;
        }
    }
    if units.is_empty() {
        units.push(PassageUnit::start(
            CitationLocator::Doc,
            UnitKind::Document,
            0,
        ));
    }
    units
}

fn heading_label(label: &str) -> String {
    label[..floor_char_boundary(label, MAX_HEADING_METADATA_BYTES)]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn bounded_key(key: &str, maximum: usize) -> String {
    if key.len() <= maximum {
        return key.to_owned();
    }
    let digest = sha256_hex(key.as_bytes());
    let end = floor_char_boundary(key, maximum - digest.len() - 1);
    format!("{}%{digest}", &key[..end])
}

struct DigestWriter {
    context: ring::digest::Context,
    buffer: [u8; 4096],
    buffered: usize,
}

impl DigestWriter {
    fn new() -> Self {
        Self {
            context: ring::digest::Context::new(&ring::digest::SHA256),
            buffer: [0; 4096],
            buffered: 0,
        }
    }

    fn finish(mut self) -> String {
        if self.buffered != 0 {
            self.context.update(&self.buffer[..self.buffered]);
            self.buffered = 0;
        }
        crate::sha256_digest_hex(self.context.finish())
    }
}

impl std::io::Write for DigestWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() >= self.buffer.len() - self.buffered {
            if self.buffered != 0 {
                self.context.update(&self.buffer[..self.buffered]);
                self.buffered = 0;
            }
            if bytes.len() >= self.buffer.len() {
                self.context.update(bytes);
                return Ok(bytes.len());
            }
        }
        let end = self.buffered + bytes.len();
        self.buffer[self.buffered..end].copy_from_slice(bytes);
        self.buffered = end;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.buffered != 0 {
            self.context.update(&self.buffer[..self.buffered]);
            self.buffered = 0;
        }
        Ok(())
    }
}

/// Frozen JSON object order and enum spelling used by archived v1 records.
/// A new domain field must not change the digest of an existing citation.
#[derive(Serialize)]
struct IndexUnitV1<'a> {
    locator: &'a str,
    kind: &'static str,
    heading: &'a str,
    heading_path: &'a [String],
    alignment_key: &'a str,
    occurrence: u32,
    byte_start: usize,
    byte_end: usize,
    unit_sha256: &'a str,
}

impl<'a> From<&'a PassageUnit> for IndexUnitV1<'a> {
    fn from(unit: &'a PassageUnit) -> Self {
        Self {
            locator: &unit.locator,
            kind: match unit.kind {
                UnitKind::Document => "document",
                UnitKind::Preamble => "preamble",
                UnitKind::MarkdownSection => "markdown_section",
                UnitKind::PdfContents => "pdf_contents",
                UnitKind::PdfPage => "pdf_page",
                UnitKind::OpenApiUnit => "open_api_unit",
                UnitKind::OverflowTail => "overflow_tail",
            },
            heading: &unit.heading,
            heading_path: &unit.heading_path,
            alignment_key: &unit.alignment_key,
            occurrence: unit.occurrence,
            byte_start: unit.byte_start,
            byte_end: unit.byte_end,
            unit_sha256: &unit.unit_sha256,
        }
    }
}

pub fn unit_index_sha256(units: &[PassageUnit]) -> String {
    use serde::Serializer;
    let mut writer = DigestWriter::new();
    serde_json::Serializer::new(&mut writer)
        .collect_seq(units.iter().map(IndexUnitV1::from))
        .expect("v1 index units are JSON serializable");
    writer.finish()
}

pub(super) fn verify_partition(markdown: &str, units: &[PassageUnit]) -> Result<(), EvidenceError> {
    validate_partition(markdown, units, true)
}

fn validate_partition(
    markdown: &str,
    units: &[PassageUnit],
    verify_hashes: bool,
) -> Result<(), EvidenceError> {
    let mut offset = 0;
    let mut locators = BTreeSet::new();
    if units.is_empty() || units.len() > MAX_UNITS_PER_SNAPSHOT {
        return Err(EvidenceError::IntegrityMismatch(
            "invalid passage unit count".into(),
        ));
    }
    for unit in units {
        let content = markdown.get(unit.byte_start..unit.byte_end);
        if offset != unit.byte_start
            || (unit.byte_start == unit.byte_end && !markdown.is_empty())
            || !locators.insert(&unit.locator)
            || !CitationLocator::parse(&unit.locator)
                .is_ok_and(|locator| locator.to_string() == unit.locator)
            || content
                .is_none_or(|text| verify_hashes && sha256_hex(text.as_bytes()) != unit.unit_sha256)
        {
            return Err(EvidenceError::IntegrityMismatch(format!(
                "invalid passage unit {}",
                unit.locator
            )));
        }
        offset = unit.byte_end;
    }
    if offset != markdown.len() {
        return Err(EvidenceError::IntegrityMismatch(
            "passage units do not cover the projection".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_index_sha256_streams_identical_digest_to_json_vec() {
        let cases: Vec<Vec<PassageUnit>> = vec![
            Vec::new(),
            vec![PassageUnit {
                locator: "doc".into(),
                kind: UnitKind::Document,
                heading: "Quote \"\\ \n é 🚀".into(),
                heading_path: vec!["Root".into(), "Quote \"\\ \n é 🚀".into()],
                alignment_key: "h:root/quote#0".into(),
                occurrence: 0,
                byte_start: 0,
                byte_end: 42,
                unit_sha256: sha256_hex(b"sample"),
            }],
            (0..32)
                .map(|idx| PassageUnit {
                    locator: format!("sec:{idx}"),
                    kind: UnitKind::MarkdownSection,
                    heading: format!("Section {idx} — {}", "α\"\\".repeat(40)),
                    heading_path: vec!["Top".into(), format!("Branch {idx}")],
                    alignment_key: format!("h:top/branch%20{idx}#{idx}"),
                    occurrence: idx,
                    byte_start: idx as usize * 100,
                    byte_end: idx as usize * 100 + 100,
                    unit_sha256: sha256_hex(format!("unit-{idx}").as_bytes()),
                })
                .collect(),
        ];
        // Pinned independently of PassageUnit's derive and of the v1 DTO.
        assert_eq!(
            unit_index_sha256(&cases[1]),
            "fe1b597fb6bd33e744d0dd4abc2340197606ff696f2f3b490532ff13769d4b54"
        );
        for units in cases {
            let expected = sha256_hex(&serde_json::to_vec(&units).unwrap());
            assert_eq!(unit_index_sha256(&units), expected);
        }
    }
}
