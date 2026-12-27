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
fn arguments(fields: Vec<(&str, Option<Value>)>) -> Map<String, Value> {
    fields
        .into_iter()
        .filter_map(|(name, value)| Some((name.to_owned(), value?)))
        .collect()
}

/// Whether `value` contains `null` or an empty array, which the MCP parser treats as absent
/// and the canonical schema, describing canonical input, may reject.
fn has_absent_value(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(items) => items.is_empty() || items.iter().any(has_absent_value),
        Value::Object(object) => object.values().any(has_absent_value),
        _ => false,
    }
}

/// Canonical inputs must agree. For absent-valued parameters the schema may be stricter.
/// Return the parser verdict so the matrix can count successes without parsing twice.
fn check_case(
    tool: &str,
    schema: &Value,
    case: Map<String, Value>,
    problems: &mut Vec<String>,
) -> bool {
    let parsed = plan_tool_call(tool, &case, &context());
    let instance = Value::Object(case);
    let schema_accepted = schema_accepts(schema, schema, &instance);
    let agrees = if has_absent_value(&instance) {
        !schema_accepted || parsed.is_ok()
    } else {
        schema_accepted == parsed.is_ok()
    };
    if !agrees {
        problems.push(format!(
            "{instance}: schema {}, parser {}",
            if schema_accepted {
                "accepts"
            } else {
                "rejects"
            },
            parsed
                .as_ref()
                .err()
                .map_or("accepts".to_owned(), |error| error.to_string())
        ));
    }
    parsed.is_ok()
}

fn assert_agreement(family: &str, problems: Vec<String>) {
    assert!(
        problems.is_empty(),
        "{family}: {} disagreements, first:\n{}",
        problems.len(),
        problems[..problems.len().min(12)].join("\n")
    );
}

/// Every combination of the projection dimensions, as `(name, value)` fields. `null` and
/// `[]` stand for absent values, as on the MCP surface.
fn projection_cases(formats: &[&str]) -> Vec<Vec<(&'static str, Option<Value>)>> {
    let mut cases = Vec::new();
    let formats = formats
        .iter()
        .map(|format| Some(json!(format)))
        .chain([None, Some(Value::Null)]);
    for format in formats {
        for focus in [None, Some(Value::Null), Some(json!("rate limits"))] {
            for find in [
                None,
                Some(Value::Null),
                Some(json!([])),
                Some(json!(["rate limits"])),
            ] {
                for sections in [
                    None,
                    Some(Value::Null),
                    Some(json!([])),
                    Some(json!(["Intro"])),
                    Some(json!(["Intro", "Usage"])),
                ] {
                    for outline in [
                        None,
                        Some(Value::Null),
                        Some(json!(false)),
                        Some(json!(true)),
                    ] {
                        for metadata_only in [None, Some(json!(false)), Some(json!(true))] {
                            for offset in [None, Some(Value::Null), Some(json!(0)), Some(json!(1))]
                            {
                                cases.push(vec![
                                    ("format", format.clone()),
                                    ("focus", focus.clone()),
                                    ("find", find.clone()),
                                    ("sections", sections.clone()),
                                    ("outline", outline.clone()),
                                    ("metadata_only", metadata_only.clone()),
                                    ("offset", offset.clone()),
                                ]);
                            }
                        }
                    }
                }
            }
        }
    }
    cases
}

