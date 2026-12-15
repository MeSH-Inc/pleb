use anyhow::Result;

use super::{
    dom::collapse_inline_whitespace, ExtractOptions, ExtractedDocument, ExtractionScope,
    OutputFormat,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DetectedTranscriptFormat {
    WebVtt,
    Srt,
    TimedTextXml,
    TimedTextJson3,
}

struct ParsedTranscript {
    text: String,
    format: DetectedTranscriptFormat,
    incomplete: bool,
}

impl DetectedTranscriptFormat {
    pub(crate) fn staging_mime(self, declared_mime: Option<&str>) -> &'static str {
        match self {
            Self::WebVtt => "text/vtt",
            Self::Srt => "application/x-subrip",
            Self::TimedTextXml => {
                if matches!(declared_mime, Some("text/xml")) {
                    "text/xml"
                } else {
                    "application/xml"
                }
            }
            Self::TimedTextJson3 => "application/json",
        }
    }
}

fn is_webvtt_header_line(line: &str) -> bool {
    let stripped = line.strip_prefix('\u{FEFF}').unwrap_or(line);
    stripped
        .strip_prefix("WEBVTT")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t', '\r', '\n']))
}

pub(crate) fn has_webvtt_header_bytes(bytes: &[u8]) -> bool {
    let prefix = super::decode_text_bytes_cow(&bytes[..bytes.len().min(32)], None);
    is_webvtt_header_line(&prefix)
}

pub fn is_transcript_document(mime: Option<&str>, body: &str) -> bool {
    if matches!(mime, Some("text/html" | "application/xhtml+xml"))
        || super::has_positive_html_prefix(body.as_bytes(), None)
    {
        return false;
    }
    if matches!(
        mime,
        Some("text/vtt" | "application/x-subrip" | "application/srt" | "text/srt")
    ) {
        return true;
    }

    is_webvtt_header_line(body)
}

fn normalize_line_endings(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains('\r') {
        return std::borrow::Cow::Borrowed(s);
    }
    std::borrow::Cow::Owned(s.replace("\r\n", "\n").replace('\r', "\n"))
}

pub(super) fn octet_transcript(path: &str, body: &[u8]) -> bool {
    if !path
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("vtt") || ext.eq_ignore_ascii_case("srt"))
    {
        return false;
    }
    let Ok(text) = std::str::from_utf8(body) else {
        return false;
    };
    if text.chars().any(|c| c.is_control() && !c.is_whitespace()) {
        return false;
    }
    let normalized = normalize_line_endings(text.trim_start_matches('\u{feff}'));
    let mut lines = normalized.lines();
    let Some(first) = lines.next() else {
        return false;
    };
    let vtt = is_webvtt_header_line(first);
    if !vtt && first.trim().parse::<u32>().is_err() {
        return false;
    }
    let mut skip = false;
    let mut timed = false;
    for raw in lines {
        let line = raw.trim();
        if line.is_empty() {
            if timed && vtt && !raw.is_empty() {
                continue;
            }
            skip = false;
            timed = false;
        } else if skip || (!timed && is_vtt_block_header(line)) {
            skip = true;
        } else if let Some((start, end)) = line.split_once("-->") {
            let valid = |s: &str| {
                timestamp_seconds(s).is_some()
                    && (vtt || (s.len() == 12 && s.as_bytes()[8] == b','))
            };
            timed = valid(start.trim()) && end.split_whitespace().next().is_some_and(valid);
        } else if timed && !strip_inline_cue_tags(line).trim().is_empty() {
            return true;
        } else if !vtt {
            return false;
        }
    }
    false
}

fn timestamp_seconds(token: &str) -> Option<u64> {
    let (clock, millis) = token.split_once(['.', ','])?;
    if millis.len() != 3 || !millis.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut fields = clock.rsplit(':');
    let pair = |field: &str| {
        if field.len() != 2 || !field.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        field.parse::<u64>().ok()
    };
    let sec = pair(fields.next()?)?;
    let min = pair(fields.next()?)?;
    let hours = match fields.next() {
        Some(h) if (1..=4).contains(&h.len()) && h.bytes().all(|b| b.is_ascii_digit()) => {
            h.parse::<u64>().ok()?
        }
        Some(_) => return None,
        None => 0,
    };
    (fields.next().is_none() && min < 60 && sec < 60).then_some(hours * 3600 + min * 60 + sec)
}

fn skip_webvtt_header(lines: &[&str]) -> usize {
    let Some(&first) = lines.first() else {
        return 0;
    };
    if !is_webvtt_header_line(first.trim()) {
        return 0;
    }
    let mut i = 1;
    while i < lines.len() {
        let line = lines[i].trim();
        if line.is_empty() {
            return i + 1;
        }
        if line.contains("-->")
            || lines
                .get(i + 1)
                .is_some_and(|next| next.trim().contains("-->"))
        {
            break;
        }
        i += 1;
    }
    i
}

pub fn extract_transcript(body: &str, options: &ExtractOptions) -> Result<ExtractedDocument> {
    if options.scope == ExtractionScope::Full || options.format == OutputFormat::Html {
        return Ok(ExtractedDocument::plain(None, body.to_string(), false));
    }
    let (cleaned, source_incomplete) =
        match parse_transcript(body, options.format == OutputFormat::Markdown) {
            Some(parsed) => (parsed.text, parsed.incomplete),
            None => (String::new(), true),
        };
    Ok(ExtractedDocument {
        transcript: true,
        source_incomplete,
        ..ExtractedDocument::plain(None, cleaned, false)
    })
}

