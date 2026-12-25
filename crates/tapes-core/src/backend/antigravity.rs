use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use agent_tapes_discovery::{NativeSession, NativeStore, NativeStoreKind};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    accounting_for, attach_record_refs, first_prompt_in_file, hash_symlink_meta, hex_lower,
    marker_of, read_recording, replay_pin, store_descriptor_from_native, stream_jsonl, timestamp,
    transcript_from_recording, ActivityRange, Backend, CandidateStamp, FoldedSession, Listing,
    Query, StoreDescriptor, StoreFingerprint, StreamCoordinates, StreamOptions, StreamedTranscript,
    TokenTotals, UnmappedTally, DEFAULT_READ_BYTES,
};
use crate::antigravity_children::{detached_children, length_field};
use crate::content::{text_part, tool_coverage, tool_part};
use crate::event::{Bounded, EventKind, ToolEvent};
use crate::history::PageProjection;
use crate::lineage::{ChildRef, Lineage, SourceRef};
use crate::measurement::{known_subtotal_notes, MeasurementCompleteness, MeasurementReason};
use crate::model::{
    AccountingBasis, AccountingCoverage, DisjointTokens, EntryMetadata, KindDeclaration, Model,
    ModelObservationStatus, Role, Session, SourceDescriptor, SourceKind, TokenConvention, Tokens,
    Transcript, Turn, TurnKind, TurnSelection,
};
use crate::model_observation::Selections;
use crate::pricing::RequestUses;
use crate::span::{Placer, SpanBounds, SpanSessions};
use crate::t3::query_sqlite;
use crate::usage::{ModelUsage, ObservationBasis, UsageAttribution, UsageDetail};

const HARNESS: &str = "antigravity";
const MAX_METADATA_BLOB_BYTES: u64 = 65_536;
const MAX_SEEN_STEPS: usize = 100_000;
const EFFORT_SUFFIXES: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

const DIRECT_TOKEN_KEYS: [&str; 6] = [
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "thinking_tokens",
    "reasoning_tokens",
];

const UNRECOGNIZED_USAGE_KEYS: [&str; 11] = [
    "total_tokens",
    "usage",
    "usage_metadata",
    "usageMetadata",
    "token_usage",
    "tokenUsage",
    "cost",
    "cost_usd",
    "costUsd",
    "total_cost",
    "totalCost",
];

pub struct AntigravityBackend {
    store: NativeStore,
    read_bytes: u64,
    native_root: Option<PathBuf>,
}

impl AntigravityBackend {
    pub fn new(t3_home: impl Into<PathBuf>) -> Self {
        Self::from_store(NativeStore::antigravity(t3_home), DEFAULT_READ_BYTES)
    }

    pub fn new_cli(root: impl Into<PathBuf>) -> Self {
        Self::from_store(NativeStore::antigravity_cli(root), DEFAULT_READ_BYTES)
    }

    pub(super) fn from_store(store: NativeStore, read_bytes: u64) -> Self {
        Self {
            store,
            read_bytes,
            native_root: None,
        }
    }

    pub fn with_read_bytes(mut self, read_bytes: u64) -> Self {
        self.read_bytes = read_bytes;
        self
    }

    pub(crate) fn with_native_root(mut self, root: PathBuf) -> Self {
        self.native_root = Some(root);
        self
    }

    fn source(&self, path: &Path, database: &Path) -> SourceDescriptor {
        let mut source = SourceDescriptor::installed(HARNESS, path.display().to_string());
        source.representation = match self.store.kind() {
            NativeStoreKind::AntigravityCli => "antigravity-cli-transcript",
            _ => "antigravity-acp-transcript",
        }
        .to_owned();
        if self.native_root.is_some() {
            source.kind = SourceKind::ExplicitNativeStore;
        }
        if let Some(location) = &mut source.location {
            location.native_path = Some(path.to_path_buf());
            location.container = Some(self.native_root.as_ref().map_or_else(
                || database.display().to_string(),
                |r| r.display().to_string(),
            ));
        }
        source
    }

