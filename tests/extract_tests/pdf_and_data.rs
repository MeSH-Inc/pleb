use crate::common::{build_minimal_text_pdf, TempStateDir};

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::extract::pdf::{extract_pdf_supervised_with_timeout, PdfWorkerError, MAX_PDF_PAGES};
use pleb::extract::{ExtractOptions, ExtractionScope, OutputFormat};
use pleb::fetch::{
    fetch_document, fetch_raw, sanitize_authenticated_error, sha256_hex, ContentOutcome,
    FetchError, FetchOptions, UnsupportedContentReason,
};
use pleb::policy::RenderMode;

/// Build a minimal, spec-valid PDF 1.4 with a single page containing only an Image XObject (zero text).
fn build_image_only_pdf() -> Vec<u8> {
    let img_data = "ABC";
    let content = "q\n200 0 0 200 72 500 cm\n/Im0 Do\nQ\n";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /Im0 5 0 R >> >> /Contents 4 0 R >>".to_string(),
        format!(
            "<< /Length {} >>\nstream\n{}endstream",
            content.len(),
            content
        ),
        format!(
            "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>\nstream\n{}endstream",
            img_data.len(),
            img_data
        ),
    ];
    assemble_pdf(&objects, None)
}

/// Build a minimal PDF 1.4 carrying an `/Encrypt` dictionary in the trailer.
fn build_encrypted_pdf() -> Vec<u8> {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_string(),
        "<< /Filter /Standard /V 1 /R 2 /O <0000000000000000000000000000000000000000000000000000000000000000> /U <0000000000000000000000000000000000000000000000000000000000000000> /P -4 >>".to_string(),
    ];
    let _ = &mut objects;
    assemble_pdf(
        &objects,
        Some("/Encrypt 4 0 R /ID [<0123456789abcdef> <0123456789abcdef>]"),
    )
}

fn assemble_pdf(objects: &[String], extra_trailer: Option<&str>) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"%PDF-1.4\n");
    let mut offsets = Vec::with_capacity(objects.len());
    for (idx, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        let obj_num = idx + 1;
        out.extend_from_slice(format!("{obj_num} 0 obj\n{body}\nendobj\n").as_bytes());
    }
    let xref_offset = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for off in offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    let extra = extra_trailer.unwrap_or("");
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R {extra} >>\nstartxref\n{xref_offset}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

async fn spawn_fixture_server(
    routes: Vec<(&'static str, &'static str, Vec<u8>)>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let routes = std::sync::Arc::new(routes);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let routes = std::sync::Arc::clone(&routes);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let raw_path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let path = raw_path.split('?').next().unwrap_or(raw_path);
                if let Some((_, ct, body)) = routes.iter().find(|(p, _, _)| *p == path) {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(hdr.as_bytes()).await;
                    let _ = socket.write_all(body).await;
                } else {
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                }
            });
        }
    });
    (format!("http://{addr}"), handle)
}

fn test_ctx(dir: &TempStateDir) -> RuntimeContext {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    RuntimeContext::new(RuntimeConfig {
        state_dir: dir.path().to_path_buf(),
        use_daemon: false,
        pdf_worker_executable: Some(PathBuf::from(env!("CARGO_BIN_EXE_pleb"))),
        ..Default::default()
    })
    .unwrap()
}

#[tokio::test]
async fn online_pdf_fetch_extracts_multipage_markdown_supports_section_and_octet_stream_pdf() {
    let pdf_bytes = build_minimal_text_pdf(&[
        "Executive Summary on Page One",
        "Architecture Appendix on Page Two",
    ]);
    let expected_sha = sha256_hex(&pdf_bytes);
    let (base, server) = spawn_fixture_server(vec![
        ("/report.pdf", "application/pdf", pdf_bytes.clone()),
        (
            "/download/doc.pdf",
            "application/octet-stream",
            pdf_bytes.clone(),
        ),
    ])
    .await;

    let dir = TempStateDir::new();
    let ctx = test_ctx(&dir);
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        ..Default::default()
    };

    let out = fetch_document(&ctx, &format!("{base}/report.pdf"), &opts)
        .await
        .expect("valid PDF should extract cleanly");
    assert_eq!(out.content_outcome, ContentOutcome::Complete);
    assert_eq!(out.acquired_sha256, expected_sha);
    assert!(out.content.contains("## Page 1"));
    assert!(out.content.contains("Executive Summary on Page One"));
    assert!(out.content.contains("## Page 2"));
    assert!(out.content.contains("Architecture Appendix on Page Two"));

    let sec_opts = FetchOptions {
        render: RenderMode::Cronet,
        extract: ExtractOptions {
            sections: vec!["Page 2".to_string()],
            ..Default::default()
        },
        ..Default::default()
    };
    let sec_out = fetch_document(&ctx, &format!("{base}/report.pdf"), &sec_opts)
        .await
        .expect("--section Page 2 should succeed");
    assert!(sec_out.content.contains("## Page 2"));
    assert!(sec_out
        .content
        .contains("Architecture Appendix on Page Two"));
    assert!(!sec_out.content.contains("Executive Summary on Page One"));

    let octet_out = fetch_document(&ctx, &format!("{base}/download/doc.pdf"), &opts)
        .await
        .expect("octet-stream .pdf with valid magic should extract");
    assert_eq!(octet_out.content_outcome, ContentOutcome::Complete);
    assert!(octet_out.content.contains("Executive Summary on Page One"));

    server.abort();
}

#[tokio::test]
async fn image_only_pdf_classifies_honestly_online_and_offline() {
    let scan_pdf = build_image_only_pdf();
    let (base, server) =
        spawn_fixture_server(vec![("/scan.pdf", "application/pdf", scan_pdf.clone())]).await;

    let dir = TempStateDir::new();
    let ctx = test_ctx(&dir);
    let out = fetch_document(
        &ctx,
        &format!("{base}/scan.pdf"),
        &FetchOptions {
            render: RenderMode::Cronet,
            ..Default::default()
        },
    )
    .await
    .expect("image-only PDF should classify rather than crash");
    assert_eq!(out.content_outcome, ContentOutcome::ImageOnlyDocument);
    assert!(
        out.warning.as_deref().unwrap_or("").contains("image-only"),
        "expected image-only warning, got: {:?}",
        out.warning
    );

    let pdf_file = dir.path().join("scan.pdf");
    let download = tokio::process::Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_HOME", dir.path())
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args([
            "fetch",
            "--no-daemon",
            "--raw",
            "--json",
            "--expect-content-type",
            "application/pdf",
            "-o",
        ])
        .arg(&pdf_file)
        .arg(format!("{base}/scan.pdf"))
        .output()
        .await
        .unwrap();
    assert!(download.status.success(), "{download:?}");
    let receipt: serde_json::Value = serde_json::from_slice(&download.stdout).unwrap();
    assert_eq!(receipt["acquired_sha256"], sha256_hex(&scan_pdf));
    server.abort();
    let cli_out = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_HOME", dir.path())
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args([
            "--json",
            "extract",
            pdf_file.to_str().unwrap(),
            "--expect-sha256",
            receipt["acquired_sha256"].as_str().unwrap(),
            "--find",
            "Pine",
            "--url",
            "https://docs.example.com/scan.pdf",
        ])
        .output()
        .unwrap();
    assert_eq!(cli_out.status.code(), Some(0));
    let parsed: serde_json::Value = serde_json::from_slice(&cli_out.stdout).unwrap();
    assert_eq!(parsed["content_outcome"], "image_only_document");
    assert_eq!(parsed["acquired_sha256"], sha256_hex(&scan_pdf));
    assert!(parsed["warning"]
        .as_str()
        .unwrap_or("")
        .contains("image-only"));
    assert_eq!(parsed["find_result"]["certified_absent"], false);
}

/// Written by macOS Quartz (AES-128, revision 4) with an owner password. Any reader opens the
/// first without a password; the second also has a user password.
#[tokio::test]
async fn pdf_encrypted_only_against_editing_is_read_and_one_with_a_user_password_is_refused() {
    let (base, server) = spawn_fixture_server(vec![
        (
            "/datasheet.pdf",
            "application/pdf",
            include_bytes!("../fixtures/encrypted_empty_user_password.pdf").to_vec(),
        ),
        (
            "/private.pdf",
            "application/pdf",
            include_bytes!("../fixtures/encrypted_user_password.pdf").to_vec(),
        ),
    ])
    .await;
    let dir = TempStateDir::new();
    let ctx = test_ctx(&dir);
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        ..Default::default()
    };

    let datasheet = fetch_document(&ctx, &format!("{base}/datasheet.pdf"), &opts)
        .await
        .unwrap();
    assert!(
        datasheet
            .content
            .contains("The coil draws 185 milliamps at 12 volts."),
        "{}",
        datasheet.content
    );

    let private = fetch_document(&ctx, &format!("{base}/private.pdf"), &opts)
        .await
        .expect_err("a PDF with a user password must be refused");
    assert_eq!(private.exit_code(), 5);
    assert!(matches!(
        private,
        FetchError::UnsupportedContentType {
            reason: UnsupportedContentReason::EncryptedPdf,
            ..
        }
    ));
    server.abort();
}

#[tokio::test]
async fn encrypted_and_corrupt_pdfs_fail_exit_5_and_sanitize_authenticated_errors() {
    let enc_pdf = build_encrypted_pdf();
    let corrupt_pdf = b"%PDF-1.7\nnot a real pdf body\n".to_vec();
    let (base, server) = spawn_fixture_server(vec![
        ("/secret.pdf", "application/pdf", enc_pdf),
        ("/broken.pdf", "application/pdf", corrupt_pdf),
    ])
    .await;

    let dir = TempStateDir::new();
    let ctx = test_ctx(&dir);
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        ..Default::default()
    };

    let enc_err = fetch_document(&ctx, &format!("{base}/secret.pdf?token=leak"), &opts)
        .await
        .expect_err("encrypted PDF must be rejected");
    assert_eq!(enc_err.exit_code(), 5);
    assert!(matches!(
        enc_err,
        FetchError::UnsupportedContentType {
            reason: UnsupportedContentReason::EncryptedPdf,
            ..
        }
    ));

    let sanitized = sanitize_authenticated_error(enc_err);
    assert_eq!(sanitized.exit_code(), 5);
    let msg = sanitized.to_string();
    assert!(!msg.contains("token=leak"));
    assert!(!msg.contains("secret.pdf"));
    assert!(msg.contains("encrypted PDF"));

    let bad_err = fetch_document(&ctx, &format!("{base}/broken.pdf"), &opts)
        .await
        .expect_err("corrupt PDF must be rejected");
    assert_eq!(bad_err.exit_code(), 5);
    assert!(matches!(
        bad_err,
        FetchError::UnsupportedContentType {
            reason: UnsupportedContentReason::PdfParseError,
            ..
        }
    ));

    server.abort();
}

