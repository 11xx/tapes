use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use serde_json::Value;

mod billing;
mod lineage;
mod turns;

pub(crate) use turns::{claude_user_kind, parse_turns, persisted_mapping_matches};

use billing::{
    carried_identity, claude_request_tokens, claude_usage_detail, covering_cost_state,
    failure_reason, newest_cost_state, reconcile_source, recorded_accounting, ClaudeRequests,
    RequestFacts, RequestTokens,
};
use lineage::{
    carried_from, check_child_agent, child_ending, session_component, subagent_files,
    subagent_transcript_count, visit_subagent_transcripts, AgentCalls, ChildIdentity,
    RecordIdentity,
};
use turns::{claude_selections, interrupts_selection, request_blob};

use super::{
    accounting_for, bounded_launch, default_native_store, enrich_native_session, head_directory,
    list_discovered_files, list_discovered_files_with_search, merge_launch, read_bounds,
    read_recording, replay_pin, skipped_records_note, stream_jsonl, stream_jsonl_matching,
    stream_jsonl_with_gaps, streamed_trailing_record, timestamp, trailing_record, transcript,
    transcript_from_recording, ActivityRange, Backend, FoldedSession, Jsonl, Listing, ParsedFile,
    ParsedTurns, Query, ReadPin, StreamedChild, StreamedTranscript, UnmappedTally,
};
use crate::history::PageProjection;
use crate::lineage::{ChildRef, Lineage, SourceRef};
use crate::model::{
    derive_title, AccountingBasis, AccountingCoverage, KindDeclaration, Launch, Model, Role,
    Session, SourceDescriptor, TrailingRecord, Transcript, Turn, TurnKind, TurnSelection,
};
use crate::overlap::CopyEvidence;
use crate::reconcile::{FailureReason, FamilyLedger, Reconciliation, SourceRole};
use crate::span::{Placer, SpanBounds, SpanSessions};
use agent_tapes_discovery::{
    Harness as NativeHarness, IdentityBasis, NativeSession, NativeStore, StoreCatalog,
};

#[derive(Clone, Debug)]
pub struct ClaudeBackend {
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

impl ClaudeBackend {
    /// A backend over the Claude store at `root`. Its listings answer from
    /// one walk of the store taken at first use; a consumer that holds the
    /// backend and needs a listing that sees later recordings builds a new
    /// backend. A named lookup sees later recordings either way.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            store: Some(NativeStore::claude(root)),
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
            .ok_or_else(|| anyhow!("Claude native session {} has no file locator", native.id()))?;
        let (session, _, _) = self.parse(&native, path, ParsedTurns::TitleOnly)?;
        Ok(Some(enrich_native_session(&native, session)?))
    }

    fn source(&self, path: &Path) -> SourceDescriptor {
        let mut source = SourceDescriptor::installed("claude", path.display().to_string());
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
        self.parse_with_identity(
            path,
            native.id(),
            native.identity_basis() == Some(IdentityBasis::Header),
            None,
            wanted,
        )
    }

    fn parse_with_parent(
        &self,
        path: &Path,
        native_id: &str,
        child: &str,
    ) -> Result<(Session, Vec<Turn>, Jsonl)> {
        self.parse_with_identity(path, native_id, true, Some(child), ParsedTurns::All)
    }

