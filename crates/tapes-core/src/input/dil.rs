//! Bounded projection and artifact extraction for OpenAI DIL/GenUI markup,
//! inline SVG diagrams, client-defined widgets, and content references.
//!
//! All template expansion and tag normalization are strictly bounded in depth,
//! iteration count, and output bytes. Fenced code blocks are never rewritten.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{json, Value};

use crate::content::{
    self, ArtifactCitation, ArtifactReference, ContentAvailability, ContentPart,
    MAX_ARTIFACT_BODY_CHARS, MAX_ARTIFACT_REFERENCES,
};
use crate::model::{BoundedText, RecordRef};

const MAX_EACH_ITEMS: usize = 128;
const MAX_EACH_DEPTH: usize = 8;
const MAX_EACH_TOTAL_ITERATIONS: usize = 4_096;
const MAX_ARITH_DEPTH: usize = 64;
const MAX_EXPANDED_BYTES: usize = 512 * 1024;
const MAX_EXTRACTED_PARTS: usize = 64;
const MAX_TAG_ITERATIONS: usize = 8_192;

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

#[derive(Default)]
struct DilEnv {
    arrays: HashMap<String, Vec<Value>>,
    scalars: HashMap<String, Value>,
}

fn extract_body_bindings(input: &str) -> (String, DilEnv) {
    let mut env = DilEnv::default();
    if !input.contains("{@body ") {
        return (input.to_owned(), env);
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(rel) = input[cursor..].find("{@body ") {
        let start = cursor + rel;
        out.push_str(&input[cursor..start]);
        let Some(end) = find_matching_brace(input, start) else {
            out.push_str(&input[start..]);
            return (out, env);
        };
        let body = input[start + "{@body ".len()..end].trim();
        parse_body_binding(body, &mut env);
        cursor = end + 1;
    }
    out.push_str(&input[cursor..]);
    (out, env)
}

fn parse_body_binding(body: &str, env: &mut DilEnv) {
    let Some(rest) = body.strip_prefix("const ") else {
        return;
    };
    let rest = rest.trim();
    // `const [selected, setSelected] = DIL.useState("Semnema")`
    if let Some(after_bracket) = rest.strip_prefix('[') {
        if let Some(close) = after_bracket.find(']') {
            let var_name = after_bracket[..close]
                .split(',')
                .next()
                .map(str::trim)
                .unwrap_or("");
            if !var_name.is_empty() {
                if let Some(call_pos) = rest.find("useState(") {
                    let arg = rest[call_pos + "useState(".len()..].trim();
                    let arg = arg.strip_suffix(')').unwrap_or(arg).trim();
                    if let Ok(value) = serde_json::from_str::<Value>(arg) {
                        env.scalars.insert(var_name.to_owned(), value);
                    }
                }
            }
        }
        return;
    }
    // `const names = [...]`
    if let Some((lhs, rhs)) = rest.split_once('=') {
        let name = lhs.trim();
        let rhs = rhs.trim().trim_end_matches(';').trim();
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            if let Ok(Value::Array(items)) = parse_js_like_json(rhs) {
                env.arrays.insert(
                    name.to_owned(),
                    items.into_iter().take(MAX_EACH_ITEMS).collect(),
                );
            } else if let Ok(value) = parse_js_like_json(rhs) {
                env.scalars.insert(name.to_owned(), value);
            }
        }
    }
}

/// Parse JSON or slightly relaxed JS object/array literals (unquoted identifier keys).
fn parse_js_like_json(input: &str) -> Result<Value, ()> {
    if let Ok(value) = serde_json::from_str::<Value>(input) {
        return Ok(value);
    }
    let normalized = quote_unquoted_js_keys(input);
    serde_json::from_str::<Value>(&normalized).map_err(|_| ())
}

