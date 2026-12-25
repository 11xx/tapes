//! Shared CLI argument structs, value enums, and parsers.

use std::path::{Path, PathBuf};

use agent_tapes_core::backend::Backend;
use agent_tapes_core::byte_size::{ByteBound, ByteSize};
use agent_tapes_core::input::{
    InputBackend, InputFormat, InputOptions, DEFAULT_DECODED_BYTES, DEFAULT_OUTPUT_BYTES,
    DEFAULT_RECORD_BYTES, DEFAULT_RESIDENT_BYTES, DEFAULT_SCAN_BYTES,
};
use agent_tapes_core::model::{human_bytes, TurnKind, TurnSelection};
use agent_tapes_core::pricing::PriceLookup;
use agent_tapes_core::span::{Instant, SpanBounds};
use agent_tapes_core::usage::{ConsumptionKeyOptions, GroupBy, UsageObservationOptions};
use agent_tapes_core::window::{QuotaAt, QuotaKind, WindowBounds};
use agent_tapes_core::{Selection, Where};
use anyhow::{anyhow, Result};
use clap::{Args, ValueEnum};

use crate::{misuse, prices, self_token, t3_reference};

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum SortArg {
    Newest,
    Oldest,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum LaunchArg {
    Interactive,
    Headless,
}

impl From<LaunchArg> for agent_tapes_core::model::Launch {
    fn from(launch: LaunchArg) -> Self {
        match launch {
            LaunchArg::Interactive => Self::Interactive,
            LaunchArg::Headless => Self::Headless,
        }
    }
}

pub(crate) fn launch_label(launch: LaunchArg) -> &'static str {
    match launch {
        LaunchArg::Interactive => "interactive",
        LaunchArg::Headless => "headless",
    }
}

