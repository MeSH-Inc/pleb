use anyhow::Result;

use super::{
    dom::collapse_inline_whitespace, ExtractOptions, ExtractedDocument, ExtractionScope,
    OutputFormat,
};

fn is_webvtt_header_line(line: &str) -> bool {
    let stripped = line.strip_prefix('\u{FEFF}').unwrap_or(line);
    stripped
        .strip_prefix("WEBVTT")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t', '\r', '\n']))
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

pub(crate) fn is_valid_transcript_payload(body: &str) -> bool {
    if super::has_positive_html_prefix(body.as_bytes(), None) {
        return false;
    }
    has_vtt_or_srt_cue(body)
        || extract_timedtext_xml(body).is_some()
        || extract_timedtext_json3(body).is_some()
}

fn has_vtt_or_srt_cue(body: &str) -> bool {
    let stripped = body.strip_prefix('\u{FEFF}').unwrap_or(body);
    let lines: Vec<&str> = stripped.lines().collect();
    let mut i = skip_webvtt_header(&lines);
    let mut in_skip_block = false;
    let mut in_cue = false;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            in_skip_block = false;
            in_cue = false;
        } else if in_skip_block {
        } else if is_vtt_block_header(trimmed) {
            in_skip_block = true;
            in_cue = false;
        } else if is_timing_line(trimmed) {
            in_cue = true;
        } else if lines
            .get(i + 1)
            .is_some_and(|next| is_timing_line(next.trim()))
        {
            in_cue = false;
        } else if in_cue && !strip_inline_cue_tags(trimmed).trim().is_empty() {
            return true;
        }
        i += 1;
    }
    false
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
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    let Some(first) = lines.next() else {
        return false;
    };
    let vtt = is_webvtt_header_line(first);
    if !vtt && first.trim().parse::<u32>().is_err() {
        return false;
    }
    let mut skip = false;
    let mut timed = false;
    for line in lines.map(str::trim) {
        if line.is_empty() {
            skip = false;
            timed = false;
        } else if skip || is_vtt_block_header(line) {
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
        if is_timing_line(line)
            || lines
                .get(i + 1)
                .is_some_and(|next| is_timing_line(next.trim()))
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
    let cleaned = clean_transcript_text(body, options.format == OutputFormat::Markdown);
    Ok(ExtractedDocument {
        transcript: true,
        ..ExtractedDocument::plain(None, cleaned, false)
    })
}

fn clean_transcript_text(body: &str, is_markdown: bool) -> String {
    let stripped = body.strip_prefix('\u{FEFF}').unwrap_or(body);
    let lines: Vec<&str> = stripped.lines().collect();

    let mut out_lines: Vec<String> = Vec::new();
    let mut cue = None;
    let mut last_anchor = None;
    let mut active_speaker: Option<String> = None;
    let mut last_emitted: Option<(Option<String>, String)> = None;

    let mut i = skip_webvtt_header(&lines);
    let mut in_skip_block = false;
    let mut in_cue = false;

    while i < lines.len() {
        let raw = lines[i];
        let trimmed = raw.trim();

        if trimmed.is_empty() {
            in_skip_block = false;
            in_cue = false;
            i += 1;
            continue;
        }

        if in_skip_block {
            i += 1;
            continue;
        }

        if is_vtt_block_header(trimmed) {
            in_skip_block = true;
            in_cue = false;
            i += 1;
            continue;
        }

        if is_timing_line(trimmed) {
            cue = trimmed
                .split_once("-->")
                .and_then(|(start, _)| timestamp_seconds(start.trim()));
            in_cue = true;
            i += 1;
            continue;
        }

        // Skip cue identifier lines (SRT numeric IDs or WebVTT named cue IDs) directly preceding a timing line.
        if lines
            .get(i + 1)
            .is_some_and(|next| is_timing_line(next.trim()))
        {
            in_cue = false;
            i += 1;
            continue;
        }

        if !in_cue {
            i += 1;
            continue;
        }

        let (speaker, without_voice) = extract_voice_tag(trimmed);
        let stripped_tags = strip_inline_cue_tags(&without_voice);
        let decoded = super::feed::decode_xml_entities(&stripped_tags);
        let normalized = collapse_inline_whitespace(&decoded);
        let text = normalized.trim();

        if text.is_empty() {
            i += 1;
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
            i += 1;
            continue;
        }
        last_emitted = Some(dedup_key);

        if speaker_changed {
            if let Some(ref s) = active_speaker {
                if is_markdown {
                    out_lines.push(format!("**[{s}]:** {text}"));
                } else {
                    out_lines.push(format!("[{s}]: {text}"));
                }
            } else {
                out_lines.push(text.to_string());
            }
        } else {
            out_lines.push(text.to_string());
        }

        if let Some(time) = cue {
            if speaker_changed || last_anchor.is_none_or(|prev| time.saturating_sub(prev) >= 60) {
                last_anchor = Some(time);
                out_lines
                    .last_mut()
                    .unwrap()
                    .insert_str(0, &format!("[{:02}:{:02}] ", time / 60, time % 60));
            }
        }
        i += 1;
    }

    if !out_lines.is_empty() {
        return out_lines.join("\n");
    }

    extract_timedtext_xml(stripped)
        .or_else(|| extract_timedtext_json3(stripped))
        .unwrap_or_default()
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

fn extract_timedtext_xml(body: &str) -> Option<String> {
    let mut rest = body.strip_prefix('\u{FEFF}').unwrap_or(body).trim_start();
    while let Some(after_pi) = rest.strip_prefix("<?") {
        let (_, following) = after_pi.split_once("?>")?;
        rest = following.trim_start();
    }
    let tag = rest.strip_prefix('<')?;
    let root = tag
        .split(|c: char| c.is_ascii_whitespace() || matches!(c, '>' | '/'))
        .next()
        .unwrap_or_default();
    if !root.eq_ignore_ascii_case("transcript") && !root.eq_ignore_ascii_case("timedtext") {
        return None;
    }
    let frag = super::html_tree::Html::parse_fragment(rest);
    let mut out_lines = Vec::new();
    let mut last_anchor = None;
    let mut last_emitted = None;
    for (node, el) in frag.elements() {
        let time = if el.name() == "text" {
            el.attr("start")
                .and_then(|s| s.trim().parse::<f64>().ok())
                .filter(|s| s.is_finite() && *s >= 0.0)
                .map(|s| s as u64)
        } else if el.name() == "p" {
            el.attr("t")
                .and_then(|ms| ms.trim().parse::<u64>().ok())
                .map(|ms| ms / 1000)
        } else {
            None
        };
        if time.is_some() {
            if let Some(text) = super::dom::collapsed_node_text(node) {
                push_timed_cue(
                    &mut out_lines,
                    &mut last_anchor,
                    &mut last_emitted,
                    time,
                    &text,
                );
            }
        }
    }
    (!out_lines.is_empty()).then(|| out_lines.join("\n"))
}

fn extract_timedtext_json3(body: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Json3 {
        events: Vec<Json3Event>,
    }
    #[derive(serde::Deserialize)]
    struct Json3Event {
        #[serde(rename = "tStartMs")]
        t_start_ms: Option<u64>,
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
    for event in parsed.events {
        let Some(start_ms) = event.t_start_ms else {
            continue;
        };
        let mut combined = String::new();
        for seg in event.segs {
            if let Some(text) = seg.utf8 {
                combined.push_str(&text);
            }
        }
        push_timed_cue(
            &mut out_lines,
            &mut last_anchor,
            &mut last_emitted,
            Some(start_ms / 1000),
            &combined,
        );
    }
    (!out_lines.is_empty()).then(|| out_lines.join("\n"))
}

fn is_vtt_block_header(trimmed: &str) -> bool {
    trimmed == "STYLE"
        || trimmed == "REGION"
        || trimmed == "NOTE"
        || trimmed
            .strip_prefix("NOTE")
            .is_some_and(|r| r.starts_with([' ', '\t']))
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

fn extract_voice_tag(line: &str) -> (Option<String>, String) {
    let mut speaker: Option<String> = None;
    let mut out = String::with_capacity(line.len());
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
                let cleaned = super::feed::decode_xml_entities(name_part.trim());
                let cleaned = cleaned.trim();
                if !cleaned.is_empty() && speaker.is_none() {
                    speaker = Some(cleaned.to_string());
                }
                i += rel_end + 1;
                continue;
            }
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    (speaker, out)
}

fn strip_inline_cue_tags(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'<' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next == b'/' || next.is_ascii_alphabetic() || next.is_ascii_digit() {
                if let Some(rel_end) = line[i + 1..].find('>') {
                    let inner = &line[i + 1..i + 1 + rel_end];
                    if !inner.contains('<') {
                        i += rel_end + 2;
                        continue;
                    }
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
                !is_valid_transcript_payload(invalid),
                "must reject non-caption payload: {invalid:?}"
            );
            assert!(
                clean_transcript_text(invalid, true).is_empty(),
                "must not emit arbitrary text as cues: {invalid:?}"
            );
        }
        assert!(!is_transcript_document(
            Some("text/vtt"),
            "<html><body>Sign in</body></html>"
        ));
        assert!(!is_transcript_document(
            Some("text/html"),
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHi"
        ));

        for (valid, expected) in [
            (
                "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nPlain VTT line",
                "[00:01] Plain VTT line",
            ),
            (
                "1\n00:00:02,000 --> 00:00:04,000\nSubRip line",
                "[00:02] SubRip line",
            ),
            (
                r#"<?xml version="1.0"?><transcript><text start="3.5" dur="1.0">Timedtext &amp; XML</text></transcript>"#,
                "[00:03] Timedtext & XML",
            ),
            (
                r#"<timedtext format="3"><body><p t="4200" d="1000">Srv3 caption</p></body></timedtext>"#,
                "[00:04] Srv3 caption",
            ),
            (
                r#"{"events":[{"tStartMs":5100,"segs":[{"utf8":"JSON3 "},{"utf8":"caption"}]}]}"#,
                "[00:05] JSON3 caption",
            ),
        ] {
            assert!(
                is_valid_transcript_payload(valid),
                "must accept valid caption payload: {valid:?}"
            );
            assert_eq!(clean_transcript_text(valid, true), expected);
        }
    }
}
