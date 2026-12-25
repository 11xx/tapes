//! Bounded readers for caller-supplied conversation exports.
//!
//! Explicit inputs are read through one backend so every view shares the
//! normalized source, occurrence, content, and coverage contracts. The reader
//! never extracts an archive, creates an index, opens referenced artifacts, or
//! falls back to installed stores.

mod budget;
mod citations;
mod container;
mod cos;
pub(crate) mod dil;
pub(crate) mod exporter;
mod normalize;
mod openai;
mod perplexity;
mod scanner;
#[cfg(feature = "zip")]
mod zip_container;

use std::cmp::Ordering;
use std::fs::{self, Metadata};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::OnceLock;

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use crate::backend::{Backend, Listing, Query};
use crate::content::{self, ArtifactReference, ContentPart};
use crate::lineage::Lineage;
use crate::model::{
    ConversationGraph, EmptyTextTailReason, KindDeclaration, Model, ReadEvidence, Session,
    SessionMetadata, SourceBound, TerminalObservation, TextTailEvidence, Transcript,
    TranscriptEvidence, Truncation, Turn, TurnKind, TurnSelection, UserDefault,
};

use budget::Budget;
use citations::attach_associated_reports;
use container::{scan_directory, scan_plain_file};
use normalize::{imported_kind, role_from_str, timestamp_value};
#[cfg(feature = "zip")]
use zip_container::{is_zip_path, scan_zip};

pub(crate) use normalize::{
    detect_container_mapping_format, is_chatgpt_exporter_json_filename, unix_f64_to_datetime,
};

pub const DEFAULT_SCAN_BYTES: u64 = 512 * 1024 * 1024;
pub const DEFAULT_DECODED_BYTES: u64 = 512 * 1024 * 1024;
pub const DEFAULT_RECORD_BYTES: u64 = 8 * 1024 * 1024;
pub const DEFAULT_OUTPUT_BYTES: u64 = 16 * 1024 * 1024;
pub const DEFAULT_RESIDENT_BYTES: u64 = 512 * 1024 * 1024;
pub const UNLIMITED_BYTES: u64 = u64::MAX;
pub const MAX_MEMBERS: usize = 10_000;
pub const MAX_DEPTH: usize = 128;
pub const MAX_ARTIFACT_BODY_CHARS: usize = content::MAX_ARTIFACT_BODY_CHARS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputFormat {
    Auto,
    Openai,
    ChatgptExporter,
    Cos,
    Perplexity,
}

impl InputFormat {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "auto" => Ok(Self::Auto),
            "openai" => Ok(Self::Openai),
            "chatgpt-exporter" => Ok(Self::ChatgptExporter),
            "cos" => Ok(Self::Cos),
            "perplexity" => Ok(Self::Perplexity),
            _ => bail!("input format must be auto, openai, chatgpt-exporter, cos, or perplexity"),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Openai => "openai",
            Self::ChatgptExporter => "chatgpt-exporter",
            Self::Cos => "cos",
            Self::Perplexity => "perplexity",
        }
    }
}

#[derive(Clone, Debug)]
pub struct InputOptions {
    pub paths: Vec<PathBuf>,
    pub format: InputFormat,
    pub source_scope: Option<String>,
    pub occurrence: Option<String>,
    pub after_occurrence: Option<String>,
    pub scan_bytes: u64,
    pub decoded_bytes: u64,
    pub record_bytes: u64,
    pub output_bytes: u64,
    pub resident_bytes: u64,
}

