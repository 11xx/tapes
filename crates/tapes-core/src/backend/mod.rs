use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use crate::event::{self, EventTranscript};
use crate::lineage::Lineage;
use crate::model::{
    Accounting, AccountingBasis, AccountingCoverage, Cost, Session, Tokens, Transcript, Turn,
};
use crate::overlap::DeclaredOrigin;
use crate::scope::Scope;
use crate::usage::MeasurementCoverage;
use agent_tapes_discovery::{
    CandidatePage as NativeCandidatePage, Discovery, Harness as NativeHarness, IdentityRecord,
    IdentitySource, NativeStore,
};

pub mod antigravity;
pub mod claude;
pub mod codex;
mod listing;
pub mod opencode;
pub mod pi;
mod streaming;
mod transcript;

pub use listing::SearchCoverage;
pub use streaming::{
    skipped_records_note, SourceChanged, StreamCoordinates, StreamOptions, StreamedChild,
    StreamedTranscript, FULL_RECORD_BYTES, MAX_TIMELINE_TURNS, TIMELINE_TURNS_WITHHELD,
};

pub(crate) use listing::{
    default_native_store, enrich_native_session, filter_listing_search,
    filter_listing_search_parallel, head_directory, list_discovered_files,
    list_discovered_files_with_search, search_turns, session_file_path, ParsedFile, ParsedTurns,
};
pub(crate) use streaming::{
    file_first_prompt_markers, first_prompt, first_prompt_in_file, head_jsonl, head_jsonl_from,
    marker_of, open_regular_file, read_recording, read_recording_at, replay_pin, stream_jsonl,
    stream_jsonl_matching, stream_jsonl_with_gaps, streamed_trailing_record, timed,
    validate_native_identity, validate_recording_identity, with_unreadable_records, ActivityRange,
    FoldedSession, Jsonl, NativeIdentity, ReadPin, Recording, StreamedJsonl, TurnStamps,
    UnmappedTally,
};
pub(crate) use transcript::{
    attach_record_ref, attach_record_refs, read_bounds, terminal_from_values, time_range,
    timestamp, trailing_record, transcript, transcript_from_recording, unreadable_between,
};

/// How much of a recording's end a transcript read takes unless the caller
/// sets another bound.
pub const DEFAULT_READ_BYTES: u64 = 4 * 1024 * 1024;
/// The narrowest read bound a caller may set: the opening probe's own size.
pub const MIN_READ_BYTES: u64 = HEAD_PROBE_BYTES;
/// The widest read bound a caller may set. The window is held in memory
/// whole, so it stays finite.
pub const MAX_READ_BYTES: u64 = 1024 * 1024 * 1024;

/// Enough of a file's opening to carry any harness's session header, and
/// small enough that probing a whole store stays cheap.
const HEAD_PROBE_BYTES: u64 = 64 * 1024;
/// How far the head probe will grow when the first line alone is longer than
/// the probe, as a Claude record carrying a large pasted prompt can be. A
/// first line longer than this leaves the opening empty.
const HEAD_PROBE_MAX_BYTES: u64 = 1024 * 1024;

/// How much older than a listing's `since` a recording file's modification
/// time may be before the listing skips the file unparsed. A harness appends
/// to a recording and stamps each record with the clock that stamps the file,
/// so a file last written before `since` holds no record at or after it. The
/// slack absorbs clock skew between a writer and the filesystem and the
/// coarse timestamps of some filesystems; a day exceeds both by orders of
/// magnitude while keeping the skip effective for any interval of days.
pub(crate) const MODIFIED_SLACK: chrono::Duration = chrono::Duration::days(1);

/// Accumulates only counters the source actually wrote. A zero is retained as
/// a present value, while a missing field remains absent in the result. Each
/// `add` is one counted event: it records, per counter, whether the event
/// wrote it, so a sum says how many of its events it covers.
#[derive(Clone, Default)]
pub(crate) struct TokenTotals {
    input: Option<u64>,
    output: Option<u64>,
    reasoning: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    coverage: BTreeMap<String, MeasurementCoverage>,
}

impl TokenTotals {
    pub(crate) fn add(
        &mut self,
        input: Option<u64>,
        output: Option<u64>,
        reasoning: Option<u64>,
        cache_read: Option<u64>,
        cache_write: Option<u64>,
    ) {
        add_counter(&mut self.input, input);
        add_counter(&mut self.output, output);
        add_counter(&mut self.reasoning, reasoning);
        add_counter(&mut self.cache_read, cache_read);
        add_counter(&mut self.cache_write, cache_write);
        for (counter, value) in [
            ("input", input),
            ("output", output),
            ("reasoning", reasoning),
            ("cache_read", cache_read),
            ("cache_write", cache_write),
        ] {
            let coverage = self.coverage.entry(counter.to_owned()).or_default();
            if value.is_some() {
                coverage.measured += 1;
            } else {
                coverage.missing += 1;
            }
        }
    }

    /// The sums and the coverage of the events behind them. Events that wrote
    /// no counter still count, each missing every counter, so a figure with
    /// no sum says how many events it measured nothing for.
    pub(crate) fn finish_covered(self) -> (Option<Tokens>, BTreeMap<String, MeasurementCoverage>) {
        let coverage = self.coverage.clone();
        (self.finish(), coverage)
    }

    pub(crate) fn finish(self) -> Option<Tokens> {
        let has_counter = self.input.is_some()
            || self.output.is_some()
            || self.reasoning.is_some()
            || self.cache_read.is_some()
            || self.cache_write.is_some();
        has_counter.then_some(Tokens {
            input: self.input,
            output: self.output,
            reasoning: self.reasoning,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
        })
    }
}