fn quote_unquoted_js_keys(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len() + 32);
    let mut i = 0;
    let mut in_string = false;
    let mut string_quote = b'"';
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                let ch = input[i..].chars().next().unwrap();
                out.push(ch);
                escaped = false;
                i += ch.len_utf8();
                continue;
            }
            if b == b'\\' {
                out.push('\\');
                escaped = true;
                i += 1;
                continue;
            }
            if b == string_quote {
                in_string = false;
                out.push('"');
                i += 1;
                continue;
            }
            if b == b'"' && string_quote == b'\'' {
                out.push_str("\\\"");
                i += 1;
                continue;
            }
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if b == b'"' || b == b'\'' {
            in_string = true;
            string_quote = b;
            out.push('"');
            i += 1;
            continue;
        }
        // Check for trailing comma before `]` or `}`
        if b == b',' {
            let mut look = i + 1;
            while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                look += 1;
            }
            if look < bytes.len() && matches!(bytes[look], b']' | b'}') {
                i += 1;
                continue;
            }
        }
        // Quote bare JS object keys immediately following `{` or `,`
        if (b.is_ascii_alphabetic() || b == b'_')
            && out
                .trim_end()
                .bytes()
                .last()
                .is_some_and(|prev| matches!(prev, b'{' | b','))
        {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let mut look = i;
            while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                look += 1;
            }
            if look < bytes.len() && bytes[look] == b':' {
                out.push('"');
                out.push_str(&input[start..i]);
                out.push('"');
            } else {
                out.push_str(&input[start..i]);
            }
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn find_matching_brace(input: &str, open_pos: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    if bytes.get(open_pos) != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string: Option<u8> = None;
    let mut escaped = false;
    let mut i = open_pos;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(quote) = in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == quote {
                in_string = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => in_string = Some(b),
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn expand_each_blocks(
    input: &str,
    env: &DilEnv,
    depth: usize,
    remaining_iterations: &mut usize,
) -> String {
    if depth >= MAX_EACH_DEPTH || *remaining_iterations == 0 || !input.contains("{#each ") {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find("{#each ") {
        if *remaining_iterations == 0 {
            break;
        }
        let start = cursor + rel;
        out.push_str(&input[cursor..start]);
        let Some(header_end) = find_matching_brace(input, start) else {
            out.push_str(&input[start..]);
            return out;
        };
        let header = input[start + "{#each ".len()..header_end].trim();
        let Some((body_end, close_end)) = find_matching_each_end(input, header_end + 1) else {
            out.push_str(&input[start..]);
            return out;
        };
        let body = &input[header_end + 1..body_end];
        let expanded = expand_one_each(header, body, env, depth, remaining_iterations);
        if out.len().saturating_add(expanded.len()) > MAX_EXPANDED_BYTES {
            out.push_str(&input[start..close_end]);
        } else {
            out.push_str(&expanded);
        }
        cursor = close_end;
    }
    out.push_str(&input[cursor..]);
    out
}

fn find_matching_each_end(input: &str, from: usize) -> Option<(usize, usize)> {
    let mut depth = 1usize;
    let mut pos = from;
    while pos < input.len() {
        let next_open = input[pos..].find("{#each ").map(|o| pos + o);
        let next_close = input[pos..].find("{/each}").map(|c| pos + c);
        match (next_open, next_close) {
            (_, None) => return None,
            (Some(o), Some(c)) if o < c => {
                depth += 1;
                pos = o + "{#each ".len();
            }
            (_, Some(c)) => {
                depth -= 1;
                if depth == 0 {
                    return Some((c, c + "{/each}".len()));
                }
                pos = c + "{/each}".len();
            }
        }
    }
    None
}

fn expand_one_each(
    header: &str,
    body: &str,
    env: &DilEnv,
    depth: usize,
    remaining_iterations: &mut usize,
) -> String {
    let Some((expr_str, binding_str)) = header.rsplit_once(" as ") else {
        return format!("{{#each {header}}}{body}{{/each}}");
    };
    let expr_str = expr_str.trim();
    let items: Vec<Value> = if let Some(bound) = env.arrays.get(expr_str) {
        bound.clone()
    } else if let Ok(Value::Array(parsed)) = parse_js_like_json(expr_str) {
        parsed
    } else {
        return format!("{{#each {header}}}{body}{{/each}}");
    };
    let mut binding_parts = binding_str.split(',').map(str::trim);
    let item_var = binding_parts.next().unwrap_or("");
    let index_var = binding_parts.next().filter(|s| !s.is_empty());
    if item_var.is_empty() {
        return format!("{{#each {header}}}{body}{{/each}}");
    }

    let mut out = String::new();
    for (idx, item) in items.into_iter().take(MAX_EACH_ITEMS).enumerate() {
        if *remaining_iterations == 0 {
            break;
        }
        *remaining_iterations -= 1;
        let mut local = HashMap::new();
        for (k, v) in &env.scalars {
            local.insert(k.clone(), v.clone());
        }
        local.insert(item_var.to_owned(), item);
        if let Some(ivar) = index_var {
            local.insert(ivar.to_owned(), json!(idx));
        }
        let nested_env = DilEnv {
            arrays: env.arrays.clone(),
            scalars: local.clone(),
        };
        let step_body = expand_each_blocks(body, &nested_env, depth + 1, remaining_iterations);
        let rendered = substitute_template_expressions(&step_body, &local, &env.arrays);
        if out.len().saturating_add(rendered.len()) > MAX_EXPANDED_BYTES {
            break;
        }
        out.push_str(&rendered);
    }
    out
}

fn substitute_scalar_expressions(input: &str, env: &DilEnv) -> String {
    substitute_template_expressions(input, &env.scalars, &env.arrays)
}

/// Replace `{expr}` template interpolations (including JSX attributes `attr={expr}`
/// and template strings `` {`M${x+51} 175`} ``) when evaluable against `vars`.
fn substitute_template_expressions(
    input: &str,
    vars: &HashMap<String, Value>,
    arrays: &HashMap<String, Vec<Value>>,
) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let bytes = input.as_bytes();
    while cursor < bytes.len() {
        let Some(rel) = input[cursor..].find('{') else {
            out.push_str(&input[cursor..]);
            break;
        };
        let open = cursor + rel;
        out.push_str(&input[cursor..open]);
        // Skip double braces `{{...}}` (e.g., `<Chart content={{...}}/>` or `border={{...}}`).
        if bytes.get(open + 1) == Some(&b'{') {
            if let Some(close) = find_matching_brace(input, open) {
                out.push_str(&input[open..=close]);
                cursor = close + 1;
                continue;
            }
        }
        let Some(close) = find_matching_brace(input, open) else {
            out.push('{');
            cursor = open + 1;
            continue;
        };
        let expr = input[open + 1..close].trim();
        let is_attr = out.ends_with('=');
        if let Some(evaluated) = eval_dil_expr(expr, vars, arrays) {
            if is_attr {
                out.push('"');
                out.push_str(&escape_xml_attr(&evaluated));
                out.push('"');
            } else {
                out.push_str(&evaluated);
            }
        } else {
            out.push_str(&input[open..=close]);
        }
        cursor = close + 1;
    }
    out
}

fn eval_dil_expr(
    expr: &str,
    vars: &HashMap<String, Value>,
    arrays: &HashMap<String, Vec<Value>>,
) -> Option<String> {
    let expr = expr.trim();
    if expr.is_empty() || expr.starts_with('#') || expr.starts_with('/') || expr.starts_with('@') {
        return None;
    }
    // Template literal: `` `M${x+51} 175 V191` ``
    if expr.starts_with('`') && expr.ends_with('`') && expr.len() >= 2 {
        let inner = &expr[1..expr.len() - 1];
        let mut out = String::new();
        let mut cursor = 0usize;
        while let Some(rel) = inner[cursor..].find("${") {
            let start = cursor + rel;
            out.push_str(&inner[cursor..start]);
            let close = find_matching_brace(inner, start + 1)?;
            let sub = &inner[start + 2..close];
            let value = eval_dil_expr(sub, vars, arrays)?;
            out.push_str(&value);
            cursor = close + 1;
        }
        out.push_str(&inner[cursor..]);
        return Some(out);
    }
    // Simple `arr.find(x=>x.field===var).out_field` used in interactive DIL widgets
    if let Some(value) = eval_find_expr(expr, vars, arrays) {
        return Some(value);
    }
    // Simple `.toLowerCase()` / `.toUpperCase()` suffix
    if let Some(base) = expr.strip_suffix(".toLowerCase()") {
        return eval_dil_expr(base, vars, arrays).map(|s| s.to_lowercase());
    }
    if let Some(base) = expr.strip_suffix(".toUpperCase()") {
        return eval_dil_expr(base, vars, arrays).map(|s| s.to_uppercase());
    }
    // Direct variable / property / index access (`x`, `n.name`, `item[0]`)
    if let Some(value) = resolve_var_path(expr, vars) {
        return Some(value_to_display(&value));
    }
    // Simple arithmetic expression involving numbers and bound numeric variables
    if expr.bytes().any(|b| matches!(b, b'+' | b'-' | b'*' | b'/')) {
        let mut parser = ArithParser {
            input: expr.as_bytes(),
            pos: 0,
            depth: 0,
            vars,
        };
        if let Some(num) = parser.parse_expr() {
            parser.skip_ws();
            if parser.pos == parser.input.len() {
                return Some(format_number(num));
            }
        }
    }
    None
}

fn eval_find_expr(
    expr: &str,
    vars: &HashMap<String, Value>,
    arrays: &HashMap<String, Vec<Value>>,
) -> Option<String> {
    let find_pos = expr.find(".find(")?;
    let arr_name = expr[..find_pos].trim();
    let items = arrays.get(arr_name)?;
    let rest = &expr[find_pos + ".find(".len()..];
    let close_paren = rest.find(')')?;
    let predicate = rest[..close_paren].trim();
    let tail = rest[close_paren + 1..].trim();
    let out_field = tail.strip_prefix('.')?.trim();
    let (param, body) = predicate.split_once("=>")?;
    let param = param.trim().trim_matches(|c| c == '(' || c == ')').trim();
    let (lhs, rhs) = body.split_once("===")?;
    let key_field = lhs.trim().strip_prefix(param)?.strip_prefix('.')?.trim();
    let rhs_val = resolve_var_path(rhs.trim(), vars)
        .map(|v| value_to_display(&v))
        .unwrap_or_else(|| rhs.trim().trim_matches('"').trim_matches('\'').to_owned());
    for item in items {
        if item.get(key_field).map(value_to_display).as_deref() == Some(rhs_val.as_str()) {
            return item.get(out_field).map(value_to_display);
        }
    }
    None
}

fn resolve_var_path(expr: &str, vars: &HashMap<String, Value>) -> Option<Value> {
    let expr = expr.trim();
    if let Some(v) = vars.get(expr) {
        return Some(v.clone());
    }
    // `var[index]`
    if let Some(open) = expr.find('[') {
        if expr.ends_with(']') {
            let base = expr[..open].trim();
            let idx_str = expr[open + 1..expr.len() - 1].trim();
            let idx: usize = idx_str.parse().ok()?;
            return vars.get(base)?.as_array()?.get(idx).cloned();
        }
    }
    // `var.prop`
    if let Some((base, prop)) = expr.split_once('.') {
        if prop.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return vars.get(base.trim())?.get(prop).cloned();
        }
    }
    None
}

fn value_to_display(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                format_number(f)
            } else {
                n.to_string()
            }
        }
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn format_number(num: f64) -> String {
    if num.is_finite() && num.fract() == 0.0 && num.abs() < 1e15 {
        format!("{}", num as i64)
    } else {
        format!("{num}")
    }
}

