use crate::common::TempStateDir;
use crate::pleb;

use std::fs;
use std::io::Write;
use std::process::Stdio;

fn run_with_stdin(args: &[&str], stdin_bytes: &[u8], pleb_home: &str) -> std::process::Output {
    let mut child = pleb(pleb_home)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pleb extract");
    if let Err(err) = child
        .stdin
        .as_mut()
        .expect("piped stdin")
        .write_all(stdin_bytes)
    {
        if err.kind() != std::io::ErrorKind::BrokenPipe {
            panic!("write stdin: {err:?}");
        }
    }
    child.wait_with_output().expect("wait pleb extract")
}

const TABBED_HTML: &str = concat!(
    "<!doctype html><html><head><title>SDK Tabs</title></head><body><main>",
    "<h1>SDK Tabs</h1>",
    "<h2>Install</h2>",
    "<div role=\"tablist\">",
    "<button role=\"tab\" id=\"t-js\" aria-controls=\"p-js\" aria-selected=\"true\">JavaScript</button>",
    "<button role=\"tab\" id=\"t-rs\" aria-controls=\"p-rs\" aria-selected=\"false\">Rust</button>",
    "</div>",
    "<div id=\"p-js\" role=\"tabpanel\" aria-labelledby=\"t-js\"><p>Run npm install sdk.</p></div>",
    "<div id=\"p-rs\" role=\"tabpanel\" aria-labelledby=\"t-rs\" hidden>",
    "<p>First Rust line for offset slicing check.</p>",
    "<p>Second Rust line with cargo add sdk details.</p>",
    "</div>",
    "<img width=\"800\" height=\"400\" src=\"/diagram.png\" alt=\"Arch diagram\">",
    "<form toolname=\"search_docs\" tooldescription=\"Search docs\"><input name=\"q\"></form>",
    "</main></body></html>"
);