/// The coverage of a harness-written total: the total is the one event its
/// counters sum, and each counter it did not write is missing from it.
pub(crate) fn recorded_total_coverage(
    tokens: Option<&Tokens>,
) -> BTreeMap<String, MeasurementCoverage> {
    let mut totals = TokenTotals::default();
    if let Some(tokens) = tokens {
        totals.add(
            tokens.input,
            tokens.output,
            tokens.reasoning,
            tokens.cache_read,
            tokens.cache_write,
        );
    }
    totals.finish_covered().1
}

fn add_counter(total: &mut Option<u64>, value: Option<u64>) {
    if let Some(value) = value {
        *total = Some((*total).unwrap_or_default().saturating_add(value));
    }
}

/// Launch evidence from a read that stopped short of the whole recording:
/// interactive evidence stands, but headless evidence does not, because an
/// interactive record may sit in the part the read never reached.
pub(crate) fn bounded_launch(
    launch: Option<crate::model::Launch>,
    truncated: bool,
) -> Option<crate::model::Launch> {
    match launch {
        Some(crate::model::Launch::Headless) if truncated => None,
        launch => launch,
    }
}

/// The billing a bounded read's records establish, unestablished where the
/// read left part of its recording unread.
pub(crate) fn bounded_billing(
    billing: Option<crate::pricing::Billing>,
    truncated: bool,
) -> Option<crate::pricing::Billing> {
    if truncated {
        Some(crate::pricing::Billing::of_read_window(billing))
    } else {
        billing
    }
}

/// Fold one record's launch evidence into a session's: any interactive
/// evidence makes the session interactive, and headless evidence counts only
/// while nothing else is known.
pub(crate) fn merge_launch(
    current: Option<crate::model::Launch>,
    observed: Option<crate::model::Launch>,
) -> Option<crate::model::Launch> {
    use crate::model::Launch;
    match observed {
        Some(Launch::Interactive) => Some(Launch::Interactive),
        Some(Launch::Headless) if current.is_none() => Some(Launch::Headless),
        _ => current,
    }
}

/// The accounting of a figure that holds an amount or, by `counted`, its
/// per-counter coverage, counted an event. A figure that counted no event
/// and holds no amount has no accounting to state.
pub(crate) fn accounting_for(
    tokens: Option<&Tokens>,
    cost: Option<&Cost>,
    counted: &BTreeMap<String, MeasurementCoverage>,
    basis: AccountingBasis,
    coverage: AccountingCoverage,
) -> Option<Accounting> {
    let established =
        tokens.is_some() || cost.is_some() || MeasurementCoverage::counted_any(counted);
    established.then_some(Accounting {
        basis,
        coverage,
        selection: None,
    })
}

/// What a listing asks for.
///
/// The scope and metadata filters travel with the query rather than filtering
/// the result in a caller, because a limit applied before any of them answers
/// a different question: "the newest sessions, of which these happen to
/// match" instead of "the newest matching sessions".
pub struct Query<'a> {
    pub scope: Option<&'a Scope>,
    /// Sessions to return, per harness.
    pub limit: usize,
    /// Candidates a backend may inspect before it gives up. Bounds the search
    /// for a project whose sessions are all old, or absent.
    pub ceiling: usize,
    /// Lowercase substring of the full model identity, when filtering.
    pub model: Option<String>,
    /// How the harness records the session was launched, when filtering.
    pub launch: Option<crate::model::Launch>,
    /// Lowercase substring of a session's directory path, when filtering.
    pub directory: Option<String>,
    /// Lower bound for the session's newest recorded activity, inclusive.
    pub since: Option<DateTime<Utc>>,
    /// Upper bound for the session's newest recorded activity, exclusive.
    pub until: Option<DateTime<Utc>>,
    /// The order the caller presents. A backend holding its whole candidate
    /// set applies it before `limit` and continuation.
    pub sort: crate::ListSort,
    /// The start of the native identity a session must have, when resolving
    /// an id. A file backend applies it to the identities a walk reads from
    /// filenames and headers, so a candidate it rules out is never parsed.
    pub id_prefix: Option<String>,
    /// The native identities a session must be one of, when restricted to a
    /// known set. Applied like `id_prefix`, before a candidate is parsed and
    /// before `limit`.
    pub native_ids: Option<&'a HashSet<String>>,
}

/// Metadata predicates applied before a listing's result limit.
#[derive(Clone, Copy, Debug, Default)]
pub struct QueryFilters<'a> {
    pub model: Option<&'a str>,
    pub launch: Option<crate::model::Launch>,
    pub directory: Option<&'a str>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub native_ids: Option<&'a HashSet<String>>,
}

impl<'a> Query<'a> {
    pub fn unscoped(limit: usize) -> Self {
        Self {
            scope: None,
            limit,
            ceiling: usize::MAX,
            model: None,
            launch: None,
            directory: None,
            since: None,
            until: None,
            sort: crate::ListSort::Newest,
            id_prefix: None,
            native_ids: None,
        }
    }

    pub fn unscoped_with_filters(limit: usize, filters: QueryFilters<'a>) -> Self {
        Self {
            model: filters.model.map(str::to_lowercase),
            launch: filters.launch,
            directory: filters.directory.map(str::to_lowercase),
            since: filters.since,
            until: filters.until,
            native_ids: filters.native_ids,
            ..Self::unscoped(limit)
        }
    }

    pub(crate) fn scoped_with_filters(
        scope: Option<&'a Scope>,
        limit: usize,
        ceiling: usize,
        filters: QueryFilters<'a>,
    ) -> Self {
        Self {
            scope,
            limit,
            ceiling,
            model: filters.model.map(str::to_lowercase),
            launch: filters.launch,
            directory: filters.directory.map(str::to_lowercase),
            since: filters.since,
            until: filters.until,
            sort: crate::ListSort::Newest,
            id_prefix: None,
            native_ids: filters.native_ids,
        }
    }

