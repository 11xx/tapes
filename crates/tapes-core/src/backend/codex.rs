use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use serde_json::Value;

mod lineage;
mod turns;
mod usage;

pub(crate) use turns::{codex_user_kind, parse_turns};
pub(super) use usage::MAX_BILLING_NAME_BYTES;

use lineage::{agent_group, ChildIndex, LineageIndex, SpawnedAgents, MAX_LINEAGE_PROBES};
use turns::CodexTurns;
use usage::{CodexRecords, CodexSpans};

use super::{
    default_native_store, enrich_native_session, head_directory, list_discovered_files,
    list_discovered_files_with_search, read_bounds, read_recording, replay_pin,
    skipped_records_note, stream_jsonl, stream_jsonl_with_gaps, streamed_trailing_record,
    terminal_from_values, timestamp, trailing_record, transcript_from_recording, Backend,
    FoldedSession, Jsonl, Listing, ParsedFile, ParsedTurns, Query, ReadPin, StreamedTranscript,
};
use crate::history::PageProjection;
use crate::lineage::{ChildRef, Lineage, ParentRef, SourceRef};
use crate::model::{
    AccountingBasis, KindDeclaration, Launch, Model, Session, SourceDescriptor,
    TerminalObservation, TrailingRecord, Transcript, Turn, TurnKind, TurnSelection, UserDefault,
};
use crate::overlap::CopyEvidence;
use crate::span::{Placer, SpanBounds, SpanSessions};
use crate::usage::{UsageObservationOptions, UsageObservationResult};
use agent_tapes_discovery::{
    Harness as NativeHarness, IdentityBasis, NativeSession, NativeStore, StoreCatalog,
};

#[derive(Clone, Debug)]
pub struct CodexBackend {
    native_root: Option<PathBuf>,
    store: Option<NativeStore>,
    /// The store's walk, shared by every lookup, listing and join of this
    /// backend. Listing membership and join answers are the walk's; a
    /// named lookup that misses in an older walk walks again and replaces
    /// it.
    catalog: StoreCatalog,
    /// The child headers of the catalog's walk, shared like the catalog.
    lineage: LineageIndex,
    /// Maximum newest candidate recordings probed when building `lineage`.
    lineage_probe_limit: usize,
    /// How much of a recording's end a transcript read takes.
    read_bytes: u64,
}

type CodexTranscriptRead = (
    Vec<Turn>,
    super::Recording,
    Option<TrailingRecord>,
    Option<TerminalObservation>,
    crate::model::UnmappedRecords,
);