    fn session(&self, identity: &NativeSession) -> Result<Session> {
        let database = identity
            .locator()
            .context("Antigravity identity has no database locator")?;
        let path = transcript_path_from_database(database, identity.id())?;
        check_recording_path_with_database(&path, Some(database))?;
        let recording = read_recording(&path, self.read_bytes)?;
        let opening = recording.opening();
        anyhow::ensure!(
            opening.iter().chain(&recording.tail.values).any(|record| {
                record["step_index"].is_u64()
                    && record["source"].is_string()
                    && record["type"].is_string()
                    && record["status"].is_string()
            }),
            "Antigravity transcript has no readable native steps at {}",
            path.display()
        );
        let latest_model = recording.tail.values.iter().rev().find_map(record_model);
        let (model_observation, model_selections) = bounded_selections(&recording.tail);
        let mut activity = ActivityRange::default();
        for record in recording.head.iter().chain(&recording.tail.values) {
            activity.observe_timestamp(timestamp(&record["created_at"]));
        }
        let mut usage = AntigravityUsage::default();
        for record in &recording.tail.values {
            usage.observe_record(record, None);
        }
        let directory = workspace_directory(database);
        let mut session = Session {
            id: identity.id().to_owned(),
            source: self.source(&path, database),
            metadata: None,
            model: latest_model,
            model_observation,
            model_selections,
            launch: None,
            title: None,
            derived_title: None,
            derived_title_truncated: None,
            directory,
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
        activity.apply(&mut session);
        session.start_uncertain = recording.tail.truncated
            && !opening
                .iter()
                .any(|record| timestamp(&record["created_at"]).is_some());
        let coverage = if recording.tail.truncated {
            AccountingCoverage::ReadWindow
        } else {
            AccountingCoverage::Session
        };
        usage.apply(&mut session, coverage, recording.tail.skipped);
        Ok(
            session.with_derived_title_from(opening.iter().filter_map(|record| {
                (record["type"] == "USER_INPUT" && record["source"] == "USER_EXPLICIT")
                    .then(|| read_turns(record).into_iter().next())
                    .flatten()
            })),
        )
    }

    fn list_candidates(&self, query: &Query) -> Listing {
        let page = self
            .store
            .candidates_with_prefix(query.ceiling, query.id_prefix.as_deref());
        let mut listing = Listing {
            scanned: page.scanned,
            scan_truncated: !page.complete,
            unavailable_ids: page.unreadable_ids,
            unavailable: page
                .failures
                .into_iter()
                .map(|error| error.to_string())
                .collect(),
            ..Listing::default()
        };
        for native in page.records {
            if !query.admits_id(native.id()) {
                continue;
            }
            match self.session(&native) {
                Ok(session) => {
                    let placed = query.scope.is_none_or(|scope| {
                        session
                            .directory
                            .as_deref()
                            .is_some_and(|directory| scope.contains(directory))
                    });
                    if placed && query.matches(&session) {
                        listing.sessions.push(session);
                    }
                }
                Err(error) => {
                    listing.unavailable_ids.push(native.id().to_owned());
                    listing
                        .unavailable
                        .push(format!("Antigravity session {}: {error:#}", native.id()));
                }
            }
        }
        listing
            .sessions
            .sort_by(|a, b| crate::compare_sessions(a, b, query.sort));
        listing
    }

    fn t3_notes(&self, id: &str) -> Vec<String> {
        if self.native_root.is_some() {
            return Vec::new();
        }
        match self.store.kind() {
            NativeStoreKind::AntigravityAcp => {
                let Some(t3_home) = self.store.t3_home() else {
                    return Vec::new();
                };
                crate::t3::T3Store::at(t3_home)
                    .antigravity_turn_notes(id)
                    .unwrap_or_else(|error| {
                        vec![format!(
                            "T3 Antigravity turn evidence unavailable: {error:#}"
                        )]
                    })
            }
            NativeStoreKind::AntigravityCli => crate::t3::T3Store::from_env()
                .and_then(|store| store.antigravity_turn_notes(id).ok())
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    fn read_history(
        &self,
        session: &Session,
        cursor: Option<&str>,
        bytes: usize,
        projection: PageProjection,
    ) -> Result<crate::history::Page> {
        let path = recording_path(session)?;
        let domain = format!("file:{}", path.display());
        crate::history::read_file(
            session,
            HARNESS,
            path,
            cursor,
            bytes,
            projection,
            |values, spans, revision| {
                let turns = if projection == PageProjection::Transcript {
                    let mut unmapped = UnmappedTally::default();
                    values
                        .iter()
                        .zip(spans)
                        .flat_map(|(record, span)| {
                            let mut parsed = read_and_tally(record, &mut unmapped);
                            attach_record_refs(&mut parsed, &domain, Some(revision), Some(*span));
                            parsed
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let models = values
                    .iter()
                    .zip(spans)
                    .filter_map(|(record, span)| {
                        Some(crate::history::ModelObservation {
                            model: record_model(record)?,
                            timestamp: timestamp(&record["created_at"]),
                            span: *span,
                        })
                    })
                    .collect();
                (turns, models)
            },
        )
    }

    fn fingerprint_store(&self, ceiling: usize) -> Option<StoreFingerprint> {
        let mut hasher = Sha256::new();
        hasher.update(b"tapes-store-fp/1\0");
        hasher.update(self.store.coordinate().as_bytes());
        hasher.update(b"\0");
        hasher.update((ceiling as u64).to_le_bytes());
        hasher.update(self.read_bytes.to_le_bytes());

        let mut all_clean = true;
        let mut acp_roots: Vec<(String, PathBuf)> = Vec::new();
        match &self.store {
            NativeStore::AntigravityAccount {
                t3_home,
                profile,
                root,
                ..
            } => {
                let profile_dir = t3_home.join("userdata/providers/antigravity").join(profile);
                hash_symlink_meta(&mut hasher, "profile", &profile_dir);
                if !std::fs::symlink_metadata(&profile_dir)
                    .ok()
                    .is_some_and(|meta| meta.is_dir())
                {
                    all_clean = false;
                }
                acp_roots.push((profile.clone(), root.clone()));
            }
            NativeStore::AntigravityCli { root } => {
                acp_roots.push(("cli".to_owned(), root.clone()));
            }
            NativeStore::Antigravity { t3_home } => {
                let profiles_dir = t3_home.join("userdata/providers/antigravity");
                hash_symlink_meta(&mut hasher, "profiles", &profiles_dir);
                match std::fs::symlink_metadata(&profiles_dir) {
                    Ok(meta) if meta.is_dir() => {
                        let entries = std::fs::read_dir(&profiles_dir).ok()?;
                        for entry in entries {
                            let entry = entry.ok()?;
                            let name = entry.file_name().to_string_lossy().into_owned();
                            if name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
                                let profile_path = entry.path();
                                hash_symlink_meta(
                                    &mut hasher,
                                    &format!("profile:{name}"),
                                    &profile_path,
                                );
                                if !std::fs::symlink_metadata(&profile_path)
                                    .ok()
                                    .is_some_and(|m| m.is_dir())
                                {
                                    all_clean = false;
                                }
                                acp_roots.push((name, profile_path.join("antigravity-acp")));
                            }
                        }
                        acp_roots.sort_by(|a, b| a.0.cmp(&b.0));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    _ => {
                        all_clean = false;
                    }
                }
            }
            _ => return None,
        }

        struct DbEntry {
            modified: SystemTime,
            id: String,
            acp_root: PathBuf,
            db_path: PathBuf,
            wal_path: PathBuf,
            shm_path: PathBuf,
            is_valid: bool,
        }

        let mut dbs = Vec::<DbEntry>::new();
        let mut seen_ids = HashSet::<String>::new();
        let mut all_unique_ids = true;
        let mut visited_entries = 0usize;

        for (label, acp_root) in &acp_roots {
            hash_symlink_meta(&mut hasher, &format!("root:{label}"), acp_root);
            let conversations = acp_root.join("conversations");
            hash_symlink_meta(&mut hasher, &format!("conv:{label}"), &conversations);
            match std::fs::symlink_metadata(acp_root) {
                Ok(meta) if meta.is_dir() => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                _ => {
                    all_clean = false;
                    continue;
                }
            }
            match std::fs::symlink_metadata(&conversations) {
                Ok(meta) if meta.is_dir() => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                _ => {
                    all_clean = false;
                    continue;
                }
            }
            let Ok(entries) = std::fs::read_dir(&conversations) else {
                all_clean = false;
                continue;
            };
            for entry in entries {
                visited_entries += 1;
                if visited_entries >= 10_000 {
                    all_clean = false;
                    break;
                }
                let entry = entry.ok()?;
                let file_name = entry.file_name().to_string_lossy().into_owned();
                let Some(id) = file_name.strip_suffix(".db") else {
                    continue;
                };
                let db_path = entry.path();
                let meta = std::fs::symlink_metadata(&db_path).ok()?;
                let is_valid = is_antigravity_uuid_v4(id);
                if is_valid {
                    if !meta.is_file() {
                        all_clean = false;
                    }
                    if !seen_ids.insert(id.to_owned()) {
                        all_unique_ids = false;
                    }
                }
                let wal_path = conversations.join(format!("{id}.db-wal"));
                let shm_path = conversations.join(format!("{id}.db-shm"));
                let modified = meta.modified().unwrap_or(UNIX_EPOCH);
                dbs.push(DbEntry {
                    modified,
                    id: id.to_owned(),
                    acp_root: acp_root.clone(),
                    db_path,
                    wal_path,
                    shm_path,
                    is_valid,
                });
            }
        }

        dbs.sort_by(|a, b| {
            b.modified
                .cmp(&a.modified)
                .then_with(|| a.id.cmp(&b.id))
                .then_with(|| a.db_path.cmp(&b.db_path))
        });

        for db in &dbs {
            hash_symlink_meta(&mut hasher, "db", &db.db_path);
            hash_symlink_meta(&mut hasher, "wal", &db.wal_path);
            hash_symlink_meta(&mut hasher, "shm", &db.shm_path);
        }

        let inspect_count = ceiling.min(1_000);
        let mut total_candidates = 0usize;
        let mut candidates = Vec::new();
        for db in &dbs {
            if db.is_valid {
                total_candidates += 1;
            }
            if db.is_valid && candidates.len() < inspect_count {
                let brain = db.acp_root.join("brain");
                let session_brain = brain.join(&db.id);
                let system_dir = session_brain.join(".system_generated");
                let logs_dir = system_dir.join("logs");
                let transcript = logs_dir.join("transcript_full.jsonl");
                for (tag, path) in [
                    ("brain", &brain),
                    ("session_brain", &session_brain),
                    ("system", &system_dir),
                    ("logs", &logs_dir),
                    ("tx", &transcript),
                ] {
                    hash_symlink_meta(&mut hasher, tag, path);
                }
                let mut cand_hasher = Sha256::new();
                cand_hasher.update(b"ag-cand/2\0");
                cand_hasher.update(self.store.coordinate().as_bytes());
                cand_hasher.update(b"\0");
                cand_hasher.update(self.read_bytes.to_le_bytes());
                hash_symlink_meta(&mut cand_hasher, "db", &db.db_path);
                hash_symlink_meta(&mut cand_hasher, "wal", &db.wal_path);
                hash_symlink_meta(&mut cand_hasher, "shm", &db.shm_path);
                hash_symlink_meta(&mut cand_hasher, "brain", &brain);
                hash_symlink_meta(&mut cand_hasher, "session_brain", &session_brain);
                hash_symlink_meta(&mut cand_hasher, "system", &system_dir);
                hash_symlink_meta(&mut cand_hasher, "logs", &logs_dir);
                hash_symlink_meta(&mut cand_hasher, "tx", &transcript);
                candidates.push(CandidateStamp {
                    id: db.id.clone(),
                    stamp: hex_lower(&cand_hasher.finalize()),
                });
            }
        }

        Some(StoreFingerprint {
            fingerprint: hex_lower(&hasher.finalize()),
            total_candidates,
            all_unique_ids,
            all_clean,
            candidates,
        })
    }
}

impl Backend for AntigravityBackend {
    fn harness(&self) -> &'static str {
        HARNESS
    }

    fn store(&self) -> Option<String> {
        Some(self.store.coordinate())
    }

    fn store_label(&self) -> Option<&str> {
        self.store.store_label()
    }

    fn store_descriptor(&self) -> Option<StoreDescriptor> {
        Some(store_descriptor_from_native(self, &self.store))
    }

    fn store_fingerprint(&self, ceiling: usize) -> Option<StoreFingerprint> {
        self.fingerprint_store(ceiling)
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

    fn accounting_bases(&self) -> &'static [AccountingBasis] {
        &[AccountingBasis::SummedRequests]
    }

    fn available(&self) -> bool {
        self.store.available()
    }

    fn kinds(&self) -> KindDeclaration {
        KindDeclaration {
            recordable: TurnSelection::only([
                TurnKind::Operator,
                TurnKind::Assistant,
                TurnKind::Reasoning,
                TurnKind::Tool,
                TurnKind::Notice,
            ]),
            user_default: None,
        }
    }

    fn list(&self, query: &Query) -> Result<Listing> {
        let mut listing = self.list_candidates(query);
        listing.sessions.truncate(query.limit);
        Ok(listing)
    }

    fn list_with_search(&self, query: &Query, needle: &str, tail: usize) -> Result<Listing> {
        let mut listing =
            super::filter_listing_search(self, self.list_candidates(query), needle, tail);
        listing.sessions.truncate(query.limit);
        Ok(listing)
    }

    fn locate(&self, id: &str) -> Result<Option<Session>> {
        self.store
            .locate_exact(id)?
            .as_ref()
            .map(|native| self.session(native))
            .transpose()
    }

    fn transcript(&self, session: &Session, tail: usize) -> Result<Transcript> {
        let path = recording_path(session)?;
        let recording = read_recording(path, self.read_bytes)?;
        let domain = format!("file:{}", path.display());
        let mut turns = Vec::new();
        let mut unmapped = UnmappedTally::default();
        let mut usage = AntigravityUsage::default();
        for (record, span) in recording.tail.values.iter().zip(&recording.tail.spans) {
            usage.observe_record(record, None);
            let mut parsed = read_and_tally(record, &mut unmapped);
            attach_record_refs(
                &mut parsed,
                &domain,
                Some(&recording.tail.source_revision),
                Some(*span),
            );
            turns.extend(parsed);
        }
        let mut updated = session.clone();
        updated.model = recording.tail.values.iter().rev().find_map(record_model);
        (updated.model_observation, updated.model_selections) = bounded_selections(&recording.tail);
        let mut activity = ActivityRange::default();
        for record in recording.head.iter().chain(&recording.tail.values) {
            activity.observe_timestamp(timestamp(&record["created_at"]));
        }
        activity.apply(&mut updated);
        let coverage = if recording.tail.truncated {
            AccountingCoverage::ReadWindow
        } else {
            AccountingCoverage::Session
        };
        usage.apply(&mut updated, coverage, recording.tail.skipped);
        let mut transcript = transcript_from_recording(
            updated,
            turns,
            tail,
            &recording,
            None,
            None,
            self.t3_notes(&session.id),
        );
        transcript.kinds = Some(self.kinds());
        if let Some(read) = &mut transcript.read {
            read.unmapped = Some(unmapped.finish());
        }
        Ok(transcript)
    }

    fn supports_full_search(&self) -> bool {
        true
    }

    fn first_prompt_markers(
        &self,
        sessions: &[&Session],
    ) -> Vec<Option<Result<crate::launch_parent::LaunchMarker>>> {
        sessions
            .iter()
            .map(|session| {
                let path = match recording_path(session) {
                    Ok(path) => path,
                    Err(error) => return Some(Err(error)),
                };
                Some(
                    first_prompt_in_file(path, HARNESS, &session.id, antigravity_prompt_text)
                        .map(|record| marker_of(record.as_ref(), antigravity_prompt_text)),
                )
            })
            .collect()
    }

    fn lineage(&self, session: &Session) -> Result<Lineage> {
        let children = detached_children(&self.store, &session.id)?
            .into_iter()
            .map(|child| {
                let mut reference = ChildRef::new(child.id.clone(), HARNESS);
                reference.session_id = Some(child.id);
                reference.resolved = true;
                reference.source = vec![
                    SourceRef::File {
                        path: child.descriptor.display().to_string(),
                    },
                    SourceRef::Record {
                        native_id: child.task,
                    },
                ];
                reference
            })
            .collect();
        Ok(Lineage {
            children,
            ..Lineage::default()
        })
    }

    fn stream_lineage(&self, session: &Session) -> Result<crate::lineage::Lineage> {
        self.lineage(session)
    }

    fn stream_transcript_with(
        &self,
        session: &Session,
        replay: Option<&StreamedTranscript>,
        options: StreamOptions,
        turn: &mut dyn FnMut(Turn) -> Result<()>,
    ) -> Result<StreamedTranscript> {
        let path = recording_path(session)?;
        let domain = format!("file:{}", path.display());
        let mut whole = session.clone();
        whole.model = None;
        whole.model_observation = None;
        whole.model_selections = Vec::new();
        whole.tokens = None;
        whole.cost = None;
        whole.accounting = None;
        whole.usage_detail = None;
        whole.list_price_estimate = None;
        let mut activity = ActivityRange::default();
        let mut unmapped = UnmappedTally::default();
        let mut selections = Selections::default();
        let mut usage = AntigravityUsage::default();
        let mut placer = Placer::new(&[]).keeping(options.timeline);
        let mut prev_end: Option<u64> = None;
        let mut stamps = super::TurnStamps::new(options);
        let mut emit = super::timed(&mut stamps, turn);
        let read = stream_jsonl(path, replay_pin(replay)?, |record, span, revision| {
            if prev_end.is_some_and(|end| end != span.start) {
                selections.interrupt();
                placer.unreadable();
            }
            prev_end = Some(span.end);
            let ts = timestamp(&record["created_at"]);
            activity.observe_timestamp(ts);
            if let Some(model) = record_model(record) {
                let step_id = record["step_index"].as_u64().map(|idx| idx.to_string());
                selections.observe(model.clone(), ts, step_id.as_deref());
                whole.model = Some(model);
            }
            usage.observe_record(record, Some(&mut placer));
            let mut turns = read_and_tally(record, &mut unmapped);
            attach_record_refs(&mut turns, &domain, Some(revision), Some(span));
            let produced = !turns.is_empty();
            for turn in turns {
                emit(turn)?;
            }
            Ok(produced)
        })?;
        drop(emit);
        if read.skipped > 0 {
            selections.interrupt();
        }
        activity.apply(&mut whole);
        whole.start_uncertain = false;
        (whole.model_observation, whole.model_selections) = selections.finish(true);
        let unrecognized_usage = usage.unrecognized_usage;
        usage.apply(&mut whole, AccountingCoverage::Session, read.skipped);
        let placed = placer.finish();
        let (turn_times, requests, timeline_withheld) = stamps.finish(placed.timeline());
        let notes = replay.map_or_else(|| self.t3_notes(&session.id), |read| read.notes.clone());
        Ok(StreamedTranscript {
            coordinates: StreamCoordinates::FileBytes,
            source_length: read.source_length,
            source_bounds: Vec::new(),
            source_revision: Some(read.revision),
            source_prefix_sha256: Some(read.prefix_sha256),
            skipped: read.skipped,
            gaps: read.gaps,
            trailing_record: None,
            terminal: None,
            notes,
            unmapped: Some(unmapped.finish()),
            unrecognized_usage,
            kinds: Some(self.kinds()),
            folded: Some(Box::new(FoldedSession {
                asked: session.clone(),
                whole,
            })),
            turn_times,
            requests,
            timeline_withheld,
            locations: None,
        })
    }

    fn stream_session(&self, session: &Session, read: &StreamedTranscript) -> Result<Session> {
        read.folded_for(session)
            .context("Antigravity stream belongs to a different session")
    }

    fn stream_spans(
        &self,
        session: &Session,
        read: &StreamedTranscript,
        spans: &[SpanBounds],
    ) -> Result<SpanSessions> {
        let path = recording_path(session)?;
        let mut records: Vec<(u64, SpanEvent)> = Vec::new();
        let mut activity = ActivityRange::default();
        let mut last_model = None;
        let mut selections = Selections::default();
        let mut prev_end: Option<u64> = None;
        let streamed = stream_jsonl(path, Some(read.pin()?), |record, span, _| {
            if prev_end.is_some_and(|end| end != span.start) {
                selections.interrupt();
            }
            prev_end = Some(span.end);
            let ts = timestamp(&record["created_at"]);
            activity.observe_timestamp(ts);
            if let Some(model) = record_model(record) {
                let step_id = record["step_index"].as_u64().map(|idx| idx.to_string());
                selections.observe(model.clone(), ts, step_id.as_deref());
                last_model = Some(model);
            }
            if let Some(event) = classify_usage(record) {
                records.push((span.start, event));
            }
            Ok(false)
        })?;
        if streamed.skipped > 0 {
            selections.interrupt();
        }
        let mut placer = Placer::new(spans);
        let mut whole_usage = AntigravityUsage::default();
        let mut per_figure = vec![AntigravityUsage::default(); placer.figures()];
        let mut gaps = streamed.gaps.iter().peekable();
        for (start, event) in records {
            while gaps.next_if(|gap| gap.span.start < start).is_some() {
                placer.unreadable();
            }
            let held = whole_usage.observe_event(event.clone(), Some(&mut placer));
            for index in held {
                per_figure[index].observe_event(event.clone(), None);
            }
        }
        for _ in gaps {
            placer.unreadable();
        }

        let mut base = session.clone();
        base.model = last_model;
        base.tokens = None;
        base.cost = None;
        base.accounting = None;
        base.usage_detail = None;
        base.list_price_estimate = None;
        base.start_uncertain = false;
        activity.apply(&mut base);
        (base.model_observation, base.model_selections) = selections.finish(true);

        let mut whole = base.clone();
        whole_usage.apply(&mut whole, AccountingCoverage::Session, streamed.skipped);

        let placed = placer.finish();
        let figures = per_figure
            .into_iter()
            .map(|usage| {
                let mut figure = base.clone();
                usage.apply(&mut figure, AccountingCoverage::Session, 0);
                crate::span::keep_identity(&mut figure, &whole);
                figure
            })
            .collect();
        Ok(SpanSessions::assemble(placed, figures, whole, Vec::new()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RequestRecord {
    step_index: Option<u64>,
    at: Option<DateTime<Utc>>,
    model: Option<Model>,
    tokens: Tokens,
    stopped: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SpanEvent {
    Request(RequestRecord),
    FailedAttempt { at: Option<DateTime<Utc>> },
    UnrecognizedUsage { at: Option<DateTime<Utc>> },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CounterParse {
    Absent,
    Valid(u64),
    Invalid,
}

fn parse_counter(record: &Value, key: &str) -> CounterParse {
    match record.get(key) {
        None | Some(Value::Null) => CounterParse::Absent,
        Some(value) => match value.as_u64() {
            Some(n) => CounterParse::Valid(n),
            None => CounterParse::Invalid,
        },
    }
}

fn has_any_usage_key(record: &Value) -> bool {
    let Some(map) = record.as_object() else {
        return false;
    };
    DIRECT_TOKEN_KEYS
        .iter()
        .chain(UNRECOGNIZED_USAGE_KEYS.iter())
        .any(|key| map.get(*key).is_some_and(|v| !v.is_null()))
}

fn has_unrecognized_usage_container(record: &Value) -> bool {
    let Some(map) = record.as_object() else {
        return false;
    };
    UNRECOGNIZED_USAGE_KEYS
        .iter()
        .any(|key| map.get(*key).is_some_and(|v| !v.is_null()))
}

fn parse_direct_tokens(record: &Value) -> Option<(Tokens, bool)> {
    let input = parse_counter(record, "input_tokens");
    let output = parse_counter(record, "output_tokens");
    let cache_read = parse_counter(record, "cache_read_tokens");
    let cache_write = parse_counter(record, "cache_write_tokens");
    let thinking = parse_counter(record, "thinking_tokens");
    let reasoning = parse_counter(record, "reasoning_tokens");
    if [input, output, cache_read, cache_write, thinking, reasoning]
        .contains(&CounterParse::Invalid)
    {
        return None;
    }
    let reasoning_val = match (thinking, reasoning) {
        (CounterParse::Valid(t), CounterParse::Valid(r)) if t != r => return None,
        (CounterParse::Valid(t), _) => Some(t),
        (_, CounterParse::Valid(r)) => Some(r),
        _ => None,
    };
    let val = |p: CounterParse| match p {
        CounterParse::Valid(v) => Some(v),
        _ => None,
    };
    let tokens = Tokens {
        input: val(input),
        output: val(output),
        reasoning: reasoning_val,
        cache_read: val(cache_read),
        cache_write: val(cache_write),
    };
    let any_present = tokens.input.is_some()
        || tokens.output.is_some()
        || tokens.reasoning.is_some()
        || tokens.cache_read.is_some()
        || tokens.cache_write.is_some();
    Some((tokens, any_present))
}

fn classify_usage(record: &Value) -> Option<SpanEvent> {
    let typ = record["type"].as_str();
    let source = record["source"].as_str();
    let status = record["status"].as_str();
    let at = timestamp(&record["created_at"]);
    let step_index = record["step_index"].as_u64();

    match (typ, source) {
        (Some("PLANNER_RESPONSE"), Some("MODEL")) => {
            if has_unrecognized_usage_container(record) {
                return Some(SpanEvent::UnrecognizedUsage { at });
            }
            let Some((tokens, any_present)) = parse_direct_tokens(record) else {
                return Some(SpanEvent::UnrecognizedUsage { at });
            };
            let model = record_model(record);
            if status == Some("DONE") {
                Some(SpanEvent::Request(RequestRecord {
                    step_index,
                    at,
                    model,
                    tokens,
                    stopped: false,
                }))
            } else if any_present {
                Some(SpanEvent::Request(RequestRecord {
                    step_index,
                    at,
                    model,
                    tokens,
                    stopped: true,
                }))
            } else {
                Some(SpanEvent::FailedAttempt { at })
            }
        }
        (Some("CHECKPOINT"), Some("SYSTEM")) => {
            if !has_any_usage_key(record) {
                return None;
            }
            if has_unrecognized_usage_container(record) || status != Some("DONE") {
                return Some(SpanEvent::UnrecognizedUsage { at });
            }
            let Some((tokens, any_present)) = parse_direct_tokens(record) else {
                return Some(SpanEvent::UnrecognizedUsage { at });
            };
            if !any_present {
                return Some(SpanEvent::UnrecognizedUsage { at });
            }
            Some(SpanEvent::Request(RequestRecord {
                step_index,
                at,
                model: record_model_field(record),
                tokens,
                stopped: false,
            }))
        }
        _ => has_any_usage_key(record).then_some(SpanEvent::UnrecognizedUsage { at }),
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ModelKey {
    model: String,
    variant: Option<String>,
}

#[derive(Clone, Default)]
struct ModelAcc {
    tokens: TokenTotals,
    requests: usize,
    stopped: bool,
}

#[derive(Clone, Default)]
struct AntigravityUsage {
    totals: TokenTotals,
    by_model: BTreeMap<ModelKey, ModelAcc>,
    unattributed_totals: TokenTotals,
    observed: usize,
    counted: usize,
    attributed: usize,
    unattributed: usize,
    stopped_with_usage: usize,
    request_failures: usize,
    unrecognized_usage: usize,
    conflicting_steps: usize,
    step_bound_reached: bool,
    seen_steps: HashMap<u64, (Tokens, Option<Model>)>,
    uses: RequestUses,
}

impl AntigravityUsage {
    fn observe_record(&mut self, record: &Value, placer: Option<&mut Placer>) -> Vec<usize> {
        let Some(event) = classify_usage(record) else {
            return Vec::new();
        };
        self.observe_event(event, placer)
    }

    fn observe_event(&mut self, event: SpanEvent, placer: Option<&mut Placer>) -> Vec<usize> {
        match event {
            SpanEvent::UnrecognizedUsage { at } => {
                self.unrecognized_usage += 1;
                placer.map_or_else(Vec::new, |p| {
                    p.record(at, MeasurementReason::UnrecognizedUsage)
                })
            }
            SpanEvent::FailedAttempt { at } => {
                self.request_failures += 1;
                placer.map_or_else(Vec::new, |p| {
                    p.record(at, MeasurementReason::StoppedAttempt)
                })
            }
            SpanEvent::Request(req) => {
                self.observed += 1;
                if let Some(step) = req.step_index {
                    if let Some(prior) = self.seen_steps.get(&step) {
                        if *prior == (req.tokens.clone(), req.model.clone()) {
                            return Vec::new();
                        }
                        self.conflicting_steps += 1;
                        return placer.map_or_else(Vec::new, |p| {
                            p.record(req.at, MeasurementReason::Undetermined)
                        });
                    }
                    if self.seen_steps.len() < MAX_SEEN_STEPS {
                        self.seen_steps
                            .insert(step, (req.tokens.clone(), req.model.clone()));
                    } else {
                        self.step_bound_reached = true;
                    }
                }
                self.counted += 1;
                if req.stopped {
                    self.stopped_with_usage += 1;
                }
                self.totals.add(
                    req.tokens.input,
                    req.tokens.output,
                    req.tokens.reasoning,
                    req.tokens.cache_read,
                    req.tokens.cache_write,
                );
                if let Some(convention) = TokenConvention::of(HARNESS) {
                    let disjoint = DisjointTokens::from_native(&req.tokens, convention, None);
                    self.uses.push(req.at, req.model.as_ref(), &disjoint);
                } else {
                    self.uses.discard();
                }
                match &req.model {
                    Some(model) => {
                        self.attributed += 1;
                        let entry = self
                            .by_model
                            .entry(ModelKey {
                                model: model.id.clone(),
                                variant: model.variant.clone(),
                            })
                            .or_default();
                        entry.tokens.add(
                            req.tokens.input,
                            req.tokens.output,
                            req.tokens.reasoning,
                            req.tokens.cache_read,
                            req.tokens.cache_write,
                        );
                        entry.requests += 1;
                        entry.stopped |= req.stopped;
                    }
                    None => {
                        self.unattributed += 1;
                        self.unattributed_totals.add(
                            req.tokens.input,
                            req.tokens.output,
                            req.tokens.reasoning,
                            req.tokens.cache_read,
                            req.tokens.cache_write,
                        );
                    }
                }
                let step_id = req.step_index.map(|idx| idx.to_string());
                placer.map_or_else(Vec::new, |p| p.request(req.at, step_id.as_deref()))
            }
        }
    }

    fn apply(self, session: &mut Session, coverage: AccountingCoverage, skipped: usize) {
        let (tokens, measurement_coverage) = self.totals.finish_covered();
        session.accounting = accounting_for(
            tokens.as_ref(),
            None,
            &measurement_coverage,
            AccountingBasis::SummedRequests,
            coverage,
        );
        session.tokens = tokens;
        session.cost = None;

        let by_model = (!self.by_model.is_empty()).then(|| {
            self.by_model
                .into_iter()
                .map(|(key, acc)| {
                    let (tokens, cov) = acc.tokens.finish_covered();
                    let incomplete = known_subtotal_notes(&cov);
                    let mut completeness = MeasurementCompleteness::default();
                    if acc.stopped {
                        completeness.qualify_all(MeasurementReason::StoppedAttempt);
                    }
                    ModelUsage {
                        list_price_estimate: None,
                        cache_write_by_ttl: None,
                        measurement_completeness: completeness,
                        model: key.model,
                        variant: key.variant,
                        tokens,
                        cost: None,
                        cost_coverage: None,
                        request_count: Some(acc.requests),
                        measurement_coverage: cov,
                        measurement_incomplete: incomplete,
                    }
                })
                .collect::<Vec<_>>()
        });

        let attribution = (self.unattributed > 0).then(|| {
            let (unattributed_tokens, unattributed_coverage) =
                self.unattributed_totals.finish_covered();
            UsageAttribution {
                basis: ObservationBasis::UsageRecord,
                coverage,
                observed: self.observed,
                counted: self.counted,
                attributed: self.attributed,
                unattributed: self.unattributed,
                leading_uncounted: 0,
                resets: 0,
                outside_total: 0,
                outside_total_tokens: None,
                outside_total_coverage: BTreeMap::new(),
                unattributed_tokens,
                unattributed_coverage,
                unattributed_completeness: MeasurementCompleteness::default(),
                incomplete: vec!["unattributed".to_owned()],
                bounds: Vec::new(),
            }
        });

        let mut completeness = MeasurementCompleteness::default();
        if self.stopped_with_usage > 0 {
            completeness.qualify_all(MeasurementReason::StoppedAttempt);
        }
        if self.conflicting_steps > 0 || self.step_bound_reached {
            completeness.qualify_all(MeasurementReason::Undetermined);
        }
        if skipped > 0 {
            completeness.qualify_all(MeasurementReason::UnreadableRecord);
        }

        let mut accounting_notes = Vec::new();
        if self.conflicting_steps > 0 {
            accounting_notes.push(format!(
                "{} Antigravity usage step(s) carried conflicting witnesses for the same step_index and were not summed.",
                self.conflicting_steps
            ));
        }
        if self.step_bound_reached {
            accounting_notes.push(format!(
                "Antigravity step deduplication reached the {MAX_SEEN_STEPS}-step bound."
            ));
        }

        if self.unattributed > 0 || self.conflicting_steps > 0 || self.step_bound_reached {
            match &mut session.model_observation {
                Some(status) => status.attribution_uncertain = true,
                None => {
                    session.model_observation = Some(ModelObservationStatus {
                        mixed: false,
                        head_read: matches!(coverage, AccountingCoverage::Session),
                        attribution_uncertain: true,
                        distinct_observed: Some(0),
                    });
                }
            }
        }

        let measurement_incomplete = known_subtotal_notes(&measurement_coverage);
        session.usage_detail = UsageDetail {
            by_model,
            attribution,
            measurement_coverage,
            measurement_incomplete,
            measurement_completeness: completeness,
            request_failures: self.request_failures,
            unrecognized_usage: self.unrecognized_usage,
            accounting_notes,
            request_uses: Some(self.uses).filter(|uses| !uses.is_empty()),
            ..UsageDetail::default()
        }
        .into_option();
    }
}

fn bounded_selections(
    read: &super::Jsonl,
) -> (
    Option<crate::model::ModelObservationStatus>,
    Vec<crate::model::ModelSelectionSpan>,
) {
    let mut selections = Selections::default();
    for (index, record) in read.values.iter().enumerate() {
        if index > 0 && read.spans[index - 1].end != read.spans[index].start {
            selections.interrupt();
        }
        if let Some(model) = record_model(record) {
            let step_id = record["step_index"].as_u64().map(|idx| idx.to_string());
            selections.observe(model, timestamp(&record["created_at"]), step_id.as_deref());
        }
    }
    if read.skipped > 0 {
        selections.interrupt();
    }
    selections.finish(!read.truncated)
}

fn workspace_directory(database: &Path) -> Option<PathBuf> {
    let bound = MAX_METADATA_BLOB_BYTES * 2 + 256;
    let rows = query_sqlite(
        database,
        &format!(
            "SELECT hex(data) AS data FROM trajectory_metadata_blob
             WHERE id = 'main' AND typeof(data) = 'blob' AND length(data) <= {MAX_METADATA_BLOB_BYTES}
             LIMIT 1"
        ),
        bound,
    )
    .ok()?;
    let [row] = rows.as_slice() else {
        return None;
    };
    let hex = row["data"].as_str()?;
    let bytes = decode_hex(hex)?;
    let raw_uri = length_field(&bytes, 7)
        .or_else(|| length_field(&bytes, 1).and_then(|ws| length_field(ws, 1)))?;
    let uri = std::str::from_utf8(raw_uri).ok()?;
    file_uri_to_path(uri)
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect()
}

fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let encoded = rest.strip_prefix("localhost").unwrap_or(rest);
    if !encoded.starts_with('/') {
        return None;
    }
    let decoded = percent_decode(encoded)?;
    (!decoded.is_empty()).then(|| PathBuf::from(decoded))
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub(crate) fn transcript_path_from_database(database: &Path, id: &str) -> Result<PathBuf> {
    let profile = database
        .parent()
        .and_then(Path::parent)
        .context("Antigravity database has no profile")?;
    Ok(profile
        .join("brain")
        .join(id)
        .join(".system_generated/logs/transcript_full.jsonl"))
}

fn recording_path(session: &Session) -> Result<&Path> {
    let path = super::session_file_path(session)
        .context("Antigravity session has no transcript locator")?;
    check_recording_path(path)?;
    Ok(path)
}

pub(crate) fn check_recording_path(path: &Path) -> Result<()> {
    check_recording_path_with_database(path, None)
}

pub(crate) fn check_recording_path_with_database(
    path: &Path,
    database: Option<&Path>,
) -> Result<()> {
    // Check outermost-to-innermost so a symlinked ancestor is rejected even
    // when inner directories beneath it are absent.
    let mut ancestors: Vec<&Path> = path.ancestors().skip(1).take(5).collect();
    ancestors.reverse();
    for directory in ancestors {
        match std::fs::symlink_metadata(directory) {
            Ok(metadata) => {
                anyhow::ensure!(
                    metadata.is_dir(),
                    "Antigravity transcript directory is not a native directory: {}",
                    directory.display()
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(missing_transcript_error(path, database, error));
            }
            Err(error) => {
                return Err(anyhow::Error::new(error).context(format!(
                    "Antigravity transcript unavailable at {}",
                    path.display()
                )));
            }
        }
    }
    match std::fs::symlink_metadata(path) {
        Ok(info) => {
            anyhow::ensure!(
                info.is_file(),
                "Antigravity transcript is not a regular native file: {}",
                path.display()
            );
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(missing_transcript_error(path, database, error))
        }
        Err(error) => Err(anyhow::Error::new(error).context(format!(
            "Antigravity transcript unavailable at {}",
            path.display()
        ))),
    }
}

/// Validate that none of the native path components are symlinks or non-regular
/// files, while allowing `NotFound` so callers resuming an existing position
/// can report a deleted file as replaced.
pub(crate) fn check_recording_path_no_symlinks(path: &Path) -> Result<()> {
    let mut ancestors: Vec<&Path> = path.ancestors().skip(1).take(5).collect();
    ancestors.reverse();
    for directory in ancestors {
        match std::fs::symlink_metadata(directory) {
            Ok(metadata) => {
                anyhow::ensure!(
                    metadata.is_dir(),
                    "Antigravity transcript directory is not a native directory: {}",
                    directory.display()
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(anyhow::Error::new(error).context(format!(
                    "Antigravity transcript unavailable at {}",
                    path.display()
                )));
            }
        }
    }
    match std::fs::symlink_metadata(path) {
        Ok(info) => {
            anyhow::ensure!(
                info.is_file(),
                "Antigravity transcript is not a regular native file: {}",
                path.display()
            );
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(anyhow::Error::new(error).context(format!(
            "Antigravity transcript unavailable at {}",
            path.display()
        ))),
    }
}

fn missing_transcript_error(
    path: &Path,
    database: Option<&Path>,
    error: std::io::Error,
) -> anyhow::Error {
    let derived;
    let db = match database {
        Some(db) => Some(db),
        None => {
            derived = derive_database_from_transcript_path(path);
            derived.as_deref()
        }
    };
    if let Some(has_steps) = db.and_then(database_has_steps) {
        return if has_steps {
            anyhow::anyhow!(
                "Antigravity transcript unavailable at {}: conversation database has recorded steps, but transcript_full.jsonl is absent",
                path.display()
            )
        } else {
            anyhow::anyhow!(
                "Antigravity transcript unavailable at {}: conversation has no recorded steps",
                path.display()
            )
        };
    }
    anyhow::Error::new(error).context(format!(
        "Antigravity transcript unavailable at {}",
        path.display()
    ))
}

fn derive_database_from_transcript_path(path: &Path) -> Option<PathBuf> {
    // Expected layout: <profile>/brain/<id>/.system_generated/logs/transcript_full.jsonl
    let profile = path.ancestors().nth(5)?;
    let id = path.ancestors().nth(3)?.file_name()?.to_str()?;
    let conversations = profile.join("conversations");
    if !std::fs::symlink_metadata(&conversations)
        .ok()
        .is_some_and(|meta| meta.is_dir())
    {
        return None;
    }
    let db = conversations.join(format!("{id}.db"));
    std::fs::symlink_metadata(&db)
        .ok()
        .is_some_and(|meta| meta.is_file())
        .then_some(db)
}

fn database_has_steps(database: &Path) -> Option<bool> {
    let rows = query_sqlite(
        database,
        "SELECT EXISTS(SELECT 1 FROM steps) AS any_steps",
        1024,
    )
    .ok()?;
    let [row] = rows.as_slice() else {
        return None;
    };
    match row["any_steps"].as_u64()? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

fn antigravity_prompt_text(record: &Value) -> Option<String> {
    (record["type"] == "USER_INPUT" && record["source"] == "USER_EXPLICIT")
        .then(|| record["content"].as_str().map(str::to_owned))
        .flatten()
}

pub(crate) fn record_model(record: &Value) -> Option<Model> {
    (record["type"] == "PLANNER_RESPONSE")
        .then(|| record_model_field(record))
        .flatten()
}

pub(crate) fn parse_recording_item_turn(
    meta: &Value,
    kind: crate::recording::Kind,
    content: &Value,
) -> Option<Turn> {
    match kind {
        crate::recording::Kind::User => content
            .as_str()
            .filter(|text| !text.is_empty())
            .map(|text| turn(meta, Role::User, TurnKind::Operator, text.to_owned())),
        crate::recording::Kind::Assistant => content
            .as_str()
            .filter(|text| !text.is_empty())
            .map(|text| turn(meta, Role::Assistant, TurnKind::Assistant, text.to_owned())),
        crate::recording::Kind::Reasoning => content
            .as_str()
            .filter(|text| !text.is_empty())
            .map(|text| turn(meta, Role::Reasoning, TurnKind::Reasoning, text.to_owned())),
        crate::recording::Kind::Notice => {
            let text = content
                .as_str()
                .filter(|text| !text.is_empty())
                .unwrap_or("Antigravity recorded an error")
                .to_owned();
            Some(turn(meta, Role::System, TurnKind::Notice, text))
        }
        _ => None,
    }
}

/// Split a recognized trailing `-<effort>` suffix from an Antigravity model
/// string when a non-empty base model precedes the hyphen. Antigravity writes
/// effort onto the model field rather than in a separate attribute.
fn split_model_effort(raw: &str) -> Model {
    if let Some((base, suffix)) = raw.rsplit_once('-') {
        if !base.is_empty() && EFFORT_SUFFIXES.contains(&suffix) {
            return Model {
                id: base.to_owned(),
                variant: Some(suffix.to_owned()),
            };
        }
    }
    Model {
        id: raw.to_owned(),
        variant: None,
    }
}

fn record_model_field(record: &Value) -> Option<Model> {
    record["model"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(split_model_effort)
}

fn read_and_tally(record: &Value, tally: &mut UnmappedTally) -> Vec<Turn> {
    let parsed = read_turns(record);
    if parsed.is_empty() {
        let kind = match record["type"].as_str() {
            Some("SYSTEM_MESSAGE" | "CHECKPOINT") => {
                tally.add(record["type"].as_str().unwrap_or_default().to_owned(), true);
                return parsed;
            }
            Some("PLANNER_RESPONSE") => "PLANNER_RESPONSE",
            Some("USER_INPUT") => "USER_INPUT",
            Some("GENERIC") => "GENERIC",
            _ => "(unknown Antigravity step)",
        };
        tally.add(kind.to_owned(), false);
    }
    parsed
}

fn read_turns(record: &Value) -> Vec<Turn> {
    let mut turns = Vec::new();
    match (record["type"].as_str(), record["source"].as_str()) {
        (Some("USER_INPUT"), Some("USER_EXPLICIT")) => {
            turns.extend(text_turn(record, Role::User, TurnKind::Operator, "content"));
        }
        (Some("PLANNER_RESPONSE"), Some("MODEL")) => {
            turns.extend(text_turn(
                record,
                Role::Assistant,
                TurnKind::Assistant,
                "content",
            ));
            turns.extend(text_turn(
                record,
                Role::Reasoning,
                TurnKind::Reasoning,
                "thinking",
            ));
            let base_step = (record["status"].as_str() == Some("DONE"))
                .then(|| record["step_index"].as_u64())
                .flatten();
            if let Some(calls) = record["tool_calls"].as_array() {
                for (index, call) in calls.iter().enumerate() {
                    if let Some(name) = call["name"].as_str().filter(|name| !name.is_empty()) {
                        let call_id = call["call_id"]
                            .as_str()
                            .or_else(|| call["id"].as_str())
                            .filter(|id| !id.is_empty())
                            .map(str::to_owned)
                            .or_else(|| {
                                base_step
                                    .and_then(|step| step.checked_add(1))
                                    .and_then(|step| step.checked_add(index as u64))
                                    .map(|target| format!("step-{target}"))
                            });
                        let mut turn = turn(record, Role::Tool, TurnKind::Tool, call.to_string());
                        turn.parts.push(tool_part(
                            call,
                            &format!("tool_calls[{index}]"),
                            "tool-call",
                        ));
                        turn.coverage = Some(tool_coverage());
                        turn.tool = Some(antigravity_call_event(
                            name.to_owned(),
                            call_id,
                            Bounded::retaining_value(&call["args"]),
                        ));
                        turns.push(turn);
                    }
                }
            }
        }
        (Some("GENERIC"), Some("MODEL")) => {
            if let Some(text) = record["content"].as_str().filter(|text| !text.is_empty()) {
                let mut result = turn(record, Role::Tool, TurnKind::Tool, text.to_owned());
                result
                    .parts
                    .push(tool_part(&record["content"], "content", "tool-result"));
                result.coverage = Some(tool_coverage());
                // Prefer any explicit native call ID; otherwise pair by
                // consecutive step_index order from a DONE PLANNER_RESPONSE.
                let call_id = record["call_id"]
                    .as_str()
                    .or_else(|| record["tool_call_id"].as_str())
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        record["step_index"]
                            .as_u64()
                            .map(|step| format!("step-{step}"))
                    });
                result.tool = Some(antigravity_result_event(
                    call_id,
                    record["status"].as_str(),
                    record["exit_code"].as_i64(),
                    text,
                ));
                turns.push(result);
            }
        }
        _ => {}
    }
    if record["status"] == "ERROR" && record["source"] == "MODEL" {
        turns.push(
            text_turn(record, Role::System, TurnKind::Notice, "error").unwrap_or_else(|| {
                turn(
                    record,
                    Role::System,
                    TurnKind::Notice,
                    "Antigravity recorded an error".to_owned(),
                )
            }),
        );
    }
    turns
}

fn text_turn(record: &Value, role: Role, kind: TurnKind, field: &str) -> Option<Turn> {
    let text = record[field].as_str().filter(|text| !text.is_empty())?;
    let mut turn = turn(record, role, kind, text.to_owned());
    turn.parts.push(text_part(
        text,
        field,
        record["type"].as_str().unwrap_or_default(),
    ));
    Some(turn)
}

fn turn(record: &Value, role: Role, kind: TurnKind, text: String) -> Turn {
    Turn {
        origin: None,
        text_truncated: None,
        text_chars: None,
        context_event: None,
        model: record_model(record),
        role,
        kind,
        text,
        ts: timestamp(&record["created_at"]),
        ordinal: 0,
        native_id: record["step_index"].as_u64().map(|index| index.to_string()),
        request_turn_id: None,
        metadata: record["status"].as_str().map(|status| EntryMetadata {
            engine: None,
            status: Some(status.to_owned()),
            label: None,
            source_fields: [("status".to_owned(), "/status".to_owned())].into(),
        }),
        record_ref: None,
        channel: None,
        recipient: None,
        parts: Vec::new(),
        coverage: None,
        tool: None,
    }
}

fn is_antigravity_uuid_v4(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 36
        && bytes[14] == b'4'
        && matches!(bytes[19], b'8' | b'9' | b'a' | b'b' | b'A' | b'B')
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

fn antigravity_call_event(
    name: String,
    call_id: Option<String>,
    arguments: Option<Bounded>,
) -> ToolEvent {
    ToolEvent {
        exit: None,
        kind: EventKind::ToolCall,
        subtype: "PLANNER_RESPONSE".to_owned(),
        name: Some(name),
        call_id,
        status: None,
        arguments,
        output: None,
        read: None,
        returned_read: None,
        commit_scan: None,
        edit_scan: None,
        completed_ts: None,
        invocations: Vec::new(),
        artifact_references: Vec::new(),
        artifact_consumptions: Vec::new(),
        self_contained: false,
    }
}

fn antigravity_result_event(
    call_id: Option<String>,
    status: Option<&str>,
    exit: Option<i64>,
    text: &str,
) -> ToolEvent {
    let finished = !matches!(status, Some("RUNNING" | "PENDING"));
    ToolEvent {
        exit,
        kind: EventKind::ToolResult,
        subtype: "GENERIC".to_owned(),
        name: None,
        call_id,
        status: status.map(str::to_owned),
        arguments: None,
        output: Some(Bounded::from_text(text)),
        read: None,
        returned_read: None,
        commit_scan: finished
            .then(|| crate::commit_observations::antigravity_scan(status, exit, text)),
        edit_scan: finished
            .then(|| crate::edit_observations::EditScan::antigravity(status, exit, text)),
        completed_ts: None,
        invocations: Vec::new(),
        artifact_references: Vec::new(),
        artifact_consumptions: Vec::new(),
        self_contained: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn file_uri_decodes_local_paths_and_rejects_non_file_schemes() {
        assert_eq!(
            file_uri_to_path("file:///home/lobo/code/my%20repo"),
            Some(PathBuf::from("/home/lobo/code/my repo"))
        );
        assert_eq!(
            file_uri_to_path("file://localhost/tmp/work"),
            Some(PathBuf::from("/tmp/work"))
        );
        assert_eq!(file_uri_to_path("https://example.com/repo"), None);
        assert_eq!(file_uri_to_path("file://relative"), None);
    }

    #[test]
    fn usage_accumulator_deduplicates_identical_steps_and_flags_conflicts_and_checkpoints() {
        let mut usage = AntigravityUsage::default();
        let planner = json!({
            "step_index": 1,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-11-25T10:00:00Z",
            "model": "gemini-4-neon-xhigh",
            "input_tokens": 100,
            "cache_read_tokens": 400,
            "output_tokens": 50
        });
        usage.observe_record(&planner, None);
        // Exact duplicate witness counts once.
        usage.observe_record(&planner, None);
        // Conflicting witness for the same step_index is not summed.
        let conflicting = json!({
            "step_index": 1,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-11-25T10:00:01Z",
            "model": "gemini-4-neon-xhigh",
            "input_tokens": 999,
            "cache_read_tokens": 400,
            "output_tokens": 50
        });
        usage.observe_record(&conflicting, None);
        // Checkpoint compaction call counts in total and enters unattributed.
        let checkpoint = json!({
            "step_index": 2,
            "source": "SYSTEM",
            "type": "CHECKPOINT",
            "status": "DONE",
            "created_at": "2026-11-25T10:01:00Z",
            "input_tokens": 20,
            "cache_read_tokens": 500,
            "output_tokens": 10
        });
        usage.observe_record(&checkpoint, None);
        // Unexpected usage-bearing step increments unrecognized_usage.
        let unknown = json!({
            "step_index": 3,
            "source": "MODEL",
            "type": "GENERIC",
            "status": "DONE",
            "input_tokens": 7
        });
        usage.observe_record(&unknown, None);

        assert_eq!(usage.counted, 2);
        assert_eq!(usage.attributed, 1);
        assert_eq!(usage.unattributed, 1);
        assert_eq!(usage.conflicting_steps, 1);
        assert_eq!(usage.unrecognized_usage, 1);
        let key = ModelKey {
            model: "gemini-4-neon".to_owned(),
            variant: Some("xhigh".to_owned()),
        };
        assert_eq!(usage.by_model.get(&key).map(|acc| acc.requests), Some(1));
    }

    #[test]
    fn model_effort_suffix_splitting_separates_recognized_levels_and_preserves_unsuffixed_ids() {
        for (raw, expected_id, expected_variant) in [
            ("gemini-4-neon-low", "gemini-4-neon", Some("low")),
            ("gemini-4-neon-medium", "gemini-4-neon", Some("medium")),
            ("claude-opus-5-5-high", "claude-opus-5-5", Some("high")),
            ("gemini-4-neon-xhigh", "gemini-4-neon", Some("xhigh")),
            ("claude-opus-5-5-max", "claude-opus-5-5", Some("max")),
            ("gemini-flash-worker-agy", "gemini-flash-worker-agy", None),
            (
                "gemini-pro-orchestrator-neon",
                "gemini-pro-orchestrator-neon",
                None,
            ),
            ("gemini-3-pro", "gemini-3-pro", None),
            ("high", "high", None),
            ("-high", "-high", None),
            ("low", "low", None),
            ("-max", "-max", None),
            ("gemini-4-neon-", "gemini-4-neon-", None),
            ("gemini-4-neon-HIGH", "gemini-4-neon-HIGH", None),
        ] {
            assert_eq!(
                split_model_effort(raw),
                Model {
                    id: expected_id.to_owned(),
                    variant: expected_variant.map(str::to_owned),
                },
                "raw={raw}"
            );
        }

        assert_eq!(
            record_model(&json!({
                "type": "PLANNER_RESPONSE",
                "model": "gemini-4-neon-xhigh"
            })),
            Some(Model {
                id: "gemini-4-neon".to_owned(),
                variant: Some("xhigh".to_owned()),
            })
        );
        assert_eq!(
            record_model(&json!({
                "type": "PLANNER_RESPONSE",
                "model": ""
            })),
            None
        );
        assert_eq!(
            record_model(&json!({
                "type": "CHECKPOINT",
                "model": "gemini-4-neon-high"
            })),
            None
        );
        assert_eq!(
            record_model_field(&json!({
                "type": "CHECKPOINT",
                "model": "gemini-4-neon-high"
            })),
            Some(Model {
                id: "gemini-4-neon".to_owned(),
                variant: Some("high".to_owned()),
            })
        );
    }

    #[test]
    fn unattributed_checkpoint_marks_model_observation_attribution_uncertain() {
        let mut usage = AntigravityUsage::default();
        usage.observe_record(
            &json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-11-25T10:00:00Z",
                "model": "gemini-4-neon-high",
                "input_tokens": 100,
                "cache_read_tokens": 0,
                "output_tokens": 20
            }),
            None,
        );
        usage.observe_record(
            &json!({
                "step_index": 2,
                "source": "SYSTEM",
                "type": "CHECKPOINT",
                "status": "DONE",
                "created_at": "2026-11-25T10:00:05Z",
                "input_tokens": 50,
                "cache_read_tokens": 100,
                "output_tokens": 10
            }),
            None,
        );

        let mut session = Session {
            id: "test-session".to_owned(),
            source: SourceDescriptor::installed(HARNESS, "/dev/null"),
            metadata: None,
            model: Some(Model {
                id: "gemini-4-neon".to_owned(),
                variant: Some("high".to_owned()),
            }),
            model_observation: Some(ModelObservationStatus {
                mixed: false,
                head_read: true,
                attribution_uncertain: false,
                distinct_observed: Some(1),
            }),
            model_selections: Vec::new(),
            launch: None,
            title: None,
            derived_title: None,
            derived_title_truncated: None,
            directory: None,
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
        usage.apply(&mut session, AccountingCoverage::Session, 0);
        assert!(session
            .model_observation
            .as_ref()
            .is_some_and(|status| status.attribution_uncertain));
    }

    #[test]
    fn store_fingerprint_tracks_wal_shm_and_transcript_without_sqlite3() {
        let dir = tempfile::tempdir().unwrap();
        let profile = "a".repeat(64);
        let acp_root = dir
            .path()
            .join("userdata/providers/antigravity")
            .join(&profile)
            .join("antigravity-acp");
        let conv = acp_root.join("conversations");
        let id = "a0000000-0000-4000-8000-000000000001";
        let logs = acp_root.join(format!("brain/{id}/.system_generated/logs"));
        std::fs::create_dir_all(&conv).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        // Deliberately non-SQLite bytes to prove fingerprinting never invokes sqlite3.
        std::fs::write(conv.join(format!("{id}.db")), b"stat-only").unwrap();
        let tx = logs.join("transcript_full.jsonl");
        std::fs::write(
            &tx,
            concat!(
                r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-01-01T10:00:00Z","content":"hello"}"#,
                "\n",
                r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-01-01T10:00:01Z","model":"gemini-4-neon-high","content":"hi"}"#,
                "\n",
            ),
        )
        .unwrap();

        let backend = AntigravityBackend::from_store(
            NativeStore::antigravity_account(dir.path(), &profile),
            DEFAULT_READ_BYTES,
        );
        let desc = backend.store_descriptor().unwrap();
        assert_eq!(desc.harness, "antigravity");
        assert_eq!(desc.kind, NativeStoreKind::AntigravityAcp);
        assert_eq!(desc.label.as_deref(), Some("t3:aaaaaaaa"));
        assert!(!desc.shares_session_ids);
        assert_eq!(backend.store().as_deref(), Some(desc.coordinate.as_str()));

        let fp1 = backend.store_fingerprint(10).unwrap();
        assert_eq!(fp1.total_candidates, 1);
        assert!(fp1.all_unique_ids);
        assert!(fp1.all_clean);
        assert_eq!(fp1.candidates.len(), 1);
        assert_eq!(fp1.candidates[0].id, id);

        // Adding a WAL file invalidates both the store fingerprint and candidate stamp.
        std::fs::write(conv.join(format!("{id}.db-wal")), b"wal-frame").unwrap();
        let fp2 = backend.store_fingerprint(10).unwrap();
        assert_ne!(fp1.fingerprint, fp2.fingerprint);
        assert_ne!(fp1.candidates[0].stamp, fp2.candidates[0].stamp);

        // Appending to transcript_full.jsonl also invalidates both.
        std::fs::write(
            &tx,
            concat!(
                r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-01-01T10:00:00Z","content":"hello"}"#,
                "\n",
                r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-01-01T10:00:01Z","model":"gemini-4-neon-xhigh","content":"hi again"}"#,
                "\n",
            ),
        )
        .unwrap();
        let fp3 = backend.store_fingerprint(10).unwrap();
        assert_ne!(fp2.fingerprint, fp3.fingerprint);
        assert_ne!(fp2.candidates[0].stamp, fp3.candidates[0].stamp);

        // history_page and metadata_page read transcript_full.jsonl and populate spans.
        let session = Session {
            id: id.to_owned(),
            source: backend.source(&tx, &conv.join(format!("{id}.db"))),
            metadata: None,
            model: None,
            model_observation: None,
            model_selections: Vec::new(),
            launch: None,
            title: None,
            derived_title: None,
            derived_title_truncated: None,
            directory: None,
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
        let meta_page = backend.metadata_page(&session, None, 4096).unwrap();
        assert!(meta_page.turns.is_empty());
        assert_eq!(meta_page.models.len(), 1);
        assert_eq!(meta_page.models[0].model.id, "gemini-4-neon");
        assert_eq!(meta_page.models[0].model.variant.as_deref(), Some("xhigh"));
        assert!(meta_page.models[0].span.end > meta_page.models[0].span.start);

        let tx_page = backend.history_page(&session, None, 4096).unwrap();
        assert_eq!(tx_page.turns.len(), 2);
        assert_eq!(tx_page.models.len(), 1);
    }

    #[test]
    fn antigravity_events_observe_commits_and_edits_and_reject_failed_commands() {
        use crate::commit_observations::CommitFound;
        use crate::edit_observations::{EditOp, EditShape};
        use crate::git_reader::line_digest;

        let dir = tempfile::tempdir().unwrap();
        let profile = "b".repeat(64);
        let acp_root = dir
            .path()
            .join("userdata/providers/antigravity")
            .join(&profile)
            .join("antigravity-acp");
        let conv = acp_root.join("conversations");
        let id = "a0000000-0000-4000-8000-000000000009";
        let logs = acp_root.join(format!("brain/{id}/.system_generated/logs"));
        std::fs::create_dir_all(&conv).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(conv.join(format!("{id}.db")), b"stat-only").unwrap();
        let tx = logs.join("transcript_full.jsonl");

        let lines = [
            json!({
                "step_index": 0,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "created_at": "2026-01-01T10:00:00Z",
                "content": "Update files and commit."
            }),
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-01-01T10:00:01Z",
                "model": "gemini-4-neon-high",
                "tool_calls": [
                    {
                        "name": "edit_file",
                        "args": {
                            "Path": "/work/repo/src/lib.rs",
                            "Target": "let old = 1;",
                            "Replacement": "let new = 2;"
                        }
                    },
                    {
                        "name": "write_file",
                        "args": {
                            "Path": "/work/repo/src/fresh.rs",
                            "Content": "pub fn created() {}\n"
                        }
                    },
                    {
                        "name": "run_command",
                        "args": {
                            "CommandLine": "git commit -m 'feat: antigravity obs'",
                            "Cwd": "/work/repo"
                        }
                    }
                ]
            }),
            json!({
                "step_index": 2,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-01-01T10:00:02Z",
                "content": "Created At: 2026-01-01T10:00:02Z\nCompleted At: 2026-01-01T10:00:02Z\nEdited /work/repo/src/lib.rs"
            }),
            json!({
                "step_index": 3,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-01-01T10:00:03Z",
                "content": "Created At: 2026-01-01T10:00:03Z\nCompleted At: 2026-01-01T10:00:03Z\nWrote /work/repo/src/fresh.rs"
            }),
            json!({
                "step_index": 4,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "exit_code": 0,
                "created_at": "2026-01-01T10:00:04Z",
                "content": "Created At: 2026-01-01T10:00:04Z\nCompleted At: 2026-01-01T10:00:04Z\nCommand exited with code 0.\n\nCommand output:\n[main 1a2b3c4] feat: antigravity obs\n"
            }),
            json!({
                "step_index": 5,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-01-01T10:00:05Z",
                "model": "gemini-4-neon-high",
                "tool_calls": [
                    {
                        "name": "run_command",
                        "args": {
                            "CommandLine": "git commit -m 'feat: failed'",
                            "Cwd": "/work/repo"
                        }
                    },
                    {
                        "name": "run_command",
                        "args": {
                            "CommandLine": "sed -i 's/a/b/' /work/repo/src/lib.rs",
                            "Cwd": "/work/repo"
                        }
                    },
                    {
                        "name": "edit_file",
                        "args": {
                            "Path": "/work/repo/src/missing.rs",
                            "Target": "old",
                            "Replacement": "new"
                        }
                    }
                ]
            }),
            json!({
                "step_index": 6,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-01-01T10:00:06Z",
                "content": "Created At: 2026-01-01T10:00:06Z\nCompleted At: 2026-01-01T10:00:06Z\nCommand exited with code 1.\n\nCommand output:\npre-commit hook rejected\n"
            }),
            json!({
                "step_index": 7,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "exit_code": 1,
                "created_at": "2026-01-01T10:00:07Z",
                "content": "Created At: 2026-01-01T10:00:07Z\nCompleted At: 2026-01-01T10:00:07Z\nCommand exited with code 1.\n\nCommand output:\nsed: can't read\n"
            }),
            json!({
                "step_index": 8,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "ERROR",
                "error": "file does not exist",
                "created_at": "2026-01-01T10:00:08Z",
                "content": "Created At: 2026-01-01T10:00:08Z\nCompleted At: 2026-01-01T10:00:08Z\nEncountered error in step execution: file does not exist"
            }),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&tx, body).unwrap();

        let backend = AntigravityBackend::from_store(
            NativeStore::antigravity_account(dir.path(), &profile),
            DEFAULT_READ_BYTES,
        );
        let session = Session {
            id: id.to_owned(),
            source: backend.source(&tx, &conv.join(format!("{id}.db"))),
            metadata: None,
            model: None,
            model_observation: None,
            model_selections: Vec::new(),
            launch: None,
            title: None,
            derived_title: None,
            derived_title_truncated: None,
            directory: None,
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

        let events = backend.events(&session, usize::MAX).unwrap();
        assert_eq!(events.pairs.complete, 6);
        assert_eq!(events.pairs.incomplete, 0);

        let commits: Vec<_> = events
            .events
            .iter()
            .filter_map(|record| record.commits.as_ref())
            .collect();
        assert_eq!(commits.len(), 1);
        assert!(!commits[0].created_unnamed);
        assert_eq!(commits[0].observations.len(), 1);
        assert_eq!(commits[0].observations[0].sha, "1a2b3c4");
        assert!(commits[0].observations[0].created);
        assert_eq!(commits[0].observations[0].branch.as_deref(), Some("main"));
        assert_eq!(
            commits[0].observations[0].subject.as_deref(),
            Some("feat: antigravity obs")
        );
        assert_eq!(commits[0].observations[0].found, CommitFound::SummaryLine);
        assert!(commits[0].observations[0].at.is_some());

        let edits: Vec<_> = events
            .events
            .iter()
            .filter_map(|record| record.edits.as_ref())
            .collect();
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0].observations.len(), 1);
        assert_eq!(edits[0].observations[0].path, "/work/repo/src/lib.rs");
        assert_eq!(edits[0].observations[0].op, EditOp::Edit);
        assert_eq!(edits[0].observations[0].source.tool, "edit_file");
        assert_eq!(edits[0].observations[0].source.shape, EditShape::OldNew);
        assert_eq!(
            edits[0].observations[0].added,
            line_digest("let new = 2;").into_iter().collect::<Vec<_>>()
        );
        assert_eq!(
            edits[0].observations[0].removed,
            line_digest("let old = 1;").into_iter().collect::<Vec<_>>()
        );
        assert!(edits[0].observations[0].at.is_some());

        assert_eq!(edits[1].observations.len(), 1);
        assert_eq!(edits[1].observations[0].path, "/work/repo/src/fresh.rs");
        assert_eq!(edits[1].observations[0].op, EditOp::Write);
        assert_eq!(edits[1].observations[0].source.tool, "write_file");
        assert_eq!(edits[1].observations[0].source.shape, EditShape::Content);
        assert_eq!(
            edits[1].observations[0].added,
            line_digest("pub fn created() {}")
                .into_iter()
                .collect::<Vec<_>>()
        );
        assert!(edits[1].observations[0].at.is_some());

        // The failed sed -i command carries its structured exit_code and is
        // not reported as an unrecognized shell edit.
        let failed_sed = events
            .events
            .iter()
            .find(|record| {
                record.event.kind == EventKind::ToolResult
                    && record.event.call_id.as_deref() == Some("step-7")
            })
            .unwrap();
        assert_eq!(failed_sed.event.exit, Some(1));
        assert!(failed_sed.edits.is_none());
    }

    #[test]
    fn antigravity_aborted_planner_does_not_collide_and_structured_exit_precedes_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let profile = "c".repeat(64);
        let acp_root = dir
            .path()
            .join("userdata/providers/antigravity")
            .join(&profile)
            .join("antigravity-acp");
        let conv = acp_root.join("conversations");
        let id = "a0000000-0000-4000-8000-00000000000a";
        let logs = acp_root.join(format!("brain/{id}/.system_generated/logs"));
        std::fs::create_dir_all(&conv).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(conv.join(format!("{id}.db")), b"stat-only").unwrap();
        let tx = logs.join("transcript_full.jsonl");

        let lines = [
            // Aborted PLANNER_RESPONSE at step 1 with 2 tool_calls must not
            // synthesize step-2 / step-3 and collide with the next turn's step-3.
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "ERROR",
                "error": "quota interrupted",
                "created_at": "2026-01-01T10:00:01Z",
                "model": "gemini-4-neon-high",
                "tool_calls": [
                    {
                        "name": "write_file",
                        "args": {"Path": "/work/repo/src/aborted_a.rs", "Content": "fn a() {}\n"}
                    },
                    {
                        "name": "write_file",
                        "args": {"Path": "/work/repo/src/aborted_b.rs", "Content": "fn b() {}\n"}
                    }
                ]
            }),
            // Next valid PLANNER_RESPONSE at step 2 with 1 tool_call whose
            // result lands at step 3 (structured exit_code 0 beats stdout "Exit code: 1").
            json!({
                "step_index": 2,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-01-01T10:00:02Z",
                "model": "gemini-4-neon-high",
                "tool_calls": [
                    {
                        "name": "run_command",
                        "args": {"CommandLine": "git commit -m 'feat: structured ok'"}
                    }
                ]
            }),
            json!({
                "step_index": 3,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "exit_code": 0,
                "created_at": "2026-01-01T10:00:03Z",
                "content": "Exit code: 1\n[main 3c4d5e6] feat: structured ok\n"
            }),
            // Structured exit_code 1 beats stdout "Exit code: 0".
            json!({
                "step_index": 4,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-01-01T10:00:04Z",
                "model": "gemini-4-neon-high",
                "tool_calls": [
                    {
                        "id": "native-call-4",
                        "name": "run_command",
                        "args": {"CommandLine": "git commit -m 'feat: structured fail'"}
                    }
                ]
            }),
            json!({
                "step_index": 5,
                "source": "MODEL",
                "type": "GENERIC",
                "call_id": "native-call-4",
                "status": "DONE",
                "exit_code": 1,
                "created_at": "2026-01-01T10:00:05Z",
                "content": "Exit code: 0\npre-commit hook failed\n"
            }),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&tx, body).unwrap();

        let backend = AntigravityBackend::from_store(
            NativeStore::antigravity_account(dir.path(), &profile),
            DEFAULT_READ_BYTES,
        );
        let session = Session {
            id: id.to_owned(),
            source: backend.source(&tx, &conv.join(format!("{id}.db"))),
            metadata: None,
            model: None,
            model_observation: None,
            model_selections: Vec::new(),
            launch: None,
            title: None,
            derived_title: None,
            derived_title_truncated: None,
            directory: None,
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

        let events = backend.events(&session, usize::MAX).unwrap();
        // The two aborted calls stay unpaired with call_id: None.
        let aborted_calls: Vec<_> = events
            .events
            .iter()
            .filter(|r| {
                r.event.kind == EventKind::ToolCall && r.event.name.as_deref() == Some("write_file")
            })
            .collect();
        assert_eq!(aborted_calls.len(), 2);
        assert!(aborted_calls.iter().all(|r| r.event.call_id.is_none()));
        assert!(events.events.iter().all(|r| r.edits.is_none()));

        // Step 2 -> step 3 paired cleanly and observed the commit despite stdout "Exit code: 1".
        let ok_result = events
            .events
            .iter()
            .find(|r| {
                r.event.kind == EventKind::ToolResult
                    && r.event.call_id.as_deref() == Some("step-3")
            })
            .unwrap();
        assert_eq!(ok_result.event.exit, Some(0));
        let commits = ok_result.commits.as_ref().unwrap();
        assert_eq!(commits.observations.len(), 1);
        assert_eq!(commits.observations[0].sha, "3c4d5e6");

        // Explicit native call_id paired and structured exit_code 1 rejected stdout "Exit code: 0".
        let fail_result = events
            .events
            .iter()
            .find(|r| {
                r.event.kind == EventKind::ToolResult
                    && r.event.call_id.as_deref() == Some("native-call-4")
            })
            .unwrap();
        assert_eq!(fail_result.event.exit, Some(1));
        assert!(fail_result.commits.is_none());
    }
}