    pub(crate) fn has_filters(&self) -> bool {
        self.id_prefix.is_some()
            || self.native_ids.is_some()
            || self.model.is_some()
            || self.launch.is_some()
            || self.directory.is_some()
            || self.since.is_some()
            || self.until.is_some()
    }

    /// Whether a recording file is too old to hold activity at or after
    /// `since`, judged from its modification time alone. A file whose time
    /// cannot be read is never ruled out.
    pub(crate) fn predates_since(&self, path: &Path) -> bool {
        let Some(since) = self.since else {
            return false;
        };
        fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| DateTime::<Utc>::from(modified) < since - MODIFIED_SLACK)
    }

    /// Whether a native identity survives `id_prefix` and `native_ids`.
    fn admits_id(&self, id: &str) -> bool {
        self.id_prefix
            .as_deref()
            .is_none_or(|prefix| id.starts_with(prefix))
            && self.native_ids.is_none_or(|ids| ids.contains(id))
    }

    pub(crate) fn matches(&self, session: &Session) -> bool {
        let id_matches = self.admits_id(&session.id);
        let model_matches = self.model.as_ref().is_none_or(|needle| {
            session
                .model
                .as_ref()
                .is_some_and(|model| model.identity().to_lowercase().contains(needle))
        });
        let directory_matches = self.directory.as_ref().is_none_or(|needle| {
            session.directory.as_deref().is_some_and(|directory| {
                directory.to_string_lossy().to_lowercase().contains(needle)
            })
        });
        let launch_matches = self
            .launch
            .is_none_or(|launch| session.launch == Some(launch));
        let since_matches = self.since.is_none_or(|since| {
            session
                .last_activity_at
                .is_some_and(|activity| activity >= since)
        });
        let until_matches = self.until.is_none_or(|until| {
            session
                .last_activity_at
                .is_some_and(|activity| activity < until)
        });
        id_matches
            && model_matches
            && launch_matches
            && directory_matches
            && since_matches
            && until_matches
    }
}

/// What a listing found, and how hard it looked. `scanned` is candidates
/// inspected, not sessions returned: a caller reading an empty scoped listing
/// needs to know whether the store was exhausted or the search stopped.
#[derive(Debug, Default)]
pub struct Listing {
    pub sessions: Vec<Session>,
    /// Artifact-native evidence discovered alongside supplied sessions. Most
    /// installed backends never populate this collection.
    pub artifacts: Vec<crate::content::ArtifactReference>,
    /// Diagnostics for individual candidates that could not be normalized.
    /// These use the same vocabulary as the public listing's `unavailable`
    /// field, while a command or store failure still names the whole harness.
    pub unavailable: Vec<String>,
    /// The session ids `unavailable` describes, for the diagnostics that name
    /// one. A harness whose stores answer the same ids keeps a later store's
    /// projection from standing in for a session an earlier store holds and
    /// could not read.
    pub unavailable_ids: Vec<String>,
    /// Candidates whose bounded content search could not be answered, plus
    /// diagnostics from a search stage that had to fall back.
    pub unsearched: Vec<String>,
    pub partial_search: Vec<String>,
    pub scanned: usize,
    pub scan_truncated: bool,
}

impl Listing {
    pub fn from_sessions(sessions: Vec<Session>) -> Self {
        Self {
            scanned: sessions.len(),
            sessions,
            artifacts: Vec::new(),
            unavailable: Vec::new(),
            unavailable_ids: Vec::new(),
            unsearched: Vec::new(),
            partial_search: Vec::new(),
            scan_truncated: false,
        }
    }
}

/// Structural identity of one installed or explicit backend store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreDescriptor {
    pub harness: &'static str,
    pub kind: agent_tapes_discovery::NativeStoreKind,
    pub coordinate: String,
    pub label: Option<String>,
    pub root: Option<PathBuf>,
    pub roots: Vec<PathBuf>,
    pub shares_session_ids: bool,
}

/// Stat-only identity and freshness stamp for one candidate recording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateStamp {
    pub id: String,
    pub stamp: String,
}

/// Stat-only fingerprint of a backend store for caller-side caching.
/// Computed strictly from filesystem metadata without spawning subprocesses
/// or reading recording bodies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreFingerprint {
    pub fingerprint: String,
    pub total_candidates: usize,
    pub all_unique_ids: bool,
    pub all_clean: bool,
    pub candidates: Vec<CandidateStamp>,
}

