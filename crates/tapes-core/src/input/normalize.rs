//! Format detection, timestamp parsing, and ChatGPT Exporter JSON normalization.

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::content;
use crate::model::{Model, RecordRef, Role, Turn, TurnKind};

use super::{openai, perplexity, InputFormat, NormalizedRecord};

pub(super) fn normalize_value(
    value: &Value,
    format: InputFormat,
) -> Result<Option<NormalizedRecord>> {
    match format {
        InputFormat::Openai => openai::normalize_mapping(value),
        InputFormat::ChatgptExporter => normalize_chatgpt_exporter(value),
        InputFormat::Cos => bail!("COS is a session directory source, not a JSON export file"),
        InputFormat::Perplexity => perplexity::normalize_perplexity(value),
        InputFormat::Auto => unreachable!(),
    }
}

pub(super) fn imported_kind(role: &Role) -> TurnKind {
    if *role == Role::User {
        TurnKind::Operator
    } else {
        role.kind().unwrap_or(TurnKind::Unknown)
    }
}

fn normalize_chatgpt_exporter(value: &Value) -> Result<Option<NormalizedRecord>> {
    if value["mapping"].is_object() {
        return openai::normalize_mapping(value);
    }
    let object = value.as_object();
    let explicit_messages = object
        .and_then(|object| object.get("messages").or_else(|| object.get("entries")))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .or_else(|| value.as_array().map(Vec::as_slice));
    let mut synthetic_messages = Vec::new();
    if explicit_messages.is_none() {
        if let Some(object) = object {
            for (key, role) in [
                ("prompt", "user"),
                ("response", "assistant"),
                ("answer", "assistant"),
            ] {
                if let Some(text) = object.get(key).and_then(Value::as_str) {
                    synthetic_messages.push(serde_json::json!({
                        "role": role,
                        "content": text
                    }));
                }
            }
        }
    }
    let messages = explicit_messages
        .or_else(|| (!synthetic_messages.is_empty()).then_some(synthetic_messages.as_slice()));
    let Some(messages) = messages else {
        return Ok(None);
    };
    if messages.is_empty() && object.is_none() {
        return Ok(None);
    }
    let id = object
        .and_then(|object| {
            ["conversation_id", "id", "uuid", "conversationId"]
                .into_iter()
                .find_map(|key| object.get(key).and_then(Value::as_str))
        })
        .map(str::to_owned);
    let title = object
        .and_then(|object| object.get("title").and_then(Value::as_str))
        .filter(|title| !title.is_empty())
        .map(str::to_owned);
    let started_at = object
        .and_then(|object| {
            object
                .get("created_at")
                .or_else(|| object.get("create_time"))
        })
        .and_then(timestamp_value);
    let last_activity_at = object
        .and_then(|object| {
            object
                .get("updated_at")
                .or_else(|| object.get("update_time"))
        })
        .and_then(timestamp_value);
    let directory = object
        .and_then(|object| {
            object
                .get("metadata")
                .and_then(|metadata| metadata.get("cwd").and_then(Value::as_str))
        })
        .map(PathBuf::from);
    let model = object
        .and_then(|object| object.get("model").and_then(Value::as_str))
        .map(|id| Model {
            id: id.to_owned(),
            variant: None,
        });
    let mut turns = Vec::new();
    let mut notes = Vec::new();
    let mut recognized_message = false;
    for (index, message) in messages.iter().enumerate() {
        let role = role_from_str(
            message["role"]
                .as_str()
                .or_else(|| message["author"]["role"].as_str()),
        );
        let Some(role) = role else {
            notes.push(format!("message {index} has an unknown role"));
            continue;
        };
        recognized_message = true;
        let role = record_role(message, role);
        let (parts, coverage) = openai::message_parts(message);
        let text = content::project_text(&parts);
        if text.is_empty() && parts.is_empty() {
            continue;
        }
        let native_id = ["id", "message_id", "uuid"]
            .into_iter()
            .find_map(|key| message[key].as_str())
            .map(str::to_owned);
        let kind = imported_kind(&role);
        turns.push(Turn {
            origin: None,
            text_truncated: None,
            text_chars: None,
            context_event: None,
            model: None,
            role,
            kind,
            text,
            ts: ["timestamp", "created_at", "create_time"]
                .into_iter()
                .find_map(|key| timestamp_value(&message[key])),
            ordinal: index,
            native_id: native_id.clone(),
            request_turn_id: message["turn_id"].as_str().map(str::to_owned),
            metadata: None,
            record_ref: Some(RecordRef {
                domain: "input-pending".to_owned(),
                revision: None,
                span: None,
                native_id,
                part_index: index,
                content_part_index: None,
                pointer: Some(format!("/messages/{index}")),
            }),
            channel: message["channel"].as_str().map(str::to_owned),
            recipient: message["recipient"].as_str().map(str::to_owned),
            parts,
            coverage: Some(coverage),
            tool: None,
        });
    }
    if !recognized_message && !messages.is_empty() {
        return Ok(None);
    }
    Ok(Some(NormalizedRecord {
        id,
        title,
        started_at,
        last_activity_at,
        directory,
        model,
        metadata: None,
        turns,
        artifacts: Vec::new(),
        graph: None,
        notes,
    }))
}

