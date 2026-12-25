use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::content::ContentInventory;
use crate::content::{ContentCoverage, ContentPart};
use crate::event::ToolEvent;
use crate::measurement::{MeasurementCompleteness, MeasurementReason};
use crate::usage::UsageDetail;

pub const SESSION_SCHEMA: &str = "tapes-session/25";
/// How the recording identifies the session's launch mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Launch {
    Interactive,
    Headless,
}

impl Launch {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Headless => "headless",
        }
    }
}

/// Maximum length of a title derived from the first user turn.
pub const DERIVED_TITLE_MAX_CHARS: usize = 96;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "SessionWire", into = "SessionWire")]
pub struct Session {
    pub id: String,
    /// Opaque occurrence within a supplied source. It disambiguates repeated
    /// native ids without changing the native conversation identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<String>,
    pub source: SourceDescriptor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<SessionMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<Model>,
    /// Whether the recording observed more than one model/effort selection
    /// and whether request attribution was incomplete. This is a compact
    /// classification of the read, not a replacement for request-level
    /// usage attribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_observation: Option<ModelObservationStatus>,
    /// Consecutive selections in recording order. Repeated selections after a
    /// switch have separate spans; endpoints describe observed records only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_selections: Vec<ModelSelectionSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<Launch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// A bounded human-facing hint derived from the first user turn when the
    /// harness did not record a title. It never replaces `title`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derived_title: Option<String>,
    /// Whether `derived_title` was shortened to the display bound. Present
    /// alongside a derived title so JSON consumers can distinguish a complete
    /// hint from one whose trailing text was omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derived_title_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<LiveState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Tokens>,
    /// The basis and coverage of the session-level cost and token counters.
    /// Present exactly when at least one of those counters is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accounting: Option<Accounting>,
    /// True when the recorded start could not be read: the recording is past
    /// the reader's file bound and its opening carried no timestamp. Then
    /// `started_at` is the earliest record the reader reached, and the true
    /// start is at or before it. Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub start_uncertain: bool,
    /// Harness-shaped usage detail reaches consumers through the usage view.
    /// Its pricing coverage also travels in the session wire object so
    /// reports preserve written-zero evidence across replicas.
    #[serde(skip)]
    pub usage_detail: Option<UsageDetail>,
    /// The session's counters priced by a caller's price table, beside the
    /// cost its harness wrote and never in its place. Present only on an
    /// answer that was priced.
    pub list_price_estimate: Option<crate::pricing::ListPriceEstimate>,
    /// The T3 Code thread this recording runs under, on an installed listing
    /// whose T3 store maps the session to one.
    pub t3: Option<T3Thread>,
}

/// The T3 Code thread a native session runs under. `link` is the app form of
/// its address, which every session argument accepts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct T3Thread {
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<String>,
    pub title: String,
    pub link: String,
}

impl T3Thread {
    pub fn new(thread_id: String, environment_id: Option<String>, title: String) -> Self {
        let link = match &environment_id {
            Some(environment) => format!("t3-thread://v2/{environment}/{thread_id}"),
            None => format!("t3-thread://v1/{thread_id}"),
        };
        Self {
            thread_id,
            environment_id,
            title,
            link,
        }
    }
}

/// The session wire carries pricing evidence independently of harness-shaped
/// usage detail, so forwarding a report preserves an unpriced written zero.
#[derive(Serialize, Deserialize)]
struct SessionWire {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    occurrence: Option<String>,
    source: SourceDescriptor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metadata: Option<SessionMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<Model>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_observation: Option<ModelObservationStatus>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    model_selections: Vec<ModelSelectionSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    launch: Option<Launch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    derived_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    derived_title_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    directory: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_activity_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live: Option<LiveState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost: Option<Cost>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tokens: Option<Tokens>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accounting: Option<Accounting>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    start_uncertain: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cost_coverage: Option<CostCoverage>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    measurement_coverage: std::collections::BTreeMap<String, crate::usage::MeasurementCoverage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    measurement_incomplete: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "crate::measurement::MeasurementCompleteness::is_empty"
    )]
    measurement_completeness: crate::measurement::MeasurementCompleteness,
    #[serde(default, skip_serializing_if = "Option::is_none", skip_deserializing)]
    list_price_estimate: Option<crate::pricing::ListPriceEstimate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    t3: Option<T3Thread>,
}
impl From<SessionWire> for Session {
    fn from(wire: SessionWire) -> Self {
        let mut session = Self {
            id: wire.id,
            occurrence: wire.occurrence,
            source: wire.source,
            metadata: wire.metadata,
            model: wire.model,
            model_observation: wire.model_observation,
            model_selections: wire.model_selections,
            launch: wire.launch,
            title: wire.title,
            derived_title: wire.derived_title,
            derived_title_truncated: wire.derived_title_truncated,
            directory: wire.directory,
            started_at: wire.started_at,
            last_activity_at: wire.last_activity_at,
            live: wire.live,
            cost: wire.cost,
            tokens: wire.tokens,
            accounting: wire.accounting,
            start_uncertain: wire.start_uncertain,
            usage_detail: UsageDetail {
                cost_coverage: wire.cost_coverage,
                measurement_coverage: wire.measurement_coverage,
                measurement_incomplete: wire.measurement_incomplete,
                measurement_completeness: wire.measurement_completeness,
                ..UsageDetail::default()
            }
            .into_option(),
            list_price_estimate: wire.list_price_estimate,
            t3: wire.t3,
        };
        let coverage = session.cost_coverage();
        session.cost = session.estimated_cost();
        if let Some(coverage) = coverage {
            session
                .usage_detail
                .get_or_insert_with(UsageDetail::default)
                .cost_coverage = Some(coverage);
        }
        session
    }
}

impl From<Session> for SessionWire {
    fn from(session: Session) -> Self {
        let cost = session.estimated_cost();
        let cost_coverage = session.cost_coverage();
        let measurement_completeness = session.measurement_completeness();
        let detail = session.usage_detail.unwrap_or_default();
        Self {
            id: session.id,
            occurrence: session.occurrence,
            source: session.source,
            metadata: session.metadata,
            model: session.model,
            model_observation: session.model_observation,
            model_selections: session.model_selections,
            launch: session.launch,
            title: session.title,
            derived_title: session.derived_title,
            derived_title_truncated: session.derived_title_truncated,
            directory: session.directory,
            started_at: session.started_at,
            last_activity_at: session.last_activity_at,
            live: session.live,
            cost,
            tokens: session.tokens,
            accounting: session.accounting,
            start_uncertain: session.start_uncertain,
            cost_coverage,
            measurement_coverage: detail.measurement_coverage,
            measurement_incomplete: detail.measurement_incomplete,
            measurement_completeness,
            list_price_estimate: session.list_price_estimate,
            t3: session.t3,
        }
    }
}

/// Provider metadata attached to a supplied conversation without treating a
/// mode, collection, or status label as a model or outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Whether a session came from installed discovery, an explicitly selected
/// native store, or a supplied export.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceKind {
    InstalledRecording,
    ExplicitNativeStore,
    SuppliedExport,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScopeAuthority {
    Declared,
    Recorded,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceScope {
    pub value: String,
    pub authority: ScopeAuthority,
}

/// The opaque source/container coordinate is separate from `Session.id`, which
/// remains the native conversation or session identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceLocation {
    pub locator: String,
    /// The selected native file path stays lossless while a session is read.
    /// The textual locator remains the serialized, human-readable coordinate.
    #[serde(skip)]
    pub(crate) native_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member: Option<String>,
    /// The selected native configuration root, or the supplied directory or
    /// archive containing this record. Single-file supplied inputs omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceDescriptor {
    pub kind: SourceKind,
    pub origin: String,
    /// The upstream service that hosted the conversation (such as `chatgpt` or
    /// `perplexity`), kept separate from the acquisition `route`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// The acquisition route through which the conversation was captured
    /// (`openai-export`, `chatgpt-exporter`, `perplexity`, `cos`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<SourceScope>,
    pub representation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub producer: Option<String>,
    /// Whether the producer label came from the caller's declared input
    /// format. Auto-detection leaves this absent when the representation is
    /// shared by more than one producer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub producer_authority: Option<ScopeAuthority>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<SourceLocation>,
    /// The replica that holds the recording, named by the destination a
    /// caller reached it through, when the read was answered by another
    /// machine. Absent for a recording this machine read itself; a replica is
    /// never inferred from a path, a store, or equal contents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica: Option<String>,
}

impl SourceDescriptor {
    pub fn installed(harness: &str, locator: impl Into<String>) -> Self {
        Self {
            kind: SourceKind::InstalledRecording,
            origin: harness.to_owned(),
            service: None,
            route: None,
            recorded_harness: Some(harness.to_owned()),
            scope: None,
            representation: format!("{harness}-recording"),
            producer: Some(harness.to_owned()),
            producer_authority: None,
            location: Some(SourceLocation {
                locator: locator.into(),
                native_path: None,
                member: None,
                container: None,
            }),
            replica: None,
        }
    }

    pub fn supplied(
        origin: &str,
        representation: &str,
        producer: Option<&str>,
        locator: impl Into<String>,
        scope: Option<SourceScope>,
    ) -> Self {
        Self {
            kind: SourceKind::SuppliedExport,
            origin: origin.to_owned(),
            service: None,
            route: None,
            recorded_harness: None,
            scope,
            representation: representation.to_owned(),
            producer: producer.map(str::to_owned),
            producer_authority: None,
            location: Some(SourceLocation {
                locator: locator.into(),
                native_path: None,
                member: None,
                container: None,
            }),
            replica: None,
        }
    }
}

impl Session {
    /// The written dollar figure qualified by its paired token measurement.
    pub fn estimated_cost(&self) -> Option<Cost> {
        if self
            .usage_detail
            .as_ref()
            .and_then(|detail| detail.measurement_coverage.get("cost"))
            .is_some_and(|coverage| coverage.measured > 0)
        {
            return self.cost.clone();
        }
        self.cost
            .as_ref()
            .and_then(|cost| Cost::from_written(cost.usd, self.tokens.as_ref()))
    }

    /// Pricing completeness and observed written zeros. A cumulative report
    /// establishes an observation count, not a request count.
    pub fn cost_coverage(&self) -> Option<CostCoverage> {
        let held = self
            .usage_detail
            .as_ref()
            .and_then(|detail| detail.cost_coverage.clone());
        if self
            .usage_detail
            .as_ref()
            .is_some_and(|detail| detail.measurement_coverage.contains_key("cost"))
        {
            return held;
        }
        if CostCoverage::written(
            self.cost.as_ref().map(|cost| cost.usd),
            self.tokens.as_ref(),
        )
        .is_some()
        {
            let mut coverage = held.unwrap_or_default();
            coverage.complete = false;
            coverage.zero_written_observations = coverage
                .zero_written_observations
                .max(1)
                .max(coverage.zero_written_requests);
            return Some(coverage);
        }
        if self.estimated_cost().is_none() && self.tokens.as_ref().is_some_and(Tokens::has_usage) {
            let mut coverage = held.unwrap_or_default();
            coverage.complete = false;
            return Some(coverage);
        }
        held
    }

    /// The harness authority used by existing routing and human labels. A
    /// supplied export has no recorded harness, so its origin is the label.
    pub fn harness(&self) -> &str {
        self.source
            .recorded_harness
            .as_deref()
            .unwrap_or(&self.source.origin)
    }

    pub fn locator(&self) -> Option<&str> {
        self.source
            .location
            .as_ref()
            .map(|location| location.locator.as_str())
    }
}