impl CodexBackend {
    /// A backend over the Codex store at `root`. Its listings answer from
    /// one walk of the store taken at first use; a consumer that holds the
    /// backend and needs a listing that sees later recordings builds a new
    /// backend. A named lookup sees later recordings either way. Lineage
    /// joins against the child headers of the walk the backend holds, each
    /// read once per walk.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            store: Some(NativeStore::codex(root)),
            catalog: StoreCatalog::new(),
            lineage: LineageIndex::default(),
            lineage_probe_limit: MAX_LINEAGE_PROBES,
            read_bytes: super::DEFAULT_READ_BYTES,
            native_root: None,
        }
    }

    pub(crate) fn from_store(store: Option<NativeStore>) -> Self {
        Self {
            store,
            catalog: StoreCatalog::new(),
            lineage: LineageIndex::default(),
            lineage_probe_limit: MAX_LINEAGE_PROBES,
            read_bytes: super::DEFAULT_READ_BYTES,
            native_root: None,
        }
    }

    #[cfg(test)]
    fn with_lineage_probe_limit(self, lineage_probe_limit: usize) -> Self {
        Self {
            lineage_probe_limit,
            ..self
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
            .ok_or_else(|| anyhow!("Codex native session {} has no file locator", native.id()))?;
        let (session, _, _) = self.parse(&native, path, ParsedTurns::TitleOnly)?;
        Ok(Some(enrich_native_session(&native, session)?))
    }

    fn source(&self, path: &Path) -> SourceDescriptor {
        let mut source = SourceDescriptor::installed("codex", path.display().to_string());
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
    ) -> Result<(Session, Vec<Turn>, Jsonl)> {
        let recording = read_recording(path, self.read_bytes)?;
        let (started_at, last_activity_at) = recording
            .time_range()
            .map_or((None, None), |(started, activity)| {
                (Some(started), Some(activity))
            });
        // `session_meta` is the file's first line, so the opening is where the
        // id and the recorded working directory live whatever the file's size.
        let opening = recording.opening();
        let read = &recording.tail;
        let mut identity_seen = false;
        let mut identity = super::NativeIdentity::new("codex", native.id());
        for (in_opening, value) in opening
            .iter()
            .map(|value| (true, value))
            .chain(read.values.iter().map(|value| (false, value)))
            .filter(|(_, value)| value["type"] == "session_meta")
        {
            if identity.inherited(value) {
                continue;
            }
            identity_seen |= in_opening;
            let id = value["payload"]["id"].as_str().ok_or_else(|| {
                anyhow!("{} has an invalid session_meta identity", path.display())
            })?;
            if id != native.id() {
                anyhow::bail!(
                    "Codex session_meta identity {id} disagrees with selected native identity {}",
                    native.id()
                );
            }
        }
        if native.identity_basis() == Some(IdentityBasis::Header) && !identity_seen {
            anyhow::bail!(
                "{} no longer contains the native session_meta identity selected during discovery",
                path.display()
            );
        }
        let directory = opening
            .iter()
            .find_map(|value| codex_own_cwd(value, native.id()))
            .map(PathBuf::from)
            .or_else(|| {
                read.values
                    .iter()
                    .rev()
                    .find_map(|value| codex_own_cwd(value, native.id()))
                    .map(PathBuf::from)
            });
        let launch = opening.first().and_then(codex_launch);
        let all = wanted == ParsedTurns::All;
        let mut reader = CodexTurns::default();
        let turns = read
            .values
            .iter()
            .filter(|_| all)
            .flat_map(|value| reader.counted(value))
            .collect::<Vec<_>>();
        let mut records = CodexRecords::new(path, read.truncated);
        // A truncated read's tail may not hold `session_meta`; the opening
        // does.
        records.observer.provider = opening
            .iter()
            .find(|value| value["type"] == "session_meta")
            .and_then(|value| value["payload"]["model_provider"].as_str())
            .map(str::to_owned);
        records.observer.own_meta_seen = true;
        records.observe_read(&read.values, &read.spans, &read.gaps, &read.source_revision);
        let facts = records.finish();

        let mut session = Session {
            id: native.id().to_owned(),
            source: self.source(path),
            metadata: None,
            model: facts.model,
            model_observation: facts.model_observation,
            model_selections: facts.model_selections,
            launch,
            title: None,
            derived_title: None,
            derived_title_truncated: None,
            directory,
            started_at,
            last_activity_at,
            live: None,
            cost: None,
            tokens: facts.tokens,
            accounting: facts.accounting,
            start_uncertain: recording.start_uncertain(),
            occurrence: None,
            usage_detail: facts.usage_detail,
            list_price_estimate: None,
            t3: None,
        };
        let forked_from: Vec<String> = opening
            .iter()
            .find(|value| value["type"] == "session_meta")
            .and_then(|value| value["payload"]["forked_from_id"].as_str())
            .map(str::to_owned)
            .into_iter()
            .collect();
        session.record_copy_evidence(CopyEvidence {
            origins: forked_from.clone(),
            copied_origins: forked_from,
            ..CopyEvidence::default()
        });
        if let Some(parent) = opening
            .iter()
            .find(|value| value["type"] == "session_meta")
            .and_then(|value| value["payload"]["parent_thread_id"].as_str())
        {
            session
                .usage_detail
                .get_or_insert_with(Default::default)
                .declared_parent = Some(parent.to_owned());
        }
        // The opening is the start of the file, so its first user turn is the
        // session's first user turn even when the tail cannot see it. Codex
        // records its instructions and environment first, which can fill the
        // opening; the first prompt record follows them.
        let session = if read.truncated {
            let mut reader = CodexTurns::default();
            let session = session
                .with_derived_title_from(opening.iter().flat_map(|value| reader.counted(value)));
            if session.title.is_some() || session.derived_title.is_some() {
                session
            } else {
                let first_prompt =
                    super::first_prompt(&recording, path, "codex", native.id(), codex_prompt_text)
                        .ok()
                        .flatten();
                session.with_derived_title_from(
                    first_prompt.iter().flat_map(|value| reader.counted(value)),
                )
            }
        } else if all {
            session.with_derived_title(&turns)
        } else {
            let mut reader = CodexTurns::default();
            session
                .with_derived_title_from(read.values.iter().flat_map(|value| reader.counted(value)))
        };

        Ok((session, turns, recording.tail))
    }
    fn read_history(
        &self,
        session: &Session,
        cursor: Option<&str>,
        bytes: usize,
        projection: PageProjection,
    ) -> Result<crate::history::Page> {
        let path = super::session_file_path(session)
            .ok_or_else(|| anyhow!("session has no source file"))?;
        crate::history::read_file(
            session,
            "codex",
            path,
            cursor,
            bytes,
            projection,
            |values, spans, revision| {
                let turns = if projection == PageProjection::Transcript {
                    let mut reader = CodexTurns::default();
                    values
                        .iter()
                        .zip(spans)
                        .flat_map(|(value, span)| {
                            let mut turns = reader.parse(value);
                            super::attach_record_refs(
                                &mut turns,
                                &format!("file:{}", path.display()),
                                Some(revision),
                                Some(*span),
                            );
                            turns
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let models = values
                    .iter()
                    .zip(spans)
                    .filter(|(value, _)| value["type"] == "turn_context")
                    .filter_map(|(value, span)| {
                        let payload = &value["payload"];
                        Some(crate::history::ModelObservation {
                            model: Model {
                                id: payload["model"].as_str()?.to_owned(),
                                variant: turn_context_effort(payload).map(str::to_owned),
                            },
                            timestamp: timestamp(&value["timestamp"]),
                            span: *span,
                        })
                    })
                    .collect();
                (turns, models)
            },
        )
    }
}

impl Default for CodexBackend {
    fn default() -> Self {
        Self::from_store(default_native_store(NativeHarness::Codex))
    }
}

impl Backend for CodexBackend {
    fn kinds(&self) -> KindDeclaration {
        KindDeclaration {
            recordable: TurnSelection::only([
                TurnKind::Operator,
                TurnKind::Assistant,
                TurnKind::Reasoning,
                TurnKind::Tool,
                TurnKind::Ambient,
                TurnKind::Notice,
            ]),
            user_default: Some(UserDefault {
                kind: TurnKind::Operator,
                basis: "Codex wraps the text it puts in the user role in elements of its own, so a user message holding anything else is the operator's".to_owned(),
            }),
        }
    }

    fn history_page(
        &self,
        session: &Session,
        cursor: Option<&str>,
        bytes: usize,
    ) -> Result<crate::history::Page> {
        self.read_history(session, cursor, bytes, PageProjection::Transcript)
    }

    fn metadata_page(
        &self,
        session: &Session,
        cursor: Option<&str>,
        bytes: usize,
    ) -> Result<crate::history::Page> {
        self.read_history(session, cursor, bytes, PageProjection::Models)
    }

    fn harness(&self) -> &'static str {
        "codex"
    }

    fn store(&self) -> Option<String> {
        self.store.as_ref().map(NativeStore::coordinate)
    }

    fn store_descriptor(&self) -> Option<super::StoreDescriptor> {
        self.store
            .as_ref()
            .map(|store| super::store_descriptor_from_native(self, store))
    }

    fn store_fingerprint(&self, ceiling: usize) -> Option<super::StoreFingerprint> {
        self.store
            .as_ref()
            .and_then(|store| super::stat_tree_fingerprint(store, ceiling, self.read_bytes))
    }

    fn accounting_bases(&self) -> &'static [AccountingBasis] {
        &[AccountingBasis::RecordedTotal]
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
            |native, path| head_directory(path, native, |value| codex_own_cwd(value, native.id())),
            |native, path| {
                self.parse(native, path, ParsedTurns::TitleOnly)
                    .map(|(session, _, _)| session)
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
            |native, path| head_directory(path, native, |value| codex_own_cwd(value, native.id())),
            |native, path| {
                self.parse(native, path, ParsedTurns::All)
                    .map(|(session, turns, read)| ParsedFile {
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

    /// Locate by filename: no other session file is parsed, though the store
    /// is still walked to find it.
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
            .ok_or_else(|| anyhow!("codex session {} has no file locator", session.id))?;
        let (turns, recording, trailing_record, terminal, unmapped) =
            read_transcript(path, self.read_bytes, &session.id)?;
        let mut session = session.clone();
        session.launch = recording.opening().first().and_then(codex_launch);
        let mut transcript = transcript_from_recording(
            session,
            turns,
            tail,
            &recording,
            terminal,
            trailing_record,
            Vec::new(),
        );
        if let Some(read) = &mut transcript.read {
            read.unmapped = Some(unmapped);
        }
        let mut locations = crate::locations::LocationStream::default();
        for value in &recording.tail.values {
            if !inherited_meta(value, &transcript.session.id) {
                observe_codex_place(&mut locations, value);
            }
        }
        transcript.locations = Some(locations.finish(!recording.tail.truncated));
        Ok(transcript)
    }

    fn supports_full_search(&self) -> bool {
        true
    }

    fn stream_transcript_with(
        &self,
        session: &Session,
        replay: Option<&StreamedTranscript>,
        options: super::StreamOptions,
        turn: &mut dyn FnMut(Turn) -> Result<()>,
    ) -> Result<StreamedTranscript> {
        let path = super::session_file_path(session)
            .ok_or_else(|| anyhow!("codex session {} has no file locator", session.id))?;
        let domain = format!("file:{}", path.display());
        let mut terminal = None;
        let mut launch = None;
        let mut reader = CodexTurns::default();
        let mut locations = crate::locations::LocationStream::default();
        let mut turn_times = super::TurnStamps::new(options);
        let mut turn = super::timed(&mut turn_times, turn);
        // The session's accounting folds from the same records and gaps as
        // the turns, as `stream_session` would replay them, and its requests
        // are counted as a span read places them.
        let records = std::cell::RefCell::new(CodexRecords::placing_outside(path));
        let counted = std::cell::RefCell::new((
            Placer::new(&[]).keeping(options.timeline),
            CodexSpans::default(),
        ));
        let mut identity = super::NativeIdentity::new("codex", &session.id);
        let read = stream_jsonl_with_gaps(
            path,
            replay_pin(replay)?,
            |value, span, revision| {
                identity.check(value)?;
                let mut records = records.borrow_mut();
                records.observe(value, Some(span), revision);
                let (placer, figures) = &mut *counted.borrow_mut();
                figures.place_record(&mut records, value, placer);
                drop(records);
                let inherited = inherited_meta(value, &session.id);
                if value["type"] == "session_meta" && !inherited {
                    launch = codex_launch(value);
                }
                if !inherited {
                    observe_codex_place(&mut locations, value);
                }
                if let Some(observed) = codex_terminal(value) {
                    terminal = Some(observed);
                }
                let mut parsed = reader.parse(value);
                super::attach_record_refs(&mut parsed, &domain, Some(revision), Some(span));
                let produced = !parsed.is_empty();
                for mut parsed_turn in parsed {
                    parsed_turn.establish_origin(launch);
                    turn(parsed_turn)?;
                }
                Ok(produced)
            },
            |gap| {
                records.borrow_mut().observe_gap(gap);
                let (placer, figures) = &mut *counted.borrow_mut();
                figures.observe_gap();
                placer.unreadable();
            },
        )?;
        drop(turn);
        let mut records = records.into_inner();
        let (mut placer, mut figures) = counted.into_inner();
        figures.place_end(&mut records, &mut placer);
        for gap in &read.gaps {
            records.observe_read_gap(gap);
        }
        let mut whole = session.clone();
        records.apply(&mut whole);
        let (turn_times, requests, timeline_withheld) =
            turn_times.finish(placer.finish().timeline());
        Ok(StreamedTranscript {
            coordinates: super::StreamCoordinates::FileBytes,
            source_length: read.source_length,
            source_bounds: Vec::new(),
            source_revision: Some(read.revision),
            source_prefix_sha256: Some(read.prefix_sha256),
            skipped: read.skipped,
            trailing_record: streamed_trailing_record(read.last.as_ref(), codex_trailing_kind),
            terminal,
            gaps: read.gaps,
            notes: Vec::new(),
            unmapped: Some(reader.unmapped()),
            unrecognized_usage: 0,
            kinds: None,
            folded: Some(Box::new(FoldedSession {
                asked: session.clone(),
                whole,
            })),
            turn_times,
            requests,
            timeline_withheld,
            locations: Some(locations.finish(true)),
        })
    }

    /// A Codex child is an ordinary rollout whose header names its parent, so
    /// lineage joins two independent records: the spawn and wait calls in the
    /// parent, keyed by the agent path they name, and the headers of the
    /// store's own recordings. Only headers are read; no child's turns are.
    fn first_prompt_markers(
        &self,
        sessions: &[&Session],
    ) -> Vec<Option<Result<crate::launch_parent::LaunchMarker>>> {
        super::file_first_prompt_markers(sessions, "codex", codex_prompt_text)
    }

    fn lineage(&self, session: &Session) -> Result<Lineage> {
        let (index, path) = self.lineage_inputs(session)?;
        self.lineage_from_inputs(session, &index, path)
    }

    fn stream_lineage(&self, session: &Session) -> Result<Lineage> {
        let (index, path) = self.lineage_inputs(session)?;
        self.stream_lineage_from_inputs(session, &index, path)
    }

    fn stream_session(&self, session: &Session, read: &StreamedTranscript) -> Result<Session> {
        if let Some(whole) = read.folded_for(session) {
            return Ok(whole);
        }
        let path = super::session_file_path(session)
            .ok_or_else(|| anyhow!("codex session {} has no file locator", session.id))?;
        let records = std::cell::RefCell::new(CodexRecords::new(path, false));
        let mut identity = super::NativeIdentity::new("codex", &session.id);
        let streamed = stream_jsonl_with_gaps(
            path,
            Some(read.pin()?),
            |value, span, revision| {
                identity.check(value)?;
                records.borrow_mut().observe(value, Some(span), revision);
                Ok(false)
            },
            |gap| {
                records.borrow_mut().observe_gap(gap);
            },
        )?;
        let mut records = records.into_inner();
        for gap in &streamed.gaps {
            records.observe_read_gap(gap);
        }
        let mut whole = session.clone();
        records.apply(&mut whole);
        Ok(whole)
    }

    fn allowance_timeline(&self, session: &Session) -> Result<Option<crate::allowance::Timeline>> {
        usage::allowance_timeline(session)
    }

    /// A Codex request is a token count that moves the cumulative total,
    /// whose share is the move, or a usage record the total never moved for,
    /// whose share is its own usage, placed by its own timestamp. A span sums
    /// its requests' shares and the whole sums every request's. A total that
    /// fell restarts the count, so the request after it contributes its own
    /// total and qualifies its span `since-reset`.
    fn stream_spans(
        &self,
        session: &Session,
        read: &StreamedTranscript,
        spans: &[SpanBounds],
    ) -> Result<SpanSessions> {
        let path = super::session_file_path(session)
            .ok_or_else(|| anyhow!("codex session {} has no file locator", session.id))?;
        let state = std::cell::RefCell::new((
            CodexRecords::placing_outside(path),
            Placer::new(spans),
            CodexSpans::default(),
        ));
        let mut identity = super::NativeIdentity::new("codex", &session.id);
        let streamed = stream_jsonl_with_gaps(
            path,
            Some(read.pin()?),
            |value, span, revision| {
                identity.check(value)?;
                let (records, placer, figures) = &mut *state.borrow_mut();
                records.observe(value, Some(span), revision);
                figures.place_record(records, value, placer);
                Ok(false)
            },
            |gap| {
                let (records, placer, figures) = &mut *state.borrow_mut();
                records.observe_gap(gap);
                figures.observe_gap();
                placer.unreadable();
            },
        )?;
        let (mut records, mut placer, mut figures) = state.into_inner();
        figures.place_end(&mut records, &mut placer);
        for gap in &streamed.gaps {
            records.observe_read_gap(gap);
        }
        let mut whole = session.clone();
        records.apply(&mut whole);
        let mut notes = vec![
            "A Codex span sums its requests: each token count's move of the cumulative \
             total, and each usage record the total never moved for (a remote compaction, \
             or a request no token count followed) by its own usage. A span served by more \
             than one model, or holding a request no model was in effect for, splits its \
             figure by the model in effect at each request."
                .to_owned(),
        ];
        notes.extend(figures.whole(&mut whole));
        let placed = placer.finish();
        let figures = figures.finish(session, &whole, placed.figures());
        Ok(SpanSessions::assemble(placed, figures, whole, notes))
    }

    fn usage_observations(
        &self,
        session: &Session,
        read: Option<&crate::model::ReadEvidence>,
        options: UsageObservationOptions,
    ) -> Result<UsageObservationResult> {
        let path = super::session_file_path(session)
            .ok_or_else(|| anyhow!("codex session {} has no file locator", session.id))?;
        let read_window = read.is_none_or(|read| read.source_length > read.configured_bound);
        let records = CodexRecords::with_series(path, read_window, options);
        let records = if let Some(evidence) = read {
            if evidence
                .projection_options
                .iter()
                .any(|option| option == "full")
            {
                let prefix_sha256 = evidence.source_prefix_sha256.as_ref().ok_or_else(|| {
                    anyhow!("the full usage read has no prefix integrity evidence")
                })?;
                let records = std::cell::RefCell::new(records);
                let mut identity = super::NativeIdentity::new("codex", &session.id);
                stream_jsonl_with_gaps(
                    path,
                    Some(ReadPin {
                        length: evidence.source_length,
                        revision: evidence
                            .source_revision
                            .as_deref()
                            .ok_or_else(|| anyhow!("the full usage read has no source revision"))?,
                        prefix_sha256: Some(prefix_sha256),
                    }),
                    |value, span, revision| {
                        identity.check(value)?;
                        records.borrow_mut().observe(value, Some(span), revision);
                        Ok(false)
                    },
                    |gap| {
                        records.borrow_mut().observe_gap(gap);
                    },
                )?;
                records.into_inner()
            } else {
                let recording = super::read_recording_at(path, evidence)?;
                super::validate_recording_identity(&recording, "codex", &session.id)?;
                let mut records = records;
                records.observe_read(
                    &recording.tail.values,
                    &recording.tail.spans,
                    &recording.tail.gaps,
                    &recording.tail.source_revision,
                );
                records
            }
        } else {
            let recording = super::read_recording(path, self.read_bytes)?;
            super::validate_recording_identity(&recording, "codex", &session.id)?;
            let mut records = records;
            records.set_read_window(recording.tail.truncated);
            records.observe_read(
                &recording.tail.values,
                &recording.tail.spans,
                &recording.tail.gaps,
                &recording.tail.source_revision,
            );
            records
        };
        let mut observed = session.clone();
        let series = records.apply(&mut observed);
        Ok(UsageObservationResult {
            session: observed,
            series: series.ok_or_else(|| anyhow!("Codex did not produce an observation series"))?,
        })
    }
}

impl CodexBackend {
    fn lineage_from_inputs(
        &self,
        session: &Session,
        index: &ChildIndex,
        path: PathBuf,
    ) -> Result<Lineage> {
        let recording = read_recording(&path, self.read_bytes)?;
        super::validate_recording_identity(&recording, "codex", &session.id)?;
        let header = recording
            .opening()
            .iter()
            .find(|value| value["type"] == "session_meta")
            .map(|value| value["payload"].clone())
            .unwrap_or(Value::Null);
        let mut agents = SpawnedAgents::default();
        for value in &recording.tail.values {
            agents.observe(value);
        }
        let lineage = Lineage {
            truncation: read_bounds(&recording.tail),
            ..self.relatives(index, &path, session, &header, agents)
        };
        Ok(lineage)
    }

    fn stream_lineage_from_inputs(
        &self,
        session: &Session,
        index: &ChildIndex,
        path: PathBuf,
    ) -> Result<Lineage> {
        let mut header = None;
        let mut agents = SpawnedAgents::default();
        let mut identity = super::NativeIdentity::new("codex", &session.id);
        let read = stream_jsonl(&path, None, |value, _, _| {
            identity.check(value)?;
            if header.is_none() && value["type"] == "session_meta" {
                header = Some(value["payload"].clone());
            }
            agents.observe(value);
            Ok(false)
        })?;
        let header = header.unwrap_or(Value::Null);
        let mut lineage = self.relatives(index, &path, session, &header, agents);
        lineage.notes.extend(skipped_records_note(read.skipped));
        Ok(lineage)
    }

    /// The session's recording and the child index of the catalog's walk.
    fn lineage_inputs(&self, session: &Session) -> Result<(Arc<ChildIndex>, PathBuf)> {
        let path = super::session_file_path(session)
            .map(Path::to_path_buf)
            .ok_or_else(|| anyhow!("codex session {} has no file locator", session.id))?;
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| anyhow!("codex store is unavailable"))?;
        let index = self.lineage.current(&self.catalog, || {
            let (page, generation) =
                store.candidates_in_walk(&self.catalog, self.lineage_probe_limit);
            (
                ChildIndex::from_page(page, self.lineage_probe_limit),
                generation,
            )
        });
        Ok((index, path))
    }

    /// The relatives a rollout's header and spawned agents name, joined to the
    /// store's child rollout headers.
    fn relatives(
        &self,
        index: &ChildIndex,
        path: &Path,
        session: &Session,
        header: &Value,
        agents: SpawnedAgents,
    ) -> Lineage {
        let mut notes = index.notes.clone();
        let parent = header["parent_thread_id"].as_str().map(|native_id| {
            // A parent among the walk's candidates resolves without opening
            // it again; any other is looked up in the same walk.
            let resolved = index.ids.contains(native_id)
                || match self
                    .store
                    .as_ref()
                    .ok_or_else(|| anyhow!("codex store is unavailable"))
                    .and_then(|store| {
                        store
                            .locate_exact_in(&self.catalog, native_id)
                            .map_err(Into::into)
                    }) {
                    Ok(session) => session.is_some(),
                    Err(error) => {
                        notes.push(format!(
                            "Codex parent session {native_id} could not be resolved: {error:#}"
                        ));
                        false
                    }
                };
            ParentRef {
                resolved,
                native_id: native_id.to_owned(),
                source: "session_meta.parent_thread_id".to_owned(),
            }
        });

        let mut agents = agents.agents;
        let (probed, probe_bound) = index.children(path, &session.id);
        for child in probed {
            let entry = agents.entry(child.agent_path.clone()).or_default();
            entry.session_id = Some(child.thread_id);
            entry.nickname = child.nickname.or_else(|| entry.nickname.take());
            entry.source.push(SourceRef::File {
                path: child.path.display().to_string(),
            });
        }

        let children = agents
            .into_iter()
            .map(|(reference, agent)| ChildRef {
                role: agent.nickname.or(agent.task_name),
                model: agent.model,
                group: agent_group(&reference),
                spawned_at: agent.spawned_at,
                completed_at: agent.completed_at,
                disposition: agent.disposition,
                resolved: agent.session_id.is_some(),
                session_id: agent.session_id,
                source: agent.source,
                ..ChildRef::new(reference, self.harness())
            })
            .collect();

        if let Some(inspected) = probe_bound {
            notes.push(format!(
                "The lineage read inspected the newest {inspected} recordings in the store; \
                 an older child recording was not looked for."
            ));
        }
        let mut lineage = Lineage {
            parent,
            children,
            forked_from: header["forked_from_id"].as_str().map(str::to_owned),
            notes,
            ..Lineage::default()
        };
        // The agents are gathered by path rather than in record order.
        lineage.sort_children();
        lineage
    }
}

fn read_transcript(path: &Path, read_bytes: u64, expected: &str) -> Result<CodexTranscriptRead> {
    let recording = read_recording(path, read_bytes)?;
    super::validate_recording_identity(&recording, "codex", expected)?;
    let read = &recording.tail;
    let mut turns = Vec::new();
    let mut last_turn = None;
    let mut reader = CodexTurns::default();
    for (index, value) in read.values.iter().enumerate() {
        let mut parsed = reader.parse(value);
        super::attach_record_refs(
            &mut parsed,
            &format!("file:{}", path.display()),
            Some(&recording.tail.source_revision),
            read.spans.get(index).copied(),
        );
        if !parsed.is_empty() {
            last_turn = Some(index);
        }
        turns.extend(parsed);
    }
    let trailing_record = trailing_record(read.values.iter(), last_turn, codex_trailing_kind);
    let terminal = terminal_from_values(&read.values, codex_terminal);
    Ok((
        turns,
        recording,
        trailing_record,
        terminal,
        reader.unmapped(),
    ))
}

/// Codex records the working directory in its `session_meta` header and
/// repeats it on every `turn_context`, so either line answers the question.
fn codex_cwd(value: &Value) -> Option<&str> {
    match value["type"].as_str() {
        Some("session_meta") | Some("turn_context") => value["payload"]["cwd"].as_str(),
        _ => None,
    }
}

/// Whether `value`, already through the identity check for session `id`, is a
/// `session_meta` a fork copied from its origin. Its facts are the origin's.
fn inherited_meta(value: &Value, id: &str) -> bool {
    value["type"] == "session_meta" && value["payload"]["id"].as_str() != Some(id)
}

/// [`codex_cwd`], without the directory of an inherited `session_meta`.
fn codex_own_cwd<'a>(value: &'a Value, id: &str) -> Option<&'a str> {
    codex_cwd(value).filter(|_| !inherited_meta(value, id))
}

/// `session_meta` names the starting directory with the repository state it
/// was in; each `turn_context` names only the directory the turn ran in, so a
/// turn in another directory is a place with no branch or commit recorded.
fn observe_codex_place(locations: &mut crate::locations::LocationStream, value: &Value) {
    let at = timestamp(&value["timestamp"]);
    let payload = &value["payload"];
    match value["type"].as_str() {
        Some("session_meta") => {
            let Some(cwd) = payload["cwd"].as_str() else {
                return;
            };
            let git = &payload["git"];
            locations.observe(crate::locations::Place {
                at,
                cwd,
                branch: git["branch"].as_str(),
                head_commit: git["commit_hash"].as_str(),
                repository_url: git["repository_url"].as_str(),
            });
        }
        Some("turn_context") => {
            if let Some(cwd) = payload["cwd"].as_str() {
                locations.observe_directory(at, cwd);
            }
        }
        _ => {}
    }
}

fn codex_launch(value: &Value) -> Option<Launch> {
    if value["type"] != "session_meta" {
        return None;
    }
    match &value["payload"]["source"] {
        Value::String(source) => match source.as_str() {
            "cli" | "vscode" => Some(Launch::Interactive),
            "exec" => Some(Launch::Headless),
            _ => None,
        },
        Value::Object(source) if source.contains_key("subagent") => Some(Launch::Headless),
        _ => None,
    }
}

fn codex_terminal(value: &Value) -> Option<TerminalObservation> {
    if value["type"] != "event_msg" {
        return None;
    }
    let payload = &value["payload"];
    let payload_type = payload["type"].as_str()?;
    let explicitly_terminal = matches!(
        payload_type,
        "task_complete" | "turn_aborted" | "turn_complete" | "error"
    ) || payload["terminal"].as_bool() == Some(true)
        || payload.get("outcome").is_some()
        || payload.get("code").is_some();
    if !explicitly_terminal {
        return None;
    }
    // Codex puts the actionable failure on `error` for usage-limit task
    // completions. That nested record is the native error authority when it
    // supplies either field; the outer fields remain fallbacks for terminal
    // records written in the flatter form.
    let nested_error = payload.get("error");
    let code = nested_error
        .and_then(|error| error.get("codex_error_info"))
        .filter(|value| !value.is_null())
        .or_else(|| payload.get("code").filter(|value| !value.is_null()))
        .cloned();
    let message = nested_error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .or_else(|| payload.get("message").and_then(Value::as_str))
        .map(bounded_terminal_text);
    Some(TerminalObservation {
        record_type: value["type"].as_str()?.to_owned(),
        payload_type: Some(payload_type.to_owned()),
        timestamp: timestamp(&value["timestamp"]),
        native_id: payload["id"]
            .as_str()
            .or_else(|| payload["event_id"].as_str())
            .map(str::to_owned),
        turn_id: payload["turn_id"]
            .as_str()
            .or_else(|| payload["context"]["turn_id"].as_str())
            .map(str::to_owned),
        outcome: payload["outcome"]
            .as_str()
            .or_else(|| payload["status"].as_str())
            .map(str::to_owned),
        code,
        message,
        duration_ms: payload["duration_ms"].as_i64(),
    })
}

fn bounded_terminal_text(text: &str) -> crate::model::BoundedText {
    const MAX_TERMINAL_MESSAGE_CHARS: usize = 2_048;
    let chars = text.chars().count();
    crate::model::BoundedText {
        text: text.chars().take(MAX_TERMINAL_MESSAGE_CHARS).collect(),
        chars,
        truncated: chars > MAX_TERMINAL_MESSAGE_CHARS,
    }
}

fn codex_trailing_kind(value: &Value) -> Option<&'static str> {
    match value["type"].as_str()? {
        "session_meta" => Some("session_meta"),
        "turn_context" => Some("turn_context"),
        "event_msg" => Some("event_msg"),
        "world_state" => Some("world_state"),
        _ => None,
    }
}

/// The text of a Codex user message, its input texts joined by line feeds.
fn codex_prompt_text(value: &Value) -> Option<String> {
    let payload = &value["payload"];
    if value["type"] != "response_item" || payload["type"] != "message" || payload["role"] != "user"
    {
        return None;
    }
    let texts = payload["content"]
        .as_array()?
        .iter()
        .filter(|item| item["type"] == "input_text")
        .filter_map(|item| item["text"].as_str())
        .collect::<Vec<_>>();
    (!texts.is_empty()).then(|| texts.join("\n"))
}

/// The effort a `turn_context` names. Current rollouts write `effort`; older
/// ones wrote `reasoning_effort`, or kept it in the collaboration mode's
/// settings.
fn turn_context_effort(payload: &Value) -> Option<&str> {
    payload["effort"]
        .as_str()
        .or_else(|| payload["reasoning_effort"].as_str())
        .or_else(|| payload["collaboration_mode"]["settings"]["reasoning_effort"].as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_STORE: AtomicUsize = AtomicUsize::new(0);

    struct Store(PathBuf);

    impl Drop for Store {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    /// A child header discovery cannot open is a coverage note naming its
    /// source and I/O cause, on bounded and streamed lineage alike, and no
    /// child.
    fn unreadable_child_header(full: bool) {
        use std::os::unix::fs::PermissionsExt;
        let root = Store(std::env::temp_dir().join(format!(
            "tapes-child-probe-{}-{}",
            std::process::id(),
            NEXT_STORE.fetch_add(1, Ordering::Relaxed)
        )));
        fs::create_dir_all(&root.0).unwrap();
        let parent_id = "00000000-0000-0000-0000-000000000001";
        let child_id = "00000000-0000-0000-0000-000000000002";
        let parent_path = root
            .0
            .join(format!("rollout-2026-01-01T10-00-00-{parent_id}.jsonl"));
        let child_path = root
            .0
            .join(format!("rollout-2026-01-01T11-00-00-{child_id}.jsonl"));
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/codex")
                .join(parent_path.file_name().unwrap()),
            &parent_path,
        )
        .unwrap();
        fs::write(
            &child_path,
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "session_meta",
                    "payload": {
                        "id": child_id,
                        "parent_thread_id": parent_id,
                        "agent_path": "/root/worker"
                    }
                })
            ),
        )
        .unwrap();
        fs::set_permissions(&child_path, fs::Permissions::from_mode(0o000)).unwrap();
        let backend = CodexBackend::new(&root.0);
        let parent = backend.locate(parent_id).unwrap().unwrap();
        let lineage = if full {
            backend.stream_lineage(&parent)
        } else {
            backend.lineage(&parent)
        }
        .unwrap();
        fs::set_permissions(&child_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(lineage.children.is_empty(), "{lineage:?}");
        let source = child_path.display().to_string();
        assert!(
            lineage
                .notes
                .iter()
                .any(|note| note.contains(&source) && note.contains("PermissionDenied")),
            "{lineage:?}"
        );
    }

    #[test]
    fn bounded_lineage_notes_an_unreadable_child_header() {
        unreadable_child_header(false);
    }

    #[test]
    fn streamed_lineage_notes_an_unreadable_child_header() {
        unreadable_child_header(true);
    }

    fn write_rollout(root: &Path, hour: u32, id: &str, parent: Option<&str>) {
        let mut payload = serde_json::json!({"id": id, "timestamp": "2026-01-01T10:00:00Z"});
        if let Some(parent) = parent {
            payload["parent_thread_id"] = serde_json::json!(parent);
            payload["agent_path"] = serde_json::json!(format!("/root/{id}"));
        }
        fs::write(
            root.join(format!("rollout-2026-01-01T{hour:02}-00-00-{id}.jsonl")),
            format!(
                "{}\n",
                serde_json::json!({"type": "session_meta", "payload": payload})
            ),
        )
        .unwrap();
    }

    /// Claim: a child index built from one walk while a clone's named lookup
    /// misses and walks the store again is labelled with the walk it was
    /// built from, so the next lineage read rebuilds it from the newer walk
    /// and finds the child that walk holds. Rejects stamping an index with
    /// the catalog's walk count after building it, which labels the older
    /// candidates current and keeps omitting the child.
    #[test]
    fn an_index_built_across_a_walk_taken_again_is_rebuilt_from_the_newer_walk() {
        let root = Store(std::env::temp_dir().join(format!(
            "tapes-child-walk-{}-{}",
            std::process::id(),
            NEXT_STORE.fetch_add(1, Ordering::Relaxed)
        )));
        fs::create_dir_all(&root.0).unwrap();
        let parent = "01a20000-0000-7000-8000-000000000001";
        let first = "01a20000-0000-7000-8000-000000000002";
        let late = "01a20000-0000-7000-8000-000000000003";
        write_rollout(&root.0, 10, parent, None);
        write_rollout(&root.0, 11, first, Some(parent));
        let backend = CodexBackend::new(&root.0);
        let clone = backend.clone();
        let store = backend.store.clone().unwrap();
        let index = backend.lineage.current(&backend.catalog, || {
            let (page, generation) = store.candidates_in_walk(&backend.catalog, MAX_LINEAGE_PROBES);
            // A clone finds a child written after this walk, walking again.
            write_rollout(&root.0, 12, late, Some(parent));
            assert!(clone.locate(late).unwrap().is_some());
            (ChildIndex::from_page(page, MAX_LINEAGE_PROBES), generation)
        });
        assert_eq!(index.children.len(), 1, "built from the first walk");
        assert_eq!(backend.catalog_walks(), 2);
        let session = backend.locate(parent).unwrap().unwrap();
        let mut children = backend
            .lineage(&session)
            .unwrap()
            .children
            .into_iter()
            .filter_map(|child| child.session_id)
            .collect::<Vec<_>>();
        children.sort();
        assert_eq!(children, vec![first.to_owned(), late.to_owned()]);
    }

    /// Claim: lineage input collection passes the probe limit into discovery
    /// so older rollouts past the newest-first bound are never probed, while
    /// newer children are still indexed and the bound note reports how many
    /// recordings were inspected.
    #[test]
    fn bounded_lineage_inputs_stop_probing_at_limit_newest_first() {
        use std::time::{Duration, UNIX_EPOCH};

        let root = Store(std::env::temp_dir().join(format!(
            "tapes-child-bound-{}-{}",
            std::process::id(),
            NEXT_STORE.fetch_add(1, Ordering::Relaxed)
        )));
        fs::create_dir_all(&root.0).unwrap();

        let parent = "01a30000-0000-7000-8000-000000000001";
        let oldest_corrupt = "01a30000-0000-7000-8000-000000000002";
        let older_child = "01a30000-0000-7000-8000-000000000003";
        let newer_child_a = "01a30000-0000-7000-8000-000000000004";
        let newer_child_b = "01a30000-0000-7000-8000-000000000005";

        let corrupt_path = root.0.join(format!(
            "rollout-2026-01-01T08-00-00-{oldest_corrupt}.jsonl"
        ));
        fs::write(
            &corrupt_path,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":null}}\n",
        )
        .unwrap();
        write_rollout(&root.0, 9, older_child, Some(parent));
        write_rollout(&root.0, 10, newer_child_a, Some(parent));
        write_rollout(&root.0, 11, newer_child_b, Some(parent));
        write_rollout(&root.0, 12, parent, None);

        let set_mtime = |path: &Path, secs: u64| {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(
                    fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(secs)),
                )
                .unwrap();
        };
        set_mtime(&corrupt_path, 10);
        set_mtime(
            &root
                .0
                .join(format!("rollout-2026-01-01T09-00-00-{older_child}.jsonl")),
            20,
        );
        set_mtime(
            &root
                .0
                .join(format!("rollout-2026-01-01T10-00-00-{newer_child_a}.jsonl")),
            30,
        );
        set_mtime(
            &root
                .0
                .join(format!("rollout-2026-01-01T11-00-00-{newer_child_b}.jsonl")),
            40,
        );
        set_mtime(
            &root
                .0
                .join(format!("rollout-2026-01-01T12-00-00-{parent}.jsonl")),
            50,
        );

        let backend = CodexBackend::new(&root.0).with_lineage_probe_limit(3);
        let session = backend.locate(parent).unwrap().unwrap();
        let lineage = backend.lineage(&session).unwrap();
        let mut children: Vec<String> = lineage
            .children
            .iter()
            .filter_map(|child| child.session_id.clone())
            .collect();
        children.sort();
        assert_eq!(
            children,
            vec![newer_child_a.to_owned(), newer_child_b.to_owned()]
        );
        assert!(
            lineage
                .notes
                .iter()
                .any(|note| note.contains("inspected the newest 3 recordings in the store")),
            "{:?}",
            lineage.notes
        );
        assert!(
            !lineage
                .notes
                .iter()
                .any(|note| note.contains("Codex lineage candidate:")),
            "rollouts past the probe bound must not be probed: {:?}",
            lineage.notes
        );
        assert_eq!(backend.catalog_walks(), 1);
    }
}
