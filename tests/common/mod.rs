// Each integration target uses a subset of these helpers.
#![allow(dead_code)]

use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs::{self, DirBuilder};
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

pub const AMBIENT_PROXY_ENV_VARS: [&str; 6] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

pub fn scrub_proxy_env(command: &mut std::process::Command) -> &mut std::process::Command {
    command.env_remove("PLEB_PROXY");
    for var in AMBIENT_PROXY_ENV_VARS {
        command.env_remove(var);
    }
    command
}

pub fn scrub_proxy_env_tokio(
    command: &mut tokio::process::Command,
) -> &mut tokio::process::Command {
    command.env_remove("PLEB_PROXY");
    for var in AMBIENT_PROXY_ENV_VARS {
        command.env_remove(var);
    }
    command
}

pub struct TempStateDir(PathBuf);

impl TempStateDir {
    pub fn new() -> Self {
        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let mut directory = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            directory.mode(0o700);
        }
        loop {
            let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = PathBuf::from(format!("/tmp/pleb-t-{}-{sequence}", std::process::id()));
            match directory.create(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create test state {}: {error}", path.display()),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.0.join(rel)
    }

    pub fn write_file(&self, rel: impl AsRef<Path>, content: impl AsRef<[u8]>) -> PathBuf {
        let path = self.0.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, content.as_ref()).unwrap();
        path
    }

    #[cfg(unix)]
    pub fn write_private_file(&self, rel: impl AsRef<Path>, content: impl AsRef<[u8]>) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = self.write_file(rel, content);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }
}

pub type TestStateDir = TempStateDir;

impl AsRef<OsStr> for TempStateDir {
    fn as_ref(&self) -> &OsStr {
        self.0.as_os_str()
    }
}

#[cfg(unix)]
pub fn write_executable(path: &Path, content: &str) {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    // Only the writer child may open the script for writing. On Linux, a
    // concurrent fork in this test process could otherwise inherit a writable
    // descriptor until exec and make the renderer launch fail with ETXTBSY.
    let mut writer = Command::new("tee")
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(content.as_bytes())
        .unwrap();
    assert!(writer.wait().unwrap().success());
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

impl Drop for TempStateDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn initialize_params(protocol: &str) -> Value {
    json!({
        "protocolVersion": protocol,
        "capabilities": {},
        "clientInfo": {"name": "test", "version": "1.0"}
    })
}

pub fn initialize_request(id: u32, protocol: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": initialize_params(protocol)
    })
}

pub async fn send_rpc(
    writer: &mut (impl AsyncWrite + Unpin),
    reader: &mut (impl AsyncBufRead + Unpin),
    request: &Value,
) -> Value {
    send_rpc_with_wire_size(writer, reader, request).await.1
}

pub async fn send_rpc_with_wire_size(
    writer: &mut (impl AsyncWrite + Unpin),
    reader: &mut (impl AsyncBufRead + Unpin),
    request: &Value,
) -> (usize, Value) {
    let mut line = serde_json::to_string(request).unwrap();
    line.push('\n');
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();

    let mut response = String::new();
    let bytes = reader.read_line(&mut response).await.unwrap();
    assert!(bytes > 0, "expected JSON-RPC response line");
    (bytes, serde_json::from_str(response.trim()).unwrap())
}

/// Build a minimal, spec-valid PDF 1.4 containing one page per entry in `pages`.
pub fn build_minimal_text_pdf(pages: &[&str]) -> Vec<u8> {
    build_pdf_with_options(pages, None, &[])
}

/// Build a text PDF whose font optionally declares a ToUnicode CMap.
pub fn build_text_pdf(pages: &[&str], mapping: Option<&str>) -> Vec<u8> {
    build_pdf_with_options(pages, mapping, &[])
}

/// Build a minimal PDF 1.4 with top-level `/Outlines` entries so extraction emits `## Contents`.
pub fn build_outlined_text_pdf(pages: &[&str], outline_titles: &[&str]) -> Vec<u8> {
    build_pdf_with_options(pages, None, outline_titles)
}

fn escape_pdf_literal(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('(', "\\(")
        .replace(')', "\\)")
}