impl From<SortArg> for agent_tapes_core::ListSort {
    fn from(sort: SortArg) -> Self {
        match sort {
            SortArg::Newest => Self::Newest,
            SortArg::Oldest => Self::Oldest,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum ByArg {
    Harness,
    Model,
    Variant,
    Directory,
    Session,
    Launch,
    Parent,
    Commit,
    Merge,
    Agent,
    Role,
    Tier,
}

impl ByArg {
    /// The dimension of a change view this names, if it names one.
    pub(crate) fn change(self) -> Option<agent_tapes_core::change_usage::Dimension> {
        use agent_tapes_core::change_usage::Dimension;
        match self {
            Self::Commit => Some(Dimension::Commit),
            Self::Merge => Some(Dimension::Merge),
            Self::Agent => Some(Dimension::Agent),
            Self::Role => Some(Dimension::Role),
            Self::Tier => Some(Dimension::Tier),
            Self::Session => Some(Dimension::Session),
            Self::Harness
            | Self::Model
            | Self::Variant
            | Self::Directory
            | Self::Launch
            | Self::Parent => None,
        }
    }

    /// Whether only a change view groups by it.
    pub(crate) fn change_only(self) -> bool {
        self.change().is_some() && self != Self::Session
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum TierArg {
    Bound,
    Matched,
    Estimated,
}

impl From<TierArg> for agent_tapes_core::attribution::Tier {
    fn from(tier: TierArg) -> Self {
        match tier {
            TierArg::Bound => Self::Bound,
            TierArg::Matched => Self::Matched,
            TierArg::Estimated => Self::Estimated,
        }
    }
}

impl From<ByArg> for GroupBy {
    /// A summary's dimension; a change view's own dimensions refuse before
    /// a summary is grouped.
    fn from(by: ByArg) -> Self {
        match by {
            ByArg::Harness => Self::Harness,
            ByArg::Model => Self::Model,
            ByArg::Variant => Self::Variant,
            ByArg::Directory => Self::Directory,
            ByArg::Session => Self::Session,
            ByArg::Launch => Self::Launch,
            ByArg::Parent => Self::Parent,
            ByArg::Commit | ByArg::Merge | ByArg::Agent | ByArg::Role | ByArg::Tier => {
                unreachable!("a change view's dimension never groups a summary")
            }
        }
    }
}

/// The grouping a summary uses: what was asked for, or the harness and model
/// split that answers "what spent this" without being asked.
pub(crate) fn grouping(by: &[ByArg]) -> Vec<GroupBy> {
    if by.is_empty() {
        return vec![GroupBy::Harness, GroupBy::Model];
    }
    let mut dimensions = Vec::new();
    for dimension in by.iter().copied().map(GroupBy::from) {
        if !dimensions.contains(&dimension) {
            dimensions.push(dimension);
        }
    }
    dimensions
}

const DEFAULT_SERIES_ROWS: usize = 200;
const MAX_SERIES_ROWS: usize = 10_000;

pub(crate) fn parse_series(
    value: Option<Option<usize>>,
) -> Result<Option<UsageObservationOptions>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let limit = value.unwrap_or(DEFAULT_SERIES_ROWS);
    if !(1..=MAX_SERIES_ROWS).contains(&limit) {
        return Err(anyhow!(
            "--series rows must be between 1 and {MAX_SERIES_ROWS}"
        ));
    }
    Ok(Some(UsageObservationOptions { limit }))
}

pub(crate) fn parse_event_keys(
    value: Option<Option<usize>>,
) -> Result<Option<ConsumptionKeyOptions>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let limit = value.unwrap_or(DEFAULT_SERIES_ROWS);
    if !(1..=MAX_SERIES_ROWS).contains(&limit) {
        return Err(anyhow!(
            "--event-keys must be between 1 and {MAX_SERIES_ROWS}"
        ));
    }
    Ok(Some(ConsumptionKeyOptions { limit }))
}

pub(crate) fn parse_window(value: &str) -> std::result::Result<WindowBounds, String> {
    let (from, to) = value
        .split_once("..")
        .ok_or_else(|| format!("`{value}` is not a window FROM..TO"))?;
    let edge = |text: &str| -> std::result::Result<Option<Instant>, String> {
        (!text.is_empty()).then(|| parse_instant(text)).transpose()
    };
    let bounds = WindowBounds {
        from: edge(from)?,
        to: edge(to)?,
    };
    if bounds
        .from
        .zip(bounds.to)
        .is_some_and(|(from, to)| from >= to)
    {
        return Err(format!("window {value} ends before it starts"));
    }
    Ok(bounds)
}

/// A planned lane mix, `MODEL[#VARIANT]=LANES,...`.
#[derive(Clone, Debug)]
pub(crate) struct ForecastPlan(pub(crate) Vec<agent_tapes_core::allowance::PlannedLanes>);

pub(crate) fn parse_forecast(value: &str) -> std::result::Result<ForecastPlan, String> {
    value
        .split(',')
        .map(|entry| {
            let (named, lanes) = entry
                .trim()
                .rsplit_once('=')
                .ok_or_else(|| format!("{entry:?} is not MODEL[#VARIANT]=LANES"))?;
            let lanes = lanes
                .parse::<usize>()
                .ok()
                .filter(|lanes| *lanes > 0)
                .ok_or_else(|| format!("{entry:?} plans no whole positive number of lanes"))?;
            let (model, variant) = match named.split_once('#') {
                Some((model, variant)) => (model, Some(variant.to_owned())),
                None => (named, None),
            };
            if model.is_empty() || variant.as_deref().is_some_and(str::is_empty) {
                return Err(format!("{entry:?} names no model or an empty variant"));
            }
            Ok(agent_tapes_core::allowance::PlannedLanes {
                model: model.to_owned(),
                variant,
                lanes,
            })
        })
        .collect::<std::result::Result<Vec<_>, _>>()
        .map(ForecastPlan)
}

pub(crate) fn parse_quota_at(value: &str) -> std::result::Result<QuotaAt, String> {
    if value == "current" {
        return Ok(QuotaAt::Current);
    }
    parse_instant(value).map(QuotaAt::At)
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum QuotaArg {
    Primary,
    Secondary,
}

impl From<QuotaArg> for QuotaKind {
    fn from(quota: QuotaArg) -> Self {
        match quota {
            QuotaArg::Primary => Self::Primary,
            QuotaArg::Secondary => Self::Secondary,
        }
    }
}

pub(crate) fn parse_instant(value: &str) -> std::result::Result<Instant, String> {
    agent_tapes_core::span::parse_instant(value)
        .ok_or_else(|| format!("`{value}` is not an RFC 3339 timestamp with an offset"))
}

/// `FIRST..LAST`, 1-based and inclusive, either end open.
pub(crate) fn parse_request_range(value: &str) -> std::result::Result<SpanBounds, String> {
    let (first, last) = value
        .split_once("..")
        .ok_or_else(|| format!("`{value}` is not a request range FIRST..LAST"))?;
    let end = |text: &str| -> std::result::Result<Option<usize>, String> {
        if text.is_empty() {
            return Ok(None);
        }
        match text.parse::<usize>() {
            Ok(0) | Err(_) => Err(format!(
                "`{text}` is not a request ordinal; ordinals count from 1"
            )),
            Ok(ordinal) => Ok(Some(ordinal)),
        }
    };
    let (first, last) = (end(first)?, end(last)?);
    if let (Some(first), Some(last)) = (first, last) {
        if first > last {
            return Err(format!("request range {value} ends before it starts"));
        }
    }
    Ok(SpanBounds::Requests { first, last })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TailArg {
    Count(usize),
    All,
}

impl TailArg {
    pub(crate) fn to_cli_value(self) -> String {
        match self {
            Self::Count(count) => count.to_string(),
            Self::All => "all".to_owned(),
        }
    }

    pub(crate) fn count(self) -> Option<usize> {
        match self {
            Self::Count(count) => Some(count),
            Self::All => None,
        }
    }
}

pub(crate) fn parse_tail_arg(value: &str) -> std::result::Result<TailArg, String> {
    if value.eq_ignore_ascii_case("all") {
        return Ok(TailArg::All);
    }
    value
        .parse::<usize>()
        .map(TailArg::Count)
        .map_err(|_| format!("`{value}` is not a non-negative integer or `all`"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TurnsRangeArg {
    pub(crate) first: usize,
    pub(crate) last: Option<usize>,
}

impl TurnsRangeArg {
    pub(crate) fn to_cli_value(self) -> String {
        match self.last {
            Some(last) => format!("{}..{last}", self.first),
            None => format!("{}..", self.first),
        }
    }
}

pub(crate) fn parse_turns_range(value: &str) -> std::result::Result<TurnsRangeArg, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("expected a 0-based turn ordinal N or inclusive range FIRST..LAST".to_owned());
    }
    if let Some((left, right)) = trimmed.split_once("..") {
        if left.is_empty() && right.is_empty() {
            return Err(
                "range `..` needs at least one bound (for example `0..10`, `5..`, or `..10`)"
                    .to_owned(),
            );
        }
        let first = if left.is_empty() {
            0
        } else {
            left.parse::<usize>()
                .map_err(|_| format!("`{left}` is not a 0-based turn ordinal in `{value}`"))?
        };
        let last = if right.is_empty() {
            None
        } else {
            let end = right
                .parse::<usize>()
                .map_err(|_| format!("`{right}` is not a 0-based turn ordinal in `{value}`"))?;
            if end < first {
                return Err(format!("turn range `{value}` ends before it starts"));
            }
            Some(end)
        };
        return Ok(TurnsRangeArg { first, last });
    }
    if let Some((left, right)) = trimmed.split_once('-') {
        if left.parse::<usize>().is_ok() && right.parse::<usize>().is_ok() {
            return Err(format!(
                "use `..` for inclusive turn ranges: `--turns {left}..{right}` (not `{value}`)"
            ));
        }
    }
    let single = trimmed.parse::<usize>().map_err(|_| {
        format!("`{value}` is not a 0-based turn ordinal or inclusive range FIRST..LAST")
    })?;
    Ok(TurnsRangeArg {
        first: single,
        last: Some(single),
    })
}

/// Which project's sessions a command may see.
#[derive(Args, Default)]
pub(crate) struct ScopeArgs {
    /// Restrict to the project containing the current directory: every
    /// worktree of its repository, or the directory's subtree when it is not
    /// in one.
    #[arg(long, conflicts_with_all = ["project", "global"])]
    pub(crate) here: bool,
    /// Restrict to the project containing this path.
    #[arg(long, conflicts_with = "global")]
    pub(crate) project: Option<PathBuf>,
    /// Look at every session on the machine.
    #[arg(long)]
    pub(crate) global: bool,
}

impl ScopeArgs {
    pub(crate) fn within(&self) -> Where<'_> {
        match (&self.project, self.here) {
            (Some(path), _) => Where::Project(path),
            (None, true) => Where::Here,
            (None, false) => Where::Global,
        }
    }

    /// `--latest` answers "the session I was just in", so it looks at this
    /// project unless told otherwise. `list` keeps the opposite default: it
    /// is the survey, and a survey that hides other projects would be a
    /// surprise.
    pub(crate) fn within_or_here(&self) -> Where<'_> {
        match (&self.project, self.global) {
            (Some(path), _) => Where::Project(path),
            (None, true) => Where::Global,
            (None, false) => Where::Here,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum InputFormatArg {
    #[default]
    Auto,
    Openai,
    ChatgptExporter,
    Cos,
    Perplexity,
}

impl From<InputFormatArg> for InputFormat {
    fn from(format: InputFormatArg) -> Self {
        match format {
            InputFormatArg::Auto => Self::Auto,
            InputFormatArg::Openai => Self::Openai,
            InputFormatArg::ChatgptExporter => Self::ChatgptExporter,
            InputFormatArg::Cos => Self::Cos,
            InputFormatArg::Perplexity => Self::Perplexity,
        }
    }
}

/// A caller-supplied export is a separate source collection. Its budgets are
/// enforced before decoding records and its opaque occurrence coordinate is
/// required whenever one native id occurs more than once.
#[derive(Args, Clone, Debug, Default)]
pub(crate) struct InputArgs {
    /// Select exactly one materialized native store; never consult installed stores.
    /// Conflicts with --input and --harness naming another harness.
    /// OpenCode uses an API or database and cannot be selected by a root.
    #[arg(
        long,
        value_name = "antigravity|claude|codex|pi",
        requires = "native_root",
        conflicts_with = "input"
    )]
    pub(crate) native_store: Option<String>,
    /// Harness configuration root: Claude reads PATH/projects; Codex and Pi read
    /// PATH/sessions; Antigravity reads a T3 home (PATH/userdata/providers/antigravity),
    /// an antigravity-cli root (PATH/conversations), or a GEMINI_HOME parent
    /// (PATH/antigravity-cli/conversations). No harness environment is read or
    /// changed. `self` resolves only within this store; --latest and --title
    /// default to this store unless --here, --project, or --global gives a
    /// scope. No live state is attached.
    #[arg(long, value_name = "PATH", requires = "native_store")]
    pub(crate) native_root: Option<PathBuf>,
    /// Select this exact native recording instead of enumerating the root.
    /// Use the source.location.locator returned by list. The path is opened
    /// read-only and its recorded session identity is checked. Missing,
    /// unreadable, or mismatched files refuse without selecting another source.
    #[arg(
        long,
        value_name = "PATH",
        requires = "native_store",
        conflicts_with = "input"
    )]
    pub(crate) native_file: Option<PathBuf>,
    /// Read one or more files, directories, or ZIP archives as supplied
    /// conversation exports. Supplying this option never consults installed
    /// harness stores. Source and archive files must be regular opened files;
    /// FIFO writers are never awaited.
    #[arg(long = "input", value_name = "PATH")]
    pub(crate) input: Vec<PathBuf>,
    /// Detect the supplied representation structurally, or require the named
    /// representation explicitly (`chatgpt-exporter` accepts JSON, Markdown,
    /// and HTML exports; `cos` reads a local Chat on Steroids `sessions/`
    /// directory or one session directory). Explicit producer labels are
    /// marked as declared; ambiguous auto-detection leaves producer provenance
    /// absent.
    #[arg(long, value_enum, default_value_t = InputFormatArg::Auto)]
    pub(crate) input_format: InputFormatArg,
    /// Record the caller's scope label as declared source metadata.
    #[arg(long, value_name = "SCOPE")]
    pub(crate) source_scope: Option<String>,
    /// Maximum compressed or source bytes inspected across supplied inputs (`unlimited` disables).
    #[arg(long, default_value_t = ByteBound::limited(DEFAULT_SCAN_BYTES), value_name = "BYTES|unlimited")]
    pub(crate) scan_bytes: ByteBound,
    /// Maximum uncompressed bytes inspected across supplied inputs (`unlimited` disables).
    #[arg(long, default_value_t = ByteBound::limited(DEFAULT_DECODED_BYTES), value_name = "BYTES|unlimited")]
    pub(crate) decoded_bytes: ByteBound,
    /// Maximum one record or archive member decoded into memory (`unlimited` disables).
    #[arg(long, default_value_t = ByteBound::limited(DEFAULT_RECORD_BYTES), value_name = "BYTES|unlimited")]
    pub(crate) record_bytes: ByteBound,
    /// Maximum serialized transcript response retained for a supplied input (`unlimited` disables).
    #[arg(long, default_value_t = ByteBound::limited(DEFAULT_OUTPUT_BYTES), value_name = "BYTES|unlimited")]
    pub(crate) output_bytes: ByteBound,
    /// Maximum aggregate bytes reserved for normalized supplied-input data (`unlimited` disables).
    /// This is independent of result limits and prevents a collection read
    /// from retaining an unbounded set of normalized records.
    #[arg(long, default_value_t = ByteBound::limited(DEFAULT_RESIDENT_BYTES), value_name = "BYTES|unlimited")]
    pub(crate) resident_bytes: ByteBound,
    /// Select one opaque occurrence coordinate from a supplied collection.
    #[arg(long, value_name = "COORDINATE")]
    pub(crate) occurrence: Option<String>,
    /// Continue a collection listing after this opaque occurrence coordinate.
    #[arg(long, value_name = "COORDINATE")]
    pub(crate) after_occurrence: Option<String>,
}

impl InputArgs {
    pub(crate) fn supplied(&self) -> bool {
        !self.input.is_empty()
    }

    fn options(&self) -> Result<InputOptions> {
        let mut options = InputOptions::new(self.input.clone(), self.input_format.into());
        options.source_scope = self.source_scope.clone();
        options.occurrence = self.occurrence.clone();
        options.after_occurrence = self.after_occurrence.clone();
        options.scan_bytes = self.scan_bytes.get();
        options.decoded_bytes = self.decoded_bytes.get();
        options.record_bytes = self.record_bytes.get();
        options.output_bytes = self.output_bytes.get();
        options.resident_bytes = self.resident_bytes.get();
        options.validate()?;
        Ok(options)
    }

    pub(crate) fn native(&self) -> bool {
        self.native_store.is_some()
    }

    pub(crate) fn native_backends(&self, bytes: u64) -> Result<Vec<Box<dyn Backend>>> {
        let root = self
            .native_root
            .as_ref()
            .ok_or_else(|| anyhow!("--native-store requires --native-root"))?;
        use agent_tapes_core::NativeStore;
        let store = match (self.native_store.as_deref(), self.native_file.as_ref()) {
            (Some("antigravity"), Some(_)) => {
                return Err(anyhow!(
                    "Antigravity reads a T3 home or antigravity-cli directory containing conversation databases and transcripts; --native-file is unsupported for antigravity"
                ));
            }
            (Some("antigravity"), None) => antigravity_native_store(root)?,
            (Some("claude"), Some(path)) => NativeStore::claude_file(path),
            (Some("codex"), Some(path)) => NativeStore::codex_file(path),
            (Some("pi"), Some(path)) => NativeStore::pi_file(path),
            (Some("claude"), None) => NativeStore::claude(root.join("projects")),
            (Some("codex"), None) => NativeStore::codex(root.join("sessions")),
            (Some("pi"), None) => NativeStore::pi(root.join("sessions")),
            (Some("opencode"), _) => return Err(anyhow!("OpenCode uses an API or database, not a configuration root; --native-store opencode is unsupported")),
            _ => return Err(anyhow!("--native-store must be antigravity, claude, codex, or pi")),
        };
        agent_tapes_core::backend::backends_from_native_root(store, root.clone(), bytes)
    }

    pub(crate) fn backends(&self) -> Result<Vec<Box<dyn Backend>>> {
        if self.native() {
            return self.native_backends(agent_tapes_core::backend::DEFAULT_READ_BYTES);
        }
        if !self.supplied() {
            return Ok(agent_tapes_core::backend::backends());
        }
        Ok(vec![Box::new(InputBackend::new(self.options()?)?)])
    }

    pub(crate) fn validate_collection(&self) -> Result<()> {
        if self.after_occurrence.is_some() && !self.supplied() {
            return Err(anyhow!("--after-occurrence requires --input"));
        }
        if self.occurrence.is_some() && !self.supplied() {
            return Err(anyhow!("--occurrence requires --input"));
        }
        if self.occurrence.is_some() && self.after_occurrence.is_some() {
            return Err(anyhow!("--occurrence conflicts with --after-occurrence"));
        }
        Ok(())
    }

    pub(crate) fn validate_bulk(&self) -> Result<()> {
        self.validate_collection()?;
        if self.occurrence.is_some() {
            return Err(anyhow!(
                "--occurrence selects one record and is not available for collection views"
            ));
        }
        Ok(())
    }
}

pub(crate) fn antigravity_native_store(root: &Path) -> Result<agent_tapes_core::NativeStore> {
    use agent_tapes_core::NativeStore;
    use std::io::ErrorKind;

    match std::fs::symlink_metadata(root) {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(NativeStore::antigravity(root))
        }
        Ok(meta) if !meta.is_dir() => return Ok(NativeStore::antigravity_cli(root)),
        Err(_) => return Ok(NativeStore::antigravity_cli(root)),
        Ok(_) => {}
    }

    let present = |path: PathBuf| match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) => !matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory),
    };
    let has_t3 = present(root.join("userdata/providers/antigravity"));
    let has_direct = present(root.join("conversations"));
    let has_gemini_home = present(root.join("antigravity-cli"));
    let layouts = usize::from(has_t3) + usize::from(has_direct) + usize::from(has_gemini_home);
    if layouts > 1 {
        return Err(anyhow!(
            "ambiguous Antigravity native root {}: contains multiple store layouts; pass the specific T3 home or antigravity-cli directory",
            root.display()
        ));
    }
    if has_direct {
        Ok(NativeStore::antigravity_cli(root))
    } else if has_gemini_home {
        Ok(NativeStore::antigravity_cli(root.join("antigravity-cli")))
    } else {
        Ok(NativeStore::antigravity(root))
    }
}

