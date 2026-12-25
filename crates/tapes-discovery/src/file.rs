use crate::{DiscoveryError, Harness, IdentityBasis, NativeSession, NativeStore};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, ReadDir};
use std::io::{self, Read};
use std::mem::size_of;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

const INITIAL_OPENING_BYTES: usize = 64 * 1024;
const MAX_OPENING_BYTES: usize = 1024 * 1024;
const MAX_EXACT_FILENAME_CANDIDATES: usize = 1_000;
const MAX_VISITED_ENTRIES: usize = 100_000;
const MAX_DEPTH: usize = 64;
const MAX_RETAINED_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct CandidatePage<R = NativeSession, E = DiscoveryError> {
    pub records: Vec<R>,
    pub scanned: usize,
    pub visited_entries: usize,
    pub complete: bool,
    pub failures: Vec<E>,
    pub unreadable_ids: Vec<String>,
}

impl CandidatePage<NativeSession, DiscoveryError> {
    pub(crate) fn empty() -> Self {
        Self {
            records: Vec::new(),
            scanned: 0,
            visited_entries: 0,
            complete: true,
            failures: Vec::new(),
            unreadable_ids: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct FileEntry {
    path: PathBuf,
    modified: SystemTime,
}

#[derive(Clone, Debug)]
struct Walk {
    /// Which of its catalog's walks this is, counting from one.
    generation: usize,
    /// Candidate files sorted newest modification time first, then by path.
    entries: Vec<FileEntry>,
    /// Indices into `entries` keyed by native filename identity, preserving
    /// discovery order for each identity.
    by_filename_id: HashMap<String, Vec<usize>>,
    scanned: usize,
    complete: bool,
    failures: Vec<DiscoveryError>,
    retained: usize,
    entry_limit: usize,
}

impl Walk {
    fn new(entry_limit: usize) -> Self {
        Self {
            generation: 0,
            entries: Vec::new(),
            by_filename_id: HashMap::new(),
            scanned: 0,
            complete: true,
            failures: Vec::new(),
            retained: 0,
            entry_limit,
        }
    }

    fn finalize(&mut self, harness: Harness) {
        self.entries.sort_by(|left, right| {
            right
                .modified
                .cmp(&left.modified)
                .then(left.path.cmp(&right.path))
        });
        self.by_filename_id.clear();
        for (index, entry) in self.entries.iter().enumerate() {
            if let Some(id) = filename_id(harness, &entry.path) {
                self.by_filename_id.entry(id).or_default().push(index);
            }
        }
    }

    fn fail(&mut self, error: DiscoveryError) {
        self.complete = false;
        let charge = error.to_string().len() + size_of::<DiscoveryError>();
        if self.retained.saturating_add(charge) <= MAX_RETAINED_BYTES {
            self.retained += charge;
            self.failures.push(error);
        } else if !self.failures.iter().any(|failure| {
            matches!(
                failure,
                DiscoveryError::BoundExhausted {
                    bound: "16 MiB retained data",
                    ..
                }
            )
        }) {
            self.failures.push(DiscoveryError::BoundExhausted {
                coordinate: "native store".to_owned(),
                bound: "16 MiB retained data",
            });
        }
    }
}

/// One bounded walk of a file-backed store, shared by every exact lookup,
/// listing and lineage join of one read context. The walk is the same one an
/// uncatalogued lookup makes, taken once: listing membership and a join's
/// answer are the recordings the store held when the walk ran. A named
/// lookup never reports absence from a walk older than itself: a miss in a
/// walk an earlier call took walks again, and that walk replaces the shared
/// one. A recording written later otherwise belongs to the next context,
/// which starts with a new catalog. Nothing is persisted. A catalog belongs
/// to the store root it first walked; a store with another root walks for
/// itself.
#[derive(Debug)]
struct CachedWalk {
    root: PathBuf,
    harness: Harness,
    walk: Arc<Walk>,
}

#[derive(Clone, Debug, Default)]
pub struct StoreCatalog {
    walked: Arc<Mutex<Option<CachedWalk>>>,
    walks: Arc<AtomicUsize>,
}

impl StoreCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many directory walks this catalog has made.
    pub fn walks(&self) -> usize {
        self.walks.load(Ordering::Relaxed)
    }

    fn counted(&self, store: &NativeStore, root: &Path) -> Walk {
        let generation = self.walks.fetch_add(1, Ordering::Relaxed) + 1;
        let mut taken = walk(store, root);
        taken.generation = generation;
        taken
    }

    /// The generation of the walk this catalog shares, the one a lookup,
    /// listing or join answers from now; none before the first walk.
    pub fn generation(&self) -> Option<usize> {
        self.walked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|cached| cached.walk.generation)
    }

    /// The shared walk of `root`, and whether this call took it.
    fn walk(&self, store: &NativeStore, root: &Path) -> (Arc<Walk>, bool) {
        let mut walked = self
            .walked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*walked {
            Some(cached) if cached.root == root && cached.harness == store.harness() => {
                (Arc::clone(&cached.walk), false)
            }
            Some(_) => {
                drop(walked);
                (Arc::new(self.counted(store, root)), true)
            }
            None => {
                let taken = Arc::new(self.counted(store, root));
                *walked = Some(CachedWalk {
                    root: root.to_owned(),
                    harness: store.harness(),
                    walk: Arc::clone(&taken),
                });
                (taken, true)
            }
        }
    }

    /// Walk `root` again, replacing the shared walk when it is this root's.
    fn rewalk(&self, store: &NativeStore, root: &Path) -> Arc<Walk> {
        let mut walked = self
            .walked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let taken = Arc::new(self.counted(store, root));
        if walked
            .as_ref()
            .is_none_or(|cached| cached.root == root && cached.harness == store.harness())
        {
            *walked = Some(CachedWalk {
                root: root.to_owned(),
                harness: store.harness(),
                walk: Arc::clone(&taken),
            });
        }
        taken
    }
}

pub(crate) fn candidates(store: &NativeStore, limit: usize) -> CandidatePage {
    candidates_in(store, &StoreCatalog::new(), limit)
}

pub(crate) fn candidates_in(
    store: &NativeStore,
    catalog: &StoreCatalog,
    limit: usize,
) -> CandidatePage {
    candidates_in_walk(store, catalog, limit).0
}

/// The candidates of `catalog`'s walk of the store, and that walk's
/// generation; none for a store that is one explicit file.
pub(crate) fn candidates_in_walk(
    store: &NativeStore,
    catalog: &StoreCatalog,
    limit: usize,
) -> (CandidatePage, Option<usize>) {
    let walked = store.root().map(|root| catalog.walk(store, root).0);
    let generation = walked.as_ref().map(|walked| walked.generation);
    let page = match (store.file(), walked.as_deref()) {
        (Some(path), Some(walked)) => merge_candidate_pages(
            store,
            explicit_file_candidates(store, path, limit),
            candidates_from_root(store, walked, limit),
            limit,
        ),
        (Some(path), None) => explicit_file_candidates(store, path, limit),
        (None, Some(walked)) => candidates_from_root(store, walked, limit),
        (None, None) => CandidatePage::empty(),
    };
    (page, generation)
}

fn candidates_from_root(store: &NativeStore, walk: &Walk, limit: usize) -> CandidatePage {
    if walk.entries.is_empty() && walk.failures.is_empty() {
        return CandidatePage {
            records: Vec::new(),
            scanned: 0,
            visited_entries: walk.scanned,
            complete: walk.complete,
            failures: Vec::new(),
            unreadable_ids: Vec::new(),
        };
    }

    let mut retained = walk.retained;
    let mut page = CandidatePage {
        records: Vec::new(),
        scanned: 0,
        visited_entries: walk.scanned,
        complete: walk.complete,
        failures: walk.failures.clone(),
        unreadable_ids: Vec::new(),
    };
    let limit = limit.min(MAX_VISITED_ENTRIES);
    let mut seen = HashSet::<String>::new();
    let entry_count = walk.entries.len();
    let mut inspected = 0;
    for entry in &walk.entries {
        if inspected >= limit {
            page.complete = false;
            page_failure(
                store,
                &mut page,
                &mut retained,
                DiscoveryError::BoundExhausted {
                    coordinate: store.coordinate(),
                    bound: "candidate enumeration limit",
                },
            );
            break;
        }
        inspected += 1;
        page.scanned = inspected;
        match probe(store, &entry.path) {
            Ok(Some(session)) => {
                let id_charge = session.id().len() + size_of::<String>();
                if retained.saturating_add(id_charge) > MAX_RETAINED_BYTES {
                    page.complete = false;
                    page_failure(
                        store,
                        &mut page,
                        &mut retained,
                        DiscoveryError::BoundExhausted {
                            coordinate: store.coordinate(),
                            bound: "16 MiB retained data",
                        },
                    );
                    break;
                }
                let is_new = seen.insert(session.id().to_owned());
                retained += id_charge;
                if is_new {
                    let record_charge = session.id().len()
                        + session.store_coordinate().len()
                        + session
                            .locator()
                            .map(|path| path.as_os_str().len())
                            .unwrap_or_default()
                        + session
                            .metadata()
                            .map(|metadata| metadata.to_string().len())
                            .unwrap_or_default()
                        + size_of::<NativeSession>();
                    if retained.saturating_add(record_charge) > MAX_RETAINED_BYTES {
                        page.complete = false;
                        page_failure(
                            store,
                            &mut page,
                            &mut retained,
                            DiscoveryError::BoundExhausted {
                                coordinate: store.coordinate(),
                                bound: "16 MiB retained data",
                            },
                        );
                        break;
                    }
                    retained += record_charge;
                    page.records.push(session);
                }
            }
            Ok(None) => {}
            Err(error) => {
                if let Some(id) = filename_id(store.harness(), &entry.path) {
                    let charge = id.len() + size_of::<String>();
                    if retained.saturating_add(charge) <= MAX_RETAINED_BYTES {
                        retained += charge;
                        page.unreadable_ids.push(id);
                    } else {
                        page.complete = false;
                    }
                }
                page_failure(store, &mut page, &mut retained, error);
                page.complete = false;
            }
        }
    }
    if entry_count > inspected && page.complete {
        page.complete = false;
        page_failure(
            store,
            &mut page,
            &mut retained,
            DiscoveryError::BoundExhausted {
                coordinate: store.coordinate(),
                bound: "candidate enumeration limit",
            },
        );
    }
    page.unreadable_ids.sort();
    page.unreadable_ids.dedup();
    page
}

fn merge_candidate_pages(
    store: &NativeStore,
    mut primary: CandidatePage,
    mut directory: CandidatePage,
    limit: usize,
) -> CandidatePage {
    let mut page = CandidatePage {
        records: Vec::new(),
        scanned: primary.scanned.saturating_add(directory.scanned),
        visited_entries: primary
            .visited_entries
            .saturating_add(directory.visited_entries),
        complete: primary.complete && directory.complete,
        failures: std::mem::take(&mut primary.failures),
        unreadable_ids: std::mem::take(&mut primary.unreadable_ids),
    };
    page.failures.append(&mut directory.failures);
    page.unreadable_ids.append(&mut directory.unreadable_ids);

    let mut seen = HashSet::new();
    let mut records = primary
        .records
        .into_iter()
        .chain(directory.records)
        .filter(|session| seen.insert(session.id().to_owned()))
        .collect::<Vec<_>>();
    records.sort_by(|left, right| {
        session_modified(right)
            .cmp(&session_modified(left))
            .then_with(|| left.locator().cmp(&right.locator()))
    });

    let limit = limit.min(MAX_VISITED_ENTRIES);
    if records.len() > limit {
        page.complete = false;
        if !page.failures.iter().any(|failure| {
            matches!(
                failure,
                DiscoveryError::BoundExhausted {
                    bound: "candidate enumeration limit",
                    ..
                }
            )
        }) {
            page.failures.push(DiscoveryError::BoundExhausted {
                coordinate: store.coordinate(),
                bound: "candidate enumeration limit",
            });
        }
        records.truncate(limit);
    }
    page.records = records;
    page.unreadable_ids.sort();
    page.unreadable_ids.dedup();
    page
}

fn session_modified(session: &NativeSession) -> Option<SystemTime> {
    session
        .locator()
        .and_then(|path| fs::metadata(path).ok())
        .and_then(|metadata| metadata.modified().ok())
}

pub(crate) fn available(store: &NativeStore) -> bool {
    store.file().is_some_and(metadata_available) || store.root().is_some_and(metadata_available)
}

fn metadata_available(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

fn page_failure(
    store: &NativeStore,
    page: &mut CandidatePage,
    retained: &mut usize,
    error: DiscoveryError,
) {
    let charge = size_of::<DiscoveryError>() + error.to_string().len();
    if retained.saturating_add(charge) <= MAX_RETAINED_BYTES {
        *retained += charge;
        page.failures.push(error);
        return;
    }
    page.complete = false;
    if !page.failures.iter().any(|failure| {
        matches!(
            failure,
            DiscoveryError::BoundExhausted {
                bound: "16 MiB retained data",
                ..
            }
        )
    }) {
        page.failures.push(DiscoveryError::BoundExhausted {
            coordinate: store.coordinate(),
            bound: "16 MiB retained data",
        });
    }
}

pub(crate) fn locate_exact(
    store: &NativeStore,
    id: &str,
) -> Result<Option<NativeSession>, DiscoveryError> {
    locate_exact_in(store, &StoreCatalog::new(), id)
}

pub(crate) fn locate_exact_in(
    store: &NativeStore,
    catalog: &StoreCatalog,
    id: &str,
) -> Result<Option<NativeSession>, DiscoveryError> {
    locate_in(store, catalog, id, false)
}

pub(crate) fn locate_named_in(
    store: &NativeStore,
    catalog: &StoreCatalog,
    id: &str,
) -> Result<Option<NativeSession>, DiscoveryError> {
    locate_in(store, catalog, id, true)
}

fn locate_in(
    store: &NativeStore,
    catalog: &StoreCatalog,
    id: &str,
    named: bool,
) -> Result<Option<NativeSession>, DiscoveryError> {
    let live = store.file().map(|path| {
        probe_runtime_file(store, path).and_then(|session| exact_identity(store, path, id, session))
    });
    if let Some(Ok(Some(session))) = &live {
        return Ok(Some(session.clone()));
    }
    let directory = match store.root() {
        Some(root) => {
            let (walked, fresh) = catalog.walk(store, root);
            match locate_exact_using(store, &walked, id, probe) {
                Ok(Some(session)) => Ok(Some(session)),
                _ if named && !fresh => {
                    locate_exact_using(store, &catalog.rewalk(store, root), id, probe)
                }
                missed => missed,
            }
        }
        None => Ok(None),
    };
    match (live, directory) {
        (_, Ok(Some(session))) => Ok(Some(session)),
        (Some(Err(error)), _) => Err(error),
        (_, result) => result,
    }
}

fn exact_identity(
    store: &NativeStore,
    path: &Path,
    id: &str,
    session: Option<NativeSession>,
) -> Result<Option<NativeSession>, DiscoveryError> {
    match session {
        Some(session) if session.id() == id => Ok(Some(session)),
        Some(other) if filename_id(store.harness(), path).as_deref() == Some(id) => {
            Err(DiscoveryError::IdentityMismatch {
                coordinate: store.coordinate(),
                path: path.to_owned(),
                queried: id.to_owned(),
                found: other.id().to_owned(),
            })
        }
        _ => Ok(None),
    }
}

fn explicit_file_candidates(store: &NativeStore, path: &Path, limit: usize) -> CandidatePage {
    let mut page = CandidatePage::empty();
    if limit == 0 {
        page.complete = false;
        page.failures.push(DiscoveryError::BoundExhausted {
            coordinate: store.coordinate(),
            bound: "candidate enumeration limit",
        });
        return page;
    }
    page.visited_entries = 1;
    page.scanned = 1;
    match probe_runtime_file(store, path) {
        Ok(Some(session)) => page.records.push(session),
        Ok(None) => {}
        Err(error) => {
            page.complete = false;
            page.failures.push(error);
        }
    }
    page
}

fn locate_exact_using(
    store: &NativeStore,
    walked: &Walk,
    id: &str,
    mut inspect: impl FnMut(&NativeStore, &Path) -> Result<Option<NativeSession>, DiscoveryError>,
) -> Result<Option<NativeSession>, DiscoveryError> {
    let filename_matches = walked.by_filename_id.get(id).map_or(&[][..], Vec::as_slice);
    if filename_matches.len() > MAX_EXACT_FILENAME_CANDIDATES {
        return Err(DiscoveryError::BoundExhausted {
            coordinate: store.coordinate(),
            bound: "1,000 exact filename candidates",
        });
    }
    let mut mismatch = None;
    let mut read_failure = None;
    for &index in filename_matches {
        let path = &walked.entries[index].path;
        match inspect(store, path).and_then(|session| exact_identity(store, path, id, session)) {
            Ok(Some(session)) => return Ok(Some(session)),
            Err(error @ DiscoveryError::IdentityMismatch { .. }) => {
                mismatch.get_or_insert(error);
            }
            Ok(None) => {}
            Err(error) => {
                read_failure.get_or_insert(error);
            }
        }
    }
    if let Some(error) = mismatch
        .or(read_failure)
        .or_else(|| walked.failures.first().cloned())
    {
        return Err(error);
    }
    Ok(None)
}

fn walk(store: &NativeStore, root: &Path) -> Walk {
    walk_with_entry_limit(store, root, MAX_VISITED_ENTRIES)
}

fn walk_with_entry_limit(store: &NativeStore, root: &Path, entry_limit: usize) -> Walk {
    let mut walk = Walk::new(entry_limit);
    let root_metadata = match fs::metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return walk,
        Err(error) => {
            walk.fail(DiscoveryError::io(
                store.coordinate(),
                "inspect store root",
                &error,
            ));
            return walk;
        }
    };
    if !root_metadata.is_dir() {
        walk.fail(DiscoveryError::InvalidMetadata {
            coordinate: store.coordinate(),
            reason: "store root is not a directory",
        });
        return walk;
    }
    let mut visited = HashSet::new();
    visited.insert((root_metadata.dev(), root_metadata.ino()));
    match store.harness() {
        Harness::Claude => walk_claude(store, root, &mut walk, &mut visited),
        Harness::Codex | Harness::Pi => visit_tree(store, root, 0, &mut walk, &mut visited),
        Harness::Antigravity | Harness::OpenCode => {}
    }
    walk.finalize(store.harness());
    walk
}

fn walk_claude(
    store: &NativeStore,
    root: &Path,
    walk: &mut Walk,
    visited: &mut HashSet<(u64, u64)>,
) {
    let projects = match read_dir(store, root, walk) {
        Some(entries) => entries,
        None => return,
    };
    for entry in projects {
        if entry_limit_reached(root, walk) {
            return;
        }
        let Some((path, metadata)) = entry_metadata(store, entry, walk) else {
            continue;
        };
        if !metadata.is_dir() || !mark_directory(store, &metadata, &path, walk, visited) {
            continue;
        }
        let sessions = match read_dir(store, &path, walk) {
            Some(entries) => entries,
            None => continue,
        };
        for entry in sessions {
            if entry_limit_reached(&path, walk) {
                return;
            }
            let Some((path, metadata)) = entry_metadata(store, entry, walk) else {
                continue;
            };
            if metadata.is_file() && is_jsonl(&path) {
                retain_file(store, path, metadata, walk);
            }
        }
    }
}

fn visit_tree(
    store: &NativeStore,
    directory: &Path,
    depth: usize,
    walk: &mut Walk,
    visited: &mut HashSet<(u64, u64)>,
) {
    if depth >= MAX_DEPTH {
        walk.fail(DiscoveryError::BoundExhausted {
            coordinate: directory.display().to_string(),
            bound: "directory depth 64",
        });
        return;
    }
    let Some(entries) = read_dir(store, directory, walk) else {
        return;
    };
    for entry in entries {
        if entry_limit_reached(directory, walk) {
            return;
        }
        let Some((path, metadata)) = entry_metadata(store, entry, walk) else {
            continue;
        };
        if metadata.is_dir() {
            if mark_directory(store, &metadata, &path, walk, visited) {
                visit_tree(store, &path, depth + 1, walk, visited);
            }
        } else if metadata.is_file() && is_jsonl(&path) && native_filename(store.harness(), &path) {
            retain_file(store, path, metadata, walk);
        }
    }
}

fn entry_limit_reached(path: &Path, walk: &mut Walk) -> bool {
    if walk.scanned < walk.entry_limit {
        return false;
    }
    let bound = entry_limit_name(walk.entry_limit);
    if !walk.failures.iter().any(|error| {
        matches!(
            error,
            DiscoveryError::BoundExhausted {
                bound: observed,
                ..
            } if *observed == bound
        )
    }) {
        walk.fail(DiscoveryError::BoundExhausted {
            coordinate: path.display().to_string(),
            bound,
        });
    }
    true
}

fn entry_limit_name(limit: usize) -> &'static str {
    if limit == MAX_VISITED_ENTRIES {
        "100,000 directory entries"
    } else {
        "injected directory-entry limit"
    }
}