pub(crate) fn store_descriptor_from_native(
    backend: &dyn Backend,
    store: &NativeStore,
) -> StoreDescriptor {
    let root = store.root().map(Path::to_path_buf);
    let mut roots = Vec::new();
    if let Some(path) = &root {
        roots.push(path.clone());
    }
    match store {
        NativeStore::ClaudeFile { path }
        | NativeStore::CodexFile { path }
        | NativeStore::PiFile { path }
        | NativeStore::PiWithFile { path, .. } => {
            roots.push(path.clone());
        }
        NativeStore::OpenCode(open) => {
            if let Some(dir) = open.data_directory() {
                roots.push(dir);
            }
        }
        _ => {}
    }
    StoreDescriptor {
        harness: backend.harness(),
        kind: store.kind(),
        coordinate: store.coordinate(),
        label: store.store_label().map(str::to_owned),
        root,
        roots,
        shares_session_ids: backend.shares_session_ids(),
    }
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

fn hash_meta(hasher: &mut Sha256, tag: &str, path: &Path, meta: &fs::Metadata) {
    hasher.update(tag.as_bytes());
    hasher.update(b"\0");
    hasher.update(path.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    let kind = if meta.is_file() {
        1u8
    } else if meta.is_dir() {
        2u8
    } else if meta.file_type().is_symlink() {
        3u8
    } else {
        4u8
    };
    hasher.update([kind]);
    hasher.update(meta.dev().to_le_bytes());
    hasher.update(meta.ino().to_le_bytes());
    hasher.update(meta.len().to_le_bytes());
    hasher.update(meta.mtime().to_le_bytes());
    hasher.update(meta.mtime_nsec().to_le_bytes());
    hasher.update(meta.ctime().to_le_bytes());
    hasher.update(meta.ctime_nsec().to_le_bytes());
    hasher.update(b"\0");
}

pub(crate) fn hash_symlink_meta(hasher: &mut Sha256, tag: &str, path: &Path) {
    match fs::symlink_metadata(path) {
        Ok(meta) => hash_meta(hasher, tag, path, &meta),
        Err(error) => {
            hasher.update(tag.as_bytes());
            hasher.update(b"\0");
            hasher.update(path.to_string_lossy().as_bytes());
            hasher.update(b"\0");
            if error.kind() == std::io::ErrorKind::NotFound {
                hasher.update([0u8]);
            } else {
                hasher.update([255u8]);
            }
            hasher.update(b"\0");
        }
    }
}

const MAX_FINGERPRINT_TREE_ENTRIES: usize = 20_000;

pub(crate) fn stat_tree_fingerprint(
    store: &NativeStore,
    ceiling: usize,
    read_bytes: u64,
) -> Option<StoreFingerprint> {
    let mut hasher = Sha256::new();
    hasher.update(b"tapes-store-fp/1\0");
    hasher.update(store.coordinate().as_bytes());
    hasher.update(b"\0");
    hasher.update((ceiling as u64).to_le_bytes());
    hasher.update(read_bytes.to_le_bytes());

    let mut total_candidates = 0usize;
    let mut visited_entries = 0usize;
    let mut visited_dirs = HashSet::<(u64, u64)>::new();

    if let Some(root) = store.root() {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            hash_symlink_meta(&mut hasher, "dir", &dir);
            let meta = match fs::metadata(&dir) {
                Ok(meta) if meta.is_dir() => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                _ => return None,
            };
            if !visited_dirs.insert((meta.dev(), meta.ino())) {
                continue;
            }
            let read_dir = fs::read_dir(&dir).ok()?;
            let mut children = Vec::new();
            for entry in read_dir {
                visited_entries += 1;
                if visited_entries > MAX_FINGERPRINT_TREE_ENTRIES {
                    return None;
                }
                let entry = entry.ok()?;
                let name = entry.file_name().to_string_lossy().into_owned();
                children.push((name, entry.path()));
            }
            children.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, path) in children {
                let Ok(child_meta) = fs::metadata(&path) else {
                    hash_symlink_meta(&mut hasher, &name, &path);
                    continue;
                };
                if child_meta.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "jsonl") {
                    total_candidates += 1;
                    hash_meta(&mut hasher, &name, &path, &child_meta);
                }
            }
        }
    }

    match store {
        NativeStore::ClaudeFile { path }
        | NativeStore::CodexFile { path }
        | NativeStore::PiFile { path }
        | NativeStore::PiWithFile { path, .. } => {
            total_candidates += 1;
            hash_symlink_meta(&mut hasher, "explicit_file", path);
        }
        _ => {}
    }

    Some(StoreFingerprint {
        fingerprint: hex_lower(&hasher.finalize()),
        total_candidates,
        all_unique_ids: true,
        all_clean: true,
        candidates: Vec::new(),
    })
}

pub trait Backend: Send + Sync {
    fn child_transcript(&self, _parent: &Session, _reference: &str) -> Result<Transcript> {
        anyhow::bail!(
            "{} does not support child-qualified transcript reads",
            self.harness()
        )
    }

    fn history_page(
        &self,
        _session: &Session,
        _cursor: Option<&str>,
        _bytes: usize,
    ) -> Result<crate::history::Page> {
        anyhow::bail!("{} does not support file history pages", self.harness())
    }
    /// Read model observations without decoding transcript turns when the backend supports it.
    fn metadata_page(
        &self,
        session: &Session,
        cursor: Option<&str>,
        bytes: usize,
    ) -> Result<crate::history::Page> {
        self.history_page(session, cursor, bytes)
    }