pub(crate) fn refuse_full_supplied(input: &InputArgs) -> Result<()> {
    if input.supplied() {
        return Err(misuse(
            "--full reads installed recordings; a supplied input is bounded by \
             --scan-bytes, --decoded-bytes, and --record-bytes",
        ));
    }
    Ok(())
}

pub(crate) fn reject_installed_selection(
    input: &InputArgs,
    harness: Option<&str>,
    scope: &ScopeArgs,
) -> Result<()> {
    if input.native() && harness.is_some_and(|h| Some(h) != input.native_store.as_deref()) {
        return Err(misuse(
            "--native-store conflicts with --harness naming another harness",
        ));
    }
    if !input.supplied() {
        return Ok(());
    }
    if harness.is_some() || scope.here || scope.project.is_some() || scope.global {
        return Err(misuse(
            "--input conflicts with installed-store selectors --harness, --here, --project, and --global",
        ));
    }
    Ok(())
}

/// How much of each installed recording a transcript read takes.
/// The price table a command prices its reported costs with.
#[derive(Args, Clone, Debug, Default)]
pub(crate) struct PriceArgs {
    /// Price each figure this command reports a harness cost for with this
    /// tapes-price-table/1, /2 or /3 file, adding `list_price_estimate` beside
    /// that cost, never in its place, exactly as `usage --prices` prices it.
    /// Without the flag the table is the file TAPES_PRICES names, else the
    /// config table $XDG_CONFIG_HOME/tapes/prices.toml (or
    /// ~/.config/tapes/prices.toml) merged over the fetched table
    /// $XDG_DATA_HOME/tapes/prices.toml (or ~/.local/share/tapes/prices.toml):
    /// a config row prices its id and aliases, and fetched rows price the
    /// rest; with none, no estimate is given. A table named here or by
    /// TAPES_PRICES is used alone, and refuses when missing or invalid; an
    /// invalid config table is reported on stderr and leaves the estimate
    /// absent; an invalid fetched table, or one in another currency than the
    /// config table, is reported and left out. A replica's answer under
    /// --remote is not priced.
    #[arg(long, value_name = "FILE")]
    pub(crate) prices: Option<PathBuf>,
    /// Do not refresh the fetched price table before pricing, as
    /// TAPES_OFFLINE=1 does. Without it, a command that prices with neither
    /// --prices nor TAPES_PRICES first runs `tapes prices update` under
    /// shorter time limits when the fetched table is absent or no source
    /// succeeded in 24 hours, at most once an hour. A source that fails is
    /// one stderr warning, `prices refreshed, except …` or `prices not
    /// refreshed (…)`, and never fails the command. Only a command that
    /// prices refreshes: `stats` over a selection, and `usage --forecast` and
    /// --allowance-rates, never do. Concurrent commands refresh once. A
    /// replica answering a --remote read runs offline, so it never refreshes
    /// either.
    #[arg(long)]
    pub(crate) offline: bool,
}

