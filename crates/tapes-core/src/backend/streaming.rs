use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{session_file_path, time_range, timestamp, HEAD_PROBE_BYTES, HEAD_PROBE_MAX_BYTES};
use crate::model::{
    ByteSpan, ReadEvidence, ReadGap, ReadRange, ReadRangeKind, Session, SourceBound,
    TerminalObservation, TrailingRecord, Transcript, Truncation, Turn,
};
use agent_tapes_discovery::NativeSession;

/// The longest single record a whole-recording read decodes. A longer record
/// is skipped to its end and reported as a gap, so one runaway line cannot
/// hold the file in memory.
pub const FULL_RECORD_BYTES: u64 = 64 * 1024 * 1024;
/// The shortest recording a whole read decodes ahead of handing its records
/// over, its lines decoded at once; a shorter one is not worth the threads.
const DECODE_AHEAD_BYTES: u64 = 32 * 1024 * 1024;
/// The bytes of lines a read decoding ahead holds at once.
const DECODE_BATCH_BYTES: usize = 8 * 1024 * 1024;

pub(crate) struct Jsonl {
    pub values: Vec<Value>,
    /// Absolute byte span for each decoded value, aligned with `values`.
    pub spans: Vec<ByteSpan>,
    pub skipped: usize,
    pub truncated: bool,
    pub source_length: u64,
    pub read_start: u64,
    pub read_end: u64,
    pub configured_bound: u64,
    pub source_revision: String,
    pub gaps: Vec<ReadGap>,
}

/// A JSONL recording seen through two bounded windows. The tail holds the
/// newest content and decides truncation. The head holds what every harness
/// writes first, its session header, which a bounded tail loses on a large
/// file. Neither window grows with the file.
pub(crate) struct Recording {
    pub head: Vec<Value>,
    pub head_spans: Vec<ByteSpan>,
    pub head_read_end: u64,
    pub head_gaps: Vec<ReadGap>,
    pub tail: Jsonl,
}

/// The bounded opening probe's decoded records, successful spans, physical
/// read end, and parsing gaps.
#[derive(Default)]
pub(crate) struct HeadJsonl {
    pub values: Vec<Value>,
    pub spans: Vec<ByteSpan>,
    pub read_end: u64,
    pub gaps: Vec<ReadGap>,
}

impl Recording {
    /// The file's first records: the head probe when the tail is truncated,
    /// the tail itself when it is the whole file. Header facts read from here
    /// follow the same rule a scoped listing's cheap probe uses, so a session
    /// the probe places outside a scope is one the full parse places there
    /// too, and skipping it can never lose it.
    pub fn opening(&self) -> &[Value] {
        if self.tail.truncated {
            &self.head
        } else {
            &self.tail.values
        }
    }

    /// The earliest and latest recorded timestamps across both windows. The
    /// start comes from the head whenever its records carry one, so a
    /// truncated tail never advances a session's start to its first retained
    /// record. The end comes from the tail, which is the end of the file.
    pub fn time_range(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        match (time_range(&self.head), time_range(&self.tail.values)) {
            (Some((head_start, head_end)), Some((tail_start, tail_end))) => {
                Some((head_start.min(tail_start), head_end.max(tail_end)))
            }
            (head, tail) => head.or(tail),
        }
    }

    /// Whether the start is only the earliest record reached: the file is
    /// past the tail bound and its opening carried no timestamp, so the
    /// recorded start is behind the bound and unknown.
    pub fn start_uncertain(&self) -> bool {
        self.tail.truncated && time_range(&self.head).is_none()
    }
}

/// Nonblocking open prevents a replaced path from waiting for a FIFO writer.
/// Only a regular opened descriptor can supply recording bytes.
pub(crate) fn open_regular_file(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if metadata.is_dir() {
        return Err(std::io::Error::from_raw_os_error(libc::EISDIR));
    }
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "recording source is not a regular file",
        ));
    }
    Ok(file)
}

pub(crate) fn validate_native_identity(
    value: &Value,
    harness: &str,
    expected: &str,
) -> Result<bool> {
    let expected = if harness == "claude" {
        expected
            .split_once("::")
            .map_or(expected, |(parent, _)| parent)
    } else {
        expected
    };
    let id = match harness {
        "claude" => value.get("sessionId"),
        "codex" if value["type"] == "session_meta" => Some(&value["payload"]["id"]),
        "pi" if value["type"] == "session" => Some(&value["id"]),
        _ => None,
    };
    if let Some(id) = id {
        if id.as_str() != Some(expected) {
            anyhow::bail!("{harness} recording contains a different or invalid native session ID");
        }
        return Ok(true);
    }
    Ok(false)
}

/// How many fork origins one recording's identity check remembers. A deeper
/// chain's next copied `session_meta` is a conflict, which keeps the check's
/// memory bounded on a recording of any size.
const MAX_FORK_ORIGINS: usize = 64;

/// The identity check across one recording's records in file order.
///
/// A forked Codex rollout copies its origin's history, `session_meta`
/// included. The first `session_meta` is the rollout's identity; a later one
/// whose id is the `forked_from_id` of a record already accepted is inherited
/// fork history. It claims no identity. Any other differing id is a conflict.
pub(crate) struct NativeIdentity<'a> {
    harness: &'a str,
    expected: &'a str,
    origins: Vec<String>,
}

impl<'a> NativeIdentity<'a> {
    pub(crate) fn new(harness: &'a str, expected: &'a str) -> Self {
        Self {
            harness,
            expected,
            origins: Vec::new(),
        }
    }

    /// Whether `value` is an inherited `session_meta`, noting the origin it or
    /// any other `session_meta` declares for the records after it.
    pub(crate) fn inherited(&mut self, value: &Value) -> bool {
        if self.harness != "codex" || value["type"] != "session_meta" {
            return false;
        }
        let payload = &value["payload"];
        let inherited = payload["id"]
            .as_str()
            .is_some_and(|id| id != self.expected && self.origins.iter().any(|known| known == id));
        if let Some(origin) = payload["forked_from_id"].as_str() {
            if self.origins.len() < MAX_FORK_ORIGINS
                && !self.origins.iter().any(|known| known == origin)
            {
                self.origins.push(origin.to_owned());
            }
        }
        inherited
    }

    /// [`validate_native_identity`] for the next record in file order.
    pub(crate) fn check(&mut self, value: &Value) -> Result<bool> {
        if self.inherited(value) {
            return Ok(false);
        }
        validate_native_identity(value, self.harness, self.expected)
    }
}

