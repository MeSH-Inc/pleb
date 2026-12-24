use std::collections::HashSet;
use std::net::IpAddr;
use url::Url;

use crate::extract::data::DataFormat;
use crate::policy::parent_domain;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawSourceKind {
    Markdown,
    StructuredData(DataFormat),
    Code { language: Option<&'static str> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSourceCandidate {
    pub raw_url: Url,
    pub filename: String,
    pub kind: RawSourceKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedRewriteCandidate {
    pub feed_url: Url,
}

fn ends_with_feed_or_json_ext(path: &str) -> bool {
    let bytes = path.as_bytes();
    (bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".rss"))
        || (bytes.len() >= 5 && bytes[bytes.len() - 5..].eq_ignore_ascii_case(b".json"))
}

fn canonical_reddit_sort(sort: &str) -> Option<&'static str> {
    if sort.eq_ignore_ascii_case("new") {
        Some("new")
    } else if sort.eq_ignore_ascii_case("top") {
        Some("top")
    } else if sort.eq_ignore_ascii_case("hot") {
        Some("hot")
    } else if sort.eq_ignore_ascii_case("rising") {
        Some("rising")
    } else {
        None
    }
}

/// Resolve deterministic feed rewrites (e.g. anonymous Reddit `.rss`) kept
/// strictly separate from forge raw-source rewrites so `pleb evidence capture`
/// is never silently redirected to a feed.
pub fn resolve_feed_rewrite(url: &Url) -> Option<FeedRewriteCandidate> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() || url.port().is_some() {
        return None;
    }
    if !matches!(
        url.host_str()?,
        "reddit.com" | "www.reddit.com" | "old.reddit.com" | "new.reddit.com" | "np.reddit.com"
    ) {
        return None;
    }

    if ends_with_feed_or_json_ext(url.path().trim_end_matches('/')) {
        return None;
    }

    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let normalized_path = match segments.as_slice() {
        [] => String::new(),
        ["search"] => "search".to_string(),
        ["r", sub] => format!("r/{sub}"),
        ["r", sub, sort] => format!("r/{sub}/{}", canonical_reddit_sort(sort)?),
        ["comments", id] => format!("comments/{id}"),
        ["comments", id, slug] => format!("comments/{id}/{slug}"),
        ["comments", id, slug, cid] => format!("comments/{id}/{slug}/{cid}"),
        ["r", sub, "comments", id] => format!("r/{sub}/comments/{id}"),
        ["r", sub, "comments", id, slug] => format!("r/{sub}/comments/{id}/{slug}"),
        ["r", sub, "comments", id, slug, cid] => format!("r/{sub}/comments/{id}/{slug}/{cid}"),
        ["u", name] => format!("u/{name}"),
        ["user", name] => format!("user/{name}"),
        _ => return None,
    };

    let mut feed_url = Url::parse(&format!("https://www.reddit.com/{normalized_path}.rss")).ok()?;
    if let Some(query) = url.query().filter(|q| !q.is_empty()) {
        feed_url.set_query(Some(query));
    }
    Some(FeedRewriteCandidate { feed_url })
}

fn forge_file_candidate(filename: &str, raw_url: String) -> Option<RawSourceCandidate> {
    let kind = classify_filename(filename)?;
    Some(RawSourceCandidate {
        raw_url: Url::parse(&raw_url).ok()?,
        filename: filename.to_string(),
        kind,
    })
}

/// Resolve deterministic raw-source URLs for supported code forges
/// (GitHub blobs, GitLab blobs, GitHub Gists, and Codeberg/Forgejo files).
pub fn resolve_raw_source_candidate(url: &Url) -> Option<RawSourceCandidate> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?;
    let collect_segments = || {
        url.path_segments()
            .map(|s| s.filter(|seg| !seg.is_empty()).collect::<Vec<_>>())
    };

    match host {
        "github.com" | "www.github.com" => {
            let segments = collect_segments()?;
            if segments.len() < 5 || segments[2] != "blob" {
                return None;
            }
            forge_file_candidate(
                segments.last()?,
                format!(
                    "https://raw.githubusercontent.com/{}/{}/{}",
                    segments[0],
                    segments[1],
                    segments[3..].join("/")
                ),
            )
        }
        "gitlab.com" | "www.gitlab.com" => {
            let segments = collect_segments()?;
            let dash_pos = segments.windows(2).position(|w| w == ["-", "blob"])?;
            if dash_pos < 2 || segments.len() < dash_pos + 4 {
                return None;
            }
            forge_file_candidate(
                segments.last()?,
                format!(
                    "https://gitlab.com/{}/-/raw/{}",
                    segments[..dash_pos].join("/"),
                    segments[dash_pos + 2..].join("/")
                ),
            )
        }
        "gist.github.com" => {
            let segments = collect_segments()?;
            if segments.len() != 2 {
                return None;
            }
            let (user, gist_id) = (segments[0], segments[1]);
            if gist_id.len() < 8 || !gist_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return None;
            }
            Some(RawSourceCandidate {
                raw_url: Url::parse(&format!(
                    "https://gist.githubusercontent.com/{user}/{gist_id}/raw"
                ))
                .ok()?,
                filename: gist_id.to_string(),
                kind: RawSourceKind::Code { language: None },
            })
        }
        "codeberg.org" | "www.codeberg.org" => {
            let segments = collect_segments()?;
            if url.path().ends_with('/')
                || segments.len() < 6
                || segments[2] != "src"
                || !matches!(segments[3], "branch" | "tag" | "commit")
            {
                return None;
            }
            forge_file_candidate(
                segments.last()?,
                format!(
                    "https://codeberg.org/{}/{}/raw/{}",
                    segments[0],
                    segments[1],
                    segments[3..].join("/")
                ),
            )
        }
        _ => None,
    }
}

