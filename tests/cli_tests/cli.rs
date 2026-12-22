use crate::common::TempStateDir;

use std::fs;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command;

pub(super) async fn spawn_cli_test_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");

                let route = path.split('?').next().unwrap_or(path);
                let (status, ct, body): (&str, &str, &[u8]) = match route {
                    "/ok" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>CLI Test</title></head><body><main><p>Hello CLI.</p></main></body></html>",
                    ),
                    "/robots.txt" => ("200 OK","text/plain",b"User-agent: *\nDisallow: /denied\n"),
                    "/drawing.svg" => ("200 OK","image/svg+xml",b"<svg><text>Diagram label</text></svg>"),
                    "/js-shell" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>App</title></head><body><div id=\"root\"></div><script src=\"/app.js\"></script><noscript>You need to enable JavaScript to run this app.</noscript></body></html>",
                    ),
                    "/latest" => ("302 Found\r\nLocation: /levels", "text/plain", b""),
                    "/levels" => ("200 OK", "text/csv; charset=utf-8", b"station,level_cm\nPine,14\n"),
                    "/report.pdf" => ("200 OK", "text/html", include_str!("../corpus/frontier_report_signin.html").split_once('\n').unwrap().1.as_bytes()),
                    "/partial" => ("206 Partial Content", "application/pdf", b"%PDF-1.7"),
                    "/empty" => ("200 OK", "application/pdf", b""),
                    "/wrong.csv" => ("200 OK", "text/csv", b"%PDF-1.7\nbinary"),
                    "/fake.pdf" => ("200 OK", "application/pdf", b"not a document"),
                    "/blocked" => ("403 Forbidden", "text/html", b"Forbidden"),
                    "/missing" => ("404 Not Found", "text/plain", b"Not Found"),
                    "/file.pdf" => ("200 OK", "application/pdf", b"%PDF-1.7\nbinary"),
                    "/diagram.png" => (
                        "200 OK",
                        "image/png",
                        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
                    ),
                    "/fake.png" => (
                        "200 OK",
                        "image/png",
                        b"<!DOCTYPE html><html><body>soft 404</body></html>",
                    ),
                    _ => ("404 Not Found", "text/plain", b"unknown"),
                };
                let hdr = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(hdr.as_bytes()).await;
                let _ = socket.write_all(body).await;
            });
        }
    });

    format!("http://{}", addr)
}

#[tokio::test]
async fn checked_download_binds_one_file_to_a_local_citation() {
    let base = spawn_cli_test_server().await;
    let state = TempStateDir::new();
    let path = state.path().join("samples.csv");
    let file = path.to_str().unwrap();
    let bytes = b"station,level_cm\nPine,14\n";
    let digest = pleb::sha256_hex(bytes);
    let run = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pleb"));
        cmd.env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .arg("--state-dir")
            .arg(state.path())
            .arg("--json")
            .args(args);
        async move { cmd.output().await.unwrap() }
    };
    let url = format!("{base}/latest");
    let final_url = format!("{base}/levels");
    let saved = run(&[
        "fetch",
        "--no-daemon",
        &url,
        "--raw",
        "-o",
        file,
        "--expect-content-type",
        "Text/CSV",
        "--expect-sha256",
        &digest.to_uppercase(),
    ])
    .await;
    assert!(
        saved.status.success(),
        "{}",
        String::from_utf8_lossy(&saved.stderr)
    );
    let receipt: serde_json::Value = serde_json::from_slice(&saved.stdout).unwrap();
    assert_eq!(receipt["url"], url);
    assert_eq!(receipt["final_url"], final_url);
    assert_eq!(receipt["status_code"], 200);
    assert_eq!(receipt["content_type"], "text/csv; charset=utf-8");
    assert_eq!(receipt["byte_count"], bytes.len());
    assert_eq!(receipt["acquired_sha256"], digest);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(!state.path().join("evidence").exists());
    #[cfg(feature = "cronet")]
    assert!(!state.path().join("data").exists());

    let extract = [
        "extract",
        file,
        "--expect-sha256",
        &digest,
        "--find",
        "Pine",
    ];
    let offline = run(&extract).await;
    assert!(
        offline.status.success(),
        "{}",
        String::from_utf8_lossy(&offline.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&offline.stdout).unwrap();
    assert_eq!(doc["acquired_sha256"], digest);
    assert!(doc["content"].as_str().unwrap().contains("Pine"));
    assert!(!state.path().join("evidence").exists());

    let import = [
        "evidence",
        "import",
        "study",
        file,
        "--url",
        &final_url,
        "--content-type",
        "text/csv",
        "--expect-sha256",
        &digest,
    ];
    fs::write(&path, b"").unwrap();
    assert_eq!(run(&import).await.status.code(), Some(8));
    fs::write(&path, b"station,level_cm\nPine,17\n").unwrap();
    let offline = run(&extract).await;
    assert_eq!(offline.status.code(), Some(8));
    assert!(offline.stdout.is_empty());
    let changed = run(&import).await;
    assert_eq!(changed.status.code(), Some(8));
    let error: serde_json::Value = serde_json::from_slice(&changed.stderr).unwrap();
    assert_eq!(error["kind"], "digest_mismatch");
    assert!(!state.path().join("evidence/study/manifest.json").exists());
    fs::write(&path, bytes).unwrap();
    let stored = run(&import).await;
    assert!(
        stored.status.success(),
        "{}",
        String::from_utf8_lossy(&stored.stderr)
    );
    let citation: serde_json::Value = serde_json::from_slice(&stored.stdout).unwrap();
    assert_eq!(citation["origin_kind"], "local_import");
    assert_eq!(citation["acquired_sha256"], digest);
    let replay = run(&[
        "evidence",
        "read",
        citation["citation"].as_str().unwrap(),
        "--verify-blob",
    ])
    .await;
    let read: serde_json::Value = serde_json::from_slice(&replay.stdout).unwrap();
    assert_eq!(read["provenance"]["final_url"], final_url);
    assert_eq!(read["provenance"]["acquired_sha256"], digest);
    assert_eq!(read["integrity"]["blob_verified"], true);
    assert!(read["content"].as_str().unwrap().contains("14"));
}

