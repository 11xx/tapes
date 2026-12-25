//! Perplexity conversation projection for `tapes-intake/1`.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::content;
use crate::intake::json_stream::JsonNode;
use crate::intake::wire::{
    AssetEvent, ConversationCoverage, ConversationEvent, MessageEvent, MessageIdentity,
    MessagePart, PartIdentity, ScopedGap, PROFILE_PERPLEXITY_V1,
};

use super::common::{
    compute_content_sha256_inner, emit_text_node_parts, json_timestamp, ProjectContext,
    ProjectedConversation,
};

/// Project a Perplexity conversation object (`context_uuid` + `entries[]`).
pub fn project_perplexity_conversation(
    node: &JsonNode,
    object_id: &str,
    ctx: &mut ProjectContext,
) -> Option<ProjectedConversation> {
    let native_id = node
        .get("context_uuid")
        .and_then(JsonNode::as_str)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let entries = node.get("entries")?.as_array()?;

    let service = "perplexity";
    let conversation_seq = ctx.alloc_conversation_seq();
    ctx.conversation_seqs
        .insert(native_id.clone(), conversation_seq);

    let title = node
        .get("context_title")
        .and_then(JsonNode::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let created_at = node.get("created_at").and_then(json_timestamp);
    let updated_at = node.get("updated_at").and_then(json_timestamp);

    let mut meta_map = serde_json::Map::new();
    for (out_key, in_key) in [
        ("collection", "collection_uuid"),
        ("mode", "mode"),
        ("engine", "engine_mode"),
        ("status", "query_status"),
        ("label", "label"),
    ] {
        if let Some(val) = node.get(in_key).and_then(JsonNode::as_str) {
            meta_map.insert(out_key.to_owned(), json!(val));
        }
    }
    let metadata = (!meta_map.is_empty()).then_some(Value::Object(meta_map));

    let mut messages = Vec::new();
    let mut assets = Vec::new();
    let mut gaps = Vec::new();
    let mut prev_node_id: Option<String> = None;

    for (index, entry) in entries.iter().enumerate() {
        if !entry.is_object() {
            gaps.push(ScopedGap {
                object_id: Some(object_id.to_owned()),
                pointer: Some(format!("/entries/{index}")),
                span: entry.raw_span(),
                reason: "non-object-entry".to_owned(),
                detail: None,
            });
            continue;
        }
        let entry_id = entry
            .get("entry_uuid")
            .and_then(JsonNode::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("entry-{index}"));
        let entry_ts = entry.get("created_at").and_then(json_timestamp);

        for (field, role, default_kind, ts) in [
            ("query", "user", "operator", entry_ts),
            ("answer", "assistant", "assistant", None),
        ] {
            let Some(val) = entry.get(field) else {
                continue;
            };
            let node_id = format!("{entry_id}:{field}");
            let ptr = format!("/entries/{index}/{field}");
            let mut parts = Vec::new();
            let asset_start = assets.len();
            let message_kind = match val {
                JsonNode::String(s) => {
                    emit_text_node_parts(
                        val,
                        entry,
                        ptr.clone(),
                        "text",
                        "text",
                        service,
                        conversation_seq,
                        &native_id,
                        &node_id,
                        object_id,
                        ctx,
                        &mut parts,
                        &mut assets,
                    );
                    if s.value.is_empty() {
                        "unknown"
                    } else {
                        default_kind
                    }
                }
                JsonNode::LiftedString(_) => {
                    ctx.pending_canonical_text_digests.clear();
                    emit_text_node_parts(
                        val,
                        entry,
                        ptr.clone(),
                        "text",
                        "text",
                        service,
                        conversation_seq,
                        &native_id,
                        &node_id,
                        object_id,
                        ctx,
                        &mut parts,
                        &mut assets,
                    );
                    default_kind
                }
                other => {
                    parts.push(MessagePart {
                        part_index: 0,
                        part_identity: PartIdentity {
                            service: service.to_owned(),
                            conversation: native_id.clone(),
                            node: node_id.clone(),
                            part: 0,
                        },
                        kind: "unknown".to_owned(),
                        native_kind: if other.is_null() {
                            "null"
                        } else {
                            "non-string"
                        }
                        .to_owned(),
                        object_id: object_id.to_owned(),
                        pointer: ptr.clone(),
                        raw_span: other.raw_span(),
                        derived: false,
                        text: None,
                        text_sha256: None,
                        text_bytes: None,
                        text_chars: None,
                        lifted: false,
                        prefix: None,
                        asset_id: None,
                        descriptor: Some(content::bounded_shape(&other.to_bounded_value()).text),
                    });
                    "unknown"
                }
            };
            let asset_map: HashMap<&str, &AssetEvent> = assets[asset_start..]
                .iter()
                .map(|a| (a.asset_id.as_str(), a))
                .collect();
            let canonical_digests = std::mem::take(&mut ctx.pending_canonical_text_digests);
            let content_sha256 = compute_content_sha256_inner(
                role,
                message_kind,
                &parts,
                &asset_map,
                &canonical_digests,
            );
            let branch_ordinal = messages.len();
            messages.push(MessageEvent {
                kind: "message".to_owned(),
                conversation_seq,
                identity: MessageIdentity {
                    service: service.to_owned(),
                    conversation: native_id.clone(),
                    node: node_id.clone(),
                },
                node_id: node_id.clone(),
                native_message_id: entry
                    .get("entry_uuid")
                    .and_then(JsonNode::as_str)
                    .map(str::to_owned),
                parent_node_id: prev_node_id.clone(),
                on_branch: true,
                branch_ordinal: Some(branch_ordinal),
                role: role.to_owned(),
                message_kind: message_kind.to_owned(),
                model: None,
                channel: None,
                recipient: None,
                created_at: ts,
                updated_at: None,
                object_id: object_id.to_owned(),
                pointer: ptr,
                content_sha256,
                tool: None,
                parts,
            });
            prev_node_id = Some(node_id);
        }
    }

    let conversation = ConversationEvent {
        kind: "conversation".to_owned(),
        conversation_seq,
        service: service.to_owned(),
        route: "perplexity".to_owned(),
        profile: PROFILE_PERPLEXITY_V1.to_owned(),
        native_id,
        title,
        created_at,
        updated_at,
        default_model: None,
        current_node: prev_node_id,
        selected_path: messages.iter().map(|m| m.node_id.clone()).collect(),
        object_ids: vec![object_id.to_owned()],
        coverage: ConversationCoverage {
            complete_graph: false,
            declared_kinds: vec![
                "operator".to_owned(),
                "assistant".to_owned(),
                "unknown".to_owned(),
            ],
            observation_only: false,
        },
        metadata,
        gaps,
    };

    Some(ProjectedConversation {
        conversation,
        messages,
        assets,
    })
}