/// Parse an RFC 8288 `Link` header for an `alternate` Markdown target
/// (`type="text/markdown"` or `type="text/x-markdown"`), enforcing SSRF and
/// no-HTTPS-downgrade guards against `base`.
pub fn parse_markdown_link_header(header: &str, base: &Url) -> Option<Url> {
    for entry in split_link_entries(header) {
        let trimmed = entry.trim();
        let Some(rest) = trimmed.strip_prefix('<') else {
            continue;
        };
        let (target_raw, params_raw) = match rest.split_once('>') {
            Some(pair) => pair,
            None => continue,
        };
        let target = target_raw.trim();
        if target.is_empty() {
            continue;
        }

        let mut is_alternate = false;
        let mut is_markdown = false;
        for param in split_params(params_raw) {
            let Some((key, val)) = param.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let val = unquote_param(val.trim());
            if key.eq_ignore_ascii_case("rel") {
                if val
                    .split_ascii_whitespace()
                    .any(|tok| tok.eq_ignore_ascii_case("alternate"))
                {
                    is_alternate = true;
                }
            } else if key.eq_ignore_ascii_case("type") && is_markdown_content_type(Some(val)) {
                is_markdown = true;
            }
        }

        if is_alternate && is_markdown {
            if let Ok(resolved) = base.join(target) {
                if is_safe_alternate_url(base, &resolved) {
                    return Some(resolved);
                }
            }
        }
    }
    None
}

fn mime_prefix(content_type: Option<&str>) -> Option<&str> {
    let mime = content_type?.split(';').next()?.trim();
    (!mime.is_empty()).then_some(mime)
}

pub fn is_markdown_content_type(content_type: Option<&str>) -> bool {
    mime_prefix(content_type).is_some_and(|mime| {
        mime.eq_ignore_ascii_case("text/markdown") || mime.eq_ignore_ascii_case("text/x-markdown")
    })
}

pub fn is_mirror_acceptable_content_type(content_type: Option<&str>) -> bool {
    is_markdown_content_type(content_type)
        || mime_prefix(content_type).is_some_and(|mime| mime.eq_ignore_ascii_case("text/plain"))
}

pub fn is_safe_alternate_url(base: &Url, target: &Url) -> bool {
    if !is_safe_subresource_url(base, target) {
        return false;
    }
    let (Some(base_host), Some(target_host)) = (base.host_str(), target.host_str()) else {
        return false;
    };
    same_origin_or_parent_domain(base_host, target_host)
        && base.port_or_known_default() == target.port_or_known_default()
}

pub fn is_safe_subresource_url(parent: &Url, target: &Url) -> bool {
    if !matches!(parent.scheme(), "http" | "https") || !matches!(target.scheme(), "http" | "https")
    {
        return false;
    }
    if !target.username().is_empty() || target.password().is_some() {
        return false;
    }
    if parent.scheme() == "https" && target.scheme() != "https" {
        return false;
    }
    let (Some(parent_host), Some(target_host)) = (parent.host_str(), target.host_str()) else {
        return false;
    };

    if is_local_or_private_host(parent_host) {
        return parent_host.eq_ignore_ascii_case(target_host)
            && parent.port_or_known_default() == target.port_or_known_default();
    }

    !is_local_or_private_host(target_host)
}

/// Validate an HTTP `3xx` redirect hop from `origin` to `target`:
/// both must be `http`/`https`, `target` must not embed userinfo credentials,
/// public origins cannot pivot to local/private/IMDS hosts, and local/private
/// origins cannot pivot across hosts (e.g. `127.0.0.1` -> IMDS).
pub fn is_safe_redirect_url(origin: &Url, target: &Url) -> bool {
    if !matches!(origin.scheme(), "http" | "https") || !matches!(target.scheme(), "http" | "https")
    {
        return false;
    }
    if !target.username().is_empty() || target.password().is_some() {
        return false;
    }
    let (Some(origin_host), Some(target_host)) = (origin.host_str(), target.host_str()) else {
        return false;
    };
    if is_local_or_private_host(origin_host) {
        return origin_host.eq_ignore_ascii_case(target_host);
    }
    !is_local_or_private_host(target_host)
}

pub fn compute_safe_referer(parent: &Url, target: &Url) -> Option<String> {
    if !matches!(parent.scheme(), "http" | "https") || !matches!(target.scheme(), "http" | "https")
    {
        return None;
    }
    if parent.scheme() == "https" && target.scheme() == "http" {
        return None;
    }
    if parent.origin() == target.origin() {
        let mut sanitized = parent.clone();
        let _ = sanitized.set_username("");
        let _ = sanitized.set_password(None);
        sanitized.set_fragment(None);
        Some(sanitized.into())
    } else {
        Some(format!("{}/", parent.origin().ascii_serialization()))
    }
}

fn classify_filename(filename: &str) -> Option<RawSourceKind> {
    let lower = filename.to_ascii_lowercase();

    if lower == "dockerfile" || lower.starts_with("dockerfile.") {
        return Some(RawSourceKind::Code {
            language: Some("dockerfile"),
        });
    }
    if lower == "makefile" || lower == "gnumakefile" {
        return Some(RawSourceKind::Code {
            language: Some("makefile"),
        });
    }

    if let Some((_, ext)) = lower.rsplit_once('.') {
        if is_binary_extension(ext) {
            return None;
        }
        let language = match ext {
            "md" | "markdown" | "mdx" => return Some(RawSourceKind::Markdown),
            "csv" => return Some(RawSourceKind::StructuredData(DataFormat::Csv)),
            "tsv" => return Some(RawSourceKind::StructuredData(DataFormat::Tsv)),
            "json" => return Some(RawSourceKind::StructuredData(DataFormat::Json)),
            "ndjson" | "jsonl" => return Some(RawSourceKind::StructuredData(DataFormat::Ndjson)),
            "rs" => Some("rust"),
            "py" => Some("python"),
            "js" | "mjs" | "cjs" => Some("javascript"),
            "ts" | "mts" | "cts" => Some("typescript"),
            "tsx" => Some("tsx"),
            "jsx" => Some("jsx"),
            "go" => Some("go"),
            "c" | "h" => Some("c"),
            "cpp" | "cc" | "cxx" | "hpp" | "hh" => Some("cpp"),
            "m" | "mm" => Some("objc"),
            "java" => Some("java"),
            "kt" | "kts" => Some("kotlin"),
            "swift" => Some("swift"),
            "rb" => Some("ruby"),
            "sh" | "bash" => Some("bash"),
            "zsh" => Some("zsh"),
            "toml" => Some("toml"),
            "yaml" | "yml" => Some("yaml"),
            "jsonc" => Some("json"),
            "sql" => Some("sql"),
            "css" | "scss" => Some("css"),
            "html" | "htm" => Some("html"),
            "xml" | "svg" => Some("xml"),
            "proto" => Some("protobuf"),
            _ => None,
        };
        return Some(RawSourceKind::Code { language });
    }

    Some(RawSourceKind::Code { language: None })
}

