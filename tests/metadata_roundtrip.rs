//! Unknown metadata belongs to its writer. A current reader must preserve
//! its exact value even when a JSON number does not fit any Rust integer.
mod common;

use common::{PlebCmd, TempStateDir};
use serde_json::Value;
use std::fs;

const EXTENSION: &str = r#"[ 1208925819614629174706299, -18446744073709551699, 1.20000000000000000001, {"escaped":"\u0041"} ]"#;

fn run(state: &TempStateDir, args: &[&str]) -> Value {
    let out = PlebCmd::new(state.path())
        .args(["--json"])
        .args(args)
        .output();
    assert!(
        out.status.success(),
        "{args:?} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn updating_settings_preserves_unknown_values_after_two_reopens() {
    let state = TempStateDir::new();
    for (section, key, first, next) in [
        ("stats", "--failure-log", "off", "host"),
        ("history", "--mode", "metadata", "rich"),
    ] {
        run(&state, &[section, "config", key, first]);
        let path = state.join(format!("{section}/config.json"));
        let raw = fs::read_to_string(&path).unwrap();
        fs::write(
            &path,
            raw.replacen('{', &format!(r#"{{"future":{EXTENSION},"#), 1),
        )
        .unwrap();
        for value in [next, first] {
            run(&state, &[section, "config", key, value]);
            let stored = fs::read_to_string(&path).unwrap();
            assert!(
                stored.contains(EXTENSION),
                "{section} rounded an extension: {stored}"
            );
            assert!(stored.contains(value));
        }
    }
}

#[test]
fn committing_a_new_member_preserves_collection_and_prior_member_extensions() {
    let state = TempStateDir::new();
    run(&state, &["evidence", "init", "snapshots"]);
    let path = state.join("evidence/snapshots/manifest.json");
    let input = state.write_private_file("source.md", "# Weather\n\nForecast one.\n");
    let import = [
        "evidence",
        "import",
        "snapshots",
        input.to_str().unwrap(),
        "--content-type",
        "text/markdown",
    ];
    let first = run(&state, &import);
    let citation = first["citation"].as_str().unwrap();
    let id = first["snapshot_id"].as_str().unwrap();
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest["future"] = "raw-placeholder".into();
    manifest["snapshots"][id]["future"] = "raw-placeholder".into();
    fs::write(
        &path,
        manifest
            .to_string()
            .replace("\"raw-placeholder\"", EXTENSION),
    )
    .unwrap();
    for n in [2, 3] {
        fs::write(&input, format!("# Weather\n\nForecast {n}.\n")).unwrap();
        run(&state, &import);
        let stored = fs::read_to_string(&path).unwrap();
        assert_eq!(stored.matches(EXTENSION).count(), 2);
        let original = run(&state, &["evidence", "read", citation, "--verify-blob"]);
        assert!(original["content"]
            .as_str()
            .unwrap()
            .contains("Forecast one"));
    }
}
