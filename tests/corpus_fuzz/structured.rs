// Semantic metamorphic witnesses shared by deterministic tests and libFuzzer.
use pleb::extract::{extract_document_bytes, ExtractOptions, FindTerms};
use url::Url;

struct Fixture<'a> {
    mime: &'a str,
    body: String,
    limit: Option<usize>,
    incomplete: bool,
}

fn verify(fixture: Fixture<'_>, early: &str, late: &str) {
    let url = Url::parse("https://fuzz.example/doc").unwrap();
    let options = ExtractOptions {
        max_entries: fixture.limit,
        ..Default::default()
    };
    let extract = |options: &ExtractOptions| {
        extract_document_bytes(fixture.body.as_bytes(), &url, Some(fixture.mime), options)
            .unwrap_or_else(|err| panic!("{} fixture rejected: {err}", fixture.mime))
    };
    let visible = extract(&options);
    assert!(
        visible.content.contains(early),
        "{} dropped first fact",
        fixture.mime
    );
    if !fixture.incomplete {
        assert!(
            !visible.is_source_incomplete(),
            "{} marked incomplete",
            fixture.mime
        );
        assert!(
            visible.content.contains(late),
            "{} dropped second fact",
            fixture.mime
        );
        // Use the data rows, not the order of frequency summaries.
        assert!(visible.content.rfind(early) < visible.content.rfind(late));
    }

    // One hit, one later hit (or withheld record), and a true miss. A skipped
    // or clipped record disallows *all* negative certificates in that scope.
    let missing = "neverOccurs513";
    let queried = extract(&ExtractOptions {
        find: FindTerms::new([early.to_owned(), late.to_owned(), missing.to_owned()]),
        ..options
    });
    let result = queried
        .find_result
        .expect("find must return structured outcomes");
    assert_eq!(
        result.complete, !fixture.incomplete,
        "{} completeness",
        fixture.mime
    );
    assert_eq!(result.terms.len(), 3);
    assert!(!result.certified_absent);
    let mut total = 0;
    for (term, literal) in result.terms.iter().zip([early, late, missing]) {
        let present = literal == early || (literal == late && !fixture.incomplete);
        assert_eq!(term.query, literal);
        // JSON and CSV can repeat facts in a frequency summary. Check
        // presence independently, then count literal occurrences in the projection.
        assert_eq!(
            term.total_matches > 0,
            present,
            "{} {literal}",
            fixture.mime
        );
        assert_eq!(term.total_matches, visible.content.matches(literal).count());
        assert_eq!(term.certified_absent, !present && !fixture.incomplete);
        total += term.total_matches;
    }
    assert_eq!(result.total_matches, total);
}