fn is_binary_extension(ext: &str) -> bool {
    matches!(
        ext,
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "bmp"
            | "ico"
            | "tiff"
            | "tif"
            | "avif"
            | "heic"
            | "pdf"
            | "zip"
            | "tar"
            | "gz"
            | "tgz"
            | "bz2"
            | "xz"
            | "7z"
            | "rar"
            | "wasm"
            | "exe"
            | "dll"
            | "so"
            | "dylib"
            | "bin"
            | "class"
            | "jar"
            | "pyc"
            | "pyo"
            | "o"
            | "a"
            | "mp3"
            | "mp4"
            | "mov"
            | "avi"
            | "mkv"
            | "wav"
            | "flac"
            | "ogg"
            | "webm"
            | "woff"
            | "woff2"
            | "ttf"
            | "otf"
            | "eot"
            | "xls"
            | "xlsx"
            | "doc"
            | "docx"
            | "ppt"
            | "pptx"
            | "sqlite"
            | "db"
            | "parquet"
            | "dmg"
            | "iso"
            | "deb"
            | "rpm"
            | "apk"
    )
}

fn split_link_entries(header: &str) -> Vec<&str> {
    let mut entries = Vec::new();
    let mut start = 0;
    let mut in_angles = false;
    let mut in_quotes = false;
    let mut escaped = false;

    for (idx, ch) in header.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' if !in_angles => in_quotes = !in_quotes,
            '<' if !in_quotes => in_angles = true,
            '>' if !in_quotes => in_angles = false,
            ',' if !in_angles && !in_quotes => {
                entries.push(&header[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start <= header.len() {
        entries.push(&header[start..]);
    }
    entries
}

fn split_params(params: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;

    for (idx, ch) in params.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                let part = params[start..idx].trim();
                if !part.is_empty() {
                    parts.push(part);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < params.len() {
        let part = params[start..].trim();
        if !part.is_empty() {
            parts.push(part);
        }
    }
    parts
}

fn unquote_param(val: &str) -> &str {
    val.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(val)
}

fn is_private_v4(v4: std::net::Ipv4Addr) -> bool {
    matches!(
        v4.octets(),
        [0 | 10 | 127 | 224..=255, ..]
            | [100, 64..=127, ..]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 0, 0 | 2, _]
            | [192, 88, 99, _]
            | [192, 168, ..]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
    )
}

pub fn is_loopback_host(host: &str) -> bool {
    let normalized = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if normalized == "localhost" || normalized.ends_with(".localhost") {
        return true;
    }
    if let Ok(ip) = normalized.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_loopback(),
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    return v4.is_loopback();
                }
                v6.is_loopback()
            }
        };
    }
    false
}

/// Whether `ip` is not a public address, or is one that leads back to this computer or its
/// network.
pub fn is_local_or_private_ip(ip: IpAddr) -> bool {
    is_local_or_private_ip_with(ip, &mut super::attached::InterfaceSnapshot::new())
}

fn is_local_or_private_ip_with(
    ip: IpAddr,
    ifaces: &mut super::attached::InterfaceSnapshot,
) -> bool {
    is_reserved_ip(ip) || ifaces.is_attached(ip)
}

fn is_reserved_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_v4(v4),
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            if segments[0] & 0xe000 != 0x2000 {
                return true;
            }
            match segments {
                [0x2001, 1, 0, 0, 0, 0, 0, 1..=3]
                | [0x2001, 3, ..]
                | [0x2001, 4, 0x112, ..]
                | [0x2001, 0x30..=0x3f, ..] => false,
                [0x2001, 0..=0x1ff | 0xdb8, ..] | [0x2002, ..] | [0x3fff, 0..=0x0fff, ..] => true,
                _ => false,
            }
        }
    }
}

/// Public egress requires a nonempty DNS answer set containing only public addresses.
pub fn resolved_addresses_are_public(addresses: &[std::net::SocketAddr]) -> bool {
    let mut ifaces = super::attached::InterfaceSnapshot::new();
    !addresses.is_empty()
        && addresses
            .iter()
            .all(|addr| !is_local_or_private_ip_with(addr.ip(), &mut ifaces))
}

/// What a non-public address leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalKind {
    /// This computer.
    Loopback,
    /// The link, where cloud hosts serve their metadata.
    LinkLocal,
    /// Another address of this computer, or a private network.
    Private,
}

/// `None` for an address a page may name.
///
/// Two kinds of answer look reserved but stand for a public site: a VPN or proxy tool may answer
/// every name from 198.18.0.0/15 and route it itself, and an IPv6-only network answers with the
/// IPv4 address inside 64:ff9b::/96.
#[cfg(test)]
fn local_kind(ip: IpAddr) -> Option<LocalKind> {
    local_kind_with(ip, &mut super::attached::InterfaceSnapshot::new())
}

