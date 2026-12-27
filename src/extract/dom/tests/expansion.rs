use super::*;
use crate::extract::url::{normalize_crawl_url, MAX_EXPANDED_URL_BYTES};
use crate::extract::{extract_document, CompletenessFlags, ExtractOptions, ExtractedDocument};
use std::fmt::Write;

fn project(html: &str, page: &Url, find: bool) -> ExtractedDocument {
    extract_document(
        html,
        page,
        Some("text/html"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            find: find.then(|| "not-present-in-this-document".into()),
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn overlong_base_omits_dependent_links_without_inventing_a_different_origin() {
    let page = Url::parse("https://publisher.example/different/path").unwrap();
    let mut html = format!(
        "<html><head><base href='https://cdn.example/{}/'></head><body><main>\
         <a href='https://independent.example/ok'>absolute</a> <a href='#here'>fragment</a> ",
        "x".repeat(64 * 1024)
    );
    for n in 0..16_384 {
        write!(html, "<a href='{n}'>item</a> ").unwrap();
    }
    html.push_str("<p>last paragraph</p></main></body></html>");
    assert!(html.len() < 1024 * 1024);
    let parsed = ParsedHtml::parse(&html);
    assert!(parsed.base_href().is_none());
    let navigation = parsed.navigation(&page, Navigation::default());
    assert!(navigation.omitted);
    assert_eq!(navigation.links.len(), 1);
    assert_eq!(
        navigation.links[0].0.as_str(),
        "https://independent.example/ok"
    );
    let doc = project(&html, &page, false);
    assert!(doc.completeness.contains(CompletenessFlags::URLS_OMITTED));
    assert!(doc.warning.unwrap().contains("URL expansion limit"));
    assert!(doc
        .content
        .contains("[absolute](https://independent.example/ok)"));
    assert!(doc.content.contains("[fragment](#here)"));
    assert!(!doc.content.contains("publisher.example"));
    assert!(!doc.content.contains("cdn.example"));
    assert!(doc.content.contains("last paragraph"));
    assert!(doc.content.len() < 128 * 1024);
}

#[test]
fn cumulative_url_limit_covers_output_deduplication_resources_and_certificates() {
    let page = Url::parse("https://example.org/").unwrap();
    let mut html = format!(
        "<html><head><base href='https://example.org/{}/'></head><body><main>",
        "p".repeat(7000)
    );
    for n in 0..1200 {
        write!(html, "<a href='{n}.pdf'>item {n}</a> ").unwrap();
    }
    html.push_str("</main></body></html>");
    let navigation = ParsedHtml::parse(&html).navigation(&page, Navigation::default());
    assert!(navigation.omitted);
    assert!(!navigation.links.is_empty());
    let mut retained = 0;
    for (url, title, _) in &navigation.links {
        assert!(url.as_str().len() <= MAX_URL_BYTES);
        retained +=
            url.as_str().len() + normalize_crawl_url(url).len() + title.as_deref().unwrap().len();
    }
    assert!(retained <= MAX_EXPANDED_URL_BYTES);
    let projected = project(&html, &page, false);
    assert!(projected
        .completeness
        .contains(CompletenessFlags::URLS_OMITTED));
    assert!(projected.content.contains("0.pdf"));
    assert!(projected.content.contains("item 1199"));
    assert!(!projected.content.contains("1199.pdf"));
    assert!(projected.content.len() < MAX_EXPANDED_URL_BYTES);
    assert!(!projected.resources.is_empty());
    assert!(serde_json::to_vec(&projected.resources).unwrap().len() <= MAX_EXPANDED_URL_BYTES);
    let result = project(&html, &page, true).find_result.unwrap();
    assert!(!result.complete && !result.certified_absent);
}

#[test]
fn mirror_limits_count_escaped_wire_bytes_and_keep_article_priority() {
    let page = Url::parse("https://example.org/").unwrap();
    let mut html = String::from("<html><body><nav>");
    for n in 0..1000 {
        write!(html, "<a href='link-{n}'>{}</a>", "\"\\".repeat(60)).unwrap();
    }
    html.push_str("</nav><main><a href='article'>Article</a></main></body></html>");
    let result = ParsedHtml::parse(&html).navigation(&page, Navigation::mirror());
    assert!(result.omitted);
    assert_eq!(result.links[0].0.as_str(), "https://example.org/article");
    assert_eq!(result.links[0].2, LinkPriority::Content);
    assert!(result.links.len() < 256);
    let json_links: Vec<_> = result
        .links
        .iter()
        .map(|(url, title, priority)| (url.as_str(), title, priority))
        .collect();
    assert!(serde_json::to_vec(&json_links).unwrap().len() <= 32 * 1024);

    let small = "<nav><a href='topic/#x'>Top</a></nav><article><a href='topic'>Content detail</a></article>";
    let normal = ParsedHtml::parse(small).navigation(&page, Navigation::mirror());
    assert!(!normal.omitted);
    assert_eq!(normal.links.len(), 1);
    assert_eq!(normal.links[0].0.as_str(), "https://example.org/topic/#x");
    assert_eq!(normal.links[0].1.as_deref(), Some("Content detail"));
    assert_eq!(normal.links[0].2, LinkPriority::Content);
}

#[test]
fn raw_and_serialized_destination_caps_preserve_nearby_valid_links() {
    let page = Url::parse("https://a.example/").unwrap();
    let path = "x".repeat(MAX_URL_BYTES - page.as_str().len());
    let budget = UrlBudget::default();
    assert_eq!(
        budget.join(&path, &page).unwrap().as_str().len(),
        MAX_URL_BYTES
    );
    assert!(!budget.omitted());
    assert!(budget.join(&format!("{path}x"), &page).is_none());
    assert!(budget.join(&"é".repeat(MAX_URL_BYTES / 3), &page).is_none());
    assert!(budget.omitted());
    assert_eq!(budget.join("ok", &page).unwrap(), page.join("ok").unwrap());

    let html = "<base href='../catalog/'><main><a href='item?edition=a%20b#edition'>Title</a> <img src='cover.png' alt='Cover'></main>";
    let normal = project(html, &page, false);
    assert!(!normal
        .completeness
        .contains(CompletenessFlags::URLS_OMITTED));
    assert!(normal
        .content
        .contains("https://a.example/catalog/item?edition=a%20b#edition"));
    assert!(normal
        .content
        .contains("https://a.example/catalog/cover.png"));
}

#[test]
fn native_markdown_limits_rewritten_destinations_and_keeps_labels() {
    let page = Url::parse(&format!("https://a.example/{}/", "q".repeat(7000))).unwrap();
    let mut body = String::new();
    for n in 0..1200 {
        writeln!(body, "[item {n}]({n})").unwrap();
    }
    let doc = extract_document(
        &body,
        &page,
        Some("text/markdown"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(doc.completeness.contains(CompletenessFlags::URLS_OMITTED));
    assert!(doc.content.contains("item 1199"));
    assert!(doc.content.len() < MAX_EXPANDED_URL_BYTES);
    let find = extract_document(
        &body,
        &page,
        Some("text/markdown"),
        &ExtractOptions {
            find: Some("unknown value".into()),
            ..Default::default()
        },
    )
    .unwrap()
    .find_result
    .unwrap();
    assert!(!find.complete && !find.certified_absent);
}

#[test]
fn clipped_table_still_returns_surrounding_prose_without_a_false_absence_certificate() {
    let page = Url::parse("https://example.org/").unwrap();
    let mut html = String::from("<html><body><main><p>Opening note</p><table><tr>");
    for i in 0..512 {
        write!(html, "<th rowspan=32 colspan=32>Head{i}</th>").unwrap();
    }
    html.push_str("</tr>");
    for i in 1..32 {
        write!(html, "<tr><td>body{i}</td></tr>").unwrap();
    }
    html.push_str("</table><p>Closing note</p></main></body></html>");
    let doc = project(&html, &page, false);
    assert!(doc.completeness.contains(CompletenessFlags::TABLES_CLIPPED));
    assert!(doc.warning.unwrap().contains("table"));
    assert!(doc.content.contains("Opening note") && doc.content.contains("Closing note"));
    assert!(doc.content.contains("Head0") && !doc.content.contains("Head511"));
    assert_eq!(doc.content.matches("table content omitted").count(), 1);
    assert!(doc.content.len() <= table_layout::MAX_TABLE_BYTES);
    let find = project(&html, &page, true).find_result.unwrap();
    assert!(!find.complete && !find.certified_absent);

    let sparse = html.replace(" rowspan=32 colspan=32", "");
    let doc = project(&sparse, &page, false);
    assert!(!doc.completeness.contains(CompletenessFlags::TABLES_CLIPPED));
    assert!(doc.content.contains("Head511") && doc.content.contains("body31"));
    assert!(doc.content.len() < sparse.len() * 2);
}

#[test]
fn table_escaping_reserves_bytes_before_writing_a_complete_row() {
    let page = Url::parse("https://example.org/").unwrap();
    let html = format!(
        "<main><table><tr><th>Category</th><th>Amount</th></tr>\
         <tr><td>Retained</td><td>42</td></tr>\
         <tr><td>Withheld</td><td>{}</td></tr></table><p>Afterward</p></main>",
        "|".repeat(table_layout::MAX_TABLE_BYTES / 6 + 1)
    );
    let doc = project(&html, &page, false);
    assert!(doc.completeness.contains(CompletenessFlags::TABLES_CLIPPED));
    assert!(doc.content.contains("Retained") && doc.content.contains("42"));
    assert!(!doc.content.contains("Withheld"));
    assert!(doc.content.contains("Afterward"));
    assert!(doc.content.len() < 1024);
}

#[test]
fn feed_fragments_share_url_capacity_and_the_ordinary_projection_is_stable() {
    let page = Url::parse(&format!("https://example.org/{}/", "q".repeat(7000))).unwrap();
    let items: Vec<_> = (0..3)
        .map(|item| {
            let mut content = String::new();
            for link in 0..64 {
                write!(content, "<a href='item-{item}-{link}'>link {link}</a> ").unwrap();
            }
            serde_json::json!({
                "title": format!("Entry {item}"),
                "url": format!("story-{item}"),
                "summary": format!("Excerpt {item}"),
                "content_html": content
            })
        })
        .collect();
    let feed = serde_json::json!({ "title": "Updates", "items": items }).to_string();
    let extract = |find: bool| {
        extract_document(
            &feed,
            &page,
            Some("application/feed+json"),
            &ExtractOptions {
                find: find.then(|| "not-in-this-feed".into()),
                ..ExtractOptions::default()
            },
        )
        .unwrap()
    };
    let ordinary = extract(false);
    assert!(ordinary
        .completeness
        .contains(CompletenessFlags::URLS_OMITTED));
    assert!(ordinary.content.contains("Entry 2"));
    assert!(ordinary.warning.unwrap().contains("URL expansion limit"));
    let tiny = extract_document(
        &feed,
        &page,
        Some("application/feed+json"),
        &ExtractOptions {
            max_bytes: Some(256),
            ..ExtractOptions::default()
        },
    )
    .unwrap();
    let warning = tiny.warning.unwrap();
    assert!(warning.contains("URL expansion limit") && warning.contains("feed contains"));
    let searched = extract(true);
    assert!(searched
        .completeness
        .contains(CompletenessFlags::URLS_OMITTED));
    assert!(ordinary.projected_text_sha256.is_some());
    assert_eq!(
        ordinary.projected_text_sha256,
        searched.projected_text_sha256
    );
    let find = searched.find_result.unwrap();
    assert!(!find.complete && !find.certified_absent);
}

#[test]
fn json_html_fields_share_table_capacity_and_cannot_certify_clipped_misses() {
    let page = Url::parse("https://example.org/values.json").unwrap();
    let mut html = String::from("<table><tr>");
    for i in 0..64 {
        write!(html, "<th rowspan=32 colspan=32>H{i}</th>").unwrap();
    }
    html.push_str("</tr>");
    for i in 1..32 {
        write!(html, "<tr><td>row {i}</td></tr>").unwrap();
    }
    html.push_str("</table>");
    assert!(html.len() < 4096);
    let extract = |fields: usize, find: bool| {
        let fields: serde_json::Map<String, serde_json::Value> = (0..fields)
            .map(|i| (format!("table{i}"), serde_json::Value::String(html.clone())))
            .collect();
        extract_document(
            &serde_json::Value::Object(fields).to_string(),
            &page,
            Some("application/json"),
            &ExtractOptions {
                find: find.then(|| "not-in-these-tables".into()),
                ..ExtractOptions::default()
            },
        )
        .unwrap()
    };
    let small = extract(1, false);
    assert!(small.content.contains("H63"));
    assert!(!small
        .completeness
        .contains(CompletenessFlags::TABLES_CLIPPED));
    let cumulative = extract(5, false);
    assert!(cumulative
        .completeness
        .contains(CompletenessFlags::TABLES_CLIPPED));
    assert_eq!(
        cumulative.content.matches("table content omitted").count(),
        1
    );
    let find = extract(5, true).find_result.unwrap();
    assert!(!find.complete && !find.certified_absent);
}

#[test]
fn browser_reveals_share_link_and_resource_limits_across_snapshots() {
    use crate::extract::{merge_revealed_panels, RevealedPanelKind, RevealedPanelSnapshot};
    let page = Url::parse(&format!("https://example.org/{}/", "q".repeat(7000))).unwrap();
    let panels: Vec<_> = (0..3)
        .map(|n| {
            let mut html = format!("<p>Panel {n} details</p>");
            for i in 0..64 {
                write!(html, "<a href='asset-{n}-{i}.pdf'>record {n}-{i}</a> ").unwrap();
            }
            RevealedPanelSnapshot {
                kind: RevealedPanelKind::Tab,
                label: format!("Tab {n}"),
                section_heading: None,
                heading_level: 3,
                html,
            }
        })
        .collect();
    let mut doc = ExtractedDocument::default();
    merge_revealed_panels(&mut doc, &panels, false, &page, &ExtractOptions::default());
    assert!(doc.completeness.contains(CompletenessFlags::URLS_OMITTED));
    assert!(doc.content.contains("asset-0-0.pdf"));
    assert!(!doc.content.contains("asset-2-63.pdf"));
    assert!(doc.content.contains("record 2-63"));
    assert!(!doc.resources.is_empty());
    assert!(serde_json::to_vec(&doc.resources).unwrap().len() <= MAX_EXPANDED_URL_BYTES);
}
