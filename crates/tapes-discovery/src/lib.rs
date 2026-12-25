//! Bounded discovery of native coding-agent session stores.
//!
//! This crate returns native identity and store location only. Transcript
//! interpretation and any delivery decision belong to its caller.

mod antigravity;
mod command;
mod error;
mod file;
mod opencode;
pub mod transient;

pub use error::DiscoveryError;
pub use file::{pi_recording_id, CandidatePage, StoreCatalog};
pub use opencode::{OpenCodeFlavor, OpenCodeStore};

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// A native harness identity. OpenCode store generations share one harness.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Harness {
    Antigravity,
    Claude,
    Codex,
    OpenCode,
    Pi,
}

impl Harness {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::Pi => "pi",
        }
    }
}

impl std::fmt::Display for Harness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The evidence used to establish a file-backed canonical ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityBasis {
    Header,
    Filename,
    Database,
}

/// The native storage projection selected for a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeStoreKind {
    AntigravityAcp,
    AntigravityCli,
    ClaudeFiles,
    CodexFiles,
    OpenCode(OpenCodeFlavor),
    PiFiles,
}

/// Store configuration captured at construction time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeStore {
    Antigravity {
        t3_home: PathBuf,
    },
    AntigravityAccount {
        t3_home: PathBuf,
        profile: String,
        root: PathBuf,
        label: String,
    },
    AntigravityCli {
        root: PathBuf,
    },
    Claude {
        root: PathBuf,
    },
    Codex {
        root: PathBuf,
    },
    ClaudeFile {
        path: PathBuf,
    },
    CodexFile {
        path: PathBuf,
    },
    Pi {
        root: PathBuf,
    },
    PiFile {
        path: PathBuf,
    },
    PiWithFile {
        root: PathBuf,
        path: PathBuf,
    },
    OpenCode(OpenCodeStore),
}

impl NativeStore {
    /// T3's home directory, containing the managed provider profiles.
    pub fn antigravity(t3_home: impl Into<PathBuf>) -> Self {
        Self::Antigravity {
            t3_home: t3_home.into(),
        }
    }

    /// One T3-managed Antigravity provider profile (`<t3_home>/userdata/providers/antigravity/<profile>/antigravity-acp`).
    pub fn antigravity_account(t3_home: impl Into<PathBuf>, profile: impl Into<String>) -> Self {
        let t3_home = t3_home.into();
        let profile = profile.into();
        let root = t3_home
            .join("userdata/providers/antigravity")
            .join(&profile)
            .join("antigravity-acp");
        let short = &profile[..profile.len().min(8)];
        let label = format!("t3:{short}");
        Self::AntigravityAccount {
            t3_home,
            profile,
            root,
            label,
        }
    }

    /// A standalone Antigravity CLI store directory (`antigravity-cli`),
    /// holding `conversations/` and `brain/` directly.
    pub fn antigravity_cli(root: impl Into<PathBuf>) -> Self {
        Self::AntigravityCli { root: root.into() }
    }

    pub fn claude(root: impl Into<PathBuf>) -> Self {
        Self::Claude { root: root.into() }
    }

    pub fn codex(root: impl Into<PathBuf>) -> Self {
        Self::Codex { root: root.into() }
    }

    /// Use one explicit Claude recording without scanning a directory.
    pub fn claude_file(path: impl Into<PathBuf>) -> Self {
        Self::ClaudeFile { path: path.into() }
    }

    /// Use one explicit Codex recording without scanning a directory.
    pub fn codex_file(path: impl Into<PathBuf>) -> Self {
        Self::CodexFile { path: path.into() }
    }

    pub fn pi(root: impl Into<PathBuf>) -> Self {
        Self::Pi { root: root.into() }
    }

    /// Use one explicit Pi recording without scanning a directory.
    pub fn pi_file(path: impl Into<PathBuf>) -> Self {
        Self::PiFile { path: path.into() }
    }

    /// Add one runtime-selected Pi recording ahead of a configured directory.
    pub fn pi_with_file(root: impl Into<PathBuf>, path: impl Into<PathBuf>) -> Self {
        Self::PiWithFile {
            root: root.into(),
            path: path.into(),
        }
    }

    pub fn opencode(program: impl Into<OsString>) -> Self {
        Self::OpenCode(OpenCodeStore::new(program))
    }

    pub fn opencode_stable(program: impl Into<OsString>) -> Self {
        Self::OpenCode(OpenCodeStore::stable(program))
    }

    pub fn opencode_v2(program: impl Into<OsString>) -> Self {
        Self::OpenCode(OpenCodeStore::v2(program))
    }

    pub fn opencode_stable_at(
        program: impl Into<OsString>,
        data_directory: impl Into<PathBuf>,
    ) -> Self {
        Self::OpenCode(OpenCodeStore::stable_at(program, data_directory))
    }

    pub fn opencode_v2_at(
        program: impl Into<OsString>,
        data_directory: impl Into<PathBuf>,
    ) -> Self {
        Self::OpenCode(OpenCodeStore::v2_at(program, data_directory))
    }

    pub fn harness(&self) -> Harness {
        match self {
            Self::Antigravity { .. }
            | Self::AntigravityAccount { .. }
            | Self::AntigravityCli { .. } => Harness::Antigravity,
            Self::Claude { .. } | Self::ClaudeFile { .. } => Harness::Claude,
            Self::Codex { .. } | Self::CodexFile { .. } => Harness::Codex,
            Self::Pi { .. } | Self::PiFile { .. } | Self::PiWithFile { .. } => Harness::Pi,
            Self::OpenCode(_) => Harness::OpenCode,
        }
    }

    /// Distinguish store generations or host layouts that share one harness.
    pub fn store_label(&self) -> Option<&str> {
        match self {
            Self::Antigravity { .. } => Some("t3"),
            Self::AntigravityAccount { label, .. } => Some(label.as_str()),
            Self::AntigravityCli { .. } => Some("cli"),
            Self::OpenCode(store) => Some(match store.flavor() {
                OpenCodeFlavor::Stable => "stable",
                OpenCodeFlavor::V2 => "v2",
            }),
            _ => None,
        }
    }

    pub fn root(&self) -> Option<&Path> {
        match self {
            Self::Antigravity { t3_home } => Some(t3_home),
            Self::AntigravityAccount { root, .. }
            | Self::AntigravityCli { root }
            | Self::Claude { root }
            | Self::Codex { root }
            | Self::Pi { root }
            | Self::PiWithFile { root, .. } => Some(root),
            Self::ClaudeFile { .. }
            | Self::CodexFile { .. }
            | Self::PiFile { .. }
            | Self::OpenCode(_) => None,
        }
    }