struct ArithParser<'a> {
    input: &'a [u8],
    pos: usize,
    depth: usize,
    vars: &'a HashMap<String, Value>,
}

impl ArithParser<'_> {
    fn skip_ws(&mut self) {
        while self.pos < self.input.len() && self.input[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn parse_expr(&mut self) -> Option<f64> {
        let mut left = self.parse_term()?;
        loop {
            self.skip_ws();
            match self.input.get(self.pos) {
                Some(b'+') => {
                    self.pos += 1;
                    left += self.parse_term()?;
                }
                Some(b'-') => {
                    self.pos += 1;
                    left -= self.parse_term()?;
                }
                _ => return Some(left),
            }
        }
    }

    fn parse_term(&mut self) -> Option<f64> {
        let mut left = self.parse_factor()?;
        loop {
            self.skip_ws();
            match self.input.get(self.pos) {
                Some(b'*') => {
                    self.pos += 1;
                    left *= self.parse_factor()?;
                }
                Some(b'/') => {
                    self.pos += 1;
                    let right = self.parse_factor()?;
                    if right == 0.0 {
                        return None;
                    }
                    left /= right;
                }
                _ => return Some(left),
            }
        }
    }

    fn parse_factor(&mut self) -> Option<f64> {
        if self.depth >= MAX_ARITH_DEPTH {
            return None;
        }
        self.depth += 1;
        let result = self.parse_factor_inner();
        self.depth -= 1;
        result
    }

    fn parse_factor_inner(&mut self) -> Option<f64> {
        self.skip_ws();
        match self.input.get(self.pos)? {
            b'(' => {
                self.pos += 1;
                let value = self.parse_expr()?;
                self.skip_ws();
                if self.input.get(self.pos) != Some(&b')') {
                    return None;
                }
                self.pos += 1;
                Some(value)
            }
            b'-' => {
                self.pos += 1;
                Some(-self.parse_factor()?)
            }
            b'0'..=b'9' | b'.' => {
                let start = self.pos;
                while self.pos < self.input.len()
                    && (self.input[self.pos].is_ascii_digit() || self.input[self.pos] == b'.')
                {
                    self.pos += 1;
                }
                std::str::from_utf8(&self.input[start..self.pos])
                    .ok()?
                    .parse::<f64>()
                    .ok()
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = self.pos;
                while self.pos < self.input.len()
                    && (self.input[self.pos].is_ascii_alphanumeric()
                        || matches!(self.input[self.pos], b'_' | b'.'))
                {
                    self.pos += 1;
                }
                let ident = std::str::from_utf8(&self.input[start..self.pos]).ok()?;
                resolve_var_path(ident, self.vars)?.as_f64()
            }
            _ => None,
        }
    }
}

fn escape_xml_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn extract_svg_blocks(
    input: &str,
    node_pointer: &str,
    svg_index: &mut usize,
    protected_blocks: &mut Vec<String>,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
    used_encoded_widget: &mut bool,
) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find("<svg") {
        let start = cursor + rel;
        let after_tag = input.as_bytes().get(start + 4).copied();
        if !matches!(after_tag, Some(b' ' | b'\t' | b'\n' | b'\r' | b'>')) {
            out.push_str(&input[cursor..start + 4]);
            cursor = start + 4;
            continue;
        }
        let Some(end_rel) = input[start..].find("</svg>") else {
            out.push_str(&input[cursor..]);
            return out;
        };
        let end = start + end_rel + "</svg>".len();
        out.push_str(&input[cursor..start]);

        let raw_svg = &input[start..end];
        let normalized_svg = normalize_svg_markup(raw_svg);
        let label = nearby_svg_label(&input[..start], &input[end..]);
        let idx = *svg_index;
        *svg_index += 1;
        *used_encoded_widget = true;

        let source_field = format!("message.content.parts[0]#svg[{idx}]");
        let pointer = format!("{node_pointer}#svg[{idx}]");
        let mut artifact = base_artifact("svg", "openai-dil", &pointer, idx);
        artifact.identity = Some(format!("svg-{}", idx + 1));
        artifact.action = label;
        artifact.bytes = Some(normalized_svg.len() as u64);
        artifact.body = Some(content::bounded_text(
            &normalized_svg,
            MAX_ARTIFACT_BODY_CHARS,
        ));
        artifact.body_availability = Some(ContentAvailability::RetainedBody);

        if parts.len() < MAX_EXTRACTED_PARTS {
            parts.push(ContentPart::StructuredArtifact {
                descriptor: content::bounded_shape(&json!({
                    "kind": "svg",
                    "identity": artifact.identity,
                    "label": artifact.action,
                    "bytes": normalized_svg.len(),
                })),
                source_field,
                native_kind: "openai-dil-svg".to_owned(),
                reference: Some(artifact.clone()),
                record_ref: None,
            });
        }
        if artifacts.len() < MAX_ARTIFACT_REFERENCES {
            artifacts.push(artifact);
        }

        let block_id = protected_blocks.len();
        protected_blocks.push(format!("\n```svg\n{normalized_svg}\n```\n"));
        out.push_str(&format!("\u{E000}TAPES_BLOCK_{block_id}\u{E001}"));
        cursor = end;
    }
    out.push_str(&input[cursor..]);
    out
}

