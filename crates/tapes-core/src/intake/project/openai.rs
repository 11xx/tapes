//! OpenAI and ChatGPT Exporter `mapping` graph projection for `tapes-intake/1`.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::content;
use crate::intake::json_stream::{escape_pointer_segment, JsonNode};
use crate::intake::media::{
    asset_kind_from_media_type, asset_kind_from_part_kind, extract_native_file_id,
};
use crate::intake::wire::{
    AssetAssociation, AssetEvent, AssetLocation, ConversationCoverage, ConversationEvent,
    IntakeToolInfo, MessageEvent, MessageIdentity, MessagePart, PartIdentity, ScopedGap,
};
use crate::model::Model;

use super::common::{
    compute_content_sha256_inner, emit_text_node_parts, json_timestamp, make_asset_ref_part,
    parse_role, ProjectContext, ProjectedConversation,
};

/// Project an OpenAI or ChatGPT Exporter `mapping` JSON object.
pub fn project_mapping_conversation(
    node: &JsonNode,
    object_id: &str,
    route: &str,
    profile: &str,
    ctx: &mut ProjectContext,
) -> Option<ProjectedConversation> {
    let mapping = node.get("mapping")?.as_object_entries()?;
    let native_id = node
        .get("conversation_id")
        .and_then(JsonNode::as_str)
        .or_else(|| node.get("id").and_then(JsonNode::as_str))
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
    let created_at = node.get("create_time").and_then(json_timestamp);
    let updated_at = node.get("update_time").and_then(json_timestamp);
    let default_model = node
        .get("default_model_slug")
        .and_then(JsonNode::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let current_node = node
        .get("current_node")
        .and_then(JsonNode::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let mut mapping_index: HashMap<&str, &JsonNode> = HashMap::with_capacity(mapping.len());
    for (key, value) in mapping {
        mapping_index.insert(key.as_str(), value);
    }

    let mut gaps = Vec::new();
    let selected_path = build_canonical_path(&mapping_index, current_node.as_deref(), &mut gaps);
    let branch_ordinals: HashMap<&str, usize> = selected_path
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i))
        .collect();

    // Deterministic emission order: on-branch nodes in canonical order, then
    // every remaining off-branch node sorted lexicographically by node ID.
    let mut ordered_node_ids: Vec<&str> = Vec::with_capacity(mapping.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(mapping.len());
    for id in &selected_path {
        if mapping_index.contains_key(id.as_str()) && seen.insert(id.as_str()) {
            ordered_node_ids.push(id.as_str());
        }
    }
    let mut off_branch: Vec<&str> = mapping_index
        .keys()
        .copied()
        .filter(|id| !seen.contains(id))
        .collect();
    off_branch.sort_unstable();
    ordered_node_ids.extend(off_branch);

    let mut messages = Vec::new();
    let mut assets = Vec::new();

    for node_id in ordered_node_ids {
        let Some(entry) = mapping_index.get(node_id) else {
            continue;
        };
        let parent_node_id = entry
            .get("parent")
            .and_then(JsonNode::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let parent_message = parent_node_id
            .as_deref()
            .and_then(|pid| mapping_index.get(pid))
            .and_then(|p| p.get("message"))
            .filter(|m| m.is_object());
        let Some(message) = entry.get("message").filter(|m| m.is_object()) else {
            continue;
        };

        let on_branch = branch_ordinals.contains_key(node_id);
        let branch_ordinal = branch_ordinals.get(node_id).copied();

        if let Some(msg) = project_mapping_message(
            message,
            node_id,
            parent_node_id,
            parent_message,
            on_branch,
            branch_ordinal,
            service,
            conversation_seq,
            &native_id,
            object_id,
            ctx,
            &mut assets,
            &mut gaps,
        ) {
            messages.push(msg);
        }
    }

    let declared_kinds = vec![
        "operator".to_owned(),
        "assistant".to_owned(),
        "reasoning".to_owned(),
        "tool".to_owned(),
        "ambient".to_owned(),
        "unknown".to_owned(),
    ];

    let conversation = ConversationEvent {
        kind: "conversation".to_owned(),
        conversation_seq,
        service: service.to_owned(),
        route: route.to_owned(),
        profile: profile.to_owned(),
        native_id,
        title,
        created_at,
        updated_at,
        default_model,
        current_node,
        selected_path,
        object_ids: vec![object_id.to_owned()],
        coverage: ConversationCoverage {
            complete_graph: true,
            declared_kinds,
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

fn build_canonical_path(
    mapping: &HashMap<&str, &JsonNode>,
    current: Option<&str>,
    gaps: &mut Vec<ScopedGap>,
) -> Vec<String> {
    let Some(start) = current else {
        return Vec::new();
    };
    let mut path = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor = Some(start);
    while let Some(node_id) = cursor {
        if !seen.insert(node_id) {
            gaps.push(ScopedGap {
                object_id: None,
                pointer: Some(format!("/mapping/{}", escape_pointer_segment(node_id))),
                span: None,
                reason: "mapping-cycle".to_owned(),
                detail: Some(format!("cycle detected at mapping node {node_id}")),
            });
            break;
        }
        let Some(node) = mapping.get(node_id) else {
            gaps.push(ScopedGap {
                object_id: None,
                pointer: Some(format!("/mapping/{}", escape_pointer_segment(node_id))),
                span: None,
                reason: "dangling-mapping-node".to_owned(),
                detail: Some(format!("referenced mapping node {node_id} is absent")),
            });
            break;
        };
        path.push(node_id.to_owned());
        cursor = node
            .get("parent")
            .and_then(JsonNode::as_str)
            .filter(|s| !s.is_empty());
    }
    path.reverse();
    path
}

#[allow(clippy::too_many_arguments)]
fn project_mapping_message(
    message: &JsonNode,
    node_id: &str,
    parent_node_id: Option<String>,
    parent_message: Option<&JsonNode>,
    on_branch: bool,
    branch_ordinal: Option<usize>,
    service: &str,
    conversation_seq: u64,
    conversation_native_id: &str,
    object_id: &str,
    ctx: &mut ProjectContext,
    assets: &mut Vec<AssetEvent>,
    gaps: &mut Vec<ScopedGap>,
) -> Option<MessageEvent> {
    let raw_author_role = message
        .get("author")
        .and_then(|a| a.get("role"))
        .and_then(JsonNode::as_str);
    let author_role = parse_role(raw_author_role);
    let recipient = message
        .get("recipient")
        .and_then(JsonNode::as_str)
        .map(str::to_owned);
    let content_node = message.get("content");
    let content_type = content_node
        .and_then(|c| c.get("content_type"))
        .and_then(JsonNode::as_str)
        .or_else(|| message.get("content_type").and_then(JsonNode::as_str));

    let is_tool_call = author_role == Some("assistant")
        && recipient
            .as_deref()
            .is_some_and(|r| !r.is_empty() && r != "all")
        && !matches!(
            content_type,
            Some(
                "thoughts" | "reasoning_recap" | "user_editable_context" | "model_editable_context"
            )
        );
    let is_tool_result = author_role == Some("tool");

    let role = match content_type {
        Some("thoughts" | "reasoning_recap") => "reasoning",
        Some("user_editable_context" | "model_editable_context") => "system",
        _ if is_tool_call => "tool",
        _ => author_role.unwrap_or("unknown"),
    };

    let hidden = message
        .get("metadata")
        .and_then(|m| m.get("is_visually_hidden_from_conversation"))
        .and_then(JsonNode::as_bool)
        == Some(true);

    let message_kind = if role == "tool" {
        "tool"
    } else if role == "reasoning" {
        "reasoning"
    } else if matches!(
        content_type,
        Some("user_editable_context" | "model_editable_context")
    ) || hidden
    {
        "ambient"
    } else if role == "user" {
        "operator"
    } else if role == "assistant" {
        "assistant"
    } else if matches!(role, "system" | "developer") {
        "ambient"
    } else {
        "unknown"
    };

    if author_role.is_none() {
        gaps.push(ScopedGap {
            object_id: Some(object_id.to_owned()),
            pointer: Some(format!(
                "/mapping/{}/message",
                escape_pointer_segment(node_id)
            )),
            span: message.raw_span(),
            reason: "unknown-author-role".to_owned(),
            detail: raw_author_role.map(|r| format!("unrecognized author role {r:?}")),
        });
    }

    let msg_ptr = format!("/mapping/{}/message", escape_pointer_segment(node_id));
    let mut parts: Vec<MessagePart> = Vec::new();
    let asset_start = assets.len();
    ctx.pending_canonical_text_digests.clear();

    if let Some(content) = content_node {
        extract_json_content_parts(
            content,
            message,
            &msg_ptr,
            content_type,
            service,
            conversation_seq,
            conversation_native_id,
            node_id,
            object_id,
            ctx,
            &mut parts,
            assets,
        );
    }

    // Record declared message.metadata.attachments as associated assets.
    if let Some(attachments) = message
        .get("metadata")
        .and_then(|m| m.get("attachments"))
        .and_then(JsonNode::as_array)
    {
        for (idx, att) in attachments.iter().enumerate() {
            let att_ptr = format!("{msg_ptr}/metadata/attachments/{idx}");
            let att_id = att.get("id").and_then(JsonNode::as_str);
            let att_name = att.get("name").and_then(JsonNode::as_str);
            let mime = att.get("mime_type").and_then(JsonNode::as_str);
            let size = att.get("size").and_then(JsonNode::as_u64);
            let kind = mime.map_or("document", asset_kind_from_media_type);
            let native_file_id = att_id
                .and_then(extract_native_file_id)
                .or_else(|| att_id.map(str::to_owned));
            if let Some(fid) = &native_file_id {
                ctx.record_file_hint(fid, kind);
            }
            let asset_id = ctx.alloc_asset_id();
            let part_index = parts.len();
            let mut meta = serde_json::Map::new();
            if let Some(name) = att_name {
                meta.insert("name".to_owned(), json!(name));
            }
            assets.push(AssetEvent {
                kind: "asset".to_owned(),
                asset_id: asset_id.clone(),
                identity: att_id.map(str::to_owned),
                native_file_id,
                asset_kind: kind.to_owned(),
                media_type: mime.map(str::to_owned),
                decoded_sha256: None,
                decoded_bytes: size,
                location: AssetLocation::ReferenceOnly {
                    object_id: object_id.to_owned(),
                    pointer: att_ptr.clone(),
                    uri: att_id.map(str::to_owned),
                },
                association: AssetAssociation {
                    conversation_seq: Some(conversation_seq),
                    conversation_native_id: Some(conversation_native_id.to_owned()),
                    node_id: Some(node_id.to_owned()),
                    part_index: Some(part_index),
                    basis: "source-declared".to_owned(),
                    containment: true,
                },
                metadata: (!meta.is_empty()).then_some(Value::Object(meta)),
            });
            parts.push(make_asset_ref_part(
                part_index,
                service,
                conversation_native_id,
                node_id,
                "attachment",
                object_id,
                att_ptr,
                att.raw_span(),
                asset_id,
            ));
        }
    }

    let model = extract_message_model(message);
    let channel = message
        .get("channel")
        .and_then(JsonNode::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let created_at = message.get("create_time").and_then(json_timestamp);
    let updated_at = message.get("update_time").and_then(json_timestamp);
    let native_message_id = message
        .get("id")
        .and_then(JsonNode::as_str)
        .filter(|id| !id.is_empty() && *id != node_id)
        .map(str::to_owned);

    let tool = build_intake_tool_info(
        message,
        node_id,
        parent_node_id.as_deref(),
        parent_message,
        recipient.as_deref(),
        content_type,
        is_tool_call,
        is_tool_result,
    );

    let asset_map: HashMap<&str, &AssetEvent> = assets[asset_start..]
        .iter()
        .map(|a| (a.asset_id.as_str(), a))
        .collect();
    let canonical_digests = std::mem::take(&mut ctx.pending_canonical_text_digests);
    let content_sha256 =
        compute_content_sha256_inner(role, message_kind, &parts, &asset_map, &canonical_digests);

    Some(MessageEvent {
        kind: "message".to_owned(),
        conversation_seq,
        identity: MessageIdentity {
            service: service.to_owned(),
            conversation: conversation_native_id.to_owned(),
            node: node_id.to_owned(),
        },
        node_id: node_id.to_owned(),
        native_message_id,
        parent_node_id,
        on_branch,
        branch_ordinal,
        role: role.to_owned(),
        message_kind: message_kind.to_owned(),
        model,
        channel,
        recipient,
        created_at,
        updated_at,
        object_id: object_id.to_owned(),
        pointer: msg_ptr,
        content_sha256,
        tool,
        parts,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn extract_json_content_parts(
    content: &JsonNode,
    message: &JsonNode,
    msg_ptr: &str,
    content_type: Option<&str>,
    service: &str,
    conversation_seq: u64,
    conversation_native_id: &str,
    node_id: &str,
    object_id: &str,
    ctx: &mut ProjectContext,
    parts: &mut Vec<MessagePart>,
    assets: &mut Vec<AssetEvent>,
) {
    // Plain string content directly on `message.content`.
    match content {
        JsonNode::String(_) | JsonNode::LiftedString(_) => {
            emit_text_node_parts(
                content,
                message,
                format!("{msg_ptr}/content"),
                "text",
                "text",
                service,
                conversation_seq,
                conversation_native_id,
                node_id,
                object_id,
                ctx,
                parts,
                assets,
            );
            return;
        }
        _ => {}
    }

    match content_type {
        Some("thoughts") => {
            if let Some(items) = content.get("thoughts").and_then(JsonNode::as_array) {
                for (i, item) in items.iter().enumerate() {
                    if let Some(summary) = item.get("summary") {
                        if has_non_empty_text(summary) {
                            emit_text_node_parts(
                                summary,
                                message,
                                format!("{msg_ptr}/content/thoughts/{i}/summary"),
                                "reasoning",
                                "thought-summary",
                                service,
                                conversation_seq,
                                conversation_native_id,
                                node_id,
                                object_id,
                                ctx,
                                parts,
                                assets,
                            );
                        }
                    }
                    if let Some(body) = item.get("content") {
                        if has_non_empty_text(body) {
                            emit_text_node_parts(
                                body,
                                message,
                                format!("{msg_ptr}/content/thoughts/{i}/content"),
                                "reasoning",
                                "thought",
                                service,
                                conversation_seq,
                                conversation_native_id,
                                node_id,
                                object_id,
                                ctx,
                                parts,
                                assets,
                            );
                        }
                    }
                }
            }
        }
        Some("reasoning_recap") => {
            if let Some(body) = content.get("content") {
                if has_non_empty_text(body) {
                    emit_text_node_parts(
                        body,
                        message,
                        format!("{msg_ptr}/content/content"),
                        "reasoning",
                        "reasoning_recap",
                        service,
                        conversation_seq,
                        conversation_native_id,
                        node_id,
                        object_id,
                        ctx,
                        parts,
                        assets,
                    );
                }
            }
        }
        Some("code" | "tether_browsing_code") => {
            let native_kind = content_type.unwrap_or("code");
            if let Some(text) = content.get("text") {
                emit_text_node_parts(
                    text,
                    message,
                    format!("{msg_ptr}/content/text"),
                    "code",
                    native_kind,
                    service,
                    conversation_seq,
                    conversation_native_id,
                    node_id,
                    object_id,
                    ctx,
                    parts,
                    assets,
                );
            }
        }
        Some("execution_output") => {
            if let Some(text) = content.get("text") {
                emit_text_node_parts(
                    text,
                    message,
                    format!("{msg_ptr}/content/text"),
                    "tool-output",
                    "execution_output",
                    service,
                    conversation_seq,
                    conversation_native_id,
                    node_id,
                    object_id,
                    ctx,
                    parts,
                    assets,
                );
            }
        }
        Some("tether_browsing_display") => {
            if let Some(result) = content.get("result").filter(|r| has_non_empty_text(r)) {
                emit_text_node_parts(
                    result,
                    message,
                    format!("{msg_ptr}/content/result"),
                    "tool-output",
                    "tether_browsing_display",
                    service,
                    conversation_seq,
                    conversation_native_id,
                    node_id,
                    object_id,
                    ctx,
                    parts,
                    assets,
                );
            } else if let Some(summary) = content.get("summary").filter(|s| has_non_empty_text(s)) {
                emit_text_node_parts(
                    summary,
                    message,
                    format!("{msg_ptr}/content/summary"),
                    "tool-output",
                    "tether_browsing_display",
                    service,
                    conversation_seq,
                    conversation_native_id,
                    node_id,
                    object_id,
                    ctx,
                    parts,
                    assets,
                );
            }
        }
        Some("tether_quote") => {
            if let Some(text) = content.get("text") {
                emit_text_node_parts(
                    text,
                    message,
                    format!("{msg_ptr}/content/text"),
                    "text",
                    "tether_quote",
                    service,
                    conversation_seq,
                    conversation_native_id,
                    node_id,
                    object_id,
                    ctx,
                    parts,
                    assets,
                );
            }
        }
        Some("computer_output") => {
            if let Some(state) = content.get("state") {
                for field in ["text", "dom", "title", "url"] {
                    if let Some(val) = state.get(field).filter(|v| has_non_empty_text(v)) {
                        emit_text_node_parts(
                            val,
                            message,
                            format!("{msg_ptr}/content/state/{field}"),
                            "tool-output",
                            "computer_output",
                            service,
                            conversation_seq,
                            conversation_native_id,
                            node_id,
                            object_id,
                            ctx,
                            parts,
                            assets,
                        );
                    }
                }
            }
            if let Some(shot) = content.get("screenshot") {
                extract_asset_object_part(
                    shot,
                    format!("{msg_ptr}/content/screenshot"),
                    "image_asset_pointer",
                    service,
                    conversation_seq,
                    conversation_native_id,
                    node_id,
                    object_id,
                    ctx,
                    parts,
                    assets,
                );
            }
        }
        Some("system_error") => {
            if let Some(text) = content.get("text") {
                emit_text_node_parts(
                    text,
                    message,
                    format!("{msg_ptr}/content/text"),
                    "error",
                    "system_error",
                    service,
                    conversation_seq,
                    conversation_native_id,
                    node_id,
                    object_id,
                    ctx,
                    parts,
                    assets,
                );
            }
        }
        Some("user_editable_context") => {
            for field in ["user_profile", "user_instructions"] {
                if let Some(val) = content.get(field) {
                    if has_non_empty_text(val) {
                        emit_text_node_parts(
                            val,
                            message,
                            format!("{msg_ptr}/content/{field}"),
                            "text",
                            field,
                            service,
                            conversation_seq,
                            conversation_native_id,
                            node_id,
                            object_id,
                            ctx,
                            parts,
                            assets,
                        );
                    }
                }
            }
        }
        Some("model_editable_context") => {
            if let Some(val) = content.get("model_set_context") {
                if has_non_empty_text(val) {
                    emit_text_node_parts(
                        val,
                        message,
                        format!("{msg_ptr}/content/model_set_context"),
                        "text",
                        "model_set_context",
                        service,
                        conversation_seq,
                        conversation_native_id,
                        node_id,
                        object_id,
                        ctx,
                        parts,
                        assets,
                    );
                }
            }
        }
        _ => {
            let parts_array = content
                .get("parts")
                .and_then(JsonNode::as_array)
                .map(|arr| (arr, format!("{msg_ptr}/content/parts")))
                .or_else(|| {
                    message
                        .get("parts")
                        .and_then(JsonNode::as_array)
                        .map(|arr| (arr, format!("{msg_ptr}/parts")))
                });
            if let Some((items, base_ptr)) = parts_array {
                for (i, item) in items.iter().enumerate() {
                    let item_ptr = format!("{base_ptr}/{i}");
                    match item {
                        JsonNode::String(_) | JsonNode::LiftedString(_) => {
                            emit_text_node_parts(
                                item,
                                message,
                                item_ptr,
                                "text",
                                "text",
                                service,
                                conversation_seq,
                                conversation_native_id,
                                node_id,
                                object_id,
                                ctx,
                                parts,
                                assets,
                            );
                        }
                        JsonNode::Object { .. } => {
                            extract_structured_array_part(
                                item,
                                message,
                                item_ptr,
                                service,
                                conversation_seq,
                                conversation_native_id,
                                node_id,
                                object_id,
                                ctx,
                                parts,
                                assets,
                            );
                        }
                        _ => {
                            let part_index = parts.len();
                            parts.push(MessagePart {
                                part_index,
                                part_identity: PartIdentity {
                                    service: service.to_owned(),
                                    conversation: conversation_native_id.to_owned(),
                                    node: node_id.to_owned(),
                                    part: part_index,
                                },
                                kind: "unknown".to_owned(),
                                native_kind: "scalar".to_owned(),
                                object_id: object_id.to_owned(),
                                pointer: item_ptr,
                                raw_span: item.raw_span(),
                                derived: false,
                                text: None,
                                text_sha256: None,
                                text_bytes: None,
                                text_chars: None,
                                lifted: false,
                                prefix: None,
                                asset_id: None,
                                descriptor: Some(
                                    content::bounded_shape(&item.to_bounded_value()).text,
                                ),
                            });
                        }
                    }
                }
            } else {
                let part_index = parts.len();
                parts.push(MessagePart {
                    part_index,
                    part_identity: PartIdentity {
                        service: service.to_owned(),
                        conversation: conversation_native_id.to_owned(),
                        node: node_id.to_owned(),
                        part: part_index,
                    },
                    kind: "unknown".to_owned(),
                    native_kind: content_type.unwrap_or("unknown").to_owned(),
                    object_id: object_id.to_owned(),
                    pointer: format!("{msg_ptr}/content"),
                    raw_span: content.raw_span(),
                    derived: false,
                    text: None,
                    text_sha256: None,
                    text_bytes: None,
                    text_chars: None,
                    lifted: false,
                    prefix: None,
                    asset_id: None,
                    descriptor: Some(content::bounded_shape(&content.to_bounded_value()).text),
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_structured_array_part(
    item: &JsonNode,
    message: &JsonNode,
    item_ptr: String,
    service: &str,
    conversation_seq: u64,
    conversation_native_id: &str,
    node_id: &str,
    object_id: &str,
    ctx: &mut ProjectContext,
    parts: &mut Vec<MessagePart>,
    assets: &mut Vec<AssetEvent>,
) {
    let native_kind = item
        .get("type")
        .and_then(JsonNode::as_str)
        .or_else(|| item.get("content_type").and_then(JsonNode::as_str))
        .unwrap_or("unknown");

    match native_kind {
        "input_text" | "output_text" | "text" => {
            if let Some(text) = item.get("text") {
                emit_text_node_parts(
                    text,
                    message,
                    format!("{item_ptr}/text"),
                    "text",
                    native_kind,
                    service,
                    conversation_seq,
                    conversation_native_id,
                    node_id,
                    object_id,
                    ctx,
                    parts,
                    assets,
                );
                return;
            }
        }
        "transcription"
        | "input_audio_transcription"
        | "audio_transcript"
        | "audio_transcription" => {
            if let Some((field, text)) = item
                .get("text")
                .map(|t| ("text", t))
                .or_else(|| item.get("transcript").map(|t| ("transcript", t)))
            {
                emit_text_node_parts(
                    text,
                    message,
                    format!("{item_ptr}/{field}"),
                    "transcription",
                    native_kind,
                    service,
                    conversation_seq,
                    conversation_native_id,
                    node_id,
                    object_id,
                    ctx,
                    parts,
                    assets,
                );
                return;
            }
        }
        "image"
        | "input_image"
        | "output_image"
        | "audio"
        | "image_asset_pointer"
        | "audio_asset_pointer"
        | "video_container_asset_pointer"
        | "file"
        | "input_file"
        | "output_file"
        | "file_reference" => {
            extract_asset_object_part(
                item,
                item_ptr,
                native_kind,
                service,
                conversation_seq,
                conversation_native_id,
                node_id,
                object_id,
                ctx,
                parts,
                assets,
            );
            return;
        }
        "real_time_user_audio_video_asset_pointer" => {
            let mut emitted = false;
            if let Some(audio) = item.get("audio_asset_pointer").filter(|v| v.is_object()) {
                extract_asset_object_part(
                    audio,
                    format!("{item_ptr}/audio_asset_pointer"),
                    "audio_asset_pointer",
                    service,
                    conversation_seq,
                    conversation_native_id,
                    node_id,
                    object_id,
                    ctx,
                    parts,
                    assets,
                );
                emitted = true;
            }
            if let Some(video) = item
                .get("video_container_asset_pointer")
                .filter(|v| v.is_object())
            {
                extract_asset_object_part(
                    video,
                    format!("{item_ptr}/video_container_asset_pointer"),
                    "video_container_asset_pointer",
                    service,
                    conversation_seq,
                    conversation_native_id,
                    node_id,
                    object_id,
                    ctx,
                    parts,
                    assets,
                );
                emitted = true;
            }
            if let Some(frames) = item
                .get("frames_asset_pointers")
                .and_then(JsonNode::as_array)
            {
                for (fi, frame) in frames.iter().enumerate() {
                    if frame.is_object() {
                        extract_asset_object_part(
                            frame,
                            format!("{item_ptr}/frames_asset_pointers/{fi}"),
                            "image_asset_pointer",
                            service,
                            conversation_seq,
                            conversation_native_id,
                            node_id,
                            object_id,
                            ctx,
                            parts,
                            assets,
                        );
                        emitted = true;
                    }
                }
            }
            if emitted {
                return;
            }
        }
        _ => {}
    }

    let part_index = parts.len();
    parts.push(MessagePart {
        part_index,
        part_identity: PartIdentity {
            service: service.to_owned(),
            conversation: conversation_native_id.to_owned(),
            node: node_id.to_owned(),
            part: part_index,
        },
        kind: "unknown".to_owned(),
        native_kind: native_kind.to_owned(),
        object_id: object_id.to_owned(),
        pointer: item_ptr,
        raw_span: item.raw_span(),
        derived: false,
        text: None,
        text_sha256: None,
        text_bytes: None,
        text_chars: None,
        lifted: false,
        prefix: None,
        asset_id: None,
        descriptor: Some(content::bounded_shape(&item.to_bounded_value()).text),
    });
}

#[allow(clippy::too_many_arguments)]
fn extract_asset_object_part(
    item: &JsonNode,
    item_ptr: String,
    native_kind: &str,
    service: &str,
    conversation_seq: u64,
    conversation_native_id: &str,
    node_id: &str,
    object_id: &str,
    ctx: &mut ProjectContext,
    parts: &mut Vec<MessagePart>,
    assets: &mut Vec<AssetEvent>,
) {
    let uri_field = ["asset_pointer", "uri", "url", "href"]
        .into_iter()
        .find_map(|key| item.get(key).map(|v| (key, v)));

    let part_index = parts.len();
    let asset_id = ctx.alloc_asset_id();

    let mut meta = serde_json::Map::new();
    for key in ["width", "height", "size_bytes", "bytes", "format", "name"] {
        if let Some(v) = item.get(key) {
            meta.insert(key.to_owned(), v.to_bounded_value());
        }
    }
    let metadata = (!meta.is_empty()).then_some(Value::Object(meta));
    let recorded_bytes = ["size_bytes", "bytes", "size", "byte_count"]
        .into_iter()
        .find_map(|k| item.get(k).and_then(JsonNode::as_u64));

    if let Some((field_key, JsonNode::LiftedString(ls))) = uri_field {
        if let Some(uri) = ls.data_uris.first() {
            let field_ptr = format!("{item_ptr}/{field_key}");
            let asset_kind = asset_kind_from_part_kind(native_kind)
                .unwrap_or_else(|| asset_kind_from_media_type(&uri.media_type));
            assets.push(AssetEvent {
                kind: "asset".to_owned(),
                asset_id: asset_id.clone(),
                identity: None,
                native_file_id: None,
                asset_kind: asset_kind.to_owned(),
                media_type: Some(uri.media_type.clone()),
                decoded_sha256: Some(uri.decoded_sha256.clone()),
                decoded_bytes: Some(uri.decoded_bytes),
                location: AssetLocation::InlineDataUri {
                    object_id: object_id.to_owned(),
                    pointer: field_ptr.clone(),
                    uri_span: uri.uri_span,
                    payload_span: uri.payload_span,
                    encoding: uri.encoding.clone(),
                },
                association: AssetAssociation {
                    conversation_seq: Some(conversation_seq),
                    conversation_native_id: Some(conversation_native_id.to_owned()),
                    node_id: Some(node_id.to_owned()),
                    part_index: Some(part_index),
                    basis: "node-part-position".to_owned(),
                    containment: true,
                },
                metadata,
            });
            parts.push(make_asset_ref_part(
                part_index,
                service,
                conversation_native_id,
                node_id,
                native_kind,
                object_id,
                field_ptr,
                Some(ls.raw_span),
                asset_id,
            ));
            return;
        }
    }

    let (pointer, raw_span, uri_str) = match uri_field {
        Some((field_key, JsonNode::String(s))) => (
            format!("{item_ptr}/{field_key}"),
            Some(s.raw_span),
            Some(s.value.as_str()),
        ),
        _ => (item_ptr.clone(), item.raw_span(), None),
    };

    let native_file_id = uri_str.and_then(extract_native_file_id).or_else(|| {
        ["file_id", "fileId"]
            .into_iter()
            .find_map(|k| item.get(k).and_then(JsonNode::as_str).map(str::to_owned))
    });
    let format_hint = item
        .get("format")
        .and_then(JsonNode::as_str)
        .or_else(|| item.get("mime_type").and_then(JsonNode::as_str));
    let media_type = format_hint.map(|fmt| match fmt.to_ascii_lowercase().as_str() {
        "wav" => "audio/wav".to_owned(),
        "mp3" => "audio/mpeg".to_owned(),
        "ogg" | "opus" => "audio/ogg".to_owned(),
        "flac" => "audio/flac".to_owned(),
        "png" => "image/png".to_owned(),
        "jpg" | "jpeg" => "image/jpeg".to_owned(),
        "webp" => "image/webp".to_owned(),
        other if other.contains('/') => other.to_owned(),
        other => other.to_owned(),
    });
    let asset_kind = asset_kind_from_part_kind(native_kind)
        .or_else(|| media_type.as_deref().map(asset_kind_from_media_type))
        .unwrap_or("binary");

    if let Some(fid) = &native_file_id {
        ctx.record_file_hint(fid, asset_kind);
    }

    assets.push(AssetEvent {
        kind: "asset".to_owned(),
        asset_id: asset_id.clone(),
        identity: uri_str
            .map(str::to_owned)
            .or_else(|| native_file_id.clone()),
        native_file_id,
        asset_kind: asset_kind.to_owned(),
        media_type,
        decoded_sha256: None,
        decoded_bytes: recorded_bytes,
        location: AssetLocation::ReferenceOnly {
            object_id: object_id.to_owned(),
            pointer: pointer.clone(),
            uri: uri_str.map(str::to_owned),
        },
        association: AssetAssociation {
            conversation_seq: Some(conversation_seq),
            conversation_native_id: Some(conversation_native_id.to_owned()),
            node_id: Some(node_id.to_owned()),
            part_index: Some(part_index),
            basis: "node-part-position".to_owned(),
            containment: true,
        },
        metadata,
    });
    parts.push(make_asset_ref_part(
        part_index,
        service,
        conversation_native_id,
        node_id,
        native_kind,
        object_id,
        pointer,
        raw_span,
        asset_id,
    ));
}

fn has_non_empty_text(node: &JsonNode) -> bool {
    match node {
        JsonNode::String(s) => !s.value.is_empty(),
        JsonNode::LiftedString(ls) => ls.decoded_bytes > 0,
        _ => false,
    }
}

fn extract_message_model(message: &JsonNode) -> Option<Model> {
    let metadata = message.get("metadata")?;
    let id = metadata
        .get("resolved_model_slug")
        .and_then(JsonNode::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            metadata
                .get("model_slug")
                .and_then(JsonNode::as_str)
                .filter(|s| !s.is_empty())
        })?;
    let variant = metadata
        .get("thinking_effort")
        .and_then(JsonNode::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(Model {
        id: id.to_owned(),
        variant,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_intake_tool_info(
    message: &JsonNode,
    node_id: &str,
    parent_node_id: Option<&str>,
    parent_message: Option<&JsonNode>,
    recipient: Option<&str>,
    content_type: Option<&str>,
    is_tool_call: bool,
    is_tool_result: bool,
) -> Option<IntakeToolInfo> {
    if is_tool_call {
        return Some(IntakeToolInfo {
            event_kind: "tool-call".to_owned(),
            subtype: content_type.unwrap_or("openai-tool-call").to_owned(),
            name: recipient.map(str::to_owned),
            call_id: Some(node_id.to_owned()),
            status: message
                .get("status")
                .and_then(JsonNode::as_str)
                .map(str::to_owned),
        });
    }
    if is_tool_result {
        let name = message
            .get("author")
            .and_then(|a| a.get("name"))
            .and_then(JsonNode::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let call_id = parent_node_id
            .filter(|_| {
                parent_message.is_some_and(|parent| {
                    let parent_role = parse_role(
                        parent
                            .get("author")
                            .and_then(|a| a.get("role"))
                            .and_then(JsonNode::as_str),
                    );
                    let parent_recip = parent.get("recipient").and_then(JsonNode::as_str);
                    parent_role == Some("assistant")
                        && parent_recip.is_some_and(|r| !r.is_empty() && r != "all")
                })
            })
            .map(str::to_owned);
        let status = if content_type == Some("system_error") {
            Some("error".to_owned())
        } else {
            message
                .get("status")
                .and_then(JsonNode::as_str)
                .map(str::to_owned)
        };
        return Some(IntakeToolInfo {
            event_kind: "tool-result".to_owned(),
            subtype: content_type.unwrap_or("openai-tool-result").to_owned(),
            name,
            call_id,
            status,
        });
    }
    None
}