fn build_pdf_with_options(
    pages: &[&str],
    mapping: Option<&str>,
    outline_titles: &[&str],
) -> Vec<u8> {
    let mut objects: Vec<String> = Vec::new();
    let kids: Vec<String> = (0..pages.len())
        .map(|i| format!("{} 0 R", 4 + i * 2))
        .collect();
    let outlines_id = (!outline_titles.is_empty())
        .then_some(4 + pages.len() * 2 + usize::from(mapping.is_some()));
    let catalog_outlines = outlines_id
        .map(|id| format!(" /Outlines {id} 0 R"))
        .unwrap_or_default();
    objects.push(format!(
        "<< /Type /Catalog /Pages 2 0 R{catalog_outlines} >>"
    ));
    objects.push(format!(
        "<< /Type /Pages /Kids [{}] /Count {} >>",
        kids.join(" "),
        pages.len()
    ));
    let font_mapping = mapping.map_or_else(String::new, |_| {
        format!(" /ToUnicode {} 0 R", 4 + pages.len() * 2)
    });
    objects.push(format!(
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica{font_mapping} >>"
    ));
    for (i, text) in pages.iter().enumerate() {
        let content_id = 5 + i * 2;
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {content_id} 0 R >>"
        ));
        let escaped = escape_pdf_literal(text);
        let stream = format!("BT /F1 12 Tf 72 720 Td ({escaped}) Tj ET");
        objects.push(format!(
            "<< /Length {} >>\nstream\n{stream}\nendstream",
            stream.len()
        ));
    }
    if let Some(mapping) = mapping {
        objects.push(format!(
            "<< /Length {} >>\nstream\n{mapping}endstream",
            mapping.len()
        ));
    }
    if let Some(root_id) = outlines_id {
        let first_id = root_id + 1;
        let last_id = root_id + outline_titles.len();
        objects.push(format!(
            "<< /Type /Outlines /First {first_id} 0 R /Last {last_id} 0 R /Count {} >>",
            outline_titles.len()
        ));
        for (idx, title) in outline_titles.iter().enumerate() {
            let item_id = first_id + idx;
            let prev = if idx > 0 {
                format!(" /Prev {} 0 R", item_id - 1)
            } else {
                String::new()
            };
            let next = if idx + 1 < outline_titles.len() {
                format!(" /Next {} 0 R", item_id + 1)
            } else {
                String::new()
            };
            objects.push(format!(
                "<< /Title ({}) /Parent {root_id} 0 R{prev}{next} /Dest [4 0 R /Fit] >>",
                escape_pdf_literal(title)
            ));
        }
    }
    let mut pdf = Vec::from(&b"%PDF-1.4\n"[..]);
    let mut offsets = Vec::with_capacity(objects.len());
    for (idx, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", idx + 1).as_bytes());
    }
    let xref_offset = pdf.len();
    pdf.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for off in offsets {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

// Evaluates the Draft 2020-12 keywords used by the catalog. Object expectations
// are ignored for non-objects unless a type assertion also applies.
pub fn schema_accepts(root: &Value, schema: &Value, value: &Value) -> bool {
    schema_accepts_inner(root, schema, value, false)
}

/// Same as [`schema_accepts`], while also rejecting undocumented object keys not
/// declared in `properties` (unless `additionalProperties` explicitly permits them).
/// Keeps emitted-key drift checks strict even though 1.x output schemas are additive-open.
pub fn schema_accepts_strict(root: &Value, schema: &Value, value: &Value) -> bool {
    schema_accepts_inner(root, schema, value, true)
}

fn schema_accepts_inner(root: &Value, schema: &Value, value: &Value, strict_keys: bool) -> bool {
    if let Some(result) = schema.as_bool() {
        return result;
    }
    let check = |subschema: &Value| schema_accepts_inner(root, subschema, value, strict_keys);
    let check_predicate = |subschema: &Value| schema_accepts_inner(root, subschema, value, false);
    if let Some(reference) = schema["$ref"].as_str() {
        let path = reference.strip_prefix('#').unwrap();
        if !check(root.pointer(path).expect("reference must resolve")) {
            return false;
        }
    }
    let kinds = match &schema["type"] {
        Value::String(kind) => vec![kind.as_str()],
        Value::Array(kinds) => kinds.iter().map(|kind| kind.as_str().unwrap()).collect(),
        _ => Vec::new(),
    };
    if !kinds.is_empty()
        && !kinds.iter().any(|kind| match *kind {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "boolean" => value.is_boolean(),
            "integer" => value.as_f64().is_some_and(|n| n.fract() == 0.0),
            "number" => value.is_number(),
            "null" => value.is_null(),
            other => panic!("unimplemented type {other}"),
        })
    {
        return false;
    }
    if schema
        .get("const")
        .is_some_and(|expected| expected != value)
        || schema["enum"]
            .as_array()
            .is_some_and(|items| !items.contains(value))
        || schema["oneOf"]
            .as_array()
            .is_some_and(|cases| cases.iter().filter(|case| check(case)).count() != 1)
        || schema["anyOf"]
            .as_array()
            .is_some_and(|cases| !cases.iter().any(check))
        || schema["allOf"]
            .as_array()
            .is_some_and(|cases| !cases.iter().all(check))
        || schema.get("not").is_some_and(check_predicate)
        || (schema.get("if").is_some_and(check_predicate)
            && schema
                .get("then")
                .is_some_and(|then| !check_predicate(then)))
    {
        return false;
    }
    if let Some(map) = value.as_object() {
        if schema["required"].as_array().is_some_and(|names| {
            names
                .iter()
                .any(|name| !map.contains_key(name.as_str().unwrap()))
        }) {
            return false;
        }
        let enforce_strict = strict_keys
            && schema.get("type").and_then(Value::as_str) == Some("object")
            && schema.get("properties").is_some_and(Value::is_object);
        for (key, field) in map {
            if let Some(property) = schema["properties"]
                .get(key)
                .or_else(|| schema.get("additionalProperties"))
            {
                if !schema_accepts_inner(root, property, field, strict_keys) {
                    return false;
                }
            } else if enforce_strict {
                return false;
            }
        }
    }
    let within = |number, min: &str, max: &str| {
        schema[min].as_f64().is_none_or(|bound| number >= bound)
            && schema[max].as_f64().is_none_or(|bound| number <= bound)
    };
    if let Some(items) = value.as_array() {
        if !within(items.len() as f64, "minItems", "maxItems")
            || schema.get("items").is_some_and(|item| {
                !items
                    .iter()
                    .all(|value| schema_accepts_inner(root, item, value, strict_keys))
            })
        {
            return false;
        }
    }
    if let Some(string) = value.as_str() {
        if !within(string.chars().count() as f64, "minLength", "maxLength") {
            return false;
        }
        if let Some(pattern) = schema["pattern"].as_str() {
            let matches = match pattern {
                r"\S" => string.chars().any(|c| !c.is_whitespace()),
                r"^\s*[Hh][Tt][Tt][Pp][Ss]?:\s*\S" => string
                    .trim_start()
                    .split_once(':')
                    .is_some_and(|(scheme, target)| {
                        (scheme.eq_ignore_ascii_case("http")
                            || scheme.eq_ignore_ascii_case("https"))
                            && !target.trim_start().is_empty()
                    }),
                "^[0-9a-fA-F]{64}$" => {
                    string.len() == 64 && string.bytes().all(|b| b.is_ascii_hexdigit())
                }
                "^[0-9a-f]{64}$" => {
                    string.len() == 64
                        && string
                            .bytes()
                            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                }
                "^cite:" => string.starts_with("cite:"),
                r"^\d{4}-\d{2}-\d{2}$" => {
                    let b = string.as_bytes();
                    b.len() == 10
                        && b[4] == b'-'
                        && b[7] == b'-'
                        && b[0..4].iter().all(u8::is_ascii_digit)
                        && b[5..7].iter().all(u8::is_ascii_digit)
                        && b[8..10].iter().all(u8::is_ascii_digit)
                }
                "^[a-z0-9][a-z0-9_-]{0,63}$" => {
                    string.parse::<pleb::evidence::CollectionName>().is_ok()
                }
                "^ev_[0-9a-f]{16}$" => string.parse::<pleb::evidence::SnapshotId>().is_ok(),
                "^[a-z0-9][a-z0-9_-]{0,63}/ev_[0-9a-f]{16}$" => {
                    matches!(
                        string.parse::<pleb::evidence::diff::DiffReference>(),
                        Ok(pleb::evidence::diff::DiffReference::Snapshot { .. })
                    )
                }
                citation
                    if citation
                        == pleb::arguments::catalog_input_schema::<
                            pleb::evidence::CitationHandle,
                        >()["pattern"]
                        || citation
                            == pleb::arguments::catalog_input_schema::<
                                pleb::evidence::SnippetCitation,
                            >()["pattern"] =>
                {
                    // Check the emitted regex independently of the citation parser.
                    !string.contains('\n')
                        && std::process::Command::new("python3")
                        .args([
                            "-c",
                            "import re, sys; sys.exit(re.search(sys.argv[1], sys.argv[2]) is None)",
                            citation,
                            string,
                        ])
                        .status()
                        .expect("Python 3 available for citation schema tests")
                        .success()
                }
                other => panic!("unimplemented pattern {other}"),
            };
            if !matches {
                return false;
            }
        }
    }
    value
        .as_f64()
        .is_none_or(|n| within(n, "minimum", "maximum"))
}

/// One negotiated full-profile session with a fresh state directory. Only
/// integration fixtures can opt in to the loopback traversal policy.
pub async fn mcp_fixture_call(call: Value, loopback: bool) -> Value {
    mcp_fixture_protocol(call, loopback, "2025-06-18").await
}

pub async fn mcp_fixture_protocol(call: Value, loopback: bool, protocol: &str) -> Value {
    use pleb::context::{RuntimeConfig, RuntimeContext};
    let state = TempStateDir::new();
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_owned(),
        allow_local_mcp_batch_for_tests: loopback,
        use_daemon: false,
        no_web_bot_auth: true,
        pdf_worker_executable: Some(env!("CARGO_BIN_EXE_pleb").into()),
        ..Default::default()
    })
    .unwrap();
    let (client, server) = tokio::io::duplex(1 << 20);
    let (server_in, server_out) = tokio::io::split(server);
    let (input, mut writer) = tokio::io::split(client);
    let mut reader = tokio::io::BufReader::new(input);
    let handle = tokio::spawn(pleb::mcp::serve_io(
        std::sync::Arc::new(ctx),
        tokio::io::BufReader::new(server_in),
        server_out,
    ));
    send_rpc(&mut writer, &mut reader, &initialize_request(1, protocol)).await;
    let reply = send_rpc(&mut writer, &mut reader, &call).await;
    writer.shutdown().await.unwrap();
    handle.await.unwrap().unwrap();
    reply
}

