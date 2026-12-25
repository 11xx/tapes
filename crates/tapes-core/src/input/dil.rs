//! Bounded projection and artifact extraction for OpenAI DIL/GenUI markup,
//! inline SVG diagrams, client-defined widgets, and content references.
//!
//! All template expansion and tag normalization are strictly bounded in depth,
//! iteration count, and output bytes. Fenced code blocks are never rewritten.

mod citations;
mod layout;
mod template;
mod widgets;

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::content::{ArtifactReference, ContentPart, MAX_ARTIFACT_REFERENCES};

pub(super) use layout::normalize_svg_markup;

use citations::{collect_message_citations, resolve_legacy_footnotes, resolve_pua_markers};
use layout::{
    extract_async_image_tags, extract_chart_tags, extract_svg_blocks, extract_writing_block_tags,
    project_dil_layout, project_writing_directives,
};
use template::{
    expand_each_blocks, extract_body_bindings, substitute_scalar_expressions,
    MAX_EACH_TOTAL_ITERATIONS,
};
use widgets::{
    extract_client_defined_widget, extract_dil_ref_widget, extract_file_ref, extract_image_ref,
    extract_map_ref, extract_product_ref, extract_video_ref, format_inline_reference,
};

const MAX_EXTRACTED_PARTS: usize = 64;

pub(crate) struct ProjectedOpenAiText {
    pub text: String,
    pub parts: Vec<ContentPart>,
    pub artifacts: Vec<ArtifactReference>,
    pub used_encoded_widget: bool,
}

#[derive(Clone, Debug)]
struct ResolvedLink {
    label: String,
    url: String,
}

#[derive(Clone, Debug)]
struct ResolvedAsyncImage {
    content_url: Option<String>,
    page_url: Option<String>,
}