    fn harness(&self) -> &'static str;
    /// The accounting bases this backend's reader can attach to a figure: a
    /// session's counters, a set-aside recorded total, or a consumption. A
    /// consumer uses it to say which basis totals a run it could not measure
    /// may belong to. A backend whose sessions carry no accounting declares
    /// none.
    fn accounting_bases(&self) -> &'static [AccountingBasis] {
        &[]
    }
    /// Report whether listing is likely to work for this backend.
    ///
    /// This is an advisory listing hint, not a precondition for other
    /// methods. Exact-id resolution deliberately skips it, and callers may
    /// still invoke `locate` or `transcript` when it returns `false` so those
    /// methods can report their own absence or failure.
    fn available(&self) -> bool;
    fn list(&self, query: &Query) -> Result<Listing>;
    /// Enumerate title evidence with bounded candidate discovery and explicit gaps.
    fn list_titles(&self, query: &Query) -> Result<Listing> {
        self.list(query)
    }
    /// List sessions after a bounded content search. File-backed backends can
    /// override this to search while their existing candidate parse is open;
    /// the default reuses the backend's bounded transcript path.
    fn list_with_search(&self, query: &Query, needle: &str, tail: usize) -> Result<Listing> {
        Ok(filter_listing_search(self, self.list(query)?, needle, tail))
    }
    /// Locate one session by its exact id without enumerating the store.
    /// `Ok(None)` means this backend does not hold it. Resolution calls this
    /// before it calls `list`, so an exact id never pays for a listing.
    /// A file-backed backend answers a hit from its catalog's walk and walks
    /// again once on a miss, so a named id is never reported absent from a
    /// walk taken before the call.
    fn locate(&self, id: &str) -> Result<Option<Session>>;
    /// Locate a session another session names, as a join over this backend's
    /// read context: a file-backed backend answers from its catalog's walk
    /// and never walks again for a missing relative.
    fn locate_relative(&self, id: &str) -> Result<Option<Session>> {
        self.locate(id)
    }
    /// Locate one supplied-source occurrence without treating its native id
    /// as globally unique. Installed stores have no occurrence coordinate.
    fn locate_occurrence(&self, _occurrence: &str) -> Result<Option<Session>> {
        Ok(None)
    }
    /// Whether an exact lookup failure must remain terminal instead of
    /// falling through to prefix enumeration. Supplied sources use this to
    /// preserve occurrence ambiguity and identity-coverage failures.
    fn terminal_exact_failure(&self) -> bool {
        false
    }
    /// Read a transcript for a session already resolved by this backend.
    /// Implementations must use the supplied normalized session rather than
    /// locating it again; the transcript read may still need to open the
    /// underlying record to collect turns.
    fn transcript(&self, session: &Session, tail: usize) -> Result<Transcript>;
    /// Read a transcript for in-process slicing, filtering, or payload-free
    /// projection before the caller checks the serialized `--output-bytes`
    /// budget. Native backends have no output-bytes check and delegate to
    /// [`transcript`](Self::transcript).
    fn transcript_unbudgeted(&self, session: &Session, tail: usize) -> Result<Transcript> {
        self.transcript(session, tail)
    }
    /// Whether the backend has a whole-recording search reader.
    fn supports_full_search(&self) -> bool {
        false
    }

    /// Read the whole recording in order, handing each normalized turn to
    /// `turn` as it is produced, so memory follows one record, or one batch of
    /// a large recording, rather than the file. The default refuses: a backend
    /// without a streamed reader must not answer with a bounded one.
    ///
    /// `replay` is an earlier read of the same session. Given one, the read
    /// covers exactly the source that read observed and hands over the same
    /// turns with the same record references, so a consumer can stream a
    /// recording twice and join the passes; a source that can no longer be
    /// read that way refuses.
    fn stream_transcript(
        &self,
        session: &Session,
        replay: Option<&StreamedTranscript>,
        turn: &mut dyn FnMut(Turn) -> Result<()>,
    ) -> Result<StreamedTranscript> {
        self.stream_transcript_with(session, replay, StreamOptions::default(), turn)
    }

    /// As [`Backend::stream_transcript`], keeping what `options` asks for
    /// beside the turns: with `timeline`, the read's request timeline and
    /// its turns' stamps, within [`crate::span::MAX_TIMELINE_REQUESTS`]
    /// requests and [`MAX_TIMELINE_TURNS`] stamps.
    fn stream_transcript_with(
        &self,
        session: &Session,
        replay: Option<&StreamedTranscript>,
        options: StreamOptions,
        turn: &mut dyn FnMut(Turn) -> Result<()>,
    ) -> Result<StreamedTranscript> {
        let _ = (session, replay, options, turn);
        anyhow::bail!(
            "{} sessions cannot be read whole; their reader keeps a bounded tail",
            self.harness()
        )
    }
    /// Whether another installed store of this harness answers the same
    /// session ids with its own projection of them, so listing and resolution
    /// must pick one store's answer per id.
    fn shares_session_ids(&self) -> bool {
        false
    }
    /// The store this backend reads, where its harness has more than one, as
    /// a diagnostic names it.
    fn store(&self) -> Option<String> {
        None
    }
    /// A human-readable distinction between stores of the same harness.
    fn store_label(&self) -> Option<&str> {
        None
    }
    /// Structural description of the store backing this backend, when known.
    fn store_descriptor(&self) -> Option<StoreDescriptor> {
        None
    }
    /// Stat-only fingerprint of this backend's store for cache validation,
    /// bounded by `ceiling` candidates. Implementations never spawn
    /// subprocesses or read recording payloads.
    fn store_fingerprint(&self, _ceiling: usize) -> Option<StoreFingerprint> {
        None
    }
    /// Which turn kinds this harness's records can evidence, and the kind its
    /// reader gives a user turn that carries no evidence of its own.
    fn kinds(&self) -> crate::model::KindDeclaration;
    /// Whether this session can be streamed twice with the second read
    /// handing over the first read's turns. A consumer that joins two passes
    /// asks before the first, so a source that cannot be replayed refuses
    /// without being read. The default can be.
    fn replayable(&self, session: &Session) -> Result<()> {
        let _ = session;
        Ok(())
    }
    /// The session as every record of the recording `read` covered states it:
    /// counters, accounting, recorded usage detail, model, and activity range
    /// folded from the whole recording rather than its bounded tail. The read
    /// is replayed as `stream_transcript` replays it, so the session and the
    /// turns of `read` describe the same records. A backend that folded the
    /// session from those records while streaming `read` answers from them,
    /// without another pass, for the session `read` was asked about. The
    /// default refuses, as `stream_transcript` does.
    fn stream_session(&self, session: &Session, read: &StreamedTranscript) -> Result<Session> {
        let _ = (session, read);
        anyhow::bail!(
            "{} sessions cannot be read whole; their reader keeps a bounded tail",
            self.harness()
        )
    }
    /// The figures of `spans` inside the recording `read` covered, in one
    /// pass replayed as `stream_session` replays it: one session figure per
    /// span, the remainder no span holds, and the whole session in the
    /// spans' accounting basis. The default refuses.
    fn stream_spans(
        &self,
        session: &Session,
        read: &StreamedTranscript,
        spans: &[crate::span::SpanBounds],
    ) -> Result<crate::span::SpanSessions> {
        let _ = (session, read, spans);
        anyhow::bail!(
            "{} sessions cannot be divided into spans; their reader places no requests",
            self.harness()
        )
    }
    /// Read one backend's accounting observations against the same bounded or
    /// pinned source evidence a caller already used. Ordinary usage never
    /// calls this hook, so a backend does not retain a per-observation
    /// collection unless the caller explicitly asks for one.
    fn usage_observations(
        &self,
        session: &Session,
        read: Option<&crate::model::ReadEvidence>,
        options: crate::usage::UsageObservationOptions,
    ) -> Result<crate::usage::UsageObservationResult> {
        let _ = (session, read, options);
        anyhow::bail!(
            "{} sessions do not support usage observations",
            self.harness()
        )
    }
    /// Reconcile the session's recorded usage total with the requests its
    /// recording family identifies, reading every family recording whole.
    /// Only a harness that records both a cumulative total and identified
    /// requests can answer; the default refuses.
    fn usage_reconciliation(&self, session: &Session) -> Result<crate::reconcile::Reconciliation> {
        let _ = session;
        anyhow::bail!(
            "{} sessions do not support usage reconciliation",
            self.harness()
        )
    }
    /// The session's requests in time, as disjoint tokens, and the allowance
    /// observations its recording holds, read whole; `None` for a harness
    /// that records no used percent.
    fn allowance_timeline(&self, session: &Session) -> Result<Option<crate::allowance::Timeline>> {
        let _ = session;
        Ok(None)
    }
    /// Recordings of the session's own children that hold consumption no
    /// listing returns as a session, each as a session of its own whose id
    /// names the parent, with the children that could not be read. A harness
    /// that lists every child as a session has none.
    fn window_children(&self, session: &Session) -> (Vec<Session>, Vec<String>) {
        let _ = session;
        (Vec::new(), Vec::new())
    }
    /// Sessions whose window children may have spent at or after `since`
    /// though the session's own records may end before it, so a window read
    /// reaches children a listing by the session's own activity leaves out,
    /// with the candidates that could not be read. A candidate is not proof
    /// of activity: the window read places the children's requests itself.
    fn window_parents(&self, since: DateTime<Utc>) -> (Vec<Session>, Vec<String>) {
        let _ = since;
        (Vec::new(), Vec::new())
    }
    /// As [`Backend::usage_reconciliation`], for a session `read` streamed
    /// whole: the session's own recording is replayed against the prefix that
    /// read validated rather than validated again. The default reads afresh.
    fn usage_reconciliation_after(
        &self,
        session: &Session,
        read: &StreamedTranscript,
    ) -> Result<crate::reconcile::Reconciliation> {
        let _ = read;
        self.usage_reconciliation(session)
    }
    /// Read bounded consumption identities against the caller's own source
    /// evidence, over every retained branch. Unsupported backends refuse only
    /// this opt-in surface.
    fn consumption_event_keys(
        &self,
        session: &Session,
        read: Option<&crate::model::ReadEvidence>,
        options: crate::usage::ConsumptionKeyOptions,
    ) -> Result<crate::usage::ConsumptionEventKeys> {
        self.selected_consumption_event_keys(
            session,
            read,
            options,
            crate::model::AccountingSelection::RetainedBranches,
        )
    }
    /// Consumption identities confined to `selection`'s branches, so a union
    /// of them lies in the same accounting domain as the figures it joins.
    fn selected_consumption_event_keys(
        &self,
        session: &Session,
        read: Option<&crate::model::ReadEvidence>,
        options: crate::usage::ConsumptionKeyOptions,
        selection: crate::model::AccountingSelection,
    ) -> Result<crate::usage::ConsumptionEventKeys> {
        let _ = (session, read, options, selection);
        anyhow::bail!(
            "{} sessions do not support consumption event keys",
            self.harness()
        )
    }
    /// The sessions each of `sessions` is declared a fork of or child of, in
    /// the same order, each marked copied where the session holds a copy of
    /// its history, for a harness whose store records that outside the
    /// recording a listing reads. The default declares none; a failed read
    /// leaves the answer to the listing's own evidence.
    fn declared_origins(&self, sessions: &[&Session]) -> Result<Vec<Vec<DeclaredOrigin>>> {
        Ok(vec![Vec::new(); sessions.len()])
    }
    /// The `tapes-parent` marker each session's first prompt opens with, or
    /// the failure of its read: `None` where nothing was asked. A listing
    /// reads no marker; an answer that uses a session's parent asks for it
    /// here, once per backend. The default asks nothing.
    fn first_prompt_markers(
        &self,
        sessions: &[&Session],
    ) -> Vec<Option<Result<crate::launch_parent::LaunchMarker>>> {
        sessions.iter().map(|_| None).collect()
    }
    /// Every relationship the whole recording names, read record by record so
    /// memory follows the references kept rather than the file. The default
    /// refuses: a bounded lineage read is not an answer to a whole one.
    fn stream_lineage(&self, session: &Session) -> Result<Lineage> {
        let _ = session;
        anyhow::bail!(
            "{} sessions cannot be read whole; their reader keeps a bounded tail",
            self.harness()
        )
    }
    /// Read a parent-qualified child's whole recording in order, handing each
    /// turn to `turn` as it is produced, and answer with the child session its
    /// records state. Every record carrying a native parent identity is
    /// checked against `parent`.
    fn stream_child_transcript(
        &self,
        parent: &Session,
        reference: &str,
        turn: &mut dyn FnMut(Turn) -> Result<()>,
    ) -> Result<StreamedChild> {
        let _ = (parent, reference, turn);
        anyhow::bail!(
            "{} does not support whole child-qualified transcript reads",
            self.harness()
        )
    }
    /// [`stream_child_transcript`](Self::stream_child_transcript), pinned to
    /// an earlier read of the same child when `replay` names one.
    fn replay_child_transcript(
        &self,
        parent: &Session,
        reference: &str,
        replay: Option<&StreamedTranscript>,
        turn: &mut dyn FnMut(Turn) -> Result<()>,
    ) -> Result<StreamedChild> {
        if replay.is_some() {
            anyhow::bail!(
                "{} does not support pinned child-qualified transcript reads",
                self.harness()
            );
        }
        self.stream_child_transcript(parent, reference, turn)
    }
    /// Project tool events after parsing the whole source read but before its
    /// turn window is applied. Paged backends override this so the supplied
    /// tail also bounds how many source pages are fetched.
    fn events(&self, session: &Session, tail: usize) -> Result<EventTranscript> {
        self.events_with_options(session, tail, event::EventOptions::default())
    }
    /// Project tool events as `events` does, honoring the caller's options. A
    /// backend with its own `events` read overrides this instead, so an
    /// option is never silently dropped on one projection path.
    fn events_with_options(
        &self,
        session: &Session,
        tail: usize,
        options: event::EventOptions,
    ) -> Result<EventTranscript> {
        Ok(event::project_with(
            self.transcript(session, usize::MAX)?,
            tail,
            options,
        ))
    }
    /// The relationships this session's store records for it. The default is
    /// the answer for a harness that records none. A backend reports only
    /// recorded relationships, reports required enumeration and ending-read
    /// failures, and excludes child turns from the parent's transcript.
    fn lineage(&self, session: &Session) -> Result<Lineage> {
        let _ = session;
        Ok(Lineage::default())
    }
    /// Search only the bounded tail requested by a listing. The default keeps
    /// this path aligned with each backend's existing transcript reader, so a
    /// backend cannot accidentally grow a second unbounded parser for search.
    fn search(&self, session: &Session, needle: &str, tail: usize) -> Result<bool> {
        Ok(self.search_coverage(session, needle, tail)?.matched)
    }

    fn search_coverage(
        &self,
        session: &Session,
        needle: &str,
        tail: usize,
    ) -> Result<SearchCoverage> {
        Ok(search_turns(&self.transcript(session, tail)?, needle, tail))
    }
}