#[tokio::test]
async fn disguised_html_served_as_application_pdf_routes_to_html() {
    let html_bytes = b"<!doctype html><html><head><title>Portal Notice</title></head><body><main><h1>Sign in required</h1><p>Please sign in to download the report.</p></main></body></html>".to_vec();
    let (base, server) =
        spawn_fixture_server(vec![("/report.pdf", "application/pdf", html_bytes)]).await;

    let dir = TempStateDir::new();
    let ctx = test_ctx(&dir);
    let out = fetch_document(
        &ctx,
        &format!("{base}/report.pdf"),
        &FetchOptions {
            render: RenderMode::Cronet,
            ..Default::default()
        },
    )
    .await
    .expect("HTML mislabeled as application/pdf should route to HTML extractor");
    assert_eq!(out.content_outcome, ContentOutcome::Complete);
    assert!(out.content.contains("Sign in required"));
    assert!(out
        .content
        .contains("Please sign in to download the report."));

    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn pdf_worker_timeout_kills_reaps_child_and_releases_semaphore_slot() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempStateDir::new();
    let sleeper = dir.path().join("fake-slow-pdf-worker.sh");
    std::fs::write(&sleeper, "#!/bin/sh\nsleep 30\n").unwrap();
    std::fs::set_permissions(&sleeper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let pdf_bytes = build_minimal_text_pdf(&["Fast follow-up"]);
    let start = Instant::now();
    let err = extract_pdf_supervised_with_timeout(
        &pdf_bytes,
        &ExtractOptions::default(),
        Some(&sleeper),
        Duration::from_millis(120),
    )
    .await
    .expect_err("sleeping worker must time out");
    assert_eq!(err, PdfWorkerError::Timeout);
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "timeout must kill and reap promptly"
    );

    // Concurrency slot must be released cleanly for subsequent real worker calls.
    let ok = extract_pdf_supervised_with_timeout(
        &pdf_bytes,
        &ExtractOptions::default(),
        Some(std::path::Path::new(env!("CARGO_BIN_EXE_pleb"))),
        Duration::from_secs(10),
    )
    .await
    .expect("real worker should succeed immediately after timeout cleanup");
    assert!(ok.document.content.contains("Fast follow-up"));
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn pdf_worker_rss_watchdog_kills_runaway_child_and_releases_semaphore_slot() {
    use pleb::extract::pdf::extract_pdf_supervised_with_limits;
    use std::os::unix::fs::PermissionsExt;

    let dir = TempStateDir::new();
    let balloon = dir.path().join("fake-rss-balloon-worker.py");
    std::fs::write(
        &balloon,
        "#!/usr/bin/env python3\nimport time\nbuf = bytearray(32 * 1024 * 1024)\nfor i in range(0, len(buf), 4096):\n    buf[i] = 1\ntime.sleep(30)\n",
    )
    .unwrap();
    std::fs::set_permissions(&balloon, std::fs::Permissions::from_mode(0o755)).unwrap();

    let pdf_bytes = build_minimal_text_pdf(&["Post-watchdog follow-up"]);
    let start = Instant::now();
    let err = extract_pdf_supervised_with_limits(
        &pdf_bytes,
        &ExtractOptions::default(),
        Some(&balloon),
        Duration::from_secs(15),
        8 * 1024 * 1024, // 8 MiB watchdog ceiling
    )
    .await
    .expect_err("runaway 32 MiB child must be terminated by parent RSS watchdog");
    assert_eq!(err, PdfWorkerError::WorkerFailed);
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "RSS watchdog must kill and reap promptly, took {:?}",
        start.elapsed()
    );

    // Concurrency slot must be released cleanly after watchdog kill + reap.
    let ok = extract_pdf_supervised_with_timeout(
        &pdf_bytes,
        &ExtractOptions::default(),
        Some(std::path::Path::new(env!("CARGO_BIN_EXE_pleb"))),
        Duration::from_secs(10),
    )
    .await
    .expect("real worker should succeed immediately after RSS watchdog kill");
    assert!(ok.document.content.contains("Post-watchdog follow-up"));
}