impl InputOptions {
    pub fn new(paths: Vec<PathBuf>, format: InputFormat) -> Self {
        Self {
            paths,
            format,
            source_scope: None,
            occurrence: None,
            after_occurrence: None,
            scan_bytes: DEFAULT_SCAN_BYTES,
            decoded_bytes: DEFAULT_DECODED_BYTES,
            record_bytes: DEFAULT_RECORD_BYTES,
            output_bytes: DEFAULT_OUTPUT_BYTES,
            resident_bytes: DEFAULT_RESIDENT_BYTES,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.paths.is_empty() {
            bail!("at least one --input path is required");
        }
        for (name, value) in [
            ("scan bytes", self.scan_bytes),
            ("decoded bytes", self.decoded_bytes),
            ("record bytes", self.record_bytes),
            ("output bytes", self.output_bytes),
            ("resident bytes", self.resident_bytes),
        ] {
            if value == 0 {
                bail!("input {name} must be at least 1 byte (or `unlimited`)");
            }
        }
        if self.occurrence.is_some() && self.after_occurrence.is_some() {
            bail!("--occurrence conflicts with --after-occurrence");
        }
        Ok(())
    }
}

pub struct InputBackend {
    options: InputOptions,
    dataset: OnceLock<std::result::Result<InputDataset, String>>,
}

impl InputBackend {
    pub fn new(options: InputOptions) -> Result<Self> {
        options.validate()?;
        Ok(Self {
            options,
            dataset: OnceLock::new(),
        })
    }

    fn dataset(&self) -> Result<&InputDataset> {
        self.dataset
            .get_or_init(|| load_dataset(&self.options).map_err(|error| format!("{error:#}")))
            .as_ref()
            .map_err(|error| anyhow!("supplied input could not be read: {error}"))
    }

    fn matching_occurrences<'a>(
        &'a self,
        dataset: &'a InputDataset,
        id: &str,
    ) -> Vec<&'a InputOccurrence> {
        dataset
            .occurrences
            .iter()
            .filter(|occurrence| {
                occurrence.session.id == id
                    && self.options.occurrence.as_deref().is_none_or(|selected| {
                        occurrence.session.occurrence.as_deref() == Some(selected)
                    })
            })
            .collect()
    }

    fn build_transcript(&self, session: &Session, tail: usize) -> Result<Transcript> {
        let dataset = self.dataset()?;
        let occurrence = session
            .occurrence
            .as_deref()
            .ok_or_else(|| anyhow!("supplied session has no occurrence coordinate"))?;
        let occurrence = dataset
            .occurrences
            .iter()
            .find(|candidate| candidate.session.occurrence.as_deref() == Some(occurrence))
            .ok_or_else(|| anyhow!("supplied session occurrence was not reached in this input"))?;
        let mut transcript = input_transcript(occurrence, tail)?;
        if occurrence.collection_gaps > 0 {
            for diagnostic in dataset.diagnostics.iter().take(16) {
                if !transcript.notes.contains(diagnostic) {
                    transcript.notes.push(diagnostic.clone());
                }
            }
            if dataset.diagnostics.len() > 16 {
                transcript.notes.push(format!(
                    "{} additional collection diagnostics are available through list",
                    dataset.diagnostics.len() - 16
                ));
            }
        }
        Ok(transcript)
    }
}

/// Enforce the supplied-input `--output-bytes` budget on a finalized transcript
/// (after any `--turns`, kind filter, `--tail`, or `--turn-chars` narrowing).
pub fn check_output_bytes(transcript: &Transcript, limit: u64) -> Result<()> {
    if limit == UNLIMITED_BYTES {
        return Ok(());
    }
    let output_bytes = serde_json::to_vec(transcript)?.len() as u64;
    if output_bytes > limit {
        bail!(
            "serialized supplied transcript is {output_bytes} bytes, above the --output-bytes limit of {limit} \
             (narrow with --tail N, --turns FIRST..LAST, --turn-chars N, or raise --output-bytes / pass `--output-bytes unlimited`)"
        );
    }
    Ok(())
}

impl Backend for InputBackend {
    fn kinds(&self) -> KindDeclaration {
        KindDeclaration {
            recordable: TurnSelection::only([
                TurnKind::Operator,
                TurnKind::Assistant,
                TurnKind::Reasoning,
                TurnKind::Tool,
                TurnKind::Ambient,
                TurnKind::Unknown,
            ]),
            user_default: Some(UserDefault {
                kind: TurnKind::Operator,
                basis:
                    "an exported conversation's user messages are the ones its account holder sent"
                        .to_owned(),
            }),
        }
    }