fn nearby_svg_label(before: &str, after: &str) -> Option<String> {
    // Prefer an immediate `<caption>...</caption>` following `</svg>` inside the same box.
    let trimmed_after = after.trim_start();
    if let Some(rest) = trimmed_after.strip_prefix("<caption>") {
        if let Some(end) = rest.find("</caption>") {
            let text = strip_inline_dil_tags(&rest[..end]).trim().to_owned();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    // Otherwise check the immediately preceding `<text ...>...</text>` line in the same box.
    let trimmed_before = before.trim_end();
    if let Some(last_line) = trimmed_before.lines().last().map(str::trim) {
        if last_line.starts_with("<text") && last_line.ends_with("</text>") {
            if let Some(gt) = last_line.find('>') {
                let inner = last_line[gt + 1..last_line.len() - "</text>".len()].trim();
                if !inner.is_empty() {
                    return Some(inner.to_owned());
                }
            }
        }
    }
    None
}

pub(super) fn normalize_svg_markup(raw: &str) -> String {
    let mut svg = dedent_block(raw);

    // Replace JSX camelCase SVG attributes with standard kebab-case SVG attributes.
    const ATTR_MAP: [(&str, &str); 21] = [
        ("fillOpacity=", "fill-opacity="),
        ("fillRule=", "fill-rule="),
        ("strokeWidth=", "stroke-width="),
        ("strokeOpacity=", "stroke-opacity="),
        ("strokeDasharray=", "stroke-dasharray="),
        ("strokeDashoffset=", "stroke-dashoffset="),
        ("strokeLinecap=", "stroke-linecap="),
        ("strokeLinejoin=", "stroke-linejoin="),
        ("strokeMiterlimit=", "stroke-miterlimit="),
        ("fontSize=", "font-size="),
        ("fontWeight=", "font-weight="),
        ("fontFamily=", "font-family="),
        ("fontStyle=", "font-style="),
        ("textAnchor=", "text-anchor="),
        ("dominantBaseline=", "dominant-baseline="),
        ("letterSpacing=", "letter-spacing="),
        ("clipPath=", "clip-path="),
        ("clipRule=", "clip-rule="),
        ("markerEnd=", "marker-end="),
        ("markerStart=", "marker-start="),
        ("stopColor=", "stop-color="),
    ];
    for (jsx, xml) in ATTR_MAP {
        svg = svg.replace(jsx, xml);
    }
    svg = svg.replace("stopOpacity=", "stop-opacity=");
    svg = svg.replace("className=", "class=");

    // Normalize remaining numeric JSX attribute values like `stroke-width={1.8}` -> `stroke-width="1.8"`.
    svg = normalize_jsx_numeric_attrs(&svg);

    // Ensure `xmlns="http://www.w3.org/2000/svg"` is present on the root `<svg ...>`.
    if let Some(gt) = svg.find('>') {
        let open_tag = &svg[..gt];
        if !open_tag.contains("xmlns=") {
            svg.insert_str(gt, " xmlns=\"http://www.w3.org/2000/svg\"");
        }
    }

    svg
}

fn normalize_jsx_numeric_attrs(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find("={") {
        let eq = cursor + rel;
        out.push_str(&input[cursor..eq + 1]);
        let open = eq + 1;
        if let Some(close) = find_matching_brace(input, open) {
            let inner = input[open + 1..close].trim();
            let stripped = inner
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| inner.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                .unwrap_or(inner);
            out.push('"');
            out.push_str(&escape_xml_attr(stripped));
            out.push('"');
            cursor = close + 1;
        } else {
            out.push('{');
            cursor = open + 1;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn dedent_block(input: &str) -> String {
    let lines: Vec<&str> = input.lines().collect();
    let min_indent = lines
        .iter()
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            line.bytes()
                .take_while(|&b| b == b' ' || b == b'\t')
                .count()
        })
        .min()
        .unwrap_or(0);
    // Keep indentation relative to `<svg>`'s own closing line indent if smaller.
    let closing_indent = lines
        .last()
        .map(|line| {
            line.bytes()
                .take_while(|&b| b == b' ' || b == b'\t')
                .count()
        })
        .unwrap_or(0);
    let strip = min_indent.min(closing_indent);
    lines
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            if i == 0 {
                line.trim_start()
            } else {
                let removable = line
                    .bytes()
                    .take(strip)
                    .take_while(|&b| b == b' ' || b == b'\t')
                    .count();
                &line[removable..]
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

#[allow(clippy::too_many_arguments)]
fn extract_chart_tags(
    input: &str,
    node_pointer: &str,
    chart_index: &mut usize,
    protected_blocks: &mut Vec<String>,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
    seen_chart_keys: &mut HashSet<String>,
    used_encoded_widget: &mut bool,
) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find("<Chart") {
        let start = cursor + rel;
        let next = input.as_bytes().get(start + 6).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\n' | b'\r' | b'/' | b'>')) {
            out.push_str(&input[cursor..start + 6]);
            cursor = start + 6;
            continue;
        }
        let Some(tag_end) = find_jsx_tag_end(input, start) else {
            out.push_str(&input[cursor..]);
            return out;
        };
        out.push_str(&input[cursor..start]);
        let tag = &input[start..=tag_end];
        let mut rendered = String::new();
        if let Some(content_pos) = tag.find("content={") {
            let outer_open = content_pos + "content=".len();
            if let Some(outer_close) = find_matching_brace(tag, outer_open) {
                let payload = tag[outer_open + 1..outer_close].trim();
                if let Ok(chart) = parse_js_like_json(payload) {
                    *used_encoded_widget = true;
                    let key = serde_json::to_string(&chart).unwrap_or_default();
                    let idx = *chart_index;
                    *chart_index += 1;
                    if seen_chart_keys.insert(key.clone()) {
                        push_chart_artifact(
                            &chart,
                            &format!("message.content.parts[0]#chart[{idx}]"),
                            &format!("{node_pointer}#chart[{idx}]"),
                            idx,
                            parts,
                            artifacts,
                        );
                    }
                    rendered = format_chart_markdown(&chart);
                }
            }
        }
        if !rendered.is_empty() {
            let block_id = protected_blocks.len();
            protected_blocks.push(format!("\n{rendered}\n"));
            out.push_str(&format!("\u{E000}TAPES_BLOCK_{block_id}\u{E001}"));
        }
        cursor = tag_end + 1;
    }
    out.push_str(&input[cursor..]);
    out
}

fn extract_writing_block_tags(
    input: &str,
    node_pointer: &str,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
    seen_writing_bodies: &mut HashSet<String>,
    used_encoded_widget: &mut bool,
) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut wb_idx = 0usize;
    while let Some(rel) = input[cursor..].find("<WritingBlock") {
        let start = cursor + rel;
        let Some(open_end) = find_jsx_tag_end(input, start) else {
            out.push_str(&input[cursor..]);
            return out;
        };
        let open_tag = &input[start..=open_end];
        let Some(close_rel) = input[open_end + 1..].find("</WritingBlock>") else {
            out.push_str(&input[cursor..]);
            return out;
        };
        let body_start = open_end + 1;
        let body_end = body_start + close_rel;
        let close_end = body_end + "</WritingBlock>".len();

        out.push_str(&input[cursor..start]);
        let body = input[body_start..body_end].trim();
        let id = extract_attr(open_tag, "id");
        let subject = extract_attr(open_tag, "subject");
        let variant = extract_attr(open_tag, "variant");
        *used_encoded_widget = true;

        if !body.is_empty() && seen_writing_bodies.insert(body.to_owned()) {
            push_writing_block_artifact(
                body,
                id,
                subject.clone().or(variant),
                &format!("message.content.parts[0]#writing_block[{wb_idx}]"),
                &format!("{node_pointer}#writing_block[{wb_idx}]"),
                wb_idx,
                parts,
                artifacts,
            );
            wb_idx += 1;
        }
        if let Some(subject) = subject.filter(|s| !s.is_empty()) {
            out.push_str(&format!("**{subject}**\n\n"));
        }
        out.push_str(body);
        cursor = close_end;
    }
    out.push_str(&input[cursor..]);
    out
}

fn project_writing_directives(
    input: &str,
    node_pointer: &str,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
    seen_writing_bodies: &mut HashSet<String>,
    used_encoded_widget: &mut bool,
) -> String {
    let mut out = String::with_capacity(input.len());
    let mut lines = input.lines().peekable();
    let mut wb_idx = 0usize;
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(":::writing{") {
            if let Some(close) = rest.find('}') {
                let attrs = &rest[..close];
                let subject = extract_attr(attrs, "subject");
                let mut body_lines = Vec::new();
                let mut closed = false;
                for inner in lines.by_ref() {
                    if inner.trim() == ":::" {
                        closed = true;
                        break;
                    }
                    body_lines.push(inner);
                }
                if closed {
                    *used_encoded_widget = true;
                    let body = body_lines.join("\n").trim().to_owned();
                    if !body.is_empty() && seen_writing_bodies.insert(body.clone()) {
                        push_writing_block_artifact(
                            &body,
                            extract_attr(attrs, "id"),
                            subject.clone(),
                            &format!("message.content.parts[0]#writing_directive[{wb_idx}]"),
                            &format!("{node_pointer}#writing_directive[{wb_idx}]"),
                            wb_idx,
                            parts,
                            artifacts,
                        );
                        wb_idx += 1;
                    }
                    if let Some(subject) = subject.filter(|s| !s.is_empty()) {
                        out.push_str(&format!("**{subject}**\n\n"));
                    }
                    out.push_str(&body);
                    out.push('\n');
                    continue;
                }
                // Unclosed directive: keep original text faithfully.
                out.push_str(line);
                out.push('\n');
                for inner in body_lines {
                    out.push_str(inner);
                    out.push('\n');
                }
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    if !input.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }
    out
}

fn extract_async_image_tags(
    input: &str,
    node_pointer: &str,
    async_images: &[ResolvedAsyncImage],
    async_image_index: &mut usize,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
    used_encoded_widget: &mut bool,
) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find("<AsyncImage") {
        let start = cursor + rel;
        let Some(tag_end) = find_jsx_tag_end(input, start) else {
            out.push_str(&input[cursor..]);
            return out;
        };
        out.push_str(&input[cursor..start]);
        let tag = &input[start..=tag_end];
        let query = extract_attr(tag, "query");
        let idx = *async_image_index;
        *async_image_index += 1;
        *used_encoded_widget = true;

        let resolved = async_images.get(idx);
        let uri = resolved.and_then(|r| r.content_url.clone().or_else(|| r.page_url.clone()));
        let source_field = format!("message.content.parts[0]#async_image[{idx}]");
        let pointer = format!("{node_pointer}#async_image[{idx}]");
        let mut artifact = base_artifact("image", "openai-dil-async-image", &pointer, idx);
        artifact.action = query.clone();
        artifact.uri = uri.clone();
        artifact.body_availability = Some(if uri.is_some() {
            ContentAvailability::ReferenceOnly
        } else {
            ContentAvailability::Unknown
        });

        if parts.len() < MAX_EXTRACTED_PARTS {
            if uri.is_some() {
                parts.push(ContentPart::MediaReference {
                    reference: artifact.clone(),
                    source_field,
                    native_kind: "openai-async-image".to_owned(),
                    record_ref: None,
                });
            } else {
                parts.push(ContentPart::StructuredArtifact {
                    descriptor: content::bounded_shape(&json!({
                        "kind": "async_image",
                        "query": query,
                    })),
                    source_field,
                    native_kind: "openai-async-image".to_owned(),
                    reference: Some(artifact.clone()),
                    record_ref: None,
                });
            }
        }
        if artifacts.len() < MAX_ARTIFACT_REFERENCES {
            artifacts.push(artifact);
        }

        let label = query.as_deref().unwrap_or("Image");
        if let Some(url) = uri {
            out.push_str(&format!("![{label}](<{url}>)"));
        } else if let Some(q) = query {
            out.push_str(&format!("[Image: {q}]"));
        }
        cursor = tag_end + 1;
    }
    out.push_str(&input[cursor..]);
    out
}

fn project_dil_layout(input: &str, link_map: &HashMap<String, ResolvedLink>) -> String {
    let mut text = input.to_owned();

    // 1. Resolve `<Cite .../>` tags.
    text = replace_cite_tags(&text, link_map);

    // 2. Resolve `<Link url="...">label</Link>` tags.
    text = replace_link_tags(&text);

    // 3. Strip interactive buttons (`<button ...>...</button>`) and `<MemoryCite .../>`,
    //    `<icon .../>`, `<spacer .../>`.
    text = strip_paired_tag(&text, "button");
    text = strip_self_closing_tag(&text, "MemoryCite");
    text = strip_self_closing_tag(&text, "icon");
    text = strip_self_closing_tag(&text, "spacer");

    // 4. Convert `<divider .../>` to horizontal rule.
    text = replace_self_closing_tag(&text, "divider", "\n\n---\n\n");

    // 5. Convert DIL `<table>...</table>` (using `<table-row>` and `<table-cell>`) to Markdown tables.
    if text.contains("<table-row") {
        text = convert_dil_tables(&text);
    }

    // 6. Convert `<title size="...">...</title>` to Markdown headings.
    text = convert_title_tags(&text);

    // 7. Convert `<caption>...</caption>` to italicized lines and `<radio>` to list items.
    text = convert_caption_tags(&text);
    text = convert_radio_tags(&text);

    // 8. Unwrap structural DIL layout containers while preserving inner Markdown.
    for tag in [
        "box",
        "row",
        "grid",
        "grid-item",
        "card",
        "text",
        "badge",
        "radio-group",
    ] {
        text = unwrap_tag_pair(&text, tag);
    }

    // 9. Clean leading indentation introduced by nested `<box>` / `<row>` containers.
    dedent_layout_lines(&text)
}

fn replace_cite_tags(input: &str, link_map: &HashMap<String, ResolvedLink>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut steps = 0usize;
    while let Some(rel) = input[cursor..].find("<Cite") {
        steps += 1;
        if steps > MAX_TAG_ITERATIONS {
            out.push_str(&input[cursor..]);
            return out;
        }
        let start = cursor + rel;
        let next = input.as_bytes().get(start + 5).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\n' | b'/' | b'>')) {
            out.push_str(&input[cursor..start + 5]);
            cursor = start + 5;
            continue;
        }
        let Some(tag_end) = find_jsx_tag_end(input, start) else {
            out.push_str(&input[cursor..]);
            return out;
        };
        out.push_str(&input[cursor..start]);
        let tag = &input[start..=tag_end];
        let mut refs = Vec::new();
        if let Some(single) = extract_attr(tag, "ref") {
            refs.push(single);
        }
        if let Some(refs_pos) = tag.find("refs={") {
            let open = refs_pos + "refs=".len();
            if let Some(close) = find_matching_brace(tag, open) {
                let inner = tag[open + 1..close].trim();
                if let Ok(Value::Array(items)) = parse_js_like_json(inner) {
                    for item in items {
                        if let Some(s) = item.as_str() {
                            refs.push(s.to_owned());
                        }
                    }
                }
            }
        }
        let mut seen_urls = HashSet::new();
        let mut rendered = Vec::new();
        for ref_id in refs {
            if let Some(resolved) = link_map.get(&ref_id) {
                if seen_urls.insert(resolved.url.clone()) {
                    rendered.push(format_md_link(&resolved.label, &resolved.url));
                }
            }
        }
        if !rendered.is_empty() {
            out.push('(');
            out.push_str(&rendered.join(", "));
            out.push(')');
        }
        cursor = tag_end + 1;
    }
    out.push_str(&input[cursor..]);
    out
}

fn replace_link_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut steps = 0usize;
    while let Some(rel) = input[cursor..].find("<Link") {
        steps += 1;
        if steps > MAX_TAG_ITERATIONS {
            out.push_str(&input[cursor..]);
            return out;
        }
        let start = cursor + rel;
        let next = input.as_bytes().get(start + 5).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\n' | b'>')) {
            out.push_str(&input[cursor..start + 5]);
            cursor = start + 5;
            continue;
        }
        let Some(open_end) = find_jsx_tag_end(input, start) else {
            out.push_str(&input[cursor..]);
            return out;
        };
        let Some(close_rel) = input[open_end + 1..].find("</Link>") else {
            out.push_str(&input[cursor..]);
            return out;
        };
        out.push_str(&input[cursor..start]);
        let open_tag = &input[start..=open_end];
        let body_start = open_end + 1;
        let body_end = body_start + close_rel;
        let label = input[body_start..body_end].trim();
        if let Some(url) = extract_attr(open_tag, "url").filter(|u| !u.is_empty()) {
            let label = if label.is_empty() { &url } else { label };
            out.push_str(&format_md_link(label, &url));
        } else {
            out.push_str(label);
        }
        cursor = body_end + "</Link>".len();
    }
    out.push_str(&input[cursor..]);
    out
}

