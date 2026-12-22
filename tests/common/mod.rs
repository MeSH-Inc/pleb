// Each integration target uses a subset of these helpers.
#![allow(dead_code)]

use serde_json::{json, Value};
use std::ffi::OsStr;
use std::fs::{self, DirBuilder};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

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
}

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
