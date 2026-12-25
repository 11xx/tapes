//! ChatGPT Exporter flat JSON, Markdown, and HTML projections for `tapes-intake/1`.

use std::collections::HashMap;

use crate::content::ContentPart;
use crate::input::NormalizedRecord;
use crate::intake::json_stream::JsonNode;
use crate::intake::media::{asset_kind_from_part_kind, extract_native_file_id};
use crate::intake::wire::{
    AssetAssociation, AssetEvent, AssetLocation, ConversationCoverage, ConversationEvent,
    MessageEvent, MessageIdentity, ScopedGap, PROFILE_CHATGPT_EXPORTER_V1,
};
use crate::model::{Role, TurnKind};

use super::common::{
    compute_content_sha256, compute_content_sha256_inner, json_timestamp, make_asset_ref_part,
    make_derived_text_part, parse_role, ProjectContext, ProjectedConversation,
};
use super::openai::{extract_json_content_parts, project_mapping_conversation};

/// Project a flat ChatGPT Exporter JSON conversation (`messages[]` / `entries[]`).
pub fn project_chatgpt_exporter_flat_json(
    node: &JsonNode,
    object_id: &str,
    ctx: &mut ProjectContext,
) -> Option<ProjectedConversation> {
    if node.get("mapping").is_some_and(JsonNode::is_object) {
        return project_mapping_conversation(
            node,
            object_id,
            "chatgpt-exporter",
            PROFILE_CHATGPT_EXPORTER_V1,
            ctx,
        );
    }
    let (messages_key, items) = node
        .get("messages")
        .and_then(JsonNode::as_array)
        .map(|a| ("messages", a))
        .or_else(|| {
            node.get("entries")
                .and_then(JsonNode::as_array)
                .map(|a| ("entries", a))
        })?;
    let native_id = ["conversation_id", "id", "uuid", "conversationId"]
        .into_iter()
        .find_map(|k| node.get(k).and_then(JsonNode::as_str))
        .filter(|s| !s.is_empty())?
        .to_owned();

    let service = "chatgpt";
    let conversation_seq = ctx.alloc_conversation_seq();
    ctx.conversation_seqs
        .insert(native_id.clone(), conversation_seq);

    let title = node
        .get("title")
        .and_then(JsonNode::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let created_at = node
        .get("created_at")
        .or_else(|| node.get("create_time"))
        .and_then(json_timestamp);
    let updated_at = node
        .get("updated_at")
        .or_else(|| node.get("update_time"))
        .and_then(json_timestamp);
    let default_model = node
        .get("model")
        .and_then(JsonNode::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let mut messages = Vec::new();
    let mut assets = Vec::new();
    let mut gaps = Vec::new();
    let mut prev_node_id: Option<String> = None;

    for (idx, item) in items.iter().enumerate() {
        let raw_role = item.get("role").and_then(JsonNode::as_str).or_else(|| {
            item.get("author")
                .and_then(|a| a.get("role"))
                .and_then(JsonNode::as_str)
        });
        let Some(role) = parse_role(raw_role) else {
            gaps.push(ScopedGap {
                object_id: Some(object_id.to_owned()),
                pointer: Some(format!("/{messages_key}/{idx}")),
                span: item.raw_span(),
                reason: "unknown-author-role".to_owned(),
                detail: None,
            });
            continue;
        };
        let node_id = ["id", "message_id", "uuid"]
            .into_iter()
            .find_map(|k| item.get(k).and_then(JsonNode::as_str))
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("msg-{idx}"));
        let msg_ptr = format!("/{messages_key}/{idx}");
        let mut parts = Vec::new();
        let asset_start = assets.len();
        ctx.pending_canonical_text_digests.clear();
        if let Some(content) = item.get("content") {
            let ct = content
                .get("content_type")
                .and_then(JsonNode::as_str)
                .or_else(|| item.get("content_type").and_then(JsonNode::as_str));
            extract_json_content_parts(
                content,
                item,
                &msg_ptr,
                ct,
                service,
                conversation_seq,
                &native_id,
                &node_id,
                object_id,
                ctx,
                &mut parts,
                &mut assets,
            );
        }
        let message_kind = match role {
            "user" => "operator",
            "assistant" => "assistant",
            "reasoning" => "reasoning",
            "tool" => "tool",
            "system" | "developer" => "ambient",
            _ => "unknown",
        };
        let created = ["timestamp", "created_at", "create_time"]
            .into_iter()
            .find_map(|k| item.get(k).and_then(json_timestamp));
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
            native_message_id: None,
            parent_node_id: prev_node_id.clone(),
            on_branch: true,
            branch_ordinal: Some(branch_ordinal),
            role: role.to_owned(),
            message_kind: message_kind.to_owned(),
            model: None,
            channel: item
                .get("channel")
                .and_then(JsonNode::as_str)
                .map(str::to_owned),
            recipient: item
                .get("recipient")
                .and_then(JsonNode::as_str)
                .map(str::to_owned),
            created_at: created,
            updated_at: None,
            object_id: object_id.to_owned(),
            pointer: msg_ptr,
            content_sha256,
            tool: None,
            parts,
        });
        prev_node_id = Some(node_id);
    }

    let conversation = ConversationEvent {
        kind: "conversation".to_owned(),
        conversation_seq,
        service: service.to_owned(),
        route: "chatgpt-exporter".to_owned(),
        profile: PROFILE_CHATGPT_EXPORTER_V1.to_owned(),
        native_id,
        title,
        created_at,
        updated_at,
        default_model,
        current_node: prev_node_id,
        selected_path: messages.iter().map(|m| m.node_id.clone()).collect(),
        object_ids: vec![object_id.to_owned()],
        coverage: ConversationCoverage {
            complete_graph: false,
            declared_kinds: vec![
                "operator".to_owned(),
                "assistant".to_owned(),
                "reasoning".to_owned(),
                "tool".to_owned(),
                "ambient".to_owned(),
            ],
            observation_only: false,
        },
        metadata: None,
        gaps,
    };

    Some(ProjectedConversation {
        conversation,
        messages,
        assets,
    })
}

