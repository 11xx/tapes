use std::path::Path;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::claude_model;
use crate::backend::{timestamp, unreadable_between, Jsonl};
use crate::content::{
    bounded_shape, bounded_text, text_part, tool_coverage, tool_part, ArtifactReference,
    ContentAvailability, ContentCarrier, ContentCoverage, ContentPart,
};
use crate::event::{Bounded, EventKind, ReadLines, ToolEvent};
use crate::model::{Role, Turn, TurnKind};

pub(crate) fn parse_turns(value: &Value) -> Vec<Turn> {
    let model = claude_model(value);
    let mut turns = parse_turns_raw(value);
    for turn in &mut turns {
        turn.model = model.clone();
        if turn.kind == TurnKind::Operator {
            turn.origin = if value["isMeta"].as_bool() == Some(true) {
                Some(crate::model::OperatorOrigin::Harness)
            } else if value["promptSource"] == "typed" {
                Some(crate::model::OperatorOrigin::Person)
            } else {
                None
            };
        }
    }
    turns
}

/// Whether an assistant message that yields no model observation leaves the
/// model selected around it unknown. It does not when it is Claude's
/// `<synthetic>` message, which no request answered, or a request blob,
/// which restates a message another record holds.
pub(super) fn interrupts_selection(value: &Value) -> bool {
    value["message"]["role"] == "assistant"
        && value["message"]["model"] != "<synthetic>"
        && !request_blob(value)
}

/// A message of an API request Claude sent, written in a run of
/// `api-request-blob` records just ahead of the `api-request` record that
/// names them by hash. Its `role` and `content` restate the system prompt and
/// conversation records written elsewhere, under no timestamp or uuid, so it
/// is no turn and states nothing of when anything happened.
pub(super) fn request_blob(value: &Value) -> bool {
    value["type"] == "api-request-blob"
}

pub(super) fn claude_selections(
    read: &Jsonl,
) -> (
    Option<crate::model::ModelObservationStatus>,
    Vec<crate::model::ModelSelectionSpan>,
) {
    let mut selections = crate::model_observation::Selections::default();
    let mut last_end = 0;
    for (value, span) in read.values.iter().zip(&read.spans) {
        if unreadable_between(&read.gaps, last_end, span.start)
            .next()
            .is_some()
        {
            selections.interrupt();
        }
        last_end = span.end;
        if let Some(model) = claude_model(value) {
            selections.observe(
                model,
                timestamp(&value["timestamp"]),
                value["uuid"].as_str(),
            );
        } else if interrupts_selection(value) {
            selections.interrupt();
        }
    }
    if read.skipped > 0 {
        selections.interrupt();
    }
    selections.finish(!read.truncated)
}

