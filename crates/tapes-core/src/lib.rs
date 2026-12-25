use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use agent_tapes_discovery::{resolve_with_sources, IdentitySource, SharedStorePrecedence};
use backend::{Backend, BackendIdentitySource, Listing, Query};
use model::{Session, Transcript, Truncation};
use scope::Scope;

pub use agent_tapes_discovery::{LookupCoverage, NativeStore, NativeStoreKind, ResolveError};

pub use event::{
    Bounded, EventKind, EventRecord, EventTranscript, Incomplete, PairCounts, PairRef, ToolEvent,
    EVENTS_SCHEMA,
};

pub mod allowance;
mod antigravity_children;
pub mod artifact;
pub mod attribution;
pub mod attribution_evidence;
pub mod backend;
pub mod brief;
pub mod bundle;
pub mod byte_size;
pub mod change_attribution;
pub mod change_usage;
pub mod child;
pub mod commit_observations;
pub mod consumption_union;
pub mod content;
pub mod counters;
pub mod edit_observations;
pub mod endings;
pub mod event;
pub mod evidence;
pub mod family;
pub mod git_reader;
pub mod history;
pub mod input;
pub mod intake;
pub mod lane_file;
pub mod launch_parent;
pub mod lineage;
pub mod locate;
mod locations;
pub mod measurement;
pub mod model;
mod model_observation;
pub mod overlap;
mod parallel;
pub mod price_update;
pub mod pricing;
pub mod projection;
pub mod pull_request;
pub mod reader;
pub mod reconcile;
pub mod recording;
pub mod scope;
pub mod search;
mod shell_commands;
pub mod span;
pub mod stats;
pub mod stats_summary;
pub mod stretch;
pub mod t3;
pub mod t3_exchange;
#[cfg(test)]
mod test_support;
pub mod timeline;
pub mod title;
pub mod transient;
pub mod unexplained;
pub mod usage;
pub mod window;
pub mod workset;

pub const LIST_SCHEMA: &str = "tapes-list/11";
pub const EXPORT_MANIFEST_SCHEMA: &str = "tapes-export-manifest/7";
pub const USAGE_SUMMARY_SCHEMA: &str = "tapes-usage-summary/16";
/// Number of normalized turns a `list --search` query inspects per session.
/// Keeping this fixed makes the listing's cost predictable for callers.
pub const LIST_SEARCH_TAIL: usize = 32;
pub(crate) const DEFAULT_LIST_LIMIT: usize = 20;
/// Candidates a scoped listing may inspect per harness before it reports that
/// it stopped looking. Well above any store seen in practice, so it bounds a
/// pathological one without truncating a real search.
const SCAN_CEILING: usize = 5_000;
/// How many of the newest candidates `--latest` considers before choosing by
/// recorded activity. Small enough to stay cheap, wide enough to absorb a
/// store whose file times disagree with its transcripts.
const LATEST_WINDOW: usize = 5;
/// An export is a rescue: take the whole session the bounded read allows,
/// not the window `show` defaults to.
const EXPORT_TAIL: usize = usize::MAX;

/// Keep the turns an export's selection allows; no selection keeps every turn
/// the bounded read reached.
fn project_export(transcript: Transcript, turns: Option<model::TurnSelection>) -> Transcript {
    match turns {
        Some(selection) => transcript.project(selection, EXPORT_TAIL),
        None => transcript,
    }
}

pub type ActivityTimestamp = DateTime<Utc>;

pub fn parse_activity_timestamp(value: &str) -> std::result::Result<ActivityTimestamp, String> {
    if let Ok(timestamp) = DateTime::parse_from_rfc3339(value) {
        return Ok(timestamp.with_timezone(&Utc));
    }

    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|midnight| Utc.from_utc_datetime(&midnight))
        .ok_or_else(|| {
            format!("{value:?} is not an RFC 3339 timestamp with an offset or a YYYY-MM-DD date")
        })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ListSort {
    #[default]
    Newest,
    Oldest,
}

/// Metadata and content predicates applied while each backend gathers its
/// candidates. Bounds use the session's newest recorded activity.
#[derive(Clone, Copy, Debug, Default)]
pub struct ListFilters<'a> {
    pub model: Option<&'a str>,
    pub launch: Option<model::Launch>,
    pub directory: Option<&'a str>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub search: Option<&'a str>,
    pub search_turns: Option<usize>,
    /// Admit only these native session ids, before the per-harness limit.
    pub native_ids: Option<&'a HashSet<String>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ActivityWindow {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize)]
pub struct SessionList {
    pub schema: &'static str,
    pub sort: ListSort,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_search: Option<search::FullSearch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<ActivityWindow>,
    pub sessions: Vec<Session>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<crate::content::ArtifactReference>,
    /// Harnesses that could not be read at all.
    pub unavailable: Vec<String>,
    /// Sessions a readable harness could not normalize, each named with its
    /// id and the diagnostic. Kept apart from `unavailable`, because "this
    /// store is gone" and "one row in it is corrupt" are different facts and
    /// a reader that conflates them mis-states both.
    pub unreadable: Vec<String>,
    /// Sessions for which a requested bounded content search could not be
    /// answered, plus diagnostics from a search-stage fallback. A read
    /// failure is not a non-match.
    pub unsearched: Vec<String>,
    /// Nonmatching sessions whose searched window is shortened by a source
    /// read bound, so absence of the search text cannot be established.
    pub partial_search: Vec<String>,
    /// Candidate sessions inspected to produce this list, across every
    /// harness. A scoped listing reads more than it returns.
    pub scanned: usize,
    /// A backend stopped at its scan ceiling with candidates left. The listing
    /// is a view, not the set — "I stopped looking" is not "it is not there".
    pub scan_truncated: bool,
    /// Inspected candidates a scoped listing excluded because their recorded
    /// directory no longer resolves. Absent when nothing was excluded so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unplaced: Option<Unplaced>,
}

/// The wire form of a listing, so a serialized list can be read back. The
/// schema member is validated rather than carried, because a list this reader
/// did not produce must not be answered as one it did.
#[derive(Deserialize)]
struct SerializedList {
    schema: String,
    #[serde(default)]
    full_search: Option<search::FullSearch>,
    sort: ListSort,
    #[serde(default)]
    activity: Option<ActivityWindow>,
    sessions: Vec<Session>,
    #[serde(default)]
    artifacts: Vec<crate::content::ArtifactReference>,
    #[serde(default)]
    unavailable: Vec<String>,
    #[serde(default)]
    unreadable: Vec<String>,
    #[serde(default)]
    unsearched: Vec<String>,
    #[serde(default)]
    partial_search: Vec<String>,
    scanned: usize,
    #[serde(default)]
    scan_truncated: bool,
    #[serde(default)]
    unplaced: Option<Unplaced>,
}

impl<'de> Deserialize<'de> for SessionList {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let serialized = SerializedList::deserialize(deserializer)?;
        if serialized.schema != LIST_SCHEMA {
            return Err(serde::de::Error::custom(format!(
                "unsupported schema: {}",
                serialized.schema
            )));
        }
        Ok(Self {
            schema: LIST_SCHEMA,
            sort: serialized.sort,
            full_search: serialized.full_search,
            activity: serialized.activity,
            sessions: serialized.sessions,
            artifacts: serialized.artifacts,
            unavailable: serialized.unavailable,
            unreadable: serialized.unreadable,
            unsearched: serialized.unsearched,
            partial_search: serialized.partial_search,
            scanned: serialized.scanned,
            scan_truncated: serialized.scan_truncated,
            unplaced: serialized.unplaced,
        })
    }
}

/// Recorded directories a scoped listing could not place. A session recorded
/// in a removed directory — a deleted per-change worktree, most often — may
/// belong to the project, but nothing left on disk proves which repository it
/// was, so it is excluded and counted rather than guessed at from its path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unplaced {
    /// Distinct directories excluded this way among the inspected candidates.
    pub directories: usize,
    /// The first of them in relevance order; ordering never proves membership.
    pub examples: Vec<std::path::PathBuf>,
}

const MAX_UNPLACED_EXAMPLES: usize = 8;

