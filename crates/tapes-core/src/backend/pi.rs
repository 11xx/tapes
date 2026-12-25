use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use serde_json::Value;

use super::{
    accounting_for, bounded_launch, default_native_store, enrich_native_session, head_directory,
    list_discovered_files, list_discovered_files_with_search, merge_launch, read_bounds,
    read_recording, replay_pin, skipped_records_note, stream_jsonl, timestamp, trailing_record,
    transcript_from_recording, ActivityRange, Backend, FoldedSession, Jsonl, Listing, ParsedFile,
    ParsedTurns, Query, StreamedTranscript, TokenTotals, UnmappedTally,
};
use crate::content::{
    bounded_shape, text_part, tool_coverage, tool_part, ContentAvailability, ContentCarrier,
    ContentCoverage, ContentPart,
};
use crate::event::{Bounded, EventKind, ToolEvent};
use crate::lineage::{Lineage, ParentRef};
use crate::measurement::{
    known_subtotal_notes, Measured, MeasurementCompleteness, MeasurementReason,
};
use crate::model::{
    Accounting, AccountingBasis, AccountingCoverage, AccountingSelection, ByteSpan, Cost,
    CostCoverage, KindDeclaration, Launch, Model, ReadGap, Role, Session, SourceDescriptor, Tokens,
    TrailingRecord, Transcript, Turn, TurnKind, TurnSelection, UserDefault,
};
use crate::overlap::CopyEvidence;
use crate::span::{Placer, SpanBounds, SpanSessions};
use crate::usage::{Consumption, ConsumptionEvents, ConsumptionIdentity, ModelUsage, UsageDetail};
use agent_tapes_discovery::{
    Harness as NativeHarness, IdentityBasis, NativeSession, NativeStore, StoreCatalog,
};

mod consumption_keys;

#[derive(Clone, Debug)]
pub struct PiBackend {
    native_root: Option<PathBuf>,
    store: Option<NativeStore>,
    /// The store's walk, shared by every lookup, listing and join of this
    /// backend. Listing membership and join answers are the walk's; a
    /// named lookup that misses in an older walk walks again and replaces
    /// it.
    catalog: StoreCatalog,
    /// How much of a recording's end a transcript read takes.
    read_bytes: u64,
}

impl PiBackend {
    /// A backend over the pi store at `root`. Its listings answer from
    /// one walk of the store taken at first use; a consumer that holds the
    /// backend and needs a listing that sees later recordings builds a new
    /// backend. A named lookup sees later recordings either way.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            store: Some(NativeStore::pi(root)),
            catalog: StoreCatalog::new(),
            read_bytes: super::DEFAULT_READ_BYTES,
            native_root: None,
        }
    }

    pub(crate) fn from_store(store: Option<NativeStore>) -> Self {
        Self {
            store,
            catalog: StoreCatalog::new(),
            read_bytes: super::DEFAULT_READ_BYTES,
            native_root: None,
        }
    }

    pub(crate) fn with_native_root(mut self, root: PathBuf) -> Self {
        self.native_root = Some(root);
        self
    }

    /// How many directory walks this backend's catalog has made.
    pub fn catalog_walks(&self) -> usize {
        self.catalog.walks()
    }

    fn located(&self, native: Option<NativeSession>) -> Result<Option<Session>> {
        let Some(native) = native else {
            return Ok(None);
        };
        let path = native
            .locator()
            .ok_or_else(|| anyhow!("pi native session {} has no file locator", native.id()))?;
        let (session, _, _, _) = self.parse(&native, path, ParsedTurns::TitleOnly)?;
        Ok(Some(enrich_native_session(&native, session)?))
    }

    fn source(&self, path: &Path) -> SourceDescriptor {
        let mut source = SourceDescriptor::installed("pi", path.display().to_string());
        if let Some(root) = &self.native_root {
            source.kind = crate::model::SourceKind::ExplicitNativeStore;
            if let Some(location) = &mut source.location {
                location.container = Some(root.display().to_string());
            }
        }
        source
    }

    /// Read at most `read_bytes` from the end of each recording.
    pub fn with_read_bytes(self, read_bytes: u64) -> Self {
        Self { read_bytes, ..self }
    }

    fn parse(
        &self,
        native: &NativeSession,
        path: &Path,
        wanted: ParsedTurns,
    ) -> Result<(Session, Vec<Turn>, Jsonl, usize)> {
        let recording = read_recording(path, self.read_bytes)?;
        let (started_at, last_activity_at) = recording
            .time_range()
            .map_or((None, None), |(started, activity)| {
                (Some(started), Some(activity))
            });
        // pi writes the session header once, as the first line, and nothing
        // past it repeats the id or the working directory. The opening is the
        // only place either can be read on a file past the bounded tail.
        let opening = recording.opening();
        let read = &recording.tail;
        if opening.is_empty() && read.values.is_empty() && read.skipped > 0 {
            anyhow::bail!("recording-unreadable");
        }
        let mut identity_seen = false;
        for (in_opening, header) in opening
            .iter()
            .map(|value| (true, value))
            .chain(read.values.iter().map(|value| (false, value)))
            .filter(|(_, value)| value["type"] == "session")
        {
            identity_seen |= in_opening;
            let id = header["id"]
                .as_str()
                .ok_or_else(|| anyhow!("{} has an invalid session identity", path.display()))?;
            if id != native.id() {
                anyhow::bail!(
                    "Pi session header identity {id} disagrees with selected native identity {}",
                    native.id()
                );
            }
        }
        if native.identity_basis() == Some(IdentityBasis::Header) && !identity_seen {
            anyhow::bail!(
                "{} no longer contains the native session identity selected during discovery",
                path.display()
            );
        }
        let entries = read
            .values
            .iter()
            .filter(|value| value["type"] != "session")
            .collect::<Vec<_>>();
        let (active, rooted) = active_branch(&entries);
        let active_ids = active
            .iter()
            .filter_map(|entry| entry["id"].as_str())
            .collect::<HashSet<_>>();
        let abandoned = entries
            .iter()
            .filter(|entry| {
                entry["id"]
                    .as_str()
                    .is_some_and(|id| !active_ids.contains(id))
            })
            .count();
        let directory = opening.iter().find_map(pi_cwd).map(PathBuf::from);
        let variant = active.iter().rev().find_map(|value| pi_thinking(value));
        let model = active
            .iter()
            .rev()
            .find_map(|value| pi_model(value))
            .map(|id| Model {
                id: id.to_owned(),
                variant: variant.map(str::to_owned),
            });
        let all = wanted == ParsedTurns::All;
        let mut thinking = None;
        let turns = active
            .iter()
            .filter(|_| all)
            .flat_map(|value| counted_turns(value, &mut thinking))
            .collect::<Vec<_>>();
        let (model_observation, model_selections) = pi_selections(&active, read);
        let mut session = Session {
            id: native.id().to_owned(),
            source: self.source(path),
            metadata: None,
            model,
            model_observation,
            model_selections,
            launch: recording_launch(&recording, native.id()),
            title: None,
            derived_title: None,
            derived_title_truncated: None,
            directory,
            started_at,
            last_activity_at,
            live: None,
            cost: None,
            tokens: None,
            accounting: None,
            start_uncertain: recording.start_uncertain(),
            occurrence: None,
            usage_detail: None,
            list_price_estimate: None,
            t3: None,
        };
        apply_recording_usage(&mut session, &recording, &active, rooted);
        // pi rewinds by appending a new branch, so the first user message in
        // the file may sit on a root the active path never reaches. The
        // active path is known only when the whole file is in the tail; past
        // the bound the hint stays absent rather than naming an abandoned
        // prompt as the session's first.
        let session = if read.truncated {
            session
        } else if all {
            session.with_derived_title(&turns)
        } else {
            let mut thinking = None;
            session.with_derived_title_from(
                active
                    .iter()
                    .flat_map(|value| counted_turns(value, &mut thinking)),
            )
        };

        Ok((session, turns, recording.tail, abandoned))
    }
}

impl Default for PiBackend {
    fn default() -> Self {
        Self::from_store(default_native_store(NativeHarness::Pi))
    }
}

impl Backend for PiBackend {
    fn kinds(&self) -> KindDeclaration {
        KindDeclaration {
            recordable: TurnSelection::only([
                TurnKind::Operator,
                TurnKind::Assistant,
                TurnKind::Reasoning,
                TurnKind::Tool,
            ]),
            user_default: Some(UserDefault {
                kind: TurnKind::Operator,
                basis: "pi records its model changes, compactions, and extension messages as entries of their own types, so its user role holds what the operator sent".to_owned(),
            }),
        }
    }

