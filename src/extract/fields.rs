//! Minimal, bounded JSON field-path projection for CLI `--fields` (`docs/89` §5.2).
//!
//! Grammar: comma-separated selectors (max 32) supporting dot paths (`info.version`),
//! array indices (`versions.0.num`), and bounded wildcard flattens (`affected[*].package.name`).
//! Zero templates, zero predicates, zero link-builders.

use std::collections::HashSet;

use serde_json::Value;

use super::{
    CompletenessFlags, ExtractOptions, ExtractedDocument, ExtractedDocumentDraft, OutputFormat,
    SourceAccess,
};

pub const MAX_FIELD_SELECTORS: usize = 32;
pub const MAX_VIEW_NODE_VISITS: usize = 8_192;
pub const MAX_WILDCARD_SCALARS: usize = 64;
pub const MAX_OMITTED_FIELD_NAMES: usize = 16;
const MAX_CELL_CHARS: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldSegment {
    Key(String),
    Index(usize),
    Wildcard,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldPath {
    pub raw: String,
    pub segments: Vec<FieldSegment>,
}

/// Parse a comma-separated `--fields` specification into validated [`FieldPath`] selectors.
pub fn parse_fields_arg(raw: &str) -> Result<Vec<FieldPath>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("--fields requires at least one comma-separated field path".to_string());
    }
    let mut paths = Vec::new();
    for part in trimmed.split(',') {
        let spec = part.trim();
        if spec.is_empty() {
            return Err("--fields contains an empty selector".to_string());
        }
        if paths.len() >= MAX_FIELD_SELECTORS {
            return Err(format!(
                "--fields accepts at most {MAX_FIELD_SELECTORS} selectors"
            ));
        }
        let segments = parse_single_field_path(spec)?;
        paths.push(FieldPath {
            raw: spec.to_owned(),
            segments,
        });
    }
    Ok(paths)
}

fn parse_single_field_path(spec: &str) -> Result<Vec<FieldSegment>, String> {
    if spec.len() > 256 || spec.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!("invalid --fields selector {spec:?}"));
    }
    let mut segments = Vec::new();
    for token in spec.split('.') {
        if token.is_empty() {
            return Err(format!(
                "invalid --fields selector {spec:?}: empty path segment"
            ));
        }
        let mut rest = token;
        if let Some(bracket_pos) = rest.find('[') {
            let prefix = &rest[..bracket_pos];
            if prefix.contains(']') {
                return Err(format!(
                    "invalid --fields selector {spec:?}: malformed segment {token:?}"
                ));
            }
            if !prefix.is_empty() {
                push_plain_segment(&mut segments, prefix, spec)?;
            }
            rest = &rest[bracket_pos..];
            while let Some(after_open) = rest.strip_prefix('[') {
                let Some(close_pos) = after_open.find(']') else {
                    return Err(format!(
                        "invalid --fields selector {spec:?}: unclosed bracket in {token:?}"
                    ));
                };
                let inner = &after_open[..close_pos];
                if inner == "*" {
                    segments.push(FieldSegment::Wildcard);
                } else {
                    return Err(format!(
                        "invalid --fields selector {spec:?}: only '[*]' wildcard brackets are supported (use dot notation like 'items.0' for array indices)"
                    ));
                }
                rest = &after_open[close_pos + 1..];
            }
            if !rest.is_empty() {
                return Err(format!(
                    "invalid --fields selector {spec:?}: unexpected trailing characters in {token:?}"
                ));
            }
        } else {
            if rest.contains(']') {
                return Err(format!(
                    "invalid --fields selector {spec:?}: unexpected ']' in {token:?}"
                ));
            }
            push_plain_segment(&mut segments, rest, spec)?;
        }
    }
    if segments.is_empty() || segments.len() > 32 {
        return Err(format!(
            "invalid --fields selector {spec:?}: path depth out of bounds (1..=32)"
        ));
    }
    Ok(segments)
}

fn push_plain_segment(
    segments: &mut Vec<FieldSegment>,
    token: &str,
    spec: &str,
) -> Result<(), String> {
    if token.bytes().all(|b| b.is_ascii_digit()) {
        let idx = token
            .parse::<usize>()
            .map_err(|_| format!("invalid array index in --fields selector {spec:?}"))?;
        segments.push(FieldSegment::Index(idx));
    } else {
        segments.push(FieldSegment::Key(token.to_owned()));
    }
    Ok(())
}

struct VisitBudget {
    visited: usize,
    exhausted: bool,
}

impl VisitBudget {
    fn new() -> Self {
        Self {
            visited: 0,
            exhausted: false,
        }
    }

    fn step(&mut self) -> bool {
        if self.visited >= MAX_VIEW_NODE_VISITS {
            self.exhausted = true;
            return false;
        }
        self.visited += 1;
        true
    }
}

