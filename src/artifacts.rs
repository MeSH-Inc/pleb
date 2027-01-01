use anyhow::{bail, Result};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use url::Url;

use crate::extract::ResourceKind;
use crate::fs_private::AnchoredDir;

pub const MAX_ARTIFACT_CACHE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_STEM_LEN: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub struct StagedArtifact {
    pub path: PathBuf,
    pub content_type: Option<String>,
    pub byte_count: usize,
    /// SHA-256 of the staged bytes: the file's identity, and the name evidence gives the same blob.
    pub acquired_sha256: String,
}

pub fn stage_artifact(
    state_dir: &Path,
    source_url: &Url,
    content_type: Option<&str>,
    bytes: &[u8],
    expected_kind: Option<ResourceKind>,
) -> Result<StagedArtifact> {
    stage(
        Destination::Cache(state_dir.to_owned()),
        source_url,
        content_type,
        bytes,
        expected_kind,
    )
}

pub(crate) enum Destination {
    Cache(PathBuf),
    /// Authenticated output is private and never part of cache eviction.
    PrivateOutput(PathBuf),
}

pub(crate) fn stage(
    destination: Destination,
    source_url: &Url,
    content_type: Option<&str>,
    bytes: &[u8],
    expected_kind: Option<ResourceKind>,
) -> Result<StagedArtifact> {
    if bytes.is_empty() {
        bail!("refusing to stage empty artifact");
    }

    let declared_mime = crate::extract::extract_mime(content_type);
    let url_ext = extract_url_extension(source_url);
    let magic = detect_magic(bytes);

    let expects_binary = matches!(
        expected_kind,
        Some(ResourceKind::Diagram | ResourceKind::Image | ResourceKind::Document)
    ) || matches!(
        url_ext.as_deref(),
        Some("png" | "jpg" | "jpeg" | "webp" | "gif" | "pdf")
    );
    let expects_dataset = expected_kind == Some(ResourceKind::Dataset);
    let mime_is_html = matches!(
        declared_mime.as_deref(),
        Some("text/html" | "application/xhtml+xml")
    );
    let mime_claims_binary = declared_mime
        .as_deref()
        .is_some_and(|m| m.starts_with("image/") || m == "application/pdf");

    if (expects_binary || expects_dataset) && mime_is_html {
        bail!(
            "refusing to stage HTML response ({}) as {} artifact for {source_url}",
            declared_mime.as_deref().unwrap_or("text/html"),
            if expects_dataset { "dataset" } else { "binary" }
        );
    }
    if (expects_binary || mime_claims_binary || expects_dataset) && looks_like_html(bytes) {
        bail!("refusing to stage disguised HTML payload for {source_url}");
    }

    if !matches_claimed_magic(declared_mime.as_deref(), magic) {
        bail!(
            "payload magic bytes do not match declared content-type {} for {source_url}",
            declared_mime.as_deref().unwrap_or("unknown")
        );
    }

    let ext = magic
        .map(|(ext, _)| ext)
        .or_else(|| declared_mime.as_deref().and_then(mime_to_ext))
        .or_else(|| url_ext.as_deref().and_then(safe_url_ext))
        .unwrap_or("bin");

    let resolved_mime = match (declared_mime, magic) {
        (Some(m), Some((_, magic_mime))) if m == "application/octet-stream" => {
            Some(magic_mime.to_string())
        }
        (Some(m), _) => Some(m),
        (None, Some((_, magic_mime))) => Some(magic_mime.to_string()),
        (None, None) => None,
    };

    let acquired_sha256 = crate::sha256_hex(bytes);
    let stem = sanitize_stem(source_url);
    let name = format!("{acquired_sha256}-{stem}.{ext}");
    let (root, path) = match &destination {
        Destination::Cache(state) => {
            let root = AnchoredDir::open_or_create(state)?.open_or_create_child_dir("artifacts")?;
            root.ensure_cache_tag();
            (root, state.join("artifacts"))
        }
        Destination::PrivateOutput(path) => {
            (AnchoredDir::open_or_create(path)?, path.to_path_buf())
        }
    };
    let cached = matches!(destination, Destination::Cache(_));
    root.write_file_atomic(&name, bytes, !cached)?;
    if cached {
        let _ = evict_in(&root, MAX_ARTIFACT_CACHE_BYTES, Some(&name));
    }
    let final_path = path.join(name);

    Ok(StagedArtifact {
        path: final_path,
        content_type: resolved_mime,
        byte_count: bytes.len(),
        acquired_sha256,
    })
}

