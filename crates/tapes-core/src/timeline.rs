//! Payload-free turn coordinates, emitted as the recording is read.
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::backend::Backend;
use crate::content::ContentPart;
use crate::model::{ReadEvidence, Session, SourceKind, Truncation, Turn, TurnKind};
use crate::{Selection, SessionSelection};

pub const SCHEMA: &str = "tapes-timeline/2";

const MAX_TIMELINE_ARTIFACTS: usize = 16;

#[derive(Debug, Serialize)]
pub struct Record {
    pub ordinal: usize,
    pub kind: TurnKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chars: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
}

impl Record {
    /// Build a timeline record for `turn`. When `sizes` is false, only the
    /// payload-free coordinates (`ordinal`, `kind`, `ts`) are populated.
    pub fn from_turn(turn: &Turn, sizes: bool) -> Self {
        if !sizes {
            return Self {
                ordinal: turn.ordinal,
                kind: turn.kind,
                ts: turn.ts,
                chars: None,
                tool: None,
                artifacts: Vec::new(),
            };
        }
        let mut artifacts = Vec::new();
        for part in &turn.parts {
            let label = match part {
                ContentPart::MediaReference { reference, .. }
                | ContentPart::FileReference { reference, .. } => Some(reference.kind.as_str()),
                ContentPart::StructuredArtifact {
                    reference: Some(reference),
                    ..
                } => Some(reference.kind.as_str()),
                ContentPart::StructuredArtifact {
                    reference: None,
                    native_kind,
                    ..
                } => Some(native_kind.as_str()),
                ContentPart::Text { .. }
                | ContentPart::Transcription { .. }
                | ContentPart::ToolPayload { .. }
                | ContentPart::Unknown { .. } => None,
            };
            if let Some(label) = label {
                if !label.is_empty() && !artifacts.iter().any(|seen| seen == label) {
                    artifacts.push(label.to_owned());
                    if artifacts.len() >= MAX_TIMELINE_ARTIFACTS {
                        break;
                    }
                }
            }
        }
        Self {
            ordinal: turn.ordinal,
            kind: turn.kind,
            ts: turn.ts,
            chars: Some(turn.text.chars().count()),
            tool: turn.tool.as_ref().and_then(|tool| tool.name.clone()),
            artifacts,
        }
    }
}

impl From<Turn> for Record {
    fn from(turn: Turn) -> Self {
        Self::from_turn(&turn, false)
    }
}

pub trait Sink {
    fn session(
        &mut self,
        session: &Session,
        truncation: Option<&Truncation>,
        read: Option<&ReadEvidence>,
    ) -> Result<()>;
    fn record(&mut self, record: Record) -> Result<()>;
    fn end(
        &mut self,
        truncated: bool,
        truncation: &Truncation,
        read: Option<&ReadEvidence>,
        notes: &[String],
    ) -> Result<()>;
}

fn read(
    backend: &dyn Backend,
    session: &Session,
    full: bool,
    sizes: bool,
    tail: usize,
    sink: &mut dyn Sink,
) -> Result<()> {
    if full && session.source.kind != SourceKind::SuppliedExport {
        sink.session(session, None, None)?;
        let read = crate::stream_numbered(backend, session, None, &mut |turn| {
            sink.record(Record::from_turn(&turn, sizes))
        })?;
        let truncation = Truncation {
            window: None,
            range: None,
            source: read.source_bounds.clone(),
        };
        let evidence = read.read_evidence(session.source.producer.clone());
        sink.end(
            !truncation.is_empty(),
            &truncation,
            Some(&evidence),
            &read.notes,
        )
    } else {
        let transcript = crate::declared_transcript_unbudgeted(backend, session, tail)?;
        sink.session(
            &transcript.session,
            (!transcript.truncation.is_empty()).then_some(&transcript.truncation),
            transcript.read.as_ref(),
        )?;
        for turn in &transcript.turns {
            sink.record(Record::from_turn(turn, sizes))?;
        }
        sink.end(
            transcript.truncated,
            &transcript.truncation,
            transcript.read.as_ref(),
            &transcript.notes,
        )
    }
}

pub fn single(
    backends: &[Box<dyn Backend>],
    selection: Selection<'_>,
    full: bool,
    sizes: bool,
    sink: &mut dyn Sink,
) -> Result<()> {
    let resolved = selection.resolve(backends)?;
    read(
        backends[resolved.backend_index].as_ref(),
        &resolved.session,
        full,
        sizes,
        crate::EXPORT_TAIL,
        sink,
    )
}

pub fn selection(
    backends: &[Box<dyn Backend>],
    selection: &SessionSelection<'_>,
    full: bool,
    sizes: bool,
    sink: &mut dyn Sink,
) -> Result<()> {
    let scope = selection.within.resolve()?;
    let listed = crate::list_scoped(
        backends,
        selection.harness,
        scope.as_ref(),
        selection.limit.unwrap_or(crate::DEFAULT_LIST_LIMIT),
        &selection.filters,
        selection.sort,
    )?;
    for (session, origin) in listed.sessions.into_iter().zip(listed.origins) {
        read(
            backends[origin].as_ref(),
            &session,
            full,
            sizes,
            usize::MAX,
            sink,
        )?;
    }
    Ok(())
}
