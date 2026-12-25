//! The repository side of an attribution: its worktrees and remotes, the
//! commits evidence may name, and which commit an observed sha names.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anyhow::Result;
use sha2::{Digest, Sha256};

use super::{CommitFacts, Params, Via};
use crate::git_reader::{Commit, CommitSet, DefaultBranchSource, GitReader, Resolution, Worktree};
use crate::scope::Scope;
use crate::span::Instant;

/// Cache scope for observed-sha resolution: the commit universe and the
/// digest-matching thresholds that determine resolution results.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ResolveScope {
    universe: [u8; 32],
    edit_lines: usize,
    edit_overlap_bits: u64,
}

impl ResolveScope {
    fn of(universe: &Universe, params: &Params) -> Self {
        let overlap = if params.edit_overlap == 0.0 {
            0.0
        } else {
            params.edit_overlap
        };
        Self {
            universe: universe.fingerprint,
            edit_lines: params.edit_lines,
            edit_overlap_bits: overlap.to_bits(),
        }
    }
}

type ResolvedEntry = Option<(String, Via)>;
type ResolveCache = HashMap<ResolveScope, HashMap<String, ResolvedEntry>>;

/// One repository, read through `git`, read-only.
pub struct Repository {
    reader: GitReader,
    scope: Scope,
    /// The main worktree's directory.
    pub root: PathBuf,
    /// The live worktrees, the main one first.
    pub worktrees: Vec<Worktree>,
    /// The remotes' URLs, normalized by [`normalize_remote`].
    pub remotes: BTreeSet<String>,
    /// The local name of the branch work is measured against.
    pub default_branch: Option<String>,
    resolved: RefCell<ResolveCache>,
    lifetimes: RefCell<BTreeMap<String, (Instant, Instant)>>,
}

/// The commits evidence may name, as a set and as the partition weighs
/// them.
pub(crate) struct Universe {
    pub set: CommitSet,
    pub facts: Vec<CommitFacts>,
    fingerprint: [u8; 32],
}

impl Universe {
    fn new(set: CommitSet, facts: Vec<CommitFacts>) -> Self {
        let mut hasher = Sha256::new();
        for commit in &set.commits {
            hasher.update((commit.sha.len() as u64).to_le_bytes());
            hasher.update(commit.sha.as_bytes());
        }
        let digest = hasher.finalize();
        let mut fingerprint = [0_u8; 32];
        fingerprint.copy_from_slice(&digest);
        Self {
            set,
            facts,
            fingerprint,
        }
    }
}

impl Repository {
    /// The repository holding `directory`, `None` when `git` is not
    /// installed.
    pub fn open(directory: &Path) -> Result<Option<Self>> {
        match GitReader::at(directory)? {
            Some(reader) => Self::with_reader(reader, directory).map(Some),
            None => Ok(None),
        }
    }

    /// The repository holding `directory`, read through `reader`.
    pub fn with_reader(reader: GitReader, directory: &Path) -> Result<Self> {
        let worktrees = reader.worktrees()?;
        let root = worktrees
            .first()
            .map(|worktree| worktree.path.clone())
            .unwrap_or_else(|| directory.to_owned());
        let scope = Scope::at(&root)?;
        let remotes = reader
            .remote_urls()?
            .iter()
            .filter_map(|url| normalize_remote(url))
            .collect();
        // A remote's head names the branch as `<remote>/<name>`.
        let default_branch = reader.default_branch()?.map(|branch| {
            let remote = branch.source == DefaultBranchSource::OriginHead;
            match branch.name.split_once('/') {
                Some((_, name)) if remote => name.to_owned(),
                _ => branch.name,
            }
        });
        Ok(Self {
            reader,
            scope,
            root,
            worktrees,
            remotes,
            default_branch,
            resolved: RefCell::new(HashMap::new()),
            lifetimes: RefCell::new(BTreeMap::new()),
        })
    }