    fn harness(&self) -> &'static str {
        "input"
    }

    /// A named input is never an optional store that happens to be absent; a
    /// missing path fails when the collection is read.
    fn available(&self) -> bool {
        true
    }

    fn terminal_exact_failure(&self) -> bool {
        true
    }

    fn list(&self, query: &Query) -> Result<Listing> {
        let dataset = self.dataset()?;
        let mut listing = Listing {
            scanned: dataset.scanned,
            artifacts: dataset.artifacts.clone(),
            unsearched: dataset.diagnostics.clone(),
            scan_truncated: dataset.scan_truncated,
            ..Listing::default()
        };
        let order = |left: &InputOccurrence, right: &InputOccurrence| {
            crate::compare_sessions(&left.session, &right.session, query.sort)
                .then(left.ordinal.cmp(&right.ordinal))
        };
        let after = match self.options.after_occurrence.as_deref() {
            None => None,
            Some(coordinate) => {
                let (observation, _) = parse_occurrence(coordinate)?;
                if observation != dataset.observation {
                    bail!("--after-occurrence belongs to a different supplied input observation");
                }
                let occurrence = dataset
                    .occurrences
                    .iter()
                    .find(|occurrence| occurrence.session.occurrence.as_deref() == Some(coordinate))
                    .ok_or_else(|| {
                        anyhow!("--after-occurrence is not a reached occurrence in this supplied input observation")
                    })?;
                Some(occurrence)
            }
        };
        let mut rows = dataset
            .occurrences
            .iter()
            .filter(|&occurrence| {
                let session = &occurrence.session;
                after.is_none_or(|after| order(occurrence, after) == Ordering::Greater)
                    && query.scope.is_none_or(|scope| {
                        session
                            .directory
                            .as_deref()
                            .is_some_and(|directory| scope.contains(directory))
                    })
                    && query.matches(session)
            })
            .collect::<Vec<_>>();
        rows.sort_by(|left, right| order(left, right));
        listing.sessions = rows
            .into_iter()
            .take(query.limit)
            .map(|occurrence| occurrence.session.clone())
            .collect();
        Ok(listing)
    }

    fn locate(&self, id: &str) -> Result<Option<Session>> {
        let dataset = self.dataset()?;
        let matches = self.matching_occurrences(dataset, id);
        if matches.len() > 1 {
            let references = matches
                .iter()
                .filter_map(|occurrence| occurrence.session.occurrence.as_deref())
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "supplied session {id} occurs {} times; pass --occurrence with one of: {references}",
                matches.len()
            );
        }
        if !dataset.identity_coverage_complete {
            if matches.is_empty() {
                bail!(
                    "supplied input discovery is incomplete; session {id} was not reached, which does not establish that it is absent"
                );
            }
            bail!(
                "supplied input discovery is incomplete; cannot prove that session {id} is unique; pass --occurrence from a complete list row"
            );
        }
        Ok(matches.first().map(|occurrence| occurrence.session.clone()))
    }

    fn locate_occurrence(&self, occurrence: &str) -> Result<Option<Session>> {
        let dataset = self.dataset()?;
        Ok(dataset
            .occurrences
            .iter()
            .find(|candidate| candidate.session.occurrence.as_deref() == Some(occurrence))
            .map(|candidate| candidate.session.clone()))
    }

    fn transcript(&self, session: &Session, tail: usize) -> Result<Transcript> {
        let transcript = self.build_transcript(session, tail)?;
        check_output_bytes(&transcript, self.options.output_bytes)?;
        Ok(transcript)
    }

    fn transcript_unbudgeted(&self, session: &Session, tail: usize) -> Result<Transcript> {
        self.build_transcript(session, tail)
    }

    fn lineage(&self, _session: &Session) -> Result<Lineage> {
        Ok(Lineage::default())
    }
}

#[derive(Clone)]
struct InputOccurrence {
    session: Session,
    turns: Vec<Turn>,
    artifacts: Vec<ArtifactReference>,
    graph: Option<ConversationGraph>,
    evidence: ReadEvidence,
    terminal: Option<TerminalObservation>,
    trailing_record: Option<crate::model::TrailingRecord>,
    notes: Vec<String>,
    format: String,
    member: String,
    ordinal: usize,
    collection_gaps: usize,
}