fn read_dir(_store: &NativeStore, path: &Path, walk: &mut Walk) -> Option<ReadDir> {
    match fs::read_dir(path) {
        Ok(entries) => Some(entries),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            walk.fail(DiscoveryError::io(
                path.display().to_string(),
                "read directory",
                &error,
            ));
            None
        }
    }
}

fn entry_metadata(
    store: &NativeStore,
    entry: io::Result<fs::DirEntry>,
    walk: &mut Walk,
) -> Option<(PathBuf, fs::Metadata)> {
    if walk.scanned >= walk.entry_limit {
        walk.complete = false;
        let bound = entry_limit_name(walk.entry_limit);
        if !walk.failures.iter().any(|error| {
            matches!(
                error,
                DiscoveryError::BoundExhausted {
                    bound: observed,
                    ..
                } if *observed == bound
            )
        }) {
            walk.fail(DiscoveryError::BoundExhausted {
                coordinate: store.coordinate(),
                bound,
            });
        }
        return None;
    }
    walk.scanned += 1;
    let entry = match entry {
        Ok(entry) => entry,
        Err(error) => {
            walk.fail(DiscoveryError::io(
                store.coordinate(),
                "read directory entry",
                &error,
            ));
            return None;
        }
    };
    let path = entry.path();
    match fs::metadata(&path) {
        Ok(metadata) => Some((path, metadata)),
        Err(error) => {
            walk.fail(DiscoveryError::io(
                path.display().to_string(),
                "inspect entry",
                &error,
            ));
            None
        }
    }
}