    fn harness(&self) -> &'static str {
        "pi"
    }

    fn accounting_bases(&self) -> &'static [AccountingBasis] {
        &[AccountingBasis::SummedRequests]
    }

    fn available(&self) -> bool {
        self.store.as_ref().is_some_and(NativeStore::available)
    }

    fn list_titles(&self, _query: &Query) -> Result<Listing> {
        // This backend supplies display hints, not recorded titles.
        Ok(Listing::default())
    }

    fn list(&self, query: &Query) -> Result<Listing> {
        let Some(store) = self.store.as_ref() else {
            return Ok(Listing::default());
        };
        let mut listing = list_discovered_files(
            (store, &self.catalog),
            query,
            |native, path| head_directory(path, native, pi_cwd),
            |native, path| {
                self.parse(native, path, ParsedTurns::TitleOnly)
                    .map(|(session, _, _, _)| session)
            },
        );
        listing
            .sessions
            .sort_by_key(|session| session.last_activity_at);
        listing.sessions.reverse();
        Ok(listing)
    }

    fn list_with_search(&self, query: &Query, needle: &str, tail: usize) -> Result<Listing> {
        let Some(store) = self.store.as_ref() else {
            return Ok(Listing::default());
        };
        let mut listing = list_discovered_files_with_search(
            (store, &self.catalog),
            query,
            needle,
            tail,
            self.read_bytes,
            |native, path| head_directory(path, native, pi_cwd),
            |native, path| {
                self.parse(native, path, ParsedTurns::All)
                    .map(|(session, turns, read, _)| ParsedFile {
                        session,
                        turns,
                        truncated: read.truncated,
                    })
            },
        );
        listing
            .sessions
            .sort_by_key(|session| session.last_activity_at);
        listing.sessions.reverse();
        Ok(listing)
    }

    /// Resolve native identity before normalizing the bounded transcript.
    fn locate(&self, id: &str) -> Result<Option<Session>> {
        let Some(store) = self.store.as_ref() else {
            return Ok(None);
        };
        self.located(store.locate_named_in(&self.catalog, id)?)
    }

    fn locate_relative(&self, id: &str) -> Result<Option<Session>> {
        let Some(store) = self.store.as_ref() else {
            return Ok(None);
        };
        self.located(store.locate_exact_in(&self.catalog, id)?)
    }

    fn transcript(&self, session: &Session, tail: usize) -> Result<Transcript> {
        let path = super::session_file_path(session)
            .ok_or_else(|| anyhow!("pi session {} has no file locator", session.id))?;
        let (mut turns, recording, abandoned, trailing_record, unmapped) =
            read_transcript(path, self.read_bytes, &session.id)?;
        let entries = recording
            .tail
            .values
            .iter()
            .filter(|v| v["type"] != "session")
            .collect::<Vec<_>>();
        let (active, rooted) = active_branch(&entries);
        let mut session = session.clone();
        apply_recording_usage(&mut session, &recording, &active, rooted);
        session.launch = recording_launch(&recording, &session.id);
        (session.model_observation, session.model_selections) =
            pi_selections(&active, &recording.tail);
        session.model = active
            .iter()
            .rev()
            .find_map(|v| pi_model(v))
            .map(|id| Model {
                id: id.to_owned(),
                variant: active
                    .iter()
                    .rev()
                    .find_map(|v| pi_thinking(v))
                    .map(str::to_owned),
            });
        for turn in &mut turns {
            pi_origin(turn, session.launch);
        }
        let mut transcript = transcript_from_recording(
            session,
            turns,
            tail,
            &recording,
            None,
            trailing_record,
            abandoned_notes(abandoned),
        );
        if let Some(read) = &mut transcript.read {
            read.unmapped = Some(unmapped);
        }
        let mut locations = crate::locations::LocationStream::default();
        for value in &recording.tail.values {
            observe_pi_place(&mut locations, value);
        }
        transcript.locations = Some(locations.finish(!recording.tail.truncated));
        Ok(transcript)
    }

    fn supports_full_search(&self) -> bool {
        true
    }

    fn selected_consumption_event_keys(
        &self,
        session: &Session,
        read: Option<&crate::model::ReadEvidence>,
        options: crate::usage::ConsumptionKeyOptions,
        selection: AccountingSelection,
    ) -> Result<crate::usage::ConsumptionEventKeys> {
        consumption_keys::read_keys(self, session, read, options, selection)
    }

    fn stream_transcript_with(
        &self,
        session: &Session,
        replay: Option<&StreamedTranscript>,
        options: super::StreamOptions,
        turn: &mut dyn FnMut(Turn) -> Result<()>,
    ) -> Result<StreamedTranscript> {
        let path = super::session_file_path(session)
            .ok_or_else(|| anyhow!("pi session {} has no file locator", session.id))?;
        // The active branch is the last entry's ancestry. The first pass keeps
        // only each entry's position, id, and parent; the second emits the
        // active entries' turns in recording order.
        let mut positions = HashMap::<String, (usize, Option<String>)>::new();
        let mut launch = None;
        let mut last = None;
        let mut entries = 0;
        let mut locations = crate::locations::LocationStream::default();
        let first = stream_jsonl(path, replay_pin(replay)?, |value, _, _| {
            super::validate_native_identity(value, "pi", &session.id)?;
            launch = merge_launch(launch, pi_launch_entry(value, &session.id));
            observe_pi_place(&mut locations, value);
            if value["type"] == "session" {
                return Ok(false);
            }
            let id = value["id"].as_str().map(str::to_owned);
            let parent = value["parentId"].as_str().map(str::to_owned);
            if let Some(id) = id {
                positions.insert(id.clone(), (entries, parent.clone()));
                last = Some((entries, id, parent));
            }
            entries += 1;
            Ok(false)
        })?;
        let mut active = HashSet::new();
        let mut active_ids = HashSet::new();
        let mut current = last;
        while let Some((position, id, parent)) = current.take() {
            if !active_ids.insert(id) {
                break;
            }
            active.insert(position);
            current = parent.and_then(|parent| {
                let (position, grandparent) = positions.get(&parent)?;
                Some((*position, parent, grandparent.clone()))
            });
        }
        drop(positions);

        let domain = format!("file:{}", path.display());
        let mut position = 0;
        let mut abandoned = 0;
        let mut trailing_record = None;
        let mut unmapped = UnmappedTally::default();
        let mut thinking = None;
        // Its requests are counted over every entry, as a span read places
        // them.
        let mut requests = PiRequests::default();
        let mut placer = Placer::new(&[]).keeping(options.timeline);
        let mut turn_times = super::TurnStamps::new(options);
        let mut turn = super::timed(&mut turn_times, turn);
        // The session's accounting folds from the same entries, as
        // `stream_session` would replay them.
        let mut recorded = PiEntries::default();
        let read = stream_jsonl(path, Some(first.pin()), |value, span, revision| {
            super::validate_native_identity(value, "pi", &session.id)?;
            recorded.observe(value, span, &session.id);
            if value["type"] == "session" {
                count_unmapped(&mut unmapped, value);
                return Ok(false);
            }
            if let Some(consumed) = pi_consumed(value) {
                requests.place(
                    value["id"].as_str(),
                    &consumed,
                    timestamp(&value["timestamp"]),
                    &mut placer,
                );
            }
            let entry = position;
            position += 1;
            if value["id"]
                .as_str()
                .is_some_and(|id| !active_ids.contains(id))
            {
                abandoned += 1;
            }
            if !active.contains(&entry) {
                return Ok(false);
            }
            let mut parsed = pi_turns(value, &mut thinking);
            if parsed.is_empty() {
                count_unmapped(&mut unmapped, value);
            }
            super::attach_record_refs(&mut parsed, &domain, Some(revision), Some(span));
            let produced = !parsed.is_empty();
            trailing_record = (!produced)
                .then(|| pi_trailing_kind(value))
                .flatten()
                .map(|kind| TrailingRecord {
                    kind: kind.to_owned(),
                    timestamp: timestamp(&value["timestamp"]),
                });
            for mut parsed_turn in parsed {
                pi_origin(&mut parsed_turn, launch);
                turn(parsed_turn)?;
            }
            Ok(produced)
        })?;
        drop(turn);
        let recording = recorded.finish(read.skipped, read.gaps.clone());
        let (turn_times, requests, timeline_withheld) =
            turn_times.finish(placer.finish().timeline());
        let mut streamed = StreamedTranscript {
            coordinates: super::StreamCoordinates::FileBytes,
            source_length: read.source_length,
            source_bounds: Vec::new(),
            source_revision: Some(read.revision),
            source_prefix_sha256: Some(read.prefix_sha256),
            skipped: read.skipped,
            gaps: read.gaps,
            trailing_record,
            terminal: None,
            notes: abandoned_notes(abandoned),
            unmapped: Some(unmapped.finish()),
            unrecognized_usage: 0,
            kinds: None,
            folded: None,
            turn_times,
            requests,
            timeline_withheld,
            locations: Some(locations.finish(true)),
        };
        let whole = recording.figure(session, &|_| true, recording.skipped, &streamed);
        streamed.folded = Some(Box::new(FoldedSession {
            asked: session.clone(),
            whole,
        }));
        Ok(streamed)
    }

    /// pi records a relationship on the session that has one: its header
    /// names the session it came from. A recording names no children of its
    /// own, so a parent's list of them stays empty.
    /// The marker opens the prompt the session was launched with, the file's
    /// first, whichever branch is active.
    fn first_prompt_markers(
        &self,
        sessions: &[&Session],
    ) -> Vec<Option<Result<crate::launch_parent::LaunchMarker>>> {
        super::file_first_prompt_markers(sessions, "pi", pi_prompt_text)
    }

    fn lineage(&self, session: &Session) -> Result<Lineage> {
        let path = self.recording(session)?;
        let recording = read_recording(&path, self.read_bytes)?;
        super::validate_recording_identity(&recording, "pi", &session.id)?;
        let parent = recording
            .opening()
            .iter()
            .find(|value| value["type"] == "session")
            .and_then(|value| value["parentSession"].as_str())
            .map(|reference| self.parent_ref(reference))
            .transpose()?
            .flatten();
        let uncertain = recording
            .opening()
            .iter()
            .any(|value| pi_parent_session(value) == Some(None));
        Ok(Lineage {
            parent,
            notes: uncertain
                .then(|| "Fork parent identity is unestablished.".to_owned())
                .into_iter()
                .collect(),
            truncation: read_bounds(&recording.tail),
            ..Lineage::default()
        })
    }

    fn stream_lineage(&self, session: &Session) -> Result<Lineage> {
        let path = self.recording(session)?;
        let mut header = None;
        let read = stream_jsonl(&path, None, |value, _, _| {
            super::validate_native_identity(value, "pi", &session.id)?;
            if header.is_none() && value["type"] == "session" {
                header = Some(value["parentSession"].as_str().map(str::to_owned));
            }
            Ok(false)
        })?;
        let uncertain = header
            .as_ref()
            .and_then(|value| value.as_ref())
            .is_some_and(|reference| pi_parent_id(reference).is_none());
        let parent = header
            .flatten()
            .map(|reference| self.parent_ref(&reference))
            .transpose()?
            .flatten();
        Ok(Lineage {
            parent,
            notes: skipped_records_note(read.skipped)
                .into_iter()
                .chain(uncertain.then(|| "Fork parent identity is unestablished.".to_owned()))
                .collect(),
            ..Lineage::default()
        })
    }

    /// pi sums per-request usage along the active branch, which is the last
    /// entry's ancestry, and consumption over every entry. One pass keeps each
    /// entry's place in the tree and the facts it carries; the branch is
    /// walked once the last entry is known.
    fn stream_session(&self, session: &Session, read: &StreamedTranscript) -> Result<Session> {
        if let Some(whole) = read.folded_for(session) {
            return Ok(whole);
        }
        let recording = self.stream_entries(session, read)?;
        Ok(recording.figure(session, &|_| true, recording.skipped, read))
    }

    /// A pi consumption event is placed by its entry's timestamp; an entry
    /// repeating an event already counted joins that event's spans. The
    /// active-branch counters and the retained-branch consumption of a span
    /// select from the same placed events, so each conserves on its own.
    fn stream_spans(
        &self,
        session: &Session,
        read: &StreamedTranscript,
        spans: &[SpanBounds],
    ) -> Result<SpanSessions> {
        let recording = self.stream_entries(session, read)?;
        let mut placer = Placer::new(spans);
        let mut held = vec![Vec::new(); recording.entries.len()];
        let mut requests = PiRequests::default();
        let mut gaps = recording.gaps.iter().peekable();
        for (position, entry) in recording.entries.iter().enumerate() {
            while gaps.next_if(|gap| gap.span.start < entry.start).is_some() {
                placer.unreadable();
            }
            if let Some(consumed) = &entry.consumed {
                held[position] =
                    requests.place(entry.id.as_deref(), consumed, entry.timestamp, &mut placer);
            } else if entry.unread_usage {
                held[position] =
                    placer.record(entry.timestamp, MeasurementReason::UnrecognizedUsage);
            }
        }
        for _ in gaps {
            placer.unreadable();
        }
        let whole = recording.figure(session, &|_| true, recording.skipped, read);
        let placed = placer.finish();
        let figures = (0..placed.figures())
            .map(|index| {
                let mut figure = recording.figure(
                    session,
                    &|position| held[position].contains(&index),
                    0,
                    read,
                );
                crate::span::keep_identity(&mut figure, &whole);
                figure
            })
            .collect();
        Ok(SpanSessions::assemble(placed, figures, whole, Vec::new()))
    }
}