/// Project a ChatGPT Exporter Markdown or HTML document (already parsed into `NormalizedRecord`).
pub(crate) fn project_exporter_normalized_document(
    record: NormalizedRecord,
    object_id: &str,
    ctx: &mut ProjectContext,
) -> Option<ProjectedConversation> {
    let native_id = record.id?;
    let service = "chatgpt";
    let conversation_seq = ctx.alloc_conversation_seq();
    ctx.conversation_seqs
        .insert(native_id.clone(), conversation_seq);

    let mut messages = Vec::new();
    let mut assets = Vec::new();
    let mut prev_node_id: Option<String> = None;

    for (idx, turn) in record.turns.into_iter().enumerate() {
        let node_id = turn
            .native_id
            .clone()
            .unwrap_or_else(|| format!("turn-{idx}"));
        let role = role_str(&turn.role);
        let message_kind = turn_kind_str(turn.kind);
        let pointer = turn
            .record_ref
            .as_ref()
            .and_then(|r| r.pointer.clone())
            .unwrap_or_else(|| format!("/turns/{idx}"));

        let mut parts = Vec::new();
        let asset_start = assets.len();
        for part in turn.parts {
            match part {
                ContentPart::Text {
                    text, native_kind, ..
                } => {
                    let part_index = parts.len();
                    parts.push(make_derived_text_part(
                        part_index,
                        service,
                        &native_id,
                        &node_id,
                        "text",
                        &native_kind,
                        object_id,
                        pointer.clone(),
                        None,
                        text,
                    ));
                }
                ContentPart::Transcription {
                    text, native_kind, ..
                } => {
                    let part_index = parts.len();
                    parts.push(make_derived_text_part(
                        part_index,
                        service,
                        &native_id,
                        &node_id,
                        "transcription",
                        &native_kind,
                        object_id,
                        pointer.clone(),
                        None,
                        text,
                    ));
                }
                ContentPart::MediaReference {
                    reference,
                    native_kind,
                    ..
                }
                | ContentPart::FileReference {
                    reference,
                    native_kind,
                    ..
                } => {
                    let part_index = parts.len();
                    let asset_id = ctx.alloc_asset_id();
                    let kind = asset_kind_from_part_kind(&native_kind).unwrap_or("document");
                    assets.push(AssetEvent {
                        kind: "asset".to_owned(),
                        asset_id: asset_id.clone(),
                        identity: reference.uri.clone().or(reference.identity.clone()),
                        native_file_id: reference.uri.as_deref().and_then(extract_native_file_id),
                        asset_kind: kind.to_owned(),
                        media_type: None,
                        decoded_sha256: None,
                        decoded_bytes: reference.bytes,
                        location: AssetLocation::ReferenceOnly {
                            object_id: object_id.to_owned(),
                            pointer: pointer.clone(),
                            uri: reference.uri,
                        },
                        association: AssetAssociation {
                            conversation_seq: Some(conversation_seq),
                            conversation_native_id: Some(native_id.clone()),
                            node_id: Some(node_id.clone()),
                            part_index: Some(part_index),
                            basis: "node-part-position".to_owned(),
                            containment: true,
                        },
                        metadata: None,
                    });
                    parts.push(make_asset_ref_part(
                        part_index,
                        service,
                        &native_id,
                        &node_id,
                        &native_kind,
                        object_id,
                        pointer.clone(),
                        None,
                        asset_id,
                    ));
                }
                _ => {}
            }
        }
        let asset_map: HashMap<&str, &AssetEvent> = assets[asset_start..]
            .iter()
            .map(|a| (a.asset_id.as_str(), a))
            .collect();
        let content_sha256 = compute_content_sha256(role, message_kind, &parts, &asset_map);
        messages.push(MessageEvent {
            kind: "message".to_owned(),
            conversation_seq,
            identity: MessageIdentity {
                service: service.to_owned(),
                conversation: native_id.clone(),
                node: node_id.clone(),
            },
            node_id: node_id.clone(),
            native_message_id: turn.native_id,
            parent_node_id: prev_node_id.clone(),
            on_branch: true,
            branch_ordinal: Some(idx),
            role: role.to_owned(),
            message_kind: message_kind.to_owned(),
            model: turn.model,
            channel: turn.channel,
            recipient: turn.recipient,
            created_at: turn.ts,
            updated_at: None,
            object_id: object_id.to_owned(),
            pointer,
            content_sha256,
            tool: None,
            parts,
        });
        prev_node_id = Some(node_id);
    }

    let conversation = ConversationEvent {
        kind: "conversation".to_owned(),
        conversation_seq,
        service: service.to_owned(),
        route: "chatgpt-exporter".to_owned(),
        profile: PROFILE_CHATGPT_EXPORTER_V1.to_owned(),
        native_id,
        title: record.title,
        created_at: record.started_at,
        updated_at: record.last_activity_at,
        default_model: record.model.map(|m| m.id),
        current_node: prev_node_id,
        selected_path: messages.iter().map(|m| m.node_id.clone()).collect(),
        object_ids: vec![object_id.to_owned()],
        coverage: ConversationCoverage {
            complete_graph: false,
            declared_kinds: vec![
                "operator".to_owned(),
                "assistant".to_owned(),
                "reasoning".to_owned(),
            ],
            observation_only: false,
        },
        metadata: None,
        gaps: Vec::new(),
    };

    Some(ProjectedConversation {
        conversation,
        messages,
        assets,
    })
}

fn role_str(role: &Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::System => "system",
        Role::Developer => "developer",
        Role::Tool => "tool",
        Role::Reasoning => "reasoning",
    }
}

fn turn_kind_str(kind: TurnKind) -> &'static str {
    match kind {
        TurnKind::Operator => "operator",
        TurnKind::Assistant => "assistant",
        TurnKind::Reasoning => "reasoning",
        TurnKind::Tool => "tool",
        TurnKind::Ambient => "ambient",
        TurnKind::Control => "control",
        TurnKind::Notice => "notice",
        TurnKind::Unknown => "unknown",
    }
}