fn mark_directory(
    store: &NativeStore,
    metadata: &fs::Metadata,
    path: &Path,
    walk: &mut Walk,
    visited: &mut HashSet<(u64, u64)>,
) -> bool {
    if visited.insert((metadata.dev(), metadata.ino())) {
        true
    } else {
        let _ = store;
        let _ = path;
        let _ = walk;
        false
    }
}

fn retain_file(store: &NativeStore, path: PathBuf, metadata: fs::Metadata, walk: &mut Walk) {
    let modified = match metadata.modified() {
        Ok(modified) => modified,
        Err(error) => {
            walk.fail(DiscoveryError::io(
                path.display().to_string(),
                "read modification time",
                &error,
            ));
            return;
        }
    };
    let charge = path.as_os_str().len() + size_of::<FileEntry>() + 80;
    if walk.retained.saturating_add(charge) > MAX_RETAINED_BYTES {
        walk.complete = false;
        walk.fail(DiscoveryError::BoundExhausted {
            coordinate: store.coordinate(),
            bound: "16 MiB retained data",
        });
        return;
    }
    walk.retained += charge;
    walk.entries.push(FileEntry { path, modified });
}

fn is_jsonl(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "jsonl")
}

fn native_filename(harness: Harness, path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    match harness {
        Harness::Claude => true,
        Harness::Codex => codex_filename_id(stem).is_some(),
        Harness::Pi => pi_filename_id(stem).is_some(),
        Harness::Antigravity | Harness::OpenCode => false,
    }
}