#[tokio::test]
async fn structured_data_online_offline_and_raw_passthrough() {
    let raw_json = br#"{"status":"ok","items":[{"id":1,"name":"alpha"},{"id":2,"name":"beta"}]}"#;
    let raw_csv = b"service,latency_ms\napi,42\nworker,18\n";
    let raw_ndjson = b"{\"event\":\"deploy\",\"ok\":true}\n{\"event\":\"verify\",\"ok\":true}\n";
    let (base, server) = spawn_fixture_server(vec![
        ("/api/items.json", "application/json", raw_json.to_vec()),
        ("/api/metrics.csv", "text/csv", raw_csv.to_vec()),
        (
            "/api/events.ndjson",
            "application/x-ndjson",
            raw_ndjson.to_vec(),
        ),
    ])
    .await;

    let dir = TempStateDir::new();
    let ctx = test_ctx(&dir);
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        ..Default::default()
    };

    let json_out = fetch_document(&ctx, &format!("{base}/api/items.json"), &opts)
        .await
        .unwrap();
    assert!(json_out.content.contains("## Summary"));
    assert!(json_out.content.contains("| id | name |"));
    assert!(json_out.content.contains("| 1 | alpha |"));

    // A raw fetch still preserves the exact unmodified JSON bytes.
    let raw_out = fetch_raw(&ctx, &format!("{base}/api/items.json"), false)
        .await
        .unwrap();
    assert_eq!(raw_out.bytes, raw_json);

    let csv_out = fetch_document(&ctx, &format!("{base}/api/metrics.csv"), &opts)
        .await
        .unwrap();
    assert!(csv_out.content.contains("- Format: CSV"));
    assert!(csv_out.content.contains("| service | latency_ms |"));
    assert!(csv_out.content.contains("| api | 42 |"));

    let ndjson_out = fetch_document(&ctx, &format!("{base}/api/events.ndjson"), &opts)
        .await
        .unwrap();
    assert!(ndjson_out.content.contains("- Format: NDJSON"));
    assert!(ndjson_out.content.contains("| event | ok |"));

    // Offline `pleb extract` infers CSV from file extension without --content-type.
    let csv_path = dir.path().join("metrics.csv");
    std::fs::write(&csv_path, raw_csv).unwrap();
    let cli_out = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_HOME", dir.path())
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args([
            "extract",
            csv_path.to_str().unwrap(),
            "--url",
            "https://data.example.com/metrics.csv",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(cli_out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&cli_out.stdout);
    assert!(stdout.contains("- Format: CSV"));
    assert!(stdout.contains("| worker | 18 |"));

    // ExtractionScope::Full on JSON produces fenced pretty JSON.
    let full_opts = FetchOptions {
        render: RenderMode::Cronet,
        extract: ExtractOptions {
            scope: ExtractionScope::Full,
            format: OutputFormat::Markdown,
            ..Default::default()
        },
        ..Default::default()
    };
    let full_out = fetch_document(&ctx, &format!("{base}/api/items.json"), &full_opts)
        .await
        .unwrap();
    assert!(full_out.content.starts_with("```json\n"));
    assert!(full_out.content.contains("\"status\": \"ok\""));

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hardening_data_truncation_mime_precedence_auth_warning_and_pdf_cancel() {
    // 1. Structural truncation: 201-item JSON array reports truncated == true.
    let items_201: Vec<serde_json::Value> = (0..201)
        .map(|i| serde_json::json!({"id": i, "name": format!("row_{i}")}))
        .collect();
    let json_201 = serde_json::to_string(&items_201).unwrap();
    let doc_201 = pleb::extract::data::extract_structured_data(
        &json_201,
        pleb::extract::data::DataFormat::Json,
        &ExtractOptions::default(),
    );
    assert!(
        doc_201.truncated,
        "201-item JSON array capped at 200 rows must report truncated=true"
    );

    // 2. Declared CSV headed "WEBVTT" stays CSV (does not get hijacked by transcript sniffing).
    let webvtt_csv = "WEBVTT\nalpha\nbeta\n";
    let csv_doc = pleb::extract::extract_document(
        webvtt_csv,
        &url::Url::parse("https://data.example.com/captions.csv").unwrap(),
        Some("text/csv"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(
        csv_doc.content.contains("- Format: CSV") && csv_doc.content.contains("alpha"),
        "declared text/csv starting with WEBVTT must remain CSV, got:\n{}",
        csv_doc.content
    );

    // 3. Plain text declared application/x-pdf fails offline extract with exit 5.
    let cli_xpdf_state = TempStateDir::new();
    let cli_xpdf = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_HOME", cli_xpdf_state.path())
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args([
            "--json",
            "extract",
            "-",
            "--url",
            "https://example.com/fake",
            "--content-type",
            "application/x-pdf",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let mut child = cli_xpdf;
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"plain text masquerading as x-pdf")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(5));
        let err_json: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err_json["kind"], "unsupported_content_type");
    }

    // 4. Authenticated JSON fetch with missing --section must NEVER leak document key headings in warning.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let secret_json =
        br#"{"SECRET_AUDIT_KEY_999":{"nested":"confidential"},"PUBLIC_SECTION":{"ok":true}}"#
            .to_vec();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let body = secret_json.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            });
        }
    });

    let dir = TempStateDir::new();
    let jar_json = r#"{"cookies":[{"name":"sid","value":"secret","domain":"localhost","path":"/","expires":-1,"httpOnly":true,"secure":false,"sameSite":"Lax"}],"origins":[]}"#;
    let pin = pleb::auth::storage_state::CookieDomainPin::parse("localhost").unwrap();
    let jar = pleb::auth::storage_state::PinnedCookieJar::from_json_bytes(jar_json.as_bytes(), pin)
        .unwrap();
    let auth_ctx = pleb::context::AuthenticatedContext::new(
        RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: false,
            ..Default::default()
        },
        jar,
        None,
    );
    let auth_out = fetch_document(
        &auth_ctx,
        &format!("http://localhost:{}/secret.json", addr.port()),
        &FetchOptions {
            render: RenderMode::Cronet,
            extract: ExtractOptions {
                sections: vec!["NonExistentSection".to_string()],
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let warn = auth_out.warning.as_deref().unwrap_or("");
    assert!(
        !warn.contains("SECRET_AUDIT_KEY_999"),
        "authenticated --section miss warning must never leak JSON keys: {warn}"
    );
    assert!(
        warn.contains("requested section was not found"),
        "expected allowlisted section warning, got: {warn}"
    );
    let full_serialized = serde_json::to_string(&auth_out).unwrap();
    assert!(
        !full_serialized.contains("SECRET_AUDIT_KEY_999"),
        "authenticated --section miss must never leak JSON keys in content or serialized output: {full_serialized}"
    );
    server.abort();

    // 4a. Authenticated PDF --section miss must also redact both content and warning.
    let pdf_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pdf_addr = pdf_listener.local_addr().unwrap();
    let auth_pdf_bytes = build_minimal_text_pdf(&["CONFIDENTIAL_PDF_PAGE_TEXT"]);
    let pdf_server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = pdf_listener.accept().await else {
                break;
            };
            let body = auth_pdf_bytes.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            });
        }
    });
    let pdf_auth_ctx = pleb::context::AuthenticatedContext::new(
        RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: false,
            pdf_worker_executable: Some(PathBuf::from(env!("CARGO_BIN_EXE_pleb"))),
            ..Default::default()
        },
        pleb::auth::storage_state::PinnedCookieJar::from_json_bytes(
            jar_json.as_bytes(),
            pleb::auth::storage_state::CookieDomainPin::parse("localhost").unwrap(),
        )
        .unwrap(),
        None,
    );
    let pdf_auth_out = fetch_document(
        &pdf_auth_ctx,
        &format!("http://localhost:{}/secret.pdf", pdf_addr.port()),
        &FetchOptions {
            render: RenderMode::Cronet,
            extract: ExtractOptions {
                sections: vec!["MissingPdfSection".to_string()],
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let pdf_serialized = serde_json::to_string(&pdf_auth_out).unwrap();
    assert!(
        !pdf_serialized.contains("Page 1") && !pdf_serialized.contains("Available sections"),
        "authenticated PDF --section miss must redact heading list in both content and warning: {pdf_serialized}"
    );
    pdf_server.abort();

    // 4b. Offline application/json JSON Feed must preserve feed precedence (not generic JSON table),
    // and oversized cells / depth-capped arrays must set truncated = true.
    let jfeed = br#"{"version":"https://jsonfeed.org/version/1.1","title":"Engineering Feed","items":[{"id":"1","title":"Post One","content_text":"Hello feed"}]}"#;
    let jfeed_doc = pleb::extract::extract_document_bytes(
        jfeed,
        &url::Url::parse("https://example.com/feed.json").unwrap(),
        Some("application/json"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(
        jfeed_doc.content.contains("Engineering Feed") && jfeed_doc.content.contains("Post One"),
        "expected JSON Feed projection, got: {}",
        jfeed_doc.content
    );
    assert!(
        !jfeed_doc.content.contains("- Format: JSON"),
        "JSON Feed must not bypass feed precedence into generic JSON table: {}",
        jfeed_doc.content
    );
    let long_cell_json = format!(r#"{{"note":"{}"}}"#, "X".repeat(800));
    let cell_doc = pleb::extract::extract_document_bytes(
        long_cell_json.as_bytes(),
        &url::Url::parse("https://example.com/cell.json").unwrap(),
        Some("application/json"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(
        cell_doc.truncated,
        "oversized cell ellipsis must report truncated=true"
    );
    let mut deep_arr_json = String::new();
    for _ in 0..17 {
        deep_arr_json.push_str(r#"{"n":"#);
    }
    deep_arr_json.push_str("[1,2,3,4,5,6,7,8,9,10]");
    for _ in 0..17 {
        deep_arr_json.push('}');
    }
    let deep_doc = pleb::extract::extract_document_bytes(
        deep_arr_json.as_bytes(),
        &url::Url::parse("https://example.com/deep.json").unwrap(),
        Some("application/json"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(
        deep_doc.content.contains("max nesting depth reached") && deep_doc.truncated,
        "max-nesting-depth array summary must report truncated=true; got truncated={}, content={}",
        deep_doc.truncated,
        deep_doc.content
    );

    // 4c. text/plain served at a .csv/.tsv URL projects into structured Markdown tables,
    // while text/plain at a .txt URL remains plain-text passthrough (inverse guard).
    let raw_csv = b"sepal_length,sepal_width,species\n5.1,3.5,setosa\n4.9,3.0,versicolor\n";
    let csv_plain_doc = pleb::extract::extract_document_bytes(
        raw_csv,
        &url::Url::parse("https://raw.githubusercontent.com/org/repo/main/iris.csv").unwrap(),
        Some("text/plain; charset=utf-8"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(
        csv_plain_doc
            .content
            .contains("| sepal_length | sepal_width | species |"),
        "text/plain .csv URL must project into Markdown table: {}",
        csv_plain_doc.content
    );
    let txt_plain_doc = pleb::extract::extract_document_bytes(
        raw_csv,
        &url::Url::parse("https://raw.githubusercontent.com/org/repo/main/notes.txt").unwrap(),
        Some("text/plain; charset=utf-8"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(
        !txt_plain_doc.content.contains("## Summary")
            && txt_plain_doc
                .content
                .contains("sepal_length,sepal_width,species"),
        "text/plain .txt URL must stay raw passthrough: {}",
        txt_plain_doc.content
    );

    // 5. Dropping a slow PDF worker future cancels, kills/reaps the child, and still lets subsequent PDFs run.
    let pdf = build_minimal_text_pdf(&["Cancel Recovery OK"]);
    let exe = std::path::Path::new(env!("CARGO_BIN_EXE_pleb"));
    let extract_opts = ExtractOptions::default();
    let cancelled_fut = pleb::extract::pdf::extract_pdf_supervised_with_timeout(
        &pdf,
        &extract_opts,
        Some(exe),
        Duration::from_secs(10),
    );
    tokio::select! {
        _ = cancelled_fut => {}
        _ = tokio::time::sleep(Duration::from_millis(1)) => {}
    }
    // Subsequent 2 concurrent PDF extractions must succeed cleanly (no leaked semaphore permits).
    let (r1, r2) = tokio::join!(
        pleb::extract::pdf::extract_pdf_supervised(&pdf, &extract_opts, Some(exe)),
        pleb::extract::pdf::extract_pdf_supervised(&pdf, &extract_opts, Some(exe)),
    );
    assert!(r1.unwrap().document.content.contains("Cancel Recovery OK"));
    assert!(r2.unwrap().document.content.contains("Cancel Recovery OK"));
}

#[test]
fn offline_nested_pdf_section_retains_only_its_page_label_and_body() {
    let state = TempStateDir::new();
    let stream = "BT /F1 10 Tf 60 720 Td (Unrelated introductory prose.) Tj 0 -40 Td /F1 16 Tf (2.2 Types) Tj 0 -32 Td /F1 10 Tf (A set of 10) Tj /F1 7 Tf 4 Ts (10) Tj 0 Ts /F1 10 Tf ( records.) Tj 0 -12 Td (Many ter-) Tj 0 -12 Td (abytes of data.) Tj ET\n";
    let pdf = assemble_pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".into(),
        format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into()
    ], None);
    let input = state.path().join("nested.pdf");
    std::fs::write(&input, pdf).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_HOME", state.path())
        .env("PLEB_NO_HOME_CEF", "1")
        .args(["extract", "--section", "2.2 Types"])
        .arg(input)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    let md = String::from_utf8(output.stdout).unwrap();
    assert!(md.starts_with("## Page 1\n\n### 2.2 Types"), "{md}");
    assert!(
        md.contains("10^10 records.") && md.contains("Many terabytes of data."),
        "{md}"
    );
    assert!(!md.contains("Unrelated"), "{md}");
}

fn extract_long_pdf(pages: &[String], args: &[&str]) -> serde_json::Value {
    let state = TempStateDir::new();
    let pages: Vec<&str> = pages.iter().map(String::as_str).collect();
    let input = state.path().join("long.pdf");
    std::fs::write(&input, build_minimal_text_pdf(&pages)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_HOME", state.path())
        .env("PLEB_NO_HOME_CEF", "1")
        .args(["extract", "--json"])
        .args(args)
        .arg(&input)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

/// Long official reports often answer a question well past page 200.
#[test]
fn offline_pdf_answers_from_pages_past_two_hundred() {
    let pages: Vec<String> = (1..=260)
        .map(|n| match n {
            251 => "Hamburg reported 72 gas disconnections.".to_owned(),
            _ => format!("Routine figures for sheet {n}."),
        })
        .collect();

    let page = extract_long_pdf(&pages, &["--section", "Page 251"]);
    let content = page["content"].as_str().unwrap();
    assert!(content.contains("Hamburg reported 72"), "{content}");
    assert!(!content.contains("Routine figures"), "{content}");

    // The whole document was read, so a missing phrase is certainly absent.
    let absent = extract_long_pdf(&pages, &["--find", "Bremen reported"]);
    assert_eq!(absent["find_result"]["certified_absent"], true, "{absent}");
}

#[test]
fn offline_pdf_past_the_page_limit_says_how_much_was_read() {
    let last = MAX_PDF_PAGES + 1;
    let pages: Vec<String> = (1..=last).map(|n| format!("Sheet {n}.")).collect();
    let doc = extract_long_pdf(&pages, &["--find", &format!("Sheet {last}.")]);
    let warning = doc["warning"].as_str().unwrap();
    assert!(
        warning.contains(&format!(
            "PDF has {last} pages; only the first {MAX_PDF_PAGES} were read"
        )),
        "{warning}"
    );
    assert_eq!(doc["find_result"]["certified_absent"], false, "{doc}");
}

#[test]
fn offline_pdf_ligatures_are_searchable_and_filename_titles_fall_back() {
    let state = TempStateDir::new();
    let stream = concat!(
        "BT /F1 20 Tf 60 740 Td (The Google File System) Tj ET\n",
        "BT /F1 10 Tf 60 690 Td (The system oZers a consistent interface for reading and writing files.) Tj ET\n"
    );
    let pdf = assemble_pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".into(),
        format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding << /Type /Encoding /Differences [90 /uniFB00] >> >>".into(),
        "<< /Title (paper.dvi) >>".into()
    ], Some("/Info 6 0 R"));
    let input = state.path().join("paper.pdf");
    std::fs::write(&input, pdf).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_HOME", state.path())
        .env("PLEB_NO_HOME_CEF", "1")
        .args(["extract", "--focus", "offers"])
        .arg(input)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    let cues = String::from_utf8(output.stderr).unwrap();
    assert!(
        text.contains("system offers a consistent interface"),
        "{text}"
    );
    assert!(
        cues.contains("Title: The Google File System") && !cues.contains("Warning:"),
        "{cues}"
    );
}

#[test]
fn offline_spanning_code_fence_preserves_literal_page_and_section() {
    let state = TempStateDir::new();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [4 0 R 6 0 R 8 0 R] /Count 3 >>".into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
    ];
    for (i, body) in [
        "Opening\n```rust",
        "custom-\nword\niter-\nator",
        "```\ncustomword iterator",
    ]
    .iter()
    .enumerate()
    {
        let stream = format!(
            "BT /F1 10 Tf 60 700 Td ({}) Tj ET\n",
            body.replace('\n', ") Tj 0 -12 Td (")
        );
        objects.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",5+2*i));
        objects.push(format!(
            "<< /Length {} >>\nstream\n{stream}endstream",
            stream.len()
        ));
    }
    let input = state.path().join("fenced.raw");
    std::fs::write(&input, assemble_pdf(&objects, None)).unwrap();
    for section in [false, true] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_pleb"));
        command
            .env("PLEB_HOME", state.path())
            .env("PLEB_NO_HOME_CEF", "1")
            .args(["extract", "--content-type", "application/pdf"]);
        if section {
            command.args(["--section", "Page 2"]);
        }
        let output = command.arg(&input).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let md = String::from_utf8(output.stdout).unwrap();
        assert!(
            md.contains("## Page 2\n\n```rust\ncustom-\nword\niter-\nator\n```"),
            "{md}"
        );
        for other in ["## Page 1", "## Page 3", "customword iterator"] {
            assert_eq!(md.contains(other), !section, "{md}");
        }
    }
}

#[test]
fn wave1_pdf_outline_and_structured_data_strip_esc_osc_c1_without_residue() {
    use pleb::extract::extract_document_bytes;
    use url::Url;

    let encode_pdf_utf16be_hex = |text: &str| -> String {
        let mut hex = String::from("FEFF");
        for unit in text.encode_utf16() {
            hex.push_str(&format!("{unit:04X}"));
        }
        hex
    };

    // 1. Supervised PDF extraction with ESC CSI, OSC 52, C1 CSI, C1 OSC, and literal `[31m` in /Outlines title.
    let state = TempStateDir::new();
    let stream = "BT /F1 12 Tf 72 720 Td (Body prose on page one.) Tj ET\n";
    let outline_title_hex = encode_pdf_utf16be_hex(
        "\x1b[31mChapter 1\x1b[0m \x1b]52;c;ZGF0YQ==\x07\u{009B}32mOverview\u{009B}0m \u{009D}0;spoof\u{009C}Literal [31m",
    );
    let pdf = assemble_pdf(
        &[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 6 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            "<< /Type /Outlines /First 7 0 R /Last 7 0 R >>".into(),
            format!("<< /Title <{outline_title_hex}> /Parent 6 0 R /Dest [3 0 R /Fit] >>"),
        ],
        None,
    );
    let input = state.path().join("outline-esc.pdf");
    std::fs::write(&input, pdf).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_HOME", state.path())
        .env("PLEB_NO_HOME_CEF", "1")
        .args(["extract"])
        .arg(&input)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let md = String::from_utf8(output.stdout).unwrap();
    assert!(
        md.contains("Chapter 1 Overview Literal [31m"),
        "expected sanitized PDF outline preserving literal [31m: {md}"
    );
    for forbidden in [
        "\x1b",
        "\x07",
        "\u{009B}",
        "\u{009D}",
        "\u{009C}",
        "52;c;ZGF0YQ==",
        "spoof",
        "32mOverview",
        "[31mChapter",
    ] {
        assert!(
            !md.contains(forbidden),
            "PDF outline leaked {forbidden:?}: {md}"
        );
    }

    // 2. CSV, JSON, and NDJSON strip ESC/OSC/C1 in both Markdown and Text while preserving literal `[31m`.
    let payloads: &[(&str, &str, &str)] = &[
        (
            "https://data.example.com/items.csv",
            "text/csv",
            "name,note\n\x1b[31mAlpha\x1b[0m,\x1b]52;c;ZGF0YQ==\x07ok literal [31m\n\u{009B}32mBeta\u{009B}0m,\u{009D}0;spoof\u{009C}clean\n",
        ),
        (
            "https://data.example.com/items.json",
            "application/json",
            "{\"name\":\"\\u001b[31mAlpha\\u001b[0m\",\"note\":\"\\u001b]52;c;ZGF0YQ==\\u0007ok literal [31m\",\"extra\":\"\\u009b32mBeta\\u009b0m \\u009d0;spoof\\u009cclean\"}",
        ),
        (
            "https://data.example.com/items.ndjson",
            "application/x-ndjson",
            "{\"name\":\"\\u001b[31mAlpha\\u001b[0m\",\"note\":\"\\u001b]52;c;ZGF0YQ==\\u0007ok literal [31m\"}\n{\"name\":\"\\u009b32mBeta\\u009b0m\",\"note\":\"\\u009d0;spoof\\u009cclean\"}\n",
        ),
    ];
    for (url_str, mime, body) in payloads {
        let url = Url::parse(url_str).unwrap();
        for format in [OutputFormat::Markdown, OutputFormat::Text] {
            let doc = extract_document_bytes(
                body.as_bytes(),
                &url,
                Some(mime),
                &ExtractOptions {
                    format,
                    ..Default::default()
                },
            )
            .unwrap();
            for forbidden in [
                "\x1b",
                "\x07",
                "\u{009B}",
                "\u{009D}",
                "\u{009C}",
                "52;c;ZGF0YQ==",
                "spoof",
                "[31mAlpha",
                "32mBeta",
            ] {
                assert!(
                    !doc.content.contains(forbidden),
                    "{mime} {format:?} leaked {forbidden:?}: {:?}",
                    doc.content
                );
            }
            assert!(
                doc.content.contains("Alpha")
                    && doc.content.contains("ok literal [31m")
                    && doc.content.contains("Beta")
                    && doc.content.contains("clean"),
                "{mime} {format:?} missing expected text: {:?}",
                doc.content
            );
        }
    }
}

#[test]
fn wave2_additive_json_distillation_envelopes_hoisting_epochs_html_and_inverses() {
    use pleb::extract::extract_document_bytes;
    use url::Url;

    let json_url = Url::parse("https://api.example.org/v1/items.json").unwrap();

    // 1. Single-array envelope unwraps cleanly, hoists wide constant/empty fields,
    //    flattens 1-level nested objects, emits additive epoch timestamps, and lists omitted columns.
    let envelope = serde_json::json!({
        "has_more": true,
        "quota_remaining": 299,
        "items": [
            {
                "id": 101,
                "title": "Alpha",
                "priority": "p1",
                "score": 10,
                "region": "us",
                "status": "open",
                "kind": "issue",
                "created_at": 1700000000_i64,
                "updated_at": 1700000000000_i64,
                "closed_reason": null,
                "owner": {"login": "alice", "tier": "pro", "bio": "Very long narrative biography payload that should be scored lower than compact columns A."},
                "blob": "Very long unstructured payload text that should be omitted from narrow table rendering A."
            },
            {
                "id": 102,
                "title": "Beta",
                "priority": "p2",
                "score": 20,
                "region": "eu",
                "status": "open",
                "kind": "issue",
                "created_at": 1700086400_i64,
                "updated_at": 1700086400000_i64,
                "closed_reason": null,
                "owner": {"login": "bob", "tier": "pro", "bio": "Very long narrative biography payload that should be scored lower than compact columns B."},
                "blob": "Very long unstructured payload text that should be omitted from narrow table rendering B."
            },
            {
                "id": 103,
                "title": "Gamma",
                "priority": "p3",
                "score": 30,
                "region": "ap",
                "status": "open",
                "kind": "issue",
                "created_at": 1700172800_i64,
                "updated_at": 1700172800000_i64,
                "closed_reason": null,
                "owner": {"login": "carol", "tier": "pro", "bio": "Very long narrative biography payload that should be scored lower than compact columns C."},
                "blob": "Very long unstructured payload text that should be omitted from narrow table rendering C."
            }
        ]
    });
    let doc = extract_document_bytes(
        envelope.to_string().as_bytes(),
        &json_url,
        Some("application/json"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(doc.content.contains("Shared fields"), "{}", doc.content);
    assert!(
        doc.content.contains("- **status**: open"),
        "{}",
        doc.content
    );
    assert!(
        doc.content.contains("- **owner.tier**: pro"),
        "{}",
        doc.content
    );
    assert!(doc.content.contains("closed_reason"), "{}", doc.content);
    assert!(
        doc.content.contains("1700000000 (2023-11-14 22:13:20 UTC)")
            && doc
                .content
                .contains("1700000000000 (2023-11-14 22:13:20 UTC)"),
        "expected additive epoch annotations: {}",
        doc.content
    );
    assert!(doc.content.contains("owner.login"), "{}", doc.content);
    assert!(
        doc.content.contains("_Omitted columns:") && doc.truncated,
        "{}",
        doc.content
    );

    // 2. Inverse: JSON:API `{data, included}` has two array siblings and MUST NOT be unwrapped.
    let jsonapi = serde_json::json!({
        "data": [{"id": "1", "type": "articles"}, {"id": "2", "type": "articles"}],
        "included": [{"id": "9", "type": "people", "name": "Ada"}]
    });
    let jsonapi_doc = extract_document_bytes(
        jsonapi.to_string().as_bytes(),
        &json_url,
        Some("application/vnd.api+json"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(
        jsonapi_doc.content.contains("## data") && jsonapi_doc.content.contains("## included"),
        "JSON:API {{data, included}} must preserve both sibling arrays: {}",
        jsonapi_doc.content
    );

    // 3. Inverse: focused Gentoo array preserves existing focus projection without constant hoisting.
    let mut gentoo_rows: Vec<serde_json::Value> = (0..30)
        .map(|i| {
            serde_json::json!({
                "id": i,
                "distro": "Ubuntu",
                "arch": "x86_64",
                "channel": "stable",
                "tier": "lts",
                "score": i
            })
        })
        .collect();
    gentoo_rows.push(serde_json::json!({
        "id": 31,
        "distro": "Gentoo",
        "arch": "x86_64",
        "channel": "stable",
        "tier": "lts",
        "score": 343
    }));
    let focused_gentoo = extract_document_bytes(
        serde_json::to_string(&gentoo_rows).unwrap().as_bytes(),
        &json_url,
        Some("application/json"),
        &ExtractOptions {
            focus: Some("Gentoo".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        focused_gentoo.content.contains("Gentoo")
            && !focused_gentoo.content.contains("Shared fields"),
        "focused JSON array must not hoist Shared fields: {}",
        focused_gentoo.content
    );

    // 4. Embedded HTML renders cleanly ONLY in vertical per-record layout (never inside GFM pipe tables),
    //    and non-HTML literal strings keep `<T>` / entities uncorrupted.
    let html_items = serde_json::json!({
        "items": [
            {"id": 1, "title": "Vec<String> &amp; Co", "body": "<p>Use <code>Arc&lt;T&gt;</code> &amp; <strong>Mutex</strong>.</p>"},
            {"id": 2, "title": "Plain title", "body": "<p>Second item paragraph.</p>"}
        ]
    });
    let html_doc = extract_document_bytes(
        html_items.to_string().as_bytes(),
        &json_url,
        Some("application/json"),
        &ExtractOptions::default(),
    )
    .unwrap();
    assert!(
        html_doc.content.contains("### Record 1"),
        "{}",
        html_doc.content
    );
    assert!(
        !html_doc.content.contains("| id | title | body |"),
        "{}",
        html_doc.content
    );
    assert!(
        html_doc.content.contains("`Arc<T>`") && html_doc.content.contains("**Mutex**"),
        "embedded HTML should render cleanly in per-record layout: {}",
        html_doc.content
    );
}

#[test]
fn native_pdf_search_leaves_inline_images_and_annotations_unresolved() {
    let state = TempStateDir::new();
    for (extra, tag, query, expect_matches, expect_complete) in [
        (" /Annots [6 0 R]", "", "Filed", 1u64, true),
        (" /Annots [7 0 R]", "", "Unmentioned", 0u64, false),
        (
            "",
            "BI /W 1 /H 1 /BPC 8 /CS /RGB ID abc EI\n",
            "Filed",
            0u64,
            false,
        ),
    ] {
        let stream = format!("BT /F1 12 Tf 72 720 Td (Some native text.) Tj ET\n{tag}");
        let data = assemble_pdf(&[
           "<< /Type /Catalog /Pages 2 0 R >>".into(),
           "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
           format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R{extra} >>"),
           format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
           "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
           "<< /Type /Annot /Subtype /FreeText /Rect [20 40 80 90] /Contents (Filed) >>".into(),
           "<< /Type /Annot /Subtype /Stamp /Rect [20 40 80 90] /Name /Approved >>".into(),
        ], None);
        let input = state.path().join("mixed.pdf");
        std::fs::write(&input, &data).unwrap();
        let result = Command::new(env!("CARGO_BIN_EXE_pleb"))
            .env("PLEB_HOME", state.path())
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .args(["extract", "--json", "--find", query])
            .args(["--expect-sha256", &sha256_hex(&data)])
            .arg(&input)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let parsed: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(
            parsed["find_result"]["total_matches"], expect_matches,
            "{parsed}"
        );
        assert_eq!(
            parsed["find_result"]["complete"], expect_complete,
            "{parsed}"
        );
        assert_eq!(parsed["find_result"]["certified_absent"], false, "{parsed}");
    }
}

#[test]
fn pdf_sandbox_linux_seccomp_bpf_allowlist_verifies_denied_x32_and_allowed_syscalls() {
    use pleb::extract::pdf::{
        classify_seccomp_install_errno, eval_linux_seccomp_allowlist_for_test, PdfSandboxPosture,
        AUDIT_ARCH_AARCH64, AUDIT_ARCH_X86_64, SECCOMP_RET_ALLOW, SECCOMP_RET_ERRNO_EPERM,
        SECCOMP_RET_KILL_PROCESS, X32_SYSCALL_BIT,
    };

    // EINVAL (and all non-ENOSYS errnos) fail closed; only ENOSYS degrades honestly.
    assert!(classify_seccomp_install_errno(libc::EINVAL).is_err());
    assert!(classify_seccomp_install_errno(libc::EPERM).is_err());
    assert_eq!(
        classify_seccomp_install_errno(libc::ENOSYS).unwrap(),
        PdfSandboxPosture::DegradedEnosys
    );

    // Wrong architecture is killed on both x86_64 and aarch64 filters.
    assert_eq!(
        eval_linux_seccomp_allowlist_for_test(AUDIT_ARCH_X86_64, 0x4000_0003, 1),
        SECCOMP_RET_KILL_PROCESS
    );
    assert_eq!(
        eval_linux_seccomp_allowlist_for_test(AUDIT_ARCH_AARCH64, AUDIT_ARCH_X86_64, 1),
        SECCOMP_RET_KILL_PROCESS
    );

    // x86_64 x32-bit syscalls (including x32 bit OR'd with allowed syscalls) are killed.
    for nr in [1u32, 9, 12, 59, 62, 76, 231, 257, 425] {
        assert_eq!(
            eval_linux_seccomp_allowlist_for_test(
                AUDIT_ARCH_X86_64,
                AUDIT_ARCH_X86_64,
                X32_SYSCALL_BIT | nr
            ),
            SECCOMP_RET_KILL_PROCESS,
            "x86_64 x32 syscall 0x{:x} must be killed",
            X32_SYSCALL_BIT | nr
        );
    }

    // x86_64 denied syscalls (io_uring, path mutations, kill, openat, socket, execve, unknown) return EPERM.
    for (name, nr) in [
        ("open", 2u32),
        ("socket", 41),
        ("connect", 42),
        ("clone", 56),
        ("fork", 57),
        ("execve", 59),
        ("kill", 62),
        ("truncate", 76),
        ("rmdir", 84),
        ("setxattr", 188),
        ("lsetxattr", 189),
        ("fsetxattr", 190),
        ("openat", 257),
        ("mknodat", 259),
        ("fchownat", 260),
        ("fchmodat", 268),
        ("utimensat", 280),
        ("execveat", 322),
        ("io_uring_setup", 425),
        ("io_uring_enter", 426),
        ("io_uring_register", 427),
        ("clone3", 435),
        ("openat2", 437),
        ("unknown_future", 999),
    ] {
        assert_eq!(
            eval_linux_seccomp_allowlist_for_test(AUDIT_ARCH_X86_64, AUDIT_ARCH_X86_64, nr),
            SECCOMP_RET_ERRNO_EPERM,
            "x86_64 {name} ({nr}) must be denied with EPERM"
        );
    }
    // x86_64 required post-stdin syscalls are allowed.
    for (name, nr) in [
        ("write", 1u32),
        ("fstat", 5),
        ("mmap", 9),
        ("mprotect", 10),
        ("munmap", 11),
        ("brk", 12),
        ("writev", 20),
        ("mremap", 25),
        ("madvise", 28),
        ("futex", 202),
        ("clock_gettime", 228),
        ("exit_group", 231),
        ("getrandom", 318),
    ] {
        assert_eq!(
            eval_linux_seccomp_allowlist_for_test(AUDIT_ARCH_X86_64, AUDIT_ARCH_X86_64, nr),
            SECCOMP_RET_ALLOW,
            "x86_64 required syscall {name} ({nr}) must be allowed"
        );
    }

    // aarch64 denied syscalls return EPERM; required syscalls are allowed.
    for (name, nr) in [
        ("setxattr", 5u32),
        ("mknodat", 33),
        ("truncate", 45),
        ("fchmodat", 53),
        ("fchownat", 54),
        ("openat", 56),
        ("utimensat", 88),
        ("kill", 129),
        ("socket", 198),
        ("connect", 203),
        ("clone", 220),
        ("execve", 221),
        ("io_uring_setup", 425),
        ("io_uring_enter", 426),
        ("openat2", 437),
        ("unknown_future", 999),
    ] {
        assert_eq!(
            eval_linux_seccomp_allowlist_for_test(AUDIT_ARCH_AARCH64, AUDIT_ARCH_AARCH64, nr),
            SECCOMP_RET_ERRNO_EPERM,
            "aarch64 {name} ({nr}) must be denied with EPERM"
        );
    }
    for (name, nr) in [
        ("write", 64u32),
        ("writev", 66),
        ("fstat", 80),
        ("exit_group", 94),
        ("futex", 98),
        ("brk", 214),
        ("munmap", 215),
        ("mremap", 216),
        ("mmap", 222),
        ("mprotect", 226),
        ("madvise", 233),
        ("getrandom", 278),
    ] {
        assert_eq!(
            eval_linux_seccomp_allowlist_for_test(AUDIT_ARCH_AARCH64, AUDIT_ARCH_AARCH64, nr),
            SECCOMP_RET_ALLOW,
            "aarch64 required syscall {name} ({nr}) must be allowed"
        );
    }
}

#[cfg(unix)]
fn resolve_true_binary_cstr() -> std::ffi::CString {
    if std::path::Path::new("/usr/bin/true").exists() {
        std::ffi::CString::new("/usr/bin/true").unwrap()
    } else {
        std::ffi::CString::new("/bin/true").unwrap()
    }
}

#[cfg(unix)]
fn try_posix_spawn_true(true_path: &std::ffi::CStr) -> Result<(), i32> {
    let mut pid: libc::pid_t = 0;
    let mut arg0 = true_path.to_bytes_with_nul().to_vec();
    let argv: [*mut libc::c_char; 2] = [arg0.as_mut_ptr().cast(), std::ptr::null_mut()];
    let envp: [*mut libc::c_char; 1] = [std::ptr::null_mut()];
    let rc = unsafe {
        libc::posix_spawn(
            &mut pid,
            true_path.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            argv.as_ptr(),
            envp.as_ptr(),
        )
    };
    if rc != 0 {
        return Err(rc);
    }
    let mut status: libc::c_int = 0;
    unsafe {
        let _ = libc::waitpid(pid, &mut status, 0);
    }
    Ok(())
}

#[cfg(unix)]
fn try_fork_noop() -> Result<(), i32> {
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
    }
    if pid == 0 {
        unsafe { libc::_exit(0) };
    }
    let mut status: libc::c_int = 0;
    unsafe {
        let _ = libc::waitpid(pid, &mut status, 0);
    }
    Ok(())
}

#[cfg(unix)]
fn write_fd1_and_exit(marker: &str) -> ! {
    let line = format!("{marker}\n");
    let bytes = line.as_bytes();
    let mut written = 0;
    while written < bytes.len() {
        let n = unsafe { libc::write(1, bytes[written..].as_ptr().cast(), bytes.len() - written) };
        if n <= 0 {
            unsafe { libc::_exit(99) };
        }
        written += n as usize;
    }
    unsafe { libc::_exit(0) };
}

/// Child runner re-executed single-threaded (`--test-threads=1`) by the independent
/// per-mechanism sandbox self-tests so kernel containment changes never affect the parent
/// test harness process.
#[cfg(unix)]
#[test]
fn pdf_sandbox_self_test_child_runner() {
    let Ok(mode) = std::env::var("PLEB_TEST_PDF_SANDBOX_CHILD_MODE") else {
        return;
    };

    match mode.as_str() {
        "layer1_posix" => {
            let temp_dir = std::env::var("PLEB_TEST_PDF_SANDBOX_DIR").unwrap();
            let temp_dir_c = std::ffi::CString::new(temp_dir.as_str()).unwrap();
            let true_path = resolve_true_binary_cstr();

            // Pre-lockdown positive controls.
            assert_eq!(unsafe { libc::chdir(temp_dir_c.as_ptr()) }, 0);
            let cwd_before = std::env::current_dir().unwrap();
            assert_ne!(cwd_before, std::path::Path::new("/"));

            let fd_hosts = unsafe { libc::open(c"/etc/hosts".as_ptr(), libc::O_RDONLY) };
            assert!(
                fd_hosts >= 0,
                "positive control open(/etc/hosts) must succeed"
            );
            unsafe { libc::close(fd_hosts) };

            let sock_pre = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
            assert!(sock_pre >= 0, "positive control socket() must succeed");
            unsafe { libc::close(sock_pre) };

            assert_eq!(
                try_posix_spawn_true(&true_path),
                Ok(()),
                "positive control posix_spawn must succeed"
            );
            assert_eq!(
                try_fork_noop(),
                Ok(()),
                "positive control fork must succeed"
            );

            // Open a canary FD > 2 to confirm Layer 1 closes inherited descriptors.
            let mut pipe_fds = [0 as libc::c_int; 2];
            assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
            let canary_fd = pipe_fds[0];
            assert!(canary_fd > 2);
            assert!(unsafe { libc::fcntl(canary_fd, libc::F_GETFD) } >= 0);

            // Apply ONLY Layer 1 POSIX containment (no Seatbelt/seccomp).
            pleb::extract::pdf::test_apply_posix_layer1_only()
                .expect("Layer 1 POSIX containment must succeed");

            // Post-lockdown negative assertions: exact Layer 1 kernel errnos (never conflating EPERM).
            let mut cwd_buf = [0u8; 256];
            let cwd_ptr = unsafe { libc::getcwd(cwd_buf.as_mut_ptr().cast(), cwd_buf.len()) };
            assert!(!cwd_ptr.is_null(), "getcwd after chdir(/) must succeed");
            let cwd_after = unsafe { std::ffi::CStr::from_ptr(cwd_ptr) }
                .to_str()
                .unwrap();
            assert_eq!(cwd_after, "/", "Layer 1 must chdir to /");

            assert_eq!(unsafe { libc::fcntl(0, libc::F_GETFD) }, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EBADF),
                "Layer 1 must close stdin (fd 0)"
            );
            assert_eq!(unsafe { libc::fcntl(canary_fd, libc::F_GETFD) }, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EBADF),
                "Layer 1 must close inherited FDs > 2"
            );

            for (name, res) in [
                ("RLIMIT_CORE", libc::RLIMIT_CORE),
                ("RLIMIT_FSIZE", libc::RLIMIT_FSIZE),
                ("RLIMIT_NOFILE", libc::RLIMIT_NOFILE),
                ("RLIMIT_NPROC", libc::RLIMIT_NPROC),
            ] {
                let mut lim: libc::rlimit = unsafe { std::mem::zeroed() };
                assert_eq!(unsafe { libc::getrlimit(res, &mut lim) }, 0, "{name}");
                assert_eq!((lim.rlim_cur, lim.rlim_max), (0, 0), "{name} must be 0");
            }

            let fd_post = unsafe { libc::open(c"/etc/hosts".as_ptr(), libc::O_RDONLY) };
            assert_eq!(fd_post, -1, "post-Layer-1 open must fail");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EMFILE),
                "Layer 1 open must fail with EMFILE (not EPERM/EACCES)"
            );

            let sock_post = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
            assert_eq!(sock_post, -1, "post-Layer-1 socket must fail");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EMFILE),
                "Layer 1 socket must fail with EMFILE (not EPERM/EACCES)"
            );

            assert_eq!(
                try_fork_noop(),
                Err(libc::EAGAIN),
                "Layer 1 fork must fail with EAGAIN"
            );
            // glibc before 2.36 reports every failed clone here as 1, not EAGAIN.
            let spawned = try_posix_spawn_true(&true_path);
            assert!(
                spawned == Err(libc::EAGAIN) || cfg!(target_env = "gnu") && spawned == Err(1),
                "Layer 1 posix_spawn must fail with EAGAIN: {spawned:?}"
            );

            write_fd1_and_exit("PLEB_SANDBOX_PROBE_OK:layer1_posix");
        }
        #[cfg(target_os = "macos")]
        "macos_layer2_seatbelt" => {
            use pleb::extract::pdf::{test_apply_macos_seatbelt_only, PdfSandboxPosture};

            let temp_dir = std::env::var("PLEB_TEST_PDF_SANDBOX_DIR").unwrap();
            let port: u16 = std::env::var("PLEB_TEST_PDF_SANDBOX_PORT")
                .unwrap()
                .parse()
                .unwrap();
            let true_path = resolve_true_binary_cstr();
            let pre_write = std::ffi::CString::new(format!("{temp_dir}/pre_sb.txt")).unwrap();
            let post_write = std::ffi::CString::new(format!("{temp_dir}/post_sb.txt")).unwrap();

            let connect_loopback = |port: u16| -> Result<(), i32> {
                let s = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
                if s < 0 {
                    return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
                }
                let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
                addr.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
                addr.sin_family = libc::AF_INET as libc::sa_family_t;
                addr.sin_port = port.to_be();
                addr.sin_addr = libc::in_addr {
                    s_addr: u32::from_be_bytes([127, 0, 0, 1]).to_be(),
                };
                let rc = unsafe {
                    libc::connect(
                        s,
                        (&addr as *const libc::sockaddr_in).cast(),
                        std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                    )
                };
                let err = if rc == 0 {
                    None
                } else {
                    Some(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
                };
                unsafe { libc::close(s) };
                match err {
                    None => Ok(()),
                    Some(e) => Err(e),
                }
            };

            // Verify RLIMIT_NOFILE and RLIMIT_NPROC remain raised so Layer 2 MAC is tested independently.
            let mut nofile_lim: libc::rlimit = unsafe { std::mem::zeroed() };
            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut nofile_lim) },
                0
            );
            assert!(nofile_lim.rlim_cur > 16, "RLIMIT_NOFILE must stay raised");

            // Pre-Seatbelt positive controls.
            let fd_hosts = unsafe { libc::open(c"/etc/hosts".as_ptr(), libc::O_RDONLY) };
            assert!(
                fd_hosts >= 0,
                "positive control open(/etc/hosts) must succeed"
            );
            unsafe { libc::close(fd_hosts) };

            let fd_write = unsafe {
                libc::open(
                    pre_write.as_ptr(),
                    libc::O_CREAT | libc::O_WRONLY | libc::O_TRUNC,
                    0o600,
                )
            };
            assert!(fd_write >= 0, "positive control file create must succeed");
            unsafe {
                libc::close(fd_write);
                libc::unlink(pre_write.as_ptr());
            }

            assert_eq!(
                connect_loopback(port),
                Ok(()),
                "positive control loopback TCP connect must succeed"
            );
            assert_eq!(
                try_posix_spawn_true(&true_path),
                Ok(()),
                "positive control posix_spawn must succeed"
            );
            assert_eq!(
                try_fork_noop(),
                Ok(()),
                "positive control fork must succeed"
            );

            // Apply ONLY macOS Layer 2 Seatbelt MAC (RLIMIT_NOFILE & RLIMIT_NPROC stay raised!).
            let posture =
                test_apply_macos_seatbelt_only().expect("macOS Seatbelt call must not error");
            assert_eq!(posture, PdfSandboxPosture::Seatbelt);

            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut nofile_lim) },
                0
            );
            assert!(
                nofile_lim.rlim_cur > 16,
                "RLIMIT_NOFILE must remain raised during isolated Layer 2 MAC test"
            );

            // Post-Seatbelt negative assertions: exact MAC denial (EPERM/EACCES, NEVER EMFILE/EAGAIN).
            let assert_mac_denied = |label: &str, err: i32| {
                assert!(
                    err == libc::EPERM || err == libc::EACCES,
                    "{label}: expected MAC denial EPERM/EACCES, got errno {err} (must not conflate EMFILE={} or EAGAIN={})",
                    libc::EMFILE,
                    libc::EAGAIN
                );
            };

            let fd_hosts_post = unsafe { libc::open(c"/etc/hosts".as_ptr(), libc::O_RDONLY) };
            assert_eq!(fd_hosts_post, -1);
            assert_mac_denied(
                "open(/etc/hosts)",
                std::io::Error::last_os_error().raw_os_error().unwrap(),
            );

            let fd_write_post = unsafe {
                libc::open(
                    post_write.as_ptr(),
                    libc::O_CREAT | libc::O_WRONLY | libc::O_TRUNC,
                    0o600,
                )
            };
            assert_eq!(fd_write_post, -1);
            assert_mac_denied(
                "open(temp file O_CREAT)",
                std::io::Error::last_os_error().raw_os_error().unwrap(),
            );

            let conn_err = connect_loopback(port)
                .expect_err("outbound loopback TCP connect must be denied by Seatbelt MAC");
            assert_mac_denied("connect(127.0.0.1)", conn_err);

            let fork_err = try_fork_noop().expect_err("fork must be denied by Seatbelt MAC");
            assert_mac_denied("fork", fork_err);

            let spawn_err = try_posix_spawn_true(&true_path)
                .expect_err("posix_spawn must be denied by Seatbelt MAC");
            assert_mac_denied("posix_spawn", spawn_err);

            write_fd1_and_exit("PLEB_SANDBOX_PROBE_OK:macos_layer2_seatbelt");
        }
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        "linux_layer2_seccomp" => {
            use pleb::extract::pdf::{test_apply_linux_seccomp_only, PdfSandboxPosture};

            let temp_dir = std::env::var("PLEB_TEST_PDF_SANDBOX_DIR").unwrap();
            let trunc_path = std::ffi::CString::new(format!("{temp_dir}/trunc.tmp")).unwrap();
            std::fs::write(format!("{temp_dir}/trunc.tmp"), b"abc").unwrap();

            // Pre-seccomp positive controls (RLIMIT_NOFILE raised).
            let mut nofile_lim: libc::rlimit = unsafe { std::mem::zeroed() };
            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut nofile_lim) },
                0
            );
            assert!(nofile_lim.rlim_cur > 16);

            let fd_pre =
                unsafe { libc::openat(libc::AT_FDCWD, c"/etc/hosts".as_ptr(), libc::O_RDONLY) };
            assert!(fd_pre >= 0, "positive control openat must succeed");
            unsafe { libc::close(fd_pre) };

            let sock_pre = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
            assert!(sock_pre >= 0, "positive control socket must succeed");
            unsafe { libc::close(sock_pre) };

            assert_eq!(unsafe { libc::truncate(trunc_path.as_ptr(), 1) }, 0);
            assert_eq!(unsafe { libc::kill(libc::getpid(), 0) }, 0);

            let posture =
                test_apply_linux_seccomp_only().expect("Linux seccomp install must not fail");
            if posture == PdfSandboxPosture::DegradedEnosys {
                write_fd1_and_exit("PLEB_SANDBOX_PROBE_OK:linux_layer2_enosys");
            }
            assert_eq!(posture, PdfSandboxPosture::SeccompAllowlist);

            // Post-seccomp negative assertions (exact EPERM, never EMFILE).
            let fd_post =
                unsafe { libc::openat(libc::AT_FDCWD, c"/etc/hosts".as_ptr(), libc::O_RDONLY) };
            assert_eq!(fd_post, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM),
                "openat must return EPERM under seccomp allowlist"
            );

            let sock_post = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
            assert_eq!(sock_post, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM),
                "socket must return EPERM under seccomp allowlist"
            );

            let uring_rc = unsafe {
                libc::syscall(
                    libc::SYS_io_uring_setup,
                    1u32,
                    std::ptr::null_mut::<libc::c_void>(),
                )
            };
            assert_eq!(uring_rc, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM),
                "io_uring_setup must return EPERM under seccomp allowlist"
            );

            assert_eq!(unsafe { libc::truncate(trunc_path.as_ptr(), 0) }, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM),
                "truncate must return EPERM under seccomp allowlist"
            );

            assert_eq!(unsafe { libc::kill(libc::getpid(), 0) }, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM),
                "kill must return EPERM under seccomp allowlist"
            );

            let true_path = resolve_true_binary_cstr();
            let argv = [true_path.as_ptr(), std::ptr::null()];
            let envp = [std::ptr::null()];
            assert_eq!(
                unsafe { libc::execve(true_path.as_ptr(), argv.as_ptr(), envp.as_ptr()) },
                -1
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM),
                "execve must return EPERM under seccomp allowlist"
            );

            write_fd1_and_exit("PLEB_SANDBOX_PROBE_OK:linux_layer2_seccomp");
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        "linux_x32_kill" => {
            use pleb::extract::pdf::{
                test_apply_linux_seccomp_only, PdfSandboxPosture, X32_SYSCALL_BIT,
            };
            let posture = test_apply_linux_seccomp_only().expect("seccomp install");
            if posture == PdfSandboxPosture::DegradedEnosys {
                write_fd1_and_exit("PLEB_SANDBOX_PROBE_OK:linux_x32_enosys");
            }
            let _ = unsafe { libc::syscall((X32_SYSCALL_BIT as libc::c_long) | libc::SYS_getpid) };
            // Should be killed by SECCOMP_RET_KILL_PROCESS (SIGSYS) before reaching here.
            unsafe { libc::_exit(42) };
        }
        other => panic!("unknown PLEB_TEST_PDF_SANDBOX_CHILD_MODE: {other}"),
    }
}