impl IdentityRecord for Session {
    fn id(&self) -> &str {
        &self.id
    }

    fn harness(&self) -> &str {
        self.harness()
    }

    fn store_coordinate(&self) -> Option<&str> {
        self.locator()
    }
}

/// The core's rich backend adapted to the discovery crate's shared selector.
/// A relative source answers exact ids as a join, through
/// [`Backend::locate_relative`].
pub(crate) struct BackendIdentitySource<'a> {
    pub backend: &'a dyn Backend,
    pub relative: bool,
}

impl BackendIdentitySource<'_> {
    fn locate(&self, query: &str) -> Result<Option<Session>> {
        if self.relative {
            self.backend.locate_relative(query)
        } else {
            self.backend.locate(query)
        }
    }
}

impl IdentitySource<Session> for BackendIdentitySource<'_> {
    fn store_label(&self) -> Option<&str> {
        self.backend.store_label()
    }
    fn harness(&self) -> &str {
        self.backend.harness()
    }

    fn locate_exact(&self, query: &str) -> std::result::Result<Option<Session>, String> {
        self.locate(query).map_err(|error| format!("{error:#}"))
    }

    fn locate_for_resolution(
        &self,
        query: &str,
    ) -> std::result::Result<Option<Session>, agent_tapes_discovery::ExactLookupFailure> {
        self.locate(query)
            .map_err(|error| agent_tapes_discovery::ExactLookupFailure {
                refuses_prefix: self.backend.harness() == "antigravity"
                    || matches!(
                        error.downcast_ref::<agent_tapes_discovery::DiscoveryError>(),
                        Some(agent_tapes_discovery::DiscoveryError::IdentityMismatch { .. })
                    ),
                transient: crate::transient::is_transient(&error),
                message: format!("{error:#}"),
            })
    }

    fn candidates(&self, limit: usize) -> NativeCandidatePage<Session, String> {
        self.candidates_with_prefix(None, limit)
    }

    fn candidates_matching(
        &self,
        prefix: &str,
        limit: usize,
    ) -> NativeCandidatePage<Session, String> {
        self.candidates_with_prefix(Some(prefix), limit)
    }

    fn shares_session_ids(&self) -> bool {
        self.backend.shares_session_ids()
    }

    fn terminal_exact_failure(&self) -> bool {
        self.backend.terminal_exact_failure()
    }

    fn available(&self) -> bool {
        self.backend.available()
    }
}

