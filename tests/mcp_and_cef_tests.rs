#[path = "mcp_and_cef_tests/cancellation.rs"]
mod cancellation;
mod common;

use common::{
    build_minimal_text_pdf, initialize_request, send_rpc, send_rpc_with_wire_size, TempStateDir,
};

use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::mcp::{serve_io, MAX_MCP_BATCH_RESPONSE_BYTES, MAX_MCP_INLINE_EXTRACT_BYTES};

fn spawn_mcp(
    ctx: Arc<RuntimeContext>,
) -> (
    tokio::io::DuplexStream,
    BufReader<tokio::io::DuplexStream>,
    tokio::task::JoinHandle<()>,
) {
    let (client_to_server, server_in) = tokio::io::duplex(6 * 1024 * 1024);
    let (server_out, server_to_client) = tokio::io::duplex(2 * 1024 * 1024);
    let handle = tokio::spawn(async move {
        let _ = serve_io(ctx, BufReader::new(server_in), server_out).await;
    });
    (client_to_server, BufReader::new(server_to_client), handle)
}

fn build_minimal_pdf(text: &str) -> Vec<u8> {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('(', "\\(")
        .replace(')', "\\)");
    let stream = format!("BT\n/F1 12 Tf\n72 720 Td\n({escaped}) Tj\nET\n");
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [4 0 R] /Count 1 >>".to_string(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents 5 0 R >>".to_string(),
        format!(
            "<< /Length {} >>\nstream\n{}endstream",
            stream.len(),
            stream
        ),
    ];
    assemble_pdf(&objects)
}

fn build_image_only_pdf() -> Vec<u8> {
    let img_data = "ABC";
    let content = "q\n100 0 0 100 72 500 cm\n/Im0 Do\nQ\n";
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
    assemble_pdf(&objects)
}

fn assemble_pdf(objects: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"%PDF-1.4\n");
    let mut offsets = Vec::with_capacity(objects.len());
    for (idx, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", idx + 1).as_bytes());
    }
    let xref_offset = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for off in offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

#[tokio::test]
async fn mcp_pleb_fetch_batch_preflight_validation_rejects_local_userinfo_and_amplification_flags()
{
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: false,
            ..Default::default()
        })
        .unwrap(),
    );
    let (mut writer, mut reader, handle) = spawn_mcp(ctx);

    let invalid_cases = vec![
        // Mutual exclusion & bounds
        json!({ "url": "https://example.com", "urls": ["https://example.com/a"] }),
        json!({ "no_navigate": true, "urls": ["https://example.com/a"] }),
        json!({ "urls": [] }),
        json!({ "urls": (0..11).map(|i| format!("https://example.com/{i}")).collect::<Vec<_>>() }),
        // Local/private & userinfo rejections
        json!({ "urls": ["http://127.0.0.1/secret"] }),
        json!({ "urls": ["http://localhost:8080/admin"] }),
        json!({ "urls": ["http://169.254.169.254/latest/meta-data/"] }),
        json!({ "urls": ["https://user:pass@example.com/doc"] }),
        // Disallowed amplification flags in batch mode
        json!({ "urls": ["https://example.com/a"], "stage_resources": ["r_12345678"] }),
        json!({ "urls": ["https://example.com/a"], "scroll": 2 }),
        json!({ "urls": ["https://example.com/a"], "render": "cdp" }),
        json!({ "urls": ["https://example.com/a"], "format": "axtree" }),
        json!({ "urls": ["https://example.com/a"], "resources": "all" }),
    ];

    for (idx, args) in invalid_cases.into_iter().enumerate() {
        let resp = send_rpc(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0",
                "id": idx + 1,
                "method": "tools/call",
                "params": { "name": "pleb_fetch", "arguments": args }
            }),
        )
        .await;
        assert_eq!(
            resp["error"]["code"],
            json!(-32602),
            "case {idx} must be rejected with -32602, got: {resp}"
        );
    }

    drop(writer);
    let _ = handle.await;
}

#[tokio::test]
async fn mcp_pleb_fetch_batch_orders_results_slices_unicode_and_bounds_256kib_envelope() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let huge_para = "A".repeat(120_000);
    let huge_para = Arc::new(huge_para);
    let huge_c = Arc::clone(&huge_para);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let huge = Arc::clone(&huge_c);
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
                let resp = match path {
                    "/slow-1" => {
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        let body = "<html><body><main><h1>First Slow</h1><p>日本語テスト🚀 alpha beta gamma delta</p></main></body></html>";
                        format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                    }
                    "/fast-2" => {
                        let body = "<html><body><main><h1>Second Fast</h1><p>Fast payload content.</p></main></body></html>";
                        format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                    }
                    "/err-3" => {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    }
                    "/huge-4" | "/huge-5" | "/huge-6" => {
                        let body = format!(
                            "<html><body><main><h1>Huge</h1><p>{huge}</p></main></body></html>"
                        );
                        format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string(),
                };
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let base = format!("http://{addr}");
    let dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: false,
            allow_local_mcp_batch_for_tests: true,
            ..Default::default()
        })
        .unwrap(),
    );
    let (mut writer, mut reader, handle) = spawn_mcp(ctx);

    // 1. Ordered results + partial failure + Unicode scalar char slicing.
    let resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "urls": [
                        format!("{base}/slow-1"),
                        format!("{base}/fast-2"),
                        format!("{base}/err-3")
                    ],
                    "render": "cronet",
                    "max_bytes": 48
                }
            }
        }),
    )
    .await;
    assert_eq!(resp["result"]["isError"], json!(false));
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let idx1 = text.find("## [1/3]").expect("item 1 header");
    let idx2 = text.find("## [2/3]").expect("item 2 header");
    let idx3 = text.find("## [3/3]").expect("item 3 header");
    assert!(idx1 < idx2 && idx2 < idx3, "items must stay in input order");
    assert!(text.contains("日本語"));
    assert!(text.contains("Truncated: true"));
    assert!(text.contains("Error: HTTP 404"));

    assert!(text.contains("Next-Offset: "), "{text}");

    for projection in [
        json!({"outline": true}),
        json!({"focus": "payload"}),
        json!({"sections": ["Missing section"]}),
    ] {
        let mut arguments = json!({
            "urls": [format!("{base}/fast-2")],
            "render": "cronet",
            "max_bytes": 8
        });
        arguments
            .as_object_mut()
            .unwrap()
            .extend(projection.as_object().unwrap().clone());
        let response = send_rpc(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "pleb_fetch", "arguments": arguments}
            }),
        )
        .await;
        assert_eq!(response["result"]["isError"], false, "{response}");
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Truncated: true"), "{text}");
        assert!(!text.contains("Next-Offset:"), "{text}");
    }

    // 2. Wire envelope cap <= 256 KiB across three 120 KB pages while preserving all 3 headers.
    let huge_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "urls": [
                        format!("{base}/huge-4"),
                        format!("{base}/huge-5"),
                        format!("{base}/huge-6")
                    ],
                    "render": "cronet",
                    "max_bytes": 120000
                }
            }
        }),
    )
    .await;
    assert_eq!(huge_resp["result"]["isError"], json!(false));
    let huge_text = huge_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        huge_text.len() <= MAX_MCP_BATCH_RESPONSE_BYTES,
        "batch response {} exceeded 256 KiB cap",
        huge_text.len()
    );
    assert!(huge_text.contains("## [1/3]"));
    assert!(huge_text.contains("## [2/3]"));
    assert!(huge_text.contains("## [3/3]"));

    drop(writer);
    let _ = handle.await;
    server.abort();
}

