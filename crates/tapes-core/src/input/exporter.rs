//! Bounded parsers for ChatGPT Exporter Markdown (`.md`) and HTML (`.html`)
//! conversation exports.
//!
//! ChatGPT Exporter produces self-contained Markdown and HTML documents whose
//! `source` metadata carries the native ChatGPT conversation URL
//! (`https://chatgpt.com/c/<id>` or `https://chat.openai.com/c/<id>`). Native
//! conversation IDs are taken strictly from that `source` URL and never
//! synthesized from filenames.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Utc};

use crate::content::{
    self, ArtifactReference, ContentAvailability, ContentCarrier, ContentCoverage, ContentPart,
    MAX_CONTENT_PARTS,
};
use crate::model::{Model, RecordRef, Role, Turn, TurnKind};

use super::NormalizedRecord;

const MAX_FRONTMATTER_LINES: usize = 256;
const MAX_HTML_ITEMS: usize = 4096;
const MAX_HTML_SCAN_DEPTH: usize = 256;

/// Outcome of attempting to parse a Markdown or HTML file as a ChatGPT Exporter
/// conversation export.
pub(super) enum ExporterDocument {
    /// The file does not match ChatGPT Exporter's document structure and may be
    /// skipped cleanly when scanning a directory or archive under `auto`.
    NotMatched,
    /// The file is not valid UTF-8 or is structurally corrupted.
    Malformed(String),
    /// The file matched ChatGPT Exporter's format; `record.id` may still be
    /// `None`, in which case the caller records an explicit missing-native-id gap.
    Parsed(Box<NormalizedRecord>),
}

pub(super) fn is_markdown_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"))
}

pub(super) fn is_html_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
}

pub(super) const EXPORTER_SNIFF_BYTES: usize = 32 * 1024;

/// Cheap prefix check used before charging a `record-bytes-bound` gap on an
/// oversized container `.md` member so unrelated large Markdown files do not
/// create spurious coverage gaps under `auto`.
pub(super) fn looks_like_markdown_prefix(prefix: &[u8]) -> bool {
    let text = String::from_utf8_lossy(prefix);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    if text.contains("chatgpt.com/c/")
        || text.contains("chatgpt.com/share/")
        || text.contains("chat.openai.com/c/")
        || text.contains("chat.openai.com/share/")
    {
        return true;
    }
    text.contains("\n#### You:") || text.contains("\n#### ChatGPT:")
}

/// Cheap prefix check used before charging a `record-bytes-bound` gap on an
/// oversized container `.html` member so official OpenAI `chat.html` files do
/// not create spurious coverage gaps under `auto`.
pub(super) fn looks_like_html_prefix(prefix: &[u8]) -> bool {
    let text = String::from_utf8_lossy(prefix);
    text.contains("conversation-item")
        || text.contains("conversation-header")
        || text.contains("pionxzh/chatgpt-exporter")
}

/// Parse a ChatGPT Exporter Markdown document.
///
/// Under `auto` (`declared == false`), recognition requires either YAML
/// frontmatter naming a ChatGPT `source` URL (`chatgpt.com` /
/// `chat.openai.com`) or unambiguous ChatGPT Exporter turn headings
/// (`#### You:` alongside `#### ChatGPT:`). Under declared `chatgpt-exporter`,
/// prompt-headings mode (`**You:**` / `**ChatGPT:**`) without frontmatter is
/// also accepted.
pub(super) fn parse_markdown_document(bytes: &[u8], declared: bool) -> ExporterDocument {
    let Ok(raw) = std::str::from_utf8(bytes) else {
        return ExporterDocument::Malformed("markdown document is not valid UTF-8".to_owned());
    };
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let normalized;
    let text = if text.contains('\r') {
        normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        normalized.as_str()
    } else {
        text
    };

    let (frontmatter, body) = parse_yaml_frontmatter(text);
    let source_url = frontmatter.get("source").map(String::as_str);
    let has_chatgpt_source = source_url.is_some_and(is_chatgpt_url);
    let native_id = source_url.and_then(extract_chatgpt_source_id);

    let (heading_title, raw_turns, used_prompt_headings) = split_markdown_turns(body);

    let has_you = raw_turns.iter().any(|t| t.role == Role::User);
    let has_chatgpt = raw_turns.iter().any(|t| t.role == Role::Assistant);
    let recognized = if declared {
        has_chatgpt_source || !raw_turns.is_empty()
    } else {
        has_chatgpt_source || (!used_prompt_headings && has_you && has_chatgpt)
    };
    if !recognized {
        return ExporterDocument::NotMatched;
    }

    let title = frontmatter
        .get("title")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or(heading_title);
    let mut started_at = frontmatter
        .get("create_time")
        .or_else(|| frontmatter.get("created_at"))
        .and_then(|s| parse_timestamp_str(s));
    let mut last_activity_at = frontmatter
        .get("update_time")
        .or_else(|| frontmatter.get("updated_at"))
        .and_then(|s| parse_timestamp_str(s));
    let model = parse_exporter_model(
        frontmatter.get("model_name").map(String::as_str),
        frontmatter.get("model").map(String::as_str),
    );

    let mut turns = Vec::new();
    let mut notes = Vec::new();
    for raw_turn in raw_turns {
        let mut slice = raw_turn.body.trim_start_matches('\n');
        let (ts, after_time) = strip_leading_time_tag(slice);
        slice = after_time.trim_start_matches('\n');

        let (thinking, after_thinking) = strip_leading_thinking_details(slice);
        if let Some((summary, thought_body)) = thinking {
            let mut combined = String::new();
            if !summary.is_empty() && summary != "Thinking" {
                combined.push_str(&summary);
                if !thought_body.is_empty() {
                    combined.push_str("\n\n");
                }
            }
            combined.push_str(&thought_body);
            let combined = combined.trim();
            if !combined.is_empty() {
                let idx = turns.len();
                let part = content::text_part(combined, "markdown.thinking", "thinking");
                turns.push(Turn {
                    origin: None,
                    text_truncated: None,
                    text_chars: None,
                    context_event: None,
                    model: None,
                    role: Role::Reasoning,
                    kind: TurnKind::Reasoning,
                    text: combined.to_owned(),
                    ts,
                    ordinal: idx,
                    native_id: None,
                    request_turn_id: None,
                    metadata: None,
                    record_ref: Some(RecordRef {
                        domain: "input-pending".to_owned(),
                        revision: None,
                        span: None,
                        native_id: None,
                        part_index: idx,
                        content_part_index: None,
                        pointer: Some(format!("/turns/{idx}")),
                    }),
                    channel: None,
                    recipient: None,
                    parts: vec![part],
                    coverage: Some(ContentCoverage {
                        carrier: ContentCarrier::DirectPart,
                        availability: ContentAvailability::RetainedBody,
                        retained_parts: 1,
                        omitted_parts: 0,
                        omitted_reason: None,
                    }),
                    tool: None,
                });
            }
        }

        let (cleaned_body, attachments) = strip_trailing_markdown_attachments(after_thinking);
        let body_text = cleaned_body.trim();
        let images = extract_markdown_images(body_text);

        let mut parts = Vec::new();
        let mut omitted_parts = 0usize;
        if !body_text.is_empty() {
            parts.push(content::text_part(body_text, "markdown.body", "markdown"));
        }
        for (alt, src) in images {
            if parts.len() >= MAX_CONTENT_PARTS {
                omitted_parts += 1;
                continue;
            }
            parts.push(media_reference_part(
                &src,
                alt.as_deref(),
                "markdown.image",
                "image",
            ));
        }
        for attachment in attachments {
            if parts.len() >= MAX_CONTENT_PARTS {
                omitted_parts += 1;
                continue;
            }
            parts.push(file_reference_part(
                &attachment,
                "markdown.attachments",
                "attachment",
            ));
        }
        let text = content::project_text(&parts);
        if text.is_empty() && parts.is_empty() {
            continue;
        }
        let availability = if parts.iter().any(|p| p.text().is_some()) {
            ContentAvailability::RetainedBody
        } else {
            ContentAvailability::ReferenceOnly
        };
        let idx = turns.len();
        let kind = super::imported_kind(&raw_turn.role);
        turns.push(Turn {
            origin: None,
            text_truncated: None,
            text_chars: None,
            context_event: None,
            model: None,
            role: raw_turn.role,
            kind,
            text,
            ts,
            ordinal: idx,
            native_id: None,
            request_turn_id: None,
            metadata: None,
            record_ref: Some(RecordRef {
                domain: "input-pending".to_owned(),
                revision: None,
                span: None,
                native_id: None,
                part_index: idx,
                content_part_index: None,
                pointer: Some(format!("/turns/{idx}")),
            }),
            channel: None,
            recipient: None,
            parts,
            coverage: Some(ContentCoverage {
                carrier: ContentCarrier::DirectPart,
                availability,
                retained_parts: if omitted_parts > 0 {
                    MAX_CONTENT_PARTS
                } else {
                    // Matches retained vector length below; updated right after construction.
                    0
                },
                omitted_parts,
                omitted_reason: (omitted_parts > 0).then(|| "part-count-bound".to_owned()),
            }),
            tool: None,
        });
        if let Some(last) = turns.last_mut() {
            if let Some(coverage) = last.coverage.as_mut() {
                coverage.retained_parts = last.parts.len();
            }
        }
    }

    if started_at.is_none() {
        started_at = turns.iter().find_map(|t| t.ts);
    }
    if last_activity_at.is_none() {
        last_activity_at = turns.iter().rev().find_map(|t| t.ts);
    }
    if turns.is_empty() {
        notes.push("ChatGPT Exporter Markdown document contained no message turns".to_owned());
    }

    ExporterDocument::Parsed(Box::new(NormalizedRecord {
        id: native_id,
        title,
        started_at,
        last_activity_at,
        directory: None,
        model,
        metadata: None,
        turns,
        artifacts: Vec::new(),
        graph: None,
        notes,
    }))
}