/// The present-tense state supplied by the optional agent-status authority.
/// Recording backends do not populate it, because a transcript cannot answer
/// whether its session is running now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LiveState {
    Working,
    Idle,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

/// Bounded status facts about model observations in one recording read.
/// `mixed` and `attribution_uncertain` are independent: a recording may show
/// several model selections and still have a readable, complete attribution,
/// or it may have one selection whose request records begin behind a bound.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelObservationStatus {
    pub mixed: bool,
    /// Whether the selection read reached the recording head. A separate
    /// opening probe for session metadata does not make a tail read complete.
    pub head_read: bool,
    pub attribution_uncertain: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distinct_observed: Option<usize>,
}

/// One native record carrying an observed model selection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelectionRecord {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
}

/// Endpoints of a consecutive model/effort selection in a read. An endpoint
/// is evidence at that record, not proof of the selection between records.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelectionSpan {
    pub model: Model,
    pub first: ModelSelectionRecord,
    pub last: ModelSelectionRecord,
}

/// Where a recording shows its session working at one moment. A field the
/// harness did not record in the observed record is absent, and every
/// observation is a change from the one before it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocationObservation {
    /// The stamp of the record that showed this location.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<DateTime<Utc>>,
    pub cwd: String,
    /// The branch name. A detached head, or a directory outside any
    /// repository, has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_commit: Option<String>,
    /// The repository's remote as the harness wrote it, without any
    /// credentials a URL carried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_url: Option<String>,
}

/// Which part of a recording a location stream covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LocationCoverage {
    /// Every record of the recording was read.
    Whole,
    /// A bounded read of the recording's tail: only the records its window
    /// holds were read, so the first observation is where the window opens,
    /// not where the session began.
    FromWindowStart,
}

/// The distinct places a recording shows its session working, in recording
/// order. At most [`MAX_LOCATION_OBSERVATIONS`] are kept, the newest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLocations {
    pub coverage: LocationCoverage,
    pub observations: Vec<LocationObservation>,
    /// How many of the oldest observations the cap dropped.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted: usize,
}

/// The most location observations a read keeps.
pub const MAX_LOCATION_OBSERVATIONS: usize = 1024;

impl Session {
    /// The newest observed selection and its last native record coordinate.
    /// Claude and Pi endpoints are assistant records; Codex endpoints are
    /// turn-context records. Absence means this read observed no selection.
    pub fn newest_model_selection(&self) -> Option<&ModelSelectionSpan> {
        self.model_selections.last()
    }
}

impl Model {
    /// The identity shown in list output and used by model filters.
    pub fn identity(&self) -> String {
        self.variant.as_ref().map_or_else(
            || self.id.clone(),
            |variant| format!("{} ({variant})", self.id),
        )
    }
}

/// A dollar figure a harness wrote into its recording. It is the harness's
/// own calculation, never a provider charge, so every serialized cost names
/// its kind; no recording read states the price table behind it, so the
/// pricing basis is named missing rather than assumed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(into = "CostRecord")]
pub struct Cost {
    pub usd: f64,
}

impl Cost {
    /// A written zero beside measured consumption establishes no price.
    pub fn from_written(usd: f64, tokens: Option<&Tokens>) -> Option<Self> {
        (!(usd == 0.0 && tokens.is_some_and(Tokens::has_usage))).then_some(Self { usd })
    }
}

/// Coverage of the harness's written dollar figures. A zero beside nonzero
/// tokens is unpriced. Request counts require request evidence; cumulative
/// figures contribute only to the observation count.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CostCoverage {
    pub complete: bool,
    pub zero_written_requests: usize,
    pub zero_written_observations: usize,
}

impl CostCoverage {
    pub fn written(usd: Option<f64>, tokens: Option<&Tokens>) -> Option<Self> {
        (usd == Some(0.0) && tokens.is_some_and(Tokens::has_usage)).then_some(Self {
            zero_written_observations: 1,
            ..Self::default()
        })
    }
}

#[derive(Serialize)]
struct CostRecord {
    usd: f64,
    kind: &'static str,
    missing: [&'static str; 1],
}

impl From<Cost> for CostRecord {
    fn from(cost: Cost) -> Self {
        Self {
            usd: cost.usd,
            kind: "harness-calculated-estimate",
            missing: ["pricing_basis"],
        }
    }
}

/// The token counters as the harness wrote them. Their partition is the
/// harness's own: what `input` and `output` include differs between
/// harnesses, so these fields add only within one `TokenConvention`.
/// `DisjointTokens` is the form that adds across harnesses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
}

impl Tokens {
    pub fn has_usage(&self) -> bool {
        [
            self.input,
            self.output,
            self.reasoning,
            self.cache_read,
            self.cache_write,
        ]
        .into_iter()
        .flatten()
        .any(|count| count > 0)
    }

    /// Whether these counters record at least as much as `other` on every
    /// counter `other` records. A harness that writes a streamed response's
    /// usage more than once can write a partial count first; the witness
    /// that dominates the others is the request's usage, and two witnesses
    /// that each record more on some counter are alternative observations.
    pub fn dominates(&self, other: &Self) -> bool {
        [
            (self.input, other.input),
            (self.output, other.output),
            (self.reasoning, other.reasoning),
            (self.cache_read, other.cache_read),
            (self.cache_write, other.cache_write),
        ]
        .into_iter()
        .all(|pair| match pair {
            (_, None) => true,
            (Some(mine), Some(theirs)) => mine >= theirs,
            (None, Some(_)) => false,
        })
    }
}

/// How a harness's native counters divide a request's tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TokenConvention {
    pub input: InputConvention,
    pub output: OutputConvention,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InputConvention {
    /// `input` is uncached input alone; cache reads and writes are counted
    /// only in `cache_read` and `cache_write`.
    ExcludesCache,
    /// `input` also counts the cache reads in `cache_read`. Whether it counts
    /// cache writes is unestablished.
    IncludesCacheRead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputConvention {
    /// `output` includes the tokens counted in `reasoning`.
    IncludesReasoning,
    /// `output` excludes reasoning, which is counted only in `reasoning`.
    ExcludesReasoning,
}

impl TokenConvention {
    /// The convention a harness's recorded counters follow. Antigravity,
    /// Claude, pi, and OpenCode count uncached input apart from cache reads
    /// and writes, while Codex counts cache reads inside `input`; OpenCode
    /// counts reasoning beside `output`, and the others inside it. A harness
    /// whose convention is not established has none.
    pub fn of(harness: &str) -> Option<Self> {
        let (input, output) = match harness {
            "antigravity" | "claude" | "pi" => (
                InputConvention::ExcludesCache,
                OutputConvention::IncludesReasoning,
            ),
            "codex" => (
                InputConvention::IncludesCacheRead,
                OutputConvention::IncludesReasoning,
            ),
            "opencode" => (
                InputConvention::ExcludesCache,
                OutputConvention::ExcludesReasoning,
            ),
            _ => return None,
        };
        Some(Self { input, output })
    }
}

/// Cache writes by how long the provider keeps the entry. Writes the source
/// recorded without a TTL are `ttl_unrecorded`; they are never assigned one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CacheWrites {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ephemeral_5m: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ephemeral_1h: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_unrecorded: Option<u64>,
}

impl CacheWrites {
    pub fn total(&self) -> u64 {
        [self.ephemeral_5m, self.ephemeral_1h, self.ttl_unrecorded]
            .into_iter()
            .flatten()
            .fold(0, u64::saturating_add)
    }

    pub fn add(&mut self, other: &Self) {
        for (total, value) in [
            (&mut self.ephemeral_5m, other.ephemeral_5m),
            (&mut self.ephemeral_1h, other.ephemeral_1h),
            (&mut self.ttl_unrecorded, other.ttl_unrecorded),
        ] {
            if let Some(value) = value {
                *total = Some(total.unwrap_or(0).saturating_add(value));
            }
        }
    }
}

/// Token counts in categories no token belongs to twice, so they add across
/// harnesses: uncached input, cache read, cache write by TTL, and output.
/// Reasoning is a share of output, not a further category. `total` is the
/// four categories' sum, present only when each is completely measured.
/// `measurement_completeness` gives each incompletely measured category its
/// reasons; `missing` names those categories and unestablished cache-write
/// TTLs. A present category named in `missing` is a known subtotal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DisjointTokens {
    pub convention: TokenConvention,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uncached_input: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<CacheWrites>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(skip_serializing_if = "MeasurementCompleteness::is_empty")]
    pub measurement_completeness: MeasurementCompleteness,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<&'static str>,
}

/// The categories a disjoint total sums.
pub const SUMMED_CATEGORIES: [&str; 4] = ["uncached_input", "cache_read", "cache_write", "output"];

impl DisjointTokens {
    /// Qualify each category by the native counters it is derived from, as
    /// `native` qualifies them. A difference between incompletely measured
    /// counters establishes no category.
    pub fn with_completeness(mut self, native: &MeasurementCompleteness) -> Self {
        self.measurement_completeness
            .merge(&native.disjoint(&self.convention));
        if self.convention.input == InputConvention::IncludesCacheRead
            && !self
                .measurement_completeness
                .is_complete(&["uncached_input"])
        {
            self.uncached_input = None;
        }
        self.settle()
    }

    /// Map native counters onto the disjoint categories. `cache_writes` is the
    /// TTL split of the same writes `tokens.cache_write` counts, where the
    /// source recorded one; a split that does not sum to that count is not
    /// that split and is set aside. A counter that would go negative under
    /// the convention contradicts it and leaves its category undetermined.
    pub fn from_native(
        tokens: &Tokens,
        convention: TokenConvention,
        cache_writes: Option<&CacheWrites>,
    ) -> Self {
        let cache_write = tokens.cache_write.map(|total| {
            cache_writes
                .filter(|split| split.total() == total)
                .copied()
                .unwrap_or(CacheWrites {
                    ttl_unrecorded: Some(total),
                    ..CacheWrites::default()
                })
        });
        let uncached_input = match convention.input {
            InputConvention::ExcludesCache => tokens.input,
            InputConvention::IncludesCacheRead => match tokens.cache_write {
                Some(0) => tokens
                    .input
                    .zip(tokens.cache_read)
                    .and_then(|(input, read)| input.checked_sub(read)),
                _ => None,
            },
        };
        let output = match convention.output {
            OutputConvention::IncludesReasoning => tokens.output,
            OutputConvention::ExcludesReasoning => tokens
                .output
                .zip(tokens.reasoning)
                .map(|(output, reasoning)| output.saturating_add(reasoning)),
        };
        let reasoning = tokens
            .reasoning
            .filter(|reasoning| output.is_some_and(|output| *reasoning <= output));
        let mut absent = MeasurementCompleteness::default();
        absent.include_absent(Some(tokens), None);
        let mut completeness = absent.disjoint(&convention);
        for (category, present) in [
            ("uncached_input", uncached_input.is_some()),
            ("output", output.is_some()),
            ("reasoning", reasoning.is_some()),
        ] {
            if !present && completeness.is_complete(&[category]) {
                completeness.qualify(category, MeasurementReason::Undetermined);
            }
        }
        Self {
            convention,
            uncached_input,
            cache_read: tokens.cache_read,
            cache_write,
            output,
            reasoning,
            total: None,
            measurement_completeness: completeness,
            missing: Vec::new(),
        }
        .settle()
    }