impl PriceArgs {
    /// The table to price with, as `usage` finds it.
    pub(crate) fn table(&self) -> Result<Option<agent_tapes_core::pricing::PriceTable>> {
        price_table(self.prices.as_deref(), self.offline)
    }

    /// Refuse a named table that cannot be read, for a path that prices
    /// nothing, without refreshing the fetched table.
    pub(crate) fn validate(&self) -> Result<()> {
        validate_price_table(self.prices.as_deref())
    }
}

/// Refuse a table `named` or `TAPES_PRICES` names that cannot be read. The
/// fetched table is not refreshed.
pub(crate) fn validate_price_table(named: Option<&Path>) -> Result<()> {
    agent_tapes_core::pricing::lookup(named).map(|_| ())
}

/// The price table `named` or the environment selects, after refreshing the
/// fetched table when it is due, warning about each table set aside.
pub(crate) fn price_table(
    named: Option<&Path>,
    offline: bool,
) -> Result<Option<agent_tapes_core::pricing::PriceTable>> {
    prices::refresh_before_pricing(named, offline);
    let lookup = agent_tapes_core::pricing::lookup(named)?;
    for warning in &lookup.warnings {
        eprintln!("warning: {warning}");
    }
    if let PriceLookup::ConfigInvalid { path, error } = &lookup.found {
        eprintln!(
            "warning: the config price table {} is not used, so no list-price estimate is given: {error}",
            path.display()
        );
    }
    Ok(lookup.found.table().cloned())
}

#[derive(Args, Clone, Copy, Debug, Default)]
pub(crate) struct ReadArgs {
    /// Read at most this much from the end of each installed Claude, Codex,
    /// Pi, or Antigravity recording [default: 4MiB], between 64KiB and 1GiB. The window is
    /// held in memory whole. Supplied inputs keep their own byte budgets.
    #[arg(long, value_name = "BYTES")]
    pub(crate) read_bytes: Option<ByteSize>,
}

impl ReadArgs {
    pub(crate) fn refuse_supplied(&self, input: &InputArgs) -> Result<()> {
        if self.read_bytes.is_some() && input.supplied() {
            return Err(misuse(
                "--read-bytes bounds installed recordings; a supplied input is bounded by \
                 --scan-bytes, --decoded-bytes, and --record-bytes",
            ));
        }
        Ok(())
    }

    pub(crate) fn backends(&self, input: &InputArgs) -> Result<Vec<Box<dyn Backend>>> {
        if input.supplied() {
            self.refuse_supplied(input)?;
            return input.backends();
        }
        if input.native() {
            return input.native_backends(
                self.read_bytes
                    .map_or(agent_tapes_core::backend::DEFAULT_READ_BYTES, ByteSize::get),
            );
        }
        match self.read_bytes {
            Some(bytes) => agent_tapes_core::backend::backends_with_read_bytes(bytes.get()),
            None => Ok(agent_tapes_core::backend::backends()),
        }
    }
}

/// Which turn kinds a transcript keeps. Kinds are named by the labels turns
/// carry: operator, assistant, reasoning, tool, control, ambient, notice, and
/// unknown.
#[derive(Args, Clone, Debug, Default)]
pub(crate) struct TurnKindArgs {
    /// Keep only turns of these kinds; repeatable or comma-separated. Kept
    /// turns carry their timestamps and original ordinals, and every other
    /// turn is counted by kind under `projection`.
    #[arg(long, value_name = "KIND", value_delimiter = ',', value_parser = turn_kind_parser(), conflicts_with = "omit")]
    pub(crate) only: Vec<TurnKind>,
    /// Keep operator turns sent by person, program, or harness. Origin requires
    /// positive sender evidence; turns without an origin never match.
    #[arg(long, value_name = "ORIGIN", value_parser = origin_parser())]
    pub(crate) origin: Option<agent_tapes_core::model::OperatorOrigin>,
    /// Keep every turn but those of these kinds; repeatable or
    /// comma-separated. Omitted turns are counted by kind under `projection`.
    #[arg(long, value_name = "KIND", value_delimiter = ',', value_parser = turn_kind_parser())]
    pub(crate) omit: Vec<TurnKind>,
}

impl TurnKindArgs {
    /// The selection the flags ask for, with the flag that asked for it.
    pub(crate) fn selection(&self) -> Option<(TurnSelection, &'static str)> {
        let (mut selection, flag) = if !self.only.is_empty() {
            (TurnSelection::only(self.only.iter().copied()), "--only")
        } else if !self.omit.is_empty() {
            (TurnSelection::omit(self.omit.iter().copied()), "--omit")
        } else if self.origin.is_some() {
            (TurnSelection::only(TurnKind::ALL), "--origin")
        } else {
            return None;
        };
        if let Some(origin) = self.origin {
            selection = selection.with_origin(origin);
        }
        Some((selection, flag))
    }
}