pub(crate) fn extract_validated_transcript(
    body_bytes: &[u8],
    content_type: Option<&str>,
    options: &ExtractOptions,
) -> Option<(ExtractedDocument, DetectedTranscriptFormat)> {
    let mime = super::extract_mime(content_type);
    if matches!(mime.as_deref(), Some("text/html" | "application/xhtml+xml")) {
        return None;
    }
    let binary_ct = (mime.as_deref() != Some("application/octet-stream"))
        .then_some(content_type)
        .flatten();
    if super::detect_binary_content_full(binary_ct, body_bytes).is_some() {
        return None;
    }
    let (decoded, lossy_decode) = super::decode_text_bytes_with_status(body_bytes, content_type);
    if super::has_positive_html_prefix(decoded.as_bytes(), None) {
        return None;
    }
    let parsed = parse_transcript(&decoded, options.format == OutputFormat::Markdown)?;
    let is_passthrough =
        options.scope == ExtractionScope::Full || options.format == OutputFormat::Html;
    let content = if is_passthrough {
        decoded.into_owned()
    } else {
        parsed.text
    };
    let doc = super::ExtractedDocumentDraft::from(ExtractedDocument {
        transcript: !is_passthrough,
        source_incomplete: lossy_decode || (!is_passthrough && parsed.incomplete),
        ..ExtractedDocument::plain(None, content, false)
    })
    .finalize(options, false, false);
    (!doc.content.trim().is_empty()).then_some((doc, parsed.format))
}

fn parse_transcript(body: &str, is_markdown: bool) -> Option<ParsedTranscript> {
    let stripped = body.strip_prefix('\u{FEFF}').unwrap_or(body);
    if let Some(parsed) = parse_vtt_or_srt(stripped, is_markdown) {
        return Some(parsed);
    }
    if let Some((text, incomplete)) = extract_timedtext_xml(stripped) {
        return Some(ParsedTranscript {
            text,
            format: DetectedTranscriptFormat::TimedTextXml,
            incomplete,
        });
    }
    extract_timedtext_json3(stripped).map(|(text, incomplete)| ParsedTranscript {
        text,
        format: DetectedTranscriptFormat::TimedTextJson3,
        incomplete,
    })
}

fn parse_vtt_or_srt(stripped: &str, is_markdown: bool) -> Option<ParsedTranscript> {
    let normalized = normalize_line_endings(stripped);
    let lines: Vec<&str> = normalized.lines().collect();
    let has_vtt_header = lines
        .first()
        .is_some_and(|first| is_webvtt_header_line(first.trim()));

    let mut out_lines: Vec<String> = Vec::new();
    let mut cue = None;
    let mut last_anchor = None;
    let mut active_speaker: Option<String> = None;
    let mut pending_voice: Option<String> = None;
    let mut last_emitted: Option<(Option<String>, String)> = None;

    let mut i = skip_webvtt_header(&lines);
    let mut in_skip_block = false;
    let mut in_cue = false;
    let mut saw_comma_ts = false;
    let mut incomplete = false;

    while i < lines.len() {
        let raw = lines[i];
        let trimmed = raw.trim();

        if trimmed.is_empty() {
            if in_cue && has_vtt_header && !raw.is_empty() {
                i += 1;
                continue;
            }
            in_skip_block = false;
            in_cue = false;
            pending_voice = None;
            i += 1;
            continue;
        }

        if in_skip_block {
            i += 1;
            continue;
        }

        if !in_cue && is_vtt_block_header(trimmed) {
            in_skip_block = true;
            i += 1;
            continue;
        }

        if is_timing_line(trimmed) {
            let start = trimmed
                .split_once("-->")
                .map(|(start, _)| start.trim())
                .unwrap_or_default();
            saw_comma_ts |= start.contains(',');
            cue = timestamp_seconds(start);
            in_cue = true;
            pending_voice = None;
            i += 1;
            continue;
        }

        if is_malformed_timing_line(trimmed, in_cue) {
            incomplete = true;
            in_cue = false;
            pending_voice = None;
            i += 1;
            continue;
        }

        // Skip cue identifier lines (SRT numeric IDs or WebVTT named cue IDs) directly preceding a timing line.
        if !in_cue
            && lines
                .get(i + 1)
                .is_some_and(|next| next.trim().contains("-->"))
        {
            i += 1;
            continue;
        }

        if !in_cue {
            incomplete = true;
            i += 1;
            continue;
        }

        for (speaker, segment) in extract_voice_segments(trimmed, &mut pending_voice) {
            let stripped_tags = strip_inline_cue_tags(&segment);
            let decoded = super::xml::decode_xml_entities(&stripped_tags);
            let normalized = collapse_inline_whitespace(&decoded);
            let text = normalized.trim();

            if text.is_empty() {
                continue;
            }

            let speaker_changed = match speaker {
                Some(ref s) if active_speaker.as_deref() != Some(s.as_str()) => {
                    active_speaker = Some(s.clone());
                    true
                }
                _ => false,
            };

            let dedup_key = (active_speaker.clone(), text.to_string());
            if last_emitted.as_ref() == Some(&dedup_key) {
                continue;
            }
            last_emitted = Some(dedup_key);

            out_lines.push(
                match active_speaker.as_deref().filter(|_| speaker_changed) {
                    Some(s) if is_markdown => format!("**[{s}]:** {text}"),
                    Some(s) => format!("[{s}]: {text}"),
                    None => text.to_string(),
                },
            );

            if let Some(time) = cue {
                if speaker_changed || last_anchor.is_none_or(|prev| time.saturating_sub(prev) >= 60)
                {
                    last_anchor = Some(time);
                    out_lines
                        .last_mut()
                        .unwrap()
                        .insert_str(0, &format!("[{:02}:{:02}] ", time / 60, time % 60));
                }
            }
        }
        i += 1;
    }

    if out_lines.is_empty() {
        return None;
    }

    let format = if !has_vtt_header && saw_comma_ts {
        DetectedTranscriptFormat::Srt
    } else {
        DetectedTranscriptFormat::WebVtt
    };
    Some(ParsedTranscript {
        text: out_lines.join("\n"),
        format,
        incomplete,
    })
}