/// OpenAI records reasoning as `thoughts` and `reasoning_recap` messages under
/// the assistant author, so the content type rather than the author names
/// the role.
fn record_role(message: &Value, role: Role) -> Role {
    match openai::content_type(message) {
        Some("thoughts" | "reasoning_recap") => Role::Reasoning,
        _ => role,
    }
}

pub(super) fn role_from_str(role: Option<&str>) -> Option<Role> {
    match role? {
        "user" | "human" => Some(Role::User),
        "assistant" | "bot" => Some(Role::Assistant),
        "system" => Some(Role::System),
        "developer" => Some(Role::Developer),
        "tool" | "toolResult" => Some(Role::Tool),
        "reasoning" => Some(Role::Reasoning),
        _ => None,
    }
}

pub(crate) fn unix_f64_to_datetime(number: f64) -> Option<DateTime<Utc>> {
    if !number.is_finite() {
        return None;
    }
    let abs = number.abs();
    let seconds_f64 = if (1e11..1e14).contains(&abs) {
        number / 1_000.0
    } else {
        number
    };
    let floored = seconds_f64.floor();
    if !floored.is_finite() || floored < i64::MIN as f64 || floored >= i64::MAX as f64 {
        return None;
    }
    let mut secs = floored as i64;
    let mut nanos = ((seconds_f64 - floored) * 1_000_000_000.0).round() as u32;
    if nanos >= 1_000_000_000 {
        secs = secs.checked_add(1)?;
        nanos = 0;
    }
    DateTime::from_timestamp(secs, nanos)
}

pub(super) fn timestamp_value(value: &Value) -> Option<DateTime<Utc>> {
    if let Some(number) = value.as_f64() {
        return unix_f64_to_datetime(number);
    }
    value
        .as_str()
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc))
}

/// Return true when a container member basename matches an official OpenAI
/// sharded conversation file (`conversations-000.json`, etc.).
pub(crate) fn is_openai_sharded_conversations_member(base: &str) -> bool {
    base.strip_prefix("conversations-")
        .and_then(|rest| rest.strip_suffix(".json"))
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Return true when a container member name matches a companion file produced
/// by an official OpenAI data export (distinct from ChatGPT Exporter archives).
pub(crate) fn is_openai_export_companion_member(name: &str) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name);
    base.eq_ignore_ascii_case("export_manifest.json")
        || base.eq_ignore_ascii_case("user.json")
        || base.eq_ignore_ascii_case("chat.html")
        || base.eq_ignore_ascii_case("index.html")
        || base.eq_ignore_ascii_case("message_feedback.json")
        || base.eq_ignore_ascii_case("model_comparisons.json")
        || base.eq_ignore_ascii_case("shared_conversations.json")
        || base.eq_ignore_ascii_case("library_files.json")
        || base.eq_ignore_ascii_case("group_chats.json")
        || base.eq_ignore_ascii_case("conversation_summaries.json")
        || is_openai_sharded_conversations_member(base)
        || base
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("dat"))
}