pub(super) fn validate_discovered_identity(values: &[Value], native: &NativeSession) -> Result<()> {
    let mut identified = false;
    let mut identity = NativeIdentity::new(native.harness().as_str(), native.id());
    for value in values {
        identified |= identity.check(value)?;
    }
    if native.identity_basis() == Some(agent_tapes_discovery::IdentityBasis::Header) && !identified
    {
        anyhow::bail!("recording has no selected native identity evidence");
    }
    Ok(())
}

pub(crate) fn validate_recording_identity(
    recording: &Recording,
    harness: &str,
    expected: &str,
) -> Result<()> {
    let mut identity = NativeIdentity::new(harness, expected);
    for value in recording.opening().iter().chain(&recording.tail.values) {
        identity.check(value)?;
    }
    Ok(())
}

/// How many whole reads a recording that keeps changing under them gets.
const RECORDING_READ_ATTEMPTS: usize = 3;

/// A whole read saw its recording change between its first and last look.
#[derive(Debug)]
struct ChangedDuringRead;

impl std::fmt::Display for ChangedDuringRead {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("recording source changed during the read; restart without a cursor")
    }
}

impl std::error::Error for ChangedDuringRead {}

/// Read `path`'s bounded tail, and its head when the tail is truncated, as
/// one snapshot. A recording a live session appends to mid-read is read
/// again from the start, up to [`RECORDING_READ_ATTEMPTS`] times.
pub(crate) fn read_recording(path: &Path, read_bytes: u64) -> Result<Recording> {
    for _ in 1..RECORDING_READ_ATTEMPTS {
        match read_recording_once(path, read_bytes) {
            Err(error) if error.is::<ChangedDuringRead>() => {}
            result => return result,
        }
    }
    read_recording_once(path, read_bytes)
}

fn read_recording_once(path: &Path, read_bytes: u64) -> Result<Recording> {
    let mut file =
        open_regular_file(path).with_context(|| format!("failed to open {}", path.display()))?;
    let metadata = file.metadata()?;
    let tail = read_jsonl_from(&mut file, &metadata, read_bytes)?;
    let head = if tail.truncated {
        head_jsonl_from(&mut file, tail.source_length)?
    } else {
        HeadJsonl::default()
    };
    let after = file.metadata()?;
    if !same_source(&metadata, &after) {
        return Err(ChangedDuringRead.into());
    }
    Ok(Recording {
        head: head.values,
        head_spans: head.spans,
        head_read_end: head.read_end,
        head_gaps: head.gaps,
        tail,
    })
}

/// How much of a recording's start a first-prompt read takes.
const FIRST_PROMPT_BYTES: u64 = HEAD_PROBE_MAX_BYTES;

/// The launch marker each session's first prompt opens with, read from its
/// recording file as [`first_prompt_in_file`] reads it. `None` for a session
/// with no recording file.
pub(crate) fn file_first_prompt_markers(
    sessions: &[&Session],
    harness: &str,
    prompt: impl Fn(&Value) -> Option<String>,
) -> Vec<Option<Result<crate::launch_parent::LaunchMarker>>> {
    sessions
        .iter()
        .map(|session| {
            let path = session_file_path(session)?;
            Some(
                first_prompt_in_file(path, harness, &session.id, &prompt)
                    .map(|record| marker_of(record.as_ref(), &prompt)),
            )
        })
        .collect()
}

/// The launch marker of a first prompt record `first_prompt` found.
pub(crate) fn marker_of(
    record: Option<&Value>,
    prompt: impl Fn(&Value) -> Option<String>,
) -> crate::launch_parent::LaunchMarker {
    record
        .and_then(prompt)
        .map_or(crate::launch_parent::LaunchMarker::Absent, |text| {
            crate::launch_parent::LaunchMarker::read(&text)
        })
}

/// A recording's first prompt record. `prompt` is the text of a record that
/// is a user message. The opening answers when it holds the first prompt, or
/// holds the whole recording; otherwise [`first_prompt_in_file`] reads on.
pub(crate) fn first_prompt(
    recording: &Recording,
    path: &Path,
    harness: &str,
    expected: &str,
    prompt: impl Fn(&Value) -> Option<String>,
) -> Result<Option<Value>> {
    use crate::launch_parent::is_prompt;
    if let Some(record) = recording
        .opening()
        .iter()
        .find(|value| prompt(value).is_some_and(|text| is_prompt(&text)))
    {
        return Ok(Some(record.clone()));
    }
    if !recording.tail.truncated {
        return Ok(None);
    }
    first_prompt_in_file(path, harness, expected, prompt)
}

/// A recording file's first prompt record, read record by record from the
/// start through its first MiB, with each record's identity checked as an
/// opening's are. A final line without a trailing newline is whole where the
/// read reached the file's end, and a fragment where the bound cut it.
/// `None` when no prompt lies within that bound.
pub(crate) fn first_prompt_in_file(
    path: &Path,
    harness: &str,
    expected: &str,
    prompt: impl Fn(&Value) -> Option<String>,
) -> Result<Option<Value>> {
    use crate::launch_parent::is_prompt;
    let file =
        open_regular_file(path).with_context(|| format!("failed to open {}", path.display()))?;
    let source_length = file.metadata()?.len();
    let mut reader = BufReader::new(file.take(FIRST_PROMPT_BYTES));
    let mut line = Vec::new();
    let mut consumed = 0;
    let mut identity = NativeIdentity::new(harness, expected);
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)? as u64;
        consumed += read;
        let cut = line.last() != Some(&b'\n')
            && consumed >= FIRST_PROMPT_BYTES
            && consumed < source_length;
        if read == 0 || cut {
            return Ok(None);
        }
        let Ok(value) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        identity.check(&value)?;
        if prompt(&value).is_some_and(|text| is_prompt(&text)) {
            return Ok(Some(value));
        }
    }
}

/// What a whole-recording read's `source_length` counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamCoordinates {
    /// Bytes of a recording file.
    FileBytes,
    /// An OpenCode session's message rows, oldest first.
    OpenCodeMessages,
}

impl StreamCoordinates {
    pub fn domain(self) -> &'static str {
        match self {
            Self::FileBytes => "file-byte-range",
            Self::OpenCodeMessages => "opencode-message",
        }
    }

    /// The source length in words, for human output.
    pub fn describe(self, length: u64) -> String {
        match self {
            Self::FileBytes => format!("source length {length} bytes"),
            Self::OpenCodeMessages => format!("{length} messages"),
        }
    }
}

