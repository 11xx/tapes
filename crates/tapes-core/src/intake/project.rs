//! Profile projections for `tapes-intake/1`:
//! - `openai-mapping/1` (`service: "chatgpt"`, `route: "openai-export"`)
//! - `chatgpt-exporter/1` (`service: "chatgpt"`, `route: "chatgpt-exporter"`)
//! - `perplexity/1` (`service: "perplexity"`, `route: "perplexity"`)
//! - `cos/1` (`service: "chatgpt"`, `route: "cos"`)
//!
//! Projections emit all graph nodes (on and off the selected branch) without
//! node, part, or body length caps, keep verbatim text located by RFC 6901
//! pointer and raw byte span, and carry inline text only when derived.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::content::{self, ContentPart};
use crate::input::dil;
use crate::input::NormalizedRecord;
use crate::intake::json_stream::{escape_pointer_segment, hex_sha256, JsonNode, LiftedString};
use crate::intake::media::{
    asset_kind_from_media_type, asset_kind_from_part_kind, extract_native_file_id,
};
use crate::intake::wire::{
    AssetAssociation, AssetEvent, AssetLocation, ConversationCoverage, ConversationEvent,
    IntakeToolInfo, MessageEvent, MessageIdentity, MessagePart, PartIdentity, ScopedGap,
    MESSAGE_CONTENT_DIGEST_VERSION, PROFILE_CHATGPT_EXPORTER_V1, PROFILE_COS_V1,
    PROFILE_OPENAI_MAPPING_V1, PROFILE_PERPLEXITY_V1,
};
use crate::model::{ByteSpan, Model, Role, TurnKind};

/// Output of projecting one conversation into `tapes-intake/1` events.
pub struct ProjectedConversation {
    pub conversation: ConversationEvent,
    pub messages: Vec<MessageEvent>,
    pub assets: Vec<AssetEvent>,
}

/// Mutable counters and cross-reference hints shared across one intake stream.
pub struct ProjectContext {
    next_conversation_seq: u64,
    next_asset_seq: u64,
    /// `native_file_id -> asset_kind` gathered from message parts so standalone
    /// `.dat` container members can also inherit part-level audio/media hints.
    pub file_kind_hints: HashMap<String, String>,
    /// `conversation_native_id -> conversation_seq` recorded as conversations emit.
    pub conversation_seqs: HashMap<String, u64>,
    /// Per-message canonical text SHA-256 overrides keyed by `part_index`,
    /// substituting `\0DATA_URI_REF:{idx}\0` with `data-sha256:{decoded_sha256}`
    /// so `content_sha256` stays independent of stream-global asset IDs.
    pending_canonical_text_digests: HashMap<usize, String>,
}

impl Default for ProjectContext {
    fn default() -> Self {
        Self::new()
    }
}

impl ProjectContext {
    pub fn new() -> Self {
        Self {
            next_conversation_seq: 1,
            next_asset_seq: 1,
            file_kind_hints: HashMap::new(),
            conversation_seqs: HashMap::new(),
            pending_canonical_text_digests: HashMap::new(),
        }
    }

    pub fn alloc_conversation_seq(&mut self) -> u64 {
        let seq = self.next_conversation_seq;
        self.next_conversation_seq += 1;
        seq
    }

    pub fn alloc_asset_id(&mut self) -> String {
        let id = format!("asset-{}", self.next_asset_seq);
        self.next_asset_seq += 1;
        id
    }