    /// The categories of `parts` summed over distinct consumption. Each
    /// category carries the reasons of every part's category, so a part that
    /// did not measure one leaves the sum a known subtotal, and the total is
    /// present only when every summed category is complete. Parts under
    /// different conventions have no common mapping and sum to nothing.
    pub fn sum<'a>(parts: impl IntoIterator<Item = &'a Self>) -> Option<Self> {
        let mut parts = parts.into_iter();
        let first = parts.next()?;
        let mut sum = Self {
            total: None,
            missing: Vec::new(),
            ..first.clone()
        };
        for part in parts {
            if part.convention != sum.convention {
                return None;
            }
            for (total, value) in [
                (&mut sum.uncached_input, part.uncached_input),
                (&mut sum.cache_read, part.cache_read),
                (&mut sum.output, part.output),
                (&mut sum.reasoning, part.reasoning),
            ] {
                if let Some(value) = value {
                    *total = Some(total.unwrap_or(0).saturating_add(value));
                }
            }
            if let Some(writes) = &part.cache_write {
                sum.cache_write
                    .get_or_insert_with(CacheWrites::default)
                    .add(writes);
            }
            sum.measurement_completeness
                .merge(&part.measurement_completeness);
        }
        Some(sum.settle())
    }

    /// Name every qualified category and unestablished TTL in `missing`, and
    /// sum the total only over completely measured categories.
    fn settle(mut self) -> Self {
        let ttl_unrecorded = self
            .cache_write
            .is_some_and(|writes| writes.ttl_unrecorded.unwrap_or(0) > 0);
        self.missing = [
            "uncached_input",
            "cache_read",
            "cache_write",
            "cache_write_ttl",
            "output",
            "reasoning",
        ]
        .into_iter()
        .filter(|name| match *name {
            "cache_write_ttl" => ttl_unrecorded,
            category => !self.measurement_completeness.is_complete(&[category]),
        })
        .collect();
        self.total = self
            .measurement_completeness
            .is_complete(&SUMMED_CATEGORIES)
            .then(|| {
                [
                    self.uncached_input,
                    self.cache_read,
                    self.cache_write.map(|writes| writes.total()),
                    self.output,
                ]
                .into_iter()
                .try_fold(0u64, |sum, count| {
                    count.map(|count| sum.saturating_add(count))
                })
            })
            .flatten();
        self
    }
}

/// What the session-level counters are, and how much of the session they cover.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accounting {
    pub basis: AccountingBasis,
    pub coverage: AccountingCoverage,
    /// Which of the recording's records the counters were summed over, where
    /// a harness retains records its counters do not select. Absent, the
    /// selection is every record within the coverage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<AccountingSelection>,
}

/// The records a figure selects from a recording that keeps more than one
/// conversation path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccountingSelection {
    /// The conversation the harness would resume: the last entry's ancestry.
    /// Coverage is `session` when the read linked it from that entry to its
    /// root.
    ActiveBranch,
    /// Every branch the recording retains, rewound ones included, with each
    /// consumption event counted once.
    RetainedBranches,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccountingBasis {
    RecordedTotal,
    SummedRequests,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccountingCoverage {
    Session,
    ReadWindow,
    SinceReset,
}

/// A recorded operation on model context, independent of source retention.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContextEvent {
    Compaction(Compaction),
}

/// Recorded compaction measurements and anchors. UUID lists are represented
/// by omission counts; absent or malformed native fields remain absent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Compaction {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cumulative_dropped_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserved_messages_anchor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserved_segment_anchor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserved_segment_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserved_segment_tail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_preserved_uuids: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_all_preserved_uuids: Option<usize>,
}

/// The sender of input in the operator role, independent of its turn kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OperatorOrigin {
    Person,
    Program,
    Harness,
}

impl OperatorOrigin {
    pub fn label(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Program => "program",
            Self::Harness => "harness",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    /// Who supplied an operator turn, when the recording establishes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<OperatorOrigin>,
    /// Whether presentation omitted a suffix of the normalized text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_truncated: Option<bool>,
    /// Original Unicode scalar count when presentation caps the text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_chars: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_event: Option<ContextEvent>,
    /// Model and effort associated with the native assistant record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Model>,
    pub role: Role,
    /// What the record the turn came from is, beyond the role that carries
    /// it. Filled from the harness's own fields, never from the text.
    pub kind: TurnKind,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<DateTime<Utc>>,
    /// Position in the session's normalized turn sequence: zero-based and
    /// dense from the first turn the reader reaches. Assigned when a
    /// transcript is assembled, so a turn outside one carries zero.
    #[serde(default)]
    pub ordinal: usize,
    /// The harness's own id for the record this turn came from, when it
    /// records one. Several turns can share it: one record can carry a
    /// message, its reasoning, and its tool calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    /// The request/turn identity recorded by a harness, kept separate from
    /// the message or item identity that carries the content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_turn_id: Option<String>,
    /// Provider metadata recorded for this native entry. Conversation-level
    /// metadata belongs on `Session`; entry metadata stays beside the turns it
    /// describes and names the native fields that supplied it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<EntryMetadata>,
    /// A qualified source coordinate for the record and normalized part this
    /// turn represents. Presentation ordinals are intentionally separate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_ref: Option<RecordRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient: Option<String>,
    /// Ordered native content evidence. `text` is the normalized readable
    /// projection of text-bearing parts, never a second source of truth.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<ContentPart>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<ContentCoverage>,
    /// Harness-neutral tool data used by in-process projections. Session JSON
    /// exposes visible text and content parts; events serialize tool data.
    #[serde(skip)]
    pub tool: Option<ToolEvent>,
}

impl Turn {
    /// Resolve sender evidence against the session's recorded launch mode.
    pub(crate) fn establish_origin(&mut self, launch: Option<Launch>) {
        self.origin = if self.kind != TurnKind::Operator {
            None
        } else {
            match launch {
                Some(Launch::Headless) => Some(OperatorOrigin::Program),
                Some(Launch::Interactive) | None => self.origin,
            }
        };
    }

    /// Cap the readable text at a Unicode scalar boundary, retaining its original size.
    pub fn cap_text(&mut self, limit: usize) {
        let chars = self.text.chars().count();
        if chars > limit {
            self.text_chars.get_or_insert(chars);
            self.text_truncated = Some(true);
            let end = self
                .text
                .char_indices()
                .nth(limit)
                .map_or(self.text.len(), |(i, _)| i);
            self.text.truncate(end);
        }
    }
}

/// Metadata attached to one native provider entry rather than promoted to the
/// conversation. Empty strings remain present, while null and absent fields
/// remain absent. `source_fields` maps normalized names to native JSON
/// pointers so a consumer can distinguish recorded metadata from inference.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub source_fields: BTreeMap<String, String>,
}

/// Bounded evidence for a source conversation graph. `selected_path` names
/// the branch projected into `Transcript::turns`; the retained nodes and edges
/// keep other readable branches visible without treating them as turns in the
/// canonical transcript.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConversationGraph {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_node: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected_path: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<ConversationNode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edges: Vec<ConversationEdge>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted_nodes: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted_edges: usize,
}

/// One retained node from a source conversation graph. A node without a
/// message is still useful: it can be a root, a branch edge, or a native
/// message whose role/content representation was not recognized.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConversationNode {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<Turn>,
}

/// A parent-child relationship retained from the source graph.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationEdge {
    pub parent: String,
    pub child: String,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrailingRecord {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<DateTime<Utc>>,
}

/// A byte interval in the source descriptor used by one bounded read.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteSpan {
    pub start: u64,
    pub end: u64,
}

impl ByteSpan {
    pub fn len(self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(self) -> bool {
        self.start >= self.end
    }
}

/// The purpose of one physical source read. An alignment read is kept apart
/// from the bytes whose records were normalized.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReadRangeKind {
    Head,
    Tail,
    Alignment,
    Verification,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRange {
    pub kind: ReadRangeKind,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadGap {
    pub span: ByteSpan,
    pub reason: String,
}

/// Portable identity of an established source byte prefix.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcePrefixDigest {
    pub algorithm: DigestAlgorithm,
    pub value: String,
    pub span: ByteSpan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DigestAlgorithm {
    Sha256,
}

impl SourcePrefixDigest {
    pub(crate) fn sha256(bytes: [u8; 32], source_length: u64) -> Self {
        Self {
            algorithm: DigestAlgorithm::Sha256,
            value: bytes.iter().map(|byte| format!("{byte:02x}")).collect(),
            span: ByteSpan {
                start: 0,
                end: source_length,
            },
        }
    }
}

/// What one bounded source observation actually inspected. A source length is
/// not a claim that the source is append-only, and a file validator remains a
/// local observation rather than a portable content identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadEvidence {
    pub source_length: u64,
    pub configured_bound: u64,
    pub coordinate_domain: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<String>,
    /// SHA-256 of the exact observed prefix, including malformed records.
    /// Absent unless a streaming file read established the pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_prefix_digest: Option<SourcePrefixDigest>,
    /// Internal pin bytes used to verify same-process replay.
    #[serde(skip)]
    pub(crate) source_prefix_sha256: Option<[u8; 32]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub producer: Option<String>,
    pub projection: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projection_options: Vec<String>,
    pub observed_at: DateTime<Utc>,
    pub ranges: Vec<ReadRange>,
    /// Decoded source records in read order, with the same absolute spans used
    /// by normalized values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub records: Vec<ByteSpan>,
    /// Decoded source records consulted only as projection context. These
    /// spans are separate from records normalized into the returned value.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_records: Vec<ByteSpan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<ReadGap>,
    /// Decoded records the read represented as no turn, where the reader
    /// counts them. Absent where it does not; present and empty when every
    /// record it decoded became a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmapped: Option<UnmappedRecords>,
    /// The SHA-256 of each span in `records`, in the same order, as
    /// lowercase hex, where the reader digests them: a supplied input's
    /// decoded records.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub record_sha256: Vec<String>,
    /// The build of the reader that produced this read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reader: Option<crate::reader::ReaderIdentity>,
}

/// Decoded records that produced no turn, counted by native record type.
/// `declined` holds the types a reader leaves out on purpose: a mirror of a
/// record it already represents, or metadata it reads into the session.
/// `unrecognized` holds the types it has no reading for, whose content no
/// view carries.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnmappedRecords {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub declined: BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unrecognized: BTreeMap<String, usize>,
}

/// A source identity that is meaningful only within its qualified domain.
/// File spans are portable across page sizes on an unchanged path, while the
/// path and opaque revision prevent relocation or rewrite from becoming an
/// equality claim.
#[derive(Clone, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordRef {
    pub domain: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<ByteSpan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pointer: Option<String>,
    /// Zero-based position of the normalized turn within its source record.
    pub part_index: usize,
    /// Zero-based position of this content part within that normalized turn.
    /// It is present only on references attached to a content part.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_part_index: Option<usize>,
}

/// A bounded text observation whose shortening is explicit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundedText {
    pub text: String,
    pub chars: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// A terminal record observed in the reached source window. The reader only
/// fills outcome, code, message, and duration when the native record supplied
/// them; Codex nested error fields remain native evidence with a bounded
/// message; an unknown subtype never becomes an invented success or failure.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TerminalObservation {
    pub record_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<BoundedText>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EmptyTextTailReason {
    NoOperatorAssistantTextInRead,
    ZeroRequestedTail,
    EmptyCompleteProjection,
}

/// The result of the text-only tail projection, kept distinct from source and
/// turn truncation so an empty result has an honest reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextTailEvidence {
    pub requested: usize,
    pub returned: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub empty_reason: Option<EmptyTextTailReason>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptEvidence {
    pub read: Option<ReadEvidence>,
    pub terminal: Option<TerminalObservation>,
    pub text_tail: Option<TextTailEvidence>,
}