/// Parse a ChatGPT Exporter HTML document.
///
/// Recognition requires the exact ChatGPT Exporter DOM structure
/// (`class="conversation-item"` and `class="conversation-content"`, plus the
/// header/exporter signature under `auto`), so official OpenAI `chat.html`
/// exports and arbitrary HTML pages are never mistaken for this format.
pub(super) fn parse_html_document(bytes: &[u8], declared: bool) -> ExporterDocument {
    let Ok(raw) = std::str::from_utf8(bytes) else {
        return ExporterDocument::Malformed("HTML document is not valid UTF-8".to_owned());
    };
    let html = raw.strip_prefix('\u{feff}').unwrap_or(raw);

    let has_items = html.contains("class=\"conversation-item\"")
        && html.contains("class=\"conversation-content\"");
    let has_exporter_marker = html.contains("class=\"conversation-header\"")
        || html.contains("pionxzh/chatgpt-exporter")
        || html.contains("class=\"author ");
    if !has_items || (!declared && !has_exporter_marker) {
        return ExporterDocument::NotMatched;
    }

    let metadata = extract_html_metadata(html);
    let header_anchor = extract_html_header_link(html);

    let source_url = metadata
        .get("source")
        .map(String::as_str)
        .or_else(|| header_anchor.as_ref().and_then(|(href, _)| href.as_deref()));
    let native_id = source_url.and_then(extract_chatgpt_source_id);

    let title = metadata
        .get("title")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            header_anchor
                .as_ref()
                .and_then(|(_, text)| (!text.trim().is_empty()).then(|| text.trim().to_owned()))
        })
        .or_else(|| extract_tag_inner_text(html, "title"));

    let mut started_at = metadata
        .get("create_time")
        .or_else(|| metadata.get("created_at"))
        .and_then(|s| parse_timestamp_str(s));
    let mut last_activity_at = metadata
        .get("update_time")
        .or_else(|| metadata.get("updated_at"))
        .and_then(|s| parse_timestamp_str(s));
    let model = parse_exporter_model(
        metadata.get("model_name").map(String::as_str),
        metadata.get("model").map(String::as_str),
    );

    let items = extract_class_blocks(html, "div", "conversation-item", MAX_HTML_ITEMS);
    let mut turns = Vec::new();
    let mut notes = Vec::new();
    for item_html in items {
        let role = extract_html_author_role(item_html);
        let ts = extract_html_item_timestamp(item_html);

        if let Some(thinking_html) = extract_first_class_block(item_html, "details", "thinking") {
            let summary = extract_tag_inner_text(thinking_html, "summary").unwrap_or_default();
            let body_without_summary = strip_first_tag_block(thinking_html, "summary");
            let thought_text = html_to_text(&body_without_summary);
            let mut combined = String::new();
            if !summary.is_empty() && summary != "Thinking" {
                combined.push_str(&summary);
                if !thought_text.is_empty() {
                    combined.push_str("\n\n");
                }
            }
            combined.push_str(&thought_text);
            let combined = combined.trim();
            if !combined.is_empty() {
                let idx = turns.len();
                let part = content::text_part(combined, "html.thinking", "thinking");
                turns.push(Turn {
                    origin: None,
                    text_truncated: None,
                    text_chars: None,
                    context_event: None,
                    model: None,
                    role: Role::Reasoning,
                    kind: TurnKind::Reasoning,
                    text: combined.to_owned(),
                    ts,
                    ordinal: idx,
                    native_id: None,
                    request_turn_id: None,
                    metadata: None,
                    record_ref: Some(RecordRef {
                        domain: "input-pending".to_owned(),
                        revision: None,
                        span: None,
                        native_id: None,
                        part_index: idx,
                        content_part_index: None,
                        pointer: Some(format!("/turns/{idx}")),
                    }),
                    channel: None,
                    recipient: None,
                    parts: vec![part],
                    coverage: Some(ContentCoverage {
                        carrier: ContentCarrier::DirectPart,
                        availability: ContentAvailability::RetainedBody,
                        retained_parts: 1,
                        omitted_parts: 0,
                        omitted_reason: None,
                    }),
                    tool: None,
                });
            }
        }

        let Some(content_html) =
            extract_first_class_block(item_html, "div", "conversation-content")
        else {
            continue;
        };

        let (content_without_attachments, attachments) = extract_html_attachments(content_html);
        let images = extract_html_images(&content_without_attachments);
        let body_text = html_to_text(&content_without_attachments);
        let body_text = body_text.trim();

        let mut parts = Vec::new();
        let mut omitted_parts = 0usize;
        if !body_text.is_empty() {
            parts.push(content::text_part(body_text, "html.content", "html"));
        }
        for (alt, src) in images {
            if parts.len() >= MAX_CONTENT_PARTS {
                omitted_parts += 1;
                continue;
            }
            parts.push(media_reference_part(
                &src,
                alt.as_deref(),
                "html.img",
                "image",
            ));
        }
        for attachment in attachments {
            if parts.len() >= MAX_CONTENT_PARTS {
                omitted_parts += 1;
                continue;
            }
            parts.push(file_reference_part(
                &attachment,
                "html.attachments",
                "attachment",
            ));
        }

        let text = content::project_text(&parts);
        if text.is_empty() && parts.is_empty() {
            continue;
        }
        let availability = if parts.iter().any(|p| p.text().is_some()) {
            ContentAvailability::RetainedBody
        } else {
            ContentAvailability::ReferenceOnly
        };
        let idx = turns.len();
        let retained_parts = parts.len();
        let kind = super::imported_kind(&role);
        turns.push(Turn {
            origin: None,
            text_truncated: None,
            text_chars: None,
            context_event: None,
            model: None,
            role,
            kind,
            text,
            ts,
            ordinal: idx,
            native_id: None,
            request_turn_id: None,
            metadata: None,
            record_ref: Some(RecordRef {
                domain: "input-pending".to_owned(),
                revision: None,
                span: None,
                native_id: None,
                part_index: idx,
                content_part_index: None,
                pointer: Some(format!("/turns/{idx}")),
            }),
            channel: None,
            recipient: None,
            parts,
            coverage: Some(ContentCoverage {
                carrier: ContentCarrier::DirectPart,
                availability,
                retained_parts,
                omitted_parts,
                omitted_reason: (omitted_parts > 0).then(|| "part-count-bound".to_owned()),
            }),
            tool: None,
        });
    }

    if started_at.is_none() {
        started_at = turns.iter().find_map(|t| t.ts);
    }
    if last_activity_at.is_none() {
        last_activity_at = turns.iter().rev().find_map(|t| t.ts);
    }
    if turns.is_empty() {
        notes.push("ChatGPT Exporter HTML document contained no message turns".to_owned());
    }

    ExporterDocument::Parsed(Box::new(NormalizedRecord {
        id: native_id,
        title,
        started_at,
        last_activity_at,
        directory: None,
        model,
        metadata: None,
        turns,
        artifacts: Vec::new(),
        graph: None,
        notes,
    }))
}