impl PiBackend {
    /// Every entry of the recording `read` covered, with the active branch
    /// walked from the last entry.
    fn stream_entries(&self, session: &Session, read: &StreamedTranscript) -> Result<PiRecording> {
        let path = self.recording(session)?;
        let mut entries = PiEntries::default();
        let streamed = stream_jsonl(&path, Some(read.pin()?), |value, span, _| {
            super::validate_native_identity(value, "pi", &session.id)?;
            entries.observe(value, span, &session.id);
            Ok(false)
        })?;
        Ok(entries.finish(streamed.skipped, streamed.gaps))
    }

    fn recording(&self, session: &Session) -> Result<PathBuf> {
        super::session_file_path(session)
            .map(Path::to_path_buf)
            .ok_or_else(|| anyhow!("pi session {} has no file locator", session.id))
    }

    /// pi records a relationship on the session that has one: its header
    /// names the session it came from.
    fn parent_ref(&self, reference: &str) -> Result<Option<ParentRef>> {
        let Some(native_id) = pi_parent_id(reference) else {
            return Ok(None);
        };
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| anyhow!("pi store is unavailable"))?;
        let native = store.locate_exact_in(&self.catalog, &native_id)?;
        let resolved = native.is_some_and(|native| {
            if reference == native_id {
                return true;
            }
            native
                .locator()
                .and_then(|path| path.canonicalize().ok())
                .zip(Path::new(reference).canonicalize().ok())
                .is_some_and(|(located, referenced)| located == referenced)
        });
        Ok(Some(ParentRef {
            resolved,
            native_id,
            source: "session.parentSession".to_owned(),
        }))
    }
}

/// The entries of a pi recording as a read streams them, and the session
/// facts its records carry.
#[derive(Default)]
struct PiEntries {
    entries: Vec<PiEntry>,
    positions: HashMap<String, usize>,
    activity: ActivityRange,
    launch: Option<Launch>,
    forked_from: Option<Option<String>>,
}

impl PiEntries {
    fn observe(&mut self, value: &Value, span: ByteSpan, session_id: &str) {
        self.activity.observe(value);
        self.launch = merge_launch(self.launch, pi_launch_entry(value, session_id));
        if value["type"] == "session" {
            if self.forked_from.is_none() {
                self.forked_from = pi_parent_session(value);
            }
            return;
        }
        let id = value["id"].as_str().map(str::to_owned);
        if let Some(id) = &id {
            self.positions.insert(id.clone(), self.entries.len());
        }
        self.entries.push(PiEntry {
            id,
            parent: value["parentId"].as_str().map(str::to_owned),
            consumed: pi_consumed(value),
            unread_usage: pi_unread_usage(value),
            model: pi_model(value).map(str::to_owned),
            thinking: pi_thinking(value).map(str::to_owned),
            timestamp: timestamp(&value["timestamp"]),
            start: span.start,
            end: span.end,
        });
    }

    /// The recording, with the active branch walked from the last entry.
    /// `skipped` and `gaps` are what the read could not decode.
    fn finish(self, skipped: usize, gaps: Vec<ReadGap>) -> PiRecording {
        let Self {
            entries,
            positions,
            activity,
            launch,
            forked_from,
        } = self;
        let mut active = Vec::new();
        let mut seen = HashSet::new();
        let mut rooted = false;
        let leaf = entries.iter().rposition(|entry| entry.id.is_some());
        let mut current = leaf;
        while let Some(position) = current {
            let entry = &entries[position];
            let Some(id) = entry.id.as_deref() else {
                break;
            };
            if !seen.insert(id.to_owned()) {
                break;
            }
            active.push(position);
            rooted = entry.parent.is_none();
            current = entry
                .parent
                .as_deref()
                .and_then(|parent| positions.get(parent).copied());
        }
        active.reverse();
        let coverage = branch_coverage(rooted, leaf.map(|position| entries[position].end), &gaps);
        PiRecording {
            entries,
            active,
            seen,
            coverage,
            activity,
            launch,
            forked_from,
            skipped,
            gaps,
        }
    }
}

/// One entry's place in pi's branch tree and the session facts it carries.
struct PiEntry {
    id: Option<String>,
    parent: Option<String>,
    consumed: Option<PiConsumed>,
    /// The entry carries pi's usage shape that no consumption reading counts.
    unread_usage: bool,
    model: Option<String>,
    thinking: Option<String>,
    timestamp: Option<chrono::DateTime<chrono::Utc>>,
    /// Where the entry's record starts and ends in the file.
    start: u64,
    end: u64,
}

/// A whole pi recording's entries, its active branch, and what the read
/// observed beside them.
struct PiRecording {
    entries: Vec<PiEntry>,
    /// Positions of the active branch's entries, root first.
    active: Vec<usize>,
    /// Ids on the active branch.
    seen: HashSet<String>,
    coverage: AccountingCoverage,
    activity: ActivityRange,
    launch: Option<Launch>,
    forked_from: Option<Option<String>>,
    skipped: usize,
    gaps: Vec<ReadGap>,
}

impl PiRecording {
    /// The session figure over the entries `include` admits: active-branch
    /// counters over the admitted entries on the branch, consumption over
    /// every admitted entry. The thinking level in effect still follows the
    /// whole branch. `unreadable` counts the undecoded records the figure's
    /// consumption names.
    fn figure(
        &self,
        session: &Session,
        include: &dyn Fn(usize) -> bool,
        unreadable: usize,
        read: &StreamedTranscript,
    ) -> Session {
        let entries = &self.entries;
        let mut consumption = PiConsumption::default();
        let mut billing = PiBilling::default();
        for (position, entry) in entries.iter().enumerate() {
            if !include(position) {
                continue;
            }
            if let Some(consumed) = &entry.consumed {
                let id = entry.id.as_deref();
                consumption.observe_at(
                    id,
                    consumed,
                    id.is_some_and(|id| self.seen.contains(id)),
                    entry.timestamp,
                );
                billing.observe(consumed);
            }
            consumption.unrecognized_usage += usize::from(entry.unread_usage);
        }
        let unrecognized_usage = self
            .active
            .iter()
            .filter(|position| include(**position) && entries[**position].unread_usage)
            .count();
        let copies = pi_copy_evidence(self.forked_from.clone());
        let consumption = consumption.finish(
            AccountingCoverage::Session,
            unreadable,
            self.forked_from.clone(),
        );

        let mut usage = PiUsage::default();
        let mut model = None;
        let mut variant = None;
        let mut model_variant = None;
        let mut selections = crate::model_observation::Selections::default();
        for position in &self.active {
            let entry = &entries[*position];
            let included = include(*position);
            if let Some(consumed) = entry.consumed.as_ref().filter(|_| included) {
                usage.add(
                    entry.id.as_deref(),
                    consumed,
                    variant.as_deref(),
                    entry.timestamp,
                );
            }
            if let Some(id) = entry.model.as_ref().filter(|_| included) {
                selections.observe(
                    Model {
                        id: id.clone(),
                        variant: variant.clone(),
                    },
                    entry.timestamp,
                    entry.id.as_deref(),
                );
                model.clone_from(&entry.model);
            }
            if entry.thinking.is_some() {
                variant.clone_from(&entry.thinking);
            }
            if included {
                model_variant.clone_from(&variant);
            }
        }
        let usage = usage.finish();
        let tokens = usage.tokens;
        let cost = usage.cost;
        let mut whole = session.clone();
        whole.accounting = branch_accounting(
            tokens.as_ref(),
            cost.as_ref(),
            &usage.measurement_coverage,
            self.coverage,
        );
        whole.tokens = tokens;
        whole.cost = cost;
        whole.usage_detail = UsageDetail {
            by_model: usage.by_model,
            cost_coverage: usage.cost_coverage,
            measurement_coverage: usage.measurement_coverage,
            measurement_incomplete: usage.measurement_incomplete,
            measurement_completeness: usage.measurement_completeness,
            unrecognized_usage,
            consumption,
            copy_evidence: Some(copies).filter(|copies| !copies.is_empty()),
            request_uses: usage.uses,
            billing: billing.finish(),
            ..UsageDetail::default()
        }
        .into_option();
        whole.model = model.map(|id| Model {
            id,
            variant: model_variant,
        });
        if !read.gaps.is_empty() {
            selections.interrupt();
        }
        (whole.model_observation, whole.model_selections) = selections.finish(true);
        whole.launch = self.launch;
        self.activity.apply(&mut whole);
        whole
    }
}

