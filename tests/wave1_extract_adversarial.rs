use pleb::extract::{extract_document, ExtractOptions, ExtractionScope, OutputFormat};
use url::Url;

fn extract_md(md: &str, scope: ExtractionScope) -> String {
    let url = Url::parse("https://developer.example.com/docs/limits.md").unwrap();
    extract_document(
        md,
        &url,
        Some("text/markdown; charset=utf-8"),
        &ExtractOptions {
            format: OutputFormat::Markdown,
            scope,
            ..Default::default()
        },
    )
    .unwrap()
    .content
}

fn count_unescaped_table_cols(row: &str) -> usize {
    let inner = row
        .trim()
        .strip_prefix('|')
        .and_then(|s| s.strip_suffix('|'))
        .unwrap_or_else(|| panic!("missing outer pipes in {row:?}"));
    let bytes = inner.as_bytes();
    let mut unescaped_pipes = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'|' {
            unescaped_pipes += 1;
        }
        i += 1;
    }
    unescaped_pipes + 1
}

#[test]
fn w4_cross_cell_unclosed_html5_tag_must_not_merge_table_columns() {
    let cases = [
        (
            "optional_li_close_before_closed_li_in_next_cell",
            "| Plan | Notes |\n| --- | --- |\n| <ul><li>Basic</ul> | <ul><li>Pro</li></ul> |\n",
            2,
            "| Basic | Pro |",
        ),
        (
            "unclosed_li_before_closed_li_in_next_cell",
            "| A | B | C |\n| --- | --- | --- |\n| <li>oops | <li>ok</li> | end |\n",
            3,
            "| oops | ok | end |",
        ),
        (
            "optional_p_close_before_closed_p_in_next_cell",
            "| Col1 | Col2 |\n| --- | --- |\n| <p>First | <p>Second</p> |\n",
            2,
            "| First | Second |",
        ),
        (
            "unclosed_ul_with_closed_li_before_closed_ul",
            "| Col1 | Col2 |\n| --- | --- |\n| <ul><li>Item A</li> | <ul><li>Item B</li></ul> |\n",
            2,
            "| Item A | Item B |",
        ),
        (
            "unclosed_outer_li_with_closed_nested_li_pipe",
            "| Col1 | Col2 |\n| --- | --- |\n| <ul><li>A | <ul><li>B | C</li></ul></ul> |\n",
            2,
            r"| A | B \| C |",
        ),
        (
            "mixed_unclosed_and_closed_p_with_pipe",
            "| Col1 | Col2 |\n| --- | --- |\n| <p>First | <p>Second | Third</p> |\n",
            2,
            r"| First | Second \| Third |",
        ),
    ];

    for (name, md, want_cols, want_row) in cases {
        let out = extract_md(md, ExtractionScope::Clean);
        let row = out.lines().nth(2).unwrap_or("");
        assert_eq!(
            count_unescaped_table_cols(row),
            want_cols,
            "{name}: column delimiter was corrupted!\ninput: {md}\noutput row: {row:?}"
        );
        assert_eq!(row, want_row, "{name}: unexpected normalized row");
    }
}

#[test]
fn w4_already_escaped_pipe_and_uppercase_tags_and_no_space_delimiter() {
    let md = concat!(
        "| Col1 | Col2 | Col3 |\n",
        "| --- | --- | --- |\n",
        "| <ul><li>already \\| escaped</li><li>raw | pipe</li></ul> | <UL><LI>Upper</LI></UL><BR />End | <p>A</p>|\n",
    );
    let out = extract_md(md, ExtractionScope::Clean);
    let row = out.lines().nth(2).unwrap_or("");
    assert!(
        !row.contains(r"\\|"),
        "must not double-escape existing \\| in {row:?}"
    );
    assert!(
        row.contains(r"already \| escaped; raw \| pipe"),
        "unexpected cell 1 in {row:?}"
    );
    assert!(row.contains("Upper End"), "unexpected cell 2 in {row:?}");
    assert!(!row.contains('<'), "unexpected raw tag in {row:?}");
}

#[test]
fn w4_nested_lists_and_full_scope_verbatim() {
    let md = concat!(
        "| Item | Details |\n",
        "| --- | --- |\n",
        "| Parent | <ul><li>One | A<ul><li>Sub | B</li></ul></li><li>Two</li></ul> |\n",
    );
    let clean = extract_md(md, ExtractionScope::Clean);
    let row = clean.lines().nth(2).unwrap_or("");
    assert!(row.contains(r"One \| A"), "missing One \\| A in {row:?}");
    assert!(row.contains(r"Sub \| B"), "missing Sub \\| B in {row:?}");
    assert!(!row.contains('<'), "leftover tag in {row:?}");

    let full = extract_md(md, ExtractionScope::Full);
    assert!(
        full.contains("<ul><li>One | A<ul><li>Sub | B</li></ul></li><li>Two</li></ul>"),
        "scope=full altered HTML: {full:?}"
    );
}

#[test]
fn w4_ambiguous_overwide_table_row_preserved_unchanged() {
    let cases = [
        (
            "shrinks_below_separator_cols",
            "| Col1 | Col2 | Col3 |\n| --- | --- | --- |\n| <p>a | b</p> | <li>c | d</li> |\n",
            "| <p>a | b</p> | <li>c | d</li> |",
        ),
        (
            "remains_overwide_after_escaping",
            "| Col1 | Col2 | Col3 |\n| --- | --- | --- |\n| A | <ul><li>b | c</li></ul> | d | e |\n",
            "| A | <ul><li>b | c</li></ul> | d | e |",
        ),
        (
            "exact_column_match_commits_normalization",
            "| Col1 | Col2 | Col3 |\n| --- | --- | --- |\n| <p>a | b</p> | <li>c</li> | <li>d</li> |\n",
            r"| a \| b | c | d |",
        ),
    ];

    for (name, md, want_row) in cases {
        let out = extract_md(md, ExtractionScope::Clean);
        let row = out.lines().nth(2).unwrap_or("");
        assert_eq!(row, want_row, "{name}: unexpected row");
    }
}

#[test]
fn w4_extractor_epoch_matches_current_contract_v2_stability() {
    assert_eq!(pleb::evidence::EXTRACTOR_EPOCH, 10);
}
