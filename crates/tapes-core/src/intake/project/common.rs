//! Shared projection state, part builders, content digests, and asset helpers
//! for `tapes-intake/1` profiles.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::input::dil;
use crate::intake::json_stream::{hex_sha256, JsonNode, LiftedString};
use crate::intake::media::asset_kind_from_media_type;
use crate::intake::wire::{
    AssetAssociation, AssetEvent, AssetLocation, ConversationEvent, MessageEvent, MessagePart,
    PartIdentity, MESSAGE_CONTENT_DIGEST_VERSION,
};
use crate::model::ByteSpan;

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
    pub(super) pending_canonical_text_digests: HashMap<usize, String>,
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

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_text_node_parts(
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

pub(super) fn compute_content_sha256_inner(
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
pub(super) fn make_derived_text_part(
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
pub(super) fn make_asset_ref_part(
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

pub(super) fn parse_role(role: Option<&str>) -> Option<&'static str> {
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

pub fn json_timestamp(node: &JsonNode) -> Option<DateTime<Utc>> {
    if let Some(number) = node.as_f64() {
        return crate::input::unix_f64_to_datetime(number);
    }
    node.as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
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