    pub fn record_file_hint(&mut self, native_file_id: &str, asset_kind: &str) {
        self.file_kind_hints
            .entry(native_file_id.to_owned())
            .or_insert_with(|| asset_kind.to_owned());
    }
}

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
fn extract_json_content_parts(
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

#[allow(clippy::too_many_arguments)]
fn emit_text_node_parts(
    text_node: &JsonNode,
    message: &JsonNode,
    pointer: String,
    part_kind: &str,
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
    match text_node {
        JsonNode::String(s) => {
            let needs_dil = part_kind == "text" && string_may_need_dil(&s.value, message);
            if needs_dil {
                let bounded_msg = message.to_bounded_value();
                let projected = dil::project_text_message(&s.value, &bounded_msg, &pointer);
                if projected.text != s.value {
                    let part_index = parts.len();
                    parts.push(make_derived_text_part(
                        part_index,
                        service,
                        conversation_native_id,
                        node_id,
                        part_kind,
                        native_kind,
                        object_id,
                        pointer,
                        Some(s.raw_span),
                        projected.text,
                    ));
                    return;
                }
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
                kind: part_kind.to_owned(),
                native_kind: native_kind.to_owned(),
                object_id: object_id.to_owned(),
                pointer,
                raw_span: Some(s.raw_span),
                derived: false,
                text: None,
                text_sha256: Some(s.decoded_sha256.clone()),
                text_bytes: Some(s.decoded_bytes),
                text_chars: Some(s.decoded_chars),
                lifted: false,
                prefix: None,
                asset_id: None,
                descriptor: None,
            });
        }
        JsonNode::LiftedString(ls) => {
            emit_lifted_string_parts(
                ls,
                pointer,
                part_kind,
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
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_lifted_string_parts(
    ls: &LiftedString,
    pointer: String,
    part_kind: &str,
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
    if ls.data_uris.is_empty() {
        // Plain text > 1 MiB: verbatim pointer + raw_span + prefix, never copied inline.
        let part_index = parts.len();
        parts.push(MessagePart {
            part_index,
            part_identity: PartIdentity {
                service: service.to_owned(),
                conversation: conversation_native_id.to_owned(),
                node: node_id.to_owned(),
                part: part_index,
            },
            kind: part_kind.to_owned(),
            native_kind: native_kind.to_owned(),
            object_id: object_id.to_owned(),
            pointer,
            raw_span: Some(ls.raw_span),
            derived: false,
            text: None,
            text_sha256: Some(ls.decoded_sha256.clone()),
            text_bytes: Some(ls.decoded_bytes),
            text_chars: Some(ls.decoded_chars),
            lifted: true,
            prefix: Some(ls.prefix.clone()),
            asset_id: None,
            descriptor: None,
        });
        return;
    }

    let is_whole_uri = ls.data_uris.len() == 1 && ls.data_uris[0].is_whole_string;
    let mut created_ids = Vec::with_capacity(ls.data_uris.len());
    for _ in &ls.data_uris {
        created_ids.push(ctx.alloc_asset_id());
    }

    if !is_whole_uri {
        let part_index = parts.len();
        if let Some(sanitized) = &ls.sanitized_text {
            let mut rendered = sanitized.clone();
            let mut canonical = sanitized.clone();
            for (idx, (uri, aid)) in ls.data_uris.iter().zip(created_ids.iter()).enumerate() {
                let marker = format!("\0DATA_URI_REF:{idx}\0");
                rendered = rendered.replace(&marker, &format!("asset:{aid}"));
                canonical =
                    canonical.replace(&marker, &format!("data-sha256:{}", uri.decoded_sha256));
            }
            ctx.pending_canonical_text_digests.insert(
                part_index,
                hex_sha256(&Sha256::digest(canonical.as_bytes())),
            );
            parts.push(make_derived_text_part(
                part_index,
                service,
                conversation_native_id,
                node_id,
                part_kind,
                native_kind,
                object_id,
                pointer.clone(),
                Some(ls.raw_span),
                rendered,
            ));
        } else {
            parts.push(MessagePart {
                part_index,
                part_identity: PartIdentity {
                    service: service.to_owned(),
                    conversation: conversation_native_id.to_owned(),
                    node: node_id.to_owned(),
                    part: part_index,
                },
                kind: part_kind.to_owned(),
                native_kind: native_kind.to_owned(),
                object_id: object_id.to_owned(),
                pointer: pointer.clone(),
                raw_span: Some(ls.raw_span),
                derived: false,
                text: None,
                text_sha256: Some(ls.decoded_sha256.clone()),
                text_bytes: Some(ls.decoded_bytes),
                text_chars: Some(ls.decoded_chars),
                lifted: true,
                prefix: Some(ls.prefix.clone()),
                asset_id: None,
                descriptor: None,
            });
        }
    }

    for (uri, asset_id) in ls.data_uris.iter().zip(created_ids) {
        let part_index = parts.len();
        let asset_kind = asset_kind_from_media_type(&uri.media_type);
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
                pointer: pointer.clone(),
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
            metadata: None,
        });
        parts.push(make_asset_ref_part(
            part_index,
            service,
            conversation_native_id,
            node_id,
            "inline-data-uri",
            object_id,
            pointer.clone(),
            Some(uri.uri_span),
            asset_id,
        ));
    }
}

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

/// Deterministic profile-level message content digest independent of outer JSON
/// envelope, object IDs, and stream-global asset ID counters.
pub fn compute_content_sha256(
    role: &str,
    message_kind: &str,
    parts: &[MessagePart],
    assets: &HashMap<&str, &AssetEvent>,
) -> String {
    compute_content_sha256_inner(role, message_kind, parts, assets, &HashMap::new())
}

fn compute_content_sha256_inner(
    role: &str,
    message_kind: &str,
    parts: &[MessagePart],
    assets: &HashMap<&str, &AssetEvent>,
    canonical_text_digests: &HashMap<usize, String>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(MESSAGE_CONTENT_DIGEST_VERSION.as_bytes());
    hasher.update([0]);
    hasher.update(role.as_bytes());
    hasher.update([0]);
    hasher.update(message_kind.as_bytes());
    hasher.update([0]);
    for part in parts {
        hasher.update(part.kind.as_bytes());
        hasher.update([0]);
        if let Some(canonical_sha) = canonical_text_digests.get(&part.part_index) {
            hasher.update(b"text\0");
            hasher.update(canonical_sha.as_bytes());
            hasher.update([0]);
        } else if let Some(sha) = &part.text_sha256 {
            hasher.update(b"text\0");
            if part.derived {
                if let Some(canonical_sha) = part
                    .text
                    .as_deref()
                    .and_then(|text| canonicalize_derived_asset_refs(text, assets))
                {
                    hasher.update(canonical_sha.as_bytes());
                } else {
                    hasher.update(sha.as_bytes());
                }
            } else {
                hasher.update(sha.as_bytes());
            }
            hasher.update([0]);
        } else if let Some(aid) = &part.asset_id {
            if let Some(asset) = assets.get(aid.as_str()) {
                if let Some(decoded) = &asset.decoded_sha256 {
                    hasher.update(b"asset-decoded\0");
                    hasher.update(decoded.as_bytes());
                    hasher.update([0]);
                } else if let Some(identity) = &asset.identity {
                    hasher.update(b"asset-ref\0");
                    hasher.update(identity.as_bytes());
                    hasher.update([0]);
                } else {
                    hasher.update(b"asset-anon\0");
                }
            } else {
                hasher.update(b"asset-anon\0");
            }
        } else if let Some(desc) = &part.descriptor {
            let desc_sha = hex_sha256(&Sha256::digest(desc.as_bytes()));
            hasher.update(b"desc\0");
            hasher.update(desc_sha.as_bytes());
            hasher.update([0]);
        } else {
            hasher.update(b"empty\0");
        }
    }
    hex_sha256(&hasher.finalize())
}

fn canonicalize_derived_asset_refs(
    text: &str,
    assets: &HashMap<&str, &AssetEvent>,
) -> Option<String> {
    if !text.contains("asset:") || assets.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut replaced = false;
    while let Some(rel) = text[cursor..].find("asset:") {
        let start = cursor + rel;
        out.push_str(&text[cursor..start]);
        let id_start = start + "asset:".len();
        let id_len = text[id_start..]
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            .count();
        let aid = &text[id_start..id_start + id_len];
        if let Some(asset) = assets.get(aid) {
            if matches!(asset.location, AssetLocation::InlineDataUri { .. }) {
                if let Some(decoded_sha) = &asset.decoded_sha256 {
                    out.push_str("data-sha256:");
                    out.push_str(decoded_sha);
                    replaced = true;
                    cursor = id_start + id_len;
                    continue;
                }
            }
        }
        out.push_str(&text[start..id_start + id_len]);
        cursor = id_start + id_len;
    }
    if !replaced {
        return None;
    }
    out.push_str(&text[cursor..]);
    Some(hex_sha256(&Sha256::digest(out.as_bytes())))
}

#[allow(clippy::too_many_arguments)]
fn make_derived_text_part(
    part_index: usize,
    service: &str,
    conversation_native_id: &str,
    node_id: &str,
    part_kind: &str,
    native_kind: &str,
    object_id: &str,
    pointer: String,
    raw_span: Option<ByteSpan>,
    text: String,
) -> MessagePart {
    let text_sha256 = hex_sha256(&Sha256::digest(text.as_bytes()));
    let text_bytes = text.len() as u64;
    let text_chars = text.chars().count() as u64;
    MessagePart {
        part_index,
        part_identity: PartIdentity {
            service: service.to_owned(),
            conversation: conversation_native_id.to_owned(),
            node: node_id.to_owned(),
            part: part_index,
        },
        kind: part_kind.to_owned(),
        native_kind: native_kind.to_owned(),
        object_id: object_id.to_owned(),
        pointer,
        raw_span,
        derived: true,
        text: Some(text),
        text_sha256: Some(text_sha256),
        text_bytes: Some(text_bytes),
        text_chars: Some(text_chars),
        lifted: false,
        prefix: None,
        asset_id: None,
        descriptor: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_asset_ref_part(
    part_index: usize,
    service: &str,
    conversation_native_id: &str,
    node_id: &str,
    native_kind: &str,
    object_id: &str,
    pointer: String,
    raw_span: Option<ByteSpan>,
    asset_id: String,
) -> MessagePart {
    MessagePart {
        part_index,
        part_identity: PartIdentity {
            service: service.to_owned(),
            conversation: conversation_native_id.to_owned(),
            node: node_id.to_owned(),
            part: part_index,
        },
        kind: "asset-ref".to_owned(),
        native_kind: native_kind.to_owned(),
        object_id: object_id.to_owned(),
        pointer,
        raw_span,
        derived: false,
        text: None,
        text_sha256: None,
        text_bytes: None,
        text_chars: None,
        lifted: false,
        prefix: None,
        asset_id: Some(asset_id),
        descriptor: None,
    }
}

fn has_non_empty_text(node: &JsonNode) -> bool {
    match node {
        JsonNode::String(s) => !s.value.is_empty(),
        JsonNode::LiftedString(ls) => ls.decoded_bytes > 0,
        _ => false,
    }
}

fn string_may_need_dil(text: &str, message: &JsonNode) -> bool {
    let has_pua = text.chars().any(|c| ('\u{E200}'..='\u{E20F}').contains(&c));
    if has_pua || text.contains(":::writing{") {
        return true;
    }
    let meta = message.get("metadata");
    if meta
        .and_then(|m| m.get("model_dil_v2"))
        .is_some_and(JsonNode::is_object)
    {
        return true;
    }
    if meta
        .and_then(|m| m.get("content_references"))
        .and_then(JsonNode::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return true;
    }
    if text.contains('【') && meta.and_then(|m| m.get("citations")).is_some() {
        return true;
    }
    [
        "<box",
        "<row",
        "<grid",
        "<card",
        "<svg",
        "<Chart",
        "<WritingBlock",
        "<AsyncImage",
        "<Cite",
        "<Link",
        "<MemoryCite",
        "<radio-group",
        "{#each ",
        "{@body ",
    ]
    .iter()
    .any(|needle| text.contains(needle))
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

fn parse_role(role: Option<&str>) -> Option<&'static str> {
    match role? {
        "user" | "human" => Some("user"),
        "assistant" | "bot" => Some("assistant"),
        "system" => Some("system"),
        "developer" => Some("developer"),
        "tool" | "toolResult" => Some("tool"),
        "reasoning" => Some("reasoning"),
        _ => None,
    }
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

pub fn json_timestamp(node: &JsonNode) -> Option<DateTime<Utc>> {
    if let Some(number) = node.as_f64() {
        return crate::input::unix_f64_to_datetime(number);
    }
    node.as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

fn cos_timestamp(node: &JsonNode) -> Option<DateTime<Utc>> {
    node.as_i64().and_then(DateTime::from_timestamp_millis)
}

/// Detect which profile/route matches a parsed JSON conversation object when
/// `--input-format auto` is active.
pub fn detect_json_record_route(node: &JsonNode) -> Option<(&'static str, &'static str)> {
    detect_json_record_route_with_hint(node, None)
}

/// Detect which profile/route matches a parsed JSON conversation object when
/// `--input-format auto` is active, optionally guided by a container-level
/// mapping-route hint. The hint applies only to `mapping`-shaped records so
/// Perplexity and flat `messages`/`entries` records keep detecting from their
/// own structure.
pub fn detect_json_record_route_with_hint(
    node: &JsonNode,
    mapping_route_hint: Option<(&'static str, &'static str)>,
) -> Option<(&'static str, &'static str)> {
    if node
        .get("context_uuid")
        .and_then(JsonNode::as_str)
        .is_some()
        && node.get("entries").and_then(JsonNode::as_array).is_some()
    {
        return Some(("perplexity", PROFILE_PERPLEXITY_V1));
    }
    if node.get("mapping").is_some_and(JsonNode::is_object) {
        if let Some(hint) = mapping_route_hint {
            return Some(hint);
        }
        if mapping_has_inline_image_asset_pointer(node) {
            return Some(("chatgpt-exporter", PROFILE_CHATGPT_EXPORTER_V1));
        }
        let has_conv_id = node
            .get("conversation_id")
            .and_then(JsonNode::as_str)
            .is_some();
        let has_id = node.get("id").and_then(JsonNode::as_str).is_some();
        if has_conv_id {
            return Some(("openai-export", PROFILE_OPENAI_MAPPING_V1));
        }
        if has_id
            || node
                .get("current_node")
                .and_then(JsonNode::as_str)
                .is_some()
        {
            return Some(("chatgpt-exporter", PROFILE_CHATGPT_EXPORTER_V1));
        }
        return Some(("openai-export", PROFILE_OPENAI_MAPPING_V1));
    }
    if node.get("messages").and_then(JsonNode::as_array).is_some()
        || node.get("entries").and_then(JsonNode::as_array).is_some()
    {
        return Some(("chatgpt-exporter", PROFILE_CHATGPT_EXPORTER_V1));
    }
    None
}

fn mapping_has_inline_image_asset_pointer(node: &JsonNode) -> bool {
    let Some(entries) = node.get("mapping").and_then(JsonNode::as_object_entries) else {
        return false;
    };
    for (_, entry) in entries {
        let Some(parts) = entry
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(JsonNode::as_array)
        else {
            continue;
        };
        for part in parts {
            if let Some(pointer) = part.get("asset_pointer") {
                match pointer {
                    JsonNode::LiftedString(lifted)
                        if lifted.data_uris.iter().any(|uri| {
                            uri.is_whole_string && uri.media_type.starts_with("image/")
                        }) =>
                    {
                        return true;
                    }
                    JsonNode::String(s) if s.value.starts_with("data:image/") => {
                        return true;
                    }
                    _ => {}
                }
            }
        }
    }
    false
}

/// Build an `AssetEvent` for a standalone OpenAI deep research report `.dat`
/// member (never appending its body to a conversation turn).
#[allow(clippy::too_many_arguments)]
pub fn build_deep_research_report_asset(
    value: &Value,
    member: &str,
    container_id: &str,
    object_id: &str,
    sha256: &str,
    bytes: u64,
    library_assoc: Option<&LibraryFileAssoc>,
    ctx: &mut ProjectContext,
) -> Option<AssetEvent> {
    let obj = value.as_object()?;
    let widget_state = obj.get("widget_state")?.as_object()?;
    let report_message = widget_state.get("report_message").filter(|v| v.is_object());
    let backing = obj
        .get("backing_conversation_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| library_assoc.and_then(|a| a.backing.clone()));
    let originating = library_assoc.and_then(|a| a.originating.clone());
    let origin_message = library_assoc.and_then(|a| a.origin_message.clone());
    let native_file_id = library_assoc.and_then(|a| a.file_id.clone()).or_else(|| {
        member
            .rsplit('/')
            .next()
            .and_then(|base| base.strip_suffix(".dat"))
            .map(str::to_owned)
    });
    let identity = obj
        .get("widget_session_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| native_file_id.clone());
    let conv_native_id = backing.clone().or_else(|| originating.clone());
    let conv_seq = conv_native_id
        .as_deref()
        .and_then(|id| ctx.conversation_seqs.get(id).copied());
    let basis = if conv_native_id.is_some() {
        "source-manifest"
    } else {
        "unassociated"
    };
    let containment = conv_native_id.is_some();

    let mut meta = BTreeMap::new();
    meta.insert(
        "report_pointer".to_owned(),
        json!("/widget_state/report_message"),
    );
    if let Some(b) = &backing {
        meta.insert("backing_conversation_id".to_owned(), json!(b));
    }
    if let Some(o) = &originating {
        meta.insert("originating_conversation_id".to_owned(), json!(o));
    }
    if let Some(status) = widget_state
        .get("status")
        .and_then(Value::as_str)
        .or_else(|| report_message.and_then(|m| m["status"].as_str()))
    {
        meta.insert("status".to_owned(), json!(status));
    }
    if let Some(author) = report_message.and_then(|m| m["author"]["role"].as_str()) {
        meta.insert("author".to_owned(), json!(author));
    }

    let asset_id = ctx.alloc_asset_id();
    Some(AssetEvent {
        kind: "asset".to_owned(),
        asset_id,
        identity,
        native_file_id,
        asset_kind: "deep-research-report".to_owned(),
        media_type: Some("application/json".to_owned()),
        decoded_sha256: Some(sha256.to_owned()),
        decoded_bytes: Some(bytes),
        location: AssetLocation::Object {
            object_id: object_id.to_owned(),
            container_id: container_id.to_owned(),
            member: member.to_owned(),
        },
        association: AssetAssociation {
            conversation_seq: conv_seq,
            conversation_native_id: conv_native_id,
            node_id: origin_message,
            part_index: None,
            basis: basis.to_owned(),
            containment,
        },
        metadata: Some(Value::Object(meta.into_iter().collect())),
    })
}

/// Library metadata association parsed from OpenAI `library_files.json`.
#[derive(Clone, Debug, Default)]
pub struct LibraryFileAssoc {
    pub file_id: Option<String>,
    pub backing: Option<String>,
    pub originating: Option<String>,
    pub origin_message: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intake::json_stream::parse_single_json;
    use base64::Engine as _;

    #[test]
    fn content_sha256_is_independent_of_stream_asset_counter_order() {
        let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload";
        let b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);
        let raw = format!(
            "{{\"id\":\"conv-order\",\"title\":\"Order Test\",\"current_node\":\"n1\",\"mapping\":{{\"n1\":{{\"id\":\"n1\",\"parent\":null,\"message\":{{\"id\":\"n1\",\"author\":{{\"role\":\"assistant\"}},\"content\":{{\"content_type\":\"text\",\"parts\":[\"See ![img](data:image/png;base64,{b64}) here.\"]}}}}}}}}}}"
        );
        let (node, _, _) = parse_single_json(raw.as_bytes()).unwrap();

        let mut ctx_first = ProjectContext::new();
        let proj_first = project_mapping_conversation(
            &node,
            "obj-1",
            "chatgpt-exporter",
            PROFILE_CHATGPT_EXPORTER_V1,
            &mut ctx_first,
        )
        .unwrap();

        let mut ctx_later = ProjectContext::new();
        for _ in 0..15 {
            let _ = ctx_later.alloc_asset_id();
        }
        let proj_later = project_mapping_conversation(
            &node,
            "obj-99",
            "chatgpt-exporter",
            PROFILE_CHATGPT_EXPORTER_V1,
            &mut ctx_later,
        )
        .unwrap();

        let msg_first = &proj_first.messages[0];
        let msg_later = &proj_later.messages[0];
        assert!(msg_first.parts[0]
            .text
            .as_deref()
            .unwrap()
            .contains("asset:asset-1"));
        assert!(msg_later.parts[0]
            .text
            .as_deref()
            .unwrap()
            .contains("asset:asset-16"));
        assert_eq!(msg_first.content_sha256, msg_later.content_sha256);

        let later_assets: HashMap<&str, &AssetEvent> = proj_later
            .assets
            .iter()
            .map(|a| (a.asset_id.as_str(), a))
            .collect();
        let recomputed = compute_content_sha256(
            &msg_later.role,
            &msg_later.message_kind,
            &msg_later.parts,
            &later_assets,
        );
        assert_eq!(recomputed, msg_first.content_sha256);
    }

    #[test]
    fn cos_tool_call_descriptor_is_bounded_shape() {
        let meta_raw = r#"{"conversationId":"conv-cos-bound","title":"Bound"}"#;
        let (meta_node, _, _) = parse_single_json(meta_raw.as_bytes()).unwrap();
        let huge = "x".repeat(50_000);
        let msg_raw = format!(
            "{{\"kind\":\"tool_call\",\"seq\":1,\"time\":1765000015000,\"call\":{{\"id\":\"call-big\",\"name\":\"exec\",\"payload\":\"{huge}\"}}}}"
        );
        let (msg_node, _, _) = parse_single_json(msg_raw.as_bytes()).unwrap();
        let mut ctx = ProjectContext::new();
        let projected = project_cos_conversation(
            &meta_node,
            "obj-meta",
            vec![CosParsedMessage {
                member: "messages/01.json".to_owned(),
                object_id: "obj-msg".to_owned(),
                node: msg_node,
            }],
            Vec::new(),
            &mut ctx,
        )
        .unwrap();
        assert_eq!(projected.messages.len(), 1);
        let descriptor = projected.messages[0].parts[0]
            .descriptor
            .as_deref()
            .unwrap();
        assert!(
            descriptor.len() <= content::MAX_DESCRIPTOR_CHARS,
            "descriptor exceeded bound: {}",
            descriptor.len()
        );
        assert!(!descriptor.contains(&huge));
        assert!(descriptor.contains("\"payload\":\"string\""));
    }

    #[test]
    fn tether_browsing_display_falls_back_to_summary_when_result_empty() {
        let raw = r#"{
            "id": "conv-tether",
            "current_node": "n1",
            "mapping": {
                "n1": {
                    "id": "n1",
                    "parent": null,
                    "message": {
                        "id": "n1",
                        "author": { "role": "tool", "name": "browser" },
                        "content": {
                            "content_type": "tether_browsing_display",
                            "result": "",
                            "summary": "Fallback summary text"
                        }
                    }
                }
            }
        }"#;
        let (node, _, _) = parse_single_json(raw.as_bytes()).unwrap();
        let mut ctx = ProjectContext::new();
        let projected = project_mapping_conversation(
            &node,
            "obj-1",
            "openai-export",
            PROFILE_OPENAI_MAPPING_V1,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(projected.messages.len(), 1);
        assert_eq!(projected.messages[0].parts.len(), 1);
        assert_eq!(
            projected.messages[0].parts[0].pointer,
            "/mapping/n1/message/content/summary"
        );
    }

    #[test]
    fn computer_output_reads_dom_title_and_url_alongside_text() {
        let raw = r#"{
            "id": "conv-comp",
            "current_node": "n1",
            "mapping": {
                "n1": {
                    "id": "n1",
                    "parent": null,
                    "message": {
                        "id": "n1",
                        "author": { "role": "tool", "name": "computer" },
                        "content": {
                            "content_type": "computer_output",
                            "state": {
                                "text": "visible text",
                                "dom": "<main>dom body</main>",
                                "title": "Docs",
                                "url": "https://example.test/docs"
                            }
                        }
                    }
                }
            }
        }"#;
        let (node, _, _) = parse_single_json(raw.as_bytes()).unwrap();
        let mut ctx = ProjectContext::new();
        let projected = project_mapping_conversation(
            &node,
            "obj-1",
            "openai-export",
            PROFILE_OPENAI_MAPPING_V1,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(projected.messages.len(), 1);
        let pointers: Vec<&str> = projected.messages[0]
            .parts
            .iter()
            .map(|p| p.pointer.as_str())
            .collect();
        assert_eq!(
            pointers,
            vec![
                "/mapping/n1/message/content/state/text",
                "/mapping/n1/message/content/state/dom",
                "/mapping/n1/message/content/state/title",
                "/mapping/n1/message/content/state/url",
            ]
        );
    }

    #[test]
    fn thoughts_with_tool_recipient_have_consistent_reasoning_role_and_kind() {
        let raw = r#"{
            "id": "conv-thoughts",
            "current_node": "n1",
            "mapping": {
                "n1": {
                    "id": "n1",
                    "parent": null,
                    "message": {
                        "id": "n1",
                        "author": { "role": "assistant" },
                        "recipient": "web.run",
                        "content": {
                            "content_type": "thoughts",
                            "thoughts": [{ "summary": "plan", "content": "reason first" }]
                        }
                    }
                }
            }
        }"#;
        let (node, _, _) = parse_single_json(raw.as_bytes()).unwrap();
        let mut ctx = ProjectContext::new();
        let projected = project_mapping_conversation(
            &node,
            "obj-1",
            "openai-export",
            PROFILE_OPENAI_MAPPING_V1,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(projected.messages.len(), 1);
        assert_eq!(projected.messages[0].role, "reasoning");
        assert_eq!(projected.messages[0].message_kind, "reasoning");
        assert!(projected.messages[0].tool.is_none());
    }
}
