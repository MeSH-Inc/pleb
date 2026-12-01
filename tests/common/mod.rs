// Each integration target uses a subset of these helpers.
#![allow(dead_code)]

use serde_json::{json, Value};
use std::ffi::OsStr;
use std::fs::{self, DirBuilder};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

pub struct TempStateDir(PathBuf);

impl TempStateDir {
    pub fn new() -> Self {
        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/pleb-t-{}-{sequence}", std::process::id()));
        let mut directory = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            directory.mode(0o700);
        }
        directory.create(&path).unwrap();
        Self(path)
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
    build_text_pdf(pages, None)
}

/// Build a text PDF whose font optionally declares a ToUnicode CMap.
pub fn build_text_pdf(pages: &[&str], mapping: Option<&str>) -> Vec<u8> {
    let mut objects: Vec<String> = Vec::new();
    let kids: Vec<String> = (0..pages.len())
        .map(|i| format!("{} 0 R", 4 + i * 2))
        .collect();
    objects.push("<< /Type /Catalog /Pages 2 0 R >>".to_string());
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
        let escaped = text
            .replace('\\', "\\\\")
            .replace('(', "\\(")
            .replace(')', "\\)");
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
