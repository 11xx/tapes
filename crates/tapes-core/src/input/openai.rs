//! OpenAI / ChatGPT Exporter conversation-mapping normalization.
//!
//! Translates every verified OpenAI `mapping` content type, tool invocation,
//! tool result, attachment, canvas document, search result group, invoked app
//! resource, and DIL/GenUI visual element into the normalized `tapes` model.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::content::{
    self, ArtifactCitation, ArtifactReference, ContentAvailability, ContentCarrier,
    ContentCoverage, ContentPart, MAX_ARTIFACT_BODY_CHARS, MAX_ARTIFACT_REFERENCES,
    MAX_CONTENT_PARTS,
};
use crate::event::{Bounded, EventKind, ToolEvent};
use crate::model::{
    BoundedText, ConversationEdge, ConversationGraph, ConversationNode, Model, RecordRef, Role,
    Turn, TurnKind,
};

use super::dil;
use super::{
    role_from_str, timestamp_value, NormalizedRecord, MAX_CANONICAL_PATH, MAX_GRAPH_EDGES,
    MAX_GRAPH_NODES,
};

#[derive(Clone, Debug)]
struct CanvasDocument {
    title: String,
    doc_type: String,
    content: Option<String>,
}

/// Normalize an OpenAI / ChatGPT Exporter conversation object containing a
/// `mapping` node graph.
pub(super) fn normalize_mapping(value: &Value) -> anyhow::Result<Option<NormalizedRecord>> {
    if !value.is_object() {
        return Ok(None);
    }
    let id = value["conversation_id"]
        .as_str()
        .or_else(|| value["id"].as_str())
        .map(str::to_owned);
    let title = value["title"]
        .as_str()
        .filter(|title| !title.is_empty())
        .map(str::to_owned);
    let started_at = timestamp_value(&value["create_time"]);
    let last_activity_at = timestamp_value(&value["update_time"]);
    let directory = value["metadata"]["cwd"].as_str().map(PathBuf::from);
    let model = value["default_model_slug"]
        .as_str()
        .filter(|slug| !slug.is_empty())
        .map(|id| Model {
            id: id.to_owned(),
            variant: None,
        });
    let Some(mapping) = value["mapping"].as_object() else {
        return Ok(None);
    };
    let mut notes = Vec::new();
    let (graph, selected_path, artifacts) =
        normalize_mapping_graph(mapping, value["current_node"].as_str(), &mut notes);
    let mut turns = Vec::new();
    let node_by_id: HashMap<&str, &ConversationNode> = graph
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();
    for (index, node_id) in selected_path.iter().enumerate() {
        let Some(node) = node_by_id.get(node_id.as_str()) else {
            continue;
        };
        let Some(mut turn) = node.message.clone() else {
            continue;
        };
        turn.ordinal = index;
        turns.push(turn);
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
        artifacts,
        graph: Some(graph),
        notes,
    }))
}

fn normalize_mapping_graph(
    mapping: &serde_json::Map<String, Value>,
    current: Option<&str>,
    notes: &mut Vec<String>,
) -> (ConversationGraph, Vec<String>, Vec<ArtifactReference>) {
    let selected_path = canonical_path(mapping, current, notes);
    let selected_set: HashSet<&str> = selected_path.iter().map(String::as_str).collect();

    // Replay canvas create/update textdoc bodies along the canonical path so
    // `metadata.canvas` artifacts retain their document text.
    let canvas_bodies = replay_canvas_bodies(mapping, &selected_path);

    let mut ids = mapping.keys().map(String::as_str).collect::<Vec<_>>();
    ids.sort_unstable();
    let mut retained_ids = selected_path.clone();
    retained_ids.truncate(MAX_GRAPH_NODES);
    let mut retained_set: HashSet<&str> = retained_ids
        .iter()
        .filter_map(|id| mapping.get_key_value(id).map(|(k, _)| k.as_str()))
        .collect();
    for &id in &ids {
        if retained_ids.len() >= MAX_GRAPH_NODES {
            break;
        }
        if retained_set.insert(id) {
            retained_ids.push(id.to_owned());
        }
    }

    let mut conversation_artifacts = Vec::new();
    let nodes = retained_ids
        .iter()
        .enumerate()
        .map(|(index, id)| {
            let value = &mapping[id];
            let parent_id = value.get("parent").and_then(Value::as_str);
            let parent_message = parent_id
                .and_then(|pid| mapping.get(pid))
                .and_then(|pnode| pnode.get("message"))
                .filter(|m| !m.is_null());
            let mut node_artifacts = Vec::new();
            let message = value
                .get("message")
                .filter(|message| !message.is_null())
                .and_then(|message| {
                    mapping_message(
                        message,
                        id,
                        parent_id,
                        parent_message,
                        canvas_bodies.get(id.as_str()),
                        index,
                        notes,
                        &mut node_artifacts,
                    )
                });
            if selected_set.contains(id.as_str())
                && message
                    .as_ref()
                    .is_some_and(|turn| turn.kind != TurnKind::Ambient)
            {
                for artifact in node_artifacts {
                    if conversation_artifacts.len() >= MAX_ARTIFACT_REFERENCES {
                        break;
                    }
                    conversation_artifacts.push(artifact);
                }
            }
            ConversationNode {
                id: id.clone(),
                parent: parent_id.map(str::to_owned),
                message,
            }
        })
        .collect::<Vec<_>>();

    let mut edge_pairs = Vec::new();
    for &id in &ids {
        let value = &mapping[id];
        if let Some(parent) = value.get("parent").and_then(Value::as_str) {
            edge_pairs.push((parent.to_owned(), id.to_owned()));
        }
        if let Some(children) = value.get("children").and_then(Value::as_array) {
            edge_pairs.extend(
                children
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|child| (id.to_owned(), child.to_owned())),
            );
        }
    }
    edge_pairs.sort();
    edge_pairs.dedup();
    let omitted_edges = edge_pairs.len().saturating_sub(MAX_GRAPH_EDGES);
    let edges = edge_pairs
        .into_iter()
        .take(MAX_GRAPH_EDGES)
        .map(|(parent, child)| ConversationEdge { parent, child })
        .collect();
    let omitted_nodes = mapping.len().saturating_sub(nodes.len());
    if omitted_nodes > 0 {
        notes.push(format!(
            "conversation mapping retained {}/{} nodes; {omitted_nodes} fell outside the graph bound",
            nodes.len(),
            mapping.len()
        ));
    }
    if omitted_edges > 0 {
        notes.push(format!(
            "conversation mapping retained {} edges; {omitted_edges} fell outside the graph bound",
            MAX_GRAPH_EDGES
        ));
    }
    (
        ConversationGraph {
            current_node: current.map(str::to_owned),
            selected_path: selected_path.clone(),
            nodes,
            edges,
            omitted_nodes,
            omitted_edges,
        },
        selected_path,
        conversation_artifacts,
    )
}