    /// T3 home directory owning a T3-managed Antigravity store, when applicable.
    pub fn t3_home(&self) -> Option<&Path> {
        match self {
            Self::Antigravity { t3_home } | Self::AntigravityAccount { t3_home, .. } => {
                Some(t3_home)
            }
            _ => None,
        }
    }

    /// Provider profile hash for a per-account T3 Antigravity store.
    pub fn antigravity_profile(&self) -> Option<&str> {
        match self {
            Self::AntigravityAccount { profile, .. } => Some(profile.as_str()),
            _ => None,
        }
    }

    pub(crate) fn file(&self) -> Option<&Path> {
        match self {
            Self::ClaudeFile { path }
            | Self::CodexFile { path }
            | Self::PiFile { path }
            | Self::PiWithFile { path, .. } => Some(path),
            _ => None,
        }
    }

    pub fn coordinate(&self) -> String {
        match self {
            Self::Antigravity { t3_home } => format!("antigravity:{}", t3_home.display()),
            Self::AntigravityAccount {
                t3_home, profile, ..
            } => format!("antigravity:{}#{profile}", t3_home.display()),
            Self::AntigravityCli { root } => format!("antigravity-cli:{}", root.display()),
            Self::Claude { root } | Self::Codex { root } | Self::Pi { root } => {
                format!("{}:{}", self.harness(), root.display())
            }
            Self::ClaudeFile { path } | Self::CodexFile { path } | Self::PiFile { path } => {
                format!("{}:{}", self.harness(), path.display())
            }
            Self::PiWithFile { root, path } => {
                format!(
                    "{}:{} plus {}",
                    self.harness(),
                    root.display(),
                    path.display()
                )
            }
            Self::OpenCode(store) => store.coordinate(),
        }
    }

    pub fn kind(&self) -> NativeStoreKind {
        match self {
            Self::Antigravity { .. } | Self::AntigravityAccount { .. } => {
                NativeStoreKind::AntigravityAcp
            }
            Self::AntigravityCli { .. } => NativeStoreKind::AntigravityCli,
            Self::Claude { .. } | Self::ClaudeFile { .. } => NativeStoreKind::ClaudeFiles,
            Self::Codex { .. } | Self::CodexFile { .. } => NativeStoreKind::CodexFiles,
            Self::Pi { .. } | Self::PiFile { .. } | Self::PiWithFile { .. } => {
                NativeStoreKind::PiFiles
            }
            Self::OpenCode(store) => NativeStoreKind::OpenCode(store.flavor()),
        }
    }

    pub fn opencode_store(&self) -> Option<&OpenCodeStore> {
        match self {
            Self::OpenCode(store) => Some(store),
            _ => None,
        }
    }

    /// Whether the selected native source has a store to inspect.
    pub fn available(&self) -> bool {
        match self {
            Self::Antigravity { t3_home } => antigravity::available(t3_home),
            Self::AntigravityAccount {
                t3_home,
                profile,
                root,
                ..
            } => antigravity::available_account(t3_home, profile, root),
            Self::AntigravityCli { root } => antigravity::available_cli(root),
            Self::OpenCode(store) => store.available(),
            _ => file::available(self),
        }
    }

    pub fn locate_exact(&self, id: &str) -> Result<Option<NativeSession>, DiscoveryError> {
        match self {
            Self::Antigravity { t3_home } => antigravity::locate(t3_home, id),
            Self::AntigravityAccount {
                t3_home,
                profile,
                root,
                ..
            } => antigravity::locate_account(t3_home, profile, root, id),
            Self::AntigravityCli { root } => antigravity::locate_cli(root, id),
            Self::OpenCode(store) => store.locate_exact(id),
            _ => file::locate_exact(self, id),
        }
    }

    pub fn candidates(&self, limit: usize) -> CandidatePage {
        match self {
            Self::Antigravity { t3_home } => antigravity::candidates(t3_home, limit, None),
            Self::AntigravityAccount {
                t3_home,
                profile,
                root,
                ..
            } => antigravity::candidates_account(t3_home, profile, root, limit, None),
            Self::AntigravityCli { root } => antigravity::candidates_cli(root, limit, None),
            Self::OpenCode(store) => store.candidates(limit),
            _ => file::candidates(self, limit),
        }
    }

    /// Antigravity checks only database names in the requested identity range.
    pub fn candidates_with_prefix(&self, limit: usize, prefix: Option<&str>) -> CandidatePage {
        match self {
            Self::Antigravity { t3_home } => antigravity::candidates(t3_home, limit, prefix),
            Self::AntigravityAccount {
                t3_home,
                profile,
                root,
                ..
            } => antigravity::candidates_account(t3_home, profile, root, limit, prefix),
            Self::AntigravityCli { root } => antigravity::candidates_cli(root, limit, prefix),
            _ => self.candidates(limit),
        }
    }

    /// As [`NativeStore::locate_exact`], answering from `catalog`'s walk of a
    /// file-backed store: a recording the walk did not see is absent. Joins
    /// that expect misses use this.
    pub fn locate_exact_in(
        &self,
        catalog: &StoreCatalog,
        id: &str,
    ) -> Result<Option<NativeSession>, DiscoveryError> {
        match self {
            Self::Antigravity { t3_home } => antigravity::locate(t3_home, id),
            Self::AntigravityAccount {
                t3_home,
                profile,
                root,
                ..
            } => antigravity::locate_account(t3_home, profile, root, id),
            Self::AntigravityCli { root } => antigravity::locate_cli(root, id),
            Self::OpenCode(store) => store.locate_exact(id),
            _ => file::locate_exact_in(self, catalog, id),
        }
    }

    /// As [`NativeStore::locate_exact`] for an id a caller named: a hit
    /// answers from `catalog`'s walk, and a miss in a walk an earlier call
    /// took walks again once and answers from the new walk, which replaces
    /// the catalog's.
    pub fn locate_named_in(
        &self,
        catalog: &StoreCatalog,
        id: &str,
    ) -> Result<Option<NativeSession>, DiscoveryError> {
        match self {
            Self::Antigravity { t3_home } => antigravity::locate(t3_home, id),
            Self::AntigravityAccount {
                t3_home,
                profile,
                root,
                ..
            } => antigravity::locate_account(t3_home, profile, root, id),
            Self::AntigravityCli { root } => antigravity::locate_cli(root, id),
            Self::OpenCode(store) => store.locate_exact(id),
            _ => file::locate_named_in(self, catalog, id),
        }
    }