fn parse_turns_raw(value: &Value) -> Vec<Turn> {
    if request_blob(value) {
        return Vec::new();
    }
    if value["type"] == "system" && value["subtype"] == "compact_boundary" {
        let metadata = &value["compactMetadata"];
        let messages = &metadata["preservedMessages"];
        let segment = &metadata["preservedSegment"];
        let string = |value: &Value| value.as_str().map(str::to_owned);
        return vec![Turn {
            origin: None,
            text_truncated: None,
            text_chars: None,
            context_event: Some(crate::model::ContextEvent::Compaction(
                crate::model::Compaction {
                    trigger: string(&metadata["trigger"]),
                    pre_tokens: metadata["preTokens"].as_u64(),
                    post_tokens: metadata["postTokens"].as_u64(),
                    duration_ms: metadata["durationMs"].as_u64(),
                    cumulative_dropped_tokens: metadata["cumulativeDroppedTokens"].as_u64(),
                    preserved_messages_anchor: string(&messages["anchorUuid"]),
                    preserved_segment_anchor: string(&segment["anchorUuid"]),
                    preserved_segment_head: string(&segment["headUuid"]),
                    preserved_segment_tail: string(&segment["tailUuid"]),
                    omitted_preserved_uuids: messages["uuids"].as_array().map(Vec::len),
                    omitted_all_preserved_uuids: messages["allUuids"].as_array().map(Vec::len),
                },
            )),
            model: None,
            role: Role::System,
            kind: TurnKind::Notice,
            text:
                "Model context compacted; retained source history is independent of this boundary."
                    .to_owned(),
            ts: timestamp(&value["timestamp"]),
            ordinal: 0,
            native_id: value["uuid"].as_str().map(str::to_owned),
            request_turn_id: None,
            metadata: None,
            record_ref: None,
            channel: None,
            recipient: None,
            parts: Vec::new(),
            coverage: None,
            tool: None,
        }];
    }
    if value["type"] == "attachment" {
        return claude_attachment(value).into_iter().collect();
    }
    let Some(message) = value.get("message") else {
        return Vec::new();
    };
    let Some(message_role) = message["role"].as_str() else {
        return Vec::new();
    };
    let role = match message_role {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "system" => Role::System,
        "developer" => Role::Developer,
        _ => return Vec::new(),
    };
    let ts = timestamp(&value["timestamp"]);
    let native_id = value["uuid"].as_str().map(str::to_owned);
    let content = &message["content"];
    let user_kind = claude_user_kind(value, envelope_text(content));
    if let Some(text) = content.as_str() {
        return turn(
            role,
            user_kind,
            text.to_owned(),
            ts,
            native_id,
            None,
            TurnContent {
                parts: vec![text_part(text, "message.content", "text")],
                coverage: ContentCoverage {
                    carrier: ContentCarrier::DirectPart,
                    availability: ContentAvailability::RetainedBody,
                    retained_parts: 1,
                    omitted_parts: 0,
                    omitted_reason: None,
                },
            },
        )
        .into_iter()
        .collect();
    }

    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| {
            let native_kind = block["type"].as_str()?;
            let (role, text, tool, parts, coverage) = match native_kind {
                "text" => (
                    role.clone(),
                    block["text"].as_str()?.to_owned(),
                    None,
                    vec![text_part(
                        block["text"].as_str()?,
                        "message.content",
                        native_kind,
                    )],
                    ContentCoverage {
                        carrier: ContentCarrier::DirectPart,
                        availability: ContentAvailability::RetainedBody,
                        retained_parts: 1,
                        omitted_parts: 0,
                        omitted_reason: None,
                    },
                ),
                "thinking" => (
                    Role::Reasoning,
                    block["thinking"].as_str()?.to_owned(),
                    None,
                    vec![text_part(
                        block["thinking"].as_str()?,
                        "message.content",
                        native_kind,
                    )],
                    ContentCoverage {
                        carrier: ContentCarrier::DirectPart,
                        availability: ContentAvailability::RetainedBody,
                        retained_parts: 1,
                        omitted_parts: 0,
                        omitted_reason: None,
                    },
                ),
                subtype @ ("tool_use" | "tool_result") => {
                    let persisted = (subtype == "tool_result")
                        .then(|| persisted_tool_output(block))
                        .flatten();
                    let (text, parts, coverage) = if let Some(persisted) = persisted {
                        (
                            persisted.preview.to_owned(),
                            vec![
                                text_part(persisted.preview, "message.content.content", subtype),
                                ContentPart::FileReference {
                                    reference: persisted.reference,
                                    source_field: "message.content.content".to_owned(),
                                    native_kind: "persisted-output".to_owned(),
                                    record_ref: None,
                                },
                            ],
                            ContentCoverage {
                                carrier: ContentCarrier::RecordedReference,
                                availability: ContentAvailability::ReferenceOnly,
                                retained_parts: 2,
                                omitted_parts: 0,
                                omitted_reason: None,
                            },
                        )
                    } else {
                        (
                            block.to_string(),
                            vec![tool_part(block, "message.content", subtype)],
                            tool_coverage(),
                        )
                    };
                    (
                        Role::Tool,
                        text,
                        Some(claude_tool_event(
                            block,
                            subtype,
                            value.get("toolUseResult").filter(|_| {
                                message["content"]
                                    .as_array()
                                    .is_some_and(|parts| parts.len() == 1)
                            }),
                        )),
                        parts,
                        coverage,
                    )
                }
                _ => (
                    role.clone(),
                    String::new(),
                    None,
                    vec![ContentPart::Unknown {
                        native_kind: native_kind.to_owned(),
                        descriptor: bounded_shape(block),
                        source_field: "message.content".to_owned(),
                        record_ref: None,
                    }],
                    ContentCoverage {
                        carrier: ContentCarrier::DirectPart,
                        availability: ContentAvailability::Unknown,
                        retained_parts: 1,
                        omitted_parts: 0,
                        omitted_reason: None,
                    },
                ),
            };
            turn(
                role,
                user_kind,
                text,
                ts,
                native_id.clone(),
                tool,
                TurnContent { parts, coverage },
            )
        })
        .collect()
}

fn turn(
    role: Role,
    user_kind: TurnKind,
    text: String,
    ts: Option<chrono::DateTime<chrono::Utc>>,
    native_id: Option<String>,
    tool: Option<ToolEvent>,
    content: TurnContent,
) -> Option<Turn> {
    ((!text.is_empty()) || !content.parts.is_empty()).then_some(Turn {
        origin: None,
        text_truncated: None,
        text_chars: None,
        context_event: None,
        model: None,
        kind: role.kind().unwrap_or(user_kind),
        role,
        text,
        ts,
        ordinal: 0,
        native_id,
        request_turn_id: None,
        metadata: None,
        record_ref: None,
        channel: None,
        recipient: None,
        parts: content.parts,
        coverage: Some(content.coverage),
        tool,
    })
}

fn claude_attachment(value: &Value) -> Option<Turn> {
    let attachment = &value["attachment"];
    let kind = attachment["type"].as_str()?;
    if matches!(kind, "instructions" | "environment" | "prompt_snapshot") {
        return attached_context(value, kind);
    }
    if !matches!(kind, "file" | "compact_file_reference") {
        return None;
    }
    let file = &attachment["content"]["file"];
    let path = attachment["displayPath"]
        .as_str()
        .or_else(|| {
            (kind == "file")
                .then(|| file["filePath"].as_str())
                .flatten()
        })
        .or_else(|| attachment["filename"].as_str());
    let path = path.map(|path| bounded_text(path, crate::content::MAX_DESCRIPTOR_CHARS));
    let mut reference = ArtifactReference {
        kind: format!("attachment/{kind}"),
        descriptor_truncated: path.as_ref().is_some_and(|path| path.truncated),
        path: path.map(|path| path.text),
        body_availability: Some(ContentAvailability::ReferenceOnly),
        ..ArtifactReference::default()
    };
    if kind == "file" && attachment["content"]["type"] == "text" {
        if let Some((body, lines, total)) = attached_file_body(file) {
            let body = bounded_text(body, crate::content::MAX_ARTIFACT_BODY_CHARS);
            reference.body_availability = Some(
                if body.truncated || file["truncatedByTokenCap"].as_bool() == Some(true) {
                    ContentAvailability::ReadBound
                } else {
                    ContentAvailability::RetainedBody
                },
            );
            reference.body = Some(body);
            reference.body_lines = lines;
            reference.total_lines = total;
        }
    }
    let availability = reference.body_availability?;
    let text = reference
        .body
        .as_ref()
        .map_or_else(String::new, |body| body.text.clone());
    let body_present = reference.body.is_some();
    let part = ContentPart::FileReference {
        reference,
        source_field: "attachment".to_owned(),
        native_kind: format!("attachment/{kind}"),
        record_ref: None,
    };
    let mut parts = vec![part];
    if body_present {
        parts.push(text_part(&text, "attachment.content.file.content", "text"));
    }
    let retained_parts = parts.len();
    turn(
        Role::System,
        TurnKind::Ambient,
        text,
        timestamp(&value["timestamp"]),
        value["uuid"].as_str().map(str::to_owned),
        None,
        TurnContent {
            parts,
            coverage: ContentCoverage {
                carrier: ContentCarrier::AssociatedArtifact,
                availability,
                retained_parts,
                omitted_parts: 0,
                omitted_reason: (availability == ContentAvailability::ReadBound).then(|| {
                    "attachment body exceeds a recorded or retained field bound".to_owned()
                }),
            },
        },
    )
}