impl BackendIdentitySource<'_> {
    fn candidates_with_prefix(
        &self,
        prefix: Option<&str>,
        limit: usize,
    ) -> NativeCandidatePage<Session, String> {
        let mut query = Query::unscoped(limit);
        query.ceiling = limit;
        query.id_prefix = prefix.map(str::to_owned);
        match self.backend.list(&query) {
            Ok(listing) => {
                let failures = listing.unavailable;
                let complete = !listing.scan_truncated
                    && listing.sessions.len() < limit
                    && listing.unavailable_ids.is_empty()
                    && failures.is_empty();
                NativeCandidatePage {
                    records: listing.sessions,
                    scanned: listing.scanned,
                    visited_entries: listing.scanned,
                    complete,
                    failures,
                    unreadable_ids: listing.unavailable_ids,
                }
            }
            Err(error) => NativeCandidatePage {
                records: Vec::new(),
                scanned: 0,
                visited_entries: 0,
                complete: false,
                failures: vec![format!("{error:#}")],
                unreadable_ids: Vec::new(),
            },
        }
    }
}

pub fn backends() -> Vec<Box<dyn Backend>> {
    backends_reading(DEFAULT_READ_BYTES)
}

/// The installed backends, each reading at most `read_bytes` from the end of a
/// file-backed recording.
pub fn backends_with_read_bytes(read_bytes: u64) -> Result<Vec<Box<dyn Backend>>> {
    validate_read_bytes(read_bytes)?;
    Ok(backends_reading(read_bytes))
}