/// Metadata of a page result, read from the first text block.
///
/// Panics when `structuredContent` is present: clients then hide every text block, page text
/// included, so a page result must never carry it.
pub fn page_meta(result: &Value) -> Value {
    assert!(
        result.get("structuredContent").is_none(),
        "clients would show only structuredContent and drop the page text: {result}"
    );
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap())
        .unwrap_or_else(|error| panic!("first block is not metadata JSON ({error}): {result}"))
}

/// Text of a single-page result, or an empty string when the page has no text block.
pub fn page_text(result: &Value) -> &str {
    page_meta(result);
    result["content"][1]["text"].as_str().unwrap_or_default()
}

/// Page texts of a multi-page result in metadata order, without their `[n/total] url` labels.
/// An entry without a block yields an empty string.
pub fn page_texts(result: &Value) -> Vec<&str> {
    let meta = page_meta(result);
    let entries = ["items", "pages"]
        .iter()
        .find_map(|key| meta[key].as_array())
        .unwrap_or_else(|| panic!("not a multi-page result: {result}"));
    let mut texts = vec![""; entries.len()];
    for block in &result["content"].as_array().unwrap()[1..] {
        let (label, text) = block["text"].as_str().unwrap().split_once("\n\n").unwrap();
        let (position, url) = label
            .strip_prefix('[')
            .and_then(|label| label.split_once("] "))
            .unwrap_or_else(|| panic!("page block has no label: {label}"));
        let (ordinal, total) = position.split_once('/').unwrap();
        assert_eq!(total, entries.len().to_string(), "{label}");
        let index = ordinal.parse::<usize>().unwrap() - 1;
        let expected = entries[index]["url"].as_str().unwrap();
        assert!(
            expected.starts_with(url.trim_end_matches('…')),
            "{label} is not {expected}"
        );
        assert!(!text.is_empty() && texts[index].is_empty(), "{label}");
        texts[index] = text;
    }
    texts
}

