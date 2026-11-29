use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::mcp::{serve_io, MAX_MCP_BATCH_RESPONSE_BYTES, MAX_MCP_INLINE_EXTRACT_BYTES};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct HermeticStateDir(PathBuf);

impl HermeticStateDir {
    fn new() -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-w4-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for HermeticStateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn send_rpc<W, R>(writer: &mut W, reader: &mut BufReader<R>, msg: &Value) -> Value
where
    W: AsyncWriteExt + Unpin,
    R: tokio::io::AsyncRead + Unpin,
{
    let mut line = serde_json::to_string(msg).unwrap();
    line.push('\n');
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();

    let mut resp_line = String::new();
    let n = reader.read_line(&mut resp_line).await.unwrap();
    assert!(n > 0, "expected JSON-RPC response line");
    serde_json::from_str(resp_line.trim()).unwrap()
}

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
    let dir = HermeticStateDir::new();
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
        json!({ "urls": ["https://example.com/a"], "stage_resources": "r_12345678" }),
        json!({ "urls": ["https://example.com/a"], "reveal": "tabs" }),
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
    let dir = HermeticStateDir::new();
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
                    "max_chars_per_url": 24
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
    assert!(text.contains("truncated to 24 chars"));
    assert!(text.contains("Error: HTTP 404"));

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
                    "max_chars_per_url": 120000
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
async fn mcp_pleb_extract_inline_confined_artifacts_and_security_rejections() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let dir = HermeticStateDir::new();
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
    let dir = HermeticStateDir::new();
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
    let dir = HermeticStateDir::new();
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
    let escaped_chunk = "\"quote\\slash\"\n".repeat(4_000); // ~56 KiB raw -> ~84 KiB JSON-escaped each!
    let escaped_html = format!("<html><body><main><pre>{escaped_chunk}</pre></main></body></html>");
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let body = escaped_html.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(body.as_bytes()).await;
            });
        }
    });

    let urls: Vec<String> = (1..=6)
        .map(|i| format!("http://127.0.0.1:{}/esc-{i}", addr.port()))
        .collect();
    let batch_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 204,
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
    let wire_bytes = serde_json::to_vec(&batch_resp).unwrap().len();
    assert!(
        wire_bytes <= 256 * 1024,
        "serialized JSON-RPC batch response exceeded 256 KiB: {wire_bytes}"
    );
    let batch_text = batch_resp["result"]["content"][0]["text"].as_str().unwrap();
    for i in 1..=6 {
        assert!(
            batch_text.contains(&format!("## [{i}/6]")),
            "serialized wire cap must preserve header for item {i}/6"
        );
    }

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
                    "max_chars_per_url": 100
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
                    "max_chars_per_url": 60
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