fn attached_context(value: &Value, kind: &str) -> Option<Turn> {
    let attachment = &value["attachment"];
    let native_kind = format!("attachment/{kind}");
    let mut parts = Vec::new();
    let mut omitted_parts = 0;
    let mut cut = false;
    let mut unsupported = false;
    match kind {
        "instructions" => {
            if let Some(files) = attachment["files"].as_array() {
                omitted_parts = files
                    .len()
                    .saturating_sub(crate::content::MAX_ARTIFACT_REFERENCES);
                cut |= omitted_parts > 0;
                for (index, file) in files
                    .iter()
                    .take(crate::content::MAX_ARTIFACT_REFERENCES)
                    .enumerate()
                {
                    let Some(path) = file["path"].as_str() else {
                        omitted_parts += 1;
                        unsupported = true;
                        continue;
                    };
                    let path = bounded_text(path, crate::content::MAX_DESCRIPTOR_CHARS);
                    cut |= path.truncated;
                    let body = file["content"]
                        .as_str()
                        .map(|body| bounded_text(body, crate::content::MAX_ARTIFACT_BODY_CHARS));
                    let availability = match &body {
                        Some(body) if body.truncated => ContentAvailability::ReadBound,
                        Some(_) => ContentAvailability::RetainedBody,
                        None => ContentAvailability::ReferenceOnly,
                    };
                    cut |= body.as_ref().is_some_and(|body| body.truncated);
                    let text = body.as_ref().map(|body| body.text.clone());
                    let source_field = format!("attachment.files[{index}]");
                    parts.push(ContentPart::FileReference {
                        reference: ArtifactReference {
                            kind: native_kind.clone(),
                            path: Some(path.text),
                            descriptor_truncated: path.truncated,
                            body,
                            body_availability: Some(availability),
                            ..ArtifactReference::default()
                        },
                        source_field: source_field.clone(),
                        native_kind: native_kind.clone(),
                        record_ref: None,
                    });
                    if let Some(text) = text {
                        parts.push(text_part(
                            text,
                            &format!("{source_field}.content"),
                            &native_kind,
                        ));
                    }
                    unsupported |= file.get("content").is_some_and(|body| !body.is_string());
                    unsupported |= file.as_object().is_some_and(|file| {
                        file.keys()
                            .any(|key| !matches!(key.as_str(), "path" | "content" | "type"))
                    });
                }
            } else {
                unsupported = true;
            }
        }
        "environment" => {
            for field in ["snapshot", "changes"] {
                let Some(environment) = attachment.get(field) else {
                    continue;
                };
                let projected = environment_projection(
                    environment,
                    field,
                    &mut unsupported,
                    &mut omitted_parts,
                );
                if let Some(projected) = projected {
                    let body = bounded_json_body(&projected);
                    cut |= body.truncated;
                    parts.push(text_part(
                        body.text,
                        &format!("attachment.{field}"),
                        &native_kind,
                    ));
                }
            }
            unsupported |= parts.is_empty();
            cut |= omitted_parts > 0;
        }
        "prompt_snapshot" => {
            let mut descriptor = serde_json::Map::new();
            if let Some(prompt) = attachment["systemPrompt"].as_array() {
                if prompt.iter().all(Value::is_string) {
                    let chars: usize = prompt
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|text| text.chars().count())
                        .sum();
                    descriptor.insert("system_prompt_chars".to_owned(), Value::from(chars));
                } else {
                    unsupported = true;
                }
            } else if attachment.get("systemPrompt").is_some() {
                unsupported = true;
            }
            if let Some(tools) = attachment["tools"].as_array() {
                descriptor.insert("tool_count".to_owned(), Value::from(tools.len()));
            } else if attachment.get("tools").is_some() {
                unsupported = true;
            }
            if let Some(system_turns) = attachment["systemTurns"].as_bool() {
                descriptor.insert("system_turns".to_owned(), Value::from(system_turns));
            } else if attachment.get("systemTurns").is_some() {
                unsupported = true;
            }
            parts.push(ContentPart::StructuredArtifact {
                descriptor: bounded_text(
                    &Value::Object(descriptor).to_string(),
                    crate::content::MAX_DESCRIPTOR_CHARS,
                ),
                source_field: "attachment".to_owned(),
                native_kind: native_kind.clone(),
                reference: Some(ArtifactReference {
                    kind: native_kind,
                    body_availability: Some(ContentAvailability::ReferenceOnly),
                    ..ArtifactReference::default()
                }),
                record_ref: None,
            });
        }
        _ => return None,
    }
    if parts.is_empty() {
        parts.push(ContentPart::Unknown {
            native_kind: format!("attachment/{kind}"),
            descriptor: bounded_text(
                "missing or unsupported attachment fields",
                crate::content::MAX_DESCRIPTOR_CHARS,
            ),
            source_field: "attachment".to_owned(),
            record_ref: None,
        });
    }
    let availability = if cut {
        ContentAvailability::ReadBound
    } else if unsupported {
        ContentAvailability::UnsupportedRepresentation
    } else if kind == "prompt_snapshot" || !parts.iter().any(|part| part.text().is_some()) {
        ContentAvailability::ReferenceOnly
    } else {
        ContentAvailability::RetainedBody
    };
    let retained_parts = parts.len();
    turn(
        Role::System,
        TurnKind::Ambient,
        crate::content::project_text(&parts),
        timestamp(&value["timestamp"]),
        value["uuid"].as_str().map(str::to_owned),
        None,
        TurnContent {
            parts,
            coverage: ContentCoverage {
                carrier: if kind == "environment" {
                    ContentCarrier::DirectPart
                } else {
                    ContentCarrier::AssociatedArtifact
                },
                availability,
                retained_parts,
                omitted_parts,
                omitted_reason: if cut {
                    Some(
                        "attachment content exceeds a retained field or collection bound"
                            .to_owned(),
                    )
                } else if unsupported {
                    Some("attachment field is missing or has an unsupported shape".to_owned())
                } else {
                    None
                },
            },
        },
    )
}