fn origin_parser(
) -> impl clap::builder::TypedValueParser<Value = agent_tapes_core::model::OperatorOrigin> {
    use agent_tapes_core::model::OperatorOrigin;
    use clap::builder::TypedValueParser as _;
    clap::builder::PossibleValuesParser::new(["person", "program", "harness"]).map(|label| {
        match label.as_str() {
            "person" => OperatorOrigin::Person,
            "program" => OperatorOrigin::Program,
            "harness" => OperatorOrigin::Harness,
            _ => unreachable!("origin parser admits only origin labels"),
        }
    })
}

fn turn_kind_parser() -> impl clap::builder::TypedValueParser<Value = TurnKind> {
    use clap::builder::TypedValueParser as _;
    clap::builder::PossibleValuesParser::new(TurnKind::ALL.map(TurnKind::label))
        .map(|label| TurnKind::from_label(&label).expect("the parser admits only turn-kind labels"))
}

/// The fields of a selector that accept a session id, so `self` can be
/// replaced with the caller's own id before the selector is read.
pub(crate) trait SelfSelectable {
    fn ids_mut(&mut self) -> (&mut Option<String>, &mut Vec<String>);
    fn harness_mut(&mut self) -> &mut Option<String>;
    fn input_supplied(&self) -> bool;
    fn input(&self) -> &InputArgs;
    fn set_resolved_t3(&mut self, _thread: agent_tapes_core::model::T3Thread) {}
}

/// Replace `self` in a selector with the caller's own session id, reporting
/// what it became. A supplied input holds no session of the caller's, and a
/// replica holds sessions of the machine that answered, so `self` refuses
/// there.
pub(crate) fn apply_self(selector: &mut dyn SelfSelectable, remote: Option<&str>) -> Result<()> {
    let supplied = selector.input_supplied();
    let (session, exclude) = selector.ids_mut();
    let named = session.as_deref() == Some(self_token::TOKEN)
        || exclude.iter().any(|id| id == self_token::TOKEN);
    if !named {
        return Ok(());
    }
    if let Some(destination) = remote {
        return Err(anyhow!(
            "self names the caller's own session on this machine; replica {destination} holds the sessions of the machine that answered it, so name an id that replica lists"
        ));
    }
    if supplied {
        return Err(anyhow!(
            "self names the caller's own installed session and selects nothing from a supplied input"
        ));
    }
    let backends = selector.input().backends()?;
    let resolved = self_token::resolve(&backends)?;
    let (session, exclude) = selector.ids_mut();
    eprintln!("Note: {}.", resolved.report());
    for id in session.iter_mut().chain(exclude.iter_mut()) {
        if id == self_token::TOKEN {
            id.clone_from(&resolved.id);
        }
    }
    Ok(())
}

/// Replace T3 Code references in a selector with the native sessions they
/// name. A replica resolves a reference against its own store.
pub(crate) fn apply_t3(selector: &mut dyn SelfSelectable, remote: Option<&str>) -> Result<()> {
    let origin = if remote.is_some() {
        t3_reference::Origin::Remote
    } else if selector.input_supplied() || selector.input().native() {
        t3_reference::Origin::Supplied
    } else {
        t3_reference::Origin::Installed
    };
    let mut harness = selector.harness_mut().take();
    let (session, exclude) = selector.ids_mut();
    let rewritten = t3_reference::rewrite(session, exclude, &mut harness, origin);
    *selector.harness_mut() = harness;
    if let Some(thread) = rewritten? {
        selector.set_resolved_t3(thread);
    }
    Ok(())
}

impl SelfSelectable for SelectionArgs {
    fn ids_mut(&mut self) -> (&mut Option<String>, &mut Vec<String>) {
        (&mut self.session, &mut self.exclude)
    }

    fn harness_mut(&mut self) -> &mut Option<String> {
        &mut self.harness
    }

    fn input_supplied(&self) -> bool {
        self.input.supplied()
    }

    fn input(&self) -> &InputArgs {
        &self.input
    }

    fn set_resolved_t3(&mut self, thread: agent_tapes_core::model::T3Thread) {
        self.resolved_t3 = Some(thread);
    }
}

impl SelfSelectable for SessionQueryArgs {
    fn ids_mut(&mut self) -> (&mut Option<String>, &mut Vec<String>) {
        (&mut self.session, &mut self.exclude)
    }

    fn harness_mut(&mut self) -> &mut Option<String> {
        &mut self.harness
    }

    fn input_supplied(&self) -> bool {
        self.input.supplied()
    }

    fn input(&self) -> &InputArgs {
        &self.input
    }
}

pub(crate) fn id_selection<'a>(id: &'a str, harness: Option<&'a str>) -> Selection<'a> {
    match harness {
        Some(harness) => Selection::IdInHarness { id, harness },
        None => Selection::Id(id),
    }
}

/// Select one session by ID, exact recorded title, or latest activity.
/// ID resolution honors harness restrictions; title and latest selection also
/// honor project scope.
#[derive(Args)]
pub(crate) struct SelectionArgs {
    /// Session identifier, full or a prefix whose bounded native discovery proves unique, or `self` for the
    /// session the caller runs in, as its harness's exported variable names it,
    /// or a T3 Code thread link or thread id for the native session it runs on.
    /// Identity mismatches refuse prefix fallback; a correct exact match wins
    /// even after another candidate's read failure. The filename/header rule
    /// also applies to Pi's explicit recording file. Recording reads accept only
    /// regular opened files and never wait for FIFO writers. Identity-bearing
    /// records must match the selected native session in the opening and bounded
    /// tail, or throughout a full read. Repeated directory recording IDs choose the newest
    /// modification time, then the lexically first locator, as listing does.
    /// Antigravity refuses duplicate identities across provider profiles.
    /// --native-file selects one locator explicitly. Listing prefilters with uncertain native
    /// identity defer to normalization and its diagnostics.
    #[arg(
        required_unless_present_any = ["latest", "title", "occurrence"],
        conflicts_with_all = ["latest", "title", "occurrence", "exclude", "here", "project", "global"]
    )]
    pub(crate) session: Option<String>,
    /// Match the recorded title exactly in scope; incomplete or ambiguous lookup refuses.
    #[arg(long, conflicts_with_all = ["session", "latest", "occurrence", "exclude"])]
    pub(crate) title: Option<String>,
    /// Take the most recent session in scope instead of naming one. A
    /// caller asking from inside a live session is usually itself the most
    /// recent one in its own project, so reaching an older session takes
    /// `--exclude self`.
    #[arg(long)]
    pub(crate) latest: bool,
    /// Pass over this session when taking the latest. Repeatable. An agent
    /// asking from inside its own session passes `self` here.
    /// A T3 Code thread link or thread id names its native session.
    #[arg(long, requires = "latest")]
    pub(crate) exclude: Vec<String>,
    /// Restrict ID, prefix, title, or latest lookup to one harness.
    /// Incomplete prefix lookups identify the stores searched and their completeness.
    #[arg(long)]
    pub(crate) harness: Option<String>,
    #[command(flatten)]
    pub(crate) scope: ScopeArgs,
    #[command(flatten)]
    pub(crate) input: InputArgs,
    #[arg(skip)]
    pub(crate) resolved_t3: Option<agent_tapes_core::model::T3Thread>,
}

impl SelectionArgs {
    pub(crate) fn validate_input(&self) -> Result<()> {
        self.input.validate_collection()?;
        reject_installed_selection(&self.input, self.harness.as_deref(), &self.scope)?;
        if self.input.supplied() && self.latest {
            return Err(misuse(
                "--latest is not available for caller-supplied inputs; name an id, exact title, or --occurrence",
            ));
        }
        if self.input.after_occurrence.is_some() {
            return Err(misuse(
                "--after-occurrence is only available for collection selections",
            ));
        }
        Ok(())
    }