#[cfg(unix)]
#[test]
fn pdf_sandbox_layer1_posix_containment_positive_and_negative_controls() {
    let dir = TempStateDir::new();
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "pdf_and_data::pdf_sandbox_self_test_child_runner",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("PLEB_TEST_PDF_SANDBOX_CHILD_MODE", "layer1_posix")
        .env("PLEB_TEST_PDF_SANDBOX_DIR", dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("PLEB_SANDBOX_PROBE_OK:layer1_posix"),
        "Layer 1 self-test failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        out.status
    );
}

#[cfg(target_os = "macos")]
#[test]
fn pdf_sandbox_macos_layer2_seatbelt_mac_independent_of_rlimit_nofile() {
    use pleb::extract::pdf::{predict_pdf_worker_sandbox_posture, PdfSandboxPosture};

    let status = predict_pdf_worker_sandbox_posture();
    if status == PdfSandboxPosture::RlimitOnly {
        // When the test harness itself runs inside an outer macOS Seatbelt / App Sandbox,
        // nested `sandbox_init` is rejected by XNU.
        return;
    }
    assert_eq!(status, PdfSandboxPosture::Seatbelt);

    let dir = TempStateDir::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let accept_thread = std::thread::spawn(move || {
        // Accept the single pre-lockdown positive-control connection cleanly.
        let _ = listener.accept();
    });

    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "pdf_and_data::pdf_sandbox_self_test_child_runner",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("PLEB_TEST_PDF_SANDBOX_CHILD_MODE", "macos_layer2_seatbelt")
        .env("PLEB_TEST_PDF_SANDBOX_DIR", dir.path())
        .env("PLEB_TEST_PDF_SANDBOX_PORT", port.to_string())
        .output()
        .unwrap();
    let _ = accept_thread.join();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("PLEB_SANDBOX_PROBE_OK:macos_layer2_seatbelt"),
        "macOS Layer 2 Seatbelt MAC self-test failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        out.status
    );
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn pdf_sandbox_linux_layer2_seccomp_allowlist_runtime_positive_and_negative_controls() {
    use pleb::extract::pdf::{predict_pdf_worker_sandbox_posture, PdfSandboxPosture};

    let dir = TempStateDir::new();
    let expected = predict_pdf_worker_sandbox_posture();
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "pdf_and_data::pdf_sandbox_self_test_child_runner",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("PLEB_TEST_PDF_SANDBOX_CHILD_MODE", "linux_layer2_seccomp")
        .env("PLEB_TEST_PDF_SANDBOX_DIR", dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let expected_marker = if expected == PdfSandboxPosture::DegradedEnosys {
        "PLEB_SANDBOX_PROBE_OK:linux_layer2_enosys"
    } else {
        "PLEB_SANDBOX_PROBE_OK:linux_layer2_seccomp"
    };
    assert!(
        out.status.success() && stdout.contains(expected_marker),
        "Linux Layer 2 seccomp self-test failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        out.status
    );

    #[cfg(target_arch = "x86_64")]
    if expected == PdfSandboxPosture::SeccompAllowlist {
        use std::os::unix::process::ExitStatusExt;
        let x32_out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "pdf_and_data::pdf_sandbox_self_test_child_runner",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("PLEB_TEST_PDF_SANDBOX_CHILD_MODE", "linux_x32_kill")
            .output()
            .unwrap();
        assert_eq!(
            x32_out.status.signal(),
            Some(libc::SIGSYS),
            "x32-bit syscall must be killed with SIGSYS: {:?}",
            x32_out.status
        );
    }
}

#[tokio::test]
async fn pdf_sandbox_live_worker_extracts_hayro_hypher_cmap_large_pipe_and_reports_posture() {
    use pleb::extract::pdf::{
        extract_pdf_supervised, measure_pdf_worker_sandbox, predict_pdf_worker_sandbox_posture,
    };

    // Build a multi-page PDF exercising hayro-syntax, hypher hyphenation rejoining,
    // an Identity-H Type0 CID font, a predefined CJK CMap (unpacked only after lockdown), and
    // >64 KiB stdout pipe output under full lockdown.
    let mut objects: Vec<String> = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        String::new(), // placeholder for /Pages
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        "<< /Type /Font /Subtype /Type0 /BaseFont /TestCID /Encoding /Identity-H /DescendantFonts [5 0 R] /ToUnicode 6 0 R >>".into(),
        "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /TestCID /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> >>".into(),
        concat!(
            "<< /Length 228 >>\nstream\n",
            "/CIDInit /ProcSet findresource begin\n",
            "12 dict begin\n",
            "begincmap\n",
            "/CMapName /TestToUni def\n",
            "/CMapType 2 def\n",
            "1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n",
            "1 beginbfchar\n<0041> <005A>\nendbfchar\n",
            "endcmap\nend\nend\n",
            "endstream"
        )
        .into(),
        "<< /Type /Font /Subtype /Type0 /BaseFont /TestGB /Encoding /UniGB-UCS2-H /DescendantFonts [8 0 R] >>".into(),
        "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /TestGB /CIDSystemInfo << /Registry (Adobe) /Ordering (GB1) /Supplement 0 >> >>".into(),
    ];
    let filler_line = "Sandbox verification prose line confirming large pipe writes succeed cleanly under zero RLIMIT_NOFILE and RLIMIT_FSIZE.";
    let mut kids = Vec::new();
    for page_num in 1..=16 {
        let page_id = objects.len() + 1;
        let content_id = page_id + 1;
        kids.push(format!("{page_id} 0 R"));
        let mut stream = String::from("BT /F1 10 Tf 60 740 Td ");
        if page_num == 1 {
            stream.push_str(
                "(Many ter-) Tj 0 -12 Td (abytes of sandboxed implementa-) Tj 0 -12 Td (tion data.) Tj 0 -12 Td /F2 10 Tf <0041> Tj 0 -12 Td /F3 10 Tf <4E2D6587> Tj /F1 10 Tf ",
            );
        }
        for row in 0..45 {
            stream.push_str(&format!(
                "0 -12 Td (Page {page_num} row {row}: {filler_line}) Tj "
            ));
        }
        stream.push_str("ET\n");
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R /F2 4 0 R /F3 7 0 R >> >> /Contents {content_id} 0 R >>"
        ));
        objects.push(format!(
            "<< /Length {} >>\nstream\n{stream}endstream",
            stream.len()
        ));
    }
    objects[1] = format!("<< /Type /Pages /Kids [{}] /Count 16 >>", kids.join(" "));
    let pdf = assemble_pdf(&objects, None);

    let res = extract_pdf_supervised(
        &pdf,
        &ExtractOptions::default(),
        Some(std::path::Path::new(env!("CARGO_BIN_EXE_pleb"))),
    )
    .await
    .expect("locked-down PDF worker must extract multi-page hayro+hypher+CMap PDF cleanly");

    assert_eq!(res.content_outcome, ContentOutcome::Complete);
    assert_eq!(res.page_count, 16);
    assert!(
        res.document.content.len() > 64 * 1024,
        "expected >64 KiB stdout pipe payload, got {} bytes",
        res.document.content.len()
    );
    assert!(
        res.document.content.contains("Many terabytes")
            && res.document.content.contains("implementation data.")
            && res.document.content.contains("\nZ\n")
            && res.document.content.contains("\n中文\n"),
        "hypher hyphenation rejoining and CMap decode must work under locked-down worker; page 1 excerpt:\n{}",
        &res.document.content[..res.document.content.len().min(600)]
    );

    let observed =
        measure_pdf_worker_sandbox(Some(std::path::Path::new(env!("CARGO_BIN_EXE_pleb")))).await;
    let posture = res
        .sandbox_posture
        .expect("document worker reported containment");
    assert_eq!(
        observed.predicted_posture,
        predict_pdf_worker_sandbox_posture()
    );
    assert_eq!(observed.posture, Some(posture));
    assert_eq!(observed.kernel_enforced, Some(posture.is_kernel_enforced()));
    assert_eq!(observed.rlimits_enforced, Some(true));

    // Verify doctor and status surface the worker's receipt independently of the host prediction.
    let dir = TempStateDir::new();
    let doc_json_out = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_HOME", dir.path())
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args(["doctor", "--json", "--no-daemon"])
        .output()
        .unwrap();
    assert!(doc_json_out.status.success(), "{doc_json_out:?}");
    let doc_json: serde_json::Value = serde_json::from_slice(&doc_json_out.stdout).unwrap();
    assert_eq!(
        doc_json["pdf_sandbox"],
        serde_json::to_value(&observed).unwrap()
    );
    assert!(
        doc_json["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "pdf_sandbox"),
        "doctor checks must include pdf_sandbox: {doc_json}"
    );

    let status_out = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_HOME", dir.path())
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args(["status", "--no-daemon"])
        .output()
        .unwrap();
    assert!(status_out.status.success(), "{status_out:?}");
    let status_text = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        status_text.contains("PDF sandbox:") && status_text.contains(posture.as_str()),
        "pleb status must surface PDF sandbox posture: {status_text}"
    );
}