fn valid(mime: &'static str, body: String) -> Fixture<'static> {
    Fixture {
        mime,
        body,
        limit: None,
        incomplete: false,
    }
}

pub fn check(data: &[u8], mode: u8) {
    if mode == 3 {
        return check_yaml(data);
    }
    // Restrict generated facts to uncomplicated, unique text so neither
    // quoting nor decoder normalization can manufacture or erase the needle.
    let mut bytes = data.iter().copied().chain(std::iter::repeat(0));
    let first = bytes.next().unwrap();
    let second = bytes.next().unwrap();
    let early = format!("alpha{first}x");
    let late = format!("bravo{second}y");
    let note = if bytes.next().unwrap() % 2 == 0 {
        "東京"
    } else {
        "مدخل"
    };
    let newline = if bytes.next().unwrap() % 2 == 0 {
        "\n"
    } else {
        "\r\n"
    };
    let run = |fixture| verify(fixture, &early, &late);
    match mode {
        0 => {
            let rss = format!(
                "<rss version=\"2.0\"><channel><title>Updates</title>\
                 <item><title>Early</title><description>{note} {early}</description></item>\
                 <item><title>Late</title><description>{note} {late}</description></item>\
                 </channel></rss>"
            );
            let json = format!(
                r#"{{"version":"https://jsonfeed.org/version/1.1","title":"Updates","items":[{{"id":"1","title":"Early","content_text":"{note} {early}"}},{{"id":"2","title":"Late","content_text":"{note} {late}"}}]}}"#
            );
            for (mime, body) in [
                ("application/rss+xml", rss),
                ("application/feed+json", json),
            ] {
                run(valid(mime, body.clone()));
                run(Fixture {
                    limit: Some(1),
                    incomplete: true,
                    ..valid(mime, body)
                });
            }
            let dropped = format!(
                r#"{{"version":"https://jsonfeed.org/version/1.1","title":"Updates","items":[{{"id":"1","content_text":"{early}"}},"{late}"]}}"#
            );
            run(Fixture {
                incomplete: true,
                ..valid("application/feed+json", dropped)
            });
        }
        1 => {
            let first = format!(r#"{{"name":"{note} {early}"}}"#);
            let second = format!(r#"{{"name":"{note} {late}"}}"#);
            run(valid("application/json", format!("[{first},{second}]")));
            run(valid(
                "application/x-ndjson",
                format!("{first}{newline}{second}{newline}"),
            ));
            run(Fixture {
                incomplete: true,
                ..valid(
                    "application/x-ndjson",
                    format!("{first}{newline}{{bad:{late}{newline}"),
                )
            });
            for (mime, sep) in [("text/csv", ','), ("text/tab-separated-values", '\t')] {
                let table = format!(
                    "id{sep}name{newline}1{sep}\"{note} {early}\"{newline}2{sep}\"{note} {late}\"{newline}"
                );
                run(valid(mime, table));
            }
        }
        _ => {
            for (mime, header, point) in [
                ("text/vtt", "WEBVTT\n\n", '.'),
                ("application/x-subrip", "", ','),
            ] {
                let timed = |fraction: &str| {
                    format!(
                        "{header}1\n00:00:01{point}000 --> 00:00:03{point}000\n{note} {early}\n\n\
                         2\n00:00:04{point}{fraction} --> 00:00:06{point}{fraction}\n{note} {late}\n"
                    ).replace('\n', newline)
                };
                run(valid(mime, timed("000")));
                run(Fixture {
                    incomplete: true,
                    ..valid(mime, timed("00"))
                });
            }
        }
    }
}

/// Operation projection and literal lookup have deliberately different source
/// representations. A vendor comment stays searchable outside the summary.
fn check_yaml(data: &[u8]) {
    let mut values = data.iter().copied().chain(std::iter::repeat(0));
    let id = values.next().unwrap();
    let revision = values.next().unwrap();
    let action = if id % 2 == 0 { "get" } else { "post" };
    let newline = if revision % 2 == 0 { "\n" } else { "\r\n" };
    let key = format!("readStation{id}");
    let description = format!("loadedEdition{revision}");
    let comment = format!("vendorOnly{id}x{revision}");
    let source = format!(
        "openapi: 3.0.3\ninfo:\n  title: 駅\n  version: '1.0'\npaths:\n  /station/{id}:\n    {action}:\n      operationId: {key}\n      responses:\n        '200':\n          description: {description}\n# {comment}\n"
    ).replace('\n', newline);
    let url = Url::parse("https://fuzz.example/openapi.yaml").unwrap();
    let extract = |body: &str, options: &ExtractOptions| {
        extract_document_bytes(body.as_bytes(), &url, Some("application/yaml"), options).unwrap()
    };
    let summary = extract(&source, &ExtractOptions::default());
    let heading = format!("## {} /station/{id}", action.to_ascii_uppercase());
    let (_, operation) = summary
        .content
        .split_once(&heading)
        .expect("operation heading");
    assert!(operation.contains(&key) && operation.contains(&description));
    assert!(!summary.content.contains(&comment));
    let queried = extract(
        &source,
        &ExtractOptions {
            find: FindTerms::new([comment.clone(), "neverOccurs513".into()]),
            ..Default::default()
        },
    );
    let terms = queried.find_result.unwrap();
    assert!(terms.complete && queried.content.contains(&comment));
    assert_eq!(terms.terms.len(), 2);
    assert_eq!(terms.terms[0].total_matches, 1);
    assert!(!terms.terms[0].certified_absent);
    assert!(terms.terms[1].certified_absent);

    let multi = format!("{source}---{newline}second: {description}{newline}");
    let literal = extract(&multi, &ExtractOptions::default());
    assert_eq!(literal.content, multi);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feeds_include_capped_and_skipped_entries() {
        check(&[], 0);
        check(&[255, 17, 1, 1], 0);
    }

    #[test]
    fn tabular_json_and_transcript_witnesses() {
        for mode in [1, 2] {
            check(&[], mode);
            check(&[255, 17, 1, 1], mode);
        }
    }

    #[test]
    fn operation_and_literal_yaml_witnesses() {
        for id in [0, 1, 254, 255] {
            for revision in [0, 1, 254, 255] {
                check(&[id, revision], 3);
            }
        }
    }
}
