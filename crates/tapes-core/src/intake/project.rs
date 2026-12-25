//! Profile projections for `tapes-intake/1`:
//! - `openai-mapping/1` (`service: "chatgpt"`, `route: "openai-export"`)
//! - `chatgpt-exporter/1` (`service: "chatgpt"`, `route: "chatgpt-exporter"`)
//! - `perplexity/1` (`service: "perplexity"`, `route: "perplexity"`)
//! - `cos/1` (`service: "chatgpt"`, `route: "cos"`)
//!
//! Projections emit all graph nodes (on and off the selected branch) without
//! node, part, or body length caps, keep verbatim text located by RFC 6901
//! pointer and raw byte span, and carry inline text only when derived.

mod common;
mod cos;
mod exporter;
mod openai;
mod perplexity;

use crate::intake::json_stream::JsonNode;
use crate::intake::wire::{
    PROFILE_CHATGPT_EXPORTER_V1, PROFILE_OPENAI_MAPPING_V1, PROFILE_PERPLEXITY_V1,
};

pub use common::{
    build_deep_research_report_asset, compute_content_sha256, json_timestamp, LibraryFileAssoc,
    ProjectContext, ProjectedConversation,
};
pub use cos::{project_cos_conversation, CosParsedMessage};
pub use exporter::project_chatgpt_exporter_flat_json;
pub(crate) use exporter::project_exporter_normalized_document;
pub use openai::project_mapping_conversation;
pub use perplexity::project_perplexity_conversation;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content;
    use crate::intake::json_stream::parse_single_json;
    use crate::intake::wire::AssetEvent;
    use base64::Engine as _;
    use std::collections::HashMap;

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