fn local_kind_with(
    ip: IpAddr,
    ifaces: &mut super::attached::InterfaceSnapshot,
) -> Option<LocalKind> {
    let ip = match ip {
        IpAddr::V6(v6) => match v6.segments() {
            [0, 0, 0, 0, 0, 0xffff, high, low] | [0x64, 0xff9b, 0, 0, 0, 0, high, low] => {
                IpAddr::V4(((u32::from(high) << 16) | u32::from(low)).into())
            }
            _ => ip,
        },
        IpAddr::V4(_) => ip,
    };
    match ip {
        IpAddr::V4(v4) => match v4.octets() {
            [198, 18 | 19, ..] => return None,
            [0 | 127, ..] => return Some(LocalKind::Loopback),
            [169, 254, ..] => return Some(LocalKind::LinkLocal),
            _ => {}
        },
        IpAddr::V6(v6) if v6.is_loopback() || v6.is_unspecified() => {
            return Some(LocalKind::Loopback)
        }
        IpAddr::V6(v6) if v6.segments()[0] & 0xffc0 == 0xfe80 => return Some(LocalKind::LinkLocal),
        IpAddr::V6(_) => {}
    }
    is_local_or_private_ip_with(ip, ifaces).then_some(LocalKind::Private)
}

/// Whether any of `addresses` is one that a page on a public site must not send pleb to.
pub fn leads_to_local(addresses: &[std::net::SocketAddr]) -> bool {
    let mut ifaces = super::attached::InterfaceSnapshot::new();
    addresses
        .iter()
        .any(|addr| local_kind_with(addr.ip(), &mut ifaces).is_some())
}

/// Whether the host with addresses `from` is itself on the kind of network that `to` leads to.
pub fn reaches_same_kind(from: &[std::net::SocketAddr], to: &[std::net::SocketAddr]) -> bool {
    let mut ifaces = super::attached::InterfaceSnapshot::new();
    let from: Vec<_> = from
        .iter()
        .map(|addr| local_kind_with(addr.ip(), &mut ifaces))
        .collect();
    !from.is_empty()
        && !from.contains(&None)
        && to.iter().all(|addr| {
            local_kind_with(addr.ip(), &mut ifaces).is_none_or(|kind| from.contains(&Some(kind)))
        })
}

fn is_ambiguous_numeric_ipv4(norm: &str) -> bool {
    if norm.is_empty() {
        return false;
    }
    let all_num_or_dot = norm
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f' | b'x' | b'.'));
    if !all_num_or_dot {
        return false;
    }
    let tld = norm.rsplit_once('.').map_or(norm, |(_, tail)| tail);
    tld.as_bytes().first().is_some_and(u8::is_ascii_digit)
}

pub fn is_local_or_private_host(host: &str) -> bool {
    if host.is_empty() {
        return true;
    }
    let (inner, bracketed) = if host.len() >= 2 && host.starts_with('[') && host.ends_with(']') {
        (&host[1..host.len() - 1], true)
    } else {
        (host, false)
    };
    // Fail closed on repeated, nested, or unmatched brackets (e.g. "[[::1]]", "[::1").
    if inner.as_bytes().iter().any(|&b| b == b'[' || b == b']') {
        return true;
    }
    let trimmed = if bracketed {
        inner
    } else {
        inner.trim_end_matches('.')
    };
    if trimmed.is_empty() || trimmed.len() >= 256 {
        return true;
    }
    if trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return true;
    }
    let normalized = trimmed.to_ascii_lowercase();
    if bracketed {
        return match normalized.parse::<std::net::Ipv6Addr>() {
            Ok(v6) => is_local_or_private_ip(IpAddr::V6(v6)),
            Err(_) => true,
        };
    }
    if normalized == "localhost"
        || normalized.ends_with(".localhost")
        || normalized.ends_with(".local")
        || normalized.ends_with(".internal")
    {
        return true;
    }
    if let Ok(ip) = normalized.parse::<IpAddr>() {
        return is_local_or_private_ip(ip);
    }
    if normalized.contains(':') {
        // Unparsed colon (e.g. IPv6 zone ID or unstripped host:port) fails closed.
        return true;
    }
    is_ambiguous_numeric_ipv4(&normalized)
}

pub(crate) fn canonical_url_host(url: &Url) -> Option<String> {
    Some(match url.host()? {
        url::Host::Ipv6(ip) => format!("[{ip}]"),
        url::Host::Ipv4(ip) => ip.to_string(),
        url::Host::Domain(d) => d.to_ascii_lowercase(),
    })
}

pub(crate) fn same_origin_or_parent_domain(base_host: &str, target_host: &str) -> bool {
    let a = base_host.trim_end_matches('.').to_ascii_lowercase();
    let b = target_host.trim_end_matches('.').to_ascii_lowercase();
    if a == b {
        return true;
    }
    if a.parse::<IpAddr>().is_ok() || b.parse::<IpAddr>().is_ok() {
        return false;
    }
    if is_subdomain_of(&a, &b) || is_subdomain_of(&b, &a) {
        return true;
    }
    match (parent_domain(&a), parent_domain(&b)) {
        (Some(pa), Some(pb)) => pa == pb && !is_shared_public_suffix(pa),
        _ => false,
    }
}

fn is_subdomain_of(child: &str, parent: &str) -> bool {
    parent.contains('.')
        && !is_shared_public_suffix(parent)
        && child.len() > parent.len() + 1
        && child.ends_with(parent)
        && child.as_bytes()[child.len() - parent.len() - 1] == b'.'
}

fn is_shared_public_suffix(domain: &str) -> bool {
    crate::policy::public_suffix::registrable_domain(domain).is_none()
}