    pub fn reader(&self) -> &GitReader {
        &self.reader
    }

    /// Whether a directory belongs to the repository: `Some` for one that
    /// exists, as git places it; `None` for one that is gone, which nothing
    /// left on disk can place.
    pub fn holds(&self, directory: &Path) -> Option<bool> {
        directory.exists().then(|| self.scope.contains(directory))
    }

    /// Whether a remote URL a recording names is one of the repository's.
    pub fn has_remote(&self, url: &str) -> bool {
        normalize_remote(url).is_some_and(|url| self.remotes.contains(&url))
    }

    /// Admit evidence for each commit over its `(from, to)` lifetime, a
    /// pull request's, besides its own window: the commits stand for work
    /// a squash or rebase made again under new shas, after it happened.
    /// This replaces any lifetimes set before.
    pub fn set_lifetimes(&self, lifetimes: BTreeMap<String, (Instant, Instant)>) {
        *self.lifetimes.borrow_mut() = lifetimes;
        self.resolved.borrow_mut().clear();
    }

    /// The commits whose windows meet `[from, to]`.
    pub(crate) fn universe(&self, from: Instant, to: Instant, params: &Params) -> Result<Universe> {
        let mut set = self
            .reader
            .commits_between(from - params.lookahead, to + params.lookback)?;
        // A widened commit may lie outside the walk: its window reaches
        // back over the lifetime.
        let lifetimes = self.lifetimes.borrow().clone();
        for (sha, lifetime) in &lifetimes {
            if set.commits.iter().any(|commit| commit.sha == *sha) {
                continue;
            }
            let Ok(commit) = self.reader.commit(sha) else {
                continue;
            };
            let facts = facts_of(&commit, Some(*lifetime));
            let (low, high) = facts.window(params);
            if low <= to && high >= from {
                let at = set
                    .commits
                    .iter()
                    .position(|held| held.committer_time > commit.committer_time)
                    .unwrap_or(set.commits.len());
                set.commits.insert(at, commit);
            }
        }
        let facts = set
            .commits
            .iter()
            .map(|commit| facts_of(commit, lifetimes.get(&commit.sha).copied()))
            .collect();
        Ok(Universe::new(set, facts))
    }

    /// The commits the repository's history names on each of `branches`:
    /// those a live branch holds beyond the default branch, and those a
    /// merge committed at or after `since` says it brought from the branch.
    /// The default branch itself is named by neither.
    pub(crate) fn branch_commits(
        &self,
        branches: &BTreeSet<String>,
        since: Instant,
    ) -> Result<BTreeMap<String, BTreeSet<String>>> {
        let mut known: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let wanted = |branch: &str| {
            branches.contains(branch) && self.default_branch.as_deref() != Some(branch)
        };
        for branch in branches.iter().filter(|branch| wanted(branch)) {
            if let Some(commits) = self.reader.branch_commits(branch)? {
                known.entry(branch.clone()).or_default().extend(commits);
            }
        }
        for merged in self.reader.merged_branches(since)? {
            if wanted(&merged.branch) {
                known
                    .entry(merged.branch)
                    .or_default()
                    .extend(merged.commits);
            }
        }
        Ok(known)
    }

    /// The commits each of `branches` received on its first-parent history
    /// at or after `since`, the default branch included.
    pub(crate) fn arrivals(
        &self,
        branches: &BTreeSet<String>,
        since: Instant,
    ) -> Result<BTreeMap<String, BTreeSet<String>>> {
        let mut arrived = BTreeMap::new();
        for branch in branches {
            if let Some(commits) = self.reader.first_parent_commits(branch, since)? {
                arrived.insert(branch.clone(), commits.into_iter().collect());
            }
        }
        Ok(arrived)
    }