fn canonical_path(
    mapping: &serde_json::Map<String, Value>,
    current: Option<&str>,
    notes: &mut Vec<String>,
) -> Vec<String> {
    let Some(current) = current else {
        notes.push("canonical branch is unknown because current_node is absent".to_owned());
        return Vec::new();
    };
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    let mut current = Some(current);
    while let Some(node_id) = current {
        if !seen.insert(node_id) {
            notes.push("conversation mapping cycle stopped canonical traversal".to_owned());
            break;
        }
        if ids.len() >= MAX_CANONICAL_PATH {
            notes.push(format!(
                "canonical traversal stopped at path bound {MAX_CANONICAL_PATH}"
            ));
            break;
        }
        let Some(node) = mapping.get(node_id) else {
            notes.push(format!(
                "canonical traversal stopped at a dangling node {node_id}"
            ));
            break;
        };
        ids.push(node_id.to_owned());
        current = node.get("parent").and_then(Value::as_str);
    }
    ids.reverse();
    ids
}

fn replay_canvas_bodies(
    mapping: &serde_json::Map<String, Value>,
    selected_path: &[String],
) -> HashMap<String, CanvasDocument> {
    const FULL_REWRITE_PATTERNS: [&str; 6] = [
        ".*",
        "(?s).*",
        "^.*$",
        "(?s)^.*$",
        "[\\s\\S]*",
        "^[\\s\\S]*$",
    ];
    let mut documents: HashMap<String, CanvasDocument> = HashMap::new();
    let mut per_node: HashMap<String, CanvasDocument> = HashMap::new();
    for node_id in selected_path {
        let Some(node) = mapping.get(node_id) else {
            continue;
        };
        let Some(reply) = node.get("message").filter(|m| m.is_object()) else {
            continue;
        };
        let tool_name = reply
            .pointer("/author/name")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !matches!(
            tool_name,
            "canmore.create_textdoc" | "canmore.update_textdoc" | "canmore.comment_textdoc"
        ) {
            continue;
        }
        let Some(canvas_meta) = reply.pointer("/metadata/canvas").and_then(Value::as_object) else {
            continue;
        };
        if canvas_meta
            .get("is_failure")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let Some(doc_id) = canvas_meta.get("textdoc_id").and_then(Value::as_str) else {
            continue;
        };
        let call = node
            .get("parent")
            .and_then(Value::as_str)
            .and_then(|pid| mapping.get(pid))
            .and_then(|p| p.get("message"));
        let call_body = call
            .and_then(|c| {
                c.pointer("/content/text")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        c.pointer("/content/parts")
                            .and_then(Value::as_array)
                            .and_then(|p| p.first())
                            .and_then(Value::as_str)
                    })
            })
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok());

        let title = canvas_meta
            .get("title")
            .and_then(Value::as_str)
            .or_else(|| {
                call_body
                    .as_ref()
                    .and_then(|b| b.get("name").and_then(Value::as_str))
            })
            .unwrap_or("Canvas")
            .to_owned();
        let doc_type = canvas_meta
            .get("textdoc_type")
            .and_then(Value::as_str)
            .or_else(|| {
                call_body
                    .as_ref()
                    .and_then(|b| b.get("type").and_then(Value::as_str))
            })
            .unwrap_or("document")
            .to_owned();

        let doc = if tool_name == "canmore.create_textdoc" {
            let content = call_body
                .as_ref()
                .and_then(|b| b.get("content").and_then(Value::as_str))
                .map(str::to_owned);
            CanvasDocument {
                title,
                doc_type,
                content,
            }
        } else if tool_name == "canmore.update_textdoc" {
            let previous = documents.get(doc_id).cloned();
            let mut content = previous.as_ref().and_then(|d| d.content.clone());
            if let Some(updates) = call_body
                .as_ref()
                .and_then(|b| b.get("updates").and_then(Value::as_array))
            {
                let mut replayed = content.clone();
                let mut fallback_replacements = Vec::new();
                for update in updates {
                    let pattern = update.get("pattern").and_then(Value::as_str).unwrap_or("");
                    let replacement = update.get("replacement").and_then(Value::as_str);
                    if let Some(replacement) = replacement {
                        fallback_replacements.push(replacement.to_owned());
                        if FULL_REWRITE_PATTERNS.contains(&pattern) {
                            replayed = Some(replacement.to_owned());
                        } else if !pattern.is_empty() {
                            // Literal replacement when pattern matches verbatim; otherwise keep
                            // the replacement snippet rather than guessing regex semantics.
                            if let Some(existing) = replayed.as_ref() {
                                if existing.contains(pattern) {
                                    let multi = update
                                        .get("multiple")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false);
                                    replayed = Some(if multi {
                                        existing.replace(pattern, replacement)
                                    } else {
                                        existing.replacen(pattern, replacement, 1)
                                    });
                                } else {
                                    replayed = None;
                                }
                            }
                        }
                    }
                }
                content = replayed.or_else(|| {
                    (!fallback_replacements.is_empty()).then(|| fallback_replacements.join("\n\n"))
                });
            }
            CanvasDocument {
                title,
                doc_type,
                content,
            }
        } else {
            documents.get(doc_id).cloned().unwrap_or(CanvasDocument {
                title,
                doc_type,
                content: None,
            })
        };
        documents.insert(doc_id.to_owned(), doc.clone());
        per_node.insert(node_id.clone(), doc);
    }
    per_node
}