fn push_timed_cue(
    out_lines: &mut Vec<String>,
    last_anchor: &mut Option<u64>,
    last_emitted: &mut Option<String>,
    time: Option<u64>,
    raw_text: &str,
) {
    let normalized = collapse_inline_whitespace(raw_text);
    let text = normalized.trim();
    if text.is_empty() || last_emitted.as_deref() == Some(text) {
        return;
    }
    *last_emitted = Some(text.to_string());
    let mut line = text.to_string();
    if let Some(secs) = time {
        if last_anchor.is_none_or(|prev| secs.saturating_sub(prev) >= 60) {
            *last_anchor = Some(secs);
            line.insert_str(0, &format!("[{:02}:{:02}] ", secs / 60, secs % 60));
        }
    }
    out_lines.push(line);
}

fn extract_timedtext_xml(body: &str) -> Option<(String, bool)> {
    use quick_xml::events::Event;

    let mut reader = super::xml::new_reader(body, false);
    let (mut saw_root, mut incomplete) = (false, false);
    let mut cue: Option<(&'static str, Option<u64>, String)> = None;
    let (mut out_lines, mut last_anchor, mut last_emitted) = (Vec::new(), None, None);

    let mut flush = |time: Option<u64>, buf: &str, inc: &mut bool| {
        if buf.trim().is_empty() {
            return;
        }
        if time.is_some() {
            push_timed_cue(
                &mut out_lines,
                &mut last_anchor,
                &mut last_emitted,
                time,
                buf,
            );
        } else {
            *inc = true;
        }
    };

    loop {
        match reader.read_event() {
            Ok(Event::Decl(_) | Event::PI(_) | Event::Comment(_) | Event::DocType(_)) => {}
            Ok(Event::Start(e)) if !saw_root => {
                let r = e.name().into_inner();
                if !r.eq_ignore_ascii_case("transcript") && !r.eq_ignore_ascii_case("timedtext") {
                    return None;
                }
                saw_root = true;
            }
            Ok(Event::Empty(_)) if !saw_root => return None,
            Ok(ref ev @ (Event::Start(ref e) | Event::Empty(ref e))) => {
                let name = e.name().into_inner();
                if name.eq_ignore_ascii_case("br") {
                    if let Some((_, _, buf)) = cue.as_mut() {
                        buf.push(' ');
                    }
                } else if matches!(ev, Event::Start(_))
                    && (name.eq_ignore_ascii_case("text") || name.eq_ignore_ascii_case("p"))
                {
                    if let Some((_, prev_time, prev_buf)) = cue.take() {
                        incomplete = true;
                        flush(prev_time, &prev_buf, &mut incomplete);
                    }
                    let (tag, time) = if name.eq_ignore_ascii_case("text") {
                        (
                            "text",
                            super::xml::attr_value_ci(e, "start")
                                .and_then(|s| s.trim().parse::<f64>().ok())
                                .filter(|s| s.is_finite() && *s >= 0.0)
                                .map(|s| s as u64),
                        )
                    } else {
                        (
                            "p",
                            super::xml::attr_value_ci(e, "t")
                                .and_then(|ms| ms.trim().parse::<u64>().ok())
                                .map(|ms| ms / 1000),
                        )
                    };
                    cue = Some((tag, time, String::new()));
                }
            }
            Ok(ref ev @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_))) => {
                if !saw_root {
                    if !matches!(ev, Event::Text(t) if t.trim().is_empty()) {
                        return None;
                    }
                } else if let Some((_, _, buf)) = cue.as_mut() {
                    buf.push_str(&super::xml::event_text(ev).unwrap());
                }
            }
            Ok(Event::End(e)) => {
                let end = e.name().into_inner();
                if cue
                    .as_ref()
                    .is_some_and(|&(t, _, _)| end.eq_ignore_ascii_case(t))
                {
                    let (_, time, buf) = cue.take().unwrap();
                    flush(time, &buf, &mut incomplete);
                } else if (end.eq_ignore_ascii_case("transcript")
                    || end.eq_ignore_ascii_case("timedtext"))
                    && cue.is_some()
                {
                    let (_, time, buf) = cue.take().unwrap();
                    incomplete = true;
                    flush(time, &buf, &mut incomplete);
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => {
                if !saw_root {
                    return None;
                }
                incomplete = true;
                break;
            }
        }
    }
    if let Some((_, time, buf)) = cue.take() {
        incomplete = true;
        flush(time, &buf, &mut incomplete);
    }
    (!out_lines.is_empty()).then(|| (out_lines.join("\n"), incomplete))
}

fn extract_timedtext_json3(body: &str) -> Option<(String, bool)> {
    #[derive(serde::Deserialize)]
    struct Json3 {
        events: Vec<Json3Event>,
    }
    #[derive(serde::Deserialize)]
    struct Json3Event {
        #[serde(rename = "tStartMs", default)]
        t_start_ms: Option<serde_json::Value>,
        #[serde(default)]
        segs: Vec<Json3Seg>,
    }
    #[derive(serde::Deserialize)]
    struct Json3Seg {
        utf8: Option<String>,
    }

    let trimmed = body.strip_prefix('\u{FEFF}').unwrap_or(body).trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    let parsed: Json3 = serde_json::from_str(trimmed).ok()?;
    let mut out_lines = Vec::new();
    let mut last_anchor = None;
    let mut last_emitted = None;
    let mut incomplete = false;
    for event in parsed.events {
        let mut combined = String::new();
        for seg in event.segs {
            if let Some(text) = seg.utf8 {
                combined.push_str(&text);
            }
        }
        if combined.trim().is_empty() {
            continue;
        }
        let Some(start_ms) = event
            .t_start_ms
            .as_ref()
            .and_then(serde_json::Value::as_u64)
        else {
            incomplete = true;
            continue;
        };
        push_timed_cue(
            &mut out_lines,
            &mut last_anchor,
            &mut last_emitted,
            Some(start_ms / 1000),
            &combined,
        );
    }
    (!out_lines.is_empty()).then(|| (out_lines.join("\n"), incomplete))
}

fn is_vtt_block_header(trimmed: &str) -> bool {
    trimmed == "STYLE"
        || trimmed == "REGION"
        || trimmed == "NOTE"
        || trimmed
            .strip_prefix("NOTE")
            .is_some_and(|r| r.starts_with([' ', '\t']))
}

fn looks_like_timestamp_token(tok: &str) -> bool {
    tok.contains(':')
        && tok.bytes().any(|b| b.is_ascii_digit())
        && tok
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b':' | b'.' | b','))
}