struct InputDataset {
    occurrences: Vec<InputOccurrence>,
    artifacts: Vec<ArtifactReference>,
    observation: String,
    diagnostics: Vec<String>,
    scanned: usize,
    scan_truncated: bool,
    /// Every native ID in the collection was read: nothing was truncated and
    /// no gap can cover a record whose ID went unread. A collection can be
    /// incomplete and still complete for ID resolution.
    identity_coverage_complete: bool,
}

#[derive(Clone)]
struct AssociatedReport {
    member: String,
    backing: Option<String>,
    originating: Option<String>,
    origin_message: Option<String>,
    reference: ArtifactReference,
    part: ContentPart,
}

fn input_transcript(occurrence: &InputOccurrence, tail: usize) -> Result<Transcript> {
    let mut turns = occurrence.turns.clone();
    let total = turns.len();
    for (ordinal, turn) in turns.iter_mut().enumerate() {
        turn.ordinal = ordinal;
    }
    if total > tail {
        turns.drain(..total - tail);
    }
    let text_count = turns
        .iter()
        .filter(|turn| matches!(turn.kind, TurnKind::Operator | TurnKind::Assistant))
        .count();
    let gap_count = occurrence
        .evidence
        .gaps
        .len()
        .max(occurrence.collection_gaps);
    let empty_reason = if text_count > 0 {
        None
    } else if tail == 0 {
        Some(EmptyTextTailReason::ZeroRequestedTail)
    } else if occurrence.turns.is_empty() && gap_count == 0 {
        Some(EmptyTextTailReason::EmptyCompleteProjection)
    } else {
        Some(EmptyTextTailReason::NoOperatorAssistantTextInRead)
    };
    let truncation = Truncation {
        window: Truncation::window(turns.len(), total, tail),
        range: None,
        source: (gap_count > 0)
            .then_some(SourceBound::InputCoverage { gaps: gap_count })
            .into_iter()
            .collect(),
    };
    let notes = occurrence.notes.clone();
    let mut transcript = Transcript::with_evidence(
        occurrence.session.clone(),
        turns,
        truncation,
        TranscriptEvidence {
            read: Some(occurrence.evidence.clone()),
            terminal: occurrence.terminal.clone(),
            text_tail: Some(TextTailEvidence {
                requested: tail,
                returned: text_count,
                empty_reason,
            }),
        },
        occurrence.trailing_record.clone(),
        notes,
    );
    transcript.artifacts = occurrence.artifacts.clone();
    transcript.graph = occurrence.graph.clone();
    Ok(transcript)
}