#[allow(clippy::too_many_arguments)]
fn mapping_message(
    message: &Value,
    node_id: &str,
    parent_id: Option<&str>,
    parent_message: Option<&Value>,
    canvas_doc: Option<&CanvasDocument>,
    index: usize,
    notes: &mut Vec<String>,
    artifacts: &mut Vec<ArtifactReference>,
) -> Option<Turn> {
    let raw_author_role = message
        .get("author")
        .and_then(|author| author.get("role"))
        .and_then(Value::as_str);
    let Some(author_role) = role_from_str(raw_author_role) else {
        notes.push(format!("node {node_id} has an unknown author role"));
        return None;
    };
    let recipient = message
        .get("recipient")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let is_tool_call = is_openai_tool_call(message, &author_role, recipient.as_deref());
    let is_tool_result = author_role == Role::Tool;
    let role = classify_role(message, author_role, is_tool_call);
    let escaped_node_id = crate::intake::json_stream::escape_pointer_segment(node_id);
    let node_pointer = format!("/mapping/{escaped_node_id}/message");

    let (mut parts, mut coverage, extracted_artifacts) = extract_message_content(
        message,
        &node_pointer,
        is_tool_call,
        is_tool_result,
        canvas_doc,
    );

    let text = content::project_text(&parts);
    if text.is_empty() && parts.is_empty() {
        return None;
    }

    let kind = classify_turn_kind(message, &role);
    let native_id = message.get("id").and_then(Value::as_str).map(str::to_owned);
    let model = extract_turn_model(message);

    // Build typed ToolEvent for OpenAI tool calls and tool results.
    let tool = build_tool_event(
        message,
        node_id,
        parent_id,
        parent_message,
        recipient.as_deref(),
        is_tool_call,
        is_tool_result,
        &text,
    );

    // Keep coverage part counts synchronized after metadata enrichment.
    if parts.len() > MAX_CONTENT_PARTS {
        let extra = parts.len() - MAX_CONTENT_PARTS;
        parts.truncate(MAX_CONTENT_PARTS);
        coverage.omitted_parts = coverage.omitted_parts.saturating_add(extra);
        coverage
            .omitted_reason
            .get_or_insert_with(|| "part-count-bound".to_owned());
    }
    coverage.retained_parts = parts.len();

    artifacts.extend(extracted_artifacts);

    Some(Turn {
        origin: None,
        text_truncated: None,
        text_chars: None,
        context_event: None,
        model,
        role,
        kind,
        text,
        ts: message.get("create_time").and_then(timestamp_value),
        ordinal: index,
        native_id: native_id.clone(),
        request_turn_id: message
            .get("metadata")
            .and_then(|metadata| metadata.get("turn_id"))
            .and_then(Value::as_str)
            .or_else(|| message.get("turn_id").and_then(Value::as_str))
            .map(str::to_owned),
        metadata: None,
        record_ref: Some(RecordRef {
            domain: "input-pending".to_owned(),
            revision: None,
            span: None,
            native_id,
            part_index: index,
            content_part_index: None,
            pointer: Some(node_pointer),
        }),
        channel: message
            .get("channel")
            .and_then(Value::as_str)
            .map(str::to_owned),
        recipient,
        parts,
        coverage: Some(coverage),
        tool,
    })
}

fn is_openai_tool_call(message: &Value, author_role: &Role, recipient: Option<&str>) -> bool {
    *author_role == Role::Assistant
        && recipient.is_some_and(|r| !r.is_empty() && r != "all")
        && !matches!(
            content_type(message),
            Some(
                "thoughts" | "reasoning_recap" | "user_editable_context" | "model_editable_context"
            )
        )
}

fn classify_role(message: &Value, author_role: Role, is_tool_call: bool) -> Role {
    match content_type(message) {
        Some("thoughts" | "reasoning_recap") => Role::Reasoning,
        Some("user_editable_context" | "model_editable_context") => Role::System,
        _ if is_tool_call => Role::Tool,
        _ => author_role,
    }
}

fn classify_turn_kind(message: &Value, role: &Role) -> TurnKind {
    if *role == Role::Tool {
        return TurnKind::Tool;
    }
    if *role == Role::Reasoning {
        return TurnKind::Reasoning;
    }
    if matches!(
        content_type(message),
        Some("user_editable_context" | "model_editable_context")
    ) {
        return TurnKind::Ambient;
    }
    if message
        .pointer("/metadata/is_visually_hidden_from_conversation")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return TurnKind::Ambient;
    }
    if *role == Role::User {
        TurnKind::Operator
    } else {
        role.kind().unwrap_or(TurnKind::Unknown)
    }
}

pub(super) fn content_type(message: &Value) -> Option<&str> {
    message["content"]["content_type"]
        .as_str()
        .or_else(|| message["content_type"].as_str())
}