    fn parse_with_identity(
        &self,
        path: &Path,
        native_id: &str,
        require_identity_record: bool,
        child: Option<&str>,
        wanted: ParsedTurns,
    ) -> Result<(Session, Vec<Turn>, Jsonl)> {
        let recording = read_recording(path, self.read_bytes)?;
        let opening = recording.opening();
        let read = &recording.tail;
        let mut identity_seen = false;
        let mut child_identity = child.map(|_| ChildIdentity::new(native_id, path));
        for value in opening.iter().chain(&read.values) {
            if let Some(identity) = child_identity.as_mut() {
                identity_seen |= identity.check(value)?;
            } else if let Some(id) = value.get("sessionId") {
                identity_seen = true;
                if id.as_str() != Some(native_id) {
                    anyhow::bail!(
                        "Claude record contains a different or invalid native session ID"
                    );
                }
            }
        }
        if let Some(reference) = child {
            for value in opening.iter().chain(&read.values) {
                check_child_agent(value, reference)?;
            }
        }
        if require_identity_record && !identity_seen {
            if child.is_some() {
                anyhow::bail!("child recording has no native parent identity evidence");
            }
            anyhow::bail!("Claude recording has no native session identity evidence");
        }
        let (started_at, last_activity_at) = recording
            .time_range()
            .map_or((None, None), |(started, activity)| {
                (Some(started), Some(activity))
            });
        // Claude repeats the session id and working directory on every message
        // line. The opening is consulted first; it also covers a transcript
        // past the bounded read whose remaining tail is all tool output and
        // carries no `cwd`.
        let directory = opening
            .iter()
            .chain(&read.values)
            .find_map(claude_cwd)
            .map(PathBuf::from);
        let title = read
            .values
            .iter()
            .rev()
            .find_map(|value| value["aiTitle"].as_str())
            .map(str::to_owned);
        let model = read.values.iter().rev().find_map(claude_model);
        let launch = bounded_launch(
            claude_launch(opening.iter().chain(&read.values)),
            read.truncated,
        );
        let (model_observation, model_selections) = claude_selections(read);
        let mut turns = Vec::new();
        let all = wanted == ParsedTurns::All;
        for (index, value) in read.values.iter().enumerate().filter(|_| all) {
            let mut parsed = counted_turns(value);
            super::attach_record_refs(
                &mut parsed,
                &format!("file:{}", path.display()),
                Some(&read.source_revision),
                read.spans.get(index).copied(),
            );
            for turn in &mut parsed {
                crate::artifact::attach_tokens(turn, native_id, &self.source(path));
            }
            turns.extend(parsed);
        }
        let requests = claude_request_tokens(&read.values);
        let observed_cost_state = newest_cost_state(&read.values);
        let cost_state = covering_cost_state(observed_cost_state, requests.tokens.as_ref());
        let (tokens, cost, basis) = recorded_accounting(cost_state, requests.tokens);
        // A cost-state record is cumulative for the whole session wherever the
        // read reached it; only a sum over the read's requests is bounded by
        // the read.
        let coverage = if basis == AccountingBasis::RecordedTotal || !read.truncated {
            AccountingCoverage::Session
        } else {
            AccountingCoverage::ReadWindow
        };
        let accounting = accounting_for(
            tokens.as_ref(),
            cost.as_ref(),
            &requests.coverage,
            basis,
            coverage,
        );
        let usage_detail = claude_usage_detail(
            observed_cost_state,
            requests.dimensions,
            requests.coverage,
            RequestFacts {
                by_model: requests.by_model,
                failures: requests.failures,
                unrecognized_usage: requests.unrecognized_usage,
                placeholders: requests.placeholders,
                uses: requests.uses,
                billing: super::bounded_billing(requests.billing, read.truncated),
                // A bounded read's requests do not cover its totals.
                chain: requests.chain.filter(|_| !read.truncated),
                timed: requests.timed,
            },
            basis,
            tokens.as_ref(),
        );
        let usage_detail = match usage_detail {
            Some(mut detail) if read.truncated && basis == AccountingBasis::RecordedTotal => {
                detail.accounting_notes.push(
                    "The read is bounded, so its requests do not show what part of the recorded \
                     total they explain; --full names the part no request explains."
                        .to_owned(),
                );
                Some(detail)
            }
            detail => detail,
        };

        let mut session = Session {
            id: native_id.to_owned(),
            source: self.source(path),
            metadata: None,
            model,
            model_observation,
            model_selections,
            launch,
            title,
            derived_title: None,
            derived_title_truncated: None,
            directory,
            started_at,
            last_activity_at,
            live: None,
            cost,
            tokens,
            accounting,
            start_uncertain: recording.start_uncertain(),
            occurrence: None,
            usage_detail,
            list_price_estimate: None,
            t3: None,
        };
        let mut copies = CopyEvidence::default();
        for value in opening.iter().chain(&read.values) {
            observe_copies(&mut copies, value);
        }
        let quota = claude_quota_observations(opening.iter().chain(&read.values));
        if !quota.is_empty() {
            session
                .usage_detail
                .get_or_insert_with(Default::default)
                .quota_observations = quota;
        }
        session.record_copy_evidence(copies);
        let session = super::with_unreadable_records(session, read.skipped);
        // The opening is the start of the file, so its first user turn is the
        // session's first user turn even when the tail cannot see it.
        let session = if read.truncated {
            session.with_derived_title_from(opening.iter().flat_map(counted_turns))
        } else if all {
            session.with_derived_title(&turns)
        } else {
            session.with_derived_title_from(read.values.iter().flat_map(counted_turns))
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
            "claude",
            path,
            cursor,
            bytes,
            projection,
            |values, spans, revision| {
                let turns = if projection == PageProjection::Transcript {
                    values
                        .iter()
                        .zip(spans)
                        .flat_map(|(value, span)| {
                            let mut turns = parse_turns(value);
                            super::attach_record_refs(
                                &mut turns,
                                &format!("file:{}", path.display()),
                                Some(revision),
                                Some(*span),
                            );
                            for turn in &mut turns {
                                crate::artifact::attach_tokens(turn, &session.id, &session.source);
                            }
                            turns
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let models = values
                    .iter()
                    .zip(spans)
                    .filter_map(|(value, span)| {
                        Some(crate::history::ModelObservation {
                            model: claude_model(value)?,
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

impl Default for ClaudeBackend {
    fn default() -> Self {
        Self::from_store(default_native_store(NativeHarness::Claude))
    }
}

impl Backend for ClaudeBackend {
    /// Claude writes a sender field, a meta flag, or an envelope of its own on
    /// every user record that is not a person's, so a record with none of
    /// them stays `unknown` rather than taking a default.
    fn kinds(&self) -> KindDeclaration {
        KindDeclaration {
            recordable: TurnSelection::only(TurnKind::ALL),
            user_default: None,
        }
    }

    /// A Claude parent's subagents are recordings under its own directory
    /// that no listing returns, named `<parent>::<agent>` as a child read
    /// names them. A subagent carried over from the session it was spawned
    /// under is that session's child, and only its identity is read here.
    fn window_children(&self, session: &Session) -> (Vec<Session>, Vec<String>) {
        let Ok(path) = self.recording(session) else {
            return (Vec::new(), Vec::new());
        };
        let files = match subagent_files(&path) {
            Ok(files) => files,
            Err(error) => {
                return (
                    Vec::new(),
                    vec![format!(
                        "{} (claude): subagents unenumerated: {error:#}",
                        session.id
                    )],
                )
            }
        };
        let parsed = crate::parallel::map(&files, |file| {
            self.parse_with_identity(
                &file.transcript,
                &session.id,
                true,
                Some(&file.agent_id),
                ParsedTurns::TitleOnly,
            )
            .map(|(child, _, _)| child)
        });
        let mut children = Vec::new();
        let mut failures = Vec::new();
        for (file, parsed) in files.into_iter().zip(parsed) {
            match parsed {
                Ok(_) if file.carried_from.is_some() => {}
                Ok(mut child) => {
                    child.id = format!("{}::{}", session.id, file.agent_id);
                    if let Some(location) = child.source.location.as_mut() {
                        location.native_path = Some(file.transcript.clone());
                    }
                    children.push(child);
                }
                Err(error) => failures.push(format!(
                    "{}::{} (claude): {error:#}",
                    session.id, file.agent_id
                )),
            }
        }
        (children, failures)
    }

    /// A parent whose subagent recordings were written at or after `since`.
    /// A recording's modification time is no earlier than the newest record
    /// written to it, so a child that spent since then is never missed; the
    /// window read decides from the records whether it did. A recording
    /// carried over from another session nominates that session, under
    /// whose own directory it lies, and not this one.
    fn window_parents(&self, since: chrono::DateTime<chrono::Utc>) -> (Vec<Session>, Vec<String>) {
        let Some(store) = self.store.as_ref() else {
            return (Vec::new(), Vec::new());
        };
        let page = store.candidates_in(&self.catalog, usize::MAX);
        let mut parents = Vec::new();
        let mut failures = page
            .failures
            .iter()
            .map(|failure| format!("claude window parents: {failure}"))
            .collect::<Vec<_>>();
        for native in &page.records {
            let Some(path) = native.locator() else {
                continue;
            };
            let mut written = false;
            let visited = visit_subagent_transcripts(path, |_, transcript| {
                if carried_from(native.id(), &transcript).is_some() {
                    return;
                }
                written |= fs::metadata(&transcript)
                    .and_then(|metadata| metadata.modified())
                    .is_ok_and(|modified| chrono::DateTime::<chrono::Utc>::from(modified) >= since);
            });
            if let Err(error) = visited {
                failures.push(format!(
                    "{} (claude): subagents unenumerated: {error:#}",
                    native.id()
                ));
                continue;
            }
            if !written {
                continue;
            }
            match self
                .parse(native, path, ParsedTurns::TitleOnly)
                .and_then(|(session, _, _)| super::enrich_native_session(native, session))
            {
                Ok(session) => parents.push(session),
                Err(error) => failures.push(format!("{} (claude): {error:#}", native.id())),
            }
        }
        (parents, failures)
    }

    fn child_transcript(&self, parent: &Session, reference: &str) -> Result<Transcript> {
        let path = child_recording(parent, reference)?;
        let (mut session, turns, read) = self.parse_with_parent(&path, &parent.id, reference)?;
        session.id = format!("{}::{reference}", parent.id);
        if let Some(location) = session.source.location.as_mut() {
            location.native_path = Some(path);
        }
        let last_turn = read
            .values
            .iter()
            .rposition(|value| !parse_turns(value).is_empty());
        let trailing = trailing_record(read.values.iter(), last_turn, claude_trailing_kind);
        let locations = claude_locations(&read);
        let mut child = transcript(session, turns, usize::MAX, &read, trailing, Vec::new());
        child.locations = Some(locations);
        Ok(child)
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
        "claude"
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
        &[
            AccountingBasis::SummedRequests,
            AccountingBasis::RecordedTotal,
        ]
    }

    fn available(&self) -> bool {
        self.store.as_ref().is_some_and(NativeStore::available)
    }

    fn list_titles(&self, query: &Query) -> Result<Listing> {
        let Some(store) = self.store.as_ref() else {
            return Ok(Listing::default());
        };
        let page = store.candidates_in(&self.catalog, query.ceiling);
        let mut listing = Listing {
            scanned: page.scanned,
            scan_truncated: !page.complete,
            unavailable: page.failures.iter().map(ToString::to_string).collect(),
            unavailable_ids: page.unreadable_ids.clone(),
            ..Listing::default()
        };
        for native in page.records {
            let Some(path) = native.locator() else {
                listing.unavailable.push(format!(
                    "Claude session {}: native file locator is missing",
                    native.id()
                ));
                listing.unavailable_ids.push(native.id().to_owned());
                continue;
            };
            let (session, _, read) = match self.parse(&native, path, ParsedTurns::TitleOnly) {
                Ok(parsed) => parsed,
                Err(error) => {
                    listing
                        .unavailable
                        .push(format!("Claude session {}: {error:#}", native.id()));
                    listing.unavailable_ids.push(native.id().to_owned());
                    continue;
                }
            };
            let session = match enrich_native_session(&native, session) {
                Ok(session) => session,
                Err(error) => {
                    listing
                        .unavailable
                        .push(format!("Claude session {}: {error:#}", native.id()));
                    listing.unavailable_ids.push(native.id().to_owned());
                    continue;
                }
            };
            if let Some(scope) = query.scope {
                match session.directory.as_deref() {
                    Some(directory) if !scope.contains(directory) => continue,
                    None => {
                        listing.unavailable.push(format!(
                            "Claude session {}: unknown project scope",
                            native.id()
                        ));
                        listing.unavailable_ids.push(native.id().to_owned());
                        continue;
                    }
                    _ => {}
                }
            }
            if read.skipped > 0 || (read.truncated && session.title.is_none()) {
                listing.unsearched.push(format!(
                    "{} (claude): incomplete recorded-title evidence",
                    session.id
                ));
            }
            listing.sessions.push(session);
        }
        Ok(listing)
    }

    fn list(&self, query: &Query) -> Result<Listing> {
        let Some(store) = self.store.as_ref() else {
            return Ok(Listing::default());
        };
        let mut listing = list_discovered_files(
            (store, &self.catalog),
            query,
            |native, path| head_directory(path, native, claude_cwd),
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
            |native, path| head_directory(path, native, claude_cwd),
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

    /// Resolve native identity before reading normalized transcript metadata.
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
            .ok_or_else(|| anyhow!("claude session {} has no file locator", session.id))?;
        let (turns, recording, trailing_record, unmapped) =
            read_transcript(path, self.read_bytes, session)?;
        let notes = subagent_notes(path);
        let mut session = session.clone();
        session.model = recording.tail.values.iter().rev().find_map(claude_model);
        let opening = recording.opening();
        session.launch = bounded_launch(
            claude_launch(opening.iter().chain(&recording.tail.values)),
            recording.tail.truncated,
        );
        (session.model_observation, session.model_selections) = claude_selections(&recording.tail);
        let mut transcript = transcript_from_recording(
            session,
            turns,
            tail,
            &recording,
            None,
            trailing_record,
            notes,
        );
        if let Some(read) = &mut transcript.read {
            read.unmapped = Some(unmapped);
        }
        transcript.locations = Some(claude_locations(&recording.tail));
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
            .ok_or_else(|| anyhow!("claude session {} has no file locator", session.id))?;
        let mut identity = RecordIdentity::of(session);
        // The launch is the whole recording's, so it is fixed before the
        // first turn is handed over. A replay takes it from the read it
        // replays, which folded the same bytes; any other read finds it in a
        // pass of its own, reading each line's entrypoint without decoding
        // the record. The records' identity is checked by the pass that
        // follows, over the same bytes.
        let opening;
        let (launch, pin) = match replay.and_then(|read| read.folded.as_deref()) {
            Some(folded) => (folded.whole.launch, replay_pin(replay)?),
            None => {
                let mut launch = None;
                opening = stream_jsonl_matching(
                    path,
                    replay_pin(replay)?,
                    |line| {
                        launch = scan_launch(launch, line);
                        false
                    },
                    |_, _, _| Ok(false),
                )?;
                (launch, Some(opening.pin()))
            }
        };
        let domain = format!("file:{}", path.display());
        let mut unmapped = UnmappedTally::default();
        // The session's accounting folds from the same records as the turns,
        // as `stream_session` would replay them; a subagent recording keeps
        // its requests in time for its parent's family read.
        let mut records = ClaudeRecords::default();
        if session.id.contains("::") {
            records.requests = RequestTokens::timed();
        }
        let records = std::cell::RefCell::new(records);
        // Its requests are counted as a span read places them.
        let mut requests = ClaudeRequests::default();
        let placer = std::cell::RefCell::new(Placer::new(&[]).keeping(options.timeline));
        let mut turn_times = super::TurnStamps::new(options);
        let mut turn = super::timed(&mut turn_times, turn);
        let read = stream_jsonl_with_gaps(
            path,
            pin,
            |value, span, revision| {
                identity.check(value)?;
                records.borrow_mut().observe(value);
                requests.place(value, &mut placer.borrow_mut());
                let mut parsed = parse_turns(value);
                if parsed.is_empty() {
                    count_unmapped(&mut unmapped, value);
                }
                super::attach_record_refs(&mut parsed, &domain, Some(revision), Some(span));
                for parsed_turn in &mut parsed {
                    crate::artifact::attach_tokens(parsed_turn, &session.id, &session.source);
                }
                let produced = !parsed.is_empty();
                for mut parsed_turn in parsed {
                    parsed_turn.establish_origin(launch);
                    turn(parsed_turn)?;
                }
                Ok(produced)
            },
            |_| {
                records.borrow_mut().selections.interrupt();
                placer.borrow_mut().unreadable();
            },
        )?;
        drop(turn);
        let mut records = records.into_inner();
        let placer = placer.into_inner();
        let locations = std::mem::take(&mut records.locations).finish(true);
        let mut whole = session.clone();
        records.apply(&mut whole);
        let whole = super::with_unreadable_records(whole, read.skipped);
        let (turn_times, requests, timeline_withheld) =
            turn_times.finish(placer.finish().timeline());
        Ok(StreamedTranscript {
            terminal: None,
            coordinates: super::StreamCoordinates::FileBytes,
            source_length: read.source_length,
            source_bounds: Vec::new(),
            source_revision: Some(read.revision),
            source_prefix_sha256: Some(read.prefix_sha256),
            skipped: read.skipped,
            trailing_record: streamed_trailing_record(read.last.as_ref(), claude_trailing_kind),
            gaps: read.gaps,
            notes: subagent_notes(path),
            unmapped: Some(unmapped.finish()),
            unrecognized_usage: 0,
            kinds: None,
            folded: Some(Box::new(FoldedSession {
                asked: session.clone(),
                whole,
            })),
            turn_times,
            requests,
            timeline_withheld,
            locations: Some(locations),
        })
    }

    /// A Claude session's children are the subagent transcripts under its own
    /// directory and the `Agent` calls its records hold. The parent names
    /// them; a plugin-steered child's bounded ending can establish completion.
    /// Enumeration and child-ending I/O failures leave lineage unreadable.
    /// A subagent's recording names its parent by where it is kept, so only
    /// a top-level session's first prompt is read.
    fn first_prompt_markers(
        &self,
        sessions: &[&Session],
    ) -> Vec<Option<Result<crate::launch_parent::LaunchMarker>>> {
        let mut markers =
            super::file_first_prompt_markers(sessions, "claude", claude_prompt_text).into_iter();
        sessions
            .iter()
            .map(|session| {
                markers
                    .next()
                    .flatten()
                    .filter(|_| !session.id.contains("::"))
            })
            .collect()
    }

    fn lineage(&self, session: &Session) -> Result<Lineage> {
        let path = self.recording(session)?;
        let recording = read_recording(&path, self.read_bytes)?;
        let mut identity = RecordIdentity::of(session);
        for value in recording.opening().iter().chain(&recording.tail.values) {
            identity.check(value)?;
        }
        let read = &recording.tail;
        let mut calls = AgentCalls::default();
        for value in &read.values {
            calls.observe(value);
        }
        Ok(Lineage {
            truncation: read_bounds(read),
            ..self.relatives(&path, &session.id, calls)?
        })
    }

    fn stream_lineage(&self, session: &Session) -> Result<Lineage> {
        let path = self.recording(session)?;
        let mut calls = AgentCalls::default();
        let mut identity = RecordIdentity::of(session);
        let read = stream_jsonl(&path, None, |value, _, _| {
            identity.check(value)?;
            calls.observe(value);
            Ok(false)
        })?;
        let mut lineage = self.relatives(&path, &session.id, calls)?;
        lineage.notes.extend(skipped_records_note(read.skipped));
        Ok(lineage)
    }

    fn stream_session(&self, session: &Session, read: &StreamedTranscript) -> Result<Session> {
        if let Some(whole) = read.folded_for(session) {
            return Ok(whole);
        }
        let path = self.recording(session)?;
        let records = std::cell::RefCell::new(ClaudeRecords::default());
        let mut identity = RecordIdentity::of(session);
        stream_jsonl_with_gaps(
            &path,
            Some(read.pin()?),
            |value, _, _| {
                identity.check(value)?;
                records.borrow_mut().observe(value);
                Ok(false)
            },
            |_| {
                records.borrow_mut().selections.interrupt();
            },
        )?;
        let records = records.into_inner();
        let mut whole = session.clone();
        records.apply(&mut whole);
        Ok(super::with_unreadable_records(whole, read.skipped))
    }

    /// A Claude request is placed by the timestamp of its first record, and
    /// every later record of the same request id joins it. A cost-state is
    /// a running total, so no span can hold it: every figure, the whole
    /// included, sums requests, and each carries apart the share of what the
    /// newest total holds beyond its requests that the totals' intervals
    /// place in it. A subagent recording keeps its requests in time for its
    /// parent's family read.
    fn stream_spans(
        &self,
        session: &Session,
        read: &StreamedTranscript,
        spans: &[SpanBounds],
    ) -> Result<SpanSessions> {
        let path = self.recording(session)?;
        let placer = Placer::new(spans);
        let mut figures = (0..placer.figures())
            .map(|_| ClaudeRecords::default())
            .collect::<Vec<_>>();
        let mut records = ClaudeRecords::default();
        if session.id.contains("::") {
            records.requests = RequestTokens::timed();
        }
        let state = std::cell::RefCell::new((records, placer));
        let mut requests = ClaudeRequests::default();
        let mut cost_states = 0usize;
        let mut newest_cost_state = None;
        let mut identity = RecordIdentity::of(session);
        stream_jsonl_with_gaps(
            &path,
            Some(read.pin()?),
            |value, _, _| {
                identity.check(value)?;
                let (records, placer) = &mut *state.borrow_mut();
                if value["type"] == "cost-state" {
                    cost_states += 1;
                    records.requests.add(value);
                    newest_cost_state = Some(value.clone());
                    return Ok(false);
                }
                records.observe(value);
                let Some(held) = requests.place(value, placer) else {
                    return Ok(false);
                };
                for index in held {
                    figures[index].observe(value);
                }
                Ok(false)
            },
            |_| {
                let (records, placer) = &mut *state.borrow_mut();
                records.selections.interrupt();
                placer.unreadable();
            },
        )?;
        let (records, placer) = state.into_inner();
        let mut whole = session.clone();
        records.apply(&mut whole);
        let mut figures = figures
            .into_iter()
            .map(|records| {
                let mut figure = session.clone();
                records.apply(&mut figure);
                crate::span::keep_identity(&mut figure, &whole);
                figure
            })
            .collect::<Vec<_>>();
        // A total below the request sum is set aside, as a whole read sets
        // it aside, and explains nothing.
        let placed = covering_cost_state(newest_cost_state.as_ref(), whole.tokens.as_ref())
            .and_then(|_| whole.usage_detail.as_ref()?.recorded_chain.as_ref())
            .and_then(|chain| chain.accrual(None).place(spans));
        if let Some(placed) = placed {
            for (figure, unexplained) in figures
                .iter_mut()
                .zip(placed.spans.into_iter().chain([placed.remainder]))
            {
                figure
                    .usage_detail
                    .get_or_insert_with(Default::default)
                    .unexplained = Some(unexplained);
            }
            whole
                .usage_detail
                .get_or_insert_with(Default::default)
                .unexplained = Some(placed.whole);
        }
        let notes = match cost_states {
            0 => Vec::new(),
            count => vec![format!(
                "{count} recorded totals (cost-state) each cover one run up to where it was \
                 written, not a span; they are withheld, every figure here sums the \
                 recording's requests, and `unexplained` places what the newest total holds \
                 beyond them."
            )],
        };
        Ok(SpanSessions::assemble(
            placer.finish(),
            figures,
            whole,
            notes,
        ))
    }

    fn usage_reconciliation(&self, session: &Session) -> Result<Reconciliation> {
        self.reconcile_family(session, None)
    }

    /// The parent's records were validated by `read`, which streamed every
    /// one through the same identity check, so its prefix is replayed once.
    fn usage_reconciliation_after(
        &self,
        session: &Session,
        read: &StreamedTranscript,
    ) -> Result<Reconciliation> {
        self.reconcile_family(session, Some(read.pin()?))
    }

    fn stream_child_transcript(
        &self,
        parent: &Session,
        reference: &str,
        turn: &mut dyn FnMut(Turn) -> Result<()>,
    ) -> Result<StreamedChild> {
        self.replay_child_transcript(parent, reference, None, turn)
    }

    fn replay_child_transcript(
        &self,
        parent: &Session,
        reference: &str,
        replay: Option<&StreamedTranscript>,
        turn: &mut dyn FnMut(Turn) -> Result<()>,
    ) -> Result<StreamedChild> {
        let path = child_recording(parent, reference)?;
        let mut launch = None;
        let opening = stream_jsonl_matching(
            &path,
            replay_pin(replay)?,
            |line| {
                launch = scan_launch(launch, line);
                false
            },
            |_, _, _| Ok(false),
        )?;
        let domain = format!("file:{}", path.display());
        let mut identity = ChildIdentity::new(&parent.id, &path);
        let mut identified = false;
        let records = std::cell::RefCell::new(ClaudeRecords::default());
        // The first user turn that yields a title, which is all a derived
        // title needs from the turns streamed past.
        let mut title_turn = None::<Turn>;
        let read = stream_jsonl_with_gaps(
            &path,
            Some(opening.pin()),
            |value, span, revision| {
                identified |= identity.check(value)?;
                check_child_agent(value, reference)?;
                records.borrow_mut().observe(value);
                let mut parsed = parse_turns(value);
                super::attach_record_refs(&mut parsed, &domain, Some(revision), Some(span));
                for parsed_turn in &mut parsed {
                    crate::artifact::attach_tokens(parsed_turn, &parent.id, &self.source(&path));
                }
                let produced = !parsed.is_empty();
                for mut parsed_turn in parsed {
                    parsed_turn.establish_origin(launch);
                    if title_turn.is_none()
                        && parsed_turn.role == Role::User
                        && derive_title(&parsed_turn.text).is_some()
                    {
                        title_turn = Some(parsed_turn.clone());
                    }
                    turn(parsed_turn)?;
                }
                Ok(produced)
            },
            |_| {
                records.borrow_mut().selections.interrupt();
            },
        )?;
        let mut records = records.into_inner();
        if !identified {
            anyhow::bail!("child recording has no native parent identity evidence");
        }
        let mut source = self.source(&path);
        if let Some(location) = source.location.as_mut() {
            location.native_path = Some(path.clone());
        }
        let mut session = Session {
            id: format!("{}::{reference}", parent.id),
            source,
            metadata: None,
            model: None,
            model_observation: None,
            model_selections: Vec::new(),
            launch: None,
            title: records.title.take(),
            derived_title: None,
            derived_title_truncated: None,
            directory: records.directory.take().map(PathBuf::from),
            started_at: None,
            last_activity_at: None,
            live: None,
            cost: None,
            tokens: None,
            accounting: None,
            start_uncertain: false,
            occurrence: None,
            usage_detail: None,
            list_price_estimate: None,
            t3: None,
        };
        let locations = std::mem::take(&mut records.locations).finish(true);
        records.apply(&mut session);
        let session = super::with_unreadable_records(session, read.skipped);
        Ok(StreamedChild {
            session: session.with_derived_title(title_turn.as_slice()),
            read: StreamedTranscript {
                coordinates: super::StreamCoordinates::FileBytes,
                source_length: read.source_length,
                source_bounds: Vec::new(),
                source_revision: Some(read.revision),
                source_prefix_sha256: Some(read.prefix_sha256),
                skipped: read.skipped,
                trailing_record: streamed_trailing_record(read.last.as_ref(), claude_trailing_kind),
                gaps: read.gaps,
                terminal: None,
                notes: Vec::new(),
                unmapped: None,
                unrecognized_usage: 0,
                kinds: None,
                folded: None,
                turn_times: Vec::new(),
                timeline_withheld: None,
                requests: None,
                locations: Some(locations),
            },
        })
    }
}

impl ClaudeBackend {
    /// Reconcile the session's family: the parent replayed against `pinned`,
    /// a prefix an earlier read validated, or read afresh, and every child
    /// read afresh.
    fn reconcile_family(
        &self,
        session: &Session,
        pinned: Option<ReadPin<'_>>,
    ) -> Result<Reconciliation> {
        let path = self.recording(session)?;
        let mut ledger = FamilyLedger::default();
        let parent = ledger.source(SourceRole::Parent, None, format!("file:{}", path.display()));
        reconcile_source(&mut ledger, parent, &path, &session.id, None, pinned)?;

        match subagent_files(&path) {
            Ok(files) => {
                for file in files {
                    if let Some(owner) = &file.carried_from {
                        if carried_identity(&file.transcript, &session.id, &file.agent_id).is_ok() {
                            ledger.carried_child(&file.agent_id, owner);
                            continue;
                        }
                    }
                    let child = ledger.source(
                        SourceRole::Child,
                        Some(file.agent_id.clone()),
                        format!("file:{}", file.transcript.display()),
                    );
                    match reconcile_source(
                        &mut ledger,
                        child,
                        &file.transcript,
                        &session.id,
                        Some(&file.agent_id),
                        None,
                    ) {
                        Err(error) => {
                            ledger.failed(child, &session.id, failure_reason(&error));
                        }
                        Ok(()) => {
                            let directory = path.with_extension("").join("subagents");
                            if let (Ok(directory), Ok(recording)) =
                                (directory.canonicalize(), file.transcript.canonicalize())
                            {
                                if recording.parent() == Some(directory.as_path()) {
                                    ledger.validated_child(child);
                                }
                            }
                        }
                    }
                }
            }
            Err(_) => ledger.unenumerated(&session.id, FailureReason::SubagentsUnenumerated),
        }
        Ok(ledger.finish())
    }

    fn recording(&self, session: &Session) -> Result<PathBuf> {
        super::session_file_path(session)
            .map(Path::to_path_buf)
            .ok_or_else(|| anyhow!("claude session {} has no file locator", session.id))
    }

    /// A Claude session's children: the subagent transcripts under its own
    /// directory, joined to the `Agent` calls its records hold. A transcript
    /// carried over from the session it was spawned under names that
    /// session.
    fn relatives(&self, path: &Path, parent_id: &str, calls: AgentCalls) -> Result<Lineage> {
        let AgentCalls {
            mut calls,
            mut stops,
        } = calls;
        for (call_id, call) in &mut calls {
            if let Some(stop) = stops.remove(call_id) {
                call.stop(stop);
            }
        }
        let mut children = Vec::new();
        let mut notes = Vec::new();
        for file in subagent_files(path)? {
            if let Some(note) = file.metadata_note {
                notes.push(note);
            }
            let mut call = file
                .tool_use_id
                .as_ref()
                .and_then(|call_id| calls.remove(call_id))
                .or_else(|| {
                    let call_id = calls
                        .iter()
                        .find(|(_, call)| call.agent_id.as_deref() == Some(&file.agent_id))
                        .map(|(call_id, _)| call_id.clone())?;
                    calls.remove(&call_id)
                })
                .unwrap_or_default();
            if let Some(stop) = file.tool_use_id.as_ref().and_then(|id| stops.remove(id)) {
                call.stop(stop);
            }
            let mut source = vec![
                SourceRef::File {
                    path: file.transcript.display().to_string(),
                },
                SourceRef::File {
                    path: file.meta.display().to_string(),
                },
            ];
            source.extend(call.sources());
            let ending = if (file.plugin_steered || file.finished) && call.completed_at.is_none() {
                child_ending(
                    &file.transcript,
                    &mut ChildIdentity::new(parent_id, &file.transcript),
                    &file.agent_id,
                    file.finished,
                    self.read_bytes,
                )?
            } else {
                None
            };
            if let Some(native_id) = ending.as_ref().and_then(|ending| ending.record.clone()) {
                source.push(SourceRef::Record { native_id });
            }
            children.push(ChildRef {
                role: file.agent_type.or(call.agent_type).or(call.role),
                model: file.model.or(call.model),
                spawned_at: call.spawned_at,
                completed_at: call.completed_at.or(ending.map(|ending| ending.at)),
                disposition: call.disposition,
                resolved: true,
                carried_from: file.carried_from,
                source,
                ..ChildRef::new(file.agent_id, self.harness())
            });
        }
        // A call whose transcript is not in the store stays a child: the
        // records name it, and the missing file is what a reader must see.
        for (call_id, call) in calls {
            let source = call.sources();
            children.push(ChildRef {
                role: call.agent_type.or(call.role),
                model: call.model,
                spawned_at: call.spawned_at,
                completed_at: call.completed_at,
                disposition: call.disposition,
                source,
                ..ChildRef::new(call.agent_id.unwrap_or(call_id), self.harness())
            });
        }

        Ok(Lineage {
            children,
            notes,
            ..Lineage::default()
        })
    }
}

/// The subagent recording a parent-qualified reference names.
fn child_recording(parent: &Session, reference: &str) -> Result<PathBuf> {
    if !session_component(reference) {
        anyhow::bail!("child reference must contain only letters, digits, hyphens or underscores");
    }
    let parent_path =
        super::session_file_path(parent).ok_or_else(|| anyhow!("parent source unavailable"))?;
    let directory = parent_path.with_extension("").join("subagents");
    Ok(directory.join(format!("agent-{reference}.jsonl")))
}

/// The session facts a Claude recording's records carry beside its turns,
/// folded one record at a time.
#[derive(Default)]
struct ClaudeRecords {
    cost_state: Option<Value>,
    requests: RequestTokens,
    model: Option<Model>,
    launch: Option<Launch>,
    selections: crate::model_observation::Selections,
    title: Option<String>,
    directory: Option<String>,
    locations: crate::locations::LocationStream,
    activity: ActivityRange,
    copies: CopyEvidence,
    quota_observations: BTreeMap<&'static str, crate::window::QuotaObservation>,
}

impl ClaudeRecords {
    fn observe(&mut self, value: &Value) {
        observe_copies(&mut self.copies, value);
        observe_quota_observation(&mut self.quota_observations, value);
        self.launch = merge_launch(self.launch, claude_entrypoint(value));
        if value["type"] == "cost-state" {
            self.cost_state = Some(value.clone());
        }
        self.requests.add(value);
        if let Some(model) = claude_model(value) {
            self.selections.observe(
                model.clone(),
                timestamp(&value["timestamp"]),
                value["uuid"].as_str(),
            );
            self.model = Some(model);
        } else if interrupts_selection(value) {
            self.selections.interrupt();
        }
        if let Some(title) = value["aiTitle"].as_str() {
            self.title = Some(title.to_owned());
        }
        if self.directory.is_none() {
            self.directory = claude_cwd(value).map(str::to_owned);
        }
        observe_claude_place(&mut self.locations, value);
        self.activity.observe(value);
    }

    /// Set the session's counters, accounting, usage detail, model, and
    /// activity range to what every folded record states.
    fn apply(self, session: &mut Session) {
        let requests = self.requests.finish();
        let observed_cost_state = self.cost_state.as_ref();
        let cost_state = covering_cost_state(observed_cost_state, requests.tokens.as_ref());
        let (tokens, cost, basis) = recorded_accounting(cost_state, requests.tokens);
        session.accounting = accounting_for(
            tokens.as_ref(),
            cost.as_ref(),
            &requests.coverage,
            basis,
            AccountingCoverage::Session,
        );
        session.usage_detail = claude_usage_detail(
            observed_cost_state,
            requests.dimensions,
            requests.coverage,
            RequestFacts {
                by_model: requests.by_model,
                failures: requests.failures,
                unrecognized_usage: requests.unrecognized_usage,
                placeholders: requests.placeholders,
                uses: requests.uses,
                billing: requests.billing,
                chain: requests.chain,
                timed: requests.timed,
            },
            basis,
            tokens.as_ref(),
        );
        if !self.quota_observations.is_empty() {
            session
                .usage_detail
                .get_or_insert_with(Default::default)
                .quota_observations = self.quota_observations.into_values().collect();
        }
        session.tokens = tokens;
        session.cost = cost;
        session.model = self.model;
        session.launch = self.launch;
        (session.model_observation, session.model_selections) = self.selections.finish(true);
        self.activity.apply(session);
        session.record_copy_evidence(self.copies);
    }
}

/// A forked conversation keeps its origin's records unchanged except for the
/// session id, so the request ids and message uuids of the history it copied
/// recur in the fork.
fn observe_copies(copies: &mut CopyEvidence, value: &Value) {
    copies.observe_record(value["requestId"].as_str(), value["uuid"].as_str());
}

/// The launch `launch` and a recording line give together. An interactive
/// launch is final, since no line can change it, so the lines after it go
/// undecoded.
fn scan_launch(launch: Option<Launch>, line: &[u8]) -> Option<Launch> {
    if launch == Some(Launch::Interactive) {
        return launch;
    }
    merge_launch(launch, line_entrypoint(line))
}

/// What [`claude_entrypoint`] reads from a record, taken from its line
/// without building the record. A line this cannot read in that shape, a
/// repeated key included, is decoded whole.
fn line_entrypoint(line: &[u8]) -> Option<Launch> {
    #[derive(serde::Deserialize)]
    struct Entry<'a> {
        #[serde(borrow, rename = "type")]
        kind: Option<std::borrow::Cow<'a, str>>,
        #[serde(borrow)]
        entrypoint: Option<std::borrow::Cow<'a, str>>,
    }
    // Claude writes the key as plain text, so a line without it names none.
    memchr::memmem::find(line, b"\"entrypoint\"")?;
    // A struct also reads from a JSON array, which no record is.
    let object = line.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{');
    match serde_json::from_slice::<Entry>(line) {
        Ok(Entry { kind, entrypoint }) if object => {
            launch_of_entrypoint(kind.as_deref()?, entrypoint.as_deref()?)
        }
        _ => claude_entrypoint(&serde_json::from_slice(line).ok()?),
    }
}

fn claude_entrypoint(value: &Value) -> Option<Launch> {
    launch_of_entrypoint(value["type"].as_str()?, value["entrypoint"].as_str()?)
}

fn launch_of_entrypoint(kind: &str, entrypoint: &str) -> Option<Launch> {
    if !matches!(kind, "user" | "assistant" | "attachment" | "system") {
        return None;
    }
    match entrypoint {
        "cli" | "claude-desktop" => Some(Launch::Interactive),
        "sdk-cli" => Some(Launch::Headless),
        _ => None,
    }
}

fn claude_launch<'a>(values: impl IntoIterator<Item = &'a Value>) -> Option<Launch> {
    values.into_iter().fold(None, |current, value| {
        merge_launch(current, claude_entrypoint(value))
    })
}

/// The model an assistant record names, with the effort the turn ran at: the
/// turn's own `perTurnEffort`, else the session-wide `effort`. Claude writes
/// assistant records of its own for API errors under the model `<synthetic>`;
/// they name no model a turn ran under.
fn claude_model(value: &Value) -> Option<Model> {
    let message = value.get("message")?;
    if message["role"].as_str()? != "assistant" {
        return None;
    }
    let id = message["model"].as_str()?;
    if id == "<synthetic>" {
        return None;
    }
    Some(Model {
        id: id.to_owned(),
        variant: value["perTurnEffort"]
            .as_str()
            .or_else(|| value["effort"].as_str())
            .filter(|effort| !effort.is_empty())
            .map(str::to_owned),
    })
}

fn read_transcript(
    path: &Path,
    read_bytes: u64,
    session: &Session,
) -> Result<(
    Vec<Turn>,
    super::Recording,
    Option<TrailingRecord>,
    crate::model::UnmappedRecords,
)> {
    let recording = read_recording(path, read_bytes)?;
    let mut identity = RecordIdentity::of(session);
    for value in recording.opening().iter().chain(&recording.tail.values) {
        identity.check(value)?;
    }
    let read = &recording.tail;
    let mut turns = Vec::new();
    let mut last_turn = None;
    let mut unmapped = UnmappedTally::default();
    for (index, value) in read.values.iter().enumerate() {
        let mut parsed = parse_turns(value);
        if parsed.is_empty() {
            count_unmapped(&mut unmapped, value);
        }
        super::attach_record_refs(
            &mut parsed,
            &format!("file:{}", path.display()),
            Some(&read.source_revision),
            read.spans.get(index).copied(),
        );
        for turn in &mut parsed {
            crate::artifact::attach_tokens(turn, &session.id, &session.source);
        }
        if !parsed.is_empty() {
            last_turn = Some(index);
        }
        turns.extend(parsed);
    }
    let trailing_record = trailing_record(read.values.iter(), last_turn, claude_trailing_kind);
    Ok((turns, recording, trailing_record, unmapped.finish()))
}

fn observe_quota_observation(
    newest: &mut BTreeMap<&'static str, crate::window::QuotaObservation>,
    value: &Value,
) {
    use crate::window::{QuotaKind, QuotaLength, QuotaObservation};
    let limits = &value["quotaLimits"];
    let (quota, minutes, name) = match limits["rateLimitType"].as_str() {
        Some("five_hour") => (QuotaKind::Primary, 300, "five_hour"),
        Some("seven_day") => (QuotaKind::Secondary, 7 * 24 * 60, "seven_day"),
        _ => return,
    };
    let Some(resets_at) = limits["resetsAt"]
        .as_i64()
        .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
    else {
        return;
    };
    let observation = QuotaObservation {
        quota,
        resets_at,
        window_minutes: minutes,
        length: QuotaLength::LimitName {
            name: name.to_owned(),
        },
        observed_at: timestamp(&value["timestamp"]),
    };
    let held = newest.entry(name).or_insert_with(|| observation.clone());
    if (observation.resets_at, observation.observed_at) > (held.resets_at, held.observed_at) {
        *held = observation;
    }
}

/// The newest quota observation of each limit the records hold. Claude
/// records one only on a request the limit refused: `quotaLimits` names the
/// limit (`five_hour`, `seven_day`) and when it resets, not its length, so
/// the length is the one the name states.
fn claude_quota_observations<'a>(
    values: impl Iterator<Item = &'a Value>,
) -> Vec<crate::window::QuotaObservation> {
    let mut newest = BTreeMap::new();
    for value in values {
        observe_quota_observation(&mut newest, value);
    }
    newest.into_values().collect()
}

/// A record's turns, counted as built.
fn counted_turns(value: &Value) -> Vec<Turn> {
    let turns = parse_turns(value);
    crate::counters::built_turns(turns.len());
    turns
}

/// Count a record that produced no turn under its native type: `type`, and
/// for an `attachment` or `system` record the kind it names. The reader
/// declines a record that carries no text a turn would hold — counters, ids,
/// flags, file backups — or that restates text another record carries; any
/// other record's text reaches no view.
fn count_unmapped(tally: &mut UnmappedTally, value: &Value) {
    let kind = value["type"].as_str().unwrap_or("(untyped)");
    let detail = match kind {
        "attachment" => value["attachment"]["type"].as_str(),
        "system" => value["subtype"].as_str(),
        _ => None,
    };
    let native_type = detail.map_or_else(|| kind.to_owned(), |detail| format!("{kind}/{detail}"));
    let declined = claude_trailing_kind(value).is_some() || request_blob(value);
    tally.add(native_type, declined);
}

/// Subagent transcripts are recordings of their own; a parent read names how
/// many belong to it, and how many it carries over from the sessions that
/// spawned them.
fn subagent_notes(path: &Path) -> Vec<String> {
    let (own, carried) = match subagent_transcript_count(path) {
        Ok(counts) => counts,
        Err(error) => return vec![format!("Subagent transcript count unavailable: {error:#}")],
    };
    let mut notes = Vec::new();
    match own {
        0 => {}
        1 => notes.push("1 subagent transcript belongs to this session.".to_owned()),
        count => notes.push(format!(
            "{count} subagent transcripts belong to this session."
        )),
    }
    match carried {
        0 => {}
        1 => notes.push(
            "1 subagent transcript is carried over from the session that spawned it.".to_owned(),
        ),
        count => notes.push(format!(
            "{count} subagent transcripts are carried over from the sessions that spawned them."
        )),
    }
    notes
}

/// Claude repeats the working directory on every message line.
fn claude_cwd(value: &Value) -> Option<&str> {
    value["cwd"].as_str()
}

/// Claude repeats the working directory and checked-out branch on every
/// message record. A record without a `cwd` states no place. `HEAD` is the
/// name git reports when no branch is checked out, so it is no branch name;
/// Claude writes it both for a detached head and outside any repository.
fn observe_claude_place(locations: &mut crate::locations::LocationStream, value: &Value) {
    let Some(cwd) = claude_cwd(value) else {
        return;
    };
    locations.observe(crate::locations::Place {
        at: timestamp(&value["timestamp"]),
        cwd,
        branch: value["gitBranch"]
            .as_str()
            .filter(|branch| *branch != "HEAD"),
        ..Default::default()
    });
}

/// The places a bounded read's window shows the session working.
fn claude_locations(read: &Jsonl) -> crate::model::SessionLocations {
    let mut locations = crate::locations::LocationStream::default();
    for value in &read.values {
        observe_claude_place(&mut locations, value);
    }
    locations.finish(!read.truncated)
}

fn claude_trailing_kind(value: &Value) -> Option<&'static str> {
    match value["type"].as_str()? {
        "cost-state" => Some("cost-state"),
        "last-prompt" => Some("last-prompt"),
        "ai-title" => Some("ai-title"),
        "custom-title" => Some("custom-title"),
        "agent-name" => Some("agent-name"),
        "mode" => Some("mode"),
        "permission-mode" => Some("permission-mode"),
        "atis-latch" => Some("atis-latch"),
        "queue-operation" => Some("queue-operation"),
        "bridge-session" => Some("bridge-session"),
        "file-history-snapshot" => Some("file-history-snapshot"),
        "file-history-delta" => Some("file-history-delta"),
        "system" => match value["subtype"].as_str()? {
            "turn_duration" => Some("system/turn_duration"),
            "stop_hook_summary" => Some("system/stop_hook_summary"),
            _ => None,
        },
        _ => None,
    }
}

/// The text of a Claude user message as its sender wrote it: the content
/// string, or its first block when that is text. A message the harness marks
/// as its own (`isMeta`) and a tool result carry no prompt.
fn claude_prompt_text(value: &Value) -> Option<String> {
    if value["type"] != "user" || value["isMeta"] == true {
        return None;
    }
    match &value["message"]["content"] {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => blocks
            .first()
            .filter(|block| block["type"] == "text")
            .and_then(|block| block["text"].as_str())
            .map(str::to_owned),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_records_preserve_quota_observations_and_ignore_blank_lines() {
        let temporary = tempfile::TempDir::with_prefix("tapes-claude-quota-blank-").unwrap();
        let project = temporary.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let session_id = "33333333-3333-4333-8333-333333333333";
        let path = project.join(format!("{session_id}.jsonl"));
        let first = serde_json::json!({
            "type": "assistant",
            "sessionId": session_id,
            "uuid": "a-1",
            "requestId": "req-1",
            "timestamp": "2026-01-10T10:00:00Z",
            "cwd": "/fixtures/project",
            "message": {
                "role": "assistant",
                "model": "claude-fixture",
                "usage": {
                    "input_tokens": 5,
                    "output_tokens": 10,
                    "cache_read_input_tokens": 0,
                    "cache_creation_input_tokens": 0
                },
                "content": [{"type": "text", "text": "First."}]
            }
        });
        let second = serde_json::json!({
            "type": "assistant",
            "sessionId": session_id,
            "uuid": "a-2",
            "isApiErrorMessage": true,
            "timestamp": "2026-01-10T10:01:00Z",
            "cwd": "/fixtures/project",
            "quotaLimits": {"rateLimitType": "five_hour", "resetsAt": 1768046400_i64},
            "message": {
                "role": "assistant",
                "model": "<synthetic>",
                "content": [{"type": "text", "text": "Limit reached"}]
            }
        });
        let third = serde_json::json!({
            "type": "assistant",
            "sessionId": session_id,
            "uuid": "a-3",
            "requestId": "req-2",
            "timestamp": "2026-01-10T10:02:00Z",
            "cwd": "/fixtures/project",
            "message": {
                "role": "assistant",
                "model": "claude-fixture",
                "usage": {
                    "input_tokens": 3,
                    "output_tokens": 7,
                    "cache_read_input_tokens": 0,
                    "cache_creation_input_tokens": 0
                },
                "content": [{"type": "text", "text": "Second."}]
            }
        });
        // Blank lines between valid records must not interrupt model selection.
        fs::write(&path, format!("{first}\n\n   \n{second}\n\n{third}\n")).unwrap();

        let backend = ClaudeBackend::new(temporary.path());
        let session = backend.locate(session_id).unwrap().unwrap();
        assert_eq!(session.model_selections.len(), 1);
        assert!(session
            .model_observation
            .as_ref()
            .is_none_or(|obs| !obs.attribution_uncertain));
        assert_eq!(
            session
                .usage_detail
                .as_ref()
                .map(|detail| detail.quota_observations.len()),
            Some(1)
        );

        let streamed = backend
            .stream_transcript_with(
                &session,
                None,
                super::super::StreamOptions { timeline: false },
                &mut |_| Ok(()),
            )
            .unwrap();
        let folded = streamed.folded_for(&session).unwrap();
        assert_eq!(folded.model_selections.len(), 1);
        assert!(folded
            .model_observation
            .as_ref()
            .is_none_or(|obs| !obs.attribution_uncertain));
        assert_eq!(
            folded
                .usage_detail
                .as_ref()
                .map(|detail| detail.quota_observations.len()),
            Some(1)
        );

        let mut replay_read = streamed;
        replay_read.folded = None;
        let replayed = backend.stream_session(&session, &replay_read).unwrap();
        assert_eq!(replayed.model_selections.len(), 1);
        assert!(replayed
            .model_observation
            .as_ref()
            .is_none_or(|obs| !obs.attribution_uncertain));
        assert_eq!(
            replayed
                .usage_detail
                .as_ref()
                .map(|detail| detail.quota_observations.len()),
            Some(1)
        );
    }
}
