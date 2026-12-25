use chrono::{DateTime, Utc};
use serde_json::Value;

use super::{Jsonl, Recording};
use crate::model::{
    ByteSpan, ReadEvidence, ReadGap, ReadRange, ReadRangeKind, RecordRef, Session, SourceBound,
    TerminalObservation, TextTailEvidence, TrailingRecord, Transcript, TranscriptEvidence,
    Truncation, Turn,
};

/// The read gaps that begin in `[start, end)` of the source, in order.
pub(crate) fn unreadable_between(
    gaps: &[ReadGap],
    start: u64,
    end: u64,
) -> impl Iterator<Item = &ReadGap> {
    gaps.iter()
        .filter(move |gap| gap.span.start >= start && gap.span.start < end)
}

pub(crate) fn timestamp(value: &Value) -> Option<DateTime<Utc>> {
    value
        .as_str()
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc))
}

pub(crate) fn time_range(values: &[Value]) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let mut timestamps = values
        .iter()
        .filter_map(|value| timestamp(&value["timestamp"]));
    let first = timestamps.next()?;
    Some(
        timestamps.fold((first, first), |(earliest, latest), value| {
            (earliest.min(value), latest.max(value))
        }),
    )
}

/// Report the final verified record after the last record that rendered a
/// turn. A newer unrecognized record suppresses an older candidate: naming the
/// older one would misidentify the store's actual ending. A recording with no
/// normalized turns may still have a verified final record.
pub(crate) fn trailing_record<'a, I, K>(
    values: I,
    last_turn: Option<usize>,
    known_kind: K,
) -> Option<TrailingRecord>
where
    I: IntoIterator<Item = &'a Value>,
    K: Fn(&Value) -> Option<&'static str>,
{
    let values = values.into_iter().collect::<Vec<_>>();
    if last_turn.is_some_and(|last_turn| last_turn + 1 >= values.len()) {
        return None;
    }
    let value = values.last().copied()?;
    let kind = known_kind(value)?.to_owned();
    Some(TrailingRecord {
        kind,
        timestamp: timestamp(&value["timestamp"]),
    })
}

/// What a bounded file read leaves unread, in the transcript's own terms.
pub(crate) fn read_bounds(read: &Jsonl) -> Truncation {
    Truncation {
        window: None,
        range: None,
        source: read
            .truncated
            .then_some(SourceBound::FileTail {
                bytes: read.configured_bound,
            })
            .into_iter()
            .collect(),
    }
}

pub(crate) fn read_evidence(read: &Jsonl) -> ReadEvidence {
    let mut ranges = Vec::with_capacity(2);
    if read.read_start > 0 {
        ranges.push(ReadRange {
            kind: ReadRangeKind::Alignment,
            span: ByteSpan {
                start: read.read_start - 1,
                end: read.read_start,
            },
        });
    }
    ranges.push(ReadRange {
        kind: ReadRangeKind::Tail,
        span: ByteSpan {
            start: read.read_start,
            end: read.read_end,
        },
    });
    ReadEvidence {
        source_length: read.source_length,
        configured_bound: read.configured_bound,
        coordinate_domain: "file-byte-range".to_owned(),
        source_revision: Some(read.source_revision.clone()),
        source_prefix_digest: None,
        source_prefix_sha256: None,
        producer: None,
        projection: crate::model::SESSION_SCHEMA.to_owned(),
        projection_options: Vec::new(),
        observed_at: Utc::now(),
        ranges,
        records: read.spans.clone(),
        context_records: Vec::new(),
        gaps: read.gaps.clone(),
        unmapped: None,
        record_sha256: Vec::new(),
        reader: Some(crate::reader::identity()),
    }
}