fn filename_id(harness: Harness, path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    match harness {
        Harness::Claude => Some(stem.to_owned()),
        Harness::Codex => codex_filename_id(stem).map(str::to_owned),
        Harness::Pi => pi_filename_id(stem).map(str::to_owned),
        Harness::Antigravity | Harness::OpenCode => None,
    }
}

fn codex_filename_id(stem: &str) -> Option<&str> {
    let stem = stem.split('_').next()?;
    let rollout = stem.strip_prefix("rollout-")?;
    let stamp = rollout.get(..19)?.as_bytes();
    if !stamp[..4].iter().all(u8::is_ascii_digit)
        || stamp[4] != b'-'
        || !stamp[5..7].iter().all(u8::is_ascii_digit)
        || stamp[7] != b'-'
        || !stamp[8..10].iter().all(u8::is_ascii_digit)
        || stamp[10] != b'T'
        || !stamp[11..13].iter().all(u8::is_ascii_digit)
        || stamp[13] != b'-'
        || !stamp[14..16].iter().all(u8::is_ascii_digit)
        || stamp[16] != b'-'
        || !stamp[17..19].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let mut rest = rollout.get(19..)?;
    if let Some(after_sep) = rest.strip_prefix('-').or_else(|| rest.strip_prefix('.')) {
        let digits = after_sep.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 && after_sep.as_bytes().get(digits) == Some(&b'Z') {
            rest = &after_sep[digits + 1..];
        }
    } else if let Some(after_z) = rest.strip_prefix('Z') {
        rest = after_z;
    }
    rest.strip_prefix('-').filter(|id| !id.is_empty())
}

/// Derive a Pi session identity from its timestamp-prefixed recording filename.
/// The first underscore separates the timestamp from the entire session id.
/// This interprets the filename only and never opens the referenced recording.
pub fn pi_recording_id(path: &Path) -> Option<&str> {
    if path.extension()?.to_str()? != "jsonl" {
        return None;
    }
    pi_filename_id(path.file_stem()?.to_str()?)
}

fn pi_filename_id(stem: &str) -> Option<&str> {
    let (timestamp, id) = stem.split_once('_')?;
    let date = timestamp.get(..10)?;
    (date.as_bytes().get(4) == Some(&b'-')
        && date.as_bytes().get(7) == Some(&b'-')
        && timestamp.contains('T')
        && !id.is_empty())
    .then_some(id)
}

fn probe(store: &NativeStore, path: &Path) -> Result<Option<NativeSession>, DiscoveryError> {
    probe_with_open(store, path, crate::open_regular_file)
}

fn probe_runtime_file(
    store: &NativeStore,
    path: &Path,
) -> Result<Option<NativeSession>, DiscoveryError> {
    probe_file(store, path, false, crate::open_regular_file)
}

fn probe_with_open(
    store: &NativeStore,
    path: &Path,
    open: impl FnOnce(&Path) -> io::Result<File>,
) -> Result<Option<NativeSession>, DiscoveryError> {
    probe_file(store, path, true, open)
}

fn probe_file(
    store: &NativeStore,
    path: &Path,
    require_native_filename: bool,
    open: impl FnOnce(&Path) -> io::Result<File>,
) -> Result<Option<NativeSession>, DiscoveryError> {
    if (require_native_filename && !native_filename(store.harness(), path)) || !is_jsonl(path) {
        return Ok(None);
    }
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(DiscoveryError::io(
                path.display().to_string(),
                "inspect file",
                &error,
            ));
        }
    };
    if !metadata.is_file() {
        return Err(DiscoveryError::InvalidMetadata {
            coordinate: path.display().to_string(),
            reason: "native candidate is not a regular file",
        });
    }
    let mut file = match open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(DiscoveryError::io(
                path.display().to_string(),
                "open file",
                &error,
            ));
        }
    };
    let metadata = file.metadata().map_err(|error| {
        DiscoveryError::io(path.display().to_string(), "inspect opened file", &error)
    })?;
    if !metadata.is_file() {
        return Err(DiscoveryError::InvalidMetadata {
            coordinate: path.display().to_string(),
            reason: "native candidate is not a regular file",
        });
    }
    let bytes = match opening(&mut file, metadata.len()) {
        Ok(bytes) => bytes,
        Err(error) => {
            return Err(DiscoveryError::io(
                path.display().to_string(),
                "read opening",
                &error,
            ));
        }
    };
    let (header_id, lineage) = native_identity(store.harness(), &bytes, path)?;
    let (id, basis) = match header_id {
        Some(id) => (id, IdentityBasis::Header),
        None => (
            filename_id(store.harness(), path).ok_or_else(|| DiscoveryError::InvalidMetadata {
                coordinate: path.display().to_string(),
                reason: "recognized filename has no canonical identifier",
            })?,
            IdentityBasis::Filename,
        ),
    };
    if id.is_empty() || id.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(DiscoveryError::InvalidMetadata {
            coordinate: path.display().to_string(),
            reason: "native filename identity is empty or contains a control character",
        });
    }
    Ok(Some(
        NativeSession::file(
            id,
            store.harness(),
            store.coordinate(),
            path.to_path_buf(),
            basis,
        )
        .with_lineage(lineage),
    ))
}

struct Opening {
    bytes: Vec<u8>,
    reached_eof: bool,
}

fn opening(file: &mut File, size: u64) -> io::Result<Opening> {
    let first = size.min(INITIAL_OPENING_BYTES as u64) as usize;
    let mut bytes = vec![0; first];
    file.read_exact(&mut bytes)?;
    if size <= first as u64 {
        return Ok(Opening {
            bytes,
            reached_eof: true,
        });
    }
    if bytes.contains(&b'\n') {
        return Ok(Opening {
            bytes,
            reached_eof: false,
        });
    }
    let target = size.min(MAX_OPENING_BYTES as u64) as usize;
    bytes.resize(target, 0);
    file.read_exact(&mut bytes[first..])?;
    Ok(Opening {
        bytes,
        reached_eof: size <= MAX_OPENING_BYTES as u64,
    })
}

/// The header fields a Codex child names its parent with.
const CODEX_LINEAGE_FIELDS: [&str; 3] = ["parent_thread_id", "agent_path", "agent_nickname"];

/// The native identity the opening's complete records name, and, for a
/// Codex rollout whose `session_meta` names a parent, the header's
/// `CODEX_LINEAGE_FIELDS`, so a lineage join reads no header again.
///
/// A forked Codex rollout copies its origin's history, `session_meta`
/// included. A later record whose id is the `forked_from_id` of a record
/// already accepted here is that copy: it claims no identity and supplies no
/// lineage. Any other differing id is a conflict.
fn native_identity(
    harness: Harness,
    opening: &Opening,
    path: &Path,
) -> Result<(Option<String>, Option<Value>), DiscoveryError> {
    let complete = if opening.reached_eof {
        opening.bytes.as_slice()
    } else {
        opening
            .bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(&[][..], |index| &opening.bytes[..=index])
    };
    let mut found: Option<String> = None;
    let mut lineage = None;
    let mut origins: Vec<String> = Vec::new();
    for line in complete.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let identity = match harness {
            Harness::Claude if value.get("sessionId").is_some() => Some(identity_string(
                value.get("sessionId"),
                "Claude sessionId",
                path,
            )?),
            Harness::Codex if value.get("type").and_then(Value::as_str) == Some("session_meta") => {
                let payload = value.get("payload");
                let identity = identity_string(
                    payload.and_then(|payload| payload.get("id")),
                    "Codex session_meta id",
                    path,
                )?;
                let inherited = found.as_ref().is_some_and(|own| own != &identity)
                    && origins.contains(&identity);
                if let Some(origin) = payload
                    .and_then(|payload| payload.get("forked_from_id"))
                    .and_then(Value::as_str)
                {
                    origins.push(origin.to_owned());
                }
                if inherited {
                    continue;
                }
                if lineage.is_none() {
                    lineage = payload.and_then(codex_lineage);
                }
                Some(identity)
            }
            Harness::Pi if value.get("type").and_then(Value::as_str) == Some("session") => {
                Some(identity_string(value.get("id"), "Pi session id", path)?)
            }
            _ => None,
        };
        if let Some(identity) = identity {
            if found.as_ref().is_some_and(|prior| prior != &identity) {
                return Err(DiscoveryError::InvalidMetadata {
                    coordinate: path.display().to_string(),
                    reason: "conflicting native identity fields",
                });
            }
            found = Some(identity);
        }
    }
    Ok((found, lineage))
}