/// Gate 3, projection family: `format` × `focus` × `find` × `sections` × `outline` ×
/// `metadata_only` × `offset` on a single fetch, an offline extraction, and a `requests`
/// item under a shared `format`.
#[test]
fn projection_schema_agrees_with_validation() {
    let fetch: Vec<_> = projection_cases(&["markdown", "html", "text"])
        .into_iter()
        .map(|mut fields| {
            fields.push(("url", Some(json!(URL))));
            arguments(fields)
        })
        .collect();
    let inputs = [
        vec![("content", Some(json!("# Intro\n\nText\n\n# Usage\n\nMore")))],
        vec![
            ("content", Some(Value::Null)),
            ("artifact_path", Some(json!("manual.pdf"))),
        ],
        vec![("content", Some(Value::Null))],
    ];
    let extract: Vec<_> = projection_cases(&["markdown", "html", "text"])
        .into_iter()
        .flat_map(|fields| {
            inputs.iter().map(move |input| {
                let mut fields = fields.clone();
                fields.extend(input.iter().cloned());
                arguments(fields)
            })
        })
        .collect();
    let requests: Vec<_> = projection_cases(&["markdown", "html", "text"])
        .into_iter()
        .filter(|fields| {
            fields
                .iter()
                .any(|(name, value)| *name == "offset" && value.is_none())
                && fields.iter().any(|(name, value)| {
                    *name == "format" && value.as_ref().is_none_or(|value| !value.is_null())
                })
        })
        .map(|fields| {
            let (format, item): (Vec<_>, Vec<_>) =
                fields.into_iter().partition(|(name, _)| *name == "format");
            let mut item = arguments(item);
            item.insert("url".into(), json!(URL));
            let mut case = arguments(format);
            case.insert("requests".into(), json!([item]));
            case
        })
        .collect();
    assert_eq!(
        fetch.len() + extract.len() + requests.len(),
        5 * 2880 + 3 * 5 * 2880 + 4 * 720
    );
    let mut problems = Vec::new();
    let fetch_schema = &contract_catalog(SchemaOperation::Fetch)["mcp_input"];
    for case in fetch.into_iter().chain(requests) {
        check_case("pleb_fetch", fetch_schema, case, &mut problems);
    }
    let extract_schema = &contract_catalog(SchemaOperation::Extract)["mcp_input"];
    for case in extract {
        check_case("pleb_extract", extract_schema, case, &mut problems);
    }
    for selector in [
        json!("tables"),
        json!("2:1"),
        json!("0:1"),
        json!("1:0"),
        json!("12345:2"),
        json!("2:3:4"),
        json!(""),
        json!(null),
    ] {
        for extra in [
            json!({}),
            json!({"format":"markdown"}),
            json!({"format":"text"}),
            json!({"format":"html"}),
            json!({"focus":"region"}),
            json!({"find":"region"}),
            json!({"sections":["A"]}),
            json!({"outline":true}),
            json!({"metadata_only":true}),
            json!({"offset":1}),
            json!({"offset":0,"max_bytes":8}),
        ] {
            let mut case = extra.as_object().unwrap().clone();
            case.insert("structure".to_owned(), selector.clone());
            case.insert("url".to_owned(), json!(URL));
            check_case("pleb_fetch", fetch_schema, case.clone(), &mut problems);
            case.insert("content".to_owned(), json!("Example"));
            check_case("pleb_extract", extract_schema, case, &mut problems);
        }
        check_case(
            "pleb_fetch",
            fetch_schema,
            json!({"requests":[{"url":URL}],"structure":selector})
                .as_object()
                .unwrap()
                .clone(),
            &mut problems,
        );
        check_case(
            "pleb_fetch",
            fetch_schema,
            json!({"requests":[{"url":URL,"structure":selector}]})
                .as_object()
                .unwrap()
                .clone(),
            &mut problems,
        );
    }
    assert_agreement("projection", problems);
}

