//! Wave 2 (`docs/89` Track 2) verification suite:
//! - Universal branch-capped deep-object JSON distillation (`write_json_object`) + `--section` drill-down
//! - Minimal opt-in CLI `--fields` (dot/index/`[*]`, visit cap, `omitted_fields`, exit-6 conflicts, 0 B MCP growth)
//! - Escalation-only `structured_api` policy (`crates.io`, `osv.dev`, `@scope/pkg` `npmjs.com`),
//!   correlated Rust formatters, honest `RepresentationRelation`, and Stack Overflow feed rewrites

mod common;

use common::{PlebCmd, TempStateDir};
use pleb::extract::{
    extract_document, parse_fields_arg, CompletenessFlags, ExtractOptions, ExtractionScope,
    OutputFormat,
};
use pleb::fetch::{
    format_representation_line_for_strategy, format_representation_note_for_strategy,
    representation_relation, RepresentationRelation,
};
use pleb::policy::{resolve_feed_rewrite, resolve_spa_api_escalation, SpaApiKind};
use serde_json::json;
use url::Url;

#[test]
fn deep_json_distillation_collapses_bulky_branches_without_starving_siblings_and_section_drills_down(
) {
    let mut releases = serde_json::Map::new();
    for i in 1..=40 {
        releases.insert(
            format!("1.0.{i}"),
            json!([{"filename": format!("pkg-1.0.{i}.whl"), "size": 123456, "digests": {"sha256": "abc"}}]),
        );
    }
    let urls_arr: Vec<_> = (1..=12)
        .map(|i| {
            json!({
                "filename": format!("artifact-{i}.tar.gz"),
                "packagetype": "sdist",
                "python_version": "source",
                "size": 50000 + i,
                "url": format!("https://files.example.org/artifact-{i}.tar.gz"),
                "md5_digest": "deadbeef",
                "digests": {"sha256": format!("sha-{i}")}
            })
        })
        .collect();
    let payload = json!({
        "info": {
            "name": "example-lib",
            "version": "1.0.40",
            "summary": "Compact summary preserved ahead of bulky branches."
        },
        "releases": releases,
        "urls": urls_arr,
        "last_serial": 998877,
        "vulnerabilities": []
    })
    .to_string();

    let url = Url::parse("https://api.example.org/pypi/example-lib/json").unwrap();
    let clean = extract_document(
        &payload,
        &url,
        Some("application/json"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(
        clean.truncated,
        "collapsed branches must mark structural truncation"
    );
    assert!(clean.content.contains("example-lib"));
    assert!(clean.content.contains("998877"));
    assert!(
        clean.content.contains("object (40 keys")
            && clean.content.contains("inspect section \"releases\""),
        "bulky map must collapse with cardinality and section cue: {}",
        clean.content
    );
    assert!(
        clean.content.contains("array (12 items")
            && clean.content.contains("inspect section \"urls\""),
        "bulky sibling complex array must collapse with section cue: {}",
        clean.content
    );

    // `--section releases` expands the collapsed branch cleanly on demand.
    let drilled = extract_document(
        &payload,
        &url,
        Some("application/json"),
        &ExtractOptions {
            sections: vec!["releases".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        drilled.content.contains("1.0.40") && drilled.content.contains("pkg-1.0.40.whl"),
        "section drill-down must expand collapsed releases branch: {}",
        drilled.content
    );

    // `--scope full` keeps uncollapsed JSON bytes.
    let full = extract_document(
        &payload,
        &url,
        Some("application/json"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(full.content.contains("pkg-1.0.1.whl") && full.content.contains("pkg-1.0.40.whl"));
}

#[test]
fn fields_projection_reports_omitted_fields_unmatched_selectors_and_survives_max_bytes() {
    let payload = json!({
        "info": { "name": "requests", "version": "2.32.3", "license": "Apache-2.0" },
        "versions": [
            { "num": "2.32.3", "yanked": false },
            { "num": "2.32.2", "yanked": true }
        ],
        "affected": [
            { "package": { "name": "pkg-a" } },
            { "package": { "name": "pkg-b" } }
        ],
        "releases": { "1.0.0": [] },
        "urls": [],
        "extra_meta": "omitted"
    })
    .to_string();

    let url = Url::parse("https://api.example.org/pkg.json").unwrap();
    let fields = parse_fields_arg(
        "info.version, versions.0.num, affected[*].package.name, nonexistent.path",
    )
    .unwrap();
    let doc = extract_document(
        &payload,
        &url,
        Some("application/json"),
        &ExtractOptions {
            fields,
            max_bytes: Some(120),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(doc.truncated);
    assert!(doc
        .completeness
        .contains(CompletenessFlags::ALTERNATE_SUBSET));
    assert!(doc.omitted_fields.contains(&"releases".to_string()));
    assert!(doc.omitted_fields.contains(&"urls".to_string()));
    assert!(doc.omitted_fields.contains(&"extra_meta".to_string()));
    let warn = doc
        .warning
        .as_deref()
        .expect("omission warning must survive tight max_bytes");
    assert!(
        warn.contains("unmatched fields: nonexistent.path"),
        "{warn}"
    );
    assert!(warn.contains("omitted 3 top-level key(s)"), "{warn}");
    assert!(warn.contains("4 MiB input / 2 MiB output"), "{warn}");
}

#[test]
fn spa_api_and_stack_overflow_feed_policies_honor_allowlist_and_guards() {
    // 1. Escalation-only SPA API allowlist.
    let crates = resolve_spa_api_escalation(&Url::parse("https://crates.io/crates/serde").unwrap())
        .expect("crates.io escalation");
    assert_eq!(crates.kind, SpaApiKind::CratesIo);
    assert_eq!(
        crates.api_url.as_str(),
        "https://crates.io/api/v1/crates/serde"
    );

    let osv = resolve_spa_api_escalation(
        &Url::parse("https://osv.dev/vulnerability/GHSA-jfh8-c2jp-5v3q").unwrap(),
    )
    .expect("osv.dev escalation");
    assert_eq!(osv.kind, SpaApiKind::Osv);
    assert_eq!(
        osv.api_url.as_str(),
        "https://api.osv.dev/v1/vulns/GHSA-jfh8-c2jp-5v3q"
    );

    let npm_scoped = resolve_spa_api_escalation(
        &Url::parse("https://www.npmjs.com/package/@types/node").unwrap(),
    )
    .expect("scoped npm escalation");
    assert_eq!(npm_scoped.kind, SpaApiKind::Npm);
    assert_eq!(
        npm_scoped.api_url.as_str(),
        "https://registry.npmjs.org/@types%2Fnode/latest"
    );

    // Server-rendered HTML sites and invalid/credentialed URLs MUST NOT resolve to SPA APIs.
    for excluded in [
        "https://pypi.org/project/requests/",
        "https://rubygems.org/gems/rails",
        "https://endoflife.date/python",
        "https://crates.io/crates/serde/versions",
        "https://crates.io/crates/serde?token=secret",
        "https://user:pass@crates.io/crates/serde",
        "https://crates.io:8443/crates/serde",
        "https://www.npmjs.com/package/@scope/%2e%2e",
        "https://www.npmjs.com/package/@scope/bad%2fname",
        "https://www.npmjs.com/package/@scope/pkg/v/1.0.0",
    ] {
        assert!(
            resolve_spa_api_escalation(&Url::parse(excluded).unwrap()).is_none(),
            "expected no SPA API escalation for {excluded}"
        );
    }

    // 2. Stack Overflow feed rewrite skips numeric answer fragments and never forwards queries.
    let so = resolve_feed_rewrite(
        &Url::parse("https://stackoverflow.com/questions/11227809/why-is-processing-a-sorted-array-faster?answertab=scoredesc").unwrap(),
    )
    .expect("Stack Overflow question feed rewrite");
    assert_eq!(
        so.feed_url.as_str(),
        "https://stackoverflow.com/feeds/question/11227809"
    );
    let so_short =
        resolve_feed_rewrite(&Url::parse("https://stackoverflow.com/q/11227809").unwrap())
            .expect("Stack Overflow /q/<id> rewrite");
    assert_eq!(
        so_short.feed_url.as_str(),
        "https://stackoverflow.com/feeds/question/11227809"
    );
    for so_excluded in [
        "https://stackoverflow.com/questions/11227809/slug#11227902",
        "https://stackoverflow.com/questions/11227809/slug#answer-11227902",
        "https://stackoverflow.com/questions/tagged/rust",
        "https://stackoverflow.com/questions/11227809?api_key=secret",
    ] {
        assert!(
            resolve_feed_rewrite(&Url::parse(so_excluded).unwrap()).is_none(),
            "expected no SO feed rewrite for {so_excluded}"
        );
    }
}

#[test]
fn representation_relation_distinguishes_metadata_api_and_partial_feed_from_mirrors() {
    assert_eq!(
        representation_relation("structured_api"),
        RepresentationRelation::MetadataApi
    );
    assert_eq!(
        representation_relation("feed_rewrite"),
        RepresentationRelation::PartialFeed
    );
    assert_eq!(
        representation_relation("raw_source"),
        RepresentationRelation::RawSource
    );
    assert_eq!(
        representation_relation("markdown_mirror"),
        RepresentationRelation::EquivalentMirror
    );

    let api_note = format_representation_note_for_strategy(
        "structured_api",
        "https://crates.io/crates/serde",
        Some("https://crates.io/api/v1/crates/serde"),
    )
    .unwrap();
    assert!(
        !api_note.contains("Mirror of"),
        "must never call API JSON a mirror: {api_note}"
    );
    assert!(api_note.contains("Structured API representation"));
    assert!(api_note.contains("omit page README prose"));

    let api_line = format_representation_line_for_strategy(
        "structured_api",
        "https://crates.io/crates/serde",
        Some("https://crates.io/api/v1/crates/serde"),
    )
    .unwrap();
    assert!(api_line.contains("metadata API"));

    let feed_note = format_representation_note_for_strategy(
        "feed_rewrite",
        "https://stackoverflow.com/questions/11227809",
        Some("https://stackoverflow.com/feeds/question/11227809"),
    )
    .unwrap();
    assert!(feed_note.contains("Partial feed representation"));
}

#[test]
fn cli_fields_conflicts_return_exit_6_and_extract_projects_stdin_json() {
    let state = TempStateDir::new();
    // Valid CLI `--fields` on `pleb extract` projects stdin JSON cleanly with `omitted_fields`.
    let json_in = r#"{"info":{"name":"demo","version":"2.1.0"},"releases":{"1.0.0":[]},"extra":1}"#;
    let ok = PlebCmd::new(state.path())
        .args([
            "extract",
            "-",
            "--content-type",
            "application/json",
            "--fields",
            "info.name,info.version",
            "--json",
        ])
        .stdin(json_in)
        .output();
    let ok_stdout = String::from_utf8_lossy(&ok.stdout);
    let ok_stderr = String::from_utf8_lossy(&ok.stderr);
    assert!(ok.status.success(), "stderr={ok_stderr}");
    let parsed: serde_json::Value = serde_json::from_str(&ok_stdout).unwrap();
    assert!(parsed["content"].as_str().unwrap().contains("2.1.0"));
    assert_eq!(parsed["truncated"], true);
    assert_eq!(parsed["omitted_fields"], json!(["extra", "releases"]));

    // Invalid flag combinations must exit with code 6 (`InvalidInput`).
    for bad_args in [
        vec!["extract", "-", "--fields", "info.name", "--scope", "full"],
        vec!["extract", "-", "--fields", "info.name", "--format", "html"],
        vec!["extract", "-", "--fields", "info.name", "--outline"],
        vec!["extract", "-", "--fields", "info.name", "--find", "demo"],
        vec!["extract", "-", "--fields", "info.name", "--focus", "demo"],
        vec!["extract", "-", "--fields", "info.name", "--section", "info"],
        vec!["extract", "-", "--fields", "info.name", "--offset", "10"],
        vec![
            "fetch",
            "https://example.com",
            "--fields",
            "info.name",
            "--raw",
        ],
        vec![
            "fetch",
            "https://example.com",
            "--fields",
            "info.name",
            "--stage",
        ],
    ] {
        let res = PlebCmd::new(state.path())
            .args(bad_args.iter().copied())
            .stdin("{}")
            .output();
        assert_eq!(
            res.status.code(),
            Some(6),
            "expected exit 6 for {bad_args:?}, got {:?} stderr={}",
            res.status.code(),
            String::from_utf8_lossy(&res.stderr)
        );
    }

    // OutputFormat::Text with --fields also works without Markdown table syntax.
    let txt = extract_document(
        json_in,
        &Url::parse("https://api.example.org/x.json").unwrap(),
        Some("application/json"),
        &ExtractOptions {
            format: OutputFormat::Text,
            fields: parse_fields_arg("info.version").unwrap(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(txt.content, "info.version: 2.1.0");
}
