//! Chat on Steroids (COS) session projection for `tapes-intake/1`.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::content;
use crate::intake::json_stream::JsonNode;
use crate::intake::wire::{
    AssetAssociation, AssetEvent, AssetLocation, ConversationCoverage, ConversationEvent,
    IntakeToolInfo, MessageEvent, MessageIdentity, MessagePart, PartIdentity, ScopedGap,
    PROFILE_COS_V1,
};

use super::common::{
    compute_content_sha256, compute_content_sha256_inner, emit_text_node_parts,
    make_asset_ref_part, ProjectContext, ProjectedConversation,
};

/// One COS message JSON object already emitted as a verbatim `object` frame.
pub struct CosParsedMessage {
    pub member: String,
    pub object_id: String,
    pub node: JsonNode,
}

/// Project one COS session directory (`meta.json` + `messages/*.json`) under
/// `cos/1`, reporting `service: "chatgpt"`, `route: "cos"`, and emitting COS
/// `tool_call` records as messages of kind `tool`.
pub fn project_cos_conversation(
    meta_node: &JsonNode,
    meta_object_id: &str,
    mut raw_messages: Vec<CosParsedMessage>,
    initial_gaps: Vec<ScopedGap>,
    ctx: &mut ProjectContext,
) -> Option<ProjectedConversation> {
    let native_id = meta_node
        .get("conversationId")
        .and_then(JsonNode::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 128)?
        .to_owned();

    let service = "chatgpt";
    let conversation_seq = ctx.alloc_conversation_seq();
    ctx.conversation_seqs
        .insert(native_id.clone(), conversation_seq);

    let title = meta_node
        .get("title")
        .and_then(JsonNode::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let created_at = meta_node.get("startedAt").and_then(cos_timestamp);
    let updated_at = meta_node
        .get("updatedAt")
        .or_else(|| meta_node.get("endedAt"))
        .and_then(cos_timestamp);

    raw_messages.sort_by(|a, b| {
        let sa = a
            .node
            .get("seq")
            .and_then(JsonNode::as_u64)
            .unwrap_or(u64::MAX);
        let sb = b
            .node
            .get("seq")
            .and_then(JsonNode::as_u64)
            .unwrap_or(u64::MAX);
        sa.cmp(&sb).then_with(|| a.member.cmp(&b.member))
    });

    let mut object_ids = vec![meta_object_id.to_owned()];
    for msg in &raw_messages {
        object_ids.push(msg.object_id.clone());
    }

    let mut gaps = vec![ScopedGap {
        object_id: Some(meta_object_id.to_owned()),
        pointer: None,
        span: None,
        reason: "cos-observation-only".to_owned(),
        detail: Some("history not observed by COS is unknown".to_owned()),
    }];
    gaps.extend(initial_gaps);

    let mut messages = Vec::new();
    let mut assets = Vec::new();

    for parsed in raw_messages {
        let record = &parsed.node;
        if record.get("retracted").and_then(JsonNode::as_bool) == Some(true) {
            continue;
        }
        if record
            .get("conversationId")
            .and_then(JsonNode::as_str)
            .is_some_and(|other| other != native_id)
        {
            gaps.push(ScopedGap {
                object_id: Some(parsed.object_id.clone()),
                pointer: Some("/conversationId".to_owned()),
                span: None,
                reason: "conflicting-conversation-id".to_owned(),
                detail: Some(parsed.member.clone()),
            });
            continue;
        }
        let Some(record_kind) = record.get("kind").and_then(JsonNode::as_str) else {
            gaps.push(ScopedGap {
                object_id: Some(parsed.object_id.clone()),
                pointer: Some("/kind".to_owned()),
                span: None,
                reason: "missing-kind".to_owned(),
                detail: Some(parsed.member.clone()),
            });
            continue;
        };

        let ts = record
            .get("authoredAt")
            .and_then(cos_timestamp)
            .or_else(|| record.get("time").and_then(cos_timestamp));
        let parent_node_id = record
            .get("parentId")
            .and_then(JsonNode::as_str)
            .filter(|p| !p.is_empty() && *p != "root")
            .map(str::to_owned);

        match record_kind {
            "user_message" | "assistant_message" => {
                let Some(message_id) = record
                    .get("messageId")
                    .and_then(JsonNode::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    gaps.push(ScopedGap {
                        object_id: Some(parsed.object_id.clone()),
                        pointer: Some("/messageId".to_owned()),
                        span: None,
                        reason: "missing-message-id".to_owned(),
                        detail: Some(parsed.member.clone()),
                    });
                    continue;
                };
                let Some(text_node) = record.get("message").and_then(|m| m.get("text")) else {
                    gaps.push(ScopedGap {
                        object_id: Some(parsed.object_id.clone()),
                        pointer: Some("/message/text".to_owned()),
                        span: None,
                        reason: "missing-message-text".to_owned(),
                        detail: Some(parsed.member.clone()),
                    });
                    continue;
                };
                if record
                    .get("renderedHtml")
                    .and_then(|h| h.get("truncated"))
                    .and_then(JsonNode::as_bool)
                    == Some(true)
                {
                    gaps.push(ScopedGap {
                        object_id: Some(parsed.object_id.clone()),
                        pointer: Some("/renderedHtml".to_owned()),
                        span: None,
                        reason: "rendered-html-truncated".to_owned(),
                        detail: Some(parsed.member.clone()),
                    });
                }
                let role = if record_kind == "user_message" {
                    "user"
                } else {
                    "assistant"
                };
                let message_kind = if record_kind == "user_message" {
                    "operator"
                } else {
                    "assistant"
                };
                let mut parts = Vec::new();
                let asset_start = assets.len();
                ctx.pending_canonical_text_digests.clear();
                emit_text_node_parts(
                    text_node,
                    record,
                    "/message/text".to_owned(),
                    "text",
                    record_kind,
                    service,
                    conversation_seq,
                    &native_id,
                    message_id,
                    &parsed.object_id,
                    ctx,
                    &mut parts,
                    &mut assets,
                );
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
                        node: message_id.to_owned(),
                    },
                    node_id: message_id.to_owned(),
                    native_message_id: record
                        .get("providerMessageId")
                        .and_then(JsonNode::as_str)
                        .filter(|id| !id.is_empty() && *id != message_id)
                        .map(str::to_owned),
                    parent_node_id,
                    on_branch: true,
                    branch_ordinal: Some(branch_ordinal),
                    role: role.to_owned(),
                    message_kind: message_kind.to_owned(),
                    model: None,
                    channel: None,
                    recipient: None,
                    created_at: ts,
                    updated_at: None,
                    object_id: parsed.object_id.clone(),
                    pointer: "/message".to_owned(),
                    content_sha256,
                    tool: None,
                    parts,
                });
            }
            "tool_call" => {
                let call = record.get("call");
                let call_name = call
                    .and_then(|c| c.get("name"))
                    .and_then(JsonNode::as_str)
                    .map(str::to_owned);
                let call_id = record
                    .get("messageId")
                    .and_then(JsonNode::as_str)
                    .or_else(|| call.and_then(|c| c.get("id")).and_then(JsonNode::as_str))
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let stem = parsed
                    .member
                    .rsplit('/')
                    .next()
                    .unwrap_or(&parsed.member)
                    .strip_suffix(".json")
                    .unwrap_or(&parsed.member);
                let node_id = call_id
                    .clone()
                    .unwrap_or_else(|| format!("cos-tool:{stem}"));
                let (part_ptr, part_span, descriptor) = match call {
                    Some(c) => (
                        "/call".to_owned(),
                        c.raw_span(),
                        Some(content::bounded_shape(&c.to_bounded_value()).text),
                    ),
                    None => (
                        "".to_owned(),
                        record.raw_span(),
                        Some(content::bounded_shape(&record.to_bounded_value()).text),
                    ),
                };
                let parts = vec![MessagePart {
                    part_index: 0,
                    part_identity: PartIdentity {
                        service: service.to_owned(),
                        conversation: native_id.clone(),
                        node: node_id.clone(),
                        part: 0,
                    },
                    kind: "tool-payload".to_owned(),
                    native_kind: "cos_tool_call".to_owned(),
                    object_id: parsed.object_id.clone(),
                    pointer: part_ptr.clone(),
                    raw_span: part_span,
                    derived: false,
                    text: None,
                    text_sha256: None,
                    text_bytes: None,
                    text_chars: None,
                    lifted: false,
                    prefix: None,
                    asset_id: None,
                    descriptor,
                }];
                let empty_assets = HashMap::new();
                let content_sha256 = compute_content_sha256("tool", "tool", &parts, &empty_assets);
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
                    parent_node_id,
                    on_branch: true,
                    branch_ordinal: Some(branch_ordinal),
                    role: "tool".to_owned(),
                    message_kind: "tool".to_owned(),
                    model: None,
                    channel: None,
                    recipient: None,
                    created_at: ts,
                    updated_at: None,
                    object_id: parsed.object_id.clone(),
                    pointer: part_ptr,
                    content_sha256,
                    tool: Some(IntakeToolInfo {
                        event_kind: "tool-call".to_owned(),
                        subtype: "cos-tool-call".to_owned(),
                        name: call_name,
                        call_id,
                        status: record
                            .get("status")
                            .and_then(JsonNode::as_str)
                            .map(str::to_owned),
                    }),
                    parts,
                });
            }
            "native_image" => {
                let stem = parsed
                    .member
                    .rsplit('/')
                    .next()
                    .unwrap_or(&parsed.member)
                    .strip_suffix(".json")
                    .unwrap_or(&parsed.member);
                let node_id = record
                    .get("messageId")
                    .and_then(JsonNode::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("cos-image:{stem}"));
                let provider_asset_id = record
                    .get("providerAssetId")
                    .and_then(JsonNode::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let asset_id = ctx.alloc_asset_id();
                let mut meta = serde_json::Map::new();
                for key in ["width", "height", "providerStatus"] {
                    if let Some(v) = record.get(key) {
                        meta.insert(key.to_owned(), v.to_bounded_value());
                    }
                }
                if let Some(fid) = &provider_asset_id {
                    ctx.record_file_hint(fid, "image");
                }
                let asset_start = assets.len();
                assets.push(AssetEvent {
                    kind: "asset".to_owned(),
                    asset_id: asset_id.clone(),
                    identity: provider_asset_id.clone(),
                    native_file_id: provider_asset_id.clone(),
                    asset_kind: "image".to_owned(),
                    media_type: None,
                    decoded_sha256: None,
                    decoded_bytes: None,
                    location: AssetLocation::ReferenceOnly {
                        object_id: parsed.object_id.clone(),
                        pointer: "/providerAssetId".to_owned(),
                        uri: provider_asset_id,
                    },
                    association: AssetAssociation {
                        conversation_seq: Some(conversation_seq),
                        conversation_native_id: Some(native_id.clone()),
                        node_id: Some(node_id.clone()),
                        part_index: Some(0),
                        basis: "source-declared".to_owned(),
                        containment: true,
                    },
                    metadata: (!meta.is_empty()).then_some(Value::Object(meta)),
                });
                let parts = vec![make_asset_ref_part(
                    0,
                    service,
                    &native_id,
                    &node_id,
                    "native_image",
                    &parsed.object_id,
                    "".to_owned(),
                    record.raw_span(),
                    asset_id,
                )];
                let asset_map: HashMap<&str, &AssetEvent> = assets[asset_start..]
                    .iter()
                    .map(|a| (a.asset_id.as_str(), a))
                    .collect();
                let content_sha256 = compute_content_sha256("tool", "tool", &parts, &asset_map);
                let branch_ordinal = messages.len();
                messages.push(MessageEvent {
                    kind: "message".to_owned(),
                    conversation_seq,
                    identity: MessageIdentity {
                        service: service.to_owned(),
                        conversation: native_id.clone(),
                        node: node_id.clone(),
                    },
                    node_id,
                    native_message_id: None,
                    parent_node_id,
                    on_branch: true,
                    branch_ordinal: Some(branch_ordinal),
                    role: "tool".to_owned(),
                    message_kind: "tool".to_owned(),
                    model: None,
                    channel: record
                        .get("providerChannel")
                        .and_then(JsonNode::as_str)
                        .map(str::to_owned),
                    recipient: None,
                    created_at: ts,
                    updated_at: None,
                    object_id: parsed.object_id.clone(),
                    pointer: "".to_owned(),
                    content_sha256,
                    tool: None,
                    parts,
                });
            }
            other => {
                gaps.push(ScopedGap {
                    object_id: Some(parsed.object_id.clone()),
                    pointer: Some("/kind".to_owned()),
                    span: None,
                    reason: "unrecognized-kind".to_owned(),
                    detail: Some(format!("{}: {other}", parsed.member)),
                });
            }
        }
    }

    let selected_path: Vec<String> = messages.iter().map(|m| m.node_id.clone()).collect();
    let conversation = ConversationEvent {
        kind: "conversation".to_owned(),
        conversation_seq,
        service: service.to_owned(),
        route: "cos".to_owned(),
        profile: PROFILE_COS_V1.to_owned(),
        native_id,
        title,
        created_at,
        updated_at,
        default_model: None,
        current_node: selected_path.last().cloned(),
        selected_path,
        object_ids,
        coverage: ConversationCoverage {
            complete_graph: false,
            declared_kinds: vec![
                "operator".to_owned(),
                "assistant".to_owned(),
                "tool".to_owned(),
            ],
            observation_only: true,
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

fn cos_timestamp(node: &JsonNode) -> Option<DateTime<Utc>> {
    node.as_i64().and_then(DateTime::from_timestamp_millis)
}