fn parse_yaml_frontmatter(text: &str) -> (BTreeMap<String, String>, &str) {
    let mut map = BTreeMap::new();
    let Some(rest) = text.strip_prefix("---\n") else {
        return (map, text);
    };
    let mut offset = 0usize;
    let mut lines_seen = 0usize;
    for line in rest.split_inclusive('\n') {
        lines_seen += 1;
        if lines_seen > MAX_FRONTMATTER_LINES {
            return (BTreeMap::new(), text);
        }
        let trimmed = line.trim_end_matches('\n');
        offset += line.len();
        if trimmed == "---" {
            return (map, &rest[offset..]);
        }
        if let Some((raw_key, raw_val)) = trimmed.split_once(':') {
            let key = raw_key.trim().to_ascii_lowercase();
            let val = unquote_yaml_scalar(raw_val.trim());
            if !key.is_empty() && !val.is_empty() {
                map.insert(key, val);
            }
        }
    }
    (BTreeMap::new(), text)
}

fn unquote_yaml_scalar(value: &str) -> String {
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        value[1..value.len() - 1].trim().to_owned()
    } else {
        value.trim().to_owned()
    }
}

fn is_chatgpt_url(url: &str) -> bool {
    let trimmed = url.trim();
    let Some(after_scheme) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
    else {
        return false;
    };
    let host = after_scheme.split('/').next().unwrap_or("");
    host.eq_ignore_ascii_case("chatgpt.com") || host.eq_ignore_ascii_case("chat.openai.com")
}

/// Extract a native ChatGPT conversation or share ID from a ChatGPT URL.
pub(super) fn extract_chatgpt_source_id(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let after_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let (host, path_and_query) = after_scheme.split_once('/')?;
    if !host.eq_ignore_ascii_case("chatgpt.com") && !host.eq_ignore_ascii_case("chat.openai.com") {
        return None;
    }
    let path = path_and_query
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_matches('/');
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let candidate = match segments.as_slice() {
        ["c", id, ..] => Some(*id),
        ["g", _gizmo, "c", id, ..] => Some(*id),
        ["share", id, ..] => Some(*id),
        _ => None,
    }?;
    if candidate.is_empty()
        || candidate.contains('{')
        || candidate.contains('}')
        || candidate.contains(char::is_whitespace)
    {
        return None;
    }
    Some(candidate.to_owned())
}

fn parse_timestamp_str(value: &str) -> Option<DateTime<Utc>> {
    let trimmed = value.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(seconds) = trimmed.parse::<f64>() {
        if seconds.is_finite() && seconds > 0.0 {
            let secs = seconds.trunc() as i64;
            let nanos = (seconds.fract().abs() * 1_000_000_000.0).round() as u32;
            return DateTime::from_timestamp(secs, nanos);
        }
    }
    None
}

fn parse_exporter_model(model_name: Option<&str>, model_field: Option<&str>) -> Option<Model> {
    if let Some(slug) = model_name.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(Model {
            id: slug.to_owned(),
            variant: None,
        });
    }
    let field = model_field.map(str::trim).filter(|s| !s.is_empty())?;
    // ChatGPT Exporter commonly writes `{model} ({model_name})`, e.g.
    // `gpt-5 (gpt-5-6-thinking)` or ` (bidi)` when display name is empty.
    if let (Some(open), Some(close)) = (field.rfind('('), field.rfind(')')) {
        if close == field.len() - 1 && open < close {
            let inner = field[open + 1..close].trim();
            if !inner.is_empty() {
                return Some(Model {
                    id: inner.to_owned(),
                    variant: None,
                });
            }
        }
    }
    Some(Model {
        id: field.to_owned(),
        variant: None,
    })
}

struct RawMarkdownTurn {
    role: Role,
    body: String,
}

