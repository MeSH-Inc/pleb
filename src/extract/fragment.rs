//! Safe URL fragment target parsing, exact Markdown/source-line resolution, and
//! surface-aware window-start cue formatting (`docs/89` Track 1).

use std::collections::HashMap;

use crate::surface::Surface;

use super::cmark::MarkdownAnalysis;
use super::find::markdown_inline_visible;
use super::{is_concealed_unicode, is_stripped_control, SliceOrigin};

pub(crate) const MAX_FRAGMENT_BYTES: usize = 128;
pub(crate) const MAX_PDF_FRAGMENT_PAGE: u32 = 10_000;
pub(crate) const MAX_SOURCE_FRAGMENT_LINE: u32 = 1_000_000;
pub(crate) const FRAGMENT_NOT_FOUND_WARNING: &str =
    "Requested URL fragment not found; returning document from start.";

/// Validated URL fragment target for bounded Markdown window-starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FragmentTarget {
    Anchor(String),
    PdfPage(u32),
    SourceLines { start: u32, end: u32 },
}

impl FragmentTarget {
    /// Stable user-visible label (always validated, never echoes secrets).
    pub fn label(&self) -> String {
        match self {
            Self::Anchor(anchor) => anchor.clone(),
            Self::PdfPage(page) => format!("page={page}"),
            Self::SourceLines { start, end } if start == end => format!("L{start}"),
            Self::SourceLines { start, end } => format!("L{start}-L{end}"),
        }
    }

    /// Normalized key for request-local search deduplication.
    pub fn normalized_key(&self) -> String {
        match self {
            Self::Anchor(anchor) => anchor.to_ascii_lowercase(),
            Self::PdfPage(page) => format!("page={page}"),
            Self::SourceLines { start, end } if start == end => format!("l{start}"),
            Self::SourceLines { start, end } => format!("l{start}-l{end}"),
        }
    }
}

/// Outcome of validating a raw URL fragment string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FragmentParse {
    None,
    Valid(FragmentTarget),
    IgnoredLandmark,
    InvalidOrRedacted,
}

/// Exact resolved document-absolute byte start for an active fragment jump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedFragment {
    pub(crate) label: String,
    pub(crate) start_offset: usize,
    pub(crate) allow_heading_context: bool,
}

/// Parse and validate a raw URL fragment string strictly once.
pub fn parse_url_fragment(raw: Option<&str>) -> FragmentParse {
    let Some(raw) = raw.filter(|s| !s.is_empty()) else {
        return FragmentParse::None;
    };
    if raw.len() > MAX_FRAGMENT_BYTES * 3 {
        return FragmentParse::InvalidOrRedacted;
    }
    let Some(decoded) = percent_decode_once_strict(raw) else {
        return FragmentParse::InvalidOrRedacted;
    };
    if decoded.is_empty() || decoded.len() > MAX_FRAGMENT_BYTES {
        return FragmentParse::InvalidOrRedacted;
    }
    if decoded
        .chars()
        .any(|c| c.is_control() || is_stripped_control(c) || is_concealed_unicode(c))
    {
        return FragmentParse::InvalidOrRedacted;
    }

    // 1. PDF page fragment (`#page=N`, optional `&...` viewer params ignored without echoing).
    if decoded
        .as_bytes()
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"page="))
    {
        let rest = &decoded[5..];
        let digits = rest.split('&').next().unwrap_or("");
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(page) = digits.parse::<u32>() {
                if (1..=MAX_PDF_FRAGMENT_PAGE).contains(&page) {
                    return FragmentParse::Valid(FragmentTarget::PdfPage(page));
                }
            }
        }
        return FragmentParse::InvalidOrRedacted;
    }

    // 2. Forge source-line range (`#L10`, `#L10-L20`, `#L10-20`).
    if let Some((start, end)) = parse_source_line_fragment(&decoded) {
        return FragmentParse::Valid(FragmentTarget::SourceLines { start, end });
    }

    // 3. Document anchor: forbid query/route/text-directive punctuation, whitespace,
    //    secret tokens/JWTs, and opaque high-entropy tokens.
    if decoded.contains(['=', '&', '/', '?'])
        || decoded.contains(":~:")
        || decoded.chars().any(char::is_whitespace)
    {
        return FragmentParse::InvalidOrRedacted;
    }
    if !decoded
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | ':' | '+' | '-' | '(' | ')'))
    {
        return FragmentParse::InvalidOrRedacted;
    }
    if crate::net_identity::looks_like_secret_token(&decoded) || is_opaque_high_entropy(&decoded) {
        return FragmentParse::InvalidOrRedacted;
    }
    if is_landmark_wrapper_id(&decoded) {
        return FragmentParse::IgnoredLandmark;
    }

    FragmentParse::Valid(FragmentTarget::Anchor(decoded))
}