    /// As [`NativeStore::candidates`], walking a file-backed store at most
    /// once per `catalog`.
    pub fn candidates_in(&self, catalog: &StoreCatalog, limit: usize) -> CandidatePage {
        match self {
            Self::Antigravity { t3_home } => antigravity::candidates(t3_home, limit, None),
            Self::AntigravityAccount {
                t3_home,
                profile,
                root,
                ..
            } => antigravity::candidates_account(t3_home, profile, root, limit, None),
            Self::AntigravityCli { root } => antigravity::candidates_cli(root, limit, None),
            Self::OpenCode(store) => store.candidates(limit),
            _ => file::candidates_in(self, catalog, limit),
        }
    }

    /// As [`NativeStore::candidates_in`], with the generation of the
    /// catalog walk the candidates came from: a reader that keeps something
    /// derived from them keeps it while [`StoreCatalog::generation`] is the
    /// same. A store without a walk has none.
    pub fn candidates_in_walk(
        &self,
        catalog: &StoreCatalog,
        limit: usize,
    ) -> (CandidatePage, Option<usize>) {
        match self {
            Self::Antigravity { t3_home } => (antigravity::candidates(t3_home, limit, None), None),
            Self::AntigravityAccount {
                t3_home,
                profile,
                root,
                ..
            } => (
                antigravity::candidates_account(t3_home, profile, root, limit, None),
                None,
            ),
            Self::AntigravityCli { root } => (antigravity::candidates_cli(root, limit, None), None),
            Self::OpenCode(store) => (store.candidates(limit), None),
            _ => file::candidates_in_walk(self, catalog, limit),
        }
    }
}

/// A canonical native session with its originating store and native locator.
#[derive(Clone, Debug, PartialEq)]
pub struct NativeSession {
    id: String,
    harness: Harness,
    store: String,
    locator: Option<PathBuf>,
    identity_basis: Option<IdentityBasis>,
    store_kind: NativeStoreKind,
    metadata: Option<serde_json::Value>,
}

impl NativeSession {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn harness(&self) -> Harness {
        self.harness
    }

    pub fn store_coordinate(&self) -> &str {
        &self.store
    }

    pub fn locator(&self) -> Option<&Path> {
        self.locator.as_deref()
    }

    pub fn identity_basis(&self) -> Option<IdentityBasis> {
        self.identity_basis
    }

    pub fn store_kind(&self) -> NativeStoreKind {
        self.store_kind
    }

    /// What the store recorded about the session beside its identity: an
    /// OpenCode session row, or the lineage fields of a Codex child
    /// rollout's header (`parent_thread_id`, `agent_path`,
    /// `agent_nickname`).
    pub fn metadata(&self) -> Option<&serde_json::Value> {
        self.metadata.as_ref()
    }

    fn file(
        id: String,
        harness: Harness,
        store: String,
        locator: PathBuf,
        identity_basis: IdentityBasis,
    ) -> Self {
        let store_kind = match harness {
            Harness::Antigravity => NativeStoreKind::AntigravityAcp,
            Harness::Claude => NativeStoreKind::ClaudeFiles,
            Harness::Codex => NativeStoreKind::CodexFiles,
            Harness::OpenCode => NativeStoreKind::OpenCode(OpenCodeFlavor::Stable),
            Harness::Pi => NativeStoreKind::PiFiles,
        };
        Self::file_with_kind(id, harness, store, locator, identity_basis, store_kind)
    }

    fn file_with_kind(
        id: String,
        harness: Harness,
        store: String,
        locator: PathBuf,
        identity_basis: IdentityBasis,
        store_kind: NativeStoreKind,
    ) -> Self {
        Self {
            id,
            harness,
            store,
            locator: Some(locator),
            identity_basis: Some(identity_basis),
            store_kind,
            metadata: None,
        }
    }

    /// The session with the lineage fields its recording's header names,
    /// which [`NativeSession::metadata`] then answers with.
    pub(crate) fn with_lineage(mut self, lineage: Option<serde_json::Value>) -> Self {
        if lineage.is_some() {
            self.metadata = lineage;
        }
        self
    }

    fn opencode(
        id: String,
        store: String,
        flavor: OpenCodeFlavor,
        metadata: serde_json::Value,
    ) -> Self {
        Self {
            id,
            harness: Harness::OpenCode,
            store,
            locator: None,
            identity_basis: None,
            store_kind: NativeStoreKind::OpenCode(flavor),
            metadata: Some(metadata),
        }
    }
}

/// Native store collection. It never accepts caller-provided recording rows.
#[derive(Clone, Debug, Default)]
pub struct Discovery {
    stores: Vec<NativeStore>,
}

impl Discovery {
    pub fn new(stores: impl IntoIterator<Item = NativeStore>) -> Self {
        Self {
            stores: stores.into_iter().collect(),
        }
    }

    pub fn from_env() -> Self {
        let home = env::var_os("HOME").map(PathBuf::from);
        let mut stores = Vec::new();
        if let Some(root) = env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .map(|path| path.join("projects"))
            .or_else(|| home.as_ref().map(|path| path.join(".claude/projects")))
        {
            stores.push(NativeStore::claude(root));
        }
        if let Some(root) = env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .map(|path| path.join("sessions"))
            .or_else(|| home.as_ref().map(|path| path.join(".codex/sessions")))
        {
            stores.push(NativeStore::codex(root));
        }
        let pi_root = env::var_os("PI_CODING_AGENT_SESSION_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("PI_CODING_AGENT_DIR")
                    .map(PathBuf::from)
                    .map(|path| path.join("sessions"))
            })
            .or_else(|| home.as_ref().map(|path| path.join(".pi/agent/sessions")));
        let pi_file = env::var_os("PI_SESSION_FILE").filter(|path| !path.is_empty());
        match (pi_root, pi_file) {
            (Some(root), Some(path)) => {
                stores.push(NativeStore::pi_with_file(root, PathBuf::from(path)));
            }
            (Some(root), None) => stores.push(NativeStore::pi(root)),
            (None, Some(path)) => stores.push(NativeStore::pi_file(PathBuf::from(path))),
            (None, None) => {}
        }
        stores.extend(
            opencode::default_stores()
                .into_iter()
                .map(NativeStore::OpenCode),
        );
        let mut antigravity_stores = Vec::new();
        if let Some(root) = t3_home() {
            antigravity_stores.extend(antigravity_accounts(&root));
        }
        if let Some(root) = antigravity_cli_root() {
            antigravity_stores.push(NativeStore::antigravity_cli(root));
        }
        stores.extend(dedup_antigravity_stores(antigravity_stores));
        Self::new(stores)
    }

    pub fn stores(&self) -> &[NativeStore] {
        &self.stores
    }

    pub fn resolve(&self, query: &str) -> Result<NativeSession, ResolveError> {
        let sources = self
            .stores
            .iter()
            .map(|store| store as &dyn IdentitySource<NativeSession>)
            .collect::<Vec<_>>();
        resolve_with_sources(&sources, query).map(|resolved| resolved.record)
    }
}