fn extract_turn_model(message: &Value) -> Option<Model> {
    let metadata = message.get("metadata")?;
    let id = metadata
        .get("resolved_model_slug")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            metadata
                .get("model_slug")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })?;
    let variant = metadata
        .get("thinking_effort")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(Model {
        id: id.to_owned(),
        variant,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_tool_event(
    message: &Value,
    node_id: &str,
    parent_id: Option<&str>,
    parent_message: Option<&Value>,
    recipient: Option<&str>,
    is_tool_call: bool,
    is_tool_result: bool,
    text: &str,
) -> Option<ToolEvent> {
    let ct = content_type(message);
    if is_tool_call {
        let name = recipient.map(str::to_owned);
        let arguments = (!text.is_empty())
            .then(|| Bounded::retaining_value(&Value::String(text.to_owned())))
            .flatten();
        return Some(ToolEvent {
            exit: None,
            kind: EventKind::ToolCall,
            subtype: ct.unwrap_or("openai-tool-call").to_owned(),
            name,
            call_id: Some(node_id.to_owned()),
            status: message["status"].as_str().map(str::to_owned),
            arguments,
            output: None,
            read: None,
            returned_read: None,
            commit_scan: None,
            edit_scan: None,
            completed_ts: None,
            invocations: Vec::new(),
            artifact_references: Vec::new(),
            artifact_consumptions: Vec::new(),
            self_contained: false,
        });
    }
    if is_tool_result {
        let name = message
            .pointer("/author/name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let call_id = parent_id.filter(|_| {
            parent_message.is_some_and(|parent| {
                let parent_role =
                    role_from_str(parent.pointer("/author/role").and_then(Value::as_str));
                let parent_recip = parent.get("recipient").and_then(Value::as_str);
                let parent_is_call = parent_role
                    .as_ref()
                    .is_some_and(|r| is_openai_tool_call(parent, r, parent_recip));
                if !parent_is_call {
                    return false;
                }
                match (name.as_deref(), parent_recip) {
                    (Some(tool_name), Some(recip)) => {
                        tool_name == recip
                            || recip
                                .strip_prefix(tool_name)
                                .is_some_and(|rest| rest.starts_with('.'))
                    }
                    (None, Some(_)) => true,
                    _ => false,
                }
            })
        });
        let output = (!text.is_empty()).then(|| Bounded::from_text(text));
        let status = if ct == Some("system_error") {
            Some("error".to_owned())
        } else {
            message["status"].as_str().map(str::to_owned)
        };
        return Some(ToolEvent {
            exit: None,
            kind: EventKind::ToolResult,
            subtype: ct.unwrap_or("openai-tool-result").to_owned(),
            name,
            call_id: call_id.map(str::to_owned),
            status,
            arguments: None,
            output,
            read: None,
            returned_read: None,
            commit_scan: None,
            edit_scan: None,
            completed_ts: message.get("update_time").and_then(timestamp_value),
            invocations: Vec::new(),
            artifact_references: Vec::new(),
            artifact_consumptions: Vec::new(),
            self_contained: false,
        });
    }
    None
}

/// Shared OpenAI message content extractor used by both mapping records and
/// associated library reports / flat message records.
pub(super) fn message_parts(message: &Value) -> (Vec<ContentPart>, ContentCoverage) {
    let (parts, coverage, _) = extract_message_content(message, "/message", false, false, None);
    (parts, coverage)
}

fn extract_message_content(
    message: &Value,
    node_pointer: &str,
    is_tool_call: bool,
    is_tool_result: bool,
    canvas_doc: Option<&CanvasDocument>,
) -> (Vec<ContentPart>, ContentCoverage, Vec<ArtifactReference>) {
    let content_value = message.get("content").unwrap_or(&Value::Null);
    if let Some(text) = content_value.as_str() {
        return (
            vec![content::text_part(text, "message.content", "text")],
            ContentCoverage {
                carrier: ContentCarrier::DirectPart,
                availability: ContentAvailability::RetainedBody,
                retained_parts: 1,
                omitted_parts: 0,
                omitted_reason: None,
            },
            Vec::new(),
        );
    }

    let ct = content_type(message);
    let mut artifacts = Vec::new();
    let (mut parts, mut coverage) = match ct {
        Some("thoughts" | "reasoning_recap") => {
            if let Some(retained) = reasoning_parts(content_value, ct) {
                retained
            } else {
                // Empty thoughts array or empty recap: explicitly handled rather than Unknown.
                (Vec::new(), empty_handled_coverage())
            }
        }
        Some("code") => code_parts(content_value, "code"),
        Some("tether_browsing_code") => code_parts(content_value, "tether_browsing_code"),
        Some("execution_output") => execution_output_parts(content_value, message, node_pointer),
        Some("tether_browsing_display") => {
            tether_browsing_display_parts(content_value, message, node_pointer, &mut artifacts)
        }
        Some("tether_quote") => tether_quote_parts(content_value, node_pointer, &mut artifacts),
        Some("computer_output") => {
            computer_output_parts(content_value, node_pointer, &mut artifacts)
        }
        Some("system_error") => system_error_parts(content_value),
        Some("user_editable_context") => editable_context_parts(
            content_value,
            "user_editable_context",
            &["user_profile", "user_instructions"],
        ),
        Some("model_editable_context") => editable_context_parts(
            content_value,
            "model_editable_context",
            &["model_set_context"],
        ),
        _ => {
            let parts_value = content_value
                .get("parts")
                .or_else(|| message.get("parts"))
                .unwrap_or(content_value);
            if parts_value.is_array() {
                let (mut parsed_parts, mut parsed_coverage) =
                    content::parts_from_array(parts_value, "message.content.parts");
                project_text_parts_for_openai(
                    &mut parsed_parts,
                    &mut parsed_coverage,
                    message,
                    node_pointer,
                    &mut artifacts,
                );
                (parsed_parts, parsed_coverage)
            } else {
                (
                    vec![ContentPart::Unknown {
                        native_kind: ct.unwrap_or("unknown").to_owned(),
                        descriptor: content::bounded_shape(message),
                        source_field: "message.content".to_owned(),
                        record_ref: None,
                    }],
                    ContentCoverage {
                        carrier: ContentCarrier::DirectPart,
                        availability: ContentAvailability::Unknown,
                        retained_parts: 1,
                        omitted_parts: 0,
                        omitted_reason: Some("content shape was not recognized".to_owned()),
                    },
                )
            }
        }
    };

    // Enrich with OpenAI message-level metadata carriers (attachments, canvas,
    // invoked_resource, and web.run search_result_groups).
    append_metadata_attachments(message, node_pointer, &mut parts, &mut artifacts);
    append_canvas_artifact(
        message,
        node_pointer,
        canvas_doc,
        &mut parts,
        &mut artifacts,
    );
    append_invoked_resource(message, node_pointer, &mut parts);
    if is_tool_result && content::project_text(&parts).trim().is_empty() {
        append_search_result_groups(message, node_pointer, &mut parts);
    }
    if is_tool_call
        && content::project_text(&parts).trim().is_empty()
        && parts.iter().all(|p| p.text() == Some(""))
    {
        // Keep tool call metadata (like reasoning_title) accessible without turning
        // empty web.run calls into unknown shapes.
        if let Some(title) = message
            .pointer("/metadata/reasoning_title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            parts.push(content::tool_part(
                &json!({ "reasoning_title": title, "recipient": message.get("recipient") }),
                "message.metadata.reasoning_title",
                "openai-tool-call",
            ));
        }
    }

    // Upgrade availability if enrichment added retained/referenced parts.
    if !parts.is_empty() && coverage.availability == ContentAvailability::UnsupportedRepresentation
    {
        coverage.availability = if parts.iter().any(|p| p.text().is_some()) {
            ContentAvailability::RetainedBody
        } else {
            ContentAvailability::ReferenceOnly
        };
    }

    (parts, coverage, artifacts)
}