fn is_malformed_timing_line(trimmed: &str, in_cue: bool) -> bool {
    let Some((left, right)) = trimmed.split_once("-->") else {
        return false;
    };
    if !in_cue {
        return true;
    }
    looks_like_timestamp_token(left.trim())
        || right
            .split_whitespace()
            .next()
            .is_some_and(looks_like_timestamp_token)
}

fn is_timing_line(trimmed: &str) -> bool {
    let Some((left, right)) = trimmed.split_once("-->") else {
        return false;
    };
    timestamp_seconds(left.trim()).is_some()
        && right
            .split_whitespace()
            .next()
            .is_some_and(|tok| timestamp_seconds(tok).is_some())
}

fn extract_voice_segments(
    line: &str,
    pending_voice: &mut Option<String>,
) -> Vec<(Option<String>, String)> {
    let mut segments: Vec<(Option<String>, String)> = Vec::new();
    let mut cur_speaker: Option<String> = pending_voice.clone();
    let mut cur_text = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'<'
            && i + 2 < bytes.len()
            && (bytes[i + 1] == b'v' || bytes[i + 1] == b'V')
            && matches!(bytes[i + 2], b' ' | b'\t' | b'.')
        {
            if let Some(rel_end) = line[i..].find('>') {
                let tag_body = &line[i + 2..i + rel_end];
                // Skip optional `.class1.class2` annotations before the speaker name.
                let name_part = if tag_body.starts_with('.') {
                    tag_body
                        .find(|c: char| c.is_ascii_whitespace())
                        .map(|idx| &tag_body[idx..])
                        .unwrap_or("")
                } else {
                    tag_body
                };
                let cleaned = super::xml::decode_xml_entities(name_part.trim());
                let cleaned = cleaned.trim();
                if !cleaned.is_empty() {
                    if !cur_text.is_empty() {
                        segments.push((cur_speaker.take(), std::mem::take(&mut cur_text)));
                    }
                    cur_speaker = Some(cleaned.to_string());
                    *pending_voice = Some(cleaned.to_string());
                }
                i += rel_end + 1;
                continue;
            } else {
                cur_text.push_str(&line[i..]);
                break;
            }
        }
        if bytes[i] == b'<'
            && i + 3 < bytes.len()
            && bytes[i + 1] == b'/'
            && (bytes[i + 2] == b'v' || bytes[i + 2] == b'V')
            && bytes[i + 3] == b'>'
        {
            *pending_voice = None;
            i += 4;
            continue;
        }
        let ch = line[i..].chars().next().unwrap();
        cur_text.push(ch);
        i += ch.len_utf8();
    }

    if !cur_text.is_empty() {
        segments.push((cur_speaker, cur_text));
    }

    segments
}

fn is_caption_tag_name(name: &str) -> bool {
    ["b", "i", "u", "c", "v", "lang", "ruby", "rt", "font"]
        .iter()
        .any(|t| name.eq_ignore_ascii_case(t))
}

fn is_caption_inline_tag(inner: &str) -> bool {
    if timestamp_seconds(inner.trim()).is_some() {
        return true;
    }
    if let Some(rest) = inner.strip_prefix('/') {
        let name = rest.trim_end_matches(|c: char| c.is_ascii_whitespace());
        return is_caption_tag_name(name);
    }
    let name_end = inner
        .bytes()
        .take_while(|b| b.is_ascii_alphabetic())
        .count();
    if name_end == 0 {
        return false;
    }
    let (name, rest) = inner.split_at(name_end);
    let next = rest.as_bytes().first().copied();
    if name.eq_ignore_ascii_case("font") {
        next.is_none_or(|b| b.is_ascii_whitespace())
    } else if is_caption_tag_name(name) {
        next.is_none_or(|b| b == b'.' || b.is_ascii_whitespace())
    } else {
        false
    }
}