/// Resolve the T3 home without opening the application database.
pub fn t3_home() -> Option<PathBuf> {
    t3_location(|key| env::var(key).ok(), env::current_dir().ok().as_deref())
}

/// Discover one Antigravity store per T3 provider profile under `t3_home`,
/// falling back to the aggregate T3 store when the profiles directory is absent,
/// empty, or unreadable so errors and absence remain explicit.
pub fn antigravity_accounts(t3_home: &Path) -> Vec<NativeStore> {
    antigravity::discover_t3_stores(t3_home)
}

fn dedup_antigravity_stores(stores: Vec<NativeStore>) -> Vec<NativeStore> {
    let mut seen_roots = HashSet::<(u64, u64)>::new();
    let mut out = Vec::with_capacity(stores.len());
    for store in stores {
        if let Some(identity) = physical_dir_identity(&store) {
            if !seen_roots.insert(identity) {
                continue;
            }
        }
        out.push(store);
    }
    out
}

fn physical_dir_identity(store: &NativeStore) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let root = match store {
        NativeStore::AntigravityAccount { root, .. } | NativeStore::AntigravityCli { root } => {
            root.as_path()
        }
        _ => return None,
    };
    let meta = std::fs::symlink_metadata(root).ok()?;
    meta.is_dir().then(|| (meta.dev(), meta.ino()))
}

/// Resolve the standalone Antigravity CLI store directory without reading it.
///
/// Honors standalone `ANTIGRAVITY_APP_DATA_DIR` when `AGY_ACP_FORCE_FILE_STORAGE`
/// is not enabled and the path lies outside T3's `userdata/providers/antigravity/`,
/// otherwise uses `$GEMINI_HOME/antigravity-cli` when `GEMINI_HOME` is non-empty
/// and outside T3's managed profile tree, falling back to `$HOME/.gemini/antigravity-cli`.
pub fn antigravity_cli_root() -> Option<PathBuf> {
    antigravity_cli_location(|key| env::var_os(key))
}

fn env_flag_truthy(value: Option<OsString>) -> bool {
    let Some(value) = value else {
        return false;
    };
    let text = value.to_string_lossy();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    !matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

fn is_t3_antigravity_path(path: &Path) -> bool {
    let components: Vec<&OsStr> = path.iter().collect();
    components.windows(3).any(|window| {
        window[0] == OsStr::new("userdata")
            && window[1] == OsStr::new("providers")
            && window[2] == OsStr::new("antigravity")
    })
}

fn antigravity_cli_location(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let non_empty = |key: &str| {
        var(key)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let gemini_home = non_empty("GEMINI_HOME");
    let force_file_storage = env_flag_truthy(var("AGY_ACP_FORCE_FILE_STORAGE"));
    let app_data_dir = non_empty("ANTIGRAVITY_APP_DATA_DIR");
    if !force_file_storage {
        if let Some(dir) = app_data_dir.as_deref() {
            if !is_t3_antigravity_path(dir) {
                return Some(dir.to_path_buf());
            }
        } else if let Some(gemini_home) = gemini_home.as_deref() {
            if !is_t3_antigravity_path(gemini_home) {
                return Some(gemini_home.join("antigravity-cli"));
            }
        }
    }
    Some(non_empty("HOME")?.join(".gemini/antigravity-cli"))
}

/// The base directory `T3CODE_HOME` or the home directory names.
fn t3_location(var: impl Fn(&str) -> Option<String>, cwd: Option<&Path>) -> Option<PathBuf> {
    let home = || {
        var("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
    };
    let configured = var("T3CODE_HOME");
    let configured = configured.as_deref().map(str::trim).unwrap_or_default();
    if configured.is_empty() {
        return Some(home()?.join(".t3"));
    }
    if configured == "~" {
        return home();
    }
    if let Some(rest) = configured.strip_prefix("~/") {
        return Some(home()?.join(rest));
    }
    let path = Path::new(configured);
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    Some(cwd?.join(path))
}

/// Candidate enumeration coverage for one present or unreadable store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LookupCoverage {
    pub harness: String,
    /// Store generation label, when the source supplies one.
    pub store: Option<String>,
    /// Whether candidate enumeration covered the entire store.
    pub complete: bool,
}

/// Aggregate exact/prefix outcomes for the closed native store set.
/// Failure and diagnostic vectors contain causes; coverage records searches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveError {
    InvalidQuery,
    NotFound {
        query: String,
        truncated: bool,
        diagnostics: Vec<String>,
        coverage: Vec<LookupCoverage>,
    },
    Incomplete {
        query: String,
        diagnostics: Vec<String>,
        coverage: Vec<LookupCoverage>,
    },
    Ambiguous {
        query: String,
        candidates: Vec<IdentitySummary>,
    },
    BackendFailed {
        query: String,
        failures: Vec<String>,
        coverage: Vec<LookupCoverage>,
    },
    StoreFailed {
        query: String,
        answered_by: String,
        failures: Vec<String>,
    },
    /// A store's exact lookup failed for a reason that can pass, and nothing
    /// else answered; looking again may.
    Transient {
        query: String,
        failures: Vec<String>,
    },
}

impl ResolveError {
    /// Whether the failure can pass, so that resolving again may succeed.
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Transient { .. })
    }
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidQuery => f.write_str("query must be non-empty and contain no NUL"),
            Self::NotFound { query, truncated, diagnostics, coverage } => {
                write!(f, "session {query} was not found")?;
                if *truncated {
                    f.write_str(
                        " (candidate coverage is incomplete; pass the full ID or --harness <h> for a direct lookup)",
                    )?;
                }
                let details = lookup_diagnostics(diagnostics, coverage);
                if !details.is_empty() {
                    write!(f, " ({details})")?;
                }
                Ok(())
            }
            Self::Incomplete { query, diagnostics, coverage } => write!(
                f,
                "cannot prove a unique native session for {query:?}; use the full ID or --harness <h> ({})",
                lookup_diagnostics(diagnostics, coverage)
            ),
            Self::Ambiguous { query, candidates } => {
                write!(f, "native session query {query:?} is ambiguous among {} candidates", candidates.len())
            }
            Self::BackendFailed { query, failures, coverage } => write!(
                f,
                "native session query {query:?} could not be completed: {}",
                lookup_diagnostics(failures, coverage)
            ),
            Self::StoreFailed { query, answered_by, failures } => write!(
                f,
                "native session query {query:?} could not use preceding store before {answered_by}: {}",
                failures.join("; ")
            ),
            Self::Transient { query, failures } => write!(
                f,
                "native session query {query:?} failed transiently, and a later read may succeed: {}",
                failures.join("; ")
            ),
        }
    }
}

