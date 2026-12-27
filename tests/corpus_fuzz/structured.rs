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
    match mode % 3 {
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
}