    fn within_or_here(&self) -> Where<'_> {
        if self.input.supplied()
            || (self.input.native() && !self.scope.here && self.scope.project.is_none())
        {
            Where::Global
        } else {
            self.scope.within_or_here()
        }
    }

    pub(crate) fn selection(&self) -> Selection<'_> {
        match (
            self.input.occurrence.as_deref(),
            self.session.as_deref(),
            self.title.as_deref(),
        ) {
            (Some(occurrence), _, _) => Selection::Occurrence(occurrence),
            (None, Some(session), _) => id_selection(session, self.harness.as_deref()),
            (None, _, Some(title)) => Selection::Title {
                title,
                within: self.within_or_here(),
                harness: self.harness.as_deref(),
            },
            (None, None, None) => Selection::Latest {
                within: self.within_or_here(),
                harness: self.harness.as_deref(),
                exclude: &self.exclude,
            },
        }
    }

    pub(crate) fn latest_warnings(&self, backends: &[Box<dyn Backend>]) -> Result<Vec<String>> {
        if !self.latest {
            return Ok(Vec::new());
        }
        agent_tapes_core::selection_warnings_with_backends(backends, self.selection())
    }
}

/// The common single-session and session-set selectors for aggregate-capable views.
#[derive(Args)]
#[group(multiple = true)]
pub(crate) struct SessionQueryArgs {
    /// Session identifier, full or a prefix whose bounded native discovery proves unique, or `self` for the
    /// session the caller runs in, as its harness's exported variable names it,
    /// or a T3 Code thread link or thread id for the native session it runs on.
    /// Identity mismatches refuse prefix fallback; a correct exact match wins
    /// even after another candidate's read failure. The filename/header rule
    /// also applies to Pi's explicit recording file. Recording reads accept only
    /// regular opened files and never wait for FIFO writers. Identity-bearing
    /// records must match the selected native session in the opening and bounded
    /// tail, or throughout a full read. Repeated directory recording IDs choose the newest
    /// modification time, then the lexically first locator, as listing does.
    /// --native-file selects one locator explicitly. Listing prefilters with uncertain native
    /// identity defer to normalization and its diagnostics.
    #[arg(conflicts_with_all = ["title", "latest", "occurrence", "exclude", "here", "project", "global"])]
    pub(crate) session: Option<String>,
    /// Match the recorded title exactly in scope; incomplete or ambiguous lookup refuses.
    #[arg(long, conflicts_with_all = ["session", "latest", "occurrence", "exclude", "limit", "model", "launch", "directory", "since", "until", "sort", "search"])]
    pub(crate) title: Option<String>,
    /// Take the most recent session in scope instead of naming one. A
    /// caller asking from inside a live session is usually itself the most
    /// recent one in its own project, so reaching an older session takes
    /// `--exclude self`.
    #[arg(long)]
    pub(crate) latest: bool,
    /// Pass over this session when taking the latest. Repeatable. An agent
    /// asking from inside its own session passes `self` here.
    /// A T3 Code thread link or thread id names its native session.
    #[arg(long, requires = "latest")]
    pub(crate) exclude: Vec<String>,
    /// Restrict ID, prefix, title, latest, or set selection to one harness.
    #[arg(long)]
    pub(crate) harness: Option<String>,
    #[command(flatten)]
    pub(crate) scope: ScopeArgs,
    #[command(flatten)]
    pub(crate) input: InputArgs,
    /// Take at most this many sessions from each harness [default: 20].
    #[arg(long, conflicts_with_all = ["session", "latest", "title", "occurrence"])]
    pub(crate) limit: Option<usize>,
    /// Match case-insensitively against the full model identity, `id` or
    /// `id (variant)`. Sessions without a model never match.
    #[arg(long, value_name = "SUBSTRING", conflicts_with_all = ["session", "latest", "title", "occurrence"])]
    pub(crate) model: Option<String>,
    /// Keep sessions the harness records as interactive or headless. Pi
    /// records one only with `tapes install pi`, OpenCode with `tapes install opencode`, and sessions
    /// without a recognized marker never match.
    #[arg(long, value_enum, value_name = "MODE", conflicts_with_all = ["session", "latest", "title", "occurrence"])]
    pub(crate) launch: Option<LaunchArg>,
    /// Match case-insensitively against the recorded directory path.
    /// Sessions without a directory never match.
    #[arg(long, value_name = "SUBSTRING", conflicts_with_all = ["session", "latest", "title", "occurrence"])]
    pub(crate) directory: Option<String>,
    /// Keep sessions whose newest recorded activity, `last_activity_at`,
    /// is at or after this timestamp. RFC 3339 timestamps with an offset
    /// and bare YYYY-MM-DD dates are accepted. A Claude, Codex or Pi
    /// recording file last modified more than a day before it is skipped
    /// without being parsed, since a recording is only appended to; such a
    /// file raises no unreadable-recording note.
    #[arg(
        long,
        value_name = "TIMESTAMP",
        value_parser = agent_tapes_core::parse_activity_timestamp,
        conflicts_with_all = ["session", "latest", "title", "occurrence"]
    )]
    pub(crate) since: Option<agent_tapes_core::ActivityTimestamp>,
    /// Keep sessions whose newest recorded activity, `last_activity_at`,
    /// is before this timestamp. RFC 3339 timestamps with an offset and
    /// bare YYYY-MM-DD dates are accepted.
    #[arg(
        long,
        value_name = "TIMESTAMP",
        value_parser = agent_tapes_core::parse_activity_timestamp,
        conflicts_with_all = ["session", "latest", "title", "occurrence"]
    )]
    pub(crate) until: Option<agent_tapes_core::ActivityTimestamp>,
    /// Order the selection by `last_activity_at` before --limit takes
    /// from it: newest first by default, or oldest first.
    #[arg(long, value_enum, value_name = "ORDER", conflicts_with_all = ["session", "latest", "title", "occurrence"])]
    pub(crate) sort: Option<SortArg>,
    /// Match case-insensitively against the last 32 normalized turns in
    /// each candidate session. The fixed tail keeps the selection bounded;
    /// a match outside it is not considered.
    #[arg(long, value_name = "SUBSTRING", conflicts_with_all = ["session", "latest", "title", "occurrence"])]
    pub(crate) search: Option<String>,
}

impl SessionQueryArgs {
    pub(crate) fn validate_input(&self) -> Result<()> {
        self.input.validate_collection()?;
        reject_installed_selection(&self.input, self.harness.as_deref(), &self.scope)?;
        if self.input.supplied() && self.latest {
            return Err(misuse(
                "--latest is not available for caller-supplied inputs; name an id, exact title, or --occurrence",
            ));
        }
        if self.input.occurrence.is_some()
            && (self.limit.is_some()
                || self.model.is_some()
                || self.launch.is_some()
                || self.directory.is_some()
                || self.since.is_some()
                || self.until.is_some()
                || self.sort.is_some()
                || self.search.is_some())
        {
            return Err(misuse("--occurrence conflicts with collection filters"));
        }
        if self.input.after_occurrence.is_some()
            && (self.session.is_some() || self.title.is_some() || self.latest)
        {
            return Err(misuse(
                "--after-occurrence is only available for collection selections",
            ));
        }
        Ok(())
    }