fn environment_projection(
    value: &Value,
    field: &str,
    unsupported: &mut bool,
    omitted: &mut usize,
) -> Option<Value> {
    const SNAPSHOT_FIELDS: &[&str] = &[
        "additionalWorkingDirectories",
        "isGitRepo",
        "isWorktree",
        "osVersion",
        "platform",
        "scratchpadDirectory",
        "shell",
        "workingDirectory",
    ];
    const CHANGE_FIELDS: &[&str] = &["field", "from", "added", "removed"];
    let project = |value: &Value, fields: &[&str], unsupported: &mut bool| {
        let object = value.as_object()?;
        let mut result = serde_json::Map::new();
        for (key, value) in object {
            if !fields.contains(&key.as_str()) {
                *unsupported = true;
                continue;
            }
            let valid = match key.as_str() {
                "isGitRepo" | "isWorktree" => value.is_boolean(),
                "additionalWorkingDirectories" | "added" | "removed" => value
                    .as_array()
                    .is_some_and(|items| items.iter().all(Value::is_string)),
                _ => value.is_string(),
            };
            if valid {
                result.insert(key.clone(), value.clone());
            } else {
                *unsupported = true;
            }
        }
        Some(Value::Object(result))
    };
    if field == "snapshot" {
        let result = project(value, SNAPSHOT_FIELDS, unsupported);
        *unsupported |= result.is_none();
        result
    } else if let Some(changes) = value.as_array() {
        *omitted += changes
            .len()
            .saturating_sub(crate::content::MAX_CONTENT_PARTS);
        let mut result = Vec::new();
        for change in changes.iter().take(crate::content::MAX_CONTENT_PARTS) {
            if !change["field"]
                .as_str()
                .is_some_and(|field| SNAPSHOT_FIELDS.contains(&field))
            {
                *unsupported = true;
                continue;
            }
            if let Some(change) = project(change, CHANGE_FIELDS, unsupported) {
                result.push(change);
            } else {
                *unsupported = true;
            }
        }
        Some(Value::Array(result))
    } else {
        *unsupported = true;
        None
    }
}