#[tokio::test]
async fn wave14_mcp_heterogeneous_requests_preflight_and_mixed_results() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: false,
            allow_local_mcp_batch_for_tests: true,
            no_web_bot_auth: true,
            cef_renderer_executable: Some(dir.path().join("missing-cef")),
            ..Default::default()
        })
        .unwrap(),
    );
    let (mut writer, mut reader, handle) = spawn_mcp(ctx);
    let url = format!("http://{address}/guide.md");
    let mut invalid = vec![json!({"url": url}); 9];
    invalid.push(json!({"url": url, "unexpected": true}));
    let rejected = tokio::time::timeout(
        Duration::from_secs(10),
        send_rpc(
            &mut writer,
            &mut reader,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "pleb_fetch", "arguments": {"requests": invalid}}}),
        ),
    )
    .await
    .expect("preflight must finish without contacting the origin");
    assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    assert!(rejected["error"]["message"]
        .as_str()
        .unwrap()
        .contains("requests[9]"));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );

    let section_a = "## A\n\nA selected.";
    let section_b = format!(
        "## B\n\nB selected. {}",
        "B body words. ".repeat(20).trim_end()
    );
    let body = format!(
        "# Guide\n\n{section_a}\n\n{section_b}\n\n## C\n\n{}\n\n## {}\n",
        "Unselected body words. ".repeat(100),
        "Long outline heading ".repeat(8)
    );
    let digest = pleb::fetch::sha256_hex(body.as_bytes()).to_uppercase();
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let body = body.clone();
            tokio::spawn(async move {
                let mut request = BufReader::new(&mut socket);
                loop {
                    let mut line = String::new();
                    if request.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/markdown; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            });
        }
    });

    let initialize = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1.0"}},
        }),
    )
    .await;
    assert_eq!(initialize["result"]["protocolVersion"], "2025-06-18");

    let response = send_rpc(
        &mut writer, &mut reader,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "pleb_fetch", "arguments": {
                "no_cache": true,
                "requests": [
                    {"url": format!("{url}?outline"), "outline": true, "max_bytes": 100},
                    {"url": format!("{url}?sections"), "sections": ["A", "B"], "expected_sha256": digest, "max_bytes": 100},
                    {"url": format!("{url}?metadata"), "metadata_only": true, "sections": ["A", "B"]},
                    {"url": format!("{url}?mismatch"), "expected_sha256": "0".repeat(64)},
                    {"url": format!("{url}?body"), "max_bytes": 100},
                    {"url": format!("{url}?unmatched"), "sections": ["Missing"]},
                    {"url": format!("{url}?focus"), "focus": "Unselected"}
                ]
            }}}),
    ).await;
    assert_eq!(response["result"]["isError"], false, "{response}");
    let result = response["result"]["content"][0]["text"].as_str().unwrap();
    let items: Vec<_> = result.split("---\n").skip(1).collect();
    assert_eq!(items.len(), 7, "{result}");
    assert!(
        items[0].contains("- ## A") && !items[0].contains("A selected."),
        "{result}"
    );
    assert!(
        items[1].contains("A selected.") && items[1].contains("B selected."),
        "{result}"
    );
    assert!(!items[1].contains("Unselected body words"), "{result}");
    for index in [0, 1] {
        assert!(items[index].contains("Truncated: true"), "{result}");
    }
    assert!(
        items[2].contains("Status: 200") && !items[2].contains("A selected."),
        "{result}"
    );
    assert!(
        items[3].contains("kind=digest_mismatch, exit_code=8"),
        "{result}"
    );
    assert!(
        items[4].contains("A selected.") && items[4].contains("Next-Offset:"),
        "{result}"
    );
    let structured = response["result"]["structuredContent"]["items"]
        .as_array()
        .unwrap();
    let projected_bytes = section_a.len() + "\n\n".len() + section_b.len();
    assert_eq!(structured[2]["content_bytes"], projected_bytes);
    assert_eq!(
        structured[2]["sections"],
        json!([{
            "selector": "A", "matched": true, "content_bytes": section_a.len(), "truncated": false,
        }, {
            "selector": "B", "matched": true, "content_bytes": section_b.len(), "truncated": false,
        }])
    );
    assert!(items[2].contains(&format!(" | Bytes: {projected_bytes} | ")));
    for index in [0, 1, 2, 3, 5, 6] {
        assert!(!items[index].contains("Next-Offset:"), "{result}");
        assert!(structured[index].get("next_offset").is_none(), "{response}");
    }
    let sections = structured[1]["sections"].as_array().unwrap();
    let (_, selected) = items[1].split_once("\n\n").unwrap();
    let delivered = selected.split("\n\n[... truncated").next().unwrap();
    let (first, second) = delivered.split_once("\n\n## B").unwrap();
    assert_eq!(sections[0]["content_bytes"], first.len());
    assert_eq!(sections[1]["content_bytes"], second.len() + "## B".len());
    assert_eq!(sections[1]["truncated"], true);

    drop(writer);
    handle.await.unwrap();
    server.abort();
}

#[tokio::test]
async fn batch_focus_section_reopens_only_the_pinned_source() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: dir.path().to_owned(),
        use_daemon: false,
        allow_local_mcp_batch_for_tests: true,
        no_web_bot_auth: true,
        cef_renderer_executable: Some(dir.path().join("missing-cef")),
        ..Default::default()
    })
    .unwrap();
    let (mut writer, mut reader, handle) = spawn_mcp(Arc::new(ctx));
    send_rpc(
        &mut writer,
        &mut reader,
        &initialize_request(0, "2025-06-18"),
    )
    .await;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut queue_requests = 0;
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = BufReader::new(&mut socket);
            let mut first = String::new();
            request.read_line(&mut first).await.unwrap();
            loop {
                let mut line = String::new();
                if request.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            let body = if first.contains("/queue") {
                queue_requests += 1;
                if queue_requests > 2 {
                    "<main><h1>Changed</h1><p>Queue policy updated.</p></main>"
                } else {
                    include_str!("corpus/frontier_focus_sibling_contracts.html")
                }
            } else {
                include_str!("corpus/frontier_focus_comparison_context.html")
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let call = |id: u32, arguments: Value| {
        json!({
            "jsonrpc":"2.0", "id":id, "method":"tools/call",
            "params":{"name":"pleb_fetch", "arguments":arguments}
        })
    };
    let focus = "open_queue v3.1 close_queue pending messages";
    let queue = format!("{base}/queue");
    let batch = send_rpc(
        &mut writer,
        &mut reader,
        &call(
            1,
            json!({
                "no_cache":true, "requests":[
                    {"url":format!("{base}/parcels"), "focus":focus, "max_bytes":200},
                    {"url":queue, "focus":focus, "max_bytes":200}
                ]
            }),
        ),
    )
    .await;
    let items = &batch["result"]["structuredContent"]["items"];
    assert!(items[0].get("focus_section").is_none());
    let row = &items[1];
    assert_eq!(row["url"], queue, "{batch}");
    assert_eq!(row["focus_outcome"], "missing_literal");
    assert_eq!(row["focus_section"], "#5");
    let follow = json!({
        "no_cache":true, "url":row["url"], "sections":[row["focus_section"]],
        "expected_sha256":row["acquired_sha256"], "max_bytes":500
    });
    let reread = send_rpc(&mut writer, &mut reader, &call(2, follow.clone())).await;
    let result = &reread["result"];
    assert_eq!(result["isError"], false, "{reread}");
    assert_eq!(
        result["structuredContent"]["acquired_sha256"],
        row["acquired_sha256"]
    );
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("pending messages remain") && !text.contains("invalid directory"),
        "{text}"
    );
    let changed = send_rpc(&mut writer, &mut reader, &call(3, follow)).await;
    assert_eq!(changed["result"]["isError"], true, "{changed}");
    assert_eq!(
        changed["result"]["structuredContent"]["kind"], "digest_mismatch",
        "{changed}"
    );
    drop(writer);
    handle.await.unwrap();
    server.abort();
}

#[tokio::test]
async fn mcp_pleb_extract_inline_confined_artifacts_and_security_rejections() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let dir = TempStateDir::new();
    let artifacts_dir = dir.path().join("artifacts");
    std::fs::create_dir_all(&artifacts_dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&artifacts_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: false,
            pdf_worker_executable: Some(PathBuf::from(env!("CARGO_BIN_EXE_pleb"))),
            ..Default::default()
        })
        .unwrap(),
    );
    let (mut writer, mut reader, handle) = spawn_mcp(ctx);

    // 1. Inline HTML WITHOUT `url` keeps relative links unexpanded (no fake host).
    let rel_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "pleb_extract",
                "arguments": {
                    "content": "<html><body><main><h1>Local Doc</h1><p>See <a href=\"/docs/guide\">Guide</a> and <a href=\"https://example.com/a?utm_source=x\">Ext</a>.</p></main></body></html>"
                }
            }
        }),
    )
    .await;
    assert_eq!(rel_resp["result"]["isError"], json!(false));
    let rel_text = rel_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(rel_text.contains("[Guide](/docs/guide)"), "got: {rel_text}");
    assert!(rel_text.contains("[Ext](https://example.com/a)"));
    assert!(!rel_text.contains("pleb-offline"));

    // 2. Inline JSON extracts via structured projection.
    let json_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "pleb_extract",
                "arguments": {
                    "content": "{\"service\":\"pleb\",\"healthy\":true}",
                    "content_type": "application/json"
                }
            }
        }),
    )
    .await;
    assert_eq!(json_resp["result"]["isError"], json!(false));
    let json_text = json_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(json_text.contains("Format: JSON"));
    assert!(json_text.contains("| service | pleb |"));

    // 3. Staged PDF inside `<state_dir>/artifacts` extracts cleanly via basename AND full path.
    let pdf_path = artifacts_dir.join("abc123_report.pdf");
    std::fs::write(&pdf_path, build_minimal_pdf("Quarterly Revenue Report")).unwrap();
    let scan_path = artifacts_dir.join("abc123_scan.pdf");
    std::fs::write(&scan_path, build_image_only_pdf()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&pdf_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&scan_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let pdf_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "pleb_extract",
                "arguments": { "artifact_path": "abc123_report.pdf" }
            }
        }),
    )
    .await;
    assert_eq!(pdf_resp["result"]["isError"], json!(false));
    let pdf_text = pdf_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(pdf_text.contains("## Page 1"));
    assert!(pdf_text.contains("Quarterly Revenue Report"));

    let scan_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "pleb_extract",
                "arguments": { "artifact_path": scan_path.to_str().unwrap() }
            }
        }),
    )
    .await;
    assert_eq!(scan_resp["result"]["isError"], json!(false));
    let scan_text = scan_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(scan_text.contains("Content-Outcome: image_only_document"));

    // 4. Confinement & validation rejections: traversal, outside path, symlink, hardlink, loose mode, oversized inline, XOR violation.
    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, b"secret").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&outside, artifacts_dir.join("sym.txt")).unwrap();
        std::fs::hard_link(&outside, artifacts_dir.join("hard.txt")).unwrap();
        let loose = artifacts_dir.join("loose.txt");
        std::fs::write(&loose, b"public").unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    let bad_args = vec![
        json!({}),
        json!({ "content": "hi", "artifact_path": "abc123_report.pdf" }),
        json!({ "content": "%PDF-1.7\n1 0 obj" }),
        json!({ "content": "x".repeat(MAX_MCP_INLINE_EXTRACT_BYTES + 1) }),
        json!({ "content": "<p>hi</p>", "url": "https://user:pass@example.com/" }),
        json!({ "artifact_path": "../outside.txt" }),
        json!({ "artifact_path": "/etc/passwd" }),
        json!({ "artifact_path": "sym.txt" }),
        json!({ "artifact_path": "hard.txt" }),
        json!({ "artifact_path": "loose.txt" }),
    ];

    for (idx, bad) in bad_args.into_iter().enumerate() {
        let resp = send_rpc(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0",
                "id": 100 + idx,
                "method": "tools/call",
                "params": { "name": "pleb_extract", "arguments": bad }
            }),
        )
        .await;
        assert_eq!(
            resp["error"]["code"],
            json!(-32602),
            "bad case {idx} must be rejected with -32602, got: {resp}"
        );
    }

    drop(writer);
    let _ = handle.await;
}