fn collect_matches<'a>(
    node: &'a Value,
    segments: &[FieldSegment],
    budget: &mut VisitBudget,
    out: &mut Vec<&'a Value>,
    scalar_capped: &mut bool,
) {
    if !budget.step() {
        return;
    }
    let Some((first, rest)) = segments.split_first() else {
        if out.len() >= MAX_WILDCARD_SCALARS {
            *scalar_capped = true;
        } else {
            out.push(node);
        }
        return;
    };
    match first {
        FieldSegment::Key(key) => {
            if let Some(child) = node.as_object().and_then(|map| map.get(key)) {
                collect_matches(child, rest, budget, out, scalar_capped);
            }
        }
        FieldSegment::Index(idx) => {
            if let Some(child) = node.as_array().and_then(|arr| arr.get(*idx)) {
                collect_matches(child, rest, budget, out, scalar_capped);
            }
        }
        FieldSegment::Wildcard => match node {
            Value::Array(items) => {
                for item in items {
                    if budget.exhausted || *scalar_capped {
                        break;
                    }
                    collect_matches(item, rest, budget, out, scalar_capped);
                }
            }
            Value::Object(map) => {
                for item in map.values() {
                    if budget.exhausted || *scalar_capped {
                        break;
                    }
                    collect_matches(item, rest, budget, out, scalar_capped);
                }
            }
            _ => {}
        },
    }
}

fn format_field_value(val: &Value) -> String {
    let raw = match val {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let mut parts = Vec::with_capacity(arr.len().min(8));
            for item in arr.iter().take(8) {
                match item {
                    Value::String(s) => parts.push(s.clone()),
                    Value::Number(n) => parts.push(n.to_string()),
                    Value::Bool(b) => parts.push(b.to_string()),
                    Value::Null => parts.push("null".to_string()),
                    Value::Object(m) => parts.push(format!("{{{} keys}}", m.len())),
                    Value::Array(a) => parts.push(format!("[{} items]", a.len())),
                }
            }
            if arr.len() > 8 {
                parts.push(format!("... (+{} more)", arr.len() - 8));
            }
            parts.join(", ")
        }
        Value::Object(map) => {
            let keys: Vec<&str> = map.keys().take(6).map(String::as_str).collect();
            if map.len() > 6 {
                format!(
                    "{{{} keys: {}, ... (+{} more)}}",
                    map.len(),
                    keys.join(", "),
                    map.len() - 6
                )
            } else {
                format!("{{{} keys: {}}}", map.len(), keys.join(", "))
            }
        }
    };
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_CELL_CHARS {
        collapsed
    } else {
        let mut s: String = collapsed.chars().take(MAX_CELL_CHARS - 1).collect();
        s.push('…');
        s
    }
}