/// Project one OpenAI `text` message's joined text alongside its metadata into
/// clean readable Markdown plus typed visual, widget, media, and citation parts.
pub(crate) fn project_text_message(
    raw_text: &str,
    message: &Value,
    node_pointer: &str,
) -> ProjectedOpenAiText {
    let metadata = message.get("metadata").unwrap_or(&Value::Null);
    let dil = metadata.get("model_dil_v2").filter(|v| v.is_object());
    let content_refs = metadata
        .get("content_references")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let has_pua = raw_text
        .chars()
        .any(|c| ('\u{E200}'..='\u{E20F}').contains(&c));
    let has_dil_syntax = dil.is_some() || contains_dil_markup(raw_text);
    let has_writing_directive = raw_text.contains(":::writing{");
    let has_footnotes = raw_text.contains('【') && metadata.get("citations").is_some();

    if !has_dil_syntax
        && content_refs.is_empty()
        && !has_pua
        && !has_writing_directive
        && !has_footnotes
    {
        return ProjectedOpenAiText {
            text: raw_text.to_owned(),
            parts: Vec::new(),
            artifacts: Vec::new(),
            used_encoded_widget: false,
        };
    }

    let mut parts = Vec::new();
    let mut artifacts = Vec::new();
    let mut used_encoded_widget = dil.is_some();

    let (link_map, async_images) = collect_resolved_components(metadata);
    let mut text = normalize_citation_punctuation(raw_text);

    // 1. Apply non-code-block `content_references` and extract widget/media artifacts.
    let mut seen_chart_keys = HashSet::new();
    let mut seen_writing_bodies = HashSet::new();
    let mut sorted_refs: Vec<(usize, &Value)> = content_refs.iter().enumerate().collect();
    sorted_refs.sort_by(|(_, a), (_, b)| {
        let len_a = a["matched_text"].as_str().map_or(0, str::len);
        let len_b = b["matched_text"].as_str().map_or(0, str::len);
        len_b.cmp(&len_a)
    });

    let mut file_replacements: Vec<String> = Vec::new();
    for (ref_index, reference) in &sorted_refs {
        let Some(ref_obj) = reference.as_object() else {
            continue;
        };
        let ref_type = ref_obj.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(ref_type, "sources_footnote" | "hidden") {
            continue;
        }
        let source_field = format!("message.metadata.content_references[{ref_index}]");
        let pointer = format!("{node_pointer}/metadata/content_references/{ref_index}");

        if ref_type == "client_defined_widget" {
            let widget_type = ref_obj
                .get("data")
                .and_then(|d| d.get("widget_type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if widget_type == "code_block" {
                continue;
            }
            used_encoded_widget = true;
            extract_client_defined_widget(
                ref_obj,
                &source_field,
                &pointer,
                &mut parts,
                &mut artifacts,
                &mut seen_chart_keys,
                &mut seen_writing_bodies,
            );
        } else if ref_type == "dil" {
            used_encoded_widget = true;
            extract_dil_ref_widget(ref_obj, &source_field, &pointer, &mut parts, &mut artifacts);
        } else if matches!(ref_type, "image_group" | "image_v2" | "image_inline") {
            extract_image_ref(ref_obj, ref_type, &source_field, &pointer, &mut parts);
        } else if ref_type == "video" {
            extract_video_ref(ref_obj, &source_field, &pointer, &mut parts);
        } else if ref_type == "map" {
            used_encoded_widget = true;
            extract_map_ref(ref_obj, &source_field, &pointer, &mut parts, &mut artifacts);
        } else if matches!(ref_type, "product" | "products" | "product_entity") {
            used_encoded_widget = true;
            extract_product_ref(ref_obj, ref_type, &source_field, &pointer, &mut parts);
        } else if ref_type == "file" {
            extract_file_ref(ref_obj, &source_field, &pointer, &mut parts);
        }

        if ref_type == "url" {
            continue;
        }
        if let Some(matched) = ref_obj.get("matched_text").and_then(Value::as_str) {
            let matched = normalize_citation_punctuation(matched);
            if !matched.is_empty() && text.contains(&matched) {
                let replacement = format_inline_reference(ref_obj, ref_type);
                text = text.replace(&matched, &replacement);
                if ref_type == "file" && !replacement.is_empty() {
                    file_replacements.push(replacement);
                }
            }
        }
    }

    // Collapse adjacent duplicated file mentions produced by consecutive markers.
    for replacement in &file_replacements {
        let doubled = format!("{replacement} {replacement}");
        while text.contains(&doubled) {
            text = text.replace(&doubled, replacement);
        }
    }

    // 2. Project `:::writing{...}\n...\n:::` directives.
    if text.contains(":::writing{") {
        text = project_writing_directives(
            &text,
            node_pointer,
            &mut parts,
            &mut artifacts,
            &mut seen_writing_bodies,
            &mut used_encoded_widget,
        );
    }

    // 3. Project DIL markup (bindings, {#each}, <svg>, <Chart>, <WritingBlock>,
    //    <AsyncImage>, <Cite>, <Link>, tables, and layout containers) outside code fences.
    if has_dil_syntax {
        let mut svg_index = 0usize;
        let mut chart_index = 0usize;
        let mut async_image_index = 0usize;
        text = map_outside_fences(&text, |segment| {
            project_dil_segment(
                segment,
                node_pointer,
                &link_map,
                &async_images,
                &mut svg_index,
                &mut chart_index,
                &mut async_image_index,
                &mut parts,
                &mut artifacts,
                &mut seen_chart_keys,
                &mut seen_writing_bodies,
                &mut used_encoded_widget,
            )
        });
    }

    // 4. Resolve OpenAI private-use markers (`\uE200...\uE201`) and legacy `【N†(...)】` footnotes.
    text = resolve_pua_markers(
        &text,
        node_pointer,
        &mut parts,
        &mut artifacts,
        &mut seen_chart_keys,
        &mut used_encoded_widget,
    );
    if has_footnotes {
        text = resolve_legacy_footnotes(&text, metadata);
    }

    // 5. Retain bounded message-level citations (combining content_references + DIL componentResults).
    if let Some((citation_part, citation_artifact)) =
        collect_message_citations(metadata, node_pointer)
    {
        if parts.len() < MAX_EXTRACTED_PARTS {
            parts.push(citation_part);
        }
        if artifacts.len() < MAX_ARTIFACT_REFERENCES {
            artifacts.push(citation_artifact);
        }
    }

    text = collapse_blank_lines(&text);

    ProjectedOpenAiText {
        text,
        parts,
        artifacts,
        used_encoded_widget,
    }
}

fn contains_dil_markup(text: &str) -> bool {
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

fn normalize_citation_punctuation(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\u{00A0}' | '\u{202F}' | '\u{2007}' | '\u{2060}' => out.push(' '),
            '\u{2010}'..='\u{2015}' | '\u{2212}' => out.push('-'),
            '\u{E203}' | '\u{E204}' => {}
            _ => out.push(ch),
        }
    }
    out
}