#[tokio::test]
async fn mcp_serve_io_recovers_from_oversized_frame_and_continues_serving_ping() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: false,
            ..Default::default()
        })
        .unwrap(),
    );
    let (mut writer, mut reader, handle) = spawn_mcp(ctx);

    // Send a > 4 MiB line directly followed by a valid ping.
    let mut huge_line = vec![b'a'; 4 * 1024 * 1024 + 512];
    huge_line.push(b'\n');
    writer.write_all(&huge_line).await.unwrap();
    writer.flush().await.unwrap();

    let mut err_line = String::new();
    let n = reader.read_line(&mut err_line).await.unwrap();
    assert!(n > 0);
    let err_val: Value = serde_json::from_str(err_line.trim()).unwrap();
    assert_eq!(err_val["error"]["code"], json!(-32600));

    // Invalid UTF-8 line must return JSON-RPC -32700 without terminating serve_io.
    writer.write_all(&[0xff, 0xfe, b'\n']).await.unwrap();
    writer.flush().await.unwrap();
    let mut utf8_err_line = String::new();
    let n_utf8 = reader.read_line(&mut utf8_err_line).await.unwrap();
    assert!(n_utf8 > 0);
    let utf8_err_val: Value = serde_json::from_str(utf8_err_line.trim()).unwrap();
    assert_eq!(utf8_err_val["error"]["code"], json!(-32700));

    // Server loop MUST remain alive and answer a subsequent ping cleanly.
    let ping_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({ "jsonrpc": "2.0", "id": 99, "method": "ping" }),
    )
    .await;
    assert_eq!(ping_resp["id"], json!(99));
    assert_eq!(ping_resp["result"], json!({}));

    drop(writer);
    let _ = handle.await;
}

