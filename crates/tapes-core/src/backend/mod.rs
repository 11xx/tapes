use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::event::{self, EventTranscript};
use crate::lineage::Lineage;
use crate::model::{
    Accounting, AccountingBasis, AccountingCoverage, ByteSpan, Cost, ReadEvidence, ReadGap,
    ReadRange, ReadRangeKind, RecordRef, Session, SourceBound, TerminalObservation,
    TextTailEvidence, Tokens, TrailingRecord, Transcript, TranscriptEvidence, Truncation, Turn,
};
use crate::overlap::DeclaredOrigin;
use crate::scope::Scope;
use crate::usage::MeasurementCoverage;
use agent_tapes_discovery::{
    CandidatePage as NativeCandidatePage, Discovery, DiscoveryError, Harness as NativeHarness,
    IdentityRecord, IdentitySource, NativeSession, NativeStore,
};

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod opencode;
pub mod pi;

/// How much of a recording's end a transcript read takes unless the caller
/// sets another bound.
pub const DEFAULT_READ_BYTES: u64 = 4 * 1024 * 1024;
/// The narrowest read bound a caller may set: the opening probe's own size.
pub const MIN_READ_BYTES: u64 = HEAD_PROBE_BYTES;
/// The widest read bound a caller may set. The window is held in memory
/// whole, so it stays finite.
pub const MAX_READ_BYTES: u64 = 1024 * 1024 * 1024;
/// Keep a content search from monopolizing a large machine while still
/// allowing independent file reads to overlap.
const MAX_SEARCH_WORKERS: usize = 8;
/// Enough of a file's opening to carry any harness's session header, and
/// small enough that probing a whole store stays cheap.
const HEAD_PROBE_BYTES: u64 = 64 * 1024;
/// How far the head probe will grow when the first line alone is longer than
/// the probe, as a Claude record carrying a large pasted prompt can be. A
/// first line longer than this leaves the opening empty.
const HEAD_PROBE_MAX_BYTES: u64 = 1024 * 1024;
/// The longest single record a whole-recording read decodes. A longer record
/// is skipped to its end and reported as a gap, so one runaway line cannot
/// hold the file in memory.
pub const FULL_RECORD_BYTES: u64 = 64 * 1024 * 1024;
/// The shortest recording a whole read decodes ahead of handing its records
/// over, its lines decoded at once; a shorter one is not worth the threads.
const DECODE_AHEAD_BYTES: u64 = 32 * 1024 * 1024;
/// The bytes of lines a read decoding ahead holds at once.
const DECODE_BATCH_BYTES: usize = 8 * 1024 * 1024;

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

pub(crate) fn default_native_store(harness: NativeHarness) -> Option<NativeStore> {
    Discovery::from_env()
        .stores()
        .iter()
        .find(|store| store.harness() == harness)
        .cloned()
}

/// Keep every native identity decision in discovery and use the normalized
/// parser only to enrich the selected native record.
pub(crate) fn enrich_native_session(
    native: &NativeSession,
    mut session: Session,
) -> Result<Session> {
    if session.harness() != native.harness().as_str() {
        anyhow::bail!(
            "{} native identity {} was normalized as {}",
            native.harness(),
            native.id(),
            session.harness()
        );
    }
    session.id = native.id().to_owned();
    let native_path = native.locator().map(Path::to_path_buf);
    let locator = native_path
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| native.store_coordinate().to_owned());
    session.source.location = Some(crate::model::SourceLocation {
        locator,
        native_path,
        member: None,
        container: session
            .source
            .location
            .as_ref()
            .and_then(|location| location.container.clone()),
    });
    Ok(session)
}

/// Resolve a session's file using the selected native path when discovery
/// supplied one, while preserving the existing locator semantics for inputs.
pub(crate) fn session_file_path(session: &Session) -> Option<&Path> {
    let location = session.source.location.as_ref()?;
    Some(
        location
            .native_path
            .as_deref()
            .unwrap_or_else(|| Path::new(&location.locator)),
    )
}

fn is_candidate_page_limit(error: &DiscoveryError) -> bool {
    matches!(
        error,
        DiscoveryError::BoundExhausted {
            bound: "candidate enumeration limit",
            ..
        }
    )
}