    fn within_or_here(&self) -> Where<'_> {
        if self.input.supplied()
            || (self.input.native() && !self.scope.here && self.scope.project.is_none())
        {
            Where::Global
        } else {
            self.scope.within_or_here()
        }
    }

    pub(crate) fn single(&self) -> Option<Selection<'_>> {
        if let Some(occurrence) = self.input.occurrence.as_deref() {
            return Some(Selection::Occurrence(occurrence));
        }
        if let Some(id) = self.session.as_deref() {
            return Some(id_selection(id, self.harness.as_deref()));
        }
        if let Some(title) = self.title.as_deref() {
            return Some(Selection::Title {
                title,
                within: self.within_or_here(),
                harness: self.harness.as_deref(),
            });
        }
        self.latest.then_some(Selection::Latest {
            within: self.within_or_here(),
            harness: self.harness.as_deref(),
            exclude: &self.exclude,
        })
    }

    pub(crate) fn latest_warnings(&self, backends: &[Box<dyn Backend>]) -> Result<Vec<String>> {
        let Some(selection) = self.single() else {
            return Ok(Vec::new());
        };
        if !self.latest {
            return Ok(Vec::new());
        }
        agent_tapes_core::selection_warnings_with_backends(backends, selection)
    }

    pub(crate) fn has_set_selection(&self) -> bool {
        self.scope.here
            || self.scope.global
            || self.scope.project.is_some()
            || self.input.supplied()
            || self.input.native()
            || self.input.after_occurrence.is_some()
            || self.harness.is_some()
            || self.limit.is_some()
            || self.model.is_some()
            || self.launch.is_some()
            || self.directory.is_some()
            || self.since.is_some()
            || self.until.is_some()
            || self.sort.is_some()
            || self.search.is_some()
    }

    pub(crate) fn set(&self) -> agent_tapes_core::SessionSelection<'_> {
        agent_tapes_core::SessionSelection {
            within: if self.input.supplied() {
                Where::Global
            } else {
                self.scope.within()
            },
            harness: if self.input.supplied() {
                None
            } else {
                self.harness.as_deref()
            },
            limit: self.limit,
            filters: agent_tapes_core::ListFilters {
                model: self.model.as_deref(),
                launch: self.launch.map(Into::into),
                directory: self.directory.as_deref(),
                since: self.since,
                until: self.until,
                search: self.search.as_deref(),
                search_turns: None,
                native_ids: None,
            },
            sort: self.sort.unwrap_or(SortArg::Newest).into(),
        }
    }

    pub(crate) fn validate_window(&self) -> Result<()> {
        if self
            .since
            .zip(self.until)
            .is_some_and(|(since, until)| since >= until)
        {
            return Err(anyhow!("--since must be earlier than --until"));
        }
        Ok(())
    }

    pub(crate) fn describe_search(&self) {
        if self.search.is_some() {
            eprintln!("Searching a bounded window of normalized turns in each candidate session before applying --limit.");
        }
    }
}

/// What a change view was asked for on the command line.
#[derive(Args, Debug)]
pub(crate) struct ChangeAsk {
    /// Price the commits these revisions name, as
    /// tapes-change-usage/4. Repeatable. A change view reads the
    /// repository holding the current directory, or the one --project
    /// names, read-only through git, and every installed Claude, Codex
    /// and Pi recording active from an hour before the earliest selected
    /// commit to half an hour after the latest; an OpenCode session
    /// refuses the repeated whole read a change view makes, so it is listed
    /// under `membership.unreadable` and takes no part. Each session is divided
    /// over every commit its evidence admits, so what a session gives a
    /// commit does not depend on what else is selected, though a wider
    /// selection reads the sessions of a wider interval. The
    /// answer has rows per commit, agent (`harness:model#effort`) and
    /// role (`author`, `reviewer`, `proximate`), each with requests,
    /// native tokens by harness and model, disjoint categories, the part
    /// of a recorded total no request explains, and the same amounts by
    /// evidence tier and basis; the uncommitted buckets per worktree and
    /// branch; unattributed amounts by reason; `unselected`, the shares
    /// the same sessions' evidence gives commits not selected, reported
    /// apart and out of the rows' total; `labelled`, work evidence records
    /// name of which the repository holds no commit, also out of it; and
    /// totals, in which rows, uncommitted, unattributed, unselected and
    /// labelled add up to the sessions' wholes. Each session names what
    /// placed it (`placement`: recording, evidence, inherited). Without
    /// --detail the answer leaves out the per-row evidence, `unselected`,
    /// `sessions` and `evidence` and keeps every total, so the rows, what
    /// lies outside the selection and the sessions' wholes still add up. With
    /// --evidence, the sessions its records name are placed by them alone.
    /// A change view refuses a session selection other than
    /// `<SESSION> --by commit`, --family, --global, --window, span flags,
    /// --full, --series, --reconcile, --event-keys, allowance rates,
    /// forecasts, listing filters, --read-bytes and supplied inputs; an
    /// unknown revision refuses with git's message, and an empty
    /// selection refuses.
    #[arg(long = "commit", value_name = "REV", conflicts_with_all = ["range", "branch", "commits_from"])]
    pub(crate) commit: Vec<String>,
    /// Price the commits of a range, `A..B` or `A...B` as `git log` reads
    /// them, as --commit does.
    #[arg(long, value_name = "A..B", conflicts_with_all = ["branch", "commits_from"])]
    pub(crate) range: Option<String>,
    /// Price a branch's commits, as --commit does: a live branch's
    /// commits the default branch lacks, or, for a branch with none, the
    /// commits each merge whose subject names it (`Merge branch 'name'`,
    /// `Merge remote-tracking branch 'origin/name'`, `Merge pull request
    /// #n from owner/name`, or `merge(name): ...` for a branch named
    /// `name` or ending in `/name`) brought from its second parent. A
    /// branch that is neither refuses, naming --range and --commits-from.
    #[arg(long, value_name = "NAME", conflicts_with = "commits_from")]
    pub(crate) branch: Option<String>,
    /// Price the commits a file lists, or standard input for `-`, as
    /// --commit does: one revision per line, blank lines and lines
    /// starting with `#` ignored. This is how work from a forge other than
    /// GitHub is priced; `git log --format=%H BASE..HEAD` lists a
    /// branch's commits.
    #[arg(long, value_name = "FILE|-")]
    pub(crate) commits_from: Option<String>,
    /// Price pull request N of the repository's GitHub remote, as --commit
    /// does. tapes asks `gh pr view N --json ...` and fetches nothing else:
    /// it never runs `git fetch` or writes to the repository. Without `gh`,
    /// or when `gh` fails (not authenticated, no GitHub remote, no such
    /// pull request), --pr refuses, naming what failed; --commits-from
    /// takes the commits instead. The commits depend on how the pull
    /// request ended, and the output names the rule under `method`: an
    /// open or unmerged closed pull request selects its listed commits that
    /// exist locally, reporting the others by sha; one merged with a merge
    /// commit (two parents, the second reaching the listed commits)
    /// selects the listed commits, not the merge commit; one rebase-merged
    /// (one parent, and the last n first-parent commits ending at the merge
    /// commit, n being the number listed, carry the listed subjects in
    /// order) selects those commits; one squash-merged (one parent, not a
    /// rebase) selects the squash commit and any listed commit that still
    /// exists locally; when none of these fits, the listed commits that
    /// exist locally are selected and the output says why. A squashed or
    /// rebased commit admits evidence over the pull request's lifetime,
    /// from its creation to its merge, widened by the usual lookback and
    /// lookahead, besides its own window, so edits made days before the
    /// merge link to it by their content digests, one tier down; this is
    /// the one selection that adds evidence, and `--commit SQUASH_SHA`
    /// alone uses the commit's own window. The view reports the pull
    /// request's number, state, method, base and head names and lifetime.
    /// `--by merge` groups by first-parent merge offline; --pr is the
    /// forge's view of the same grouping.
    #[arg(
        long,
        value_name = "N",
        conflicts_with_all = ["commit", "range", "branch", "commits_from"]
    )]
    pub(crate) pr: Option<u64>,
    /// List the evidence behind each change-view row and bucket: its
    /// session, kind (created, edited, worktree, proximity, inspected,
    /// binding, event), tier, time or span, the commits it names, how an
    /// observed sha resolved (exact, patch-id, digests) with the sha the
    /// recording named, and for an evidence record its file, producer,
    /// label and role. Evidence carries shas, paths and times, never
    /// transcript text.
    #[arg(long)]
    pub(crate) explain: bool,
    /// Show everything a change view holds, in text and in --json: each
    /// unselected commit, the evidence behind each row, every dimension
    /// column with full subjects, the tier list, uncommitted work by
    /// place, unattributed work by reason, labelled work, the sessions and
    /// the evidence files. Without it a change view shows the selected
    /// rows, their total, one line for what lies outside the selection and
    /// one for all sessions, figures that still add up. Other usage views
    /// ignore it.
    #[arg(long)]
    pub(crate) detail: bool,
    /// The evidence tiers that take part in a change view,
    /// comma-separated from `bound`, `matched` and `estimated` [default:
    /// all three]. The named tiers take part together, never as a
    /// cascade, so a tier alone places what it alone would; what only
    /// the left-out tiers would place is unattributed as `tiers not
    /// asked`, naming them under `excluded_tiers`. `tiers` names the
    /// tiers that ran.
    #[arg(long, value_enum, value_name = "TIER", value_delimiter = ',')]
    pub(crate) tiers: Vec<TierArg>,
    /// With --evidence, only the sessions the files' `binding` and `event`
    /// records name take part in the change view, each placed by its
    /// records alone and looked up by id, with no listing and none of
    /// their subagent or launched sessions, so a ledger's export gives the
    /// ledger's own figure.
    #[arg(long, requires = "evidence")]
    pub(crate) evidence_only: bool,
}