/// What a whole-recording read established beside the turns it streamed.
pub struct StreamedTranscript {
    pub coordinates: StreamCoordinates,
    /// The source length observed when the read opened. The read stops there;
    /// anything appended later belongs to the next read.
    pub source_length: u64,
    /// Bounds the reader reached inside the records it read, such as turn
    /// text a store projection cut. A whole read reaches no record-count bound.
    pub source_bounds: Vec<SourceBound>,
    /// The source revision observed when the read opened, which every record
    /// reference names. A replay of this read names it too.
    pub source_revision: Option<String>,
    /// Internal hash of the observed file prefix used by same-process replays.
    pub(crate) source_prefix_sha256: Option<[u8; 32]>,
    /// Records that could not be decoded: malformed, or longer than
    /// [`FULL_RECORD_BYTES`]. Each lies in a gap; an OpenCode message
    /// position is one gap however many of its records are unreadable.
    pub skipped: usize,
    pub gaps: Vec<ReadGap>,
    pub trailing_record: Option<TrailingRecord>,
    /// The newest terminal observation the recording holds, where the harness
    /// records one.
    pub terminal: Option<TerminalObservation>,
    pub notes: Vec<String>,
    /// The records that produced no turn, where the reader counts them.
    pub unmapped: Option<crate::model::UnmappedRecords>,
    /// Records the read met that carry usage-shaped fields no counter reads,
    /// for a reader whose session figure is not recomputed from the records
    /// themselves. A reader that sums its records counts them in the session.
    pub unrecognized_usage: usize,
    /// The kinds the harness's records can evidence, set by whoever knows
    /// which backend streamed the read.
    pub kinds: Option<crate::model::KindDeclaration>,
    /// The session's accounting folded from the same records as the turns,
    /// for a backend that folds it while it streams.
    pub(crate) folded: Option<Box<FoldedSession>>,
    /// The stamps of the turns the read handed over, in order, which
    /// working stretches are cut from. Kept only for a read asked for its
    /// timeline.
    pub(crate) turn_times: Vec<DateTime<Utc>>,
    /// Every request the read counted, as its backend's span read places
    /// them, for a read asked for its timeline by a backend that counts
    /// while it streams.
    pub(crate) requests: Option<crate::span::RequestTimeline>,
    /// Why a read asked for its timeline holds none: it outgrew a bound.
    pub(crate) timeline_withheld: Option<&'static str>,
    /// The places the read showed the session working, for a backend whose
    /// records name any.
    pub(crate) locations: Option<crate::model::SessionLocations>,
}

/// What a whole read keeps beside the turns it hands over.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamOptions {
    /// Keep the request timeline and the turns' stamps, which
    /// [`crate::usage::timeline`] and [`crate::usage::stretches`] answer
    /// from. A read without it keeps neither.
    pub timeline: bool,
}

/// The most turn stamps a read keeps for its working stretches. A read that
/// hands over more timed turns withholds its timeline.
pub const MAX_TIMELINE_TURNS: usize = 1_000_000;

/// Why a read asked for its timeline holds none: it handed over more timed
/// turns than it keeps stamps for.
pub const TIMELINE_TURNS_WITHHELD: &str =
    "the read handed over more timed turns than a timeline keeps stamps for (1000000)";

/// The stamps of the turns a read hands over, kept within
/// [`MAX_TIMELINE_TURNS`] when the read was asked for its timeline.
pub(crate) struct TurnStamps {
    stamps: Vec<DateTime<Utc>>,
    keep: bool,
    withheld: bool,
}

impl TurnStamps {
    pub(crate) fn new(options: StreamOptions) -> Self {
        Self {
            stamps: Vec::new(),
            keep: options.timeline,
            withheld: false,
        }
    }

    fn push(&mut self, ts: DateTime<Utc>) {
        if !self.keep {
            return;
        }
        if self.stamps.len() < MAX_TIMELINE_TURNS {
            self.stamps.push(ts);
        } else {
            self.keep = false;
            self.withheld = true;
            self.stamps = Vec::new();
        }
    }

    /// The stamps, the timeline and the reason either was withheld, from
    /// these stamps and what the read's placer kept.
    pub(crate) fn finish(
        self,
        placed: std::result::Result<Option<crate::span::RequestTimeline>, &'static str>,
    ) -> (
        Vec<DateTime<Utc>>,
        Option<crate::span::RequestTimeline>,
        Option<&'static str>,
    ) {
        match placed {
            Err(reason) => (Vec::new(), None, Some(reason)),
            Ok(_) if self.withheld => (Vec::new(), None, Some(TIMELINE_TURNS_WITHHELD)),
            Ok(timeline) => (self.stamps, timeline, None),
        }
    }
}

/// The session with `count` unreadable records noted: a record that did not
/// decode may have carried consumption the figure does not show.
pub(crate) fn with_unreadable_records(mut session: Session, count: usize) -> Session {
    if count > 0 {
        session
            .usage_detail
            .get_or_insert_with(Default::default)
            .measurement_completeness
            .qualify_all(crate::measurement::MeasurementReason::UnreadableRecord);
    }
    session
}

/// `turn`, recording the stamp of each turn it hands over into `times`.
pub(crate) fn timed<'a>(
    times: &'a mut TurnStamps,
    turn: &'a mut dyn FnMut(Turn) -> Result<()>,
) -> impl FnMut(Turn) -> Result<()> + 'a {
    move |handed: Turn| {
        if let Some(ts) = handed.ts {
            times.push(ts);
        }
        turn(handed)
    }
}

/// The session a read's records state, and the session the read was asked
/// about, which it answers for and no other.
pub(crate) struct FoldedSession {
    pub(crate) asked: Session,
    pub(crate) whole: Session,
}

impl StreamedTranscript {
    /// The session `stream_session` answers for `session`, when this read
    /// folded it from its own records.
    pub(crate) fn folded_for(&self, session: &Session) -> Option<Session> {
        self.folded
            .as_deref()
            .filter(|folded| folded.asked == *session)
            .map(|folded| folded.whole.clone())
    }
}