fn bounded_json_body(value: &Value) -> crate::model::BoundedText {
    // Serialization stops at the byte ceiling; the retained prefix ends on a UTF-8 boundary.
    struct Writer {
        bytes: Vec<u8>,
        cut: bool,
    }
    impl std::io::Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let remaining = crate::content::MAX_ARTIFACT_BODY_CHARS * 4 - self.bytes.len();
            self.bytes
                .extend_from_slice(&bytes[..bytes.len().min(remaining)]);
            if bytes.len() > remaining {
                self.cut = true;
                return Err(std::io::Error::other("attachment field bound"));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = Writer {
        bytes: Vec::new(),
        cut: false,
    };
    let _ = serde_json::to_writer(&mut writer, value);
    while std::str::from_utf8(&writer.bytes).is_err() {
        writer.bytes.pop();
    }
    let mut body = bounded_text(
        std::str::from_utf8(&writer.bytes).unwrap(),
        crate::content::MAX_ARTIFACT_BODY_CHARS,
    );
    body.truncated |= writer.cut;
    body
}

fn attached_file_body(file: &Value) -> Option<(&str, Option<ReadLines>, Option<u64>)> {
    let body = file["content"].as_str()?;
    file["filePath"].as_str()?;
    let start = file["startLine"].as_u64()?;
    let count = file["numLines"].as_u64()?;
    let total = match file.get("totalLines") {
        Some(value) => Some(value.as_u64()?),
        None => None,
    };
    let end = start.checked_sub(1)?.checked_add(count)?;
    if total.is_some_and(|total| end > total) {
        return None;
    }
    Some((body, (count > 0).then_some(ReadLines { start, end }), total))
}

struct TurnContent {
    parts: Vec<ContentPart>,
    coverage: ContentCoverage,
}

/// Claude writes what a user record is beside its content. `origin.kind` and
/// `promptSource` name the sender; `isMeta` marks text the harness attached
/// itself; and a record carrying none of the three holds a local command when
/// its content is one of the harness's own envelopes and nothing else. A
/// record the sender fields do vouch for keeps its sender whatever its text
/// resembles, so a person who types a command envelope is still an operator.
/// The text a user record's envelope can be read from: its string content, or
/// the one text block a single-block array holds.
pub(super) fn envelope_text(content: &Value) -> Option<&str> {
    if let Some(text) = content.as_str() {
        return Some(text);
    }
    match content.as_array()?.as_slice() {
        [block] if block["type"] == "text" => block["text"].as_str(),
        _ => None,
    }
}

pub(crate) fn claude_user_kind(value: &Value, content: Option<&str>) -> TurnKind {
    let origin = value["origin"]["kind"].as_str();
    let prompt_source = value["promptSource"].as_str();
    let is_meta = value["isMeta"].as_bool() == Some(true);
    match (origin, prompt_source) {
        (Some("human"), _) | (_, Some("typed" | "sdk")) => return TurnKind::Operator,
        (Some("task-notification" | "auto-continuation"), _) | (_, Some("system")) => {
            return TurnKind::Notice
        }
        _ => {}
    }
    if is_meta {
        let carries_caveat = content.is_some_and(|text| text.contains("<local-command-caveat>"));
        return if carries_caveat {
            TurnKind::Control
        } else {
            TurnKind::Ambient
        };
    }
    if origin.is_some() || prompt_source.is_some() {
        return TurnKind::Unknown;
    }
    if value.get("interruptedMessageId").is_some() {
        return TurnKind::Notice;
    }
    if value["isCompactSummary"].as_bool() == Some(true) {
        return TurnKind::Ambient;
    }
    if opens_sidechain(value) {
        return TurnKind::Operator;
    }
    match content {
        Some(text)
            if is_command_envelope(text)
                || is_element(text, "local-command-stdout")
                || is_bash_envelope(text) =>
        {
            TurnKind::Control
        }
        Some(text) if INTERRUPTION_MARKERS.contains(&text.trim()) => TurnKind::Notice,
        _ => TurnKind::Unknown,
    }
}

/// The first record of a subagent's transcript: the brief the caller that
/// launched it wrote. Claude marks the transcript a sidechain, names the
/// agent, and gives the record no parent.
fn opens_sidechain(value: &Value) -> bool {
    value["isSidechain"].as_bool() == Some(true)
        && value["agentId"].is_string()
        && value["parentUuid"].is_null()
}

/// The text Claude writes as a user record when the operator interrupts a
/// response, with or without naming the interrupted message.
const INTERRUPTION_MARKERS: [&str; 2] = [
    "[Request interrupted by user]",
    "[Request interrupted by user for tool use]",
];

/// The envelope Claude records a `!` shell command as: its `<bash-input>`
/// alone, or the `<bash-stdout>` and `<bash-stderr>` of its output.
fn is_bash_envelope(text: &str) -> bool {
    let text = text.trim();
    if is_element(text, "bash-input") {
        return true;
    }
    let Some(rest) = text.strip_prefix("<bash-stdout>") else {
        return false;
    };
    let Some(end) = rest.find("</bash-stdout>") else {
        return false;
    };
    let rest = rest[end + "</bash-stdout>".len()..].trim_start();
    rest.is_empty() || is_element(rest, "bash-stderr")
}

/// The envelope Claude records a slash command as: a `<command-name>` element
/// and the elements that accompany it, separated by whitespace and holding
/// nothing else.
fn is_command_envelope(text: &str) -> bool {
    let mut rest = text.trim();
    if !rest.starts_with("<command-name>") {
        return false;
    }
    while !rest.is_empty() {
        let Some(tag) = COMMAND_ELEMENTS
            .iter()
            .find(|tag| rest.starts_with(&format!("<{tag}>")))
        else {
            return false;
        };
        let Some(end) = rest.find(&format!("</{tag}>")) else {
            return false;
        };
        rest = rest[end + tag.len() + 3..].trim_start();
    }
    true
}

const COMMAND_ELEMENTS: [&str; 4] = [
    "command-name",
    "command-message",
    "command-args",
    "command-contents",
];

/// Whether the text is one element of the named tag and nothing besides.
fn is_element(text: &str, tag: &str) -> bool {
    let text = text.trim();
    text.starts_with(&format!("<{tag}>"))
        && text.ends_with(&format!("</{tag}>"))
        && !text[tag.len() + 2..].contains(&format!("<{tag}>"))
}

fn claude_read_content(
    output: &Value,
    structured: Option<&Value>,
) -> Option<(String, Option<ReadLines>)> {
    if let Some(result) = structured {
        if result["type"] != "text" {
            return None;
        }
        let file = &result["file"];
        if file["truncatedByTokenCap"].as_bool() == Some(true) {
            return None;
        }
        let content = file["content"].as_str()?;
        let start = file["startLine"].as_u64()?;
        let count = file["numLines"].as_u64()?;
        let total = file["totalLines"].as_u64()?;
        let end = start.checked_sub(1)?.checked_add(count)?;
        if end > total {
            return None;
        }
        let lines = (count > 0).then_some(ReadLines { start, end });
        return Some((content.to_owned(), lines));
    }
    let text = crate::event::returned_text(output)?;
    if text.is_empty() {
        return None;
    }
    let mut content = String::new();
    let mut previous: Option<u64> = None;
    let mut start = None;
    for line in text.split_inclusive('\n') {
        let (prefix, body) = line.split_once('\t')?;
        if prefix.is_empty() || !prefix.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let number = prefix.parse::<u64>().ok()?;
        if prefix != number.to_string()
            || number == 0
            || previous.is_some_and(|previous| previous.checked_add(1) != Some(number))
        {
            return None;
        }
        start.get_or_insert(number);
        previous = Some(number);
        content.push_str(body);
    }
    Some((
        content,
        Some(ReadLines {
            start: start?,
            end: previous?,
        }),
    ))
}

struct PersistedOutput<'a> {
    session: &'a str,
    preview: &'a str,
    reference: ArtifactReference,
}