/// Why a transcript is not the whole session, one entry per cause. The causes
/// call for different recoveries: a window is reopened wider with `--tail`, a
/// turn-ordinal range is widened with `--turns` or dropped, and a source bound
/// was reached by the reader itself.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Truncation {
    /// The requested turn window dropped turns the read had produced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<TurnWindow>,
    /// An explicit `--turns FIRST..LAST` slice omitted turns outside the range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<TurnRange>,
    /// Bounds the source read reached. How much lies beyond each is unknown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source: Vec<SourceBound>,
}

impl Truncation {
    pub fn is_empty(&self) -> bool {
        self.window.is_none() && self.range.is_none() && self.source.is_empty()
    }

    /// A window that dropped turns, or nothing when every turn fit.
    pub fn window(returned: usize, total: usize, bound: usize) -> Option<TurnWindow> {
        (total > returned).then(|| TurnWindow {
            returned,
            omitted: total - returned,
            omitted_from: End::Head,
            bound,
            ordinals: (returned > 0).then(|| OrdinalRange {
                first: total - returned,
                last: total - 1,
            }),
            omitted_exact: true,
        })
    }

    /// A window over the newest `kept` of `total` turns, naming the ordinals
    /// those turns carry. A projection keeps turns whose ordinals are sparse,
    /// so their positions among the kept turns are not their ordinals.
    pub fn window_of(kept: &[Turn], total: usize, bound: usize) -> Option<TurnWindow> {
        Self::window(kept.len(), total, bound).map(|window| TurnWindow {
            ordinals: ordinal_range(kept),
            ..window
        })
    }
}

/// The first and last ordinal of `turns`, or nothing for no turns.
fn ordinal_range(turns: &[Turn]) -> Option<OrdinalRange> {
    turns
        .first()
        .zip(turns.last())
        .map(|(first, last)| OrdinalRange {
            first: first.ordinal,
            last: last.ordinal,
        })
}

/// A turn window keeps the newest turns, so what it omits is always the head.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnWindow {
    pub returned: usize,
    pub omitted: usize,
    pub omitted_from: End,
    /// The window size that was in force.
    pub bound: usize,
    /// The ordinals the window holds, so a reference outside it is known to
    /// be outside rather than absent. An empty window holds none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinals: Option<OrdinalRange>,
    /// Whether `omitted` is the whole count. A reader that stops fetching once
    /// the window is full knows only what it fetched: the count is a floor, a
    /// wider request fetches older turns, and ordinals count from the oldest
    /// turn this read reached rather than from the session's start.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub omitted_exact: bool,
}

impl TurnWindow {
    /// A window that dropped nothing the reader saw, for a read that stopped
    /// at the window's edge without looking further.
    pub fn whole(returned: usize, bound: usize) -> Self {
        Self {
            returned,
            omitted: 0,
            omitted_from: End::Head,
            bound,
            ordinals: (returned > 0).then(|| OrdinalRange {
                first: 0,
                last: returned - 1,
            }),
            omitted_exact: true,
        }
    }
}

fn yes() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrdinalRange {
    pub first: usize,
    pub last: usize,
}

/// An explicit inclusive turn-ordinal slice (`--turns FIRST..LAST`) that left
/// turns before `first` or after `last` outside the returned transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRange {
    pub first: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<usize>,
    pub omitted_before: usize,
    pub omitted_after: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum End {
    Head,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum SourceBound {
    /// Only the final `bytes` of the recording file were read.
    FileTail { bytes: u64 },
    /// The read stopped after the newest `records` of the named record kind;
    /// anything older in the store was not fetched.
    RecordPage { records: usize, of: String },
    /// `turns` turns carry text the store read cut at `chars` characters.
    TurnText { turns: usize, chars: usize },
    /// A supplied-input scan reached a structural, member, or aggregate
    /// coverage gap. Selected-member byte spans remain in `ReadEvidence.gaps`;
    /// collection diagnostics identify gaps in other members separately.
    InputCoverage { gaps: usize },
}

/// Format a byte count for human output without false precision.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["bytes", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} bytes")
    } else if value.fract() == 0.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    Tool,
    Reasoning,
    System,
    Developer,
}

impl Role {
    /// The kind a role settles by itself. A harness records its own commands,
    /// its attached context, and the messages it injects in the same user
    /// envelope an operator's prompt arrives in, so a user turn's kind comes
    /// from the fields the harness wrote beside the text.
    pub fn kind(&self) -> Option<TurnKind> {
        match self {
            Role::User => None,
            Role::Assistant => Some(TurnKind::Assistant),
            Role::Tool => Some(TurnKind::Tool),
            Role::Reasoning => Some(TurnKind::Reasoning),
            Role::System | Role::Developer => Some(TurnKind::Ambient),
        }
    }
}

/// Who a turn's content came from, which the role alone cannot say: a user
/// turn holds an operator's request, a harness command, context the harness
/// attached, or a message the harness injected. Every value rests on what the
/// harness itself wrote, a field beside the text or an element it wraps its own
/// text in; `Unknown` is the answer where it wrote neither.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnKind {
    /// Content addressed to the agent by the person or caller driving the
    /// harness. A record carrying ambient context beside a request is one.
    Operator,
    /// The agent's own visible text.
    Assistant,
    /// The agent's reasoning.
    Reasoning,
    /// A tool call or its result.
    Tool,
    /// A harness command or control message recorded in a user envelope.
    Control,
    /// Context the harness attached on its own, carrying no request.
    Ambient,
    /// A message the harness injected into the user envelope on the system's
    /// behalf.
    Notice,
    /// A user-envelope turn the harness gives no evidence for.
    Unknown,
}

impl Session {
    /// Preserve recorded title absence while adding a bounded display hint.
    /// As [`Session::with_derived_title`], taking turns only until the first
    /// user turn that yields a title, and none when the session has a title.
    pub fn with_derived_title_from(mut self, turns: impl IntoIterator<Item = Turn>) -> Self {
        if self.title.is_none() {
            if let Some((title, truncated)) = turns
                .into_iter()
                .filter(|turn| turn.role == Role::User)
                .find_map(|turn| derive_title_info(&turn.text))
            {
                self.derived_title = Some(title);
                self.derived_title_truncated = Some(truncated);
            }
        }
        self
    }

    pub fn with_derived_title(mut self, turns: &[Turn]) -> Self {
        if self.title.is_none() {
            if let Some((title, truncated)) = turns
                .iter()
                .filter(|turn| turn.role == Role::User)
                .find_map(|turn| derive_title_info(&turn.text))
            {
                self.derived_title = Some(title);
                self.derived_title_truncated = Some(truncated);
            }
        }
        self
    }
}

/// Turn the first user message into a compact, human-readable listing hint.
/// Harness envelopes that are known to surround the user message, and a
/// `tapes-parent` marker line naming a parent, are removed before whitespace
/// is collapsed; unknown content remains untouched.
pub fn derive_title(text: &str) -> Option<String> {
    derive_title_info(text).map(|(title, _)| title)
}

fn derive_title_info(text: &str) -> Option<(String, bool)> {
    let cleaned = without_known_envelopes(crate::launch_parent::without_marker(text));

    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut chars = collapsed.chars();
    let bounded = chars
        .by_ref()
        .take(DERIVED_TITLE_MAX_CHARS)
        .collect::<String>();
    if chars.next().is_some() {
        let mut truncated = bounded
            .chars()
            .take(DERIVED_TITLE_MAX_CHARS.saturating_sub(1))
            .collect::<String>();
        truncated.push('\u{2026}');
        Some((truncated, true))
    } else {
        Some((bounded, false))
    }
}

/// Blocks a harness wraps in a tag of its own around the operator's message.
const ENVELOPE_TAGS: [&str; 10] = [
    "environment_context",
    "collaboration_mode",
    "permissions_instructions",
    "apps_instructions",
    "plugins_instructions",
    "skills_instructions",
    "skill",
    "INSTRUCTIONS",
    "recommended_plugins",
    "in-app-browser-context",
];

/// Messages a harness raises in the user role on its own behalf, each in an
/// element of its own: an interrupted turn, a finished subagent, and a prompt
/// to keep working toward the thread's goal.
const NOTICE_TAGS: [&str; 3] = [
    "turn_aborted",
    "subagent_notification",
    "codex_internal_context",
];

/// Blocks a harness opens with a heading rather than a tag.
const ENVELOPE_HEADINGS: [&str; 2] = ["# AGENTS.md instructions", "# Files mentioned by the user:"];

/// The text with every block the harness attached around it removed. What
/// remains is what somebody wrote, or nothing when the text was all envelope.
pub fn without_known_envelopes(text: &str) -> String {
    let mut cleaned = text.to_owned();
    strip_known_envelopes(&mut cleaned);
    cleaned
}

/// Whether the text holds attached blocks and nothing else.
pub fn is_known_envelope(text: &str) -> bool {
    without_known_envelopes(text).trim().is_empty()
}

/// Whether the text holds a message the harness raised on its own, with
/// nothing beside it but blocks the harness attached.
pub fn is_known_notice(text: &str) -> bool {
    let mut cleaned = text.to_owned();
    let mut raised = false;
    for tag in NOTICE_TAGS {
        raised |= strip_envelope(&mut cleaned, tag);
    }
    raised && is_known_envelope(&cleaned)
}

fn strip_known_envelopes(text: &mut String) {
    loop {
        let mut changed = false;
        for heading in ENVELOPE_HEADINGS {
            changed |= strip_leading_heading(text, heading);
        }
        for tag in ENVELOPE_TAGS {
            changed |= strip_envelope(text, tag);
        }
        if !changed {
            break;
        }
    }
}

fn strip_leading_heading(text: &mut String, heading: &str) -> bool {
    let leading = text.len() - text.trim_start().len();
    let remainder = &text[leading..];
    let Some(after_prefix) = remainder.strip_prefix(heading) else {
        return false;
    };
    let prefix_len = remainder.len() - after_prefix.len();
    let Some(newline) = after_prefix.find('\n') else {
        text.truncate(leading);
        return true;
    };
    let end = leading + prefix_len + newline + 1;
    text.replace_range(leading..end, " ");
    true
}

fn strip_envelope(text: &mut String, tag: &str) -> bool {
    let opening = format!("<{tag}");
    let closing = format!("</{tag}>");
    let mut search_from = 0;
    let mut changed = false;
    while let Some(relative_start) = text[search_from..].find(&opening) {
        let start = search_from + relative_start;
        let after_tag = &text[start + opening.len()..];
        // An opening tag ends at its own `>`, whatever attributes ride on it;
        // a longer tag that merely begins the same way is another element.
        let Some(attributes) = after_tag
            .find('>')
            .filter(|end| after_tag[..*end].chars().all(|c| c != '<'))
            .filter(|end| *end == 0 || after_tag.starts_with(char::is_whitespace))
        else {
            search_from = start + 1;
            continue;
        };
        let content_start = start + opening.len() + attributes + 1;
        let Some(relative_end) = text[content_start..].find(&closing) else {
            text.replace_range(start.., "");
            return true;
        };
        let end = content_start + relative_end + closing.len();
        text.replace_range(start..end, " ");
        changed = true;
        search_from = start + 1;
    }
    changed
}

/// Format a timestamp for human output without exposing fractional precision
/// or an offset spelling that varies by renderer.
pub fn human_timestamp(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Secs, true)
}

impl TurnKind {
    /// Every kind, in the order a projection lists them.
    pub const ALL: [TurnKind; 8] = [
        TurnKind::Operator,
        TurnKind::Assistant,
        TurnKind::Reasoning,
        TurnKind::Tool,
        TurnKind::Control,
        TurnKind::Ambient,
        TurnKind::Notice,
        TurnKind::Unknown,
    ];