fn project_text_parts_for_openai(
    parts: &mut Vec<ContentPart>,
    coverage: &mut ContentCoverage,
    message: &Value,
    node_pointer: &str,
    artifacts: &mut Vec<ArtifactReference>,
) {
    let has_text = parts.iter().any(|p| matches!(p, ContentPart::Text { .. }));
    if !has_text {
        return;
    }
    let combined_text = parts
        .iter()
        .filter_map(|p| match p {
            ContentPart::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");

    let projected = dil::project_text_message(&combined_text, message, node_pointer);
    let changed = projected.text != combined_text
        || !projected.parts.is_empty()
        || !projected.artifacts.is_empty();
    if !changed {
        return;
    }

    // Replace existing text parts with the projected clean Markdown text while
    // preserving non-text parts (e.g., multimodal images/transcriptions) in order.
    let mut new_parts = Vec::with_capacity(parts.len() + projected.parts.len());
    let mut inserted_text = false;
    for part in parts.drain(..) {
        match part {
            ContentPart::Text {
                source_field,
                native_kind,
                record_ref,
                ..
            } => {
                if !inserted_text {
                    new_parts.push(ContentPart::Text {
                        text: projected.text.clone(),
                        source_field,
                        native_kind,
                        record_ref,
                    });
                    inserted_text = true;
                }
            }
            other => new_parts.push(other),
        }
    }
    for part in projected.parts {
        if new_parts.len() >= MAX_CONTENT_PARTS {
            coverage.omitted_parts = coverage.omitted_parts.saturating_add(1);
            coverage
                .omitted_reason
                .get_or_insert_with(|| "part-count-bound".to_owned());
            continue;
        }
        new_parts.push(part);
    }
    *parts = new_parts;
    if projected.used_encoded_widget {
        coverage.carrier = ContentCarrier::EncodedWidget;
    }
    artifacts.extend(projected.artifacts);
}

fn empty_handled_coverage() -> ContentCoverage {
    ContentCoverage {
        carrier: ContentCarrier::DirectPart,
        availability: ContentAvailability::RetainedBody,
        retained_parts: 0,
        omitted_parts: 0,
        omitted_reason: None,
    }
}

fn reasoning_parts(
    content_value: &Value,
    content_type: Option<&str>,
) -> Option<(Vec<ContentPart>, ContentCoverage)> {
    let native_kind = content_type?;
    let fields: Vec<(String, &str)> = match native_kind {
        "thoughts" => content_value["thoughts"]
            .as_array()?
            .iter()
            .enumerate()
            .flat_map(|(index, thought)| {
                let primary: Vec<(String, &str)> = ["summary", "content"]
                    .into_iter()
                    .filter_map(move |field| {
                        thought[field]
                            .as_str()
                            .filter(|text| !text.is_empty())
                            .map(|text| {
                                (format!("message.content.thoughts[{index}].{field}"), text)
                            })
                    })
                    .collect();
                if !primary.is_empty() {
                    primary
                } else {
                    thought["chunks"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .enumerate()
                        .filter_map(move |(ci, chunk)| {
                            chunk.as_str().filter(|s| !s.is_empty()).map(|text| {
                                (
                                    format!("message.content.thoughts[{index}].chunks[{ci}]"),
                                    text,
                                )
                            })
                        })
                        .collect()
                }
            })
            .collect(),
        "reasoning_recap" => vec![(
            "message.content.content".to_owned(),
            content_value["content"].as_str()?,
        )],
        _ => return None,
    };
    if fields.is_empty() {
        return None;
    }
    let parts = fields
        .iter()
        .take(MAX_CONTENT_PARTS)
        .map(|(field, text)| content::text_part(*text, field, native_kind))
        .collect::<Vec<_>>();
    let omitted_parts = fields.len() - parts.len();
    let coverage = ContentCoverage {
        carrier: ContentCarrier::DirectPart,
        availability: ContentAvailability::RetainedBody,
        retained_parts: parts.len(),
        omitted_parts,
        omitted_reason: (omitted_parts > 0).then(|| "part-count-bound".to_owned()),
    };
    Some((parts, coverage))
}

fn code_parts(content_value: &Value, native_kind: &str) -> (Vec<ContentPart>, ContentCoverage) {
    if let Some(text) = content_value.get("text").and_then(Value::as_str) {
        if !text.is_empty() {
            return (
                vec![content::text_part(
                    text,
                    "message.content.text",
                    native_kind,
                )],
                ContentCoverage {
                    carrier: ContentCarrier::DirectPart,
                    availability: ContentAvailability::RetainedBody,
                    retained_parts: 1,
                    omitted_parts: 0,
                    omitted_reason: None,
                },
            );
        }
        return (
            vec![content::tool_part(
                content_value,
                "message.content",
                native_kind,
            )],
            content::tool_coverage(),
        );
    }
    (
        vec![content::tool_part(
            content_value,
            "message.content",
            native_kind,
        )],
        content::tool_coverage(),
    )
}

fn execution_output_parts(
    content_value: &Value,
    message: &Value,
    node_pointer: &str,
) -> (Vec<ContentPart>, ContentCoverage) {
    let mut parts = Vec::new();
    if let Some(text) = content_value.get("text").and_then(Value::as_str) {
        if !text.is_empty() {
            parts.push(content::text_part(
                text,
                "message.content.text",
                "execution_output",
            ));
        }
    }
    if let Some(agg_messages) = message
        .pointer("/metadata/aggregate_result/messages")
        .and_then(Value::as_array)
    {
        for (idx, item) in agg_messages.iter().enumerate() {
            if parts.len() >= MAX_CONTENT_PARTS {
                break;
            }
            let msg_type = item
                .get("message_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            match msg_type {
                "image" => {
                    let uri = item
                        .get("image_url")
                        .or_else(|| item.get("asset_pointer"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    if let Some(uri) = uri {
                        parts.push(ContentPart::MediaReference {
                            reference: ArtifactReference {
                                kind: "execution_output_image".to_owned(),
                                origin: Some("openai-execution-output".to_owned()),
                                uri: Some(uri),
                                source: Some(RecordRef {
                                    domain: "input-pending".to_owned(),
                                    revision: None,
                                    span: None,
                                    native_id: None,
                                    pointer: Some(format!(
                                        "{node_pointer}/metadata/aggregate_result/messages/{idx}"
                                    )),
                                    part_index: idx,
                                    content_part_index: None,
                                }),
                                body_availability: Some(ContentAvailability::ReferenceOnly),
                                ..ArtifactReference::default()
                            },
                            source_field: format!(
                                "message.metadata.aggregate_result.messages[{idx}]"
                            ),
                            native_kind: "execution_output_image".to_owned(),
                            record_ref: None,
                        });
                    }
                }
                "audio" => {
                    let uri = item
                        .get("audio_url")
                        .or_else(|| item.get("asset_pointer"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    if let Some(uri) = uri {
                        parts.push(ContentPart::MediaReference {
                            reference: ArtifactReference {
                                kind: "execution_output_audio".to_owned(),
                                origin: Some("openai-execution-output".to_owned()),
                                uri: Some(uri),
                                body_availability: Some(ContentAvailability::ReferenceOnly),
                                ..ArtifactReference::default()
                            },
                            source_field: format!(
                                "message.metadata.aggregate_result.messages[{idx}]"
                            ),
                            native_kind: "execution_output_audio".to_owned(),
                            record_ref: None,
                        });
                    }
                }
                _ => {}
            }
        }
    }
    if parts.is_empty() {
        return (
            vec![content::tool_part(
                content_value,
                "message.content",
                "execution_output",
            )],
            content::tool_coverage(),
        );
    }
    let availability = if parts.iter().any(|p| p.text().is_some()) {
        ContentAvailability::RetainedBody
    } else {
        ContentAvailability::ReferenceOnly
    };
    let retained_parts = parts.len();
    (
        parts,
        ContentCoverage {
            carrier: ContentCarrier::DirectPart,
            availability,
            retained_parts,
            omitted_parts: 0,
            omitted_reason: None,
        },
    )
}

fn tether_browsing_display_parts(
    content_value: &Value,
    message: &Value,
    node_pointer: &str,
    artifacts: &mut Vec<ArtifactReference>,
) -> (Vec<ContentPart>, ContentCoverage) {
    let mut parts = Vec::new();
    if let Some(result) = content_value
        .get("result")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parts.push(content::text_part(
            result,
            "message.content.result",
            "tether_browsing_display",
        ));
    }
    if let Some(summary) = content_value
        .get("summary")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parts.push(content::text_part(
            summary,
            "message.content.summary",
            "tether_browsing_display",
        ));
    }
    if let Some(assets) = content_value.get("assets").and_then(Value::as_array) {
        for (idx, asset) in assets.iter().take(16).enumerate() {
            if let Some(reference) = content::artifact_reference(asset, "tether_browsing_asset") {
                parts.push(ContentPart::MediaReference {
                    reference,
                    source_field: format!("message.content.assets[{idx}]"),
                    native_kind: "tether_browsing_asset".to_owned(),
                    record_ref: None,
                });
            }
        }
    }
    if let Some(meta_list) = message
        .pointer("/metadata/_cite_metadata/metadata_list")
        .and_then(Value::as_array)
    {
        let citations: Vec<ArtifactCitation> = meta_list
            .iter()
            .take(MAX_ARTIFACT_REFERENCES)
            .filter_map(|entry| {
                let url = entry["url"].as_str().filter(|s| !s.is_empty());
                let title = entry["title"].as_str().filter(|s| !s.is_empty());
                if url.is_none() && title.is_none() {
                    return None;
                }
                Some(ArtifactCitation {
                    kind: Some(BoundedText {
                        text: "tether-browsing".to_owned(),
                        chars: "tether-browsing".len(),
                        truncated: false,
                    }),
                    uri: url
                        .map(|u| content::bounded_text_bytes(u, content::MAX_CITATION_FIELD_BYTES)),
                    title: title
                        .map(|t| content::bounded_text_bytes(t, content::MAX_CITATION_FIELD_BYTES)),
                    start: None,
                    end: None,
                    sources: Vec::new(),
                    omitted_sources: 0,
                    source_traversal_incomplete: false,
                })
            })
            .collect();
        if !citations.is_empty() {
            let omitted = meta_list.len().saturating_sub(citations.len());
            let artifact = ArtifactReference {
                kind: "tether-browsing-citations".to_owned(),
                origin: Some("openai-tether-browsing".to_owned()),
                citation_count: Some(citations.len()),
                citations,
                omitted_citations: omitted,
                body_availability: Some(ContentAvailability::ReferenceOnly),
                source: Some(RecordRef {
                    domain: "input-pending".to_owned(),
                    revision: None,
                    span: None,
                    native_id: None,
                    pointer: Some(format!("{node_pointer}/metadata/_cite_metadata")),
                    part_index: 0,
                    content_part_index: None,
                }),
                ..ArtifactReference::default()
            };
            parts.push(ContentPart::StructuredArtifact {
                descriptor: content::bounded_shape(&json!({
                    "kind": "tether-browsing-citations",
                    "count": artifact.citation_count,
                })),
                source_field: "message.metadata._cite_metadata.metadata_list".to_owned(),
                native_kind: "tether_browsing_display".to_owned(),
                reference: Some(artifact.clone()),
                record_ref: None,
            });
            artifacts.push(artifact);
        }
    }
    if parts.is_empty() {
        return (
            vec![content::tool_part(
                content_value,
                "message.content",
                "tether_browsing_display",
            )],
            content::tool_coverage(),
        );
    }
    let availability = if parts.iter().any(|p| p.text().is_some()) {
        ContentAvailability::RetainedBody
    } else {
        ContentAvailability::ReferenceOnly
    };
    let retained_parts = parts.len();
    (
        parts,
        ContentCoverage {
            carrier: ContentCarrier::DirectPart,
            availability,
            retained_parts,
            omitted_parts: 0,
            omitted_reason: None,
        },
    )
}

fn tether_quote_parts(
    content_value: &Value,
    node_pointer: &str,
    artifacts: &mut Vec<ArtifactReference>,
) -> (Vec<ContentPart>, ContentCoverage) {
    let mut parts = Vec::new();
    let title = content_value
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let text = content_value
        .get("text")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if let Some(title) = title {
        if text.is_none_or(|body| !body.contains(title)) {
            parts.push(content::text_part(
                title,
                "message.content.title",
                "tether_quote",
            ));
        }
    }
    if let Some(text) = text {
        parts.push(content::text_part(
            text,
            "message.content.text",
            "tether_quote",
        ));
    }
    let url = content_value
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let domain = content_value
        .get("domain")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let identity = content_value
        .get("tether_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if url.is_some() || domain.is_some() || identity.is_some() {
        let artifact = ArtifactReference {
            kind: "tether-quote".to_owned(),
            identity,
            origin: domain,
            uri: url,
            action: title.map(str::to_owned),
            body_availability: Some(if text.is_some() {
                ContentAvailability::RetainedBody
            } else {
                ContentAvailability::ReferenceOnly
            }),
            source: Some(RecordRef {
                domain: "input-pending".to_owned(),
                revision: None,
                span: None,
                native_id: None,
                pointer: Some(format!("{node_pointer}/content")),
                part_index: 0,
                content_part_index: None,
            }),
            ..ArtifactReference::default()
        };
        parts.push(ContentPart::StructuredArtifact {
            descriptor: content::bounded_shape(content_value),
            source_field: "message.content".to_owned(),
            native_kind: "tether_quote".to_owned(),
            reference: Some(artifact.clone()),
            record_ref: None,
        });
        artifacts.push(artifact);
    }
    if parts.is_empty() {
        return (
            vec![content::tool_part(
                content_value,
                "message.content",
                "tether_quote",
            )],
            content::tool_coverage(),
        );
    }
    let availability = if parts.iter().any(|p| p.text().is_some()) {
        ContentAvailability::RetainedBody
    } else {
        ContentAvailability::ReferenceOnly
    };
    let retained_parts = parts.len();
    (
        parts,
        ContentCoverage {
            carrier: ContentCarrier::DirectPart,
            availability,
            retained_parts,
            omitted_parts: 0,
            omitted_reason: None,
        },
    )
}

fn computer_output_parts(
    content_value: &Value,
    node_pointer: &str,
    artifacts: &mut Vec<ArtifactReference>,
) -> (Vec<ContentPart>, ContentCoverage) {
    let mut parts = Vec::new();
    if let Some(screenshot) = content_value
        .get("screenshot")
        .filter(|value| value.is_object())
    {
        let kind = screenshot
            .get("content_type")
            .and_then(Value::as_str)
            .unwrap_or("image_asset_pointer");
        if let Some(mut reference) = content::artifact_reference(screenshot, kind) {
            reference.origin = Some("openai-computer-output".to_owned());
            reference.body_availability = Some(ContentAvailability::ReferenceOnly);
            parts.push(ContentPart::MediaReference {
                reference,
                source_field: "message.content.screenshot".to_owned(),
                native_kind: kind.to_owned(),
                record_ref: None,
            });
        }
    }
    if let Some(state) = content_value.get("state").filter(|value| value.is_object()) {
        let state_type = state
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("computer_state");
        let uri = state
            .get("url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let title = state
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let identity = state
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                content_value
                    .get("computer_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        let dom = state
            .get("dom")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let body = dom.map(|d| content::bounded_text(d, MAX_ARTIFACT_BODY_CHARS));
        let artifact = ArtifactReference {
            kind: "computer-state".to_owned(),
            identity,
            origin: Some(state_type.to_owned()),
            uri,
            action: title,
            body_availability: Some(if body.is_some() {
                ContentAvailability::RetainedBody
            } else {
                ContentAvailability::ReferenceOnly
            }),
            body,
            source: Some(RecordRef {
                domain: "input-pending".to_owned(),
                revision: None,
                span: None,
                native_id: None,
                pointer: Some(format!("{node_pointer}/content/state")),
                part_index: 0,
                content_part_index: None,
            }),
            ..ArtifactReference::default()
        };
        parts.push(ContentPart::StructuredArtifact {
            descriptor: content::bounded_shape(state),
            source_field: "message.content.state".to_owned(),
            native_kind: state_type.to_owned(),
            reference: Some(artifact.clone()),
            record_ref: None,
        });
        artifacts.push(artifact);
    }
    if parts.is_empty() {
        return (
            vec![content::tool_part(
                content_value,
                "message.content",
                "computer_output",
            )],
            content::tool_coverage(),
        );
    }
    let retained_parts = parts.len();
    (
        parts,
        ContentCoverage {
            carrier: ContentCarrier::DirectPart,
            availability: ContentAvailability::ReferenceOnly,
            retained_parts,
            omitted_parts: 0,
            omitted_reason: None,
        },
    )
}

fn system_error_parts(content_value: &Value) -> (Vec<ContentPart>, ContentCoverage) {
    let mut parts = Vec::new();
    if let Some(name) = content_value
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parts.push(content::text_part(
            name,
            "message.content.name",
            "system_error",
        ));
    }
    if let Some(text) = content_value
        .get("text")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parts.push(content::text_part(
            text,
            "message.content.text",
            "system_error",
        ));
    }
    if parts.is_empty() {
        return (
            vec![content::tool_part(
                content_value,
                "message.content",
                "system_error",
            )],
            content::tool_coverage(),
        );
    }
    let retained_parts = parts.len();
    (
        parts,
        ContentCoverage {
            carrier: ContentCarrier::DirectPart,
            availability: ContentAvailability::RetainedBody,
            retained_parts,
            omitted_parts: 0,
            omitted_reason: None,
        },
    )
}

fn editable_context_parts(
    content_value: &Value,
    native_kind: &str,
    fields: &[&str],
) -> (Vec<ContentPart>, ContentCoverage) {
    let mut parts = Vec::new();
    for field in fields {
        if let Some(text) = content_value
            .get(*field)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            parts.push(content::text_part(
                text,
                &format!("message.content.{field}"),
                native_kind,
            ));
        }
    }
    let retained_parts = parts.len();
    (
        parts,
        ContentCoverage {
            carrier: ContentCarrier::DirectPart,
            availability: if retained_parts > 0 {
                ContentAvailability::RetainedBody
            } else {
                ContentAvailability::ReferenceOnly
            },
            retained_parts,
            omitted_parts: 0,
            omitted_reason: None,
        },
    )
}

fn append_metadata_attachments(
    message: &Value,
    node_pointer: &str,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
) {
    let Some(attachments) = message
        .pointer("/metadata/attachments")
        .and_then(Value::as_array)
    else {
        return;
    };
    for (idx, attachment) in attachments.iter().enumerate() {
        if parts.len() >= MAX_CONTENT_PARTS {
            break;
        }
        let Some(obj) = attachment.as_object() else {
            continue;
        };
        let identity = obj.get("id").and_then(Value::as_str).map(str::to_owned);
        let name = obj.get("name").and_then(Value::as_str).map(str::to_owned);
        let mime = obj
            .get("mime_type")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let bytes = obj.get("size").and_then(Value::as_u64);
        let digest = obj
            .get("library_file_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if identity.is_none() && name.is_none() && digest.is_none() {
            continue;
        }
        let is_media = mime.as_deref().is_some_and(|m| {
            m.starts_with("image/") || m.starts_with("audio/") || m.starts_with("video/")
        });
        let reference = ArtifactReference {
            kind: "openai-attachment".to_owned(),
            identity,
            origin: Some("openai-message-attachment".to_owned()),
            path: name,
            digest,
            bytes,
            action: mime,
            body_availability: Some(ContentAvailability::ReferenceOnly),
            source: Some(RecordRef {
                domain: "input-pending".to_owned(),
                revision: None,
                span: None,
                native_id: None,
                pointer: Some(format!("{node_pointer}/metadata/attachments/{idx}")),
                part_index: idx,
                content_part_index: None,
            }),
            ..ArtifactReference::default()
        };
        if artifacts.len() < MAX_ARTIFACT_REFERENCES {
            artifacts.push(reference.clone());
        }
        let source_field = format!("message.metadata.attachments[{idx}]");
        if is_media {
            parts.push(ContentPart::MediaReference {
                reference,
                source_field,
                native_kind: "openai-attachment".to_owned(),
                record_ref: None,
            });
        } else {
            parts.push(ContentPart::FileReference {
                reference,
                source_field,
                native_kind: "openai-attachment".to_owned(),
                record_ref: None,
            });
        }
    }
}

fn append_canvas_artifact(
    message: &Value,
    node_pointer: &str,
    canvas_doc: Option<&CanvasDocument>,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
) {
    let Some(canvas) = message
        .pointer("/metadata/canvas")
        .and_then(Value::as_object)
    else {
        return;
    };
    let doc_id = canvas
        .get("textdoc_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let doc_type = canvas_doc.map(|d| d.doc_type.clone()).or_else(|| {
        canvas
            .get("textdoc_type")
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let title = canvas_doc.map(|d| d.title.clone()).or_else(|| {
        canvas
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let body = canvas_doc
        .and_then(|d| d.content.as_deref())
        .filter(|s| !s.is_empty())
        .map(|text| content::bounded_text(text, MAX_ARTIFACT_BODY_CHARS));
    let artifact = ArtifactReference {
        kind: "openai-canvas".to_owned(),
        identity: doc_id,
        origin: doc_type,
        action: title,
        body_availability: Some(if body.is_some() {
            ContentAvailability::RetainedBody
        } else {
            ContentAvailability::ReferenceOnly
        }),
        body,
        source: Some(RecordRef {
            domain: "input-pending".to_owned(),
            revision: None,
            span: None,
            native_id: None,
            pointer: Some(format!("{node_pointer}/metadata/canvas")),
            part_index: 0,
            content_part_index: None,
        }),
        ..ArtifactReference::default()
    };
    if artifacts.len() < MAX_ARTIFACT_REFERENCES {
        artifacts.push(artifact.clone());
    }
    if parts.len() < MAX_CONTENT_PARTS {
        parts.push(ContentPart::StructuredArtifact {
            descriptor: content::bounded_shape(&Value::Object(canvas.clone())),
            source_field: "message.metadata.canvas".to_owned(),
            native_kind: "openai-canvas".to_owned(),
            reference: Some(artifact),
            record_ref: None,
        });
    }
}

fn append_invoked_resource(message: &Value, node_pointer: &str, parts: &mut Vec<ContentPart>) {
    let Some(resource) = message
        .pointer("/metadata/invoked_resource")
        .and_then(Value::as_object)
    else {
        return;
    };
    if parts.len() >= MAX_CONTENT_PARTS {
        return;
    }
    let artifact = ArtifactReference {
        kind: "openai-invoked-resource".to_owned(),
        origin: resource
            .get("app_name")
            .and_then(Value::as_str)
            .map(str::to_owned),
        uri: resource
            .get("resource_uri")
            .and_then(Value::as_str)
            .map(str::to_owned),
        completion: resource
            .get("publish_status")
            .and_then(Value::as_str)
            .map(str::to_owned),
        body_availability: Some(ContentAvailability::ReferenceOnly),
        source: Some(RecordRef {
            domain: "input-pending".to_owned(),
            revision: None,
            span: None,
            native_id: None,
            pointer: Some(format!("{node_pointer}/metadata/invoked_resource")),
            part_index: 0,
            content_part_index: None,
        }),
        ..ArtifactReference::default()
    };
    parts.push(ContentPart::StructuredArtifact {
        descriptor: content::bounded_shape(&Value::Object(resource.clone())),
        source_field: "message.metadata.invoked_resource".to_owned(),
        native_kind: "openai-invoked-resource".to_owned(),
        reference: Some(artifact),
        record_ref: None,
    });
}

fn append_search_result_groups(message: &Value, node_pointer: &str, parts: &mut Vec<ContentPart>) {
    let Some(groups) = message
        .pointer("/metadata/search_result_groups")
        .and_then(Value::as_array)
    else {
        return;
    };
    if groups.is_empty() || parts.len() >= MAX_CONTENT_PARTS {
        return;
    }
    let mut citations = Vec::new();
    let mut omitted = 0usize;
    let mut descriptor_truncated = false;
    for group in groups {
        let Some(entries) = group["entries"].as_array() else {
            continue;
        };
        for entry in entries {
            let url = entry["url"].as_str().filter(|s| !s.is_empty());
            let title = entry["title"].as_str().filter(|s| !s.is_empty());
            if url.is_none() && title.is_none() {
                continue;
            }
            if citations.len() >= MAX_ARTIFACT_REFERENCES {
                omitted = omitted.saturating_add(1);
                continue;
            }
            let uri_b =
                url.map(|u| content::bounded_text_bytes(u, content::MAX_CITATION_FIELD_BYTES));
            let title_b =
                title.map(|t| content::bounded_text_bytes(t, content::MAX_CITATION_FIELD_BYTES));
            descriptor_truncated |= uri_b.as_ref().is_some_and(|b| b.truncated)
                || title_b.as_ref().is_some_and(|b| b.truncated);
            citations.push(ArtifactCitation {
                kind: Some(BoundedText {
                    text: "search-result".to_owned(),
                    chars: "search-result".len(),
                    truncated: false,
                }),
                uri: uri_b,
                title: title_b,
                start: None,
                end: None,
                sources: Vec::new(),
                omitted_sources: 0,
                source_traversal_incomplete: false,
            });
        }
    }
    if citations.is_empty() {
        return;
    }
    let artifact = ArtifactReference {
        kind: "openai-search-results".to_owned(),
        origin: Some("openai-web-run".to_owned()),
        citation_count: Some(citations.len()),
        citations,
        omitted_citations: omitted,
        descriptor_truncated,
        body_availability: Some(ContentAvailability::ReferenceOnly),
        source: Some(RecordRef {
            domain: "input-pending".to_owned(),
            revision: None,
            span: None,
            native_id: None,
            pointer: Some(format!("{node_pointer}/metadata/search_result_groups")),
            part_index: 0,
            content_part_index: None,
        }),
        ..ArtifactReference::default()
    };
    parts.push(ContentPart::StructuredArtifact {
        descriptor: content::bounded_shape(&json!({
            "kind": "openai-search-results",
            "count": artifact.citation_count,
            "omitted": artifact.omitted_citations,
        })),
        source_field: "message.metadata.search_result_groups".to_owned(),
        native_kind: "openai-search-results".to_owned(),
        reference: Some(artifact),
        record_ref: None,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_pointer_escapes_rfc6901_tilde_and_slash() {
        let value = json!({
            "conversation_id": "conv-escape",
            "current_node": "a/b~c",
            "mapping": {
                "a/b~c": {
                    "id": "a/b~c",
                    "parent": null,
                    "children": [],
                    "message": {
                        "id": "m1",
                        "author": { "role": "user" },
                        "content": { "content_type": "text", "parts": ["hello"] }
                    }
                }
            }
        });
        let record = normalize_mapping(&value).unwrap().unwrap();
        assert_eq!(record.turns.len(), 1);
        assert_eq!(
            record.turns[0]
                .record_ref
                .as_ref()
                .and_then(|r| r.pointer.as_deref()),
            Some("/mapping/a~1b~0c/message")
        );
    }

    #[test]
    fn thoughts_with_tool_recipient_keep_consistent_reasoning_role_and_kind() {
        let value = json!({
            "conversation_id": "conv-thoughts",
            "current_node": "n1",
            "mapping": {
                "n1": {
                    "id": "n1",
                    "parent": null,
                    "children": [],
                    "message": {
                        "id": "m1",
                        "author": { "role": "assistant" },
                        "recipient": "web.run",
                        "content": {
                            "content_type": "thoughts",
                            "thoughts": [{ "summary": "plan", "content": "check docs" }]
                        }
                    }
                }
            }
        });
        let record = normalize_mapping(&value).unwrap().unwrap();
        assert_eq!(record.turns.len(), 1);
        assert_eq!(record.turns[0].role, Role::Reasoning);
        assert_eq!(record.turns[0].kind, TurnKind::Reasoning);
        assert!(record.turns[0].tool.is_none());
    }
}
