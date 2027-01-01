//! A bounded, single-document YAML input for the existing OpenAPI renderer.
//! The parser owns YAML syntax. Accept a JSON-compatible tree only, before
//! resolving any references. Unsupported YAML stays readable as source text.
use super::json::{Object, Value};
use super::{
    data, openapi::Specification, ExtractOptions, ExtractedDocument, ExtractedDocumentDraft,
    ExtractionScope, OutputFormat,
};
use yaml_rust2::{
    parser::{Event, Parser},
    scanner::TScalarStyle,
    Yaml,
};

const MAX_DEPTH: usize = 32;
const MAX_EVENTS: usize = 65_536;
const MAX_SCALAR: usize = 128 * 1024;

pub(super) fn is_source(mime: Option<&str>, path: &str, body: &str) -> bool {
    match mime {
        Some(
            "application/yaml"
            | "application/x-yaml"
            | "text/yaml"
            | "text/x-yaml"
            | "application/vnd.oai.openapi",
        ) => true,
        Some(s) if s.ends_with("+yaml") => true,
        None | Some("text/plain" | "application/octet-stream") => {
            (super::ends_with_ascii_ignore_case(path.as_bytes(), b".yaml")
                || super::ends_with_ascii_ignore_case(path.as_bytes(), b".yml"))
                && !super::has_positive_html_prefix(body.as_bytes(), None)
        }
        _ => false,
    }
}

pub(super) fn extract(body: &str, options: &ExtractOptions) -> ExtractedDocumentDraft {
    let raw =
        || ExtractedDocumentDraft::literal(ExtractedDocument::plain(None, body.to_owned(), false));
    // Literal searches inspect the complete source, including vendor keys,
    // comments and examples that do not belong to the operation summary.
    if options.format == OutputFormat::Html
        || options.find.is_some()
        || (options.scope == ExtractionScope::Full && options.sections.is_empty())
        || body.len() > data::MAX_DATA_EXTRACT_BYTES
        || !(body.contains("openapi") || body.contains("swagger"))
    {
        return raw();
    }
    let Some(value) = single_document(body) else {
        return raw();
    };
    let Some(api) = Specification::detect(&value) else {
        return raw();
    };
    if api.title().is_none()
        || !value["paths"]
            .as_object()
            .is_some_and(|paths| paths.keys().any(|p| p.starts_with('/')))
    {
        return raw();
    }
    data::project_openapi(api, options, "YAML", false)
}