impl Unplaced {
    pub(crate) fn from_directories(directories: Vec<std::path::PathBuf>) -> Option<Self> {
        (!directories.is_empty()).then(|| Self {
            directories: directories.len(),
            examples: directories
                .into_iter()
                .take(MAX_UNPLACED_EXAMPLES)
                .collect(),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SelectionDiagnostics {
    /// Rows or stores a bounded candidate scan could not read. Unavailable
    /// harnesses stay separate: their absence does not make a readable choice
    /// uncertain.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unreadable: Vec<String>,
    /// Scoped candidates whose recorded directories no longer resolve.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unplaced: Option<Unplaced>,
}

impl SelectionDiagnostics {
    fn from_listed(listed: &Listed) -> Self {
        Self {
            unreadable: listed.unreadable.clone(),
            unplaced: Unplaced::from_directories(listed.unplaced.clone()),
        }
    }

    /// The warning a latest selection carries when the bounded candidate scan
    /// did not establish that its readable choice is the newest activity.
    pub fn latest_warnings(&self, session: &Session) -> Vec<String> {
        let mut warnings = Vec::new();
        if !self.unreadable.is_empty() {
            warnings.push(format!(
                "--latest picked {} session {}, but newer activity may be hidden because unreadable rows or stores were omitted from the bounded candidate scan: {}",
                session.harness(),
                session.id,
                self.unreadable.join("; ")
            ));
        }
        if let Some(unplaced) = &self.unplaced {
            let noun = if unplaced.directories == 1 {
                "directory"
            } else {
                "directories"
            };
            warnings.push(format!(
                "--latest picked {} session {}, but newer activity may be hidden because the bounded scoped scan excluded {} unresolved {noun}; membership cannot be proven",
                session.harness(),
                session.id,
                unplaced.directories
            ));
        }
        warnings
    }
}

#[derive(Debug)]
pub struct ResolvedSession {
    pub backend_index: usize,
    pub session: Session,
    pub diagnostics: SelectionDiagnostics,
}

/// Where a command looks: one project, or every session on the machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Where<'a> {
    /// The project containing the current directory.
    Here,
    /// The project containing a named path.
    Project(&'a Path),
    #[default]
    Global,
}

impl Where<'_> {
    pub fn resolve(&self) -> Result<Option<Scope>> {
        match self {
            Self::Here => Scope::here().map(Some),
            Self::Project(path) => Scope::at(path).map(Some),
            Self::Global => Ok(None),
        }
    }
}

pub fn list(harness: Option<&str>, within: Where, limit: Option<usize>) -> Result<SessionList> {
    list_with_filters(harness, within, limit, None, None)
}

pub fn list_with_filters(
    harness: Option<&str>,
    within: Where,
    limit: Option<usize>,
    model: Option<&str>,
    directory: Option<&str>,
) -> Result<SessionList> {
    list_with_filters_and_search(harness, within, limit, model, directory, None)
}

pub fn list_with_filters_and_search(
    harness: Option<&str>,
    within: Where,
    limit: Option<usize>,
    model: Option<&str>,
    directory: Option<&str>,
    search: Option<&str>,
) -> Result<SessionList> {
    list_with_options(
        harness,
        within,
        limit,
        ListFilters {
            model,
            directory,
            search,
            ..ListFilters::default()
        },
        ListSort::Newest,
    )
}

pub fn list_with_options(
    harness: Option<&str>,
    within: Where,
    limit: Option<usize>,
    filters: ListFilters<'_>,
    sort: ListSort,
) -> Result<SessionList> {
    let scope = within.resolve()?;
    list_with_backends_options(
        &backend::backends(),
        harness,
        scope.as_ref(),
        limit.unwrap_or(DEFAULT_LIST_LIMIT),
        &filters,
        sort,
    )
}

pub fn list_with_backends(
    backends: &[Box<dyn Backend>],
    harness: Option<&str>,
    scope: Option<&Scope>,
    limit: usize,
) -> Result<SessionList> {
    list_with_backends_options(
        backends,
        harness,
        scope,
        limit,
        &ListFilters::default(),
        ListSort::Newest,
    )
}

pub fn list_with_backends_filtered(
    backends: &[Box<dyn Backend>],
    harness: Option<&str>,
    scope: Option<&Scope>,
    limit: usize,
    model: Option<&str>,
    directory: Option<&str>,
) -> Result<SessionList> {
    list_with_backends_options(
        backends,
        harness,
        scope,
        limit,
        &ListFilters {
            model,
            directory,
            ..ListFilters::default()
        },
        ListSort::Newest,
    )
}

pub fn list_with_backends_filtered_and_search(
    backends: &[Box<dyn Backend>],
    harness: Option<&str>,
    scope: Option<&Scope>,
    limit: usize,
    model: Option<&str>,
    directory: Option<&str>,
    search: Option<&str>,
) -> Result<SessionList> {
    list_with_backends_options(
        backends,
        harness,
        scope,
        limit,
        &ListFilters {
            model,
            directory,
            search,
            ..ListFilters::default()
        },
        ListSort::Newest,
    )
}

pub fn list_with_backends_options(
    backends: &[Box<dyn Backend>],
    harness: Option<&str>,
    scope: Option<&Scope>,
    limit: usize,
    filters: &ListFilters<'_>,
    sort: ListSort,
) -> Result<SessionList> {
    let listed = list_scoped(backends, harness, scope, limit, filters, sort)?;
    Ok(SessionList {
        schema: LIST_SCHEMA,
        full_search: None,
        sort,
        activity: (filters.since.is_some() || filters.until.is_some()).then_some(ActivityWindow {
            since: filters.since,
            until: filters.until,
        }),
        sessions: listed.sessions,
        artifacts: listed.artifacts,
        unavailable: listed.unavailable,
        unreadable: listed.unreadable,
        unsearched: listed.unsearched,
        partial_search: listed.partial_search,
        scanned: listed.scanned,
        scan_truncated: listed.scan_truncated,
        unplaced: Unplaced::from_directories(listed.unplaced),
    })
}

pub(crate) struct Listed {
    pub(crate) sessions: Vec<Session>,
    pub(crate) artifacts: Vec<crate::content::ArtifactReference>,
    /// Which backend each session came from, positionally — kept so a
    /// selection can go straight to its transcript without resolving the id
    /// against every store again.
    pub(crate) origins: Vec<usize>,
    pub(crate) unavailable: Vec<String>,
    pub(crate) unreadable: Vec<String>,
    pub(crate) unsearched: Vec<String>,
    pub(crate) partial_search: Vec<String>,
    pub(crate) scanned: usize,
    pub(crate) scan_truncated: bool,
    /// Recorded directories the scope excluded because they no longer resolve.
    pub(crate) unplaced: Vec<std::path::PathBuf>,
}

pub(crate) fn list_scoped(
    backends: &[Box<dyn Backend>],
    harness: Option<&str>,
    scope: Option<&Scope>,
    limit: usize,
    filters: &ListFilters<'_>,
    sort: ListSort,
) -> Result<Listed> {
    if let Some(harness) = harness {
        if !backends.iter().any(|backend| backend.harness() == harness) {
            return Err(anyhow!("unknown harness: {harness}"));
        }
    }

    if filters
        .since
        .zip(filters.until)
        .is_some_and(|(since, until)| since >= until)
    {
        return Err(anyhow!("activity window requires since before until"));
    }

    // Content search is a filter, so the backend must inspect candidates until
    // it has found the requested result set rather than spending the limit on
    // sessions whose recent turns do not match. A backend walks its store
    // newest first, so the oldest sessions are known only once every candidate
    // has been seen: an oldest-first listing likewise inspects them all and
    // applies the limit after the sort.
    let candidate_limit = if (filters.search.is_some() || sort == ListSort::Oldest) && limit > 0 {
        usize::MAX
    } else {
        limit
    };
    let mut query = Query::scoped_with_filters(
        scope,
        candidate_limit,
        if scope.is_some() {
            SCAN_CEILING
        } else {
            usize::MAX
        },
        backend::QueryFilters {
            model: filters.model,
            launch: filters.launch,
            directory: filters.directory,
            since: filters.since,
            until: filters.until,
            native_ids: filters.native_ids,
        },
    );
    query.sort = sort;
    let mut found: Vec<(Session, usize)> = Vec::new();
    let mut precedence = SharedStorePrecedence::default();
    // The earliest store of each harness whose stores answer the same ids
    // that could not be listed at all, and the name its diagnostics use.
    let mut failed_stores = HashMap::<&'static str, String>::new();
    let mut available_harnesses = HashSet::new();
    let mut unavailable_harnesses = Vec::new();
    let mut unreadable_sessions = Vec::new();
    let mut unsearched_sessions = Vec::new();
    let mut partial_search = Vec::new();
    let mut artifacts = Vec::new();
    let mut scanned = 0;
    let mut scan_truncated = false;
    let mut selected_harness_counts = HashMap::<String, usize>::new();
    if filters.search.is_some() {
        for backend in backends.iter().filter(|backend| {
            harness.is_none_or(|name| backend.harness() == name)
                && backend.available()
                && backend.shares_session_ids()
        }) {
            *selected_harness_counts
                .entry(backend.harness().to_owned())
                .or_default() += 1;
        }
    }
    let selected: Vec<(usize, &dyn Backend)> = backends
        .iter()
        .enumerate()
        .filter(|(_, backend)| harness.is_none_or(|name| backend.harness() == name))
        .map(|(index, backend)| (index, backend.as_ref()))
        .collect();
    // Some harnesses expose the same session through more than one
    // projection. Search obeys the same first-source rule as resolution: a
    // later projection cannot turn an earlier projection's non-match into a
    // match for the same global id, so such a backend is also listed
    // unsearched. The stores are read at once; what they hold is merged in
    // the backends' order.
    let reads = parallel::map(&selected, |(_, backend)| {
        if !backend.available() {
            return None;
        }
        let projections = (filters.search.is_some()
            && backend.shares_session_ids()
            && selected_harness_counts
                .get(backend.harness())
                .is_some_and(|count| *count > 1))
        .then(|| backend.list(&query));
        let listing = if let Some(needle) = filters.search {
            backend.list_with_search(
                &query,
                needle,
                filters.search_turns.unwrap_or(LIST_SEARCH_TAIL),
            )
        } else {
            backend.list(&query)
        };
        Some((projections, listing))
    });
    for ((index, backend), read) in selected.into_iter().zip(reads) {
        let Some((projections, listing)) = read else {
            unavailable_harnesses.push(backend.harness());
            continue;
        };
        if let Some(projections) = projections {
            match projections {
                Ok(listing) => {
                    if listing.scan_truncated
                        || !listing.unavailable.is_empty()
                        || !listing.unavailable_ids.is_empty()
                    {
                        let detail = if listing.unavailable.is_empty() {
                            "candidate listing stopped before coverage was complete".to_owned()
                        } else {
                            listing.unavailable.join("; ")
                        };
                        unsearched_sessions.push(format!(
                            "{} search could not reconcile duplicate projections: {detail}",
                            backend.harness()
                        ));
                    }
                    for session in &listing.sessions {
                        precedence.record_listed(
                            backend.harness(),
                            backend.shares_session_ids(),
                            index,
                            &session.id,
                        );
                    }
                    for id in &listing.unavailable_ids {
                        precedence.record_unreadable(
                            backend.harness(),
                            backend.shares_session_ids(),
                            index,
                            id,
                        );
                    }
                }
                Err(error) => {
                    unsearched_sessions.push(format!(
                        "{} search could not reconcile duplicate projections: {error:#}",
                        backend.harness()
                    ));
                    precedence.record_store_failure(
                        backend.harness(),
                        backend.shares_session_ids(),
                        index,
                    );
                }
            }
        }
        match listing {
            Ok(Listing {
                sessions,
                artifacts: discovered_artifacts,
                unavailable,
                unavailable_ids,
                unsearched,
                partial_search: partial,
                scanned: inspected,
                scan_truncated: truncated,
            }) => {
                available_harnesses.insert(backend.harness().to_owned());
                for id in &unavailable_ids {
                    precedence.record_unreadable(
                        backend.harness(),
                        backend.shares_session_ids(),
                        index,
                        id,
                    );
                }
                unreadable_sessions.extend(unavailable);
                unsearched_sessions.extend(unsearched);
                partial_search.extend(partial);
                scanned += inspected;
                scan_truncated |= truncated;
                found.extend(sessions.into_iter().map(|session| (session, index)));
                artifacts.extend(discovered_artifacts);
            }
            Err(error) => {
                if backend.harness() == "input" {
                    return Err(error);
                }
                if filters.search.is_some() {
                    unsearched_sessions
                        .push(format!("{} search failed: {error:#}", backend.harness()));
                }
                if backend.shares_session_ids() {
                    let store = backend
                        .store()
                        .unwrap_or_else(|| backend.harness().to_owned());
                    unreadable_sessions.push(format!(
                        "{} store {store} could not be listed: {error:#}",
                        backend.harness()
                    ));
                    precedence.record_store_failure(backend.harness(), true, index);
                    failed_stores.entry(backend.harness()).or_insert(store);
                }
                unavailable_harnesses.push(backend.harness());
            }
        }
    }
    // Stable OpenCode and opencode2 can expose the same global session id from
    // different projections. The first store wins, preserving one session row
    // and its transcript origin instead of inventing ambiguity, and a session
    // it reported unreadable stays unreadable rather than being listed from
    // the later store's projection of it.
    let mut withheld = HashMap::<&'static str, usize>::new();
    found.retain(|(session, origin)| {
        let backend = backends[*origin].as_ref();
        let behind_failure = precedence.has_prior_store_failure(
            backend.harness(),
            backend.shares_session_ids(),
            *origin,
        );
        if behind_failure {
            *withheld.entry(backend.harness()).or_default() += 1;
            return false;
        }
        precedence.admits(
            backend.harness(),
            backend.shares_session_ids(),
            *origin,
            &session.id,
        )
    });
    for (harness, store) in &failed_stores {
        if let Some(count) = withheld.get(harness) {
            let noun = if *count == 1 { "session" } else { "sessions" };
            unreadable_sessions.push(format!(
                "{harness}: withheld {count} {noun} another store listed, because {store} may hold them and could not be read"
            ));
        }
    }
    // Independent stores of the same harness (`shares_session_ids() == false`)
    // must not emit colliding `(harness, id)` rows across distinct backends.
    // Multiple occurrences from a single backend (such as supplied inputs
    // disambiguated by `occurrence`) stay intact.
    let mut non_shared_stores =
        HashMap::<(&'static str, String), std::collections::BTreeMap<usize, String>>::new();
    for (session, origin) in &found {
        let backend = backends[*origin].as_ref();
        if backend.shares_session_ids() {
            continue;
        }
        let coordinate = backend
            .store()
            .or_else(|| session.locator().map(str::to_owned))
            .unwrap_or_else(|| format!("{}#{origin}", backend.harness()));
        non_shared_stores
            .entry((backend.harness(), session.id.clone()))
            .or_default()
            .entry(*origin)
            .or_insert(coordinate);
    }
    let mut duplicate_non_shared = HashSet::<(&'static str, String)>::new();
    let mut duplicate_notes = Vec::new();
    for ((harness, id), origins) in non_shared_stores {
        if origins.len() > 1 {
            let mut stores: Vec<String> = origins.into_values().collect();
            stores.sort();
            stores.dedup();
            duplicate_notes.push(format!(
                "{harness} session {id}: ambiguous identity present in multiple stores ({})",
                stores.join(", ")
            ));
            duplicate_non_shared.insert((harness, id));
        }
    }
    if !duplicate_non_shared.is_empty() {
        duplicate_notes.sort();
        unreadable_sessions.extend(duplicate_notes);
        found.retain(|(session, origin)| {
            let backend = backends[*origin].as_ref();
            backend.shares_session_ids()
                || !duplicate_non_shared.contains(&(backend.harness(), session.id.clone()))
        });
    }
    found.sort_by(|(left, _), (right, _)| compare_sessions(left, right, sort));

    // A harness may have more than one installed store, such as stable
    // OpenCode and opencode2. Keep the public limit per harness, not per store.
    let mut returned = HashMap::<String, usize>::new();
    let (sessions, origins) = found
        .into_iter()
        .filter_map(|(session, origin)| {
            let count = returned.entry(session.harness().to_owned()).or_default();
            if *count >= limit {
                return None;
            }
            *count += 1;
            Some((session, origin))
        })
        .unzip();
    let mut unavailable = Vec::new();
    for harness in unavailable_harnesses {
        if available_harnesses.contains(harness) || unavailable.iter().any(|name| name == harness) {
            continue;
        }
        unavailable.push(harness.to_owned());
    }
    Ok(Listed {
        sessions,
        artifacts,
        origins,
        unavailable,
        unreadable: unreadable_sessions,
        unsearched: unsearched_sessions,
        partial_search,
        scanned,
        scan_truncated,
        unplaced: scope.map(Scope::unresolved_ranked).unwrap_or_default(),
    })
}

pub(crate) fn compare_sessions(left: &Session, right: &Session, sort: ListSort) -> Ordering {
    let activity = compare_activity(left.last_activity_at, right.last_activity_at, sort);
    activity
        .then_with(|| left.id.cmp(&right.id))
        .then_with(|| left.harness().cmp(right.harness()))
}

fn compare_activity(
    left: Option<DateTime<Utc>>,
    right: Option<DateTime<Utc>>,
    sort: ListSort,
) -> Ordering {
    match (left, right, sort) {
        (Some(left), Some(right), ListSort::Newest) => right.cmp(&left),
        (Some(left), Some(right), ListSort::Oldest) => left.cmp(&right),
        (Some(_), None, ListSort::Newest) => Ordering::Less,
        (None, Some(_), ListSort::Newest) => Ordering::Greater,
        (Some(_), None, ListSort::Oldest) => Ordering::Less,
        (None, Some(_), ListSort::Oldest) => Ordering::Greater,
        (None, None, _) => Ordering::Equal,
    }
}

/// The most recent session in scope, with the sessions named in `exclude`
/// passed over.
///
/// Excluding is the caller's job because it is the only party that can do it.
/// An agent asking this question from inside its own live session is usually
/// the newest session in scope, and nothing observable in a store separates
/// "the session asking" from "the session that just died" — two stores can be
/// identical and differ only in who invoked. So the tool reports the latest
/// and takes the caller's word for what to skip, rather than inferring it from
/// recency and silently discarding the crash it exists to recover.
///
/// "Most recent" is judged over the newest [`LATEST_WINDOW`] candidates each
/// store offers, and settled among them by recorded activity. What "newest"
/// means before that is the store's own answer, not this one's: file
/// modification time for the file-backed harnesses, and the API's ordering
/// within a single page for opencode. Establishing it independently would mean
/// reading every session, which the bounded-read invariant rules out — so a
/// transcript whose file time was disturbed by a restore or a copy, or an
/// opencode session sitting beyond the page the API returns, can fall outside
/// the window. A listing reports the page bound through `scan_truncated`;
/// `list` plus an explicit id remains exact.
pub fn latest_with_backends(
    backends: &[Box<dyn Backend>],
    harness: Option<&str>,
    scope: Option<&Scope>,
    exclude: &[String],
) -> Result<ResolvedSession> {
    // A store is walked in modification order, which is a proxy for recency
    // and not the same as it: a transcript restored or touched after a newer
    // one sorts ahead of it. Taking a small window and choosing by recorded
    // activity costs a few extra parses and removes that skew.
    let filters = ListFilters::default();
    let listed = list_scoped(
        backends,
        harness,
        scope,
        exclude.len() + LATEST_WINDOW,
        &filters,
        ListSort::Newest,
    )?;
    let scoped = if scope.is_some() {
        "in this project"
    } else {
        "on this machine"
    };
    if listed
        .sessions
        .iter()
        .any(|session| session.last_activity_at.is_none())
    {
        anyhow::bail!(
            "--latest cannot choose the newest session {scoped}: at least one candidate has no recorded activity timestamp"
        );
    }
    let diagnostics = SelectionDiagnostics::from_listed(&listed);
    listed
        .sessions
        .into_iter()
        .zip(listed.origins)
        .filter(|(session, _)| !exclude.contains(&session.id))
        .max_by(
            |(left, _), (right, _)| match (left.last_activity_at, right.last_activity_at) {
                (Some(left), Some(right)) => left.cmp(&right),
                (Some(_), None) => Ordering::Greater,
                (None, Some(_)) => Ordering::Less,
                (None, None) => Ordering::Equal,
            },
        )
        .map(|(session, backend_index)| ResolvedSession {
            backend_index,
            session,
            diagnostics: diagnostics.clone(),
        })
        .ok_or_else(|| {
            let mut message = format!("no session was found {scoped}");
            if listed.scan_truncated {
                message.push_str(" (the search stopped before every candidate had been inspected)");
            }
            if !listed.unavailable.is_empty() {
                message.push_str(&format!("; unavailable: {}", listed.unavailable.join(", ")));
            }
            anyhow!(message)
        })
}

pub fn resolve_session(
    backends: &[Box<dyn Backend>],
    query: &str,
) -> std::result::Result<ResolvedSession, ResolveError> {
    resolve_session_from_indices(backends, query, &(0..backends.len()).collect::<Vec<_>>())
}

/// Resolve a session another session names, as a join over the backends'
/// read context: a missing relative walks no store again.
fn resolve_session_scoped(
    backends: &[Box<dyn Backend>],
    query: &str,
    harness: Option<&str>,
) -> Result<ResolvedSession> {
    if let Some(harness) = harness {
        if !backends.iter().any(|backend| backend.harness() == harness) {
            return Err(anyhow!("unknown harness: {harness}"));
        }
    }
    let indices = backends
        .iter()
        .enumerate()
        .filter(|(_, backend)| harness.is_none_or(|harness| backend.harness() == harness))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    Ok(resolve_session_from_indices(backends, query, &indices)?)
}

fn resolve_session_from_indices(
    backends: &[Box<dyn Backend>],
    query: &str,
    indices: &[usize],
) -> std::result::Result<ResolvedSession, ResolveError> {
    resolve_from_sources(backends, query, indices, false)
}

fn resolve_from_sources(
    backends: &[Box<dyn Backend>],
    query: &str,
    indices: &[usize],
    relative: bool,
) -> std::result::Result<ResolvedSession, ResolveError> {
    let sources = indices
        .iter()
        .map(|&index| BackendIdentitySource {
            backend: backends[index].as_ref(),
            relative,
        })
        .collect::<Vec<_>>();
    let sources = sources
        .iter()
        .map(|source| source as &dyn IdentitySource<Session>)
        .collect::<Vec<_>>();
    let resolved = resolve_with_sources(&sources, query)?;
    Ok(ResolvedSession {
        backend_index: indices[resolved.source_index],
        session: resolved.record,
        diagnostics: SelectionDiagnostics::default(),
    })
}

/// Capture reports describe custody of the native recording, not whether a
/// caller saved an export. This reader owns no recording snapshots.
#[derive(Clone, Debug, serde::Serialize)]
pub struct CaptureReport {
    pub schema: &'static str,
    pub session: String,
    pub harness: String,
    pub store_path_class: &'static str,
    pub state: &'static str,
}

pub fn capture(selection: Selection<'_>) -> Result<CaptureReport> {
    capture_with_backends(&backend::backends(), selection)
}

pub fn capture_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection<'_>,
) -> Result<CaptureReport> {
    let resolved = selection.resolve(backends)?;
    let session = resolved.session;
    if session.source.kind == model::SourceKind::SuppliedExport {
        anyhow::bail!("capture state is available only for native recordings");
    }
    let store_path_class = match session.harness() {
        "antigravity" if session.source.representation == "antigravity-cli-transcript" => {
            "antigravity-cli-transcript"
        }
        "antigravity" => "antigravity-acp-transcript",
        "claude" => "claude-project-jsonl",
        "codex" => "codex-session-jsonl",
        "pi" => "pi-session-jsonl",
        "opencode"
            if session
                .locator()
                .is_some_and(|locator| locator.contains(":/api/session/")) =>
        {
            "opencode-api"
        }
        "opencode" => "opencode-database",
        _ => "harness-store",
    };
    let harness = session.harness().to_owned();
    Ok(CaptureReport {
        schema: "tapes-capture/2",
        session: session.id,
        harness,
        store_path_class,
        state: if session.source.kind == model::SourceKind::ExplicitNativeStore {
            "caller-selected-native-store"
        } else {
            "unpinned"
        },
    })
}

/// Select one session by ID, exact recorded title, or latest activity in scope.
#[derive(Clone, Debug)]
pub enum Selection<'a> {
    Id(&'a str),
    IdInHarness {
        id: &'a str,
        harness: &'a str,
    },
    Occurrence(&'a str),
    Title {
        title: &'a str,
        within: Where<'a>,
        harness: Option<&'a str>,
    },
    Latest {
        within: Where<'a>,
        harness: Option<&'a str>,
        exclude: &'a [String],
    },
}

impl Selection<'_> {
    fn resolve(&self, backends: &[Box<dyn Backend>]) -> Result<ResolvedSession> {
        match self {
            Self::Id(id) => Ok(resolve_session(backends, id)?),
            Self::IdInHarness { id, harness } => {
                resolve_session_scoped(backends, id, Some(harness))
            }
            Self::Occurrence(occurrence) => {
                let mut matches = Vec::new();
                let mut failures = Vec::new();
                for (backend_index, backend) in backends.iter().enumerate() {
                    match backend.locate_occurrence(occurrence) {
                        Ok(Some(session)) => matches.push(ResolvedSession {
                            backend_index,
                            session,
                            diagnostics: SelectionDiagnostics::default(),
                        }),
                        Ok(None) => {}
                        Err(error) => {
                            failures.push((backend.harness().to_owned(), format!("{error:#}")))
                        }
                    }
                }
                match matches.len() {
                    1 => Ok(matches.pop().expect("one occurrence match")),
                    0 if !failures.is_empty() => Err(anyhow!(
                        "occurrence {occurrence} could not be resolved: {}",
                        failures
                            .into_iter()
                            .map(|(backend, error)| format!("{backend}: {error}"))
                            .collect::<Vec<_>>()
                            .join("; ")
                    )),
                    0 => Err(anyhow!("occurrence {occurrence} was not found")),
                    _ => Err(anyhow!("occurrence {occurrence} is ambiguous")),
                }
            }
            Self::Title {
                title,
                within,
                harness,
            } => {
                let scope = within.resolve()?;
                title::resolve(backends, title, *harness, scope.as_ref())
            }
            Self::Latest {
                within,
                harness,
                exclude,
            } => {
                let scope = within.resolve()?;
                latest_with_backends(backends, *harness, scope.as_ref(), exclude)
            }
        }
    }
}

/// Resolve a selection's degraded latest warning without opening its
/// transcript. Non-latest selections have no candidate-scan warning.
pub fn selection_warnings_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
) -> Result<Vec<String>> {
    let resolved = selection.resolve(backends)?;
    Ok(resolved.diagnostics.latest_warnings(&resolved.session))
}

pub fn show(selection: Selection, tail: Option<usize>) -> Result<Transcript> {
    show_with_backends(&backend::backends(), selection, tail.unwrap_or(100))
}

/// One session's usage. The read uses the export-shaped window, so the turn
/// counts are the whole bounded read's rather than a display window's.
pub fn usage(selection: Selection) -> Result<usage::UsageView> {
    usage_with_backends(&backend::backends(), selection)
}

pub fn usage_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
) -> Result<usage::UsageView> {
    let resolved = selection.resolve(backends)?;
    let backend = backends[resolved.backend_index].as_ref();
    let mut transcript = declared_transcript(backend, &resolved.session, EXPORT_TAIL)?;
    transcript
        .notes
        .extend(resolved.diagnostics.latest_warnings(&resolved.session));
    declare_session_launch_marker(backend, &mut transcript.session);
    Ok(usage::usage(&transcript))
}

/// Read one session's usage with optional bounded observation rows or event
/// keys. The bounded form replays the transcript's own source evidence; the
/// full form pins the identity pass to the first streamed read. A backend
/// that does not expose the requested identities refuses that opt-in request.
pub fn usage_with_options_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
    options: usage::UsageOptions,
) -> Result<usage::UsageView> {
    if options.series.is_some() && options.event_keys.is_some() {
        anyhow::bail!("usage observations and consumption event keys are separate read options");
    }
    if let Some(keys) = options.event_keys {
        if !(1..=10_000).contains(&keys.limit) {
            anyhow::bail!("consumption event keys must be between 1 and 10000");
        }
    }
    if let Some(series) = options.series {
        if !(1..=10_000).contains(&series.limit) {
            anyhow::bail!("usage observation rows must be between 1 and 10000");
        }
    }
    let resolved = selection.resolve(backends)?;
    let backend = &backends[resolved.backend_index];
    if options.full {
        let mut turns = usage::TurnTally::default();
        let read = backend.stream_transcript(&resolved.session, None, &mut |turn| {
            turns.add(&turn);
            Ok(())
        })?;
        let read_evidence = read.read_evidence(resolved.session.source.producer.clone());
        let observations = options
            .series
            .map(|series| {
                backend.usage_observations(&resolved.session, Some(&read_evidence), series)
            })
            .transpose()?;
        let mut session = observations
            .as_ref()
            .map(|observations| observations.session.clone())
            .map_or_else(|| backend.stream_session(&resolved.session, &read), Ok)?;
        declare_session_launch_marker(backend.as_ref(), &mut session);
        let mut view = usage::streamed(&session, turns, &read);
        view.notes
            .extend(resolved.diagnostics.latest_warnings(&resolved.session));
        view.series = observations.map(|observations| observations.series);
        if options.reconcile {
            view.reconciliation =
                Some(backend.usage_reconciliation_after(&resolved.session, &read)?);
            explain_by_family(backend.as_ref(), &session, &mut view);
        }
        view.consumption_event_keys = options
            .event_keys
            .map(|keys| backend.consumption_event_keys(&session, Some(&read_evidence), keys))
            .transpose()?;
        Ok(view)
    } else {
        let mut transcript = declared_transcript(backend.as_ref(), &resolved.session, EXPORT_TAIL)?;
        transcript
            .notes
            .extend(resolved.diagnostics.latest_warnings(&resolved.session));
        let observations = options
            .series
            .map(|series| {
                backend.usage_observations(&transcript.session, transcript.read.as_ref(), series)
            })
            .transpose()?;
        if let Some(observations) = &observations {
            transcript.session = observations.session.clone();
        }
        declare_session_launch_marker(backend.as_ref(), &mut transcript.session);
        let mut view = usage::usage(&transcript);
        view.series = observations.map(|observations| observations.series);
        if options.reconcile {
            view.reconciliation = Some(backend.usage_reconciliation(&transcript.session)?);
            explain_by_family(backend.as_ref(), &transcript.session, &mut view);
        }
        view.consumption_event_keys = options
            .event_keys
            .map(|keys| {
                backend.consumption_event_keys(&transcript.session, transcript.read.as_ref(), keys)
            })
            .transpose()?;
        Ok(view)
    }
}

/// Measure the part of `session`'s recorded total that no request explains
/// against its whole family: its own requests and every child recording's,
/// each child read whole. A child that cannot be read leaves the family's
/// requests unknown, so the part is withheld with a note.
fn explain_by_family(backend: &dyn Backend, session: &Session, view: &mut usage::UsageView) {
    let Some(chain) = session
        .usage_detail
        .as_ref()
        .filter(|detail| detail.unexplained.is_some())
        .and_then(|detail| detail.recorded_chain.as_ref())
    else {
        return;
    };
    let (children, mut failures) = backend.window_children(session);
    let mut requests = Vec::new();
    for child in &children {
        let read = backend
            .stream_transcript(child, None, &mut |_| Ok(()))
            .and_then(|read| backend.stream_session(child, &read));
        match read {
            Ok(whole) => match whole.usage_detail.and_then(|detail| detail.timed_requests) {
                Some(timed) => requests.extend(timed),
                None if whole.tokens.is_some() => {
                    failures.push(format!("{}: requests past the family bound", child.id));
                }
                None => {}
            },
            Err(error) => failures.push(format!("{}: {error:#}", child.id)),
        }
    }
    if failures.is_empty() && requests.len() <= unexplained::MAX_FAMILY_REQUESTS {
        view.unexplained = chain.accrual(Some(&requests)).whole();
    } else {
        view.unexplained = None;
        view.notes.push(format!(
            "The part of the recorded total no request explains is withheld: the requests of \
             {} child recordings are not all known, unreadable or past the family bound of \
             {} requests.",
            failures.len().max(1),
            unexplained::MAX_FAMILY_REQUESTS
        ));
    }
}

/// One session's usage over its whole recording. Turn counts and the content
/// inventory fold each turn as it streams, and the session's counters are
/// folded from every record up to the length the turn read observed, so both
/// cover the same recording.
pub fn usage_full_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
) -> Result<usage::UsageView> {
    let resolved = selection.resolve(backends)?;
    let backend = &backends[resolved.backend_index];
    let mut turns = usage::TurnTally::default();
    let mut read = backend.stream_transcript(&resolved.session, None, &mut |turn| {
        turns.add(&turn);
        Ok(())
    })?;
    read.notes
        .extend(resolved.diagnostics.latest_warnings(&resolved.session));
    let mut session = backend.stream_session(&resolved.session, &read)?;
    declare_session_launch_marker(backend.as_ref(), &mut session);
    Ok(usage::streamed(&session, turns, &read))
}