fn percent_decode_once_strict(raw: &str) -> Option<String> {
    if !raw.contains('%') {
        return Some(raw.to_owned());
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = bytes.get(i + 1).copied().and_then(crate::hex_nibble)?;
            let lo = bytes.get(i + 2).copied().and_then(crate::hex_nibble)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn parse_source_line_fragment(decoded: &str) -> Option<(u32, u32)> {
    let rest = decoded.strip_prefix('L')?;
    if rest.is_empty() {
        return None;
    }
    let (start_str, end_opt) = match rest.split_once('-') {
        Some((a, b)) => (a, Some(b)),
        None => (rest, None),
    };
    if start_str.is_empty() || !start_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let start: u32 = start_str.parse().ok()?;
    if start == 0 || start > MAX_SOURCE_FRAGMENT_LINE {
        return None;
    }
    let end = match end_opt {
        None => start,
        Some(raw_end) => {
            let digits = raw_end.strip_prefix('L').unwrap_or(raw_end);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let parsed: u32 = digits.parse().ok()?;
            if parsed < start || parsed > MAX_SOURCE_FRAGMENT_LINE {
                return None;
            }
            parsed
        }
    };
    Some((start, end))
}

fn is_opaque_high_entropy(token: &str) -> bool {
    if token.len() < 32 {
        return false;
    }
    if !token.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return false;
    }
    let has_digit = token.bytes().any(|b| b.is_ascii_digit());
    let has_alpha = token.bytes().any(|b| b.is_ascii_alphabetic());
    if !has_digit {
        return false;
    }
    let is_hex = token.bytes().all(|b| b.is_ascii_hexdigit());
    let mut seen = [false; 128];
    let mut unique = 0usize;
    for b in token.bytes() {
        if !seen[b as usize] {
            seen[b as usize] = true;
            unique += 1;
        }
    }
    (is_hex && unique >= 8) || (has_alpha && unique >= 12)
}

fn is_landmark_wrapper_id(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "top"
            | "main"
            | "content"
            | "main-content"
            | "body"
            | "page"
            | "root"
            | "app"
            | "wrapper"
            | "header"
            | "footer"
            | "nav"
    ) || lower.starts_with("skip-")
}

/// Normalize a Markdown heading label into a GitHub/CommonMark anchor slug.
pub(crate) fn github_heading_slug(raw: &str) -> String {
    let visible = markdown_inline_visible(raw, true, None);
    let mut slug = String::with_capacity(visible.len());
    for ch in visible.trim().chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                slug.push(lower);
            }
        } else if ch == '-' || ch == '_' {
            slug.push(ch);
        } else if ch.is_whitespace() {
            slug.push('-');
        }
    }
    slug
}

/// Exact GitHub/CommonMark heading slug lookup (with duplicate `-1`, `-2` suffixing)
/// returning the document-absolute byte start of the matching heading.
/// Never performs fuzzy substring or prefix matching.
pub(crate) fn find_markdown_slug_offset(markdown: &str, target: &str) -> Option<usize> {
    let target_lower = target.to_lowercase();
    let stripped_uc = target_lower
        .strip_prefix("user-content-")
        .unwrap_or(&target_lower);
    let analysis = MarkdownAnalysis::new(markdown);
    let mut counts: HashMap<String, usize> = HashMap::new();
    for heading in analysis.headings() {
        let base_slug = github_heading_slug(&heading.label);
        if base_slug.is_empty() {
            continue;
        }
        let seen = counts.entry(base_slug.clone()).or_insert(0);
        let slug = if *seen == 0 {
            base_slug
        } else {
            format!("{base_slug}-{}", *seen)
        };
        *seen += 1;
        if slug == target_lower || slug == stripped_uc {
            return Some(heading.start);
        }
    }
    None
}

/// Compute the document-absolute byte offset for 1-based line `start_line` (with up to 3
/// lines of leading context) inside `content[code_start..]`. Returns `None` if `start_line`
/// is out of range for the source body.
pub(crate) fn find_source_line_offset(
    content: &str,
    code_start: usize,
    code_end: usize,
    start_line: u32,
) -> Option<usize> {
    if start_line == 0 || code_start > code_end || code_end > content.len() {
        return None;
    }
    let body = &content[code_start..code_end];
    if body.is_empty() {
        return None;
    }
    let target_line = start_line as usize;
    let context_line = target_line.saturating_sub(3).max(1);
    let mut line_no = 1usize;
    let mut context_offset: Option<usize> = (context_line == 1).then_some(code_start);
    let mut target_found = target_line == 1;
    for (idx, b) in body.bytes().enumerate() {
        if b == b'\n' {
            let next_start = code_start + idx + 1;
            if next_start >= code_end {
                break;
            }
            line_no += 1;
            if line_no == context_line {
                context_offset = Some(next_start);
            }
            if line_no == target_line {
                target_found = true;
                break;
            }
        }
    }
    target_found.then_some(context_offset?)
}