type PiTranscriptRead = (
    Vec<Turn>,
    super::Recording,
    usize,
    Option<TrailingRecord>,
    crate::model::UnmappedRecords,
);

fn read_transcript(path: &Path, read_bytes: u64, expected: &str) -> Result<PiTranscriptRead> {
    let recording = read_recording(path, read_bytes)?;
    super::validate_recording_identity(&recording, "pi", expected)?;
    let read = &recording.tail;
    let mut unmapped = UnmappedTally::default();
    for header in read
        .values
        .iter()
        .filter(|value| value["type"] == "session")
    {
        count_unmapped(&mut unmapped, header);
    }
    let entries = read
        .values
        .iter()
        .filter(|value| value["type"] != "session")
        .collect::<Vec<_>>();
    let active = active_path(&entries);
    let active_ids = active
        .iter()
        .filter_map(|entry| entry["id"].as_str())
        .collect::<HashSet<_>>();
    let abandoned = entries
        .iter()
        .filter(|entry| {
            entry["id"]
                .as_str()
                .is_some_and(|id| !active_ids.contains(id))
        })
        .count();
    let spans_by_entry = read
        .values
        .iter()
        .zip(&read.spans)
        .map(|(value, span)| (std::ptr::from_ref(value), *span))
        .collect::<HashMap<_, _>>();
    let mut turns = Vec::new();
    let mut last_turn = None;
    let mut thinking = None;
    for (index, value) in active.iter().enumerate() {
        let mut parsed = pi_turns(value, &mut thinking);
        if parsed.is_empty() {
            count_unmapped(&mut unmapped, value);
        }
        let span = spans_by_entry.get(&std::ptr::from_ref(*value)).copied();
        super::attach_record_refs(
            &mut parsed,
            &format!("file:{}", path.display()),
            Some(&read.source_revision),
            span,
        );
        if !parsed.is_empty() {
            last_turn = Some(index);
        }
        turns.extend(parsed);
    }
    let trailing_record = trailing_record(active.iter().copied(), last_turn, pi_trailing_kind);

    Ok((
        turns,
        recording,
        abandoned,
        trailing_record,
        unmapped.finish(),
    ))
}

/// Count an active-branch entry, or the session header, that produced no
/// turn under its `type`. The reader declines the header and the model and
/// thinking-level changes it reads into the session; an entry of any other
/// type carries content no view holds.
fn count_unmapped(tally: &mut UnmappedTally, value: &Value) {
    let kind = value["type"].as_str().unwrap_or("(untyped)");
    let declined = matches!(kind, "session" | "model_change" | "thinking_level_change")
        || is_launch_entry(value);
    tally.add(kind.to_owned(), declined);
}

/// The `customType` of the entry tapes' pi extension appends each time a pi
/// process opens a session. Its `data.mode` is pi's run mode and its
/// `data.session` the session it was written for.
pub const LAUNCH_ENTRY_TYPE: &str = "tapes.launch";

/// The text of a pi user message: its content string, or its text blocks
/// joined by line feeds.
fn pi_prompt_text(value: &Value) -> Option<String> {
    let message = &value["message"];
    if value["type"] != "message" || message["role"] != "user" {
        return None;
    }
    match &message["content"] {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            let texts = blocks
                .iter()
                .filter(|block| block["type"] == "text")
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        _ => None,
    }
}

fn is_launch_entry(value: &Value) -> bool {
    value["type"] == "custom" && value["customType"] == LAUNCH_ENTRY_TYPE
}

/// The terminal UI is a person at the keyboard; print and JSON modes are a
/// program. RPC serves editor front ends and programs alike, so it is no
/// evidence either way. An entry written for another session is a fork's
/// inheritance from its parent and says nothing about this one.
fn pi_launch_entry(value: &Value, session_id: &str) -> Option<Launch> {
    if !is_launch_entry(value) || value["data"]["session"].as_str()? != session_id {
        return None;
    }
    match value["data"]["mode"].as_str()? {
        "tui" => Some(Launch::Interactive),
        "print" | "json" => Some(Launch::Headless),
        _ => None,
    }
}

/// Launch evidence from both bounded windows of a recording.
fn recording_launch(recording: &super::Recording, session_id: &str) -> Option<Launch> {
    let launch = recording
        .opening()
        .iter()
        .chain(&recording.tail.values)
        .fold(None, |current, value| {
            merge_launch(current, pi_launch_entry(value, session_id))
        });
    bounded_launch(launch, recording.tail.truncated)
}

fn abandoned_notes(abandoned: usize) -> Vec<String> {
    match abandoned {
        0 => Vec::new(),
        1 => vec!["1 entry belongs to an abandoned branch.".to_owned()],
        count => vec![format!("{count} entries belong to abandoned branches.")],
    }
}

/// pi records the working directory once, on the `session` header line.
fn pi_cwd(value: &Value) -> Option<&str> {
    (value["type"] == "session")
        .then(|| value["cwd"].as_str())
        .flatten()
}

/// The header's directory is the only place a pi recording names.
fn observe_pi_place(locations: &mut crate::locations::LocationStream, value: &Value) {
    if let Some(cwd) = pi_cwd(value) {
        locations.observe(crate::locations::Place {
            at: timestamp(&value["timestamp"]),
            cwd,
            ..Default::default()
        });
    }
}

/// What a fork's header says about the history it copied: the session it
/// names, or that it names none that can be identified.
fn pi_copy_evidence(parent: Option<Option<String>>) -> CopyEvidence {
    CopyEvidence {
        origin_unplaced: parent == Some(None),
        origins: parent.clone().flatten().into_iter().collect(),
        copied_origins: parent.flatten().into_iter().collect(),
        ..CopyEvidence::default()
    }
}

/// The session a fork's header names as the one it was copied from.
fn pi_parent_session(value: &Value) -> Option<Option<String>> {
    (value["type"] == "session")
        .then(|| value["parentSession"].as_str())
        .flatten()
        .map(pi_parent_id)
}