pub(crate) fn recording_evidence(recording: &Recording) -> ReadEvidence {
    let mut ranges = Vec::with_capacity(3);
    if recording.head_read_end > 0 {
        ranges.push(ReadRange {
            kind: ReadRangeKind::Head,
            span: ByteSpan {
                start: 0,
                end: recording.head_read_end,
            },
        });
    }
    if recording.tail.read_start > 0 {
        ranges.push(ReadRange {
            kind: ReadRangeKind::Alignment,
            span: ByteSpan {
                start: recording.tail.read_start - 1,
                end: recording.tail.read_start,
            },
        });
    }
    ranges.push(ReadRange {
        kind: ReadRangeKind::Tail,
        span: ByteSpan {
            start: recording.tail.read_start,
            end: recording.tail.read_end,
        },
    });
    let records = recording.tail.spans.clone();
    let context_records = recording.head_spans.clone();
    let covered_head = [ByteSpan {
        start: 0,
        end: recording.head_read_end,
    }];
    ReadEvidence {
        source_length: recording.tail.source_length,
        configured_bound: recording.tail.configured_bound,
        coordinate_domain: "file-byte-range".to_owned(),
        source_revision: Some(recording.tail.source_revision.clone()),
        source_prefix_digest: None,
        source_prefix_sha256: None,
        producer: None,
        projection: crate::model::SESSION_SCHEMA.to_owned(),
        projection_options: Vec::new(),
        observed_at: Utc::now(),
        ranges,
        records,
        context_records,
        unmapped: None,
        record_sha256: Vec::new(),
        reader: Some(crate::reader::identity()),
        gaps: subtract_covered_ranges(
            &recording
                .head_gaps
                .iter()
                .chain(&recording.tail.gaps)
                .cloned()
                .collect::<Vec<_>>(),
            &covered_head,
            &recording.head_spans,
        ),
    }
}

/// Remove bytes from genuine unread-region gaps. Parsing failures remain
/// unless a successful record span proves the same partial record whole.
pub(crate) fn subtract_covered_ranges(
    gaps: &[ReadGap],
    covered: &[ByteSpan],
    successful_records: &[ByteSpan],
) -> Vec<ReadGap> {
    let mut normalized = Vec::new();
    for gap in gaps {
        if gap.reason == "discarded-partial-record"
            && successful_records
                .iter()
                .any(|record| record.start <= gap.span.start && record.end >= gap.span.end)
        {
            continue;
        }
        if gap.reason != "outside-configured-tail-bound" {
            normalized.push(gap.clone());
            continue;
        }
        let mut remainder = vec![gap.span];
        for cover in covered {
            remainder = remainder
                .into_iter()
                .flat_map(|span| {
                    if span.end <= cover.start || span.start >= cover.end {
                        return vec![span];
                    }
                    let mut pieces = Vec::with_capacity(2);
                    if span.start < cover.start {
                        pieces.push(ByteSpan {
                            start: span.start,
                            end: cover.start,
                        });
                    }
                    if span.end > cover.end {
                        pieces.push(ByteSpan {
                            start: cover.end,
                            end: span.end,
                        });
                    }
                    pieces
                })
                .collect();
        }
        normalized.extend(
            remainder
                .into_iter()
                .filter(|span| !span.is_empty())
                .map(|span| ReadGap {
                    span,
                    reason: gap.reason.clone(),
                }),
        );
    }
    normalized.sort_by(|left, right| {
        (left.span.start, left.span.end, &left.reason).cmp(&(
            right.span.start,
            right.span.end,
            &right.reason,
        ))
    });
    normalized.dedup_by(|left, right| left.span == right.span && left.reason == right.reason);
    normalized
}

pub(crate) fn terminal_from_values(
    values: &[Value],
    parse: impl Fn(&Value) -> Option<TerminalObservation>,
) -> Option<TerminalObservation> {
    values.iter().rev().find_map(parse)
}

pub(crate) fn attach_record_refs(
    turns: &mut [Turn],
    domain: &str,
    revision: Option<&str>,
    span: Option<ByteSpan>,
) {
    for (part_index, turn) in turns.iter_mut().enumerate() {
        let reference = RecordRef {
            domain: domain.to_owned(),
            revision: revision.map(str::to_owned),
            span,
            native_id: turn.native_id.clone(),
            pointer: None,
            part_index,
            content_part_index: None,
        };
        attach_record_ref(turn, reference);
    }
}