fn split_markdown_turns(body: &str) -> (Option<String>, Vec<RawMarkdownTurn>, bool) {
    let mut heading_title: Option<String> = None;
    let mut turns: Vec<RawMarkdownTurn> = Vec::new();
    let mut current_role: Option<Role> = None;
    let mut current_lines: Vec<&str> = Vec::new();
    let mut used_prompt_headings = false;

    let mut fence_char: Option<u8> = None;
    let mut fence_len: usize = 0;

    for line in body.lines() {
        let trimmed_start = line.trim_start();
        if let Some(fc) = fence_char {
            if is_closing_fence(trimmed_start, fc, fence_len) {
                fence_char = None;
                fence_len = 0;
            }
            if current_role.is_some() {
                current_lines.push(line);
            }
            continue;
        }
        if let Some((fc, fl)) = detect_opening_fence(trimmed_start) {
            fence_char = Some(fc);
            fence_len = fl;
            if current_role.is_some() {
                current_lines.push(line);
            }
            continue;
        }

        if let Some((role, is_prompt_heading_style)) = parse_markdown_turn_header(line) {
            if is_prompt_heading_style {
                used_prompt_headings = true;
            }
            if let Some(prev_role) = current_role.take() {
                // In prompt-headings mode, ChatGPT Exporter inserts a synthetic
                // `# <prompt title>` line right before each `**You:**` turn.
                if is_prompt_heading_style && role == Role::User {
                    trim_trailing_prompt_heading(&mut current_lines);
                }
                turns.push(RawMarkdownTurn {
                    role: prev_role,
                    body: current_lines.join("\n"),
                });
                current_lines.clear();
            }
            current_role = Some(role);
            continue;
        }

        if current_role.is_none() {
            if heading_title.is_none() {
                if let Some(title) = line.strip_prefix("# ") {
                    let t = title.trim();
                    if !t.is_empty() {
                        heading_title = Some(t.to_owned());
                    }
                }
            }
        } else {
            current_lines.push(line);
        }
    }

    if let Some(prev_role) = current_role {
        turns.push(RawMarkdownTurn {
            role: prev_role,
            body: current_lines.join("\n"),
        });
    }

    (heading_title, turns, used_prompt_headings)
}

fn detect_opening_fence(trimmed: &str) -> Option<(u8, usize)> {
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == first).count();
    if count < 3 {
        return None;
    }
    // Backtick info strings cannot contain backticks per CommonMark.
    if first == b'`' && trimmed[count..].contains('`') {
        return None;
    }
    Some((first, count))
}

fn is_closing_fence(trimmed: &str, fc: u8, min_len: usize) -> bool {
    let count = trimmed.bytes().take_while(|&b| b == fc).count();
    count >= min_len && trimmed[count..].trim().is_empty()
}

fn parse_markdown_turn_header(line: &str) -> Option<(Role, bool)> {
    let trimmed = line.trim_end();
    if let Some(rest) = trimmed.strip_prefix("#### ") {
        if let Some(name) = rest.strip_suffix(':') {
            return exporter_author_role(name.trim()).map(|role| (role, false));
        }
    }
    if let Some(rest) = trimmed
        .strip_prefix("**")
        .and_then(|s| s.strip_suffix(":**"))
    {
        return exporter_author_role(rest.trim()).map(|role| (role, true));
    }
    None
}

fn exporter_author_role(name: &str) -> Option<Role> {
    match name.to_ascii_lowercase().as_str() {
        "you" | "user" | "human" => Some(Role::User),
        "chatgpt" | "assistant" | "bot" => Some(Role::Assistant),
        "tool" => Some(Role::Tool),
        "system" => Some(Role::System),
        "developer" => Some(Role::Developer),
        _ => None,
    }
}

fn trim_trailing_prompt_heading(lines: &mut Vec<&str>) {
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    if lines
        .last()
        .is_some_and(|l| l.starts_with("# ") && !l.starts_with("##"))
    {
        let prev_is_blank_or_none = lines.len() == 1
            || lines
                .get(lines.len() - 2)
                .is_some_and(|l| l.trim().is_empty());
        if prev_is_blank_or_none {
            lines.pop();
            while lines.last().is_some_and(|l| l.trim().is_empty()) {
                lines.pop();
            }
        }
    }
}

fn strip_leading_time_tag(text: &str) -> (Option<DateTime<Utc>>, &str) {
    let Some(first_line_end) = text.find('\n').or(Some(text.len())) else {
        return (None, text);
    };
    let first_line = text[..first_line_end].trim();
    if !first_line.starts_with("<time ") || !first_line.ends_with("</time>") {
        return (None, text);
    }
    let ts = extract_html_attr(first_line, "datetime").and_then(|v| parse_timestamp_str(&v));
    let rest = if first_line_end < text.len() {
        &text[first_line_end + 1..]
    } else {
        ""
    };
    (ts, rest)
}

fn strip_leading_thinking_details(text: &str) -> (Option<(String, String)>, &str) {
    let trimmed = text.trim_start_matches('\n');
    let Some(after_open) = trimmed
        .strip_prefix("<details>\n")
        .or_else(|| trimmed.strip_prefix("<details class=\"thinking\">\n"))
    else {
        return (None, text);
    };
    let after_open = after_open.trim_start_matches('\n');
    let Some(summary_rest) = after_open.strip_prefix("<summary>") else {
        return (None, text);
    };
    let Some(summary_end) = summary_rest.find("</summary>") else {
        return (None, text);
    };
    let summary = decode_html_entities(summary_rest[..summary_end].trim());
    let body_start = &summary_rest[summary_end + "</summary>".len()..];

    let mut depth = 1usize;
    let mut offset = 0usize;
    let mut fence_char: Option<u8> = None;
    let mut fence_len = 0usize;
    for line in body_start.split_inclusive('\n') {
        let trimmed_line = line.trim();
        if let Some(fc) = fence_char {
            if is_closing_fence(trimmed_line, fc, fence_len) {
                fence_char = None;
                fence_len = 0;
            }
            offset += line.len();
            continue;
        }
        if let Some((fc, fl)) = detect_opening_fence(trimmed_line) {
            fence_char = Some(fc);
            fence_len = fl;
            offset += line.len();
            continue;
        }
        if trimmed_line.starts_with("<details") && trimmed_line.ends_with('>') {
            depth += 1;
        } else if trimmed_line == "</details>" {
            depth -= 1;
            if depth == 0 {
                let thought_body = body_start[..offset].trim().to_owned();
                let remaining = &body_start[offset + line.len()..];
                return (Some((summary, thought_body)), remaining);
            }
        }
        offset += line.len();
    }
    (None, text)
}

fn strip_trailing_markdown_attachments(text: &str) -> (String, Vec<String>) {
    let mut lines: Vec<&str> = text.lines().collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    let mut attachments = Vec::new();
    while let Some(last) = lines.last() {
        let trimmed = last.trim();
        if let Some(name) = trimmed.strip_prefix("- 📎 ") {
            let name = name.trim();
            if !name.is_empty() {
                attachments.push(name.to_owned());
            }
            lines.pop();
        } else {
            break;
        }
    }
    attachments.reverse();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    (lines.join("\n"), attachments)
}