fn convert_dil_tables(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find("<table") {
        let start = cursor + rel;
        let next = input.as_bytes().get(start + 6).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\n' | b'>')) {
            out.push_str(&input[cursor..start + 6]);
            cursor = start + 6;
            continue;
        }
        let Some(open_end) = find_jsx_tag_end(input, start) else {
            out.push_str(&input[cursor..]);
            return out;
        };
        let Some(close_rel) = input[open_end + 1..].find("</table>") else {
            out.push_str(&input[cursor..]);
            return out;
        };
        out.push_str(&input[cursor..start]);
        let inner = &input[open_end + 1..open_end + 1 + close_rel];
        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut rcur = 0usize;
        while let Some(rrel) = inner[rcur..].find("<table-row") {
            let rstart = rcur + rrel;
            let Some(ropen) = find_jsx_tag_end(inner, rstart) else {
                break;
            };
            let Some(rclose) = inner[ropen + 1..].find("</table-row>") else {
                break;
            };
            let row_inner = &inner[ropen + 1..ropen + 1 + rclose];
            let mut cells = Vec::new();
            let mut ccur = 0usize;
            while let Some(crel) = row_inner[ccur..].find("<table-cell") {
                let cstart = ccur + crel;
                let Some(copen) = find_jsx_tag_end(row_inner, cstart) else {
                    break;
                };
                let Some(cclose) = row_inner[copen + 1..].find("</table-cell>") else {
                    break;
                };
                let cell_raw = &row_inner[copen + 1..copen + 1 + cclose];
                let cell = strip_inline_dil_tags(cell_raw)
                    .trim()
                    .replace('|', "\\|")
                    .replace('\n', " ");
                cells.push(cell);
                ccur = copen + 1 + cclose + "</table-cell>".len();
            }
            if !cells.is_empty() {
                rows.push(cells);
            }
            rcur = ropen + 1 + rclose + "</table-row>".len();
        }
        if !rows.is_empty() {
            let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
            out.push('\n');
            for (ri, row) in rows.iter().enumerate() {
                out.push('|');
                for ci in 0..cols {
                    let cell = row.get(ci).map(String::as_str).unwrap_or("");
                    out.push(' ');
                    out.push_str(cell);
                    out.push_str(" |");
                }
                out.push('\n');
                if ri == 0 {
                    out.push('|');
                    for _ in 0..cols {
                        out.push_str(" --- |");
                    }
                    out.push('\n');
                }
            }
            out.push('\n');
        }
        cursor = open_end + 1 + close_rel + "</table>".len();
    }
    out.push_str(&input[cursor..]);
    out
}