#[test]
fn linux_cef_parity_contracts_in_renderer_c_and_installer_script() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let linux_c = std::fs::read_to_string(manifest.join("cef/renderer_linux.c")).unwrap();
    assert!(
        !linux_c.contains("--use-fake-ui-for-media-stream"),
        "Linux CEF renderer must not pass --use-fake-ui-for-media-stream"
    );
    assert!(
        linux_c.contains("pleb-helper not found or not executable"),
        "Linux CEF renderer must fail loud when pleb-helper is absent"
    );
    assert!(
        !linux_c.contains("--no-sandbox"),
        "Linux CEF renderer must not pass --no-sandbox"
    );
    assert!(
        !linux_c.contains("--in-process-gpu"),
        "Linux CEF renderer must not pass --in-process-gpu"
    );
    assert!(
        linux_c.contains("settings.no_sandbox = 0"),
        "Linux CEF renderer must keep settings.no_sandbox = 0"
    );
    assert!(
        !linux_c.contains("readlink(\"/proc/self/exe\", exe_path"),
        "Linux CEF renderer must not silently fall back to pleb-renderer as browser_subprocess_path"
    );

    let installer = std::fs::read_to_string(manifest.join("scripts/install-cef-linux.sh")).unwrap();
    for required in [
        "pleb-helper",
        "libcef.so",
        "icudtl.dat",
        "resources.pak",
        "PLEB_RENDERER_PROTOCOL=",
        "PLEB_RENDERER_SANDBOX=",
        "PLEB_RENDERER_POLICY=",
    ] {
        assert!(
            installer.contains(required),
            "install-cef-linux.sh readiness check missing: {required}"
        );
    }

    let syntax = std::process::Command::new("bash")
        .args([
            "-n",
            manifest
                .join("scripts/install-cef-linux.sh")
                .to_str()
                .unwrap(),
        ])
        .status()
        .unwrap();
    assert!(syntax.success(), "install-cef-linux.sh must pass bash -n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hardening_mcp_wire_budget_inline_pdf_mention_base_href_and_exec_artifact() {
    let dir = TempStateDir::new();
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: false,
            allow_local_mcp_batch_for_tests: true,
            pdf_worker_executable: Some(PathBuf::from(env!("CARGO_BIN_EXE_pleb"))),
            ..Default::default()
        })
        .unwrap(),
    );

    // 1. Inline HTML/JSON mentioning `%PDF-1.7` is accepted, and omitted `url` ignores document `<base href>`.
    let (mut writer, mut reader, handle) = spawn_mcp(ctx);
    let html_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 201,
            "method": "tools/call",
            "params": {
                "name": "pleb_extract",
                "arguments": {
                    "content": "<html><head><base href=\"https://evil.example/prefix/\"><title>Magic Note</title></head><body><main><p>PDF headers begin with %PDF-1.7 magic.</p><a href=\"docs/local.html\">Local</a></main></body></html>"
                }
            }
        }),
    )
    .await;
    assert_eq!(html_resp["result"]["isError"], json!(false));
    let html_text = html_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(html_text.contains("%PDF-1.7"));
    assert!(
        html_text.contains("(docs/local.html)") && !html_text.contains("evil.example"),
        "omitted url must preserve relative links verbatim even with <base href>, got:\n{html_text}"
    );

    // 2. Inline JSON with `.json` URL infers application/json automatically.
    let json_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 202,
            "method": "tools/call",
            "params": {
                "name": "pleb_extract",
                "arguments": {
                    "url": "https://api.example.com/status.json",
                    "content": "{\"service\":\"pleb\",\"note\":\"mentions %PDF-1.4 safely\"}"
                }
            }
        }),
    )
    .await;
    assert_eq!(json_resp["result"]["isError"], json!(false));
    let json_text = json_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        json_text.contains("- Format: JSON") && json_text.contains("pleb"),
        "expected .json URL inference to project JSON, got:\n{json_text}"
    );

    // 3. Owner-executable staged artifact (0o700) is rejected on Unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let artifacts_dir = dir.path().join("artifacts");
        std::fs::create_dir_all(&artifacts_dir).unwrap();
        std::fs::set_permissions(&artifacts_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let exec_file = artifacts_dir.join("exec.html");
        std::fs::write(&exec_file, "<html><body><p>exec</p></body></html>").unwrap();
        std::fs::set_permissions(&exec_file, std::fs::Permissions::from_mode(0o700)).unwrap();
        let exec_resp = send_rpc(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0",
                "id": 203,
                "method": "tools/call",
                "params": {
                    "name": "pleb_extract",
                    "arguments": { "artifact_path": "exec.html" }
                }
            }),
        )
        .await;
        assert_eq!(
            exec_resp["error"]["code"],
            json!(-32602),
            "owner-executable artifact (0o700) must be rejected"
        );
    }

    // 4. Heavily JSON-escaped batch output stays <= 256 KiB AFTER JSON-RPC serialization and preserves all items.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let escaped_chunk = "\"\\🚀🚀🚀\n".repeat(7_000);
    let escaped_html = format!("<html><body><main><pre>{escaped_chunk}</pre></main></body></html>");
    let inventory = large_discovery_document(false);
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let escaped_html = escaped_html.clone();
            let inventory = inventory.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let len = stream.read(&mut buf).await.unwrap_or(0);
                let body = if buf[..len].starts_with(b"GET /inventory ") {
                    inventory
                } else {
                    escaped_html
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(body.as_bytes()).await;
            });
        }
    });

    let urls: Vec<String> = (1..=10)
        .map(|i| format!("http://127.0.0.1:{}/esc-{i}", addr.port()))
        .collect();
    let initialize = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1.0"}},
        }),
    )
    .await;
    assert_eq!(initialize["result"]["protocolVersion"], "2025-06-18");
    let (wire_bytes, batch_resp) = send_rpc_with_wire_size(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": r#""\id"#.repeat(160),
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "urls": urls,
                    "render": "cronet"
                }
            }
        }),
    )
    .await;
    assert!(
        wire_bytes <= 256 * 1024,
        "serialized JSON-RPC batch response exceeded 256 KiB: {wire_bytes}"
    );
    let batch = &batch_resp["result"]["structuredContent"];
    assert_eq!(batch["truncated"], true);
    assert_eq!(batch["succeeded"], 10);
    let batch_text = batch_resp["result"]["content"][0]["text"].as_str().unwrap();
    let chapters: Vec<_> = batch_text.split("\n\n---\n").skip(1).collect();
    let items = batch["items"].as_array().unwrap();
    assert_eq!(chapters.len(), items.len());
    assert_eq!(items.len(), 10);
    for (index, (item, chapter)) in items.iter().zip(chapters).enumerate() {
        let (header, body) = chapter.split_once("\n\n").unwrap();
        assert!(header.contains(&format!("## [{}/10]", index + 1)));
        assert!(header.contains(&format!("Bytes: {} |", body.len())));
        assert!(header.contains("Truncated: true"));
        assert!(body.contains("[... truncated"), "{body}");
        assert_eq!(item["index"], index);
        assert_eq!(item["content_bytes"], body.len());
        assert_eq!(item["truncated"], true);
        let offset = header
            .lines()
            .find_map(|line| line.strip_prefix("Next-Offset: "))
            .unwrap();
        assert_eq!(item["next_offset"], offset.parse::<usize>().unwrap());
    }

    let (wire_bytes, inventory_response) = send_rpc_with_wire_size(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0", "id": 210, "method": "tools/call",
            "params": {"name": "pleb_fetch", "arguments": {"render": "cronet", "requests": [
                {"url": format!("http://{addr}/inventory"), "outline": true},
                {"url": format!("http://{addr}/inventory"), "focus": "Inventory"}
            ]}}
        }),
    )
    .await;
    assert!(wire_bytes <= MAX_MCP_BATCH_RESPONSE_BYTES);
    let items = inventory_response["result"]["structuredContent"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(items.len(), 2);
    let mut trimmed = false;
    for item in items {
        assert_eq!(item["ok"], true);
        assert_eq!(item["content_bytes"], 0);
        assert_eq!(item["truncated"], true);
        assert!(item.get("next_offset").is_none());
        let count = item["omitted_resources"].as_u64().unwrap_or(0) as usize;
        assert_eq!(
            item["resources"].as_array().unwrap().len() + count,
            DISCOVERY_RESOURCE_COUNT
        );
        trimmed |= count > 0;
    }
    assert!(trimmed);
    let text = inventory_response["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(!text.contains("Next-Offset:"));

    // 5. BOM-prefixed inline %PDF-1.4 with explicit text/plain must still be rejected (-32602).
    let bom_pdf_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 205,
            "method": "tools/call",
            "params": {
                "name": "pleb_extract",
                "arguments": {
                    "content": "\u{FEFF}%PDF-1.4\n1 0 obj\n<<>>\nendobj\n",
                    "content_type": "text/plain"
                }
            }
        }),
    )
    .await;
    assert_eq!(
        bom_pdf_resp["error"]["code"],
        json!(-32602),
        "BOM-prefixed inline PDF must be rejected even with text/plain: {bom_pdf_resp}"
    );

    // 6. Non-zero offset batch continuation advances forward (never backward to 0 + slice).
    let offset_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 206,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "urls": [format!("http://127.0.0.1:{}/esc-1", addr.port())],
                    "render": "cronet",
                    "offset": 500,
                    "max_bytes": 100
                }
            }
        }),
    )
    .await;
    let offset_text = offset_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let next_off: usize = offset_text
        .lines()
        .find_map(|l| l.strip_prefix("Next-Offset: "))
        .expect("expected Next-Offset on truncated batch slice")
        .trim()
        .parse()
        .unwrap();
    assert!(
        next_off > 500,
        "batch Next-Offset with offset=500 must advance past 500, got {next_off} in:\n{offset_text}"
    );

    // 7. Oversized JSON-RPC id is rejected at the request boundary with bounded id:null (-32600).
    let giant_id = "I".repeat(256 * 1024);
    let giant_id_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": giant_id,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "urls": [format!("http://127.0.0.1:{}/esc-1", addr.port())],
                    "render": "cronet"
                }
            }
        }),
    )
    .await;
    assert_eq!(
        giant_id_resp["error"]["code"],
        json!(-32600),
        "oversized JSON-RPC id must be rejected at request boundary with -32600: {giant_id_resp}"
    );
    assert_eq!(giant_id_resp["id"], Value::Null);
    assert!(
        serde_json::to_vec(&giant_id_resp).unwrap().len() <= 512,
        "oversized id rejection line must stay strictly bounded"
    );

    // 8. Truncating a Markdown batch item mid-code-fence closes the fence cleanly so
    // subsequent batch items are never swallowed into the code block.
    let fence_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 208,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "urls": [
                        format!("http://127.0.0.1:{}/esc-1", addr.port()),
                        format!("http://127.0.0.1:{}/esc-2", addr.port())
                    ],
                    "render": "cronet",
                    "max_bytes": 60
                }
            }
        }),
    )
    .await;
    let fence_text = fence_resp["result"]["content"][0]["text"].as_str().unwrap();
    let fence_count = fence_text
        .lines()
        .filter(|l| l.trim_start().starts_with("```"))
        .count();
    assert_eq!(
        fence_count % 2,
        0,
        "truncated Markdown batch items must close open fences evenly (found {fence_count}):\n{fence_text}"
    );
    assert!(
        fence_text.contains("## [2/2]"),
        "second batch item header must remain visible outside code fences"
    );

    server.abort();
    drop(writer);
    let _ = handle.await;
}

