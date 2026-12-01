use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{CitationLocator, EvidenceError};
use crate::extract::focus::{block_line_start, is_setext_heading_text, setext_level};
use crate::extract::markdown::{split_atx_heading, FenceLine, FenceTracker};
use crate::fetch::{sha256_hex, ProjectionUnitsHint};

pub const MAX_UNITS_PER_SNAPSHOT: usize = 4_096;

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
        ProjectionUnitsHint::Pdf { pages } => {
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
                unit.heading.clone_from(&span.heading);
                unit.heading_path.push(span.heading.clone());
                unit.alignment_key.clone_from(&span.alignment_key);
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
    verify_partition(markdown, &units)?;
    Ok(units)
}

fn markdown_units(markdown: &str) -> Vec<PassageUnit> {
    let mut units = Vec::new();
    let mut ancestors = Vec::<(u8, &str)>::new();
    let mut occurrences = BTreeMap::<Vec<String>, u32>::new();
    let mut fence = FenceTracker::default();
    let mut start = 0;
    let mut previous_blank = true;
    let mut lines = markdown.split_inclusive('\n').peekable();
    while let Some(raw_line) = lines.next() {
        let line_start = start;
        start += raw_line.len();
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let block = block_line_start(line);
        let outside = fence.step(block.unwrap_or_default()) == FenceLine::Outside;
        let follows_blank = std::mem::replace(&mut previous_blank, line.trim().is_empty());
        let Some(block) = block.filter(|_| outside) else {
            continue;
        };
        let (level, heading) = if let Some((level, _, heading)) = split_atx_heading(block) {
            let without_hashes = heading.trim_end_matches('#');
            let heading = if without_hashes.ends_with([' ', '\t']) {
                without_hashes.trim_end()
            } else {
                heading
            };
            (level, heading)
        } else if let Some(level) = lines
            .peek()
            .filter(|_| follows_blank && is_setext_heading_text(block))
            .and_then(|line| setext_level(line.trim_end_matches(['\r', '\n'])))
        {
            start += lines.next().expect("peeked Setext underline").len();
            (level, block.trim_end())
        } else {
            continue;
        };
        if units.is_empty() && line_start != 0 {
            units.push(PassageUnit::start(
                CitationLocator::Section(0),
                UnitKind::Preamble,
                0,
            ));
        }
        while ancestors
            .last()
            .is_some_and(|(ancestor, _)| *ancestor >= level)
        {
            ancestors.pop();
        }
        ancestors.push((level, heading));
        let heading_path: Vec<_> = ancestors
            .iter()
            .map(|(_, title)| (*title).to_owned())
            .collect();
        let normalized: Vec<_> = heading_path
            .iter()
            .map(|title| {
                title
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_lowercase()
            })
            .collect();
        let occurrence = occurrences.entry(normalized.clone()).or_default();
        // Escape the path and occurrence delimiters before joining components.
        let path = normalized
            .iter()
            .map(|title| {
                title
                    .replace('%', "%25")
                    .replace('/', "%2f")
                    .replace('#', "%23")
            })
            .collect::<Vec<_>>()
            .join("/");
        let mut unit = PassageUnit::start(
            CitationLocator::Section(units.len()),
            UnitKind::MarkdownSection,
            line_start,
        );
        unit.alignment_key = format!("h:{path}#{occurrence}");
        unit.occurrence = *occurrence;
        *occurrence += 1;
        unit.heading = heading.to_owned();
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

pub fn unit_index_sha256(units: &[PassageUnit]) -> String {
    sha256_hex(&serde_json::to_vec(units).expect("passage units are JSON serializable"))
}

pub(super) fn verify_partition(markdown: &str, units: &[PassageUnit]) -> Result<(), EvidenceError> {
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
            || content.is_none_or(|text| sha256_hex(text.as_bytes()) != unit.unit_sha256)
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
