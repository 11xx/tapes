//! Bounded DIL/JSX layout tag projection, SVG normalization, and inline
//! block/chart/image tag extraction.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::content::{
    self, ArtifactReference, ContentAvailability, ContentPart, MAX_ARTIFACT_BODY_CHARS,
    MAX_ARTIFACT_REFERENCES,
};

use super::citations::format_md_link;
use super::template::{escape_xml_attr, find_matching_brace, parse_js_like_json};
use super::widgets::{
    base_artifact, format_chart_markdown, push_chart_artifact, push_writing_block_artifact,
};
use super::{ResolvedAsyncImage, ResolvedLink, MAX_EXTRACTED_PARTS};

const MAX_TAG_ITERATIONS: usize = 8_192;

pub(super) fn extract_svg_blocks(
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

pub(in crate::input) fn normalize_svg_markup(raw: &str) -> String {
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
pub(super) fn extract_chart_tags(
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

pub(super) fn extract_writing_block_tags(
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

pub(super) fn project_writing_directives(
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

pub(super) fn extract_async_image_tags(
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

pub(super) fn project_dil_layout(input: &str, link_map: &HashMap<String, ResolvedLink>) -> String {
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