    /// The commit of `universe` an observed sha names: the commit itself, or
    /// a commit with its stable patch id while the observed object exists,
    /// or else the commit that adds at least [`Params::edit_overlap`] of the
    /// lines the observed object adds. Several candidates resolve to the
    /// newest.
    pub(crate) fn resolve(
        &self,
        universe: &Universe,
        observed: &str,
        params: &Params,
    ) -> Result<Option<(String, Via)>> {
        self.resolve_all(universe, &[observed], params)?;
        let scope = ResolveScope::of(universe, params);
        Ok(self.resolved.borrow()[&scope][observed].clone())
    }

    /// Resolve each of `observed` as [`Repository::resolve`] does, with one
    /// read of each kind for them all; later lookups take what it found.
    pub(crate) fn resolve_all(
        &self,
        universe: &Universe,
        observed: &[&str],
        params: &Params,
    ) -> Result<()> {
        let scope = ResolveScope::of(universe, params);
        let mut fresh: Vec<&str> = {
            let resolved = self.resolved.borrow();
            let cached = resolved.get(&scope);
            observed
                .iter()
                .copied()
                .filter(|observed| cached.is_none_or(|map| !map.contains_key(*observed)))
                .collect()
        };
        if fresh.is_empty() {
            return Ok(());
        }
        fresh.sort_unstable();
        fresh.dedup();
        let resolutions = self.reader.resolve_all(&universe.set, &fresh)?;
        let mut settled: Vec<(&str, Option<(String, Via)>)> = Vec::new();
        let mut unmatched: Vec<&str> = Vec::new();
        for (observed, resolution) in fresh.into_iter().zip(resolutions) {
            match resolution {
                Resolution::Exact { sha } => settled.push((observed, Some((sha, Via::Exact)))),
                Resolution::PatchEquivalent { candidates, .. } => settled.push((
                    observed,
                    candidates.last().map(|sha| (sha.clone(), Via::PatchId)),
                )),
                Resolution::Unresolved {
                    reason: crate::git_reader::Unresolved::Missing,
                } => settled.push((observed, None)),
                Resolution::Unresolved { .. } => unmatched.push(observed),
            }
        }
        let commits = self.reader.commits_named(&unmatched);
        for (observed, commit) in unmatched.into_iter().zip(commits) {
            let resolved = commit.and_then(|commit| by_digests(universe, &commit, params));
            settled.push((observed, resolved));
        }
        let mut resolved = self.resolved.borrow_mut();
        let cache = resolved.entry(scope).or_default();
        for (observed, resolution) in settled {
            cache.insert(observed.to_owned(), resolution);
        }
        Ok(())
    }

    /// Which of `names` name a commit the repository holds.
    pub(crate) fn names_commits(&self, names: &BTreeSet<String>) -> Result<BTreeSet<String>> {
        self.reader.existing_commits(names)
    }
}

/// The commit of `universe` that adds at least [`Params::edit_overlap`] of
/// the lines `commit` adds, the newest of several.
fn by_digests(universe: &Universe, commit: &Commit, params: &Params) -> Option<(String, Via)> {
    let added: BTreeSet<u64> = commit
        .paths
        .iter()
        .flat_map(|path| path.added.iter().copied())
        .collect();
    if added.len() < params.edit_lines {
        return None;
    }
    let best = universe
        .facts
        .iter()
        .filter(|candidate| candidate.sha != commit.sha && !candidate.merge)
        .map(|candidate| {
            let shared = candidate
                .added
                .iter()
                .filter(|digest| added.contains(digest))
                .count();
            (shared, candidate)
        })
        .filter(|(shared, _)| *shared as f64 >= params.edit_overlap * added.len() as f64)
        .max_by_key(|(shared, candidate)| (*shared, candidate.committer, candidate.sha.clone()));
    best.map(|(_, candidate)| (candidate.sha.clone(), Via::Digests))
}

fn facts_of(commit: &Commit, lifetime: Option<(Instant, Instant)>) -> CommitFacts {
    let mut added: Vec<u64> = commit
        .paths
        .iter()
        .flat_map(|path| path.added.iter().copied())
        .collect();
    added.sort_unstable();
    added.dedup();
    CommitFacts {
        sha: commit.sha.clone(),
        author: commit.author_time,
        committer: commit.committer_time,
        merge: commit.merge,
        added,
        lifetime,
    }
}