impl std::error::Error for ResolveError {}

fn lookup_diagnostics(causes: &[String], coverage: &[LookupCoverage]) -> String {
    let mut details = causes.to_vec();
    if coverage.iter().any(|store| !store.complete) {
        for (complete, label) in [
            (false, "incomplete harness stores"),
            (true, "completely searched harness stores"),
        ] {
            let stores = coverage
                .iter()
                .filter(|store| store.complete == complete)
                .map(|store| {
                    let shared_harness = coverage
                        .iter()
                        .filter(|other| other.harness == store.harness)
                        .count()
                        > 1;
                    match store.store.as_deref().filter(|_| shared_harness) {
                        Some(label) => format!("{} ({label})", store.harness),
                        None => store.harness.clone(),
                    }
                })
                .collect::<Vec<_>>();
            details.push(format!(
                "{label}: {}",
                if stores.is_empty() {
                    "none".to_owned()
                } else {
                    stores.join(", ")
                }
            ));
        }
        details.push("use the full ID or --harness <h> to scope native lookup".to_owned());
    }
    details.join("; ")
}

/// Public identity projection for resolver ambiguity diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentitySummary {
    pub id: String,
    pub harness: String,
    pub store: Option<String>,
}

/// Identity fields shared by installed stores and core's supplied-source rows.
pub trait IdentityRecord {
    fn id(&self) -> &str;
    fn harness(&self) -> &str;
    fn store_coordinate(&self) -> Option<&str> {
        None
    }
}

impl IdentityRecord for NativeSession {
    fn id(&self) -> &str {
        self.id()
    }

    fn harness(&self) -> &str {
        self.harness.as_str()
    }

    fn store_coordinate(&self) -> Option<&str> {
        Some(self.store_coordinate())
    }
}

/// An exact lookup error with its prefix-fallback policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExactLookupFailure {
    pub message: String,
    pub refuses_prefix: bool,
    /// The failure can pass, so that looking again may answer.
    pub transient: bool,
}

/// A source adapted to the shared exact/prefix selector.
pub trait IdentitySource<R: IdentityRecord> {
    fn harness(&self) -> &str;
    /// A human-readable distinction between stores of the same harness.
    fn store_label(&self) -> Option<&str> {
        None
    }
    fn locate_exact(&self, query: &str) -> Result<Option<R>, String>;
    /// Preserve failures that prefix candidates cannot answer. Correct exact
    /// records still take precedence over these failures.
    fn locate_for_resolution(&self, query: &str) -> Result<Option<R>, ExactLookupFailure> {
        self.locate_exact(query)
            .map_err(|message| ExactLookupFailure {
                message,
                refuses_prefix: false,
                transient: false,
            })
    }
    fn candidates(&self, limit: usize) -> CandidatePage<R, String>;
    /// The candidates whose identity starts with `prefix`. The page's
    /// coverage still answers for every candidate the walk met, so a record
    /// it could not inspect keeps a miss from reading as absence. The default
    /// returns every candidate and leaves the prefix to the caller.
    fn candidates_matching(&self, prefix: &str, limit: usize) -> CandidatePage<R, String> {
        let _ = prefix;
        self.candidates(limit)
    }
    fn shares_session_ids(&self) -> bool {
        false
    }
    fn terminal_exact_failure(&self) -> bool {
        false
    }
    fn available(&self) -> bool {
        true
    }
}

/// Enforce first-store identity precedence for projections of one harness.
///
/// Callers retain their own listing, filtering, and diagnostic rules; this
/// type only decides whether a later store may supply an identity.
#[derive(Clone, Debug, Default)]
pub struct SharedStorePrecedence {
    listed: HashMap<(String, String), usize>,
    unreadable: HashMap<(String, String), usize>,
    failed: HashMap<String, usize>,
    emitted: HashSet<(String, String)>,
}

impl SharedStorePrecedence {
    /// Reserve an identity observed in an earlier shared-store listing.
    pub fn record_listed(&mut self, harness: &str, shares_ids: bool, store: usize, id: &str) {
        if !shares_ids {
            return;
        }
        let index = self
            .listed
            .entry((harness.to_owned(), id.to_owned()))
            .or_insert(store);
        *index = (*index).min(store);
    }

    /// Reserve an identity an earlier shared store could not read.
    pub fn record_unreadable(&mut self, harness: &str, shares_ids: bool, store: usize, id: &str) {
        if !shares_ids {
            return;
        }
        let index = self
            .unreadable
            .entry((harness.to_owned(), id.to_owned()))
            .or_insert(store);
        *index = (*index).min(store);
    }

    /// Mark a shared store whose failed listing may hide any identity.
    pub fn record_store_failure(&mut self, harness: &str, shares_ids: bool, store: usize) {
        if !shares_ids {
            return;
        }
        let index = self.failed.entry(harness.to_owned()).or_insert(store);
        *index = (*index).min(store);
    }

    /// Whether an earlier shared store failed before this projection.
    pub fn has_prior_store_failure(&self, harness: &str, shares_ids: bool, store: usize) -> bool {
        shares_ids
            && self
                .failed
                .get(harness)
                .is_some_and(|failed| *failed < store)
    }

    /// Whether an earlier shared store failed or had an unreadable matching ID.
    pub fn blocks_later_store(
        &self,
        harness: &str,
        shares_ids: bool,
        store: usize,
        id: &str,
    ) -> bool {
        if !shares_ids {
            return false;
        }
        self.has_prior_store_failure(harness, true, store)
            || self
                .unreadable
                .get(&(harness.to_owned(), id.to_owned()))
                .is_some_and(|failed| *failed < store)
    }