fn convert_title_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find("<title") {
        let start = cursor + rel;
        let next = input.as_bytes().get(start + 6).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\n' | b'>')) {
            out.push_str(&input[cursor..start + 6]);
            cursor = start + 6;
            continue;
        }
        let Some(open_end) = find_jsx_tag_end(input, start) else {
            out.push_str(&input[cursor..]);
            return out;
        };
        let Some(close_rel) = input[open_end + 1..].find("</title>") else {
            out.push_str(&input[cursor..]);
            return out;
        };
        out.push_str(&input[cursor..start]);
        let open_tag = &input[start..=open_end];
        let inner = input[open_end + 1..open_end + 1 + close_rel].trim();
        let prefix = match extract_attr(open_tag, "size").as_deref() {
            Some("xl") => "# ",
            Some("lg") => "## ",
            Some("md") => "### ",
            _ => "#### ",
        };
        if !inner.is_empty() {
            out.push('\n');
            out.push_str(prefix);
            out.push_str(inner);
            out.push('\n');
        }
        cursor = open_end + 1 + close_rel + "</title>".len();
    }
    out.push_str(&input[cursor..]);
    out
}

fn convert_caption_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find("<caption") {
        let start = cursor + rel;
        let next = input.as_bytes().get(start + 8).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\n' | b'>')) {
            out.push_str(&input[cursor..start + 8]);
            cursor = start + 8;
            continue;
        }
        let Some(open_end) = find_jsx_tag_end(input, start) else {
            out.push_str(&input[cursor..]);
            return out;
        };
        let Some(close_rel) = input[open_end + 1..].find("</caption>") else {
            out.push_str(&input[cursor..]);
            return out;
        };
        out.push_str(&input[cursor..start]);
        let inner = input[open_end + 1..open_end + 1 + close_rel].trim();
        if !inner.is_empty() {
            out.push('*');
            out.push_str(inner);
            out.push('*');
        }
        cursor = open_end + 1 + close_rel + "</caption>".len();
    }
    out.push_str(&input[cursor..]);
    out
}