fn load_dataset(options: &InputOptions) -> Result<InputDataset> {
    if options.format == InputFormat::Cos {
        return cos::load(options);
    }
    let budget = Budget::new(options);
    let mut occurrences = Vec::new();
    let mut diagnostics = Vec::new();
    let mut associated_reports = Vec::new();
    let mut observation_parts = Vec::new();
    let mut collection_gaps = Vec::new();
    let mut discovery_incomplete = false;
    let mut scanned = 0;
    let mut scan_truncated = false;
    for path in &options.paths {
        let symlink_meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                bail!("input path does not exist: {}", path.display());
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect input path {}", path.display()));
            }
        };
        if symlink_meta.file_type().is_symlink() {
            bail!("supplied input path is a symlink: {}", path.display());
        }
        if !path.exists() {
            bail!("input path does not exist: {}", path.display());
        }
        if path.is_dir() {
            scan_directory(
                path,
                options,
                &budget,
                &mut occurrences,
                &mut diagnostics,
                &mut associated_reports,
                &mut observation_parts,
                &mut collection_gaps,
                &mut scanned,
                &mut scan_truncated,
                &mut discovery_incomplete,
            )?;
        } else {
            #[cfg(feature = "zip")]
            {
                if is_zip_path(path, &budget)? {
                    scan_zip(
                        path,
                        options,
                        &budget,
                        &mut occurrences,
                        &mut diagnostics,
                        &mut associated_reports,
                        &mut observation_parts,
                        &mut collection_gaps,
                        &mut scanned,
                        &mut scan_truncated,
                        &mut discovery_incomplete,
                    )?;
                } else {
                    scan_plain_file(
                        path,
                        options,
                        &budget,
                        &mut occurrences,
                        &mut diagnostics,
                        &mut observation_parts,
                        &mut scanned,
                        &mut scan_truncated,
                        &mut discovery_incomplete,
                        &mut collection_gaps,
                    )?;
                }
            }
            #[cfg(not(feature = "zip"))]
            {
                scan_plain_file(
                    path,
                    options,
                    &budget,
                    &mut occurrences,
                    &mut diagnostics,
                    &mut observation_parts,
                    &mut scanned,
                    &mut scan_truncated,
                    &mut discovery_incomplete,
                    &mut collection_gaps,
                )?;
            }
        }
        if budget.exhausted() {
            scan_truncated = true;
            diagnostics.push("input scan or decoded-byte budget exhausted".to_owned());
            break;
        }
    }
    if occurrences.is_empty() && scanned > 0 && diagnostics.is_empty() {
        diagnostics.push(format!(
            "no {} conversation records were recognized",
            options.format.name()
        ));
    }
    if occurrences.is_empty() && scanned == 0 && diagnostics.is_empty() {
        diagnostics.push(format!(
            "no {} conversation records were recognized",
            options.format.name()
        ));
    }
    if !collection_gaps.is_empty() {
        discovery_incomplete = true;
        scan_truncated |= collection_gaps.iter().any(gap_stops_discovery);
        for occurrence in &mut occurrences {
            occurrence.collection_gaps = collection_gaps.len();
            occurrence.notes.push(format!(
                "the supplied input collection has {} member coverage gap(s)",
                collection_gaps.len()
            ));
        }
    }
    attach_associated_reports(&mut occurrences, &mut associated_reports, &mut diagnostics);
    if occurrences.is_empty() && discovery_incomplete {
        bail!(
            "supplied input discovery is incomplete and produced no complete {} conversation records; {}",
            options.format.name(),
            diagnostics.join("; ")
        );
    }
    if occurrences.is_empty() {
        bail!(
            "supplied input contained no recognized {} conversation records; {}",
            options.format.name(),
            diagnostics.join("; ")
        );
    }
    let identity_coverage_complete =
        !scan_truncated && collection_gaps.iter().all(gap_is_identity_safe);
    let observation = observation_revision(&observation_parts);
    for (ordinal, occurrence) in occurrences.iter_mut().enumerate() {
        occurrence.ordinal = ordinal;
        occurrence.session.occurrence = Some(format!(
            "input:v2:{}:{}:{}:{}",
            encode_component(&observation),
            encode_component(&occurrence.format),
            encode_component(&occurrence.member),
            ordinal
        ));
    }
    Ok(InputDataset {
        artifacts: associated_reports
            .iter()
            .map(|report| report.reference.clone())
            .collect(),
        observation,
        occurrences,
        diagnostics,
        scanned,
        scan_truncated,
        identity_coverage_complete,
    })
}

const MISSING_NATIVE_ID: &str = "missing-native-id";

fn gap_stops_discovery(gap: &crate::model::ReadGap) -> bool {
    !matches!(
        gap.reason.as_str(),
        "record-bytes-bound" | "resident-byte-bound" | "member-size-bound" | MISSING_NATIVE_ID
    )
}

/// A record rejected for lacking a native ID was parsed in full, so it cannot
/// hold the ID a lookup asks for. Any other gap may cover an unread ID.
fn gap_is_identity_safe(gap: &crate::model::ReadGap) -> bool {
    gap.reason == MISSING_NATIVE_ID
}

/// The lowercase hex SHA-256 of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(crate) struct NormalizedRecord {
    pub(crate) id: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) started_at: Option<DateTime<Utc>>,
    pub(crate) last_activity_at: Option<DateTime<Utc>>,
    pub(crate) directory: Option<PathBuf>,
    pub(crate) model: Option<Model>,
    pub(crate) metadata: Option<SessionMetadata>,
    pub(crate) turns: Vec<Turn>,
    pub(crate) artifacts: Vec<ArtifactReference>,
    pub(crate) graph: Option<ConversationGraph>,
    pub(crate) notes: Vec<String>,
}