    /// Whether a turn of this kind belongs to the exchange: what the operator
    /// asked and what the agent visibly said back.
    pub fn in_exchange(self) -> bool {
        TurnSelection::EXCHANGE.keeps(self)
    }

    /// The kind a label names, the inverse of [`label`](Self::label).
    pub fn from_label(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.label() == label)
    }

    fn bit(self) -> u8 {
        1 << self as u8
    }
}

// A selection holds one bit per kind, so a ninth kind needs a wider set.
const _: () = assert!(TurnKind::ALL.len() <= u8::BITS as usize);

impl TurnKind {
    /// The name a human render uses for the kind.
    pub fn label(self) -> &'static str {
        match self {
            TurnKind::Operator => "operator",
            TurnKind::Assistant => "assistant",
            TurnKind::Reasoning => "reasoning",
            TurnKind::Tool => "tool",
            TurnKind::Control => "control",
            TurnKind::Ambient => "ambient",
            TurnKind::Notice => "notice",
            TurnKind::Unknown => "unknown",
        }
    }
}

/// How a turn is named in human output. A user turn holding something other
/// than an operator's message names what the harness recorded it as, so a
/// reader judging an ending is not told a command was an unanswered prompt.
pub fn human_speaker(turn: &Turn) -> String {
    let name = speaker(&turn.role, turn.kind);
    turn.origin.map_or_else(
        || name.clone(),
        |origin| format!("{name} [origin: {}]", origin.label()),
    )
}

/// The same naming for a turn a projection carries by its role and kind
/// rather than whole.
pub fn speaker(role: &Role, kind: TurnKind) -> String {
    let name = match role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
        Role::Reasoning => "reasoning",
        Role::System => "system",
        Role::Developer => "developer",
    };
    if *role == Role::User && kind != TurnKind::Operator {
        return format!("{name}/{}", kind.label());
    }
    name.to_owned()
}

/// Render a title without making a derived hint look like harness metadata.
pub fn human_title(session: &Session) -> String {
    if let (None, Some(thread)) = (&session.title, &session.t3) {
        if !thread.title.is_empty() {
            return thread.title.clone();
        }
    }
    match (&session.title, &session.derived_title) {
        (Some(title), _) => title.clone(),
        (None, Some(title)) => format!("~{title}"),
        (None, None) => String::new(),
    }
}

/// `truncated` is the derived signal that anything was omitted; `truncation`
/// says what and why. A transcript built through `new` keeps the two in
/// agreement.
#[derive(Clone, Debug, PartialEq)]
pub struct Transcript {
    pub session: Session,
    pub turns: Vec<Turn>,
    pub truncated: bool,
    pub truncation: Truncation,
    pub read: Option<ReadEvidence>,
    pub terminal: Option<TerminalObservation>,
    pub text_tail: Option<TextTailEvidence>,
    /// Artifact-native evidence that is not necessarily a transcript turn,
    /// including reports whose outer conversation association was unresolved.
    pub artifacts: Vec<crate::content::ArtifactReference>,
    /// Source graph evidence when the input representation carries branches.
    pub graph: Option<ConversationGraph>,
    pub trailing_record: Option<TrailingRecord>,
    pub notes: Vec<String>,
    /// Present when the transcript keeps only some of the turns its read
    /// produced.
    pub projection: Option<Projection>,
    /// The kinds the harness's records can evidence, where the reader that
    /// produced the transcript is known.
    pub kinds: Option<KindDeclaration>,
    /// The places the read shows the session working, where the harness
    /// records any.
    pub locations: Option<SessionLocations>,
}

/// Which turn kinds a harness's records can evidence, and the kind its reader
/// gives a user turn whose record carries no evidence of its own. A kind
/// outside `recordable` counts zero because the harness cannot record it, not
/// because none occurred.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KindDeclaration {
    pub recordable: TurnSelection,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_default: Option<UserDefault>,
}

/// The kind a reader assigns a user turn its record gives no evidence for,
/// and the fact about the harness that makes the assignment sound.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserDefault {
    pub kind: TurnKind,
    pub basis: String,
}

impl Transcript {
    pub fn new(
        session: Session,
        turns: Vec<Turn>,
        truncation: Truncation,
        trailing_record: Option<TrailingRecord>,
        notes: Vec<String>,
    ) -> Self {
        Self::with_evidence(
            session,
            turns,
            truncation,
            TranscriptEvidence {
                read: None,
                terminal: None,
                text_tail: None,
            },
            trailing_record,
            notes,
        )
    }

    pub fn with_evidence(
        session: Session,
        turns: Vec<Turn>,
        truncation: Truncation,
        evidence: TranscriptEvidence,
        trailing_record: Option<TrailingRecord>,
        notes: Vec<String>,
    ) -> Self {
        Self {
            session,
            turns,
            truncated: !truncation.is_empty(),
            truncation,
            read: evidence.read,
            terminal: evidence.terminal,
            text_tail: evidence.text_tail,
            artifacts: Vec::new(),
            graph: None,
            trailing_record,
            notes,
            projection: None,
            kinds: None,
            locations: None,
        }
    }

    /// Keep only turns whose ordinal lies in the inclusive range
    /// `first..=last` (or `first..` when `last` is `None`). Omitted turns
    /// before and after the range are counted under `truncation.range`.
    pub fn slice_ordinals(&mut self, first: usize, last: Option<usize>) {
        let mut omitted_before = 0;
        let mut omitted_after = 0;
        self.turns.retain(|turn| {
            if turn.ordinal < first {
                omitted_before += 1;
                false
            } else if last.is_some_and(|end| turn.ordinal > end) {
                omitted_after += 1;
                false
            } else {
                true
            }
        });
        self.truncation.range = (omitted_before > 0 || omitted_after > 0).then_some(TurnRange {
            first,
            last,
            omitted_before,
            omitted_after,
        });
        self.truncated = !self.truncation.is_empty();
        if let Some(text_tail) = &mut self.text_tail {
            let returned = self
                .turns
                .iter()
                .filter(|turn| matches!(turn.kind, TurnKind::Operator | TurnKind::Assistant))
                .count();
            text_tail.returned = returned;
            if returned > 0 {
                text_tail.empty_reason = None;
            } else if text_tail.empty_reason.is_none() {
                text_tail.empty_reason = Some(EmptyTextTailReason::NoOperatorAssistantTextInRead);
            }
        }
    }

    /// Keep only the newest `tail` turns after any earlier slicing, updating
    /// `truncation.window` and `truncated` honestly.
    pub fn apply_tail(&mut self, tail: usize) {
        let total = self.turns.len();
        if total > tail {
            self.turns.drain(..total - tail);
        }
        let returned = self.turns.len();
        let prior = self.truncation.window.as_ref();
        let prior_omitted = prior.map_or(0, |window| window.omitted);
        let exact = prior.is_none_or(|window| window.omitted_exact);
        let bound = prior.map_or(tail, |window| window.bound.min(tail));
        let omitted = prior_omitted.saturating_add(total.saturating_sub(returned));
        if prior_omitted > 0 || !exact || total > returned {
            self.truncation.window = Some(TurnWindow {
                returned,
                omitted,
                omitted_from: End::Head,
                bound,
                ordinals: ordinal_range(&self.turns),
                omitted_exact: exact,
            });
        }
        self.truncated = !self.truncation.is_empty();
        if let Some(text_tail) = &mut self.text_tail {
            let text_returned = self
                .turns
                .iter()
                .filter(|turn| matches!(turn.kind, TurnKind::Operator | TurnKind::Assistant))
                .count();
            text_tail.requested = tail;
            text_tail.returned = text_returned;
            text_tail.empty_reason = if text_returned > 0 {
                None
            } else if tail == 0 {
                Some(EmptyTextTailReason::ZeroRequestedTail)
            } else {
                Some(EmptyTextTailReason::NoOperatorAssistantTextInRead)
            };
        }
    }

    /// Keep only the turns whose kind `selection` keeps, then the newest
    /// `tail` of them. Kept turns keep their ordinals, so the gaps between
    /// them show where omitted turns sat, and every omitted turn is counted by
    /// kind.
    pub fn project(mut self, selection: TurnSelection, tail: usize) -> Self {
        let mut projection = Projection::new(selection);
        self.turns.retain(|turn| projection.admit_turn(turn));
        let total = self.turns.len();
        if total > tail {
            self.turns.drain(..total - tail);
        }
        let returned = self.turns.len();
        // A read that stopped once its own window was full knows only a floor
        // for what came before it, and the exchange inherits that floor.
        let prior = self.truncation.window.as_ref();
        let prior_omitted = prior.map_or(0, |window| window.omitted);
        let exact = prior.is_none_or(|window| window.omitted_exact);
        let bound = prior.map_or(tail, |window| window.bound.min(tail));
        let omitted = prior_omitted.saturating_add(total.saturating_sub(returned));
        self.truncation.window =
            (prior_omitted > 0 || !exact || total > returned).then(|| TurnWindow {
                returned,
                omitted,
                omitted_from: End::Head,
                bound,
                ordinals: ordinal_range(&self.turns),
                omitted_exact: exact,
            });
        self.truncated = !self.truncation.is_empty();
        self.projection = Some(projection);
        self
    }
}

/// A set of turn kinds a projection keeps. It decides one turn at a time, so a
/// reader that streams a recording applies it as each turn arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TurnSelection {
    kinds: u8,
    origin: Option<OperatorOrigin>,
}

impl TurnSelection {
    /// The exchange: what the operator asked and what the agent visibly said.
    pub const EXCHANGE: Self = Self {
        origin: None,
        kinds: 1 << TurnKind::Operator as u8 | 1 << TurnKind::Assistant as u8,
    };

    /// Keep the named kinds and no other.
    pub fn only(kinds: impl IntoIterator<Item = TurnKind>) -> Self {
        Self {
            origin: None,
            kinds: kinds.into_iter().fold(0, |set, kind| set | kind.bit()),
        }
    }

    /// Keep every kind but the named ones.
    pub fn omit(kinds: impl IntoIterator<Item = TurnKind>) -> Self {
        let omitted = Self::only(kinds);
        Self::only(
            TurnKind::ALL
                .into_iter()
                .filter(|kind| !omitted.keeps(*kind)),
        )
    }

    pub fn with_origin(mut self, origin: OperatorOrigin) -> Self {
        self.origin = Some(origin);
        self
    }

    pub fn keeps_turn(self, turn: &Turn) -> bool {
        self.keeps(turn.kind) && self.origin.is_none_or(|origin| turn.origin == Some(origin))
    }

    pub fn keeps(self, kind: TurnKind) -> bool {
        self.kinds & kind.bit() != 0
    }

    /// The kept kinds, in [`TurnKind::ALL`] order.
    pub fn kinds(self) -> impl Iterator<Item = TurnKind> {
        TurnKind::ALL
            .into_iter()
            .filter(move |kind| self.keeps(*kind))
    }
}

impl Serialize for TurnSelection {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(origin) = self.origin {
            use serde::ser::SerializeStruct;
            let mut state = serializer.serialize_struct("TurnSelection", 2)?;
            state.serialize_field("kinds", &self.kinds().collect::<Vec<_>>())?;
            state.serialize_field("origin", &origin)?;
            state.end()
        } else {
            serializer.collect_seq(self.kinds())
        }
    }
}

impl<'de> Deserialize<'de> for TurnSelection {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Kinds(Vec<TurnKind>),
            Origin {
                kinds: Vec<TurnKind>,
                origin: OperatorOrigin,
            },
        }
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Kinds(kinds) => Self::only(kinds),
            Wire::Origin { kinds, origin } => Self::only(kinds).with_origin(origin),
        })
    }
}