/// The `CODEX_LINEAGE_FIELDS` of a `session_meta` payload that names a parent.
fn codex_lineage(payload: &Value) -> Option<Value> {
    payload["parent_thread_id"].is_string().then(|| {
        CODEX_LINEAGE_FIELDS
            .iter()
            .filter_map(|field| {
                let value = payload.get(*field).filter(|value| value.is_string());
                value.map(|value| ((*field).to_owned(), value.clone()))
            })
            .collect::<serde_json::Map<_, _>>()
            .into()
    })
}

fn identity_string(
    value: Option<&Value>,
    field: &'static str,
    path: &Path,
) -> Result<String, DiscoveryError> {
    match value.and_then(Value::as_str) {
        Some(value) if !value.is_empty() && !value.bytes().any(|byte| byte.is_ascii_control()) => {
            Ok(value.to_owned())
        }
        _ => Err(DiscoveryError::InvalidMetadata {
            coordinate: path.display().to_string(),
            reason: field,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Discovery, ResolveError};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    static TEMP_ROOTS: AtomicU64 = AtomicU64::new(0);

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "tapes-discovery-{}-{}-{nonce}",
                std::process::id(),
                TEMP_ROOTS.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(root: &Path, relative: &str, content: &str) -> PathBuf {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    fn padded_identity_record(size: usize, newline: bool) -> String {
        let prefix = "{\"sessionId\":\"header-id\",\"padding\":\"";
        let suffix = if newline { "\"}\n" } else { "\"}" };
        assert!(size >= prefix.len() + suffix.len());
        format!(
            "{prefix}{}{suffix}",
            "x".repeat(size - prefix.len() - suffix.len())
        )
    }

    #[test]
    fn headers_win_over_native_filenames_and_report_their_basis() {
        let temp = Temp::new();
        let path = write(
            temp.path(),
            "claude/project/filename-id.jsonl",
            "{\"sessionId\":\"header-id\"}\n",
        );
        let session = Discovery::new([NativeStore::claude(temp.path().join("claude"))])
            .resolve("header-id")
            .unwrap();
        assert_eq!(session.id(), "header-id");
        assert_eq!(session.identity_basis(), Some(IdentityBasis::Header));
        assert_eq!(session.locator(), Some(path.as_path()));
    }

    #[test]
    fn filename_fallback_requires_a_native_name_and_header_absence() {
        let temp = Temp::new();
        let root = temp.path().join("codex");
        let path = write(
            &root,
            "2026/09/24/rollout-2026-09-24T12-00-00-000Z-00000000-0000-0000-0000-000000000001.jsonl",
            "{\"type\":\"event_msg\"}\n",
        );
        let id = filename_id(Harness::Codex, &path).unwrap();
        let session = NativeStore::codex(root).locate_exact(&id).unwrap().unwrap();
        assert_eq!(session.identity_basis(), Some(IdentityBasis::Filename));
        assert!(filename_id(Harness::Codex, Path::new("export.jsonl")).is_none());
    }

    #[test]
    fn malformed_and_conflicting_native_identity_is_a_failure() {
        let temp = Temp::new();
        let root = temp.path().join("claude");
        write(
            &root,
            "project/name.jsonl",
            "{\"sessionId\":null}\n{\"sessionId\":\"name\"}\n",
        );
        let err = NativeStore::claude(root).locate_exact("name").unwrap_err();
        assert!(matches!(err, DiscoveryError::InvalidMetadata { .. }));
    }

    #[test]
    fn conflicting_native_identity_is_not_replaced_with_a_filename_id() {
        let temp = Temp::new();
        let root = temp.path().join("claude");
        write(
            &root,
            "project/name.jsonl",
            "{\"sessionId\":\"header-one\"}\n{\"sessionId\":\"header-two\"}\n",
        );
        let error = NativeStore::claude(root).locate_exact("name").unwrap_err();
        assert!(matches!(
            error,
            DiscoveryError::InvalidMetadata {
                reason: "conflicting native identity fields",
                ..
            }
        ));
    }

    const FORK: &str = "72000000-0000-7000-8000-000000000001";
    const ORIGIN: &str = "72000000-0000-7000-8000-000000000002";
    const ANCESTOR: &str = "72000000-0000-7000-8000-000000000003";

    fn session_meta(payload: Value) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": "session_meta", "payload": payload})
        )
    }

    /// A Codex store holding one rollout named for the fork's own id.
    fn fork_store(temp: &Temp, body: &str) -> NativeStore {
        let root = temp.path().join("codex");
        write(
            &root,
            &format!("2026/03/04/rollout-2026-03-04T05-06-07-{FORK}.jsonl"),
            body,
        );
        NativeStore::codex(root)
    }

    /// Claim: a fork carrying its origin's `session_meta` resolves by its own
    /// id from its header. Rejects the copy reading as a conflicting identity.
    #[test]
    fn a_fork_resolves_by_its_own_id_past_its_origins_session_meta() {
        let temp = Temp::new();
        let body = session_meta(serde_json::json!({"id": FORK, "forked_from_id": ORIGIN}))
            + &session_meta(serde_json::json!({"id": ORIGIN}));
        let session = fork_store(&temp, &body)
            .locate_exact(FORK)
            .unwrap()
            .unwrap();
        assert_eq!(session.id(), FORK);
        assert_eq!(session.identity_basis(), Some(IdentityBasis::Header));
    }

    /// Claim: a later `session_meta` naming anything but a fork origin is a
    /// conflict. Rejects ignoring every later `session_meta`.
    #[test]
    fn a_session_meta_that_is_no_fork_origin_still_conflicts() {
        let temp = Temp::new();
        let body = session_meta(serde_json::json!({"id": FORK, "forked_from_id": ORIGIN}))
            + &session_meta(serde_json::json!({"id": ANCESTOR}));
        let error = fork_store(&temp, &body).locate_exact(FORK).unwrap_err();
        assert!(matches!(
            error,
            DiscoveryError::InvalidMetadata {
                reason: "conflicting native identity fields",
                ..
            }
        ));
    }

    /// Claim: a fork of a fork resolves through the chain of inherited records.
    /// Rejects accepting only the direct origin.
    #[test]
    fn a_fork_of_a_fork_resolves_through_its_ancestry() {
        let temp = Temp::new();
        let body = session_meta(serde_json::json!({"id": FORK, "forked_from_id": ORIGIN}))
            + &session_meta(serde_json::json!({"id": ORIGIN, "forked_from_id": ANCESTOR}))
            + &session_meta(serde_json::json!({"id": ANCESTOR}));
        let session = fork_store(&temp, &body)
            .locate_exact(FORK)
            .unwrap()
            .unwrap();
        assert_eq!(session.id(), FORK);
    }

    /// The identity and lineage a rollout's opening states.
    fn opening_facts(temp: &Temp, body: &str) -> (Option<String>, Option<Value>) {
        let path = temp
            .path()
            .join(format!("rollout-2026-03-04T05-06-07-{FORK}.jsonl"));
        fs::write(&path, body).unwrap();
        let mut file = File::open(&path).unwrap();
        let opening = opening(&mut file, body.len() as u64).unwrap();
        native_identity(Harness::Codex, &opening, &path).unwrap()
    }

    /// Claim: the first `session_meta` is the identity even when it declares
    /// its own id as its origin. Rejects consulting origins before an identity
    /// is established, which would leave the rollout with none.
    #[test]
    fn the_first_session_meta_is_the_identity_whatever_it_declares() {
        let temp = Temp::new();
        let body = session_meta(serde_json::json!({"id": ORIGIN, "forked_from_id": ORIGIN}));
        let (identity, _) = opening_facts(&temp, &body);
        assert_eq!(identity.as_deref(), Some(ORIGIN));
    }

    /// Claim: an inherited record supplies no lineage. Rejects a parentless
    /// fork adopting the parent its origin names, which would join it as a
    /// child of a session that never spawned it.
    #[test]
    fn an_inherited_session_meta_supplies_no_lineage() {
        let temp = Temp::new();
        let body = session_meta(serde_json::json!({"id": FORK, "forked_from_id": ORIGIN}))
            + &session_meta(serde_json::json!({"id": ORIGIN, "parent_thread_id": ANCESTOR}));
        let (identity, lineage) = opening_facts(&temp, &body);
        assert_eq!(identity.as_deref(), Some(FORK));
        assert_eq!(lineage, None);
    }

    #[test]
    fn complete_unterminated_identity_at_the_opening_bound_wins_over_filename() {
        let temp = Temp::new();
        let root = temp.path().join("claude");
        let path = write(
            &root,
            "project/filename-id.jsonl",
            &padded_identity_record(MAX_OPENING_BYTES, false),
        );
        let session = probe(&NativeStore::claude(&root), &path).unwrap().unwrap();
        assert_eq!(session.id(), "header-id");
        assert_eq!(session.identity_basis(), Some(IdentityBasis::Header));
    }

    #[test]
    fn newline_terminated_identity_at_the_opening_bound_is_complete() {
        let temp = Temp::new();
        let root = temp.path().join("claude");
        let path = write(
            &root,
            "project/filename-id.jsonl",
            &padded_identity_record(MAX_OPENING_BYTES, true),
        );
        let session = probe(&NativeStore::claude(&root), &path).unwrap().unwrap();
        assert_eq!(session.id(), "header-id");
        assert_eq!(session.identity_basis(), Some(IdentityBasis::Header));
    }

    #[test]
    fn a_valid_identity_record_past_the_opening_bound_is_truncated() {
        let temp = Temp::new();
        let root = temp.path().join("claude");
        let path = write(
            &root,
            "project/filename-id.jsonl",
            &padded_identity_record(MAX_OPENING_BYTES + 1, false),
        );
        let mut file = File::open(&path).unwrap();
        let opening = opening(&mut file, (MAX_OPENING_BYTES + 1) as u64).unwrap();
        assert_eq!(opening.bytes.len(), MAX_OPENING_BYTES);
        assert!(!opening.reached_eof);
        assert_eq!(
            native_identity(Harness::Claude, &opening, Path::new("filename-id.jsonl"))
                .unwrap()
                .0,
            None
        );
        let session = probe(&NativeStore::claude(&root), &path).unwrap().unwrap();
        assert_eq!(session.id(), "filename-id");
        assert_eq!(session.identity_basis(), Some(IdentityBasis::Filename));
    }

    #[test]
    fn exact_filename_permission_failure_remains_a_read_error() {
        let temp = Temp::new();
        let root = temp.path().join("claude");
        let path = write(&root, "project/id.jsonl", "{\"sessionId\":\"id\"}\n");
        let store = NativeStore::claude(root);
        let root = store.root().unwrap();
        let error = locate_exact_using(&store, &walk(&store, root), "id", |store, path| {
            probe_with_open(store, path, |_| {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            })
        })
        .unwrap_err();
        assert!(path.exists());
        assert!(matches!(
            error,
            DiscoveryError::Io {
                kind: io::ErrorKind::PermissionDenied,
                ..
            }
        ));
    }

    #[test]
    fn a_mismatch_is_not_replaced_by_a_later_read_failure() {
        let temp = Temp::new();
        let root = temp.path().join("pi");
        write(
            &root,
            "2026-09-23T12-00-00-000Z_id.jsonl",
            "{\"type\":\"session\",\"id\":\"id\"}\n",
        );
        write(
            &root,
            "2026-09-24T12-00-00-000Z_id.jsonl",
            "{\"type\":\"session\",\"id\":\"other\"}\n",
        );
        for day in [23, 24] {
            File::options()
                .write(true)
                .open(root.join(format!("2026-09-{day}T12-00-00-000Z_id.jsonl")))
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(day)))
                .unwrap();
        }
        let store = NativeStore::pi(&root);
        let mut opened = 0;
        let error = locate_exact_using(&store, &walk(&store, &root), "id", |store, path| {
            opened += 1;
            if opened == 1 {
                probe(store, path)
            } else {
                Err(DiscoveryError::TimedOut {
                    coordinate: store.coordinate(),
                })
            }
        })
        .unwrap_err();
        assert_eq!(opened, 2);
        assert!(matches!(error, DiscoveryError::IdentityMismatch { .. }));
    }

    #[test]
    fn a_correct_exact_candidate_wins_after_mismatch_and_read_failure() {
        let temp = Temp::new();
        let root = temp.path().join("pi");
        for day in 1..=3 {
            write(
                &root,
                &format!("2026-09-0{day}T12-00-00-000Z_id.jsonl"),
                "{\"type\":\"session\",\"id\":\"id\"}\n",
            );
        }
        let store = NativeStore::pi(&root);
        let mut inspected = 0;
        let result = locate_exact_using(&store, &walk(&store, &root), "id", |store, path| {
            inspected += 1;
            match inspected {
                1 => {
                    fs::write(path, "{\"type\":\"session\",\"id\":\"other\"}\n").unwrap();
                    probe(store, path)
                }
                2 => Err(DiscoveryError::TimedOut {
                    coordinate: store.coordinate(),
                }),
                _ => probe(store, path),
            }
        });
        assert_eq!(result.unwrap().unwrap().id(), "id");
        assert_eq!(inspected, 3);
    }

    #[test]
    fn pi_filename_identity_preserves_the_entire_native_id() {
        for id in [
            "native_parent",
            "native.parent",
            "native_.parent-2",
            "parent.jsonl",
        ] {
            let temp = Temp::new();
            let root = temp.path().join("pi");
            let name = format!("2026-01-12T10-00-00-000Z_{id}.jsonl");
            let path = write(&root, &name, "{\"type\":\"message\"}\n");
            assert!(native_filename(Harness::Pi, &path));
            assert_eq!(pi_recording_id(&path), Some(id));
            assert_eq!(filename_id(Harness::Pi, &path).as_deref(), Some(id));
            let store = NativeStore::pi(&root);
            let page = store.candidates(10);
            assert_eq!(page.records.len(), 1);
            assert_eq!(page.records[0].id(), id);
            assert_eq!(
                page.records[0].identity_basis(),
                Some(IdentityBasis::Filename)
            );
            assert_eq!(store.locate_exact(id).unwrap().unwrap().id(), id);
            assert!(store.locate_exact("parent").unwrap().is_none());
            fs::write(&path, "{\"type\":\"session\",\"id\":null}\n").unwrap();
            let unreadable = store.candidates(10);
            assert_eq!(unreadable.unreadable_ids, vec![id.to_owned()]);
        }
    }

    #[test]
    fn malformed_unrelated_lines_are_ignored() {
        let temp = Temp::new();
        let root = temp.path().join("pi");
        write(
            &root,
            "2026-09-24T12-00-00-000Z_session-id.jsonl",
            "not json\n{\"type\":\"session\",\"id\":\"session-id\"}\n",
        );
        assert!(NativeStore::pi(root)
            .locate_exact("session-id")
            .unwrap()
            .is_some());
    }

    #[test]
    fn claude_discovers_only_project_level_files() {
        let temp = Temp::new();
        let root = temp.path().join("claude");
        write(&root, "project/top.jsonl", "{\"sessionId\":\"top\"}\n");
        write(
            &root,
            "project/subagents/agent.jsonl",
            "{\"sessionId\":\"child\"}\n",
        );
        let page = NativeStore::claude(root).candidates(1_000);
        assert_eq!(page.records.len(), 1);
        assert_eq!(page.records[0].id(), "top");
    }

    #[test]
    fn injected_directory_entry_limit_stops_the_walk_and_marks_coverage() {
        let temp = Temp::new();
        let root = temp.path().join("claude");
        for index in 0..20 {
            write(
                &root,
                &format!("project/session-{index:02}.jsonl"),
                &format!("{{\"sessionId\":\"session-{index:02}\"}}\n"),
            );
        }
        let walk = walk_with_entry_limit(&NativeStore::claude(&root), &root, 3);
        assert_eq!(walk.scanned, 3);
        assert!(!walk.complete);
        assert!(walk.failures.iter().any(|failure| matches!(
            failure,
            DiscoveryError::BoundExhausted {
                bound: "injected directory-entry limit",
                ..
            }
        )));
    }

    #[test]
    fn missing_root_is_absence_but_wrong_type_is_an_error() {
        let temp = Temp::new();
        let missing = NativeStore::pi(temp.path().join("missing"));
        assert!(missing.candidates(10).complete);
        let file = write(temp.path(), "root", "not a directory");
        let wrong = NativeStore::pi(file).candidates(10);
        assert!(!wrong.complete);
        assert!(matches!(
            wrong.failures.first(),
            Some(DiscoveryError::InvalidMetadata { .. })
        ));
    }

    #[test]
    fn one_prefix_hit_on_an_incomplete_page_is_not_unique() {
        let temp = Temp::new();
        let root = temp.path().join("claude");
        let first = write(
            &root,
            "project/a-needle-one.jsonl",
            "{\"sessionId\":\"needle-one\"}\n",
        );
        File::options()
            .write(true)
            .open(first)
            .unwrap()
            .set_times(
                fs::FileTimes::new().set_modified(SystemTime::now() + Duration::from_secs(86400)),
            )
            .unwrap();
        for index in 0..999 {
            write(
                &root,
                &format!("project/middle-{index:04}.jsonl"),
                &format!("{{\"sessionId\":\"middle-{index:04}\"}}\n"),
            );
        }
        let last = write(
            &root,
            "project/z-needle-two.jsonl",
            "{\"sessionId\":\"needle-two\"}\n",
        );
        File::options()
            .write(true)
            .open(last)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH))
            .unwrap();
        let store = NativeStore::claude(root);
        let resolution = Discovery::new([store]).resolve("needle");
        assert!(
            matches!(&resolution, Err(ResolveError::Incomplete { .. })),
            "{resolution:?}"
        );
    }

    #[test]
    fn exact_identity_is_not_limited_by_prefix_page_size() {
        let temp = Temp::new();
        let root = temp.path().join("claude");
        for index in 0..1_005 {
            write(
                &root,
                &format!("project/id-{index:04}.jsonl"),
                &format!("{{\"sessionId\":\"id-{index:04}\"}}\n"),
            );
        }
        let store = NativeStore::claude(root);
        assert!(store.locate_exact("id-1004").unwrap().is_some());
        assert!(Discovery::new([store]).resolve("id-1004").is_ok());
    }

    #[test]
    fn exact_lookup_opens_no_unrelated_files_and_finds_a_filename_after_the_prefix_cap() {
        let temp = Temp::new();
        let root = temp.path().join("codex");
        let mut ids = Vec::new();
        for index in 0..1_002 {
            let id = format!("00000000-0000-4000-8000-{index:012x}");
            ids.push(id.clone());
            write(
                &root,
                &format!("2026/09/24/rollout-2026-09-24T12-00-00-000Z-{id}.jsonl"),
                &format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\"}}}}\n"),
            );
        }
        let store = NativeStore::codex(root);
        let root = store.root().unwrap();
        let mut prefix_openings = 0;
        for query in ["00000000-0000", "000000000001"] {
            assert!(
                locate_exact_using(&store, &walk(&store, root), query, |_, _| {
                    prefix_openings += 1;
                    Ok(None)
                })
                .unwrap()
                .is_none()
            );
        }
        assert_eq!(prefix_openings, 0);

        let target = ids.last().unwrap();
        let mut exact_openings = 0;
        let session = locate_exact_using(&store, &walk(&store, root), target, |store, path| {
            exact_openings += 1;
            probe(store, path)
        })
        .unwrap()
        .unwrap();
        assert_eq!(session.id(), target);
        assert_eq!(exact_openings, 1);
        assert_eq!(
            Discovery::new([store.clone()])
                .resolve(target)
                .unwrap()
                .id(),
            target
        );

        // Every exact lookup and listing of one read context shares one walk,
        // and answers as an uncatalogued lookup does.
        let catalog = StoreCatalog::new();
        for id in ids.iter().step_by(97).chain([target]) {
            let found = store.locate_exact_in(&catalog, id).unwrap().unwrap();
            assert_eq!(found, store.locate_exact(id).unwrap().unwrap());
        }
        for query in ["00000000-0000", "absent-id"] {
            assert!(store.locate_exact_in(&catalog, query).unwrap().is_none());
        }
        assert_eq!(
            store.candidates_in(&catalog, 10).records,
            store.candidates(10).records
        );
        assert_eq!(catalog.walks(), 1);
        let shared = catalog.clone();
        assert!(store.locate_exact_in(&shared, target).unwrap().is_some());
        assert_eq!(catalog.walks(), 1);
        let other = NativeStore::codex(temp.path().join("elsewhere"));
        assert!(other.locate_exact_in(&catalog, target).unwrap().is_none());
        assert_eq!(catalog.walks(), 2, "another root walks for itself");
    }

    #[test]
    fn resumed_codex_occurrences_share_canonical_identity_and_failure_coverage() {
        use std::time::{Duration, UNIX_EPOCH};
        let temp = Temp::new();
        let root = temp.path().join("codex");
        let id = "00000000-0000-4000-8000-000000000001";
        let suffix = "00000000-0000-4000-8000-000000000002";
        let body = format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\"}}}}\n");
        let older = write(
            &root,
            &format!("rollout-2026-01-01T00-00-00-{id}.jsonl"),
            &body,
        );
        let newer = write(
            &root,
            &format!("rollout-2026-01-02T00-00-00-{id}_{suffix}.jsonl"),
            &body,
        );
        let broken = write(
            &root,
            &format!("rollout-2026-01-03T00-00-00-{id}_{suffix}.jsonl"),
            "{\"type\":\"session_meta\",\"payload\":{\"id\":null}}\n",
        );
        for (path, seconds) in [(&older, 1), (&newer, 2), (&broken, 3)] {
            File::open(path)
                .unwrap()
                .set_times(
                    fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(seconds)),
                )
                .unwrap();
        }
        let store = NativeStore::codex(&root);
        let page = store.candidates(10);
        assert!(!page.complete);
        assert!(page.unreadable_ids.contains(&id.to_owned()));
        assert_eq!(page.records.len(), 1);
        assert_eq!(page.records[0].locator(), Some(newer.as_path()));
        assert_eq!(
            store.locate_exact(id).unwrap().unwrap().locator(),
            Some(newer.as_path())
        );
        assert!(store.locate_exact(suffix).unwrap().is_none());
        assert_eq!(
            NativeStore::codex_file(&older)
                .locate_exact(id)
                .unwrap()
                .unwrap()
                .locator(),
            Some(older.as_path())
        );
        let partial = store.candidates(1);
        assert!(!partial.complete);
        assert!(partial.records.is_empty());
    }

    #[test]
    fn explicit_file_candidate_pages_can_exceed_the_prefix_resolution_cap() {
        let temp = Temp::new();
        let root = temp.path().join("claude");
        for index in 0..1_005 {
            write(
                &root,
                &format!("project/{index:04}-session.jsonl"),
                &format!("{{\"sessionId\":\"page-{index:04}\"}}\n"),
            );
        }
        let page = NativeStore::claude(root).candidates(1_500);
        assert_eq!(page.records.len(), 1_005);
        assert!(page.complete);
    }

    #[test]
    fn opening_probe_stops_before_a_large_tail() {
        let temp = Temp::new();
        let path = write(
            temp.path(),
            "claude/project/id.jsonl",
            &format!("{{\"sessionId\":\"id\"}}\n{}", "x".repeat(4 * 1024 * 1024)),
        );
        let mut file = File::open(path).unwrap();
        let bytes = opening(&mut file, 4 * 1024 * 1024).unwrap();
        assert_eq!(bytes.bytes.len(), INITIAL_OPENING_BYTES);
        assert!(bytes.bytes.len() < 4 * 1024 * 1024);
    }

    #[test]
    fn opened_descriptor_must_be_a_regular_file() {
        let temp = Temp::new();
        let root = temp.path().join("claude");
        let path = write(&root, "project/id.jsonl", "{\"sessionId\":\"id\"}\n");
        let result = probe_with_open(&NativeStore::claude(root), &path, |_| {
            File::open(temp.path())
        });
        assert!(matches!(
            result,
            Err(DiscoveryError::InvalidMetadata {
                reason: "native candidate is not a regular file",
                ..
            })
        ));
    }

    #[test]
    fn permission_failure_is_preserved_as_io_failure() {
        let temp = Temp::new();
        let root = temp.path().join("claude");
        let path = write(&root, "project/id.jsonl", "{\"sessionId\":\"id\"}\n");
        let error = probe_with_open(&NativeStore::claude(root), &path, |_| {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .unwrap_err();
        assert!(matches!(
            error,
            DiscoveryError::Io {
                kind: io::ErrorKind::PermissionDenied,
                ..
            }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_cycle_does_not_loop() {
        use std::os::unix::fs::symlink;
        let temp = Temp::new();
        let root = temp.path().join("pi");
        fs::create_dir_all(root.join("child")).unwrap();
        write(
            &root,
            "child/2026-09-24T12-00-00-000Z_session-id.jsonl",
            "{\"type\":\"session\",\"id\":\"id\"}\n",
        );
        symlink(&root, root.join("child/back")).unwrap();
        let page = NativeStore::pi(root).candidates(10);
        assert_eq!(page.records.len(), 1);
        assert!(page.complete);
    }

    #[cfg(unix)]
    #[test]
    fn non_regular_native_names_are_ignored_without_opening_them() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let temp = Temp::new();
        let root = temp.path().join("claude");
        let fifo = root.join("project/fifo.jsonl");
        fs::create_dir_all(fifo.parent().unwrap()).unwrap();
        let path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        let result = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
        assert_eq!(result, 0);
        let page = NativeStore::claude(root).candidates(10);
        assert!(page.complete);
        assert!(page.records.is_empty());
    }

    #[test]
    fn codex_filename_id_preserves_short_non_uuid_and_long_ids() {
        assert_eq!(
            codex_filename_id(
                "rollout-2026-09-24T12-00-00-000Z-00000000-0000-0000-0000-000000000001"
            ),
            Some("00000000-0000-0000-0000-000000000001")
        );
        assert_eq!(
            codex_filename_id("rollout-2026-03-04T05-06-07-00000000-0000-0000-0000-000000000001"),
            Some("00000000-0000-0000-0000-000000000001")
        );
        assert_eq!(
            codex_filename_id("rollout-2026-01-01T00-00-00-short-id-12345"),
            Some("short-id-12345")
        );
        assert_eq!(
            codex_filename_id("rollout-2026-01-01T00-00-00-non-uuid-session-id-25chr"),
            Some("non-uuid-session-id-25chr")
        );
        assert_eq!(
            codex_filename_id(
                "rollout-2026-01-01T00-00-00-1234567890123456789012345678901234567890-extra"
            ),
            Some("1234567890123456789012345678901234567890-extra")
        );
        assert_eq!(
            codex_filename_id("rollout-2026-01-01T00-00-00-short-id-12345_suffix"),
            Some("short-id-12345")
        );
        assert_eq!(
            codex_filename_id("rollout-2026-09-24T12-00-00Z-short-id"),
            Some("short-id")
        );
        assert_eq!(codex_filename_id("rollout-2026-01-01T00-00-00-"), None);
        assert_eq!(codex_filename_id("rollout-2026-01-01T00-00-00-000Z"), None);
    }

    #[test]
    fn store_catalog_preserves_lookup_order_and_invalidates_on_rewalk() {
        let temp = Temp::new();
        let root = temp.path().join("pi");
        let id = "session-ordered";
        let tie_id = "session-tie";
        let body = format!("{{\"type\":\"session\",\"id\":\"{id}\"}}\n");
        let tie_body = format!("{{\"type\":\"session\",\"id\":\"{tie_id}\"}}\n");

        let older = write(
            &root,
            &format!("2026-01-01T00-00-00-000Z_{id}.jsonl"),
            &body,
        );
        let newer = write(
            &root,
            &format!("2026-01-02T00-00-00-000Z_{id}.jsonl"),
            &body,
        );
        let tie_b = write(
            &root,
            &format!("b/2026-01-03T00-00-00-000Z_{tie_id}.jsonl"),
            &tie_body,
        );
        let tie_a = write(
            &root,
            &format!("a/2026-01-03T00-00-00-000Z_{tie_id}.jsonl"),
            &tie_body,
        );

        let set_mtime = |path: &Path, secs: u64| {
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(
                    fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(secs)),
                )
                .unwrap();
        };
        set_mtime(&older, 10);
        set_mtime(&newer, 20);
        set_mtime(&tie_a, 15);
        set_mtime(&tie_b, 15);

        let store = NativeStore::pi(&root);
        let catalog = StoreCatalog::new();
        assert_eq!(catalog.generation(), None);

        // Newest modification time wins for the same id; equal mtimes break ties
        // by ascending path. Both share the first indexed walk.
        assert_eq!(
            store
                .locate_exact_in(&catalog, id)
                .unwrap()
                .unwrap()
                .locator(),
            Some(newer.as_path())
        );
        assert_eq!(
            store
                .locate_exact_in(&catalog, tie_id)
                .unwrap()
                .unwrap()
                .locator(),
            Some(tie_a.as_path())
        );
        let first_page = store.candidates_in(&catalog, 10);
        assert_eq!(
            first_page
                .records
                .iter()
                .map(|session| session.locator().unwrap())
                .collect::<Vec<_>>(),
            vec![newer.as_path(), tie_a.as_path()]
        );
        assert_eq!(catalog.walks(), 1);
        assert_eq!(catalog.generation(), Some(1));

        // Mutating mtimes and writing a new session does not invalidate
        // un-named exact lookups, preserving single-walk snapshot semantics.
        let late_id = "session-late";
        let late = write(
            &root,
            &format!("2026-01-04T00-00-00-000Z_{late_id}.jsonl"),
            &format!("{{\"type\":\"session\",\"id\":\"{late_id}\"}}\n"),
        );
        set_mtime(&older, 30);
        set_mtime(&late, 40);
        assert!(store.locate_exact_in(&catalog, late_id).unwrap().is_none());
        assert_eq!(
            store
                .locate_exact_in(&catalog, id)
                .unwrap()
                .unwrap()
                .locator(),
            Some(newer.as_path())
        );
        assert_eq!(catalog.walks(), 1);

        // A named lookup miss invalidates the shared walk and rebuilds both the
        // sorted candidate order and the filename-id index.
        assert_eq!(
            store
                .locate_named_in(&catalog, late_id)
                .unwrap()
                .unwrap()
                .locator(),
            Some(late.as_path())
        );
        assert_eq!(catalog.walks(), 2);
        assert_eq!(catalog.generation(), Some(2));
        assert_eq!(
            store
                .locate_exact_in(&catalog, id)
                .unwrap()
                .unwrap()
                .locator(),
            Some(older.as_path())
        );
        let refreshed_page = store.candidates_in(&catalog, 10);
        assert_eq!(
            refreshed_page
                .records
                .iter()
                .map(|session| session.locator().unwrap())
                .collect::<Vec<_>>(),
            vec![late.as_path(), older.as_path(), tie_a.as_path()]
        );
        assert_eq!(catalog.walks(), 2);
    }
}