fn extract_markdown_images(text: &str) -> Vec<(Option<String>, String)> {
    let mut images = Vec::new();
    let mut fence_char: Option<u8> = None;
    let mut fence_len = 0usize;

    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(fc) = fence_char {
            if is_closing_fence(trimmed, fc, fence_len) {
                fence_char = None;
                fence_len = 0;
            }
            continue;
        }
        if let Some((fc, fl)) = detect_opening_fence(trimmed) {
            fence_char = Some(fc);
            fence_len = fl;
            continue;
        }
        let mut cursor = line;
        while let Some(start) = cursor.find("![") {
            let after_bang = &cursor[start + 2..];
            let Some(close_bracket) = after_bang.find("](") else {
                break;
            };
            let alt = &after_bang[..close_bracket];
            let after_paren = &after_bang[close_bracket + 2..];
            let Some(close_paren) = after_paren.find(')') else {
                break;
            };
            let src = after_paren[..close_paren].trim();
            if !src.is_empty() {
                let alt_opt = (!alt.trim().is_empty()).then(|| alt.trim().to_owned());
                images.push((alt_opt, src.to_owned()));
                if images.len() >= MAX_CONTENT_PARTS {
                    return images;
                }
            }
            cursor = &after_paren[close_paren + 1..];
        }
    }
    images
}

fn media_reference_part(
    src: &str,
    alt: Option<&str>,
    source_field: &str,
    native_kind: &str,
) -> ContentPart {
    let (uri, path, origin) = if let Some(rest) = src.strip_prefix("data:") {
        let header = rest.split(',').next().unwrap_or("data");
        (
            None,
            None,
            Some(format!(
                "inline-data:{}",
                content::bounded_text(header, 128).text
            )),
        )
    } else if src.starts_with("http://") || src.starts_with("https://") {
        (Some(content::bounded_text(src, 2048).text), None, None)
    } else {
        (None, Some(content::bounded_text(src, 1024).text), None)
    };
    ContentPart::MediaReference {
        reference: ArtifactReference {
            kind: "image".to_owned(),
            identity: alt.map(|a| content::bounded_text(a, 256).text),
            origin,
            uri,
            path,
            body_availability: Some(ContentAvailability::ReferenceOnly),
            ..ArtifactReference::default()
        },
        source_field: source_field.to_owned(),
        native_kind: native_kind.to_owned(),
        record_ref: None,
    }
}

fn file_reference_part(name: &str, source_field: &str, native_kind: &str) -> ContentPart {
    ContentPart::FileReference {
        reference: ArtifactReference {
            kind: "attachment".to_owned(),
            path: Some(content::bounded_text(name, 1024).text),
            body_availability: Some(ContentAvailability::ReferenceOnly),
            ..ArtifactReference::default()
        },
        source_field: source_field.to_owned(),
        native_kind: native_kind.to_owned(),
        record_ref: None,
    }
}

fn extract_html_metadata(html: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(container) = extract_first_class_block(html, "div", "metadata_container") else {
        return map;
    };
    for item in extract_class_blocks(container, "div", "metadata_item", MAX_FRONTMATTER_LINES) {
        let cells = extract_direct_tag_blocks(item, "div", 2);
        if cells.len() == 2 {
            let key = decode_html_entities(&strip_html_tags(cells[0]))
                .trim()
                .to_ascii_lowercase();
            let val = decode_html_entities(&strip_html_tags(cells[1]))
                .trim()
                .to_owned();
            if !key.is_empty() && !val.is_empty() {
                map.insert(key, val);
            }
        }
    }
    map
}

fn extract_html_header_link(html: &str) -> Option<(Option<String>, String)> {
    let header = extract_first_class_block(html, "div", "conversation-header")?;
    let h1 = extract_first_tag_inner(header, "h1")?;
    let anchor_start = find_tag_start(h1, "a", 0)?;
    let open_end = h1[anchor_start..].find('>')? + anchor_start;
    let open_tag = &h1[anchor_start..=open_end];
    let href = extract_html_attr(open_tag, "href").map(|v| decode_html_entities(&v));
    let close = find_tag_close(h1, "a", open_end + 1)?;
    let inner = decode_html_entities(&strip_html_tags(&h1[open_end + 1..close]));
    Some((href, inner))
}

fn extract_html_author_role(item_html: &str) -> Role {
    let mut pos = 0usize;
    while let Some(start) = find_tag_start(item_html, "div", pos) {
        let Some(end) = item_html[start..].find('>') else {
            break;
        };
        let open_tag = &item_html[start..=start + end];
        if let Some(classes) = extract_html_attr(open_tag, "class") {
            let tokens: Vec<&str> = classes.split_whitespace().collect();
            if tokens.contains(&"author") {
                if tokens.contains(&"user") {
                    return Role::User;
                }
                if tokens.contains(&"tool") {
                    return Role::Tool;
                }
                if tokens.contains(&"system") {
                    return Role::System;
                }
                if tokens.contains(&"developer") {
                    return Role::Developer;
                }
                return Role::Assistant;
            }
        }
        pos = start + end + 1;
    }
    Role::Assistant
}

fn extract_html_item_timestamp(item_html: &str) -> Option<DateTime<Utc>> {
    let mut pos = 0usize;
    while let Some(start) = find_tag_start(item_html, "time", pos) {
        let Some(end) = item_html[start..].find('>') else {
            break;
        };
        let open_tag = &item_html[start..=start + end];
        if let Some(dt) = extract_html_attr(open_tag, "datetime") {
            if let Some(parsed) = parse_timestamp_str(&dt) {
                return Some(parsed);
            }
        }
        pos = start + end + 1;
    }
    None
}

fn extract_html_attachments(content_html: &str) -> (String, Vec<String>) {
    let mut attachments = Vec::new();
    let Some((outer_start, outer_end, inner)) =
        find_first_class_block_span(content_html, "ul", "attachments")
    else {
        return (content_html.to_owned(), attachments);
    };
    let mut pos = 0usize;
    while let Some(li_start) = find_tag_start(inner, "li", pos) {
        let Some(open_end_rel) = inner[li_start..].find('>') else {
            break;
        };
        let open_end = li_start + open_end_rel;
        let Some(close) = find_tag_close(inner, "li", open_end + 1) else {
            break;
        };
        let raw = decode_html_entities(&strip_html_tags(&inner[open_end + 1..close]));
        let name = raw.trim().strip_prefix("📎").unwrap_or(raw.trim()).trim();
        if !name.is_empty() {
            attachments.push(name.to_owned());
        }
        pos = close + "</li>".len();
    }
    let mut cleaned = String::with_capacity(content_html.len());
    cleaned.push_str(&content_html[..outer_start]);
    cleaned.push_str(&content_html[outer_end..]);
    (cleaned, attachments)
}

fn extract_html_images(html: &str) -> Vec<(Option<String>, String)> {
    let mut images = Vec::new();
    let mut pos = 0usize;
    while let Some(start) = find_tag_start(html, "img", pos) {
        let Some(end_rel) = html[start..].find('>') else {
            break;
        };
        let tag = &html[start..=start + end_rel];
        if let Some(src) = extract_html_attr(tag, "src") {
            let src = decode_html_entities(src.trim());
            if !src.is_empty() {
                let alt = extract_html_attr(tag, "alt")
                    .map(|a| decode_html_entities(a.trim()))
                    .filter(|a| !a.is_empty());
                images.push((alt, src));
                if images.len() >= MAX_CONTENT_PARTS {
                    break;
                }
            }
        }
        pos = start + end_rel + 1;
    }
    images
}