/// Several spans of one session's whole recording, answered in one pass: a
/// figure per span, the remainder no span holds, and the whole session in the
/// spans' basis. The read is the one `usage_full_with_backends` streams.
pub fn usage_spans_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
    spans: &[span::SpanBounds],
) -> Result<usage::SpanUsage> {
    let resolved = selection.resolve(backends)?;
    let backend = &backends[resolved.backend_index];
    let mut turns = usage::TurnTally::default();
    let mut read = backend.stream_transcript(&resolved.session, None, &mut |turn| {
        turns.add(&turn);
        Ok(())
    })?;
    read.notes
        .extend(resolved.diagnostics.latest_warnings(&resolved.session));
    let figures = backend
        .stream_spans(&resolved.session, &read, spans)?
        .billed_as_whole();
    Ok(usage::spans(&figures, &turns, &read))
}

/// Every relative one session's whole recording names, read record by record.
pub fn lineage_full_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
) -> Result<lineage::LineageView> {
    let resolved = selection.resolve(backends)?;
    let read = backends[resolved.backend_index].stream_lineage(&resolved.session)?;
    let mut view = lineage::view(&resolved.session, read);
    view.notes
        .extend(resolved.diagnostics.latest_warnings(&resolved.session));
    Ok(view)
}

/// One session's recorded relatives. Ordinary child sessions are read under
/// their own IDs. Claude plugin-steered completion uses the child's bounded
/// ending; failed enumeration or required ending reads propagate to the caller.
pub fn lineage(selection: Selection) -> Result<lineage::LineageView> {
    lineage_with_backends(&backend::backends(), selection)
}

pub fn lineage_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
) -> Result<lineage::LineageView> {
    let resolved = selection.resolve(backends)?;
    let read = backends[resolved.backend_index].lineage(&resolved.session)?;
    let mut view = lineage::view(&resolved.session, read);
    view.notes
        .extend(resolved.diagnostics.latest_warnings(&resolved.session));
    Ok(view)
}

/// One session's counted facts. The transcript read uses the export-shaped
/// window, and the relatives are counted from the same reference read
/// `lineage` answers with; child turns are excluded from parent totals.
pub fn stats(selection: Selection) -> Result<stats::StatsView> {
    stats_with_backends(&backend::backends(), selection)
}

pub fn stats_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
) -> Result<stats::StatsView> {
    stats_with_backends_and_idle(backends, selection, stats::DEFAULT_IDLE_MS)
}

pub fn stats_with_backends_and_idle(
    backends: &[Box<dyn Backend>],
    selection: Selection,
    idle: i64,
) -> Result<stats::StatsView> {
    stats_priced_with_backends(backends, selection, idle, None)
}

/// As [`stats_with_backends_and_idle`], the usage priced under `prices` as
/// a usage answer is.
pub fn stats_priced_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
    idle: i64,
    prices: Option<&pricing::PriceTable>,
) -> Result<stats::StatsView> {
    let resolved = selection.resolve(backends)?;
    let backend = backends[resolved.backend_index].as_ref();
    let mut transcript = declared_transcript(backend, &resolved.session, EXPORT_TAIL)?;
    transcript
        .notes
        .extend(resolved.diagnostics.latest_warnings(&resolved.session));
    let lineage = backend.lineage(&resolved.session)?;
    Ok(stats::Counted::bounded_with_idle(transcript, idle)
        .priced(prices)
        .view(&lineage))
}

/// One session's counted facts over its whole recording, streamed twice so
/// tool events pair without holding the file, with the relatives every record
/// names.
pub fn stats_full_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
) -> Result<stats::StatsView> {
    stats_full_with_backends_and_idle(backends, selection, stats::DEFAULT_IDLE_MS)
}

pub fn stats_full_with_backends_and_idle(
    backends: &[Box<dyn Backend>],
    selection: Selection,
    idle: i64,
) -> Result<stats::StatsView> {
    stats_full_priced_with_backends(backends, selection, idle, None)
}

/// As [`stats_full_with_backends_and_idle`], the usage priced under
/// `prices` as a usage answer is.
pub fn stats_full_priced_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
    idle: i64,
    prices: Option<&pricing::PriceTable>,
) -> Result<stats::StatsView> {
    let resolved = selection.resolve(backends)?;
    let backend = backends[resolved.backend_index].as_ref();
    let counted = stats::Counted::whole_with_idle(backend, &resolved.session, idle)?.priced(prices);
    let lineage = backend.stream_lineage(&resolved.session)?;
    let mut view = counted.view(&lineage);
    view.notes
        .extend(resolved.diagnostics.latest_warnings(&resolved.session));
    Ok(view)
}

/// What a continuation of one session needs from its recording. The read is
/// export-shaped, so tool pairing sees every call and its result; `tail`
/// bounds the rendered exchange alone.
pub fn brief(selection: Selection, tail: Option<usize>) -> Result<brief::Brief> {
    brief_with_backends(
        &backend::backends(),
        selection,
        tail.unwrap_or(brief::DEFAULT_BRIEF_TAIL),
    )
}