pub fn evict_artifacts_over_budget(
    dir: &Path,
    max_bytes: u64,
    protected_path: Option<&Path>,
) -> Result<usize> {
    let Some(root) = AnchoredDir::open_readonly(dir)? else {
        return Ok(0);
    };
    let protected = protected_path
        .filter(|p| p.parent() == Some(dir))
        .and_then(Path::file_name)
        .and_then(|s| s.to_str());
    evict_in(&root, max_bytes, protected)
}

fn evict_in(root: &AnchoredDir, max_bytes: u64, protected: Option<&str>) -> Result<usize> {
    let mut entries = Vec::new();
    let mut total_bytes = 0u64;
    for name in root.list_names()? {
        if is_artifact_temp_name(&name) || name == "CACHEDIR.TAG" {
            continue;
        }
        // Ignore symlinks, shared files, devices, and entries that disappeared
        // while scanning. Never follow the path again after opening the root.
        let Ok(Some(file)) = root.open_file_read(&name) else {
            continue;
        };
        let meta = file.metadata()?;
        let len = meta.len();
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        total_bytes = total_bytes.saturating_add(len);
        entries.push((name, len, modified));
    }

    if total_bytes <= max_bytes {
        return Ok(0);
    }

    entries.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));

    let mut evicted = 0usize;
    for (path, len, _) in entries {
        if total_bytes <= max_bytes {
            break;
        }
        if protected == Some(path.as_str()) {
            continue;
        }
        if root.unlink(&path).is_ok() {
            total_bytes = total_bytes.saturating_sub(len);
            evicted += 1;
        }
    }

    Ok(evicted)
}

fn is_artifact_temp_name(name: &str) -> bool {
    if name.starts_with(".tmp.") {
        return true;
    }
    let Some((_, rest)) = name.rsplit_once(".tmp.") else {
        return false;
    };
    let Some((pid_str, seq_str)) = rest.split_once('.') else {
        return false;
    };
    !pid_str.is_empty()
        && pid_str.bytes().all(|b| b.is_ascii_digit())
        && !seq_str.is_empty()
        && seq_str.bytes().all(|b| b.is_ascii_digit())
}

/// Verify recognizable file signatures without parsing or rewriting the payload.
pub(crate) fn download_matches_type(content_type: Option<&str>, bytes: &[u8]) -> bool {
    use crate::extract;
    let mime = extract::extract_mime(content_type);
    if !extract::is_html_content_type(content_type)
        && extract::has_positive_html_prefix(bytes, content_type)
    {
        return false;
    }
    let declared_text = mime.as_deref().is_some_and(|ty| {
        ty.starts_with("text/") || matches!(ty, "application/json" | "application/xhtml+xml")
    });
    if declared_text {
        return extract::detect_binary_content_full(content_type, bytes).is_none();
    }
    matches_claimed_magic(mime.as_deref(), detect_magic(bytes))
}

fn matches_claimed_magic(declared_mime: Option<&str>, magic: Option<(&str, &str)>) -> bool {
    let expected = match declared_mime {
        Some("image/png") => Some("png"),
        Some("image/jpeg" | "image/jpg") => Some("jpg"),
        Some("image/gif") => Some("gif"),
        Some("image/webp") => Some("webp"),
        Some("application/pdf" | "application/x-pdf") => Some("pdf"),
        _ => None,
    };
    expected.is_none_or(|exp| magic.map(|(ext, _)| ext) == Some(exp))
}

pub use crate::extract::has_pdf_magic;

fn detect_magic(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(("png", "image/png"))
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(("jpg", "image/jpeg"))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(("gif", "image/gif"))
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(("webp", "image/webp"))
    } else if has_pdf_magic(bytes) {
        Some(("pdf", "application/pdf"))
    } else {
        None
    }
}

fn looks_like_html(bytes: &[u8]) -> bool {
    let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let trimmed = slice
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|i| &slice[i..])
        .unwrap_or(&[]);
    let head = &trimmed[..trimmed.len().min(32)];
    let lower: Vec<u8> = head.iter().map(u8::to_ascii_lowercase).collect();
    lower.starts_with(b"<!doctype html") || lower.starts_with(b"<html")
}

