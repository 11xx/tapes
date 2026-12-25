use crate::{
    CandidatePage, DiscoveryError, Harness, IdentityBasis, NativeSession, NativeStore,
    NativeStoreKind,
};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, ReadDir};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_ENTRIES: usize = 10_000;
const MAX_CANDIDATES: usize = 1_000;
const DEADLINE: Duration = Duration::from_secs(2);

fn profiles(home: &Path) -> PathBuf {
    home.join("userdata/providers/antigravity")
}

pub(crate) fn is_profile_hash(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn discover_t3_stores(home: &Path) -> Vec<NativeStore> {
    let profiles_dir = profiles(home);
    let entries = match fs::symlink_metadata(&profiles_dir) {
        Ok(info) if info.is_dir() => match fs::read_dir(&profiles_dir) {
            Ok(entries) => entries,
            Err(_) => return vec![NativeStore::antigravity(home)],
        },
        Ok(_) | Err(_) => return vec![NativeStore::antigravity(home)],
    };
    let mut names = Vec::new();
    for (visited, entry) in entries.enumerate() {
        if visited == MAX_ENTRIES {
            return vec![NativeStore::antigravity(home)];
        }
        let Ok(entry) = entry else {
            return vec![NativeStore::antigravity(home)];
        };
        let path = entry.path();
        if let Some(name) = path
            .file_name()
            .and_then(OsStr::to_str)
            .filter(|name| is_profile_hash(name))
        {
            names.push(name.to_owned());
        }
    }
    if names.is_empty() {
        return vec![NativeStore::antigravity(home)];
    }
    names.sort();
    names
        .into_iter()
        .map(|profile| NativeStore::antigravity_account(home, profile))
        .collect()
}

pub(crate) fn available(home: &Path) -> bool {
    !matches!(fs::symlink_metadata(profiles(home)), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

pub(crate) fn available_account(home: &Path, profile: &str, acp_root: &Path) -> bool {
    let profile_dir = profiles(home).join(profile);
    match fs::symlink_metadata(&profile_dir) {
        Ok(info) if info.is_dir() => available_cli(acp_root),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Ok(_) | Err(_) => true,
    }
}

pub(crate) fn available_cli(root: &Path) -> bool {
    match fs::symlink_metadata(root) {
        Ok(info) if info.is_dir() => {
            !matches!(fs::symlink_metadata(root.join("conversations")), Err(error) if error.kind() == io::ErrorKind::NotFound)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Ok(_) | Err(_) => true,
    }
}

fn session_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 36
        && bytes[14] == b'4'
        && matches!(bytes[19], b'8' | b'9' | b'a' | b'b' | b'A' | b'B')
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

fn directory(path: &Path) -> Result<Option<ReadDir>, DiscoveryError> {
    let coordinate = || path.display().to_string();
    match fs::symlink_metadata(path) {
        Ok(info) if info.is_dir() => fs::read_dir(path)
            .map(Some)
            .map_err(|error| DiscoveryError::io(coordinate(), "enumerate profiles", &error)),
        Ok(_) => Err(DiscoveryError::InvalidMetadata {
            coordinate: coordinate(),
            reason: "expected a native directory",
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(DiscoveryError::io(
            coordinate(),
            "inspect directory",
            &error,
        )),
    }
}

fn each_entry(
    directory_path: &Path,
    entries: ReadDir,
    visited: &mut usize,
    mut visit: impl FnMut(&Path, &mut usize) -> Result<(), DiscoveryError>,
) -> Result<(), DiscoveryError> {
    for entry in entries {
        if *visited == MAX_ENTRIES {
            return Err(DiscoveryError::BoundExhausted {
                coordinate: directory_path.display().to_string(),
                bound: "10000 Antigravity profile and conversation directory entries",
            });
        }
        *visited += 1;
        let entry = entry.map_err(|error| {
            DiscoveryError::io(
                directory_path.display().to_string(),
                "read directory entry",
                &error,
            )
        })?;
        visit(&entry.path(), visited)?;
    }
    Ok(())
}

fn conversation_dirs(
    home: &Path,
    visited: &mut usize,
    mut visit: impl FnMut(&Path, ReadDir, &mut usize) -> Result<(), DiscoveryError>,
) -> Result<(), DiscoveryError> {
    let profiles = profiles(home);
    let Some(entries) = directory(&profiles)? else {
        return Ok(());
    };
    each_entry(&profiles, entries, visited, |path, visited| {
        let Some(name) = path.file_name().and_then(OsStr::to_str) else {
            return Ok(());
        };
        if is_profile_hash(name) {
            let acp = path.join("antigravity-acp");
            if directory(path)?.is_some() && directory(&acp)?.is_some() {
                let conversations = acp.join("conversations");
                if let Some(entries) = directory(&conversations)? {
                    visit(&conversations, entries, visited)?;
                }
            }
        }
        Ok(())
    })
}

fn inspect(
    store_coordinate: String,
    store_kind: NativeStoreKind,
    database: &Path,
    id: &str,
) -> Result<NativeSession, DiscoveryError> {
    let coordinate = database.display().to_string();
    let invalid = |reason| DiscoveryError::InvalidMetadata {
        coordinate: coordinate.clone(),
        reason,
    };
    // Only the native identity column participates in discovery.
    if !fs::symlink_metadata(database)
        .map_err(|error| DiscoveryError::io(&coordinate, "inspect database", &error))?
        .is_file()
    {
        return Err(invalid(
            "expected a regular Antigravity conversation database",
        ));
    }
    let command_path = std::path::absolute(database)
        .map_err(|error| DiscoveryError::io(&coordinate, "resolve database location", &error))?;
    let bytes = crate::opencode::run_command_with_xdg(
        OsStr::new("sqlite3"),
        &[
            "-readonly".into(),
            "-batch".into(),
            "-init".into(),
            "/dev/null".into(),
            "-json".into(),
            command_path.into_os_string(),
            "SELECT DISTINCT cascade_id FROM trajectory_meta LIMIT 2".into(),
        ],
        &coordinate,
        None,
        DEADLINE,
    )?;
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&bytes)
        .map_err(|_| invalid("missing or unreadable Antigravity cascade identity"))?;
    let [row] = rows.as_slice() else {
        return Err(invalid(
            "missing or conflicting Antigravity cascade identities",
        ));
    };
    let found = row["cascade_id"]
        .as_str()
        .filter(|found| session_id(found))
        .ok_or_else(|| invalid("malformed Antigravity cascade identity"))?;
    if found != id {
        return Err(DiscoveryError::IdentityMismatch {
            coordinate,
            path: database.to_owned(),
            queried: id.to_owned(),
            found: found.to_owned(),
        });
    }
    Ok(NativeSession::file_with_kind(
        id.to_owned(),
        Harness::Antigravity,
        store_coordinate,
        database.to_owned(),
        IdentityBasis::Database,
        store_kind,
    ))
}

fn duplicate(home: &Path) -> DiscoveryError {
    DiscoveryError::InvalidMetadata {
        coordinate: profiles(home).display().to_string(),
        reason: "ambiguous Antigravity identity in multiple provider profiles",
    }
}

pub(crate) fn locate(home: &Path, id: &str) -> Result<Option<NativeSession>, DiscoveryError> {
    if !session_id(id) {
        return Ok(None);
    }
    let mut found = None;
    let filename = OsString::from(format!("{id}.db"));
    conversation_dirs(home, &mut 0, |dir, _, _| {
        let path = dir.join(&filename);
        match fs::symlink_metadata(&path) {
            Ok(_) if found.is_some() => Err(duplicate(home)),
            Ok(_) => {
                found = Some(path);
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(DiscoveryError::io(
                path.display().to_string(),
                "locate database",
                &error,
            )),
        }
    })?;
    let store_coordinate = format!("antigravity:{}", home.display());
    found
        .map(|path| inspect(store_coordinate, NativeStoreKind::AntigravityAcp, &path, id))
        .transpose()
}

pub(crate) fn locate_account(
    home: &Path,
    profile: &str,
    acp_root: &Path,
    id: &str,
) -> Result<Option<NativeSession>, DiscoveryError> {
    if !session_id(id) {
        return Ok(None);
    }
    let profile_dir = profiles(home).join(profile);
    if directory(&profile_dir)?.is_none() {
        return Ok(None);
    }
    if directory(acp_root)?.is_none() {
        return Ok(None);
    }
    let conversations = acp_root.join("conversations");
    if directory(&conversations)?.is_none() {
        return Ok(None);
    }
    let path = conversations.join(format!("{id}.db"));
    match fs::symlink_metadata(&path) {
        Ok(_) => inspect(
            format!("antigravity:{}#{profile}", home.display()),
            NativeStoreKind::AntigravityAcp,
            &path,
            id,
        )
        .map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(DiscoveryError::io(
            path.display().to_string(),
            "locate database",
            &error,
        )),
    }
}

pub(crate) fn locate_cli(root: &Path, id: &str) -> Result<Option<NativeSession>, DiscoveryError> {
    if !session_id(id) {
        return Ok(None);
    }
    if directory(root)?.is_none() {
        return Ok(None);
    }
    let conversations = root.join("conversations");
    if directory(&conversations)?.is_none() {
        return Ok(None);
    }
    let path = conversations.join(format!("{id}.db"));
    match fs::symlink_metadata(&path) {
        Ok(_) => inspect(
            format!("antigravity-cli:{}", root.display()),
            NativeStoreKind::AntigravityCli,
            &path,
            id,
        )
        .map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(DiscoveryError::io(
            path.display().to_string(),
            "locate database",
            &error,
        )),
    }
}

fn collect_conversation_matches(
    dir: &Path,
    entries: ReadDir,
    visited: &mut usize,
    prefix: Option<&str>,
    matches: &mut BTreeMap<String, Option<PathBuf>>,
) -> Result<(), DiscoveryError> {
    each_entry(dir, entries, visited, |path, _| {
        let Some(id) = path
            .file_name()
            .and_then(OsStr::to_str)
            .and_then(|name| name.strip_suffix(".db"))
            .filter(|id| session_id(id) && prefix.is_none_or(|prefix| id.starts_with(prefix)))
        else {
            return Ok(());
        };
        if let Some(existing) = matches.get_mut(id) {
            *existing = None;
        } else {
            matches.insert(id.to_owned(), Some(path.to_owned()));
        }
        Ok(())
    })
}

fn finish_candidates(
    mut page: CandidatePage,
    matches: BTreeMap<String, Option<PathBuf>>,
    limit: usize,
    store_coordinate: &str,
    store_kind: NativeStoreKind,
    timeout_coordinate: PathBuf,
    on_duplicate: impl Fn() -> DiscoveryError,
) -> CandidatePage {
    let mut duplicates = Vec::new();
    let mut ordered: Vec<(String, PathBuf, std::time::SystemTime)> = Vec::new();
    for (id, path) in matches {
        match path {
            None => duplicates.push(id),
            Some(path) => {
                let modified = fs::symlink_metadata(&path)
                    .ok()
                    .and_then(|meta| meta.modified().ok())
                    .unwrap_or(std::time::UNIX_EPOCH);
                ordered.push((id, path, modified));
            }
        }
    }
    for id in duplicates {
        page.scanned += 1;
        page.complete = false;
        page.unreadable_ids.push(id);
        page.failures.push(on_duplicate());
    }
    ordered.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    if ordered.len() > limit {
        page.complete = false;
        ordered.truncate(limit);
    }
    let started = Instant::now();
    for (id, path, _) in ordered {
        if started.elapsed() >= Duration::from_secs(10) {
            page.complete = false;
            page.failures.push(DiscoveryError::BoundExhausted {
                coordinate: timeout_coordinate.display().to_string(),
                bound: "Antigravity metadata page time",
            });
            break;
        }
        page.scanned += 1;
        match inspect(store_coordinate.to_owned(), store_kind, &path, &id) {
            Ok(record) => page.records.push(record),
            Err(error) => {
                page.complete = false;
                page.unreadable_ids.push(id);
                page.failures.push(error);
            }
        }
    }
    page
}

pub(crate) fn candidates_account(
    home: &Path,
    profile: &str,
    acp_root: &Path,
    limit: usize,
    prefix: Option<&str>,
) -> CandidatePage {
    let mut page = CandidatePage::empty();
    let mut matches = BTreeMap::<String, Option<PathBuf>>::new();
    let limit = limit.min(MAX_CANDIDATES);
    let profile_dir = profiles(home).join(profile);
    let conversations = acp_root.join("conversations");
    let walked = directory(&profile_dir).and_then(|profile_entry| {
        if profile_entry.is_none() || directory(acp_root)?.is_none() {
            return Ok(());
        }
        let Some(entries) = directory(&conversations)? else {
            return Ok(());
        };
        collect_conversation_matches(
            &conversations,
            entries,
            &mut page.visited_entries,
            prefix,
            &mut matches,
        )
    });
    if let Err(error) = walked {
        page.complete = false;
        page.failures.push(error);
        return page;
    }
    finish_candidates(
        page,
        matches,
        limit,
        &format!("antigravity:{}#{profile}", home.display()),
        NativeStoreKind::AntigravityAcp,
        conversations,
        || duplicate(home),
    )
}

pub(crate) fn candidates(home: &Path, limit: usize, prefix: Option<&str>) -> CandidatePage {
    let mut page = CandidatePage::empty();
    let mut matches = BTreeMap::<String, Option<PathBuf>>::new();
    let limit = limit.min(MAX_CANDIDATES);
    let walked = conversation_dirs(home, &mut page.visited_entries, |dir, entries, visited| {
        collect_conversation_matches(dir, entries, visited, prefix, &mut matches)
    });
    if let Err(error) = walked {
        page.complete = false;
        page.failures.push(error);
        // An unvisited profile can hold a second copy of any candidate.
        return page;
    }
    finish_candidates(
        page,
        matches,
        limit,
        &format!("antigravity:{}", home.display()),
        NativeStoreKind::AntigravityAcp,
        profiles(home),
        || duplicate(home),
    )
}

pub(crate) fn candidates_cli(root: &Path, limit: usize, prefix: Option<&str>) -> CandidatePage {
    let mut page = CandidatePage::empty();
    let mut matches = BTreeMap::<String, Option<PathBuf>>::new();
    let limit = limit.min(MAX_CANDIDATES);
    let conversations = root.join("conversations");
    let walked = directory(root).and_then(|root_dir| {
        if root_dir.is_none() {
            return Ok(());
        }
        let Some(entries) = directory(&conversations)? else {
            return Ok(());
        };
        collect_conversation_matches(
            &conversations,
            entries,
            &mut page.visited_entries,
            prefix,
            &mut matches,
        )
    });
    if let Err(error) = walked {
        page.complete = false;
        page.failures.push(error);
        return page;
    }
    finish_candidates(
        page,
        matches,
        limit,
        &format!("antigravity-cli:{}", root.display()),
        NativeStoreKind::AntigravityCli,
        conversations,
        || DiscoveryError::InvalidMetadata {
            coordinate: root.display().to_string(),
            reason: "ambiguous Antigravity identity in conversation store",
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "tapes-discovery-ag-{}-{}-{nonce}",
                std::process::id(),
                TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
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

    #[test]
    fn finish_candidates_retains_duplicate_collisions_past_limit() {
        let temp = Temp::new();
        let dup_id = "a0000000-0000-4000-8000-000000000001";
        let newer_a = "a0000000-0000-4000-8000-000000000002";
        let newer_b = "a0000000-0000-4000-8000-000000000003";
        let db_a = temp.path().join(format!("{newer_a}.db"));
        let db_b = temp.path().join(format!("{newer_b}.db"));
        fs::write(&db_a, "").unwrap();
        fs::write(&db_b, "").unwrap();

        let mut matches = BTreeMap::new();
        matches.insert(dup_id.to_owned(), None);
        matches.insert(newer_a.to_owned(), Some(db_a));
        matches.insert(newer_b.to_owned(), Some(db_b));

        let page = finish_candidates(
            CandidatePage::empty(),
            matches,
            1,
            "antigravity:/test",
            NativeStoreKind::AntigravityAcp,
            temp.path().to_path_buf(),
            || DiscoveryError::InvalidMetadata {
                coordinate: "/test".to_owned(),
                reason: "ambiguous Antigravity identity in multiple provider profiles",
            },
        );
        assert!(!page.complete);
        assert!(
            page.unreadable_ids.iter().any(|id| id == dup_id),
            "duplicate id must not be truncated away: {:?}",
            page.unreadable_ids
        );
        assert!(page.failures.iter().any(|err| matches!(
            err,
            DiscoveryError::InvalidMetadata {
                reason: "ambiguous Antigravity identity in multiple provider profiles",
                ..
            }
        )));
    }

    #[test]
    fn discover_t3_stores_expands_each_hex_profile_and_preserves_labels() {
        let temp = Temp::new();
        let profile_a = "a".repeat(64);
        let profile_b = "b".repeat(64);
        fs::create_dir_all(
            temp.path()
                .join("userdata/providers/antigravity")
                .join(&profile_a)
                .join("antigravity-acp/conversations"),
        )
        .unwrap();
        fs::create_dir_all(
            temp.path()
                .join("userdata/providers/antigravity")
                .join(&profile_b)
                .join("antigravity-acp/conversations"),
        )
        .unwrap();
        fs::create_dir_all(
            temp.path()
                .join("userdata/providers/antigravity/not-a-profile"),
        )
        .unwrap();

        let stores = discover_t3_stores(temp.path());
        assert_eq!(stores.len(), 2);
        assert_eq!(stores[0].store_label(), Some("t3:aaaaaaaa"));
        assert_eq!(stores[1].store_label(), Some("t3:bbbbbbbb"));
        assert_eq!(stores[0].antigravity_profile(), Some(profile_a.as_str()));
        assert_eq!(stores[1].antigravity_profile(), Some(profile_b.as_str()));
        assert_eq!(stores[0].t3_home(), Some(temp.path()));
        assert_eq!(stores[0].kind(), NativeStoreKind::AntigravityAcp);
        assert_eq!(
            stores[0].coordinate(),
            format!("antigravity:{}#{profile_a}", temp.path().display())
        );
        assert!(stores[0].available());
        assert!(stores[1].available());
    }
}