pub fn brief_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
    tail: usize,
) -> Result<brief::Brief> {
    brief_priced_with_backends(backends, selection, tail, None)
}

/// As [`brief_with_backends`], the usage priced under `prices` as a usage
/// answer is.
pub fn brief_priced_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
    tail: usize,
    prices: Option<&pricing::PriceTable>,
) -> Result<brief::Brief> {
    let resolved = selection.resolve(backends)?;
    let mut transcript =
        backends[resolved.backend_index].transcript(&resolved.session, EXPORT_TAIL)?;
    transcript
        .notes
        .extend(resolved.diagnostics.latest_warnings(&resolved.session));
    let lineage = backends[resolved.backend_index].lineage(&resolved.session);
    Ok(brief::brief_priced(transcript, lineage, tail, prices))
}

pub fn events(selection: Selection, tail: Option<usize>) -> Result<event::EventTranscript> {
    events_with_backends(&backend::backends(), selection, tail.unwrap_or(EXPORT_TAIL))
}

pub fn events_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
    tail: usize,
) -> Result<event::EventTranscript> {
    events_with_options_with_backends(backends, selection, tail, event::EventOptions::default())
}

/// Project one session's events with the caller's options: `full_arguments`
/// publishes each tool call's complete recorded arguments rather than the
/// bounded prefix.
pub fn events_with_options_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
    tail: usize,
    options: event::EventOptions,
) -> Result<event::EventTranscript> {
    let resolved = selection.resolve(backends)?;
    let mut events =
        backends[resolved.backend_index].events_with_options(&resolved.session, tail, options)?;
    events
        .notes
        .extend(resolved.diagnostics.latest_warnings(&resolved.session));
    Ok(events)
}

/// Receives a whole-recording event projection as it streams: the session
/// the recording states, then each kept record in recording order, final.
pub trait EventSink {
    fn session(&mut self, session: &Session) -> Result<()>;
    fn record(&mut self, record: event::EventRecord) -> Result<()>;
}

/// What a whole-recording event projection established beside the records it
/// streamed.
pub struct StreamedEvents {
    /// The projection the streamed records belong to, holding every member
    /// but those records.
    pub events: event::EventTranscript,
    pub read: backend::StreamedTranscript,
}

/// Project one session's whole recording into paired tool events, streaming
/// each record `filter` keeps within the newest `tail` turns to `sink`.
///
/// The recording is streamed twice. The first read observes every tool
/// record, counts the turns so the window is known before anything is
/// written, and notes which calls declare a requested program; the second,
/// replaying the first, pairs each record and hands on the kept ones. Memory
/// follows the calls still awaiting a result, never the file. Nothing reaches
/// `sink` before the second read has opened, so a store that cannot replay a
/// read refuses without writing.
pub fn events_full_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
    tail: usize,
    filter: &event::EventFilter<'_>,
    sink: &mut dyn EventSink,
) -> Result<StreamedEvents> {
    events_full_with_options_with_backends(
        backends,
        selection,
        tail,
        filter,
        event::EventOptions::default(),
        sink,
    )
}

/// Stream a whole-recording event projection as `events_full_with_backends`
/// does, honoring the caller's options: `full_arguments` publishes each kept
/// tool call's complete recorded arguments rather than the bounded prefix.
pub fn events_full_with_options_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
    tail: usize,
    filter: &event::EventFilter<'_>,
    options: event::EventOptions,
    sink: &mut dyn EventSink,
) -> Result<StreamedEvents> {
    let resolved = selection.resolve(backends)?;
    let backend = backends[resolved.backend_index].as_ref();
    let mut streamed =
        events_full_for_session(backend, &resolved.session, tail, filter, options, sink)?;
    let warnings = resolved.diagnostics.latest_warnings(&resolved.session);
    streamed.read.notes.extend(warnings.clone());
    streamed.events.notes.extend(warnings);
    Ok(streamed)
}

/// Stream events from the exact session returned by discovery.
pub fn events_full_for_session(
    backend: &dyn Backend,
    session: &Session,
    tail: usize,
    filter: &event::EventFilter<'_>,
    options: event::EventOptions,
    sink: &mut dyn EventSink,
) -> Result<StreamedEvents> {
    events_full_for_session_with(
        backend,
        session,
        tail,
        filter,
        options,
        backend::StreamOptions::default(),
        sink,
    )
}

/// As [`events_full_for_session`], with the first pass streamed as
/// `stream` asks, so the returned read keeps what it asks for.
pub(crate) fn events_full_for_session_with(
    backend: &dyn Backend,
    session: &Session,
    tail: usize,
    filter: &event::EventFilter<'_>,
    options: event::EventOptions,
    stream: backend::StreamOptions,
    sink: &mut dyn EventSink,
) -> Result<StreamedEvents> {
    let mut index = event::PairIndex::default();
    let mut content = content::ContentInventory::default();
    let mut title = None;
    let mut turns = 0;
    // The newest ordinal at which each call id was declared with a requested
    // program and command, so the window can decide which matches it holds.
    let mut declared = HashMap::<String, usize>::new();
    backend.replayable(session)?;
    let read = stream_numbered_with(backend, session, None, stream, &mut |turn| {
        turns += 1;
        content.add(&turn);
        keep_title_turn(&mut title, &turn);
        for record in event::turn_records(&turn) {
            if let Some(call_id) = record
                .event
                .call_id
                .as_ref()
                .filter(|_| filter.selects_call(&record))
            {
                declared.insert(call_id.clone(), record.ordinal);
            }
            index.observe(&record);
        }
        Ok(())
    })?;
    let returned = turns.min(tail);
    let first = turns - returned;
    let selected = declared
        .into_iter()
        .filter_map(|(call_id, ordinal)| (ordinal >= first).then_some(call_id))
        .collect::<HashSet<_>>();
    let session = whole_session(backend, session, &read, &title)?;
    let mut pairing = index.pairing(event::read_was_bounded(&read.source_bounds));
    let mut pairs = event::PairTally::default();
    let mut opened = false;
    stream_numbered(backend, &session, Some(&read), &mut |turn| {
        if !opened {
            sink.session(&session)?;
            opened = true;
        }
        for record in event::turn_records(&turn) {
            let record = pairing.emit(record)?;
            let kept = record.ordinal >= first
                && filter.keeps(&record, |call_id| selected.contains(call_id));
            pairs.add(&record, kept);
            if kept {
                let mut record = record;
                if options.full_arguments {
                    if let Some(arguments) = record.event.arguments.as_mut() {
                        arguments.widen();
                    }
                }
                sink.record(record)?;
            }
        }
        Ok(())
    })?;
    if !opened {
        sink.session(&session)?;
    }
    let commits = pairing.commit_counts();
    let edits = pairing.edit_counts();
    pairing.finish()?;
    let transcript = read.transcript(
        session,
        Vec::new(),
        Truncation::window(returned, turns, tail),
    );
    Ok(StreamedEvents {
        events: event::EventTranscript {
            schema: EVENTS_SCHEMA,
            session: transcript.session,
            events: Vec::new(),
            pairs: pairs.finish(),
            read: transcript.read,
            terminal: transcript.terminal,
            text_tail: transcript.text_tail,
            content: content.into_option(),
            commits,
            edits,
            truncated: transcript.truncated,
            truncation: transcript.truncation,
            notes: transcript.notes,
        },
        read,
    })
}

/// The commits a session made or inspected, from a whole read of its
/// recording: the observations of every result, in recording order, under the
/// per-session cap. Harnesses whose recordings `events --full` cannot stream
/// (OpenCode) refuse.
pub fn session_commits(
    backend: &dyn Backend,
    session: &Session,
) -> Result<commit_observations::SessionCommits> {
    #[derive(Default)]
    struct Collect(Vec<commit_observations::CommitObservation>);
    impl EventSink for Collect {
        fn session(&mut self, _: &Session) -> Result<()> {
            Ok(())
        }
        fn record(&mut self, record: event::EventRecord) -> Result<()> {
            if let Some(commits) = record.commits {
                self.0.extend(commits.observations);
            }
            Ok(())
        }
    }
    let mut sink = Collect::default();
    let streamed = events_full_for_session(
        backend,
        session,
        usize::MAX,
        &event::EventFilter::default(),
        event::EventOptions::default(),
        &mut sink,
    )?;
    Ok(commit_observations::SessionCommits {
        observations: sink.0,
        counts: streamed.events.commits,
    })
}

/// The file edits a session made, from a whole read of its recording: the
/// observations of every result, in recording order, under the per-session
/// caps, with what the caps and the shell calls set aside. Harnesses whose
/// recordings `events --full` cannot stream (OpenCode) refuse.
pub fn session_edits(
    backend: &dyn Backend,
    session: &Session,
) -> Result<edit_observations::SessionEdits> {
    #[derive(Default)]
    struct Collect(Vec<edit_observations::EditObservation>);
    impl EventSink for Collect {
        fn session(&mut self, _: &Session) -> Result<()> {
            Ok(())
        }
        fn record(&mut self, record: event::EventRecord) -> Result<()> {
            if let Some(edits) = record.edits {
                self.0.extend(edits.observations);
            }
            Ok(())
        }
    }
    let mut sink = Collect::default();
    let streamed = events_full_for_session(
        backend,
        session,
        usize::MAX,
        &event::EventFilter::default(),
        event::EventOptions::default(),
        &mut sink,
    )?;
    Ok(edit_observations::SessionEdits {
        observations: sink.0,
        counts: streamed.events.edits,
    })
}

/// Keep the recording's first user turn that yields a derived title, the one
/// turn a whole session's title hint needs from the turns streamed past.
fn keep_title_turn(title: &mut Option<model::Turn>, turn: &model::Turn) {
    if title.is_none()
        && turn.role == model::Role::User
        && model::derive_title(&turn.text).is_some()
    {
        *title = Some(turn.clone());
    }
}

/// The session a whole recording states: counters, accounting, model, and
/// activity folded from every record `read` covered, and the title hint its
/// first user turn yields.
fn whole_session(
    backend: &dyn Backend,
    session: &Session,
    read: &backend::StreamedTranscript,
    title: &Option<model::Turn>,
) -> Result<Session> {
    Ok(backend
        .stream_session(session, read)?
        .with_derived_title(title.as_slice()))
}

pub fn show_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
    tail: usize,
) -> Result<Transcript> {
    let resolved = selection.resolve(backends)?;
    let mut transcript = declared_transcript(
        backends[resolved.backend_index].as_ref(),
        &resolved.session,
        tail,
    )?;
    transcript
        .notes
        .extend(resolved.diagnostics.latest_warnings(&resolved.session));
    Ok(transcript)
}

/// As [`show_with_backends`], deferring any supplied-input `--output-bytes`
/// check so the caller can slice, filter, or cap turn text before enforcing
/// the serialized budget.
pub fn show_unbudgeted_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
    tail: usize,
) -> Result<Transcript> {
    let resolved = selection.resolve(backends)?;
    let mut transcript = declared_transcript_unbudgeted(
        backends[resolved.backend_index].as_ref(),
        &resolved.session,
        tail,
    )?;
    transcript
        .notes
        .extend(resolved.diagnostics.latest_warnings(&resolved.session));
    Ok(transcript)
}

/// A bounded transcript that names the kinds its harness can record.
pub(crate) fn declared_transcript(
    backend: &dyn Backend,
    session: &Session,
    tail: usize,
) -> Result<Transcript> {
    let mut transcript = backend.transcript(session, tail)?;
    transcript.kinds = Some(backend.kinds());
    Ok(transcript)
}

/// As [`declared_transcript`], deferring any supplied-input `--output-bytes`
/// check for callers that project away turn payloads or narrow the transcript.
pub(crate) fn declared_transcript_unbudgeted(
    backend: &dyn Backend,
    session: &Session,
    tail: usize,
) -> Result<Transcript> {
    let mut transcript = backend.transcript_unbudgeted(session, tail)?;
    transcript.kinds = Some(backend.kinds());
    Ok(transcript)
}

/// Receives a whole-recording read as it streams: the resolved session first,
/// then each turn in recording order.
pub trait TurnSink {
    fn session(&mut self, session: &Session) -> Result<()>;
    fn turn(&mut self, turn: model::Turn) -> Result<()>;
}

/// Read one session's whole recording, streaming its turns to `sink` with
/// ordinals counted from the recording's first turn.
pub fn show_full_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
    sink: &mut dyn TurnSink,
) -> Result<backend::StreamedTranscript> {
    let resolved = selection.resolve(backends)?;
    sink.session(&resolved.session)?;
    let mut read = stream_numbered(
        backends[resolved.backend_index].as_ref(),
        &resolved.session,
        None,
        &mut |turn| sink.turn(turn),
    )?;
    read.notes
        .extend(resolved.diagnostics.latest_warnings(&resolved.session));
    Ok(read)
}

/// Stream a whole recording with ordinals counted from its first turn.
pub(crate) fn stream_numbered(
    backend: &dyn Backend,
    session: &Session,
    replay: Option<&backend::StreamedTranscript>,
    turn: &mut dyn FnMut(model::Turn) -> Result<()>,
) -> Result<backend::StreamedTranscript> {
    stream_numbered_with(
        backend,
        session,
        replay,
        backend::StreamOptions::default(),
        turn,
    )
}

/// As [`stream_numbered`], streamed as `options` asks.
pub(crate) fn stream_numbered_with(
    backend: &dyn Backend,
    session: &Session,
    replay: Option<&backend::StreamedTranscript>,
    options: backend::StreamOptions,
    turn: &mut dyn FnMut(model::Turn) -> Result<()>,
) -> Result<backend::StreamedTranscript> {
    let mut ordinal = 0;
    let mut numbered = |mut streamed: model::Turn| {
        streamed.ordinal = ordinal;
        ordinal += 1;
        turn(streamed)
    };
    let mut read = if options.timeline {
        backend.stream_transcript_with(session, replay, options, &mut numbered)?
    } else {
        backend.stream_transcript(session, replay, &mut numbered)?
    };
    read.kinds = Some(backend.kinds());
    Ok(read)
}

/// How much of a recording an export reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExportRead {
    /// The bounded read `show` takes, every turn it reaches.
    #[default]
    Bounded,
    /// The whole recording, streamed twice: once to write the JSON turns and
    /// observe tool events, and once, replaying the first read, to pair those
    /// events and write the Markdown files.
    Whole,
    /// The bounded read of a supplied input, with the source bytes behind it
    /// copied verbatim into an evidence set beside the bundle.
    Evidence,
}

pub fn export(
    selection: Selection,
    bundle: Option<&Path>,
    turns: Option<model::TurnSelection>,
    read: ExportRead,
) -> Result<bundle::Bundle> {
    export_with_backends(&backend::backends(), selection, bundle, turns, read)
}

pub fn export_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection,
    directory: Option<&Path>,
    turns: Option<model::TurnSelection>,
    read: ExportRead,
) -> Result<bundle::Bundle> {
    let directory = directory.unwrap_or_else(|| Path::new("/tmp"));
    let resolved = selection.resolve(backends)?;
    let selection_notes = resolved.diagnostics.latest_warnings(&resolved.session);
    export_session(
        backends[resolved.backend_index].as_ref(),
        &resolved.session,
        directory,
        turns,
        read,
        &selection_notes,
    )
}