/// What Claude Code and Codex put in front of the model: `structuredContent` alone when the
/// result has it, otherwise every text block.
pub fn client_view(result: &Value) -> String {
    match result.get("structuredContent") {
        Some(structured) => structured.to_string(),
        None => result["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| block["text"].as_str().unwrap())
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// RuntimeContext & mock CEF renderer helpers
// ---------------------------------------------------------------------------

pub fn test_runtime_config(state_dir: &Path) -> pleb::context::RuntimeConfig {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    pleb::context::RuntimeConfig {
        state_dir: state_dir.to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        use_daemon: false,
        no_web_bot_auth: true,
        cef_renderer_executable: Some(state_dir.join("no-cef")),
        ..Default::default()
    }
}

pub fn test_context(state_dir: &TempStateDir) -> pleb::context::RuntimeContext {
    pleb::context::RuntimeContext::new(test_runtime_config(state_dir.path())).unwrap()
}

#[cfg(unix)]
pub fn write_mock_cef_renderer(
    state_dir: &Path,
    startup_py: &str,
    request_py: Option<&str>,
) -> PathBuf {
    use pleb::transport::cef::{
        expected_platform_sandbox, EXPECTED_POLICY_REVISION, EXPECTED_PROTOCOL,
        EXPECTED_SANDBOX_CAPABILITY,
    };
    let cef_dir = state_dir.join("cef");
    fs::create_dir_all(&cef_dir).unwrap();
    let renderer_bin = cef_dir.join("pleb-renderer");
    let loop_py = match request_py {
        Some(body) => {
            let indented = body
                .lines()
                .map(|line| format!("    {line}"))
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                r#"attempt = 0
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        break
    attempt += 1
    req = json.loads(line)
    status = 200
    html = b""
{indented}
    hdr = {{"status_code": status, "final_url": req["url"], "html_bytes": len(html), "error": None, "error_kind": None}}
    sys.stdout.write(json.dumps(hdr) + "\n")
    sys.stdout.flush()
    sys.stdout.buffer.write(html)
    sys.stdout.buffer.flush()
"#
            )
        }
        None => String::new(),
    };
    let script = format!(
        "#!/usr/bin/env python3\n\
# PLEB_RENDERER_PROTOCOL={EXPECTED_PROTOCOL}\n\
# PLEB_RENDERER_SANDBOX={EXPECTED_SANDBOX_CAPABILITY}\n\
# PLEB_RENDERER_POLICY={EXPECTED_POLICY_REVISION}\n\
import json, sys\n\
{startup_py}\n\
sys.stdout.write(json.dumps({{\"ready\": True, \"protocol\": {EXPECTED_PROTOCOL:?}, \"sandbox_capability\": {EXPECTED_SANDBOX_CAPABILITY:?}, \"policy_revision\": {EXPECTED_POLICY_REVISION:?}, \"renderer_sandbox\": {{\"verified\": True, \"platform\": {platform:?}, \"detail\": \"mock\"}}, \"error\": None, \"error_kind\": None}}) + \"\\n\")\n\
sys.stdout.flush()\n\
{loop_py}",
        platform = expected_platform_sandbox(),
    );
    write_executable(&renderer_bin, &script);
    renderer_bin
}

// ---------------------------------------------------------------------------
// HTTP/1.1 response builders & MockHttpServer
// ---------------------------------------------------------------------------

pub fn http_response(
    status: &str,
    content_type: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Vec<u8> {
    let mut head = format!("HTTP/1.1 {status}\r\n");
    if !content_type.is_empty() {
        head.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    let mut has_len = false;
    let mut has_conn = false;
    for (k, v) in headers {
        has_len |= k.eq_ignore_ascii_case("content-length");
        has_conn |= k.eq_ignore_ascii_case("connection");
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !has_len {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    if !has_conn {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

pub fn http_html(body: impl AsRef<[u8]>) -> Vec<u8> {
    http_response("200 OK", "text/html; charset=utf-8", &[], body.as_ref())
}

pub fn http_redirect(status: &str, location: &str) -> Vec<u8> {
    http_response(status, "", &[("Location", location)], b"")
}

pub fn http_chunked(
    status: &str,
    content_type: &str,
    headers: &[(&str, &str)],
    chunks: &[&[u8]],
) -> Vec<u8> {
    let mut head = format!("HTTP/1.1 {status}\r\n");
    if !content_type.is_empty() {
        head.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
    let mut out = head.into_bytes();
    for chunk in chunks {
        out.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

pub async fn unused_loopback_addr() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap()
}

#[derive(Debug, Clone)]
pub struct MockHttpRequest {
    pub method: String,
    /// Full HTTP request-target including any query string (e.g. `/docs?a=1`).
    pub path: String,
    pub headers: HashMap<String, String>,
    pub raw: String,
    pub base_url: String,
    pub port: u16,
}

impl MockHttpRequest {
    pub fn route(&self) -> &str {
        self.path.split('?').next().unwrap_or(&self.path)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn accepts(&self, mime: &str) -> bool {
        let needle = mime.to_ascii_lowercase();
        self.header("accept")
            .is_some_and(|v| v.to_ascii_lowercase().contains(&needle))
    }
}

pub struct MockHttpResponse {
    pub bytes: Option<Vec<u8>>,
    pub delay: Option<Duration>,
    pub wait_for: Option<Arc<Notify>>,
    pub after_write: Option<Box<dyn FnOnce(bool) + Send>>,
}

impl MockHttpResponse {
    pub fn raw(bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            bytes: Some(bytes.into()),
            delay: None,
            wait_for: None,
            after_write: None,
        }
    }

    pub fn build(status: &str, content_type: &str, headers: &[(&str, &str)], body: &[u8]) -> Self {
        Self::raw(http_response(status, content_type, headers, body))
    }

    pub fn ok(content_type: &str, body: impl AsRef<[u8]>) -> Self {
        Self::build("200 OK", content_type, &[], body.as_ref())
    }

    pub fn html(body: impl AsRef<[u8]>) -> Self {
        Self::raw(http_html(body))
    }

    pub fn text(status: &str, body: impl AsRef<[u8]>) -> Self {
        Self::build(status, "text/plain", &[], body.as_ref())
    }

    pub fn redirect(status: &str, location: &str) -> Self {
        Self::raw(http_redirect(status, location))
    }

    pub fn not_found() -> Self {
        Self::text("404 Not Found", "not found")
    }

    pub fn drop_socket() -> Self {
        Self {
            bytes: None,
            delay: None,
            wait_for: None,
            after_write: None,
        }
    }

    pub fn chunked(
        status: &str,
        content_type: &str,
        headers: &[(&str, &str)],
        chunks: &[&[u8]],
    ) -> Self {
        Self::raw(http_chunked(status, content_type, headers, chunks))
    }

    pub fn delay(mut self, duration: Duration) -> Self {
        self.delay = Some(duration);
        self
    }

    pub fn wait_for(mut self, notify: Arc<Notify>) -> Self {
        self.wait_for = Some(notify);
        self
    }

    pub fn after_write(mut self, f: impl FnOnce(bool) + Send + 'static) -> Self {
        self.after_write = Some(Box::new(f));
        self
    }
}

impl From<Vec<u8>> for MockHttpResponse {
    fn from(bytes: Vec<u8>) -> Self {
        Self::raw(bytes)
    }
}

impl From<String> for MockHttpResponse {
    fn from(bytes: String) -> Self {
        Self::raw(bytes.into_bytes())
    }
}

impl From<&[u8]> for MockHttpResponse {
    fn from(bytes: &[u8]) -> Self {
        Self::raw(bytes)
    }
}

type SyncHandler = dyn Fn(MockHttpRequest) -> MockHttpResponse + Send + Sync;
type AsyncHandler =
    dyn Fn(MockHttpRequest) -> Pin<Box<dyn Future<Output = MockHttpResponse> + Send>> + Send + Sync;

pub struct MockHttpBuilder {
    routes: HashMap<String, Arc<SyncHandler>>,
    sequences: HashMap<String, Arc<Mutex<VecDeque<Vec<u8>>>>>,
    fallback: Option<Arc<SyncHandler>>,
}

impl Default for MockHttpBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl MockHttpBuilder {
    pub fn new() -> Self {
        Self {
            routes: HashMap::new(),
            sequences: HashMap::new(),
            fallback: None,
        }
    }

    pub fn route(mut self, path: impl Into<String>, response: impl Into<Vec<u8>>) -> Self {
        let bytes = response.into();
        self.routes.insert(
            path.into(),
            Arc::new(move |_| MockHttpResponse::raw(bytes.clone())),
        );
        self
    }

    pub fn route_fn<F, R>(mut self, path: impl Into<String>, handler: F) -> Self
    where
        F: Fn(MockHttpRequest) -> R + Send + Sync + 'static,
        R: Into<MockHttpResponse>,
    {
        self.routes
            .insert(path.into(), Arc::new(move |req| handler(req).into()));
        self
    }

    pub fn sequence<I, R>(mut self, path: impl Into<String>, responses: I) -> Self
    where
        I: IntoIterator<Item = R>,
        R: Into<Vec<u8>>,
    {
        let queue = responses.into_iter().map(Into::into).collect();
        self.sequences
            .insert(path.into(), Arc::new(Mutex::new(queue)));
        self
    }

    pub fn fallback<F, R>(mut self, handler: F) -> Self
    where
        F: Fn(MockHttpRequest) -> R + Send + Sync + 'static,
        R: Into<MockHttpResponse>,
    {
        self.fallback = Some(Arc::new(move |req| handler(req).into()));
        self
    }

    pub async fn start(self) -> MockHttpServer {
        let routes = self.routes;
        let sequences = self.sequences;
        let fallback = self.fallback;
        MockHttpServer::spawn(move |req| {
            if let Some(seq) = sequences.get(&req.path) {
                if let Some(bytes) = seq.lock().unwrap().pop_front() {
                    return MockHttpResponse::raw(bytes);
                }
            }
            if let Some(handler) = routes.get(&req.path) {
                return handler(req);
            }
            match &fallback {
                Some(handler) => handler(req),
                None => MockHttpResponse::not_found(),
            }
        })
        .await
    }
}

pub struct MockHttpServer {
    addr: SocketAddr,
    base_url: String,
    recorded: Arc<Mutex<Vec<MockHttpRequest>>>,
    task: JoinHandle<()>,
}

impl MockHttpServer {
    pub fn builder() -> MockHttpBuilder {
        MockHttpBuilder::new()
    }

    pub async fn spawn<F, R>(handler: F) -> Self
    where
        F: Fn(MockHttpRequest) -> R + Send + Sync + 'static,
        R: Into<MockHttpResponse>,
    {
        let handler = Arc::new(handler);
        Self::spawn_inner(Arc::new(move |req| {
            let resp = handler(req).into();
            Box::pin(async move { resp })
        }))
        .await
    }

    pub async fn spawn_async<F, Fut, R>(handler: F) -> Self
    where
        F: Fn(MockHttpRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: Into<MockHttpResponse>,
    {
        let handler = Arc::new(handler);
        Self::spawn_inner(Arc::new(move |req| {
            let fut = handler(req);
            Box::pin(async move { fut.await.into() })
        }))
        .await
    }

    async fn spawn_inner(handler: Arc<AsyncHandler>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_srv = Arc::clone(&recorded);
        let base_srv = base_url.clone();
        let port = addr.port();
        let task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let handler = Arc::clone(&handler);
                let recorded = Arc::clone(&recorded_srv);
                let base_url = base_srv.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(4096);
                    let mut chunk = [0u8; 4096];
                    loop {
                        let Ok(n) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= 64 * 1024 {
                            break;
                        }
                    }
                    if buf.is_empty() {
                        return;
                    }
                    let raw = String::from_utf8_lossy(&buf).into_owned();
                    let mut lines = raw.lines();
                    let mut start = lines.next().unwrap_or_default().split_whitespace();
                    let method = start.next().unwrap_or("GET").to_string();
                    let path = start.next().unwrap_or("/").to_string();
                    let mut headers = HashMap::new();
                    for line in lines {
                        if line.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                        }
                    }
                    let req = MockHttpRequest {
                        method,
                        path,
                        headers,
                        raw,
                        base_url,
                        port,
                    };
                    recorded.lock().unwrap().push(req.clone());
                    let resp = handler(req).await;
                    if let Some(gate) = resp.wait_for {
                        gate.notified().await;
                    }
                    if let Some(delay) = resp.delay {
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                    }
                    let Some(bytes) = resp.bytes else {
                        drop(socket);
                        return;
                    };
                    let ok = socket.write_all(&bytes).await.is_ok();
                    if let Some(cb) = resp.after_write {
                        cb(ok);
                    }
                });
            }
        });
        Self {
            addr,
            base_url,
            recorded,
            task,
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn localhost_url(&self) -> String {
        format!("http://localhost:{}", self.addr.port())
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    pub fn recorded(&self) -> Vec<MockHttpRequest> {
        self.recorded.lock().unwrap().clone()
    }

    pub fn hit_count(&self) -> usize {
        self.recorded.lock().unwrap().len()
    }

    pub fn hits_for(&self, path: &str) -> usize {
        self.recorded
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.path == path)
            .count()
    }

    pub fn reset_recorded(&self) {
        self.recorded.lock().unwrap().clear();
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

// ---------------------------------------------------------------------------
// MockCdpServer
// ---------------------------------------------------------------------------

pub struct MockCdpBuilder {
    html: String,
    status_code: u16,
    nav_delay_ms: Arc<AtomicU64>,
    unknown_empty: bool,
}

impl MockCdpBuilder {
    pub fn status(mut self, status_code: u16) -> Self {
        self.status_code = status_code;
        self
    }

    pub fn nav_delay(mut self, delay_ms: Arc<AtomicU64>) -> Self {
        self.nav_delay_ms = delay_ms;
        self
    }

    pub fn unknown_method_empty(mut self) -> Self {
        self.unknown_empty = true;
        self
    }

    pub async fn start(self) -> MockCdpServer {
        use pleb::transport::cdp::ws::{accept_server_with_headers, WsMessage};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let session_hits = Arc::new(AtomicUsize::new(0));
        let navigate_hits = Arc::new(AtomicUsize::new(0));
        let headers = Arc::new(Mutex::new(Vec::new()));
        let (sess_srv, nav_srv, hdr_srv) = (
            Arc::clone(&session_hits),
            Arc::clone(&navigate_hits),
            Arc::clone(&headers),
        );
        let (html, status_code, delay_ctl, unknown_empty) = (
            self.html,
            self.status_code,
            self.nav_delay_ms,
            self.unknown_empty,
        );
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (sess_c, nav_c, hdr_c) = (
                    Arc::clone(&sess_srv),
                    Arc::clone(&nav_srv),
                    Arc::clone(&hdr_srv),
                );
                let (html, delay_ctl) = (html.clone(), Arc::clone(&delay_ctl));
                tokio::spawn(async move {
                    let on_hdr = |_uri: &str, h: &HashMap<String, String>| {
                        hdr_c.lock().unwrap().push(h.clone());
                        Ok(())
                    };
                    let Ok(mut ws) = accept_server_with_headers(stream, on_hdr).await else {
                        return;
                    };
                    sess_c.fetch_add(1, Ordering::SeqCst);
                    while let Ok(Some(msg)) = ws.recv().await {
                        let WsMessage::Text(text) = msg else {
                            if matches!(msg, WsMessage::Close) {
                                let _ = ws.send(WsMessage::Close).await;
                                break;
                            }
                            continue;
                        };
                        let Ok(val) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        let id = val["id"].as_i64().unwrap_or(0);
                        let method = val["method"].as_str().unwrap_or("");
                        let sid = val["sessionId"].as_str();
                        let reply = |result: Value| {
                            let mut obj = json!({ "id": id, "result": result });
                            if let Some(s) = sid {
                                obj["sessionId"] = json!(s);
                            }
                            WsMessage::Text(obj.to_string())
                        };
                        let event = |name: &str, params: Value| {
                            let mut obj = json!({ "method": name, "params": params });
                            if let Some(s) = sid {
                                obj["sessionId"] = json!(s);
                            }
                            WsMessage::Text(obj.to_string())
                        };
                        let replies = match method {
                            "Target.createTarget" => vec![reply(json!({ "targetId": "t-mock" }))],
                            "Target.attachToTarget" => {
                                vec![reply(json!({ "sessionId": "s-mock" }))]
                            }
                            "Target.closeTarget" | "Page.enable" | "DOM.enable"
                            | "Network.enable" | "Fetch.enable" => vec![reply(json!({}))],
                            "Page.getFrameTree" => {
                                vec![reply(
                                    json!({ "frameTree": { "frame": { "id": "mf-mock" } } }),
                                )]
                            }
                            "Page.navigate" => {
                                nav_c.fetch_add(1, Ordering::SeqCst);
                                let ms = delay_ctl.load(Ordering::Relaxed);
                                if ms > 0 {
                                    tokio::time::sleep(Duration::from_millis(ms)).await;
                                }
                                let nav_url =
                                    val["params"]["url"].as_str().unwrap_or("http://127.0.0.1/");
                                vec![
                                    event(
                                        "Network.responseReceived",
                                        json!({
                                            "requestId": "req-mock",
                                            "frameId": "mf-mock",
                                            "type": "Document",
                                            "response": {
                                                "url": nav_url,
                                                "status": status_code,
                                                "mimeType": "text/html",
                                                "headers": { "Content-Type": "text/html; charset=utf-8" }
                                            }
                                        }),
                                    ),
                                    reply(json!({ "frameId": "mf-mock", "loaderId": "req-mock" })),
                                    event("Page.loadEventFired", json!({})),
                                ]
                            }
                            "Kitesurf.getPageState" => vec![reply(json!({ "seq": 1 }))],
                            "DOM.getDocument" => vec![reply(json!({ "root": { "nodeId": 1 } }))],
                            "DOM.getOuterHTML" => vec![reply(json!({ "outerHTML": html }))],
                            _ if unknown_empty => vec![reply(json!({}))],
                            _ => {
                                let mut obj = json!({
                                    "id": id,
                                    "error": { "code": -32601, "message": "not found" }
                                });
                                if let Some(s) = sid {
                                    obj["sessionId"] = json!(s);
                                }
                                vec![WsMessage::Text(obj.to_string())]
                            }
                        };
                        for out in replies {
                            if ws.send(out).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        MockCdpServer {
            port,
            session_hits,
            navigate_hits,
            headers,
            task,
        }
    }
}

pub struct MockCdpServer {
    port: u16,
    session_hits: Arc<AtomicUsize>,
    navigate_hits: Arc<AtomicUsize>,
    headers: Arc<Mutex<Vec<HashMap<String, String>>>>,
    task: JoinHandle<()>,
}

impl MockCdpServer {
    pub fn builder(html: impl Into<String>) -> MockCdpBuilder {
        MockCdpBuilder {
            html: html.into(),
            status_code: 200,
            nav_delay_ms: Arc::new(AtomicU64::new(0)),
            unknown_empty: false,
        }
    }

    pub async fn spawn(html: impl Into<String>) -> Self {
        Self::builder(html).start().await
    }

    pub fn ws_url(&self) -> String {
        format!("ws://127.0.0.1:{}/devtools/browser", self.port)
    }

    pub fn session_hits(&self) -> usize {
        self.session_hits.load(Ordering::SeqCst)
    }

    pub fn navigate_hits(&self) -> usize {
        self.navigate_hits.load(Ordering::SeqCst)
    }

    pub fn handshake_headers(&self) -> Vec<HashMap<String, String>> {
        self.headers.lock().unwrap().clone()
    }
}

impl Drop for MockCdpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

// ---------------------------------------------------------------------------
// PlebCmd subprocess builder
// ---------------------------------------------------------------------------

pub struct PlebCmd {
    state_dir: PathBuf,
    args: Vec<std::ffi::OsString>,
    envs: Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>,
    scrub_proxy: bool,
    disable_keychain: bool,
    state_dir_flag: bool,
    stdin_bytes: Option<Vec<u8>>,
}

impl PlebCmd {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            state_dir: state_dir.to_path_buf(),
            args: Vec::new(),
            envs: Vec::new(),
            scrub_proxy: true,
            disable_keychain: true,
            state_dir_flag: false,
            stdin_bytes: None,
        }
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|s| s.as_ref().to_os_string()));
        self
    }

    pub fn env(mut self, key: impl AsRef<OsStr>, val: impl AsRef<OsStr>) -> Self {
        self.envs.push((
            key.as_ref().to_os_string(),
            Some(val.as_ref().to_os_string()),
        ));
        self
    }

    pub fn env_remove(mut self, key: impl AsRef<OsStr>) -> Self {
        self.envs.push((key.as_ref().to_os_string(), None));
        self
    }

    pub fn with_state_dir_flag(mut self) -> Self {
        self.state_dir_flag = true;
        self
    }

    pub fn keep_proxy_env(mut self) -> Self {
        self.scrub_proxy = false;
        self
    }

    pub fn keep_keychain(mut self) -> Self {
        self.disable_keychain = false;
        self
    }

    pub fn stdin(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.stdin_bytes = Some(bytes.into());
        self
    }

    pub fn into_std(self) -> std::process::Command {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_pleb"));
        cmd.env("PLEB_HOME", &self.state_dir)
            .env("PLEB_NO_HOME_CEF", "1")
            .env_remove("PLEB_CDP_URL");
        if self.disable_keychain {
            cmd.env("PLEB_NO_KEYCHAIN", "1");
        }
        if self.scrub_proxy {
            scrub_proxy_env(&mut cmd);
        }
        for (k, v) in self.envs {
            match v {
                Some(val) => cmd.env(k, val),
                None => cmd.env_remove(k),
            };
        }
        if self.state_dir_flag {
            cmd.arg("--state-dir").arg(&self.state_dir);
        }
        cmd.args(self.args);
        cmd
    }

    pub fn into_tokio(self) -> tokio::process::Command {
        tokio::process::Command::from(self.into_std())
    }

    pub fn output(self) -> Output {
        use std::io::Write;
        let stdin_bytes = self.stdin_bytes.clone();
        let mut cmd = self.into_std();
        if let Some(bytes) = stdin_bytes {
            let mut child = cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(&bytes).unwrap();
            child.wait_with_output().unwrap()
        } else {
            cmd.output().unwrap()
        }
    }

    pub async fn output_async(self) -> Output {
        let stdin_bytes = self.stdin_bytes.clone();
        let mut cmd = self.into_tokio();
        if let Some(bytes) = stdin_bytes {
            let mut child = cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(&bytes).await.unwrap();
            child.wait_with_output().await.unwrap()
        } else {
            cmd.output().await.unwrap()
        }
    }

    pub fn spawn_piped(self) -> tokio::process::Child {
        self.into_tokio()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }
}

// ---------------------------------------------------------------------------
// JSON-RPC builders & McpTestClient
// ---------------------------------------------------------------------------

pub fn jsonrpc_request(id: impl Into<Value>, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.into(),
        "method": method,
        "params": params,
    })
}

pub fn jsonrpc_notification(method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    })
}

pub fn mcp_tool_call(id: impl Into<Value>, name: &str, args: Value) -> Value {
    jsonrpc_request(id, "tools/call", json!({ "name": name, "arguments": args }))
}

enum McpHandle {
    Task(JoinHandle<anyhow::Result<()>>),
    Child(tokio::process::Child),
}

pub struct McpTestClient {
    writer: Box<dyn AsyncWrite + Unpin + Send>,
    reader: BufReader<Box<dyn AsyncRead + Unpin + Send>>,
    handle: McpHandle,
}

impl McpTestClient {
    pub fn spawn_io(ctx: Arc<pleb::context::RuntimeContext>) -> Self {
        let (client, server) = tokio::io::duplex(1 << 20);
        let (server_in, server_out) = tokio::io::split(server);
        let (input, writer) = tokio::io::split(client);
        let handle = tokio::spawn(pleb::mcp::serve_io(
            ctx,
            BufReader::new(server_in),
            server_out,
        ));
        Self {
            writer: Box::new(writer),
            reader: BufReader::new(Box::new(input)),
            handle: McpHandle::Task(handle),
        }
    }

    pub fn spawn_cmd(cmd: PlebCmd) -> Self {
        let mut child = cmd.spawn_piped();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        Self {
            writer: Box::new(stdin),
            reader: BufReader::new(Box::new(stdout)),
            handle: McpHandle::Child(child),
        }
    }

    pub async fn initialize(&mut self, id: impl Into<Value>, protocol: &str) -> Value {
        let req = jsonrpc_request(id, "initialize", initialize_params(protocol));
        self.send(&req).await
    }

    pub async fn notify(&mut self, method: &str, params: Value) {
        let mut line = serde_json::to_string(&jsonrpc_notification(method, params)).unwrap();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await.unwrap();
        self.writer.flush().await.unwrap();
    }

    pub async fn write_raw_line(&mut self, line: &str) {
        self.writer.write_all(line.as_bytes()).await.unwrap();
        if !line.ends_with('\n') {
            self.writer.write_all(b"\n").await.unwrap();
        }
        self.writer.flush().await.unwrap();
    }

    pub async fn send(&mut self, request: &Value) -> Value {
        send_rpc(&mut self.writer, &mut self.reader, request).await
    }

    pub async fn send_with_wire_size(&mut self, request: &Value) -> (usize, Value) {
        send_rpc_with_wire_size(&mut self.writer, &mut self.reader, request).await
    }

    pub async fn read_message(&mut self) -> Option<Value> {
        let mut line = String::new();
        let bytes = self.reader.read_line(&mut line).await.unwrap();
        (bytes > 0).then(|| serde_json::from_str(line.trim()).unwrap())
    }

    pub async fn call_tool(&mut self, id: impl Into<Value>, name: &str, args: Value) -> Value {
        self.send(&mcp_tool_call(id, name, args)).await
    }

    pub async fn shutdown(mut self) -> std::io::Result<()> {
        self.writer.shutdown().await?;
        drop(self.writer);
        match self.handle {
            McpHandle::Task(handle) => {
                handle.await.unwrap().unwrap();
                Ok(())
            }
            McpHandle::Child(mut child) => {
                let _ = child.wait().await?;
                Ok(())
            }
        }
    }
}