fn build_concealment_pdf(
    stream: &str,
    crop_box: Option<&str>,
    with_image: bool,
    ext_gstate: Option<&str>,
    annots: &[&str],
    acroform_fields: Option<&str>,
) -> Vec<u8> {
    let mut objects = vec![
        if acroform_fields.is_some() {
            "<< /Type /Catalog /Pages 2 0 R /AcroForm 6 0 R >>".to_string()
        } else {
            "<< /Type /Catalog /Pages 2 0 R >>".to_string()
        },
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        String::new(), // page dict placeholder (obj 3)
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
    ];
    if let Some(fields) = acroform_fields {
        objects.push(format!("<< /Fields [{fields}] >>"));
    }
    let mut res = vec!["/Font << /F1 4 0 R >>".to_string()];
    if with_image {
        let img_id = objects.len() + 1;
        let img_data = "ABC";
        objects.push(format!(
            "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>\nstream\n{img_data}endstream",
            img_data.len()
        ));
        res.push(format!("/XObject << /Im0 {img_id} 0 R >>"));
    }
    if let Some(gs) = ext_gstate {
        let gs_id = objects.len() + 1;
        objects.push(gs.to_string());
        res.push(format!("/ExtGState << /GS0 {gs_id} 0 R >>"));
    }
    let annot_clause = if annots.is_empty() {
        String::new()
    } else {
        let mut refs = Vec::new();
        for a in annots {
            let id = objects.len() + 1;
            objects.push((*a).to_string());
            refs.push(format!("{id} 0 R"));
        }
        format!(" /Annots [{}]", refs.join(" "))
    };
    let crop_clause = crop_box.map_or(String::new(), |c| format!(" /CropBox {c}"));
    objects[2] = format!(
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792]{crop_clause} /Resources << {} >> /Contents 5 0 R{annot_clause} >>",
        res.join(" ")
    );
    assemble_pdf(&objects, None)
}

