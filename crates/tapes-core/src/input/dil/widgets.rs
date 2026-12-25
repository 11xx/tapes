//! Client-defined widget extraction, typed media/product/file references,
//! artifact builders, and Markdown formatters for OpenAI DIL/GenUI records.

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::content::{
    self, ArtifactReference, ContentAvailability, ContentPart, MAX_ARTIFACT_BODY_CHARS,
    MAX_ARTIFACT_REFERENCES,
};
use crate::model::RecordRef;

use super::citations::format_md_link;
use super::template::value_to_display;
use super::MAX_EXTRACTED_PARTS;

pub(super) fn extract_client_defined_widget(
    ref_obj: &serde_json::Map<String, Value>,
    source_field: &str,
    pointer: &str,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
    seen_chart_keys: &mut HashSet<String>,
    seen_writing_bodies: &mut HashSet<String>,
) {
    let data = ref_obj.get("data").unwrap_or(&Value::Null);
    let widget_type = data
        .get("widget_type")
        .and_then(Value::as_str)
        .or_else(|| ref_obj.get("category").and_then(Value::as_str))
        .unwrap_or("widget");

    match widget_type {
        "charts_widget_v2" | "visualization" => {
            if let Some(chart) = data.get("content").filter(|v| v.is_object()) {
                let key = serde_json::to_string(chart).unwrap_or_default();
                if seen_chart_keys.insert(key) {
                    push_chart_artifact(
                        chart,
                        source_field,
                        pointer,
                        artifacts.len(),
                        parts,
                        artifacts,
                    );
                }
            }
        }
        "writing_block" => {
            if let Some(body) = data.get("content").and_then(Value::as_str) {
                let body = body.trim();
                if !body.is_empty() && seen_writing_bodies.insert(body.to_owned()) {
                    let subject = data
                        .get("subject")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    push_writing_block_artifact(
                        body,
                        None,
                        subject,
                        source_field,
                        pointer,
                        artifacts.len(),
                        parts,
                        artifacts,
                    );
                }
            }
        }
        "map_widget" | "map" => {
            let payload = data
                .get("content")
                .or_else(|| ref_obj.get("matched_text"))
                .unwrap_or(data);
            let body_text = extract_genui_payload_or_value(ref_obj, payload, "map_widget");
            push_widget_artifact(
                "map",
                "openai-map",
                "openai-client-defined-widget",
                None,
                &body_text,
                &Value::Object(ref_obj.clone()),
                source_field,
                pointer,
                parts,
                artifacts,
            );
        }
        "ask_user_input" => {
            let body_text = extract_genui_payload_or_value(ref_obj, data, "ask_user_input");
            push_widget_artifact(
                "ask-user-input",
                "openai-ask-user-input",
                "openai-client-defined-widget",
                None,
                &body_text,
                &Value::Object(ref_obj.clone()),
                source_field,
                pointer,
                parts,
                artifacts,
            );
        }
        _ => {
            let body_text = serde_json::to_string(data).unwrap_or_default();
            if body_text != "null" && body_text != "{}" {
                push_widget_artifact(
                    widget_type,
                    "openai-client-defined-widget",
                    "openai-client-defined-widget",
                    Some(widget_type.to_owned()),
                    &body_text,
                    &Value::Object(ref_obj.clone()),
                    source_field,
                    pointer,
                    parts,
                    artifacts,
                );
            }
        }
    }
}

fn extract_genui_payload_or_value(
    ref_obj: &serde_json::Map<String, Value>,
    fallback: &Value,
    key: &str,
) -> String {
    if let Some(matched) = ref_obj.get("matched_text").and_then(Value::as_str) {
        if let Some(parsed) = parse_genui_marker_json(matched) {
            if let Some(inner) = parsed.get(key) {
                return serde_json::to_string(inner).unwrap_or_default();
            }
            return serde_json::to_string(&parsed).unwrap_or_default();
        }
    }
    serde_json::to_string(fallback).unwrap_or_default()
}