#[tokio::test]
async fn checked_download_rejects_substitution_before_replacing_the_file() {
    let base = spawn_cli_test_server().await;
    let state = TempStateDir::new();
    let path = state.path().join("report.pdf");
    fs::write(&path, b"keep").unwrap();
    let fetch = |route: &str, flags: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pleb"));
        cmd.env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .arg("--state-dir")
            .arg(state.path())
            .args(["fetch", "--no-daemon", "--raw", "-o"])
            .arg(&path)
            .arg(format!("{base}{route}"))
            .args(flags);
        cmd
    };
    for (route, extra, kind) in [
        ("/report.pdf", vec![], "blocked"),
        ("/fake.png", vec![], "unsupported_content_type"),
        ("/fake.pdf", vec![], "unsupported_content_type"),
        (
            "/wrong.csv",
            vec!["--expect-content-type", "text/csv"],
            "unsupported_content_type",
        ),
        (
            "/file.pdf",
            vec!["--expect-content-type", "text/csv"],
            "unsupported_content_type",
        ),
        ("/partial", vec![], "http_error"),
        ("/empty", vec![], "unsupported_content_type"),
        ("/js-shell", vec![], "unsupported_content_type"),
        (
            "/ok",
            vec!["--expect-content-type", "application/pdf"],
            "unsupported_content_type",
        ),
        (
            "/file.pdf",
            vec!["--expect-sha256", &"0".repeat(64)],
            "digest_mismatch",
        ),
    ] {
        let result = fetch(route, &extra).arg("--json").output().await.unwrap();
        assert!(!result.status.success(), "{route}");
        assert!(result.stdout.is_empty());
        let error: serde_json::Value = serde_json::from_slice(&result.stderr).unwrap();
        assert_eq!(error["kind"], kind, "{route} {error}");
        assert_eq!(fs::read(&path).unwrap(), b"keep");
    }

    // A type pin alone enables the checks without changing plain file output.
    let pin = ["--expect-content-type", "application/pdf"];
    let refused = fetch("/fake.pdf", &pin).output().await.unwrap();
    assert_eq!(refused.status.code(), Some(5));
    assert_eq!(fs::read(&path).unwrap(), b"keep");
    let valid = fetch("/file.pdf", &pin).output().await.unwrap();
    assert!(valid.status.success());
    assert!(valid.stdout.is_empty());
    assert_eq!(fs::read(&path).unwrap(), b"%PDF-1.7\nbinary");

    // Unchecked raw saves still support inspecting a mislabeled response.
    let exact = fetch("/fake.pdf", &[]).output().await.unwrap();
    assert!(exact.status.success());
    assert_eq!(fs::read(&path).unwrap(), b"not a document");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_supports_value_enums_output_file_and_uniform_json_errors() {
    let base = spawn_cli_test_server().await;
    let state_dir = TempStateDir::new();
    let out_dir = TempStateDir::new();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");

    // 1. status --json emits structured JSON.
    let status_out = Command::new(pleb_bin)
        .env("PLEB_NO_KEYCHAIN", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["--json", "status"])
        .output()
        .await
        .unwrap();
    assert_eq!(status_out.status.code(), Some(0));
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(status_json["cef_renderer"]["expected_protocol"], "v6-meta");

    // 2. daemon status --json and session clear --json work cleanly.
    let daemon_out = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["daemon", "status", "--json"])
        .output()
        .await
        .unwrap();
    assert_eq!(daemon_out.status.code(), Some(0));
    let daemon_json: serde_json::Value = serde_json::from_slice(&daemon_out.stdout).unwrap();
    assert_eq!(daemon_json["running"], false);

    let session_out = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["session", "clear", "--json"])
        .output()
        .await
        .unwrap();
    assert_eq!(session_out.status.code(), Some(0));
    let session_json: serde_json::Value = serde_json::from_slice(&session_out.stdout).unwrap();
    assert_eq!(session_json["cleared"], true);

    // 3. Canonical value spellings only, and --json --metadata-only.
    for (flag, spelling) in [
        ("--format", "MD"),
        ("--format", "md"),
        ("--scope", "Clean"),
        ("--render", "no-js"),
        ("--render", "browser"),
        ("--source", "none"),
    ] {
        let rejected = Command::new(pleb_bin)
            .args(["--state-dir"])
            .arg(&state_dir)
            .args([
                "--json",
                "fetch",
                "--no-daemon",
                flag,
                spelling,
                &format!("{base}/ok"),
            ])
            .output()
            .await
            .unwrap();
        assert_eq!(rejected.status.code(), Some(6), "{flag} {spelling}");
        let error: serde_json::Value = serde_json::from_slice(&rejected.stderr).unwrap();
        assert_eq!(error["kind"], "invalid_input", "{flag} {spelling}");
    }
    let fetch_ok = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "fetch",
            "--no-daemon",
            "--format",
            "markdown",
            "--scope",
            "clean",
            "--render",
            "cronet",
            "--source",
            "literal",
            "--json",
            "--metadata-only",
            &format!("{base}/ok"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(
        fetch_ok.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&fetch_ok.stderr)
    );
    let meta_json: serde_json::Value = serde_json::from_slice(&fetch_ok.stdout).unwrap();
    assert_eq!(meta_json["status_code"], 200);
    assert!(meta_json.get("content").is_none());
    assert!(meta_json["content_bytes"].as_u64().unwrap() > 0);

    // 4. --raw --output writes exact bytes without touching stdout.
    let raw_path = out_dir.path().join("doc.pdf");
    let raw_out = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "fetch",
            "--raw",
            "--output",
            raw_path.to_str().unwrap(),
            &format!("{base}/file.pdf"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(
        raw_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&raw_out.stderr)
    );
    assert!(raw_out.stdout.is_empty());
    assert_eq!(fs::read(&raw_path).unwrap(), b"%PDF-1.7\nbinary");

    // 5. Failed fetch with --output must NOT create an empty file, and --json writes error JSON to stderr.
    let fail_path = out_dir.path().join("should-not-exist.md");
    let fail_404 = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "fetch",
            "--render",
            "cronet",
            "--output",
            fail_path.to_str().unwrap(),
            &format!("{base}/missing"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(fail_404.status.code(), Some(3));
    assert!(!fail_path.exists());
    let err_404_json: serde_json::Value = serde_json::from_slice(&fail_404.stderr).unwrap();
    assert_eq!(err_404_json["kind"], "http_error");
    assert_eq!(err_404_json["exit_code"], 3);

    // 6. 403 -> exit 2, PDF in non-raw -> exit 5, raw+json conflict -> exit 1.
    let fail_403 = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "fetch",
            "--render",
            "cronet",
            &format!("{base}/blocked"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(fail_403.status.code(), Some(2));
    let err_403_json: serde_json::Value = serde_json::from_slice(&fail_403.stderr).unwrap();
    assert_eq!(err_403_json["kind"], "blocked");

    let fail_pdf = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "fetch",
            "--render",
            "cronet",
            &format!("{base}/file.pdf"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(fail_pdf.status.code(), Some(5));
    let err_pdf_json: serde_json::Value = serde_json::from_slice(&fail_pdf.stderr).unwrap();
    assert_eq!(err_pdf_json["kind"], "unsupported_content_type");

    let fail_raw_json = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["--json", "fetch", "--raw", &format!("{base}/file.pdf")])
        .output()
        .await
        .unwrap();
    assert_eq!(fail_raw_json.status.code(), Some(6));
    let err_raw_json: serde_json::Value = serde_json::from_slice(&fail_raw_json.stderr).unwrap();
    assert_eq!(err_raw_json["kind"], "invalid_input");

    // 7. search error without BRAVE_API_KEY respects global --json envelope.
    let fail_search = Command::new(pleb_bin)
        .env("PLEB_NO_KEYCHAIN", "1")
        .env_remove("BRAVE_API_KEY")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["search", "--provider", "brave", "--json", "rust"])
        .output()
        .await
        .unwrap();
    assert_eq!(fail_search.status.code(), Some(1));
    let err_search_json: serde_json::Value = serde_json::from_slice(&fail_search.stderr).unwrap();
    assert_eq!(err_search_json["kind"], "search_error");

    let _ = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["daemon", "stop"])
        .output()
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn localhost_batch_robots_redacts_sensitive_urls_and_fetch_svg_keeps_raw() {
    let base = spawn_cli_test_server().await;
    let state = TempStateDir::new();
    let fetch = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pleb"));
        cmd.env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .arg("--state-dir")
            .arg(&state)
            .args([
                "fetch",
                "--no-daemon",
                "--render",
                "cronet",
                "--robots",
                "respect",
            ]);
        cmd
    };
    for jsonl in [false, true] {
        let mut cmd = fetch();
        if jsonl {
            cmd.arg("--jsonl");
        }
        let output = cmd
            .args([
                format!("{base}/denied/SECRET?access_token=SECRET#private"),
                format!("{base}/denied/public"),
            ])
            .output()
            .await
            .unwrap();
        let report = String::from_utf8_lossy(if jsonl {
            &output.stdout
        } else {
            &output.stderr
        });
        assert!(
            report.contains("/denied/public") && report.contains("robots.txt"),
            "{report}"
        );
        for forbidden in ["SECRET", "access_token", "private"] {
            assert!(!report.contains(forbidden), "{report}");
        }
        if jsonl {
            let rows: Vec<serde_json::Value> = report
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert!(rows
                .iter()
                .any(|row| row["url"] == base && row["kind"] == "robots_disallowed"));
        }
    }
    let output = fetch()
        .arg(format!("{base}/drawing.svg"))
        .output()
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&output.stdout).contains("--scope full or --raw"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_batch_fetch_modes_stdin_and_flag_conflicts() {
    use tokio::io::AsyncWriteExt as _;

    let base = spawn_cli_test_server().await;
    let state_dir = TempStateDir::new();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");

    // 1. Multi-URL --json returns ordered JSON array.
    let batch_json = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "fetch",
            "--render",
            "cronet",
            "--concurrency",
            "2",
            &format!("{base}/ok"),
            &format!("{base}/ok?v=2"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(batch_json.status.code(), Some(0));
    let arr: serde_json::Value = serde_json::from_slice(&batch_json.stdout).unwrap();
    let items = arr.as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["url"], format!("{base}/ok"));
    assert_eq!(items[1]["url"], format!("{base}/ok?v=2"));

    // 2. Multi-URL --jsonl --metadata-only streams one line per URL without content.
    let batch_jsonl = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "fetch",
            "--render",
            "cronet",
            "--jsonl",
            "--metadata-only",
            &format!("{base}/ok"),
            &format!("{base}/missing"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(batch_jsonl.status.code(), Some(4));
    let stdout_str = String::from_utf8_lossy(&batch_jsonl.stdout);
    let lines: Vec<serde_json::Value> = stdout_str
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert!(lines
        .iter()
        .any(|v| v["ok"] == true && v.get("content").is_none()));
    assert!(lines
        .iter()
        .any(|v| v["ok"] == false && v["exit_code"] == 3));

    // 3. Multi-URL default markdown prints numbered sections.
    let batch_md = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "fetch",
            "--render",
            "cronet",
            &format!("{base}/ok"),
            &format!("{base}/ok?n=2"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(batch_md.status.code(), Some(0));
    let md_out = String::from_utf8_lossy(&batch_md.stdout);
    assert!(md_out.contains("## [1/2]"));
    assert!(md_out.contains("## [2/2]"));

    // 4. Stdin '-' with 1 URL still emits a 1-element JSON array.
    let mut child = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["--json", "fetch", "--render", "cronet", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("\n# comment\n{base}/ok\n\n").as_bytes())
        .await
        .unwrap();
    let stdin_out = child.wait_with_output().await.unwrap();
    assert_eq!(stdin_out.status.code(), Some(0));
    let stdin_arr: serde_json::Value = serde_json::from_slice(&stdin_out.stdout).unwrap();
    assert_eq!(stdin_arr.as_array().unwrap().len(), 1);

    // 5. Empty stdin -> exit 1 with JSON error envelope.
    let mut empty_child = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["--json", "fetch", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    empty_child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"# only comment\n\n")
        .await
        .unwrap();
    let empty_out = empty_child.wait_with_output().await.unwrap();
    assert_eq!(empty_out.status.code(), Some(6));
    let empty_err: serde_json::Value = serde_json::from_slice(&empty_out.stderr).unwrap();
    assert_eq!(empty_err["kind"], "invalid_input");

    // 6. Uniform all-fail -> exit 3; heterogeneous all-fail -> exit 1.
    let uniform_fail = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "fetch",
            "--render",
            "cronet",
            &format!("{base}/missing"),
            &format!("{base}/missing2"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(uniform_fail.status.code(), Some(3));

    let hetero_fail = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "fetch",
            "--render",
            "cronet",
            &format!("{base}/blocked"),
            &format!("{base}/missing"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(hetero_fail.status.code(), Some(1));

    // 7. Flag conflicts return exit 6.
    for args in [
        vec![
            "fetch",
            "--raw",
            &format!("{base}/ok"),
            &format!("{base}/ok"),
        ],
        vec![
            "fetch",
            "--output",
            "/tmp/unused.md",
            &format!("{base}/ok"),
            &format!("{base}/ok"),
        ],
        vec!["fetch", "--json", "--jsonl", &format!("{base}/ok")],
        vec!["fetch", "--metadata-only", &format!("{base}/ok")],
        vec!["search", "--urls-only", "--json", "rust"],
    ] {
        let out = Command::new(pleb_bin)
            .args(["--state-dir"])
            .arg(&state_dir)
            .args(&args)
            .output()
            .await
            .unwrap();
        assert_eq!(out.status.code(), Some(6), "expected exit 6 for {args:?}");
    }

    let _ = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["daemon", "stop"])
        .output()
        .await;
}

fn wave14_batch_stdin_command(state: &TempStateDir) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pleb"));
    command
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1");
    crate::common::scrub_proxy_env_tokio(&mut command);
    command
        .args(["--state-dir"])
        .arg(state)
        .args([
            "fetch",
            "--no-daemon",
            "--render",
            "cronet",
            "--jsonl",
            "--concurrency",
            "16",
            "-",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    command
}

#[tokio::test]
async fn wave14_cli_jsonl_stream_flushes_before_eof_and_stops_on_broken_pipe() {
    use serde_json::Value;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let base = spawn_cli_test_server().await;
    let state = TempStateDir::new();
    let mut child = wave14_batch_stdin_command(&state).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    stdin
        .write_all(format!("# comment\r\n  \r\n{base}/ok\r\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(15), stdout.read_line(&mut line))
        .await
        .expect("first URL must flush while stdin remains open")
        .unwrap();
    let item: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(item["ok"], true);
    stdin
        .write_all(format!("{base}/missing").as_bytes())
        .await
        .unwrap();
    drop(stdin);
    line.clear();
    stdout.read_line(&mut line).await.unwrap();
    let item: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(item["exit_code"], 3);
    assert_eq!(child.wait().await.unwrap().code(), Some(4));

    let mut child = wave14_batch_stdin_command(&state).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    drop(child.stdout.take());
    stdin
        .write_all(format!("{base}/ok\n").as_bytes())
        .await
        .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .expect("broken stdout must exit with stdin still open")
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    drop(stdin);

    for (paths, status) in [
        (["/ok", "/ok?n=2"], 0),
        (["/missing", "/missing?n=2"], 3),
        (["/missing", "/blocked"], 1),
    ] {
        let mut child = wave14_batch_stdin_command(&state).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(format!("{base}{}\n{base}{}", paths[0], paths[1]).as_bytes())
            .await
            .unwrap();
        drop(stdin);
        let output = child.wait_with_output().await.unwrap();
        assert_eq!(output.status.code(), Some(status), "{output:?}");
        let records: Vec<Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
    }

    let mut child = wave14_batch_stdin_command(&state).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    stdin
        .write_all(format!("{base}/ok\n").as_bytes())
        .await
        .unwrap();
    line.clear();
    tokio::time::timeout(Duration::from_secs(15), stdout.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["ok"], true);
    stdin.write_all(&vec![b'x'; 16 * 1024 + 1]).await.unwrap();
    let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stderr).unwrap()["kind"],
        "io_error"
    );
    drop(stdin);
}

#[tokio::test]
async fn wave14_cli_jsonl_stdin_validates_empty_and_bounded_input_offline() {
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let state = TempStateDir::new();
    for break_pipe in [false, true] {
        let mut child = wave14_batch_stdin_command(&state).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        if break_pipe {
            drop(stdout);
            stdin.write_all(b"invalid-url\n").await.unwrap();
            let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
                .await
                .expect("broken stdout must exit with stdin still open")
                .unwrap();
            assert_eq!(output.status.code(), Some(0), "{output:?}");
            assert!(output.stderr.is_empty(), "{output:?}");
        } else {
            stdin
                .write_all(b"# comment\r\n\r\ninvalid-url\r\n")
                .await
                .unwrap();
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(15), stdout.read_line(&mut line))
                .await
                .expect("first item must flush while stdin remains open")
                .unwrap();
            let item: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(item["kind"], "invalid_url");
            stdin.write_all(b"second-invalid-url").await.unwrap();
            drop(stdin);
            line.clear();
            stdout.read_line(&mut line).await.unwrap();
            let item: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(item["url"], "second-invalid-url");
            assert_eq!(child.wait().await.unwrap().code(), Some(6));
        }
    }
    for (input, kind, expected_code) in [
        (b"# comment\r\n   ".to_vec(), "invalid_input", 6),
        (vec![b'x'; 16 * 1024 + 1], "io_error", 1),
        (vec![0xff, b'\n'], "io_error", 1),
    ] {
        let mut child = wave14_batch_stdin_command(&state).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&input).await.unwrap();
        if kind == "invalid_input" {
            drop(stdin);
        }
        let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
            .await
            .expect("oversize and malformed lines must fail without stdin EOF")
            .unwrap();
        assert_eq!(output.status.code(), Some(expected_code), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["kind"], kind);
    }
    #[cfg(unix)]
    {
        use std::process::Stdio;

        let path = state.path().join("descriptor");
        let write_only = fs::File::create(&path).unwrap();
        let output = wave14_batch_stdin_command(&state)
            .stdin(Stdio::from(write_only))
            .output()
            .await
            .unwrap();
        let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(error["kind"], "io_error");

        let read_only = fs::File::open(path).unwrap();
        let mut child = wave14_batch_stdin_command(&state)
            .stdout(Stdio::from(read_only))
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"invalid-url\n").await.unwrap();
        let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
            .await
            .expect("a stdout write error must exit without stdin EOF")
            .unwrap();
        let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(error["kind"], "io_error");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn wave14_cli_authenticated_jsonl_checks_every_origin_before_fetching() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let state = TempStateDir::new();
    let storage = state.path().join("storage.json");
    fs::write(&storage, br#"{"cookies":[{"name":"sid","value":"fixture","domain":"localhost","path":"/","expires":-1,"httpOnly":true,"secure":false,"sameSite":"Lax"}]}"#).unwrap();
    fs::set_permissions(&storage, fs::Permissions::from_mode(0o600)).unwrap();
    let mut child = wave14_batch_stdin_command(&state)
        .args(["--cookie-domain", "localhost", "--storage-state"])
        .arg(storage)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let port = listener.local_addr().unwrap().port();
    stdin
        .write_all(
            format!("http://localhost:{port}/authorized\nhttps://outside.invalid/outside-pin\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    drop(stdin);
    let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .expect("preflight must finish without contacting the origin")
        .unwrap();
    assert_eq!(output.status.code(), Some(6), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["kind"], "invalid_input");
    assert!(error["error"]
        .as_str()
        .unwrap()
        .contains("outside --cookie-domain"));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn adversarial_status_json_defaults_and_readme_contract_parity() {
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");
    let state_dir = TempStateDir::new();

    // `pleb status --json` must emit clean default daemon fields when no daemon is running.
    let out = Command::new(pleb_bin)
        .args(["--state-dir"])
        .arg(state_dir.path())
        .args(["status", "--json"])
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "status --json failed");
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["daemon"]["running"], false);
    assert_eq!(val["daemon"]["active_requests"], 0);
    assert_eq!(val["cef_renderer"]["expected_protocol"], "v6-meta");
    assert_eq!(val["cdp_renderer"]["configured"], false);
    assert_eq!(val["cdp_renderer"]["prefer_cdp"], false);
    assert_eq!(val["agent_identity"]["jwk_configured"], false);
    assert_eq!(val["page_cache"]["entries"], 0);
    assert_eq!(val["page_cache"]["bytes"], 0);

    // README.md, README-FULL.md, llms.txt, and llms-full.txt must maintain canonical branding,
    // valid relative file links, valid heading anchors, and CLI/schema contract parity without retired identifiers.
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let readme = std::fs::read_to_string(manifest_dir.join("README.md")).unwrap();
    let readme_full = std::fs::read_to_string(manifest_dir.join("README-FULL.md")).unwrap();
    let llms_txt = std::fs::read_to_string(manifest_dir.join("llms.txt")).unwrap();
    let llms_full_txt = std::fs::read_to_string(manifest_dir.join("llms-full.txt")).unwrap();
    let license = std::fs::read_to_string(manifest_dir.join("LICENSE")).unwrap();

    for (doc_name, doc_text) in [
        ("README.md", &readme),
        ("README-FULL.md", &readme_full),
        ("llms.txt", &llms_txt),
        ("llms-full.txt", &llms_full_txt),
    ] {
        assert!(
            doc_text.contains("pleb"),
            "{doc_name} missing canonical pleb name"
        );
        assert!(
            doc_text.contains("Memory Sync Hub LLC"),
            "{doc_name} missing Memory Sync Hub LLC attribution"
        );
    }
    assert!(
        license.contains("Memory Sync Hub LLC"),
        "LICENSE missing Memory Sync Hub LLC copyright line"
    );
    let cargo_toml = std::fs::read_to_string(manifest_dir.join("Cargo.toml")).unwrap();
    for required_meta in [
        "name = \"pleb\"",
        "authors = [\"Memory Sync Hub LLC\"]",
        "readme = \"README.md\"",
        "repository = \"https://github.com/MeSH-Inc/pleb\"",
    ] {
        assert!(
            cargo_toml.contains(required_meta),
            "Cargo.toml missing expected metadata: {required_meta}"
        );
    }

    fn extract_markdown_anchors(md: &str) -> std::collections::HashSet<String> {
        let mut anchors = std::collections::HashSet::new();
        let mut fence_len: Option<usize> = None;
        for line in md.lines() {
            let trimmed = line.trim_start();
            let ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
            if ticks >= 3 {
                match fence_len {
                    None => {
                        fence_len = Some(ticks);
                        continue;
                    }
                    Some(open) if ticks >= open && trimmed[ticks..].trim().is_empty() => {
                        fence_len = None;
                        continue;
                    }
                    Some(_) => continue,
                }
            }
            if fence_len.is_some() {
                continue;
            }
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
                let heading = trimmed[hashes + 1..].trim();
                let slug: String = heading
                    .to_ascii_lowercase()
                    .chars()
                    .filter_map(|c| match c {
                        'a'..='z' | '0'..='9' | '-' | '_' => Some(c),
                        ' ' => Some('-'),
                        _ => None,
                    })
                    .collect();
                anchors.insert(slug);
            }
        }
        anchors
    }

    fn extract_markdown_link_targets(md: &str) -> Vec<String> {
        let mut targets = Vec::new();
        let mut fence_len: Option<usize> = None;
        for line in md.lines() {
            let trimmed = line.trim_start();
            let ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
            if ticks >= 3 {
                match fence_len {
                    None => {
                        fence_len = Some(ticks);
                        continue;
                    }
                    Some(open) if ticks >= open && trimmed[ticks..].trim().is_empty() => {
                        fence_len = None;
                        continue;
                    }
                    Some(_) => continue,
                }
            }
            if fence_len.is_some() {
                continue;
            }
            let bytes = line.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b']' && bytes.get(i + 1) == Some(&b'(') {
                    let start = i + 2;
                    let mut depth = 1usize;
                    let mut j = start;
                    while j < bytes.len() && depth > 0 {
                        match bytes[j] {
                            b'(' => depth += 1,
                            b')' => depth -= 1,
                            _ => {}
                        }
                        if depth > 0 {
                            j += 1;
                        }
                    }
                    if depth == 0 && j > start {
                        let target = line[start..j]
                            .split_whitespace()
                            .next()
                            .unwrap_or("")
                            .trim_matches(|c| c == '<' || c == '>');
                        if !target.is_empty() {
                            targets.push(target.to_string());
                        }
                    }
                    i = j + 1;
                } else {
                    i += 1;
                }
            }
        }
        targets
    }

    let readme_anchors = extract_markdown_anchors(&readme);
    let full_anchors = extract_markdown_anchors(&readme_full);
    let llms_anchors = extract_markdown_anchors(&llms_txt);
    let llms_full_anchors = extract_markdown_anchors(&llms_full_txt);
    let mut readme_full_anchor_links = 0usize;
    let mut full_internal_anchor_links = 0usize;
    let mut relative_file_links = 0usize;

    for (doc_name, doc_text, self_anchors) in [
        ("README.md", &readme, &readme_anchors),
        ("README-FULL.md", &readme_full, &full_anchors),
        ("llms.txt", &llms_txt, &llms_anchors),
        ("llms-full.txt", &llms_full_txt, &llms_full_anchors),
    ] {
        for target in extract_markdown_link_targets(doc_text) {
            if target.starts_with("http://")
                || target.starts_with("https://")
                || target.starts_with("mailto:")
            {
                continue;
            }
            if let Some(anchor) = target.strip_prefix('#') {
                assert!(
                    self_anchors.contains(anchor),
                    "{doc_name} links to missing internal anchor: #{anchor}"
                );
                if doc_name == "README-FULL.md" {
                    full_internal_anchor_links += 1;
                }
                continue;
            }
            let (rel_path, opt_anchor) = match target.split_once('#') {
                Some((path, anchor)) => (path, Some(anchor)),
                None => (target.as_str(), None),
            };
            assert!(
                manifest_dir.join(rel_path).exists(),
                "{doc_name} links to missing relative path: {rel_path}"
            );
            relative_file_links += 1;
            if let Some(anchor) = opt_anchor {
                let target_anchors = if rel_path == "README-FULL.md" {
                    readme_full_anchor_links += 1;
                    &full_anchors
                } else if rel_path == "README.md" {
                    &readme_anchors
                } else if rel_path == "llms.txt" {
                    &llms_anchors
                } else if rel_path == "llms-full.txt" {
                    &llms_full_anchors
                } else {
                    continue;
                };
                assert!(
                    target_anchors.contains(anchor),
                    "{doc_name} links to missing anchor {rel_path}#{anchor}"
                );
            }
        }
    }
    assert!(
        readme_full_anchor_links >= 4,
        "README.md should link to README-FULL.md sections (found {readme_full_anchor_links})"
    );
    assert!(
        full_internal_anchor_links >= 10,
        "README-FULL.md Contents should link to internal sections (found {full_internal_anchor_links})"
    );
    assert!(
        relative_file_links >= 6,
        "README docs should contain verified relative file links (found {relative_file_links})"
    );

    // README-FULL.md keeps its capability anchors; documentation.rs checks option names.
    for required in [
        "v6-meta",
        "PLEB_CEF_RENDERER",
        "PLEB_NO_HOME_CEF",
        "PLEB_DAEMON_EXECUTABLE",
        "daemon.sock",
        "raw_source",
        "markdown_mirror",
        "markdown_negotiated",
        "RSS 2.0",
        "artifacts/",
        "<svg>",
        ".vtt",
        ".srt",
        "pleb auth set",
        "pleb auth remove",
        "pleb auth status",
        "PLEB_NO_KEYCHAIN=1",
        "TAVILY_API_KEY",
        "SERPER_API_KEY",
        "EXA_API_KEY",
        "SEARXNG_URL",
        "federated",
        "exact",
        "semantic",
        "FetchOutput",
        "BatchItemResult",
        "StagedAssetOutput",
        "ResourceDescriptor",
        "SearchResponse",
        "StatusJson",
        "CrawlResult",
        "MapResult",
        "corpus_benchmark",
        "Firecrawl",
        "Jina Reader",
        "Crawl4AI",
        "crates.io",
        "packaging/homebrew/pleb.rb",
        "web-bot-auth",
        "cdp-access",
        "workerd",
        "pleb skill install",
        "warning",
        "content_outcome",
        "acquired_sha256",
        "representation_url",
        "failed_pages",
        "next_offset",
        "pleb mcp",
        "pleb setup",
        "hook claude-webfetch",
        "PLEB_CLAUDE_SETTINGS",
        "init-web-bot-auth",
        "block_reason",
        "pleb extract",
        "cdp_attach",
        "ui_gates",
        "UiGateDescriptor",
        "ExtractOutput",
        "UI-Gated:",
        "Network XHR",
        "page_cache",
        "page-cache/",
        "image_only_document",
        "pleb_extract",
        "NDJSON",
    ] {
        assert!(
            readme_full.contains(required),
            "README-FULL.md missing documented capability: {required}"
        );
    }
    for required in [
        "pleb",
        "Memory Sync Hub LLC",
        "v6-meta",
        "daemon.sock",
        "corpus_benchmark",
        "Firecrawl",
        "Jina Reader",
        "Crawl4AI",
        "cargo install pleb",
        "pleb skill install",
        "pleb auth set",
        "FetchOutput",
        "PLEB_NO_KEYCHAIN",
        "content_outcome",
        "acquired_sha256",
        "representation_url",
        "next_offset",
        "pleb mcp",
        "pleb setup",
        "hook claude-webfetch",
        "PLEB_CLAUDE_SETTINGS",
        "init-web-bot-auth",
        "block_reason",
        "pleb extract",
        "cdp_attach",
        "ui_gates",
        "UiGateDescriptor",
        "ExtractOutput",
        "UI-Gated:",
        "Network XHR",
        "page_cache",
        "image_only_document",
        "pleb_extract",
        "NDJSON",
    ] {
        assert!(
            llms_full_txt.contains(required),
            "llms-full.txt missing documented capability: {required}"
        );
    }
    let retired_docs_and_skill = [
        "max_chars_per_url",
        "--meta-only",
        "--no-cef-daemon",
        "--cef-idle-timeout",
        "MESH_WICK_CEF_IDLE_SECS",
        "MESH_WICK_NO_CEF_DAEMON",
        "cef.sock",
        "v4-meta",
        "v5-meta",
        "MeSH-wick",
        "MeSH-Inc/mesh-wick",
        "MESH_WICK_HOME",
        "MESH_WICK_PROXY",
        "MESH_WICK_NO_DAEMON",
        "MESH_WICK_DAEMON_IDLE_SECONDS",
        "MESH_WICK_TIMEZONE",
        "WICK_NO_KEYCHAIN",
        "WICK_CEF_RENDERER",
        "WICK_NO_HOME_CEF",
        "WICK_DAEMON_EXECUTABLE",
        "WICK_BUILD_ID",
        "WICK_RENDERER_PROTOCOL",
    ];
    for (doc_name, doc_text) in [
        ("README.md", &readme),
        ("README-FULL.md", &readme_full),
        ("llms.txt", &llms_txt),
        ("llms-full.txt", &llms_full_txt),
    ] {
        assert!(
            doc_text.contains("pleb schema [operation]"),
            "{doc_name} is missing the schema command"
        );
        for retired in retired_docs_and_skill {
            assert!(
                !doc_text.contains(retired),
                "{doc_name} contains retired identifier: {retired}"
            );
        }
    }

    // Canonical skills/pleb/SKILL.md keeps its capability anchors and matches `pleb skill print`.
    let skill_md = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("skills/pleb/SKILL.md"),
    )
    .unwrap();
    for required in [
        "pleb schema [operation]",
        "name: pleb",
        "v6-meta",
        "daemon.sock",
        "protocol_version: 7",
        "search-cache/",
        "raw_source",
        "markdown_mirror",
        "markdown_negotiated",
        "PLEB_CEF_RENDERER",
        "PLEB_DAEMON_EXECUTABLE",
        "PLEB_NO_HOME_CEF",
        "pleb skill print",
        "pleb skill install",
        "credentials.enc",
        "youtube",
        "130",
        "artifacts/",
        "pleb auth set",
        "pleb auth remove",
        "pleb auth status",
        "PLEB_NO_KEYCHAIN=1",
        "TAVILY_API_KEY",
        "SERPER_API_KEY",
        "EXA_API_KEY",
        "SEARXNG_URL",
        "federated",
        "exact",
        "semantic",
        "content_outcome",
        "acquired_sha256",
        "next_offset",
        "pleb mcp",
        "pleb setup",
        "hook claude-webfetch",
        "PLEB_CLAUDE_SETTINGS",
        "init-web-bot-auth",
        "block_reason",
        "pleb extract",
        "cdp_attach",
        "ui_gates",
        "UiGateDescriptor",
        "ExtractOutput",
        "UI-Gated:",
        "Network XHR",
        "page_cache",
        "page-cache/",
        "image_only_document",
        "pleb_extract",
        "NDJSON",
    ] {
        assert!(
            skill_md.contains(required),
            "skills/pleb/SKILL.md missing documented capability: {required}"
        );
    }
    for retired in retired_docs_and_skill {
        assert!(
            !skill_md.contains(retired),
            "skills/pleb/SKILL.md contains retired identifier: {retired}"
        );
    }

    let skill_out = Command::new(pleb_bin)
        .args(["skill", "print"])
        .output()
        .await
        .unwrap();
    assert_eq!(skill_out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&skill_out.stdout), skill_md);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_direct_stage_rejects_disguised_html_conflicts_and_clears_artifacts() {
    let base = spawn_cli_test_server().await;
    let state_dir = TempStateDir::new();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");

    // 1. Direct --stage with --referer stages PNG and prints local path on stdout.
    let stage_plain = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "fetch",
            "--no-daemon",
            "--stage",
            "--referer",
            &format!("{base}/ok"),
            &format!("{base}/diagram.png"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(
        stage_plain.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&stage_plain.stderr)
    );
    let staged_path_str = String::from_utf8_lossy(&stage_plain.stdout)
        .trim()
        .to_string();
    let staged_path = PathBuf::from(&staged_path_str);
    assert!(
        staged_path.exists(),
        "expected staged file at {staged_path_str}"
    );
    assert!(staged_path.starts_with(state_dir.path().join("artifacts")));
    assert_eq!(
        fs::read(&staged_path).unwrap(),
        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"
    );
    let stderr_str = String::from_utf8_lossy(&stage_plain.stderr);
    assert!(stderr_str.contains("Status: 200 | Bytes: 16 | Staged:"));

    // 2. Direct --stage --json emits structured JSON.
    let stage_json = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "fetch",
            "--no-daemon",
            "--stage",
            &format!("{base}/file.pdf"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(stage_json.status.code(), Some(0));
    let val: serde_json::Value = serde_json::from_slice(&stage_json.stdout).unwrap();
    assert_eq!(val["status_code"], 200);
    assert_eq!(val["content_type"], "application/pdf");
    assert_eq!(val["byte_count"], 15);
    assert!(Path::new(val["staged_path"].as_str().unwrap()).exists());

    // 3. Disguised HTML-as-PNG soft-404 is rejected with exit 1.
    let stage_fake = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "fetch",
            "--no-daemon",
            "--stage",
            &format!("{base}/fake.png"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(stage_fake.status.code(), Some(1));

    // 4. Flag conflicts and usage errors fail consistently with exit code 6 (both plain and --json/--jsonl).
    for (args, expected_code) in [
        (
            vec![
                "fetch",
                "--stage",
                "--output",
                "/tmp/unused.png",
                &format!("{base}/diagram.png"),
            ],
            6,
        ),
        (
            vec![
                "fetch",
                "--stage",
                "--metadata-only",
                "--json",
                &format!("{base}/diagram.png"),
            ],
            6,
        ),
        (
            vec![
                "fetch",
                "--stage",
                "--jsonl",
                &format!("{base}/diagram.png"),
            ],
            6,
        ),
        (
            vec![
                "fetch",
                "--stage",
                &format!("{base}/diagram.png"),
                &format!("{base}/file.pdf"),
            ],
            6,
        ),
    ] {
        let out = Command::new(pleb_bin)
            .env("PLEB_NO_HOME_CEF", "1")
            .args(["--state-dir"])
            .arg(&state_dir)
            .args(&args)
            .output()
            .await
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(expected_code),
            "expected exit {expected_code} for {args:?}"
        );
    }

    // 5. `pleb session clear` removes `<state_dir>/artifacts`.
    assert!(state_dir.path().join("artifacts").exists());
    let clear_out = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["session", "clear"])
        .output()
        .await
        .unwrap();
    assert_eq!(clear_out.status.code(), Some(0));
    assert!(!state_dir.path().join("artifacts").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_auth_subcommands_help_and_zero_secret_leakage() {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt as _;

    let state_dir = TempStateDir::new();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");

    // 1. Help parity for `pleb search --help`, `pleb auth --help`, and `pleb auth set --help`.
    let search_help = Command::new(pleb_bin)
        .args(["search", "--help"])
        .output()
        .await
        .unwrap();
    assert_eq!(search_help.status.code(), Some(0));
    let search_help_txt = String::from_utf8_lossy(&search_help.stdout);
    for expected in [
        "--provider",
        "--mode",
        "brave",
        "tavily",
        "serper",
        "exa",
        "searxng",
        "duckduckgo",
        "federated",
        "auto",
        "exact",
        "semantic",
    ] {
        assert!(
            search_help_txt.contains(expected),
            "`pleb search --help` missing {expected}"
        );
    }

    let position = |text: &str| {
        search_help_txt
            .find(text)
            .unwrap_or_else(|| panic!("`pleb search --help` lacks {text}:\n{search_help_txt}"))
    };
    assert!(
        position("Options:") < position("--provider")
            && position("--provider") < position("Network Options:")
            && position("Network Options:") < position("--cef-timeout")
            && position("Global Options:") < position("--state-dir"),
        "search flags precede Network Options, and --state-dir stays global:\n{search_help_txt}"
    );

    let auth_help = Command::new(pleb_bin)
        .args(["auth", "--help"])
        .output()
        .await
        .unwrap();
    assert_eq!(auth_help.status.code(), Some(0));
    let auth_help_txt = String::from_utf8_lossy(&auth_help.stdout);
    for expected in ["set", "remove", "status", "setup", "export"] {
        assert!(
            auth_help_txt.contains(expected),
            "`pleb auth --help` missing {expected}"
        );
    }

    let auth_set_help = Command::new(pleb_bin)
        .args(["auth", "set", "--help"])
        .output()
        .await
        .unwrap();
    assert_eq!(auth_set_help.status.code(), Some(0));
    let auth_set_help_txt = String::from_utf8_lossy(&auth_set_help.stdout);
    for expected in ["--stdin", "--storage", "auto", "keychain", "file"] {
        assert!(
            auth_set_help_txt.contains(expected),
            "`pleb auth set --help` missing {expected}"
        );
    }

    // 2. Non-TTY `pleb auth set` without `--stdin` must fail loudly with exit 1.
    let non_tty = Command::new(pleb_bin)
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_NO_HOME_CEF", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["--json", "auth", "set", "brave"])
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert_eq!(non_tty.status.code(), Some(6));
    let non_tty_err: serde_json::Value = serde_json::from_slice(&non_tty.stderr).unwrap();
    assert_eq!(non_tty_err["kind"], "invalid_input");
    assert!(non_tty_err["error"].as_str().unwrap().contains("--stdin"));

    // 3. Invalid `--stdin` inputs (empty, oversized > 4096 bytes, multi-line) fail loudly without echoing secrets.
    let oversized_secret = "A".repeat(4097);
    for (label, payload, needle) in [
        ("empty", "   \n", ""),
        ("oversized", oversized_secret.as_str(), "AAAA"),
        (
            "multiline",
            "secret-line-1\nsecret-line-2\n",
            "secret-line-1",
        ),
    ] {
        let mut child = Command::new(pleb_bin)
            .env("PLEB_NO_KEYCHAIN", "1")
            .env("PLEB_NO_HOME_CEF", "1")
            .args(["--state-dir"])
            .arg(&state_dir)
            .args([
                "--json",
                "auth",
                "set",
                "brave",
                "--stdin",
                "--storage",
                "file",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(payload.as_bytes())
            .await
            .unwrap();
        let out = child.wait_with_output().await.unwrap();
        assert_eq!(out.status.code(), Some(6), "case {label} should exit 6");
        let err_json: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err_json["kind"], "invalid_input", "case {label}");
        if !needle.is_empty() {
            assert!(!String::from_utf8_lossy(&out.stdout).contains(needle));
            assert!(!String::from_utf8_lossy(&out.stderr).contains(needle));
        }
    }

    // 4. `pleb auth status --json` and plain text with env vars report source without leaking secret or URL.
    let env_secret = "pleb-env-secret-9f8e7d6c";
    let env_searxng = "http://127.0.0.1:18888";
    let env_status_json = Command::new(pleb_bin)
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("BRAVE_API_KEY", env_secret)
        .env("SEARXNG_URL", env_searxng)
        .env_remove("TAVILY_API_KEY")
        .env_remove("SERPER_API_KEY")
        .env_remove("EXA_API_KEY")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["auth", "status", "--json"])
        .output()
        .await
        .unwrap();
    assert_eq!(env_status_json.status.code(), Some(0));
    let stdout_str = String::from_utf8_lossy(&env_status_json.stdout);
    let stderr_str = String::from_utf8_lossy(&env_status_json.stderr);
    for forbidden in [env_secret, "9f8e7d6c", env_searxng, "18888"] {
        assert!(
            !stdout_str.contains(forbidden),
            "leaked {forbidden} on stdout"
        );
        assert!(
            !stderr_str.contains(forbidden),
            "leaked {forbidden} on stderr"
        );
    }
    let val: serde_json::Value = serde_json::from_str(&stdout_str).unwrap();
    assert_eq!(val["brave"]["configured"], true);
    assert_eq!(val["brave"]["source"], "environment");
    assert_eq!(val["searxng"]["configured"], true);
    assert_eq!(val["searxng"]["source"], "environment");
    assert_eq!(val["tavily"]["configured"], false);
    assert!(val["tavily"]["source"].is_null());

    let env_status_plain = Command::new(pleb_bin)
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("BRAVE_API_KEY", env_secret)
        .env("SEARXNG_URL", env_searxng)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["auth", "status"])
        .output()
        .await
        .unwrap();
    assert_eq!(env_status_plain.status.code(), Some(0));
    let plain_out = String::from_utf8_lossy(&env_status_plain.stdout);
    assert!(plain_out.contains("brave: configured (environment)"));
    assert!(plain_out.contains("searxng: configured (environment)"));
    assert!(!plain_out.contains(env_secret));
    assert!(!plain_out.contains(env_searxng));

    // 5. `pleb auth set --stdin --storage file` -> `pleb auth status --json` -> `pleb auth remove`.
    let file_secret = "pleb-file-secret-a1b2c3d4";
    let mut set_child = Command::new(pleb_bin)
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_NO_HOME_CEF", "1")
        .env_remove("BRAVE_API_KEY")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["auth", "set", "brave", "--stdin", "--storage", "file"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    set_child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("{file_secret}\n").as_bytes())
        .await
        .unwrap();
    let set_out = set_child.wait_with_output().await.unwrap();
    let set_stdout = String::from_utf8_lossy(&set_out.stdout);
    let set_stderr = String::from_utf8_lossy(&set_out.stderr);
    assert!(!set_stdout.contains(file_secret));
    assert!(!set_stderr.contains(file_secret));

    assert_eq!(set_out.status.code(), Some(0), "stderr: {set_stderr}");
    let file_status = Command::new(pleb_bin)
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_NO_HOME_CEF", "1")
        .env_remove("BRAVE_API_KEY")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["auth", "status", "--json"])
        .output()
        .await
        .unwrap();
    assert_eq!(file_status.status.code(), Some(0));
    let file_status_str = String::from_utf8_lossy(&file_status.stdout);
    assert!(!file_status_str.contains(file_secret));
    let file_status_json: serde_json::Value = serde_json::from_str(&file_status_str).unwrap();
    assert_eq!(file_status_json["brave"]["configured"], true);
    assert_eq!(file_status_json["brave"]["source"], "file");

    // Removing while BRAVE_API_KEY is set emits a warning on stderr without leaking the key.
    let remove_with_env = Command::new(pleb_bin)
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("BRAVE_API_KEY", env_secret)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["auth", "remove", "brave", "--storage", "file"])
        .output()
        .await
        .unwrap();
    assert_eq!(remove_with_env.status.code(), Some(0));
    let remove_stderr = String::from_utf8_lossy(&remove_with_env.stderr);
    assert!(remove_stderr.contains("BRAVE_API_KEY"));
    assert!(!remove_stderr.contains(env_secret));

    // After removal without env var, brave is no longer configured.
    let after_remove = Command::new(pleb_bin)
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_NO_HOME_CEF", "1")
        .env_remove("BRAVE_API_KEY")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["auth", "status", "--json"])
        .output()
        .await
        .unwrap();
    assert_eq!(after_remove.status.code(), Some(0));
    let after_json: serde_json::Value = serde_json::from_slice(&after_remove.stdout).unwrap();
    assert_eq!(after_json["brave"]["configured"], false);
    assert!(after_json["brave"]["source"].is_null());
}