const MAX_GRAPH_NODES: usize = 4096;
const MAX_GRAPH_EDGES: usize = 8192;
const MAX_CANONICAL_PATH: usize = 4096;

#[cfg(unix)]
fn metadata_revision(metadata: &Metadata) -> String {
    format!(
        "input-stat:{}:{}:{}:{}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec()
    )
}

#[cfg(not(unix))]
fn metadata_revision(metadata: &Metadata) -> String {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or((0u64, 0u32), |d| (d.as_secs(), d.subsec_nanos()));
    format!(
        "input-stat:{}:{}:{}",
        metadata.len(),
        modified.0,
        modified.1
    )
}

fn observation_revision(parts: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update((parts.len() as u64).to_le_bytes());
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let prefix = u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ]);
    format!("input-observation-v1:{prefix:016x}:{}", parts.len())
}

fn parse_occurrence(value: &str) -> Result<(String, usize)> {
    let pieces = value.split(':').collect::<Vec<_>>();
    if pieces.len() != 6 || pieces[0] != "input" || pieces[1] != "v2" {
        bail!("invalid occurrence prefix");
    }
    let observation = decode_component(pieces[2])?;
    let ordinal = pieces[5]
        .parse::<usize>()
        .context("occurrence offset is not numeric")?;
    Ok((observation, ordinal))
}