/// Find the enclosing ATX/setext heading line immediately preceding `start_offset`
/// so sub-block anchor jumps (`<dt id>`, `<p id>`) retain section context without
/// shifting document-absolute `next_offset` coordinates.
pub(crate) fn enclosing_heading_prefix(
    markdown: &str,
    start_offset: usize,
    max_prefix_bytes: usize,
) -> Option<String> {
    if start_offset == 0 || start_offset >= markdown.len() || max_prefix_bytes < 8 {
        return None;
    }
    let tail = &markdown[start_offset..];
    if super::markdown::split_atx_heading(tail.trim_start_matches([' ', '\t'])).is_some() {
        return None;
    }
    let analysis = MarkdownAnalysis::new(markdown);
    let heading = analysis
        .headings()
        .iter()
        .rev()
        .find(|h| h.start < start_offset)?;
    let hashes = "#".repeat(usize::from(heading.level.clamp(1, 6)));
    let label = heading.label.trim();
    if label.is_empty() {
        return None;
    }
    let prefix = format!("{hashes} {label}\n\n");
    (prefix.len() <= max_prefix_bytes).then_some(prefix)
}

/// Format a surface-aware fragment window-start cue without leaking CLI flags into MCP.
pub fn format_fragment_cue(label: &str, origin: SliceOrigin, surface: Surface) -> String {
    let start = origin.start_offset;
    let end = start.saturating_add(origin.source_bytes);
    let total = origin.total_bytes.max(end);
    let recovery = match surface {
        Surface::CliFetch | Surface::CliExtract | Surface::CliSearch => {
            "fetch without fragment or pass --outline for full page."
        }
        _ => "fetch without fragment or inspect outline with expected_sha256 for full page.",
    };
    format!("Jumped to #{label} (bytes {start}..{end} of {total}); {recovery}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_special_and_anchor_fragments_and_rejects_secrets_and_landmarks() {
        assert_eq!(parse_url_fragment(None), FragmentParse::None);
        assert_eq!(parse_url_fragment(Some("")), FragmentParse::None);

        assert_eq!(
            parse_url_fragment(Some("page=4")),
            FragmentParse::Valid(FragmentTarget::PdfPage(4))
        );
        assert_eq!(
            parse_url_fragment(Some("PAGE=12&zoom=150")),
            FragmentParse::Valid(FragmentTarget::PdfPage(12))
        );
        assert_eq!(
            parse_url_fragment(Some("page=0")),
            FragmentParse::InvalidOrRedacted
        );
        assert_eq!(
            parse_url_fragment(Some("page=10001")),
            FragmentParse::InvalidOrRedacted
        );

        assert_eq!(
            parse_url_fragment(Some("L10")),
            FragmentParse::Valid(FragmentTarget::SourceLines { start: 10, end: 10 })
        );
        assert_eq!(
            parse_url_fragment(Some("L10-L20")),
            FragmentParse::Valid(FragmentTarget::SourceLines { start: 10, end: 20 })
        );
        assert_eq!(
            parse_url_fragment(Some("L10-25")),
            FragmentParse::Valid(FragmentTarget::SourceLines { start: 10, end: 25 })
        );

        assert_eq!(
            parse_url_fragment(Some("json.dumps")),
            FragmentParse::Valid(FragmentTarget::Anchor("json.dumps".into()))
        );
        assert_eq!(
            parse_url_fragment(Some("Array_(data_structure)")),
            FragmentParse::Valid(FragmentTarget::Anchor("Array_(data_structure)".into()))
        );
        assert_eq!(
            parse_url_fragment(Some("%E6%A6%82%E8%A6%81")),
            FragmentParse::Valid(FragmentTarget::Anchor("概要".into()))
        );

        // Landmarks ignored silently.
        for landmark in ["top", "MAIN", "main-content", "skip-to-content", "wrapper"] {
            assert_eq!(
                parse_url_fragment(Some(landmark)),
                FragmentParse::IgnoredLandmark,
                "landmark={landmark}"
            );
        }

        // Secrets, JWTs, text directives, query/route fragments rejected.
        for bad in [
            "access_token=supersecret123",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abc123def456ghi",
            "ghp_1234567890abcdef1234567890abcdef1234",
            ":~:text=hello",
            "/guide/intro",
            "a1b2c3d4e5f60718293a4b5c6d7e8f90",
            "bad%ZZescape",
        ] {
            assert_eq!(
                parse_url_fragment(Some(bad)),
                FragmentParse::InvalidOrRedacted,
                "bad={bad}"
            );
        }
    }

    #[test]
    fn exact_markdown_slug_handles_duplicates_and_rejects_fuzzy_prefix() {
        let md = "# Intro\n\n## API Usage\n\nFirst.\n\n## API Usage\n\nSecond.\n\n## Page 40\n\nForty.\n";
        let first = find_markdown_slug_offset(md, "api-usage").expect("first heading");
        assert!(md[first..].starts_with("## API Usage\n\nFirst."));
        let second = find_markdown_slug_offset(md, "api-usage-1").expect("second heading");
        assert!(md[second..].starts_with("## API Usage\n\nSecond."));
        assert!(find_markdown_slug_offset(md, "page-4").is_none());
        assert!(find_markdown_slug_offset(md, "api").is_none());
    }
}