    /// Admit one identity from its first shared store, once per harness.
    pub fn admits(&mut self, harness: &str, shares_ids: bool, store: usize, id: &str) -> bool {
        if !shares_ids {
            return true;
        }
        if self.blocks_later_store(harness, true, store, id) {
            return false;
        }
        let key = (harness.to_owned(), id.to_owned());
        let index = self.listed.entry(key.clone()).or_insert(store);
        if *index < store {
            return false;
        }
        *index = (*index).min(store);
        self.emitted.insert(key)
    }
}

impl IdentitySource<NativeSession> for NativeStore {
    fn store_label(&self) -> Option<&str> {
        NativeStore::store_label(self)
    }

    fn harness(&self) -> &str {
        self.harness().as_str()
    }

    fn locate_exact(&self, query: &str) -> Result<Option<NativeSession>, String> {
        NativeStore::locate_exact(self, query).map_err(|error| error.to_string())
    }

    fn locate_for_resolution(
        &self,
        query: &str,
    ) -> Result<Option<NativeSession>, ExactLookupFailure> {
        NativeStore::locate_exact(self, query).map_err(|error| ExactLookupFailure {
            refuses_prefix: self.harness() == Harness::Antigravity
                || matches!(error, DiscoveryError::IdentityMismatch { .. }),
            transient: error.is_transient(),
            message: error.to_string(),
        })
    }

    fn candidates(&self, limit: usize) -> CandidatePage<NativeSession, String> {
        self.candidate_strings(limit, None)
    }

    fn candidates_matching(
        &self,
        prefix: &str,
        limit: usize,
    ) -> CandidatePage<NativeSession, String> {
        self.candidate_strings(limit, Some(prefix))
    }

    fn available(&self) -> bool {
        self.harness() != Harness::Antigravity || NativeStore::available(self)
    }

    fn shares_session_ids(&self) -> bool {
        self.harness() == Harness::OpenCode
    }
}

impl NativeStore {
    fn candidate_strings(
        &self,
        limit: usize,
        prefix: Option<&str>,
    ) -> CandidatePage<NativeSession, String> {
        let page = self.candidates_with_prefix(limit, prefix);
        CandidatePage {
            records: page.records,
            scanned: page.scanned,
            visited_entries: page.visited_entries,
            complete: page.complete,
            failures: page
                .failures
                .into_iter()
                .map(|error| error.to_string())
                .collect(),
            unreadable_ids: page.unreadable_ids,
        }
    }
}

/// A successful resolution carries the source that owns the selected record.
#[derive(Clone, Debug, PartialEq)]
pub struct Resolved<R> {
    pub source_index: usize,
    pub record: R,
}

/// Resolve exact IDs before prefixes and preserve uncertainty across sources.
/// A resolution an exact lookup's transient failure left unanswered is
/// [`ResolveError::Transient`], since reading again may answer it.
pub fn resolve_with_sources<R: IdentityRecord + Clone>(
    sources: &[&dyn IdentitySource<R>],
    query: &str,
) -> Result<Resolved<R>, ResolveError> {
    let mut transient = Vec::new();
    match resolve_with_sources_noting(sources, query, &mut transient) {
        Err(error @ (ResolveError::InvalidQuery | ResolveError::Ambiguous { .. })) => Err(error),
        Err(_) if !transient.is_empty() => Err(ResolveError::Transient {
            query: query.to_owned(),
            failures: transient,
        }),
        resolved => resolved,
    }
}