#[test]
fn extract_stdin_file_reveal_section_offset_and_zero_home_touch() {
    let dir = TempStateDir::new();
    let html_file = dir.path().join("snapshot.html");
    fs::write(&html_file, TABBED_HTML).unwrap();

    // Even with an unwritable PLEB_HOME, offline extract succeeds without touching ~/.pleb or creating daemon.sock.
    let unwritable_home = "/dev/null/pleb-extract-nope";

    // 1. Stdin with the default `--reveal none` emits UI-Gated cue on stderr and keeps hidden Rust panel out.
    let stdin_none = run_with_stdin(
        &["extract", "--url", "https://docs.example.com/api", "-"],
        TABBED_HTML.as_bytes(),
        unwritable_home,
    );
    assert_eq!(stdin_none.status.code(), Some(0));
    let out_none = String::from_utf8_lossy(&stdin_none.stdout);
    let err_none = String::from_utf8_lossy(&stdin_none.stderr);
    assert!(
        out_none.contains("Run npm install sdk."),
        "stdout={out_none}"
    );
    assert!(!out_none.contains("cargo add sdk"), "stdout={out_none}");
    assert!(
        err_none
            .contains("UI-Gated: 1 tab in DOM (pass --reveal tabs) | untrusted labels: \"Rust\""),
        "stderr={err_none}"
    );
    assert!(!dir.path().join("daemon.sock").exists());

    // 2. File input with `--reveal tabs --section "Tab: Rust"` recovers Rust panel, then `--offset` continues cleanly.
    let sec_full = pleb(unwritable_home)
        .args([
            "--json",
            "extract",
            html_file.to_str().unwrap(),
            "--url",
            "https://docs.example.com/api",
            "--reveal",
            "tabs",
            "--section",
            "Tab: Rust",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(sec_full.status.code(), Some(0));
    let full_json: serde_json::Value = serde_json::from_slice(&sec_full.stdout).unwrap();
    let full_content = full_json["content"].as_str().unwrap();
    assert!(
        full_content.contains("### Tab: Rust"),
        "content={full_content}"
    );
    assert!(
        full_content.contains("cargo add sdk"),
        "content={full_content}"
    );
    assert!(
        !full_content.contains("npm install"),
        "content={full_content}"
    );
    assert!(full_json.get("ui_gates").is_none());

    let sec_head = pleb(unwritable_home)
        .args([
            "--json",
            "extract",
            html_file.to_str().unwrap(),
            "--url",
            "https://docs.example.com/api",
            "--reveal",
            "tabs",
            "--section",
            "Tab: Rust",
            "--max-bytes",
            "45",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(sec_head.status.code(), Some(0));
    let head_json: serde_json::Value = serde_json::from_slice(&sec_head.stdout).unwrap();
    assert_eq!(head_json["truncated"], true);
    let next_offset = head_json["next_offset"].as_u64().unwrap().to_string();

    let sec_tail = pleb(unwritable_home)
        .args([
            "--json",
            "extract",
            html_file.to_str().unwrap(),
            "--url",
            "https://docs.example.com/api",
            "--reveal",
            "tabs",
            "--section",
            "Tab: Rust",
            "--offset",
            &next_offset,
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(sec_tail.status.code(), Some(0));
    let tail_json: serde_json::Value = serde_json::from_slice(&sec_tail.stdout).unwrap();
    assert_eq!(tail_json["truncated"], false);
    assert!(
        tail_json["content"]
            .as_str()
            .unwrap()
            .contains("cargo add sdk"),
        "tail={tail_json:?}"
    );
}

#[test]
fn extract_manifests_paginate_and_atomic_output_preserves_existing_file_on_error() {
    let dir = TempStateDir::new();
    let out_path = dir.path().join("result.json");
    let unwritable_home = "/dev/null/pleb-extract-nope";

    // 1. Combined `--resources manifest --tools manifest` crosses `--max-bytes` boundary cleanly.
    let first = run_with_stdin(
        &[
            "--json",
            "extract",
            "--url",
            "https://docs.example.com/api",
            "--resources",
            "manifest",
            "--tools",
            "manifest",
            "--max-bytes",
            "120",
        ],
        TABBED_HTML.as_bytes(),
        unwritable_home,
    );
    assert_eq!(first.status.code(), Some(0));
    let first_json: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(first_json["truncated"], true);
    let mut offset = first_json["next_offset"].as_u64().unwrap();
    let mut combined = first_json["content"].as_str().unwrap().to_string();

    for _ in 0..10 {
        let off_str = offset.to_string();
        let next = run_with_stdin(
            &[
                "--json",
                "extract",
                "--url",
                "https://docs.example.com/api",
                "--resources",
                "manifest",
                "--tools",
                "manifest",
                "--max-bytes",
                "120",
                "--offset",
                &off_str,
            ],
            TABBED_HTML.as_bytes(),
            unwritable_home,
        );
        assert_eq!(next.status.code(), Some(0));
        let j: serde_json::Value = serde_json::from_slice(&next.stdout).unwrap();
        combined.push_str(j["content"].as_str().unwrap());
        if let Some(n) = j["next_offset"].as_u64() {
            assert!(n > offset);
            offset = n;
        } else {
            assert_eq!(j["truncated"], false);
            break;
        }
    }
    assert!(
        combined.contains("## Linked Resources"),
        "combined={combined}"
    );
    assert!(combined.contains("/diagram.png"), "combined={combined}");
    assert!(
        combined.contains("## Page Tools (WebMCP)"),
        "combined={combined}"
    );
    assert!(combined.contains("search_docs"), "combined={combined}");

    // 2. `--json -o <path>` writes valid JSON to `-o` with empty stdout.
    let write_ok = run_with_stdin(
        &[
            "--json",
            "extract",
            "--url",
            "https://docs.example.com/api",
            "-o",
            out_path.to_str().unwrap(),
        ],
        TABBED_HTML.as_bytes(),
        unwritable_home,
    );
    assert_eq!(write_ok.status.code(), Some(0));
    assert!(
        write_ok.stdout.is_empty(),
        "expected empty stdout with -o, got {:?}",
        String::from_utf8_lossy(&write_ok.stdout)
    );
    let written: serde_json::Value =
        serde_json::from_slice(&fs::read(&out_path).unwrap()).expect("valid JSON in -o file");
    assert_eq!(written["title"], "SDK Tabs");
    let before_bytes = fs::read(&out_path).unwrap();

    // 3. Failing extract (binary exit 5) never clobbers an existing `-o` file.
    let fail_bin = run_with_stdin(
        &[
            "--json",
            "extract",
            "--url",
            "https://docs.example.com/api",
            "-o",
            out_path.to_str().unwrap(),
        ],
        b"%PDF-1.7\n1 0 obj\n",
        unwritable_home,
    );
    assert_eq!(fail_bin.status.code(), Some(5));
    assert!(fail_bin.stdout.is_empty());
    assert_eq!(fs::read(&out_path).unwrap(), before_bytes);

    // 4. `--metadata-only` omits content while keeping `ui_gates`, requires `--json`, and conflicts with `-o`.
    let meta = run_with_stdin(
        &[
            "--json",
            "extract",
            "--url",
            "https://docs.example.com/api",
            "--metadata-only",
        ],
        TABBED_HTML.as_bytes(),
        unwritable_home,
    );
    assert_eq!(meta.status.code(), Some(0));
    let meta_json: serde_json::Value = serde_json::from_slice(&meta.stdout).unwrap();
    assert!(meta_json.get("content").is_none());
    assert_eq!(meta_json["ui_gates"][0]["kind"], "tablist");

    let meta_no_json = run_with_stdin(
        &[
            "extract",
            "--url",
            "https://docs.example.com/api",
            "--metadata-only",
        ],
        TABBED_HTML.as_bytes(),
        unwritable_home,
    );
    assert_eq!(meta_no_json.status.code(), Some(6));

    let meta_with_output = run_with_stdin(
        &[
            "--json",
            "extract",
            "--url",
            "https://docs.example.com/api",
            "--metadata-only",
            "-o",
            out_path.to_str().unwrap(),
        ],
        TABBED_HTML.as_bytes(),
        unwritable_home,
    );
    assert!(!meta_with_output.status.success());
    assert_eq!(fs::read(&out_path).unwrap(), before_bytes);
}

#[test]
fn octet_stream_requires_a_transcript_path_and_cues() {
    let dir = TempStateDir::new();
    let vtt = "WEBVTT\n\n00:00.000 --> 00:01.000\nHello";
    let late_nul = format!("<html><body>{}\0</body></html>", "x".repeat(9000));
    for (path, body, exit) in [
        ("track.VTT", vtt, 0),
        ("track.bin?name=track.vtt", vtt, 5),
        ("track.vtt", "WEBVTT comment", 5),
        ("track.srt", "1\n00:00:00,000 --> 00:00:01,000\nHello", 0),
        ("track.bin", &late_nul, 5),
    ] {
        let url = format!("https://example.org/{path}");
        let output = run_with_stdin(
            &[
                "extract",
                "-",
                "--url",
                &url,
                "--content-type",
                "application/octet-stream",
            ],
            body.as_bytes(),
            dir.path().to_str().unwrap(),
        );
        assert_eq!(output.status.code(), Some(exit), "{path}");
    }
}

#[test]
fn extract_flag_rejections_input_limits_binary_guard_and_utf16_success() {
    let unwritable_home = "/dev/null/pleb-extract-nope";
    let dir = TempStateDir::new();
    let blocked_out = dir.path().join("must-not-exist.json");

    // 1. Flag validation conflicts and unsupported options exit 1.
    for (args, expected_kind) in [
        (
            vec![
                "--json",
                "extract",
                "--url",
                "https://docs.example.com",
                "--focus",
                "sdk",
                "--section",
                "Install",
            ],
            "invalid_input",
        ),
        (
            vec![
                "--json",
                "extract",
                "--url",
                "https://docs.example.com",
                "--focus",
                "sdk",
                "--offset",
                "10",
            ],
            "invalid_input",
        ),
        (
            vec![
                "--json",
                "extract",
                "--max-response-bytes",
                "1024",
                "--url",
                "https://docs.example.com",
            ],
            "invalid_input",
        ),
        (
            vec![
                "--json",
                "extract",
                "--url",
                "https://docs.example.com",
                "--max-input-bytes",
                "0",
            ],
            "invalid_input",
        ),
        (
            vec![
                "--json",
                "extract",
                "--url",
                "https://docs.example.com",
                "--raw",
            ],
            "invalid_input",
        ),
        (
            vec![
                "--json",
                "extract",
                "--url",
                "https://docs.example.com",
                "--format",
                "axtree",
            ],
            "invalid_input",
        ),
        (
            vec![
                "--json",
                "extract",
                "--url",
                "https://docs.example.com",
                "--resources",
                "transcripts",
            ],
            "invalid_input",
        ),
        (
            vec!["--json", "extract", "--url", "ftp://docs.example.com/file"],
            "invalid_input",
        ),
        (
            vec![
                "--json",
                "extract",
                "--url",
                "https://user:pw@docs.example.com/",
            ],
            "invalid_input",
        ),
    ] {
        let out = run_with_stdin(&args, TABBED_HTML.as_bytes(), unwritable_home);
        assert_eq!(
            out.status.code(),
            Some(6),
            "expected exit 6 for {args:?}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let err_json: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err_json["kind"], expected_kind);
    }

    // 2. `--max-input-bytes` exact limit succeeds; `limit + 1` fails with `response_too_large`.
    let html_bytes = TABBED_HTML.as_bytes();
    let exact_str = html_bytes.len().to_string();
    let exact = run_with_stdin(
        &[
            "extract",
            "--url",
            "https://docs.example.com",
            "--max-input-bytes",
            &exact_str,
        ],
        html_bytes,
        unwritable_home,
    );
    assert_eq!(exact.status.code(), Some(0));

    let too_small_str = (html_bytes.len() - 1).to_string();
    let over = run_with_stdin(
        &[
            "--json",
            "extract",
            "--url",
            "https://docs.example.com",
            "--max-input-bytes",
            &too_small_str,
        ],
        html_bytes,
        unwritable_home,
    );
    assert_eq!(over.status.code(), Some(8));
    let over_json: serde_json::Value = serde_json::from_slice(&over.stderr).unwrap();
    assert_eq!(over_json["kind"], "response_too_large");

    // 3. Binary guard exit 5 with empty stdout and no `-o` file created.
    for (ct, payload) in [
        (None, b"%PDF-1.7\n%binary\n".as_slice()),
        (
            Some("text/html"),
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".as_slice(),
        ),
        (
            Some("text/html; charset=utf-8"),
            b"abc\x00def\x00ghi".as_slice(),
        ),
    ] {
        let mut args = vec![
            "--json",
            "extract",
            "--url",
            "https://docs.example.com",
            "-o",
            blocked_out.to_str().unwrap(),
        ];
        if let Some(c) = ct {
            args.push("--content-type");
            args.push(c);
        }
        let bin_out = run_with_stdin(&args, payload, unwritable_home);
        assert_eq!(bin_out.status.code(), Some(5));
        assert!(bin_out.stdout.is_empty());
        assert!(!blocked_out.exists());
        let err_json: serde_json::Value = serde_json::from_slice(&bin_out.stderr).unwrap();
        assert_eq!(err_json["kind"], "unsupported_content_type");
    }

    // 4. Valid UTF-16 LE BOM HTML succeeds despite alternating NUL bytes.
    let utf16_html = "<!doctype html><html><head><title>UTF16 Doc</title></head><body><main><p>Decoded UTF-16 prose.</p></main></body></html>";
    let mut utf16_bytes = vec![0xFFu8, 0xFEu8];
    for unit in utf16_html.encode_utf16() {
        utf16_bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let utf16_out = run_with_stdin(
        &["--json", "extract", "--url", "https://docs.example.com/u16"],
        &utf16_bytes,
        unwritable_home,
    );
    assert_eq!(
        utf16_out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&utf16_out.stderr)
    );
    let u16_json: serde_json::Value = serde_json::from_slice(&utf16_out.stdout).unwrap();
    assert_eq!(u16_json["title"], "UTF16 Doc");
    assert!(u16_json["content"]
        .as_str()
        .unwrap()
        .contains("Decoded UTF-16 prose."));
}

#[test]
fn extract_without_url_keeps_relative_links_and_omits_url_metadata() {
    let home = TempStateDir::new();
    let home = home.path().to_str().unwrap();
    let html = b"<html><body><main><h1>Guide</h1><p>See the <a href=\"/ref\">reference</a> page.</p></main></body></html>";

    let plain = run_with_stdin(&["extract", "-"], html, home);
    assert_eq!(
        plain.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&plain.stderr)
    );
    assert!(String::from_utf8_lossy(&plain.stdout).contains("[reference](/ref)"));

    let json = run_with_stdin(&["--json", "extract", "-"], html, home);
    assert_eq!(json.status.code(), Some(0));
    let payload: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert!(payload.get("url").is_none(), "payload={payload}");

    let url = "https://example.com/guide";
    let json = run_with_stdin(&["--json", "extract", "--url", url, "-"], html, home);
    assert_eq!(json.status.code(), Some(0));
    let payload: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(payload["url"], url);
}

#[test]
fn extract_repeatable_section_and_resource_kind_flags() {
    let home = TempStateDir::new();
    let home = home.path().to_str().unwrap();
    let output = run_with_stdin(
        &[
            "extract",
            "--json",
            "--metadata-only",
            "--url",
            "https://example.com/guide",
            "--section",
            "Install",
            "--section",
            "Missing",
            "--resource-kind",
            "document",
            "--resource-kind",
            "schema",
            "--resources",
            "manifest",
            "-",
        ],
        TABBED_HTML.as_bytes(),
        home,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(value.get("content").is_none());
    assert!(value.get("resources").is_none());
    assert!(value["content_bytes"].as_u64().unwrap() > 0);
    assert_eq!(value["sections"][0]["matched"], true);
    assert_eq!(value["sections"][1]["matched"], false);
    assert!(value["warning"].as_str().unwrap().contains("\"Missing\""));
    let plain = run_with_stdin(
        &[
            "extract",
            "--section",
            "Missing",
            "--section",
            "Absent",
            "-",
        ],
        TABBED_HTML.as_bytes(),
        home,
    );
    assert!(plain.status.success());
    let header = String::from_utf8(plain.stderr).unwrap();
    assert!(header.contains("Warning: section(s) not matched: \"Missing\", \"Absent\""));
    assert!(header.contains("--outline") && header.ends_with("ms\n\n"));

    for arguments in [
        vec!["--section", " "],
        vec![
            "--section",
            "Install",
            "--section",
            "Missing",
            "--offset",
            "1",
        ],
    ] {
        let mut args = vec!["--json", "extract", "-"];
        args.extend(arguments);
        let output = run_with_stdin(&args, TABBED_HTML.as_bytes(), home);
        assert_eq!(output.status.code(), Some(6));
        let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["kind"], "invalid_input");
    }
}

#[test]
fn standalone_svg_offers_only_supported_extract_flags() {
    let dir = TempStateDir::new();
    let file = dir.path().join("drawing.svg");
    fs::write(&file, "<svg><text>Diagram label</text></svg>").unwrap();
    let out = pleb(dir.path().to_str().unwrap())
        .arg("extract")
        .arg(file)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("--scope full"));
    for stream in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("--raw"));
    }
}

#[test]
fn plain_manifest_omits_body_and_raw_rejects_projection() {
    let dir = TempStateDir::new();
    let html = TABBED_HTML.replace(
        "<h2>Install</h2>",
        &format!(
            "<h2>Overview</h2><p>{}</p><h2>Install</h2>",
            "Detailed overview. ".repeat(1500)
        ),
    );
    let out = run_with_stdin(
        &[
            "extract",
            "--url",
            "https://example.org",
            "--metadata-only",
            "--resources",
            "manifest",
        ],
        html.as_bytes(),
        dir.path().to_str().unwrap(),
    );
    assert!(out.status.success(), "{:?}", out.stderr);
    let cues = String::from_utf8(out.stderr).unwrap();
    assert!(
        !cues.contains("Title:") && !cues.contains("Sections ("),
        "{cues}"
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("SDK Tabs") && text.contains("diagram.png") && !text.contains("npm install"),
        "{text}"
    );
    let out = pleb(dir.path())
        .args(["fetch", "--raw", "--max-bytes", "20", "https://example.org"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(6));
    let message = String::from_utf8(out.stderr).unwrap();
    assert!(message.contains("--raw") && message.contains("--max-bytes"));
    let out = pleb(dir.path())
        .args(["search", "--help"])
        .output()
        .unwrap();
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains("DuckDuckGo fallback"));
}

#[test]
fn plain_manifest_sanitizes_before_paginating() {
    let dir = TempStateDir::new();
    let html = TABBED_HTML
        .replace("SDK Tabs", "SDK\u{202e}\x1b Tabs")
        .replace("Install", "Inst\u{202e}\x07all")
        .replace("Arch diagram", "Arch\u{202e}\x1b diagram");
    for scope in ["clean", "article", "full"] {
        let run = |extra: &[&str]| {
            let mut args = vec![
                "extract",
                "--url",
                "https://example.org",
                "--scope",
                scope,
                "--resources",
                "manifest",
                "--metadata-only",
            ];
            args.extend_from_slice(extra);
            let out = run_with_stdin(&args, html.as_bytes(), dir.path().to_str().unwrap());
            let stderr = String::from_utf8(out.stderr).unwrap();
            assert!(out.status.success(), "{stderr}");
            let text = String::from_utf8(out.stdout).unwrap();
            assert!(!text.contains(['\x1b', '\x07']) && !stderr.contains(['\x1b', '\x07']));
            assert!(
                stderr.contains(&format!("Bytes: {} |", text.len())),
                "{stderr}"
            );
            (text, stderr)
        };
        let full = run(&[]).0;
        assert_eq!(full.contains('\u{202e}'), scope == "full", "{full}");
        assert!(full.contains("diagram.png"));
        let mut joined = String::new();
        loop {
            let (page, stderr) =
                run(&["--offset", &joined.len().to_string(), "--max-bytes", "128"]);
            assert!(!page.is_empty() && page.len() <= 128);
            joined.push_str(&page);
            assert!(full.starts_with(&joined));
            if !stderr.contains("Next-Offset:") {
                break;
            }
            assert!(stderr.contains(&format!("Next-Offset: {}", joined.len())));
        }
        assert_eq!(joined, full);
    }
}

#[test]
fn feed_limit_is_informational() {
    let dir = TempStateDir::new();
    let input = format!(
        "<rss><channel><item><title>A</title></item>
        <item><title>{}</title></item><item><title>C</title></item></channel></rss>",
        "B".repeat(100)
    );
    let clipped = run_with_stdin(
        &[
            "extract",
            "--content-type",
            "application/rss+xml",
            "--max-entries",
            "2",
            "--max-bytes",
            "48",
            "--json",
        ],
        input.as_bytes(),
        dir.path().to_str().unwrap(),
    );
    assert!(clipped.status.success());
    let result: serde_json::Value = serde_json::from_slice(&clipped.stdout).unwrap();
    assert_eq!(result["truncated"], true);
    assert!(
        result["warning"]
            .as_str()
            .unwrap()
            .contains("showing first 1"),
        "{result}"
    );
    let out = run_with_stdin(
        &[
            "extract",
            "--content-type",
            "application/rss+xml",
            "--max-entries",
            "1",
        ],
        b"<rss><channel><item><title>A</title></item><item><title>B</title></item></channel></rss>",
        dir.path().to_str().unwrap(),
    );
    let cue = String::from_utf8(out.stderr).unwrap();
    assert!(
        out.status.success() && cue.contains("--max-entries <N>") && !cue.contains("Warning:"),
        "{cue}"
    );
}

#[test]
fn offline_auto_reveal_and_manifest_use_static_pricing_page() {
    use pleb::policy::page_cache::{
        now_unix_secs, AcceptClass, PageCache, PageCacheKey, PageCacheStoreInput,
    };
    use pleb::transport::HttpCacheEvidence;
    let dir = TempStateDir::new();
    let cache = PageCache::new(dir.path().to_owned());
    let page = "https://example.org/pricing";
    let html = b"<main><h1>Pricing</h1><button role=switch aria-checked=false>Annual pricing</button><p>Starter plan</p><img width=800 height=600 alt='Pricing diagram' src='/plans.png'></main>";
    let store = |url: &str, strategy: &str, body: &[u8], mime: &str| {
        let key = PageCacheKey::build(&url.parse().unwrap(), AcceptClass::Html).key_hex();
        assert!(cache
            .store(
                cache.current_generation(),
                None,
                &key,
                &PageCacheStoreInput {
                    request_url: url.into(),
                    final_url: url.into(),
                    extract_base_url: None,
                    navigational_links: None,
                    status_code: 200,
                    content_type: Some(mime.into()),
                    strategy: strategy.into(),
                    content_outcome: pleb::fetch::ContentOutcome::Complete,
                    body
                },
                &HttpCacheEvidence {
                    cache_evidence_complete: true,
                    anonymous_cache_request: true,
                    markdown_discovery_checked: true,
                    cache_control: vec!["public, max-age=300".into()],
                    ..Default::default()
                },
                now_unix_secs()
            )
            .unwrap());
    };
    store(page, "cronet", html, "text/html");
    let run = |args: &[&str]| {
        let out = pleb(dir.path())
            .args(["fetch", "--no-daemon", "--no-web-bot-auth"])
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(out.status.success(), "{stderr}");
        (String::from_utf8(out.stdout).unwrap(), stderr)
    };
    let (text, stderr) = run(&[
        page,
        "--source",
        "literal",
        "--reveal",
        "all",
        "--metadata-only",
        "--resources",
        "manifest",
    ]);
    assert!(
        text.contains("plans.png") && !text.contains("Starter plan"),
        "{text}"
    );
    assert!(
        stderr.contains("Strategy: cronet") && stderr.contains("Cached: true"),
        "{stderr}"
    );
    let urls = [
        "https://example.org/alpha",
        "https://example.org/beta?key=secret",
    ];
    let strategies = ["markdown_negotiated", "markdown_mirror"];
    for (url, strategy) in urls.into_iter().zip(strategies) {
        store(url, strategy, b"# Example\n\nBody", "text/markdown");
    }
    let (_, stderr) = run(&urls);
    assert!(!stderr.contains("secret"), "{stderr}");
    for (url, strategy) in urls.into_iter().zip(strategies) {
        let url = url.split('?').next().unwrap();
        assert!(
            stderr.contains(&format!("[{url}] Using {strategy}")),
            "{stderr}"
        );
    }
}

#[test]
fn offline_html_focus_matches_escaped_identifier() {
    let dir = TempStateDir::new();
    let result = run_with_stdin(
        &[
            "extract",
            "--content-type",
            "text/html",
            "--focus",
            "foo.bar_baz",
            "-",
        ],
        b"<p>Test foo.bar_baz</p>",
        dir.path().to_str().unwrap(),
    );
    assert!(result.status.success());
    assert!(String::from_utf8_lossy(&result.stdout).contains(r"foo.bar\_baz"));
    assert!(!String::from_utf8_lossy(&result.stderr).contains("matched no sections"));
}