fn extract_first_class_block<'a>(html: &'a str, tag: &str, class_name: &str) -> Option<&'a str> {
    find_first_class_block_span(html, tag, class_name).map(|(_, _, inner)| inner)
}

fn find_first_class_block_span<'a>(
    html: &'a str,
    tag: &str,
    class_name: &str,
) -> Option<(usize, usize, &'a str)> {
    let mut pos = 0usize;
    while let Some(start) = find_tag_start(html, tag, pos) {
        let open_end = html[start..].find('>')? + start;
        let open_tag = &html[start..=open_end];
        if tag_has_class(open_tag, class_name) {
            let (inner_end, outer_end) = find_matching_tag_end(html, tag, open_end + 1)?;
            return Some((start, outer_end, &html[open_end + 1..inner_end]));
        }
        pos = open_end + 1;
    }
    None
}

fn extract_class_blocks<'a>(
    html: &'a str,
    tag: &str,
    class_name: &str,
    limit: usize,
) -> Vec<&'a str> {
    let mut blocks = Vec::new();
    let mut pos = 0usize;
    while blocks.len() < limit {
        let Some(start) = find_tag_start(html, tag, pos) else {
            break;
        };
        let Some(open_end_rel) = html[start..].find('>') else {
            break;
        };
        let open_end = start + open_end_rel;
        let open_tag = &html[start..=open_end];
        if tag_has_class(open_tag, class_name) {
            if let Some((inner_end, outer_end)) = find_matching_tag_end(html, tag, open_end + 1) {
                blocks.push(&html[open_end + 1..inner_end]);
                pos = outer_end;
                continue;
            }
            break;
        }
        pos = open_end + 1;
    }
    blocks
}

fn extract_direct_tag_blocks<'a>(html: &'a str, tag: &str, limit: usize) -> Vec<&'a str> {
    let mut blocks = Vec::new();
    let mut pos = 0usize;
    while blocks.len() < limit {
        let Some(start) = find_tag_start(html, tag, pos) else {
            break;
        };
        let Some(open_end_rel) = html[start..].find('>') else {
            break;
        };
        let open_end = start + open_end_rel;
        let Some((inner_end, outer_end)) = find_matching_tag_end(html, tag, open_end + 1) else {
            break;
        };
        blocks.push(&html[open_end + 1..inner_end]);
        pos = outer_end;
    }
    blocks
}

fn extract_first_tag_inner<'a>(html: &'a str, tag: &str) -> Option<&'a str> {
    let start = find_tag_start(html, tag, 0)?;
    let open_end = html[start..].find('>')? + start;
    let (inner_end, _) = find_matching_tag_end(html, tag, open_end + 1)?;
    Some(&html[open_end + 1..inner_end])
}