fn parse_genui_marker_json(matched: &str) -> Option<Value> {
    let start = matched.find('\u{E202}')? + '\u{E202}'.len_utf8();
    let end = matched[start..]
        .find('\u{E201}')
        .map_or(matched.len(), |e| start + e);
    serde_json::from_str(&matched[start..end]).ok()
}

pub(super) fn extract_dil_ref_widget(
    ref_obj: &serde_json::Map<String, Value>,
    source_field: &str,
    pointer: &str,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
) {
    let dil_obj = ref_obj.get("dil").unwrap_or(&Value::Null);
    let label = dil_obj
        .pointer("/initialState/label")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let body_text = serde_json::to_string(dil_obj).unwrap_or_default();
    push_widget_artifact(
        "dil-widget",
        "openai-dil-widget",
        "openai-dil",
        label,
        &body_text,
        &Value::Object(ref_obj.clone()),
        source_field,
        pointer,
        parts,
        artifacts,
    );
}

pub(super) fn extract_map_ref(
    ref_obj: &serde_json::Map<String, Value>,
    source_field: &str,
    pointer: &str,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
) {
    let summary = json!({
        "answer": ref_obj.get("answer"),
        "entities": ref_obj.get("entities"),
    });
    let body_text = serde_json::to_string(&summary).unwrap_or_default();
    push_widget_artifact(
        "map",
        "openai-map",
        "openai-content-reference",
        ref_obj
            .get("answer")
            .and_then(Value::as_str)
            .map(str::to_owned),
        &body_text,
        &Value::Object(ref_obj.clone()),
        source_field,
        pointer,
        parts,
        artifacts,
    );
}

pub(super) fn extract_image_ref(
    ref_obj: &serde_json::Map<String, Value>,
    ref_type: &str,
    source_field: &str,
    pointer: &str,
    parts: &mut Vec<ContentPart>,
) {
    if let Some(images) = ref_obj.get("images").and_then(Value::as_array) {
        for (idx, entry) in images.iter().take(16).enumerate() {
            if parts.len() >= MAX_EXTRACTED_PARTS {
                break;
            }
            let image = entry.get("image_result").unwrap_or(entry);
            let uri = image["content_url"]
                .as_str()
                .or_else(|| image["url"].as_str())
                .map(str::to_owned);
            let Some(uri) = uri.filter(|u| !u.is_empty()) else {
                continue;
            };
            let mut artifact =
                base_artifact("image", ref_type, &format!("{pointer}/images/{idx}"), idx);
            artifact.uri = Some(uri);
            artifact.action = image["title"].as_str().map(str::to_owned);
            artifact.body_availability = Some(ContentAvailability::ReferenceOnly);
            parts.push(ContentPart::MediaReference {
                reference: artifact,
                source_field: format!("{source_field}.images[{idx}]"),
                native_kind: ref_type.to_owned(),
                record_ref: None,
            });
        }
        return;
    }
    if let Some(links) = ref_obj.get("asset_pointer_links").and_then(Value::as_array) {
        for (idx, link) in links.iter().take(16).enumerate() {
            if parts.len() >= MAX_EXTRACTED_PARTS {
                break;
            }
            let Some(uri) = link.as_str().filter(|u| !u.is_empty()) else {
                continue;
            };
            let mut artifact = base_artifact(
                "image",
                ref_type,
                &format!("{pointer}/asset_pointer_links/{idx}"),
                idx,
            );
            artifact.uri = Some(uri.to_owned());
            artifact.action = ref_obj
                .get("clicked_from_title")
                .and_then(Value::as_str)
                .map(str::to_owned);
            artifact.body_availability = Some(ContentAvailability::ReferenceOnly);
            parts.push(ContentPart::MediaReference {
                reference: artifact,
                source_field: format!("{source_field}.asset_pointer_links[{idx}]"),
                native_kind: ref_type.to_owned(),
                record_ref: None,
            });
        }
    }
}

