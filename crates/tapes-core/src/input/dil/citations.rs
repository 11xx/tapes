//! Private-use-area (PUA) marker resolution, legacy footnote expansion,
//! and per-message citation collection for OpenAI text records.

use std::collections::{BTreeMap, HashSet};

use serde_json::{json, Value};

use crate::content::{
    self, ArtifactCitation, ArtifactReference, ContentAvailability, ContentPart,
    MAX_ARTIFACT_BODY_CHARS, MAX_ARTIFACT_REFERENCES,
};
use crate::model::BoundedText;

use super::widgets::{
    base_artifact, format_ask_user_input_markdown, format_chart_markdown, format_map_markdown,
    push_chart_artifact, push_widget_artifact,
};

pub(super) fn resolve_pua_markers(
    input: &str,
    node_pointer: &str,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
    seen_chart_keys: &mut HashSet<String>,
    used_encoded_widget: &mut bool,
) -> String {
    if !input
        .chars()
        .any(|c| ('\u{E200}'..='\u{E20F}').contains(&c))
    {
        return input.to_owned();
    }
    let mut seen_widget_bodies: HashSet<String> = artifacts
        .iter()
        .filter_map(|artifact| artifact.body.as_ref().map(|body| body.text.clone()))
        .collect();
    let mut genui_index = 0usize;
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find('\u{E200}') {
        let start = cursor + rel;
        out.push_str(&input[cursor..start]);
        let after = start + '\u{E200}'.len_utf8();
        let Some(end_rel) = input[after..].find('\u{E201}') else {
            cursor = after;
            continue;
        };
        let body = &input[after..after + end_rel];
        cursor = after + end_rel + '\u{E201}'.len_utf8();

        let segments: Vec<&str> = body.split('\u{E202}').collect();
        match segments.first().copied() {
            Some("url") if segments.len() >= 3 => {
                out.push_str(&format_md_link(segments[1], segments[2]));
            }
            Some("entity") if segments.len() >= 2 => {
                if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(segments[1]) {
                    if let Some(name) = items.get(1).and_then(Value::as_str) {
                        out.push_str(name);
                    }
                }
            }
            Some("product") if segments.len() >= 2 => {
                if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(segments[1]) {
                    if let Some(name) = items.get(1).and_then(Value::as_str) {
                        out.push_str(name);
                    }
                }
            }
            Some("products") if segments.len() >= 2 => {
                if let Ok(parsed) = serde_json::from_str::<Value>(segments[1]) {
                    if let Some(selections) = parsed["selections"].as_array() {
                        let names: Vec<&str> = selections
                            .iter()
                            .filter_map(|s| s.as_array()?.get(1)?.as_str())
                            .collect();
                        if !names.is_empty() {
                            out.push_str(&names.join(", "));
                        }
                    }
                }
            }
            Some("video") if segments.len() >= 2 => {
                out.push_str(segments[1]);
            }
            Some("genui") if segments.len() >= 2 => {
                if let Ok(parsed) = serde_json::from_str::<Value>(segments[1]) {
                    let source_field = format!("message.text#genui[{genui_index}]");
                    let pointer = format!("{node_pointer}#genui[{genui_index}]");
                    genui_index += 1;
                    *used_encoded_widget = true;
                    if let Some(chart) = parsed.pointer("/charts_widget_v2/content") {
                        out.push_str(&format_chart_markdown(chart));
                        if chart.is_object() {
                            let key = serde_json::to_string(chart).unwrap_or_default();
                            if seen_chart_keys.insert(key) {
                                push_chart_artifact(
                                    chart,
                                    &source_field,
                                    &pointer,
                                    artifacts.len(),
                                    parts,
                                    artifacts,
                                );
                            }
                        }
                    } else if let Some(map) = parsed.get("map_widget") {
                        out.push_str(&format_map_markdown(map));
                        let body_text = serde_json::to_string(map).unwrap_or_default();
                        let bounded = content::bounded_text(&body_text, MAX_ARTIFACT_BODY_CHARS);
                        if !body_text.is_empty() && seen_widget_bodies.insert(bounded.text) {
                            push_widget_artifact(
                                "map",
                                "openai-map",
                                "openai-genui-marker",
                                None,
                                &body_text,
                                map,
                                &source_field,
                                &pointer,
                                parts,
                                artifacts,
                            );
                        }
                    } else if let Some(ask) = parsed.get("ask_user_input") {
                        out.push_str(&format_ask_user_input_markdown(ask));
                        let body_text = serde_json::to_string(ask).unwrap_or_default();
                        let bounded = content::bounded_text(&body_text, MAX_ARTIFACT_BODY_CHARS);
                        if !body_text.is_empty() && seen_widget_bodies.insert(bounded.text) {
                            push_widget_artifact(
                                "ask-user-input",
                                "openai-ask-user-input",
                                "openai-genui-marker",
                                None,
                                &body_text,
                                ask,
                                &source_field,
                                &pointer,
                                parts,
                                artifacts,
                            );
                        }
                    } else if let Some(label) = parsed
                        .pointer("/suggest_automation/label")
                        .and_then(Value::as_str)
                    {
                        out.push_str(label);
                    } else if let Some(obj) = parsed.as_object() {
                        let widget_name = obj
                            .keys()
                            .next()
                            .map(String::as_str)
                            .unwrap_or("genui-widget");
                        let body_text = serde_json::to_string(&parsed).unwrap_or_default();
                        let bounded = content::bounded_text(&body_text, MAX_ARTIFACT_BODY_CHARS);
                        if !body_text.is_empty() {
                            out.push_str(&format!(
                                "\n[widget: {widget_name}]\n```json\n{}\n```\n",
                                bounded.text
                            ));
                            if seen_widget_bodies.insert(bounded.text) {
                                push_widget_artifact(
                                    widget_name,
                                    "openai-genui-widget",
                                    "openai-genui-marker",
                                    Some(widget_name.to_owned()),
                                    &body_text,
                                    &parsed,
                                    &source_field,
                                    &pointer,
                                    parts,
                                    artifacts,
                                );
                            }
                        }
                    }
                }
            }
            _ => {
                // Strip opaque citation/image_group/navlist/file control tokens.
            }
        }
    }
    out.push_str(&input[cursor..]);
    out.chars()
        .filter(|c| !('\u{E200}'..='\u{E20F}').contains(c))
        .collect()
}