#[tokio::test]
async fn wave4_cli_mcp_crawl_map_parity_and_focused_4k_budget_recovery() {
    let mut long_guide = String::from(
        "<!doctype html><html><head><title>Burst Guide</title></head><body><main><h1>Burst Guide</h1>",
    );
    for idx in 1..=7 {
        long_guide.push_str(&format!(
            "<h2>Section {idx}: General Overview</h2><p>{}</p>",
            format!("Routine configuration notes for section {idx}. ").repeat(35)
        ));
    }
    long_guide.push_str(
        "<h2>Section 8: Burst Quota Recovery</h2>\
         <p>Governing burst recovery token: BURST-RECOVERY-TOKEN=5512 with jittered retry.</p>\
         </main></body></html>",
    );
    let long_guide = Arc::new(long_guide);
    let pdf_bytes = Arc::new(build_minimal_text_pdf(&[
        "Overview page one.",
        "Page two burst recovery SLA: PDF-SLA-MARKER=9903.",
    ]));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let guide_srv = Arc::clone(&long_guide);
    let pdf_srv = Arc::clone(&pdf_bytes);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let guide_srv = Arc::clone(&guide_srv);
            let pdf_srv = Arc::clone(&pdf_srv);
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
                let ok_resp = |ct: &str, body: &[u8]| -> Vec<u8> {
                    let mut out = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nCache-Control: public, max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(body);
                    out
                };
                let resp = match path {
                    "/index" => ok_resp(
                        "text/html; charset=utf-8",
                        b"<!doctype html><html><head><title>Docs Index</title></head><body><main>\
                          <h1>Docs Index</h1>\
                          <p>Start here for burst recovery limits and metrics.</p>\
                          <a href=\"/long-guide\">Burst Guide</a>\
                          <a href=\"/spec.pdf\">SLA PDF</a>\
                          <a href=\"/metrics.csv\">Burst Metrics CSV</a>\
                          <a href=\"/broken-child\">Broken Child</a>\
                          </main></body></html>",
                    ),
                    "/peer-index" => ok_resp(
                        "text/html",
                        br#"<main><h1>Billing</h1><p>Compare the policy manuals.</p>
                        <p><a href="/peer/one">Refund window</a></p>
                        <p><a href="/peer/two">Refund window</a></p></main>"#,
                    ),
                    "/peer/one" => ok_resp("text/html", b"<h1>Refund window 1 April 2025</h1><p>Read our guide.</p><p>Claims expire after 14 days. Excludes gift cards.</p>"),
                    "/peer/two" => ok_resp("text/html", b"<h1>Refund window 2025-04-01</h1><p>Please note. Claims expire in 30 days. Excludes transfers.</p>"),
                    "/docs/start" => ok_resp(
                        "text/html",
                        br#"<main><h1>Manual</h1><p><a href="/docs/editions">All policies</a></p></main>"#,
                    ),
                    "/docs/editions" => ok_resp(
                        "text/html",
                        br#"<main><h1>Manual</h1><p>Choose a policy.</p>
                           <p><a href="/docs/81">Refund window</a></p>
                           <p><a href="/docs/81#notes">Refund window</a></p>
                           <p><a href="/docs/13">Refund window</a></p>
                           <p><a href="/outside">Refund window v3.2</a></p></main>"#,
                    ),
                    "/docs/81" => ok_resp("text/html", b"<h1>Refund window v3.1</h1><p>Claims expire in 30 days. See v3.2 for the new rules.</p>"),
                    "/docs/13" => ok_resp("text/html", b"<h1>Refund window v3.2</h1><p>Claims expire in 14 days. Excludes gift cards.</p>"),
                    "/focus-index" => ok_resp(
                        "text/html; charset=utf-8",
                        br#"<main><h1>Guide index</h1><p>Choose a topic for further information.</p>
                           <p><a href="/broken-child">Older release</a></p>
                           <p><a href="/long-guide">Burst recovery</a></p></main>"#,
                    ),
                    "/long-guide" => ok_resp("text/html; charset=utf-8", guide_srv.as_bytes()),
                    "/spec.pdf" => ok_resp("application/pdf", &pdf_srv),
                    "/metrics.csv" => ok_resp(
                        "text/csv; charset=utf-8",
                        b"region,burst_recovery_p99_ms\nus-west,31\neu-central,47\n",
                    ),
                    _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 7\r\nConnection: close\r\n\r\nmissing".to_vec(),
                };
                let _ = socket.write_all(&resp).await;
            });
        }
    });

    let cli_state = TempStateDir::new();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");

    // 1. CLI `--json crawl` with Wave 4 flags (--focus, --max-attempts, --max-output-bytes, --include-leaves).
    let cli_crawl = tokio::process::Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args(["--state-dir"])
        .arg(cli_state.path())
        .args([
            "--json",
            "crawl",
            "--no-daemon",
            "--no-web-bot-auth",
            &format!("{base}/index"),
            "--depth",
            "1",
            "--max-pages",
            "10",
            "--max-attempts",
            "10",
            "--max-output-bytes",
            "16000",
            "--focus",
            "burst recovery",
            "--include-leaves",
            "--robots",
            "ignore",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        cli_crawl.status.success(),
        "cli crawl failed: {}",
        String::from_utf8_lossy(&cli_crawl.stderr)
    );
    let cli_crawl_json: Value = serde_json::from_slice(&cli_crawl.stdout).unwrap();
    assert_eq!(cli_crawl_json["stop_reason"], "frontier_exhausted");
    let cli_output_bytes = cli_crawl_json["output_bytes"].as_u64().unwrap() as usize;
    assert!(
        cli_output_bytes <= 16_000,
        "focused crawl must stay under 4,000-token (~16,000 byte) budget, got {cli_output_bytes}"
    );
    let cli_pages = cli_crawl_json["pages"].as_array().unwrap();
    assert_eq!(cli_pages.len(), 4);
    let guide_page = cli_pages
        .iter()
        .find(|p| p["url"].as_str().unwrap().ends_with("/long-guide"))
        .unwrap();
    assert!(
        guide_page["content"]
            .as_str()
            .unwrap()
            .contains("BURST-RECOVERY-TOKEN=5512"),
        "focused crawl must recover late Section 8 passage"
    );
    let pdf_page = cli_pages
        .iter()
        .find(|p| p["url"].as_str().unwrap().ends_with("/spec.pdf"))
        .unwrap();
    assert!(pdf_page["content"]
        .as_str()
        .unwrap()
        .contains("PDF-SLA-MARKER=9903"));
    let csv_page = cli_pages
        .iter()
        .find(|p| p["url"].as_str().unwrap().ends_with("/metrics.csv"))
        .unwrap();
    assert!(csv_page["content"].as_str().unwrap().contains("31"));
    assert_eq!(cli_crawl_json["failed_pages"].as_array().unwrap().len(), 1);
    assert_eq!(cli_crawl_json["failed_pages"][0]["kind"], "http_error");
    assert_eq!(
        cli_crawl_json["document_leaves"].as_array().unwrap().len(),
        2
    );

    // 2. CLI `--json map` with Wave 4 flags (--max-attempts, --no-cache).
    let cli_map = tokio::process::Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args(["--state-dir"])
        .arg(cli_state.path())
        .args([
            "--json",
            "map",
            "--no-daemon",
            "--no-web-bot-auth",
            &format!("{base}/index"),
            "--no-sitemap",
            "--max-attempts",
            "10",
            "--no-cache",
            "--robots",
            "ignore",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        cli_map.status.success(),
        "cli map failed: {}",
        String::from_utf8_lossy(&cli_map.stderr)
    );
    let cli_map_json: Value = serde_json::from_slice(&cli_map.stdout).unwrap();
    assert_eq!(cli_map_json["stop_reason"], "frontier_exhausted");
    assert_eq!(cli_map_json["failed_pages"].as_array().unwrap().len(), 1);
    assert_eq!(cli_map_json["document_leaves"].as_array().unwrap().len(), 2);

    // 3. MCP `pleb_crawl` and `pleb_map` parity + honest unavailable-evidence focus query.
    let mcp_state = TempStateDir::new();
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: mcp_state.path().to_path_buf(),
            use_daemon: false,
            allow_local_mcp_batch_for_tests: true,
            no_web_bot_auth: true,
            pdf_worker_executable: Some(PathBuf::from(pleb_bin)),
            ..Default::default()
        })
        .unwrap(),
    );
    let (mut writer, mut reader, handle) = spawn_mcp(ctx);

    let mcp_crawl = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 401,
            "method": "tools/call",
            "params": {
                "name": "pleb_crawl",
                "arguments": {
                    "url": format!("{base}/index"),
                    "depth": 1,
                    "max_pages": 10,
                    "max_attempts": 10,
                    "max_output_bytes": 16000,
                    "focus": "burst recovery",
                    "include_leaves": true,
                    "robots": "ignore"
                }
            }
        }),
    )
    .await;
    assert_eq!(mcp_crawl["result"]["isError"], false);
    let mcp_crawl_text = mcp_crawl["result"]["content"][0]["text"].as_str().unwrap();
    assert!(mcp_crawl_text.contains("Stop-Reason: frontier_exhausted"));
    assert!(mcp_crawl_text.contains("BURST-RECOVERY-TOKEN=5512"));
    assert!(mcp_crawl_text.contains("PDF-SLA-MARKER=9903"));
    assert!(mcp_crawl_text.contains("us-west"));
    assert!(mcp_crawl_text.contains("## Discovered Document Leaves"));
    assert!(mcp_crawl_text.contains("## Failed Pages"));
    assert!(mcp_crawl_text.contains("/broken-child (kind=http_error"));

    // Unavailable-evidence focus query must not fabricate non-existent terms.
    let mcp_unavail = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 402,
            "method": "tools/call",
            "params": {
                "name": "pleb_crawl",
                "arguments": {
                    "url": format!("{base}/index"),
                    "depth": 1,
                    "max_pages": 5,
                    "focus": "quantum entanglement teleportation protocol",
                    "robots": "ignore"
                }
            }
        }),
    )
    .await;
    let unavail_text = mcp_unavail["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(unavail_text.contains("Stop-Reason: frontier_exhausted"));
    assert!(!unavail_text.contains("quantum entanglement teleportation"));

    let mcp_map = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 403,
            "method": "tools/call",
            "params": {
                "name": "pleb_map",
                "arguments": {
                    "url": format!("{base}/index"),
                    "no_sitemap": true,
                    "max_attempts": 10,
                    "no_cache": true,
                    "robots": "ignore"
                }
            }
        }),
    )
    .await;
    assert_eq!(mcp_map["result"]["isError"], false);
    let mcp_map_text = mcp_map["result"]["content"][0]["text"].as_str().unwrap();
    assert!(mcp_map_text.contains("Stop-Reason: frontier_exhausted"));
    assert!(mcp_map_text.contains(&format!("{base}/long-guide")));
    assert!(mcp_map_text.contains("## Discovered Document Leaves"));
    assert!(mcp_map_text.contains("/spec.pdf"));
    assert!(mcp_map_text.contains("/metrics.csv"));
    assert!(mcp_map_text.contains("## Failed Pages"));
    assert!(mcp_map_text.contains("/broken-child (kind=http_error"));

    // A one-destination budget must reach the relevant link even when
    // a dead link appears first. Only the crawl should fetch the child.
    for (id, name, mut arguments, evidence) in [
        (
            404,
            "pleb_map",
            json!({"no_sitemap": true, "max_attempts": 1, "limit": 1}),
            "/long-guide",
        ),
        (
            405,
            "pleb_crawl",
            json!({"depth": 1, "max_attempts": 2, "max_pages": 2}),
            "BURST-RECOVERY-TOKEN=5512",
        ),
    ] {
        arguments["url"] = json!(format!("{base}/focus-index"));
        arguments["focus"] = json!("burst recovery");
        arguments["robots"] = json!("ignore");
        let response = send_rpc(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": name, "arguments": arguments},
            }),
        )
        .await;
        assert_eq!(response["result"]["isError"], false, "{response}");
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(evidence), "{name}: {text}");
        assert!(!text.contains("tied for the best focus score"));
        assert!(
            !text.contains("/broken-child (kind=http_error"),
            "{name}: {text}"
        );
    }

    let init = send_rpc(
        &mut writer,
        &mut reader,
        &initialize_request(406, "2025-06-18"),
    )
    .await;
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    for (id, name, mut arguments) in [
        (
            407,
            "pleb_map",
            json!({"no_sitemap": true, "max_attempts": 1, "limit": 1}),
        ),
        (
            408,
            "pleb_crawl",
            json!({"depth": 1, "max_attempts": 3, "max_pages": 3}),
        ),
    ] {
        arguments["url"] = json!(format!("{base}/docs/editions"));
        arguments["path_filter"] = json!("/docs/");
        arguments["focus"] = json!("Refund window v3.2");
        arguments["robots"] = json!("ignore");
        let response = send_rpc(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            }),
        )
        .await;
        let result = &response["result"];
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("2 destinations tied"), "{response}");
        let data = &result["structuredContent"];
        assert_eq!(data["focus_tie"]["candidates"], 2, "{response}");
        assert_eq!(data["focus_tie"]["matched_terms"], 2);
        if name == "pleb_map" {
            assert_eq!(data["urls"].as_array().unwrap().len(), 1);
            assert_eq!(data["pages_attempted"], 1);
        } else {
            assert_eq!(data["focus_tie"]["depth"], 1);
            assert_eq!(
                data["pages"][1]["focus_outcome"], "edition_conflict",
                "{response}"
            );
            assert_eq!(data["pages"][2]["focus_outcome"], "ranked");
            assert!(text.contains("14 days. Excludes gift cards."));
            assert!(text.contains("different version"));
        }
    }

    // One earlier index URL must not crowd the second edition out of a two-slot list.
    let nested = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0", "id": 409, "method": "tools/call",
            "params": {"name": "pleb_map", "arguments": {
                "url": format!("{base}/docs/start"), "path_filter": "/docs/",
                "focus": "Refund window v3.2", "no_sitemap": true, "robots": "ignore",
                "limit": 2, "max_attempts": 2
            }}
        }),
    )
    .await;
    let data = &nested["result"]["structuredContent"];
    assert_eq!(data["focus_tie"]["candidates"], 2, "{nested}");
    assert_eq!(
        data["urls"],
        json!([format!("{base}/docs/81"), format!("{base}/docs/13")])
    );

    // Peer positions include failures in batches and the seed in crawls.
    for (name, mut arguments, field) in [
        (
            "pleb_fetch",
            json!({"urls": [format!("{base}/broken-child"), format!("{base}/peer/one"), format!("{base}/peer/two")]}),
            "items",
        ),
        (
            "pleb_crawl",
            json!({"url": format!("{base}/peer-index"), "depth": 1, "max_attempts": 3, "max_pages": 3, "robots": "ignore"}),
            "pages",
        ),
    ] {
        arguments["focus"] = json!("Refund window 2025-04-01");
        let response = send_rpc(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0", "id": 410, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            }),
        )
        .await;
        let result = &response["result"];
        let rows = &result["structuredContent"][field];
        assert!(rows[0].get("claim_conflict").is_none());
        let span = |index| {
            let (prefix, statement) = if index == 1 {
                (
                    "# Refund window 1 April 2025\n\nRead our guide.\n\n",
                    "Claims expire after 14 days.",
                )
            } else {
                (
                    "# Refund window 2025-04-01\n\nPlease note. ",
                    "Claims expire in 30 days.",
                )
            };
            assert!(result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(&format!("{prefix}{statement}")));
            [prefix.len(), prefix.len() + statement.len()]
        };
        for (index, peer) in [(1, 2), (2, 1)] {
            assert_eq!(
                rows[index]["claim_conflict"],
                json!({"peer_index": peer, "kind": "quantity", "span": span(index), "peer_span": span(peer)}),
                "{response}"
            );
            assert_eq!(rows[index]["focus_outcome"], "ranked");
            assert_eq!(rows[index]["acquired_sha256"].as_str().unwrap().len(), 64);
        }
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Possible claim conflict"));
        assert!(text.contains("14 days. Excludes gift cards."));
        assert!(text.contains("30 days. Excludes transfers."));
    }

    server.abort();
    drop(writer);
    let _ = handle.await;
}

