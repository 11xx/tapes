//! Associated deep-research report loading, bounded citation extraction, and
//! report-to-conversation attachment.

use std::io::Read;

use anyhow::Result;
use serde_json::Value;

use crate::content::{self, ContentAvailability, ContentCarrier, ContentCoverage, ContentPart};
use crate::model::{ByteSpan, RecordRef};

use super::budget::Budget;
use super::container::{read_member_bytes, LibraryAssociation};
use super::{openai, AssociatedReport, InputOccurrence, InputOptions, MAX_ARTIFACT_BODY_CHARS};

#[allow(clippy::too_many_arguments)]
pub(super) fn read_associated_report<R: Read>(
    reader: &mut R,
    member: &str,
    member_size: u64,
    options: &InputOptions,
    budget: &Budget,
    diagnostics: &mut Vec<String>,
    association: Option<&LibraryAssociation>,
    gaps: &mut Vec<crate::model::ReadGap>,
) -> Result<Option<AssociatedReport>> {
    let Some(bytes) = read_member_bytes(
        reader,
        member,
        member_size,
        options,
        budget,
        diagnostics,
        gaps,
        options.record_bytes,
        true,
    )?
    else {
        return Ok(None);
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => {
            if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{') {
                diagnostics.push(format!("{member}: malformed report JSON: {error}"));
                gaps.push(crate::model::ReadGap {
                    span: ByteSpan {
                        start: 0,
                        end: member_size,
                    },
                    reason: format!("{member}: malformed report JSON"),
                });
            }
            return Ok(None);
        }
    };
    let Some(object) = value.as_object() else {
        return Ok(None);
    };
    let Some(widget_state) = object.get("widget_state").and_then(Value::as_object) else {
        return Ok(None);
    };
    let report_message = widget_state
        .get("report_message")
        .filter(|value| value.is_object());
    let backing = object
        .get("backing_conversation_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| association.and_then(|association| association.backing.clone()));
    let originating = association.and_then(|association| association.originating.clone());
    let origin_message = association.and_then(|association| association.origin_message.clone());
    let identity = object
        .get("widget_session_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| association.and_then(|association| association.file_id.clone()));
    let author = report_message
        .and_then(|message| message["author"]["role"].as_str())
        .map(str::to_owned);
    let completion = widget_state
        .get("status")
        .and_then(Value::as_str)
        .or_else(|| report_message.and_then(|message| message["status"].as_str()))
        .map(str::to_owned);
    let (body, citations, omitted_citations, citation_traversal_incomplete, descriptor_truncated) =
        report_message
            .map(|message| {
                let (parts, _) = openai::message_parts(message);
                let body = parts.iter().any(|part| part.text().is_some()).then(|| {
                    content::bounded_text(&content::project_text(&parts), MAX_ARTIFACT_BODY_CHARS)
                });
                let (
                    citations,
                    omitted_citations,
                    citation_traversal_incomplete,
                    descriptor_truncated,
                ) = collect_citations(message);
                (
                    body,
                    citations,
                    omitted_citations,
                    citation_traversal_incomplete,
                    descriptor_truncated,
                )
            })
            .unwrap_or((None, Vec::new(), 0, false, false));
    let mut reference = content::artifact_reference(&value, "openai-library-report")
        .unwrap_or_else(|| crate::content::ArtifactReference {
            kind: "openai-library-report".to_owned(),
            reference: None,
            identity: None,
            origin: None,
            backing: None,
            originating_conversation: None,
            author: None,
            completion: None,
            citation_count: None,
            uri: None,
            path: None,
            digest: None,
            bytes: None,
            recorded_size: None,
            tool_call_id: None,
            timestamp: None,
            source: None,
            action: None,
            body: None,
            body_availability: None,
            body_lines: None,
            total_lines: None,
            citations: Vec::new(),
            omitted_citations: 0,
            citation_traversal_incomplete: false,
            descriptor_truncated: false,
        });
    reference.identity = identity;
    reference.origin = Some("openai-widget-state".to_owned());
    reference.backing = backing.clone();
    reference.originating_conversation = originating.clone();
    reference.author = author;
    reference.completion = completion;
    reference.citation_count = Some(citations.len());
    reference.path = Some(member.to_owned());
    reference.bytes = Some(member_size);
    reference.action = Some("associated-report".to_owned());
    reference.source = Some(RecordRef {
        domain: "supplied-artifact".to_owned(),
        revision: None,
        span: None,
        native_id: reference.identity.clone(),
        pointer: Some(format!("/associated/{member}")),
        part_index: 0,
        content_part_index: None,
    });
    reference.body = body;
    reference.body_availability = Some(if report_message.is_none() {
        ContentAvailability::Unknown
    } else if reference.body.is_some() {
        ContentAvailability::RetainedBody
    } else {
        ContentAvailability::UnsupportedRepresentation
    });
    reference.citations = citations;
    reference.omitted_citations = omitted_citations;
    reference.citation_traversal_incomplete = citation_traversal_incomplete;
    reference.descriptor_truncated = descriptor_truncated;
    Ok(Some(AssociatedReport {
        member: member.to_owned(),
        backing,
        originating,
        origin_message,
        reference: reference.clone(),
        part: ContentPart::StructuredArtifact {
            descriptor: content::bounded_shape(&value),
            source_field: format!("zip-member:{member}"),
            native_kind: "openai-library-report".to_owned(),
            reference: Some(reference),
            record_ref: None,
        },
    }))
}

struct DescriptorBudget {
    used_bytes: usize,
    truncated: bool,
}

impl DescriptorBudget {
    fn new() -> Self {
        Self {
            used_bytes: 0,
            truncated: false,
        }
    }

    fn string(&mut self, value: &Value) -> Option<crate::model::BoundedText> {
        let text = value.as_str()?;
        let remaining = content::MAX_CITATION_DESCRIPTOR_BYTES.saturating_sub(self.used_bytes);
        let bound = remaining.min(content::MAX_CITATION_FIELD_BYTES);
        let bounded = content::bounded_text_bytes(text, bound);
        self.used_bytes = self.used_bytes.saturating_add(bounded.text.len());
        self.truncated |= bounded.truncated;
        Some(bounded)
    }
}

pub(in crate::input) fn collect_citations(
    value: &Value,
) -> (Vec<content::ArtifactCitation>, usize, bool, bool) {
    let mut citations = Vec::new();
    let mut omitted = 0;
    let mut incomplete = false;
    let mut descriptors = DescriptorBudget::new();
    collect_citations_inner(
        value,
        0,
        &mut citations,
        &mut omitted,
        &mut incomplete,
        &mut descriptors,
    );
    (citations, omitted, incomplete, descriptors.truncated)
}

fn collect_citations_inner(
    value: &Value,
    depth: usize,
    citations: &mut Vec<content::ArtifactCitation>,
    omitted: &mut usize,
    incomplete: &mut bool,
    descriptors: &mut DescriptorBudget,
) {
    if depth >= content::MAX_STRUCTURED_DEPTH {
        *incomplete = true;
        return;
    }
    let Some(object) = value.as_object() else {
        return;
    };
    for (key, value) in object {
        if key == "content_references" {
            collect_citation_values(
                value,
                depth + 1,
                citations,
                omitted,
                incomplete,
                descriptors,
            );
        } else {
            collect_citations_inner(
                value,
                depth + 1,
                citations,
                omitted,
                incomplete,
                descriptors,
            );
        }
    }
}

fn collect_citation_values(
    value: &Value,
    depth: usize,
    citations: &mut Vec<content::ArtifactCitation>,
    omitted: &mut usize,
    incomplete: &mut bool,
    descriptors: &mut DescriptorBudget,
) {
    if depth >= content::MAX_STRUCTURED_DEPTH {
        *incomplete = true;
        return;
    }
    if citations.len() >= content::MAX_ARTIFACT_REFERENCES {
        let (count, complete) = count_citation_candidates(value, depth);
        *omitted = omitted.saturating_add(count);
        *incomplete |= !complete;
        return;
    }
    match value {
        Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                if citations.len() >= content::MAX_ARTIFACT_REFERENCES {
                    let (count, complete) =
                        sum_citation_candidates(values[index..].iter(), depth + 1);
                    *omitted = omitted.saturating_add(count);
                    *incomplete |= !complete;
                    break;
                }
                collect_citation_values(
                    value,
                    depth + 1,
                    citations,
                    omitted,
                    incomplete,
                    descriptors,
                );
            }
        }
        Value::Object(object) => {
            if let Some(mut citation) = citation_from_value(object, descriptors) {
                let mut omitted_sources = 0;
                let mut sources_incomplete = false;
                for key in ["items", "sources", "source"] {
                    if let Some(value) = object.get(key) {
                        collect_citation_sources(
                            value,
                            depth + 1,
                            &mut citation.sources,
                            &mut omitted_sources,
                            &mut sources_incomplete,
                            descriptors,
                        );
                    }
                }
                citation.omitted_sources = omitted_sources;
                citation.source_traversal_incomplete = sources_incomplete;
                citations.push(citation);
            } else {
                for (index, value) in object.values().enumerate() {
                    if citations.len() >= content::MAX_ARTIFACT_REFERENCES {
                        let (count, complete) =
                            sum_citation_candidates(object.values().skip(index), depth + 1);
                        *omitted = omitted.saturating_add(count);
                        *incomplete |= !complete;
                        break;
                    }
                    collect_citation_values(
                        value,
                        depth + 1,
                        citations,
                        omitted,
                        incomplete,
                        descriptors,
                    );
                }
            }
        }
        _ => {}
    }
}

