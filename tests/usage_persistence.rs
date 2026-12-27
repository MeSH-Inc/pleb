//! Exercise disk retention through the installed CLI contract using an isolated state directory.
mod common;

use common::{PlebCmd, TempStateDir};
use serde_json::{json, Value};
use std::fs;

fn stats(state: &TempStateDir, args: &[&str]) -> Value {
    let out = PlebCmd::new(state.path())
        .args(["--json", "stats"])
        .args(args)
        .output();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

const FAILURES: &str = "stats/failures.jsonl";
const FUTURE: &str =
    r#"{"ts":1672531202,"surface":"cli","op":"future_operation","kind":"opaque-secret"}"#;

fn failure(ts: u64) -> String {
    format!(
        r#" {{ "ts":{ts}, "surface":"cli","op":"fetch","kind":"timeout","future":{{"extra":"opaque-secret"}} }} "#
    )
}

#[test]
fn selective_reset_keeps_unknown_and_surviving_raw_failure_rows() {
    let state = TempStateDir::new();
    let known = failure(1_672_531_200);
    let kept = format!("{known}\r\n{FUTURE}\n{{torn\n{}", failure(1_672_531_201));
    let file = state.write_private_file(FAILURES, format!("{}\n{kept}", failure(1_672_531_199)));
    let reset = stats(&state, &["reset", "--before", "2023-01"]);
    assert_eq!(reset["failures_pruned"], 1);
    assert_eq!(fs::read(&file).unwrap(), kept.as_bytes());

    let report = stats(&state, &["--failures", "--since", "all"]);
    assert_eq!(report["failures"]["total_in_window"], 2);
    assert_eq!(report["failures"]["entries"][0]["ts"], 1_672_531_201u64);
    assert!(!report.to_string().contains("opaque-secret"));
    stats(&state, &["reset", "--before", "2023-01"]);
    assert_eq!(fs::read(&file).unwrap(), kept.as_bytes());
    assert_eq!(
        stats(&state, &["reset", "--failures"])["failures_cleared"],
        true
    );
    assert!(!file.exists());
}

#[test]
fn legacy_failure_ring_retains_the_latest_two_hundred_physical_rows_exactly() {
    for ending in ["", "\r\n"] {
        let state = TempStateDir::new();
        let mut rows: Vec<_> = (0..201)
            .map(|i| format!("{}\r\n", failure(1_672_531_200 + i)))
            .collect();
        rows.push(format!("{FUTURE}{ending}"));
        let file = state.write_private_file(FAILURES, rows.concat());
        for _ in 0..2 {
            let report = stats(&state, &["--failures", "--limit", "200", "--since", "all"]);
            assert_eq!(fs::read(&file).unwrap(), rows[2..].concat().as_bytes());
            let visible = report["failures"]["entries"].as_array().unwrap();
            assert_eq!(visible.len(), 199);
            assert_eq!(visible[0]["ts"], 1_672_531_400u64);
            assert_eq!(visible[198]["ts"], 1_672_531_202u64);
            assert!(!report.to_string().contains("opaque-secret"));
        }
    }
}

#[test]
fn unreadable_month_without_journal_warns_without_losing_readable_days() {
    let state = TempStateDir::new();
    let current = json!({"schema_version":1, "month":"2023-01",
        "days":{"2023-01-03":{"extract":{"total":2}}}});
    state.write_private_file("stats/2023-01.json", current.to_string());
    let report = stats(&state, &["--since", "all"]);
    assert_eq!(report["extract"]["total"], 2);
    assert!(report.get("usage_warning").is_none());
    for damaged in [
        r#"{"schema_version":999,"month":"2023-02","days":{}}"#,
        "{torn",
    ] {
        let file = state.write_private_file("stats/2023-02.json", damaged);
        let report = stats(&state, &["--since", "all"]);
        assert_eq!(report["extract"]["total"], 2);
        assert_eq!(report["window"]["active_days"], 1);
        assert!(report["usage_warning"]
            .as_str()
            .is_some_and(|w| w.contains("incomplete")));
        assert_eq!(fs::read(&file).unwrap(), damaged.as_bytes());
    }
}
