//! Docs/16 gate 10: generated reference blocks and documented invocations stay current.

use pleb::arguments::{reference_table, ReferenceTable};
use std::path::Path;

const REFERENCE_DOCUMENTS: [&str; 2] = ["README-FULL.md", "llms-full.txt"];
const BLOCK_END: &str = "<!-- /pleb:reference -->";

fn block_start(name: &str) -> String {
    format!("<!-- pleb:reference {name} -->")
}

/// `text` with every reference block replaced by the generator's output, or the names of
/// blocks that are missing or repeated.
fn regenerated(text: &str) -> Result<String, Vec<String>> {
    let mut text = text.to_owned();
    let mut problems = Vec::new();
    for table in ReferenceTable::ALL {
        let start = block_start(table.name());
        let count = text.matches(&start).count();
        if count != 1 {
            problems.push(format!("{} appears {count} times", table.name()));
            continue;
        }
        let begin = text.find(&start).unwrap() + start.len();
        let end = begin
            + text[begin..]
                .find(BLOCK_END)
                .unwrap_or_else(|| panic!("{} block is not closed", table.name()));
        text.replace_range(begin..end, &format!("\n{}", reference_table(table)));
    }
    let blocks = text.matches("<!-- pleb:reference ").count();
    if blocks != ReferenceTable::ALL.len() {
        problems.push(format!(
            "{blocks} reference blocks, expected {}",
            ReferenceTable::ALL.len()
        ));
    }
    if problems.is_empty() {
        Ok(text)
    } else {
        Err(problems)
    }
}

/// Fails when a committed reference block differs from the generator's output; rewrites the
/// blocks when `PLEB_UPDATE_REFERENCE=1` is set.
#[test]
fn reference_blocks_are_current() {
    let update = std::env::var_os("PLEB_UPDATE_REFERENCE").is_some_and(|value| value == "1");
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut stale = Vec::new();
    for document in REFERENCE_DOCUMENTS {
        let path = root.join(document);
        let committed = std::fs::read_to_string(&path).unwrap();
        let current = regenerated(&committed)
            .unwrap_or_else(|problems| panic!("{document}: {}", problems.join("; ")));
        if current != committed {
            if update {
                std::fs::write(&path, current).unwrap();
            } else {
                stale.push(document);
            }
        }
    }
    assert!(
        stale.is_empty(),
        "stale reference blocks in {stale:?}; run PLEB_UPDATE_REFERENCE=1 cargo test --features cronet --test cli_tests reference_blocks_are_current"
    );
}