pub(super) fn extract_video_ref(
    ref_obj: &serde_json::Map<String, Value>,
    source_field: &str,
    pointer: &str,
    parts: &mut Vec<ContentPart>,
) {
    if parts.len() >= MAX_EXTRACTED_PARTS {
        return;
    }
    let uri = ref_obj
        .get("url")
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
        .map(str::to_owned);
    let identity = ref_obj
        .get("video_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if uri.is_none() && identity.is_none() {
        return;
    }
    let mut artifact = base_artifact(
        "video",
        ref_obj
            .get("video_site")
            .and_then(Value::as_str)
            .unwrap_or("video"),
        pointer,
        0,
    );
    artifact.uri = uri;
    artifact.identity = identity;
    artifact.action = ref_obj
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_owned);
    artifact.body_availability = Some(ContentAvailability::ReferenceOnly);
    parts.push(ContentPart::MediaReference {
        reference: artifact,
        source_field: source_field.to_owned(),
        native_kind: "video".to_owned(),
        record_ref: None,
    });
}

pub(super) fn extract_product_ref(
    ref_obj: &serde_json::Map<String, Value>,
    ref_type: &str,
    source_field: &str,
    pointer: &str,
    parts: &mut Vec<ContentPart>,
) {
    if parts.len() >= MAX_EXTRACTED_PARTS {
        return;
    }
    let mut artifact = base_artifact("product", ref_type, pointer, 0);
    artifact.action = ref_obj
        .get("product")
        .and_then(|p| p.get("title").or_else(|| p.get("name")))
        .and_then(Value::as_str)
        .map(str::to_owned);
    artifact.body_availability = Some(ContentAvailability::ReferenceOnly);
    parts.push(ContentPart::StructuredArtifact {
        descriptor: content::bounded_shape(&Value::Object(ref_obj.clone())),
        source_field: source_field.to_owned(),
        native_kind: format!("openai-{ref_type}"),
        reference: Some(artifact),
        record_ref: None,
    });
}