/// Which turn kinds a projected transcript keeps, and how many turns of each
/// other kind it left out. A turn missing from a projection says nothing about
/// whether the session recorded one.
#[derive(Clone, Debug, Eq, Serialize, Deserialize)]
pub struct Projection {
    pub kept: TurnSelection,
    pub omitted: BTreeMap<TurnKind, usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<OperatorOrigin>,
    /// Operator turns omitted by an `--origin` filter solely because the native
    /// recording carried no recorded `Turn.origin`. Kept out of the wire schema
    /// so `tapes-session/25` stays unchanged.
    #[serde(skip)]
    operator_without_origin: usize,
}

impl PartialEq for Projection {
    fn eq(&self, other: &Self) -> bool {
        self.kept == other.kept && self.omitted == other.omitted && self.origin == other.origin
    }
}

impl Projection {
    pub fn new(kept: TurnSelection) -> Self {
        Self {
            kept,
            origin: kept.origin,
            omitted: BTreeMap::new(),
            operator_without_origin: 0,
        }
    }

    /// How many operator turns were omitted because the native recording
    /// carried no recorded sender origin while an `--origin` filter was active.
    pub fn operator_without_origin(&self) -> usize {
        self.operator_without_origin
    }

    /// Whether a turn of this kind stays, counting it under `omitted` when it
    /// does not.
    pub fn admit_turn(&mut self, turn: &Turn) -> bool {
        let kept = self.kept.keeps_turn(turn);
        if !kept {
            *self.omitted.entry(turn.kind).or_insert(0) += 1;
            if self.origin.is_some()
                && self.kept.keeps(TurnKind::Operator)
                && turn.kind == TurnKind::Operator
                && turn.origin.is_none()
            {
                self.operator_without_origin += 1;
            }
        }
        kept
    }

    pub fn admit(&mut self, kind: TurnKind) -> bool {
        let kept = self.kept.keeps(kind);
        if !kept {
            *self.omitted.entry(kind).or_insert(0) += 1;
        }
        kept
    }

    /// The kept kinds for a human reader, e.g. `operator, assistant`.
    pub fn kept_summary(&self) -> String {
        let kept = self.kept.kinds().map(TurnKind::label).collect::<Vec<_>>();
        if kept.is_empty() {
            return "none".to_owned();
        }
        let summary = kept.join(", ");
        self.origin.map_or_else(
            || summary.clone(),
            |origin| format!("{summary} with origin {}", origin.label()),
        )
    }

    /// The omitted counts for a human reader, e.g. `3 tool, 1 reasoning`.
    pub fn omitted_summary(&self) -> String {
        if self.omitted.is_empty() {
            return "none".to_owned();
        }
        self.omitted
            .iter()
            .map(|(kind, count)| format!("{count} {}", kind.label()))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl Serialize for Transcript {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        TranscriptRef {
            schema: SESSION_SCHEMA,
            session: &self.session,
            turns: &self.turns,
            tail: TranscriptTail::of(self, crate::content::inventory(&self.turns)),
        }
        .serialize(serializer)
    }
}

fn truncation_is_empty(truncation: &&Truncation) -> bool {
    truncation.is_empty()
}

impl<'de> Deserialize<'de> for Transcript {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let serialized = SerializedTranscript::deserialize(deserializer)?;
        if serialized.schema != SESSION_SCHEMA {
            return Err(serde::de::Error::custom(format!(
                "unsupported schema: {}",
                serialized.schema
            )));
        }

        Ok(Self {
            session: serialized.session,
            turns: serialized.turns,
            truncated: serialized.truncated,
            truncation: serialized.truncation,
            read: serialized.read,
            terminal: serialized.terminal,
            text_tail: serialized.text_tail,
            artifacts: serialized.artifacts,
            graph: serialized.graph,
            trailing_record: serialized.trailing_record,
            notes: serialized.notes,
            projection: serialized.projection,
            kinds: serialized.kinds,
            locations: serialized.locations,
        })
    }
}

#[derive(Serialize)]
struct TranscriptRef<'a> {
    schema: &'static str,
    session: &'a Session,
    turns: &'a [Turn],
    #[serde(flatten)]
    tail: TranscriptTail<'a>,
}

/// The `tapes-session` fields that follow `turns`. A whole transcript and a
/// streamed one both serialize them through this one list, so the two cannot
/// disagree about a field's order or omission.
#[derive(Serialize)]
struct TranscriptTail<'a> {
    truncated: bool,
    #[serde(skip_serializing_if = "truncation_is_empty")]
    truncation: &'a Truncation,
    #[serde(skip_serializing_if = "Option::is_none")]
    read: Option<&'a ReadEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    terminal: Option<&'a TerminalObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text_tail: Option<&'a TextTailEvidence>,
    #[serde(skip_serializing_if = "<[crate::content::ArtifactReference]>::is_empty")]
    artifacts: &'a [crate::content::ArtifactReference],
    #[serde(skip_serializing_if = "Option::is_none")]
    graph: Option<&'a ConversationGraph>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<ContentInventory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trailing_record: Option<&'a TrailingRecord>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notes: &'a Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    projection: Option<&'a Projection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kinds: Option<&'a KindDeclaration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    locations: Option<&'a SessionLocations>,
}

impl<'a> TranscriptTail<'a> {
    fn of(transcript: &'a Transcript, content: Option<ContentInventory>) -> Self {
        Self {
            truncated: transcript.truncated,
            truncation: &transcript.truncation,
            read: transcript.read.as_ref(),
            terminal: transcript.terminal.as_ref(),
            text_tail: transcript.text_tail.as_ref(),
            artifacts: &transcript.artifacts,
            graph: transcript.graph.as_ref(),
            content,
            trailing_record: transcript.trailing_record.as_ref(),
            notes: &transcript.notes,
            projection: transcript.projection.as_ref(),
            kinds: transcript.kinds.as_ref(),
            locations: transcript.locations.as_ref(),
        }
    }
}

/// A `tapes-session` object written one turn at a time, for a read that
/// streams a recording: [`open`](Self::open) before the first turn,
/// [`turn`](Self::turn) for each, and [`close`](Self::close) with a transcript
/// carrying every fact but its turns. The bytes are the ones serializing the
/// whole transcript would produce, and the content inventory is summed as the
/// turns pass.
pub struct StreamedSessionJson {
    turns: usize,
    content: ContentInventory,
}

impl StreamedSessionJson {
    pub fn open(out: &mut impl std::io::Write, session: &Session) -> std::io::Result<Self> {
        out.write_all(b"{\"schema\":")?;
        serde_json::to_writer(&mut *out, SESSION_SCHEMA)?;
        out.write_all(b",\"session\":")?;
        serde_json::to_writer(&mut *out, session)?;
        out.write_all(b",\"turns\":[")?;
        Ok(Self {
            turns: 0,
            content: ContentInventory::default(),
        })
    }

    pub fn turn(&mut self, out: &mut impl std::io::Write, turn: &Turn) -> std::io::Result<()> {
        if self.turns > 0 {
            out.write_all(b",")?;
        }
        serde_json::to_writer(&mut *out, turn)?;
        if let Some(inventory) = crate::content::inventory(std::slice::from_ref(turn)) {
            self.content.merge(&inventory);
        }
        self.turns += 1;
        Ok(())
    }

    pub fn close(
        self,
        out: &mut impl std::io::Write,
        transcript: &Transcript,
    ) -> std::io::Result<()> {
        self.close_members(out, transcript)?;
        out.write_all(b"}")
    }

    /// Write the members that follow `turns` and leave the object open, for a
    /// caller that appends members of its own before closing it with `}`.
    pub fn close_members(
        self,
        out: &mut impl std::io::Write,
        transcript: &Transcript,
    ) -> std::io::Result<()> {
        let tail = serde_json::to_vec(&TranscriptTail::of(
            transcript,
            (!self.content.is_empty()).then_some(self.content),
        ))?;
        // The tail is an object that always opens on `truncated`, so dropping
        // both its braces continues the session object.
        out.write_all(b"],")?;
        out.write_all(&tail[1..tail.len() - 1])
    }
}

#[derive(Deserialize)]
struct SerializedTranscript {
    schema: String,
    session: Session,
    turns: Vec<Turn>,
    truncated: bool,
    #[serde(default)]
    truncation: Truncation,
    #[serde(default)]
    read: Option<ReadEvidence>,
    #[serde(default)]
    terminal: Option<TerminalObservation>,
    #[serde(default)]
    text_tail: Option<TextTailEvidence>,
    #[serde(default)]
    artifacts: Vec<crate::content::ArtifactReference>,
    #[serde(default)]
    graph: Option<ConversationGraph>,
    #[serde(default)]
    trailing_record: Option<TrailingRecord>,
    #[serde(default)]
    notes: Vec<String>,
    #[serde(default)]
    projection: Option<Projection>,
    #[serde(default)]
    kinds: Option<KindDeclaration>,
    #[serde(default)]
    locations: Option<SessionLocations>,
}

#[cfg(test)]
mod tests {
    use std::fmt::Debug;

    use chrono::TimeZone;
    use serde::{de::DeserializeOwned, Serialize};
    use serde_json::{json, Value};

    use super::*;

    fn assert_round_trip<T>(value: &T)
    where
        T: Debug + PartialEq + Serialize + DeserializeOwned,
    {
        let json = serde_json::to_string(value).unwrap();
        let decoded = serde_json::from_str(&json).unwrap();
        assert_eq!(value, &decoded);
    }

    fn timestamp(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(seconds, 0).unwrap()
    }

    fn session() -> Session {
        Session {
            id: "session-1".into(),
            source: SourceDescriptor::installed("codex", "/work/recording.jsonl"),
            metadata: None,
            model: Some(Model {
                id: "gpt-5.6-sol".into(),
                variant: Some("high".into()),
            }),
            model_observation: None,
            model_selections: Vec::new(),
            launch: None,
            title: Some("Build the model".into()),
            derived_title: None,
            derived_title_truncated: None,
            directory: Some("/work/tapes".into()),
            started_at: Some(timestamp(1_700_000_000)),
            last_activity_at: Some(timestamp(1_700_000_100)),
            live: None,
            cost: Some(Cost { usd: 0.25 }),
            tokens: Some(Tokens {
                input: Some(100),
                output: Some(50),
                reasoning: Some(25),
                cache_read: Some(10),
                cache_write: Some(5),
            }),
            accounting: Some(Accounting {
                basis: AccountingBasis::RecordedTotal,
                coverage: AccountingCoverage::Session,
                selection: None,
            }),
            start_uncertain: false,
            occurrence: None,
            usage_detail: None,
            list_price_estimate: None,
            t3: None,
        }
    }