/// A pinned read found its file replaced, shortened, or rewritten within the
/// pinned prefix: the source is no longer the one the pin observed.
#[derive(Debug)]
pub struct SourceChanged(pub &'static str);

impl std::fmt::Display for SourceChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for SourceChanged {}

impl StreamedTranscript {
    /// A replay pin rebuilt from a recorded file read: its length, revision,
    /// and prefix SHA-256. Replaying it reads exactly those bytes and refuses
    /// with [`SourceChanged`] when they are no longer there.
    pub fn frozen(source_length: u64, source_revision: String, prefix_sha256: [u8; 32]) -> Self {
        Self {
            coordinates: StreamCoordinates::FileBytes,
            source_length,
            source_bounds: Vec::new(),
            source_revision: Some(source_revision),
            source_prefix_sha256: Some(prefix_sha256),
            skipped: 0,
            gaps: Vec::new(),
            trailing_record: None,
            terminal: None,
            notes: Vec::new(),
            unmapped: None,
            unrecognized_usage: 0,
            kinds: None,
            folded: None,
            turn_times: Vec::new(),
            timeline_withheld: None,
            requests: None,
            locations: None,
        }
    }

    /// Where a replay of this file read stops, and the revision it reports.
    pub(crate) fn pin(&self) -> Result<ReadPin<'_>> {
        let revision = self
            .source_revision
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("the earlier read names no file revision to replay"))?;
        Ok(ReadPin {
            length: self.source_length,
            revision,
            prefix_sha256: self.source_prefix_sha256.as_ref(),
        })
    }

    /// The read evidence of a whole-recording read: one range from the start
    /// of the source to the length observed at open, in the read's own
    /// coordinates, marked by the `full` projection option. Record spans are
    /// not collected here; a streamed turn's `record_ref` carries its own.
    pub fn read_evidence(&self, producer: Option<String>) -> ReadEvidence {
        ReadEvidence {
            source_length: self.source_length,
            configured_bound: self.source_length,
            coordinate_domain: self.coordinates.domain().to_owned(),
            source_revision: self.source_revision.clone(),
            source_prefix_digest: self
                .source_prefix_sha256
                .map(|digest| crate::model::SourcePrefixDigest::sha256(digest, self.source_length)),
            source_prefix_sha256: self.source_prefix_sha256,
            producer,
            projection: crate::model::SESSION_SCHEMA.to_owned(),
            projection_options: vec!["full".to_owned()],
            observed_at: Utc::now(),
            ranges: vec![ReadRange {
                kind: ReadRangeKind::Tail,
                span: ByteSpan {
                    start: 0,
                    end: self.source_length,
                },
            }],
            records: Vec::new(),
            context_records: Vec::new(),
            gaps: self.gaps.clone(),
            unmapped: self.unmapped.clone(),
            record_sha256: Vec::new(),
            reader: Some(crate::reader::identity()),
        }
    }

    /// The transcript a whole-recording read closes with: its read evidence,
    /// source bounds, terminal observation, trailing record, and notes around
    /// the `turns` a consumer kept, under the turn `window` it applied.
    pub fn transcript(
        &self,
        session: Session,
        turns: Vec<Turn>,
        window: Option<crate::model::TurnWindow>,
    ) -> Transcript {
        let mut notes = skipped_records_note(self.skipped)
            .into_iter()
            .collect::<Vec<_>>();
        notes.extend(self.notes.iter().cloned());
        let read = self.read_evidence(session.source.producer.clone());
        let mut transcript = Transcript::new(
            session,
            turns,
            Truncation {
                window,
                range: None,
                source: self.source_bounds.clone(),
            },
            self.trailing_record.clone(),
            notes,
        );
        transcript.read = Some(read);
        transcript.terminal = self.terminal.clone();
        transcript.kinds = self.kinds.clone();
        transcript.locations = self.locations.clone();
        transcript
    }
}

/// Distinct native types an unmapped-record tally names before it counts the
/// rest together, so a recording of arbitrary type strings stays bounded.
const MAX_UNMAPPED_TYPES: usize = 64;
const OTHER_UNMAPPED_TYPES: &str = "(other types)";

/// Counts the records a read decoded and represented as no turn.
#[derive(Default)]
pub(crate) struct UnmappedTally(crate::model::UnmappedRecords);

impl UnmappedTally {
    /// Count one record of `native_type`, left out on purpose when `declined`.
    pub(crate) fn add(&mut self, native_type: String, declined: bool) {
        let counts = if declined {
            &mut self.0.declined
        } else {
            &mut self.0.unrecognized
        };
        let key = if counts.len() < MAX_UNMAPPED_TYPES || counts.contains_key(&native_type) {
            native_type
        } else {
            OTHER_UNMAPPED_TYPES.to_owned()
        };
        *counts.entry(key).or_default() += 1;
    }

    pub(crate) fn finish(self) -> crate::model::UnmappedRecords {
        self.0
    }
}

/// A child's whole-recording read: the child session its records state, and
/// what the read established beside the turns it streamed.
pub struct StreamedChild {
    pub session: Session,
    pub read: StreamedTranscript,
}

/// The note a whole-recording read carries for the records it could not
/// decode, or nothing when it decoded every one.
pub fn skipped_records_note(skipped: usize) -> Option<String> {
    let noun = if skipped == 1 { "record" } else { "records" };
    (skipped > 0).then(|| {
        format!(
            "Skipped {skipped} unreadable {noun}: malformed, or longer than the {} record bound.",
            crate::byte_size::ByteSize::new(FULL_RECORD_BYTES)
        )
    })
}

/// The earliest and latest `timestamp` a stream of records carries.
#[derive(Clone, Copy, Default)]
pub(crate) struct ActivityRange(Option<(DateTime<Utc>, DateTime<Utc>)>);

impl ActivityRange {
    pub(crate) fn observe(&mut self, value: &Value) {
        self.observe_timestamp(timestamp(&value["timestamp"]));
    }

    pub(crate) fn observe_timestamp(&mut self, stamp: Option<DateTime<Utc>>) {
        if let Some(stamp) = stamp {
            self.0 = Some(match self.0 {
                Some((earliest, latest)) => (earliest.min(stamp), latest.max(stamp)),
                None => (stamp, stamp),
            });
        }
    }

    /// Set the session's start and newest activity to the range observed. A
    /// whole read reaches the first record, so the start is never uncertain.
    pub(crate) fn apply(self, session: &mut Session) {
        session.started_at = self.0.map(|(earliest, _)| earliest);
        session.last_activity_at = self.0.map(|(_, latest)| latest);
        session.start_uncertain = false;
    }
}

pub(crate) struct StreamedJsonl {
    pub source_length: u64,
    /// The revision observed at open, or the pinned one on a replay.
    pub revision: String,
    /// The SHA-256 of the bytes a replay is required to repeat.
    pub prefix_sha256: [u8; 32],
    pub skipped: usize,
    pub gaps: Vec<ReadGap>,
    /// The final decoded record and whether it produced turns, which is all a
    /// trailing-record judgment needs from a stream.
    pub last: Option<(Value, bool)>,
}