pub(super) fn resolve_legacy_footnotes(input: &str, metadata: &Value) -> String {
    let Some(citations) = metadata.get("citations").and_then(Value::as_array) else {
        return input.to_owned();
    };
    if citations.is_empty() || !input.contains('【') {
        return input.to_owned();
    }
    let mut by_idx: BTreeMap<u64, (String, Option<String>)> = BTreeMap::new();
    for citation in citations {
        if let Some(idx) = citation
            .pointer("/metadata/extra/cited_message_idx")
            .and_then(Value::as_u64)
        {
            let title = citation
                .pointer("/metadata/title")
                .and_then(Value::as_str)
                .unwrap_or("Source")
                .to_owned();
            let url = citation
                .pointer("/metadata/url")
                .and_then(Value::as_str)
                .map(str::to_owned);
            by_idx.insert(idx, (title, url));
        }
    }
    if by_idx.is_empty() {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find('【') {
        let start = cursor + rel;
        out.push_str(&input[cursor..start]);
        let after = start + '【'.len_utf8();
        let Some(end_rel) = input[after..].find('】') else {
            out.push_str(&input[start..]);
            return out;
        };
        let inside = &input[after..after + end_rel];
        let next_cursor = after + end_rel + '】'.len_utf8();
        if let Some((digits, _)) = inside.split_once('†') {
            if let Ok(idx) = digits.parse::<u64>() {
                if let Some((title, url)) = by_idx.get(&idx) {
                    match url {
                        Some(url) => out.push_str(&format!("({})", format_md_link(title, url))),
                        None => out.push_str(&format!("[^{idx}]")),
                    }
                    cursor = next_cursor;
                    continue;
                }
            }
        }
        out.push_str(&input[start..next_cursor]);
        cursor = next_cursor;
    }
    out.push_str(&input[cursor..]);
    out
}

pub(super) fn collect_message_citations(
    metadata: &Value,
    node_pointer: &str,
) -> Option<(ContentPart, ArtifactReference)> {
    let (mut citations, mut omitted, incomplete, mut descriptor_truncated) =
        crate::input::citations::collect_citations(metadata);

    // Also include resolved DIL componentResults URLs not already captured via content_references.
    let mut seen_urls: HashSet<String> = citations
        .iter()
        .filter_map(|c| c.uri.as_ref().map(|u| u.text.clone()))
        .chain(citations.iter().flat_map(|c| {
            c.sources
                .iter()
                .filter_map(|s| s.uri.as_ref().map(|u| u.text.clone()))
        }))
        .collect();

    if let Some(comp_results) = metadata
        .pointer("/model_dil_v2/appData/opGenui/componentResults")
        .and_then(Value::as_object)
    {
        let mut keys: Vec<&String> = comp_results.keys().collect();
        keys.sort();
        for key in keys {
            let Some(state) = comp_results[key].get("state").and_then(Value::as_object) else {
                continue;
            };
            let mut candidates: Vec<(&str, Option<&str>)> = Vec::new();
            if let Some(url) = state.get("url").and_then(Value::as_str) {
                let title = state
                    .get("title")
                    .or_else(|| state.get("source_label"))
                    .and_then(Value::as_str);
                candidates.push((url, title));
            }
            if let Some(items) = state.get("items").and_then(Value::as_array) {
                for item in items {
                    if let Some(url) = item["url"].as_str() {
                        let title = item["title"]
                            .as_str()
                            .or_else(|| item["source_label"].as_str());
                        candidates.push((url, title));
                    }
                }
            }
            for (url, title) in candidates {
                if url.is_empty() || !seen_urls.insert(url.to_owned()) {
                    continue;
                }
                if citations.len() >= MAX_ARTIFACT_REFERENCES {
                    omitted = omitted.saturating_add(1);
                    continue;
                }
                let uri_bounded =
                    content::bounded_text_bytes(url, content::MAX_CITATION_FIELD_BYTES);
                let title_bounded = title
                    .map(|t| content::bounded_text_bytes(t, content::MAX_CITATION_FIELD_BYTES));
                descriptor_truncated |=
                    uri_bounded.truncated || title_bounded.as_ref().is_some_and(|b| b.truncated);
                citations.push(ArtifactCitation {
                    kind: Some(BoundedText {
                        text: "dil-link".to_owned(),
                        chars: "dil-link".len(),
                        truncated: false,
                    }),
                    uri: Some(uri_bounded),
                    title: title_bounded,
                    start: None,
                    end: None,
                    sources: Vec::new(),
                    omitted_sources: 0,
                    source_traversal_incomplete: false,
                });
            }
        }
    }

    if citations.is_empty() {
        return None;
    }

    let pointer = format!("{node_pointer}/metadata/citations");
    let mut artifact = base_artifact("openai-citations", "openai-message-metadata", &pointer, 0);
    artifact.citation_count = Some(citations.len());
    artifact.citations = citations;
    artifact.omitted_citations = omitted;
    artifact.citation_traversal_incomplete = incomplete;
    artifact.descriptor_truncated = descriptor_truncated;
    artifact.body_availability = Some(ContentAvailability::ReferenceOnly);

    let part = ContentPart::StructuredArtifact {
        descriptor: content::bounded_shape(&json!({
            "kind": "openai-citations",
            "count": artifact.citation_count,
            "omitted": artifact.omitted_citations,
        })),
        source_field: "message.metadata.content_references".to_owned(),
        native_kind: "openai-citations".to_owned(),
        reference: Some(artifact.clone()),
        record_ref: None,
    };
    Some((part, artifact))
}

pub(super) fn format_md_link(label: &str, url: &str) -> String {
    let clean_label = label.replace('[', "\\[").replace(']', "\\]");
    let url = url.trim();
    if url.contains([' ', '(', ')']) {
        format!("[{clean_label}](<{url}>)")
    } else {
        format!("[{clean_label}]({url})")
    }
}