/// [`resolve_with_sources`], noting each exact lookup failure that can pass
/// in `transient`.
fn resolve_with_sources_noting<R: IdentityRecord + Clone>(
    sources: &[&dyn IdentitySource<R>],
    query: &str,
    transient: &mut Vec<String>,
) -> Result<Resolved<R>, ResolveError> {
    if query.trim().is_empty() || query.contains('\0') {
        return Err(ResolveError::InvalidQuery);
    }
    let mut exact = Vec::<Resolved<R>>::new();
    let mut refuses_prefix = false;
    let mut failures = Vec::<(usize, String, String)>::new();
    let mut precedence = SharedStorePrecedence::default();
    for (source_index, source) in sources.iter().enumerate() {
        match source.locate_for_resolution(query) {
            Ok(Some(record)) if record.id() == query => exact.push(Resolved {
                source_index,
                record,
            }),
            Ok(Some(_)) => {
                refuses_prefix = true;
                if source.shares_session_ids() {
                    precedence.record_store_failure(source.harness(), true, source_index);
                }
                failures.push((
                    source_index,
                    source.harness().to_owned(),
                    "exact lookup returned a nonmatching canonical ID".to_owned(),
                ));
            }
            Ok(None) => {}
            Err(error) => {
                if source.shares_session_ids() {
                    precedence.record_store_failure(source.harness(), true, source_index);
                }
                refuses_prefix |= error.refuses_prefix;
                if error.transient {
                    transient.push(format!("{}: {}", source.harness(), error.message));
                }
                failures.push((source_index, source.harness().to_owned(), error.message));
            }
        }
    }

    let mut admitted_exact = Vec::with_capacity(exact.len());
    for hit in exact {
        let source = sources[hit.source_index];
        if source.shares_session_ids() {
            if precedence.has_prior_store_failure(source.harness(), true, hit.source_index) {
                let prior = failures
                    .iter()
                    .filter(|(index, harness, _)| {
                        *index < hit.source_index && harness == source.harness()
                    })
                    .map(|(_, _, failure)| failure.clone())
                    .collect::<Vec<_>>();
                return Err(ResolveError::StoreFailed {
                    query: query.to_owned(),
                    answered_by: hit
                        .record
                        .store_coordinate()
                        .unwrap_or_else(|| source.harness())
                        .to_owned(),
                    failures: prior,
                });
            }
            if !precedence.admits(source.harness(), true, hit.source_index, hit.record.id()) {
                continue;
            }
        }
        admitted_exact.push(hit);
    }
    let mut exact = admitted_exact;

    if exact.len() == 1 {
        return Ok(exact.remove(0));
    }
    if exact.len() > 1 {
        let all_shared = exact.iter().all(|hit| {
            sources[hit.source_index].shares_session_ids()
                && hit.record.harness() == exact[0].record.harness()
        });
        if all_shared {
            exact.sort_by_key(|hit| hit.source_index);
            return Ok(exact.remove(0));
        }
        return Err(ResolveError::Ambiguous {
            query: query.to_owned(),
            candidates: identity_summaries(
                exact
                    .iter()
                    .map(|hit| (&hit.record as &dyn IdentityRecord, hit.source_index)),
            ),
        });
    }
    if failures
        .iter()
        .any(|(index, _, _)| sources[*index].terminal_exact_failure())
    {
        return Err(ResolveError::BackendFailed {
            query: query.to_owned(),
            failures: failure_messages(failures.iter()),
            coverage: Vec::new(),
        });
    }

    let mut pages = Vec::with_capacity(sources.len());
    let mut diagnostics = Vec::new();
    let mut truncated = false;
    for (source_index, source) in sources.iter().enumerate() {
        if !source.available() {
            let exact_failures = failures
                .iter()
                .filter(|(index, _, _)| *index == source_index)
                .map(|(_, harness, failure)| format!("{harness}: {failure}"))
                .collect::<Vec<_>>();
            let complete = exact_failures.is_empty();
            if !complete {
                truncated = true;
                diagnostics.extend(exact_failures.iter().cloned());
            }
            pages.push(CandidatePage::<R, String> {
                records: Vec::new(),
                scanned: 0,
                visited_entries: 0,
                complete,
                failures: exact_failures,
                unreadable_ids: Vec::new(),
            });
            continue;
        }
        let page = source.candidates_matching(query, 1_000);
        truncated |= !page.complete;
        diagnostics.extend(page.failures.iter().cloned());
        pages.push(page);
    }
    let coverage = pages
        .iter()
        .enumerate()
        .filter(|(index, page)| !page.complete || sources[*index].available())
        .map(|(index, page)| LookupCoverage {
            harness: sources[index].harness().to_owned(),
            store: sources[index].store_label().map(str::to_owned),
            complete: page.complete,
        })
        .collect::<Vec<_>>();
    for (source_index, page) in pages.iter().enumerate() {
        let source = sources[source_index];
        if !source.shares_session_ids() {
            continue;
        }
        if !page.failures.is_empty() {
            precedence.record_store_failure(source.harness(), true, source_index);
        }
        for id in &page.unreadable_ids {
            precedence.record_unreadable(source.harness(), true, source_index, id);
        }
    }
    let mut matches = Vec::<Resolved<R>>::new();
    for (source_index, page) in pages.iter().enumerate() {
        for record in &page.records {
            if !record.id().starts_with(query) {
                continue;
            }
            let source = sources[source_index];
            if source.shares_session_ids() {
                if precedence.blocks_later_store(source.harness(), true, source_index, record.id())
                {
                    let mut prior_failure = failures
                        .iter()
                        .filter(|(index, harness, _)| {
                            *index < source_index && harness == source.harness()
                        })
                        .map(|(_, _, failure)| failure.clone())
                        .collect::<Vec<_>>();
                    for earlier in 0..source_index {
                        if sources[earlier].harness() != source.harness() {
                            continue;
                        }
                        if pages[earlier]
                            .unreadable_ids
                            .iter()
                            .any(|id| id == record.id())
                        {
                            prior_failure.push(format!(
                                "{} store has an unreadable row for the same ID",
                                sources[earlier].harness()
                            ));
                        }
                        if !pages[earlier].failures.is_empty() {
                            prior_failure.extend(pages[earlier].failures.iter().cloned());
                        }
                    }
                    if !prior_failure.is_empty() {
                        return Err(ResolveError::StoreFailed {
                            query: query.to_owned(),
                            answered_by: record
                                .store_coordinate()
                                .unwrap_or_else(|| source.harness())
                                .to_owned(),
                            failures: prior_failure,
                        });
                    }
                }
                if !precedence.admits(source.harness(), true, source_index, record.id()) {
                    continue;
                }
            }
            matches.push(Resolved {
                source_index,
                record: record.clone(),
            });
        }
    }

    matches.sort_by(|left, right| {
        left.record
            .id()
            .cmp(right.record.id())
            .then(left.record.harness().cmp(right.record.harness()))
    });
    let exact_matches = matches
        .iter()
        .filter(|hit| hit.record.id() == query)
        .collect::<Vec<_>>();
    if exact_matches.len() == 1 {
        return Ok(exact_matches[0].clone());
    }
    if exact_matches.len() > 1 {
        let shared = exact_matches.iter().all(|hit| {
            sources[hit.source_index].shares_session_ids()
                && hit.record.harness() == exact_matches[0].record.harness()
        });
        if shared {
            return Ok(exact_matches
                .into_iter()
                .min_by_key(|hit| hit.source_index)
                .expect("exact hits exist")
                .clone());
        }
        return Err(ResolveError::Ambiguous {
            query: query.to_owned(),
            candidates: identity_summaries(
                exact_matches
                    .iter()
                    .map(|hit| (&hit.record as &dyn IdentityRecord, hit.source_index)),
            ),
        });
    }
    if refuses_prefix {
        return Err(ResolveError::BackendFailed {
            query: query.to_owned(),
            failures: failure_messages(failures.iter()),
            coverage,
        });
    }
    if matches.len() > 1 {
        return Err(ResolveError::Ambiguous {
            query: query.to_owned(),
            candidates: identity_summaries(
                matches
                    .iter()
                    .map(|hit| (&hit.record as &dyn IdentityRecord, hit.source_index)),
            ),
        });
    }
    match matches.len() {
        0 if !diagnostics.is_empty() || !failures.is_empty() => {
            let mut failures = failure_messages(failures.iter());
            failures.extend(diagnostics);
            failures.sort();
            failures.dedup();
            Err(ResolveError::BackendFailed {
                query: query.to_owned(),
                failures,
                coverage,
            })
        }
        0 => Err(ResolveError::NotFound {
            query: query.to_owned(),
            truncated,
            diagnostics: Vec::new(),
            coverage,
        }),
        1 if truncated || !diagnostics.is_empty() => Err(ResolveError::Incomplete {
            query: query.to_owned(),
            diagnostics,
            coverage,
        }),
        1 => Ok(matches.remove(0)),
        _ => unreachable!("multiple matches returned above"),
    }
}

fn identity_summaries<'a>(
    identities: impl Iterator<Item = (&'a dyn IdentityRecord, usize)>,
) -> Vec<IdentitySummary> {
    let mut candidates = identities
        .map(|(record, index)| IdentitySummary {
            id: record.id().to_owned(),
            harness: record.harness().to_owned(),
            store: record
                .store_coordinate()
                .map(str::to_owned)
                .or_else(|| Some(format!("source {index}"))),
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        left.id
            .cmp(&right.id)
            .then(left.harness.cmp(&right.harness))
            .then(left.store.cmp(&right.store))
    });
    candidates
}

fn failure_messages<'a>(
    failures: impl Iterator<Item = &'a (usize, String, String)>,
) -> Vec<String> {
    failures
        .map(|(_, harness, failure)| format!("{harness}: {failure}"))
        .collect()
}