fn escape_md_cell(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

/// Project a parsed JSON [`Value`] through validated `--fields` selectors, enforcing
/// `MAX_VIEW_NODE_VISITS` and emitting structural omission metadata that survives wire cuts.
pub(crate) fn project_json_fields(
    val: &Value,
    options: &ExtractOptions,
    input_too_large: bool,
) -> ExtractedDocumentDraft {
    let is_md = options.format == OutputFormat::Markdown;
    let mut budget = VisitBudget::new();
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut unmatched: Vec<String> = Vec::new();
    let mut any_scalar_capped = false;
    let mut covered_top_keys: HashSet<&str> = HashSet::new();

    for path in &options.fields {
        if let Some(FieldSegment::Key(top)) = path.segments.first() {
            covered_top_keys.insert(top.as_str());
        }
        let mut matches = Vec::new();
        let mut scalar_capped = false;
        collect_matches(
            val,
            &path.segments,
            &mut budget,
            &mut matches,
            &mut scalar_capped,
        );
        any_scalar_capped |= scalar_capped;
        if matches.is_empty() {
            unmatched.push(path.raw.clone());
        } else if matches.len() == 1 && !scalar_capped {
            rows.push((path.raw.clone(), format_field_value(matches[0])));
        } else {
            let mut rendered: Vec<String> = matches.iter().map(|v| format_field_value(v)).collect();
            if scalar_capped {
                rendered.push(format!("... (capped at {MAX_WILDCARD_SCALARS} values)"));
            }
            rows.push((path.raw.clone(), rendered.join("; ")));
        }
    }

    let (omitted_fields, total_omitted_top_keys) = match val.as_object() {
        Some(map) => {
            let all_omitted: Vec<String> = map
                .keys()
                .filter(|k| !covered_top_keys.contains(k.as_str()))
                .cloned()
                .collect();
            let total = all_omitted.len();
            let capped: Vec<String> = all_omitted
                .into_iter()
                .take(MAX_OMITTED_FIELD_NAMES)
                .collect();
            (capped, total)
        }
        None => (Vec::new(), 0),
    };

    let mut out = String::new();
    if is_md {
        out.push_str("# JSON Fields\n\n");
        if rows.is_empty() {
            out.push_str("_No requested fields matched._\n");
        } else {
            out.push_str("| Field | Value |\n| --- | --- |\n");
            for (field, value) in &rows {
                out.push_str(&format!(
                    "| {} | {} |\n",
                    escape_md_cell(field),
                    escape_md_cell(value)
                ));
            }
        }
    } else if rows.is_empty() {
        out.push_str("(no requested fields matched)\n");
    } else {
        for (field, value) in &rows {
            out.push_str(&format!("{field}: {value}\n"));
        }
    }

    let mut warning_parts = Vec::new();
    if input_too_large {
        warning_parts.push(
            "JSON input exceeded 4 MiB extraction cap; results may be incomplete".to_string(),
        );
    }
    if !unmatched.is_empty() {
        warning_parts.push(format!("unmatched fields: {}", unmatched.join(", ")));
    }
    if budget.exhausted {
        warning_parts.push(format!(
            "field traversal hit {MAX_VIEW_NODE_VISITS}-node visit bound"
        ));
    }
    if any_scalar_capped {
        warning_parts.push(format!(
            "wildcard selector capped at {MAX_WILDCARD_SCALARS} values"
        ));
    }
    if total_omitted_top_keys > 0 {
        let full_hint = match options.source_access {
            SourceAccess::OriginalBytes => {
                "use scope=full (bounded 4 MiB input / 2 MiB output) or raw bytes for unprojected JSON"
            }
            _ => "use scope=full (bounded 4 MiB input / 2 MiB output) for unprojected JSON",
        };
        let preview = if total_omitted_top_keys > omitted_fields.len() {
            format!(
                "{}, ... (+{} more)",
                omitted_fields.join(", "),
                total_omitted_top_keys - omitted_fields.len()
            )
        } else {
            omitted_fields.join(", ")
        };
        warning_parts.push(format!(
            "projected {} field selector(s); omitted {total_omitted_top_keys} top-level key(s) ({preview}); {full_hint}",
            options.fields.len()
        ));
    }

    let truncated = input_too_large
        || total_omitted_top_keys > 0
        || budget.exhausted
        || any_scalar_capped
        || !unmatched.is_empty();
    let mut doc = ExtractedDocument::plain(None, out.trim_end().to_owned(), truncated);
    if !warning_parts.is_empty() {
        doc.warning = Some(warning_parts.join("; "));
    }
    doc.omitted_fields = omitted_fields;
    doc.mark_incomplete_if(input_too_large, CompletenessFlags::UPSTREAM_CLIPPED);
    doc.mark_incomplete_if(
        budget.exhausted || any_scalar_capped || total_omitted_top_keys > 0,
        CompletenessFlags::ALTERNATE_SUBSET,
    );
    doc.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dot_index_and_wildcard_selectors_and_rejects_invalid() {
        let parsed =
            parse_fields_arg("info.version, versions.0.num, affected[*].package.name").unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(
            parsed[0].segments,
            vec![
                FieldSegment::Key("info".into()),
                FieldSegment::Key("version".into())
            ]
        );
        assert_eq!(
            parsed[1].segments,
            vec![
                FieldSegment::Key("versions".into()),
                FieldSegment::Index(0),
                FieldSegment::Key("num".into())
            ]
        );
        assert_eq!(
            parsed[2].segments,
            vec![
                FieldSegment::Key("affected".into()),
                FieldSegment::Wildcard,
                FieldSegment::Key("package".into()),
                FieldSegment::Key("name".into())
            ]
        );
        assert!(parse_fields_arg("").is_err());
        assert!(parse_fields_arg("a..b").is_err());
        assert!(parse_fields_arg("a[0]").is_err());
        let too_many = (0..33)
            .map(|i| format!("k{i}"))
            .collect::<Vec<_>>()
            .join(",");
        assert!(parse_fields_arg(&too_many).is_err());
    }

    #[test]
    fn wildcard_projection_enforces_visit_budget_on_adversarial_null_cube() {
        // 30 * 30 * 30 = 27,000 null leaves:
        // 1) Matching selector hits the 64-scalar cap quickly.
        let inner = Value::Array(vec![Value::Null; 30]);
        let mid = Value::Array(vec![inner; 30]);
        let root = serde_json::json!({ "cube": vec![mid; 30], "keep": "ok" });
        let capped_opts = ExtractOptions {
            fields: parse_fields_arg("cube[*][*][*],keep").unwrap(),
            ..Default::default()
        };
        let capped_doc =
            project_json_fields(&root, &capped_opts, false).finalize(&capped_opts, false);
        assert!(capped_doc.truncated);
        assert!(capped_doc
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("capped at 64 values")));

        // 2) Non-matching deep wildcard fan-out hits MAX_VIEW_NODE_VISITS (8,192) instead of 27k.
        let dos_opts = ExtractOptions {
            fields: parse_fields_arg("cube[*][*][*].missing,keep").unwrap(),
            ..Default::default()
        };
        let dos_doc = project_json_fields(&root, &dos_opts, false).finalize(&dos_opts, false);
        assert!(dos_doc.truncated);
        assert!(dos_doc
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("8192-node visit bound")));
    }
}