#[tokio::test]
async fn cli_auth_export_bundle_configures_a_fresh_state_dir() {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt as _;

    let host_state = TempStateDir::new();
    let sandbox_state = TempStateDir::new();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");
    let secret = "pleb-bundle-secret-5a4b3c2d";
    let pleb = |state: &TempStateDir| {
        let mut command = Command::new(pleb_bin);
        command
            .env("PLEB_NO_KEYCHAIN", "1")
            .env("PLEB_NO_HOME_CEF", "1")
            .env_remove("PLEB_CREDENTIALS");
        for variable in [
            "BRAVE_API_KEY",
            "TAVILY_API_KEY",
            "SERPER_API_KEY",
            "EXA_API_KEY",
            "SEARXNG_URL",
        ] {
            command.env_remove(variable);
        }
        command.arg("--state-dir").arg(state);
        command
    };

    let mut store = pleb(&host_state)
        .args(["auth", "set", "brave", "--stdin", "--storage", "file"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    store
        .stdin
        .as_mut()
        .unwrap()
        .write_all(secret.as_bytes())
        .await
        .unwrap();
    assert_eq!(
        store.wait_with_output().await.unwrap().status.code(),
        Some(0)
    );

    let export = pleb(&host_state)
        .args(["auth", "export"])
        .output()
        .await
        .unwrap();
    assert_eq!(export.status.code(), Some(0));
    let bundle = String::from_utf8(export.stdout).unwrap();
    let bundle = bundle.trim();
    assert!(bundle.starts_with("pleb-credentials-v1:"));
    assert!(!bundle.contains(secret));
    let export_stderr = String::from_utf8_lossy(&export.stderr);
    assert!(export_stderr.contains("brave") && export_stderr.contains("PLEB_CREDENTIALS"));
    assert!(!export_stderr.contains(secret));

    let status = pleb(&sandbox_state)
        .env("PLEB_CREDENTIALS", bundle)
        .args(["auth", "status", "--json"])
        .output()
        .await
        .unwrap();
    assert_eq!(status.status.code(), Some(0));
    assert!(!String::from_utf8_lossy(&status.stdout).contains(secret));
    let status_json: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status_json["brave"]["configured"], true);
    assert_eq!(status_json["brave"]["source"], "bundle");
    assert_eq!(status_json["exa"]["configured"], false);

    let remove = pleb(&sandbox_state)
        .env("PLEB_CREDENTIALS", bundle)
        .args(["auth", "remove", "brave", "--storage", "file"])
        .output()
        .await
        .unwrap();
    assert_eq!(remove.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&remove.stderr).contains("PLEB_CREDENTIALS still supplies brave")
    );

    let malformed = pleb(&sandbox_state)
        .env("PLEB_CREDENTIALS", secret)
        .args(["--json", "auth", "status"])
        .output()
        .await
        .unwrap();
    assert_eq!(malformed.status.code(), Some(1));
    let malformed_stderr = String::from_utf8_lossy(&malformed.stderr);
    assert!(malformed_stderr.contains("pleb-credentials-v1:"));
    assert!(!malformed_stderr.contains(secret));

    let setup = pleb(&sandbox_state)
        .args(["--json", "auth", "setup"])
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert_eq!(setup.status.code(), Some(6));
    let setup_error: serde_json::Value = serde_json::from_slice(&setup.stderr).unwrap();
    assert_eq!(setup_error["kind"], "invalid_input");
    assert!(setup_error["error"].as_str().unwrap().contains("--stdin"));
}