fn collect_citation_sources(
    value: &Value,
    depth: usize,
    sources: &mut Vec<content::ArtifactCitationSource>,
    omitted: &mut usize,
    incomplete: &mut bool,
    descriptors: &mut DescriptorBudget,
) {
    if depth >= content::MAX_STRUCTURED_DEPTH {
        *incomplete = true;
        return;
    }
    if sources.len() >= content::MAX_ARTIFACT_REFERENCES {
        let (count, complete) = count_citation_source_candidates(value, depth);
        *omitted = omitted.saturating_add(count);
        *incomplete |= !complete;
        return;
    }
    match value {
        Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                if sources.len() >= content::MAX_ARTIFACT_REFERENCES {
                    let (count, complete) =
                        sum_citation_source_candidates(values[index..].iter(), depth + 1);
                    *omitted = omitted.saturating_add(count);
                    *incomplete |= !complete;
                    break;
                }
                collect_citation_sources(
                    value,
                    depth + 1,
                    sources,
                    omitted,
                    incomplete,
                    descriptors,
                );
            }
        }
        Value::Object(object) => {
            if let Some(mut source) = citation_source_from_value(object, descriptors) {
                let mut nested_omitted = 0;
                let mut nested_incomplete = false;
                for key in ["items", "sources", "source"] {
                    if let Some(value) = object.get(key) {
                        collect_citation_sources(
                            value,
                            depth + 1,
                            &mut source.sources,
                            &mut nested_omitted,
                            &mut nested_incomplete,
                            descriptors,
                        );
                    }
                }
                source.omitted_sources = nested_omitted;
                source.source_traversal_incomplete = nested_incomplete;
                sources.push(source);
            } else {
                for (index, value) in object.values().enumerate() {
                    if sources.len() >= content::MAX_ARTIFACT_REFERENCES {
                        let (count, complete) =
                            sum_citation_source_candidates(object.values().skip(index), depth + 1);
                        *omitted = omitted.saturating_add(count);
                        *incomplete |= !complete;
                        break;
                    }
                    collect_citation_sources(
                        value,
                        depth + 1,
                        sources,
                        omitted,
                        incomplete,
                        descriptors,
                    );
                }
            }
        }
        _ => {}
    }
}