fn export_session(
    backend: &dyn Backend,
    session: &Session,
    directory: &Path,
    turns: Option<model::TurnSelection>,
    read: ExportRead,
    selection_notes: &[String],
) -> Result<bundle::Bundle> {
    match read {
        ExportRead::Bounded => {
            let mut transcript = declared_transcript(backend, session, EXPORT_TAIL)?;
            transcript.notes.extend_from_slice(selection_notes);
            bundle::export(&project_export(transcript, turns), directory)
        }
        ExportRead::Whole => export_whole(backend, session, directory, turns, selection_notes),
        ExportRead::Evidence => {
            let mut transcript = declared_transcript(backend, session, EXPORT_TAIL)?;
            transcript.notes.extend_from_slice(selection_notes);
            let transcript = project_export(transcript, turns);
            let mut bundle = bundle::export(&transcript, directory)?;
            match evidence::write(&transcript, &bundle.json.path) {
                Ok(evidence) => bundle.evidence = Some(evidence),
                Err(error) => {
                    let cleanup = bundle.discard();
                    return match cleanup {
                        Ok(()) => Err(error),
                        Err(cleanup) => Err(error.context(cleanup.to_string())),
                    };
                }
            }
            Ok(bundle)
        }
    }
}

/// A bundle of the whole recording. Memory follows one record and the tool
/// calls still awaiting a result, never the file. A file appended to between
/// the two reads is replayed to the length the first observed.
fn export_whole(
    backend: &dyn Backend,
    session: &Session,
    directory: &Path,
    turns: Option<model::TurnSelection>,
    selection_notes: &[String],
) -> Result<bundle::Bundle> {
    backend.replayable(session)?;
    let mut first = bundle::JsonPass::open(directory, session)?;
    let mut projection = turns.map(model::Projection::new);
    let read = stream_numbered(backend, session, None, &mut |turn| {
        if let Some(projection) = &mut projection {
            if !projection.admit_turn(&turn) {
                return Ok(());
            }
        }
        first.turn(&turn)
    })?;
    let mut facts = read.transcript(session.clone(), Vec::new(), None);
    facts.notes.extend_from_slice(selection_notes);
    facts.projection = projection;
    let mut second = first.close(&facts)?;
    stream_numbered(backend, session, Some(&read), &mut |turn| {
        if turns.is_some_and(|kept| !kept.keeps_turn(&turn)) {
            return Ok(());
        }
        second.turn(&turn)
    })?;
    second.finish()
}

/// Which sessions a command acts on in bulk, stated in the same terms a
/// listing is, so the set acted on is exactly the listed one.
#[derive(Clone, Copy, Debug, Default)]
pub struct SessionSelection<'a> {
    pub within: Where<'a>,
    pub harness: Option<&'a str>,
    pub limit: Option<usize>,
    pub filters: ListFilters<'a>,
    pub sort: ListSort,
}

/// Which project's sessions a selection could see.
#[derive(Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SelectedScope {
    Here,
    Project,
    Global,
}

/// The query that produced a bulk export, recorded so the exported set can be
/// audited against the store it came from.
#[derive(Debug, Serialize)]
pub struct SelectionRecord {
    pub scope: SelectedScope,
    /// The path whose project was selected, for the `here` and `project`
    /// scopes. Absent for a global selection, and when the current directory
    /// cannot be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch: Option<model::Launch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<ActivityWindow>,
    pub sort: ListSort,
    pub limit: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
}

/// Where one session's three bundle files landed.
#[derive(Debug, Serialize)]
pub struct ExportedFiles {
    pub context: PathBuf,
    pub json: PathBuf,
    pub trace: PathBuf,
    /// The evidence set's manifest, when the export copied one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct ExportedSession {
    pub id: String,
    pub harness: String,
    pub last_activity_at: Option<DateTime<Utc>>,
    pub files: ExportedFiles,
}

/// A selected session whose store could not be read into a bundle. The
/// selection stands; only this session is missing from it.
#[derive(Debug, Serialize)]
pub struct FailedExport {
    pub id: String,
    pub harness: String,
    pub error: String,
}

/// The one file a bulk export writes that spans its sessions: what was asked
/// for, what was written, and every diagnostic the listing produced.
#[derive(Debug, Serialize)]
pub struct ExportManifest {
    pub schema: &'static str,
    /// The build of the reader that wrote every bundle it lists.
    pub reader: crate::reader::ReaderIdentity,
    pub selection: SelectionRecord,
    /// Exported sessions, in selection order.
    pub sessions: Vec<ExportedSession>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<crate::content::ArtifactReference>,
    pub failed: Vec<FailedExport>,
    pub unavailable: Vec<String>,
    pub unreadable: Vec<String>,
    pub unsearched: Vec<String>,
    pub partial_search: Vec<String>,
    pub scanned: usize,
    pub scan_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unplaced: Option<Unplaced>,
}

/// One bundle per selected session, plus the manifest that spans them.
pub struct BulkExport {
    /// Bundles in selection order, positionally matching `manifest.sessions`.
    pub bundles: Vec<bundle::Bundle>,
    pub manifest: ExportManifest,
    pub manifest_file: bundle::BundleFile,
}

impl BulkExport {
    /// Nothing selected could be read. The manifest still records the
    /// selection and every diagnostic, so the run is auditable, but the caller
    /// asked for sessions and holds none.
    pub fn every_session_failed(&self) -> bool {
        self.bundles.is_empty() && !self.manifest.failed.is_empty()
    }
}

pub fn export_selection(
    selection: &SessionSelection<'_>,
    directory: Option<&Path>,
    turns: Option<model::TurnSelection>,
    read: ExportRead,
) -> Result<BulkExport> {
    export_selection_with_backends(&backend::backends(), selection, directory, turns, read)
}

/// Export every session a listing with the same filters would return, in the
/// listing's order, one bundle each, read as `read` says.
///
/// The listing is computed once and its sessions are read through the backend
/// that produced them: an id re-resolved against every store could reach a
/// different session, or none, and the manifest would then describe a set that
/// was never exported.
pub fn export_selection_with_backends(
    backends: &[Box<dyn Backend>],
    selection: &SessionSelection<'_>,
    directory: Option<&Path>,
    turns: Option<model::TurnSelection>,
    read: ExportRead,
) -> Result<BulkExport> {
    let scope = selection.within.resolve()?;
    let limit = selection.limit.unwrap_or(DEFAULT_LIST_LIMIT);
    let listed = list_scoped(
        backends,
        selection.harness,
        scope.as_ref(),
        limit,
        &selection.filters,
        selection.sort,
    )?;
    let directory = directory.unwrap_or_else(|| Path::new("/tmp"));
    let unplaced = Unplaced::from_directories(listed.unplaced.clone());

    let mut bundles = Vec::new();
    let mut sessions = Vec::new();
    let mut failed = Vec::new();
    for (session, origin) in listed.sessions.into_iter().zip(listed.origins) {
        match export_session(
            backends[origin].as_ref(),
            &session,
            directory,
            turns,
            read,
            &[],
        ) {
            Ok(bundle) => {
                sessions.push(ExportedSession {
                    id: session.id.clone(),
                    harness: session.harness().to_owned(),
                    last_activity_at: session.last_activity_at,
                    files: ExportedFiles {
                        context: bundle.context.path.clone(),
                        json: bundle.json.path.clone(),
                        trace: bundle.trace.path.clone(),
                        evidence: bundle.evidence.as_ref().map(|file| file.path.clone()),
                    },
                });
                bundles.push(bundle);
            }
            Err(error) => failed.push(FailedExport {
                id: session.id.clone(),
                harness: session.harness().to_owned(),
                error: format!("{error:#}"),
            }),
        }
    }

    let manifest = ExportManifest {
        schema: EXPORT_MANIFEST_SCHEMA,
        reader: crate::reader::identity(),
        selection: selection_record(selection, limit),
        sessions,
        artifacts: listed.artifacts,
        failed,
        unavailable: listed.unavailable,
        unreadable: listed.unreadable,
        unsearched: listed.unsearched,
        partial_search: listed.partial_search,
        scanned: listed.scanned,
        scan_truncated: listed.scan_truncated,
        unplaced,
    };
    let body = serde_json::to_string_pretty(&manifest)
        .context("failed to serialize the export manifest")?;
    let manifest_file = bundle::write_manifest(directory, &body)?;

    Ok(BulkExport {
        bundles,
        manifest,
        manifest_file,
    })
}

/// What a selection of sessions spent, grouped. `selection` restates the
/// query that chose the set, and the listing's own diagnostics are carried
/// verbatim, so a total can be audited against the store it came from.
#[derive(Debug, Serialize)]
pub struct UsageSummary {
    pub schema: &'static str,
    pub selection: SelectionRecord,
    pub groups: Vec<usage::UsageGroup>,
    /// Every selected session, whatever it was grouped under.
    pub totals: usage::UsageTally,
    pub partitions: Vec<usage::AccountingPartition>,
    pub unavailable: Vec<String>,
    pub unreadable: Vec<String>,
    pub unsearched: Vec<String>,
    pub partial_search: Vec<String>,
    pub scanned: usize,
    pub scan_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unplaced: Option<Unplaced>,
    /// The window a window read answers, and each session's share of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<window::WindowRecord>,
}

pub fn usage_summary(
    selection: &SessionSelection<'_>,
    by: &[usage::GroupBy],
) -> Result<UsageSummary> {
    usage_summary_with_backends(&backend::backends(), selection, by)
}

/// Sum the recorded counters of every session a listing with the same filters
/// would return, grouped by the requested dimensions.
///
/// The listing carries each session's counters and its accounting, so the
/// summary is a projection over it and no transcript is read.
pub fn usage_summary_with_backends(
    backends: &[Box<dyn Backend>],
    selection: &SessionSelection<'_>,
    by: &[usage::GroupBy],
) -> Result<UsageSummary> {
    usage_summary_priced(backends, selection, by, None)
}

/// As [`usage_summary_with_backends`], adding each session's list-price
/// estimate under `prices` where a table is given.
pub fn usage_summary_priced(
    backends: &[Box<dyn Backend>],
    selection: &SessionSelection<'_>,
    by: &[usage::GroupBy],
    prices: Option<&pricing::PriceTable>,
) -> Result<UsageSummary> {
    let scope = selection.within.resolve()?;
    let limit = selection.limit.unwrap_or(DEFAULT_LIST_LIMIT);
    let listed = list_scoped(
        backends,
        selection.harness,
        scope.as_ref(),
        limit,
        &selection.filters,
        selection.sort,
    )?;
    let mut sessions = listed.sessions;
    let parents = by.contains(&usage::GroupBy::Parent);
    declare_origins(backends, &listed.origins, &mut sessions, parents);
    let overlap = overlap::Overlap::of(&sessions, &mut |index| {
        let backend = backends[listed.origins[index]].as_ref();
        let transcript = declared_transcript(backend, &sessions[index], EXPORT_TAIL).ok()?;
        // The session figures a union joins sum the active branch.
        backend
            .selected_consumption_event_keys(
                &transcript.session,
                transcript.read.as_ref(),
                usage::ConsumptionKeyOptions {
                    limit: OVERLAP_KEY_LIMIT,
                },
                model::AccountingSelection::ActiveBranch,
            )
            .ok()
    });
    let relations = if parents {
        session_relations(backends, sessions.iter().map(relation_of)).0
    } else {
        usage::SessionRelations::default()
    };
    let (aggregate, partitions) =
        usage::partitioned_aggregate_related(&sessions, by, &overlap, prices, &relations);
    Ok(UsageSummary {
        schema: USAGE_SUMMARY_SCHEMA,
        selection: selection_record(selection, limit),
        groups: aggregate.groups,
        totals: aggregate.totals,
        partitions,
        unavailable: listed.unavailable,
        unreadable: listed.unreadable,
        unsearched: listed.unsearched,
        partial_search: listed.partial_search,
        scanned: listed.scanned,
        scan_truncated: listed.scan_truncated,
        unplaced: Unplaced::from_directories(listed.unplaced),
        window: None,
    })
}

/// What a window read is asked for: edges the caller names, or the quota
/// window of `selection.harness` holding an instant.
#[derive(Clone, Copy, Debug)]
pub enum WindowAsk {
    Bounds(window::WindowBounds),
    Quota {
        quota: window::QuotaKind,
        at: window::QuotaAt,
    },
}

/// A window read before it is summed: each contributing session's figure
/// inside the window, its share, and how sessions descend from one another.
pub struct WindowRead {
    pub record: window::WindowRecord,
    /// One figure per share, in the same order.
    pub figures: Vec<Session>,
    pub relations: usage::SessionRelations,
    pub limit: usize,
    pub unavailable: Vec<String>,
    pub unreadable: Vec<String>,
    pub unsearched: Vec<String>,
    pub partial_search: Vec<String>,
    pub scanned: usize,
    pub scan_truncated: bool,
    pub unplaced: Vec<PathBuf>,
    /// Sessions the window may hold that a caller's keep bound left out:
    /// those first in the listing's order are kept, then the parents reached
    /// through their children.
    pub left_out_by_limit: usize,
    /// The listing returned as many sessions of a harness as its limit
    /// allows, or stopped at its scan ceiling, so it may have left sessions
    /// out.
    pub listing_bound_reached: bool,
}

/// Read the window `ask` names over the sessions `selection` lists: every
/// session with activity inside it, and each Claude parent's subagent
/// recordings, contributes the span of its own requests inside the window,
/// read whole. A session whose span places nothing is counted, not summed.
pub fn read_window(
    backends: &[Box<dyn Backend>],
    selection: &SessionSelection<'_>,
    ask: WindowAsk,
) -> Result<WindowRead> {
    read_window_keeping(backends, selection, ask, None, true)
}