fn merge_discovery_coverage(
    listing: &mut Listing,
    failures: Vec<DiscoveryError>,
    unreadable_ids: Vec<String>,
    complete: bool,
    intentional_result_limit: bool,
) {
    let candidate_limit_only = intentional_result_limit
        && !complete
        && !failures.is_empty()
        && failures.iter().all(is_candidate_page_limit)
        && unreadable_ids.is_empty();
    for failure in failures {
        if intentional_result_limit && is_candidate_page_limit(&failure) {
            continue;
        }
        listing.unavailable.push(failure.to_string());
    }
    listing.unavailable_ids.extend(unreadable_ids);
    if !complete && !candidate_limit_only {
        listing.scan_truncated = true;
    }
}

pub(crate) fn list_discovered_files(
    (store, catalog): (&NativeStore, &agent_tapes_discovery::StoreCatalog),
    query: &Query,
    probe: impl Fn(&NativeSession, &Path) -> Option<PathBuf>,
    parse: impl Fn(&NativeSession, &Path) -> Result<Session> + Sync,
) -> Listing {
    if query.limit == 0 {
        return Listing::default();
    }
    let intentional_result_limit =
        query.scope.is_none() && !query.has_filters() && query.ceiling > query.limit;
    let page = store.candidates_in(catalog, query.ceiling);
    let mut by_path = HashMap::with_capacity(page.records.len());
    let mut files = Vec::with_capacity(page.records.len());
    let mut no_path = Vec::new();
    for native in page.records {
        if !query.admits_id(native.id()) {
            continue;
        }
        let Some(path) = native.locator().map(Path::to_path_buf) else {
            no_path.push(native.id().to_owned());
            continue;
        };
        files.push(path.clone());
        by_path.insert(path, native);
    }
    let mut parse_errors = Vec::<(String, String)>::new();
    let mut listing = list_files(
        files,
        query,
        |path| by_path.get(path).and_then(|native| probe(native, path)),
        |path| {
            let native = by_path.get(path)?;
            Some(match parse(native, path) {
                Ok(session) => enrich_native_session(native, session)
                    .map_err(|error| (native.id().to_owned(), format!("{}", error))),
                Err(error) => Err((native.id().to_owned(), format!("{error:#}"))),
            })
        },
        |parsed| match parsed? {
            Ok(session) => Some(session),
            Err(error) => {
                parse_errors.push(error);
                None
            }
        },
    );
    for (id, error) in parse_errors {
        listing
            .unavailable
            .push(format!("native session {id}: {error}"));
        listing.unavailable_ids.push(id);
    }
    for id in no_path {
        listing
            .unavailable
            .push(format!("native session {id}: file locator is missing"));
        listing.unavailable_ids.push(id);
    }
    merge_discovery_coverage(
        &mut listing,
        page.failures,
        page.unreadable_ids,
        page.complete,
        intentional_result_limit,
    );
    listing
}

pub(crate) fn list_discovered_files_with_search(
    (store, catalog): (&NativeStore, &agent_tapes_discovery::StoreCatalog),
    query: &Query,
    needle: &str,
    tail: usize,
    read_bytes: u64,
    probe: impl Fn(&NativeSession, &Path) -> Option<PathBuf>,
    parse: impl Fn(&NativeSession, &Path) -> Result<ParsedFile> + Sync,
) -> Listing {
    if query.limit == 0 {
        return Listing::default();
    }
    let page = store.candidates_in(catalog, query.ceiling);
    let mut by_path = HashMap::with_capacity(page.records.len());
    let mut files = Vec::with_capacity(page.records.len());
    let mut no_path = Vec::new();
    for native in page.records {
        if !query.admits_id(native.id()) {
            continue;
        }
        let Some(path) = native.locator().map(Path::to_path_buf) else {
            no_path.push(native.id().to_owned());
            continue;
        };
        files.push(path.clone());
        by_path.insert(path, native);
    }
    let parse_errors = std::sync::Mutex::new(Vec::<(String, String)>::new());
    let mut listing = list_files_with_search(
        files,
        query,
        needle,
        tail,
        SearchInputs {
            read_bytes,
            identities: Some(&by_path),
        },
        |path| by_path.get(path).and_then(|native| probe(native, path)),
        |path| {
            let native = by_path.get(path)?;
            let parsed = match parse(native, path) {
                Ok(parsed) => parsed,
                Err(error) => {
                    parse_errors
                        .lock()
                        .expect("parse diagnostic mutex poisoned")
                        .push((native.id().to_owned(), format!("{error:#}")));
                    return None;
                }
            };
            match enrich_native_session(native, parsed.session) {
                Ok(session) => Some(ParsedFile {
                    session,
                    turns: parsed.turns,
                    truncated: parsed.truncated,
                }),
                Err(error) => {
                    parse_errors
                        .lock()
                        .expect("parse diagnostic mutex poisoned")
                        .push((native.id().to_owned(), error.to_string()));
                    None
                }
            }
        },
    );
    for (id, error) in parse_errors
        .into_inner()
        .expect("parse diagnostic mutex poisoned")
    {
        listing
            .unavailable
            .push(format!("native session {id}: {error}"));
        listing.unavailable_ids.push(id);
    }
    for id in no_path {
        listing
            .unavailable
            .push(format!("native session {id}: file locator is missing"));
        listing.unavailable_ids.push(id);
    }
    merge_discovery_coverage(
        &mut listing,
        page.failures,
        page.unreadable_ids,
        page.complete,
        false,
    );
    listing
}