/// Open without waiting for a FIFO writer, then inspect the actual source.
fn open_regular_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "source is not a regular file",
        ));
    }
    Ok(file)
}

#[cfg(test)]
mod t3_path_tests {
    use super::*;

    /// T3's base directory rules, each of which names a different store.
    #[test]
    fn the_store_location_follows_t3code_home_then_home() {
        let at = |t3: Option<&str>, home: Option<&str>| {
            let var = |name: &str| match name {
                "T3CODE_HOME" => t3.map(str::to_owned),
                "HOME" => home.map(str::to_owned),
                _ => None,
            };
            t3_location(var, Some(Path::new("/cwd")))
        };
        let path = |text: &str| Some(PathBuf::from(text));
        assert_eq!(at(None, Some("/h")), path("/h/.t3"));
        assert_eq!(at(Some("  "), Some("/h")), path("/h/.t3"));
        assert_eq!(at(Some(" /x "), Some("/h")), path("/x"));
        assert_eq!(at(Some("~"), Some("/h")), path("/h"));
        assert_eq!(at(Some("~/x"), Some("/h")), path("/h/x"));
        assert_eq!(at(Some("x/y"), Some("/h")), path("/cwd/x/y"));
        assert_eq!(at(None, None), None);
    }

    #[test]
    fn standalone_antigravity_cli_root_ignores_isolated_acp_profile_gemini_home() {
        let at = |gemini: Option<&str>,
                  force_file: Option<&str>,
                  app_data: Option<&str>,
                  home: Option<&str>| {
            let var = |name: &str| match name {
                "GEMINI_HOME" => gemini.map(OsString::from),
                "AGY_ACP_FORCE_FILE_STORAGE" => force_file.map(OsString::from),
                "ANTIGRAVITY_APP_DATA_DIR" => app_data.map(OsString::from),
                "HOME" => home.map(OsString::from),
                _ => None,
            };
            antigravity_cli_location(var)
        };
        let path = |text: &str| Some(PathBuf::from(text));
        assert_eq!(
            at(None, None, None, Some("/h")),
            path("/h/.gemini/antigravity-cli")
        );
        assert_eq!(
            at(Some(""), None, None, Some("/h")),
            path("/h/.gemini/antigravity-cli")
        );
        assert_eq!(
            at(Some("/custom/gemini"), None, None, Some("/h")),
            path("/custom/gemini/antigravity-cli")
        );
        assert_eq!(
            at(
                Some("/t3/userdata/providers/antigravity/deadbeef"),
                Some("1"),
                Some("/t3/userdata/providers/antigravity/deadbeef/antigravity-acp"),
                Some("/h"),
            ),
            path("/h/.gemini/antigravity-cli")
        );
        assert_eq!(
            at(
                Some("/t3/userdata/providers/antigravity/deadbeef"),
                Some("1"),
                None,
                Some("/h"),
            ),
            path("/h/.gemini/antigravity-cli")
        );
        assert_eq!(
            at(
                Some("/t3/userdata/providers/antigravity/deadbeef"),
                None,
                Some("/t3/userdata/providers/antigravity/deadbeef/antigravity-acp"),
                Some("/h"),
            ),
            path("/h/.gemini/antigravity-cli")
        );
        assert_eq!(
            at(
                Some("/custom/gemini"),
                None,
                Some("/custom/gemini/antigravity-cli"),
                Some("/h"),
            ),
            path("/custom/gemini/antigravity-cli")
        );
        assert_eq!(at(Some("/t3/profile"), Some("1"), None, None), None);
        assert_eq!(at(None, None, None, None), None);
        assert_eq!(
            at(Some("/custom/gemini"), Some("0"), None, Some("/h")),
            path("/custom/gemini/antigravity-cli")
        );
        assert_eq!(
            at(None, Some("false"), Some("/custom/agy-cli"), Some("/h")),
            path("/custom/agy-cli")
        );
        assert_eq!(
            at(None, Some("1"), Some("/custom/agy-cli"), Some("/h")),
            path("/h/.gemini/antigravity-cli")
        );
        assert_eq!(
            at(
                None,
                None,
                Some("/t3/userdata/providers/antigravity/deadbeef/antigravity-acp"),
                Some("/h"),
            ),
            path("/h/.gemini/antigravity-cli")
        );
    }

    #[test]
    fn antigravity_store_labels_and_kinds_distinguish_t3_and_cli() {
        let t3 = NativeStore::antigravity("/t3");
        let profile = "a".repeat(64);
        let account = NativeStore::antigravity_account("/t3", &profile);
        let cli = NativeStore::antigravity_cli("/home/user/.gemini/antigravity-cli");
        assert_eq!(t3.harness(), Harness::Antigravity);
        assert_eq!(account.harness(), Harness::Antigravity);
        assert_eq!(cli.harness(), Harness::Antigravity);
        assert_eq!(t3.store_label(), Some("t3"));
        assert_eq!(account.store_label(), Some("t3:aaaaaaaa"));
        assert_eq!(cli.store_label(), Some("cli"));
        assert_eq!(t3.kind(), NativeStoreKind::AntigravityAcp);
        assert_eq!(account.kind(), NativeStoreKind::AntigravityAcp);
        assert_eq!(cli.kind(), NativeStoreKind::AntigravityCli);
        assert_eq!(t3.coordinate(), "antigravity:/t3");
        assert_eq!(account.coordinate(), format!("antigravity:/t3#{profile}"));
        assert_eq!(
            cli.coordinate(),
            "antigravity-cli:/home/user/.gemini/antigravity-cli"
        );
    }

    #[test]
    fn dedup_antigravity_stores_collapses_same_physical_root() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        struct Temp(PathBuf);
        impl Drop for Temp {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        static NONCE: AtomicU64 = AtomicU64::new(0);
        let temp = Temp(std::env::temp_dir().join(format!(
            "tapes-discovery-dedup-{}-{}-{}",
            std::process::id(),
            NONCE.fetch_add(1, Ordering::Relaxed),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
        let profile = "c".repeat(64);
        let acp_root = temp
            .0
            .join("userdata/providers/antigravity")
            .join(&profile)
            .join("antigravity-acp");
        std::fs::create_dir_all(&acp_root).unwrap();
        let stores = dedup_antigravity_stores(vec![
            NativeStore::antigravity_account(&temp.0, &profile),
            NativeStore::antigravity_cli(&acp_root),
        ]);
        assert_eq!(stores.len(), 1);
        assert_eq!(stores[0].store_label(), Some("t3:cccccccc"));
    }
}