/// Gate 3, acquisition family: target mode × `format` × `render` × `reveal` × `scroll` ×
/// `resources` × `stage_resources` × `source` × `robots`. `reveal` takes part in no rule, and
/// `transcripts` and `diagrams` follow every rule `all` follows, so each has two
/// representatives; `null` and `[]` stand for absent values.
fn check_acquisition(targets: [Vec<(&str, Value)>; 3]) {
    let schema = &contract_catalog(SchemaOperation::Fetch)["mcp_input"];
    let mut problems = Vec::new();
    let mut checked = 0;
    let mut accepted = 0;
    for target in targets {
        for format in ["markdown", "html", "text"] {
            for render in [
                json!("auto"),
                json!("cef"),
                json!("cdp"),
                json!("cronet"),
                Value::Null,
            ] {
                for reveal in ["none", "all"] {
                    for scroll in [None, Some(Value::Null), Some(json!(0)), Some(json!(1))] {
                        for resources in ["none", "manifest", "all"] {
                            for stage_resources in [
                                None,
                                Some(Value::Null),
                                Some(json!([])),
                                Some(json!(["r_01234567"])),
                            ] {
                                for source in ["auto", "negotiate", "literal"] {
                                    for robots in ["ignore", "respect"] {
                                        let mut fields: Vec<_> = target
                                            .iter()
                                            .map(|(name, value)| (*name, Some(value.clone())))
                                            .collect();
                                        fields.extend([
                                            ("format", Some(json!(format))),
                                            ("render", Some(render.clone())),
                                            ("reveal", Some(json!(reveal))),
                                            ("scroll", scroll.clone()),
                                            ("resources", Some(json!(resources))),
                                            ("stage_resources", stage_resources.clone()),
                                            ("source", Some(json!(source))),
                                            ("robots", Some(json!(robots))),
                                        ]);
                                        checked += 1;
                                        if check_case(
                                            "pleb_fetch",
                                            schema,
                                            arguments(fields),
                                            &mut problems,
                                        ) {
                                            accepted += 1;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    assert_eq!(checked, 3 * 3 * 5 * 2 * 4 * 3 * 4 * 3 * 2);
    assert!(accepted > 0 && accepted < checked, "{accepted} accepted");
    assert_agreement("acquisition", problems);
}

// Let the test runner schedule independent target modes within its thread budget.
#[test]
fn acquisition_schema_agrees_with_validation_single() {
    check_acquisition([
        vec![("url", json!(URL))],
        vec![
            ("url", json!(URL)),
            ("urls", Value::Null),
            ("requests", json!([])),
        ],
        vec![("url", Value::Null)],
    ]);
}

#[test]
fn acquisition_schema_agrees_with_validation_no_navigate() {
    check_acquisition([
        vec![("no_navigate", json!(true))],
        vec![("no_navigate", json!(true)), ("url", json!(URL))],
        vec![("no_navigate", json!(true)), ("url", Value::Null)],
    ]);
}

#[test]
fn acquisition_schema_agrees_with_validation_batch() {
    check_acquisition([
        vec![("urls", json!([URL]))],
        vec![
            ("urls", json!([URL])),
            ("url", Value::Null),
            ("expected_sha256", Value::Null),
        ],
        vec![("requests", json!([{"url": URL, "sections": null}]))],
    ]);
}

/// MCP spelling of `message` translated to command-line spelling for `surface`:
/// `'max_bytes'` becomes `--max-bytes` and `render="cronet"` becomes `--render cronet`.
fn command_line_spelling(message: &str, surface: pleb::arguments::Surface) -> String {
    message
        .split(' ')
        .map(|word| {
            let core = word.trim_end_matches([',', ';']);
            let rest = &word[core.len()..];
            let identifier = |text: &str| {
                !text.is_empty()
                    && text
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
            };
            if let Some(name) = core
                .strip_prefix('\'')
                .and_then(|core| core.strip_suffix('\''))
                .filter(|name| identifier(name))
            {
                return format!("{}{rest}", surface.parameter(name));
            }
            if let Some((name, value)) = core
                .split_once("=\"")
                .and_then(|(name, value)| Some((name, value.strip_suffix('"')?)))
                .filter(|(name, _)| identifier(name))
            {
                return format!("{}{rest}", surface.setting(name, value));
            }
            word.to_owned()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Rule sites in the shared validators, counted from source so a new rule needs a case below.
fn rule_sites() -> usize {
    let source = |rel: &str| {
        std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)).unwrap()
    };
    let extract_mod = source("src/extract/mod.rs");
    // `excluded` in `check_projection` is a closure that builds one rule per call.
    source("src/arguments/document.rs")
        .matches("ArgumentError::rule(")
        .count()
        + extract_mod.matches("ArgumentError::rule(").count()
        - 1
        + extract_mod.matches("return excluded(").count()
        + source("src/arguments/fetch.rs")
            .matches("ArgumentError::rule(")
            .count()
        + source("src/arguments/extract.rs")
            .matches("ArgumentError::rule(")
            .count()
}

/// Gate 4: every rule the shared validators can raise renders identically on the command
/// line and over MCP except for parameter spelling.
#[test]
fn every_shared_rule_differs_across_surfaces_only_in_parameter_spelling() {
    use clap::Parser;
    use pleb::arguments::Surface;
    use pleb::cli::{Cli, Command};
    use pleb::mcp::ToolCallError;

    let loopback = context();
    let proxy = ValidationContext {
        proxy: true,
        ..loopback
    };
    let browser = ValidationContext {
        cdp_endpoint: Some(CdpEndpoint::Other),
        proxy: false,
    };
    let seven_kinds = vec!["diagram"; 7];
    let seventeen_sections: Vec<String> = (0..17).map(|index| format!("S{index}")).collect();
    let many_sections: Vec<&str> = seventeen_sections
        .iter()
        .flat_map(|section| ["--section", section.as_str()])
        .collect();
    let many_kinds: Vec<&str> = seven_kinds
        .iter()
        .flat_map(|kind| ["--resource-kind", kind])
        .collect();
    let passive = ["--render", "cdp", "--no-navigate"];
    let cases: Vec<(Vec<&str>, Value, ValidationContext, &str)> = vec![
        (
            many_kinds,
            json!({"resource_kinds": seven_kinds}),
            loopback,
            "--resource-kind accepts at most 6 kinds",
        ),
        (
            many_sections,
            json!({"sections": seventeen_sections}),
            loopback,
            "--section accepts at most 16 selectors",
        ),
        (
            vec!["--section", "A", "--section", "B", "--offset", "1"],
            json!({"sections": ["A", "B"], "offset": 1}),
            loopback,
            "--offset cannot be combined with more than one of --section",
        ),
        (
            vec!["--focus", "q", "--format", "html"],
            json!({"focus": "q", "format": "html"}),
            loopback,
            "--focus requires --format markdown or --format text",
        ),
        (
            vec!["--outline", "--format", "text"],
            json!({"outline": true, "format": "text"}),
            loopback,
            "--outline requires --format markdown",
        ),
        (
            vec!["--section", "A", "--format", "text"],
            json!({"sections": ["A"], "format": "text"}),
            loopback,
            "--section requires --format markdown",
        ),
        (
            vec!["--outline", "--focus", "q"],
            json!({"outline": true, "focus": "q"}),
            loopback,
            "--outline cannot be combined with --focus",
        ),
        (
            vec!["--outline", "--section", "A"],
            json!({"outline": true, "sections": ["A"]}),
            loopback,
            "--outline cannot be combined with --section",
        ),
        (
            vec!["--outline", "--offset", "1"],
            json!({"outline": true, "offset": 1}),
            loopback,
            "--outline cannot be combined with --offset",
        ),
        (
            vec!["--section", "A", "--focus", "q"],
            json!({"sections": ["A"], "focus": "q"}),
            loopback,
            "--section cannot be combined with --focus",
        ),
        (
            vec!["--offset", "1", "--focus", "q"],
            json!({"offset": 1, "focus": "q"}),
            loopback,
            "--offset cannot be combined with --focus",
        ),
        (
            vec!["--find", "q", "--format", "html"],
            json!({"find": "q", "format": "html"}),
            loopback,
            "--find requires --format markdown or --format text",
        ),
        (
            ["--find", "q"].repeat(9),
            json!({"find": vec!["q"; 9]}),
            loopback,
            "--find accepts at most 8 phrases",
        ),
        (
            vec!["--outline", "--find", "q"],
            json!({"outline": true, "find": "q"}),
            loopback,
            "--outline cannot be combined with --find",
        ),
        (
            vec!["--section", "A", "--find", "q"],
            json!({"sections": ["A"], "find": "q"}),
            loopback,
            "--section cannot be combined with --find",
        ),
        (
            vec!["--offset", "1", "--find", "q"],
            json!({"offset": 1, "find": "q"}),
            loopback,
            "--offset cannot be combined with --find",
        ),
        (
            vec!["--find", "q", "--focus", "r"],
            json!({"find": "q", "focus": "r"}),
            loopback,
            "--find cannot be combined with --focus",
        ),
        (
            vec!["--find", "q", "--metadata-only"],
            json!({"find": "q", "metadata_only": true}),
            loopback,
            "--find cannot be combined with --metadata-only",
        ),
        (
            [&passive[..], &["--scroll", "1"]].concat(),
            json!({"render": "cdp", "no_navigate": true, "scroll": 1}),
            loopback,
            "--no-navigate is passive and cannot be combined with --scroll",
        ),
        (
            vec!["--render", "cronet", "--scroll", "1"],
            json!({"render": "cronet", "scroll": 1}),
            loopback,
            "--scroll requires a browser renderer and cannot be combined with --render cronet",
        ),
        (
            vec!["--no-navigate"],
            json!({"no_navigate": true}),
            loopback,
            "--no-navigate requires --render cdp",
        ),
        (
            passive.to_vec(),
            json!({"render": "cdp", "no_navigate": true}),
            proxy,
            "--no-navigate cannot be combined with --proxy",
        ),
        (
            passive.to_vec(),
            json!({"render": "cdp", "no_navigate": true}),
            browser,
            "--no-navigate requires --cdp-url or PLEB_CDP_URL set to a ws://<loopback>/devtools/page/<id> endpoint",
        ),
        (
            [&passive[..], &["--source", "negotiate"]].concat(),
            json!({"render": "cdp", "no_navigate": true, "source": "negotiate"}),
            loopback,
            "--no-navigate is passive and cannot be combined with --source negotiate",
        ),
        (
            [&passive[..], &["--robots", "respect"]].concat(),
            json!({"render": "cdp", "no_navigate": true, "robots": "respect"}),
            loopback,
            "--no-navigate is passive and cannot be combined with --robots respect",
        ),
        (
            [&passive[..], &["--stage-resources", "r_01234567"]].concat(),
            json!({"render": "cdp", "no_navigate": true, "stage_resources": ["r_01234567"]}),
            loopback,
            "--no-navigate is passive and cannot be combined with --stage-resources",
        ),
        (
            [&passive[..], &["--resources", "all"]].concat(),
            json!({"render": "cdp", "no_navigate": true, "resources": "all"}),
            loopback,
            "--no-navigate is passive and cannot be combined with --resources all",
        ),
    ];

    let mut distinct = std::collections::BTreeSet::new();
    let mut check = |surfaces: (Surface, Surface),
                     command_line: pleb::arguments::ArgumentError,
                     tool: &str,
                     arguments: &Value,
                     context: &ValidationContext,
                     expected: &str| {
        let Err(ToolCallError::Arguments { surface, error }) =
            plan_tool_call(tool, arguments.as_object().unwrap(), context)
        else {
            panic!("{tool} accepted {arguments}");
        };
        assert_eq!(surface, surfaces.1);
        assert_eq!(error, command_line, "{expected}");
        let command_line = command_line.render(surfaces.0);
        let mcp = error.render(surfaces.1);
        assert_eq!(command_line, expected);
        assert_ne!(mcp, command_line);
        assert_eq!(
            command_line_spelling(&mcp, surfaces.0),
            command_line,
            "{mcp}"
        );
        distinct.insert(expected.to_owned());
    };

    for (flags, mut arguments, context, expected) in cases {
        let navigates = !flags.contains(&"--no-navigate");
        let line = ["pleb", "fetch"]
            .into_iter()
            .chain(flags)
            .chain(navigates.then_some(URL));
        let Command::Fetch {
            arguments: parsed, ..
        } = Cli::try_parse_from(line).unwrap().command
        else {
            unreachable!("fetch parses into Command::Fetch")
        };
        if navigates {
            arguments["url"] = json!(URL);
        }
        let error = parsed.validate(&context).unwrap_err();
        check(
            (Surface::CliFetch, Surface::McpFetch),
            error,
            "pleb_fetch",
            &arguments,
            &context,
            expected,
        );
    }

    let extract_cases = [
        (
            vec!["--structure", "tables", "--format", "text"],
            json!({"content":"# A","structure":"tables","format":"text"}),
            "--structure requires --format markdown",
        ),
        (
            vec!["--structure", "1:2", "--offset", "1"],
            json!({"content":"# A","structure":"1:2","offset":1}),
            "--structure cannot be combined with --offset",
        ),
        (
            vec!["--url", "https://user:secret@example.com/"],
            json!({"content": "# A", "url": "https://user:secret@example.com/"}),
            "--url must not contain userinfo credentials",
        ),
        (
            vec!["--outline", "--offset", "1"],
            json!({"content": "# A", "outline": true, "offset": 1}),
            "--outline cannot be combined with --offset",
        ),
    ];
    for (flags, arguments, expected) in extract_cases {
        let line = ["pleb", "extract"].into_iter().chain(flags);
        let Command::Extract {
            arguments: parsed, ..
        } = Cli::try_parse_from(line).unwrap().command
        else {
            unreachable!("extract parses into Command::Extract")
        };
        let error = parsed.validate().unwrap_err();
        check(
            (Surface::CliExtract, Surface::McpExtract),
            error,
            "pleb_extract",
            &arguments,
            &loopback,
            expected,
        );
    }

    // One message per rule site, and four for the passive-attach conflicts; the extract
    // projection case repeats a fetch message on the extract surfaces.
    assert_eq!(
        rule_sites(),
        27,
        "a shared rule was added or removed; cover it here"
    );
    assert_eq!(distinct.len(), rule_sites() + 3);
}
