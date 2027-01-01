use super::super::{extract_document, extract_document_bytes, FocusOutcome};
use super::*;
use serde_json::Value;

fn sd(body: &str, format: DataFormat) -> ExtractedDocument {
    extract_structured_data(body, format, &ExtractOptions::default())
}
fn sd_opt(body: &str, format: DataFormat, opts: &ExtractOptions) -> ExtractedDocument {
    extract_structured_data(body, format, opts)
}
fn sd_focus(body: &str, format: DataFormat, q: &str) -> ExtractedDocument {
    sd_opt(body, format, &o_focus(q))
}
fn sd_find(body: &str, format: DataFormat, q: &str) -> ExtractedDocument {
    sd_opt(body, format, &o_find(q))
}
fn o_focus(q: &str) -> ExtractOptions {
    ExtractOptions {
        focus: Some(q.into()),
        ..Default::default()
    }
}
fn o_find(q: &str) -> ExtractOptions {
    ExtractOptions {
        find: Some(q.into()),
        ..Default::default()
    }
}
fn o_full() -> ExtractOptions {
    ExtractOptions {
        scope: ExtractionScope::Full,
        ..Default::default()
    }
}
fn o_full_fmt(format: OutputFormat) -> ExtractOptions {
    ExtractOptions {
        scope: ExtractionScope::Full,
        format,
        ..Default::default()
    }
}
fn o_fmt_focus(format: OutputFormat, q: &str) -> ExtractOptions {
    ExtractOptions {
        format,
        focus: Some(q.into()),
        ..Default::default()
    }
}
fn o_fmt_find(format: OutputFormat, q: &str) -> ExtractOptions {
    ExtractOptions {
        format,
        find: Some(q.into()),
        ..Default::default()
    }
}
fn o_focus_max(q: &str, max_bytes: usize) -> ExtractOptions {
    ExtractOptions {
        focus: Some(q.into()),
        max_bytes: Some(max_bytes),
        ..Default::default()
    }
}
fn o_full_focus_max(q: &str, max_bytes: usize) -> ExtractOptions {
    ExtractOptions {
        scope: ExtractionScope::Full,
        focus: Some(q.into()),
        max_bytes: Some(max_bytes),
        ..Default::default()
    }
}
fn doc_bytes(bytes: &[u8], url: &url::Url, mime: &str) -> ExtractedDocument {
    extract_document_bytes(bytes, url, Some(mime), &ExtractOptions::default()).unwrap()
}
fn pd(body: &str, url: &url::Url, mime: &str, opts: &ExtractOptions) -> ExtractedDocument {
    extract_document(body, url, Some(mime), opts).unwrap()
}

