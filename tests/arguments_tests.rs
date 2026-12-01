//! Docs/16 gates 3 and 4: the canonical MCP input schemas accept exactly the arguments the
//! MCP parser accepts, and every shared rule reads the same on both surfaces.

mod common;

use common::schema_accepts;
use pleb::arguments::{CdpEndpoint, ValidationContext};
use pleb::mcp::plan_tool_call;
use pleb::schema::{contract_catalog, SchemaOperation};
use serde_json::{json, Map, Value};

const URL: &str = "https://example.com/manual";

/// CDP configured as a loopback page, no proxy: the context of gate 3.
fn context() -> ValidationContext {
    ValidationContext {
        cdp_endpoint: Some(CdpEndpoint::LoopbackPage),
        proxy: false,
    }
}

/// Arguments built from `fields`, omitting the absent ones.
fn arguments(fields: &[(&str, Option<Value>)]) -> Map<String, Value> {
    fields
        .iter()
        .filter_map(|(name, value)| Some(((*name).to_owned(), value.clone()?)))
        .collect()
}

/// Cases on which the canonical schema of `operation` and the MCP parser of `tool` disagree.
fn disagreements(
    tool: &str,
    operation: SchemaOperation,
    cases: &[Map<String, Value>],
) -> Vec<String> {
    let catalog = contract_catalog(operation);
    let schema = &catalog["mcp_input"];
    cases
        .iter()
        .filter_map(|case| {
            let instance = Value::Object(case.clone());
            let schema_accepted = schema_accepts(schema, schema, &instance);
            let parsed = plan_tool_call(tool, case, &context());
            (schema_accepted != parsed.is_ok()).then(|| {
                format!(
                    "{instance}: schema {}, parser {}",
                    if schema_accepted {
                        "accepts"
                    } else {
                        "rejects"
                    },
                    parsed
                        .err()
                        .map_or("accepts".to_owned(), |error| error.to_string())
                )
            })
        })
        .collect()
}

fn assert_agreement(family: &str, problems: Vec<String>) {
    assert!(
        problems.is_empty(),
        "{family}: {} disagreements, first:\n{}",
        problems.len(),
        problems[..problems.len().min(12)].join("\n")
    );
}

/// Every combination of the projection dimensions, as `(name, value)` fields.
fn projection_cases(formats: &[&str]) -> Vec<Vec<(&'static str, Option<Value>)>> {
    let mut cases = Vec::new();
    for format in formats {
        for focus in [None, Some(json!("rate limits"))] {
            for sections in [
                None,
                Some(json!(["Intro"])),
                Some(json!(["Intro", "Usage"])),
            ] {
                for outline in [None, Some(json!(false)), Some(json!(true))] {
                    for offset in [None, Some(json!(0)), Some(json!(1))] {
                        cases.push(vec![
                            ("format", Some(json!(format))),
                            ("focus", focus.clone()),
                            ("sections", sections.clone()),
                            ("outline", outline.clone()),
                            ("offset", offset.clone()),
                        ]);
                    }
                }
            }
        }
    }
    cases
}

/// Gate 3, projection family: `format` × `focus` × `sections` × `outline` × `offset` on a
/// single fetch, an offline extraction, and a `requests` item under a shared `format`.
#[test]
fn projection_schema_agrees_with_validation() {
    let fetch: Vec<_> = projection_cases(&["markdown", "html", "text", "axtree"])
        .into_iter()
        .map(|mut fields| {
            fields.push(("url", Some(json!(URL))));
            arguments(&fields)
        })
        .collect();
    let extract: Vec<_> = projection_cases(&["markdown", "html", "text"])
        .into_iter()
        .map(|mut fields| {
            fields.push(("content", Some(json!("# Intro\n\nText\n\n# Usage\n\nMore"))));
            arguments(&fields)
        })
        .collect();
    let requests: Vec<_> = projection_cases(&["markdown", "html", "text"])
        .into_iter()
        .filter(|fields| {
            fields
                .iter()
                .any(|(name, value)| *name == "offset" && value.is_none())
        })
        .map(|fields| {
            let (format, item): (Vec<_>, Vec<_>) =
                fields.into_iter().partition(|(name, _)| *name == "format");
            let mut item = arguments(&item);
            item.insert("url".into(), json!(URL));
            let mut case = arguments(&format);
            case.insert("requests".into(), json!([item]));
            case
        })
        .collect();
    assert_eq!(fetch.len() + extract.len() + requests.len(), 216 + 162 + 54);
    let mut problems = disagreements("pleb_fetch", SchemaOperation::Fetch, &fetch);
    problems.extend(disagreements(
        "pleb_extract",
        SchemaOperation::Extract,
        &extract,
    ));
    problems.extend(disagreements(
        "pleb_fetch",
        SchemaOperation::Fetch,
        &requests,
    ));
    assert_agreement("projection", problems);
}

/// Gate 3, acquisition family: target mode × `format` × `render` × `reveal` × `scroll` ×
/// `resources` × `stage_resources` × `source` × `robots`.
#[test]
fn acquisition_schema_agrees_with_validation() {
    let targets = [
        vec![("url", json!(URL))],
        vec![("no_navigate", json!(true))],
        vec![("no_navigate", json!(true)), ("url", json!(URL))],
        vec![("urls", json!([URL]))],
        vec![("requests", json!([{"url": URL}]))],
    ];
    let mut cases = Vec::new();
    for target in &targets {
        for format in ["markdown", "html", "text", "axtree"] {
            for render in ["auto", "cef", "cdp", "cronet"] {
                for reveal in ["none", "tabs", "disclosures", "all"] {
                    for scroll in [None, Some(json!(0)), Some(json!(1))] {
                        for resources in ["none", "manifest", "transcripts", "diagrams", "all"] {
                            for stage_resources in [None, Some(json!(["r_01234567"]))] {
                                for source in ["auto", "negotiate", "literal"] {
                                    for robots in ["ignore", "respect"] {
                                        let mut fields: Vec<_> = target
                                            .iter()
                                            .map(|(name, value)| (*name, Some(value.clone())))
                                            .collect();
                                        fields.extend([
                                            ("format", Some(json!(format))),
                                            ("render", Some(json!(render))),
                                            ("reveal", Some(json!(reveal))),
                                            ("scroll", scroll.clone()),
                                            ("resources", Some(json!(resources))),
                                            ("stage_resources", stage_resources.clone()),
                                            ("source", Some(json!(source))),
                                            ("robots", Some(json!(robots))),
                                        ]);
                                        cases.push(arguments(&fields));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    assert_eq!(cases.len(), 5 * 4 * 4 * 4 * 3 * 5 * 2 * 3 * 2);
    let accepted = cases
        .iter()
        .filter(|case| plan_tool_call("pleb_fetch", case, &context()).is_ok())
        .count();
    assert!(
        accepted > 0 && accepted < cases.len(),
        "{accepted} accepted"
    );
    assert_agreement(
        "acquisition",
        disagreements("pleb_fetch", SchemaOperation::Fetch, &cases),
    );
}