/// Whether a parsed URL lies within `site` (`host[/path]`): the host or a subdomain of it, and
/// when `site` has a path, that path or a page beneath it.
fn url_matches_site(parsed: &Url, site: &str) -> bool {
    let Some(host) = parsed.host_str() else {
        return true;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let (site_host, site_path) = site.split_once('/').unwrap_or((site, ""));
    let site_host = site_host.to_ascii_lowercase();
    let site_host = site_host.split(':').next().unwrap_or_default();
    let site_host = site_host.strip_prefix("*.").unwrap_or(site_host);
    let site_host = site_host.strip_prefix("www.").unwrap_or(site_host);
    let host_matches = host == site_host
        || host
            .strip_suffix(site_host)
            .is_some_and(|rest| rest.ends_with('.'));
    if !host_matches {
        return false;
    }
    let site_path = site_path.trim_matches('/').to_ascii_lowercase();
    if site_path.is_empty() {
        return true;
    }
    let path = parsed.path().trim_start_matches('/').to_ascii_lowercase();
    path.strip_prefix(&site_path)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether `url` lies within `site` (`host[/path]`): the host or a subdomain of it, and when
/// `site` has a path, that path or a page beneath it. Unparseable URLs are kept.
pub fn result_matches_site(url: &str, site: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return true;
    };
    url_matches_site(&parsed, site)
}

/// Whether `url` matches any domain/path entry in `sites`.
pub fn result_matches_any_site(url: &str, sites: &[String]) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return !sites.is_empty();
    };
    sites.iter().any(|site| url_matches_site(&parsed, site))
}

/// Returns the fragment-free URL used for deduplicating publisher reads.
/// The fragment is never sent to the publisher; distinct query strings remain distinct.
pub fn read_destination(raw: &str) -> &str {
    raw.split_once('#').map_or(raw, |(url, _)| url)
}

fn parsed_in_read_scope(url: &Url, site: &str) -> bool {
    let host = site.split('/').next().unwrap_or_default();
    let port_matches = host.split_once(':').is_none_or(|(_, port)| {
        port.parse::<u16>()
            .is_ok_and(|port| Some(port) == url.port_or_known_default())
    });
    port_matches
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url_matches_site(url, site)
}

/// Publisher reads fail closed on malformed targets, userinfo, non-HTTP(S) schemes, and a
/// different explicit port. Link-only search keeps its permissive filter.
pub fn in_read_scope(raw: &str, site: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    parsed_in_read_scope(&url, site)
}

/// Normalize a single `site:` / `exclude_site:` host or `host/path` value.
pub fn normalize_site(raw: &str) -> Option<String> {
    let mut s = raw.trim().trim_matches(|c| c == '(' || c == ')');
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("https://") {
        s = &s[8..];
    } else if lower.starts_with("http://") {
        s = &s[7..];
    }
    let cleaned = s.trim_matches('/').trim();
    (!cleaned.is_empty()).then(|| cleaned.to_string())
}

/// Splits a comma-separated domain/path filter into normalized, deduplicated entries.
pub fn normalize_sites(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for part in raw.split(',') {
        if let Some(norm) = normalize_site(part) {
            if seen.insert(norm.to_ascii_lowercase()) {
                out.push(norm);
            }
        }
    }
    out
}