fn extract_tag_inner_text(html: &str, tag: &str) -> Option<String> {
    let inner = extract_first_tag_inner(html, tag)?;
    let decoded = decode_html_entities(&strip_html_tags(inner));
    let trimmed = decoded.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn strip_first_tag_block(html: &str, tag: &str) -> String {
    let Some(start) = find_tag_start(html, tag, 0) else {
        return html.to_owned();
    };
    let Some(open_end_rel) = html[start..].find('>') else {
        return html.to_owned();
    };
    let open_end = start + open_end_rel;
    let Some((_, outer_end)) = find_matching_tag_end(html, tag, open_end + 1) else {
        return html.to_owned();
    };
    let mut out = String::with_capacity(html.len());
    out.push_str(&html[..start]);
    out.push_str(&html[outer_end..]);
    out
}

fn find_tag_start(html: &str, tag: &str, from: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let tag_bytes = tag.as_bytes();
    let mut pos = from;
    while pos < bytes.len() {
        let rel = html[pos..].find('<')?;
        let idx = pos + rel;
        let after = idx + 1;
        if after + tag_bytes.len() <= bytes.len()
            && bytes[after..after + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes)
        {
            let boundary = bytes.get(after + tag_bytes.len()).copied();
            if matches!(boundary, Some(b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r')) {
                return Some(idx);
            }
        }
        pos = idx + 1;
    }
    None
}

fn find_tag_close(html: &str, tag: &str, from: usize) -> Option<usize> {
    let needle = format!("</{tag}");
    let bytes = html.as_bytes();
    let needle_bytes = needle.as_bytes();
    let mut pos = from;
    while pos < bytes.len() {
        let rel = html[pos..].find("</")?;
        let idx = pos + rel;
        if idx + needle_bytes.len() <= bytes.len()
            && bytes[idx..idx + needle_bytes.len()].eq_ignore_ascii_case(needle_bytes)
        {
            let boundary = bytes.get(idx + needle_bytes.len()).copied();
            if matches!(boundary, Some(b'>' | b' ' | b'\t' | b'\n' | b'\r')) {
                return Some(idx);
            }
        }
        pos = idx + 2;
    }
    None
}

/// Find the matching `</tag>` for an already-opened `<tag ...>`, returning
/// `(inner_end, outer_end)` with bounded nesting depth.
fn find_matching_tag_end(html: &str, tag: &str, body_start: usize) -> Option<(usize, usize)> {
    let mut depth = 1usize;
    let mut pos = body_start;
    let tag_bytes = tag.as_bytes();
    let bytes = html.as_bytes();

    while pos < bytes.len() {
        let rel = html[pos..].find('<')?;
        let idx = pos + rel;
        if bytes.get(idx + 1) == Some(&b'/') {
            let name_start = idx + 2;
            if name_start + tag_bytes.len() <= bytes.len()
                && bytes[name_start..name_start + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes)
                && matches!(
                    bytes.get(name_start + tag_bytes.len()),
                    Some(b'>' | b' ' | b'\t' | b'\n' | b'\r')
                )
            {
                let close_gt = html[idx..].find('>')? + idx;
                depth -= 1;
                if depth == 0 {
                    return Some((idx, close_gt + 1));
                }
                pos = close_gt + 1;
                continue;
            }
        } else {
            let name_start = idx + 1;
            if name_start + tag_bytes.len() <= bytes.len()
                && bytes[name_start..name_start + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes)
                && matches!(
                    bytes.get(name_start + tag_bytes.len()),
                    Some(b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r')
                )
            {
                let open_gt = html[idx..].find('>')? + idx;
                let self_closing = html[idx..open_gt].trim_end().ends_with('/');
                if !self_closing {
                    depth += 1;
                    if depth > MAX_HTML_SCAN_DEPTH {
                        return None;
                    }
                }
                pos = open_gt + 1;
                continue;
            }
        }
        pos = idx + 1;
    }
    None
}

fn tag_has_class(open_tag: &str, expected: &str) -> bool {
    extract_html_attr(open_tag, "class")
        .is_some_and(|classes| classes.split_whitespace().any(|c| c == expected))
}

fn extract_html_attr(tag: &str, attr_name: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let name_bytes = attr_name.as_bytes();
    let mut i = 0usize;
    while i + name_bytes.len() < bytes.len() {
        let prev_ok = i == 0 || bytes[i - 1].is_ascii_whitespace();
        if prev_ok && bytes[i..i + name_bytes.len()].eq_ignore_ascii_case(name_bytes) {
            let mut j = i + name_bytes.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) == Some(&b'=') {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let quote = bytes.get(j).copied()?;
                if quote == b'"' || quote == b'\'' {
                    let start = j + 1;
                    let end = tag[start..].find(quote as char)? + start;
                    return Some(tag[start..end].to_owned());
                } else {
                    let start = j;
                    let end = tag[start..]
                        .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
                        .map(|r| start + r)
                        .unwrap_or(tag.len());
                    return Some(tag[start..end].to_owned());
                }
            }
        }
        i += 1;
    }
    None
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

/// Convert rendered ChatGPT Exporter HTML turn content into clean readable
/// Markdown/plain text, preserving code blocks, inline code, headings, links,
/// lists, and blockquotes.
fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len().min(65536));
    let mut pos = 0usize;
    let bytes = html.as_bytes();
    let mut in_pre = false;
    let mut active_link: Option<(String, usize)> = None;

    while pos < bytes.len() {
        if bytes[pos] == b'<' {
            let Some(gt_rel) = html[pos..].find('>') else {
                break;
            };
            let tag_raw = &html[pos + 1..pos + gt_rel];
            pos += gt_rel + 1;

            let trimmed = tag_raw.trim();
            if trimmed.starts_with('!') || trimmed.starts_with('?') {
                continue;
            }
            let is_closing = trimmed.starts_with('/');
            let body = if is_closing {
                trimmed[1..].trim_start()
            } else {
                trimmed
            };
            let name_end = body
                .find(|c: char| c.is_ascii_whitespace() || c == '/')
                .unwrap_or(body.len());
            let name = body[..name_end].to_ascii_lowercase();

            match (is_closing, name.as_str()) {
                (false, "pre") => {
                    in_pre = true;
                    ensure_blank_line(&mut out);
                    // Peek ahead for `<code class="language-...">`
                    let mut lang = String::new();
                    let ahead = html[pos..].trim_start();
                    if ahead.starts_with("<code") {
                        if let Some(code_gt) = ahead.find('>') {
                            let code_tag = &ahead[..=code_gt];
                            if let Some(cls) = extract_html_attr(code_tag, "class") {
                                for tok in cls.split_whitespace() {
                                    if let Some(l) = tok.strip_prefix("language-") {
                                        lang = l.to_owned();
                                        break;
                                    }
                                }
                            }
                            let skip_ws = html[pos..].len() - ahead.len();
                            pos += skip_ws + code_gt + 1;
                        }
                    }
                    out.push_str("```");
                    out.push_str(&lang);
                    out.push('\n');
                }
                (true, "pre") => {
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str("```\n\n");
                    in_pre = false;
                }
                (false, "code") if !in_pre => out.push('`'),
                (true, "code") if !in_pre => out.push('`'),
                (false, "h1" | "h2" | "h3" | "h4" | "h5" | "h6") => {
                    ensure_blank_line(&mut out);
                    let level = name.as_bytes()[1].saturating_sub(b'0') as usize;
                    for _ in 0..level {
                        out.push('#');
                    }
                    out.push(' ');
                }
                (
                    true,
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "blockquote" | "ul" | "ol"
                    | "table",
                ) => {
                    ensure_blank_line(&mut out);
                }
                (false, "br") => out.push('\n'),
                (false, "hr") => {
                    ensure_blank_line(&mut out);
                    out.push_str("---\n\n");
                }
                (false, "li") => {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str("- ");
                }
                (true, "li" | "tr") => {
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
                (false, "blockquote") => {
                    ensure_blank_line(&mut out);
                    out.push_str("> ");
                }
                (true, "td" | "th") => out.push_str(" | "),
                (false, "a") => {
                    let open_tag = format!("<{tag_raw}>");
                    if let Some(href) = extract_html_attr(&open_tag, "href") {
                        let href = decode_html_entities(href.trim());
                        if href.starts_with("http://") || href.starts_with("https://") {
                            active_link = Some((href, out.len()));
                        }
                    }
                }
                (true, "a") => {
                    if let Some((href, start_len)) = active_link.take() {
                        let label = out[start_len..].trim().to_owned();
                        if !label.is_empty() && label != href {
                            out.truncate(start_len);
                            out.push('[');
                            out.push_str(&label);
                            out.push_str("](");
                            out.push_str(&href);
                            out.push(')');
                        }
                    }
                }
                _ => {}
            }
        } else {
            let next_lt = html[pos..]
                .find('<')
                .map(|r| pos + r)
                .unwrap_or(bytes.len());
            let chunk = decode_html_entities(&html[pos..next_lt]);
            pos = next_lt;
            if in_pre {
                out.push_str(&chunk);
            } else {
                append_collapsed_text(&mut out, &chunk);
            }
        }
    }

    collapse_excess_blank_lines(&out)
}

fn ensure_blank_line(out: &mut String) {
    if out.is_empty() {
        return;
    }
    if out.ends_with("\n\n") {
        return;
    }
    if out.ends_with('\n') {
        out.push('\n');
    } else {
        out.push_str("\n\n");
    }
}

fn append_collapsed_text(out: &mut String, chunk: &str) {
    let mut prev_space = out.ends_with(|c: char| c.is_whitespace());
    for ch in chunk.chars() {
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
}

fn collapse_excess_blank_lines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut blanks = 0usize;
    for line in input.lines() {
        let trimmed_end = line.trim_end();
        if trimmed_end.is_empty() {
            blanks += 1;
            if blanks <= 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blanks = 0;
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(trimmed_end);
        }
    }
    out.trim().to_owned()
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';').filter(|&n| n > 0 && n <= 12) {
            let entity = &after[..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_markdown_with_frontmatter_thinking_attachments_and_images() {
        let md = "\
---
title: Architecture Notes
source: https://chatgpt.com/c/6a733380-b9c8-83e9-b40e-dd8c90645e50
create_time: 2026-08-05T12:58:43.767Z
model: gpt-5 (gpt-5-6-thinking)
update_time: 2026-08-05T13:01:01.050Z
---

# Architecture Notes

#### You:
<time datetime=\"2026-08-05T12:58:43.110Z\" title=\"8/5/2026\">09:58</time>

Check this design doc.

- 📎 spec.pdf

#### ChatGPT:
<time datetime=\"2026-08-05T12:58:43.564Z\" title=\"8/5/2026\">09:58</time>

<details>
<summary>Thought for 7 seconds</summary>

Checking the invariants carefully.

</details>

Here is the diagram:

![image](assets/diagram.png)

```markdown
#### You:
Not a real turn inside a code fence!
```
";
        let ExporterDocument::Parsed(record) = parse_markdown_document(md.as_bytes(), false) else {
            panic!("expected recognized ChatGPT Exporter Markdown");
        };
        assert_eq!(
            record.id.as_deref(),
            Some("6a733380-b9c8-83e9-b40e-dd8c90645e50")
        );
        assert_eq!(record.title.as_deref(), Some("Architecture Notes"));
        assert_eq!(
            record.model.as_ref().map(|m| m.id.as_str()),
            Some("gpt-5-6-thinking")
        );
        assert_eq!(record.turns.len(), 3);
        assert_eq!(record.turns[0].role, Role::User);
        assert_eq!(record.turns[0].kind, TurnKind::Operator);
        assert_eq!(record.turns[0].text, "Check this design doc.");
        assert!(record.turns[0].parts.iter().any(|p| matches!(
            p,
            ContentPart::FileReference { reference, .. } if reference.path.as_deref() == Some("spec.pdf")
        )));
        assert_eq!(record.turns[1].role, Role::Reasoning);
        assert_eq!(record.turns[1].kind, TurnKind::Reasoning);
        assert!(record.turns[1].text.contains("Checking the invariants"));
        assert_eq!(record.turns[2].role, Role::Assistant);
        assert!(record.turns[2]
            .text
            .contains("Not a real turn inside a code fence!"));
        assert!(record.turns[2].parts.iter().any(|p| matches!(
            p,
            ContentPart::MediaReference { reference, .. } if reference.path.as_deref() == Some("assets/diagram.png")
        )));
    }

    #[test]
    fn parses_prompt_headings_markdown_and_handles_missing_native_id() {
        let md = "\
---
title: Prompt Headings Sample
source: https://chat.openai.com/share/abc12345
model:  (bidi)
---

# Prompt Headings Sample

# First question

**You:**

What is 2 + 2?

**ChatGPT:**

4.

# Second question

**You:**

And 3 + 3?

**ChatGPT:**

6.
";
        let ExporterDocument::Parsed(record) = parse_markdown_document(md.as_bytes(), false) else {
            panic!("expected parsed prompt-headings markdown");
        };
        assert_eq!(record.id.as_deref(), Some("abc12345"));
        assert_eq!(record.model.as_ref().map(|m| m.id.as_str()), Some("bidi"));
        assert_eq!(record.turns.len(), 4);
        assert_eq!(record.turns[0].text, "What is 2 + 2?");
        assert_eq!(record.turns[1].text, "4.");
        assert_eq!(record.turns[2].text, "And 3 + 3?");
        assert_eq!(record.turns[3].text, "6.");

        // Missing source URL yields Parsed with id: None (never invented).
        let no_id = "# Untitled\n\n#### You:\n\nHi\n\n#### ChatGPT:\n\nHello\n";
        let ExporterDocument::Parsed(no_id_record) =
            parse_markdown_document(no_id.as_bytes(), true)
        else {
            panic!("expected parsed document with missing native id");
        };
        assert_eq!(no_id_record.id, None);
        assert_eq!(no_id_record.turns.len(), 2);
    }

    #[test]
    fn unrelated_markdown_is_not_matched_under_auto() {
        let doc = "# Design Brief\n\n## Intent\n\nJust regular documentation.\n";
        assert!(matches!(
            parse_markdown_document(doc.as_bytes(), false),
            ExporterDocument::NotMatched
        ));
    }

    #[test]
    fn parses_exporter_html_and_rejects_openai_chat_html() {
        let html = r#"<!DOCTYPE html>
<html lang="en">
<head><title>HTML Export Test</title></head>
<body>
<div class="conversation">
    <div class="conversation-header">
        <h1><a href="https://chatgpt.com/c/6b0ec19e-f768-83e9-a58d-7946a42299a6">HTML Export Test</a></h1>
        <div class="conversation-export"><p>Exported by <a href="https://github.com/pionxzh/chatgpt-exporter.git">ChatGPT Exporter</a></p></div>
        <details>
            <summary>Metadata</summary>
            <div class="metadata_container">
                <div class="metadata_item"><div>model</div><div>gpt-5 (gpt-5-6-thinking)</div></div>
                <div class="metadata_item"><div>create_time</div><div>2026-12-01T10:00:00.000Z</div></div>
            </div>
        </details>
    </div>
    <div class="conversation-item">
        <div class="author user"><img alt="You" /></div>
        <div class="conversation-content-wrapper">
            <div class="conversation-content">
                <p class="no-katex">Hello &amp; review this.</p>
                <ul class="attachments"><li>📎 notes.txt</li></ul>
            </div>
        </div>
        <time class="time" datetime="2026-12-01T10:00:01.000Z">10:00</time>
    </div>
    <div class="conversation-item">
        <div class="author assistant"><svg></svg></div>
        <div class="conversation-content-wrapper">
            <details class="thinking"><summary>Thought for 3 seconds</summary><p>Inspecting notes.</p></details>
            <div class="conversation-content">
                <p>See <a href="https://example.com">Example</a>:</p>
                <pre><code class="language-rust">fn main() { println!("&lt;ok&gt;"); }</code></pre>
                <img src="https://example.com/chart.png" alt="chart" />
            </div>
        </div>
        <time class="time" datetime="2026-12-01T10:00:05.000Z">10:00</time>
    </div>
</div>
</body>
</html>"#;
        let ExporterDocument::Parsed(record) = parse_html_document(html.as_bytes(), false) else {
            panic!("expected recognized ChatGPT Exporter HTML");
        };
        assert_eq!(
            record.id.as_deref(),
            Some("6b0ec19e-f768-83e9-a58d-7946a42299a6")
        );
        assert_eq!(record.title.as_deref(), Some("HTML Export Test"));
        assert_eq!(
            record.model.as_ref().map(|m| m.id.as_str()),
            Some("gpt-5-6-thinking")
        );
        assert_eq!(record.turns.len(), 3);
        assert_eq!(record.turns[0].text, "Hello & review this.");
        assert!(record.turns[0].parts.iter().any(|p| matches!(
            p,
            ContentPart::FileReference { reference, .. } if reference.path.as_deref() == Some("notes.txt")
        )));
        assert_eq!(record.turns[1].role, Role::Reasoning);
        assert!(record.turns[1].text.contains("Inspecting notes."));
        assert_eq!(record.turns[2].role, Role::Assistant);
        assert!(record.turns[2]
            .text
            .contains("[Example](https://example.com)"));
        assert!(record.turns[2]
            .text
            .contains("```rust\nfn main() { println!(\"<ok>\"); }\n```"));
        assert!(record.turns[2].parts.iter().any(|p| matches!(
            p,
            ContentPart::MediaReference { reference, .. } if reference.uri.as_deref() == Some("https://example.com/chart.png")
        )));

        // Official OpenAI chat.html does not match.
        let openai_chat_html =
            "<!DOCTYPE html><html><body><div id=\"root\"></div><script>var jsonData = [];</script></body></html>";
        assert!(matches!(
            parse_html_document(openai_chat_html.as_bytes(), false),
            ExporterDocument::NotMatched
        ));
    }
}