/// Give a turn, its content parts, and its tool evidence one source record
/// coordinate.
pub(crate) fn attach_record_ref(turn: &mut Turn, reference: RecordRef) {
    for (content_part_index, part) in turn.parts.iter_mut().enumerate() {
        part.set_record_ref_part(reference.clone(), content_part_index);
    }
    if let Some(tool) = turn.tool.as_mut() {
        for invocation in &mut tool.invocations {
            invocation.record_ref = Some(reference.clone());
        }
        for artifact in &mut tool.artifact_references {
            artifact.source = Some(reference.clone());
        }
        for consumption in &mut tool.artifact_consumptions {
            consumption.reference.source = Some(reference.clone());
        }
    }
    turn.record_ref = Some(reference);
}

pub(crate) fn transcript(
    session: Session,
    turns: Vec<Turn>,
    tail: usize,
    read: &Jsonl,
    trailing_record: Option<TrailingRecord>,
    notes: Vec<String>,
) -> Transcript {
    transcript_with_facts(
        session,
        turns,
        tail,
        TranscriptFacts {
            read_evidence: read_evidence(read),
            terminal: None,
            read,
        },
        trailing_record,
        notes,
    )
}

pub(crate) fn transcript_from_recording(
    session: Session,
    turns: Vec<Turn>,
    tail: usize,
    recording: &Recording,
    terminal: Option<TerminalObservation>,
    trailing_record: Option<TrailingRecord>,
    notes: Vec<String>,
) -> Transcript {
    transcript_with_facts(
        session,
        turns,
        tail,
        TranscriptFacts {
            read_evidence: recording_evidence(recording),
            terminal,
            read: &recording.tail,
        },
        trailing_record,
        notes,
    )
}

fn transcript_with_facts(
    session: Session,
    mut turns: Vec<Turn>,
    tail: usize,
    facts: TranscriptFacts<'_>,
    trailing_record: Option<TrailingRecord>,
    mut notes: Vec<String>,
) -> Transcript {
    let TranscriptFacts {
        read_evidence,
        terminal,
        read,
    } = facts;
    let mut read_evidence = read_evidence;
    read_evidence.producer = session.source.producer.clone();
    let total = turns.len();
    let text_count_in_read = turns.iter().filter(|turn| turn.kind.in_exchange()).count();
    for (ordinal, turn) in turns.iter_mut().enumerate() {
        turn.ordinal = ordinal;
        turn.establish_origin(session.launch);
    }
    if total > tail {
        turns.drain(..total - tail);
    }
    if read.skipped > 0 {
        let noun = if read.skipped == 1 { "line" } else { "lines" };
        notes.push(format!("Skipped {} unparseable {noun}.", read.skipped));
    }
    let truncation = Truncation {
        window: Truncation::window(turns.len(), total, tail),
        range: None,
        source: read
            .truncated
            .then_some(SourceBound::FileTail {
                bytes: read.configured_bound,
            })
            .into_iter()
            .collect(),
    };
    let text_count_returned = turns
        .iter()
        .filter(|turn| {
            matches!(
                turn.kind,
                crate::model::TurnKind::Operator | crate::model::TurnKind::Assistant
            )
        })
        .count();
    let empty_reason = if text_count_returned > 0 {
        None
    } else if tail == 0 {
        Some(crate::model::EmptyTextTailReason::ZeroRequestedTail)
    } else if text_count_in_read == 0 && read.truncated {
        Some(crate::model::EmptyTextTailReason::NoOperatorAssistantTextInRead)
    } else if text_count_in_read == 0 {
        Some(crate::model::EmptyTextTailReason::EmptyCompleteProjection)
    } else {
        Some(crate::model::EmptyTextTailReason::NoOperatorAssistantTextInRead)
    };

    Transcript::with_evidence(
        session,
        turns,
        truncation,
        TranscriptEvidence {
            read: Some(read_evidence),
            terminal,
            text_tail: Some(TextTailEvidence {
                requested: tail,
                returned: text_count_returned,
                empty_reason,
            }),
        },
        trailing_record,
        notes,
    )
}

struct TranscriptFacts<'a> {
    read_evidence: ReadEvidence,
    terminal: Option<TerminalObservation>,
    read: &'a Jsonl,
}