pub(super) fn extract_file_ref(
    ref_obj: &serde_json::Map<String, Value>,
    source_field: &str,
    pointer: &str,
    parts: &mut Vec<ContentPart>,
) {
    if parts.len() >= MAX_EXTRACTED_PARTS {
        return;
    }
    let name = ref_obj
        .get("name")
        .or_else(|| ref_obj.get("title"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let identity = ref_obj
        .get("id")
        .or_else(|| ref_obj.get("file_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    if name.is_none() && identity.is_none() {
        return;
    }
    let mut artifact = base_artifact(
        "openai-referenced-file",
        "openai-content-reference",
        pointer,
        0,
    );
    artifact.path = name;
    artifact.identity = identity;
    artifact.body_availability = Some(ContentAvailability::ReferenceOnly);
    parts.push(ContentPart::FileReference {
        reference: artifact,
        source_field: source_field.to_owned(),
        native_kind: "file".to_owned(),
        record_ref: None,
    });
}

pub(super) fn push_chart_artifact(
    chart: &Value,
    source_field: &str,
    pointer: &str,
    index: usize,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
) {
    let chart_type = chart["chartType"].as_str().unwrap_or("chart");
    let description = chart
        .pointer("/meta/description")
        .or_else(|| chart.pointer("/meta/title"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| chart_type.to_owned());
    let body_text = serde_json::to_string(chart).unwrap_or_default();
    let mut artifact = base_artifact("chart", "openai-client-defined-widget", pointer, index);
    artifact.identity = Some(format!("chart-{}", index + 1));
    artifact.action = Some(description);
    artifact.bytes = Some(body_text.len() as u64);
    artifact.body = Some(content::bounded_text(&body_text, MAX_ARTIFACT_BODY_CHARS));
    artifact.body_availability = Some(ContentAvailability::RetainedBody);
    if parts.len() < MAX_EXTRACTED_PARTS {
        parts.push(ContentPart::StructuredArtifact {
            descriptor: content::bounded_shape(chart),
            source_field: source_field.to_owned(),
            native_kind: "openai-chart".to_owned(),
            reference: Some(artifact.clone()),
            record_ref: None,
        });
    }
    if artifacts.len() < MAX_ARTIFACT_REFERENCES {
        artifacts.push(artifact);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn push_writing_block_artifact(
    body: &str,
    identity: Option<String>,
    action: Option<String>,
    source_field: &str,
    pointer: &str,
    index: usize,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
) {
    let mut artifact = base_artifact("writing-block", "openai-writing-block", pointer, index);
    artifact.identity = identity;
    artifact.action = action;
    artifact.bytes = Some(body.len() as u64);
    artifact.body = Some(content::bounded_text(body, MAX_ARTIFACT_BODY_CHARS));
    artifact.body_availability = Some(ContentAvailability::RetainedBody);
    if parts.len() < MAX_EXTRACTED_PARTS {
        parts.push(ContentPart::StructuredArtifact {
            descriptor: content::bounded_shape(&json!({
                "kind": "writing-block",
                "identity": artifact.identity,
                "action": artifact.action,
                "chars": body.chars().count(),
            })),
            source_field: source_field.to_owned(),
            native_kind: "openai-writing-block".to_owned(),
            reference: Some(artifact.clone()),
            record_ref: None,
        });
    }
    if artifacts.len() < MAX_ARTIFACT_REFERENCES {
        artifacts.push(artifact);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn push_widget_artifact(
    kind: &str,
    native_kind: &str,
    origin: &str,
    action: Option<String>,
    body_text: &str,
    shape_value: &Value,
    source_field: &str,
    pointer: &str,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
) {
    let mut artifact = base_artifact(kind, origin, pointer, artifacts.len());
    artifact.action = action;
    if !body_text.is_empty() {
        artifact.bytes = Some(body_text.len() as u64);
        artifact.body = Some(content::bounded_text(body_text, MAX_ARTIFACT_BODY_CHARS));
        artifact.body_availability = Some(ContentAvailability::RetainedBody);
    } else {
        artifact.body_availability = Some(ContentAvailability::ReferenceOnly);
    }
    if parts.len() < MAX_EXTRACTED_PARTS {
        parts.push(ContentPart::StructuredArtifact {
            descriptor: content::bounded_shape(shape_value),
            source_field: source_field.to_owned(),
            native_kind: native_kind.to_owned(),
            reference: Some(artifact.clone()),
            record_ref: None,
        });
    }
    if artifacts.len() < MAX_ARTIFACT_REFERENCES {
        artifacts.push(artifact);
    }
}

pub(super) fn base_artifact(
    kind: &str,
    origin: &str,
    pointer: &str,
    part_index: usize,
) -> ArtifactReference {
    ArtifactReference {
        kind: kind.to_owned(),
        origin: Some(origin.to_owned()),
        source: Some(RecordRef {
            domain: "input-pending".to_owned(),
            revision: None,
            span: None,
            native_id: None,
            pointer: Some(pointer.to_owned()),
            part_index,
            content_part_index: None,
        }),
        ..ArtifactReference::default()
    }
}

pub(super) fn format_inline_reference(
    ref_obj: &serde_json::Map<String, Value>,
    ref_type: &str,
) -> String {
    if matches!(ref_type, "client_defined_widget" | "genui") {
        let data = ref_obj.get("data").unwrap_or(&Value::Null);
        let widget_type = data
            .get("widget_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        if widget_type == "charts_widget_v2" {
            return format_chart_markdown(data.get("content").unwrap_or(&Value::Null));
        }
        if widget_type == "writing_block" {
            let content = data
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let subject = data
                .get("subject")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            return if subject.is_empty() {
                content.to_owned()
            } else if content.is_empty() {
                format!("**{subject}**")
            } else {
                format!("**{subject}**\n\n{content}")
            };
        }
        if widget_type == "map_widget"
            || ref_obj.get("category").and_then(Value::as_str) == Some("map")
        {
            if let Some(matched) = ref_obj.get("matched_text").and_then(Value::as_str) {
                if let Some(parsed) = parse_genui_marker_json(matched) {
                    return format_map_markdown(parsed.get("map_widget").unwrap_or(&parsed));
                }
            }
        }
        if widget_type == "ask_user_input"
            || ref_obj.get("category").and_then(Value::as_str) == Some("ask_user_input")
        {
            if let Some(matched) = ref_obj.get("matched_text").and_then(Value::as_str) {
                if let Some(parsed) = parse_genui_marker_json(matched) {
                    return format_ask_user_input_markdown(
                        parsed.get("ask_user_input").unwrap_or(&parsed),
                    );
                }
            }
        }
    }

    if ref_type == "dil" {
        if let Some(label) = ref_obj
            .get("dil")
            .and_then(|d| d.pointer("/initialState/label"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return label.to_owned();
        }
    }

    if ref_type == "map" {
        return format_map_markdown(&Value::Object(ref_obj.clone()));
    }

    if matches!(ref_type, "image_group" | "image_v2") {
        if let Some(images) = ref_obj.get("images").and_then(Value::as_array) {
            let rendered: Vec<String> = images
                .iter()
                .filter_map(|entry| {
                    let img = entry.get("image_result").unwrap_or(entry);
                    let src = img["content_url"].as_str()?.trim();
                    if src.is_empty() {
                        return None;
                    }
                    let title = img["title"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Image");
                    let md = format!("![{title}](<{src}>)");
                    if let Some(page) = img["url"].as_str().map(str::trim).filter(|s| !s.is_empty())
                    {
                        Some(format!("[{md}](<{page}>)"))
                    } else {
                        Some(md)
                    }
                })
                .collect();
            if !rendered.is_empty() {
                return rendered.join("\n\n");
            }
        }
    }

    if ref_type == "video" {
        if let Some(url) = ref_obj
            .get("url")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
        {
            let title = ref_obj
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(url);
            return format_md_link(title, url);
        }
    }

    // Inline web/file citations
    let mut sources: Vec<(String, Option<String>)> = Vec::new();
    let mut seen = HashSet::new();
    let push_source =
        |item: &Value, sources: &mut Vec<(String, Option<String>)>, seen: &mut HashSet<String>| {
            let url = item["url"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let label = item["title"]
                .as_str()
                .or_else(|| item["attribution"].as_str())
                .or_else(|| item["name"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| url.clone());
            if let Some(label) = label {
                let key = url.clone().unwrap_or_else(|| label.clone());
                if seen.insert(key) {
                    sources.push((label, url));
                }
            }
        };
    if let Some(items) = ref_obj.get("items").and_then(Value::as_array) {
        for item in items {
            push_source(item, &mut sources, &mut seen);
            if let Some(supporting) = item["supporting_websites"].as_array() {
                for sup in supporting {
                    push_source(sup, &mut sources, &mut seen);
                }
            }
        }
    }
    if let Some(fallback) = ref_obj.get("fallback_items").and_then(Value::as_array) {
        for item in fallback {
            push_source(item, &mut sources, &mut seen);
        }
    }
    if sources.is_empty() {
        if ref_type == "file" {
            if let Some(name) = ref_obj.get("name").and_then(Value::as_str) {
                sources.push((name.to_owned(), None));
            }
        } else if ref_obj.get("url").is_some()
            || ref_obj.get("title").is_some()
            || ref_obj.get("attribution").is_some()
        {
            push_source(&Value::Object(ref_obj.clone()), &mut sources, &mut seen);
        }
    }
    if !sources.is_empty() {
        let joined = sources
            .into_iter()
            .map(|(label, url)| match url {
                Some(url) => format_md_link(&label, &url),
                None => label,
            })
            .collect::<Vec<_>>()
            .join(", ");
        return format!("({joined})");
    }

    format_alt(ref_obj.get("alt").and_then(Value::as_str))
}

fn format_alt(alt: Option<&str>) -> String {
    let Some(alt) = alt else {
        return String::new();
    };
    // Strip empty-target markdown links `[Label]()` -> `Label`
    let mut out = String::with_capacity(alt.len());
    let mut cursor = 0usize;
    while let Some(rel) = alt[cursor..].find('[') {
        let open = cursor + rel;
        out.push_str(&alt[cursor..open]);
        if let Some(close_rel) = alt[open + 1..].find("]()") {
            out.push_str(&alt[open + 1..open + 1 + close_rel]);
            cursor = open + 1 + close_rel + "]()".len();
        } else {
            out.push('[');
            cursor = open + 1;
        }
    }
    out.push_str(&alt[cursor..]);
    out
}

pub(super) fn format_chart_markdown(chart: &Value) -> String {
    let Some(x_key) = chart.get("xKey").and_then(Value::as_str) else {
        return String::new();
    };
    let Some(series) = chart.get("series").and_then(Value::as_array) else {
        return String::new();
    };
    let Some(data) = chart.get("data").and_then(Value::as_array) else {
        return String::new();
    };
    if series.is_empty() || data.is_empty() {
        return String::new();
    }
    let formatted_data = chart.get("formattedData").and_then(Value::as_array);
    let cell = |value: &str| value.replace('|', "\\|").replace('\n', " ");
    let mut lines = Vec::new();
    let title = chart
        .pointer("/meta/title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let desc = chart
        .pointer("/meta/description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(title) = title {
        lines.push(format!("**{title}**"));
    }
    if let Some(desc) = desc.filter(|d| Some(*d) != title) {
        lines.push(desc.to_owned());
    }
    if !lines.is_empty() {
        lines.push(String::new());
    }
    let mut header = vec![cell(x_key)];
    for s in series {
        let label = s["label"]
            .as_str()
            .filter(|l| !l.is_empty())
            .or_else(|| s["dataKey"].as_str())
            .unwrap_or("");
        header.push(cell(label));
    }
    lines.push(format!("| {} |", header.join(" | ")));
    lines.push(format!(
        "| {} |",
        (0..header.len())
            .map(|_| "---")
            .collect::<Vec<_>>()
            .join(" | ")
    ));
    for (idx, point) in data.iter().enumerate() {
        let mut row = vec![cell(&value_to_display(&point[x_key]))];
        for s in series {
            let dk = s["dataKey"].as_str().unwrap_or("");
            let suffix = s["valueSuffix"].as_str().unwrap_or("");
            let formatted = formatted_data
                .and_then(|fd| fd.get(idx))
                .and_then(|row| row.get(dk))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let value = formatted.unwrap_or_else(|| {
                let raw = point.get(dk).unwrap_or(&Value::Null);
                if raw.is_null() {
                    String::new()
                } else {
                    format!("{}{suffix}", value_to_display(raw))
                }
            });
            row.push(cell(&value));
        }
        lines.push(format!("| {} |", row.join(" | ")));
    }
    if let Some(footer) = chart
        .pointer("/meta/footer")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(String::new());
        lines.push(format!("*{footer}*"));
    }
    lines.join("\n")
}

pub(super) fn format_map_markdown(map: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(answer) = map["answer"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(answer.to_owned());
    }
    let points = map
        .get("points")
        .or_else(|| map.get("entities"))
        .and_then(Value::as_array);
    if let Some(points) = points {
        for point in points {
            let name = point["name"]
                .as_str()
                .or_else(|| point["title"].as_str())
                .unwrap_or("")
                .trim();
            let address = point["address"].as_str().unwrap_or("").trim();
            let category = point["category"].as_str().unwrap_or("").trim();
            if name.is_empty() && address.is_empty() {
                continue;
            }
            let mut item = format!("- **{name}**");
            if !address.is_empty() {
                item.push_str(&format!(" — {address}"));
            }
            if !category.is_empty() {
                item.push_str(&format!(" ({category})"));
            }
            lines.push(item);
        }
    }
    lines.join("\n")
}

pub(super) fn format_ask_user_input_markdown(widget: &Value) -> String {
    let Some(questions) = widget.get("questions").and_then(Value::as_array) else {
        return String::new();
    };
    let mut lines = Vec::new();
    for q in questions {
        if let Some(question) = q["question"].as_str().filter(|s| !s.is_empty()) {
            lines.push(format!("- **{question}**"));
            if let Some(options) = q["options"].as_array() {
                for opt in options {
                    if let Some(opt) = opt.as_str() {
                        lines.push(format!("  - {opt}"));
                    }
                }
            }
        }
    }
    lines.join("\n")
}