fn mime_to_ext(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "image/svg+xml" => Some("svg"),
        "image/avif" => Some("avif"),
        "application/pdf" => Some("pdf"),
        "text/vtt" => Some("vtt"),
        "application/x-subrip" | "application/srt" => Some("srt"),
        "text/csv" => Some("csv"),
        "text/tab-separated-values" => Some("tsv"),
        "application/json" | "application/schema+json" => Some("json"),
        "application/jsonl" | "application/x-ndjson" => Some("jsonl"),
        "application/yaml" | "text/yaml" | "application/x-yaml" => Some("yaml"),
        "application/vnd.apache.parquet" => Some("parquet"),
        "text/markdown" => Some("md"),
        "text/plain" => Some("txt"),
        "text/html" | "application/xhtml+xml" => Some("html"),
        "application/xml" | "text/xml" => Some("xml"),
        "application/sql" | "text/sql" => Some("sql"),
        "application/msword" => Some("doc"),
        "application/vnd.ms-excel" => Some("xls"),
        "application/vnd.ms-powerpoint" => Some("ppt"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some("docx"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => Some("pptx"),
        "application/vnd.oasis.opendocument.text" => Some("odt"),
        "application/vnd.oasis.opendocument.spreadsheet" => Some("ods"),
        "application/vnd.oasis.opendocument.presentation" => Some("odp"),
        "application/epub+zip" => Some("epub"),
        "application/zip" => Some("zip"),
        m if m.starts_with("application/") && m.ends_with("+json") => Some("json"),
        _ => None,
    }
}

fn extract_url_extension(url: &Url) -> Option<String> {
    let segment = url.path_segments()?.rfind(|s| !s.is_empty())?;
    let (_, ext) = segment.rsplit_once('.')?;
    if ext.is_empty() {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

fn safe_url_ext(ext: &str) -> Option<&'static str> {
    match ext {
        "png" => Some("png"),
        "jpg" | "jpeg" => Some("jpg"),
        "gif" => Some("gif"),
        "webp" => Some("webp"),
        "svg" => Some("svg"),
        "avif" => Some("avif"),
        "pdf" => Some("pdf"),
        "vtt" => Some("vtt"),
        "srt" => Some("srt"),
        "csv" => Some("csv"),
        "tsv" => Some("tsv"),
        "parquet" => Some("parquet"),
        "jsonl" => Some("jsonl"),
        "json" => Some("json"),
        "yaml" | "yml" => Some("yaml"),
        "proto" => Some("proto"),
        "sql" => Some("sql"),
        "txt" => Some("txt"),
        "md" => Some("md"),
        "xml" => Some("xml"),
        "doc" => Some("doc"),
        "xls" => Some("xls"),
        "ppt" => Some("ppt"),
        "docx" => Some("docx"),
        "xlsx" => Some("xlsx"),
        "pptx" => Some("pptx"),
        "odt" => Some("odt"),
        "ods" => Some("ods"),
        "odp" => Some("odp"),
        "epub" => Some("epub"),
        "zip" => Some("zip"),
        _ => None,
    }
}

fn sanitize_stem(url: &Url) -> String {
    let segment = url
        .path_segments()
        .and_then(|mut segs| segs.rfind(|s| !s.is_empty()))
        .unwrap_or("");
    let base = match segment.rsplit_once('.') {
        Some((prefix, _)) if !prefix.is_empty() => prefix,
        _ => segment,
    };
    let clean: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(MAX_STEM_LEN)
        .collect();
    if clean.is_empty() {
        "resource".to_string()
    } else {
        clean
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_state::TempStateDir;
    use std::time::Duration;

    #[test]
    fn stage_artifact_validates_magic_sanitizes_stem_and_rejects_disguised_html() {
        let state = TempStateDir::new();
        let dir = state.path().to_path_buf();
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        let url =
            Url::parse("https://cdn.example.com/../../etc/passwd/arch%20diagram!.png").unwrap();
        let staged = stage_artifact(
            &dir,
            &url,
            Some("image/png"),
            png,
            Some(ResourceKind::Diagram),
        )
        .unwrap();
        assert_eq!(staged.byte_count, png.len());
        assert_eq!(staged.content_type.as_deref(), Some("image/png"));
        let fname = staged.path.file_name().unwrap().to_str().unwrap();
        assert_eq!(staged.acquired_sha256, crate::sha256_hex(png));
        assert_eq!(
            fname,
            format!("{}-arch20diagram.png", staged.acquired_sha256)
        );
        assert_eq!(staged.path.parent().unwrap(), dir.join("artifacts"));
        assert_eq!(std::fs::read(&staged.path).unwrap(), png);

        // Disguised HTML under .png rejected.
        let html = b"  <!DOCTYPE html><html><body>Not found</body></html>";
        let err = stage_artifact(
            &dir,
            &url,
            Some("image/png"),
            html,
            Some(ResourceKind::Diagram),
        )
        .unwrap_err();
        assert!(err.to_string().contains("disguised HTML"));

        // HTML MIME for expected image rejected.
        let err2 = stage_artifact(&dir, &url, Some("text/html"), b"error", None).unwrap_err();
        assert!(err2.to_string().contains("HTML response"));

        // Bad magic for claimed image/png rejected.
        let err3 = stage_artifact(&dir, &url, Some("image/png"), b"not-a-png", None).unwrap_err();
        assert!(err3.to_string().contains("magic bytes"));

        // Empty payload rejected.
        assert!(stage_artifact(&dir, &url, Some("image/png"), b"", None).is_err());

        // Dataset kind maps +json MIME types to .json and rejects HTML payloads.
        let json_url = Url::parse("https://cdn.example.com/api/v1/series").unwrap();
        let staged_ds = stage_artifact(
            &dir,
            &json_url,
            Some("application/vnd.api+json; charset=utf-8"),
            b"{\"items\":[1,2,3]}",
            Some(ResourceKind::Dataset),
        )
        .unwrap();
        assert_eq!(
            staged_ds.path.extension().and_then(|s| s.to_str()),
            Some("json")
        );
        let err_ds_html = stage_artifact(
            &dir,
            &json_url,
            Some("text/html"),
            b"<html><body>Login</body></html>",
            Some(ResourceKind::Dataset),
        )
        .unwrap_err();
        assert!(err_ds_html.to_string().contains("HTML"));
        let err_ds_sniff = stage_artifact(
            &dir,
            &json_url,
            Some("application/json"),
            b"<!DOCTYPE html><html>error</html>",
            Some(ResourceKind::Dataset),
        )
        .unwrap_err();
        assert!(err_ds_sniff.to_string().contains("HTML"));
    }

    #[test]
    fn evict_artifacts_over_budget_removes_oldest_and_respects_protected_path() {
        let state = TempStateDir::new();
        let artifacts = state.join("artifacts");
        AnchoredDir::open_or_create(&artifacts).unwrap();

        let f1 = artifacts.join("0001-old.bin");
        let f2 = artifacts.join("0002-mid.bin");
        let f3 = artifacts.join("0003-new.bin");
        state.write_private_file(&f1, [1u8; 100]);
        std::thread::sleep(Duration::from_millis(20));
        state.write_private_file(&f2, [2u8; 100]);
        std::thread::sleep(Duration::from_millis(20));
        state.write_private_file(&f3, [3u8; 100]);

        // Budget 150 bytes with f1 protected -> f2 evicted first, f3 evicted next, f1 stays.
        let evicted = evict_artifacts_over_budget(&artifacts, 150, Some(&f1)).unwrap();
        assert_eq!(evicted, 2);
        assert!(f1.exists());
        assert!(!f2.exists());
        assert!(!f3.exists());
    }

    #[test]
    fn eviction_and_staging_refuse_a_substituted_artifact_directory() {
        use std::os::unix::fs::symlink;
        let state = TempStateDir::new();
        let outside = TempStateDir::new();
        let file = outside.write_private_file("unrelated.bin", b"untouched");
        let path = state.join("artifacts");
        symlink(outside.path(), &path).unwrap();
        assert!(evict_artifacts_over_budget(&path, 0, None).is_err());
        let url = Url::parse("https://example.org/file.txt").unwrap();
        assert!(stage_artifact(state.path(), &url, Some("text/plain"), b"payload", None).is_err());
        assert_eq!(std::fs::read(file).unwrap(), b"untouched");
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
        let output = stage(
            Destination::PrivateOutput(outside.path().to_owned()),
            &url,
            Some("text/plain"),
            b"private",
            None,
        )
        .unwrap();
        assert_eq!(std::fs::read(output.path).unwrap(), b"private");
        assert!(!outside.join("CACHEDIR.TAG").exists());
    }

    #[test]
    fn has_pdf_magic_checks_within_leading_1024_bytes() {
        assert!(has_pdf_magic(b"%PDF-1.7\n"));
        let mut offset_ok = vec![b' '; 512];
        offset_ok.extend_from_slice(b"%PDF-2.0");
        assert!(has_pdf_magic(&offset_ok));
        let mut past_limit = vec![b' '; 1024];
        past_limit.extend_from_slice(b"%PDF-1.7");
        assert!(!has_pdf_magic(&past_limit));
    }
}