/// Positive site constraints: comma-separated `--site` entries, else inline `site:` tokens.
pub fn site_constraints(query: &str, site: Option<&str>) -> Vec<String> {
    if let Some(site) = site {
        return normalize_sites(site);
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw_token in query.split_whitespace() {
        let token = raw_token.trim_matches(|c| c == '(' || c == ')');
        if let Some((prefix, value)) = token.split_at_checked(5) {
            if prefix.eq_ignore_ascii_case("site:") {
                if let Some(norm) = normalize_site(value) {
                    if seen.insert(norm.to_ascii_lowercase()) {
                        out.push(norm);
                    }
                }
            }
        }
    }
    out
}

/// Negative site constraints: comma-separated `--exclude-site` entries plus inline `-site:` tokens.
pub fn exclude_site_constraints(query: &str, exclude_site: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(raw) = exclude_site {
        for norm in normalize_sites(raw) {
            if seen.insert(norm.to_ascii_lowercase()) {
                out.push(norm);
            }
        }
    }
    for raw_token in query.split_whitespace() {
        let token = raw_token.trim_matches(|c| c == '(' || c == ')');
        if let Some((prefix, value)) = token.split_at_checked(6) {
            if prefix.eq_ignore_ascii_case("-site:") {
                if let Some(norm) = normalize_site(value) {
                    if seen.insert(norm.to_ascii_lowercase()) {
                        out.push(norm);
                    }
                }
            }
        }
    }
    out
}

/// Whether `raw` lies in publisher read scope for any entry in `sites`.
/// Parses `raw` once regardless of how many entries are in `sites`.
pub fn in_any_read_scope(raw: &str, sites: &[String]) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    sites.iter().any(|site| parsed_in_read_scope(&url, site))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_sorted_by_what_they_lead_to() {
        use LocalKind::{LinkLocal, Loopback, Private};
        for (ip, kind) in [
            ("93.184.216.34", None),
            ("2606:4700:4700::1111", None),
            ("127.0.0.1", Some(Loopback)),
            ("0.0.0.0", Some(Loopback)),
            ("::1", Some(Loopback)),
            ("::", Some(Loopback)),
            ("::ffff:127.0.0.1", Some(Loopback)),
            ("169.254.169.254", Some(LinkLocal)),
            ("fe80::1", Some(LinkLocal)),
            ("10.0.0.1", Some(Private)),
            ("192.168.1.1", Some(Private)),
            ("100.64.0.1", Some(Private)),
            ("fd00:ec2::254", Some(Private)),
            // Stand-ins for a public site: a VPN tool's answer, and IPv4 over an IPv6-only network.
            ("198.18.0.7", None),
            ("64:ff9b::5db8:d822", None),
            ("64:ff9b::7f00:1", Some(Loopback)),
            ("64:ff9b::a00:1", Some(Private)),
        ] {
            assert_eq!(local_kind(ip.parse().unwrap()), kind, "{ip}");
        }
        let at = |ip: &str| std::net::SocketAddr::new(ip.parse().unwrap(), 80);
        // One local answer among public ones is enough to refuse the name.
        assert!(leads_to_local(&[at("93.184.216.34"), at("127.0.0.1")]));
        // A host that is only partly private is not a private host.
        let private = [at("10.0.0.1")];
        assert!(reaches_same_kind(&private, &[at("10.9.9.9")]));
        assert!(!reaches_same_kind(
            &private,
            &[at("10.9.9.9"), at("127.0.0.1")]
        ));
        assert!(!reaches_same_kind(
            &[at("10.0.0.1"), at("93.184.216.34")],
            &private
        ));
        assert!(!reaches_same_kind(&[], &private));
    }

    #[test]
    fn resolves_github_gitlab_and_gist_raw_sources() {
        let gh_md = Url::parse("https://github.com/tokio-rs/tokio/blob/master/README.md").unwrap();
        let cand = resolve_raw_source_candidate(&gh_md).unwrap();
        assert_eq!(
            cand.raw_url.as_str(),
            "https://raw.githubusercontent.com/tokio-rs/tokio/master/README.md"
        );
        assert_eq!(cand.filename, "README.md");
        assert_eq!(cand.kind, RawSourceKind::Markdown);

        let gh_rs =
            Url::parse("https://github.com/tokio-rs/tokio/blob/master/tokio/src/lib.rs").unwrap();
        let cand_rs = resolve_raw_source_candidate(&gh_rs).unwrap();
        assert_eq!(
            cand_rs.raw_url.as_str(),
            "https://raw.githubusercontent.com/tokio-rs/tokio/master/tokio/src/lib.rs"
        );
        assert_eq!(
            cand_rs.kind,
            RawSourceKind::Code {
                language: Some("rust")
            }
        );

        let gh_bin = Url::parse("https://github.com/org/repo/blob/main/assets/logo.png").unwrap();
        assert!(resolve_raw_source_candidate(&gh_bin).is_none());

        let gl = Url::parse("https://gitlab.com/group/sub/proj/-/blob/main/Dockerfile").unwrap();
        let cand_gl = resolve_raw_source_candidate(&gl).unwrap();
        assert_eq!(
            cand_gl.raw_url.as_str(),
            "https://gitlab.com/group/sub/proj/-/raw/main/Dockerfile"
        );
        assert_eq!(
            cand_gl.kind,
            RawSourceKind::Code {
                language: Some("dockerfile")
            }
        );

        let gist = Url::parse("https://gist.github.com/octocat/0123456789abcdef").unwrap();
        let cand_gist = resolve_raw_source_candidate(&gist).unwrap();
        assert_eq!(
            cand_gist.raw_url.as_str(),
            "https://gist.githubusercontent.com/octocat/0123456789abcdef/raw"
        );

        let gist_revs =
            Url::parse("https://gist.github.com/octocat/0123456789abcdef/revisions").unwrap();
        assert!(resolve_raw_source_candidate(&gist_revs).is_none());
    }

    #[test]
    fn parses_rfc8288_markdown_link_header_with_ssrf_and_downgrade_guards() {
        let base = Url::parse("https://docs.example.com/guide/intro").unwrap();

        let rel = parse_markdown_link_header(
            r#", invalid-entry, </guide/intro.md>; rel="alternate"; type="text/markdown", </rss.xml>; rel="alternate"; type="application/rss+xml""#,
            &base,
        )
        .unwrap();
        assert_eq!(rel.as_str(), "https://docs.example.com/guide/intro.md");

        let sub = parse_markdown_link_header(
            r#"<https://raw.example.com/guide/intro.md>; rel="canonical alternate"; type="text/x-markdown; charset=utf-8""#,
            &base,
        )
        .unwrap();
        assert_eq!(sub.as_str(), "https://raw.example.com/guide/intro.md");

        // Reject HTTPS -> HTTP downgrade.
        assert!(parse_markdown_link_header(
            r#"<http://docs.example.com/guide/intro.md>; rel="alternate"; type="text/markdown""#,
            &base,
        )
        .is_none());

        // Reject cross-origin and private/loopback SSRF targets from public base.
        assert!(parse_markdown_link_header(
            r#"<https://evil.example.org/intro.md>; rel="alternate"; type="text/markdown""#,
            &base,
        )
        .is_none());
        assert!(parse_markdown_link_header(
            r#"<https://127.0.0.1/intro.md>; rel="alternate"; type="text/markdown""#,
            &base,
        )
        .is_none());
        assert!(parse_markdown_link_header(
            r#"<https://169.254.169.254/latest/meta-data>; rel="alternate"; type="text/markdown""#,
            &base,
        )
        .is_none());
    }

    #[test]
    fn subresource_url_allows_public_cdns_and_blocks_ssrf_and_downgrades() {
        let public_parent = Url::parse("https://docs.example.com/architecture").unwrap();

        // Public cross-origin CDNs allowed
        for ok in [
            "https://docs.example.com/img/arch.png",
            "https://cdn.example.com/diagrams/pipeline.webp",
            "https://user-images.githubusercontent.com/42/diagram.png",
            "https://100.128.0.1/public-asset.png",
        ] {
            let target = Url::parse(ok).unwrap();
            assert!(
                is_safe_subresource_url(&public_parent, &target),
                "expected allowed: {ok}"
            );
        }

        // Private, loopback, link-local, CGNAT, IPv4-mapped IPv6, downgrade, non-HTTP blocked
        for blocked in [
            "http://cdn.example.com/downgrade.png",
            "file:///etc/passwd",
            "data:image/png;base64,AAAA",
            "https://127.0.0.1/secret.png",
            "https://localhost/secret.png",
            "https://sub.localhost/secret.png",
            "https://internal.local/secret.png",
            "https://metadata.internal/secret.png",
            "https://10.0.0.5/secret.png",
            "https://172.16.0.1/secret.png",
            "https://192.168.1.10/secret.png",
            "https://169.254.169.254/latest/meta-data",
            "https://100.64.0.1/cgnat.png",
            "https://100.127.255.254/cgnat.png",
            "https://[::1]/secret.png",
            "https://[fe80::1]/secret.png",
            "https://[fc00::1]/secret.png",
            "https://[::ffff:127.0.0.1]/secret.png",
            "https://[::ffff:10.0.0.1]/secret.png",
            "https://[::ffff:100.64.0.1]/secret.png",
        ] {
            let target = Url::parse(blocked).unwrap();
            assert!(
                !is_safe_subresource_url(&public_parent, &target),
                "expected blocked: {blocked}"
            );
        }

        // HTTP parent -> HTTPS CDN upgrade allowed
        let http_parent = Url::parse("http://blog.example.com/post").unwrap();
        assert!(is_safe_subresource_url(
            &http_parent,
            &Url::parse("https://cdn.example.org/fig1.png").unwrap()
        ));

        // Local loopback parent requires exact same host and port
        let local_parent = Url::parse("http://127.0.0.1:8080/page").unwrap();
        assert!(is_safe_subresource_url(
            &local_parent,
            &Url::parse("http://127.0.0.1:8080/img/arch.png").unwrap()
        ));
        assert!(!is_safe_subresource_url(
            &local_parent,
            &Url::parse("http://127.0.0.1:9090/img/arch.png").unwrap()
        ));
        assert!(!is_safe_subresource_url(
            &local_parent,
            &Url::parse("http://localhost:8080/img/arch.png").unwrap()
        ));
    }

    #[test]
    fn compute_safe_referer_implements_strict_origin_when_cross_origin() {
        let parent =
            Url::parse("https://user:secret@docs.example.com/guide/arch?tab=1#section-2").unwrap();

        // Same origin: full URL with credentials and fragment stripped
        let same = Url::parse("https://docs.example.com/assets/diagram.png").unwrap();
        assert_eq!(
            compute_safe_referer(&parent, &same).as_deref(),
            Some("https://docs.example.com/guide/arch?tab=1")
        );

        // Cross origin: origin-only with trailing slash
        let cross_cdn = Url::parse("https://cdn.example.com/assets/diagram.png").unwrap();
        assert_eq!(
            compute_safe_referer(&parent, &cross_cdn).as_deref(),
            Some("https://docs.example.com/")
        );

        // Cross port: origin-only with trailing slash
        let cross_port = Url::parse("https://docs.example.com:8443/assets/diagram.png").unwrap();
        assert_eq!(
            compute_safe_referer(&parent, &cross_port).as_deref(),
            Some("https://docs.example.com/")
        );

        // HTTPS -> HTTP downgrade: None
        let downgrade = Url::parse("http://docs.example.com/assets/diagram.png").unwrap();
        assert_eq!(compute_safe_referer(&parent, &downgrade), None);

        // HTTP -> HTTPS cross origin: origin-only
        let http_parent = Url::parse("http://blog.example.com/post#top").unwrap();
        let https_target = Url::parse("https://cdn.example.com/img.png").unwrap();
        assert_eq!(
            compute_safe_referer(&http_parent, &https_target).as_deref(),
            Some("http://blog.example.com/")
        );

        // Non-HTTP(S) schemes: None
        let file_url = Url::parse("file:///tmp/test.html").unwrap();
        assert_eq!(compute_safe_referer(&file_url, &same), None);
        assert_eq!(compute_safe_referer(&parent, &file_url), None);
    }

    #[test]
    fn redirect_url_blocks_ssrf_and_non_http_pivots_while_allowing_public_and_same_local_hops() {
        let public_origin = Url::parse("https://docs.example.com/start").unwrap();
        assert!(is_safe_redirect_url(
            &public_origin,
            &Url::parse("https://cdn.other.org/final").unwrap()
        ));
        assert!(is_safe_redirect_url(
            &public_origin,
            &Url::parse("http://legacy.other.org/final").unwrap()
        ));
        for blocked in [
            "http://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1:8080/admin",
            "http://[::1]:8080/admin",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://localhost/secret",
            "https://metadata.google.internal/computeMetadata/v1/",
            "http://10.0.0.1/internal",
            "http://192.168.1.1/router",
            "file:///etc/passwd",
        ] {
            let target = Url::parse(blocked).unwrap();
            assert!(
                !is_safe_redirect_url(&public_origin, &target),
                "public redirect to {blocked} must be blocked"
            );
        }

        let local_origin = Url::parse("http://127.0.0.1:8080/start").unwrap();
        assert!(is_safe_redirect_url(
            &local_origin,
            &Url::parse("http://127.0.0.1:8080/next").unwrap()
        ));
        assert!(is_safe_redirect_url(
            &local_origin,
            &Url::parse("http://127.0.0.1:9090/next").unwrap()
        ));
        assert!(!is_safe_redirect_url(
            &local_origin,
            &Url::parse("http://169.254.169.254/latest/meta-data/").unwrap()
        ));
        assert!(!is_safe_redirect_url(
            &local_origin,
            &Url::parse("http://localhost:8080/next").unwrap()
        ));
        assert!(!is_safe_redirect_url(
            &local_origin,
            &Url::parse("file:///etc/passwd").unwrap()
        ));
    }

    #[test]
    fn resolves_codeberg_forgejo_raw_sources_and_rejects_binaries_and_non_src() {
        let cb_md = Url::parse("https://codeberg.org/forgejo/forgejo/src/branch/forgejo/README.md")
            .unwrap();
        let cand_md = resolve_raw_source_candidate(&cb_md).unwrap();
        assert_eq!(
            cand_md.raw_url.as_str(),
            "https://codeberg.org/forgejo/forgejo/raw/branch/forgejo/README.md"
        );
        assert_eq!(cand_md.filename, "README.md");
        assert_eq!(cand_md.kind, RawSourceKind::Markdown);

        let cb_tag =
            Url::parse("https://www.codeberg.org/org/repo/src/tag/v1.2.3/src/main.rs").unwrap();
        let cand_tag = resolve_raw_source_candidate(&cb_tag).unwrap();
        assert_eq!(
            cand_tag.raw_url.as_str(),
            "https://codeberg.org/org/repo/raw/tag/v1.2.3/src/main.rs"
        );
        assert_eq!(
            cand_tag.kind,
            RawSourceKind::Code {
                language: Some("rust")
            }
        );

        let cb_commit =
            Url::parse("https://codeberg.org/org/repo/src/commit/deadbeef/data/items.json")
                .unwrap();
        let cand_commit = resolve_raw_source_candidate(&cb_commit).unwrap();
        assert_eq!(
            cand_commit.raw_url.as_str(),
            "https://codeberg.org/org/repo/raw/commit/deadbeef/data/items.json"
        );
        assert_eq!(
            cand_commit.kind,
            RawSourceKind::StructuredData(DataFormat::Json)
        );

        for rejected in [
            "https://codeberg.org/org/repo/src/branch/main/assets/logo.png",
            "https://codeberg.org/org/repo/src/branch/main",
            "https://codeberg.org/org/repo/src/branch/main/docs/",
            "https://codeberg.org/org/repo/src/other/main/README.md",
            "https://codeberg.org/org/repo/raw/branch/main/README.md",
            "https://codeberg.org/org/repo/issues/12",
        ] {
            assert!(
                resolve_raw_source_candidate(&Url::parse(rejected).unwrap()).is_none(),
                "expected no Codeberg raw candidate for {rejected}"
            );
        }
    }

    #[test]
    fn resolves_anonymous_reddit_feed_rewrites_and_skips_excluded_paths() {
        let cases = [
            ("https://reddit.com/", "https://www.reddit.com/.rss"),
            ("https://www.reddit.com", "https://www.reddit.com/.rss"),
            (
                "https://old.reddit.com/r/rust/",
                "https://www.reddit.com/r/rust.rss",
            ),
            (
                "https://new.reddit.com/r/rust/top/?t=week",
                "https://www.reddit.com/r/rust/top.rss?t=week",
            ),
            (
                "https://np.reddit.com/r/rust/hot",
                "https://www.reddit.com/r/rust/hot.rss",
            ),
            (
                "https://www.reddit.com/r/rust/new",
                "https://www.reddit.com/r/rust/new.rss",
            ),
            (
                "https://www.reddit.com/r/rust/rising?limit=10",
                "https://www.reddit.com/r/rust/rising.rss?limit=10",
            ),
            (
                "https://www.reddit.com/comments/1abcde",
                "https://www.reddit.com/comments/1abcde.rss",
            ),
            (
                "https://www.reddit.com/comments/1abcde/post_title/",
                "https://www.reddit.com/comments/1abcde/post_title.rss",
            ),
            (
                "https://www.reddit.com/comments/1abcde/post_title/xyz987",
                "https://www.reddit.com/comments/1abcde/post_title/xyz987.rss",
            ),
            (
                "https://www.reddit.com/r/rust/comments/1abcde/",
                "https://www.reddit.com/r/rust/comments/1abcde.rss",
            ),
            (
                "https://www.reddit.com/r/rust/comments/1abcde/release_1.80/?sort=top#c1",
                "https://www.reddit.com/r/rust/comments/1abcde/release_1.80.rss?sort=top",
            ),
            (
                "https://www.reddit.com/r/rust/comments/1abcde/release_1.80/fgh123/",
                "https://www.reddit.com/r/rust/comments/1abcde/release_1.80/fgh123.rss",
            ),
            (
                "https://www.reddit.com/u/rustacean",
                "https://www.reddit.com/u/rustacean.rss",
            ),
            (
                "https://old.reddit.com/user/rustacean/",
                "https://www.reddit.com/user/rustacean.rss",
            ),
            (
                "https://www.reddit.com/search?q=async+rust&sort=top&t=year",
                "https://www.reddit.com/search.rss?q=async+rust&sort=top&t=year",
            ),
        ];
        for (input, expected) in cases {
            let url = Url::parse(input).unwrap();
            let got = resolve_feed_rewrite(&url)
                .unwrap_or_else(|| panic!("expected rewrite for {input}"));
            assert_eq!(got.feed_url.as_str(), expected, "input={input}");
            // Must remain strictly separate from forge raw-source rewrites.
            assert!(resolve_raw_source_candidate(&url).is_none());
        }

        let excluded = [
            "https://www.reddit.com/.rss",
            "https://www.reddit.com/.json",
            "https://www.reddit.com/r/rust.rss",
            "https://www.reddit.com/r/rust.json",
            "https://www.reddit.com/r/rust/top.RSS",
            "https://www.reddit.com/r/rust/comments/1abcde/.json",
            "https://www.reddit.com/search.rss?q=rust",
            "https://www.reddit.com/login",
            "https://www.reddit.com/register",
            "https://www.reddit.com/prefs",
            "https://www.reddit.com/settings/account",
            "https://www.reddit.com/message/inbox",
            "https://www.reddit.com/chat",
            "https://www.reddit.com/api/v1/me",
            "https://www.reddit.com/media?url=https://example.com",
            "https://www.reddit.com/gallery/1abcde",
            "https://www.reddit.com/poll/1abcde",
            "https://www.reddit.com/s/AbCdEfGh",
            "https://www.reddit.com/r/rust/s/AbCdEfGh",
            "https://www.reddit.com/r/rust/wiki/index",
            "https://www.reddit.com/r/rust/about",
            "https://www.reddit.com/r/rust/comments/1abcde/slug/cid/extra",
            "https://i.redd.it/photo.png",
            "https://redd.it/1abcde",
            "https://oauth.reddit.com/r/rust",
            "https://user:pass@www.reddit.com/r/rust",
            "https://www.reddit.com:8443/r/rust",
            "https://example.com/r/rust",
        ];
        for input in excluded {
            let url = Url::parse(input).unwrap();
            assert!(
                resolve_feed_rewrite(&url).is_none(),
                "expected no feed rewrite for {input}"
            );
        }
    }
}