/// The match and coverage of the requested bounded turn window.
#[derive(Debug)]
pub struct SearchCoverage {
    pub matched: bool,
    pub partial: bool,
}

impl SearchCoverage {
    pub(crate) fn diagnostic(&self, session: &Session) -> String {
        format!(
            "{} session {}: partial coverage of the requested turn window",
            session.harness(),
            session.id
        )
    }
}

/// Search every retained turn and report whether source bounds withheld part
/// of the requested window. A partial miss describes only the retained turns.
pub(crate) fn search_turns(transcript: &Transcript, needle: &str, tail: usize) -> SearchCoverage {
    let needle = needle.to_lowercase();
    let turns_withheld = transcript.truncation.source.iter().any(|bound| {
        matches!(
            bound,
            SourceBound::FileTail { .. }
                | SourceBound::RecordPage { .. }
                | SourceBound::InputCoverage { .. }
        )
    });
    SearchCoverage {
        matched: transcript
            .turns
            .iter()
            .rev()
            .take(tail)
            .any(|turn| turn.text.to_lowercase().contains(&needle)),
        partial: transcript.turns.len() < tail && turns_withheld,
    }
}

pub(crate) fn filter_listing_search<B: Backend + ?Sized>(
    backend: &B,
    mut listing: Listing,
    needle: &str,
    tail: usize,
) -> Listing {
    let mut matching = Vec::new();
    for session in listing.sessions {
        match backend.search_coverage(&session, needle, tail) {
            Ok(coverage) => {
                if coverage.partial && !coverage.matched {
                    listing.partial_search.push(coverage.diagnostic(&session));
                }
                if coverage.matched {
                    matching.push(session);
                }
            }
            Err(error) => listing.unsearched.push(format!(
                "{} session {}: {error:#}",
                backend.harness(),
                session.id
            )),
        }
    }
    listing.sessions = matching;
    listing
}