#[cfg(unix)]
#[tokio::test]
async fn cli_auth_setup_dialog_decline_and_search_onboarding_state() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    let state = TempStateDir::new();
    let declined_state = TempStateDir::new();
    let scripts = TempStateDir::new();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");
    let secret = "pleb-dialog-secret-7f6e5d4c";
    let pleb = |state: &TempStateDir| {
        let mut command = Command::new(pleb_bin);
        command
            .env("PLEB_NO_KEYCHAIN", "1")
            .env("PLEB_NO_HOME_CEF", "1")
            .env_remove("PLEB_CREDENTIALS")
            .env_remove("PLEB_ASKPASS")
            .stdin(Stdio::null());
        for variable in [
            "BRAVE_API_KEY",
            "TAVILY_API_KEY",
            "SERPER_API_KEY",
            "EXA_API_KEY",
            "FIRECRAWL_API_KEY",
            "SEARXNG_URL",
        ] {
            command.env_remove(variable);
        }
        command.arg("--state-dir").arg(state.path());
        command
    };
    let askpass = |name: &str, body: &str| {
        let path = scripts.path().join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    };
    let onboarding = |state: &TempStateDir| {
        let mut command = pleb(state);
        command.args(["--json", "status"]);
        async move {
            let output = command.output().await.unwrap();
            assert!(output.status.success());
            let status: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            status["search_onboarding"].clone()
        }
    };

    // 1. A fresh state dir is pending and lists every search provider with its guide.
    let pending = onboarding(&state).await;
    assert_eq!(pending["state"], "pending");
    assert_eq!(pending["missing"].as_array().unwrap().len(), 6);
    assert_eq!(pending["missing"][0]["provider"], "brave");
    assert_eq!(pending["missing"][0]["env_var"], "BRAVE_API_KEY");
    assert!(pending["next"].as_str().unwrap().contains("--decline"));

    // 2. Without a terminal, setup refuses unless --dialog is passed, and rejects non-search slots.
    let no_dialog = pleb(&state)
        .args(["--json", "auth", "setup", "--providers", "brave"])
        .output()
        .await
        .unwrap();
    assert_eq!(no_dialog.status.code(), Some(6));
    assert!(String::from_utf8_lossy(&no_dialog.stderr).contains("--dialog"));
    let not_search = pleb(&state)
        .args([
            "auth",
            "setup",
            "--providers",
            "web-bot-auth-jwk",
            "--dialog",
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(not_search.status.code(), Some(6));
    assert!(String::from_utf8_lossy(&not_search.stderr).contains("not a search provider"));

    // 3. An empty dialog answer skips the provider; only the selected provider is asked.
    let prompt_log = scripts.path().join("prompts");
    let skip = askpass(
        "skip",
        &format!("printf '%s\\n' \"$1\" >> '{}'", prompt_log.display()),
    );
    let skipped = pleb(&state)
        .env("PLEB_ASKPASS", &skip)
        .args([
            "--json",
            "auth",
            "setup",
            "--providers",
            "tavily",
            "--dialog",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        skipped.status.success(),
        "{}",
        String::from_utf8_lossy(&skipped.stderr)
    );
    let skipped_json: serde_json::Value = serde_json::from_slice(&skipped.stdout).unwrap();
    assert_eq!(skipped_json["skipped"], serde_json::json!(["tavily"]));
    assert_eq!(skipped_json["stored"], serde_json::json!([]));
    let prompts = fs::read_to_string(&prompt_log).unwrap();
    assert!(prompts.contains("TAVILY_API_KEY"));
    assert!(prompts.contains("https://app.tavily.com/"));
    assert!(!prompts.contains("BRAVE_API_KEY"));
    assert_eq!(onboarding(&state).await["state"], "pending");

    // 4. A failing dialog program is reported as unavailable, with the terminal alternative.
    let broken = askpass("broken", "exit 3");
    let unavailable = pleb(&state)
        .env("PLEB_ASKPASS", &broken)
        .args([
            "--json",
            "auth",
            "setup",
            "--providers",
            "tavily",
            "--dialog",
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(unavailable.status.code(), Some(6));
    let unavailable_stderr = String::from_utf8_lossy(&unavailable.stderr);
    assert!(unavailable_stderr.contains("no secure dialog is available"));
    assert!(unavailable_stderr.contains("\"kind\":\"dialog_unavailable\""));

    // 5. `auth set --dialog` stores the answer without echoing it, and the dialog program sees
    //    no credential variables.
    let env_log = scripts.path().join("env");
    let answer = askpass(
        "answer",
        &format!(
            "printf '%s' \"${{TAVILY_API_KEY:-unset}}\" > '{}'\nprintf '%s\\n' '{secret}'",
            env_log.display()
        ),
    );
    let set = pleb(&state)
        .env("PLEB_ASKPASS", &answer)
        .env("TAVILY_API_KEY", "tavily-env-value")
        .args(["--json", "auth", "set", "brave", "--dialog"])
        .output()
        .await
        .unwrap();
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );
    assert!(!String::from_utf8_lossy(&set.stdout).contains(secret));
    assert!(!String::from_utf8_lossy(&set.stderr).contains(secret));
    assert_eq!(fs::read_to_string(&env_log).unwrap(), "unset");
    let configured = onboarding(&state).await;
    assert_eq!(configured["state"], "configured");
    assert!(configured.get("missing").is_none());
    assert!(configured.get("next").is_none());

    // 6. An empty answer to `auth set --dialog` stores nothing.
    let empty = pleb(&declined_state)
        .env("PLEB_ASKPASS", &skip)
        .args(["auth", "set", "brave", "--dialog"])
        .output()
        .await
        .unwrap();
    assert_eq!(empty.status.code(), Some(6));

    // 7. --decline is remembered, conflicts with the asking flags, and yields to a stored key.
    let conflict = pleb(&declined_state)
        .args(["auth", "setup", "--decline", "--dialog"])
        .output()
        .await
        .unwrap();
    assert!(!conflict.status.success());
    assert_eq!(onboarding(&declined_state).await["state"], "pending");
    let decline = pleb(&declined_state)
        .args(["--json", "auth", "setup", "--decline"])
        .output()
        .await
        .unwrap();
    assert!(decline.status.success());
    let decline_json: serde_json::Value = serde_json::from_slice(&decline.stdout).unwrap();
    assert_eq!(decline_json["declined"], true);
    let declined = onboarding(&declined_state).await;
    assert_eq!(declined["state"], "declined");
    assert!(declined.get("missing").is_none());
    let set_after_decline = pleb(&declined_state)
        .env("PLEB_ASKPASS", &answer)
        .args(["auth", "set", "brave", "--dialog"])
        .output()
        .await
        .unwrap();
    assert!(set_after_decline.status.success());
    assert_eq!(onboarding(&declined_state).await["state"], "configured");
}

#[tokio::test]
async fn cli_status_auth_status_redaction_and_m6_flag_validations() {
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");
    let state_dir = TempStateDir::new();

    // 1. status --json redacts query tokens from --cdp-url and reports prefer_cdp.
    let status_out = Command::new(pleb_bin)
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_NO_HOME_CEF", "1")
        .env_remove("PLEB_CDP_URL")
        .args(["--state-dir"])
        .arg(state_dir.path())
        .args([
            "status",
            "--cdp-url",
            "ws://127.0.0.1:9222/devtools/browser?token=super-secret-query",
            "--prefer-cdp",
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(status_out.status.code(), Some(0));
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["cdp_renderer"]["configured"], true);
    assert_eq!(status_json["cdp_renderer"]["prefer_cdp"], true);
    assert_eq!(
        status_json["cdp_renderer"]["url"],
        "ws://127.0.0.1:9222/devtools/browser"
    );
    assert!(!String::from_utf8_lossy(&status_out.stdout).contains("super-secret-query"));
    assert_eq!(status_json["agent_identity"]["jwk_configured"], false);

    // 2. auth status --json preserves top-level search keys alongside agent_identity & cdp_access.
    let auth_status = Command::new(pleb_bin)
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_NO_HOME_CEF", "1")
        .args(["--state-dir"])
        .arg(state_dir.path())
        .args(["auth", "status", "--json"])
        .output()
        .await
        .unwrap();
    assert_eq!(auth_status.status.code(), Some(0));
    let auth_json: serde_json::Value = serde_json::from_slice(&auth_status.stdout).unwrap();
    assert!(auth_json.get("brave").is_some());
    assert!(auth_json.get("agent_identity").is_some());
    assert!(auth_json.get("cdp_access").is_some());
    assert_eq!(auth_json["cdp_access"]["client_id_configured"], false);

    // 3. Invalid CLI flag combinations fail with exit code 6 before network calls.
    for args in [
        vec!["fetch", "https://example.com", "--tools", "manifest"],
        vec!["fetch", "https://example.com", "--format", "axtree"],
        vec![
            "--cdp-url",
            "ws://127.0.0.1:9222/devtools/browser",
            "--proxy",
            "http://127.0.0.1:8888",
            "fetch",
            "https://example.com",
            "--render",
            "cdp",
        ],
    ] {
        let out = Command::new(pleb_bin)
            .env("PLEB_NO_KEYCHAIN", "1")
            .env("PLEB_NO_HOME_CEF", "1")
            .env_remove("PLEB_CDP_URL")
            .args(["--state-dir"])
            .arg(state_dir.path())
            .args(&args)
            .output()
            .await
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(6),
            "expected exit 6 for {args:?}, got {:?} ({})",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[tokio::test]
async fn boolean_env_flags_accept_documented_numeric_values() {
    let state_dir = TempStateDir::new();
    let status = |value: &'static str| {
        Command::new(env!("CARGO_BIN_EXE_pleb"))
            .env("PLEB_NO_KEYCHAIN", "1")
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_DAEMON", value)
            .env("PLEB_NO_WEB_BOT_AUTH", value)
            .env("PLEB_PREFER_CDP", value)
            .arg("--state-dir")
            .arg(state_dir.path())
            .args(["status", "--json"])
            .output()
    };
    for (value, enabled) in [("1", true), ("0", false), ("yes", true), ("off", false)] {
        let out = status(value).await.unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "PLEB_*={value}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(json["cdp_renderer"]["prefer_cdp"], enabled, "{value}");
    }
    let out = status("bogus").await.unwrap();
    assert_eq!(out.status.code(), Some(6));
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid value 'bogus'"));
}

#[tokio::test]
async fn cli_fetch_render_cdp_emits_json_metadata() {
    use pleb::transport::cdp::ws::{accept_server, WsMessage as Message};
    use serde_json::{json, Value};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let Ok(mut ws) = accept_server(stream).await else {
                    return;
                };
                while let Ok(Some(Message::Text(text))) = ws.recv().await {
                    let Ok(val) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };
                    let id = val["id"].as_i64().unwrap_or(0);
                    let method = val["method"].as_str().unwrap_or("");
                    let sid = val["sessionId"].as_str().map(|s| s.to_string());
                    let mk = |id_opt: Option<i64>, ev: Option<&str>, result: Value| {
                        let mut obj = serde_json::Map::new();
                        if let Some(i) = id_opt {
                            obj.insert("id".into(), json!(i));
                            obj.insert("result".into(), result);
                        } else if let Some(m) = ev {
                            obj.insert("method".into(), json!(m));
                            obj.insert("params".into(), result);
                        }
                        if let Some(ref s) = sid {
                            obj.insert("sessionId".into(), json!(s));
                        }
                        Message::Text(Value::Object(obj).to_string())
                    };
                    let replies = match method {
                        "Target.createTarget" => {
                            vec![mk(Some(id), None, json!({ "targetId": "tgt-cli" }))]
                        }
                        "Target.attachToTarget" => {
                            vec![mk(Some(id), None, json!({ "sessionId": "sess-cli" }))]
                        }
                        "Target.closeTarget" | "Page.enable" | "Network.enable"
                        | "Fetch.enable" => vec![mk(Some(id), None, json!({}))],
                        "Page.getFrameTree" => vec![mk(
                            Some(id),
                            None,
                            json!({ "frameTree": { "frame": { "id": "mf-cli" } } }),
                        )],
                        "Page.navigate" => vec![
                            mk(
                                None,
                                Some("Network.responseReceived"),
                                json!({
                                    "requestId": "req-cli",
                                    "frameId": "mf-cli",
                                    "type": "Document",
                                    "response": {
                                        "url": "https://example.com/cli-cdp",
                                        "status": 200,
                                        "headers": { "Content-Type": "text/html" }
                                    }
                                }),
                            ),
                            mk(Some(id), None, json!({})),
                            mk(None, Some("Page.loadEventFired"), json!({})),
                        ],
                        "DOM.getDocument" => {
                            vec![mk(Some(id), None, json!({ "root": { "nodeId": 11 } }))]
                        }
                        "DOM.getOuterHTML" => vec![mk(
                            Some(id),
                            None,
                            json!({ "outerHTML": "<html><head><title>CLI CDP</title></head><body><main><p>CLI rendered body</p></main></body></html>" }),
                        )],
                        _ => {
                            let mut obj = json!({
                                "id": id,
                                "error": { "code": -32601, "message": "not found" }
                            });
                            if let Some(ref s) = sid {
                                obj["sessionId"] = json!(s);
                            }
                            vec![Message::Text(obj.to_string())]
                        }
                    };
                    for m in replies {
                        if ws.send(m).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });

    let pleb_bin = env!("CARGO_BIN_EXE_pleb");
    let state_dir = TempStateDir::new();
    let ws_url = format!("ws://127.0.0.1:{}/devtools/browser", addr.port());

    let out = Command::new(pleb_bin)
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_NO_HOME_CEF", "1")
        .args(["--state-dir"])
        .arg(state_dir.path())
        .args([
            "fetch",
            "--cdp-url",
            &ws_url,
            "https://example.com/cli-cdp",
            "--render",
            "cdp",
            "--json",
            "--metadata-only",
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["strategy"], "cdp");
    assert_eq!(val["title"], "CLI CDP");
    assert!(val.get("tools").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_contract_hardening_exit_codes_js_shell_warning_crawl_seed_and_keychain() {
    use tokio::io::AsyncWriteExt;

    let base = spawn_cli_test_server().await;
    let state_dir = TempStateDir::new();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");

    // 1. Unknown CLI flags without --json exit 1 (never colliding with exit 2); --help/--version exit 0.
    let bad_flag = Command::new(pleb_bin)
        .args(["fetch", "--not-a-real-flag", "https://example.com"])
        .output()
        .await
        .unwrap();
    assert_eq!(bad_flag.status.code(), Some(6));
    assert!(bad_flag.stdout.is_empty());
    assert!(!bad_flag.stderr.is_empty());

    for ok_args in [["--help"], ["--version"]] {
        let ok = Command::new(pleb_bin).args(ok_args).output().await.unwrap();
        assert_eq!(ok.status.code(), Some(0));
    }

    // 2. Unrendered JavaScript shell surfaces an explicit warning in stderr, --json, --metadata-only, and --jsonl.
    let js_plain = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env_remove("PLEB_CDP_URL")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["fetch", "--no-daemon", &format!("{base}/js-shell")])
        .output()
        .await
        .unwrap();
    assert_eq!(js_plain.status.code(), Some(0));
    let js_plain_stderr = String::from_utf8_lossy(&js_plain.stderr);
    assert!(
        js_plain_stderr.contains("Warning:") && js_plain_stderr.contains("JavaScript shell"),
        "expected JS shell warning on stderr, got: {js_plain_stderr}"
    );

    let js_json = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env_remove("PLEB_CDP_URL")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "fetch",
            "--no-daemon",
            &format!("{base}/js-shell"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(js_json.status.code(), Some(0));
    let js_val: serde_json::Value = serde_json::from_slice(&js_json.stdout).unwrap();
    assert_eq!(js_val["content_outcome"], "incomplete_shell");
    assert_eq!(js_val["acquired_sha256"].as_str().map(str::len), Some(64));
    assert!(
        js_val["warning"]
            .as_str()
            .is_some_and(|w| w.contains("JavaScript shell")),
        "expected FetchOutput.warning, got: {js_val}"
    );

    let js_meta = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env_remove("PLEB_CDP_URL")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "fetch",
            "--no-daemon",
            "--metadata-only",
            &format!("{base}/js-shell"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(
        js_meta.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&js_meta.stderr)
    );
    let js_meta_val: serde_json::Value = serde_json::from_slice(&js_meta.stdout).unwrap();
    assert_eq!(js_meta_val["content_outcome"], "incomplete_shell");
    assert_eq!(
        js_meta_val["acquired_sha256"].as_str().map(str::len),
        Some(64)
    );
    assert!(
        js_meta_val["warning"]
            .as_str()
            .is_some_and(|w| w.contains("JavaScript shell")),
        "expected FetchMetadataOutput.warning, got: {js_meta_val}"
    );

    let js_jsonl = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env_remove("PLEB_CDP_URL")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "fetch",
            "--no-daemon",
            "--jsonl",
            &format!("{base}/js-shell"),
            &format!("{base}/ok"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(js_jsonl.status.code(), Some(0));
    let lines: Vec<serde_json::Value> = String::from_utf8_lossy(&js_jsonl.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    let shell_item = lines
        .iter()
        .find(|item| item["url"].as_str().unwrap().ends_with("/js-shell"))
        .unwrap();
    let ok_item = lines
        .iter()
        .find(|item| item["url"].as_str().unwrap().ends_with("/ok"))
        .unwrap();
    assert_eq!(shell_item["content_outcome"], "incomplete_shell");
    assert_eq!(ok_item["content_outcome"], "complete");
    assert_eq!(
        shell_item["acquired_sha256"].as_str().map(str::len),
        Some(64)
    );
    assert_eq!(ok_item["acquired_sha256"].as_str().map(str::len), Some(64));
    assert!(shell_item["warning"]
        .as_str()
        .is_some_and(|w| w.contains("JavaScript shell")));
    assert!(ok_item.get("warning").is_none());

    // 3. `pleb crawl` fails loudly when the seed URL fails rather than silently exiting 0.
    let bad_crawl = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "crawl",
            "--no-daemon",
            "--robots",
            "ignore",
            &format!("{base}/missing"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(bad_crawl.status.code(), Some(3));
    let bad_crawl_err: serde_json::Value = serde_json::from_slice(&bad_crawl.stderr).unwrap();
    assert_eq!(bad_crawl_err["kind"], "http_error");
    assert_eq!(bad_crawl_err["exit_code"], 3);

    // 4. Reject explicit Keychain storage for the platform-specific reason.
    let mut kc_child = Command::new(pleb_bin)
        .env("PLEB_NO_KEYCHAIN", "true")
        .env("PLEB_NO_HOME_CEF", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["auth", "set", "brave", "--stdin", "--storage", "keychain"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    kc_child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"dummy-secret\n")
        .await
        .unwrap();
    let kc_out = kc_child.wait_with_output().await.unwrap();
    assert_eq!(kc_out.status.code(), Some(1));
    assert!(kc_out.stdout.is_empty());
    let expected = if cfg!(target_os = "macos") {
        "keychain credential storage is disabled by PLEB_NO_KEYCHAIN=1"
    } else {
        "keychain credential storage is only supported on macOS"
    };
    let stderr = String::from_utf8_lossy(&kc_out.stderr);
    assert!(stderr.contains(expected), "{stderr}");

    // 5. `--focus` rejects incompatible formats/flags loudly and works cleanly on markdown fetches.
    for bad_args in [
        vec![
            "--json",
            "fetch",
            "--focus",
            "q",
            "--stage",
            &format!("{base}/ok"),
        ],
        vec![
            "--json",
            "fetch",
            "--focus",
            "q",
            "--format",
            "html",
            &format!("{base}/ok"),
        ],
        vec![
            "fetch",
            "--focus",
            "q",
            "--raw",
            "-o",
            "/tmp/unused.bin",
            &format!("{base}/ok"),
        ],
    ] {
        let out = Command::new(pleb_bin)
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .args(&bad_args)
            .output()
            .await
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(6),
            "expected conflict exit 6 for {bad_args:?}"
        );
    }

    let focused_ok = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "fetch",
            "--no-daemon",
            "--focus",
            "guide",
            "--max-bytes",
            "1024",
            &format!("{base}/ok"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(focused_ok.status.code(), Some(0));
    let focused_json: serde_json::Value = serde_json::from_slice(&focused_ok.stdout).unwrap();
    assert_eq!(focused_json["content_outcome"], "complete");
    assert!(focused_json["content_bytes"].as_u64().unwrap() <= 1024);
}

#[tokio::test]
async fn cli_skill_install_updates_bundled_skills_and_protects_customizations() {
    let state_dir = TempStateDir::new();
    let skill_root = TempStateDir::new();
    let home_root = TempStateDir::new();
    let skill_command = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_pleb"));
        command
            .env("HOME", home_root.path())
            .env_remove("CODEX_HOME")
            .env("PLEB_HOME", state_dir.path())
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1");
        command
    };

    // `pleb skill install --dir` writes canonical SKILL.md, stays idempotent, guards edits, and supports --force.
    let target_dir = skill_root.path().join("pleb");
    let canonical = skill_command()
        .args(["skill", "print"])
        .output()
        .await
        .unwrap();
    assert_eq!(canonical.status.code(), Some(0));
    let canonical_str = String::from_utf8_lossy(&canonical.stdout).to_string();

    let first = skill_command()
        .args([
            "--json",
            "skill",
            "install",
            "--dir",
            target_dir.to_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(
        first.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first_json: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(first_json["installed"][0]["status"], "installed");
    let installed_file = target_dir.join("SKILL.md");
    assert_eq!(fs::read_to_string(&installed_file).unwrap(), canonical_str);

    let second = skill_command()
        .args([
            "--json",
            "skill",
            "install",
            "--dir",
            target_dir.to_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(second.status.code(), Some(0));
    let second_json: serde_json::Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(second_json["installed"][0]["status"], "up_to_date");

    fs::write(&installed_file, "local customization\n").unwrap();
    let conflict = skill_command()
        .args(["skill", "install", "--dir", target_dir.to_str().unwrap()])
        .output()
        .await
        .unwrap();
    assert_eq!(conflict.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(&installed_file).unwrap(),
        "local customization\n"
    );

    let forced = skill_command()
        .args([
            "--json",
            "skill",
            "install",
            "--dir",
            target_dir.to_str().unwrap(),
            "--force",
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(forced.status.code(), Some(0));
    let forced_json: serde_json::Value = serde_json::from_slice(&forced.stdout).unwrap();
    assert_eq!(forced_json["installed"][0]["status"], "installed");
    assert_eq!(fs::read_to_string(&installed_file).unwrap(), canonical_str);

    // Exercise the actual prior release, whose installer wrote no checksum sidecar.
    let mut prior_skill = Vec::new();
    std::io::Read::read_to_end(
        &mut flate2::read::GzDecoder::new(
            &include_bytes!("../fixtures/pleb-skill-v0.4.1.md.gz")[..],
        ),
        &mut prior_skill,
    )
    .unwrap();
    let prior_hash = pleb::fetch::sha256_hex(&prior_skill);
    assert_eq!(
        prior_hash,
        "d7a6b99d7159e6870ced58d5cd7ed690eab1ee8539786f15396d6bcccc59b827"
    );
    let claude_skill_dir = home_root.path().join(".claude/skills/pleb");
    let codex_skill_dir = home_root.path().join(".codex/skills/pleb");
    fs::create_dir_all(&claude_skill_dir).unwrap();
    fs::create_dir_all(&codex_skill_dir).unwrap();
    fs::write(claude_skill_dir.join("SKILL.md"), &prior_skill).unwrap();
    assert!(!claude_skill_dir.join(".pleb-skill.sha256").exists());
    fs::write(codex_skill_dir.join("SKILL.md"), "user edited skill\n").unwrap();
    fs::write(
        codex_skill_dir.join(".pleb-skill.sha256"),
        format!("{prior_hash}\n"),
    )
    .unwrap();

    let status_before = skill_command()
        .args(["--json", "status"])
        .output()
        .await
        .unwrap();
    assert_eq!(status_before.status.code(), Some(0));
    let status_before_json: serde_json::Value =
        serde_json::from_slice(&status_before.stdout).unwrap();
    let skills_before = status_before_json["skills"].as_array().unwrap();
    assert!(skills_before.iter().any(|s| {
        s["path"]
            .as_str()
            .is_some_and(|p| p.contains(".claude/skills/pleb/SKILL.md"))
            && s["status"] == "stale"
    }));
    assert!(skills_before.iter().any(|s| {
        s["path"]
            .as_str()
            .is_some_and(|p| p.contains(".codex/skills/pleb/SKILL.md"))
            && s["status"] == "modified"
    }));

    let auto_updated = skill_command()
        .args([
            "--json",
            "skill",
            "install",
            "--dir",
            claude_skill_dir.to_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(auto_updated.status.code(), Some(0));
    let auto_updated_json: serde_json::Value =
        serde_json::from_slice(&auto_updated.stdout).unwrap();
    assert_eq!(auto_updated_json["installed"][0]["status"], "updated");
    assert_eq!(
        fs::read_to_string(claude_skill_dir.join("SKILL.md")).unwrap(),
        canonical_str
    );

    let status_after = skill_command()
        .args(["--json", "status"])
        .output()
        .await
        .unwrap();
    assert_eq!(status_after.status.code(), Some(0));
    let status_after_json: serde_json::Value =
        serde_json::from_slice(&status_after.stdout).unwrap();
    let skills_after = status_after_json["skills"].as_array().unwrap();
    assert!(skills_after.iter().any(|s| {
        s["path"]
            .as_str()
            .is_some_and(|p| p.contains(".claude/skills/pleb/SKILL.md"))
            && s["status"] == "up_to_date"
    }));
}

#[tokio::test]
async fn cli_skill_install_and_status_resolve_codex_home() {
    for use_codex_home in [true, false] {
        let state_dir = TempStateDir::new();
        let home = TempStateDir::new();
        let codex_home = TempStateDir::new();
        let skill_command = || {
            let mut command = Command::new(env!("CARGO_BIN_EXE_pleb"));
            command
                .env("HOME", home.path())
                .env("PLEB_HOME", state_dir.path())
                .env("PLEB_NO_HOME_CEF", "1")
                .env("PLEB_NO_KEYCHAIN", "1");
            if use_codex_home {
                command.env("CODEX_HOME", codex_home.path());
            } else {
                command.env("CODEX_HOME", "");
            }
            command
        };

        let install = skill_command()
            .args(["skill", "install"])
            .output()
            .await
            .unwrap();
        assert!(
            install.status.success(),
            "{}",
            String::from_utf8_lossy(&install.stderr)
        );
        let codex_base = if use_codex_home {
            assert!(!home.path().join(".codex/skills").exists());
            codex_home.path().to_path_buf()
        } else {
            home.path().join(".codex")
        };
        let skill_path = codex_base.join("skills/pleb/SKILL.md");
        assert!(skill_path.is_file(), "{}", skill_path.display());

        let status = skill_command()
            .args(["status", "--json"])
            .output()
            .await
            .unwrap();
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
        assert!(
            status["skills"].as_array().unwrap().iter().any(|skill| {
                skill["path"].as_str() == skill_path.to_str() && skill["status"] == "up_to_date"
            }),
            "{status}"
        );
    }
}

#[tokio::test]
async fn skill_status_covers_an_existing_cursor_copy_without_creating_one() {
    let state_dir = TempStateDir::new();
    let home = TempStateDir::new();
    let run = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_pleb"));
        command
            .env("HOME", home.path())
            .env("PLEB_HOME", state_dir.path())
            .env("CODEX_HOME", "")
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .args(args);
        command
    };
    let copy = home.path().join(".cursor/skills/pleb/SKILL.md");

    let install = run(&["skill", "install"]).output().await.unwrap();
    assert!(install.status.success());
    assert!(!copy.exists(), "Cursor already reads ~/.agents/skills");

    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::write(&copy, "an older pleb skill").unwrap();
    let status = run(&["status", "--json"]).output().await.unwrap();
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert!(
        status["skills"].as_array().unwrap().iter().any(|skill| {
            skill["path"].as_str() == copy.to_str() && skill["status"] == "modified"
        }),
        "{status}"
    );
    assert_eq!(status["build_id"], pleb::daemon::BUILD_ID);
}

#[cfg(unix)]
#[tokio::test]
async fn install_skill_script_preserves_legacy_claude_directory_and_links_five_targets() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = repository.join("skills/pleb").canonicalize().unwrap();
    for use_codex_home in [true, false] {
        let state_dir = TempStateDir::new();
        let home = TempStateDir::new();
        let codex_home = TempStateDir::new();
        let legacy_claude_skill = home.path().join(".claude/skills/wick");
        fs::create_dir_all(&legacy_claude_skill).unwrap();
        let preserved_file = legacy_claude_skill.join("keep.txt");
        fs::write(&preserved_file, b"user-owned skill data\n").unwrap();

        let mut command = Command::new("bash");
        command
            .arg(repository.join("scripts/install-skill.sh"))
            .env("HOME", home.path())
            .env("PLEB_HOME", state_dir.path())
            .env("PLEB_NO_HOME_CEF", "1");
        let codex_base = if use_codex_home {
            command.env("CODEX_HOME", codex_home.path());
            codex_home.path().to_path_buf()
        } else {
            command.env_remove("CODEX_HOME");
            home.path().join(".codex")
        };
        let legacy_codex_skill = codex_base.join("skills/mesh-wick");
        fs::create_dir_all(legacy_codex_skill.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&source, &legacy_codex_skill).unwrap();

        let output = command.output().await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read(&preserved_file).unwrap(),
            b"user-owned skill data\n"
        );
        assert!(fs::symlink_metadata(&legacy_codex_skill).is_err());
        for target in [
            home.path().join(".agents/skills/pleb"),
            home.path().join(".gemini/config/skills/pleb"),
            home.path().join(".claude/skills/pleb"),
            codex_base.join("skills/pleb"),
            home.path().join(".config/opencode/skills/pleb"),
        ] {
            assert!(fs::symlink_metadata(&target).unwrap().is_symlink());
            assert_eq!(target.canonicalize().unwrap(), source);
        }
        if use_codex_home {
            assert!(!home.path().join(".codex/skills").exists());
        }
    }
}

#[tokio::test]
async fn cli_stage_resources_with_max_bytes_prints_staged_paths_on_stderr() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

    tokio::spawn(async move {
        let padding = "System architecture walkthrough paragraph. ".repeat(30);
        let html = format!(
            "<!doctype html><html><head><title>Arch</title></head><body><main>\
             <h1>Arch</h1><img width=\"800\" height=\"400\" src=\"/arch.png\" alt=\"System diagram\">\
             <p>{padding}</p></main></body></html>"
        );
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let html = html.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, ct, body): (&str, &str, Vec<u8>) = match path {
                    "/page" => ("200 OK", "text/html; charset=utf-8", html.into_bytes()),
                    "/arch.png" => (
                        "200 OK",
                        "image/png",
                        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec(),
                    ),
                    _ => ("404 Not Found", "text/plain", b"missing".to_vec()),
                };
                let hdr = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(hdr.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });

    let pleb_bin = env!("CARGO_BIN_EXE_pleb");
    let state_dir = TempStateDir::new();
    let diagram_id = pleb::extract::resource_identifier(&format!("{base}/arch.png"));

    let out = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "fetch",
            "--no-daemon",
            "--render",
            "cronet",
            "--stage-resources",
            &diagram_id,
            "--max-bytes",
            "120",
            &format!("{base}/page"),
        ])
        .output()
        .await
        .unwrap();

    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.len() <= 120,
        "stdout exceeded max-bytes: {} bytes",
        out.stdout.len()
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let prefix = format!("Staged: {diagram_id}=");
    let staged_line = stderr
        .lines()
        .find(|l| l.starts_with(&prefix))
        .unwrap_or_else(|| panic!("expected stderr {prefix:?}; got:\n{stderr}"));
    let staged_path = Path::new(staged_line.trim_start_matches(&prefix).trim());
    assert!(
        staged_path.exists(),
        "staged path missing on disk: {}",
        staged_path.display()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_section_offset_pagination_and_conflict_validation() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

    tokio::spawn(async move {
        let html = concat!(
            "<!doctype html><html><head><title>CLI Slicing</title></head><body><main>",
            "<h1>CLI Slicing</h1>",
            "<h2>Install</h2><p>Run cargo install pleb to begin setup quickly.</p>",
            "<h2>Usage Guide</h2>",
            "<pre><code class=\"language-python\">print('alpha line')\nprint('beta line')\nprint('gamma line')\nprint('delta line')\n</code></pre>",
            "<h2>Appendix</h2><p>Extra trailing appendix notes.</p>",
            "</main></body></html>"
        );
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    html.len()
                );
                let _ = socket.write_all(hdr.as_bytes()).await;
                let _ = socket.write_all(html.as_bytes()).await;
            });
        }
    });

    let pleb_bin = env!("CARGO_BIN_EXE_pleb");
    let state_dir = TempStateDir::new();
    for bad_args in [
        vec![
            "fetch",
            "--section",
            "Install",
            "--focus",
            "q",
            &format!("{base}/"),
        ],
        vec![
            "fetch",
            "--offset",
            "10",
            "--focus",
            "q",
            &format!("{base}/"),
        ],
        vec![
            "fetch",
            "--section",
            "Install",
            "--format",
            "text",
            &format!("{base}/"),
        ],
        vec![
            "fetch",
            "--section",
            "Install",
            "--format",
            "html",
            &format!("{base}/"),
        ],
        vec![
            "fetch",
            "--section",
            "Install",
            "--stage",
            &format!("{base}/"),
        ],
        vec!["fetch", "--offset", "10", "--stage", &format!("{base}/")],
        vec![
            "fetch",
            "--offset",
            "10",
            "--raw",
            "-o",
            "/tmp/unused.bin",
            &format!("{base}/"),
        ],
    ] {
        let out = Command::new(pleb_bin)
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .args(["--state-dir"])
            .arg(&state_dir)
            .env("PLEB_NO_DAEMON", "1")
            .args(&bad_args)
            .output()
            .await
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(6),
            "expected exit 6 for {bad_args:?}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // `--section` returns exact section without truncation or next_offset.
    let sec_out = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "fetch",
            "--no-daemon",
            "--render",
            "cronet",
            "--section",
            "Install",
            &format!("{base}/"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(sec_out.status.code(), Some(0));
    let sec_json: serde_json::Value = serde_json::from_slice(&sec_out.stdout).unwrap();
    assert_eq!(sec_json["truncated"], false);
    assert!(sec_json["next_offset"].is_null());
    let sec_content = sec_json["content"].as_str().unwrap();
    assert!(sec_content.contains("cargo install pleb"));
    assert!(!sec_content.contains("Appendix"));

    // Plain stderr emits `Next-Offset:` when truncated by `--max-bytes`.
    let plain_trunc = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "fetch",
            "--no-daemon",
            "--render",
            "cronet",
            "--max-bytes",
            "110",
            &format!("{base}/"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(plain_trunc.status.code(), Some(0));
    assert!(plain_trunc.stdout.len() <= 110);
    let plain_err = String::from_utf8_lossy(&plain_trunc.stderr);
    assert!(
        plain_err.lines().any(|l| l.starts_with("Next-Offset: ")),
        "expected Next-Offset header on stderr, got:\n{plain_err}"
    );

    // `--metadata-only` retains `next_offset` and omits `content`.
    let meta_out = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "fetch",
            "--no-daemon",
            "--render",
            "cronet",
            "--max-bytes",
            "110",
            "--metadata-only",
            &format!("{base}/"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(meta_out.status.code(), Some(0));
    let meta_json: serde_json::Value = serde_json::from_slice(&meta_out.stdout).unwrap();
    assert!(meta_json["content"].is_null());
    assert!(meta_json["next_offset"].as_u64().is_some());

    // JSON sequential pagination via `--offset` converges cleanly and preserves fences.
    let mut offset = 0u64;
    let mut combined = String::new();
    for _ in 0..12 {
        let offset_str = offset.to_string();
        let page_out = Command::new(pleb_bin)
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .args(["--state-dir"])
            .arg(&state_dir)
            .args([
                "--json",
                "fetch",
                "--no-daemon",
                "--render",
                "cronet",
                "--max-bytes",
                "120",
                "--offset",
                &offset_str,
                &format!("{base}/"),
            ])
            .output()
            .await
            .unwrap();
        assert_eq!(page_out.status.code(), Some(0));
        let page_json: serde_json::Value = serde_json::from_slice(&page_out.stdout).unwrap();
        let chunk = page_json["content"].as_str().unwrap();
        assert!(chunk.len() <= 120);
        assert!(pleb::extract::markdown::open_fence_at(chunk, chunk.len()).is_none());
        combined.push_str(chunk);
        combined.push('\n');
        match page_json["next_offset"].as_u64() {
            Some(next) => {
                assert!(next > offset);
                offset = next;
            }
            None => break,
        }
    }
    assert!(combined.contains("alpha line"));
    assert!(combined.contains("delta line"));
    assert!(combined.contains("Extra trailing appendix notes."));
}

#[tokio::test]
async fn cli_rejects_invalid_reveal_and_scroll_flag_combinations() {
    let state_dir = TempStateDir::new();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");

    for bad_args in [
        vec![
            "fetch",
            "--no-daemon",
            "--scroll",
            "21",
            "https://example.com",
        ],
        vec![
            "--no-daemon",
            "fetch",
            "--render",
            "cronet",
            "--scroll",
            "2",
            "https://example.com",
        ],
        vec![
            "--no-daemon",
            "fetch",
            "--render",
            "cdp",
            "--cdp-url",
            "ws://127.0.0.1:9222/devtools/page/abc",
            "--no-navigate",
            "--scroll",
            "1",
            "--reveal",
            "all",
        ],
        vec![
            "--no-daemon",
            "fetch",
            "--render",
            "cdp",
            "--cdp-url",
            "ws://127.0.0.1:9222/devtools/page/abc",
            "--no-navigate",
            "--scroll",
            "1",
        ],
        vec![
            "--no-daemon",
            "fetch",
            "--stage",
            "--reveal",
            "tabs",
            "https://example.com/a.png",
        ],
        vec![
            "--no-daemon",
            "fetch",
            "--raw",
            "--scroll",
            "1",
            "https://example.com",
        ],
    ] {
        let out = Command::new(pleb_bin)
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .args(["--state-dir"])
            .arg(&state_dir)
            .args(&bad_args)
            .output()
            .await
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(6),
            "expected exit 6 for {bad_args:?}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[tokio::test]
async fn cli_map_seed_challenge_exits_before_sitemap_discovery() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/challenge", listener.local_addr().unwrap());
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let server_requests = requests.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = [0; 4096];
            let read = socket.read(&mut request).await.unwrap();
            let path = String::from_utf8_lossy(&request[..read])
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .to_string();
            server_requests.lock().unwrap().push(path.clone());
            let (status, body) = if path == "/challenge" {
                ("403 Forbidden", "<html><head><title>Just a moment...</title></head><body>Checking your browser before accessing... /cdn-cgi/challenge-platform/</body></html>")
            } else {
                ("404 Not Found", "Missing")
            };
            let response = format!("HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let dir = TempStateDir::new();
    let output = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .arg("--state-dir")
        .arg(dir.path())
        .args(["map", "--no-daemon", "--robots", "ignore", &url])
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .output()
        .await
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(*requests.lock().unwrap(), ["/challenge"]);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_outline_sections_cue_and_search_telemetry_header() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

    let server = tokio::spawn(async move {
        let block = "Detailed protocol specification paragraph with exact edge cases. ".repeat(120);
        let big_html = format!(
            "<!doctype html><html><head><title>Large Spec</title></head><body><main>\
             <h1>Large Spec</h1>\
             <h2>Overview</h2><p>{block}</p>\
             <h2>Compatibility Matrix</h2><p>{block}</p>\
             <h3>Unsupported Clauses</h3><p>List of refused statements.</p>\
             </main></body></html>"
        );
        let searxng_json = r#"{
          "results": [
            {
              "title": "Spec Overview | Docs",
              "url": "https://docs.example/protocols/spec",
              "content": "Comprehensive protocol specification covering queries, writes, DDL, and transactions."
            },
            {
              "title": "Spec Overview | REST",
              "url": "https://docs.example/rest/spec",
              "content": "Comprehensive protocol specification covering queries, writes, DDL, and transactions."
            }
          ]
        }"#;
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let big_html = big_html.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (ct, body) = if path.starts_with("/search") {
                    ("application/json", searxng_json.as_bytes())
                } else {
                    ("text/html; charset=utf-8", big_html.as_bytes())
                };
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(hdr.as_bytes()).await;
                let _ = socket.write_all(body).await;
            });
        }
    });

    let state_dir = TempStateDir::new();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");

    // 1. Large fetch emits `Sections (...)` cue on stderr before full body.
    let full = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "fetch",
            "--no-daemon",
            "--render",
            "cronet",
            &format!("{base}/spec"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(full.status.code(), Some(0));
    let full_err = String::from_utf8_lossy(&full.stderr);
    assert!(
        full_err.contains("Sections (")
            && full_err.contains("Overview (")
            && full_err.contains("| Compatibility Matrix (")
            && full_err.contains("--outline"),
        "expected Sections cue on stderr, got:\n{full_err}"
    );

    // 2. `--outline` returns compact indented heading tree with sizes and suppresses `Sections:` cue.
    let outline = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "fetch",
            "--no-daemon",
            "--render",
            "cronet",
            "--outline",
            &format!("{base}/spec"),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(outline.status.code(), Some(0));
    let outline_out = String::from_utf8_lossy(&outline.stdout);
    let outline_err = String::from_utf8_lossy(&outline.stderr);
    assert!(outline_out.contains("- # Large Spec ("));
    assert!(outline_out.contains("  - ## Overview ("));
    assert!(outline_out.contains("    - ### Unsupported Clauses ("));
    assert!(!outline_out.contains("Detailed protocol specification paragraph"));
    assert!(!outline_err.contains("Sections ("));

    // 3. Invalid `--outline` flag combinations exit 1.
    for bad in [
        vec![
            "fetch",
            "--outline",
            "--focus",
            "q",
            &format!("{base}/spec"),
        ],
        vec![
            "fetch",
            "--outline",
            "--section",
            "Overview",
            &format!("{base}/spec"),
        ],
        vec![
            "fetch",
            "--outline",
            "--offset",
            "10",
            &format!("{base}/spec"),
        ],
        vec![
            "fetch",
            "--outline",
            "--format",
            "text",
            &format!("{base}/spec"),
        ],
        vec!["fetch", "--outline", "--stage", &format!("{base}/spec")],
    ] {
        let out = Command::new(pleb_bin)
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .args(["--state-dir"])
            .arg(&state_dir)
            .env("PLEB_NO_DAEMON", "1")
            .args(&bad)
            .output()
            .await
            .unwrap();
        assert_eq!(out.status.code(), Some(6), "expected exit 6 for {bad:?}");
    }

    // 4. `pleb search` emits stderr telemetry header, deduplicates alias URLs, and respects `-q`.
    let search_out = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("SEARXNG_URL", &base)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["search", "--provider", "searxng", "-n", "6", "spec"])
        .output()
        .await
        .unwrap();
    assert_eq!(search_out.status.code(), Some(0));
    let search_err = String::from_utf8_lossy(&search_out.stderr);
    let search_txt = String::from_utf8_lossy(&search_out.stdout);
    assert!(
        search_err.contains("Provider: searxng | Results: 1/6 (1 duplicate collapsed) | Time:"),
        "unexpected search stderr:\n{search_err}"
    );
    assert!(search_txt.contains("Also at: https://docs.example/rest/spec"));

    let quiet_search = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("SEARXNG_URL", &base)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["-q", "search", "--provider", "searxng", "-n", "6", "spec"])
        .output()
        .await
        .unwrap();
    assert_eq!(quiet_search.status.code(), Some(0));
    assert!(quiet_search.stderr.is_empty());

    server.abort();
}

#[tokio::test]
async fn wave14_cli_digest_preflight_rejects_bad_hex_and_incompatible_modes() {
    let state = TempStateDir::new();
    let digest = "0".repeat(64);
    let url = "http://127.0.0.1:1/unreachable";
    for arguments in [
        vec!["--expect-sha256", "invalid", url],
        vec!["--expect-sha256", &digest, "--stage", url],
        vec!["--expect-sha256", &digest, "--raw", url],
        vec!["--expect-content-type", "text/csv", "--raw", url],
        vec!["--expect-content-type", "text/csv", "-o", "unused", url],
        vec![
            "--expect-content-type",
            "text",
            "--raw",
            "-o",
            "unused",
            url,
        ],
        vec!["--expect-sha256", &digest, url, url],
        vec!["--expect-sha256", &digest, "-"],
        vec!["--section", "", url],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_pleb"))
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .arg("--state-dir")
            .arg(state.path())
            .args(["--json", "fetch"])
            .args(arguments)
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(6));
        let value: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(value["kind"], "invalid_input", "{value}");
        assert!(output.stdout.is_empty());
    }
}

#[tokio::test]
async fn wave14_cli_digest_mismatch_leaves_output_file_untouched() {
    let base = spawn_cli_test_server().await;
    let state = TempStateDir::new();
    let output_path = state.path().join("existing.txt");
    fs::write(&output_path, "keep this").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_pleb"));
    let output = command
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .arg("--state-dir")
        .arg(state.path())
        .args([
            "--json",
            "fetch",
            "--no-daemon",
            "--render",
            "cronet",
            "--expect-sha256",
            &"0".repeat(64),
            "-o",
        ])
        .arg(&output_path)
        .arg(format!("{base}/ok"))
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(8));
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["kind"], "digest_mismatch", "{error}");
    assert_eq!(fs::read_to_string(output_path).unwrap(), "keep this");
}

#[tokio::test]
async fn network_options_follow_network_subcommands_and_keep_environment_variables() {
    let state_dir = TempStateDir::new();
    let pleb = |arguments: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_pleb"));
        command
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .env_remove("PLEB_CDP_URL");
        crate::common::scrub_proxy_env_tokio(&mut command);
        command
            .arg("--state-dir")
            .arg(state_dir.path())
            .args(arguments);
        command
    };
    for arguments in [
        &["--json", "extract", "--proxy", "socks5://127.0.0.1:1"][..],
        &["--json", "--no-daemon", "fetch", "https://example.com/"][..],
    ] {
        let output = pleb(arguments).output().await.unwrap();
        assert_eq!(output.status.code(), Some(6), "{arguments:?}");
        let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["kind"], "invalid_input", "{arguments:?}");
    }
    let output = pleb(&[
        "--json",
        "fetch",
        "--no-daemon",
        "--no-navigate",
        "--render",
        "cdp",
        "https://example.com/",
    ])
    .env("PLEB_PROXY", "socks5://127.0.0.1:1")
    .output()
    .await
    .unwrap();
    assert_eq!(output.status.code(), Some(6));
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(
        error["error"],
        "--no-navigate cannot be combined with --proxy"
    );
}

pub(super) fn cached_fetch_urls(state: &TempStateDir, body: &str, mime: &str) -> Vec<String> {
    use pleb::policy::page_cache::{
        now_unix_secs, AcceptClass, PageCache, PageCacheKey, PageCacheStoreInput,
    };
    use pleb::transport::HttpCacheEvidence;

    let cache = PageCache::new(state.path().to_owned());

    let urls: Vec<_> = (0..4)
        .map(|n| format!("https://example.org/sample/{n}"))
        .collect();
    for url in &urls {
        let key = PageCacheKey::build(&url.parse().unwrap(), AcceptClass::Html).key_hex();
        assert!(cache
            .store(
                cache.current_generation(),
                None,
                &key,
                &PageCacheStoreInput {
                    request_url: url.clone(),
                    final_url: url.clone(),
                    extract_base_url: None,
                    navigational_links: None,
                    status_code: 200,
                    content_type: Some(mime.into()),
                    strategy: "cronet".into(),
                    content_outcome: pleb::fetch::ContentOutcome::Complete,
                    body: body.as_bytes()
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
    }
    urls
}

#[test]
fn offline_default_page_recovers_from_oversized_atomic_content() {
    for (mime, body) in [
        ("text/markdown", format!("```{}\ncode\n```", "x".repeat(33000))),
        ("application/feed+json",serde_json::json!({"title":"Feed","items":[{"title":"x".repeat(33000)},{"title":"Later"}]}).to_string())
    ] {
        let state = TempStateDir::new();
        let urls = cached_fetch_urls(&state,&body,mime);
        let output = crate::pleb(state.path()).args(["fetch","--render","cronet","--no-daemon","--source","literal","--no-web-bot-auth",&urls[0]]).output().unwrap();
        let cues = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success() && output.stdout.len()<=32768 && cues.contains("--max-bytes") && cues.contains("--scope full") && !cues.contains("Next-Offset:"),"{mime} {cues}");
    }
}

#[test]
fn offline_single_url_stdout_budget() {
    let state = TempStateDir::new();
    let body = format!(
        "# Manual\n\n## Details\n\n{}\n\n## More\n\nEnd.",
        "Example café.\n".repeat(8000)
    );
    let urls = cached_fetch_urls(&state, &body, "text/markdown");
    let single = |flags: &[&str]| {
        let output = crate::pleb(state.path())
            .args([
                "fetch",
                "--render",
                "cronet",
                "--no-daemon",
                "--source",
                "literal",
                "--no-web-bot-auth",
            ])
            .args(flags)
            .arg(&urls[0])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{flags:?} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    let page = single(&[]);
    assert!(page.stdout.len() <= 32768 && page.stdout.len() > 30000);
    let cues = String::from_utf8(page.stderr).unwrap();
    let offset = cues
        .lines()
        .find_map(|l| l.strip_prefix("Next-Offset: "))
        .unwrap();
    assert!(
        cues.contains("Sections (")
            && cues.contains(&format!("--offset {offset}"))
            && cues.contains("--scope full"),
        "{cues}"
    );
    let full = String::from_utf8(single(&["--scope", "full"]).stdout).unwrap();
    assert!(full.len() > 96 * 1024);
    let mut start: usize = offset.parse().unwrap();
    let mut pages = 1;
    loop {
        assert!(start > 0 && start < full.len() && full.is_char_boundary(start));
        let page = single(&["--offset", &start.to_string()]);
        let text = String::from_utf8(page.stdout).unwrap();
        let cues = String::from_utf8(page.stderr).unwrap();
        assert!(!text.is_empty() && text.len() <= 32768);
        pages += 1;
        let Some(next) = cues.lines().find_map(|l| l.strip_prefix("Next-Offset: ")) else {
            assert_eq!(text, &full[start..]);
            assert!(pages >= 4);
            break;
        };
        assert!(text.len() > 30000);
        let next = next.parse().unwrap();
        assert!(next > start && next - start <= 32768);
        start = next;
    }
    let mut stdin = crate::pleb(state.path())
        .args([
            "fetch",
            "--render",
            "cronet",
            "--no-daemon",
            "--source",
            "literal",
            "--no-web-bot-auth",
            "-",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(
        &mut stdin.stdin.take().unwrap(),
        format!("{}\n", urls[0]).as_bytes(),
    )
    .unwrap();
    let output = stdin.wait_with_output().unwrap();
    assert!(
        output.status.success() && output.stdout.len() <= 32768 && output.stdout.len() > 30000,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .contains("Next-Offset:"));
    for flags in [
        &["--json"][..],
        &["--jsonl"],
        &["--scope", "full"],
        &["--max-bytes", "65536"],
        &["--section", "Details"],
    ] {
        assert!(single(flags).stdout.len() > 32768, "{flags:?}");
    }
    let path = state.path().join("full.md");
    assert!(single(&["-o", path.to_str().unwrap()]).stdout.is_empty());
    assert!(std::fs::metadata(&path).unwrap().len() > 32768);
    assert!(single(&["--focus", "Example"]).stdout.len() <= 8000);
    assert!(single(&["--outline"]).stdout.len() < 1024);
    let extract = crate::pleb(state.path())
        .arg("extract")
        .arg(path)
        .output()
        .unwrap();
    assert!(extract.status.success() && extract.stdout.len() > 32768);
}

#[tokio::test]
async fn offline_four_url_batch_stdout_budget() {
    use std::process::Stdio;
    let state = TempStateDir::new();
    let body = "Example \"café\" and \\ slash.\n".repeat(1500);
    let urls = cached_fetch_urls(&state, &body, "text/plain");
    for flags in [
        &["--scope", "full"][..],
        &["--json"],
        &["--jsonl", "--max-bytes", "65536"],
        &["--jsonl", "--scope", "full"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_pleb"))
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .arg("--state-dir")
            .arg(&state)
            .args([
                "fetch",
                "--render",
                "cronet",
                "--no-daemon",
                "--source",
                "literal",
                "--no-web-bot-auth",
            ])
            .args(flags)
            .args(&urls[..2])
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{flags:?} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8(output.stdout)
                .unwrap()
                .matches("Example")
                .count(),
            3000,
            "{flags:?}"
        );
    }
    use tokio::io::AsyncBufReadExt;
    for count in [2, 4, 20, 512] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_pleb"))
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .arg("--state-dir")
            .arg(&state)
            .args([
                "fetch",
                "--render",
                "cronet",
                "--no-daemon",
                "--source",
                "literal",
                "--no-web-bot-auth",
                "--jsonl",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
        let mut bytes = 0;
        let mut ids = std::collections::HashSet::new();
        let mut send = Some(input);
        if count == 512 {
            let mut pipe = send.take().unwrap();
            let batch = format!("{}\n", urls[0]).repeat(count);
            tokio::spawn(async move { pipe.write_all(batch.as_bytes()).await.unwrap() });
        }
        for i in 0..count {
            if let Some(pipe) = send.as_mut() {
                pipe.write_all(format!("{}\n", urls[i % 4]).as_bytes())
                    .await
                    .unwrap();
            }
            let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            bytes += line.len() + 1;
            let row: serde_json::Value = serde_json::from_str(&line).unwrap();
            if row["omitted"] == true {
                let index = row["index"].as_u64().unwrap() as usize;
                assert!(index < count && ids.insert(index));
                if count != 512 {
                    assert_eq!(index, i);
                }
            } else {
                assert_eq!(row["cached"], true);
            }
        }
        drop(send);
        assert!(bytes <= 32768);
        assert!(child.wait().await.unwrap().success());
    }
    for (stdin, jsonl, explicit) in [
        (false, true, false),
        (true, true, false),
        (false, false, false),
        (true, false, false),
        (false, true, true),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pleb"));
        cmd.env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .arg("--state-dir")
            .arg(&state)
            .args([
                "fetch",
                "--render",
                "cronet",
                "--no-daemon",
                "--source",
                "literal",
                "--no-web-bot-auth",
            ]);
        if jsonl {
            cmd.arg("--jsonl");
        }
        if explicit {
            cmd.args(["--max-bytes", "12000"]);
        }
        if stdin {
            cmd.arg("-").stdin(Stdio::piped());
        } else {
            cmd.args(&urls);
        }
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if stdin {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(urls.join("\n").as_bytes())
                .await
                .unwrap();
        }
        let output = child.wait_with_output().await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if explicit {
            assert!(output.stdout.len() > 40 * 1024);
        } else {
            assert!(output.stdout.len() <= 32 * 1024);
        }
        let text = String::from_utf8(output.stdout).unwrap();
        if jsonl {
            assert_eq!(text.lines().count(), 4);
            for line in text.lines() {
                let row: serde_json::Value = serde_json::from_str(line).unwrap();
                assert_eq!(row["cached"], true);
                assert_eq!(row["truncated"], true);
                let n = row["content"].as_str().unwrap().len();
                assert!(n > 4000 && n <= 12000);
                let offset = row["next_offset"].as_u64().unwrap() as usize;
                assert!(offset > 0 && body.is_char_boundary(offset) && offset <= n);
                assert_eq!(row["content_bytes"], n);
            }
        } else {
            assert_eq!(text.matches("Truncated: true").count(), 4);
            assert_eq!(text.matches("Next-Offset: ").count(), 4);
        }
    }
}

#[tokio::test]
async fn jsonl_default_budget_overflow_emits_compact_omitted_record_for_every_input() {
    let state = TempStateDir::new();
    let count = 900usize;
    let stdin_payload: String = (0..count)
        .map(|i| format!("not-a-valid-url-{i}\n"))
        .collect();

    let mut child = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .arg("--state-dir")
        .arg(state.path())
        .args(["fetch", "-", "--no-daemon", "--jsonl", "--concurrency", "8"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_payload.as_bytes())
        .await
        .unwrap();
    let output = child.wait_with_output().await.unwrap();
    // Homogeneous all-invalid_url batch preserves exit 6.
    assert_eq!(output.status.code(), Some(6));

    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        count,
        "every accepted input must produce exactly one JSONL line"
    );

    let mut seen = vec![false; count];
    let mut omitted_count = 0usize;
    let mut post_budget_stubs = 0usize;
    let catalog = pleb::schema::contract_catalog(pleb::schema::SchemaOperation::Fetch);
    let item_schema = &catalog["outputs"]["cli_jsonl_item"];
    for line in &lines {
        let row: serde_json::Value = serde_json::from_str(line).unwrap();
        assert!(
            crate::common::schema_accepts(item_schema, item_schema, &row),
            "JSONL line failed schema: {row}"
        );
        let idx = row["index"].as_u64().unwrap() as usize;
        assert!(!seen[idx], "duplicate JSONL index {idx}");
        seen[idx] = true;
        if row.get("omitted") == Some(&serde_json::json!(true)) {
            omitted_count += 1;
            assert_eq!(row["kind"], "invalid_url");
            if let Some(ok) = row.get("ok") {
                assert_eq!(ok, false);
                assert_eq!(row["truncated"], true);
                post_budget_stubs += 1;
            }
        }
    }
    assert!(seen.iter().all(|&x| x), "missing JSONL index");
    assert!(
        omitted_count > 0 && post_budget_stubs > 0,
        "expected budget overflow to emit compact omitted stubs (omitted={omitted_count}, post_budget={post_budget_stubs})"
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr
            .matches("32 KiB JSONL content budget reached")
            .count(),
        1,
        "expected exactly one stderr budget warning, got: {stderr}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn wave1_cli_authenticated_vs_unauthenticated_login_wall_hint_and_pipe_exactness() {
    use std::os::unix::fs::PermissionsExt;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let raw_esc_payload = "\x1b[31mraw-ok\x1b[0m\x1b]52;c;ZGF0YQ==\x07";
    let login_html = "<!doctype html><html><head><title>Sign in</title></head><body><main><form action=\"/login\" method=\"post\"><input type=\"password\" name=\"pw\"><button type=\"submit\">Sign in</button></form></main></body></html>";

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let resp = if path.starts_with("/private") {
                    "HTTP/1.1 302 Found\r\nLocation: /login\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                } else if path.starts_with("/login") {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        login_html.len(),
                        login_html
                    )
                } else if path.starts_with("/raw-esc") {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        raw_esc_payload.len(),
                        raw_esc_payload
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                };
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let state = TempStateDir::new();
    let storage = state.path().join("storage.json");
    fs::write(
        &storage,
        br#"{"cookies":[{"name":"sid","value":"expired-cookie","domain":"localhost","path":"/","expires":-1,"httpOnly":true,"secure":false,"sameSite":"Lax"}]}"#,
    )
    .unwrap();
    fs::set_permissions(&storage, fs::Permissions::from_mode(0o600)).unwrap();

    let private_url = format!("http://localhost:{port}/private");
    let raw_esc_url = format!("http://localhost:{port}/raw-esc");
    let expected_hint =
        "Session cookies expired or rejected; refresh --storage-state or --cookie-header.";
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");

    let run = |args: Vec<String>| {
        let state_path = state.path().to_path_buf();
        async move {
            Command::new(pleb_bin)
                .env("PLEB_NO_HOME_CEF", "1")
                .env("PLEB_NO_KEYCHAIN", "1")
                .arg("--state-dir")
                .arg(state_path)
                .args(args)
                .output()
                .await
                .unwrap()
        }
    };

    // 1. Unauthenticated LoginWall (plain & --json) omits session-expired hint.
    let unauth_plain = run(vec![
        "fetch".into(),
        "--no-daemon".into(),
        "--render".into(),
        "cronet".into(),
        private_url.clone(),
    ])
    .await;
    assert_eq!(unauth_plain.status.code(), Some(2));
    let unauth_err = String::from_utf8_lossy(&unauth_plain.stderr);
    assert!(
        unauth_err.contains("[block_reason: login_wall; do not retry via pleb]")
            && !unauth_err.contains(expected_hint),
        "unexpected unauth plain stderr: {unauth_err}"
    );

    let unauth_json = run(vec![
        "--json".into(),
        "fetch".into(),
        "--no-daemon".into(),
        "--render".into(),
        "cronet".into(),
        private_url.clone(),
    ])
    .await;
    assert_eq!(unauth_json.status.code(), Some(2));
    let unauth_val: serde_json::Value = serde_json::from_slice(&unauth_json.stderr).unwrap();
    assert_eq!(unauth_val["block_reason"], "login_wall");
    assert_ne!(unauth_val["hint"], expected_hint);

    // 2. Authenticated LoginWall (plain, --json, and batch plain) surfaces explicit session-expired hint.
    let storage_str = storage.to_string_lossy().into_owned();
    let auth_plain = run(vec![
        "fetch".into(),
        "--no-daemon".into(),
        "--render".into(),
        "cronet".into(),
        "--cookie-domain".into(),
        "localhost".into(),
        "--storage-state".into(),
        storage_str.clone(),
        private_url.clone(),
    ])
    .await;
    assert_eq!(auth_plain.status.code(), Some(2));
    let auth_err = String::from_utf8_lossy(&auth_plain.stderr);
    assert!(
        auth_err.contains("[block_reason: login_wall; do not retry via pleb]")
            && auth_err.contains(&format!("; hint: {expected_hint}")),
        "expected session-expired hint on authenticated plain stderr: {auth_err}"
    );

    let auth_json = run(vec![
        "--json".into(),
        "fetch".into(),
        "--no-daemon".into(),
        "--render".into(),
        "cronet".into(),
        "--cookie-domain".into(),
        "localhost".into(),
        "--storage-state".into(),
        storage_str.clone(),
        private_url.clone(),
    ])
    .await;
    assert_eq!(auth_json.status.code(), Some(2));
    let auth_val: serde_json::Value = serde_json::from_slice(&auth_json.stderr).unwrap();
    assert_eq!(auth_val["block_reason"], "login_wall");
    assert_eq!(auth_val["hint"], expected_hint);

    let auth_batch = run(vec![
        "fetch".into(),
        "--no-daemon".into(),
        "--render".into(),
        "cronet".into(),
        "--cookie-domain".into(),
        "localhost".into(),
        "--storage-state".into(),
        storage_str,
        private_url.clone(),
        format!("{private_url}?second=1"),
    ])
    .await;
    assert_eq!(auth_batch.status.code(), Some(2));
    let auth_batch_err = String::from_utf8_lossy(&auth_batch.stderr);
    assert!(
        auth_batch_err.contains(&format!("; hint: {expected_hint}")),
        "expected session-expired hint on authenticated batch stderr: {auth_batch_err}"
    );

    // 3. Non-TTY pipes preserve --raw and --scope full byte-for-byte, while default clean strips ESC/OSC.
    let raw_out = run(vec![
        "-q".into(),
        "fetch".into(),
        "--no-daemon".into(),
        "--render".into(),
        "cronet".into(),
        "--raw".into(),
        raw_esc_url.clone(),
    ])
    .await;
    assert_eq!(raw_out.status.code(), Some(0));
    assert_eq!(raw_out.stdout, raw_esc_payload.as_bytes());

    let full_out = run(vec![
        "-q".into(),
        "fetch".into(),
        "--no-daemon".into(),
        "--render".into(),
        "cronet".into(),
        "--scope".into(),
        "full".into(),
        raw_esc_url.clone(),
    ])
    .await;
    assert_eq!(full_out.status.code(), Some(0));
    assert_eq!(full_out.stdout, raw_esc_payload.as_bytes());

    let clean_out = run(vec![
        "-q".into(),
        "fetch".into(),
        "--no-daemon".into(),
        "--render".into(),
        "cronet".into(),
        raw_esc_url,
    ])
    .await;
    assert_eq!(clean_out.status.code(), Some(0));
    assert_eq!(String::from_utf8(clean_out.stdout).unwrap(), "raw-ok");

    server.abort();
}

#[tokio::test]
async fn wave2_cli_find_incomplete_shell_honesty_conflicts_and_hyphenated_queries() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let js_shell_raw = fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corpus/ratchet_js_shell.html"),
    )
    .unwrap();
    let js_shell_body = js_shell_raw.split_once('\n').unwrap().1.to_string();
    let rich_html = concat!(
        "<!doctype html><html><head><title>CLI Flags</title></head><body><main>",
        "<h1>CLI Flags</h1>",
        "<h2>Verbose Output</h2><p>Pass -v to inspect detailed diagnostics during troubleshooting.</p>",
        "<h2>Connection Limits</h2><p>Set --max-connections to cap concurrent worker sockets cleanly.</p>",
        "</main></body></html>"
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let js_clone = js_shell_body.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let js_body = js_clone.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body = match path {
                    "/js-shell" => js_body.as_str(),
                    "/flags" => rich_html,
                    _ => "<html><body>not found</body></html>",
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let state = TempStateDir::new();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");
    let run = |args: &[&str]| {
        let mut cmd = Command::new(pleb_bin);
        cmd.env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .env_remove("PLEB_CDP_URL");
        crate::common::scrub_proxy_env_tokio(&mut cmd);
        cmd.arg("--state-dir").arg(state.path()).args(args);
        cmd
    };

    let shell_url = format!("http://127.0.0.1:{port}/js-shell");
    let flags_url = format!("http://127.0.0.1:{port}/flags");

    // 1. IncompleteShell (`--render cronet` on JS shell): JSON & plain stdout MUST agree with
    //    `complete == false && certified_absent == false` (never claiming certified absent!).
    let shell_json = run(&[
        "--json",
        "fetch",
        "--no-daemon",
        "--render",
        "cronet",
        "--find",
        "nonexistent_shell_needle",
        &shell_url,
    ])
    .output()
    .await
    .unwrap();
    assert_eq!(shell_json.status.code(), Some(0));
    let parsed: serde_json::Value = serde_json::from_slice(&shell_json.stdout).unwrap();
    assert_eq!(parsed["content_outcome"], "incomplete_shell");
    assert_eq!(parsed["find_result"]["complete"], false);
    assert_eq!(parsed["find_result"]["certified_absent"], false);
    assert_eq!(parsed["find_result"]["total_matches"], 0);
    let json_content = parsed["content"].as_str().unwrap();
    assert!(
        json_content.contains("(document incomplete; absence not certified).")
            && !json_content.contains("certified absent"),
        "JSON content contradicted certified_absent=false: {json_content}"
    );

    let shell_plain = run(&[
        "fetch",
        "--no-daemon",
        "--render",
        "cronet",
        "--find",
        "nonexistent_shell_needle",
        &shell_url,
    ])
    .output()
    .await
    .unwrap();
    assert_eq!(shell_plain.status.code(), Some(0));
    let plain_stdout = String::from_utf8_lossy(&shell_plain.stdout);
    let plain_stderr = String::from_utf8_lossy(&shell_plain.stderr);
    assert!(
        plain_stdout.contains("(document incomplete; absence not certified).")
            && !plain_stdout.contains("certified absent"),
        "plain stdout contradicted incomplete shell: {plain_stdout}"
    );
    assert!(
        plain_stderr.contains("Find: 0 matches (incomplete document; absence not certified)"),
        "{plain_stderr}"
    );

    // 2. Complete document: 0-match certified absent (< 500 B), plus hyphenated queries (`-v`, `--max-connections`).
    let complete_miss = run(&[
        "--json",
        "fetch",
        "--no-daemon",
        "--render",
        "cronet",
        "--find",
        "completely_absent_phrase",
        &flags_url,
    ])
    .output()
    .await
    .unwrap();
    assert_eq!(complete_miss.status.code(), Some(0));
    let miss_json: serde_json::Value = serde_json::from_slice(&complete_miss.stdout).unwrap();
    assert_eq!(miss_json["find_result"]["complete"], true);
    assert_eq!(miss_json["find_result"]["certified_absent"], true);
    assert_eq!(miss_json["find_result"]["total_matches"], 0);
    assert!(miss_json["content"].as_str().unwrap().len() < 500);

    for (query, expected_section) in [
        ("-v", "Verbose Output"),
        ("--max-connections", "Connection Limits"),
    ] {
        let hit = run(&[
            "--json",
            "fetch",
            "--no-daemon",
            "--render",
            "cronet",
            "--find",
            query,
            &flags_url,
        ])
        .output()
        .await
        .unwrap();
        assert_eq!(
            hit.status.code(),
            Some(0),
            "hyphenated --find {query} failed: {}",
            String::from_utf8_lossy(&hit.stderr)
        );
        let hit_json: serde_json::Value = serde_json::from_slice(&hit.stdout).unwrap();
        assert_eq!(hit_json["find_result"]["total_matches"], 1, "{hit_json}");
        assert_eq!(hit_json["find_result"]["expanded"], true, "{hit_json}");
        assert!(
            hit_json["content"]
                .as_str()
                .unwrap()
                .contains(expected_section),
            "{hit_json}"
        );
    }

    // 3. CLI conflict rejections for `--find` (all must exit 6 / invalid_input).
    let conflict_cases: &[&[&str]] = &[
        &["--json", "fetch", "--find", "q", "--focus", "q", &flags_url],
        &["--json", "fetch", "--find", "q", "--outline", &flags_url],
        &[
            "--json",
            "fetch",
            "--find",
            "q",
            "--section",
            "Verbose",
            &flags_url,
        ],
        &[
            "--json", "fetch", "--find", "q", "--offset", "10", &flags_url,
        ],
        &["--json", "fetch", "--find", "q", "--raw", &flags_url],
        &["--json", "fetch", "--find", "q", "--stage", &flags_url],
        &[
            "--json",
            "fetch",
            "--find",
            "q",
            "--metadata-only",
            &flags_url,
        ],
        &[
            "--json", "fetch", "--find", "q", "--format", "html", &flags_url,
        ],
    ];
    for args in conflict_cases {
        let out = run(args).output().await.unwrap();
        assert_eq!(
            out.status.code(),
            Some(6),
            "expected exit 6 for {args:?}, got {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    server.abort();
}

#[tokio::test]
async fn wave2_cli_proxy_env_custody_guards_and_ambient_default_ignored() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let body = "<html><head><title>Direct OK</title></head><body><main><h1>Direct OK</h1><p>Reached origin directly.</p></main></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let state = TempStateDir::new();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");
    let target = format!("http://127.0.0.1:{port}/ok");
    let base_cmd = || {
        let mut cmd = Command::new(pleb_bin);
        cmd.env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .env_remove("PLEB_CDP_URL");
        crate::common::scrub_proxy_env_tokio(&mut cmd);
        cmd.arg("--state-dir").arg(state.path());
        cmd
    };

    // 1. Ambient HTTP_PROXY / HTTPS_PROXY pointing to dead port MUST be ignored without `--proxy env` / `PLEB_PROXY=env`.
    let ambient = base_cmd()
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .args([
            "--json",
            "fetch",
            "--no-daemon",
            "--render",
            "cronet",
            &target,
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(
        ambient.status.code(),
        Some(0),
        "ambient HTTP_PROXY must be ignored by default: {}",
        String::from_utf8_lossy(&ambient.stderr)
    );
    assert!(String::from_utf8_lossy(&ambient.stdout).contains("Reached origin directly."));

    // 2. `--proxy env` + `--render cef` refuses when NO_PROXY is set OR when HTTP_PROXY != HTTPS_PROXY.
    let cef_no_proxy = base_cmd()
        .env("HTTP_PROXY", "http://127.0.0.1:8080")
        .env("HTTPS_PROXY", "http://127.0.0.1:8080")
        .env("NO_PROXY", "localhost")
        .args([
            "--json",
            "fetch",
            "--no-daemon",
            "--proxy",
            "env",
            "--render",
            "cef",
            &target,
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(cef_no_proxy.status.code(), Some(8));
    let cef_no_proxy_err: serde_json::Value = serde_json::from_slice(&cef_no_proxy.stderr).unwrap();
    assert_eq!(cef_no_proxy_err["kind"], "cef_unavailable");
    assert!(cef_no_proxy_err["error"]
        .as_str()
        .unwrap()
        .contains("NO_PROXY"));

    let cef_split = base_cmd()
        .env("HTTP_PROXY", "http://127.0.0.1:8080")
        .env("HTTPS_PROXY", "http://127.0.0.1:8443")
        .args([
            "--json",
            "fetch",
            "--no-daemon",
            "--proxy",
            "env",
            "--render",
            "cef",
            &target,
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(cef_split.status.code(), Some(8));
    let cef_split_err: serde_json::Value = serde_json::from_slice(&cef_split.stderr).unwrap();
    assert_eq!(cef_split_err["kind"], "cef_unavailable");
    assert!(cef_split_err["error"]
        .as_str()
        .unwrap()
        .contains("HTTP_PROXY"));

    // 3. Fail-closed custody under PLEB_PROXY=env: mcp --public-only, evidence capture, --render cdp, and status --json.
    let mcp_pub = base_cmd()
        .env("PLEB_PROXY", "env")
        .args(["--json", "mcp", "--public-only"])
        .output()
        .await
        .unwrap();
    assert_eq!(mcp_pub.status.code(), Some(6));

    let ev_cap = base_cmd()
        .env("PLEB_PROXY", "env")
        .args(["--json", "evidence", "capture", "demo", &target])
        .output()
        .await
        .unwrap();
    assert_eq!(ev_cap.status.code(), Some(6));

    let cdp_blocked = base_cmd()
        .env("PLEB_PROXY", "env")
        .args([
            "--json",
            "fetch",
            "--no-daemon",
            "--render",
            "cdp",
            "--cdp-url",
            "ws://127.0.0.1:9222/devtools/browser/test",
            &target,
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(cdp_blocked.status.code(), Some(8));
    let cdp_err: serde_json::Value = serde_json::from_slice(&cdp_blocked.stderr).unwrap();
    assert_eq!(cdp_err["kind"], "cdp_unavailable");

    let status_out = base_cmd()
        .env("PLEB_PROXY", "env")
        .env("PLEB_CDP_URL", "ws://127.0.0.1:9222/devtools/browser/test")
        .args(["--json", "status"])
        .output()
        .await
        .unwrap();
    assert_eq!(status_out.status.code(), Some(0));
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["cdp_renderer"]["proxy_blocked"], true);

    server.abort();
}