fn convert_radio_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find("<radio") {
        let start = cursor + rel;
        let next = input.as_bytes().get(start + 6).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\n' | b'>')) {
            out.push_str(&input[cursor..start + 6]);
            cursor = start + 6;
            continue;
        }
        let Some(open_end) = find_jsx_tag_end(input, start) else {
            out.push_str(&input[cursor..]);
            return out;
        };
        let Some(close_rel) = input[open_end + 1..].find("</radio>") else {
            out.push_str(&input[cursor..]);
            return out;
        };
        out.push_str(&input[cursor..start]);
        let inner = input[open_end + 1..open_end + 1 + close_rel].trim();
        if !inner.is_empty() {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str("- ");
            out.push_str(inner);
            out.push('\n');
        }
        cursor = open_end + 1 + close_rel + "</radio>".len();
    }
    out.push_str(&input[cursor..]);
    out
}

fn strip_paired_tag(input: &str, tag_name: &str) -> String {
    let needle = format!("<{tag_name}");
    let close_needle = format!("</{tag_name}>");
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut steps = 0usize;
    while let Some(rel) = input[cursor..].find(&needle) {
        steps += 1;
        if steps > MAX_TAG_ITERATIONS {
            out.push_str(&input[cursor..]);
            return out;
        }
        let start = cursor + rel;
        let next = input.as_bytes().get(start + needle.len()).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\n' | b'/' | b'>')) {
            out.push_str(&input[cursor..start + needle.len()]);
            cursor = start + needle.len();
            continue;
        }
        let Some(open_end) = find_jsx_tag_end(input, start) else {
            out.push_str(&input[cursor..]);
            return out;
        };
        out.push_str(&input[cursor..start]);
        if input[start..=open_end].ends_with("/>") {
            cursor = open_end + 1;
            continue;
        }
        if let Some(close_rel) = input[open_end + 1..].find(&close_needle) {
            cursor = open_end + 1 + close_rel + close_needle.len();
        } else {
            cursor = open_end + 1;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn strip_self_closing_tag(input: &str, tag_name: &str) -> String {
    replace_self_closing_tag(input, tag_name, "")
}

fn replace_self_closing_tag(input: &str, tag_name: &str, replacement: &str) -> String {
    let needle = format!("<{tag_name}");
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut steps = 0usize;
    while let Some(rel) = input[cursor..].find(&needle) {
        steps += 1;
        if steps > MAX_TAG_ITERATIONS {
            out.push_str(&input[cursor..]);
            return out;
        }
        let start = cursor + rel;
        let next = input.as_bytes().get(start + needle.len()).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\n' | b'/' | b'>')) {
            out.push_str(&input[cursor..start + needle.len()]);
            cursor = start + needle.len();
            continue;
        }
        let Some(tag_end) = find_jsx_tag_end(input, start) else {
            out.push_str(&input[cursor..]);
            return out;
        };
        out.push_str(&input[cursor..start]);
        out.push_str(replacement);
        cursor = tag_end + 1;
    }
    out.push_str(&input[cursor..]);
    out
}

fn unwrap_tag_pair(input: &str, tag_name: &str) -> String {
    let open_needle = format!("<{tag_name}");
    let close_needle = format!("</{tag_name}>");
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut steps = 0usize;
    while let Some(rel) = input[cursor..].find(&open_needle) {
        steps += 1;
        if steps > MAX_TAG_ITERATIONS {
            out.push_str(&input[cursor..]);
            return out;
        }
        let start = cursor + rel;
        let next = input.as_bytes().get(start + open_needle.len()).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\n' | b'/' | b'>')) {
            out.push_str(&input[cursor..start + open_needle.len()]);
            cursor = start + open_needle.len();
            continue;
        }
        let Some(tag_end) = find_jsx_tag_end(input, start) else {
            out.push_str(&input[cursor..]);
            return out;
        };
        out.push_str(&input[cursor..start]);
        cursor = tag_end + 1;
    }
    out.push_str(&input[cursor..]);
    out.replace(&close_needle, "")
}