impl StreamedJsonl {
    /// Where a later pass over the same file stops, and the revision it
    /// reports.
    pub fn pin(&self) -> ReadPin<'_> {
        ReadPin {
            length: self.source_length,
            revision: &self.revision,
            prefix_sha256: Some(&self.prefix_sha256),
        }
    }
}

/// What an earlier pass over a file observed at open: its length, revision,
/// and content hash. A pass pinned to it reads those bytes and names that
/// revision, so every pass hands over identical records.
#[derive(Clone, Copy)]
pub(crate) struct ReadPin<'a> {
    pub(crate) length: u64,
    pub(crate) revision: &'a str,
    pub(crate) prefix_sha256: Option<&'a [u8; 32]>,
}

/// The most blocks a [`DigestReader`] holds for its hashing thread.
const DIGEST_QUEUE: usize = 64;

/// A reader that hashes what it reads on a thread of its own, so the hash
/// costs the read no time.
struct DigestReader<R> {
    inner: R,
    blocks: Option<std::sync::mpsc::SyncSender<Vec<u8>>>,
    hasher: Option<std::thread::JoinHandle<Sha256>>,
}

impl<R> DigestReader<R> {
    fn new(inner: R) -> Self {
        let (blocks, received) = std::sync::mpsc::sync_channel::<Vec<u8>>(DIGEST_QUEUE);
        let hasher = std::thread::spawn(move || {
            let mut digest = Sha256::new();
            for block in received {
                digest.update(&block);
            }
            digest
        });
        Self {
            inner,
            blocks: Some(blocks),
            hasher: Some(hasher),
        }
    }

    /// The SHA-256 of every byte read.
    fn finish(&mut self) -> [u8; 32] {
        drop(self.blocks.take());
        self.hasher
            .take()
            .expect("a digest is finished once")
            .join()
            .expect("the hashing thread does not panic")
            .finalize()
            .into()
    }
}

impl<R: Read> Read for DigestReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buffer)?;
        if read > 0 {
            self.blocks
                .as_ref()
                .expect("a finished digest reads nothing more")
                .send(buffer[..read].to_vec())
                .map_err(std::io::Error::other)?;
        }
        Ok(read)
    }
}

/// Decode every record of a JSONL recording in order, handing each to
/// `record` with its absolute span and the source revision. `record` answers
/// whether the record produced turns. Unpinned, the read stops at the length
/// the file had when it was opened; pinned, at the length the earlier pass
/// observed, reporting that pass's revision. A file replaced, shortened, or
/// changed within the pinned prefix refuses; bytes appended after that prefix
/// are outside this replay and remain allowed.
pub(crate) fn stream_jsonl(
    path: &Path,
    pin: Option<ReadPin<'_>>,
    record: impl FnMut(&Value, ByteSpan, &str) -> Result<bool>,
) -> Result<StreamedJsonl> {
    stream_jsonl_within(path, FULL_RECORD_BYTES, pin, record, |_| {})
}

/// Decode a JSONL recording while notifying an observer when malformed or
/// oversized records create a source gap. The ordinary reader keeps its
/// existing callback contract; accounting observers opt into this form so a
/// gap can invalidate model context before later observations.
pub(crate) fn stream_jsonl_with_gaps(
    path: &Path,
    pin: Option<ReadPin<'_>>,
    record: impl FnMut(&Value, ByteSpan, &str) -> Result<bool>,
    gap: impl FnMut(&ReadGap),
) -> Result<StreamedJsonl> {
    stream_jsonl_within(path, FULL_RECORD_BYTES, pin, record, gap)
}

/// The pin a whole-recording read starts from: none for a first read, the
/// earlier read's for a replay.
pub(crate) fn replay_pin(replay: Option<&StreamedTranscript>) -> Result<Option<ReadPin<'_>>> {
    replay.map(StreamedTranscript::pin).transpose()
}

/// As [`stream_jsonl`], decoding only the lines `wanted` accepts. `wanted`
/// sees every line's bytes, in order, and may read what it needs from them
/// itself. A line it rejects is neither decoded nor reported, whether or not
/// it is valid JSON, so it raises no gap and counts no skipped record; the
/// pass still reads and digests every byte, and a pin names the same bytes it
/// would for the full decode.
pub(crate) fn stream_jsonl_matching(
    path: &Path,
    pin: Option<ReadPin<'_>>,
    mut wanted: impl FnMut(&[u8]) -> bool,
    record: impl FnMut(&Value, ByteSpan, &str) -> Result<bool>,
) -> Result<StreamedJsonl> {
    stream_jsonl_wanting(
        path,
        FULL_RECORD_BYTES,
        pin,
        Some(&mut wanted),
        record,
        |_| {},
    )
}

fn stream_jsonl_within(
    path: &Path,
    record_bytes: u64,
    pin: Option<ReadPin<'_>>,
    record: impl FnMut(&Value, ByteSpan, &str) -> Result<bool>,
    gap: impl FnMut(&ReadGap),
) -> Result<StreamedJsonl> {
    stream_jsonl_wanting(path, record_bytes, pin, None, record, gap)
}

/// A line of a batch: its span in the source, and where its bytes lie in
/// the batch, or none for a record too long to keep.
struct BatchLine {
    span: ByteSpan,
    bytes: Option<std::ops::Range<usize>>,
}

/// Whether a line's raw bytes are worth decoding.
type Wanted<'a> = &'a mut dyn FnMut(&[u8]) -> bool;