pub(crate) fn filter_listing_search_parallel<B: Backend + Sync + ?Sized>(
    backend: &B,
    mut listing: Listing,
    needle: &str,
    tail: usize,
) -> Listing {
    if listing.sessions.is_empty() {
        return listing;
    }
    let worker_count = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(MAX_SEARCH_WORKERS)
        .min(listing.sessions.len());
    let chunk_size = listing.sessions.len().div_ceil(worker_count);
    let sessions = std::mem::take(&mut listing.sessions);
    let searched = std::thread::scope(|scope| {
        let handles = sessions
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(|| {
                    chunk
                        .iter()
                        .map(|session| (session, backend.search_coverage(session, needle, tail)))
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("content search worker panicked"))
            .collect::<Vec<_>>()
    });
    for (session, result) in searched {
        match result {
            Ok(coverage) => {
                if coverage.partial && !coverage.matched {
                    listing.partial_search.push(coverage.diagnostic(session));
                }
                if coverage.matched {
                    listing.sessions.push(session.clone());
                }
            }
            Err(error) => listing.unsearched.push(format!(
                "{} session {}: {error:#}",
                backend.harness(),
                session.id
            )),
        }
    }
    listing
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

pub(crate) struct ParsedFile {
    pub session: Session,
    pub turns: Vec<Turn>,
    /// Whether the read kept only the file's tail, so turns older than the
    /// ones here exist and were not read.
    pub truncated: bool,
}

/// What a bounded content search concluded about one file.
enum SearchOutcome {
    Searched(Box<Session>, SearchCoverage),
    Miss,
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

fn validate_discovered_identity(values: &[Value], native: &NativeSession) -> Result<()> {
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

/// Whether a session parse builds the read's turns, or only the session and
/// the turns its derived title needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParsedTurns {
    All,
    TitleOnly,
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
    length: u64,
    revision: &'a str,
    prefix_sha256: Option<&'a [u8; 32]>,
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

/// A negative result is safe only for plain ASCII JSON. JSON permits any
/// character to be written as a `\u` escape, and non-ASCII case folding can
/// change the characters a search sees, so those inputs stay candidates for
/// the normal parser. A raw hit is only a reason to parse; it is not a match.
fn raw_tail_may_contain(
    path: &Path,
    needle: &str,
    read_bytes: u64,
    native: Option<&NativeSession>,
) -> bool {
    if needle.is_empty() || !needle.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return true;
    }
    let Ok(mut file) = open_regular_file(path) else {
        return true;
    };
    let Ok(len) = file.metadata().map(|metadata| metadata.len()) else {
        return true;
    };
    let start = len.saturating_sub(read_bytes);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return true;
    }
    let mut bytes = Vec::new();
    if file.take(read_bytes).read_to_end(&mut bytes).is_err() {
        return true;
    }
    if bytes.iter().any(|byte| *byte >= 0x80) || memchr::memmem::find(&bytes, b"\\u").is_some() {
        return true;
    }
    let hit = bytes.windows(needle.len()).any(|window| {
        window
            .iter()
            .zip(needle.bytes())
            .all(|(byte, expected)| byte.eq_ignore_ascii_case(&expected))
    });
    if hit {
        return true;
    }
    if let Some(native) = native {
        if start != 0 || !raw_bytes_identity_ok(&bytes, native) {
            return true;
        }
    }
    false
}

/// Conservative check that pure-ASCII, `\u`-free JSONL `bytes` satisfy
/// `validate_discovered_identity` without full-JSON-parsing every record.
/// Returns `false` whenever the full parser must run (foreign identity,
/// missing required header identity, or unverified syntax).
fn raw_bytes_identity_ok(bytes: &[u8], native: &NativeSession) -> bool {
    let harness = native.harness().as_str();
    let expected = native.id();
    let expected_claude = expected
        .split_once("::")
        .map_or(expected, |(parent, _)| parent);
    let mut identity = NativeIdentity::new(harness, expected);
    let mut identified = false;

    match harness {
        "claude" => {
            if !expected_claude
                .bytes()
                .all(|byte| byte.is_ascii() && byte != b'"' && byte != b'\\')
            {
                return false;
            }
            let finder = memchr::memmem::Finder::new(b"\"sessionId\"");
            for line in bytes.split_inclusive(|byte| *byte == b'\n') {
                let content = line.strip_suffix(b"\n").unwrap_or(line);
                if content.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                if finder.find(content).is_none() {
                    continue;
                }
                if identified && claude_raw_line_matches_id(content, &finder, expected_claude) {
                    continue;
                }
                let Ok(value) = serde_json::from_slice::<Value>(content) else {
                    return false;
                };
                match identity.check(&value) {
                    Ok(found) => identified |= found,
                    Err(_) => return false,
                }
            }
        }
        "codex" | "pi" => {
            let marker: &[u8] = if harness == "codex" {
                b"session_meta"
            } else {
                b"\"session\""
            };
            let finder = memchr::memmem::Finder::new(marker);
            for line in bytes.split_inclusive(|byte| *byte == b'\n') {
                let content = line.strip_suffix(b"\n").unwrap_or(line);
                if content.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                if finder.find(content).is_none() {
                    continue;
                }
                let Ok(value) = serde_json::from_slice::<Value>(content) else {
                    return false;
                };
                match identity.check(&value) {
                    Ok(found) => identified |= found,
                    Err(_) => return false,
                }
            }
        }
        _ => return false,
    }

    !(native.identity_basis() == Some(agent_tapes_discovery::IdentityBasis::Header) && !identified)
}

/// Whether every `"sessionId"` occurrence in pure-ASCII, `\u`-free `line` is
/// followed by `:` and `"<expected>"` (with optional ASCII whitespace).
fn claude_raw_line_matches_id(
    line: &[u8],
    finder: &memchr::memmem::Finder<'_>,
    expected: &str,
) -> bool {
    let expected = expected.as_bytes();
    let key_len = b"\"sessionId\"".len();
    for pos in finder.find_iter(line) {
        let rest = line[pos + key_len..].trim_ascii_start();
        let Some(after_colon) = rest.strip_prefix(b":") else {
            return false;
        };
        let after_ws = after_colon.trim_ascii_start();
        let Some(after_open) = after_ws.strip_prefix(b"\"") else {
            return false;
        };
        let Some(after_id) = after_open.strip_prefix(expected) else {
            return false;
        };
        if !after_id.starts_with(b"\"") {
            return false;
        }
    }
    true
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

/// The working directory a session recorded, read from the file's opening
/// alone. `pick` is the harness's own answer to "where is the cwd on this
/// line", tried against each line in turn.
pub(crate) fn head_directory(
    path: &Path,
    native: &NativeSession,
    pick: impl Fn(&Value) -> Option<&str>,
) -> Option<PathBuf> {
    let values = head_jsonl(path).ok()?;
    validate_discovered_identity(&values, native).ok()?;
    values.iter().find_map(pick).map(PathBuf::from)
}

/// Walk mtime-ordered candidates newest first, keeping those the query accepts
/// for scope and metadata, until the limit is filled or the ceiling is reached.
///
/// `probe` answers "which directory was this recorded in" cheaply, and is only
/// called when a scope needs the answer. It must answer with the same rule
/// `parse` uses, so that a candidate it places outside the scope is one the
/// full read would place there too — otherwise skipping would lose sessions.
/// A candidate it cannot place at all is parsed and judged on what the full
/// read reports, so a probe that misses costs time and never a session.
///
/// `parse` reads candidates at once, never more of them than sessions the
/// limit still admits, so the walk stops at the candidate it would stop at
/// reading them one by one; `settle` then takes each read in candidate order.
pub(crate) fn list_files<P: Send>(
    files: Vec<PathBuf>,
    query: &Query,
    probe: impl Fn(&Path) -> Option<PathBuf>,
    parse: impl Fn(&Path) -> P + Sync,
    mut settle: impl FnMut(P) -> Option<Session>,
) -> Listing {
    let mut listing = Listing::default();
    let mut files = files.into_iter();
    loop {
        let room = query.limit.saturating_sub(listing.sessions.len());
        let mut wanted = Vec::new();
        // Why the walk ended before the batch filled: the files ran out, or
        // the ceiling was reached.
        let mut ended = None;
        while wanted.len() < room {
            let Some(path) = files.next() else {
                ended = Some(false);
                break;
            };
            if listing.scanned >= query.ceiling {
                ended = Some(true);
                break;
            }
            listing.scanned += 1;
            if query.predates_since(&path) {
                continue;
            }
            if let Some(scope) = query.scope {
                if probe(&path).is_some_and(|directory| !scope.contains(&directory)) {
                    continue;
                }
            }
            wanted.push(path);
        }
        for parsed in crate::parallel::map(&wanted, |path| parse(path)) {
            let Some(session) = settle(parsed) else {
                continue;
            };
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
        match ended {
            Some(ceiling) => {
                listing.scan_truncated = ceiling && listing.sessions.len() < query.limit;
                return listing;
            }
            None if wanted.is_empty() => return listing,
            None => {}
        }
    }
}

/// Search file-backed candidates with a conservative raw prefilter, then retain
/// only candidates whose final normalized turns contain the needle. The file
/// parser already caps the bytes it reads, and `tail` caps the turns considered
/// by the content search. A file past the parser's bound is always parsed,
/// because only the parse can tell whether the retained tail holds enough
/// turns for a miss to mean anything; when it does not, the candidate is
/// reported as partial coverage by the same rule `search_turns` applies. Worker
/// reads preserve candidate order before the caller applies scope and result
/// limits.
struct SearchInputs<'a> {
    read_bytes: u64,
    identities: Option<&'a HashMap<PathBuf, NativeSession>>,
}

fn list_files_with_search(
    files: Vec<PathBuf>,
    query: &Query,
    needle: &str,
    tail: usize,
    inputs: SearchInputs<'_>,
    probe: impl Fn(&Path) -> Option<PathBuf>,
    parse: impl Fn(&Path) -> Option<ParsedFile> + Sync,
) -> Listing {
    let needle = needle.to_lowercase();
    if query.limit == 0 {
        return Listing::default();
    }
    let candidate_count = files.len().min(query.ceiling);
    let scan_truncated = files.len() > candidate_count;
    let candidates = files
        .into_iter()
        .take(candidate_count)
        .filter(|path| !query.predates_since(path))
        .filter(|path| {
            query
                .scope
                .is_none_or(|scope| probe(path).is_none_or(|directory| scope.contains(&directory)))
        })
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return Listing {
            scanned: candidate_count,
            scan_truncated,
            ..Listing::default()
        };
    }
    let worker_count = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(MAX_SEARCH_WORKERS)
        .min(candidates.len());
    let chunk_size = candidates.len().div_ceil(worker_count);
    let parsed = std::thread::scope(|scope| {
        let handles = candidates
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(|| {
                    chunk
                        .iter()
                        .map(|path| {
                            let oversized = fs::metadata(path)
                                .map_or(true, |metadata| metadata.len() > inputs.read_bytes);
                            if !oversized
                                && !raw_tail_may_contain(
                                    path,
                                    &needle,
                                    inputs.read_bytes,
                                    inputs
                                        .identities
                                        .and_then(|identities| identities.get(path)),
                                )
                            {
                                return SearchOutcome::Miss;
                            }
                            let Some(parsed) = parse(path) else {
                                return SearchOutcome::Miss;
                            };
                            let matched = parsed
                                .turns
                                .iter()
                                .rev()
                                .take(tail)
                                .any(|turn| turn.text.to_lowercase().contains(&needle));
                            SearchOutcome::Searched(
                                Box::new(parsed.session),
                                SearchCoverage {
                                    matched,
                                    partial: parsed.truncated && parsed.turns.len() < tail,
                                },
                            )
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("file search worker panicked"))
            .collect::<Vec<_>>()
    });
    let mut listing = Listing {
        scanned: candidate_count,
        scan_truncated,
        ..Listing::default()
    };
    // Scope and metadata filters decide which candidates the listing was
    // asked about; a match outside them is not returned, and an unsearched
    // candidate outside them is not reported either.
    for outcome in parsed {
        let (session, coverage) = match outcome {
            SearchOutcome::Searched(session, coverage) => (*session, coverage),
            SearchOutcome::Miss => continue,
        };
        let placed = query.scope.is_none_or(|scope| {
            session
                .directory
                .as_deref()
                .is_some_and(|directory| scope.contains(directory))
        });
        if !placed || !query.matches(&session) {
            continue;
        }
        if coverage.partial && !coverage.matched {
            listing.partial_search.push(coverage.diagnostic(&session));
        }
        if coverage.matched && listing.sessions.len() < query.limit {
            listing.sessions.push(session);
        }
    }
    listing
}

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

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering};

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

    #[test]
    fn prefilters_do_not_exclude_a_foreign_recording_before_validation() {
        let temporary = tempfile::TempDir::with_prefix("tapes-prefilter-identity-").unwrap();
        let root = temporary.path();
        fs::create_dir_all(root.join("project")).unwrap();
        let path = root.join("project/fixture-parent.jsonl");
        fs::write(
            &path,
            br#"{"sessionId":"fixture-parent","cwd":"/fixtures/inside"}"#,
        )
        .unwrap();
        let native = NativeStore::claude(root)
            .locate_exact("fixture-parent")
            .unwrap()
            .unwrap();
        assert_eq!(
            head_directory(&path, &native, |value| value["cwd"].as_str()),
            Some(PathBuf::from("/fixtures/inside"))
        );
        assert!(!raw_tail_may_contain(
            &path,
            "needle",
            DEFAULT_READ_BYTES,
            Some(&native)
        ));
        for record in [
            serde_json::json!({"sessionId":"foreign-parent", "cwd":"/fixtures/outside", "text":"other"}),
            serde_json::json!({"sessionId":null, "cwd":"/fixtures/outside", "text":"other"}),
            serde_json::json!({"cwd":"/fixtures/outside", "text":"other"}),
        ] {
            fs::write(&path, record.to_string()).unwrap();
            let directory = head_directory(&path, &native, |value| value["cwd"].as_str());
            let candidate =
                raw_tail_may_contain(&path, "needle", DEFAULT_READ_BYTES, Some(&native));
            assert_eq!((directory, candidate), (None, true));
        }
    }

    #[test]
    fn raw_prefilter_skips_a_definite_miss_but_not_a_hit() {
        let temporary = tempfile::TempDir::with_prefix("tapes-raw-prefilter-").unwrap();
        let path = temporary.path().join("recording.jsonl");
        fs::write(&path, br#"{"text":"other"}"#).unwrap();
        assert!(!raw_tail_may_contain(
            &path,
            "needle",
            DEFAULT_READ_BYTES,
            None
        ));

        fs::write(&path, br#"{"text":"NEEDLE"}"#).unwrap();
        assert!(raw_tail_may_contain(
            &path,
            "needle",
            DEFAULT_READ_BYTES,
            None
        ));

        fs::write(&path, br#"{"text":"\u006e\u0065\u0065\u0064\u006c\u0065"}"#).unwrap();
        assert!(raw_tail_may_contain(
            &path,
            "needle",
            DEFAULT_READ_BYTES,
            None
        ));
    }

    #[test]
    fn list_search_does_not_parse_a_raw_definite_miss() {
        let temporary = tempfile::TempDir::with_prefix("tapes-raw-prefilter-list-").unwrap();
        let path = temporary.path().join("recording.jsonl");
        fs::write(&path, br#"{"text":"other"}"#).unwrap();
        let parsed = AtomicBool::new(false);
        let listing = list_files_with_search(
            vec![path.clone()],
            &Query::unscoped(10),
            "needle",
            32,
            SearchInputs {
                read_bytes: DEFAULT_READ_BYTES,
                identities: None,
            },
            |_| None,
            |_| {
                parsed.store(true, Ordering::Relaxed);
                None
            },
        );

        assert_eq!(listing.scanned, 1);
        assert!(listing.sessions.is_empty());
        assert!(!parsed.load(Ordering::Relaxed));
    }

    #[test]
    fn raw_prefilter_validates_multi_line_identity_without_parsing_valid_tail() {
        let temporary = tempfile::TempDir::with_prefix("tapes-raw-prefilter-multi-").unwrap();
        let root = temporary.path();
        fs::create_dir_all(root.join("project")).unwrap();
        let path = root.join("project/fixture-parent.jsonl");
        // Line 1 establishes header identity; lines 2..3 carry matching
        // sessionId and no needle.
        fs::write(
            &path,
            concat!(
                "{\"sessionId\":\"fixture-parent\",\"text\":\"first\"}\n",
                "{\"sessionId\":\"fixture-parent\",\"text\":\"second\"}\n",
                "{\"sessionId\": \"fixture-parent\", \"text\": \"third\"}\n",
            ),
        )
        .unwrap();
        let native = NativeStore::claude(root)
            .locate_exact("fixture-parent")
            .unwrap()
            .unwrap();
        let mut identities = HashMap::new();
        identities.insert(path.clone(), native.clone());
        let parsed = AtomicBool::new(false);
        let listing = list_files_with_search(
            vec![path.clone()],
            &Query::unscoped(10),
            "needle",
            32,
            SearchInputs {
                read_bytes: DEFAULT_READ_BYTES,
                identities: Some(&identities),
            },
            |_| None,
            |_| {
                parsed.store(true, Ordering::Relaxed);
                None
            },
        );
        assert_eq!(listing.scanned, 1);
        assert!(!parsed.load(Ordering::Relaxed));

        // A foreign sessionId on a later line must still force parsing so
        // validation reports it.
        fs::write(
            &path,
            concat!(
                "{\"sessionId\":\"fixture-parent\",\"text\":\"first\"}\n",
                "{\"sessionId\":\"foreign-parent\",\"text\":\"second\"}\n",
            ),
        )
        .unwrap();
        assert!(raw_tail_may_contain(
            &path,
            "needle",
            DEFAULT_READ_BYTES,
            Some(&native)
        ));
    }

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