fn persisted_tool_output(block: &Value) -> Option<PersistedOutput<'_>> {
    let text = block["content"].as_str()?.trim_end_matches(['\r', '\n']);
    let inner = text
        .strip_prefix("<persisted-output>\n")?
        .strip_suffix("\n</persisted-output>")?;
    if inner.contains("<persisted-output>") || inner.contains("</persisted-output>") {
        return None;
    }
    let (header, preview) = inner.split_once("\n\n")?;
    let (size, path) = header
        .strip_prefix("Output too large (")?
        .split_once("). Full output saved to: ")?;
    if !persisted_size(size) {
        return None;
    }
    let (preview_header, preview) = preview.split_once('\n')?;
    let preview_size = preview_header
        .strip_prefix("Preview (first ")?
        .strip_suffix("):")?;
    if !persisted_size(preview_size) {
        return None;
    }
    let path = Path::new(path);
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    if !name.ends_with(".txt") || name.len() <= 4 || name.chars().any(char::is_control) {
        return None;
    }
    let results = path.parent()?;
    if results.file_name()?.to_str()? != "tool-results" {
        return None;
    }
    let session = results.parent()?.file_name()?.to_str()?;
    if session.len() != 36
        || !session.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    {
        return None;
    }
    let path = bounded_text(
        &format!("tool-results/{name}"),
        crate::content::MAX_DESCRIPTOR_CHARS,
    );
    let call_id = block["tool_use_id"]
        .as_str()
        .map(|id| bounded_text(id, crate::content::MAX_DESCRIPTOR_CHARS));
    Some(PersistedOutput {
        session,
        preview,
        reference: ArtifactReference {
            kind: "claude-persisted-tool-output".to_owned(),
            descriptor_truncated: path.truncated || call_id.as_ref().is_some_and(|id| id.truncated),
            path: Some(path.text),
            recorded_size: Some(size.to_owned()),
            tool_call_id: call_id.map(|id| id.text),
            body_availability: Some(ContentAvailability::ReferenceOnly),
            ..ArtifactReference::default()
        },
    })
}