fn citation_from_value(
    value: &serde_json::Map<String, Value>,
    descriptors: &mut DescriptorBudget,
) -> Option<content::ArtifactCitation> {
    let (kind, uri, title, start, end) = citation_fields(value, descriptors)?;
    Some(content::ArtifactCitation {
        kind,
        uri,
        title,
        start,
        end,
        sources: Vec::new(),
        omitted_sources: 0,
        source_traversal_incomplete: false,
    })
}

fn citation_source_from_value(
    value: &serde_json::Map<String, Value>,
    descriptors: &mut DescriptorBudget,
) -> Option<content::ArtifactCitationSource> {
    let (kind, uri, title, start, end) = citation_fields(value, descriptors)?;
    Some(content::ArtifactCitationSource {
        kind,
        uri,
        title,
        start,
        end,
        sources: Vec::new(),
        omitted_sources: 0,
        source_traversal_incomplete: false,
    })
}

type CitationFields = (
    Option<crate::model::BoundedText>,
    Option<crate::model::BoundedText>,
    Option<crate::model::BoundedText>,
    Option<usize>,
    Option<usize>,
);

fn citation_fields(
    value: &serde_json::Map<String, Value>,
    descriptors: &mut DescriptorBudget,
) -> Option<CitationFields> {
    if !citation_shape_present(value) {
        return None;
    }
    let kind = value
        .get("type")
        .and_then(|value| descriptors.string(value));
    let uri = ["uri", "url", "href"]
        .into_iter()
        .find_map(|key| value.get(key).and_then(|value| descriptors.string(value)));
    let title = value
        .get("title")
        .and_then(|value| descriptors.string(value));
    let start = ["start_idx", "start_index", "start"]
        .into_iter()
        .find_map(|key| value.get(key).and_then(Value::as_u64))
        .and_then(|value| usize::try_from(value).ok());
    let end = ["end_idx", "end_index", "end"]
        .into_iter()
        .find_map(|key| value.get(key).and_then(Value::as_u64))
        .and_then(|value| usize::try_from(value).ok());
    (kind.is_some() || uri.is_some() || title.is_some() || start.is_some() || end.is_some())
        .then_some((kind, uri, title, start, end))
}