enum Frame {
    Sequence(Vec<Value<'static>>),
    Mapping(Object<'static>, Option<String>),
}

fn scalar(s: String, style: TScalarStyle) -> Option<Value<'static>> {
    if style != TScalarStyle::Plain {
        return Some(Value::String(s.into()));
    }
    Some(match Yaml::from_str(&s) {
        Yaml::String(_) => Value::String(s.into()),
        Yaml::Integer(n) => Value::Number(n.into()),
        Yaml::Boolean(v) => Value::Bool(v),
        Yaml::Null => Value::Null,
        Yaml::Real(_) => Value::Number(s.parse().ok()?),
        _ => return None,
    })
}

fn single_document(body: &str) -> Option<Value<'static>> {
    let mut parser = Parser::new_from_str(body.trim_start_matches('\u{feff}'));
    let mut next = || parser.next_token().ok().map(|(event, _)| event);
    if next()? != Event::StreamStart || next()? != Event::DocumentStart {
        return None;
    }
    let mut stack: Vec<Frame> = Vec::new();
    for _ in 0..MAX_EVENTS {
        let value = match next()? {
            Event::SequenceStart(0, None) if stack.len() < MAX_DEPTH => {
                stack.push(Frame::Sequence(Vec::new()));
                continue;
            }
            Event::MappingStart(0, None) if stack.len() < MAX_DEPTH => {
                stack.push(Frame::Mapping(Object::new(), None));
                continue;
            }
            Event::SequenceEnd => {
                let Frame::Sequence(elements) = stack.pop()? else {
                    return None;
                };
                Value::Array(elements)
            }
            Event::MappingEnd => {
                let Frame::Mapping(fields, None) = stack.pop()? else {
                    return None;
                };
                Value::Object(fields)
            }
            Event::Scalar(s, style, 0, None) if s.len() <= MAX_SCALAR => {
                if let Some(Frame::Mapping(fields, key @ None)) = stack.last_mut() {
                    // Response status codes are string keys even when written
                    // as 200. Do not collapse duplicates or interpret merges.
                    if s.is_empty() || s == "<<" || fields.contains_key(s.as_str()) {
                        return None;
                    }
                    *key = Some(s);
                    continue;
                }
                scalar(s, style)?
            }
            // No tags, anchors, aliases, implicit merges or partial trees.
            _ => return None,
        };
        match stack.last_mut() {
            Some(Frame::Mapping(fields, key)) => {
                fields.insert(key.take()?.into(), value);
            }
            Some(Frame::Sequence(values)) => values.push(value),
            None => {
                return (next()? == Event::DocumentEnd && next()? == Event::StreamEnd)
                    .then_some(value)
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    const SPEC: &str = "openapi: 3.0.3\ninfo: {title: Queue API, version: 1.0.0}\npaths:\n  /v1/jobs:\n    get:\n      summary: |\n        Inspect pending jobs\n      parameters:\n        - {name: limit, in: query, required: true, schema: {type: integer}}\n      responses:\n        200: {description: 'Job: pending'}\n# only-in-comment\n";

    #[test]
    fn yaml_and_json_share_operation_rendering_and_section_selection() {
        for options in [
            ExtractOptions::default(),
            ExtractOptions {
                sections: vec!["GET /v1/jobs".to_owned()],
                ..Default::default()
            },
            ExtractOptions {
                outline: true,
                ..Default::default()
            },
        ] {
            let json = serde_json::to_string(&single_document(SPEC).unwrap()).unwrap();
            let expected =
                data::extract_structured_data_draft(&json, data::DataFormat::Json, &options);
            let output = extract(SPEC, &options);
            assert_eq!(output.document.content, expected.document.content);
            assert!(output.document.content.contains("GET /v1/jobs"));
        }
        let doc = extract(SPEC, &ExtractOptions::default()).document;
        for claim in ["Inspect pending jobs", "200", "Job: pending", "limit"] {
            assert!(doc.content.contains(claim), "{}", doc.content);
        }
    }

    #[test]
    fn unknown_yaml_is_literal_and_unsupported_constructs_never_partially_project() {
        let deep = format!(
            "extra: {}x{}\n",
            "[".repeat(MAX_DEPTH),
            "]".repeat(MAX_DEPTH)
        );
        let wide = format!("extra: [{}]\n", "x,".repeat(MAX_EVENTS));
        let long = format!("extra: {}\n", "x".repeat(MAX_SCALAR + 1));
        for suffix in [
            "info: {title: Duplicate}\n",
            "extra: &a [1]\nagain: *a\n",
            "extra: !!str 10\n",
            "extra: {<<: {name: Jane}}\n",
            "extra: {200: first, '200': second}\n",
            "extra: [.inf]\n",
            "extra: [unfinished\n",
            "---\nsecond: file\n",
            &deep,
            &wide,
            &long,
        ] {
            let source = format!("{SPEC}{suffix}");
            assert!(
                single_document(&source).is_none(),
                "{}",
                suffix.chars().take(60).collect::<String>()
            );
            assert_eq!(
                extract(&source, &ExtractOptions::default())
                    .document
                    .content,
                source
            );
        }
        for body in [
            "openapi: 3.0.0\npaths: {build: string}\n",
            "service: queue\n",
        ] {
            assert_eq!(
                extract(body, &ExtractOptions::default()).document.content,
                body
            );
        }
    }

    #[test]
    fn yaml_full_source_and_find_include_unprojected_facts() {
        let url = ::url::Url::parse("https://example.org/api.YML").unwrap();
        let options = ExtractOptions {
            scope: ExtractionScope::Full,
            format: OutputFormat::Text,
            ..Default::default()
        };
        let source = super::super::extract_document_bytes(
            SPEC.as_bytes(),
            &url,
            Some("application/yaml"),
            &options,
        )
        .unwrap();
        assert_eq!(source.content, SPEC);
        let options = ExtractOptions {
            find: Some("only-in-comment".into()),
            ..Default::default()
        };
        let found = super::super::extract_document_bytes(
            SPEC.as_bytes(),
            &url,
            Some("text/plain"),
            &options,
        )
        .unwrap();
        assert!(found.content.contains("only-in-comment"));
        assert!(!found.find_result.unwrap().certified_absent);
        assert!(!is_source(Some("text/html"), "/x.yaml", SPEC));
        assert!(!is_source(None, "/x.yaml", "<html><p>hello</p></html>"));
    }
}