#[test]
fn json_modes_project_summary_tables_scalars_full_fences_and_html() {
    let body = r#"{"status":"healthy","protocol_version":1,"regions":["us-west","eu-central"]}"#;
    let clean = sd(body, DataFormat::Json);
    assert!(clean.content.contains("## Summary"));
    assert!(clean.content.contains("healthy"));
    assert!(clean.content.contains("us-west, eu-central"));
    assert!(clean.warning.is_none());

    let scalar = sd(r#""hello""#, DataFormat::Json);
    assert!(scalar.content.contains("## Value"));
    assert!(scalar.content.contains("hello"));

    let backtick_json = r#"{"code":"```rust\nfn main() {}\n```"}"#;
    let full = sd_opt(backtick_json, DataFormat::Json, &o_full());
    assert!(full.content.starts_with("````json\n"));
    assert!(full.content.ends_with("\n````"));

    let html = sd_opt(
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
    let doc = sd(csv_body, DataFormat::Csv);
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
    let wide_doc = sd(&wide_csv, DataFormat::Csv);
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
    let doc = sd(&body, DataFormat::Csv);
    let (summary, table) = doc.content.split_once("## Table").unwrap();
    assert!(summary
        .contains("species: text, non-empty 202, missing 0, 2 distinct, Adelie (201), Gentoo (1)"));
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
    let doc = sd(crlf_csv, DataFormat::Csv);
    assert!(doc.content.contains("- Columns: 4"));
    assert!(doc.content.contains("- Rows: 2"));
    assert!(doc.content.contains("| a | b | col_3 | col_4 |"));
    assert!(doc.content.contains("| x\"y | line1 line2 |  |  |"));
    assert!(doc.content.contains("| 1 | 2 | 3 | 4 |"));

    let tsv = "k\tv\nalpha\t\"tab\there\"\n";
    let tsv_doc = sd(tsv, DataFormat::Tsv);
    assert!(tsv_doc.content.contains("- Format: TSV"));
    assert!(tsv_doc.content.contains("| alpha | tab here |"));

    let bom_doc = sd("\u{feff}a,b\n1,2\n", DataFormat::Csv);
    assert!(bom_doc.content.contains("| a | b |"));
    assert!(!bom_doc.content.contains('\u{feff}'));

    let empty_doc = sd("\r\n\n", DataFormat::Csv);
    assert!(empty_doc
        .warning
        .as_deref()
        .unwrap_or("")
        .contains("malformed CSV"));

    let mut many = String::from("id,val\n");
    for i in 0..(MAX_DATA_TABLE_ROWS + 25) {
        many.push_str(&format!("{i},row_{i}\n"));
    }
    let many_doc = sd(&many, DataFormat::Csv);
    assert!(many_doc.truncated);
    assert!(many_doc
        .content
        .contains(&format!("- Rows: {}", MAX_DATA_TABLE_ROWS + 25)));
}

#[test]
fn ndjson_and_malformed_json_respect_bounds_and_typed_warnings() {
    let ndjson = "{\"id\":1,\"name\":\"alpha\"}\n{\"id\":2,\"name\":\"beta\"}\n";
    let doc = sd(ndjson, DataFormat::Ndjson);
    assert!(doc.content.contains("- Format: NDJSON"));
    assert!(doc.content.contains("| id | name |"));
    assert!(doc.content.contains("| 1 | alpha |"));

    let broken = "{not valid json ```";
    let fb = sd(broken, DataFormat::Json);
    assert!(fb
        .warning
        .as_deref()
        .unwrap_or("")
        .contains("malformed JSON"));
    assert!(fb.content.contains("````json\n"));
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
        let mut options = o_focus("nvidia");
        let doc = sd_opt(&body, format, &options);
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
        let miss = sd_opt(&body, format, &options);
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
    let doc = sd_opt(&body, DataFormat::Json, &o_full_focus_max("needle", 160));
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
            let plain = sd(&body, DataFormat::Csv);
            assert!(plain.content.find("## Table").unwrap() > 16000);
        }
        let doc = sd_opt(&body, DataFormat::Csv, &options);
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
    let doc = sd_focus(&body, DataFormat::Ndjson, "needle");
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
        let doc = sd_opt(&body, DataFormat::Json, &o_full_focus_max("needle", budget));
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
        let doc = sd_opt(&body, DataFormat::Json, &o_focus_max("Gentoo", budget));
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
        let doc = sd_opt(
            &serde_json::to_string(&rows).unwrap(),
            DataFormat::Json,
            &o_focus_max(q, budget),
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
        let doc = sd_focus(body, format, "TaskGroup");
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
                    sd_focus(&body, format, "union_by_name")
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
                let doc = sd_focus(&body, format, query);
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
    let mut options = o_focus("TT.now");
    assert!(sd_opt(body, DataFormat::Ndjson, &options)
        .content
        .contains("Showing 1 matching rows"));
    options.focus = Some("TT.other".into());
    assert!(sd_opt(body, DataFormat::Ndjson, &options)
        .warning
        .unwrap()
        .contains("matched no rows"));
}

#[test]
fn atomic_rows_preserve_source_numbers_and_winning_cells() {
    let extract =
        |body: &str, format, q: &str, budget| sd_opt(body, format, &o_focus_max(q, budget));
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
            let doc = sd_focus(&body, format, "23.599 Rwanda");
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
    let doc = sd(envelope, DataFormat::Json);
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
    let ja_doc = sd(jsonapi, DataFormat::Json);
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
    let titled_doc = sd(titled, DataFormat::Json);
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
    let doc = sd(&payload.to_string(), DataFormat::Json);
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
    let pen_doc = sd(&penalty_payload.to_string(), DataFormat::Json);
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
    let html_doc = sd(&html_payload.to_string(), DataFormat::Json);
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
    let nd_doc = sd(ndjson, DataFormat::Ndjson);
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
    let nested_doc = sd(&nested_table.to_string(), DataFormat::Json);
    assert!(nested_doc.content.contains("{1 keys}") && nested_doc.content.contains("[9 items]"));
    assert!(
        nested_doc.truncated,
        "lossy scalar_summary must mark doc.truncated=true"
    );
    let nested_find = sd_find(
        &nested_table.to_string(),
        DataFormat::Json,
        "hidden_obj_val",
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
    let flat_doc = sd(&flat_drop.to_string(), DataFormat::Json);
    assert!(
        flat_doc.content.contains("_Omitted columns: owner.addr._"),
        "{}",
        flat_doc.content
    );
    assert!(flat_doc.truncated);
    let flat_find = sd_find(&flat_drop.to_string(), DataFormat::Json, "HiddenCity");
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
    let cap_doc = sd(&cap_payload.to_string(), DataFormat::Json);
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
    let wide_doc = sd(&wide_json, DataFormat::Json);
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
    let wide_find = sd_find(&wide_json, DataFormat::Json, "late_needle");
    let fr_wide = wide_find.find_result.as_ref().expect("find_result");
    assert!(
        !fr_wide.complete && !fr_wide.certified_absent,
        "{fr_wide:?}"
    );

    // 4. NDJSON with skipped malformed lines sets `truncated = true` so `--find` never certifies absence.
    let ndjson_bad = "{\"id\":1,\"status\":\"ok\"}\n{malformed late_needle}\n";
    let nd_bad_doc = sd(ndjson_bad, DataFormat::Ndjson);
    assert!(
        nd_bad_doc.truncated,
        "NDJSON with bad_lines > 0 must set truncated=true"
    );
    let nd_find = sd_find(ndjson_bad, DataFormat::Ndjson, "late_needle");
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
    let doc = sd(&payload.to_string(), DataFormat::Json);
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
    let doc = sd(&payload.to_string(), DataFormat::Json);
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
    let no_links_imgs = sd_opt(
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
    let arr_doc = sd_opt(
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
    let csv_doc = sd(csv, DataFormat::Csv);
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
    let doc = sd(&payload.to_string(), DataFormat::Json);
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
    let doc = sd(&payload, DataFormat::Json);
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

    let hit_doc = sd_focus(&payload, DataFormat::Json, "exclusive_row_205_needle_xyz");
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

    let miss_doc = sd_focus(&payload, DataFormat::Json, "definitely_missing_token_999");
    assert_eq!(
        miss_doc.focus_outcome,
        Some(FocusOutcome::NoMatch),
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
    let opts = o_focus("needle_key");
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
            let doc = sd_opt(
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
                Some(FocusOutcome::MissingLiteral),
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
        let doc = sd(&payload, DataFormat::Json);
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
    let doc = sd(&colliding.to_string(), DataFormat::Json);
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
                let found = sd_opt(body, format, &o_fmt_find(output_format, needle));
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
                let focused = sd_opt(body, format, &o_fmt_focus(output_format, needle));
                assert_eq!(
                    focused.focus_outcome,
                    Some(FocusOutcome::Ranked),
                    "focus {needle:?} failed for {format:?}/{output_format:?}:\n{}",
                    focused.content
                );
            }
        }
    }
    let plain_md = sd(json, DataFormat::Json);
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
        let md = sd_opt(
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

        let text = sd_opt(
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
            let doc = sd_opt(body, format, &o_fmt_focus(output_format, "approved"));
            assert_eq!(
                doc.focus_outcome,
                Some(FocusOutcome::Ranked),
                "{format:?}/{output_format:?}:\n{}",
                doc.content
            );
            assert!(
                doc.content.contains("meta.status: approved") && !doc.content.contains("{1 keys}"),
                "{format:?}/{output_format:?}:\n{}",
                doc.content
            );
        }

        let synthetic_miss = sd_focus(body, format, "keys");
        assert_eq!(
            synthetic_miss.focus_outcome,
            Some(FocusOutcome::NoMatch),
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
        let doc = sd_focus(body, format, "approved");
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
        let opts = o_fmt_focus(output_format, "new foo_bar");
        let jdoc = sd_opt(json, DataFormat::Json, &opts);
        let ndoc = sd_opt(ndjson, DataFormat::Ndjson, &opts);
        for (label, doc) in [("json", &jdoc), ("ndjson", &ndoc)] {
            assert_eq!(
                doc.focus_outcome,
                Some(FocusOutcome::Ranked),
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
    let opts = o_focus("new foo_bar");
    let jdoc = sd_opt(phrase_json, DataFormat::Json, &opts);
    let ndoc = sd_opt(phrase_ndjson, DataFormat::Ndjson, &opts);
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
    let doc = sd(&padded, DataFormat::Csv);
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
                let found = sd_opt(body, format, &o_fmt_find(output_format, needle));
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
        let plain_md = sd(body, format);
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
        let opts = o_fmt_focus(output_format, "1.2300");
        let jdoc = sd_opt(json, DataFormat::Json, &opts);
        let ndoc = sd_opt(ndjson, DataFormat::Ndjson, &opts);
        assert_eq!(
            jdoc.focus_outcome,
            Some(FocusOutcome::Ranked),
            "json/{output_format:?}:\n{}",
            jdoc.content
        );
        assert_eq!(
            ndoc.focus_outcome,
            Some(FocusOutcome::Ranked),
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
    let miss = sd_focus(nums_json, DataFormat::Json, "23.599");
    assert_eq!(
        miss.focus_outcome,
        Some(FocusOutcome::NoMatch),
        "23.599 must not falsely match 23.5990 or 2.3599e1:\n{}",
        miss.content
    );
    for q in ["23.5990", "-23.599", "2.3599e1"] {
        let doc = sd_focus(nums_json, DataFormat::Json, q);
        assert_eq!(
            doc.focus_outcome,
            Some(FocusOutcome::Ranked),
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
    let scalar_opts = o_focus("1.2300");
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
    let scalar_focused = sd_opt("1.2300", DataFormat::Json, &scalar_opts);
    assert_eq!(
        scalar_focused.focus_outcome,
        Some(FocusOutcome::Ranked),
        "{}",
        scalar_focused.content
    );
    assert!(
        scalar_focused.content.contains("1.2300"),
        "{}",
        scalar_focused.content
    );
    let ordinary = sd(r#"[{"v":1.2300}]"#, DataFormat::Json);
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
        let jfocus = sd_opt(json, DataFormat::Json, &focus_opts);
        let nfocus = sd_opt(ndjson, DataFormat::Ndjson, &focus_opts);
        assert_eq!(
            jfocus.focus_outcome,
            Some(FocusOutcome::Ranked),
            "json/{output_format:?}:\n{}",
            jfocus.content
        );
        assert_eq!(
            nfocus.focus_outcome,
            Some(FocusOutcome::Ranked),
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
        let jfind = sd_opt(json, DataFormat::Json, &find_opts);
        let nfind = sd_opt(ndjson, DataFormat::Ndjson, &find_opts);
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
        let clean_find = o_fmt_find(output_format, "1.2300");
        assert_eq!(
            sd_opt(json, DataFormat::Json, &clean_find)
                .find_result
                .as_ref()
                .map(|r| r.total_matches),
            Some(1)
        );
        assert_eq!(
            sd_opt(ndjson, DataFormat::Ndjson, &clean_find)
                .find_result
                .as_ref()
                .map(|r| r.total_matches),
            Some(1)
        );
    }

    // Scientific notation, -0, escaped unicode strings, sorted keys, and empty containers stay valid RFC 8259 JSON.
    let raw = r#"{"z":1,"a":1.2300,"b":2.3599e1,"c":-0,"d":"\u006eeedle","obj":{},"arr":[]}"#;
    let full_text = sd_opt(raw, DataFormat::Json, &o_full_fmt(OutputFormat::Text));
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
    let miss = sd_opt(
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
        Some(FocusOutcome::NoMatch),
        "23.599 must not falsely match preserved 23.5990:\n{}",
        miss.content
    );
}

#[test]
fn focused_non_envelope_json_object_recovers_hidden_nested_matches_and_blocks_synthetic_placeholders(
) {
    let body = r#"{"response":{"rows":[{"review":{"state":"approved"}}]}}"#;
    for output_format in [OutputFormat::Markdown, OutputFormat::Text] {
        let value_doc = sd_opt(
            body,
            DataFormat::Json,
            &o_fmt_focus(output_format, "approved"),
        );
        assert_eq!(
            value_doc.focus_outcome,
            Some(FocusOutcome::Ranked),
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

        let key_doc = sd_opt(body, DataFormat::Json, &o_fmt_focus(output_format, "state"));
        assert_eq!(
            key_doc.focus_outcome,
            Some(FocusOutcome::Ranked),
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
    let synthetic_miss = sd_focus(body, DataFormat::Json, "keys");
    assert_eq!(
        synthetic_miss.focus_outcome,
        Some(FocusOutcome::NoMatch),
        "non-envelope object must not falsely match synthetic {{1 keys}}:\n{}",
        synthetic_miss.content
    );

    // Tight budget fallback still surfaces the hidden nested value cleanly.
    let tight = sd_opt(body, DataFormat::Json, &o_focus_max("approved", 24));
    assert!(tight.content.len() <= 24, "{}", tight.content);
    assert!(tight.content.contains("approved"), "{}", tight.content);
    assert_eq!(tight.focus_outcome, Some(FocusOutcome::Ranked));

    // Late row past the 200-row cap inside a non-envelope nested array is also recovered.
    let mut rows = vec![serde_json::json!({"state": "pending"}); MAX_DATA_TABLE_ROWS];
    rows.push(serde_json::json!({"state": "approved"}));
    let deep_body = serde_json::json!({"response": {"rows": rows}}).to_string();
    let late = sd_focus(&deep_body, DataFormat::Json, "approved");
    assert_eq!(late.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(
        late.content.contains("response.rows[200].state: approved"),
        "{}",
        late.content
    );

    // Top-level long scalar string recovers late match without a stray leading colon.
    let long_scalar = serde_json::to_string(&format!("{} approved", "a".repeat(600))).unwrap();
    let scalar_hit = sd_focus(&long_scalar, DataFormat::Json, "approved");
    assert_eq!(scalar_hit.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(
        scalar_hit.content.contains("approved") && !scalar_hit.content.starts_with(": "),
        "{}",
        scalar_hit.content
    );

    // Lossless non-envelope object keeps its ordinary Markdown section/table preview.
    let lossless = sd_focus(
        r#"{"response":{"status":"approved"}}"#,
        DataFormat::Json,
        "approved",
    );
    assert_eq!(lossless.focus_outcome, Some(FocusOutcome::Ranked));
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
    let clean = sd(json, DataFormat::Json);
    assert!(
        clean.content.contains(r"callbacks\[i\](payload)")
            && clean.content.contains("&lt;img src=x onerror=1&gt;")
            && !clean.content.contains('\u{2069}'),
        "{}",
        clean.content
    );
    for needle in ["payload", "callbacks[i](payload)"] {
        let found = sd_find(json, DataFormat::Json, needle);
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
    let csv_url = url::Url::parse("https://data.example.com/amounts.csv").unwrap();
    let csv_doc = doc_bytes(csv.as_bytes(), &csv_url, "text/csv; charset=utf-8");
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
    let tsv_url = url::Url::parse("https://data.example.com/amounts.tsv").unwrap();
    let tsv_doc = doc_bytes(
        tsv.as_bytes(),
        &tsv_url,
        "text/tab-separated-values; charset=utf-8",
    );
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
    let utf8_doc = doc_bytes(utf8_csv.as_bytes(), &csv_url, "text/csv; charset=utf-8");
    assert!(utf8_doc.truncated);
    assert!(
        utf8_doc.content.contains("- Rows: 419429")
            && utf8_doc.content.contains("min 100, max 100")
            && !utf8_doc.content.contains("max 98"),
        "{}",
        utf8_doc.content
    );

    // Clipped NDJSON drops an incomplete trailing scalar or object line cleanly.
    let ndjson_url = url::Url::parse("https://data.example.com/events.ndjson").unwrap();
    let ndjson_many = format!("{}98765\n", "{\"amount\":100}\n".repeat(279_620));
    assert!(ndjson_many.len() > MAX_DATA_EXTRACT_BYTES);
    let ndjson_many_doc = doc_bytes(ndjson_many.as_bytes(), &ndjson_url, "application/x-ndjson");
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
    let ndjson_few_doc = doc_bytes(ndjson_few.as_bytes(), &ndjson_url, "application/x-ndjson");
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
    let find_opts = o_find("1.2300");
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
    let found = sd_opt(mixed, DataFormat::Json, &find_opts);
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
        let doc = sd_opt(&body, DataFormat::Json, &find_opts);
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
    let uniform_found = sd_opt(uniform, DataFormat::Json, &find_opts);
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

    let full_text = sd_opt(
        &big_array,
        DataFormat::Json,
        &o_full_fmt(OutputFormat::Text),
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
    let rendered = sd_opt(arr_objs, DataFormat::Json, &o_full_fmt(OutputFormat::Text));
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
        let doc = sd_opt(bad, DataFormat::Json, &o_full());
        assert!(
            doc.warning
                .as_deref()
                .is_some_and(|w| w.contains("malformed JSON")),
            "expected malformed fallback for {bad:?}, got: {doc:?}"
        );
    }

    // Full-scope non-OpenAPI JSON with --section drops the OpenAPI probe Value before rendering.
    let sectioned = sd_opt(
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
    let url = url::Url::parse("https://api.example.org/ledger").unwrap();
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
            let doc = pd(&body, &url, mime, &o_find(query));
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
    let url = url::Url::parse("https://api.example.org/data").unwrap();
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
    let obj_outline = pd(&obj_body, &url, "application/json", &outline_opts);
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
        let sec = pd(
            &obj_body,
            &url,
            "application/json",
            &ExtractOptions {
                sections: vec![selector.to_string()],
                ..Default::default()
            },
        );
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
    let arr_outline = pd(&arr_body, &url, "application/json", &outline_opts);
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
    let arr_records = pd(
        &arr_body,
        &url,
        "application/json",
        &ExtractOptions {
            sections: vec!["#2".into()],
            ..Default::default()
        },
    );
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
    let env_outline = pd(&env_body, &url, "application/json", &outline_opts);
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
    let ndjson_outline = pd(ndjson_body, &url, "application/x-ndjson", &outline_opts);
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
    let csv_outline = pd(csv_body, &url, "text/csv", &outline_opts);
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
    let csv_table = pd(
        csv_body,
        &url,
        "text/csv",
        &ExtractOptions {
            sections: vec!["#2".into()],
            ..Default::default()
        },
    );
    assert!(
        csv_table.content.starts_with("## Table") && csv_table.content.contains("Tokyo"),
        "{}",
        csv_table.content
    );

    let wide_headers: Vec<String> = (1..=35).map(|i| format!("c{i}")).collect();
    let wide_vals: Vec<String> = (1..=35).map(|i| format!("v{i}")).collect();
    let wide_tsv = format!("{}\n{}\n", wide_headers.join("\t"), wide_vals.join("\t"));
    let tsv_outline = pd(&wide_tsv, &url, "text/tab-separated-values", &outline_opts);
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

#[test]
fn json_spellings_follow_the_decoded_value_before_sorting_and_last_key_wins() {
    let raw = r#"{"z":1.2300,"\\2":"\"12.55e3\\","a":1.23,"q\"4":-0,"n":1.0e4,"\u006e":"1.0e4","tail":2.3599e1}"#;
    let val = json::parse(raw, true).unwrap();
    let obj = val.as_object().unwrap();
    assert_eq!(obj["z"], json::Value::RawNumber("1.2300"));
    assert_eq!(obj["a"], json::Value::RawNumber("1.23"));
    assert_eq!(obj["q\"4"], json::Value::RawNumber("-0"));
    assert_eq!(obj["n"], json::Value::String(Cow::Borrowed("1.0e4")));
    assert_eq!(obj["tail"], json::Value::RawNumber("2.3599e1"));
    // Ordinary strings and raw numbers can both point directly into the input.
    let json::Value::String(Cow::Borrowed(s)) = &obj["n"] else {
        panic!()
    };
    let json::Value::RawNumber(n) = &obj["tail"] else {
        panic!()
    };
    for text in [s, n] {
        assert!(raw.as_bytes().as_ptr_range().contains(&text.as_ptr()));
    }
    for fmt in [DataFormat::Json, DataFormat::Ndjson] {
        let draft = extract_structured_data_draft(raw, fmt, &o_find("1.0e4"));
        assert!(
            draft.document.content.contains("1.2300"),
            "{:?}",
            draft.document.content
        );
        assert_eq!(
            sd_find(raw, fmt, "1.0e4")
                .find_result
                .unwrap()
                .total_matches,
            1
        );
    }
}

#[test]
fn json_search_rejects_invalid_numbers_and_keeps_special_dispatch_typed() {
    let deep = format!("{}1.0e4{}", "[".repeat(128), "]".repeat(128));
    for malformed in [
        r#"{"n":1e999}"#,
        "[01.0]",
        "[1.0e4] false",
        r#"["\ud834",1.0e4]"#,
        "[1e+]",
        &deep,
    ] {
        for format in [DataFormat::Json, DataFormat::Ndjson] {
            let doc = sd_find(malformed, format, "1.0e4");
            assert_eq!(
                doc.warning.as_deref(),
                Some(DataWarningKind::MalformedFallback.message(format).as_str()),
                "{malformed}"
            );
        }
    }
    let opts = o_find("2.0");
    let numeric =
        extract_structured_data_draft(r#"{"swagger":2.0,"paths":{}}"#, DataFormat::Json, &opts);
    assert!(numeric.document.content.contains("Root type: object"));
    let api = extract_structured_data_draft(
        r#"{"swagg\u0065r":"2.0","pa\u0074hs":{},"x":1.0e4}"#,
        DataFormat::Json,
        &opts,
    );
    assert!(
        api.document.content.contains("Swagger"),
        "{}",
        api.document.content
    );
    // serde_json's raw_value feature treats this reserved initial key specially.
    let encoded = r#"{"v":{"$serde_json::private::RawValue":"1.2300"},"z":1.2300}"#;
    assert_eq!(
        sd_find(encoded, DataFormat::Json, "1.2300")
            .find_result
            .unwrap()
            .total_matches,
        1
    );
}

#[test]
fn json_reserved_raw_field_is_validated_and_interpreted_only_in_source_order() {
    let nested = r#"{"v":{"$serde_json::private::RawValue":"{\"a\":1,\"$serde_json::private::RawValue\":\"2\"}"}}"#;
    let padded = r#"{"$serde_json::private::RawValue":" 1 "}"#;
    for format in [DataFormat::Json, DataFormat::Ndjson] {
        let doc = sd_find(nested, format, "2");
        assert_eq!(doc.warning, None);
        let invalid = sd_find(padded, format, "1");
        assert_eq!(
            invalid.warning.as_deref(),
            Some(DataWarningKind::MalformedFallback.message(format).as_str())
        );
    }
    let value = json::parse(nested, true).unwrap();
    assert_eq!(value["v"]["a"].as_i64(), Some(1));
    assert_eq!(
        value["v"]["$serde_json::private::RawValue"].as_str(),
        Some("2")
    );
}

#[test]
fn openapi_literals_stay_normalized_during_numeric_search() {
    let doc = r#"{"openapi":"3.0.3","paths":{"/relays":{"get":{"parameters":[
        {"name":"amount","in":"query","schema":{"type":"number","default":1.2300,"enum":[2.3599e1,-0,1.0e4]}}
    ]}}}}"#;
    let summary = sd(doc, DataFormat::Json);
    let find = extract_structured_data_draft(doc, DataFormat::Json, &o_find("amount"));
    for content in [&summary.content, &find.document.content] {
        assert!(
            content.contains("enum: 23.599, -0.0, 10000.0; default: 1.23"),
            "{content}"
        );
    }
}