/// Paths and timestamp-prefixed basenames contribute their filename-derived
/// identity. Other bare references are ids, including `parent.jsonl`. Pi ids begin
/// and end with an ASCII alphanumeric and allow dots, hyphens, and underscores
/// inside; a normalized parent id holds at most 128 bytes.
fn pi_parent_id(reference: &str) -> Option<String> {
    let id = if reference.contains('/') || reference.contains('\\') {
        agent_tapes_discovery::pi_recording_id(Path::new(reference))?
    } else {
        agent_tapes_discovery::pi_recording_id(Path::new(reference)).unwrap_or(reference)
    };
    (id.len() <= 128
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id.as_bytes().last().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')))
    .then(|| id.to_owned())
}

/// The accounting of requests summed along the active branch.
fn branch_accounting(
    tokens: Option<&Tokens>,
    cost: Option<&Cost>,
    counted: &BTreeMap<String, crate::usage::MeasurementCoverage>,
    coverage: AccountingCoverage,
) -> Option<Accounting> {
    accounting_for(
        tokens,
        cost,
        counted,
        AccountingBasis::SummedRequests,
        coverage,
    )
    .map(|accounting| Accounting {
        selection: Some(AccountingSelection::ActiveBranch),
        ..accounting
    })
}

/// The active branch is whole when its walk from the leaf reached an entry
/// naming no parent and no record after the leaf went undecoded, since an
/// undecoded record there could have been the leaf.
fn branch_coverage(rooted: bool, leaf_end: Option<u64>, gaps: &[ReadGap]) -> AccountingCoverage {
    let whole = rooted && leaf_end.is_some_and(|end| gaps.iter().all(|gap| gap.span.start < end));
    if whole {
        AccountingCoverage::Session
    } else {
        AccountingCoverage::ReadWindow
    }
}

fn apply_recording_usage(
    session: &mut Session,
    recording: &super::Recording,
    active: &[&Value],
    rooted: bool,
) {
    let read = &recording.tail;
    let active_ids = active
        .iter()
        .filter_map(|entry| entry["id"].as_str())
        .collect::<HashSet<_>>();
    let leaf_end = read
        .values
        .iter()
        .zip(&read.spans)
        .rfind(|(value, _)| value["type"] != "session" && value["id"].as_str().is_some())
        .map(|(_, span)| span.end);
    let mut consumption = PiConsumption::default();
    let mut billing = PiBilling::default();
    for entry in &read.values {
        if let Some(consumed) = pi_consumed(entry) {
            let id = entry["id"].as_str();
            consumption.observe_at(
                id,
                &consumed,
                id.is_some_and(|id| active_ids.contains(id)),
                timestamp(&entry["timestamp"]),
            );
            billing.observe(&consumed);
        }
        consumption.unrecognized_usage += usize::from(pi_unread_usage(entry));
    }
    let parent = recording.opening().iter().find_map(pi_parent_session);
    let copies = pi_copy_evidence(parent.clone());
    let consumption = consumption.finish(
        if read.truncated {
            AccountingCoverage::ReadWindow
        } else {
            AccountingCoverage::Session
        },
        read.skipped,
        parent,
    );
    let usage = pi_usage(active);
    session.accounting = branch_accounting(
        usage.tokens.as_ref(),
        usage.cost.as_ref(),
        &usage.measurement_coverage,
        branch_coverage(rooted, leaf_end, &read.gaps),
    );
    session.tokens = usage.tokens;
    session.cost = usage.cost;
    session.usage_detail = UsageDetail {
        by_model: usage.by_model,
        cost_coverage: usage.cost_coverage,
        measurement_coverage: usage.measurement_coverage,
        measurement_incomplete: usage.measurement_incomplete,
        measurement_completeness: usage.measurement_completeness,
        unrecognized_usage: active.iter().filter(|entry| pi_unread_usage(entry)).count(),
        consumption,
        copy_evidence: Some(copies).filter(|copies| !copies.is_empty()),
        request_uses: usage.uses,
        billing: super::bounded_billing(billing.finish(), read.truncated),
        ..UsageDetail::default()
    }
    .into_option();
}

fn pi_usage(entries: &[&Value]) -> PiUsageResult {
    let mut usage = PiUsage::default();
    let mut variant = None;
    for entry in entries {
        if let Some(level) = pi_thinking(entry) {
            variant = Some(level);
        }
        if let Some(consumed) = pi_consumed(entry) {
            usage.add(
                entry["id"].as_str(),
                &consumed,
                variant,
                timestamp(&entry["timestamp"]),
            );
        }
    }
    usage.finish()
}

/// The usage recorded on one consumption entry.
#[derive(Clone, Copy, Default, serde::Serialize)]
struct PiRequest {
    input: Option<u64>,
    output: Option<u64>,
    reasoning: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    /// Native total retained for per-event pricing classification.
    total_tokens: Option<u64>,
    cost: Option<f64>,
}

impl PiRequest {
    fn tokens(&self) -> Tokens {
        Tokens {
            input: self.input,
            output: self.output,
            reasoning: self.reasoning,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
        }
    }

    fn is_unpriced(&self) -> bool {
        self.cost == Some(0.0)
            && [
                self.input,
                self.output,
                self.reasoning,
                self.cache_read,
                self.cache_write,
                self.total_tokens,
            ]
            .into_iter()
            .flatten()
            .any(|count| count > 0)
    }
}

/// The counters of one usage object, in the shape pi writes on every entry
/// that records consumption.
fn pi_usage_counters(usage: &Value) -> Option<PiRequest> {
    let usage = usage.as_object()?;
    let counter = |name: &str| usage.get(name).and_then(Value::as_u64);
    Some(PiRequest {
        input: counter("input"),
        output: counter("output"),
        reasoning: counter("reasoning"),
        cache_read: counter("cacheRead"),
        cache_write: counter("cacheWrite"),
        total_tokens: counter("totalTokens"),
        cost: usage
            .get("cost")
            .and_then(Value::as_object)
            .and_then(|cost| cost.get("total"))
            .and_then(Value::as_f64),
    })
}

/// Known counters accumulated from consumed entries, with missing or unpriced
/// costs recorded independently of the known estimate subtotal.
#[derive(Default)]
struct PiTotals {
    tokens: TokenTotals,
    cost: f64,
    cost_missing: bool,
    zero_written: usize,
}

impl PiTotals {
    fn add(&mut self, request: &PiRequest) {
        self.tokens.add(
            request.input,
            request.output,
            request.reasoning,
            request.cache_read,
            request.cache_write,
        );
        match request.cost {
            Some(0.0) if request.is_unpriced() => {
                self.zero_written += 1;
                self.cost_missing = true;
            }
            Some(cost) => self.cost += cost,
            None => self.cost_missing = true,
        }
    }

    fn cost_coverage(&self) -> Option<CostCoverage> {
        self.cost_missing.then_some(CostCoverage {
            complete: false,
            zero_written_requests: self.zero_written,
            zero_written_observations: self.zero_written,
        })
    }
}

/// Active consumption counted once, attributed only to a recorded model and
/// the reasoning level the latest `thinking_level_change` set. Missing model
/// attribution leaves the model split absent.
#[derive(Default)]
struct PiUsage {
    totals: PiConsumption,
    unattributed: usize,
    by_model: BTreeMap<PiModelKey, PiConsumption>,
    /// Each counted event, kept for price-table terms priced by the
    /// request.
    uses: crate::pricing::RequestUses,
}

#[derive(Default)]
struct PiUsageResult {
    tokens: Option<Tokens>,
    cost: Option<Cost>,
    by_model: Option<Vec<ModelUsage>>,
    cost_coverage: Option<CostCoverage>,
    measurement_coverage: BTreeMap<String, crate::usage::MeasurementCoverage>,
    measurement_incomplete: Vec<String>,
    measurement_completeness: MeasurementCompleteness,
    uses: Option<crate::pricing::RequestUses>,
}

/// The model and reasoning level one request is attributed to, ordered by
/// model id and then level so one recording reads the same way twice.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct PiModelKey {
    model: String,
    variant: Option<String>,
}

impl PiUsage {
    fn add(
        &mut self,
        id: Option<&str>,
        consumed: &PiConsumed,
        variant: Option<&str>,
        at: Option<chrono::DateTime<chrono::Utc>>,
    ) {
        if !self.totals.observe(id, consumed, true) {
            return;
        }
        let model = consumed.model.as_ref().map(|model| Model {
            id: model.clone(),
            variant: variant.map(str::to_owned),
        });
        keep_request_use(&mut self.uses, &consumed.usage.tokens(), model.as_ref(), at);
        match consumed.model.as_deref() {
            Some(model) => {
                self.by_model
                    .entry(PiModelKey {
                        model: model.to_owned(),
                        variant: variant.map(str::to_owned),
                    })
                    .or_default()
                    .observe(id, consumed, true);
            }
            None => self.unattributed += 1,
        }
    }