fn encode_component(value: &str) -> String {
    value
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn decode_component(value: &str) -> Result<String> {
    if !value.len().is_multiple_of(2) {
        bail!("occurrence source revision is not hex encoded");
    }
    let bytes = (0..value.len())
        .step_by(2)
        .map(|index| {
            u8::from_str_radix(&value[index..index + 2], 16)
                .context("occurrence source revision is not hex encoded")
        })
        .collect::<Result<Vec<_>>>()?;
    String::from_utf8(bytes).context("occurrence source revision is not UTF-8")
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use container::{
        read_directory_json, read_directory_value, read_member_bytes, scan_directory_report,
        scan_file, DirectoryMember,
    };
    #[cfg(feature = "zip")]
    use zip_container::preflight_zip;

    #[test]
    fn input_readers_refuse_fifos() {
        crate::test_support::with_fifo(
            "input::admission_tests::input_readers_refuse_fifos",
            |path| {
                let options = InputOptions::new(vec![path.to_owned()], InputFormat::Auto);
                let budget = Budget::new(&options);
                let mut occurrences = Vec::new();
                let mut diagnostics = Vec::new();
                let mut gaps = Vec::new();
                let mut scanned = 0;
                let mut truncated = false;
                let mut incomplete = false;
                #[cfg(feature = "zip")]
                assert!(is_zip_path(path, &budget).is_err());
                assert!(cos::refuses_non_regular_file(path, &budget, &options));
                assert!(scan_file(
                    path,
                    None,
                    None,
                    &options,
                    None,
                    &budget,
                    &mut occurrences,
                    &mut diagnostics,
                    &mut scanned,
                    &mut truncated,
                    &mut incomplete,
                    &mut gaps
                )
                .is_err());
                let member = DirectoryMember {
                    name: "record.json".to_owned(),
                    path: path.to_owned(),
                    size: 1,
                    revision: "fixture".to_owned(),
                };
                assert!(read_directory_json(
                    &member,
                    &options,
                    &budget,
                    &mut diagnostics,
                    &mut gaps
                )
                .is_err());
                assert!(read_directory_value(
                    &member,
                    &options,
                    &budget,
                    &mut diagnostics,
                    &mut gaps
                )
                .is_err());
                assert!(scan_directory_report(
                    &member,
                    &options,
                    &budget,
                    &mut Vec::new(),
                    &mut diagnostics,
                    &mut gaps,
                    &mut truncated,
                    &mut incomplete,
                    None
                )
                .is_err());
                #[cfg(feature = "zip")]
                {
                    assert!(preflight_zip(path, &budget).is_err());
                    assert!(scan_zip(
                        path,
                        &options,
                        &budget,
                        &mut occurrences,
                        &mut diagnostics,
                        &mut Vec::new(),
                        &mut Vec::new(),
                        &mut gaps,
                        &mut scanned,
                        &mut truncated,
                        &mut incomplete
                    )
                    .is_err());
                }
            },
        );
    }

    #[test]
    fn unix_f64_to_datetime_handles_rounding_negative_and_millis() {
        assert_eq!(
            unix_f64_to_datetime(1.999_999_999_9),
            DateTime::from_timestamp(2, 0)
        );
        assert_eq!(
            unix_f64_to_datetime(-1.5),
            DateTime::from_timestamp(-2, 500_000_000)
        );
        assert_eq!(
            unix_f64_to_datetime(-0.25),
            DateTime::from_timestamp(-1, 750_000_000)
        );
        assert_eq!(
            unix_f64_to_datetime(-0.000_000_000_1),
            DateTime::from_timestamp(0, 0)
        );
        assert_eq!(
            unix_f64_to_datetime(1_765_000_015_500.0),
            DateTime::from_timestamp(1_765_000_015, 500_000_000)
        );
        assert_eq!(unix_f64_to_datetime(f64::NAN), None);
        assert_eq!(unix_f64_to_datetime(f64::INFINITY), None);
        assert_eq!(unix_f64_to_datetime(1e30), None);
    }

    #[test]
    fn observation_revision_is_deterministic_and_length_delimited() {
        let a = observation_revision(&["ab".to_owned(), "c".to_owned()]);
        let b = observation_revision(&["a".to_owned(), "bc".to_owned()]);
        assert_eq!(a, observation_revision(&["ab".to_owned(), "c".to_owned()]));
        assert!(a.starts_with("input-observation-v1:"));
        assert!(a.ends_with(":2"));
        assert_ne!(a, b);
    }

    #[cfg(unix)]
    #[test]
    fn load_dataset_refuses_broken_symlink_as_symlink() {
        let temp = tempfile::TempDir::new().unwrap();
        let broken = temp.path().join("broken.json");
        std::os::unix::fs::symlink(temp.path().join("does-not-exist.json"), &broken).unwrap();
        let options = InputOptions::new(vec![broken], InputFormat::Auto);
        let err = load_dataset(&options)
            .err()
            .expect("expected symlink refusal");
        assert!(
            format!("{err:#}").contains("symlink"),
            "expected symlink refusal, got: {err:#}"
        );
    }

    #[test]
    fn read_member_bytes_rejects_spoofed_size_when_verify_end_is_true() {
        let payload = b"0123456789extra";
        let options = InputOptions::new(vec![], InputFormat::Auto);
        let budget = Budget::new(&options);
        let mut diagnostics = Vec::new();
        let mut gaps = Vec::new();
        let mut cursor = io::Cursor::new(payload.as_slice());
        let result = read_member_bytes(
            &mut cursor,
            "spoof.json",
            10,
            &options,
            &budget,
            &mut diagnostics,
            &mut gaps,
            options.record_bytes,
            true,
        )
        .unwrap();
        assert!(result.is_none());
        assert!(gaps.iter().any(|g| g.reason == "member-size-mismatch"));
    }

    #[test]
    fn scan_directory_non_manifest_populates_location_member() {
        let temp = tempfile::TempDir::new().unwrap();
        let conv_path = temp.path().join("conversations.json");
        fs::write(
            &conv_path,
            r#"[{"id":"conv-dir-1","title":"Dir Test","current_node":"n1","mapping":{"n1":{"id":"n1","parent":null,"children":[],"message":{"id":"n1","author":{"role":"user"},"content":{"content_type":"text","parts":["hi"]}}}}}]"#,
        )
        .unwrap();
        let options = InputOptions::new(vec![temp.path().to_path_buf()], InputFormat::Openai);
        let dataset = load_dataset(&options).unwrap();
        assert_eq!(dataset.occurrences.len(), 1);
        assert_eq!(
            dataset.occurrences[0]
                .session
                .source
                .location
                .as_ref()
                .and_then(|loc| loc.member.as_deref()),
            Some("conversations.json")
        );
    }
}