fn collect_resolved_components(
    metadata: &Value,
) -> (HashMap<String, ResolvedLink>, Vec<ResolvedAsyncImage>) {
    let mut links: HashMap<String, ResolvedLink> = HashMap::new();
    let mut async_images: Vec<ResolvedAsyncImage> = Vec::new();

    if let Some(comp_results) = metadata
        .pointer("/model_dil_v2/appData/opGenui/componentResults")
        .and_then(Value::as_object)
    {
        // Sort keys for deterministic async image ordering.
        let mut keys: Vec<&String> = comp_results.keys().collect();
        keys.sort();
        for key in keys {
            let Some(state) = comp_results[key].get("state").and_then(Value::as_object) else {
                continue;
            };
            if let Some(items) = state.get("items").and_then(Value::as_array) {
                for item in items {
                    let Some(url) = item["url"].as_str().filter(|u| !u.is_empty()) else {
                        continue;
                    };
                    let label = item["source_label"]
                        .as_str()
                        .or_else(|| item["title"].as_str())
                        .or_else(|| item["source_name"].as_str())
                        .unwrap_or(url)
                        .to_owned();
                    let resolved = ResolvedLink {
                        label,
                        url: url.to_owned(),
                    };
                    if let Some(ref_id) = item["ref_id"].as_str() {
                        links
                            .entry(ref_id.to_owned())
                            .or_insert_with(|| resolved.clone());
                    }
                    if let Some(refs) = item["refs"].as_array() {
                        for r in refs {
                            if let Some(id) = format_ref_id_object(r) {
                                links.entry(id).or_insert_with(|| resolved.clone());
                            }
                        }
                    }
                }
            }
            if let Some(url) = state.get("url").and_then(Value::as_str) {
                if let Some(ref_id) = state.get("refid").and_then(Value::as_str) {
                    let label = state
                        .get("source_label")
                        .or_else(|| state.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or(url)
                        .to_owned();
                    links.entry(ref_id.to_owned()).or_insert(ResolvedLink {
                        label,
                        url: url.to_owned(),
                    });
                }
            }
            if state.contains_key("image_fit") {
                if let Some(images) = state.get("images").and_then(Value::as_array) {
                    if let Some(first) = images.first() {
                        async_images.push(ResolvedAsyncImage {
                            content_url: first["content_url"].as_str().map(str::to_owned),
                            page_url: first["url"].as_str().map(str::to_owned),
                        });
                    }
                }
            }
        }
    }

    if let Some(groups) = metadata
        .get("search_result_groups")
        .and_then(Value::as_array)
    {
        for group in groups {
            let Some(entries) = group["entries"].as_array() else {
                continue;
            };
            for entry in entries {
                let Some(url) = entry["url"].as_str().filter(|u| !u.is_empty()) else {
                    continue;
                };
                if let Some(id) = format_ref_id_object(&entry["ref_id"]) {
                    let label = entry["title"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .or_else(|| entry["source_name"].as_str())
                        .or_else(|| entry["attribution"].as_str())
                        .unwrap_or(url)
                        .to_owned();
                    links.entry(id).or_insert(ResolvedLink {
                        label,
                        url: url.to_owned(),
                    });
                }
            }
        }
    }

    (links, async_images)
}

fn format_ref_id_object(value: &Value) -> Option<String> {
    let turn_index = value.get("turn_index")?.as_u64()?;
    let ref_type = value.get("ref_type")?.as_str()?;
    let ref_index = value.get("ref_index")?.as_u64()?;
    Some(format!("turn{turn_index}{ref_type}{ref_index}"))
}

/// Apply `transform` only to spans outside triple-backtick / triple-tilde code fences.
fn map_outside_fences(input: &str, mut transform: impl FnMut(&str) -> String) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prose = String::new();
    let mut fence_char: Option<u8> = None;
    let mut fence_len: usize = 0;

    for line in input.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if let Some(fc) = fence_char {
            out.push_str(line);
            let count = trimmed.bytes().take_while(|&b| b == fc).count();
            if count >= fence_len && trimmed[count..].trim().is_empty() {
                fence_char = None;
                fence_len = 0;
            }
        } else if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let fc = trimmed.as_bytes()[0];
            let count = trimmed.bytes().take_while(|&b| b == fc).count();
            if !prose.is_empty() {
                out.push_str(&transform(&prose));
                prose.clear();
            }
            out.push_str(line);
            fence_char = Some(fc);
            fence_len = count;
        } else {
            prose.push_str(line);
        }
    }
    if !prose.is_empty() {
        out.push_str(&transform(&prose));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn project_dil_segment(
    segment: &str,
    node_pointer: &str,
    link_map: &HashMap<String, ResolvedLink>,
    async_images: &[ResolvedAsyncImage],
    svg_index: &mut usize,
    chart_index: &mut usize,
    async_image_index: &mut usize,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
    seen_chart_keys: &mut HashSet<String>,
    seen_writing_bodies: &mut HashSet<String>,
    used_encoded_widget: &mut bool,
) -> String {
    // 1. Parse and strip `{@body ...}` declarations.
    let (mut working, env) = extract_body_bindings(segment);

    // 2. Expand bounded `{#each ...}` loops.
    if working.contains("{#each ") {
        let mut remaining_iterations = MAX_EACH_TOTAL_ITERATIONS;
        working = expand_each_blocks(&working, &env, 0, &mut remaining_iterations);
    }

    // 3. Evaluate remaining simple bound variable expressions in prose (e.g., `{selected}`).
    if !env.scalars.is_empty() || !env.arrays.is_empty() {
        working = substitute_scalar_expressions(&working, &env);
    }

    // 4. Extract inline `<svg>...</svg>` graphics into placeholders so layout tag
    //    unwrapping never strips SVG elements, and record each as a StructuredArtifact.
    let mut protected_blocks: Vec<String> = Vec::new();
    if working.contains("<svg") {
        working = extract_svg_blocks(
            &working,
            node_pointer,
            svg_index,
            &mut protected_blocks,
            parts,
            artifacts,
            used_encoded_widget,
        );
    }

    // 5. Extract inline `<Chart content={...}/>` widgets.
    if working.contains("<Chart") {
        working = extract_chart_tags(
            &working,
            node_pointer,
            chart_index,
            &mut protected_blocks,
            parts,
            artifacts,
            seen_chart_keys,
            used_encoded_widget,
        );
    }

    // 6. Extract `<WritingBlock ...>...</WritingBlock>`.
    if working.contains("<WritingBlock") {
        working = extract_writing_block_tags(
            &working,
            node_pointer,
            parts,
            artifacts,
            seen_writing_bodies,
            used_encoded_widget,
        );
    }

    // 7. Extract `<AsyncImage .../>`.
    if working.contains("<AsyncImage") {
        working = extract_async_image_tags(
            &working,
            node_pointer,
            async_images,
            async_image_index,
            parts,
            artifacts,
            used_encoded_widget,
        );
    }

    // 8. Project DIL inline & layout tags (`<Cite>`, `<Link>`, `<table>`, `<title>`,
    //    `<caption>`, `<divider/>`, `<button>`, `<icon>`, `<box>`, `<row>`, `<grid>`, `<card>`, etc.).
    working = project_dil_layout(&working, link_map);

    // 9. Restore protected fenced SVG and Markdown chart blocks verbatim.
    for (index, block) in protected_blocks.into_iter().enumerate() {
        let marker = format!("\u{E000}TAPES_BLOCK_{index}\u{E001}");
        working = working.replace(&marker, &block);
    }

    working
}

fn collapse_blank_lines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut blanks = 0usize;
    for line in input.lines() {
        if line.trim().is_empty() {
            blanks += 1;
            if blanks <= 1 {
                out.push('\n');
            }
        } else {
            blanks = 0;
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use template::{
        eval_dil_expr, expand_each_blocks, quote_unquoted_js_keys, DilEnv, MAX_EACH_DEPTH,
        MAX_EACH_ITEMS, MAX_EACH_TOTAL_ITERATIONS,
    };

    #[test]
    fn expands_dil_each_svg_and_preserves_fenced_rust_generics() {
        let raw = r##"Intro paragraph. <Cite ref="turn1view0"/>

<box border radius="lg" padding={3} gap={2}>
  <text weight="medium" size="sm" color="success">Architecture diagram</text>
  <svg viewBox="0 0 340 238" width="100%">
    {#each [7,119,231] as x,i}
      <rect x={x} y="119" width="102" height="40" rx="6" fillOpacity=".08" strokeWidth={1.5}/>
      <text x={x+51} y="135" fontSize="11" fontWeight="600" textAnchor="middle">Worker {i+1}</text>
      <path d={`M${x+51} 159 V174`} stroke="#16a34a"/>
    {/each}
  </svg>
  <caption>Proposed execution backend.</caption>
</box>

```rust
pub struct Policy {
    pub allowance: Option<AllowancePolicy>,
}
```
"##;
        let message = json!({
            "metadata": {
                "model_dil_v2": {
                    "appData": {
                        "opGenui": {
                            "componentResults": {
                                "r1": {
                                    "state": {
                                        "items": [{
                                            "ref_id": "turn1view0",
                                            "source_label": "Docs",
                                            "url": "https://example.test/docs"
                                        }]
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
        let projected = project_text_message(raw, &message, "/mapping/n1/message");
        assert!(projected.used_encoded_widget);
        assert!(projected
            .text
            .contains("([Docs](https://example.test/docs))"));
        assert!(projected.text.contains("```svg\n<svg"));
        assert!(projected
            .text
            .contains("xmlns=\"http://www.w3.org/2000/svg\""));
        assert!(projected.text.contains("fill-opacity=\".08\""));
        assert!(projected.text.contains("stroke-width=\"1.5\""));
        assert!(projected.text.contains("x=\"58\""));
        assert!(projected.text.contains("x=\"170\""));
        assert!(projected.text.contains("x=\"282\""));
        assert!(projected.text.contains("d=\"M58 159 V174\""));
        assert!(projected.text.contains("Worker 1"));
        assert!(projected.text.contains("Worker 3"));
        assert!(!projected.text.contains("{#each"));
        assert!(!projected.text.contains("<box"));
        // Rust generics inside fenced block remain untouched!
        assert!(projected.text.contains("Option<AllowancePolicy>"));

        let svg_artifact = projected
            .artifacts
            .iter()
            .find(|a| a.kind == "svg")
            .expect("extracted svg artifact");
        assert_eq!(
            svg_artifact.action.as_deref(),
            Some("Proposed execution backend.")
        );
        let svg_body = &svg_artifact.body.as_ref().unwrap().text;
        assert!(svg_body.starts_with("<svg "));
        assert!(svg_body.contains("Worker 2"));
    }

    #[test]
    fn projects_chart_widget_and_pua_markers() {
        let raw = "See \u{E200}url\u{E202}Benchmark\u{E202}https://example.test/bench\u{E201}.\n\n<Chart content={{\"chartType\":\"bar\",\"xKey\":\"model\",\"series\":[{\"dataKey\":\"score\",\"label\":\"Score\",\"valueSuffix\":\"%\"}],\"data\":[{\"model\":\"A\",\"score\":82.3}]}}/>";
        let message = json!({
            "metadata": {
                "content_references": [{
                    "type": "client_defined_widget",
                    "category": "visualization",
                    "data": {
                        "widget_type": "charts_widget_v2",
                        "content": {
                            "chartType": "bar",
                            "xKey": "model",
                            "series": [{"dataKey": "score", "label": "Score", "valueSuffix": "%"}],
                            "data": [{"model": "A", "score": 82.3}]
                        }
                    }
                }]
            }
        });
        let projected = project_text_message(raw, &message, "/mapping/n2/message");
        assert!(projected
            .text
            .contains("[Benchmark](https://example.test/bench)"));
        assert!(projected.text.contains("| model | Score |"));
        assert!(projected.text.contains("| A | 82.3% |"));
        assert!(!projected.text.contains('\u{E200}'));
        assert_eq!(
            projected
                .artifacts
                .iter()
                .filter(|a| a.kind == "chart")
                .count(),
            1
        );
    }

    #[test]
    fn quote_unquoted_js_keys_handles_escaped_multibyte_utf8() {
        let input = "{label: \"hello\\\u{00E9}world\", next: \"ok\"}";
        let normalized = quote_unquoted_js_keys(input);
        assert!(normalized.contains("\"label\""));
        assert!(normalized.contains("\"next\""));
        assert!(normalized.contains("\\\u{00E9}world"));
    }

    #[test]
    fn arith_parser_caps_recursion_depth_without_stack_overflow() {
        let vars = HashMap::new();
        let arrays = HashMap::new();

        assert_eq!(
            eval_dil_expr("((1 + 2) * 3)", &vars, &arrays).as_deref(),
            Some("9")
        );

        let deep_parens = format!("{}1+1{}", "(".repeat(2_000), ")".repeat(2_000));
        assert_eq!(eval_dil_expr(&deep_parens, &vars, &arrays), None);

        let deep_unary = format!("{}1", "-".repeat(2_000));
        assert_eq!(eval_dil_expr(&deep_unary, &vars, &arrays), None);
    }

    #[test]
    fn expand_each_blocks_caps_total_iterations_on_nested_empty_loops() {
        let mut env = DilEnv::default();
        env.arrays.insert(
            "items".to_owned(),
            (0..MAX_EACH_ITEMS).map(|i| json!(i)).collect(),
        );
        let mut template = String::new();
        for level in 0..MAX_EACH_DEPTH {
            template.push_str(&format!("{{#each items as x{level}}}"));
        }
        for _ in 0..MAX_EACH_DEPTH {
            template.push_str("{/each}");
        }

        let mut remaining = MAX_EACH_TOTAL_ITERATIONS;
        let _ = expand_each_blocks(&template, &env, 0, &mut remaining);
        assert_eq!(remaining, 0);
    }
}