fn strip_inline_cue_tags(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'<' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next == b'/' || next.is_ascii_alphabetic() || next.is_ascii_digit() {
                if let Some(rel_end) = line[i + 1..].find(['<', '>']) {
                    if bytes[i + 1 + rel_end] == b'>' {
                        let inner = &line[i + 1..i + 1 + rel_end];
                        if is_caption_inline_tag(inner) {
                            i += rel_end + 2;
                            continue;
                        }
                        out.push_str(&line[i..i + rel_end + 2]);
                        i += rel_end + 2;
                        continue;
                    }
                    out.push_str(&line[i..i + 1 + rel_end]);
                    i += 1 + rel_end;
                    continue;
                } else {
                    out.push_str(&line[i..]);
                    break;
                }
            }
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_html_and_plain_non_captions_while_accepting_vtt_srt_xml_and_json3() {
        let opts = ExtractOptions::default();
        for invalid in [
            "",
            "   \n",
            "WEBVTT\n\n",
            "<html><body>Sign in to view captions</body></html>",
            "Sign in to view captions",
            r#"{"error":"unauthorized"}"#,
            "<error>denied</error>",
        ] {
            assert!(
                extract_validated_transcript(invalid.as_bytes(), Some("text/plain"), &opts)
                    .is_none(),
                "must reject non-caption payload: {invalid:?}"
            );
            assert!(
                parse_transcript(invalid, true).is_none(),
                "must not emit arbitrary text as cues: {invalid:?}"
            );
        }
        assert!(extract_validated_transcript(
            b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHi",
            Some("text/html"),
            &opts
        )
        .is_none());
        assert!(!is_transcript_document(
            Some("text/vtt"),
            "<html><body>Sign in</body></html>"
        ));
        assert!(!is_transcript_document(
            Some("text/html"),
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHi"
        ));

        for (valid, expected, expected_fmt, expected_mime) in [
            (
                "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nPlain VTT line",
                "[00:01] Plain VTT line",
                DetectedTranscriptFormat::WebVtt,
                "text/vtt",
            ),
            (
                "1\n00:00:02,000 --> 00:00:04,000\nSubRip line",
                "[00:02] SubRip line",
                DetectedTranscriptFormat::Srt,
                "application/x-subrip",
            ),
            (
                r#"<?xml version="1.0"?><transcript><text start="3.5" dur="1.0">Timedtext &amp; XML</text></transcript>"#,
                "[00:03] Timedtext & XML",
                DetectedTranscriptFormat::TimedTextXml,
                "application/xml",
            ),
            (
                r#"<timedtext format="3"><body><p t="4200" d="1000">Srv3 caption</p></body></timedtext>"#,
                "[00:04] Srv3 caption",
                DetectedTranscriptFormat::TimedTextXml,
                "application/xml",
            ),
            (
                r#"{"events":[{"tStartMs":5100,"segs":[{"utf8":"JSON3 "},{"utf8":"caption"}]}]}"#,
                "[00:05] JSON3 caption",
                DetectedTranscriptFormat::TimedTextJson3,
                "application/json",
            ),
        ] {
            let (doc, fmt) =
                extract_validated_transcript(valid.as_bytes(), Some("text/plain"), &opts)
                    .unwrap_or_else(|| panic!("must accept valid caption payload: {valid:?}"));
            assert_eq!(doc.content, expected);
            assert_eq!(fmt, expected_fmt);
            assert_eq!(fmt.staging_mime(Some("text/plain")), expected_mime);
        }
        assert_eq!(
            DetectedTranscriptFormat::TimedTextXml.staging_mime(Some("text/xml")),
            "text/xml"
        );
    }

    #[test]
    fn note_style_region_inside_active_cue_are_preserved_while_blocks_outside_are_skipped() {
        let vtt = "WEBVTT\n\n\
NOTE outside comment\nstill outside\n\n\
STYLE\n::cue { color: white; }\n\n\
REGION\nid:top\n\n\
00:01.000 --> 00:03.000\n\
NOTE the maximum speed\n\
STYLE\n\
REGION\n";
        let (doc, fmt) = extract_validated_transcript(
            vtt.as_bytes(),
            Some("text/vtt"),
            &ExtractOptions::default(),
        )
        .expect("valid VTT with NOTE/STYLE/REGION inside active cue");
        assert_eq!(fmt, DetectedTranscriptFormat::WebVtt);
        assert_eq!(doc.content, "[00:01] NOTE the maximum speed\nSTYLE\nREGION");
        assert!(octet_transcript("/talk.vtt", vtt.as_bytes()));
    }

    #[test]
    fn normalizes_cr_only_line_endings_and_marks_unparsed_transcript_incomplete() {
        let opts = ExtractOptions::default();
        let cr_vtt = "WEBVTT\r\r00:00:01.000 --> 00:00:03.000\r<v Alice>CR-only line\r";
        let doc = extract_transcript(cr_vtt, &opts).unwrap();
        assert_eq!(doc.content, "[00:01] **[Alice]:** CR-only line");
        assert!(!doc.source_incomplete);
        assert!(octet_transcript("/talk.vtt", cr_vtt.as_bytes()));

        let cr_srt = "1\r00:00:02,000 --> 00:00:04,000\rCR-only SRT\r";
        let (srt_doc, fmt) =
            extract_validated_transcript(cr_srt.as_bytes(), Some("text/plain"), &opts)
                .expect("CR-only SRT must parse");
        assert_eq!(fmt, DetectedTranscriptFormat::Srt);
        assert_eq!(srt_doc.content, "[00:02] CR-only SRT");
        assert!(!srt_doc.source_incomplete);
        assert!(octet_transcript("/talk.srt", cr_srt.as_bytes()));

        let unparsed = extract_transcript("WEBVTT\n\nNo timing lines here\n", &opts).unwrap();
        assert!(unparsed.content.is_empty());
        assert!(unparsed.source_incomplete);
    }

    #[test]
    fn partial_malformed_cues_mark_incomplete_while_valid_vtt_blocks_stay_complete() {
        let srt = "1\n00:00:01,000 --> 00:00:03,000\nFirst\n\n\
                   2\n00:00:04,00 --> 00:00:06,00\nPayload\n";
        let opts = ExtractOptions::default();

        let direct = extract_transcript(srt, &opts).unwrap();
        assert_eq!(direct.content, "[00:01] First");
        assert!(
            direct.source_incomplete,
            "malformed second cue must mark extract_transcript incomplete"
        );

        let (validated, fmt) =
            extract_validated_transcript(srt.as_bytes(), Some("application/x-subrip"), &opts)
                .expect("partial SRT with valid cue 1 still extracts cue 1");
        assert_eq!(fmt, DetectedTranscriptFormat::Srt);
        assert_eq!(validated.content, "[00:01] First");
        assert!(
            validated.source_incomplete,
            "malformed second cue must mark extract_validated_transcript incomplete"
        );

        let url = ::url::Url::parse("https://example.org/captions.srt").unwrap();
        let find_doc = super::super::extract_document(
            srt,
            &url,
            Some("application/x-subrip"),
            &ExtractOptions {
                find: Some("Payload".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fr = find_doc.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 0);
        assert!(!fr.complete);
        assert!(!fr.certified_absent);

        // Discarded non-metadata text outside cues must also mark incomplete.
        let orphan_vtt = "WEBVTT\n\nStray dropped line\n\n00:00:01.000 --> 00:00:02.000\nKept\n";
        let orphan_doc = extract_transcript(orphan_vtt, &opts).unwrap();
        assert_eq!(orphan_doc.content, "[00:01] Kept");
        assert!(orphan_doc.source_incomplete);

        // Literal `-->` inside an active cue payload (e.g. an HTML comment) must stay intact and complete.
        let arrow_in_cue = "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\ncfg = '<!-- needle -->'\n";
        let arrow_doc = extract_transcript(arrow_in_cue, &opts).unwrap();
        assert_eq!(arrow_doc.content, "[00:01] cfg = '<!-- needle -->'");
        assert!(!arrow_doc.source_incomplete);

        // Inverse: valid WebVTT with header metadata, NOTE/STYLE/REGION blocks, and cue IDs stays complete.
        let valid_vtt = "WEBVTT - Intro\nKind: captions\nLanguage: en\n\n\
                         NOTE comment\nsecond line\n\n\
                         STYLE\n::cue { color: white; }\n\n\
                         REGION\nid:r1\n\n\
                         cue-1\n00:00:01.000 --> 00:00:02.000\nHello world\n";
        let valid_direct = extract_transcript(valid_vtt, &opts).unwrap();
        assert_eq!(valid_direct.content, "[00:01] Hello world");
        assert!(!valid_direct.source_incomplete);
        let (valid_checked, _) =
            extract_validated_transcript(valid_vtt.as_bytes(), Some("text/vtt"), &opts).unwrap();
        assert!(!valid_checked.source_incomplete);
        let vtt_url = ::url::Url::parse("https://example.org/captions.vtt").unwrap();
        let valid_find = super::super::extract_document(
            valid_vtt,
            &vtt_url,
            Some("text/vtt"),
            &ExtractOptions {
                find: Some("AbsentPhrase".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let valid_fr = valid_find.find_result.as_ref().unwrap();
        assert!(valid_fr.complete && valid_fr.certified_absent);
    }

    #[test]
    fn webvtt_emits_all_voice_spans_on_a_multi_speaker_line() {
        let vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:04.000\n<v Alice>Hello!</v> <v Bob>Hi!</v>\n";
        let md_doc = extract_transcript(vtt, &ExtractOptions::default()).unwrap();
        assert_eq!(
            md_doc.content,
            "[00:01] **[Alice]:** Hello!\n[00:01] **[Bob]:** Hi!"
        );
        assert!(!md_doc.source_incomplete);

        let text_doc = extract_transcript(
            vtt,
            &ExtractOptions {
                format: OutputFormat::Text,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            text_doc.content,
            "[00:01] [Alice]: Hello!\n[00:01] [Bob]: Hi!"
        );

        let url = ::url::Url::parse("https://example.org/dialogue.vtt").unwrap();
        let find_bob = super::super::extract_document(
            vtt,
            &url,
            Some("text/vtt"),
            &ExtractOptions {
                find: Some("Bob".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fr = find_bob.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1);
        assert!(fr.complete && !fr.certified_absent);

        // Class-annotated speaker names with XML entities and empty voice spans.
        let complex = "WEBVTT\n\n\
                       00:00:01.000 --> 00:00:03.000\n\
                       <v.loud Alice &amp; Co>Hi</v> <v Bob>Bye</v>\n\n\
                       00:00:04.000 --> 00:00:05.000\n\
                       <v Foo></v>   <v Bob>Still Bob</v>\n";
        let complex_doc = extract_transcript(complex, &ExtractOptions::default()).unwrap();
        assert_eq!(
            complex_doc.content,
            "[00:01] **[Alice & Co]:** Hi\n[00:01] **[Bob]:** Bye\nStill Bob"
        );
        assert!(!complex_doc.source_incomplete);
    }

    #[test]
    fn youtube_whitespace_cue_lines_adjacent_cues_multiline_voice_and_timedtext_completeness() {
        let opts = ExtractOptions::default();

        // 1. YouTube auto-captions with a single-space cue line remain inside the cue and stay complete.
        let yt_vtt = concat!(
            "WEBVTT\nKind: captions\nLanguage: en\n\n",
            "00:00:00.000 --> 00:00:02.000 align:start position:0%\n",
            " \n",
            "hey<00:00:00.400><c> guys</c><00:00:00.800><c> welcome</c>\n",
        );
        let yt_doc = extract_transcript(yt_vtt, &opts).unwrap();
        assert_eq!(yt_doc.content, "[00:00] hey guys welcome");
        assert!(!yt_doc.source_incomplete);
        assert!(octet_transcript("/auto.vtt", yt_vtt.as_bytes()));

        let yt_url = ::url::Url::parse("https://example.org/auto.vtt").unwrap();
        let yt_find = super::super::extract_document(
            yt_vtt,
            &yt_url,
            Some("text/vtt"),
            &ExtractOptions {
                find: Some("absentphrase".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let yt_fr = yt_find.find_result.as_ref().unwrap();
        assert_eq!(yt_fr.total_matches, 0);
        assert!(yt_fr.complete);
        assert!(yt_fr.certified_absent);

        // 2. Adjacent WebVTT cues without a blank separator emit the active payload line instead of dropping it as a cue ID.
        let adjacent_vtt = "WEBVTT\n\n\
                            00:00.000 --> 00:01.000\n\
                            needle\n\
                            00:01.000 --> 00:02.000\n\
                            kept\n";
        let adj_doc = extract_transcript(adjacent_vtt, &opts).unwrap();
        assert_eq!(adj_doc.content, "[00:00] needle\nkept");
        assert!(!adj_doc.source_incomplete);
        let adj_find = super::super::extract_document(
            adjacent_vtt,
            &yt_url,
            Some("text/vtt"),
            &ExtractOptions {
                find: Some("needle".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let adj_fr = adj_find.find_result.as_ref().unwrap();
        assert_eq!(adj_fr.total_matches, 1);
        assert!(adj_fr.complete && !adj_fr.certified_absent);

        // 3. TimedText XML and JSON3 mark incomplete when a non-empty cue lacks a valid timestamp,
        //    while keeping valid metadata-only / empty elements complete.
        let bad_xml = r#"<?xml version="1.0"?><transcript><text start="1.0">kept</text><text start="bad">needle</text></transcript>"#;
        let (bad_xml_doc, fmt) = extract_validated_transcript(
            bad_xml.as_bytes(),
            Some("application/xml"),
            &ExtractOptions {
                find: Some("needle".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(fmt, DetectedTranscriptFormat::TimedTextXml);
        assert!(bad_xml_doc.source_incomplete);
        let bad_xml_fr = bad_xml_doc.find_result.as_ref().unwrap();
        assert_eq!(bad_xml_fr.total_matches, 0);
        assert!(!bad_xml_fr.complete);
        assert!(!bad_xml_fr.certified_absent);

        let bad_srv3 = r#"<timedtext format="3"><body><p t="2000">kept</p><p t="bad">needle</p></body></timedtext>"#;
        let (bad_srv3_doc, _) =
            extract_validated_transcript(bad_srv3.as_bytes(), Some("application/xml"), &opts)
                .unwrap();
        assert!(bad_srv3_doc.source_incomplete);

        let valid_meta_xml = r#"<timedtext format="3"><head><pen id="1"/><ws id="0"/></head><body><p t="2000">kept</p><p>   </p><text></text></body></timedtext>"#;
        let (valid_meta_xml_doc, _) = extract_validated_transcript(
            valid_meta_xml.as_bytes(),
            Some("application/xml"),
            &ExtractOptions {
                find: Some("absent".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!valid_meta_xml_doc.source_incomplete);
        let valid_xml_fr = valid_meta_xml_doc.find_result.as_ref().unwrap();
        assert!(valid_xml_fr.complete && valid_xml_fr.certified_absent);

        let bad_json3 = r#"{"events":[{"tStartMs":1000,"segs":[{"utf8":"kept"}]},{"segs":[{"utf8":"needle"}]}]}"#;
        let (bad_json3_doc, fmt) = extract_validated_transcript(
            bad_json3.as_bytes(),
            Some("application/json"),
            &ExtractOptions {
                find: Some("needle".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(fmt, DetectedTranscriptFormat::TimedTextJson3);
        assert!(bad_json3_doc.source_incomplete);
        let bad_json3_fr = bad_json3_doc.find_result.as_ref().unwrap();
        assert_eq!(bad_json3_fr.total_matches, 0);
        assert!(!bad_json3_fr.complete);
        assert!(!bad_json3_fr.certified_absent);

        let valid_meta_json3 = r#"{"events":[{"id":1,"wpWinPosId":1},{"segs":[{"utf8":" \n "}]},{"tStartMs":2000,"segs":[{"utf8":"kept"}]}]}"#;
        let (valid_meta_json3_doc, _) = extract_validated_transcript(
            valid_meta_json3.as_bytes(),
            Some("application/json"),
            &ExtractOptions {
                find: Some("absent".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!valid_meta_json3_doc.source_incomplete);
        let valid_json3_fr = valid_meta_json3_doc.find_result.as_ref().unwrap();
        assert!(valid_json3_fr.complete && valid_json3_fr.certified_absent);

        // 4. Multiline WebVTT <v Speaker> spans preserve speaker across lines and do not collide on identical text.
        let multiline_vtt = "WEBVTT\n\n\
                             00:00:01.000 --> 00:00:04.000\n\
                             <v Alice>Yes</v>\n\
                             <v Bob>\n\
                             Yes</v>\n";
        let multiline_doc = extract_transcript(multiline_vtt, &opts).unwrap();
        assert_eq!(
            multiline_doc.content,
            "[00:01] **[Alice]:** Yes\n[00:01] **[Bob]:** Yes"
        );
        assert!(!multiline_doc.source_incomplete);
        let find_bob = super::super::extract_document(
            multiline_vtt,
            &yt_url,
            Some("text/vtt"),
            &ExtractOptions {
                find: Some("Bob".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let bob_fr = find_bob.find_result.as_ref().unwrap();
        assert_eq!(bob_fr.total_matches, 1);
        assert!(bob_fr.complete && !bob_fr.certified_absent);

        // 5. Unclosed angle brackets do not drop text or trigger quadratic rescanning.
        let mut pending = None;
        let unclosed_voice = "<v ".repeat(1000);
        assert_eq!(
            extract_voice_segments(&unclosed_voice, &mut pending),
            vec![(None, unclosed_voice.clone())]
        );
        let unclosed_tags = "<a".repeat(1000);
        assert_eq!(strip_inline_cue_tags(&unclosed_tags), unclosed_tags);
    }

    #[test]
    fn closing_voice_tag_keeps_inline_text_contiguous_and_srt_space_separator_ends_cue() {
        let opts = ExtractOptions::default();

        // 1. `<v Alice>Yes</v> Yes` stays on one line and never deduplicates away the trailing `Yes`.
        let repeated = "WEBVTT\n\n00:00:00.000 --> 00:00:02.000\n<v Alice>Yes</v> Yes\n";
        let repeated_doc = extract_transcript(repeated, &opts).unwrap();
        assert_eq!(repeated_doc.content, "[00:00] **[Alice]:** Yes Yes");
        assert!(!repeated_doc.source_incomplete);

        // 2. `<v Alice>One</v> more thing.` stays contiguous so `--find "One more thing"` matches.
        let inline_tail = "WEBVTT\n\n00:00:00.000 --> 00:00:03.000\n<v Alice>One</v> more thing.\n";
        let tail_doc = extract_transcript(inline_tail, &opts).unwrap();
        assert_eq!(tail_doc.content, "[00:00] **[Alice]:** One more thing.");
        assert!(!tail_doc.source_incomplete);

        let vtt_url = ::url::Url::parse("https://example.org/inline-voice.vtt").unwrap();
        let find_doc = super::super::extract_document(
            inline_tail,
            &vtt_url,
            Some("text/vtt"),
            &ExtractOptions {
                find: Some("One more thing".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fr = find_doc.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1);
        assert!(fr.complete);
        assert!(!fr.certified_absent);

        // 3. SRT with a space-only separator line ends cue 1 cleanly without leaking cue ID `2`.
        let srt_space_sep =
            "1\n00:00:01,000 --> 00:00:02,000\nHello\n \n2\n00:00:03,000 --> 00:00:04,000\nWorld\n";
        let (srt_doc, fmt) = extract_validated_transcript(
            srt_space_sep.as_bytes(),
            Some("application/x-subrip"),
            &opts,
        )
        .expect("SRT with space-only separator must parse");
        assert_eq!(fmt, DetectedTranscriptFormat::Srt);
        assert_eq!(srt_doc.content, "[00:01] Hello\nWorld");
        assert!(!srt_doc.source_incomplete);
        assert!(octet_transcript("/captions.srt", srt_space_sep.as_bytes()));

        // Exercise the `timed && vtt` space-only separator branch directly:
        // in SRT, a space-only line ends the cue so a trailing non-timing line is rejected,
        // whereas in WebVTT a space-only line remains inside the active cue.
        let srt_space_then_garbage = "1\n00:00:01,000 --> 00:00:02,000\n \nnot a cue\n";
        assert!(!octet_transcript(
            "/garbage.srt",
            srt_space_then_garbage.as_bytes()
        ));
        let vtt_space_in_cue = "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n \nstill cue\n";
        assert!(octet_transcript("/valid.vtt", vtt_space_in_cue.as_bytes()));
    }

    #[test]
    fn strip_inline_cue_tags_preserves_code_and_emails_while_stripping_caption_tags() {
        let opts = ExtractOptions::default();

        // Code comparison with angle brackets must be preserved verbatim and remain searchable.
        let code_srt = "1\n00:00:01,000 --> 00:00:03,000\nif (count<10 && size>0) retry();\n";
        let (code_doc, fmt) =
            extract_validated_transcript(code_srt.as_bytes(), Some("application/x-subrip"), &opts)
                .unwrap();
        assert_eq!(fmt, DetectedTranscriptFormat::Srt);
        assert_eq!(code_doc.content, "[00:01] if (count<10 && size>0) retry();");
        assert!(!code_doc.source_incomplete);

        let srt_url = ::url::Url::parse("https://example.org/code.srt").unwrap();
        let find_size = super::super::extract_document(
            code_srt,
            &srt_url,
            Some("application/x-subrip"),
            &ExtractOptions {
                find: Some("size".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fr = find_size.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1);
        assert!(fr.complete);
        assert!(!fr.certified_absent);

        // Angle-bracketed email addresses and type parameters must be preserved verbatim.
        let email_srt = "1\n00:00:01,000 --> 00:00:03,000\nContact <support@example.org> now.\n";
        let (email_doc, _) =
            extract_validated_transcript(email_srt.as_bytes(), Some("application/x-subrip"), &opts)
                .unwrap();
        assert_eq!(
            email_doc.content,
            "[00:01] Contact <support@example.org> now."
        );
        assert_eq!(
            strip_inline_cue_tags("Contact <c@example.org> and Option<u64> / </i extra>"),
            "Contact <c@example.org> and Option<u64> / </i extra>"
        );

        // Inverse: valid WebVTT / SRT inline formatting tags and timestamps are still stripped.
        assert_eq!(strip_inline_cue_tags("<i>italic</i>"), "italic");
        assert_eq!(strip_inline_cue_tags("<c.yellow>hi</c>"), "hi");
        assert_eq!(strip_inline_cue_tags("<00:00:00.539><c> guys</c>"), " guys");
        assert_eq!(
            strip_inline_cue_tags("<font color=\"#fff\">ok</font>"),
            "ok"
        );
        assert_eq!(strip_inline_cue_tags("<lang en>hi</lang>"), "hi");
        assert_eq!(
            strip_inline_cue_tags("<ruby>漢<rt>かん</rt></ruby>"),
            "漢かん"
        );
        assert_eq!(
            strip_inline_cue_tags("<b>bold</b> <u>under</u> <i.italic>cls</I >"),
            "bold under cls"
        );
    }
}