fn strip_inline_dil_tags(input: &str) -> String {
    let mut out = input.to_owned();
    for tag in [
        "text", "badge", "box", "row", "icon", "spacer", "Cite", "Link",
    ] {
        out = unwrap_tag_pair(&out, tag);
    }
    out
}

/// Remove uniform container-induced indentation from lines produced by unwrapped
/// `<box>`/`<row>`/`<grid>` tags without disturbing Markdown list item indents.
fn dedent_layout_lines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for line in input.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            out.push('\n');
            continue;
        }
        // Preserve indented list sub-items when indent is <= 4 spaces and starts with a list marker.
        let indent = line.len() - trimmed.len();
        let is_list = trimmed.starts_with("- ")
            || trimmed.starts_with("* ")
            || trimmed.starts_with("+ ")
            || trimmed.bytes().take_while(u8::is_ascii_digit).count() > 0
                && trimmed
                    .trim_start_matches(|c: char| c.is_ascii_digit())
                    .starts_with(". ");
        if is_list && indent <= 4 {
            out.push_str(line);
        } else {
            out.push_str(trimmed);
        }
    }
    out
}

/// Find the closing `>` of a JSX/DIL opening or self-closing tag, respecting
/// quoted attributes and `{...}` brace expressions (including arrow functions `=>`).
fn find_jsx_tag_end(input: &str, start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    if bytes.get(start) != Some(&b'<') {
        return None;
    }
    let mut i = start + 1;
    let mut brace_depth = 0usize;
    let mut in_string: Option<u8> = None;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(quote) = in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == quote {
                in_string = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => in_string = Some(b),
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b'>' if brace_depth == 0 => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=");
    let mut search = 0usize;
    while let Some(rel) = tag[search..].find(&needle) {
        let pos = search + rel;
        let boundary = pos == 0
            || tag.as_bytes()[pos - 1].is_ascii_whitespace()
            || tag.as_bytes()[pos - 1] == b'<';
        if !boundary {
            search = pos + needle.len();
            continue;
        }
        let value_start = pos + needle.len();
        let rest = &tag[value_start..];
        if let Some(after_quote) = rest.strip_prefix('"') {
            let end = after_quote.find('"')?;
            return Some(after_quote[..end].to_owned());
        }
        if let Some(after_quote) = rest.strip_prefix('\'') {
            let end = after_quote.find('\'')?;
            return Some(after_quote[..end].to_owned());
        }
        if rest.starts_with('{') {
            let close = find_matching_brace(rest, 0)?;
            let inner = rest[1..close].trim();
            return Some(inner.trim_matches('"').trim_matches('\'').to_owned());
        }
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
            .unwrap_or(rest.len());
        return Some(rest[..end].to_owned());
    }
    None
}

fn extract_client_defined_widget(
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

fn extract_dil_ref_widget(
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

fn extract_map_ref(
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

fn extract_image_ref(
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

fn extract_video_ref(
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

fn extract_product_ref(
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

fn extract_file_ref(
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

fn push_chart_artifact(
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
fn push_writing_block_artifact(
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
fn push_widget_artifact(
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

fn base_artifact(kind: &str, origin: &str, pointer: &str, part_index: usize) -> ArtifactReference {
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

fn format_inline_reference(ref_obj: &serde_json::Map<String, Value>, ref_type: &str) -> String {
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

fn format_map_markdown(map: &Value) -> String {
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

fn format_ask_user_input_markdown(widget: &Value) -> String {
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

fn resolve_pua_markers(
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

fn resolve_legacy_footnotes(input: &str, metadata: &Value) -> String {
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

fn collect_message_citations(
    metadata: &Value,
    node_pointer: &str,
) -> Option<(ContentPart, ArtifactReference)> {
    let (mut citations, mut omitted, incomplete, mut descriptor_truncated) =
        super::collect_citations(metadata);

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

fn format_md_link(label: &str, url: &str) -> String {
    let clean_label = label.replace('[', "\\[").replace(']', "\\]");
    let url = url.trim();
    if url.contains([' ', '(', ')']) {
        format!("[{clean_label}](<{url}>)")
    } else {
        format!("[{clean_label}]({url})")
    }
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
