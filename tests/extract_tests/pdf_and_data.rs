use crate::common::{build_minimal_text_pdf, TempStateDir};

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::extract::pdf::{extract_pdf_supervised_with_timeout, PdfWorkerError};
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
    let auth_ctx = RuntimeContext::new_authenticated(
        RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: false,
            ..Default::default()
        },
        jar,
        None,
    )
    .unwrap();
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
    let pdf_auth_ctx = RuntimeContext::new_authenticated(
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
    )
    .unwrap();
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

#[cfg(unix)]
#[test]
fn shared_pdf_reader_binds_pages_to_source_without_certifying_misses() {
    use std::os::unix::fs::PermissionsExt;
    let state = TempStateDir::new();
    let input = state.path().join("sample.pdf");
    let exe = state.path().join("reader");
    let pdf = build_minimal_text_pdf(&["Native first page", "Native second page"]);
    let digest = sha256_hex(&pdf);
    std::fs::write(&input, &pdf).unwrap();
    let run = |hash: &str, second: usize, extra: &[&str]| {
        let response = serde_json::json!({
            "format":"pdf-engine-v1","sha256":hash,"page_count":2,"profile":"auto",
            "certified_absent":false, "status":"partial",
            "pages":[{"number":1,"text":"First\nline","issues":["ocr-pending"]},{"number":second,"text":"Lemon tea $7.50","issues":[]}]
        });
        std::fs::write(
            &exe,
            format!("#!/bin/sh\ncat >/dev/null\n[ -n \"$PDF_ENGINE_QUEUE\" ] && [ \"$7\" = --wait-ms ] && [ \"$8\" = 12000 ] || exit 8\ncat <<'EOF'\n{response}\nEOF\n"),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        Command::new(env!("CARGO_BIN_EXE_pleb"))
            .env("PLEB_HOME", state.path())
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .current_dir(state.path())
            .env("PDF_ENGINE_QUEUE", state.path().join("queue"))
            .env("PDF_ENGINE", &exe)
            .args(["extract", "--json"])
            .args(extra)
            .arg(&input)
            .output()
            .unwrap()
    };
    let result = run(
        &digest,
        2,
        &["--expect-sha256", &digest, "--section", "Page 2"],
    );
    assert!(result.status.success(), "{result:?}");
    let parsed: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert!(
        parsed["content"]
            .as_str()
            .unwrap()
            .contains("Lemon tea $7.50"),
        "{parsed}"
    );
    assert!(!parsed["content"].as_str().unwrap().contains("First"));
    let missed = run(&digest, 2, &["--expect-sha256", &digest, "--find", "Peach"]);
    let parsed: serde_json::Value = serde_json::from_slice(&missed.stdout).unwrap();
    assert_eq!(parsed["find_result"]["certified_absent"], false, "{parsed}");
    assert!(
        parsed["warning"]
            .as_str()
            .unwrap()
            .contains("OCR is queued"),
        "{parsed}"
    );
    assert!(!run("wrong", 2, &[]).status.success());
    assert!(!run(&digest, 1, &[]).status.success());
    std::fs::write(&input, build_encrypted_pdf()).unwrap();
    assert!(!run(&sha256_hex(&build_encrypted_pdf()), 2, &[])
        .status
        .success());
}

#[test]
fn native_pdf_search_leaves_inline_images_and_annotations_unresolved() {
    let state = TempStateDir::new();
    for (extra, tag) in [
        (" /Annots [6 0 R]", ""),
        ("", "BI /W 1 /H 1 /BPC 8 /CS /RGB ID abc EI\n"),
    ] {
        let stream = format!("BT /F1 12 Tf 72 720 Td (Some native text.) Tj ET\n{tag}");
        let data=assemble_pdf(&[
           "<< /Type /Catalog /Pages 2 0 R >>".into(),
           "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
           format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R{extra} >>"),
           format!("<< /Length {} >>\nstream\n{stream}endstream",stream.len()),
           "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
           "<< /Type /Annot /Subtype /FreeText /Rect [20 40 80 90] /Contents (Filed) >>".into()
        ], None);
        let input = state.path().join("mixed.pdf");
        std::fs::write(&input, &data).unwrap();
        let result = Command::new(env!("CARGO_BIN_EXE_pleb"))
            .env("PLEB_HOME", state.path())
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .env_remove("PDF_ENGINE")
            .args(["extract", "--json", "--find", "Filed"])
            .args(["--expect-sha256", &sha256_hex(&data)])
            .arg(&input)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let parsed: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(parsed["find_result"]["certified_absent"], false, "{parsed}");
    }
}
