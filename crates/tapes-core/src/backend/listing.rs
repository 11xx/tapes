use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;

use super::streaming::validate_discovered_identity;
use super::{head_jsonl, open_regular_file, Backend, Listing, NativeIdentity, Query};
use crate::model::{Session, SourceBound, Transcript, Turn};
use agent_tapes_discovery::{
    Discovery, DiscoveryError, Harness as NativeHarness, NativeSession, NativeStore,
};

/// Keep a content search from monopolizing a large machine while still
/// allowing independent file reads to overlap.
const MAX_SEARCH_WORKERS: usize = 8;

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

/// Whether a session parse builds the read's turns, or only the session and
/// the turns its derived title needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParsedTurns {
    All,
    TitleOnly,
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::backend::DEFAULT_READ_BYTES;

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
}