#[tokio::test]
async fn wave4_mcp_crawl_map_256kib_wire_cap_and_search_parity() {
    // 1. Spawn a local server with 35 heavy Unicode/escaped/fenced pages + 5,000-URL sitemap + mock SearXNG JSON.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let base_srv = base.clone();
    let native = Arc::new(
        (0..800)
            .map(|i| format!("{i:05} \"quoted\" evidence line\n"))
            .collect::<String>(),
    );
    let native_for_server = Arc::clone(&native);
    let common_query = "q".repeat(700);
    let query_for_server = common_query.clone();

    let mut heavy_sitemap = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">"#,
    );
    for idx in 0..5000 {
        heavy_sitemap.push_str(&format!(
            "<url><loc>{base}/docs/section-{idx:04}/long-segment-with-unicode-日本語-and-quotes-path-{idx:04}-padding-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa</loc></url>"
        ));
    }
    heavy_sitemap.push_str("</urlset>");
    let heavy_sitemap = Arc::new(heavy_sitemap);

    let mut crawl_hub = String::from(
        "<html><head><title>Heavy Hub</title></head><body><main><a href=\"/missing-fail\">Missing</a><a href=\"/unclosed\">Unclosed</a><a href=\"/native\">Native</a>",
    );
    for idx in 0..35 {
        crawl_hub.push_str(&format!("<a href=\"/heavy-{idx:02}\">Heavy {idx}</a>"));
    }
    crawl_hub.push_str("</main></body></html>");
    let crawl_hub = Arc::new(crawl_hub);

    let heavy_page_body = Arc::new(format!(
        "<html><head><title>Heavy \"Escaped\" \\Page\\ 日本語🚀</title></head><body><main>\
         <h1>Heavy \"Escaped\" Section</h1><pre><code class=\"language-json\">{}\n</code></pre>\
         </main></body></html>",
        "{\"k\":\"\\\"value\\\\日本語🚀\\\"\"}\n".repeat(320)
    ));

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let sm = Arc::clone(&heavy_sitemap);
            let hub = Arc::clone(&crawl_hub);
            let heavy = Arc::clone(&heavy_page_body);
            let base_s = base_srv.clone();
            let native = Arc::clone(&native_for_server);
            let query = query_for_server.clone();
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
                let ok = |ct: &str, body: &[u8]| -> Vec<u8> {
                    let mut out = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(body);
                    out
                };
                let resp = if path == "/robots.txt" {
                    // Exercise the full crawl without spacing out loopback requests.
                    ok(
                        "text/plain",
                        b"User-agent: *\nDisallow: /blocked\nCrawl-delay: 0",
                    )
                } else if path == "/unclosed" {
                    ok(
                        "text/markdown",
                        b"# Short native Markdown\n\n```text\nUnclosed example\n",
                    )
                } else if path == "/native" {
                    ok("text/markdown", native.as_bytes())
                } else if path == "/identity-hub" {
                    ok("text/html", format!("<main><a href='/dataset?key={query}&amp;part=one'>One</a><a href='/dataset?key={query}&amp;part=two'>Two</a></main>").as_bytes())
                } else if path.starts_with("/dataset?") {
                    ok("text/markdown", path.as_bytes())
                } else if path == "/sitemap.xml" {
                    ok("application/xml", sm.as_bytes())
                } else if path == "/heavy-hub" {
                    ok("text/html; charset=utf-8", hub.as_bytes())
                } else if path.starts_with("/heavy-") {
                    ok("text/html; charset=utf-8", heavy.as_bytes())
                } else if path.starts_with("/search?") {
                    let payload = json!({
                        "results": [
                            {
                                "title": "First Result",
                                "url": format!("{base_s}/r1"),
                                "content": "Primary snippet one."
                            },
                            {
                                "title": "Second Result",
                                "url": format!("{base_s}/r2"),
                                "content": "Primary snippet two."
                            }
                        ]
                    })
                    .to_string();
                    ok("application/json", payload.as_bytes())
                } else {
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 7\r\nConnection: close\r\n\r\nmissing".to_vec()
                };
                let _ = socket.write_all(&resp).await;
            });
        }
    });

    let dir = TempStateDir::new();
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: false,
            allow_local_mcp_batch_for_tests: true,
            no_web_bot_auth: true,
            ..Default::default()
        })
        .unwrap(),
    );
    let (mut writer, mut reader, handle) = spawn_mcp(ctx);

    // 2. Verify `tools/list` exposes Wave 4 parameters on pleb_crawl, pleb_map, and pleb_search.
    let list_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({ "jsonrpc": "2.0", "id": 500, "method": "tools/list", "params": {} }),
    )
    .await;
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    let find_props = |name: &str| {
        tools.iter().find(|t| t["name"] == name).unwrap()["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .clone()
    };
    let crawl_props = find_props("pleb_crawl");
    for key in [
        "focus",
        "max_attempts",
        "max_output_bytes",
        "no_cache",
        "include_leaves",
    ] {
        assert!(crawl_props.contains_key(key), "pleb_crawl missing {key}");
    }
    let map_props = find_props("pleb_map");
    for key in ["max_attempts", "no_cache"] {
        assert!(map_props.contains_key(key), "pleb_map missing {key}");
    }
    let search_props = find_props("pleb_search");
    for key in ["urls_only", "extra_snippets"] {
        assert!(search_props.contains_key(key), "pleb_search missing {key}");
    }
    assert!(
        find_props("pleb_fetch").contains_key("outline"),
        "pleb_fetch missing outline"
    );
    assert!(
        find_props("pleb_extract").contains_key("outline"),
        "pleb_extract missing outline"
    );

    let initialize = initialize_request(0, "2025-06-18");
    let init = send_rpc(&mut writer, &mut reader, &initialize).await;
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");

    // 3. `pleb_crawl` under heavy escaping + Unicode + near-ceiling caller ID stays strictly <= 256 KiB on the wire.
    let large_id = r#""\id"#.repeat(160);
    let (crawl_wire_len, crawl_resp) = send_rpc_with_wire_size(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": large_id,
            "method": "tools/call",
            "params": {
                "name": "pleb_crawl",
                "arguments": {
                    "url": format!("{base}/heavy-hub"),
                    "depth": 1,
                    "max_pages": 38,
                    "scope": "full",
                    "robots": "respect"
                }
            }
        }),
    )
    .await;
    assert!(
        crawl_wire_len <= MAX_MCP_BATCH_RESPONSE_BYTES,
        "pleb_crawl serialized wire envelope {crawl_wire_len} exceeded {MAX_MCP_BATCH_RESPONSE_BYTES}"
    );
    assert_eq!(crawl_resp["result"]["isError"], false);
    let crawl_text = crawl_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(crawl_text.contains("Stop-Reason:"));
    assert!(crawl_text.contains("## Failed Pages"));
    let crawl = &crawl_resp["result"]["structuredContent"];
    assert_eq!(crawl["truncated"], true);
    let pages = crawl["pages"].as_array().unwrap();
    assert!(!pages.is_empty());
    let chapters = crawl_text.split("\n\n---\n").skip(1).collect::<Vec<_>>();
    assert_eq!(chapters.len(), pages.len());
    for (chapter, page) in chapters.iter().zip(pages) {
        let header = chapter.split_once("\n\n").unwrap().0;
        assert!(header
            .lines()
            .next()
            .unwrap()
            .ends_with(page["url"].as_str().unwrap()));
        let bytes = header
            .lines()
            .find_map(|line| line.split_once(" | Bytes: "))
            .unwrap()
            .1;
        assert_eq!(page["content_bytes"], bytes.parse::<usize>().unwrap());
        assert!(page.get("content").is_none());
    }
    let mut fence_open = false;
    for line in crawl_text.lines() {
        if line.starts_with("```") {
            fence_open = !fence_open;
        } else if line.starts_with("## [") {
            assert!(
                !fence_open,
                "page header inside the preceding page's code fence"
            );
        }
    }
    assert!(!fence_open);

    let native_page = crawl_text
        .split("\n---\n")
        .find(|section| {
            section
                .lines()
                .next()
                .is_some_and(|line| line.ends_with("/native"))
        })
        .unwrap();
    let hint = native_page
        .lines()
        .find_map(|line| line.strip_prefix("Next-Offset: "))
        .unwrap();
    assert!(hint.contains("scope=full"));
    let offset: usize = hint.split_whitespace().next().unwrap().parse().unwrap();
    assert!(
        (1..10_000).contains(&offset),
        "expected an actual wire cut: {offset}"
    );
    let expected = &native[offset..offset + 50];
    assert!(!native_page.contains(expected));
    let follow = send_rpc(&mut writer, &mut reader, &json!({
        "jsonrpc": "2.0", "id": 505, "method": "tools/call",
        "params": {"name": "pleb_fetch", "arguments": {"url": format!("{base}/native"), "offset": offset, "scope": "full"}}
    })).await;
    let follow_text = follow["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        follow_text.contains(expected),
        "follow-up lost source bytes at {offset}"
    );

    for tool in ["pleb_crawl", "pleb_map"] {
        let mut arguments = json!({"url": format!("{base}/identity-hub")});
        if tool == "pleb_map" {
            arguments["no_sitemap"] = json!(true);
        }
        let identities = send_rpc(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0", "id": 506, "method": "tools/call",
                "params": {"name": tool, "arguments": arguments}
            }),
        )
        .await;
        let text = identities["result"]["content"][0]["text"].as_str().unwrap();
        for part in ["one", "two"] {
            let url = format!("{base}/dataset?key={common_query}&part={part}");
            let metadata = &identities["result"]["structuredContent"];
            assert_eq!(text.contains(&url), tool == "pleb_crawl");
            if tool == "pleb_crawl" {
                assert!(metadata["pages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|page| page["url"] == url));
            } else {
                assert!(metadata["urls"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| entry == &url));
            }
            let follow = send_rpc(
                &mut writer,
                &mut reader,
                &json!({
                    "jsonrpc": "2.0", "id": 507, "method": "tools/call",
                    "params": {"name": "pleb_fetch", "arguments": {"url": url, "source": "literal"}}
                }),
            )
            .await;
            assert_eq!(follow["result"]["isError"], false);
            assert!(follow["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(&format!("&part={part}")));
        }
    }

    let long_value = "🚀".repeat(135_000);
    for (id, args) in [
        (508, json!({"url": format!("{base}/blocked/{long_value}")})),
        (
            509,
            json!({"url": format!("{base}/heavy-hub"), "scope": long_value}),
        ),
    ] {
        let (wire_bytes, response) = send_rpc_with_wire_size(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": "pleb_crawl", "arguments": args}
            }),
        )
        .await;
        assert!(wire_bytes <= MAX_MCP_BATCH_RESPONSE_BYTES);
        assert_eq!(response["id"], id);
        assert_eq!(response["jsonrpc"], "2.0");
        if id == 508 {
            assert_eq!(response["result"]["isError"], true);
            let result = &response["result"];
            let payload = &result["structuredContent"];
            assert_eq!(payload["kind"], "robots_disallowed");
            assert!(payload.get("exit_code").is_none());
            let text = result["content"][0]["text"].as_str().unwrap();
            for key in ["kind", "error", "hint"] {
                let value = payload[key].as_str().unwrap();
                assert!(!value.is_empty() && text.contains(value), "{key}");
            }
            assert!(!text.starts_with('{'));
            assert!(payload["error"].as_str().unwrap().ends_with('…'));
        } else {
            assert_eq!(response["error"]["code"], -32602);
            assert!(response["error"]["message"]
                .as_str()
                .unwrap()
                .ends_with('…'));
        }
    }

    // 4. `pleb_map` over 5,000 long URLs + large caller ID stays strictly <= 256 KiB on the wire.
    let (map_wire_len, map_resp) = send_rpc_with_wire_size(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": large_id,
            "method": "tools/call",
            "params": {
                "name": "pleb_map",
                "arguments": {
                    "url": format!("{base}/heavy-hub"),
                    "limit": 5000,
                                        "max_attempts": 1,
                    "robots": "ignore"
                }
            }
        }),
    )
    .await;
    assert!(
        map_wire_len <= MAX_MCP_BATCH_RESPONSE_BYTES,
        "pleb_map serialized wire envelope {map_wire_len} exceeded {MAX_MCP_BATCH_RESPONSE_BYTES}"
    );
    assert_eq!(map_resp["result"]["isError"], false);
    let map_text = map_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(map_text.contains("Stop-Reason:"));
    assert!(map_text.contains("omitted for 256 KiB MCP wire limit"));
    let map = &map_resp["result"]["structuredContent"];
    let retained = map["urls"].as_array().unwrap();
    assert_eq!(map["total_urls"], 5000);
    assert_eq!(map["truncated"], true);
    assert!(map["wire_omitted_urls"].as_u64().unwrap() > 0);
    assert_eq!(map["wire_omitted_urls"], 5000 - retained.len());
    assert_eq!(map["seed_url"], format!("{base}/heavy-hub"));
    assert!(!retained.is_empty());
    for url in retained {
        let url = url.as_str().unwrap();
        assert!(
            url.ends_with("padding-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert!(!map_text.contains(url));
    }

    let legacy_init = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0", "id": 510, "method": "initialize",
            "params": {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "test", "version": "1.0"}},
        }),
    )
    .await;
    assert_eq!(legacy_init["result"]["protocolVersion"], "2025-03-26");
    let legacy_map = send_rpc(&mut writer, &mut reader, &json!({
        "jsonrpc": "2.0", "id": 511, "method": "tools/call",
        "params": {"name": "pleb_map", "arguments": {"url": format!("{base}/identity-hub"), "no_sitemap": true}},
    })).await;
    assert!(legacy_map["result"].get("structuredContent").is_none());
    assert!(legacy_map["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains(&format!("{base}/dataset?key={common_query}&part=one")));

    // Run search in a separate process to pin the mock endpoint without mutating shared environment.
    let mut search_mcp = tokio::process::Command::new(env!("CARGO_BIN_EXE_pleb"))
        .args([
            "--state-dir",
            dir.path().to_str().unwrap(),
            "mcp",
            "--no-daemon",
        ])
        .env("SEARXNG_URL", &base)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut search_writer = search_mcp.stdin.take().unwrap();
    let mut search_reader = BufReader::new(search_mcp.stdout.take().unwrap());
    let init = send_rpc(&mut search_writer, &mut search_reader, &initialize).await;
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    for urls_only in [true, false] {
        let response = send_rpc(&mut search_writer, &mut search_reader, &json!({
            "jsonrpc": "2.0", "id": 503, "method": "tools/call",
            "params": {"name": "pleb_search", "arguments": {
                "query": "rust async", "provider": "searxng", "urls_only": urls_only, "extra_snippets": true
            }}
        })).await;
        assert_eq!(response["result"]["isError"], false);
        let output = response["result"]["content"][0]["text"].as_str().unwrap();
        let metadata = &response["result"]["structuredContent"];
        if urls_only {
            assert_eq!(output.trim(), format!("{base}/r1\n{base}/r2"));
            assert_eq!(
                metadata["urls"],
                json!([format!("{base}/r1"), format!("{base}/r2")])
            );
            assert!(metadata.get("results").is_none());
            assert!(!metadata.to_string().contains("snippet"));
        } else {
            assert_eq!(metadata["results"][0]["snippet"], "Primary snippet one.");
            assert!(output.contains("Primary snippet one."));
            assert!(output.contains("Primary snippet two."));
        }
    }
    drop(search_writer);
    assert!(search_mcp.wait().await.unwrap().success());

    server.abort();
    drop(writer);
    let _ = handle.await;
}

#[tokio::test]
async fn negotiated_extract_bounds_large_resource_and_tool_metadata() {
    use pleb::mcp::{MAX_MCP_DOCUMENT_OUTPUT_BYTES, MAX_MCP_SINGLE_STRUCTURED_BYTES};

    let dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().into(),
            use_daemon: false,
            cef_renderer_executable: Some(dir.path().join("missing-cef")),
            ..Default::default()
        })
        .unwrap(),
    );
    let (mut writer, mut reader, mcp) = spawn_mcp(ctx);
    send_rpc(
        &mut writer,
        &mut reader,
        &initialize_request(1, "2025-06-18"),
    )
    .await;

    let document = large_discovery_document(false);
    let response = send_rpc(&mut writer, &mut reader, &json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "pleb_extract", "arguments": {
            "url": "https://example.com/inventory", "content_type": "text/html", "content": document,
        }},
    })).await;
    let result = &response["result"];
    assert_eq!(result["isError"], false);
    let metadata = &result["structuredContent"];
    assert!(serde_json::to_vec(metadata).unwrap().len() <= MAX_MCP_SINGLE_STRUCTURED_BYTES);
    let retained = metadata["resources"].as_array().unwrap().len();
    assert!(retained < DISCOVERY_RESOURCE_COUNT);
    assert_eq!(
        metadata["omitted_resources"],
        DISCOVERY_RESOURCE_COUNT - retained
    );
    let text = result["content"][0]["text"].as_str().unwrap();
    let (_, body) = text.split_once("\n\n").unwrap();
    assert_eq!(metadata["content_bytes"], body.len());
    assert!(body.len() <= MAX_MCP_DOCUMENT_OUTPUT_BYTES);
    assert!(body.contains("Distinct body text."));
    assert!(!metadata.to_string().contains("Distinct body text."));
    assert!(metadata.get("content").is_none());
    // A sections cue is sized with the inventory. Appending it after fitting
    // the discovery list can overflow the structured metadata budget.
    let inventory = large_discovery_document(true);
    let compact = send_rpc(&mut writer, &mut reader, &json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "pleb_extract", "arguments": {
            "url": "https://example.com/inventory", "content_type": "text/html", "content": inventory,
            "max_bytes":512, "compact":true
        }},
    })).await;
    let meta = &compact["result"]["structuredContent"];
    assert!(meta["sections_cue"].is_string());
    assert!(serde_json::to_vec(meta).unwrap().len() <= MAX_MCP_SINGLE_STRUCTURED_BYTES);
    assert_eq!(
        meta["omitted_resources"],
        DISCOVERY_RESOURCE_COUNT - meta["resources"].as_array().unwrap().len()
    );
    assert!(compact["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Distinct body text."));
    drop(writer);
    mcp.await.unwrap();
}