fn validate_read_bytes(read_bytes: u64) -> Result<()> {
    if !(MIN_READ_BYTES..=MAX_READ_BYTES).contains(&read_bytes) {
        anyhow::bail!(
            "read bytes must be between {} and {}",
            crate::byte_size::ByteSize::new(MIN_READ_BYTES),
            crate::byte_size::ByteSize::new(MAX_READ_BYTES)
        );
    }
    Ok(())
}

/// Build only the supplied native stores, in input order, without discovering
/// installed stores or reading or changing process environment. Missing stores
/// remain unavailable; they never fall back to another store.
///
/// `NativeStore::claude` takes the projects directory (`config_root/projects`),
/// `NativeStore::codex` takes the sessions directory (`config_root/sessions`), and
/// `NativeStore::pi` takes the sessions directory (`agent_root/sessions`).
/// Pi file variants take an exact recording path, optionally with a sessions
/// directory. OpenCode stores carry their program and data directory; use the
/// explicit `opencode_stable_at` or `opencode_v2_at` constructors to select it.
/// The read bound applies to file-backed transcript tails.
pub fn backends_from_stores(
    stores: impl IntoIterator<Item = NativeStore>,
    read_bytes: u64,
) -> Result<Vec<Box<dyn Backend>>> {
    validate_read_bytes(read_bytes)?;
    Ok(stores
        .into_iter()
        .map(|store| match store.harness() {
            NativeHarness::Antigravity => Box::new(antigravity::AntigravityBackend::from_store(
                store, read_bytes,
            )),
            NativeHarness::Claude => {
                Box::new(claude::ClaudeBackend::from_store(Some(store)).with_read_bytes(read_bytes))
                    as Box<dyn Backend>
            }
            NativeHarness::Codex => {
                Box::new(codex::CodexBackend::from_store(Some(store)).with_read_bytes(read_bytes))
            }
            NativeHarness::Pi => {
                Box::new(pi::PiBackend::from_store(Some(store)).with_read_bytes(read_bytes))
            }
            NativeHarness::OpenCode => Box::new(opencode::OpenCodeBackend::from_store(store)),
        })
        .collect())
}

/// Read one caller-selected native store with configuration-root provenance.
/// No installed discovery or harness environment participates in this selection.
pub fn backends_from_native_root(
    store: NativeStore,
    root: PathBuf,
    read_bytes: u64,
) -> Result<Vec<Box<dyn Backend>>> {
    validate_read_bytes(read_bytes)?;
    let backend: Box<dyn Backend> = match store.harness() {
        NativeHarness::Antigravity => Box::new(
            antigravity::AntigravityBackend::from_store(store, read_bytes).with_native_root(root),
        ),
        NativeHarness::Claude => Box::new(
            claude::ClaudeBackend::from_store(Some(store))
                .with_read_bytes(read_bytes)
                .with_native_root(root),
        ),
        NativeHarness::Codex => Box::new(
            codex::CodexBackend::from_store(Some(store))
                .with_read_bytes(read_bytes)
                .with_native_root(root),
        ),
        NativeHarness::Pi => Box::new(
            pi::PiBackend::from_store(Some(store))
                .with_read_bytes(read_bytes)
                .with_native_root(root),
        ),
        NativeHarness::OpenCode => {
            anyhow::bail!("OpenCode uses an API or database, not a configuration root")
        }
    };
    Ok(vec![backend])
}

fn backends_reading(read_bytes: u64) -> Vec<Box<dyn Backend>> {
    let discovery = Discovery::from_env();
    let store = |harness| {
        discovery
            .stores()
            .iter()
            .find(|store| store.harness() == harness)
            .cloned()
    };
    let mut backends: Vec<Box<dyn Backend>> = vec![
        Box::new(
            claude::ClaudeBackend::from_store(store(NativeHarness::Claude))
                .with_read_bytes(read_bytes),
        ),
        Box::new(
            codex::CodexBackend::from_store(store(NativeHarness::Codex))
                .with_read_bytes(read_bytes),
        ),
    ];
    backends.extend(
        discovery
            .stores()
            .iter()
            .filter(|store| store.harness() == NativeHarness::OpenCode)
            .cloned()
            .map(opencode::OpenCodeBackend::from_store)
            .map(|backend| Box::new(backend) as Box<dyn Backend>),
    );
    backends.push(Box::new(
        pi::PiBackend::from_store(store(NativeHarness::Pi)).with_read_bytes(read_bytes),
    ));
    backends.extend(
        discovery
            .stores()
            .iter()
            .filter(|store| store.harness() == NativeHarness::Antigravity)
            .cloned()
            .map(|store| antigravity::AntigravityBackend::from_store(store, read_bytes))
            .map(|backend| Box::new(backend) as Box<dyn Backend>),
    );
    backends
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_tree_fingerprint_hashes_jsonl_metadata_and_detects_edits() {
        let temporary = tempfile::TempDir::with_prefix("tapes-stat-fp-").unwrap();
        let project = temporary.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let path = project.join("session.jsonl");
        fs::write(&path, "{\"sessionId\":\"session\"}\n").unwrap();
        let store = NativeStore::claude(temporary.path());
        let first = stat_tree_fingerprint(&store, 100, DEFAULT_READ_BYTES).unwrap();
        assert_eq!(first.total_candidates, 1);

        fs::write(&path, "{\"sessionId\":\"session\",\"text\":\"updated\"}\n").unwrap();
        let second = stat_tree_fingerprint(&store, 100, DEFAULT_READ_BYTES).unwrap();
        assert_eq!(second.total_candidates, 1);
        assert_ne!(first.fingerprint, second.fingerprint);
    }
}
