//! Pages that nobody would write, about a million of them. Whatever a page holds, reading it has to come to an
//! end, soon and without a panic.
//!
//! What pleb makes of them is not looked at here, only that it does not get too deep. For the rest there are the
//! fixtures in `tests/corpus`.
//!
//! `cargo test` takes some of each set. All of them take a minute or two:
//!
//! ```sh
//! cargo test --profile preview --test generated_pages -- --ignored
//! ```

use std::collections::HashMap;
use std::panic::catch_unwind;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pleb::extract::html_tree::Html;
use pleb::extract::{
    extract_document, ExtractOptions, ExtractionScope as Scope, OutputFormat as Format,
    RevealPolicy as Reveal,
};
use url::Url;

#[path = "generated_pages/forms.rs"]
mod forms;
#[path = "generated_pages/invented.rs"]
mod invented;
#[path = "generated_pages/limits.rs"]
mod limits;
#[path = "generated_pages/made.rs"]
mod made;
#[path = "generated_pages/sites.rs"]
mod sites;

const THREADS: usize = 4;

/// The code that goes through a page can count on this.
const MAX_DEPTH: usize = 512;

/// Ways of reading a page that go through different code.
const WAYS: &[(Format, Scope, Reveal)] = &[
    (Format::Markdown, Scope::Clean, Reveal::Auto),
    (Format::Markdown, Scope::Article, Reveal::None),
    (Format::Markdown, Scope::Full, Reveal::All),
    (Format::Text, Scope::Article, Reveal::Auto),
];

fn check_depth(page: &str) {
    let html = Html::parse_document(page);
    let mut level = vec![html.tree.root()];
    let mut depth = 0;
    while !level.is_empty() {
        assert!(depth <= MAX_DEPTH, "too deep");
        level = level.iter().flat_map(|node| node.children()).collect();
        depth += 1;
    }
}

fn read(page: &str) {
    check_depth(page);
    let url = Url::parse("https://example.invalid/wiki/").unwrap();
    for &(format, scope, reveal) in WAYS {
        let options = ExtractOptions {
            format,
            scope,
            reveal,
            ..Default::default()
        };
        // To refuse a page is fine.
        let _ = extract_document(page, &url, Some("text/html"), &options);
    }
}

/// Fails at the first page that panics or takes longer than the limit. A thread that hangs is left behind.
fn check(set: &str, pages: Vec<String>, limit: Duration) {
    let pages = Arc::new(pages);
    let next = Arc::new(AtomicUsize::new(0));
    let (sender, events) = channel();
    for _ in 0..THREADS {
        let (pages, next, sender) = (pages.clone(), next.clone(), sender.clone());
        std::thread::spawn(move || loop {
            let number = next.fetch_add(1, Ordering::Relaxed);
            let Some(page) = pages.get(number) else { break };
            let start = Instant::now();
            let _ = sender.send((number, start, None));
            let result = catch_unwind(|| read(page));
            let _ = sender.send((number, start, Some((start.elapsed(), result.is_ok()))));
        });
    }
    drop(sender);
    let fail = |number: usize, what: &str| -> ! {
        let start: String = pages[number].chars().take(500).collect();
        panic!("page {number} of {set} {what}: {start:?}");
    };
    let mut running = HashMap::new();
    loop {
        match events.recv_timeout(limit) {
            Ok((number, start, None)) => _ = running.insert(number, start),
            Ok((number, _, Some((time, went_well)))) => {
                running.remove(&number);
                if !went_well {
                    fail(number, "panicked");
                } else if time > limit {
                    fail(number, &format!("took {time:?}"));
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if let Some((number, _)) = running.iter().find(|(_, start)| start.elapsed() > limit) {
            fail(*number, &format!("is not done after {limit:?}"));
        }
    }
}

fn files(folder: &str, ending: &str) -> Vec<String> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join(folder);
    let paths = std::fs::read_dir(folder).unwrap();
    let mut paths: Vec<_> = paths.map(|entry| entry.unwrap().path()).collect();
    paths.retain(|path| path.to_str().unwrap().ends_with(ending));
    paths.sort();
    let text = |path| String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned();
    paths.iter().map(text).collect()
}

/// What the rules for pages compare with is in their strings.
fn strings() -> Vec<String> {
    let rules = files("src/extract/dom", ".rs");
    rules
        .iter()
        .flat_map(|file| invented::strings(file.as_bytes()))
        .collect()
}

/// Every so many pages of each set.
fn check_small_pages(step: usize) {
    let strings = strings();
    let sites = sites::sites(1, 40_000);
    let sets = [
        (
            "corpus",
            made::mutated(1, 60_000, &files("tests/corpus", ".html")),
        ),
        ("changed sites", made::mutated(2, 30_000, &sites)),
        ("sites", sites),
        ("documents", invented::documents(strings.iter().cloned())),
        ("invented", invented::invented(1, 40_000, strings.clone())),
        ("placed", invented::placed(strings.into_iter())),
        ("styles", invented::styles()),
        ("limits", limits::limits()),
        ("formulas", forms::formulas()),
        ("grids", forms::grids()),
        ("code", forms::code()),
        ("diagrams", forms::diagrams()),
        ("notices", forms::notices()),
        ("scripted", forms::scripted()),
        ("characters", forms::characters()),
        ("numbers", made::numbers()),
        ("encodings", made::encodings()),
        ("foreign", made::foreign()),
        ("towers", made::towers()),
        ("tangles", made::tangles()),
        ("pairs", made::pairs()),
    ];
    for (name, pages) in sets {
        let pages = pages.into_iter().step_by(step).collect();
        check(name, pages, Duration::from_secs(10));
    }
}

#[test]
fn some_small_pages_are_read() {
    check_small_pages(97);
}

#[test]
#[ignore = "takes a minute, and much longer without optimisation"]
fn all_small_pages_are_read() {
    check_small_pages(1);
}

#[test]
#[ignore = "takes a minute, and is about speed"]
fn crowded_boxes_are_read_in_linear_time() {
    let pages = invented::crowds(strings().into_iter(), 100_000);
    check("crowds", pages, Duration::from_secs(2));
}

/// The same over and over, with all that is not closed in it.
#[test]
#[ignore = "takes a minute, and is about speed"]
fn repeated_pages_are_read_in_linear_time() {
    let every = |step: usize, pages: Vec<String>| pages.into_iter().step_by(step);
    let pages = made::open()
        .into_iter()
        .chain(every(40, made::tangles()))
        .chain(every(1_000, made::pairs()))
        .chain(every(100, made::foreign()))
        .chain(every(400, sites::sites(1, 40_000)))
        .chain(every(200, invented::invented(1, 40_000, strings())))
        .chain(files("tests/corpus", ".html"));
    let pages = pages.filter(|page| !page.is_empty());
    let pages = pages.map(|page| page.repeat((100_000 / page.len()).max(1)));
    check("repeated", pages.collect(), Duration::from_secs(2));
}