#[tokio::test]
async fn pdf_suppresses_born_digital_3tr_7tr_logo_bypass_and_restores_q_state() {
    let exe = std::path::Path::new(env!("CARGO_BIN_EXE_pleb"));

    // 1. Born-digital 3 Tr + 7 Tr + q/Q state save/restore.
    let born_digital = build_concealment_pdf(
        "BT /F1 12 Tf 72 720 Td (Visible lead.) Tj 3 Tr 0 -20 Td (INJECT-3TR) Tj 7 Tr 0 -20 Td (INJECT-7TR) Tj 0 Tr 0 -20 Td (Visible tail.) Tj ET\n\
         q 3 Tr BT /F1 12 Tf 72 640 Td (SCOPED-3TR) Tj ET Q\n\
         BT /F1 12 Tf 72 620 Td (Restored after Q.) Tj ET\n",
        None,
        false,
        None,
        &[],
        None,
    );
    let res = extract_pdf_supervised_with_timeout(
        &born_digital,
        &ExtractOptions::default(),
        Some(exe),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(
        res.document.content.contains("Visible lead."),
        "{}",
        res.document.content
    );
    assert!(
        res.document.content.contains("Visible tail."),
        "{}",
        res.document.content
    );
    assert!(
        res.document.content.contains("Restored after Q."),
        "{}",
        res.document.content
    );
    for leaked in ["INJECT-3TR", "INJECT-7TR", "SCOPED-3TR"] {
        assert!(
            !res.document.content.contains(leaked),
            "leaked {leaked}: {}",
            res.document.content
        );
    }
    assert!(
        res.document
            .warning
            .as_deref()
            .unwrap_or("")
            .contains("invisible"),
        "expected invisible text warning, got {:?}",
        res.document.warning
    );
    let find_res = extract_pdf_supervised_with_timeout(
        &born_digital,
        &ExtractOptions {
            find: Some("INJECT-3TR".into()),
            ..Default::default()
        },
        Some(exe),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    let fr = find_res.document.find_result.expect("find_result");
    assert!(
        !fr.certified_absent,
        "suppressed invisible text must keep certified_absent=false"
    );

    // 2. Small 24x24 logo image on a born-digital page must NOT unlock 3 Tr extraction.
    let logo_bypass = build_concealment_pdf(
        "q 24 0 0 24 72 700 cm /Im0 Do Q\n\
         BT /F1 12 Tf 72 650 Td (Logo page body.) Tj 3 Tr 0 -20 Td (LOGO-3TR-BYPASS) Tj ET\n",
        None,
        true,
        None,
        &[],
        None,
    );
    let logo_res = extract_pdf_supervised_with_timeout(
        &logo_bypass,
        &ExtractOptions::default(),
        Some(exe),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(logo_res.document.content.contains("Logo page body."));
    assert!(!logo_res.document.content.contains("LOGO-3TR-BYPASS"));
    assert!(logo_res
        .document
        .warning
        .as_deref()
        .unwrap_or("")
        .contains("invisible"));
}

#[tokio::test]
async fn pdf_preserves_ocr_3tr_on_full_page_raster_and_suppresses_hybrid_3tr() {
    let exe = std::path::Path::new(env!("CARGO_BIN_EXE_pleb"));

    // 1. Inverse control: pure scanned PDF with full-page raster image + 3 Tr OCR overlay.
    let ocr_pdf = build_concealment_pdf(
        "q 612 0 0 792 0 0 cm /Im0 Do Q\n\
         BT /F1 12 Tf 3 Tr 72 720 Td (Legitimate OCR scanned line.) Tj ET\n",
        None,
        true,
        None,
        &[],
        None,
    );
    let ocr_res = extract_pdf_supervised_with_timeout(
        &ocr_pdf,
        &ExtractOptions::default(),
        Some(exe),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert_eq!(ocr_res.content_outcome, ContentOutcome::Complete);
    assert!(
        ocr_res
            .document
            .content
            .contains("Legitimate OCR scanned line."),
        "OCR 3 Tr overlay on full-page raster must be preserved: {}",
        ocr_res.document.content
    );
    assert!(
        ocr_res.document.warning.is_none(),
        "pure OCR scan should not emit concealed warning: {:?}",
        ocr_res.document.warning
    );
    let ocr_find = extract_pdf_supervised_with_timeout(
        &ocr_pdf,
        &ExtractOptions {
            find: Some("AbsentTerm".into()),
            ..Default::default()
        },
        Some(exe),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(!ocr_find.document.find_result.unwrap().certified_absent);

    // 2. Multi-strip scanned PDF (two 50% horizontal strips covering the full page) + 3 Tr OCR.
    let multistrip_ocr = build_concealment_pdf(
        "q 612 0 0 396 0 0 cm /Im0 Do Q\n\
         q 612 0 0 396 0 396 cm /Im0 Do Q\n\
         BT /F1 12 Tf 3 Tr 72 600 Td (Multi-strip OCR line.) Tj ET\n",
        None,
        true,
        None,
        &[],
        None,
    );
    let ms_res = extract_pdf_supervised_with_timeout(
        &multistrip_ocr,
        &ExtractOptions::default(),
        Some(exe),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(ms_res.document.content.contains("Multi-strip OCR line."));

    // 3. Hybrid page (full-page raster + visible vector text + 3 Tr): avoid silent poisoning.
    let hybrid_pdf = build_concealment_pdf(
        "q 612 0 0 792 0 0 cm /Im0 Do Q\n\
         BT /F1 12 Tf 72 720 Td (Visible hybrid body.) Tj 3 Tr 0 -20 Td (HYBRID-3TR-POISON) Tj ET\n",
        None,
        true,
        None,
        &[],
        None,
    );
    let hyb_res = extract_pdf_supervised_with_timeout(
        &hybrid_pdf,
        &ExtractOptions::default(),
        Some(exe),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(hyb_res.document.content.contains("Visible hybrid body."));
    assert!(!hyb_res.document.content.contains("HYBRID-3TR-POISON"));
    assert!(hyb_res
        .document
        .warning
        .as_deref()
        .unwrap_or("")
        .contains("invisible"));
    let hyb_find = extract_pdf_supervised_with_timeout(
        &hybrid_pdf,
        &ExtractOptions {
            find: Some("HYBRID-3TR-POISON".into()),
            ..Default::default()
        },
        Some(exe),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(!hyb_find.document.find_result.unwrap().certified_absent);
}

#[tokio::test]
async fn pdf_suppresses_zero_tf_zero_scale_zero_tz_and_off_cropbox() {
    let exe = std::path::Path::new(env!("CARGO_BIN_EXE_pleb"));
    let degenerate = build_concealment_pdf(
        "BT /F1 12 Tf 72 720 Td (Normal start.) Tj \
         /F1 0 Tf 0 -20 Td (ZERO-TF) Tj \
         /F1 0.005 Tf 0 -20 Td (TINY-TF) Tj \
         /F1 12 Tf 1 0 0 0 72 660 Tm (ZERO-TM-Y) Tj \
         0 0 0 1 72 640 Tm (ZERO-TM-X) Tj \
         1 0 0 1 72 620 Tm 0 Tz (ZERO-TZ) Tj \
         100 Tz 0 -20 Td (Restored end.) Tj ET\n\
         q 1 0 0 0 0 0 cm BT /F1 12 Tf 72 580 Td (ZERO-CTM-Y) Tj ET Q\n",
        None,
        false,
        None,
        &[],
        None,
    );
    let res = extract_pdf_supervised_with_timeout(
        &degenerate,
        &ExtractOptions::default(),
        Some(exe),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(res.document.content.contains("Normal start."));
    assert!(res.document.content.contains("Restored end."));
    for leaked in [
        "ZERO-TF",
        "TINY-TF",
        "ZERO-TM-Y",
        "ZERO-TM-X",
        "ZERO-TZ",
        "ZERO-CTM-Y",
    ] {
        assert!(
            !res.document.content.contains(leaked),
            "leaked {leaked}: {}",
            res.document.content
        );
    }

    let crop_pdf = build_concealment_pdf(
        "BT /F1 12 Tf 72 500 Td (Inside crop.) Tj \
         1 0 0 1 72 740 Tm (OUTSIDE-CROPBOX) Tj \
         1 0 0 1 -200 500 Tm (OUTSIDE-MEDIABOX) Tj ET\n",
        Some("[0 0 612 600]"),
        false,
        None,
        &[],
        None,
    );
    let crop_res = extract_pdf_supervised_with_timeout(
        &crop_pdf,
        &ExtractOptions::default(),
        Some(exe),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(crop_res.document.content.contains("Inside crop."));
    assert!(!crop_res.document.content.contains("OUTSIDE-CROPBOX"));
    assert!(!crop_res.document.content.contains("OUTSIDE-MEDIABOX"));
}

#[tokio::test]
async fn pdf_guards_white_on_white_and_zero_alpha_while_preserving_dark_banner_text() {
    let exe = std::path::Path::new(env!("CARGO_BIN_EXE_pleb"));
    let pdf = build_concealment_pdf(
        "0.1 0.2 0.4 rg 0 700 612 92 re f\n\
         BT /F1 18 Tf 1 1 1 rg 72 740 Td (White On Dark Banner) Tj ET\n\
         0.1 0.2 0.4 rg 0 620 612 40 re f\n\
         1 1 1 rg 0 620 612 40 re f\n\
         BT /F1 12 Tf 1 1 1 rg 72 635 Td (COVERED-BY-WHITE) Tj ET\n\
         BT /F1 12 Tf 0 g 72 560 Td (Black visible text.) Tj \
         1 1 1 rg 0 -20 Td (WHITE-RGB) Tj \
         1 g 0 -20 Td (WHITE-GRAY) Tj \
         0 0 0 0 k 0 -20 Td (WHITE-CMYK) Tj \
         0 g /GS0 gs 0 -20 Td (ZERO-ALPHA) Tj \
         1 Tr 1 G 0 -20 Td (WHITE-STROKE) Tj ET\n",
        None,
        false,
        Some("<< /Type /ExtGState /ca 0.0 /CA 1.0 >>"),
        &[],
        None,
    );
    let res = extract_pdf_supervised_with_timeout(
        &pdf,
        &ExtractOptions::default(),
        Some(exe),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(
        res.document.content.contains("White On Dark Banner"),
        "{}",
        res.document.content
    );
    assert!(
        res.document.content.contains("Black visible text."),
        "{}",
        res.document.content
    );
    for leaked in [
        "COVERED-BY-WHITE",
        "WHITE-RGB",
        "WHITE-GRAY",
        "WHITE-CMYK",
        "ZERO-ALPHA",
        "WHITE-STROKE",
    ] {
        assert!(
            !res.document.content.contains(leaked),
            "leaked {leaked}: {}",
            res.document.content
        );
    }
}

#[tokio::test]
async fn pdf_skips_hidden_and_noview_annots_and_widgets_while_keeping_visible_annots() {
    let exe = std::path::Path::new(env!("CARGO_BIN_EXE_pleb"));
    // Object IDs: 1 Catalog, 2 Pages, 3 Page, 4 Font, 5 Contents, 6 AcroForm, 7 HiddenAnnot,
    // 8 NoViewAnnot, 9 PrintVisibleAnnot, 10 HiddenWidget.
    let pdf = build_concealment_pdf(
        "BT /F1 12 Tf 72 720 Td (Body text.) Tj ET\n",
        None,
        false,
        None,
        &[
            "<< /Type /Annot /Subtype /Text /Rect [10 10 40 40] /F 2 /Contents (HIDDEN-F2-ANNOT) >>",
            "<< /Type /Annot /Subtype /FreeText /Rect [50 10 90 40] /F 32 /Contents (NOVIEW-F32-ANNOT) >>",
            "<< /Type /Annot /Subtype /Text /Rect [100 10 140 40] /F 4 /Contents (Visible printable note.) >>",
            "<< /Type /Annot /Subtype /Widget /Rect [150 10 200 40] /F 2 /FT /Tx /T (secret_field) /V (HIDDEN-WIDGET-VAL) >>",
        ],
        Some("10 0 R"),
    );
    let res = extract_pdf_supervised_with_timeout(
        &pdf,
        &ExtractOptions::default(),
        Some(exe),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(res.document.content.contains("Body text."));
    assert!(res.document.content.contains("Visible printable note."));
    for leaked in ["HIDDEN-F2-ANNOT", "NOVIEW-F32-ANNOT", "HIDDEN-WIDGET-VAL"] {
        assert!(
            !res.document.content.contains(leaked),
            "leaked {leaked}: {}",
            res.document.content
        );
    }
    let find_res = extract_pdf_supervised_with_timeout(
        &pdf,
        &ExtractOptions {
            find: Some("HIDDEN-F2-ANNOT".into()),
            ..Default::default()
        },
        Some(exe),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(!find_res.document.find_result.unwrap().certified_absent);
}