/// As [`read_window`], keeping, when `keep` names a bound, only the first
/// `keep` sessions of each harness the window may hold, the listed ones in
/// the listing's order and then the parents reached through their children,
/// and counting the rest, and reading launch markers and
/// following chains of parents only when the answer uses `parents`; without
/// them each share is its own root.
fn read_window_keeping(
    backends: &[Box<dyn Backend>],
    selection: &SessionSelection<'_>,
    ask: WindowAsk,
    keep: Option<usize>,
    uses_parents: bool,
) -> Result<WindowRead> {
    let scope = selection.within.resolve()?;
    let limit = selection.limit.unwrap_or(DEFAULT_LIST_LIMIT);
    let mut observed_listing = None;
    let (bounds, boundary, quota) = match ask {
        WindowAsk::Bounds(bounds) => (bounds, window::WindowBoundary::Requested, None),
        WindowAsk::Quota { quota, at } => {
            let harness = selection
                .harness
                .filter(|harness| matches!(*harness, "codex" | "claude"))
                .ok_or_else(|| {
                    anyhow!("--quota-window reads the quota observations of --harness codex or --harness claude")
                })?;
            let observed = list_scoped(
                backends,
                Some(harness),
                scope.as_ref(),
                limit,
                &selection.filters,
                selection.sort,
            )?;
            let observations = observed
                .sessions
                .iter()
                .flat_map(|session| {
                    window::quota_observations(session)
                        .into_iter()
                        .map(|observation| (harness.to_owned(), session.id.clone(), observation))
                })
                .collect::<Vec<_>>();
            let (bounds, boundary, source) =
                window::resolve_quota_window(&observations, quota, at, Utc::now())?;
            observed_listing = Some(observed);
            (bounds, boundary, Some(source))
        }
    };
    if bounds
        .from
        .zip(bounds.to)
        .is_some_and(|(from, to)| from >= to)
    {
        anyhow::bail!("a window must start before it ends");
    }
    let mut filters = selection.filters;
    if let Some(from) = bounds.from {
        filters.since = Some(filters.since.map_or(from, |since| since.max(from)));
    }
    // Newest first, the listing the observations came from already holds
    // every session the window's listing would: those of them active since
    // the window opened.
    let listed = match observed_listing.filter(|_| selection.sort == ListSort::Newest) {
        Some(mut observed) => {
            let keep = observed
                .sessions
                .iter()
                .map(|session| {
                    filters.since.is_none_or(|since| {
                        session.last_activity_at.is_none_or(|last| last >= since)
                    })
                })
                .collect::<Vec<_>>();
            let mut kept = keep.iter();
            observed.sessions.retain(|_| *kept.next().unwrap());
            let mut kept = keep.iter();
            observed.origins.retain(|_| *kept.next().unwrap());
            observed
        }
        None => list_scoped(
            backends,
            selection.harness,
            scope.as_ref(),
            limit,
            &filters,
            selection.sort,
        )?,
    };
    let mut sessions = listed.sessions;
    let mut origins = listed.origins;
    let mut per_harness = HashMap::<&str, usize>::new();
    for origin in &origins {
        *per_harness.entry(backends[*origin].harness()).or_default() += 1;
    }
    let listing_bound_reached =
        listed.scan_truncated || per_harness.values().any(|count| *count >= limit);
    let mut left_out_by_limit = 0;
    let mut kept = HashMap::<&str, usize>::new();
    if let Some(keep) = keep {
        let mut kept_sessions = Vec::new();
        let mut kept_origins = Vec::new();
        for (session, origin) in sessions.into_iter().zip(origins) {
            // A session outside the window holds nothing of it, so it takes
            // no place under the bound.
            if bounds.may_hold(session.started_at, session.last_activity_at) {
                let count = kept.entry(backends[origin].harness()).or_default();
                if *count >= keep {
                    left_out_by_limit += 1;
                    continue;
                }
                *count += 1;
            }
            kept_sessions.push(session);
            kept_origins.push(origin);
        }
        sessions = kept_sessions;
        origins = kept_origins;
    }
    let mut unreadable = listed.unreadable;
    let mut unsearched = listed.unsearched;
    let mut partial_search = listed.partial_search;
    // A parent whose own records end before the window can have children
    // that spend inside it; the listing, which reads each session's own
    // activity, leaves such a parent out, so it is reached through them:
    // through children written since the window opened, and since the
    // caller's --since where that is later. Every other filter, --search
    // included, still applies to the parent itself.
    // Each parent reached through its children, by its place in
    // `sessions`, with the children --since already read.
    let mut reached_children = HashMap::new();
    if let Some(from) = bounds.from {
        let written_since = selection
            .filters
            .since
            .map_or(from, |since| since.max(from));
        let admits = backend::Query::scoped_with_filters(
            scope.as_ref(),
            1,
            1,
            backend::QueryFilters {
                model: selection.filters.model,
                launch: selection.filters.launch,
                directory: selection.filters.directory,
                since: None,
                until: selection.filters.until,
                native_ids: selection.filters.native_ids,
            },
        );
        for (origin, backend) in backends.iter().enumerate().filter(|(_, backend)| {
            selection
                .harness
                .is_none_or(|harness| backend.harness() == harness)
        }) {
            let (parents, failures) = backend.window_parents(written_since);
            unreadable.extend(failures);
            for parent in parents {
                let placed = scope.as_ref().is_none_or(|scope| {
                    parent
                        .directory
                        .as_deref()
                        .is_some_and(|directory| scope.contains(directory))
                });
                if !placed
                    || !admits.matches(&parent)
                    || sessions.iter().any(|session| {
                        session.harness() == parent.harness() && session.id == parent.id
                    })
                {
                    continue;
                }
                if let Some(needle) = selection.filters.search {
                    let tail = selection.filters.search_turns.unwrap_or(LIST_SEARCH_TAIL);
                    match backend.search_coverage(&parent, needle, tail) {
                        Ok(coverage) => {
                            if coverage.partial && !coverage.matched {
                                partial_search.push(coverage.diagnostic(&parent));
                            }
                            if !coverage.matched {
                                continue;
                            }
                        }
                        Err(error) => {
                            unsearched.push(format!(
                                "{} session {}: {error:#}",
                                backend.harness(),
                                parent.id
                            ));
                            continue;
                        }
                    }
                }
                // A recording's modification time only nominates a parent;
                // the caller's --since keeps the family when one of its
                // recordings has activity since it, as it keeps a listed
                // session by its own, and a family it rejects takes no
                // place under a keep bound.
                let children = selection.filters.since.map(|since| {
                    let (children, failures) = backend.window_children(&parent);
                    unreadable.extend(failures);
                    (since, children)
                });
                if children.as_ref().is_some_and(|(since, children)| {
                    !std::iter::once(&parent)
                        .chain(children)
                        .any(|member| member.last_activity_at.is_some_and(|last| last >= *since))
                }) {
                    continue;
                }
                // Under a keep bound, a parent takes a place after the
                // listed sessions of its harness.
                if let Some(keep) = keep {
                    let count = kept.entry(backend.harness()).or_default();
                    if *count >= keep {
                        left_out_by_limit += 1;
                        continue;
                    }
                    *count += 1;
                }
                reached_children.insert(sessions.len(), children.map(|(_, children)| children));
                sessions.push(parent);
                origins.push(origin);
            }
        }
    }
    declare_origins(backends, &origins, &mut sessions, uses_parents);
    let mut figures = Vec::new();
    let mut shares = Vec::new();
    let mut parents = Vec::new();
    let mut empty = 0;
    for (index, session) in sessions.iter().enumerate() {
        let nominated = reached_children.remove(&index);
        if nominated.is_none() && !bounds.may_hold(session.started_at, session.last_activity_at) {
            continue;
        }
        let backend = backends[origins[index]].as_ref();
        let reached = nominated.is_some();
        let children = nominated.flatten().unwrap_or_else(|| {
            let (children, failures) = backend.window_children(session);
            unreadable.extend(failures);
            children
        });
        // A parent's recorded total counts its children's requests, which
        // the window holds as shares of their own, so the part of it no
        // request explains is measured against the whole family.
        let mut family = Family::default();
        for member in std::iter::once(session.clone()).chain(children) {
            let read = backend
                .stream_transcript(&member, None, &mut |_| Ok(()))
                .and_then(|read| backend.stream_spans(&member, &read, &[bounds.span()]))
                .map(span::SpanSessions::billed_as_whole);
            let mut spans = match read {
                Ok(spans) => spans,
                Err(error) => {
                    unreadable.push(format!("{} ({}): {error:#}", member.id, member.harness()));
                    if member.id != session.id {
                        family.unreadable();
                    }
                    continue;
                }
            };
            family.observe(member.id == session.id, &spans);
            let (figure, placement) = spans.spans.remove(0);
            let unexplained_inside = figure
                .usage_detail
                .as_ref()
                .and_then(|detail| detail.unexplained.as_ref())
                .is_some_and(|unexplained| !unexplained.by_model.is_empty());
            if placement.requests == 0 && placement.unplaced == 0 && !unexplained_inside {
                // A parent reached only through its children was not listed,
                // so neither it nor a child of it that places nothing is an
                // empty session of the window.
                if !reached {
                    empty += 1;
                }
                continue;
            }
            parents.push(relation_of(&member));
            shares.push(window::WindowShare {
                id: member.id.clone(),
                harness: member.harness().to_owned(),
                // The whole read's launch: a bounded listing withholds a
                // headless launch its tail cannot confirm.
                launch: figure.launch,
                parent: window::declared_parent(&member),
                parent_evidence: window::named_parent(&member).map(|(_, evidence)| evidence),
                root: String::new(),
                root_harness: String::new(),
                root_resolved: true,
                requests: placement.requests,
                session_requests: placement.session_requests,
                unplaced: placement.unplaced,
                first: placement.first,
                last: placement.last,
                disjoint: figure.disjoint_tokens(),
                unexplained: figure
                    .usage_detail
                    .as_ref()
                    .and_then(|detail| detail.unexplained.clone()),
                allowance: Vec::new(),
                allowance_absent: None,
            });
            if member.id == session.id {
                family.parent = Some(figures.len());
            }
            figures.push(figure);
        }
        family.explain(bounds.span(), &mut figures, &mut shares);
    }
    let (relations, resolved) = if uses_parents {
        session_relations(backends, parents)
    } else {
        Default::default()
    };
    for share in &mut shares {
        let (harness, id) = relations.root_of(&share.harness, &share.id);
        (share.root_harness, share.root) = (harness.to_owned(), id.to_owned());
        share.root_resolved = resolved
            .get(&(share.harness.clone(), share.id.clone()))
            .copied()
            .unwrap_or(true);
    }
    let mut order = (0..shares.len()).collect::<Vec<_>>();
    order.sort_by(|left, right| {
        shares[*right]
            .consumed()
            .cmp(&shares[*left].consumed())
            .then_with(|| shares[*left].id.cmp(&shares[*right].id))
    });
    let shares_sorted = order.iter().map(|index| shares[*index].clone()).collect();
    let figures = order.iter().map(|index| figures[*index].clone()).collect();
    Ok(WindowRead {
        record: window::WindowRecord {
            bounds,
            boundary,
            quota,
            sessions: shares_sorted,
            empty,
            allowance: Vec::new(),
            allowance_assumption: None,
        },
        figures,
        relations,
        limit,
        unavailable: listed.unavailable,
        unreadable,
        unsearched,
        partial_search,
        scanned: listed.scanned,
        scan_truncated: listed.scan_truncated,
        unplaced: listed.unplaced,
        left_out_by_limit,
        listing_bound_reached,
    })
}

/// A window member's family: the parent's recorded totals, the figure and
/// share it took, and its children's requests in time.
#[derive(Default)]
struct Family {
    chain: Option<unexplained::RecordedChain>,
    /// Where the parent's figure and share sit, once it took one.
    parent: Option<usize>,
    requests: Vec<unexplained::TimedRequest>,
    children: bool,
    /// A child whose requests are not all known: one that could not be
    /// read, or whose requests passed the bound.
    incomplete: bool,
}

impl Family {
    /// Keep what `spans` of one member adds: a parent's chain, where its
    /// span read places an unexplained part, and a child's requests while
    /// the parent's chain needs them.
    fn observe(&mut self, parent: bool, spans: &span::SpanSessions) {
        let detail = spans.whole.usage_detail.as_ref();
        if parent {
            if detail.is_some_and(|detail| detail.unexplained.is_some()) {
                self.chain = detail.and_then(|detail| detail.recorded_chain.clone());
            }
            return;
        }
        self.children = true;
        if self.chain.is_none() || self.incomplete {
            return;
        }
        match detail.and_then(|detail| detail.timed_requests.as_ref()) {
            Some(requests)
                if self.requests.len() + requests.len() <= unexplained::MAX_FAMILY_REQUESTS =>
            {
                self.requests.extend(requests.iter().cloned());
            }
            Some(_) => self.incomplete = true,
            None if spans.whole.tokens.is_some() => self.incomplete = true,
            None => {}
        }
    }

    /// A child the window could not read.
    fn unreadable(&mut self) {
        self.children = true;
        self.incomplete = true;
    }

    /// Measure the parent's share against its family's requests. Its
    /// children's requests only add to what explains its total, so a parent
    /// that took no share holds none of the family's measure either. A
    /// family whose requests are not all known withholds the parent's part:
    /// its children's shares may hold what it would count again.
    fn explain(
        self,
        bounds: span::SpanBounds,
        figures: &mut [Session],
        shares: &mut [window::WindowShare],
    ) {
        let (Some(chain), true) = (self.chain, self.children) else {
            return;
        };
        let Some(position) = self.parent else {
            return;
        };
        let placed = (!self.incomplete)
            .then(|| chain.accrual(Some(&self.requests)).place(&[bounds]))
            .flatten()
            .and_then(|mut placed| placed.spans.pop());
        figures[position]
            .usage_detail
            .get_or_insert_with(Default::default)
            .unexplained = placed.clone();
        shares[position].unexplained = placed;
    }
}

/// The window `ask` names, summed: each session's share inside it grouped by
/// `by` under the summary's own partitions and withholding, and the window
/// with every share under `window`. Related sessions are never added by an
/// exact union, whose event keys cover whole recordings rather than spans.
pub fn usage_window_with_backends(
    backends: &[Box<dyn Backend>],
    selection: &SessionSelection<'_>,
    by: &[usage::GroupBy],
    ask: WindowAsk,
    prices: Option<&pricing::PriceTable>,
) -> Result<UsageSummary> {
    let mut read = read_window(backends, selection, ask)?;
    let apportioned = apportion_window(backends, &mut read)?;
    let overlap = overlap::Overlap::of(&read.figures, &mut |_| None);
    let (mut aggregate, partitions) =
        usage::partitioned_aggregate_related(&read.figures, by, &overlap, prices, &read.relations);
    for group in &mut aggregate.groups {
        let sessions = read
            .figures
            .iter()
            .filter(|figure| {
                let values = by
                    .iter()
                    .map(|dimension| dimension.of_in(figure, &read.relations))
                    .collect::<Vec<_>>();
                usage::group_key(by, &values) == group.key
            })
            .map(|figure| (figure.harness(), figure.id.as_str()))
            .collect::<Vec<_>>();
        group.tally.allowance = apportioned.allowance(&sessions);
    }
    let sessions = read
        .figures
        .iter()
        .map(|figure| (figure.harness(), figure.id.as_str()))
        .collect::<Vec<_>>();
    aggregate.totals.allowance = apportioned.allowance(&sessions);
    Ok(UsageSummary {
        schema: USAGE_SUMMARY_SCHEMA,
        selection: selection_record(selection, read.limit),
        groups: aggregate.groups,
        totals: aggregate.totals,
        partitions,
        unavailable: read.unavailable,
        unreadable: read.unreadable,
        unsearched: read.unsearched,
        partial_search: read.partial_search,
        scanned: read.scanned,
        scan_truncated: read.scan_truncated,
        unplaced: Unplaced::from_directories(read.unplaced),
        window: Some(read.record),
    })
}

/// The pools a window read's allowance observations report on, apportioned
/// over the sessions that spent inside each interval.
pub struct ApportionedWindow {
    pub pools: Vec<allowance::Apportionment>,
}

impl ApportionedWindow {
    /// The allowance the sessions `sessions` spent, one entry per pool
    /// window they spent from. A session is named by its harness and id
    /// together, spends only from its own harness's pools, and counts once
    /// however often it is named.
    pub fn allowance(&self, sessions: &[(&str, &str)]) -> Vec<allowance::Allowance> {
        let sessions = sessions
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        self.pools
            .iter()
            .map(|pool| {
                let ids = sessions
                    .iter()
                    .filter(|(harness, _)| *harness == pool.pool.harness)
                    .map(|(_, id)| *id)
                    .collect::<Vec<_>>();
                pool.allowance(&ids)
            })
            .filter(|allowance| allowance.percent.at_most > 0.0 || allowance.percent.estimate > 0.0)
            .collect()
    }
}