    fn finish(self) -> PiUsageResult {
        let Some(totals) = self.totals.finish(AccountingCoverage::Session, 0, None) else {
            return PiUsageResult::default();
        };
        let by_model = (self.unattributed == 0)
            .then(|| {
                self.by_model
                    .into_iter()
                    .map(|(key, totals)| {
                        let requests = totals.assistant_requests;
                        let totals = totals.finish(AccountingCoverage::Session, 0, None).unwrap();
                        ModelUsage {
                            list_price_estimate: None,
                            cache_write_by_ttl: None,
                            measurement_completeness: totals.measurement_completeness,
                            model: key.model,
                            variant: key.variant,
                            tokens: totals.tokens,
                            cost: totals.cost,
                            cost_coverage: totals.cost_coverage,
                            request_count: Some(requests),
                            measurement_coverage: totals.measurement_coverage,
                            measurement_incomplete: totals.incomplete,
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|models| !models.is_empty());
        PiUsageResult {
            tokens: totals.tokens,
            cost: totals.cost,
            uses: Some(self.uses).filter(|uses| !uses.is_empty()),
            by_model,
            cost_coverage: totals.cost_coverage,
            measurement_coverage: totals.measurement_coverage,
            measurement_incomplete: totals.incomplete,
            measurement_completeness: totals.measurement_completeness,
        }
    }
}

/// Keep one counted event for terms priced by the request, at its time and
/// under the model it was attributed to.
fn keep_request_use(
    uses: &mut crate::pricing::RequestUses,
    tokens: &Tokens,
    model: Option<&Model>,
    at: Option<chrono::DateTime<chrono::Utc>>,
) {
    match crate::model::TokenConvention::of("pi") {
        Some(convention) => {
            let disjoint = crate::model::DisjointTokens::from_native(tokens, convention, None);
            uses.push(at, model, &disjoint);
        }
        None => uses.discard(),
    }
}

/// The consumption events of a pi recording, placed one entry at a time: an
/// entry repeating an event already counted, by its entry id or by its
/// provider's response identity, joins that event's figures instead of
/// counting again. The span read and the transcript read count requests
/// through here.
#[derive(Default)]
struct PiRequests {
    by_entry: HashMap<String, Vec<usize>>,
    by_response: HashMap<(String, String), Vec<usize>>,
}

impl PiRequests {
    fn place(
        &mut self,
        id: Option<&str>,
        consumed: &PiConsumed,
        at: Option<chrono::DateTime<chrono::Utc>>,
        placer: &mut Placer,
    ) -> Vec<usize> {
        let id = id.filter(|id| !id.is_empty());
        let repeated = id
            .and_then(|id| self.by_entry.get(id))
            .or_else(|| {
                consumed
                    .response
                    .as_ref()
                    .and_then(|response| self.by_response.get(response))
            })
            .cloned();
        let figures = repeated.unwrap_or_else(|| {
            let named = consumed
                .response
                .as_ref()
                .map(|(_, response)| response.as_str())
                .or(id);
            placer.request(at, named)
        });
        if let Some(id) = id {
            self.by_entry
                .entry(id.to_owned())
                .or_insert_with(|| figures.clone());
        }
        if let Some(response) = &consumed.response {
            self.by_response
                .entry(response.clone())
                .or_insert_with(|| figures.clone());
        }
        figures
    }
}

/// One consumption event an entry records: an assistant message's request,
/// or the usage pi writes on a tool result, a compaction, a branch summary,
/// or an entry of type `usage`.
#[derive(serde::Serialize)]
struct PiConsumed {
    usage: PiRequest,
    assistant_request: bool,
    model: Option<String>,
    /// The provider and the response identity it returned, which an
    /// assistant message records when the provider supplied one.
    response: Option<(String, String)>,
    /// The request ended on an error or an abort, so its usage stopped with it.
    stopped: bool,
    /// The wire API an assistant message names, which decides how its
    /// request authenticated. Kept out of the event's digest, so an event's
    /// key depends only on what it consumed.
    #[serde(skip)]
    api: Option<String>,
    /// The provider an assistant message names, the plan its request billed
    /// under. Kept out of the event's digest with `api`.
    #[serde(skip)]
    provider: Option<String>,
}

/// The API pi's `openai-codex` provider speaks. It posts to the ChatGPT
/// backend and refuses a bearer token that is not a ChatGPT account's.
const PI_CHATGPT_API: &str = "openai-codex-responses";

/// What a pi recording says about its billing, over the events that carry
/// tokens: whether each was a request through a ChatGPT sign-in, and which
/// provider each names.
#[derive(Default)]
struct PiBilling {
    chatgpt: bool,
    other: bool,
    /// The provider the first token-carrying event names.
    provider: Option<String>,
    /// Some token-carrying event names no provider, a provider too long to
    /// quote, or one other than the first.
    providers_differ: bool,
}

impl PiBilling {
    fn observe(&mut self, consumed: &PiConsumed) {
        let usage = &consumed.usage;
        let carries_tokens = [
            usage.input,
            usage.output,
            usage.reasoning,
            usage.cache_read,
            usage.cache_write,
            usage.total_tokens,
        ]
        .into_iter()
        .any(|count| count.unwrap_or(0) > 0);
        if !carries_tokens {
            return;
        }
        if consumed.api.as_deref() == Some(PI_CHATGPT_API) {
            self.chatgpt = true;
        } else {
            self.other = true;
        }
        let provider = consumed
            .provider
            .as_deref()
            .filter(|provider| provider.len() <= super::codex::MAX_BILLING_NAME_BYTES);
        match (&self.provider, provider) {
            (_, None) => self.providers_differ = true,
            (None, Some(provider)) => self.provider = Some(provider.to_owned()),
            (Some(first), Some(provider)) => self.providers_differ |= first != provider,
        }
    }

    /// A recording whose every token-carrying event is a ChatGPT sign-in's
    /// request draws on a ChatGPT plan's quota. One whose every
    /// token-carrying event names one and the same other provider is that
    /// provider's plan, whose terms come from a plan rule. Any other event,
    /// including a compaction or tool result that names no API or provider,
    /// establishes nothing.
    fn finish(self) -> Option<crate::pricing::Billing> {
        use crate::pricing::Billing;
        if self.chatgpt && !self.other {
            return Some(
                Billing::subscription(format!("pi `{PI_CHATGPT_API}` requests, a ChatGPT sign-in"))
                    .with_plan("chatgpt-subscription"),
            );
        }
        let provider = self
            .provider
            .filter(|_| !self.chatgpt && !self.providers_differ)?;
        let evidence = format!("pi requests all name provider `{provider}`");
        Some(Billing::of_plan(provider, evidence))
    }
}

fn pi_consumed(entry: &Value) -> Option<PiConsumed> {
    let message = &entry["message"];
    let assistant = entry["type"] == "message" && message["role"] == "assistant";
    let usage = match entry["type"].as_str()? {
        "message"
            if assistant
                || (message["role"] == "toolResult"
                    && message.get("usage").is_some_and(|usage| !usage.is_null())) =>
        {
            &message["usage"]
        }
        "compaction" | "branch_summary"
            if entry.get("usage").is_some_and(|usage| !usage.is_null()) =>
        {
            &entry["usage"]
        }
        "usage" => &entry["usage"],
        _ => return None,
    };
    let response = assistant
        .then(|| {
            Some((
                message["provider"]
                    .as_str()
                    .filter(|id| !id.is_empty())?
                    .to_owned(),
                message["responseId"]
                    .as_str()
                    .filter(|id| !id.is_empty())?
                    .to_owned(),
            ))
        })
        .flatten();
    Some(PiConsumed {
        usage: pi_usage_counters(usage).unwrap_or_default(),
        assistant_request: assistant,
        model: if assistant {
            message["model"].as_str()
        } else if entry["type"] == "usage" {
            entry["model"].as_str()
        } else {
            None
        }
        .map(str::to_owned),
        response,
        stopped: assistant && matches!(message["stopReason"].as_str(), Some("error" | "aborted")),
        api: assistant
            .then(|| message["api"].as_str().map(str::to_owned))
            .flatten(),
        provider: assistant
            .then(|| message["provider"].as_str().filter(|id| !id.is_empty()))
            .flatten()
            .map(str::to_owned),
    })
}

/// Whether an entry carries pi's usage shape, a `usage` object on the entry
/// or its message holding a token counter or a total cost, where no reading
/// of the entry counts it as consumption.
fn pi_unread_usage(entry: &Value) -> bool {
    pi_consumed(entry).is_none()
        && [&entry["message"]["usage"], &entry["usage"]]
            .into_iter()
            .filter_map(Value::as_object)
            .any(|usage| {
                [
                    "input",
                    "output",
                    "reasoning",
                    "cacheRead",
                    "cacheWrite",
                    "totalTokens",
                ]
                .iter()
                .any(|counter| usage.get(*counter).is_some_and(Value::is_number))
                    || usage["cost"]["total"].is_number()
            })
}

/// Consumption events summed in recording order, each once. An entry whose
/// id or provider response was already counted is a repeat of that event.
#[derive(Default)]
struct PiConsumption {
    totals: PiTotals,
    events: ConsumptionEvents,
    identity: ConsumptionIdentity,
    stopped: usize,
    zero_written_requests: usize,
    assistant_requests: usize,
    /// Entries carrying pi's usage shape that no consumption reading counts.
    unrecognized_usage: usize,
    /// Which counted events recorded a price; the token counters' coverage is
    /// kept by `totals.tokens`.
    cost_measurement: crate::usage::MeasurementCoverage,
    entries: HashSet<String>,
    responses: HashSet<(String, String)>,
    /// Each model's assistant events, by the model each message names.
    models: BTreeMap<String, (TokenTotals, usize)>,
    /// The events `observe_at` counted, kept for terms priced by the
    /// request at each event's own time.
    uses: crate::pricing::RequestUses,
}

impl PiConsumption {
    /// Count an event as `observe` does, keeping it at `at` under the model
    /// it names.
    fn observe_at(
        &mut self,
        id: Option<&str>,
        consumed: &PiConsumed,
        on_branch: bool,
        at: Option<chrono::DateTime<chrono::Utc>>,
    ) {
        if self.observe(id, consumed, on_branch) {
            let model = consumed.model.as_ref().map(|model| Model {
                id: model.clone(),
                variant: None,
            });
            keep_request_use(&mut self.uses, &consumed.usage.tokens(), model.as_ref(), at);
        }
    }

    fn observe(&mut self, id: Option<&str>, consumed: &PiConsumed, on_branch: bool) -> bool {
        let id = id.filter(|id| !id.is_empty());
        let repeat = id.is_some_and(|id| !self.entries.insert(id.to_owned()))
            | consumed
                .response
                .as_ref()
                .is_some_and(|response| !self.responses.insert(response.clone()));
        if repeat {
            self.events.repeats += 1;
            return false;
        }
        let usage = &consumed.usage;
        let unpriced = usage.is_unpriced();
        let coverage = &mut self.cost_measurement;
        if unpriced {
            coverage.unpriced += 1;
            self.zero_written_requests += usize::from(consumed.assistant_request);
        } else if usage.cost.is_none() {
            coverage.missing += 1;
        } else {
            coverage.measured += 1;
        }
        self.totals.add(usage);
        if let Some(model) = &consumed.model {
            let (tokens, events) = self.models.entry(model.clone()).or_default();
            tokens.add(
                usage.input,
                usage.output,
                usage.reasoning,
                usage.cache_read,
                usage.cache_write,
            );
            *events += 1;
        }
        self.events.counted += 1;
        self.assistant_requests += usize::from(consumed.assistant_request);
        if on_branch {
            self.events.active_branch += 1;
        } else {
            self.events.other_branches += 1;
        }
        match (&consumed.response, id) {
            (Some(_), _) => self.identity.provider_response += 1,
            (None, Some(_)) => self.identity.recording_entry += 1,
            (None, None) => self.identity.unidentified += 1,
        }
        if consumed.stopped {
            self.stopped += 1;
        }
        true
    }

    /// The figure, absent when the read reached no event. `coverage` is how
    /// much of the recording the read reached and `unreadable` the records in
    /// it that could not be decoded.
    fn finish(
        self,
        coverage: AccountingCoverage,
        unreadable: usize,
        forked_from: Option<Option<String>>,
    ) -> Option<Consumption> {
        if self.events.counted == 0 {
            return None;
        }
        let mut incomplete = Vec::new();
        match unreadable {
            0 => {}
            1 => incomplete.push("1 record could not be read".to_owned()),
            count => incomplete.push(format!("{count} records could not be read")),
        }
        match self.stopped {
            0 => {}
            1 => incomplete.push(
                "1 request stopped on an error or an abort; its recorded usage is partial"
                    .to_owned(),
            ),
            count => incomplete.push(format!(
                "{count} requests stopped on an error or an abort; their recorded usage is partial"
            )),
        }
        let cost_coverage = self.totals.cost_coverage().map(|coverage| CostCoverage {
            zero_written_requests: self.zero_written_requests,
            ..coverage
        });
        let (tokens, mut measurement_coverage) = self.totals.tokens.finish_covered();
        measurement_coverage.insert("cost".to_owned(), self.cost_measurement);
        incomplete.extend(known_subtotal_notes(&measurement_coverage));
        let cost = (self.cost_measurement.measured > 0).then_some(Cost {
            usd: self.totals.cost,
        });
        let mut measurement_completeness = MeasurementCompleteness::assess(Measured {
            tokens: tokens.as_ref(),
            cost: cost.as_ref(),
            cost_coverage: cost_coverage.as_ref(),
            coverage: Some(&measurement_coverage),
            scope: Some(coverage),
            events: self.events.counted,
        });
        if unreadable > 0 {
            measurement_completeness.qualify_all(MeasurementReason::UnreadableRecord);
        }
        if self.stopped > 0 {
            measurement_completeness.qualify_all(MeasurementReason::StoppedAttempt);
        }
        if self.unrecognized_usage > 0 {
            measurement_completeness.qualify_all(MeasurementReason::UnrecognizedUsage);
            incomplete.push(format!(
                "{} records the reader has no reading for carry usage",
                self.unrecognized_usage
            ));
        }
        let served = self
            .models
            .into_iter()
            .map(|(model, (tokens, events))| {
                let (tokens, measurement_coverage) = tokens.finish_covered();
                ModelUsage {
                    list_price_estimate: None,
                    cache_write_by_ttl: None,
                    measurement_completeness: Default::default(),
                    model,
                    variant: None,
                    tokens,
                    cost: None,
                    cost_coverage: None,
                    request_count: Some(events),
                    measurement_incomplete: known_subtotal_notes(&measurement_coverage),
                    measurement_coverage,
                }
            })
            .collect();
        Some(Consumption {
            served,
            request_uses: Some(self.uses).filter(|uses| !uses.is_empty()),
            list_price_estimate: None,
            accounting: Accounting {
                basis: AccountingBasis::SummedRequests,
                coverage,
                selection: Some(AccountingSelection::RetainedBranches),
            },
            tokens,
            cost,
            cost_coverage,
            events: self.events,
            identity: ConsumptionIdentity {
                fork_parent_unestablished: forked_from == Some(None),
                forked_from: forked_from.flatten(),
                provider_account_namespace: (self.identity.provider_response > 0)
                    .then(|| "unestablished".to_owned()),
                ..self.identity
            },
            measurement_coverage,
            measurement_completeness,
            incomplete,
        })
    }
}

/// The model an assistant message names.
fn pi_model(value: &Value) -> Option<&str> {
    let message = value.get("message")?;
    (message["role"] == "assistant")
        .then(|| message["model"].as_str())
        .flatten()
}

/// The reasoning level a `thinking_level_change` entry sets.
fn pi_thinking(value: &Value) -> Option<&str> {
    (value["type"] == "thinking_level_change")
        .then(|| value["thinkingLevel"].as_str())
        .flatten()
}

fn pi_trailing_kind(value: &Value) -> Option<&'static str> {
    match value["type"].as_str()? {
        "model_change" => Some("model_change"),
        "thinking_level_change" => Some("thinking_level_change"),
        _ => None,
    }
}

fn active_path<'a>(entries: &[&'a Value]) -> Vec<&'a Value> {
    active_branch(entries).0
}

