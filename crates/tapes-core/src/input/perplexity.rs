//! Perplexity JSON export normalization.

use std::collections::BTreeMap;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::content::{self, ContentAvailability, ContentCarrier, ContentCoverage, ContentPart};
use crate::model::{EntryMetadata, RecordRef, Role, SessionMetadata, Turn, TurnKind};

use super::normalize::timestamp_value;
use super::NormalizedRecord;

pub(super) fn normalize_perplexity(value: &Value) -> Result<Option<NormalizedRecord>> {
    let Some(object) = value.as_object() else {
        return Ok(None);
    };
    let Some(id) = object.get("context_uuid").and_then(Value::as_str) else {
        return Ok(None);
    };
    let mut notes = Vec::new();
    let started_at = timestamp_with_note(object.get("created_at"), "created_at", &mut notes);
    let last_activity_at = timestamp_with_note(object.get("updated_at"), "updated_at", &mut notes);
    let Some(entries) = object.get("entries").and_then(Value::as_array) else {
        return Ok(None);
    };
    let metadata = SessionMetadata {
        collection: string_field(object.get("collection_uuid")),
        mode: string_field(object.get("mode")),
        engine: string_field(object.get("engine_mode")),
        status: string_field(object.get("query_status")),
        label: string_field(object.get("label")),
    };
    let metadata = [
        metadata.collection.is_some(),
        metadata.mode.is_some(),
        metadata.engine.is_some(),
        metadata.status.is_some(),
        metadata.label.is_some(),
    ]
    .into_iter()
    .any(|present| present)
    .then_some(metadata);
    let mut turns = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let Some(entry) = entry.as_object() else {
            notes.push(format!("entry {index} has a non-object shape"));
            continue;
        };
        let native_id = entry
            .get("entry_uuid")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let entry_metadata = perplexity_entry_metadata(entry, index);
        let created_at =
            timestamp_with_note(entry.get("created_at"), "entry.created_at", &mut notes);
        if let Some(query) = entry.get("query") {
            turns.push(perplexity_turn(
                query,
                Role::User,
                TurnKind::Operator,
                "entry.query",
                native_id.clone(),
                created_at,
                format!("/entries/{index}/query"),
                entry_metadata.clone(),
            ));
        }
        if let Some(answer) = entry.get("answer") {
            turns.push(perplexity_turn(
                answer,
                Role::Assistant,
                TurnKind::Assistant,
                "entry.answer",
                native_id,
                None,
                format!("/entries/{index}/answer"),
                entry_metadata,
            ));
        }
    }
    Ok(Some(NormalizedRecord {
        id: Some(id.to_owned()),
        title: object
            .get("context_title")
            .and_then(Value::as_str)
            .filter(|title| !title.is_empty())
            .map(str::to_owned),
        started_at,
        last_activity_at,
        directory: None,
        model: None,
        metadata,
        turns,
        artifacts: Vec::new(),
        graph: None,
        notes,
    }))
}

#[allow(clippy::too_many_arguments)]
fn perplexity_turn(
    value: &Value,
    role: Role,
    kind: TurnKind,
    source_field: &str,
    native_id: Option<String>,
    ts: Option<DateTime<Utc>>,
    pointer: String,
    metadata: Option<EntryMetadata>,
) -> Turn {
    let (parts, coverage) = match value {
        Value::String(text) => (
            vec![content::text_part(text, source_field, "text")],
            ContentCoverage {
                carrier: ContentCarrier::DirectPart,
                availability: ContentAvailability::RetainedBody,
                retained_parts: 1,
                omitted_parts: 0,
                omitted_reason: None,
            },
        ),
        Value::Null => (
            vec![ContentPart::Unknown {
                native_kind: "null".to_owned(),
                descriptor: content::bounded_shape(value),
                source_field: source_field.to_owned(),
                record_ref: None,
            }],
            ContentCoverage {
                carrier: ContentCarrier::DirectPart,
                availability: ContentAvailability::Unknown,
                retained_parts: 0,
                omitted_parts: 0,
                omitted_reason: Some("source field was null".to_owned()),
            },
        ),
        _ => (
            vec![ContentPart::Unknown {
                native_kind: "non-string".to_owned(),
                descriptor: content::bounded_shape(value),
                source_field: source_field.to_owned(),
                record_ref: None,
            }],
            ContentCoverage {
                carrier: ContentCarrier::DirectPart,
                availability: ContentAvailability::Unknown,
                retained_parts: 0,
                omitted_parts: 0,
                omitted_reason: Some("source field was not a string".to_owned()),
            },
        ),
    };
    let kind = match value {
        Value::String(text) if !text.is_empty() => kind,
        _ => TurnKind::Unknown,
    };
    let text = content::project_text(&parts);
    Turn {
        origin: None,
        text_truncated: None,
        text_chars: None,
        context_event: None,
        model: None,
        role: role.clone(),
        kind,
        text,
        ts,
        ordinal: 0,
        native_id: native_id.clone(),
        request_turn_id: None,
        metadata,
        record_ref: Some(RecordRef {
            domain: "input-pending".to_owned(),
            revision: None,
            span: None,
            native_id,
            pointer: Some(pointer),
            part_index: 0,
            content_part_index: None,
        }),
        channel: None,
        recipient: None,
        parts,
        coverage: Some(coverage),
        tool: None,
    }
}

fn string_field(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_owned)
}

fn perplexity_entry_metadata(
    entry: &serde_json::Map<String, Value>,
    index: usize,
) -> Option<EntryMetadata> {
    let mut metadata = EntryMetadata {
        engine: None,
        status: None,
        label: None,
        source_fields: BTreeMap::new(),
    };
    for (normalized, native) in [
        ("engine", "engine_mode"),
        ("status", "query_status"),
        ("label", "label"),
    ] {
        let Some(value) = entry.get(native).and_then(Value::as_str) else {
            continue;
        };
        metadata
            .source_fields
            .insert(normalized.to_owned(), format!("/entries/{index}/{native}"));
        match normalized {
            "engine" => metadata.engine = Some(value.to_owned()),
            "status" => metadata.status = Some(value.to_owned()),
            "label" => metadata.label = Some(value.to_owned()),
            _ => unreachable!(),
        }
    }
    (metadata.engine.is_some() || metadata.status.is_some() || metadata.label.is_some())
        .then_some(metadata)
}

fn timestamp_with_note(
    value: Option<&Value>,
    field: &str,
    notes: &mut Vec<String>,
) -> Option<DateTime<Utc>> {
    let value = value?;
    if value.is_null() {
        return None;
    }
    let parsed = timestamp_value(value);
    if parsed.is_none() {
        notes.push(format!("{field} was present but not a valid timestamp"));
    }
    parsed
}