impl ChangeAsk {
    fn selects(&self) -> bool {
        !self.commit.is_empty()
            || self.range.is_some()
            || self.branch.is_some()
            || self.commits_from.is_some()
            || self.pr.is_some()
    }

    /// Whether the arguments ask for a change view: a change selector, a
    /// change view's own flag, or a dimension only a change view groups by.
    pub(crate) fn asked(&self, by: &[ByArg]) -> bool {
        self.selects()
            || self.explain
            || self.evidence_only
            || !self.tiers.is_empty()
            || by.iter().any(|by| by.change_only())
    }

    pub(crate) fn selection(
        &self,
    ) -> Result<Option<agent_tapes_core::change_usage::ChangeSelection<'static>>> {
        use agent_tapes_core::change_usage::ChangeSelection;
        if !self.commit.is_empty() {
            return Ok(Some(ChangeSelection::Commits(self.commit.clone())));
        }
        if let Some(range) = &self.range {
            return Ok(Some(ChangeSelection::Range(range.clone())));
        }
        if let Some(branch) = &self.branch {
            return Ok(Some(ChangeSelection::Branch(branch.clone())));
        }
        let Some(source) = &self.commits_from else {
            return Ok(None);
        };
        let text = read_commits_from(source, MAX_COMMITS_FROM_BYTES)?;
        let revisions = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_owned)
            .collect();
        let source = if source == "-" {
            "standard input".to_owned()
        } else {
            source.clone()
        };
        Ok(Some(ChangeSelection::List { source, revisions }))
    }
}

const MAX_COMMITS_FROM_BYTES: usize = 4 * 1024 * 1024;

fn open_regular_commits_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::File::options()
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
            "commit list source is not a regular file",
        ));
    }
    Ok(file)
}

fn read_bounded_utf8<R: std::io::Read>(reader: R, label: &str, max_bytes: usize) -> Result<String> {
    use std::io::Read as _;

    let mut bytes = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    reader
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|error| anyhow!("--commits-from {label} could not be read: {error}"))?;
    if bytes.len() > max_bytes {
        return Err(anyhow!(
            "--commits-from {label} exceeds the {} limit",
            human_bytes(max_bytes as u64)
        ));
    }
    String::from_utf8(bytes)
        .map_err(|error| anyhow!("--commits-from {label} is not valid UTF-8: {error}"))
}

fn read_commits_from(source: &str, max_bytes: usize) -> Result<String> {
    if source == "-" {
        return read_bounded_utf8(std::io::stdin().lock(), "-", max_bytes);
    }
    let file = open_regular_commits_file(Path::new(source))
        .map_err(|error| anyhow!("--commits-from {source} could not be read: {error}"))?;
    let metadata = file
        .metadata()
        .map_err(|error| anyhow!("--commits-from {source} could not be read: {error}"))?;
    if metadata.len() > max_bytes as u64 {
        return Err(anyhow!(
            "--commits-from {source} exceeds the {} limit",
            human_bytes(max_bytes as u64)
        ));
    }
    read_bounded_utf8(file, source, max_bytes)
}

pub(crate) fn parse_idle(value: &str) -> Result<i64, String> {
    let duration = humantime::parse_duration(value).map_err(|error| error.to_string())?;
    i64::try_from(duration.as_millis())
        .map_err(|_| "idle duration exceeds the millisecond range".to_owned())
}

pub(crate) fn parse_search_turns(value: &str) -> std::result::Result<usize, String> {
    if value == "all" {
        return Ok(usize::MAX);
    }
    value
        .parse::<usize>()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| "expected a positive number of turns or all".to_owned())
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum IntegrationArg {
    Pi,
    Opencode,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_and_turns_parsers_enforce_syntax_and_helpful_hints() {
        assert_eq!(parse_tail_arg("0"), Ok(TailArg::Count(0)));
        assert_eq!(parse_tail_arg("40"), Ok(TailArg::Count(40)));
        assert_eq!(parse_tail_arg("all"), Ok(TailArg::All));
        assert_eq!(parse_tail_arg("ALL"), Ok(TailArg::All));
        assert!(parse_tail_arg("-1").is_err());
        assert!(parse_tail_arg("many").is_err());

        assert_eq!(
            parse_turns_range("5"),
            Ok(TurnsRangeArg {
                first: 5,
                last: Some(5)
            })
        );
        assert_eq!(
            parse_turns_range("0..10"),
            Ok(TurnsRangeArg {
                first: 0,
                last: Some(10)
            })
        );
        assert_eq!(
            parse_turns_range("5.."),
            Ok(TurnsRangeArg {
                first: 5,
                last: None
            })
        );
        assert_eq!(
            parse_turns_range("..10"),
            Ok(TurnsRangeArg {
                first: 0,
                last: Some(10)
            })
        );
        assert!(parse_turns_range("10..5").is_err());
        assert!(parse_turns_range("..").is_err());
        let dash = parse_turns_range("0-10").unwrap_err();
        assert!(dash.contains("--turns 0..10"), "{dash}");
    }

    #[test]
    fn commits_from_bounds_size_and_refuses_non_regular_files() {
        let within = read_bounded_utf8(&b"abc123\n"[..], "test", 16).unwrap();
        assert_eq!(within, "abc123\n");

        let err = read_bounded_utf8(&b"0123456789abcdefX"[..], "test", 16).unwrap_err();
        assert!(err.to_string().contains("exceeds"), "{err:#}");

        let dir = tempfile::tempdir().unwrap();
        assert!(open_regular_commits_file(dir.path()).is_err());

        let fifo_path = dir.path().join("commits.fifo");
        let fifo_cstr = std::ffi::CString::new(fifo_path.as_os_str().as_encoded_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(fifo_cstr.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());
        let fifo_err = open_regular_commits_file(&fifo_path).unwrap_err();
        assert_eq!(fifo_err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn read_args_backends_isolates_supplied_input() {
        let dir = tempfile::tempdir().unwrap();
        let export = dir.path().join("conversations.json");
        std::fs::write(&export, "[]").unwrap();
        let input = InputArgs {
            input: vec![export],
            ..InputArgs::default()
        };
        let backends = ReadArgs::default().backends(&input).unwrap();
        assert_eq!(backends.len(), 1);
        assert_eq!(backends[0].harness(), "input");
    }
}