/// The last entry's ancestry, root first, and whether the walk reached an
/// entry naming no parent rather than stopping at one the entries lack.
fn active_branch<'a>(entries: &[&'a Value]) -> (Vec<&'a Value>, bool) {
    let by_id = entries
        .iter()
        .filter_map(|entry| entry["id"].as_str().map(|id| (id, *entry)))
        .collect::<HashMap<_, _>>();
    let mut path = Vec::new();
    let mut seen = HashSet::new();
    let mut rooted = false;
    let mut current = entries
        .iter()
        .rev()
        .copied()
        .find(|entry| entry["id"].as_str().is_some());
    while let Some(entry) = current {
        let Some(id) = entry["id"].as_str() else {
            break;
        };
        if !seen.insert(id) {
            break;
        }
        path.push(entry);
        let parent = entry["parentId"].as_str();
        rooted = parent.is_none();
        current = parent.and_then(|parent| by_id.get(parent).copied());
    }
    path.reverse();
    (path, rooted)
}

/// pi records harness commands outside the conversation. User-role messages
/// and extension custom messages carry input addressed to the agent.
fn user_kind(role: &Role) -> TurnKind {
    role.kind().unwrap_or(TurnKind::Operator)
}

/// Interactive user messages are TUI input; custom messages carry extension input.
fn pi_origin(turn: &mut Turn, launch: Option<Launch>) {
    if turn.kind == TurnKind::Operator
        && turn.origin.is_none()
        && launch == Some(Launch::Interactive)
    {
        turn.origin = Some(crate::model::OperatorOrigin::Person);
    }
    turn.establish_origin(launch);
}

/// An entry's turns, counted as built.
fn counted_turns(value: &Value, thinking: &mut Option<String>) -> Vec<Turn> {
    let turns = pi_turns(value, thinking);
    crate::counters::built_turns(turns.len());
    turns
}

fn pi_turns(value: &Value, thinking: &mut Option<String>) -> Vec<Turn> {
    if let Some(level) = pi_thinking(value) {
        *thinking = Some(level.to_owned());
    }
    let model = pi_model(value).map(|id| Model {
        id: id.to_owned(),
        variant: thinking.clone(),
    });
    let mut turns = parse_turns(value);
    for turn in &mut turns {
        turn.model = model.clone();
    }
    turns
}

fn pi_selections(
    active: &[&Value],
    read: &Jsonl,
) -> (
    Option<crate::model::ModelObservationStatus>,
    Vec<crate::model::ModelSelectionSpan>,
) {
    let mut selections = crate::model_observation::Selections::default();
    let mut thinking = None;
    for value in active {
        if let Some(level) = pi_thinking(value) {
            thinking = Some(level.to_owned());
        }
        if let Some(id) = pi_model(value) {
            selections.observe(
                Model {
                    id: id.to_owned(),
                    variant: thinking.clone(),
                },
                timestamp(&value["timestamp"]),
                value["id"].as_str(),
            );
        }
    }
    if read.skipped > 0 {
        selections.interrupt();
    }
    selections.finish(!read.truncated)
}

pub(crate) fn parse_turns(value: &Value) -> Vec<Turn> {
    if value["type"] == "custom_message" {
        let mut normalized = value.clone();
        normalized["type"] = Value::String("message".to_owned());
        normalized["message"] = serde_json::json!({"role": "user", "content": value["content"]});
        let mut turns = parse_turns(&normalized);
        for turn in &mut turns {
            turn.origin = Some(crate::model::OperatorOrigin::Harness);
            for part in &mut turn.parts {
                let source_field = match part {
                    ContentPart::Text { source_field, .. }
                    | ContentPart::Transcription { source_field, .. }
                    | ContentPart::MediaReference { source_field, .. }
                    | ContentPart::FileReference { source_field, .. }
                    | ContentPart::StructuredArtifact { source_field, .. }
                    | ContentPart::ToolPayload { source_field, .. }
                    | ContentPart::Unknown { source_field, .. } => source_field,
                };
                *source_field = source_field.replacen("message.content", "content", 1);
            }
        }
        return turns;
    }
    if value["type"] != "message" {
        return Vec::new();
    }
    let message = &value["message"];
    let Some(message_role) = message["role"].as_str() else {
        return Vec::new();
    };
    let ts = timestamp(&value["timestamp"]);
    let native_id = value["id"].as_str().map(str::to_owned);
    let role = match message_role {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "system" => Role::System,
        "developer" => Role::Developer,
        "toolResult" => {
            return vec![Turn {
                origin: None,
                text_truncated: None,
                text_chars: None,
                context_event: None,
                model: None,
                role: Role::Tool,
                kind: TurnKind::Tool,
                text: message.to_string(),
                ts,
                ordinal: 0,
                native_id,
                request_turn_id: None,
                metadata: None,
                record_ref: None,
                channel: None,
                recipient: None,
                parts: vec![tool_part(message, "message", "toolResult")],
                coverage: Some(tool_coverage()),
                tool: Some(pi_result_event(message)),
            }];
        }
        _ => return Vec::new(),
    };
    let content = &message["content"];
    if let Some(text) = content.as_str() {
        return (!text.is_empty())
            .then(|| Turn {
                origin: None,
                text_truncated: None,
                text_chars: None,
                context_event: None,
                model: None,
                kind: user_kind(&role),
                role,
                text: text.to_owned(),
                ts,
                ordinal: 0,
                native_id,
                request_turn_id: None,
                metadata: None,
                record_ref: None,
                channel: None,
                recipient: None,
                parts: vec![text_part(text, "message.content", "text")],
                coverage: Some(ContentCoverage {
                    carrier: ContentCarrier::DirectPart,
                    availability: ContentAvailability::RetainedBody,
                    retained_parts: 1,
                    omitted_parts: 0,
                    omitted_reason: None,
                }),
                tool: None,
            })
            .into_iter()
            .collect();
    }

    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| {
            let native_kind = block["type"].as_str()?;
            let (role, text, tool, parts, coverage) = match native_kind {
                "text" => (
                    role.clone(),
                    block["text"].as_str()?.to_owned(),
                    None,
                    vec![text_part(
                        block["text"].as_str()?,
                        "message.content",
                        native_kind,
                    )],
                    ContentCoverage {
                        carrier: ContentCarrier::DirectPart,
                        availability: ContentAvailability::RetainedBody,
                        retained_parts: 1,
                        omitted_parts: 0,
                        omitted_reason: None,
                    },
                ),
                "thinking" => (
                    Role::Reasoning,
                    block["thinking"].as_str()?.to_owned(),
                    None,
                    vec![text_part(
                        block["thinking"].as_str()?,
                        "message.content",
                        native_kind,
                    )],
                    ContentCoverage {
                        carrier: ContentCarrier::DirectPart,
                        availability: ContentAvailability::RetainedBody,
                        retained_parts: 1,
                        omitted_parts: 0,
                        omitted_reason: None,
                    },
                ),
                "toolCall" => (
                    Role::Tool,
                    block.to_string(),
                    Some(pi_call_event(block)),
                    vec![tool_part(block, "message.content", native_kind)],
                    tool_coverage(),
                ),
                _ => (
                    role.clone(),
                    String::new(),
                    None,
                    vec![ContentPart::Unknown {
                        native_kind: native_kind.to_owned(),
                        descriptor: bounded_shape(block),
                        source_field: "message.content".to_owned(),
                        record_ref: None,
                    }],
                    ContentCoverage {
                        carrier: ContentCarrier::DirectPart,
                        availability: ContentAvailability::Unknown,
                        retained_parts: 1,
                        omitted_parts: 0,
                        omitted_reason: None,
                    },
                ),
            };
            ((!text.is_empty()) || !parts.is_empty()).then_some(Turn {
                origin: None,
                text_truncated: None,
                text_chars: None,
                context_event: None,
                model: None,
                kind: user_kind(&role),
                role,
                text,
                ts,
                ordinal: 0,
                native_id: native_id.clone(),
                request_turn_id: None,
                metadata: None,
                record_ref: None,
                channel: None,
                recipient: None,
                parts,
                coverage: Some(coverage),
                tool,
            })
        })
        .collect()
}