    #[test]
    fn older_serialized_sessions_classify_zero_cost_with_their_tokens() {
        let mut value = serde_json::to_value(session()).unwrap();
        value["cost"] = serde_json::json!({"usd": 0});
        let decoded: Session = serde_json::from_value(value).unwrap();
        assert!(decoded.cost.is_none());
        let encoded = serde_json::to_value(&decoded).unwrap();
        assert!(encoded.get("cost").is_none());
        assert_eq!(encoded["cost_coverage"]["complete"], false);
        assert_eq!(encoded["cost_coverage"]["zero_written_observations"], 1);
        assert_eq!(encoded["cost_coverage"]["zero_written_requests"], 0);
        let restored: Session = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), encoded);
    }

    #[test]
    fn serialized_pricing_evidence_retains_request_counts_without_double_counting() {
        let mut value = serde_json::to_value(session()).unwrap();
        value["cost"] = serde_json::json!({"usd": 0});
        value["cost_coverage"] = serde_json::json!({"complete": false, "zero_written_requests": 2, "zero_written_observations": 2});
        let decoded: Session = serde_json::from_value(value).unwrap();
        let encoded = serde_json::to_value(&decoded).unwrap();
        assert_eq!(encoded["cost_coverage"]["zero_written_requests"], 2);
        assert_eq!(encoded["cost_coverage"]["zero_written_observations"], 2);
        assert!(encoded.get("cost").is_none());
        let mut empty = serde_json::to_value(session()).unwrap();
        empty["tokens"] = serde_json::json!({"input":0,"output":0});
        empty["cost"] = serde_json::json!({"usd":0});
        let empty: Session = serde_json::from_value(empty).unwrap();
        assert_eq!(empty.cost.as_ref().map(|cost| cost.usd), Some(0.0));
    }

    #[test]
    fn list_and_transcript_ingest_keep_zero_cost_evidence() {
        let mut native = serde_json::to_value(session()).unwrap();
        native["cost"] = serde_json::json!({"usd": 0});
        let listing: crate::SessionList = serde_json::from_value(serde_json::json!({
            "schema": crate::LIST_SCHEMA, "sort": "newest", "sessions": [native.clone()], "scanned": 1
        })).unwrap();
        assert!(listing.sessions[0].cost.is_none());
        let transcript: Transcript = serde_json::from_value(serde_json::json!({
            "schema": SESSION_SCHEMA, "session": native, "turns": [], "truncated": false,
            "notes": []
        }))
        .unwrap();
        assert!(transcript.session.cost.is_none());
        let value = serde_json::to_value(transcript).unwrap();
        assert_eq!(
            value["session"]["cost_coverage"]["zero_written_observations"],
            1
        );
    }

    #[test]
    fn every_type_round_trips_through_json() {
        let model = Model {
            id: "gpt-5.6-sol".into(),
            variant: Some("high".into()),
        };
        let cost = Cost { usd: 0.25 };
        let tokens = Tokens {
            input: Some(100),
            output: Some(50),
            reasoning: Some(25),
            cache_read: Some(10),
            cache_write: Some(5),
        };
        let accounting = Accounting {
            basis: AccountingBasis::RecordedTotal,
            coverage: AccountingCoverage::Session,
            selection: None,
        };
        let turn = Turn {
            origin: None,
            text_truncated: None,
            text_chars: None,
            context_event: None,
            model: None,
            role: Role::Assistant,
            kind: TurnKind::Assistant,
            text: "Done".into(),
            ts: Some(timestamp(1_700_000_050)),
            ordinal: 0,
            native_id: None,
            request_turn_id: None,
            metadata: None,
            record_ref: None,
            parts: Vec::new(),
            coverage: None,
            channel: None,
            recipient: None,
            tool: None,
        };
        let transcript = Transcript {
            session: session(),
            turns: vec![turn.clone()],
            truncated: true,
            truncation: Truncation::default(),
            read: None,
            terminal: None,
            text_tail: None,
            artifacts: Vec::new(),
            graph: None,
            trailing_record: Some(TrailingRecord {
                kind: "event_msg".into(),
                timestamp: Some(timestamp(1_700_000_060)),
            }),
            notes: vec!["One record was unavailable.".into()],
            projection: None,
            kinds: None,
            locations: None,
        };

        assert_round_trip(&model);
        let encoded = serde_json::to_value(&cost).unwrap();
        let decoded: Cost = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(decoded.usd, cost.usd);
        assert_eq!(encoded["kind"], "harness-calculated-estimate");
        assert_eq!(encoded["missing"], json!(["pricing_basis"]));
        assert_round_trip(&tokens);
        assert_round_trip(&accounting);
        assert_eq!(
            serde_json::to_value(&accounting).unwrap(),
            json!({
                "basis": "recorded-total",
                "coverage": "session"
            })
        );
        assert_round_trip(&session());
        assert_round_trip(&Role::Assistant);
        assert_round_trip(&turn);
        assert_round_trip(&transcript);
    }

    #[test]
    fn absent_session_fields_are_omitted() {
        let mut session = session();
        session.title = None;
        session.model = None;
        session.cost = None;
        session.tokens = None;
        session.accounting = None;

        let value = serde_json::to_value(session).unwrap();
        let object = value.as_object().unwrap();

        assert!(!object.contains_key("title"));
        assert!(!object.contains_key("derived_title"));
        assert!(!object.contains_key("derived_title_truncated"));
        assert!(!object.contains_key("model"));
        assert!(!object.contains_key("launch"));
        assert!(!object.contains_key("cost"));
        assert!(!object.contains_key("tokens"));
        assert!(!object.contains_key("accounting"));
    }

    #[test]
    fn launch_values_use_their_wire_labels() {
        assert_eq!(
            serde_json::to_value(Launch::Interactive).unwrap(),
            json!("interactive")
        );
        assert_eq!(
            serde_json::to_value(Launch::Headless).unwrap(),
            json!("headless")
        );

        let mut session = session();
        session.launch = Some(Launch::Headless);
        assert_eq!(serde_json::to_value(session).unwrap()["launch"], "headless");
    }

    #[test]
    fn derived_title_removes_known_envelopes_and_collapses_whitespace() {
        let title = derive_title(
            "# AGENTS.md instructions for /work\n\n<INSTRUCTIONS>\nfollow the repository rules\n</INSTRUCTIONS>\n<recommended_plugins>\n- one-plugin\n</recommended_plugins>\n<environment_context>\n  <cwd>/work</cwd>\n</environment_context>\n\n  inspect\n   the   fixture  ",
        );

        assert_eq!(title.as_deref(), Some("inspect the fixture"));
    }

    #[test]
    fn an_envelope_is_recognized_by_its_tag_whatever_attributes_it_carries() {
        assert!(is_known_envelope(
            "<in-app-browser-context url=\"https://example.invalid/page\">\n  page\n</in-app-browser-context>\n"
        ));
        assert!(is_known_envelope(
            "# Files mentioned by the user:\n<environment_context>/work</environment_context>"
        ));
        // A block that carries a request beside the envelope is not envelope.
        assert!(!is_known_envelope(
            "<environment_context>\n  <cwd>/work</cwd>\n</environment_context>\nfix the parser"
        ));
    }

    #[test]
    fn a_notice_is_a_raised_message_with_nothing_but_envelope_beside_it() {
        assert!(is_known_notice(
            "<turn_aborted>\nThe user interrupted the previous turn.\n</turn_aborted>"
        ));
        assert!(is_known_notice(
            "<codex_internal_context source=\"goal\">\nKeep going.\n</codex_internal_context>\n<environment_context>/work</environment_context>"
        ));
        assert!(!is_known_notice(
            "<environment_context>/work</environment_context>"
        ));
        assert!(!is_known_notice(
            "<subagent_notification>{}</subagent_notification>\nnow fix the parser"
        ));
    }

    #[test]
    fn an_element_whose_name_merely_begins_with_a_known_tag_is_left_alone() {
        assert_eq!(
            derive_title("<INSTRUCTIONS_FOR_HUMANS>read me</INSTRUCTIONS_FOR_HUMANS>").as_deref(),
            Some("<INSTRUCTIONS_FOR_HUMANS>read me</INSTRUCTIONS_FOR_HUMANS>")
        );
    }

    #[test]
    fn derived_title_handles_plugins_before_heading_and_leading_whitespace() {
        let title = derive_title(
            "\n  <recommended_plugins>\n- one-plugin\n</recommended_plugins>\n\n  # AGENTS.md instructions\n\n<INSTRUCTIONS>\nfollow the repository rules\n</INSTRUCTIONS>\n\n  inspect the fixture  ",
        );

        assert_eq!(title.as_deref(), Some("inspect the fixture"));
    }

    #[test]
    fn derived_title_skips_instruction_only_user_turns() {
        let mut session = session();
        session.title = None;
        let session = session.with_derived_title(&[
            Turn {
                origin: None,
                text_truncated: None,
                text_chars: None,
                context_event: None,
                model: None,
                role: Role::User,
                kind: TurnKind::Operator,
                text: "# AGENTS.md instructions for /work\n<INSTRUCTIONS>rules</INSTRUCTIONS>\n<recommended_plugins>plugins</recommended_plugins>".into(),
                ts: None,
                ordinal: 0,
                native_id: None,
                request_turn_id: None,
                metadata: None,
                record_ref: None,
                parts: Vec::new(),
                coverage: None,
                channel: None,
                recipient: None,
                tool: None,
            },
            Turn {
                origin: None,
                text_truncated: None,
                text_chars: None,
                context_event: None,
                model: None,
                role: Role::User,
                kind: TurnKind::Operator,
                text: "Implement the readable title.".into(),
                ts: None,
                ordinal: 0,
                native_id: None,
                request_turn_id: None,
                metadata: None,
                record_ref: None,
                parts: Vec::new(),
                coverage: None,
                channel: None,
                recipient: None,
                tool: None,
            },
        ]);

        assert_eq!(
            session.derived_title.as_deref(),
            Some("Implement the readable title.")
        );
    }

    #[test]
    fn derived_title_is_bounded_and_marks_truncation() {
        let title = derive_title(&"word ".repeat(DERIVED_TITLE_MAX_CHARS));
        let title = title.unwrap();

        assert_eq!(title.chars().count(), DERIVED_TITLE_MAX_CHARS);
        assert!(title.ends_with('\u{2026}'));
    }

    #[test]
    fn derived_title_json_exposes_whether_the_hint_was_truncated() {
        let mut complete = session();
        complete.title = None;
        let complete = complete.with_derived_title(&[Turn {
            origin: None,
            text_truncated: None,
            text_chars: None,
            context_event: None,
            model: None,
            role: Role::User,
            kind: TurnKind::Operator,
            text: "A short request".into(),
            ts: None,
            ordinal: 0,
            native_id: None,
            request_turn_id: None,
            metadata: None,
            record_ref: None,
            parts: Vec::new(),
            coverage: None,
            channel: None,
            recipient: None,
            tool: None,
        }]);
        let complete_json = serde_json::to_value(complete).unwrap();
        assert_eq!(complete_json["derived_title"], "A short request");
        assert_eq!(complete_json["derived_title_truncated"], false);

        let mut shortened = session();
        shortened.title = None;
        let shortened = shortened.with_derived_title(&[Turn {
            origin: None,
            text_truncated: None,
            text_chars: None,
            context_event: None,
            model: None,
            role: Role::User,
            kind: TurnKind::Operator,
            text: "word ".repeat(DERIVED_TITLE_MAX_CHARS),
            ts: None,
            ordinal: 0,
            native_id: None,
            request_turn_id: None,
            metadata: None,
            record_ref: None,
            parts: Vec::new(),
            coverage: None,
            channel: None,
            recipient: None,
            tool: None,
        }]);
        let shortened_json = serde_json::to_value(shortened).unwrap();
        assert_eq!(shortened_json["derived_title_truncated"], true);
        assert!(shortened_json["derived_title"]
            .as_str()
            .unwrap()
            .ends_with('…'));
    }

    #[test]
    fn a_literal_ellipsis_does_not_claim_truncation() {
        let mut session = session();
        session.title = None;
        let session = session.with_derived_title(&[Turn {
            origin: None,
            text_truncated: None,
            text_chars: None,
            context_event: None,
            model: None,
            role: Role::User,
            kind: TurnKind::Operator,
            text: "A complete request…".into(),
            ts: None,
            ordinal: 0,
            native_id: None,
            request_turn_id: None,
            metadata: None,
            record_ref: None,
            parts: Vec::new(),
            coverage: None,
            channel: None,
            recipient: None,
            tool: None,
        }]);

        assert_eq!(
            session.derived_title.as_deref(),
            Some("A complete request…")
        );
        assert_eq!(session.derived_title_truncated, Some(false));
    }

    #[test]
    fn derived_title_does_not_replace_recorded_title() {
        let session = session().with_derived_title(&[Turn {
            origin: None,
            text_truncated: None,
            text_chars: None,
            context_event: None,
            model: None,
            role: Role::User,
            kind: TurnKind::Operator,
            text: "A different request".into(),
            ts: None,
            ordinal: 0,
            native_id: None,
            request_turn_id: None,
            metadata: None,
            record_ref: None,
            parts: Vec::new(),
            coverage: None,
            channel: None,
            recipient: None,
            tool: None,
        }]);

        assert_eq!(session.title.as_deref(), Some("Build the model"));
        assert!(session.derived_title.is_none());
    }

    #[test]
    fn human_timestamp_uses_whole_seconds_and_z() {
        let timestamp = Utc.timestamp_opt(1_700_000_000, 123_456_789).unwrap();

        assert_eq!(human_timestamp(timestamp), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn transcript_includes_schema_and_round_trips_truncated() {
        let transcript = Transcript {
            session: session(),
            turns: Vec::new(),
            truncated: true,
            truncation: Truncation::default(),
            read: None,
            terminal: None,
            text_tail: None,
            artifacts: Vec::new(),
            graph: None,
            trailing_record: None,
            notes: Vec::new(),
            projection: None,
            kinds: None,
            locations: None,
        };

        let value = serde_json::to_value(&transcript).unwrap();
        assert_eq!(value["schema"], json!(SESSION_SCHEMA));
        assert_eq!(value["truncated"], Value::Bool(true));
        assert!(value.get("notes").is_none());

        let decoded: Transcript = serde_json::from_value(value).unwrap();
        assert!(decoded.truncated);
        assert_eq!(decoded, transcript);
    }

    #[test]
    fn truncation_names_each_cause_and_derives_the_flag() {
        let truncation = Truncation {
            window: Truncation::window(100, 147, 100),
            range: None,
            source: vec![
                SourceBound::FileTail {
                    bytes: 4 * 1024 * 1024,
                },
                SourceBound::RecordPage {
                    records: 1000,
                    of: "messages".into(),
                },
                SourceBound::TurnText {
                    turns: 3,
                    chars: 4000,
                },
            ],
        };
        let transcript =
            Transcript::new(session(), Vec::new(), truncation.clone(), None, Vec::new());
        assert!(transcript.truncated);

        let value = serde_json::to_value(&transcript).unwrap();
        assert_eq!(
            value["truncation"],
            json!({
                "window": { "returned": 100, "omitted": 47, "omitted_from": "head", "bound": 100, "ordinals": { "first": 47, "last": 146 } },
                "source": [
                    { "kind": "file-tail", "bytes": 4_194_304 },
                    { "kind": "record-page", "records": 1000, "of": "messages" },
                    { "kind": "turn-text", "turns": 3, "chars": 4000 }
                ]
            })
        );
        let decoded: Transcript = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.truncation, truncation);
        assert_round_trip(&truncation);

        assert!(Truncation::window(147, 147, 200).is_none());
        let whole = Transcript::new(
            session(),
            Vec::new(),
            Truncation::default(),
            None,
            Vec::new(),
        );
        assert!(!whole.truncated);
        let value = serde_json::to_value(&whole).unwrap();
        assert!(value.get("truncation").is_none(), "{value}");
        assert_eq!(value["truncated"], false);
    }

    #[test]
    fn a_turn_carries_its_ordinal_and_omits_an_absent_native_id() {
        let turn = Turn {
            origin: None,
            text_truncated: None,
            text_chars: None,
            context_event: None,
            model: None,
            role: Role::User,
            kind: TurnKind::Operator,
            text: "hello".into(),
            ts: None,
            ordinal: 12,
            native_id: None,
            request_turn_id: None,
            metadata: None,
            record_ref: None,
            parts: Vec::new(),
            coverage: None,
            channel: None,
            recipient: None,
            tool: None,
        };
        let value = serde_json::to_value(&turn).unwrap();
        assert_eq!(value["ordinal"], 12);
        assert!(value.get("native_id").is_none(), "{value}");
        assert!(value.get("ts").is_none(), "{value}");

        let named = Turn {
            native_id: Some("msg_1".into()),
            ..turn
        };
        let value = serde_json::to_value(&named).unwrap();
        assert_eq!(value["native_id"], "msg_1");
        assert_round_trip(&named);

        let session = session();
        let value = serde_json::to_value(&session).unwrap();
        assert!(value.get("source").is_some(), "{value}");
    }

    #[test]
    fn a_selection_keeps_its_kinds_and_serializes_them_in_kind_order() {
        let omit = TurnSelection::omit([TurnKind::Tool, TurnKind::Reasoning]);
        assert!(!omit.keeps(TurnKind::Tool));
        assert!(omit.keeps(TurnKind::Unknown));
        assert_eq!(
            TurnSelection::only([TurnKind::Assistant, TurnKind::Operator]),
            TurnSelection::EXCHANGE
        );
        assert!(TurnKind::ALL
            .into_iter()
            .all(|kind| TurnKind::from_label(kind.label()) == Some(kind)));

        let mut projection = Projection::new(TurnSelection::EXCHANGE);
        for kind in [TurnKind::Tool, TurnKind::Operator, TurnKind::Tool] {
            projection.admit(kind);
        }
        let value = serde_json::to_value(&projection).unwrap();
        assert_eq!(
            value,
            json!({"kept": ["operator", "assistant"], "omitted": {"tool": 2}})
        );
        assert_round_trip(&projection);
    }

    #[test]
    fn a_transcript_without_a_truncation_record_still_decodes() {
        let value = json!({
            "schema": SESSION_SCHEMA,
            "session": serde_json::to_value(session()).unwrap(),
            "turns": [],
            "truncated": true
        });
        let decoded: Transcript = serde_json::from_value(value).unwrap();
        assert!(decoded.truncated);
        assert!(decoded.truncation.is_empty());
    }

    #[test]
    fn a_native_source_path_is_runtime_only_in_the_serialized_location() {
        let location = SourceLocation {
            locator: "/native/recording.jsonl".into(),
            native_path: Some(PathBuf::from("/native/recording.jsonl")),
            member: None,
            container: None,
        };

        let value = serde_json::to_value(&location).unwrap();
        assert_eq!(value, json!({"locator": "/native/recording.jsonl"}));

        let decoded: SourceLocation = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.locator, location.locator);
        assert_eq!(decoded.native_path, None);
    }

    #[test]
    fn human_bytes_names_the_unit_without_false_precision() {
        assert_eq!(human_bytes(512), "512 bytes");
        assert_eq!(human_bytes(4 * 1024 * 1024), "4 MiB");
        assert_eq!(human_bytes(1536), "1.5 KiB");
    }

    #[test]
    fn transcript_omits_an_absent_trailing_record_and_timestamp() {
        let mut transcript = Transcript {
            session: session(),
            turns: Vec::new(),
            truncated: false,
            truncation: Truncation::default(),
            read: None,
            terminal: None,
            text_tail: None,
            artifacts: Vec::new(),
            graph: None,
            trailing_record: Some(TrailingRecord {
                kind: "last-prompt".into(),
                timestamp: None,
            }),
            notes: Vec::new(),
            projection: None,
            kinds: None,
            locations: None,
        };

        let value = serde_json::to_value(&transcript).unwrap();
        assert_eq!(value["trailing_record"]["kind"], "last-prompt");
        assert!(value["trailing_record"].get("timestamp").is_none());

        transcript.trailing_record = None;
        let value = serde_json::to_value(&transcript).unwrap();
        assert!(value.get("trailing_record").is_none());
    }

    fn turn_with(role: Role, kind: TurnKind, ordinal: usize, text: &str) -> Turn {
        Turn {
            origin: None,
            text_truncated: None,
            text_chars: None,
            context_event: None,
            model: None,
            role,
            kind,
            text: text.into(),
            ts: None,
            ordinal,
            native_id: None,
            request_turn_id: None,
            metadata: None,
            record_ref: None,
            parts: Vec::new(),
            coverage: None,
            channel: None,
            recipient: None,
            tool: None,
        }
    }

    #[test]
    fn project_and_apply_tail_preserve_prior_window_omissions() {
        let turns = vec![
            turn_with(Role::Tool, TurnKind::Tool, 10, "tool-1"),
            turn_with(Role::User, TurnKind::Operator, 11, "ask"),
            turn_with(Role::Tool, TurnKind::Tool, 12, "tool-2"),
            turn_with(Role::Assistant, TurnKind::Assistant, 13, "answer"),
        ];
        let transcript = Transcript::new(
            session(),
            turns,
            Truncation {
                window: Some(TurnWindow {
                    returned: 4,
                    omitted: 10,
                    omitted_from: End::Head,
                    bound: 4,
                    ordinals: Some(OrdinalRange {
                        first: 10,
                        last: 13,
                    }),
                    omitted_exact: true,
                }),
                range: None,
                source: Vec::new(),
            },
            None,
            Vec::new(),
        );

        let projected = transcript.clone().project(TurnSelection::EXCHANGE, 4);
        assert!(projected.truncated);
        assert_eq!(projected.turns.len(), 2);
        assert_eq!(
            projected.truncation.window,
            Some(TurnWindow {
                returned: 2,
                omitted: 10,
                omitted_from: End::Head,
                bound: 4,
                ordinals: Some(OrdinalRange {
                    first: 11,
                    last: 13
                }),
                omitted_exact: true,
            })
        );

        let tighter = transcript.clone().project(TurnSelection::EXCHANGE, 1);
        assert!(tighter.truncated);
        assert_eq!(tighter.turns.len(), 1);
        assert_eq!(
            tighter.truncation.window,
            Some(TurnWindow {
                returned: 1,
                omitted: 11,
                omitted_from: End::Head,
                bound: 1,
                ordinals: Some(OrdinalRange {
                    first: 13,
                    last: 13
                }),
                omitted_exact: true,
            })
        );

        let mut tailed = transcript;
        tailed.apply_tail(2);
        assert!(tailed.truncated);
        assert_eq!(tailed.turns.len(), 2);
        assert_eq!(
            tailed.truncation.window,
            Some(TurnWindow {
                returned: 2,
                omitted: 12,
                omitted_from: End::Head,
                bound: 2,
                ordinals: Some(OrdinalRange {
                    first: 12,
                    last: 13
                }),
                omitted_exact: true,
            })
        );

        let mut inexact = Transcript::new(
            session(),
            vec![turn_with(Role::Assistant, TurnKind::Assistant, 7, "last")],
            Truncation {
                window: Some(TurnWindow {
                    returned: 1,
                    omitted: 7,
                    omitted_from: End::Head,
                    bound: 1,
                    ordinals: Some(OrdinalRange { first: 7, last: 7 }),
                    omitted_exact: false,
                }),
                range: None,
                source: Vec::new(),
            },
            None,
            Vec::new(),
        );
        inexact.apply_tail(1);
        assert!(inexact.truncated);
        assert_eq!(
            inexact.truncation.window,
            Some(TurnWindow {
                returned: 1,
                omitted: 7,
                omitted_from: End::Head,
                bound: 1,
                ordinals: Some(OrdinalRange { first: 7, last: 7 }),
                omitted_exact: false,
            })
        );
    }
}