/// Apportion the allowance observations inside `read`'s window. A pool's
/// members are every session of its harness on this machine with activity
/// inside the window that spends from it (its recording names the pool's
/// account, and the pool's quota limit where its own observations name
/// limits), whether or not the selection holds it, so the shares of
/// sessions it left out stay visible as `outside_selection`. Each share
/// gains its allowance per pool, or the reason it has none; the window gains
/// each pool's observed rise and how it divides.
pub fn apportion_window(
    backends: &[Box<dyn Backend>],
    read: &mut WindowRead,
) -> Result<ApportionedWindow> {
    let bounds = read.record.bounds;
    let inside = |at: DateTime<Utc>| {
        bounds.from.is_none_or(|from| at >= from) && bounds.to.is_none_or(|to| at < to)
    };
    let selected = read
        .record
        .sessions
        .iter()
        .map(|share| (share.harness.as_str(), share.id.as_str()))
        .collect::<HashSet<_>>();
    let mut timelines = Vec::new();
    let mut members_truncated = false;
    for harness in ["codex"] {
        if !backends.iter().any(|backend| backend.harness() == harness) {
            continue;
        }
        let filters = ListFilters {
            since: bounds.from,
            ..ListFilters::default()
        };
        // A pool's members are every session that spent from it, whatever
        // the selection's limit: a member left out would hand its tokens'
        // share of each rise to the members read.
        let listed = list_scoped(
            backends,
            Some(harness),
            None,
            POOL_MEMBER_LIMIT,
            &filters,
            ListSort::Newest,
        )?;
        if listed.scan_truncated || listed.sessions.len() >= POOL_MEMBER_LIMIT {
            members_truncated = true;
        }
        for (index, session) in listed.sessions.iter().enumerate() {
            if !bounds.may_hold(session.started_at, session.last_activity_at) {
                continue;
            }
            let backend = backends[listed.origins[index]].as_ref();
            match backend.allowance_timeline(session) {
                Ok(Some(mut timeline)) => {
                    // The limits a session spends under are the ones its
                    // recording observed, inside the window or not.
                    let limits = timeline
                        .limits()
                        .into_iter()
                        .map(|limit| limit.map(str::to_owned))
                        .collect::<Vec<_>>();
                    timeline.requests.retain(|request| inside(request.at));
                    timeline
                        .observations
                        .retain(|observation| inside(observation.at));
                    timelines.push((harness, session.id.clone(), timeline, limits));
                }
                Ok(None) => {}
                Err(error) => read
                    .unreadable
                    .push(format!("{} ({harness}) allowance: {error:#}", session.id)),
            }
        }
    }
    let observations = timelines
        .iter()
        .flat_map(|(_, _, timeline, _)| timeline.observations.iter().cloned())
        .collect::<Vec<_>>();
    let mut keys = observations
        .iter()
        .map(|observation| observation.pool.clone())
        .collect::<Vec<_>>();
    keys.sort();
    keys.dedup();
    // A pool's members are sessions of its own harness.
    let members = |harness: &str| {
        timelines
            .iter()
            .filter(|(of, ..)| *of == harness)
            .map(|(of, id, timeline, limits)| allowance::PoolMember {
                id,
                selected: selected.contains(&(*of, id.as_str())),
                account: timeline.account.as_deref(),
                limits: limits.iter().map(Option::as_deref).collect(),
                requests: &timeline.requests,
                untimed: timeline.untimed,
            })
            .collect::<Vec<_>>()
    };
    let pools = keys
        .into_iter()
        .map(|key| {
            let members = members(&key.harness);
            allowance::Apportionment::new(key, &observations, &members)
        })
        .collect::<Vec<_>>();
    let apportioned = ApportionedWindow { pools };
    for share in &mut read.record.sessions {
        match allowance::absent_reason(&share.harness) {
            Some(reason) => share.allowance_absent = Some(reason),
            None => {
                share.allowance =
                    apportioned.allowance(&[(share.harness.as_str(), share.id.as_str())]);
                if share.allowance.is_empty() {
                    share.allowance_absent = Some(
                        "no interval between two observations of a pool its account spends from \
                         holds its requests",
                    );
                }
            }
        }
    }
    read.record.allowance = apportioned
        .pools
        .iter()
        .map(|pool| {
            let mut pool = pool.pool();
            pool.members_truncated = members_truncated;
            pool
        })
        .collect();
    if read
        .record
        .allowance
        .iter()
        .any(|pool| pool.pool.account.is_none())
    {
        read.record.allowance_assumption = Some(
            "the recordings name no account, so one harness's store on this machine is one pool",
        );
    }
    Ok(apportioned)
}

/// The allowance a lane's percent is of: its pools' plan, limit, and window
/// length.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Capacity {
    plan: Option<String>,
    limit: Option<String>,
    window_minutes: Option<u64>,
}

/// One lane's allowance from the pools of one capacity: its percent, the
/// tokens of its requests the pools' intervals hold, and its requests they
/// do not.
#[derive(Default)]
struct LaneAllowance {
    percent: allowance::PercentBounds,
    smoothed: allowance::PercentBounds,
    covered: allowance::Spent,
    uncovered_requests: usize,
}

/// The most sessions of one harness a pool lists as members.
const POOL_MEMBER_LIMIT: usize = 10_000;

/// The most sessions of one harness allowance rates and forecasts read as
/// lanes when the caller names no --limit.
pub const LANE_LIMIT: usize = 10_000;

/// How long after its last recorded activity a session counts as completed
/// for allowance rates.
const COMPLETED_AFTER_MINUTES: i64 = 15;

/// Allowance rates per lane over `lookback`: every completed session of the
/// selection with activity in it is a lane, its allowance of the `quota`
/// window apportioned as a window read apportions it, and lanes are grouped
/// by `by`. A session whose last activity is within fifteen minutes of the
/// read is still running and left out.
pub fn allowance_rates_with_backends(
    backends: &[Box<dyn Backend>],
    selection: &SessionSelection<'_>,
    by: &[usage::GroupBy],
    lookback: window::WindowBounds,
    quota: window::QuotaKind,
) -> Result<allowance::AllowanceRates> {
    let lanes = read_lanes(backends, selection, by, lookback)?;
    Ok(rates_of(lanes, by, lookback, quota, |_| true))
}

/// The lanes of a lookback: the window read that holds them, the pools it
/// was apportioned over, and how far the listing reached.
struct Lanes {
    read: WindowRead,
    apportioned: ApportionedWindow,
    lanes_read: allowance::LanesRead,
}

fn read_lanes(
    backends: &[Box<dyn Backend>],
    selection: &SessionSelection<'_>,
    by: &[usage::GroupBy],
    lookback: window::WindowBounds,
) -> Result<Lanes> {
    // Every completed session of the lookback is a lane, up to the lane
    // bound; a caller's --limit keeps the first of them in --sort order and
    // counts the rest.
    let explicit = selection.limit;
    let wide = SessionSelection {
        limit: Some(LANE_LIMIT),
        ..*selection
    };
    let mut read = read_window_keeping(
        backends,
        &wide,
        WindowAsk::Bounds(lookback),
        explicit,
        by.contains(&usage::GroupBy::Parent),
    )?;
    let lanes_read = allowance::LanesRead {
        limit: explicit.unwrap_or(LANE_LIMIT),
        explicit_limit: explicit.is_some(),
        left_out_by_limit: read.left_out_by_limit,
        lane_bound_reached: read.listing_bound_reached,
    };
    let apportioned = apportion_window(backends, &mut read)?;
    Ok(Lanes {
        read,
        apportioned,
        lanes_read,
    })
}

/// The rates of `lanes` measured against the pools of the `quota` window
/// that `measured` admits.
fn rates_of(
    lanes: Lanes,
    by: &[usage::GroupBy],
    lookback: window::WindowBounds,
    quota: window::QuotaKind,
    measured: impl Fn(&allowance::PoolKey) -> bool,
) -> allowance::AllowanceRates {
    let Lanes {
        read,
        apportioned,
        lanes_read,
    } = lanes;
    let completed_before = Utc::now() - chrono::Duration::minutes(COMPLETED_AFTER_MINUTES);
    let mut excluded_running = 0;
    let mut excluded_without_allowance = 0;
    let mut excluded_absent = Vec::new();
    // Lanes by their group's key values and their window's capacity.
    type LaneGroups = std::collections::BTreeMap<(Vec<Option<String>>, Capacity), Vec<usize>>;
    let mut groups = LaneGroups::new();
    let mut lanes = Vec::new();
    for (index, share) in read.record.sessions.iter().enumerate() {
        let figure = &read.figures[index];
        if figure
            .last_activity_at
            .is_none_or(|last| last > completed_before)
        {
            excluded_running += 1;
            continue;
        }
        if let Some(reason) = allowance::absent_reason(&share.harness) {
            excluded_absent.push(format!("{} ({}): {reason}", share.id, share.harness));
            continue;
        }
        // A percent is of one capacity: another plan or limit, or a window
        // of this kind with another length, is another allowance, so lanes
        // group by all three too. Each lane's tokens are the ones its pools'
        // intervals hold, the tokens its percent is apportioned over.
        let mut by_capacity: std::collections::BTreeMap<Capacity, LaneAllowance> =
            std::collections::BTreeMap::new();
        for pool in apportioned.pools.iter().filter(|pool| {
            pool.pool.harness == share.harness && pool.pool.window == quota && measured(&pool.pool)
        }) {
            let ids = [share.id.as_str()];
            let allowance = pool.allowance(&ids);
            let smoothed = pool.smoothed(&ids);
            // A lane either estimator gives a percent is a lane of both, so
            // each estimator's lanes sum to the pools' rise.
            let spent = |percent: &allowance::PercentBounds| {
                percent.at_most > 0.0 || percent.estimate > 0.0
            };
            if !spent(&allowance.percent) && !spent(&smoothed) {
                continue;
            }
            let lane = by_capacity
                .entry(Capacity {
                    plan: pool.pool.plan.clone(),
                    limit: pool.pool.limit.clone(),
                    window_minutes: allowance.window_minutes,
                })
                .or_default();
            lane.percent = lane.percent + allowance.percent;
            lane.smoothed = lane.smoothed + smoothed;
            lane.covered += pool.covered(&ids);
            lane.uncovered_requests += allowance.coverage.uncovered_requests;
        }
        if by_capacity.is_empty() {
            excluded_without_allowance += 1;
            continue;
        }
        let values = by
            .iter()
            .map(|dimension| dimension.of_in(figure, &read.relations))
            .collect::<Vec<_>>();
        for (capacity, percent) in by_capacity {
            groups
                .entry((values.clone(), capacity))
                .or_default()
                .push(lanes.len());
            lanes.push((share, percent));
        }
    }
    let groups = groups
        .into_iter()
        .map(|((values, capacity), members)| {
            let pick = |part: fn(&allowance::PercentBounds) -> f64| {
                members
                    .iter()
                    .map(|member| part(&lanes[*member].1.percent))
                    .collect::<Vec<_>>()
            };
            let smoothed = |part: fn(&allowance::PercentBounds) -> f64| {
                members
                    .iter()
                    .map(|member| part(&lanes[*member].1.smoothed))
                    .collect::<Vec<_>>()
            };
            let lane_tokens = members
                .iter()
                .map(|member| lanes[*member].1.covered.total() as f64)
                .collect::<Vec<_>>();
            let quantiles =
                |values: Vec<f64>| allowance::Quantiles::of(&values).unwrap_or_default();
            let percent = members
                .iter()
                .map(|member| lanes[*member].1.percent)
                .fold(allowance::PercentBounds::default(), |sum, lane| sum + lane);
            let mut covered = allowance::Spent::default();
            let mut uncovered_requests = 0;
            for member in &members {
                covered += lanes[*member].1.covered;
                uncovered_requests += lanes[*member].1.uncovered_requests;
            }
            let allowance::Spent {
                uncached_input,
                cache_read,
                cache_write,
                output,
                reasoning,
            } = covered;
            let tokens_per_percent = (|| {
                Some(allowance::TokensPerPercentSplit {
                    total: allowance::TokensPerPercent::of(
                        uncached_input + cache_read + cache_write + output,
                        percent,
                    )?,
                    uncached_input: allowance::TokensPerPercent::of(uncached_input, percent)?,
                    cache_read: allowance::TokensPerPercent::of(cache_read, percent)?,
                    output: allowance::TokensPerPercent::of(output, percent)?,
                    reasoning: allowance::TokensPerPercent::of(reasoning, percent)?,
                })
            })();
            let mut durations = Vec::new();
            let mut first = None::<DateTime<Utc>>;
            let mut last = None::<DateTime<Utc>>;
            for member in &members {
                let share = lanes[*member].0;
                let start = share.first.as_ref().and_then(|request| request.timestamp);
                let end = share.last.as_ref().and_then(|request| request.timestamp);
                if let (Some(start), Some(end)) = (start, end) {
                    durations.push((end - start).num_seconds() as f64 / 60.0);
                    first = Some(first.map_or(start, |first| first.min(start)));
                    last = Some(last.map_or(end, |last| last.max(end)));
                }
            }
            allowance::RateGroup {
                key: usage::group_key(by, &values),
                plan: capacity.plan,
                limit: capacity.limit,
                window_minutes: capacity.window_minutes,
                lanes: members.len(),
                percent_per_lane: allowance::LanePercent {
                    estimator: allowance::Estimator::IntervalApportioned,
                    estimate: quantiles(pick(|bounds| bounds.estimate)),
                    at_least: quantiles(pick(|bounds| bounds.at_least)),
                    at_most: quantiles(pick(|bounds| bounds.at_most)),
                },
                smoothed_percent_per_lane: allowance::LanePercent {
                    estimator: allowance::Estimator::PeriodSmoothed,
                    estimate: quantiles(smoothed(|bounds| bounds.estimate)),
                    at_least: quantiles(smoothed(|bounds| bounds.at_least)),
                    at_most: quantiles(smoothed(|bounds| bounds.at_most)),
                },
                tokens_per_lane: quantiles(lane_tokens),
                tokens_per_percent,
                uncovered_requests,
                median_duration_minutes: allowance::Quantiles::of(&durations)
                    .map_or(0.0, |quantiles| quantiles.median),
                measured_over: allowance::MeasuredOver {
                    from: first.unwrap_or_default(),
                    to: last.unwrap_or_default(),
                },
            }
        })
        .collect();
    allowance::AllowanceRates {
        schema: allowance::RATES_SCHEMA,
        lookback,
        window: quota,
        weighting: allowance::Weighting::DisjointTotal,
        groups,
        pools: apportioned
            .pools
            .iter()
            .map(|pool| pool.pool.clone())
            .filter(|pool| pool.window == quota && measured(pool))
            .collect(),
        excluded_running,
        excluded_without_allowance,
        excluded_absent,
        unreadable: read.unreadable,
        lanes_read,
    }
}

/// The days a forecast measures its rates over when the caller names no
/// start.
pub const FORECAST_LOOKBACK_DAYS: i64 = 14;