fn pi_call_event(block: &Value) -> ToolEvent {
    ToolEvent {
        kind: EventKind::ToolCall,
        subtype: "toolCall".to_owned(),
        name: block["name"].as_str().map(str::to_owned),
        call_id: block["id"].as_str().map(str::to_owned),
        status: None,
        arguments: Bounded::retaining_value(&block["arguments"]),
        output: None,
        read: crate::event::direct_read(block["name"].as_str(), &block["arguments"]),
        returned_read: None,
        commit_scan: None,
        edit_scan: None,
        completed_ts: None,
        invocations: crate::event::invocations_from_tool(
            block["name"].as_str(),
            &block["arguments"],
            "toolCall.arguments",
        ),
        artifact_references: crate::event::artifact_references(&block["arguments"]),
        artifact_consumptions: Vec::new(),
        exit: None,
        self_contained: false,
    }
}

fn pi_result_event(message: &Value) -> ToolEvent {
    ToolEvent {
        kind: EventKind::ToolResult,
        subtype: "toolResult".to_owned(),
        name: message["toolName"].as_str().map(str::to_owned),
        call_id: message["toolCallId"].as_str().map(str::to_owned),
        status: (message["isError"].as_bool() == Some(true)).then(|| "error".to_owned()),
        arguments: None,
        output: Bounded::from_value(&message["content"]),
        read: None,
        returned_read: Some(crate::event::returned_read(
            &message["content"],
            message["isError"].as_bool().map(|error| !error),
        )),
        commit_scan: crate::commit_observations::scan_result(
            &message["content"],
            crate::commit_observations::Outcome::from_error_flag(message["isError"].as_bool()),
        ),
        edit_scan: Some(crate::edit_observations::EditScan::pi(message)),
        completed_ts: None,
        invocations: Vec::new(),
        artifact_references: crate::event::artifact_references(&message["content"]),
        artifact_consumptions: Vec::new(),
        exit: None,
        self_contained: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compaction_and_branch_summary_without_usage_preserve_by_model() {
        let assistant = json!({
            "type": "message",
            "id": "assistant-1",
            "parentId": "user-1",
            "timestamp": "2026-01-14T10:00:01Z",
            "message": {
                "role": "assistant",
                "provider": "fixture-provider",
                "model": "pi-model-a",
                "usage": {
                    "input": 10,
                    "output": 20,
                    "reasoning": 0,
                    "cacheRead": 0,
                    "cacheWrite": 0,
                    "totalTokens": 30,
                    "cost": {"total": 0.05}
                },
                "content": [{"type": "text", "text": "Done."}]
            }
        });
        let compaction_absent = json!({
            "type": "compaction",
            "id": "compact-1",
            "parentId": "assistant-1",
            "timestamp": "2026-01-14T10:00:02Z",
            "summary": "Compacted."
        });
        let branch_summary_null = json!({
            "type": "branch_summary",
            "id": "summary-1",
            "parentId": "compact-1",
            "timestamp": "2026-01-14T10:00:03Z",
            "summary": "Branch summary.",
            "usage": null
        });
        let compaction_with_usage = json!({
            "type": "compaction",
            "id": "compact-2",
            "parentId": "summary-1",
            "timestamp": "2026-01-14T10:00:04Z",
            "summary": "Compacted with usage.",
            "usage": {
                "input": 5,
                "output": 2,
                "reasoning": 0,
                "cacheRead": 0,
                "cacheWrite": 0,
                "totalTokens": 7,
                "cost": {"total": 0.01}
            }
        });

        assert!(pi_consumed(&compaction_absent).is_none());
        assert!(pi_consumed(&branch_summary_null).is_none());
        assert!(!pi_unread_usage(&compaction_absent));
        assert!(!pi_unread_usage(&branch_summary_null));
        assert!(pi_consumed(&compaction_with_usage).is_some());

        let result = pi_usage(&[&assistant, &compaction_absent, &branch_summary_null]);
        let models = result.by_model.expect("by_model should stay populated");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model, "pi-model-a");
        assert_eq!(models[0].request_count, Some(1));
        assert_eq!(result.tokens.as_ref().and_then(|t| t.input), Some(10));
        assert_eq!(result.tokens.as_ref().and_then(|t| t.output), Some(20));
        assert!(result.cost_coverage.is_none());
    }

    #[test]
    fn trailing_idless_entry_preserves_active_branch_and_record_spans() {
        let temporary = tempfile::TempDir::with_prefix("tapes-pi-trailing-idless-").unwrap();
        let session_id = "11111111-1111-4111-8111-111111111111";
        let path = temporary
            .path()
            .join(format!("2026-01-14T10-00-00-000Z_{session_id}.jsonl"));
        let lines = [
            json!({
                "type": "session",
                "version": 3,
                "id": session_id,
                "timestamp": "2026-01-14T10:00:00Z",
                "cwd": "/fixtures/project"
            }),
            json!({
                "type": "model_change",
                "id": "model-1",
                "parentId": null,
                "timestamp": "2026-01-14T10:00:00Z",
                "provider": "fixture-provider",
                "modelId": "pi-model-a"
            }),
            json!({
                "type": "message",
                "id": "user-1",
                "parentId": "model-1",
                "timestamp": "2026-01-14T10:00:01Z",
                "message": {"role": "user", "content": "Inspect."}
            }),
            json!({
                "type": "message",
                "id": "assistant-1",
                "parentId": "user-1",
                "timestamp": "2026-01-14T10:00:02Z",
                "message": {
                    "role": "assistant",
                    "provider": "fixture-provider",
                    "model": "pi-model-a",
                    "usage": {
                        "input": 10,
                        "output": 20,
                        "reasoning": 0,
                        "cacheRead": 0,
                        "cacheWrite": 0,
                        "totalTokens": 30,
                        "cost": {"total": 0.05}
                    },
                    "content": [{"type": "text", "text": "Inspected."}]
                }
            }),
            json!({
                "type": "custom",
                "customType": "tapes.note",
                "timestamp": "2026-01-14T10:00:03Z",
                "data": {"note": "trailing without id"}
            }),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&path, &body).unwrap();

        let refs = lines[1..].iter().collect::<Vec<_>>();
        let (active, rooted) = active_branch(&refs);
        assert!(rooted);
        assert_eq!(active.len(), 3);

        let backend = PiBackend::new(temporary.path());
        let session = backend.locate(session_id).unwrap().unwrap();
        assert_eq!(
            session.model.as_ref().map(|m| m.id.as_str()),
            Some("pi-model-a")
        );
        let bounded = backend.transcript(&session, 10).unwrap();
        assert_eq!(bounded.turns.len(), 2);
        assert_eq!(bounded.turns[0].text, "Inspect.");
        assert_eq!(bounded.turns[1].text, "Inspected.");
        assert!(bounded.turns[0]
            .record_ref
            .as_ref()
            .and_then(|r| r.span)
            .is_some());
        assert!(bounded.turns[1]
            .record_ref
            .as_ref()
            .and_then(|r| r.span)
            .is_some());
        assert_eq!(
            bounded.session.accounting.as_ref().map(|a| a.coverage),
            Some(AccountingCoverage::Session)
        );

        let mut streamed_turns = Vec::new();
        let streamed = backend
            .stream_transcript_with(
                &session,
                None,
                super::super::StreamOptions { timeline: false },
                &mut |turn| {
                    streamed_turns.push(turn);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(streamed_turns.len(), 2);
        assert_eq!(streamed_turns[1].text, "Inspected.");
        let folded = streamed.folded_for(&session).unwrap();
        assert_eq!(folded.tokens.as_ref().and_then(|t| t.output), Some(20));
        assert_eq!(
            folded.accounting.as_ref().map(|a| a.coverage),
            Some(AccountingCoverage::Session)
        );

        let key_options = crate::usage::ConsumptionKeyOptions { limit: 100 };
        let bounded_keys = backend
            .consumption_event_keys(&session, None, key_options)
            .unwrap();
        assert_eq!(bounded_keys.coverage, Some(AccountingCoverage::Session));
        assert_eq!(bounded_keys.returned, 1);

        let full_read = streamed.read_evidence(session.source.producer.clone());
        let full_keys = backend
            .consumption_event_keys(&session, Some(&full_read), key_options)
            .unwrap();
        assert_eq!(full_keys.coverage, Some(AccountingCoverage::Session));
        assert_eq!(full_keys.returned, 1);
    }
}