fn citation_shape_present(value: &serde_json::Map<String, Value>) -> bool {
    ["type", "uri", "url", "href", "title"]
        .into_iter()
        .any(|key| value.get(key).is_some_and(Value::is_string))
        || [
            "start_idx",
            "start_index",
            "start",
            "end_idx",
            "end_index",
            "end",
        ]
        .into_iter()
        .any(|key| value.get(key).is_some_and(Value::is_u64))
}

fn count_citation_candidates(value: &Value, depth: usize) -> (usize, bool) {
    if depth >= content::MAX_STRUCTURED_DEPTH {
        return (0, false);
    }
    match value {
        Value::Array(values) => sum_citation_candidates(values.iter(), depth + 1),
        Value::Object(object) if citation_shape_present(object) => (1, true),
        Value::Object(object) => sum_citation_candidates(object.values(), depth + 1),
        _ => (0, true),
    }
}

fn sum_citation_candidates<'a>(
    values: impl Iterator<Item = &'a Value>,
    depth: usize,
) -> (usize, bool) {
    values.fold((0, true), |(count, complete), value| {
        let (more, more_complete) = count_citation_candidates(value, depth);
        (count.saturating_add(more), complete && more_complete)
    })
}

fn count_citation_source_candidates(value: &Value, depth: usize) -> (usize, bool) {
    if depth >= content::MAX_STRUCTURED_DEPTH {
        return (0, false);
    }
    match value {
        Value::Array(values) => sum_citation_source_candidates(values.iter(), depth + 1),
        Value::Object(object) if citation_shape_present(object) => {
            let mut count: usize = 1;
            let mut complete = true;
            for key in ["items", "sources", "source"] {
                if let Some(value) = object.get(key) {
                    let (more, more_complete) = count_citation_source_candidates(value, depth + 1);
                    count = count.saturating_add(more);
                    complete &= more_complete;
                }
            }
            (count, complete)
        }
        Value::Object(object) => sum_citation_source_candidates(object.values(), depth + 1),
        _ => (0, true),
    }
}