pub(crate) fn persisted_mapping_matches(value: &Value, session: &str) -> bool {
    value["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .filter_map(persisted_tool_output)
        .all(|output| output.session == session)
}

fn persisted_size(size: &str) -> bool {
    size.len() <= 32
        && size.ends_with('B')
        && !size.chars().any(char::is_whitespace)
        && size.starts_with(|character: char| character.is_ascii_digit())
        && size.parse::<crate::byte_size::ByteSize>().is_ok()
}

fn claude_tool_event(block: &Value, subtype: &str, structured: Option<&Value>) -> ToolEvent {
    let call = subtype == "tool_use";
    let argument_value = block.get("input").cloned().unwrap_or(Value::Null);
    let persisted = (!call).then(|| persisted_tool_output(block)).flatten();
    ToolEvent {
        kind: if call {
            EventKind::ToolCall
        } else {
            EventKind::ToolResult
        },
        subtype: subtype.to_owned(),
        name: call
            .then(|| block["name"].as_str())
            .flatten()
            .map(str::to_owned),
        call_id: if call {
            block["id"].as_str()
        } else {
            block["tool_use_id"].as_str()
        }
        .map(str::to_owned),
        status: (!call && block["is_error"].as_bool() == Some(true)).then(|| "error".to_owned()),
        arguments: call
            .then(|| Bounded::retaining_value(&block["input"]))
            .flatten(),
        output: (!call)
            .then(|| {
                persisted.as_ref().map_or_else(
                    || Bounded::from_value(&block["content"]),
                    |output| Some(Bounded::from_text(output.preview)),
                )
            })
            .flatten(),
        read: call
            .then(|| crate::event::direct_read(block["name"].as_str(), &block["input"]))
            .flatten(),
        returned_read: (!call).then(|| {
            let mut returned = crate::event::returned_read(
                &block["content"],
                block["is_error"].as_bool().map(|error| !error),
            );
            if returned.succeeded != Some(false) {
                if let Some((content, lines)) = claude_read_content(&block["content"], structured) {
                    returned.content_sha256 =
                        Some(format!("sha256:{:x}", Sha256::digest(content.as_bytes())));
                    returned.content_lines = lines;
                }
            }
            returned
        }),
        commit_scan: (!call)
            .then(|| {
                crate::commit_observations::scan_result(
                    &block["content"],
                    crate::commit_observations::Outcome::from_error_flag(
                        block["is_error"].as_bool(),
                    ),
                )
                .map(|scan| {
                    scan.with_operation(
                        structured.and_then(crate::commit_observations::GitOperation::of_claude),
                    )
                })
            })
            .flatten(),
        edit_scan: (!call).then(|| {
            crate::edit_observations::EditScan::claude(structured, block["is_error"].as_bool())
        }),
        completed_ts: None,
        invocations: if call {
            crate::event::invocations_from_tool(
                block["name"].as_str(),
                &argument_value,
                "tool.input",
            )
        } else {
            Vec::new()
        },
        artifact_references: if call {
            crate::event::artifact_references(&argument_value)
        } else if let Some(persisted) = persisted {
            vec![persisted.reference]
        } else {
            crate::event::artifact_references(&block["content"])
        },
        artifact_consumptions: Vec::new(),
        exit: None,
        self_contained: false,
    }
}

#[cfg(test)]
mod read_content_tests {
    use super::{claude_attachment, claude_read_content, claude_tool_event, persisted_tool_output};
    use crate::content::{ContentAvailability, ContentPart};
    use crate::event::ReadLines;
    use serde_json::json;
    use serde_json::Value;

    #[test]
    fn numbered_content_preserves_bytes_and_requires_every_line() {
        for (output, expected) in [
            ("10\tfirst\n11\tsecond\n", Some("first\nsecond\n")),
            ("1\tfirst\r\n2\tlast", Some("first\r\nlast")),
            ("1\t\n2\t\tindented", Some("\n\tindented")),
            ("1\tfirst\ntruncated", None),
            ("1\tfirst\n3\tthird", None),
            ("1\tfirst\n2→second", None),
            ("plain text", None),
            ("", None),
            ("0\tfirst", None),
            ("01\tfirst", None),
        ] {
            assert_eq!(
                claude_read_content(&json!(output), None)
                    .as_ref()
                    .map(|(content, _)| content.as_str()),
                expected
            );
        }
    }

    #[test]
    fn failed_reads_have_no_content_digest_and_ranges_follow_returned_lines() {
        let block = json!({"content":"10\tfirst\n11\tsecond", "is_error":false});
        let returned = claude_tool_event(&block, "tool_result", None)
            .returned_read
            .unwrap();
        assert!(returned.content_sha256.is_some());
        let lines = returned.content_lines.unwrap();
        assert_eq!((lines.start, lines.end), (10, 11));
        let failed = json!({"content":"1\ttext", "is_error":true});
        let returned = claude_tool_event(&failed, "tool_result", None)
            .returned_read
            .unwrap();
        assert!(returned.content_sha256.is_none());
        assert!(returned.content_lines.is_none());
    }

    #[test]
    fn structured_text_is_authoritative_and_other_shapes_are_unknown() {
        let result = json!({"type":"text", "file": {
            "content":"original\n", "startLine":10,"numLines":1,"totalLines":20
        }});
        assert_eq!(
            claude_read_content(&json!("decorated"), Some(&result))
                .as_ref()
                .map(|(content, _)| content.as_str()),
            Some("original\n")
        );
        for result in [
            json!({"type":"image","file":{"content":"text"}}),
            json!({"type":"text","file":{"content":"text"}}),
            json!({"type":"text","file":{"content":"text","startLine":2,"numLines":2,"totalLines":2}}),
            json!({"type":"text","file":{"content":"text","startLine":1,"numLines":1,"totalLines":1,"truncatedByTokenCap":true}}),
        ] {
            assert_eq!(claude_read_content(&json!("1\ttext"), Some(&result)), None);
        }
    }

    #[test]
    fn attached_context_bounds_bodies_collections_and_unverified_fields() {
        let record = |attachment: Value| json!({"type":"attachment","attachment":attachment});
        let files: Vec<Value> = (0..65).map(|_| json!({"path":"AGENTS.md","content":"界".repeat(crate::content::MAX_ARTIFACT_BODY_CHARS + 1)})).collect();
        let instructions =
            claude_attachment(&record(json!({"type":"instructions","files":files}))).unwrap();
        assert_eq!(instructions.parts.len(), 128);
        let coverage = instructions.coverage.unwrap();
        assert_eq!(coverage.omitted_parts, 1);
        assert_eq!(coverage.availability, ContentAvailability::ReadBound);
        assert!(coverage.omitted_reason.is_some());
        for part in &instructions.parts {
            if let ContentPart::FileReference { reference, .. } = part {
                let body = reference.body.as_ref().unwrap();
                assert!(body.truncated);
                assert_eq!(body.chars, crate::content::MAX_ARTIFACT_BODY_CHARS + 1);
                assert_eq!(
                    reference.body_availability,
                    Some(ContentAvailability::ReadBound)
                );
            }
        }
        let environment = claude_attachment(&record(json!({"type":"environment","snapshot":{
            "workingDirectory":"界".repeat(crate::content::MAX_ARTIFACT_BODY_CHARS + 1),
            "unverified":"excluded"
        }})))
        .unwrap();
        assert!(environment.text.chars().count() <= crate::content::MAX_ARTIFACT_BODY_CHARS);
        assert!(!environment.text.contains("excluded"));
        assert_eq!(
            environment.coverage.as_ref().unwrap().availability,
            ContentAvailability::ReadBound
        );
        assert!(environment.coverage.unwrap().omitted_reason.is_some());
        let malformed = claude_attachment(&record(
            json!({"type":"instructions","files":[{"path":17,"content":"excluded"}]}),
        ))
        .unwrap();
        let coverage = malformed.coverage.unwrap();
        assert_eq!(
            coverage.availability,
            ContentAvailability::UnsupportedRepresentation
        );
        assert_eq!(coverage.omitted_parts, 1);
        assert!(malformed.text.is_empty());
        let changes: Vec<Value> = (0..129)
            .map(|_| json!({"field":"workingDirectory","from":"/fixtures/previous"}))
            .collect();
        let environment =
            claude_attachment(&record(json!({"type":"environment","changes":changes}))).unwrap();
        assert_eq!(environment.coverage.unwrap().omitted_parts, 1);
        let unverified = claude_attachment(&record(json!({"type":"environment","changes":[{"field":"unverified","from":"excluded"}],"snapshot":{"shell":{"nested":"excluded"}}}))).unwrap();
        assert!(!unverified.text.contains("excluded"));
        assert_eq!(
            unverified.coverage.unwrap().availability,
            ContentAvailability::UnsupportedRepresentation
        );
        assert!(
            claude_attachment(&record(json!({"type":"unverified","content":"excluded"}))).is_none()
        );
    }

    #[test]
    fn prompt_descriptor_preserves_false_and_omits_missing_counts() {
        let snapshot = claude_attachment(&json!({"type":"attachment","attachment":{
            "type":"prompt_snapshot","systemTurns":false,"cliPrefix":"excluded"
        }}))
        .unwrap();
        assert!(snapshot.text.is_empty());
        let ContentPart::StructuredArtifact {
            descriptor,
            reference,
            ..
        } = &snapshot.parts[0]
        else {
            panic!("missing descriptor")
        };
        assert_eq!(
            serde_json::from_str::<Value>(&descriptor.text).unwrap(),
            json!({"system_turns":false})
        );
        assert!(reference.as_ref().unwrap().body.is_none());
        for kind in ["instructions", "environment", "prompt_snapshot"] {
            let turn = claude_attachment(&json!({"type":"attachment","attachment":{"type":kind}}))
                .unwrap();
            assert_eq!(turn.kind, crate::model::TurnKind::Ambient);
        }
    }

    #[test]
    fn attached_body_validates_ranges_and_keeps_path_fallbacks() {
        let file = json!({"content":"body", "filePath":"nested.rs", "startLine":2,"numLines":2});
        let record = json!({"type":"attachment", "attachment": {
            "type":"file", "displayPath":"shown.rs", "filename":"named.rs",
            "content":{"type":"text", "file":file}
        }});
        let artifact = |value: &Value| match claude_attachment(value).unwrap().parts.remove(0) {
            ContentPart::FileReference { reference, .. } => reference,
            _ => unreachable!(),
        };
        let reference = artifact(&record);
        assert_eq!(reference.path.as_deref(), Some("shown.rs"));
        assert_eq!(reference.body_lines, Some(ReadLines { start: 2, end: 3 }));
        assert_eq!(reference.total_lines, None);
        let mut fallback = record.clone();
        fallback["attachment"]
            .as_object_mut()
            .unwrap()
            .remove("displayPath");
        assert_eq!(artifact(&fallback).path.as_deref(), Some("nested.rs"));
        fallback["attachment"]["content"]["file"]
            .as_object_mut()
            .unwrap()
            .remove("filePath");
        assert_eq!(artifact(&fallback).path.as_deref(), Some("named.rs"));
        assert!(artifact(&fallback).body.is_none());
        fallback["attachment"]
            .as_object_mut()
            .unwrap()
            .remove("filename");
        assert!(artifact(&fallback).path.is_none());
        for file in [
            json!({"content":"body","filePath":"nested.rs","startLine":0,"numLines":1}),
            json!({"content":"body","filePath":"nested.rs","startLine":2,"numLines":2,"totalLines":2}),
            json!({"content":"body","filePath":"nested.rs","startLine":2,"numLines":2,"totalLines":"4"}),
            json!({"content":"body","filePath":"nested.rs","startLine":18446744073709551615u64,"numLines":2}),
            json!({"content":17,"filePath":"nested.rs","startLine":1,"numLines":1}),
            json!({"content":"body","filePath":"nested.rs","startLine":1}),
        ] {
            let mut malformed = record.clone();
            malformed["attachment"]["content"]["file"] = file;
            let reference = artifact(&malformed);
            assert_eq!(reference.path.as_deref(), Some("shown.rs"));
            assert!(reference.body.is_none());
            assert_eq!(
                reference.body_availability,
                Some(ContentAvailability::ReferenceOnly)
            );
        }
        let mut unsupported = record.clone();
        unsupported["attachment"]["content"]["type"] = json!("image");
        assert!(artifact(&unsupported).body.is_none());
        let mut oversized = record;
        oversized["attachment"]["content"]["file"]["content"] =
            json!("界".repeat(crate::content::MAX_ARTIFACT_BODY_CHARS + 1));
        let reference = artifact(&oversized);
        let body = reference.body.unwrap();
        assert_eq!(
            body.text.chars().count(),
            crate::content::MAX_ARTIFACT_BODY_CHARS
        );
        assert!(body.truncated);
        assert_eq!(
            reference.body_availability,
            Some(ContentAvailability::ReadBound)
        );
    }

    #[test]
    fn persisted_envelopes_require_complete_qualified_carriers() {
        let envelope = "<persisted-output>\nOutput too large (30.1KB). Full output saved to: /recordings/20000000-0000-4000-8000-000000000002/tool-results/result001.txt\n\nPreview (first 2KB):\npreview \n\n</persisted-output>";
        let block = json!({"content":envelope,"tool_use_id":"tool-synthetic"});
        let output = persisted_tool_output(&block).unwrap();
        assert_eq!(output.preview, "preview \n");
        assert_eq!(
            output.reference.tool_call_id.as_deref(),
            Some("tool-synthetic")
        );
        for malformed in [
            envelope.replace("30.1KB", "unknown"),
            envelope.replace("Preview (first 2KB):", "Preview:"),
            envelope.replace("/tool-results/", "/tool-results/../tool-results/"),
            envelope.replace("20000000-0000-4000-8000-000000000002", "not-a-session"),
            envelope.replace("/recordings/", "recordings/"),
            envelope.replace("result001.txt", "result001.bin"),
            envelope.replace("</persisted-output>", ""),
            format!("prefix {envelope}"),
            format!("{envelope} suffix"),
        ] {
            assert!(persisted_tool_output(&json!({"content":malformed})).is_none());
        }
        assert!(
            persisted_tool_output(&json!({"content":[{"type":"text","text":envelope}]})).is_none()
        );
    }
}