/// As [`stream_jsonl_matching`], `wanted` absent meaning every line. A
/// recording of at least [`DECODE_AHEAD_BYTES`] whose every line is wanted
/// is read in batches of [`DECODE_BATCH_BYTES`].
fn stream_jsonl_wanting(
    path: &Path,
    record_bytes: u64,
    pin: Option<ReadPin<'_>>,
    wanted: Option<Wanted<'_>>,
    mut record: impl FnMut(&Value, ByteSpan, &str) -> Result<bool>,
    mut gap: impl FnMut(&ReadGap),
) -> Result<StreamedJsonl> {
    let file =
        open_regular_file(path).with_context(|| format!("failed to open {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("failed to inspect {}", path.display()))?;
    let source_length = pin.map_or(metadata.len(), |pin| pin.length);
    if let Some(pin) = pin {
        if metadata.len() < pin.length
            || !pin
                .revision
                .starts_with(&format!("stat:{}:{}:", metadata.dev(), metadata.ino()))
        {
            return Err(
                SourceChanged("recording source was replaced or shortened between reads").into(),
            );
        }
    }
    let revision = pin.map_or_else(|| stat_revision(&metadata), |pin| pin.revision.to_owned());
    crate::counters::streamed_recording();
    let mut reader =
        BufReader::with_capacity(256 * 1024, DigestReader::new(file).take(source_length));
    let mut streamed = StreamedJsonl {
        source_length,
        revision,
        prefix_sha256: [0; 32],
        skipped: 0,
        gaps: Vec::new(),
        last: None,
    };
    let batch_bytes = if wanted.is_none() && source_length >= DECODE_AHEAD_BYTES {
        DECODE_BATCH_BYTES
    } else {
        0
    };
    let decoded = stream_lines(
        &mut reader,
        record_bytes,
        batch_bytes,
        wanted,
        &mut record,
        &mut gap,
        &mut streamed,
    )?;
    crate::counters::decoded(decoded);
    streamed.prefix_sha256 = reader.get_mut().get_mut().finish();
    if let Some(expected) = pin.and_then(|pin| pin.prefix_sha256) {
        if expected != &streamed.prefix_sha256 {
            return Err(SourceChanged("recording source changed between pinned reads").into());
        }
    }
    let after = reader.get_ref().get_ref().inner.metadata()?;
    if after.dev() != metadata.dev() || after.ino() != metadata.ino() || after.len() < source_length
    {
        return Err(
            SourceChanged("recording source was replaced or shortened during the read").into(),
        );
    }
    Ok(streamed)
}

/// Hand each record of `reader` to `record` in order, and each gap to `gap`,
/// keeping both in `streamed`; the bytes decoded come back. With
/// `batch_bytes` past zero, lines are read that many bytes at a time and,
/// every line being wanted, a batch's lines are decoded at once before
/// `record` takes them. An error a later line's read meets surfaces only
/// after every earlier record was taken, as it does read line by line.
fn stream_lines(
    reader: &mut impl BufRead,
    record_bytes: u64,
    batch_bytes: usize,
    mut wanted: Option<Wanted<'_>>,
    record: &mut impl FnMut(&Value, ByteSpan, &str) -> Result<bool>,
    gap: &mut impl FnMut(&ReadGap),
    streamed: &mut StreamedJsonl,
) -> Result<u64> {
    let ahead = wanted.is_none() && batch_bytes > 0;
    let mut batch = Vec::new();
    let mut lines: Vec<BatchLine> = Vec::new();
    let mut offset = 0;
    let mut decoded = 0;
    loop {
        batch.clear();
        lines.clear();
        let mut failure = None;
        loop {
            let start = batch.len();
            let read = match reader.take(record_bytes + 1).read_until(b'\n', &mut batch) {
                Ok(read) => read as u64,
                Err(error) => {
                    failure = Some(anyhow::Error::from(error));
                    break;
                }
            };
            if read == 0 {
                break;
            }
            let mut span = ByteSpan {
                start: offset,
                end: offset + read,
            };
            let bytes = if read > record_bytes && batch.last() != Some(&b'\n') {
                batch.truncate(start);
                match skip_line(reader) {
                    Ok(skipped) => span.end += skipped,
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
                None
            } else {
                Some(start..batch.len())
            };
            lines.push(BatchLine { span, bytes });
            offset = span.end;
            if batch.len() >= batch_bytes {
                break;
            }
        }
        let mut values: Vec<Option<serde_json::Result<Value>>> = if ahead {
            crate::parallel::map(&lines, |line| {
                let content = line_content(&batch, line.bytes.clone()?);
                (!content.iter().all(u8::is_ascii_whitespace))
                    .then(|| serde_json::from_slice::<Value>(content))
            })
        } else {
            Vec::new()
        };
        for (at, line) in lines.iter().enumerate() {
            let span = line.span;
            let Some(bytes) = line.bytes.clone() else {
                streamed.skipped += 1;
                let read_gap = ReadGap {
                    span,
                    reason: "oversized-record".to_owned(),
                };
                gap(&read_gap);
                streamed.gaps.push(read_gap);
                continue;
            };
            let content = line_content(&batch, bytes);
            let accepted = wanted.as_mut().is_none_or(|wanted| wanted(content));
            if accepted && !content.iter().all(u8::is_ascii_whitespace) {
                decoded += content.len() as u64;
                let value = values
                    .get_mut(at)
                    .and_then(Option::take)
                    .unwrap_or_else(|| serde_json::from_slice::<Value>(content));
                match value {
                    Ok(value) => {
                        let produced = record(&value, span, &streamed.revision)?;
                        streamed.last = Some((value, produced));
                    }
                    Err(_) => {
                        streamed.skipped += 1;
                        let read_gap = ReadGap {
                            span,
                            reason: "malformed-record".to_owned(),
                        };
                        gap(&read_gap);
                        streamed.gaps.push(read_gap);
                    }
                }
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        if lines.is_empty() {
            return Ok(decoded);
        }
        // A long record grows the batch; give that memory back rather than
        // carry the largest record's size through the rest of the file.
        if batch.capacity() as u64 > HEAD_PROBE_MAX_BYTES.max(2 * batch_bytes as u64) {
            batch = Vec::new();
        }
    }
}

/// A batch line's bytes without its newline.
fn line_content(batch: &[u8], bytes: std::ops::Range<usize>) -> &[u8] {
    let line = &batch[bytes];
    line.strip_suffix(b"\n").unwrap_or(line)
}

/// Consume through the next newline, or to the end, returning the bytes
/// consumed.
fn skip_line(reader: &mut impl BufRead) -> Result<u64> {
    let mut consumed = 0;
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(consumed);
        }
        if let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
            reader.consume(newline + 1);
            return Ok(consumed + newline as u64 + 1);
        }
        let length = buffer.len();
        reader.consume(length);
        consumed += length as u64;
    }
}

/// The trailing record of a streamed read: the final record, when it produced
/// no turn and its kind is one the harness names.
pub(crate) fn streamed_trailing_record(
    last: Option<&(Value, bool)>,
    known_kind: impl Fn(&Value) -> Option<&'static str>,
) -> Option<TrailingRecord> {
    let (value, produced) = last?;
    if *produced {
        return None;
    }
    Some(TrailingRecord {
        kind: known_kind(value)?.to_owned(),
        timestamp: timestamp(&value["timestamp"]),
    })
}

fn read_jsonl_from(
    file: &mut File,
    metadata: &std::fs::Metadata,
    configured_bound: u64,
) -> Result<Jsonl> {
    read_jsonl_from_length(file, metadata, configured_bound, metadata.len())
}

fn read_jsonl_from_length(
    file: &mut File,
    metadata: &std::fs::Metadata,
    configured_bound: u64,
    source_length: u64,
) -> Result<Jsonl> {
    let truncated = source_length > configured_bound;
    let read_start = source_length.saturating_sub(configured_bound);
    let read_end = source_length;
    let aligned = if read_start == 0 {
        true
    } else {
        file.seek(SeekFrom::Start(read_start - 1))?;
        let mut preceding = [0];
        file.read_exact(&mut preceding)?;
        preceding[0] == b'\n'
    };
    file.seek(SeekFrom::Start(read_start))?;
    let mut bytes = Vec::with_capacity((read_end - read_start) as usize);
    file.take(read_end - read_start).read_to_end(&mut bytes)?;

    let normalized_start = if truncated && !aligned {
        bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |newline| newline + 1)
    } else {
        0
    };
    let (values, spans, skipped, mut gaps) = parse_jsonl_records(
        &bytes[normalized_start..],
        read_start + normalized_start as u64,
    );
    if truncated {
        if read_start > 0 {
            gaps.push(ReadGap {
                span: ByteSpan {
                    start: 0,
                    end: read_start,
                },
                reason: "outside-configured-tail-bound".to_owned(),
            });
        }
        if normalized_start > 0 {
            gaps.push(ReadGap {
                span: ByteSpan {
                    start: read_start,
                    end: read_start + normalized_start as u64,
                },
                reason: "discarded-partial-record".to_owned(),
            });
        }
    }
    Ok(Jsonl {
        values,
        spans,
        skipped,
        truncated,
        source_length,
        read_start,
        read_end,
        configured_bound,
        source_revision: stat_revision(metadata),
        gaps,
    })
}

/// Reopen a bounded recording at the exact revision and source length named
/// by an earlier transcript read. A changed or appended source is refused so
/// usage totals and an opt-in observation suffix cannot silently mix reads.
pub(crate) fn read_recording_at(path: &Path, evidence: &ReadEvidence) -> Result<Recording> {
    let mut file =
        open_regular_file(path).with_context(|| format!("failed to open {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("failed to inspect {}", path.display()))?;
    let expected = evidence
        .source_revision
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("the earlier read names no source revision to replay"))?;
    if metadata.len() != evidence.source_length || stat_revision(&metadata) != expected {
        anyhow::bail!("recording source changed between bounded usage reads");
    }
    let tail = read_jsonl_from_length(
        &mut file,
        &metadata,
        evidence.configured_bound,
        evidence.source_length,
    )?;
    let head = if tail.truncated {
        head_jsonl_from(&mut file, tail.source_length)?
    } else {
        HeadJsonl::default()
    };
    let after = file.metadata()?;
    if !same_source(&metadata, &after) {
        anyhow::bail!("recording source changed during bounded usage replay");
    }
    Ok(Recording {
        head: head.values,
        head_spans: head.spans,
        head_read_end: head.read_end,
        head_gaps: head.gaps,
        tail,
    })
}

fn parse_jsonl_records(
    bytes: &[u8],
    base: u64,
) -> (Vec<Value>, Vec<ByteSpan>, usize, Vec<ReadGap>) {
    let mut values = Vec::new();
    let mut spans = Vec::new();
    let mut gaps = Vec::new();
    let mut skipped = 0;
    let mut offset = 0;
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        let span = ByteSpan {
            start: base + offset,
            end: base + offset + line.len() as u64,
        };
        offset += line.len() as u64;
        let content = line.strip_suffix(b"\n").unwrap_or(line);
        if content.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice(content) {
            Ok(value) => {
                values.push(value);
                spans.push(span);
            }
            Err(_) => {
                skipped += 1;
                gaps.push(ReadGap {
                    span,
                    reason: "malformed-record".to_owned(),
                });
            }
        }
    }
    (values, spans, skipped, gaps)
}

fn same_source(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    before.dev() == after.dev()
        && before.ino() == after.ino()
        && before.len() == after.len()
        && before.mtime() == after.mtime()
        && before.mtime_nsec() == after.mtime_nsec()
        && before.ctime() == after.ctime()
        && before.ctime_nsec() == after.ctime_nsec()
}

pub(crate) fn stat_revision(metadata: &std::fs::Metadata) -> String {
    format!(
        "stat:{}:{}:{}:{}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec()
    )
}

/// Parse the opening of a JSONL file. Every harness writes what it knows
/// about a session at the top. A bounded transcript retains the file's end;
/// its header is established by a separate opening probe.
pub(crate) fn head_jsonl(path: &Path) -> Result<Vec<Value>> {
    let mut file = open_regular_file(path)?;
    let metadata = file.metadata()?;
    Ok(head_jsonl_from(&mut file, metadata.len())?.values)
}

pub(crate) fn head_jsonl_from(file: &mut File, source_length: u64) -> Result<HeadJsonl> {
    file.seek(SeekFrom::Start(0))?;
    // The probe grows only while it holds no complete line, so a store of
    // ordinary files costs one small read each and a file whose first record
    // outgrows the probe costs one larger read rather than a wrong answer.
    let mut bytes = Vec::new();
    let mut window = HEAD_PROBE_BYTES;
    loop {
        let wanted = window - bytes.len() as u64;
        (&mut *file).take(wanted).read_to_end(&mut bytes)?;
        let filled = bytes.len() as u64 == window;
        if !filled || bytes.contains(&b'\n') || window >= HEAD_PROBE_MAX_BYTES {
            break;
        }
        window = HEAD_PROBE_MAX_BYTES;
    }
    // A read that filled the window stopped somewhere inside a line, so the
    // remainder after the last newline is a fragment. A read that came up
    // short of the window, or that took the whole file, reached its end,
    // where a final line without a trailing newline is whole.
    let reached_end = (bytes.len() as u64) < window || bytes.len() as u64 >= source_length;
    let complete = if !reached_end {
        bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(&[][..], |newline| &bytes[..=newline])
    } else {
        &bytes
    };
    let (values, spans, _, gaps) = parse_jsonl_records(complete, 0);
    Ok(HeadJsonl {
        values,
        spans,
        read_end: bytes.len().min(source_length as usize) as u64,
        gaps,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;

    use super::*;

    #[test]
    fn a_streamed_read_reports_malformed_and_oversized_records_and_keeps_the_rest() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
            "../../target/stream-jsonl-{}.jsonl",
            std::process::id()
        ));
        fs::create_dir_all(path.parent().expect("fixture path has a parent")).unwrap();
        let long = format!("{{\"text\":\"{}\"}}", "x".repeat(64));
        fs::write(
            &path,
            format!("{{\"n\":1}}\nnot json\n{long}\n\n{{\"n\":2}}"),
        )
        .unwrap();
        let mut seen = Vec::new();
        let read = stream_jsonl_within(
            &path,
            32,
            None,
            |value, span, _| {
                seen.push((value["n"].as_u64(), span));
                Ok(value["n"] == 2)
            },
            |_| {},
        )
        .unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(
            seen.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            [Some(1), Some(2)]
        );
        assert_eq!(seen[1].1.end, read.source_length);
        assert_eq!(read.skipped, 2);
        assert_eq!(
            read.gaps
                .iter()
                .map(|gap| (gap.reason.as_str(), gap.span.start, gap.span.end))
                .collect::<Vec<_>>(),
            [("malformed-record", 8, 17), ("oversized-record", 17, 93)]
        );
        assert!(read.last.is_some_and(|(_, produced)| produced));
    }

    /// Lines read and decoded a batch at a time reach `record` and `gap`
    /// exactly as lines read one at a time do: the same records, spans and
    /// gaps in the same order, and a read or record error after the same
    /// records, wherever in a batch the error falls.
    #[test]
    fn a_batched_read_takes_the_records_a_line_by_line_read_takes() {
        /// Bytes that fail to read from `fail_at` on.
        struct Failing {
            bytes: Vec<u8>,
            at: usize,
            fail_at: Option<usize>,
        }
        impl Read for Failing {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let end = self.fail_at.unwrap_or(self.bytes.len());
                if self.at == end && self.fail_at.is_some() {
                    return Err(std::io::Error::other("device gone"));
                }
                let read = buffer.len().min(end - self.at);
                buffer[..read].copy_from_slice(&self.bytes[self.at..self.at + read]);
                self.at += read;
                Ok(read)
            }
        }
        #[derive(Debug, PartialEq)]
        struct Taken {
            records: Vec<(String, ByteSpan)>,
            gaps: Vec<ReadGap>,
            skipped: usize,
            last: Option<(Value, bool)>,
            outcome: std::result::Result<u64, String>,
        }
        let read = |bytes: &[u8], fail_at, refuse: Option<u64>, batch_bytes| {
            let mut reader = BufReader::with_capacity(
                16,
                Failing {
                    bytes: bytes.to_vec(),
                    at: 0,
                    fail_at,
                },
            );
            let mut streamed = StreamedJsonl {
                source_length: bytes.len() as u64,
                revision: "fixture".to_owned(),
                prefix_sha256: [0; 32],
                skipped: 0,
                gaps: Vec::new(),
                last: None,
            };
            let mut records = Vec::new();
            let mut gaps = Vec::new();
            let outcome = stream_lines(
                &mut reader,
                32,
                batch_bytes,
                None,
                &mut |value: &Value, span, _: &str| {
                    if refuse.is_some() && value["n"].as_u64() == refuse {
                        anyhow::bail!("record {} refused", value["n"]);
                    }
                    records.push((value.to_string(), span));
                    Ok(value["n"].is_u64())
                },
                &mut |gap: &ReadGap| gaps.push(gap.clone()),
                &mut streamed,
            )
            .map_err(|error| error.to_string());
            assert_eq!(gaps, streamed.gaps);
            Taken {
                records,
                gaps,
                skipped: streamed.skipped,
                last: streamed.last,
                outcome,
            }
        };
        let long = format!("{{\"text\":\"{}\"}}", "x".repeat(40));
        let bytes = format!(
            "{{\"n\":1}}\nnot json\n{long}\n\n  \n{{\"n\":2}}\n{{\"k\":\"v\"}}\n{{\"n\":3}}\n{long}"
        )
        .into_bytes();
        let fail_points = (0..=bytes.len()).map(Some).chain([None]);
        for fail_at in fail_points {
            for refuse in [None, Some(2)] {
                let expected = read(&bytes, fail_at, refuse, 0);
                for batch_bytes in [1, 9, 40, 1 << 20] {
                    assert_eq!(
                        read(&bytes, fail_at, refuse, batch_bytes),
                        expected,
                        "batches of {batch_bytes} bytes, failing at {fail_at:?}, refusing {refuse:?}"
                    );
                }
            }
        }
        let whole = read(&bytes, None, None, 1 << 20);
        assert_eq!(whole.records.len(), 4);
        assert_eq!(whole.skipped, 3);
        assert!(whole.outcome.is_ok());
    }

    /// A replay pinned to an earlier pass reads the bytes that pass read and
    /// names its revision, however the file grew since; a replaced file
    /// refuses rather than replaying different records.
    #[test]
    fn a_pinned_replay_repeats_the_earlier_pass_over_a_grown_file() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
            "../../target/stream-jsonl-pin-{}.jsonl",
            std::process::id()
        ));
        fs::create_dir_all(path.parent().expect("fixture path has a parent")).unwrap();
        fs::write(&path, "{\"n\":1}\n{\"n\":2}\n").unwrap();
        let spans = |pin: Option<ReadPin<'_>>| {
            let mut seen = Vec::new();
            let read = stream_jsonl(&path, pin, |value, span, revision| {
                seen.push((value["n"].as_u64(), span, revision.to_owned()));
                Ok(true)
            });
            (read, seen)
        };
        let (first, observed) = spans(None);
        let first = first.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"n\":3}\n")
            .unwrap();
        let (replay, replayed) = spans(Some(first.pin()));
        assert_eq!(replayed, observed);
        assert_eq!(replay.unwrap().revision, first.revision);
        assert_ne!(stat_revision(&fs::metadata(&path).unwrap()), first.revision);

        // The original stays linked, so the replacement cannot reuse its inode.
        let kept = path.with_extension("kept");
        let replacement = path.with_extension("replacement");
        fs::hard_link(&path, &kept).unwrap();
        fs::write(&replacement, "{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n").unwrap();
        fs::rename(&replacement, &path).unwrap();
        let (replaced, _) = spans(Some(first.pin()));
        fs::remove_file(&path).unwrap();
        fs::remove_file(&kept).unwrap();
        assert!(replaced.is_err());
    }
}
