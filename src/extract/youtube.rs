use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use url::Url;

use super::resources::{ResourceDescriptor, ResourceKind, ResourceSalience};
use super::{CompletenessFlags, ExtractOptions, ExtractedDocument, OutputFormat};

const MARKERS: &[&str] = &[
    "var ytInitialPlayerResponse =",
    "var ytInitialPlayerResponse=",
    "window[\"ytInitialPlayerResponse\"] =",
    "window[\"ytInitialPlayerResponse\"]=",
];

#[derive(Debug, Deserialize)]
struct PlayerResponse {
    #[serde(rename = "videoDetails")]
    video_details: Option<VideoDetails>,
    captions: Option<CaptionsWrapper>,
}

#[derive(Debug, Deserialize)]
struct VideoDetails {
    #[serde(rename = "videoId")]
    video_id: Option<String>,
    title: Option<String>,
    author: Option<String>,
    #[serde(rename = "lengthSeconds")]
    length_seconds: Option<String>,
    #[serde(rename = "shortDescription")]
    short_description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CaptionsWrapper {
    #[serde(rename = "playerCaptionsTracklistRenderer")]
    tracklist: Option<CaptionTracklist>,
}

#[derive(Debug, Deserialize)]
struct CaptionTracklist {
    #[serde(rename = "captionTracks", default)]
    caption_tracks: Vec<CaptionTrack>,
}

#[derive(Debug, Deserialize)]
struct CaptionTrack {
    #[serde(rename = "baseUrl")]
    base_url: Option<String>,
    #[serde(rename = "languageCode")]
    language_code: Option<String>,
    #[serde(rename = "vssId")]
    vss_id: Option<String>,
    kind: Option<String>,
    name: Option<CaptionName>,
}

#[derive(Debug, Deserialize)]
struct CaptionName {
    #[serde(rename = "simpleText")]
    simple_text: Option<String>,
}

pub(crate) fn is_timedtext(url: &Url) -> bool {
    url.path() == "/api/timedtext"
        && url
            .host_str()
            .is_some_and(|host| host == "youtube.com" || host.ends_with(".youtube.com"))
}

pub fn has_embedded_youtube_metadata(body: &str) -> bool {
    parse_player_response(body)
        .and_then(|p| p.video_details)
        .and_then(|v| v.title)
        .is_some_and(|t| !t.trim().is_empty())
}

pub fn extract_youtube_watch(
    body: &str,
    page_url: &Url,
    options: &ExtractOptions,
) -> Option<ExtractedDocument> {
    if !matches!(page_url.scheme(), "https" | "http")
        || page_url.path() != "/watch"
        || !page_url
            .host_str()
            .is_some_and(|host| host == "youtube.com" || host.ends_with(".youtube.com"))
    {
        return None;
    }
    let mut ids = page_url.query_pairs().filter(|(key, _)| key == "v");
    let (_, id) = ids.next()?;
    if id.is_empty() || ids.next().is_some() {
        return None;
    }
    let parsed = parse_player_response(body)?;
    let details = parsed.video_details?;
    if details.video_id.as_deref().is_some_and(|video| video != id) {
        return None;
    }
    let title = details.title?.trim().to_string();
    if title.is_empty() {
        return None;
    }

    let author = details
        .author
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let duration = details
        .length_seconds
        .as_deref()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map(format_duration);
    let description = details
        .short_description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut out = String::new();
    if options.format == OutputFormat::Markdown {
        out.push_str(&format!("# {title}\n"));
        let mut meta_parts = Vec::new();
        if let Some(ch) = author {
            meta_parts.push(format!("**Channel:** {ch}"));
        }
        if let Some(dur) = duration.as_deref() {
            meta_parts.push(format!("**Duration:** {dur}"));
        }
        if !meta_parts.is_empty() {
            out.push('\n');
            out.push_str(&meta_parts.join(" | "));
            out.push('\n');
        }
        if let Some(desc) = description {
            out.push_str("\n## Description\n\n");
            out.push_str(desc);
        }
    } else {
        out.push_str(&title);
        if let Some(ch) = author {
            out.push_str(&format!("\nChannel: {ch}"));
        }
        if let Some(dur) = duration.as_deref() {
            out.push_str(&format!("\nDuration: {dur}"));
        }
        if let Some(desc) = description {
            out.push_str("\n\n");
            out.push_str(desc);
        }
    }

    let mut completeness = CompletenessFlags::empty();
    let chapters = watch_chapters(body, description.unwrap_or_default());
    if !chapters.is_empty() {
        let markdown = options.format == OutputFormat::Markdown;
        out.push_str(if markdown {
            "\n\n## Chapters\n\n| Time | Chapter |\n| --- | --- |"
        } else {
            "\n\nChapters"
        });
        for (seconds, label) in chapters {
            let time = format_duration(seconds);
            if markdown {
                let (label, clipped) = super::data::escape_md_cell(&label, 512);
                if clipped {
                    completeness |= CompletenessFlags::ROW_CAP_TRUNCATED;
                }
                out.push_str(&format!("\n| {time} | {label} |"));
            } else {
                out.push_str(&format!("\n{time} {label}"));
            }
        }
    }

    let resources =
        extract_caption_resources(parsed.captions, page_url, details.video_id.as_deref());
    Some(ExtractedDocument {
        title: Some(title),
        content: out.trim().to_string(),
        resources,
        completeness,
        ..ExtractedDocument::default()
    })
}

fn timestamp(text: &str) -> Option<u64> {
    let mut parts = text.split(':');
    let first = parts.next()?;
    if first.is_empty() || !first.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut seconds = first.parse::<u64>().ok()?;
    let mut count = 1;
    for part in parts {
        count += 1;
        let n = part.parse::<u64>().ok()?;
        if count > 3 || part.len() != 2 || n >= 60 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        seconds = seconds.checked_mul(60)?.checked_add(n)?;
    }
    (count >= 2).then_some(seconds)
}

fn watch_chapters(body: &str, description: &str) -> BTreeMap<u64, String> {
    let mut chapters = BTreeMap::new();
    let mut markers = BTreeMap::new();
    let data = assignment::<Value>(
        body,
        &[
            "var ytInitialData =",
            "var ytInitialData=",
            "window[\"ytInitialData\"] =",
            "window[\"ytInitialData\"]=",
        ],
    );
    let mut stack: Vec<_> = data.iter().collect();
    while let Some(node) = stack.pop() {
        match node {
            Value::Array(items) => stack.extend(items),
            Value::Object(fields) => {
                stack.extend(fields.values());
                for (key, dest) in [
                    ("chapterRenderer", &mut chapters),
                    ("macroMarkersListItemRenderer", &mut markers),
                ] {
                    let Some(renderer) = fields.get(key) else {
                        continue;
                    };
                    let Some(label) = renderer
                        .pointer("/title/simpleText")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let time = if key == "chapterRenderer" {
                        renderer
                            .get("timeRangeStartMillis")
                            .and_then(|ms| ms.as_u64().or_else(|| ms.as_str()?.parse().ok()))
                            .map(|ms| ms / 1000)
                    } else {
                        renderer
                            .pointer("/timeDescription/simpleText")
                            .and_then(Value::as_str)
                            .and_then(timestamp)
                    };
                    if let Some(seconds) = time {
                        dest.entry(seconds).or_insert_with(|| label.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    if !chapters.is_empty() {
        return chapters;
    }
    if !markers.is_empty() {
        return markers;
    }
    for line in description.lines() {
        if let Some((time, title)) = line.trim().split_once(char::is_whitespace) {
            let title = title.trim_start_matches([' ', '-', '–', '—', '\t']);
            if let Some(seconds) = timestamp(time).filter(|_| !title.is_empty()) {
                chapters.entry(seconds).or_insert_with(|| title.to_owned());
            }
        }
    }
    chapters
}

fn extract_caption_resources(
    captions: Option<CaptionsWrapper>,
    page_url: &Url,
    video_id: Option<&str>,
) -> Vec<ResourceDescriptor> {
    let mut tracks = captions
        .and_then(|c| c.tracklist)
        .map(|t| t.caption_tracks)
        .unwrap_or_default();

    // Prefer manual (non-ASR) and English tracks first.
    tracks.sort_by_key(|t| {
        let is_asr = t.kind.as_deref() == Some("asr");
        let is_en = t
            .language_code
            .as_deref()
            .is_some_and(|l| l.eq_ignore_ascii_case("en") || l.starts_with("en-"));
        (!is_en, is_asr)
    });

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (index, track) in tracks.into_iter().enumerate() {
        if out.len() >= 5 {
            break;
        }
        let Some(raw_url) = track
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Ok(mut url) = page_url.join(raw_url) else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") {
            continue;
        }
        if !url.query_pairs().any(|(k, _)| k == "fmt") {
            url.query_pairs_mut().append_pair("fmt", "vtt");
        }
        let url_str = url.to_string();
        let lang = track.language_code.as_deref().unwrap_or("unknown");
        let query_id = || {
            [page_url, &url].into_iter().find_map(|u| {
                u.query_pairs()
                    .find(|(k, _)| k == "v")
                    .map(|(_, value)| value)
            })
        };
        let video_id = video_id
            .map(std::borrow::Cow::Borrowed)
            .or_else(query_id)
            .unwrap_or_else(|| page_url.path().into());
        let kind = track.kind.as_deref().unwrap_or("manual");
        let discriminator = track
            .vss_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                track
                    .name
                    .as_ref()
                    .and_then(|n| n.simple_text.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| format!("index:{index}"), |name| format!("name:{name}"))
            });
        let mut identity = format!("youtube:{video_id}:caption:{lang}:{kind}:{discriminator}");
        if seen.contains(&identity) && track.vss_id.as_deref().is_none_or(str::is_empty) {
            identity.push_str(&format!(":index:{index}"));
        }
        let identifier = super::resources::resource_identifier(&identity);
        if !seen.insert(identity) {
            continue;
        }
        let label = match track
            .name
            .as_ref()
            .and_then(|n| n.simple_text.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(name) => format!("{name} ({lang})"),
            None => format!("Captions ({lang})"),
        };
        out.push(ResourceDescriptor {
            identifier,
            url: url_str,
            kind: ResourceKind::Transcript,
            salience: ResourceSalience::High,
            label: Some(label),
            section_heading: Some("Captions".to_string()),
            mime_hint: Some("text/vtt".to_string()),
            staged_path: None,
            dimensions: None,
            byte_count: None,
            content_type: None,
            acquired_sha256: None,
        });
    }
    out
}

fn parse_player_response(body: &str) -> Option<PlayerResponse> {
    if !body.contains("ytInitialPlayerResponse") {
        return None;
    }
    assignment(body, MARKERS)
}

// Split at unquoted assignment markers before decoding. Even malformed JSON
// can consume at most the bytes up to the next candidate.
fn assignment<T: serde::de::DeserializeOwned>(body: &str, markers: &[&str]) -> Option<T> {
    let parse = |s: &str| {
        let s = s.trim_start();
        if !s.starts_with('{') {
            return None;
        }
        serde_json::Deserializer::from_str(s)
            .into_iter::<T>()
            .next()?
            .ok()
    };
    let bytes = body.as_bytes();
    let mut start = None;
    let mut quote = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q || (q != b'`' && matches!(b, b'\r' | b'\n')) {
                quote = None;
            }
        } else if matches!(b, b'"' | b'\'' | b'`') {
            quote = Some(b);
        } else if matches!(b, b'v' | b'w') {
            if let Some(marker) = markers
                .iter()
                .find(|m| bytes[i..].starts_with(m.as_bytes()))
            {
                if let Some(value) = start.and_then(|pos| parse(&body[pos..i])) {
                    return Some(value);
                }
                i += marker.len();
                start = Some(i);
                continue;
            }
        }
        i += 1;
    }
    parse(&body[start?..])
}

fn format_duration(secs: u64) -> String {
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    let rem = secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{rem:02}")
    } else {
        format!("{mins}:{rem:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_youtube_metadata_description_and_caption_tracks() {
        let html = r#"<!doctype html><html><head><title>YouTube</title></head><body>
            <script>var ytInitialPlayerResponse = {"videoDetails":{"title":"Systems Demo {v2}","author":"Dev Channel","lengthSeconds":"213","shortDescription":"First line with } brace.\nSecond line."},"captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[{"baseUrl":"https://www.youtube.com/api/timedtext?v=abc&lang=fr","languageCode":"fr","kind":"asr","name":{"simpleText":"French (auto)"}},{"baseUrl":"https://www.youtube.com/api/timedtext?v=abc&lang=en","languageCode":"en","name":{"simpleText":"English"}}]}}};</script>
        </body></html>"#;
        let url = Url::parse("https://www.youtube.com/watch?v=abc").unwrap();
        assert!(has_embedded_youtube_metadata(html));

        let doc = extract_youtube_watch(html, &url, &ExtractOptions::default()).unwrap();
        assert_eq!(doc.title.as_deref(), Some("Systems Demo {v2}"));
        assert!(doc.content.contains("**Channel:** Dev Channel"));
        assert!(doc.content.contains("**Duration:** 3:33"));
        assert!(doc.content.contains("First line with } brace."));
        assert_eq!(doc.resources.len(), 2);
        assert_eq!(doc.resources[0].kind, ResourceKind::Transcript);
        assert_eq!(doc.resources[0].label.as_deref(), Some("English (en)"));
        assert!(doc.resources[0].url.contains("fmt=vtt"));
    }

    #[test]
    fn chapters_prefer_renderer_then_macro_then_description() {
        let macro_data = r#"var ytInitialData = {"items":[{"macroMarkersListItemRenderer":{"title":{"simpleText":"Macro"},"timeDescription":{"simpleText":"1:02:03"}}}]}"#;
        let desc = "00:00 Intro\n1:42 - End\n1:75 Invalid";
        assert_eq!(
            watch_chapters(macro_data, desc),
            BTreeMap::from([(3723, "Macro".into())])
        );
        assert_eq!(
            watch_chapters("", desc),
            BTreeMap::from([(0, "Intro".into()), (102, "End".into())])
        );
        let html = r#"var ytInitialPlayerResponse = {"videoDetails":{"title":"Demo","shortDescription":"0:00 Fallback"}};
        var ytInitialData = {"items":[{"chapterRenderer":{"title":{"simpleText":"Intro and Background"},"timeRangeStartMillis":0}},{"chapterRenderer":{"title":{"simpleText":"SQL | Sync"},"timeRangeStartMillis":63000}}]}"#;
        let url = Url::parse("https://www.youtube.com/watch?v=abc").unwrap();
        let doc = extract_youtube_watch(html, &url, &ExtractOptions::default()).unwrap();
        assert!(doc.content.contains("## Chapters\n\n| Time | Chapter |"));
        assert!(doc.content.contains("| 0:00 | Intro and Background |"));
        assert!(doc.content.contains(r"| 1:03 | SQL \| Sync |"));
        assert!(!doc.content.contains("| Fallback |"));
    }

    #[test]
    fn caption_identity_survives_signature_rotation_and_distinguishes_tracks() {
        let html = r#"var ytInitialPlayerResponse={"videoDetails":{"title":"Demo","videoId":"abc"},"captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[{"baseUrl":"/api/timedtext?ei=old&expire=1&signature=old","languageCode":"en","vssId":".en"}]}}}"#;
        let url = Url::parse("https://www.youtube.com/watch?v=abc").unwrap();
        let track = |input: &str| {
            extract_youtube_watch(input, &url, &ExtractOptions::default())
                .unwrap()
                .resources
                .remove(0)
        };
        let old = track(html);
        let new = track(&html.replace("old", "new").replace("expire=1", "expire=2"));
        assert_ne!(old.url, new.url);
        assert_eq!(old.identifier, new.identifier);
        assert_ne!(
            old.identifier,
            track(&html.replace(".en", ".en2")).identifier
        );
    }

    #[test]
    fn ignores_non_youtube_pages() {
        assert!(!has_embedded_youtube_metadata(
            "<html><body><p>Hello world</p></body></html>"
        ));
    }

    #[test]
    fn malformed_and_embedded_markers_and_named_tracks() {
        let html = r#"var ytInitialPlayerResponse={"videoDetails":{"title":"Demo","videoId":"abc","shortDescription":"var ytInitialData = {}"},"captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[{"baseUrl":"/a?sig=old","languageCode":"en","name":{"simpleText":"A"}},{"baseUrl":"/b?sig=old","languageCode":"en","name":{"simpleText":"B"}}]}}};
     var ytInitialData = {bad}; var ytInitialData = {"chapterRenderer":{"title":{"simpleText":"First"},"timeRangeStartMillis":0}}"#;
        let url = Url::parse("https://www.youtube.com/watch?v=abc").unwrap();
        let doc = extract_youtube_watch(html, &url, &ExtractOptions::default()).unwrap();
        assert!(doc.content.contains("| 0:00 | First |"));
        assert_eq!(doc.resources.len(), 2);
        assert_ne!(doc.resources[0].identifier, doc.resources[1].identifier);
        let rotated = extract_youtube_watch(
            &html.replace("old", "new"),
            &url,
            &ExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(doc.resources[1].identifier, rotated.resources[1].identifier);
    }
}