fn sum_citation_source_candidates<'a>(
    values: impl Iterator<Item = &'a Value>,
    depth: usize,
) -> (usize, bool) {
    values.fold((0, true), |(count, complete), value| {
        let (more, more_complete) = count_citation_source_candidates(value, depth);
        (count.saturating_add(more), complete && more_complete)
    })
}

pub(super) fn attach_associated_reports(
    occurrences: &mut [InputOccurrence],
    reports: &mut [AssociatedReport],
    diagnostics: &mut Vec<String>,
) {
    for report in reports {
        let backing = report.backing.as_deref();
        let originating = report.originating.as_deref();
        let origin_message = report.origin_message.as_deref();
        let matching_indices = occurrences
            .iter()
            .enumerate()
            .filter_map(|(index, occurrence)| {
                let by_conversation = [backing, originating]
                    .into_iter()
                    .flatten()
                    .any(|conversation| occurrence.session.id == conversation);
                let by_message = origin_message.is_some_and(|message| {
                    occurrence
                        .turns
                        .iter()
                        .any(|turn| turn.native_id.as_deref() == Some(message))
                        || occurrence.graph.as_ref().is_some_and(|graph| {
                            graph.nodes.iter().any(|node| {
                                node.message
                                    .as_ref()
                                    .and_then(|turn| turn.native_id.as_deref())
                                    == Some(message)
                            })
                        })
                });
                (by_conversation || by_message).then_some(index)
            })
            .collect::<Vec<_>>();
        let matching = matching_indices.len();
        if matching == 0 {
            diagnostics.push(format!(
                "associated report {} names an unreached library association",
                report.member
            ));
            continue;
        }
        if matching > 1 {
            let association = backing
                .or(originating)
                .or(origin_message)
                .unwrap_or("unknown");
            diagnostics.push(format!(
                "associated report {} names an ambiguous library association {association} and remains unjoined",
                report.member,
            ));
            continue;
        }
        let occurrence = occurrences
            .get_mut(matching_indices[0])
            .expect("matching associated report occurrence");
        // A report reached only through its originating message records that
        // conversation as its backing; a recorded originating conversation is
        // already the association and is not restated as a backing session.
        if report.reference.backing.is_none() && originating.is_none() {
            report.reference.backing = Some(occurrence.session.id.clone());
            if let ContentPart::StructuredArtifact {
                reference: Some(reference),
                ..
            } = &mut report.part
            {
                reference.backing = report.reference.backing.clone();
            }
        }
        let mut artifact = report.reference.clone();
        if artifact.backing.is_none() && originating.is_none() {
            artifact.backing = Some(occurrence.session.id.clone());
        }
        let artifact_reference = RecordRef {
            domain: format!("{}:associated", occurrence.session.source.origin),
            revision: occurrence.evidence.source_revision.clone(),
            span: None,
            native_id: None,
            pointer: Some(format!("/associated/{}", report.member)),
            part_index: occurrence.artifacts.len(),
            content_part_index: None,
        };
        artifact.source = Some(artifact_reference.clone());
        occurrence.artifacts.push(artifact.clone());
        let Some(turn) = occurrence.turns.last_mut() else {
            diagnostics.push(format!(
                "associated report {} has a backing conversation without a readable turn and remains an unjoined artifact",
                report.member
            ));
            continue;
        };
        let mut part = report.part.clone();
        part.set_record_ref_part(artifact_reference, 0);
        turn.parts.push(part);
        if turn.coverage.is_none() {
            turn.coverage = Some(ContentCoverage {
                carrier: ContentCarrier::AssociatedArtifact,
                availability: if artifact.body.is_some() {
                    ContentAvailability::RetainedBody
                } else {
                    ContentAvailability::ReferenceOnly
                },
                retained_parts: 1,
                omitted_parts: 0,
                omitted_reason: None,
            });
        }
    }
}