/// A remote URL as a host and a path, so the HTTPS and SSH forms of one
/// remote compare equal: no scheme, no user, no `.git` suffix, no trailing
/// slash, lower-cased host.
pub fn normalize_remote(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = match url.split_once("://") {
        Some((_, rest)) => rest.to_owned(),
        // scp-like `user@host:path`.
        None => {
            let (host, path) = url.split_once(':')?;
            if host.contains('/') {
                return None;
            }
            format!("{host}/{path}")
        }
    };
    let rest = match rest.split_once('@') {
        Some((user, after)) if !user.contains('/') => after.to_owned(),
        _ => rest,
    };
    let (host, path) = rest.split_once('/')?;
    let host = host.split(':').next()?.to_ascii_lowercase();
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    (!host.is_empty() && !path.is_empty()).then(|| format!("{host}/{path}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::fs;
    use std::process::Command;
    use tempfile::TempDir;

    fn git(dir: &Path, config: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Fixture Author"])
            .args(["-c", "user.email=author@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(["-c", "core.hooksPath=/dev/null"])
            .env("GIT_CONFIG_GLOBAL", config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn commit_at(dir: &Path, config: &Path, file: &str, body: &str, secs: i64) -> String {
        fs::write(dir.join(file), body).unwrap();
        git(dir, config, &["add", "-A"]);
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Fixture Author"])
            .args(["-c", "user.email=author@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(["-c", "core.hooksPath=/dev/null"])
            .env("GIT_CONFIG_GLOBAL", config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_DATE", format!("{secs} +0000"))
            .env("GIT_COMMITTER_DATE", format!("{secs} +0000"))
            .args(["commit", "-q", "-m", file])
            .output()
            .unwrap();
        assert!(output.status.success());
        git(dir, config, &["rev-parse", "HEAD"])
    }

    #[test]
    fn resolved_cache_is_scoped_by_universe_and_params() {
        let root = TempDir::with_prefix("tapes-repo-cache-").unwrap();
        let config = root.path().join("gitconfig");
        fs::write(&config, "").unwrap();
        let dir = root.path().join("work");
        fs::create_dir(&dir).unwrap();
        git(&dir, &config, &["init", "-q", "-b", "main"]);

        let t1 = 1_700_000_000_i64;
        let t2 = t1 + 24 * 3600;
        let first = commit_at(
            &dir,
            &config,
            "a.rs",
            "fn alpha_one() {}\nfn alpha_two() {}\n",
            t1,
        );
        let second = commit_at(
            &dir,
            &config,
            "b.rs",
            "fn beta_one() {}\nfn beta_two() {}\n",
            t2,
        );

        let reader = GitReader::at(&dir)
            .unwrap()
            .unwrap()
            .with_env("GIT_CONFIG_GLOBAL", &config)
            .with_env("GIT_CONFIG_NOSYSTEM", "1");
        let repository = Repository::with_reader(reader, &dir).unwrap();
        let params = Params::default();

        let ts = |secs| chrono::Utc.timestamp_opt(secs, 0).single().unwrap();
        let first_universe = repository
            .universe(ts(t1 - 60), ts(t1 + 60), &params)
            .unwrap();
        let second_universe = repository
            .universe(ts(t2 - 60), ts(t2 + 60), &params)
            .unwrap();

        assert_eq!(
            repository
                .resolve(&first_universe, &second, &params)
                .unwrap(),
            None
        );
        assert_eq!(
            repository
                .resolve(&second_universe, &second, &params)
                .unwrap(),
            Some((second.clone(), Via::Exact))
        );
        assert_eq!(
            repository
                .resolve(&first_universe, &first, &params)
                .unwrap(),
            Some((first, Via::Exact))
        );
    }
}