const DISCOVERY_RESOURCE_COUNT: usize = 640;

fn large_discovery_document(headings: bool) -> String {
    use std::fmt::Write as _;
    let mut document = String::from("<main><h1>Inventory</h1><p>Distinct body text.</p>");
    let resource_segment = "document".repeat(18);
    for index in 0..DISCOVERY_RESOURCE_COUNT {
        if headings && index % 32 == 0 {
            write!(
                document,
                "<h2>Appendix number {} and reading list in detail</h2>",
                index / 32
            )
            .unwrap();
        }
        write!(
            document,
            "<a href='/assets/{resource_segment}-{index}.pdf'>Reference {index}</a>"
        )
        .unwrap();
    }
    document.push_str("</main>");
    document
}

#[tokio::test]
async fn mcp_reveal_rescues_in_dom_panels_without_a_browser() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let html = concat!(
            "<!doctype html><html><head><title>Install</title></head><body><main>",
            "<h1>Install</h1><h2>Examples</h2>",
            "<div role=\"tablist\">",
            "<button role=\"tab\" aria-selected=\"true\" aria-controls=\"python\">Python</button>",
            "<button role=\"tab\" aria-selected=\"false\" aria-controls=\"rust\">Rust</button>",
            "</div>",
            "<div role=\"tabpanel\" id=\"python\">Run pip install sdk.</div>",
            "<div role=\"tabpanel\" id=\"rust\" hidden>Run cargo add sdk.</div>",
            "</main></body></html>"
        );
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                if socket.read(&mut buffer).await.unwrap_or(0) == 0 {
                    return;
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                    html.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    let dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: false,
            no_web_bot_auth: true,
            allow_local_mcp_batch_for_tests: true,
            cef_renderer_executable: Some(dir.path().join("missing-cef")),
            ..Default::default()
        })
        .unwrap(),
    );
    let (mut writer, mut reader, handle) = spawn_mcp(ctx);
    let url = format!("{base}/install");
    let cases = [
        (
            json!({"url": url, "render": "cronet", "no_cache": true}),
            false,
        ),
        (
            json!({"url": url, "render": "cronet", "reveal": "disclosures", "no_cache": true}),
            false,
        ),
        (
            json!({"url": url, "render": "cronet", "reveal": "tabs", "no_cache": true}),
            true,
        ),
        (
            json!({"urls": [url], "reveal": "all", "no_cache": true}),
            true,
        ),
    ];
    for (id, (arguments, rescued)) in cases.into_iter().enumerate() {
        let response = send_rpc(
            &mut writer,
            &mut reader,
            &json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": "pleb_fetch", "arguments": arguments}}),
        )
        .await;
        assert_eq!(response["result"]["isError"], false, "{response}");
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Run pip install sdk."), "{arguments}: {text}");
        assert_eq!(
            text.contains("Run cargo add sdk."),
            rescued,
            "{arguments}: {text}"
        );
        if !rescued {
            assert!(
                text.contains("UI-Gated: 1 tab in DOM (pass render=\"cronet\" reveal=\"tabs\")"),
                "{arguments}: {text}"
            );
        }
    }
    handle.abort();
}