/// Forecast `plan`, a planned lane mix of `harness`, against its `quota`
/// window: rates measured over `lookback` (from
/// [`FORECAST_LOOKBACK_DAYS`] ago when it names no start) grouped by model
/// and variant
/// size each lane as its group's median lane tokens over the group's tokens
/// per percent, and the window's newest observation gives what is left and
/// when it resets. The window is the one the pools' newest observation is
/// of, and only lanes measured in pools of its plan, limit and length size
/// the plan. A model and variant no lane was measured for refuses, naming it,
/// and a harness that records no used percent refuses with that reason.
pub fn allowance_forecast_with_backends(
    backends: &[Box<dyn Backend>],
    selection: &SessionSelection<'_>,
    lookback: window::WindowBounds,
    quota: window::QuotaKind,
    plan: &[allowance::PlannedLanes],
    concurrency: Option<usize>,
) -> Result<allowance::AllowanceForecast> {
    let harness = selection
        .harness
        .ok_or_else(|| anyhow!("a forecast reads one harness's allowance: pass --harness"))?;
    if let Some(reason) = allowance::absent_reason(harness) {
        anyhow::bail!("no {harness} forecast: {reason}");
    }
    if plan.is_empty() || plan.iter().any(|planned| planned.lanes == 0) {
        anyhow::bail!("a forecast plans at least one lane of each model it names");
    }
    let lookback = window::WindowBounds {
        from: lookback
            .from
            .or_else(|| Some(Utc::now() - chrono::Duration::days(FORECAST_LOOKBACK_DAYS))),
        ..lookback
    };
    let by = [usage::GroupBy::Model, usage::GroupBy::Variant];
    let lanes = read_lanes(backends, selection, &by, lookback)?;
    let (pool, latest) = lanes
        .apportioned
        .pools
        .iter()
        .filter(|pool| pool.pool.window == quota && pool.pool.harness == harness)
        .filter_map(|pool| {
            pool.latest()
                .map(|latest| (pool.pool.clone(), latest.clone()))
        })
        .max_by_key(|(_, latest)| latest.at)
        .ok_or_else(|| {
            anyhow!(
                "no {harness} {} window observation in the lookback to forecast against",
                serde_json::to_value(quota)
                    .unwrap_or_default()
                    .as_str()
                    .unwrap_or("quota")
            )
        })?;
    // A percent is of one capacity: lanes measured under another plan or
    // limit, or against a window of another length, spent another
    // allowance, whichever account they ran under.
    let rates = rates_of(lanes, &by, lookback, quota, |measured| {
        measured.harness == pool.harness
            && measured.plan == pool.plan
            && measured.limit == pool.limit
            && measured.window_minutes == pool.window_minutes
    });
    let window_minutes = pool.window_minutes;
    let length = window_minutes.map_or_else(
        || "unrecorded-length".to_owned(),
        |minutes| format!("{minutes}-minute"),
    );
    let mut sized = Vec::new();
    for planned in plan {
        let named = match &planned.variant {
            Some(variant) => format!("{}#{variant}", planned.model),
            None => planned.model.clone(),
        };
        let group = rates
            .groups
            .iter()
            .find(|group| {
                group.key.model.as_deref() == Some(planned.model.as_str())
                    && group.key.variant == planned.variant
                    && group.plan == pool.plan
                    && group.limit == pool.limit
                    && group.window_minutes == window_minutes
            })
            .ok_or_else(|| {
                anyhow!(
                    "{named} has no measured lanes against the {length} {harness} window in \
                     the lookback; it cannot be sized"
                )
            })?;
        let ratio = group
            .tokens_per_percent
            .as_ref()
            .map(|split| split.total)
            .ok_or_else(|| {
                anyhow!("{named}'s measured lanes were apportioned no percent; it cannot be sized")
            })?;
        let median = group.tokens_per_lane.median;
        let per = |tokens_per_percent: Option<f64>| {
            tokens_per_percent
                .filter(|ratio| *ratio > 0.0)
                .map_or(f64::INFINITY, |ratio| median / ratio)
        };
        let percent_per_lane = allowance::PercentBounds {
            estimate: median / ratio.estimate,
            at_least: ratio.at_most.map_or(0.0, |ratio| median / ratio),
            at_most: per(ratio.at_least),
        };
        let lanes = planned.lanes as f64;
        sized.push(allowance::ForecastLanes {
            model: planned.model.clone(),
            variant: planned.variant.clone(),
            lanes: planned.lanes,
            measured_lanes: group.lanes,
            median_lane_tokens: median,
            tokens_per_percent: ratio,
            percent_per_lane,
            median_duration_minutes: group.median_duration_minutes,
            percent: allowance::PercentBounds {
                estimate: percent_per_lane.estimate * lanes,
                at_least: percent_per_lane.at_least * lanes,
                at_most: percent_per_lane.at_most * lanes,
            },
        });
    }
    let percent = sized
        .iter()
        .fold(allowance::PercentBounds::default(), |sum, lanes| {
            sum + lanes.percent
        });
    let total_lanes = plan.iter().map(|planned| planned.lanes).sum::<usize>();
    let concurrency = concurrency.unwrap_or(total_lanes).clamp(1, total_lanes);
    // The mix's average lane spends its percent over its duration; that many
    // lanes at once is the window's pace.
    let pace = |pick: fn(&allowance::PercentBounds) -> f64| {
        let per_minute = sized
            .iter()
            .map(|lanes| {
                lanes.lanes as f64 * pick(&lanes.percent_per_lane)
                    / lanes.median_duration_minutes.max(1.0)
            })
            .sum::<f64>();
        per_minute / total_lanes as f64 * concurrency as f64
    };
    let percent_per_minute = allowance::PercentBounds {
        estimate: pace(|bounds| bounds.estimate),
        at_least: pace(|bounds| bounds.at_least),
        at_most: pace(|bounds| bounds.at_most),
    };
    let now = Utc::now();
    let reset_since_observed = latest.resets_at.is_some_and(|reset| reset <= now);
    let remaining = if reset_since_observed {
        allowance::PercentBounds {
            estimate: 100.0,
            at_least: 100.0,
            at_most: 100.0,
        }
    } else {
        let half = if latest.used_percent.fract() == 0.0 {
            0.5
        } else {
            0.0
        };
        let left = (100.0 - latest.used_percent).max(0.0);
        allowance::PercentBounds {
            estimate: left,
            at_least: (left - half).max(0.0),
            at_most: (left + half).min(100.0),
        }
    };
    let minutes = |left: f64, pace: f64| {
        if pace > 0.0 {
            left / pace
        } else {
            f64::INFINITY
        }
    };
    let minutes_to_exhaustion = allowance::PercentBounds {
        estimate: minutes(remaining.estimate, percent_per_minute.estimate),
        at_least: minutes(remaining.at_least, percent_per_minute.at_most),
        at_most: minutes(remaining.at_most, percent_per_minute.at_least),
    };
    let fits = if percent.at_most <= remaining.at_least {
        allowance::Fit::Yes
    } else if percent.at_least > remaining.at_most {
        allowance::Fit::No
    } else {
        allowance::Fit::Maybe
    };
    let exhausted_before_reset = latest
        .resets_at
        .filter(|_| !reset_since_observed)
        .map(|reset| (reset - now).num_seconds() as f64 / 60.0 > minutes_to_exhaustion.estimate);
    Ok(allowance::AllowanceForecast {
        schema: allowance::FORECAST_SCHEMA,
        lookback,
        window: quota,
        window_state: allowance::ForecastWindow {
            pool,
            window_minutes,
            observed_at: latest.at,
            used_percent: latest.used_percent,
            resets_at: latest.resets_at,
            remaining_percent: remaining,
            reset_since_observed,
        },
        lanes_read: rates.lanes_read,
        plan: sized,
        concurrency,
        percent,
        fits,
        percent_per_minute,
        minutes_to_exhaustion,
        exhausted_before_reset,
    })
}

/// A session as relationship chains name it: its harness and its native id.
type RelationNode = usage::SessionNode;

/// The node a session is, and the node of the parent its recording names.
fn relation_of(session: &Session) -> (RelationNode, Option<RelationNode>) {
    (
        (session.harness().to_owned(), session.id.clone()),
        window::parent_in_harness(session).map(|(harness, parent, _)| (harness, parent)),
    )
}

/// Follow each session's named parent to the end of its chain: through the
/// sessions given, then through the store of the harness that names it, a
/// level of the chains at a time so each level's launch markers are one
/// batched question per backend. A parent that harness's store does not
/// hold ends the chain under its own id and is reported unresolved; a cycle
/// ends it at the session that closes it. The second map says, per session
/// given, whether the store holds the session its chain ends at.
fn session_relations(
    backends: &[Box<dyn Backend>],
    named: impl IntoIterator<Item = (RelationNode, Option<RelationNode>)>,
) -> (
    usage::SessionRelations,
    std::collections::BTreeMap<RelationNode, bool>,
) {
    const MAX_DEPTH: usize = 32;
    let mut parents: HashMap<RelationNode, Option<RelationNode>> = named.into_iter().collect();
    let nodes = parents.keys().cloned().collect::<Vec<_>>();
    let mut unresolved = HashSet::new();
    for _ in 0..MAX_DEPTH {
        let level: std::collections::BTreeSet<RelationNode> = parents
            .values()
            .flatten()
            .filter(|parent| !parents.contains_key(*parent))
            .cloned()
            .collect();
        if level.is_empty() {
            break;
        }
        let mut found = Vec::new();
        for node in level {
            match resolve_relative_in(backends, &node.0, &node.1) {
                Some(session) => found.push((node, session)),
                None => {
                    unresolved.insert(node.clone());
                    parents.insert(node, None);
                }
            }
        }
        declare_relatives(backends, found.iter_mut().map(|(_, found)| found));
        for (node, found) in found {
            let (_, parent) = relation_of(&found.session);
            parents.insert(node, parent);
        }
    }
    let mut roots = std::collections::BTreeMap::new();
    let mut resolved = std::collections::BTreeMap::new();
    for node in nodes {
        let mut current = node.clone();
        let mut seen = HashSet::from([current.clone()]);
        for _ in 0..MAX_DEPTH {
            match parents.get(&current).cloned().flatten() {
                Some(parent) if seen.insert(parent.clone()) => current = parent,
                _ => break,
            }
        }
        resolved.insert(node.clone(), !unresolved.contains(&current));
        if current != node {
            roots.insert(node, current);
        }
    }
    (usage::SessionRelations::new(roots), resolved)
}

/// The session `id` of `harness` another session names, from the stores of
/// that harness and supplied inputs, which hold sessions of every harness.
fn resolve_relative_in(
    backends: &[Box<dyn Backend>],
    harness: &str,
    id: &str,
) -> Option<ResolvedSession> {
    let indices = backends
        .iter()
        .enumerate()
        .filter(|(_, backend)| matches!(backend.harness(), "input") || backend.harness() == harness)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    if indices.is_empty() {
        return None;
    }
    resolve_from_sources(backends, id, &indices, true)
        .ok()
        .filter(|found| found.session.harness() == harness)
}

/// Event keys read per session of a related pair when its exact union is
/// asked for: the most a key read accepts.
const OVERLAP_KEY_LIMIT: usize = 10_000;

/// Add to each session the fork origins its harness's store declares outside
/// the recording a listing reads, and, when the answer uses `parents`, the
/// launch marker the first prompt of each session the store relates to no
/// other opens with: one batched question per backend each.
fn declare_origins(
    backends: &[Box<dyn Backend>],
    origins: &[usize],
    sessions: &mut [Session],
    parents: bool,
) {
    for (index, backend) in backends.iter().enumerate() {
        let positions: Vec<usize> = (0..sessions.len())
            .filter(|position| origins[*position] == index)
            .collect();
        let held: Vec<&Session> = positions
            .iter()
            .map(|position| &sessions[*position])
            .collect();
        if let Ok(declared) = backend.declared_origins(&held) {
            for (position, declared) in positions.iter().zip(declared) {
                sessions[*position].declare_origins(declared);
            }
        }
        if !parents {
            continue;
        }
        let unrelated: Vec<usize> = positions
            .into_iter()
            .filter(|position| window::declared_parent(&sessions[*position]).is_none())
            .collect();
        let held: Vec<&Session> = unrelated
            .iter()
            .map(|position| &sessions[*position])
            .collect();
        for (position, marker) in unrelated.iter().zip(backend.first_prompt_markers(&held)) {
            if let Some(marker) = marker {
                sessions[*position].declare_launch_parent_read(marker);
            }
        }
    }
}

/// Add to each resolved session the fork origins its harness's store
/// declares outside its recording, then read the launch marker of each one
/// the store relates to no other: one batched question per backend each.
fn declare_relatives<'a>(
    backends: &[Box<dyn Backend>],
    resolved: impl IntoIterator<Item = &'a mut ResolvedSession>,
) {
    let mut by_backend: Vec<Vec<&mut ResolvedSession>> =
        backends.iter().map(|_| Vec::new()).collect();
    for found in resolved {
        by_backend[found.backend_index].push(found);
    }
    for (backend, mut found) in backends.iter().zip(by_backend) {
        if found.is_empty() {
            continue;
        }
        let held: Vec<&Session> = found.iter().map(|found| &found.session).collect();
        if let Ok(declared) = backend.declared_origins(&held) {
            for (found, declared) in found.iter_mut().zip(declared) {
                found.session.declare_origins(declared);
            }
        }
        let unrelated: Vec<&mut ResolvedSession> = found
            .into_iter()
            .filter(|found| window::declared_parent(&found.session).is_none())
            .collect();
        if unrelated.is_empty() {
            continue;
        }
        let held: Vec<&Session> = unrelated.iter().map(|found| &found.session).collect();
        let markers = backend.first_prompt_markers(&held);
        for (found, marker) in unrelated.into_iter().zip(markers) {
            if let Some(marker) = marker {
                found.session.declare_launch_parent_read(marker);
            }
        }
    }
}

/// Read the launch marker of one session's first prompt, for an answer about
/// that session alone: its usage notes say what a marker it opens with names.
fn declare_session_launch_marker(backend: &dyn Backend, session: &mut Session) {
    if let Some(Some(marker)) = backend.first_prompt_markers(&[session]).into_iter().next() {
        session.declare_launch_parent_read(marker);
    }
}

pub(crate) fn selection_record(selection: &SessionSelection<'_>, limit: usize) -> SelectionRecord {
    let (scope, project) = match selection.within {
        Where::Here => (SelectedScope::Here, std::env::current_dir().ok()),
        Where::Project(path) => (SelectedScope::Project, Some(path.to_path_buf())),
        Where::Global => (SelectedScope::Global, None),
    };
    let filters = &selection.filters;
    SelectionRecord {
        scope,
        project,
        harness: selection.harness.map(str::to_owned),
        model: filters.model.map(str::to_owned),
        launch: filters.launch,
        directory: filters.directory.map(str::to_owned),
        activity: (filters.since.is_some() || filters.until.is_some()).then_some(ActivityWindow {
            since: filters.since,
            until: filters.until,
        }),
        sort: selection.sort,
        limit,
        search: filters.search.map(str::to_owned),
    }
}

/// Visit selected sessions through the backend that discovered each occurrence.
pub fn visit_event_sessions(
    backends: &[Box<dyn Backend>],
    selection: &SessionSelection<'_>,
    visit: &mut dyn FnMut(&dyn Backend, &Session) -> Result<()>,
) -> Result<SessionList> {
    let scope = selection.within.resolve()?;
    let listed = list_scoped(
        backends,
        selection.harness,
        scope.as_ref(),
        selection.limit.unwrap_or(DEFAULT_LIST_LIMIT),
        &selection.filters,
        selection.sort,
    )?;
    for (session, origin) in listed.sessions.iter().zip(listed.origins.iter()) {
        visit(backends[*origin].as_ref(), session)?;
    }
    Ok(SessionList {
        schema: LIST_SCHEMA,
        full_search: None,
        sort: selection.sort,
        activity: (selection.filters.since.is_some() || selection.filters.until.is_some())
            .then_some(ActivityWindow {
                since: selection.filters.since,
                until: selection.filters.until,
            }),
        sessions: listed.sessions,
        artifacts: listed.artifacts,
        unavailable: listed.unavailable,
        unreadable: listed.unreadable,
        unsearched: listed.unsearched,
        partial_search: listed.partial_search,
        scanned: listed.scanned,
        scan_truncated: listed.scan_truncated,
        unplaced: Unplaced::from_directories(listed.unplaced),
    })
}

/// Visit one resolved session through its owning backend.
pub fn visit_event_session(
    backends: &[Box<dyn Backend>],
    selection: Selection<'_>,
    visit: &mut dyn FnMut(&dyn Backend, &Session) -> Result<()>,
) -> Result<()> {
    let resolved = selection.resolve(backends)?;
    visit(backends[resolved.backend_index].as_ref(), &resolved.session)
}