/// Return true when a standalone JSON filename matches a ChatGPT Exporter
/// naming convention (`chatgpt-export-*.json`, `ChatGPT_*.json`).
pub(crate) fn is_chatgpt_exporter_json_filename(name: &str) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name);
    let lower = base.to_ascii_lowercase();
    (lower.ends_with(".json") || lower.ends_with(".jsonl"))
        && (lower.starts_with("chatgpt-export") || base.starts_with("ChatGPT_"))
}

/// Classify the mapping-record format for a container (ZIP archive or
/// directory) under `--input-format auto` from its normalized member names.
///
/// The returned hint applies only to `mapping`-shaped JSON records; Perplexity
/// records and flat `messages`/`entries` records continue to detect from their
/// own record structure.
pub(crate) fn detect_container_mapping_format(member_names: &[&str]) -> Option<InputFormat> {
    if member_names
        .iter()
        .any(|name| is_openai_export_companion_member(name))
    {
        return Some(InputFormat::Openai);
    }

    let mut saw_json = false;
    let mut all_bare_conversations_json = true;
    for name in member_names {
        let is_json = Path::new(name)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("json") || ext.eq_ignore_ascii_case("jsonl")
            });
        if is_json {
            saw_json = true;
            let base = name.rsplit('/').next().unwrap_or(name);
            if !base.eq_ignore_ascii_case("conversations.json") {
                all_bare_conversations_json = false;
            }
        }
    }

    if saw_json && !all_bare_conversations_json {
        return Some(InputFormat::ChatgptExporter);
    }

    None
}

fn value_mapping_has_inline_image_asset_pointer(value: &Value) -> bool {
    let Some(mapping) = value.get("mapping").and_then(Value::as_object) else {
        return false;
    };
    for entry in mapping.values() {
        let Some(parts) = entry
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for part in parts {
            if part
                .get("asset_pointer")
                .and_then(Value::as_str)
                .is_some_and(|s| s.starts_with("data:image/"))
            {
                return true;
            }
        }
    }
    false
}

pub(super) fn detect_format_with_hint(
    value: &Value,
    mapping_hint: Option<InputFormat>,
) -> Result<Option<InputFormat>> {
    let perplexity = value["conversations"].is_array()
        || (value["context_uuid"].is_string() && value["entries"].is_array());
    let mapping = value["mapping"].is_object();
    if perplexity && mapping {
        bail!("supplied record matches both Perplexity and mapping conversation shapes");
    }
    if mapping {
        if let Some(hint @ (InputFormat::Openai | InputFormat::ChatgptExporter)) = mapping_hint {
            return Ok(Some(hint));
        }
        if value_mapping_has_inline_image_asset_pointer(value) {
            return Ok(Some(InputFormat::ChatgptExporter));
        }
        let openai_mapping = value["conversation_id"].is_string();
        let chatgpt_mapping =
            !openai_mapping && (value["id"].is_string() || value["current_node"].is_string());
        if openai_mapping {
            return Ok(Some(InputFormat::Openai));
        } else if chatgpt_mapping {
            return Ok(Some(InputFormat::ChatgptExporter));
        } else {
            return Ok(Some(InputFormat::Openai));
        }
    }
    if perplexity {
        Ok(Some(InputFormat::Perplexity))
    } else if value["messages"].is_array()
        || value["entries"].is_array()
        || value["prompt"].is_string()
        || value["response"].is_string()
        || value["answer"].is_string()
        || value.as_array().is_some()
    {
        Ok(Some(InputFormat::ChatgptExporter))
    } else {
        Ok(None)
    }
}
