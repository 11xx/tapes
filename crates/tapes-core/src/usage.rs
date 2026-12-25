//! The single-session usage view: where a session's quota went.
//!
//! `Session` carries the normalized counters and the `accounting` record
//! stating their basis and coverage. What a harness records beside them — a
//! context window, a provider quota window, wall-clock durations, a per-model
//! split — has no normalized field, so it rides on the session as
//! `usage_detail` and reaches a consumer through this projection.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::backend::{skipped_records_note, StreamedTranscript};
use crate::consumption_union::ConsumptionAmounts;
use crate::content::ContentInventory;
use crate::measurement::{Measured, MeasurementCompleteness, MeasurementReason};
use crate::model::{
    Accounting, AccountingBasis, AccountingCoverage, CacheWrites, Cost, CostCoverage,
    DisjointTokens, Launch, Model, ModelObservationStatus, ReadEvidence, ReadGap, RecordRef, Role,
    Session, SessionMetadata, SourceBound, SourceDescriptor, TerminalObservation, TextTailEvidence,
    TokenConvention, Tokens, Transcript, Truncation, Turn,
};
use crate::overlap::{CopyEvidence, Disjointness, Overlap, RelatedSessions, UsageOverlap};
use crate::pricing::{EstimateSum, ListPriceEstimate, PriceTable, PricedFigure};
use crate::span::{RequestTimeline, SpanPlacement, SpanSessions, SPANS_SCHEMA};
use crate::stretch::{Stretch, StretchFold};
use crate::unexplained::Unexplained;

pub const USAGE_SCHEMA: &str = "tapes-usage/17";

/// Recorded usage facts and measurement notes kept beside the session's
/// normalized counters. A source fact that was not recorded remains absent.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageDetail {
    /// Tokens the session's model can hold at once, as the harness reports it.
    pub context_window: Option<u64>,
    /// The provider quota the harness last observed. Quota is a separate fact
    /// from the session's own accounting: it covers the account, not this
    /// recording.
    pub rate_limits: Option<RateLimits>,
    /// Wall-clock durations the harness accumulated for the session.
    pub durations_ms: Option<Durations>,
    /// The session's counters split by the model that spent them.
    pub by_model: Option<Vec<ModelUsage>>,
    /// The part of a recorded total that the requests do not explain, per
    /// model, kept apart from every figure summed from requests.
    pub unexplained: Option<Unexplained>,
    /// The recorded totals a whole read reached, with the requests written
    /// between them, so the unexplained part can be placed in time.
    pub recorded_chain: Option<crate::unexplained::RecordedChain>,
    /// A child recording's requests in time, for its parent's family read.
    pub timed_requests: Option<Vec<crate::unexplained::TimedRequest>>,
    /// Request-observation attribution kept separate from the session's
    /// cumulative recorded total.
    pub attribution: Option<UsageAttribution>,
    /// The TTL split of the cache writes the read's requests recorded. It is
    /// the session counters' split only where it sums to their cache writes.
    pub cache_write_by_ttl: Option<CacheWrites>,
    /// Price-relevant facts the read's requests recorded beside their tokens.
    pub requests: Option<RequestDimensions>,
    pub cost_coverage: Option<CostCoverage>,
    /// Per-counter measurement coverage of the session's selected events.
    pub measurement_coverage: BTreeMap<String, MeasurementCoverage>,
    pub measurement_incomplete: Vec<String>,
    /// Reasons the reader recorded that the session's counters do not show,
    /// such as a stopped request. `Session::measurement_completeness` adds
    /// what the counters, their coverage and their accounting establish.
    pub measurement_completeness: MeasurementCompleteness,
    /// Failed request observations, whose consumption is unknown.
    pub request_failures: usize,
    /// Records the reader has no reading for that carry usage-shaped fields
    /// for their harness. Their consumption is in no counter, so every
    /// counter of the figure is qualified; an unrecognized record without
    /// usage-shaped fields is not counted.
    pub unrecognized_usage: usize,
    /// Consumption over every branch a recording retains, where the
    /// session's counters select only one of them.
    pub consumption: Option<Consumption>,
    pub recorded_total: Option<RecordedUsage>,
    pub accounting_notes: Vec<String>,
    /// What the recording says about history it may share with other
    /// sessions: a declared fork origin, and the ids its read visited.
    pub copy_evidence: Option<CopyEvidence>,
    /// The session that launched this one, where the recording names it
    /// beside any fork origin.
    pub declared_parent: Option<String>,
    /// The session a `tapes-parent` marker opening the first prompt names
    /// as the one that launched this one.
    pub launch_parent: Option<crate::launch_parent::LaunchParent>,
    /// Quota observations the read holds beside `rate_limits`.
    pub quota_observations: Vec<crate::window::QuotaObservation>,
    /// The requests the read counted, kept for price-table terms priced by
    /// the request.
    pub request_uses: Option<crate::pricing::RequestUses>,
    /// How the recording says its tokens were billed, and the fact that
    /// says so.
    pub billing: Option<crate::pricing::Billing>,
}

impl UsageDetail {
    pub fn is_empty(&self) -> bool {
        self.context_window.is_none()
            && self.rate_limits.is_none()
            && self.durations_ms.is_none()
            && self.by_model.is_none()
            && self.unexplained.is_none()
            && self.recorded_chain.is_none()
            && self.timed_requests.is_none()
            && self.attribution.is_none()
            && self.cache_write_by_ttl.is_none()
            && self.requests.is_none()
            && self.cost_coverage.is_none()
            && self.measurement_coverage.is_empty()
            && self.measurement_incomplete.is_empty()
            && self.measurement_completeness.is_empty()
            && self.request_failures == 0
            && self.unrecognized_usage == 0
            && self.consumption.is_none()
            && self.recorded_total.is_none()
            && self.accounting_notes.is_empty()
            && self
                .copy_evidence
                .as_ref()
                .is_none_or(CopyEvidence::is_empty)
            && self.declared_parent.is_none()
            && self.launch_parent.is_none()
            && self.quota_observations.is_empty()
            && self.request_uses.is_none()
            && self.billing.is_none()
    }

    /// The detail, or nothing when the harness recorded none of it.
    pub fn into_option(self) -> Option<Self> {
        (!self.is_empty()).then_some(self)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RateLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary: Option<RateWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secondary: Option<RateWindow>,
    /// The account's plan, as the harness names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// Credits are an account observation. The native balance may be a
    /// number, string, or boolean, so its JSON representation is retained.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credits: Option<Credits>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spend_control_reached: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit_reached: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit_reached_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<DateTime<Utc>>,
}

impl RateLimits {
    pub fn is_empty(&self) -> bool {
        self.primary.is_none()
            && self.secondary.is_none()
            && self.plan.is_none()
            && self.credits.is_none()
            && self.spend_control_reached.is_none()
            && self.rate_limit_reached.is_none()
            && self.rate_limit_reached_type.is_none()
            && self.observed_at.is_none()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Credits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_credits: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unlimited: Option<bool>,
}

impl Credits {
    pub fn is_empty(&self) -> bool {
        self.balance.is_none() && self.has_credits.is_none() && self.unlimited.is_none()
    }
}

/// One quota window: how much of it is spent, how long it is, and when it
/// starts over.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RateWindow {
    /// Preserve the native number/string representation instead of coercing
    /// a recorded value into a different type.
    pub used_percent: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_minutes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Durations {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_without_retries: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
}

impl Durations {
    pub fn is_empty(&self) -> bool {
        self.api.is_none()
            && self.api_without_retries.is_none()
            && self.tool.is_none()
            && self.total.is_none()
    }
}

/// What one model spent, as the harness attributed it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ModelUsage {
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Tokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_coverage: Option<CostCoverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_count: Option<usize>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub measurement_coverage: BTreeMap<String, MeasurementCoverage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub measurement_incomplete: Vec<String>,
    /// The model's incompletely measured counters. A reader sets the reasons
    /// its counters do not show; the usage view adds the rest.
    #[serde(skip_serializing_if = "MeasurementCompleteness::is_empty")]
    pub measurement_completeness: MeasurementCompleteness,
    /// The model's share priced by its own row of a caller's price table.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_price_estimate: Option<ListPriceEstimate>,
    /// The share's cache writes by TTL, as its requests recorded them, so
    /// its estimate prices each write at its own TTL. The figure's split is
    /// the one a usage answer shows.
    #[serde(skip)]
    pub cache_write_by_ttl: Option<CacheWrites>,
}

impl ModelUsage {
    /// Add what the model's own facts establish, over `scope`, to the
    /// reasons its reader recorded, and `shared`, the reasons no single
    /// model carries.
    fn qualify(&mut self, scope: Option<AccountingCoverage>, shared: &MeasurementCompleteness) {
        let assessed = MeasurementCompleteness::assess(Measured {
            tokens: self.tokens.as_ref(),
            cost: self.cost.as_ref(),
            cost_coverage: self.cost_coverage.as_ref(),
            coverage: Some(&self.measurement_coverage),
            scope,
            events: self.request_count.unwrap_or(0),
        });
        self.measurement_completeness.merge(&assessed);
        self.measurement_completeness.merge(shared);
    }
}

/// A cumulative cost-state preserved as a separate source fact. Its dollars
/// and counters follow its own accounting and never join a request sum.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RecordedUsage {
    pub accounting: Accounting,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Tokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub written_cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_coverage: Option<CostCoverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by_model: Option<Vec<ModelUsage>>,
}

/// The most distinct values one request dimension tallies, and the longest
/// value it keeps. A value past either bound is counted in `omitted_values`.
const MAX_DIMENSION_VALUES: usize = 16;
const MAX_DIMENSION_VALUE_BYTES: usize = 64;

/// Price-relevant facts the requests a read identified recorded beside their
/// token counters, tallied once per request. A value tally counts requests by
/// the value each recorded. A request that recorded no value for a dimension
/// is counted under `missing` for that dimension and is never assigned one;
/// `cache_write_ttl` counts requests whose cache writes carry no usable TTL
/// split. `conflicting` counts requests with incompatible observations of a
/// dimension; their ambiguous values are withheld rather than summed.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RequestDimensions {
    pub requests: usize,
    pub cache_write: CacheWrites,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub service_tier: BTreeMap<String, usize>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub speed: BTreeMap<String, usize>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub inference_geo: BTreeMap<String, usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_search_requests: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_fetch_requests: Option<u64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub missing: BTreeMap<&'static str, usize>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub conflicting: BTreeMap<&'static str, usize>,
    #[serde(skip_serializing_if = "is_zero")]
    pub omitted_values: usize,
}

impl RequestDimensions {
    pub(crate) fn add(&mut self, other: Self) {
        self.requests += other.requests;
        self.cache_write.add(&other.cache_write);
        for (values, incoming) in [
            (&mut self.service_tier, other.service_tier),
            (&mut self.speed, other.speed),
            (&mut self.inference_geo, other.inference_geo),
        ] {
            for (value, count) in incoming {
                if !values.contains_key(&value) && values.len() >= MAX_DIMENSION_VALUES {
                    self.omitted_values += count;
                } else {
                    *values.entry(value).or_default() += count;
                }
            }
        }
        for (total, value) in [
            (&mut self.web_search_requests, other.web_search_requests),
            (&mut self.web_fetch_requests, other.web_fetch_requests),
        ] {
            if let Some(value) = value {
                *total = Some(total.unwrap_or(0).saturating_add(value));
            }
        }
        for (name, count) in other.missing {
            *self.missing.entry(name).or_default() += count;
        }
        for (name, count) in other.conflicting {
            *self.conflicting.entry(name).or_default() += count;
        }
        self.omitted_values += other.omitted_values;
    }

    /// Count one request's recorded value for `dimension`, or its absence.
    pub fn tally(&mut self, dimension: &'static str, value: Option<&str>) {
        let Some(value) = value else {
            *self.missing.entry(dimension).or_default() += 1;
            return;
        };
        let values = match dimension {
            "service_tier" => &mut self.service_tier,
            "speed" => &mut self.speed,
            "inference_geo" => &mut self.inference_geo,
            _ => return,
        };
        if value.len() > MAX_DIMENSION_VALUE_BYTES
            || (!values.contains_key(value) && values.len() >= MAX_DIMENSION_VALUES)
        {
            self.omitted_values += 1;
            return;
        }
        *values.entry(value.to_owned()).or_default() += 1;
    }

    /// Add one request's count of a server-side tool use, or note its absence.
    pub fn count(&mut self, dimension: &'static str, value: Option<u64>) {
        let slot = match dimension {
            "web_search_requests" => &mut self.web_search_requests,
            "web_fetch_requests" => &mut self.web_fetch_requests,
            _ => return,
        };
        match value {
            Some(value) => *slot = Some(slot.unwrap_or(0).saturating_add(value)),
            None => *self.missing.entry(dimension).or_default() += 1,
        }
    }
}

/// The basis used for observed request accounting in one read. This is not a
/// claim about the harness's whole history: a bounded read can only choose
/// among the records it actually reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ObservationBasis {
    UsageRecord,
    TokenEventAdvance,
}

/// What an observation row represents. Rows are source observations; only
/// rows with `counted: true` contribute to the selected attribution basis.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ObservationClassification {
    Request,
    Repeat,
    Advance,
    LeadingUncounted,
    UnchangedTotal,
    ResetAdvance,
    QuotaOnly,
    Unattributed,
    Incomplete,
}

/// The model/effort request observations that a read could attribute, plus
/// the bounded evidence that prevented false precision.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UsageAttribution {
    pub basis: ObservationBasis,
    pub coverage: AccountingCoverage,
    pub observed: usize,
    pub counted: usize,
    pub attributed: usize,
    pub unattributed: usize,
    pub leading_uncounted: usize,
    pub resets: usize,
    /// Counted requests the cumulative recorded total never moved for: a
    /// Codex remote compaction, whose token count leaves the total where it
    /// was, or a request no token count followed before the next one's.
    /// The attributed and unattributed shares less these tokens are the
    /// recorded total's movement.
    pub outside_total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outside_total_tokens: Option<Tokens>,
    /// Per-counter coverage among the requests outside the total.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub outside_total_coverage: BTreeMap<String, MeasurementCoverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unattributed_tokens: Option<Tokens>,
    /// Per-counter coverage among the unattributed requests, so their sum is
    /// a known subtotal wherever a request did not record a counter.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub unattributed_coverage: BTreeMap<String, MeasurementCoverage>,
    /// The unattributed counters that are incompletely measured and why; the
    /// usage view fills it from their coverage and the attribution's scope.
    #[serde(skip_serializing_if = "MeasurementCompleteness::is_empty")]
    pub unattributed_completeness: MeasurementCompleteness,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub incomplete: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub bounds: Vec<String>,
}

/// What a recording consumed across every branch it retains. A harness that
/// rewinds by appending a new branch keeps the abandoned one, and its
/// requests were consumed whichever branch the conversation resumed on. The
/// session's own counters stay the active branch's; this figure counts each
/// consumption event the read reached once, keyed by its identity.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Consumption {
    /// `summed-requests` over `retained-branches`. Coverage is `session` when
    /// the read began at the recording's first byte and `read-window` when it
    /// kept a tail.
    pub accounting: Accounting,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Tokens>,
    /// Known cost subtotal, present only when at least one event is priced.
    /// Its measurement coverage qualifies missing and unpriced events;
    /// a numeric zero beside nonzero usage is unpriced.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    /// Pricing completeness among counted events. Assistant-message events
    /// establish request counts; every zero-written event is an observation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_coverage: Option<CostCoverage>,
    /// The consumption priced by a caller's price table.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_price_estimate: Option<ListPriceEstimate>,
    /// Each model's share of the counted events, by the model each assistant
    /// event names, which prices events on other branches than the active
    /// one by their own model.
    #[serde(skip)]
    pub served: Vec<ModelUsage>,
    /// The counted events, kept for price-table terms priced by the request
    /// at each event's own time.
    #[serde(skip)]
    pub request_uses: Option<crate::pricing::RequestUses>,
    /// Per-counter coverage among the counted events. Missing dimensions
    /// leave known subtotals, never complete measurements.
    pub measurement_coverage: BTreeMap<String, MeasurementCoverage>,
    /// The incompletely measured counters and why: their coverage, the read's
    /// reach, unreadable records, and stopped requests.
    #[serde(skip_serializing_if = "MeasurementCompleteness::is_empty")]
    pub measurement_completeness: MeasurementCompleteness,
    pub events: ConsumptionEvents,
    pub identity: ConsumptionIdentity,
    /// Why the figure is not a complete measurement of what it covers: records
    /// the read could not decode, and requests whose recorded usage stopped
    /// with them, and counters with missing or unpriced events. Empty with
    /// `session` coverage, the quantities are complete; cross-recording
    /// identity still depends on an established account namespace.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub incomplete: Vec<String>,
}

/// Coverage of one quantity among counted consumption events. The three
/// counts sum to `events.counted`; zero is measured only when it is priced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeasurementCoverage {
    pub measured: usize,
    pub missing: usize,
    pub unpriced: usize,
}

impl MeasurementCoverage {
    /// Whether any counter's coverage counted an event, measured or not.
    pub fn counted_any(coverage: &BTreeMap<String, Self>) -> bool {
        coverage
            .values()
            .any(|counter| counter.measured + counter.missing + counter.unpriced > 0)
    }
}

/// The consumption events behind a figure, by the branch that holds them.
/// `active_branch` plus `other_branches` is `counted`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ConsumptionEvents {
    pub counted: usize,
    pub active_branch: usize,
    pub other_branches: usize,
    /// Observations of an event already counted: the same entry recorded
    /// again, or another entry naming the same provider response. A repeat
    /// is a witness and adds nothing.
    pub repeats: usize,
}

/// How the counted events are identified, which decides how far a union
/// with another recording's events can be exact.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ConsumptionIdentity {
    /// Keyed by an observed (provider, response) identifier within this read.
    /// Equality across recordings requires an established account namespace.
    pub provider_response: usize,
    /// Pi does not establish the provider account namespace. Observed response
    /// identifiers alone cannot establish equality across recording sources.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_account_namespace: Option<String>,
    /// Keyed by the entry's identity within this recording alone; whether
    /// another recording holds the same event is unestablished.
    pub recording_entry: usize,
    /// Measured with no identity at all.
    pub unidentified: usize,
    /// The normalized parent session id derived from a fork's header. A
    /// fork copies its parent's entries, so events the two share are
    /// witnessed in both.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
    /// The header records a fork relationship but its parent id cannot be derived.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub fork_parent_unestablished: bool,
}

/// A native entry coordinate is local to the selected recording. Equality
/// across recordings requires a verified copy relation, not matching ids alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ConsumptionRecordingEntry {
    pub session_id: String,
    pub entry_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConsumptionKeyKind {
    ProviderResponse,
    RecordingEntry,
}

/// What one consumption event measured, on the terms a figure is measured:
/// the disjoint token categories, and the cost with its kind and coverage.
/// A category or the cost the event did not record is absent, never zero,
/// and `measurement_completeness` names it. The measurement carries no
/// recording locator.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ConsumptionEventMeasurement {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disjoint: Option<DisjointTokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    /// Present when the event's price is absent or written as a zero beside
    /// usage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_coverage: Option<CostCoverage>,
    /// The event's incompletely measured counters and categories, and why.
    #[serde(skip_serializing_if = "MeasurementCompleteness::is_empty")]
    pub measurement_completeness: MeasurementCompleteness,
}

/// An observed identity, with its recording coordinate where available.
/// Provider account equality is unestablished. `copy_of` witnesses a matching
/// consumption entry in the named fork source; `entry_digest` identifies the
/// normalized consumption facts used to verify that relation. `measurement`
/// is the event's own amounts, bounded and omitted with the key.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ConsumptionEventKey {
    pub kind: ConsumptionKeyKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_account_namespace: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recording_entry: Option<ConsumptionRecordingEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copy_of: Option<ConsumptionRecordingEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measurement: Option<ConsumptionEventMeasurement>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ConsumptionKeyOmissions {
    #[serde(skip_serializing_if = "is_zero")]
    pub row_cap: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub byte_budget: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub oversized_key: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub unidentified: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub private_or_invalid_identity: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub unavailable_source: usize,
}

/// Fixed coverage categories contain no native diagnostic or recording locator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConsumptionCopyCoverage {
    Session,
    ReadWindow,
    Unavailable,
    Unreadable,
    Unestablished,
}

/// A recent suffix of counted consumption identities with each event's own
/// measurement, separate from the figures that cover the whole read. Omitted
/// or unidentified keys, incomplete source reads, and unestablished account
/// equality prevent an exact cross-recording union unless separate copy
/// evidence establishes it; [`ConsumptionEventKeys::union`] applies that rule
/// to the keys and measurements of two selections.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ConsumptionEventKeys {
    /// The selected session's own id, absent when it is not a portable
    /// identifier, as a key's own coordinate is then omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The parent session id derived from a fork's header, where it names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
    /// The basis the keys' measurements are on: amounts of different bases
    /// never join one union.
    pub basis: AccountingBasis,
    /// The branches the keys and their figures cover: the active branch the
    /// session's own counters sum, or every retained branch its consumption
    /// sums. Selections of different branch domains never join one union.
    pub selection: crate::model::AccountingSelection,
    pub keys: Vec<ConsumptionEventKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed: Option<usize>,
    pub returned: usize,
    pub omissions: ConsumptionKeyOmissions,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<AccountingCoverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreadable_records: Option<usize>,
    /// Records the read reached that carry usage no reading counts as
    /// consumption, so the selection's consumption is unknown beyond its
    /// keys; absent when the read did not establish it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unrecognized_usage: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copy_coverage: Option<ConsumptionCopyCoverage>,
    #[serde(skip_serializing_if = "is_zero")]
    pub copy_conflicts: usize,
}

/// Recent event identities with their measurements, limited to 1..=10000 keys
/// and an 8 MiB serialized key budget. The figures that cover the whole read
/// remain independent of either output bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsumptionKeyOptions {
    pub limit: usize,
}

/// One raw Codex accounting observation. A row is not necessarily a request:
/// repeated modern records, unchanged legacy totals, and quota-only events are
/// retained as observations but do not become counted requests.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UsageObservation {
    pub record_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_ordinal: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_ref: Option<RecordRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    pub classification: ObservationClassification,
    pub counted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Tokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_token_usage: Option<Tokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_token_usage: Option<Tokens>,
    /// The row's own request counters, `usage` or else `last_token_usage`,
    /// in disjoint categories.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disjoint: Option<DisjointTokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limits: Option<RateLimits>,
}

/// Reasons a bounded recent observation suffix omitted rows. The three
/// counters are independent: a row can be evicted by the requested cap while
/// another is rejected by the serialized byte budget.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct UsageObservationOmissions {
    #[serde(skip_serializing_if = "is_zero")]
    pub row_cap: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub byte_budget: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub oversized_row: usize,
}

/// The opt-in observation suffix and the read-side coverage around it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UsageObservationSeries {
    pub rows: Vec<UsageObservation>,
    pub observed: usize,
    pub returned: usize,
    pub omissions: UsageObservationOmissions,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<ReadGap>,
    #[serde(skip_serializing_if = "is_zero")]
    pub gaps_omitted: usize,
}

/// Options for the core usage-observation entry point. The CLI maps
/// `--series` to this value; the core API does not depend on CLI arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsageObservationOptions {
    pub limit: usize,
}

/// Read options for the core usage entry point. Observation rows and event
/// keys are opt-in suffixes; ordinary usage retains neither ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsageOptions {
    pub full: bool,
    pub series: Option<UsageObservationOptions>,
    /// Reconcile the recorded total with the family's identified requests.
    pub reconcile: bool,
    pub event_keys: Option<ConsumptionKeyOptions>,
}

/// A backend's bounded, pinned observation result. The returned session owns
/// the same recorded totals and attribution facts as the rows, while the
/// optional ring contains only the requested suffix.
#[derive(Debug)]
pub struct UsageObservationResult {
    pub session: Session,
    pub series: UsageObservationSeries,
}

/// Normalized turns the bounded read reached, by role.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TurnCounts {
    pub user: usize,
    pub assistant: usize,
    pub tool: usize,
    pub reasoning: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub system: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub developer: usize,
    pub total: usize,
    pub coverage: TurnCoverage,
}

/// How much of the session the turn counts cover. A read that reached a bound
/// withholding turns counted only what it reached.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TurnCoverage {
    #[default]
    Session,
    ReadWindow,
}

/// The session identity a usage answer is about, without its transcript.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UsageSession {
    pub id: String,
    pub source: SourceDescriptor,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<SessionMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<Model>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_observation: Option<ModelObservationStatus>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_selections: Vec<crate::model::ModelSelectionSpan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch: Option<Launch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<std::path::PathBuf>,
}

/// One session's usage. `tokens`, `cost`, and `accounting` are the session's
/// own fields, with costs qualified against their tokens: a `recorded-total` is cumulative and a
/// `summed-requests` figure is a sum of per-request records, so either may be
/// added across sessions with compatible accounting, while `coverage` says how much of each session the
/// figure covers. `tokens` keeps the harness's own convention; `disjoint`
/// restates the same counters in categories that add across harnesses.
/// `requests` covers the requests the read identified, which need not be the
/// scope of a recorded total. Cost is only what a harness recorded, and
/// `rate_limits` is the provider's account-wide quota rather than this
/// session's spend.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UsageView {
    pub schema: &'static str,
    pub session: UsageSession,
    /// The requests the figure's read kept, for price-table terms priced by
    /// the request.
    #[serde(skip)]
    pub request_uses: Option<crate::pricing::RequestUses>,
    /// The billing the session's recording establishes.
    #[serde(skip)]
    pub billing: Option<crate::pricing::Billing>,
    /// The span this figure answers, for a figure of part of the session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SpanPlacement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accounting: Option<Accounting>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Tokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disjoint: Option<DisjointTokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_coverage: Option<CostCoverage>,
    /// The figure priced by a caller's price table, beside any cost the
    /// harness wrote.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_price_estimate: Option<ListPriceEstimate>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub measurement_coverage: BTreeMap<String, MeasurementCoverage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub measurement_incomplete: Vec<String>,
    #[serde(skip_serializing_if = "MeasurementCompleteness::is_empty")]
    pub measurement_completeness: MeasurementCompleteness,
    pub turns: TurnCounts,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limits: Option<RateLimits>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub durations_ms: Option<Durations>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by_model: Option<Vec<ModelUsage>>,
    /// The part of a recorded total its requests do not explain, per model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unexplained: Option<Unexplained>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribution: Option<UsageAttribution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests: Option<RequestDimensions>,
    #[serde(skip_serializing_if = "is_zero")]
    pub request_failures: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub unrecognized_usage: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumption: Option<Consumption>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_total: Option<RecordedUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series: Option<UsageObservationSeries>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconciliation: Option<crate::reconcile::Reconciliation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumption_event_keys: Option<ConsumptionEventKeys>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read: Option<ReadEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<TerminalObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_tail: Option<TextTailEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<ContentInventory>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Truncation::is_empty")]
    pub truncation: Truncation,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Project a read session into its usage answer. Nothing is added to the
/// session's counters and nothing is derived from another counter; the
/// projection reports what the read holds.
pub fn usage(transcript: &Transcript) -> UsageView {
    let mut tally = TurnTally::default();
    for turn in &transcript.turns {
        tally.add(turn);
    }
    tally.counts.coverage = turn_coverage(&transcript.truncation);
    project(
        &transcript.session,
        tally,
        ReadFacts {
            read: transcript.read.clone(),
            terminal: transcript.terminal.clone(),
            text_tail: transcript.text_tail.clone(),
            truncated: transcript.truncated,
            truncation: transcript.truncation.clone(),
            notes: transcript.notes.clone(),
        },
    )
}

/// Project a whole-recording read into its usage answer. `session` carries
/// the counters folded from every record, and `turns` every turn the read
/// streamed, so the counts cover the session.
pub fn streamed(session: &Session, mut turns: TurnTally, read: &StreamedTranscript) -> UsageView {
    let mut notes = skipped_records_note(read.skipped)
        .into_iter()
        .collect::<Vec<_>>();
    notes.extend(read.notes.iter().cloned());
    let truncation = Truncation {
        window: None,
        range: None,
        source: read.source_bounds.clone(),
    };
    turns.counts.coverage = turn_coverage(&truncation);
    project(
        session,
        turns,
        ReadFacts {
            read: Some(read.read_evidence(session.source.producer.clone())),
            terminal: read.terminal.clone(),
            text_tail: None,
            truncated: !truncation.is_empty(),
            truncation,
            notes,
        },
    )
}

/// Several spans of one session, answered in one read: a figure per span, the
/// remainder for counted requests no span holds, and the whole session in
/// the spans' accounting basis. Where no request is in two spans, the spans
/// and the remainder add up to `whole` per counter. `overlapped` counts the
/// requests more than one span holds, each counted in every span holding it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SpanUsage {
    pub schema: &'static str,
    pub spans: Vec<UsageView>,
    pub remainder: UsageView,
    pub whole: UsageView,
    #[serde(skip_serializing_if = "is_zero")]
    pub overlapped: usize,
}

/// Every request `read` counted, in recording order, as its backend's span
/// read places them, so a span read that replays `read` counts the same
/// requests under the same ordinals. Taken from the read itself, without
/// another pass. Present only for a read streamed with
/// [`StreamOptions::timeline`](crate::backend::StreamOptions), and absent
/// for one that counted none while it streamed, such as a pin rebuilt with
/// [`StreamedTranscript::frozen`], or that outgrew a bound, which
/// [`timeline_withheld`] names.
pub fn timeline(read: &StreamedTranscript) -> Option<&RequestTimeline> {
    read.requests.as_ref()
}

/// Why a read streamed for its timeline holds none: it counted more
/// requests, or handed over more timed turns, than a timeline keeps. A
/// timeline is withheld whole, never cut short.
pub fn timeline_withheld(read: &StreamedTranscript) -> Option<&'static str> {
    read.timeline_withheld
}

/// The working stretches of `read` at an idle threshold of `idle_ms`: its
/// timestamped turns, in the order the read handed them over, cut wherever a
/// gap exceeds the threshold, exactly as `stats --idle` cuts them. Each holds
/// the timed requests of [`timeline`] that fall in it; an untimed request
/// belongs to none. Taken from the read itself, without another pass, and
/// absent wherever [`timeline`] is.
pub fn stretches(read: &StreamedTranscript, idle_ms: i64) -> Option<Vec<Stretch>> {
    let timeline = timeline(read)?;
    let mut fold = StretchFold::new(idle_ms);
    for ts in &read.turn_times {
        fold.add(*ts);
    }
    Some(fold.finish(Some(timeline)))
}

/// Project a span read into its answer. `turns` and `read` describe the
/// whole read, which every figure repeats: a span places requests, not turns.
pub fn spans(figures: &SpanSessions, turns: &TurnTally, read: &StreamedTranscript) -> SpanUsage {
    let figure = |session: &Session, placement: Option<&SpanPlacement>| {
        let mut view = streamed(session, turns.clone(), read);
        view.span = placement.cloned();
        view.notes.extend(figures.notes.iter().cloned());
        view
    };
    SpanUsage {
        schema: SPANS_SCHEMA,
        spans: figures
            .spans
            .iter()
            .map(|(session, placement)| figure(session, Some(placement)))
            .collect(),
        remainder: figure(&figures.remainder.0, Some(&figures.remainder.1)),
        whole: figure(&figures.whole, None),
        overlapped: figures.overlapped,
    }
}

/// What a read established beside its turns, as a usage answer repeats it.
struct ReadFacts {
    read: Option<ReadEvidence>,
    terminal: Option<TerminalObservation>,
    text_tail: Option<TextTailEvidence>,
    truncated: bool,
    truncation: Truncation,
    notes: Vec<String>,
}

fn project(session: &Session, turns: TurnTally, facts: ReadFacts) -> UsageView {
    let mut detail = session.usage_detail.clone().unwrap_or_default();
    let session_wide = session.session_wide_reasons();
    let shared = session.shared_model_reasons();
    let scope = match &detail.attribution {
        Some(attribution) => Some(attribution.coverage),
        None => session
            .accounting
            .as_ref()
            .map(|accounting| accounting.coverage),
    };
    for model in detail.by_model.iter_mut().flatten() {
        model.qualify(scope, &shared);
    }
    if let Some(attribution) = &mut detail.attribution {
        attribution.unattributed_completeness = MeasurementCompleteness::assess(Measured {
            tokens: attribution.unattributed_tokens.as_ref(),
            coverage: Some(&attribution.unattributed_coverage),
            scope: Some(attribution.coverage),
            events: attribution.unattributed,
            ..Measured::default()
        });
        attribution.unattributed_completeness.merge(&session_wide);
    }
    if let Some(recorded) = &mut detail.recorded_total {
        for model in recorded.by_model.iter_mut().flatten() {
            model.qualify(Some(recorded.accounting.coverage), &shared);
        }
    }
    let mut notes = facts.notes;
    notes.extend(detail.accounting_notes);
    UsageView {
        schema: USAGE_SCHEMA,
        request_uses: detail.request_uses,
        billing: detail.billing,
        session: UsageSession {
            id: session.id.clone(),
            source: session.source.clone(),
            metadata: session.metadata.clone(),
            model: session.model.clone(),
            model_observation: session.model_observation.clone(),
            model_selections: session.model_selections.clone(),
            launch: session.launch,
            started_at: session.started_at,
            last_activity_at: session.last_activity_at,
            directory: session.directory.clone(),
        },
        span: None,
        accounting: session.accounting.clone(),
        tokens: session.tokens.clone(),
        disjoint: session.disjoint_tokens(),
        cost: session.estimated_cost(),
        cost_coverage: session.cost_coverage(),
        list_price_estimate: None,
        measurement_coverage: detail.measurement_coverage,
        measurement_incomplete: detail.measurement_incomplete,
        measurement_completeness: session.measurement_completeness(),
        turns: turns.counts,
        context_window: detail.context_window,
        rate_limits: detail.rate_limits,
        durations_ms: detail.durations_ms,
        by_model: detail.by_model,
        unexplained: detail.unexplained,
        attribution: detail.attribution,
        requests: detail.requests,
        request_failures: detail.request_failures,
        unrecognized_usage: detail.unrecognized_usage,
        consumption: detail.consumption,
        recorded_total: detail.recorded_total,
        series: None,
        reconciliation: None,
        consumption_event_keys: None,
        read: facts.read,
        terminal: facts.terminal,
        text_tail: facts.text_tail,
        content: turns.content.into_option(),
        truncated: facts.truncated,
        truncation: facts.truncation,
        notes,
    }
}

impl Session {
    /// Which of the session's counters are incompletely measured, and why:
    /// the single answer every figure derived from them asks.
    pub fn measurement_completeness(&self) -> MeasurementCompleteness {
        let detail = self.usage_detail.as_ref();
        let cost = self.estimated_cost();
        let cost_coverage = self.cost_coverage();
        let mut completeness = MeasurementCompleteness::assess(Measured {
            tokens: self.tokens.as_ref(),
            cost: cost.as_ref(),
            cost_coverage: cost_coverage.as_ref(),
            coverage: detail.map(|detail| &detail.measurement_coverage),
            scope: self
                .accounting
                .as_ref()
                .map(|accounting| accounting.coverage),
            events: detail
                .and_then(|detail| detail.requests.as_ref())
                .map_or(0, |requests| requests.requests),
        });
        if let Some(detail) = detail {
            completeness.merge(&detail.measurement_completeness);
        }
        if self.request_failures() > 0 {
            completeness.qualify_all(MeasurementReason::StoppedAttempt);
        }
        if self.unrecognized_usage() > 0 {
            completeness.qualify_all(MeasurementReason::UnrecognizedUsage);
        }
        completeness
    }

    /// Set the session's `list_price_estimate` to its counters priced under
    /// `table`, as its usage answer prices them; none when nothing could be
    /// priced.
    pub fn price(&mut self, table: &PriceTable) {
        self.list_price_estimate = self.list_price(table).and_then(EstimateSum::finish);
    }

    /// The session priced under `table`, as its usage answer prices it.
    /// Absent when no model is known to have served it.
    pub fn list_price(&self, table: &PriceTable) -> Option<EstimateSum> {
        let disjoint = self.disjoint_tokens();
        let detail = self.usage_detail.as_ref();
        let scope = match detail.and_then(|detail| detail.attribution.as_ref()) {
            Some(attribution) => Some(attribution.coverage),
            None => self
                .accounting
                .as_ref()
                .map(|accounting| accounting.coverage),
        };
        let shared = self.shared_model_reasons();
        let models = detail
            .and_then(|detail| detail.by_model.clone())
            .map(|mut models| {
                for model in &mut models {
                    model.qualify(scope, &shared);
                }
                models
            });
        let by_model = models.as_deref().or_else(|| {
            detail
                .and_then(|detail| detail.attribution.as_ref())
                .is_some_and(|attribution| {
                    attribution.counted > 0
                        && attribution.attributed == 0
                        && attribution.unattributed > 0
                })
                .then_some(&[][..])
        });
        PricedFigure {
            disjoint: disjoint.as_ref(),
            convention: None,
            model: self.model.as_ref(),
            selections: &self.model_selections,
            observation: self.model_observation.as_ref(),
            by_model,
            terms: crate::pricing::RequestTerms {
                requests: detail.and_then(|detail| detail.request_uses.as_ref()),
                billing: detail.and_then(|detail| detail.billing.as_ref()),
                from: self.started_at,
                to: self.last_activity_at,
            },
        }
        .estimate(table)
        .whole
    }

    /// The session's completeness as a member of a selection, where a
    /// counter it holds no amount for leaves the selection's sum a known
    /// subtotal.
    fn selected_measurement_completeness(&self) -> MeasurementCompleteness {
        let mut completeness = self.measurement_completeness();
        completeness.include_absent(self.tokens.as_ref(), self.estimated_cost().as_ref());
        completeness
    }

    /// Reasons that qualify every model's share, because the read could not
    /// place them on one model: the session-wide ones, and each reason the
    /// figure carries that describes the read rather than one model's
    /// events, such as a record the read could not decode.
    fn shared_model_reasons(&self) -> MeasurementCompleteness {
        let mut shared = self.session_wide_reasons();
        if let Some(detail) = &self.usage_detail {
            shared.merge(
                &detail
                    .measurement_completeness
                    .retaining(MeasurementReason::qualifies_every_share),
            );
        }
        let attribution = self
            .usage_detail
            .as_ref()
            .and_then(|detail| detail.attribution.as_ref());
        if attribution.is_some_and(|attribution| {
            attribution.unattributed > 0 || !attribution.incomplete.is_empty()
        }) {
            shared.qualify_all(MeasurementReason::IncompleteAttribution);
        }
        shared
    }

    /// The reasons no part of the session's usage can be spared: a failed
    /// request or unrecognized usage belongs to no established model, so any
    /// model's share and the unattributed share alike may lack it.
    fn session_wide_reasons(&self) -> MeasurementCompleteness {
        let mut reasons = MeasurementCompleteness::default();
        if self.request_failures() > 0 {
            reasons.qualify_all(MeasurementReason::StoppedAttempt);
        }
        if self.unrecognized_usage() > 0 {
            reasons.qualify_all(MeasurementReason::UnrecognizedUsage);
        }
        reasons
    }

    fn unrecognized_usage(&self) -> usize {
        self.usage_detail
            .as_ref()
            .map_or(0, |detail| detail.unrecognized_usage)
    }

    fn request_failures(&self) -> usize {
        self.usage_detail
            .as_ref()
            .map_or(0, |detail| detail.request_failures)
    }

    /// The session counters in disjoint categories, under its harness's
    /// convention. Absent when the session recorded no tokens or its harness
    /// has no established convention.
    pub fn disjoint_tokens(&self) -> Option<DisjointTokens> {
        let tokens = self.tokens.as_ref()?;
        let convention = TokenConvention::of(self.harness())?;
        let by_ttl = self
            .usage_detail
            .as_ref()
            .and_then(|detail| detail.cache_write_by_ttl.as_ref());
        let disjoint = DisjointTokens::from_native(tokens, convention, by_ttl);
        Some(disjoint.with_completeness(&self.measurement_completeness()))
    }
}

/// Turn counts and the content inventory, folded one turn at a time so a
/// streamed read never holds its turns.
#[derive(Clone, Debug, Default)]
pub struct TurnTally {
    counts: TurnCounts,
    content: ContentInventory,
}

impl TurnTally {
    pub fn add(&mut self, turn: &Turn) {
        match turn.role {
            Role::User => self.counts.user += 1,
            Role::Assistant => self.counts.assistant += 1,
            Role::Tool => self.counts.tool += 1,
            Role::Reasoning => self.counts.reasoning += 1,
            Role::System => self.counts.system += 1,
            Role::Developer => self.counts.developer += 1,
        }
        self.counts.total += 1;
        self.content.add(turn);
    }
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// Only a bound that withheld whole turns can shorten the count. Text cut
/// inside a turn the read did reach leaves the turn counted.
fn turn_coverage(truncation: &Truncation) -> TurnCoverage {
    let withheld_turns = truncation.source.iter().any(|bound| {
        matches!(
            bound,
            SourceBound::FileTail { .. }
                | SourceBound::RecordPage { .. }
                | SourceBound::InputCoverage { .. }
        )
    });
    if withheld_turns {
        TurnCoverage::ReadWindow
    } else {
        TurnCoverage::Session
    }
}

/// A dimension a usage summary groups sessions by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupBy {
    Harness,
    /// The model's id, without the variant that may qualify it.
    Model,
    /// The model's variant, which qualifies its id where a harness records
    /// one — a reasoning effort, a service tier.
    Variant,
    Directory,
    /// The session itself. Its value is the session's `<harness>:<id>`, since
    /// an id names a session only within one harness.
    Session,
    /// Whether a person or a program launched the session, as its recording
    /// states it.
    Launch,
    /// The session that launched or forked this one, followed to the first
    /// session that names no parent; a session that names none is its own.
    /// Its value is the root's `<harness>:<id>`, the form a launch marker
    /// names a session in.
    Parent,
}

/// A session as its harness and its native id, which together name it: ids
/// are unique only within one harness's store.
pub type SessionNode = (String, String);

/// Which session each selected session descends from: the end of the chain
/// of parents and fork origins its recordings name. A parent the store does
/// not hold ends the chain under its own harness and id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionRelations {
    roots: BTreeMap<SessionNode, SessionNode>,
}

impl SessionRelations {
    pub fn new(roots: BTreeMap<SessionNode, SessionNode>) -> Self {
        Self { roots }
    }

    /// The harness and id of the session `id` of `harness` groups under,
    /// itself when no chain names a parent.
    pub fn root_of<'a>(&'a self, harness: &'a str, id: &'a str) -> (&'a str, &'a str) {
        self.roots
            .get(&(harness.to_owned(), id.to_owned()))
            .map_or((harness, id), |(harness, id)| {
                (harness.as_str(), id.as_str())
            })
    }
}

impl GroupBy {
    /// The session's value for this dimension, absent when the session
    /// carries no such fact.
    #[cfg(test)]
    fn of(self, session: &Session) -> Option<String> {
        self.of_in(session, &SessionRelations::default())
    }

    pub(crate) fn of_in(self, session: &Session, relations: &SessionRelations) -> Option<String> {
        match self {
            Self::Session => Some(format!("{}:{}", session.harness(), session.id)),
            Self::Launch => session.launch.map(|launch| launch.as_str().to_owned()),
            Self::Parent => {
                let (harness, id) = relations.root_of(session.harness(), &session.id);
                Some(format!("{harness}:{id}"))
            }
            Self::Harness => Some(session.harness().to_owned()),
            Self::Model => session.model.as_ref().map(|model| model.id.clone()),
            Self::Variant => session
                .model
                .as_ref()
                .and_then(|model| model.variant.clone()),
            Self::Directory => session
                .directory
                .as_deref()
                .map(|path| path.display().to_string()),
        }
    }
}

/// What a group's sessions share. A dimension the grouping did not ask for,
/// and one the sessions did not record, are both absent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GroupKey {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    /// The id of the group's session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The harness whose session `session` is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch: Option<String>,
    /// The id of the session the group's chains of parents end at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// The harness whose session `parent` is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_harness: Option<String>,
}

/// How many sessions carried each counter. A sum says how much; this says
/// over how many sessions, so a total is read for what it covers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CountedSessions {
    pub input: usize,
    pub output: usize,
    pub reasoning: usize,
    pub cache_read: usize,
    pub cache_write: usize,
    pub cost: usize,
}

/// The sessions behind a sum, counted by the accounting of their counters.
/// A recorded total and a sum of per-request records are both addable; the
/// coverage of a summed figure says how much of its session it covers, and a
/// session with no counters at all contributes nothing but itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CoverageCounts {
    pub recorded_total: usize,
    pub summed_session: usize,
    pub summed_read_window: usize,
    pub since_reset: usize,
    pub no_accounting: usize,
}

/// Counters summed over a set of sessions. Every sum is over the sessions
/// that recorded it, and `counted` says how many those were; a counter no
/// session recorded is absent rather than zero. `tokens` sums native counters
/// and so is offered only within one harness's convention; `disjoint` is the
/// sum that adds across harnesses.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UsageTally {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub mixed_accounting: bool,
    #[serde(skip_serializing_if = "is_zero")]
    pub mixed_models: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub attribution_uncertain: usize,
    pub sessions: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Tokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disjoint: Option<DisjointSum>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_coverage: Option<CostCoverage>,
    /// The sessions' list-price estimates added where their disjoint
    /// categories add: within one accounting basis and coverage, and only
    /// where no overlap group's exact totals are withheld.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_price_estimate: Option<ListPriceEstimate>,
    /// Why a price table's estimate is not added here.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub list_price_withheld: Vec<EstimateWithheld>,
    /// The allowance the summed sessions spent, one entry per pool window a
    /// window read apportioned over them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowance: Vec<crate::allowance::Allowance>,
    pub coverage: CoverageCounts,
    pub counted: CountedSessions,
    /// The summed native counters some selected session measured
    /// incompletely or not at all, with every reason among them.
    #[serde(skip_serializing_if = "MeasurementCompleteness::is_empty")]
    pub measurement_completeness: MeasurementCompleteness,
    /// Per counter, the events the selected sessions' figures sum, by whether
    /// each recorded it. A session that carries no event coverage adds
    /// nothing here, and `counted` says how many sessions have an amount.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub measurement_coverage: BTreeMap<String, MeasurementCoverage>,
    /// Exact unions require established equality or disjointness of events.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub identity_unestablished: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity_bounds: Option<UsageIdentityBounds>,
    /// Each session's own figure, present where an overlap group's amounts
    /// are not simply the sessions' sum.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub session_figures: Vec<SessionUsageFigure>,
    /// How the figure knows its sessions share no events, and which sessions
    /// the recordings relate. Absent for a single session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlap: Option<UsageOverlap>,
    /// The sessions' parts of their recorded totals that no request
    /// explains, per model, added apart from `tokens` and `disjoint`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unexplained: Option<Unexplained>,
}

/// Why a summary withholds the list-price estimate of its sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum EstimateWithheld {
    /// The sessions' accounting bases or coverages differ, so their disjoint
    /// categories, and the estimates priced from them, do not add.
    MixedAccounting,
    /// An overlap group's exact totals are withheld.
    IdentityUnestablished,
    /// Related sessions were added by the exact union of their events, which
    /// names no model to price by.
    ExactUnion,
}

/// One session's measurement, with no recording locator or raw diagnostic.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SessionUsageFigure {
    pub id: String,
    pub harness: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accounting: Option<Accounting>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Tokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_coverage: Option<CostCoverage>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub measurement_coverage: BTreeMap<String, MeasurementCoverage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub measurement_incomplete: Vec<String>,
    #[serde(skip_serializing_if = "MeasurementCompleteness::is_empty")]
    pub measurement_completeness: MeasurementCompleteness,
    /// The session's figure priced by the summary's price table, as its own
    /// usage answer prices it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_price_estimate: Option<ListPriceEstimate>,
}

impl From<&Session> for SessionUsageFigure {
    fn from(session: &Session) -> Self {
        let detail = session.usage_detail.as_ref();
        Self {
            id: session.id.clone(),
            harness: session.harness().to_owned(),
            accounting: session.accounting.clone(),
            tokens: session.tokens.clone(),
            cost: session.estimated_cost(),
            cost_coverage: session.cost_coverage(),
            measurement_coverage: detail
                .map(|detail| detail.measurement_coverage.clone())
                .unwrap_or_default(),
            measurement_incomplete: detail
                .map(|detail| detail.measurement_incomplete.clone())
                .unwrap_or_default(),
            measurement_completeness: session.measurement_completeness(),
            list_price_estimate: None,
        }
    }
}

/// Bounds on comparable known measurements when sessions may share events.
/// Missing measurements leave the upper bound unestablished.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct QuantityBounds<T> {
    pub at_least: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at_most: Option<T>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct UsageIdentityBounds {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<QuantityBounds<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<QuantityBounds<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<QuantityBounds<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<QuantityBounds<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<QuantityBounds<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<QuantityBounds<f64>>,
}

/// Disjoint categories summed over a set of sessions, each converted from its
/// own harness's convention, which `conventions` names by harness. `sessions`
/// counts the sessions that recorded tokens. A category sums the sessions
/// with known category amounts. `measurement_completeness` gives each
/// category the reasons any selected session's category is incomplete,
/// including sessions with no token counters. `missing` counts those
/// sessions per category; `convention` names an unestablished mapping.
/// `total` requires complete measurement of all four summed categories in
/// every selected session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DisjointSum {
    pub conventions: BTreeMap<String, TokenConvention>,
    pub sessions: usize,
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
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub missing: BTreeMap<&'static str, usize>,
}

impl DisjointSum {
    fn add(&mut self, session: &Session) {
        if session.tokens.is_none() {
            self.qualify_every_category(MeasurementReason::MissingCounter);
            return;
        }
        self.sessions += 1;
        let Some(disjoint) = session.disjoint_tokens() else {
            *self.missing.entry("convention").or_default() += 1;
            self.qualify_every_category(MeasurementReason::Undetermined);
            return;
        };
        self.add_disjoint(session.harness(), &disjoint);
    }

    /// Add `disjoint`, one harness's categories, without counting a session.
    pub(crate) fn add_disjoint(&mut self, harness: &str, disjoint: &DisjointTokens) {
        self.conventions
            .insert(harness.to_owned(), disjoint.convention);
        for (total, value) in [
            (&mut self.uncached_input, disjoint.uncached_input),
            (&mut self.cache_read, disjoint.cache_read),
            (&mut self.output, disjoint.output),
            (&mut self.reasoning, disjoint.reasoning),
        ] {
            if let Some(value) = value {
                *total = Some(total.unwrap_or(0).saturating_add(value));
            }
        }
        if let Some(writes) = &disjoint.cache_write {
            self.cache_write.get_or_insert_default().add(writes);
        }
        self.measurement_completeness
            .merge(&disjoint.measurement_completeness);
        for name in &disjoint.missing {
            *self.missing.entry(name).or_default() += 1;
        }
    }

    /// A selected session that establishes no category leaves every
    /// category's sum a known subtotal.
    fn qualify_every_category(&mut self, reason: MeasurementReason) {
        for category in crate::measurement::CATEGORIES {
            self.measurement_completeness.qualify(category, reason);
            *self.missing.entry(category).or_default() += 1;
        }
    }

    pub(crate) fn finish(mut self) -> Option<Self> {
        if self.sessions == 0 {
            return None;
        }
        self.total = self
            .measurement_completeness
            .is_complete(&crate::model::SUMMED_CATEGORIES)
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
        Some(self)
    }
}

/// One group of sessions and what they spent.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UsageGroup {
    pub key: GroupKey,
    #[serde(flatten)]
    pub tally: UsageTally,
}

/// Sessions grouped by the requested dimensions, plus the tally over all of
/// them. Groups are ordered by their key values, ascending, in the order the
/// dimensions were requested; a group whose key value is absent sorts first.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UsageAggregate {
    pub groups: Vec<UsageGroup>,
    pub totals: UsageTally,
}

/// Group sessions by the requested dimensions and sum their recorded
/// counters. Nothing is inferred: a cost is only a recorded cost, a token
/// count is only a recorded token count, and neither is derived from the
/// other. Incompatible accounting withholds native sums and cross-basis
/// disjoint sums; `partitioned_aggregate` also returns compatible subtotals.
/// With no dimensions the whole set is one group under an empty key.
pub fn aggregate(sessions: &[Session], by: &[GroupBy]) -> UsageAggregate {
    partitioned_aggregate(sessions, by).0
}

/// The groups and totals as plain sums, before any accounting domain or
/// overlap withholds them.
#[cfg(test)]
fn unchecked_aggregate(sessions: &[Session], by: &[GroupBy]) -> UsageAggregate {
    let mut groups: BTreeMap<Vec<Option<String>>, Tally> = BTreeMap::new();
    let mut totals = Tally::default();
    for session in sessions {
        let key = by.iter().map(|dimension| dimension.of(session)).collect();
        groups.entry(key).or_default().add(session);
        totals.add(session);
    }
    UsageAggregate {
        groups: groups
            .into_iter()
            .map(|(values, tally)| UsageGroup {
                key: group_key(by, &values),
                tally: tally.finish(),
            })
            .collect(),
        totals: totals.finish(),
    }
}

pub(crate) fn group_key(by: &[GroupBy], values: &[Option<String>]) -> GroupKey {
    let mut key = GroupKey::default();
    for (dimension, value) in by.iter().zip(values) {
        let slot = match dimension {
            GroupBy::Harness => &mut key.harness,
            GroupBy::Model => &mut key.model,
            GroupBy::Variant => &mut key.variant,
            GroupBy::Directory => &mut key.directory,
            GroupBy::Launch => &mut key.launch,
            GroupBy::Session => {
                (key.session_harness, key.session) = harness_and_id(value.as_deref());
                continue;
            }
            GroupBy::Parent => {
                (key.parent_harness, key.parent) = harness_and_id(value.as_deref());
                continue;
            }
        };
        slot.clone_from(value);
    }
    key
}

/// The harness and id of a `<harness>:<id>` group value. A harness name holds
/// no colon, so the id is everything after the first.
fn harness_and_id(value: Option<&str>) -> (Option<String>, Option<String>) {
    value
        .and_then(|value| value.split_once(':'))
        .map(|(harness, id)| (harness.to_owned(), id.to_owned()))
        .unzip()
}

/// One counter being summed: the running total and how many sessions have
/// contributed to it.
#[derive(Clone, Copy, Default)]
struct Counter {
    total: u64,
    counted: usize,
}

impl Counter {
    fn add(&mut self, value: Option<u64>) {
        if let Some(value) = value {
            self.total = self.total.saturating_add(value);
            self.counted += 1;
        }
    }

    fn sum(self) -> Option<u64> {
        (self.counted > 0).then_some(self.total)
    }
}

#[derive(Clone, Default)]
struct Tally {
    measurement_completeness: MeasurementCompleteness,
    measurement_coverage: BTreeMap<String, MeasurementCoverage>,
    sessions: usize,
    disjoint: DisjointSum,
    input: Counter,
    output: Counter,
    reasoning: Counter,
    cache_read: Counter,
    cache_write: Counter,
    cost_usd: f64,
    cost_counted: usize,
    cost_coverage: Option<CostCoverage>,
    coverage: CoverageCounts,
    mixed_models: usize,
    attribution_uncertain: usize,
    /// The sessions' list-price estimates, where a price table was given.
    estimate: Option<EstimateSum>,
    /// Some sessions were added by an exact union of their events, which
    /// carries no model evidence to price by.
    unioned: bool,
    /// A unioned session carried unexplained recorded-total usage, which
    /// cannot be summed across overlapping recordings.
    unioned_unexplained: bool,
    /// Each added session's part of its recorded total that no request
    /// explains.
    unexplained: Vec<Unexplained>,
    /// Those parts priced session by session, keyed by whether the entry is
    /// placed and its model, where a price table was given.
    unexplained_estimates: BTreeMap<(bool, String), EstimateSum>,
}

impl Tally {
    /// Add the session's list-price estimate. A session with nothing priced
    /// leaves the sum qualified: its categories' own reasons, or no model
    /// known to have served it, or no counters at all.
    fn price(&mut self, session: &Session, table: &PriceTable) {
        let sum = self.estimate.get_or_insert_with(EstimateSum::default);
        match session.list_price(table) {
            Some(priced) => sum.merge(priced),
            None if session.tokens.is_none() => sum.qualify_all(MeasurementReason::MissingCounter),
            None if session.disjoint_tokens().is_none() => {
                sum.qualify_all(MeasurementReason::Undetermined)
            }
            None => sum.qualify_all(MeasurementReason::IncompleteAttribution),
        }
        // Each session's unexplained part is priced under its own billing
        // and times, as its own usage answer prices it, and the sums add.
        let detail = session.usage_detail.as_ref();
        if let (Some(unexplained), Some(convention)) = (
            detail.and_then(|detail| detail.unexplained.as_ref()),
            TokenConvention::of(session.harness()),
        ) {
            let terms = crate::pricing::RequestTerms {
                requests: None,
                billing: detail.and_then(|detail| detail.billing.as_ref()),
                from: session.started_at,
                to: session.last_activity_at,
            };
            let keys = unexplained
                .by_model
                .iter()
                .map(|entry| (true, entry.model.clone()))
                .chain(
                    unexplained
                        .unplaced
                        .iter()
                        .map(|entry| (false, entry.model.clone())),
                );
            for (key, sum) in keys.zip(crate::pricing::unexplained_sums(
                unexplained,
                convention,
                table,
                terms,
            )) {
                self.unexplained_estimates
                    .entry(key)
                    .or_default()
                    .merge(sum);
            }
        }
    }

    fn add(&mut self, session: &Session) {
        self.add_facts(session);
        if let Some(unexplained) = session
            .usage_detail
            .as_ref()
            .and_then(|detail| detail.unexplained.as_ref())
        {
            self.unexplained.push(unexplained.clone());
        }
        self.measurement_completeness
            .merge(&session.selected_measurement_completeness());
        for (counter, coverage) in session
            .usage_detail
            .iter()
            .flat_map(|detail| &detail.measurement_coverage)
        {
            let sum = self
                .measurement_coverage
                .entry(counter.clone())
                .or_default();
            sum.measured += coverage.measured;
            sum.missing += coverage.missing;
            sum.unpriced += coverage.unpriced;
        }
        if let Some(coverage) = session.cost_coverage() {
            self.add_cost_coverage(&coverage);
        }
        self.disjoint.add(session);
        if let Some(tokens) = &session.tokens {
            self.input.add(tokens.input);
            self.output.add(tokens.output);
            self.reasoning.add(tokens.reasoning);
            self.cache_read.add(tokens.cache_read);
            self.cache_write.add(tokens.cache_write);
        }
        if let Some(cost) = session.estimated_cost() {
            self.cost_usd += cost.usd;
            self.cost_counted += 1;
        }
    }

    /// Add sessions whose events overlap by their exact union: the union's
    /// disjoint categories, cost and the reasons its events are incompletely
    /// measured, and each session's own accounting and model facts. The sessions' native counters are not summed, because
    /// they count the shared events once per session.
    fn add_union<'a>(
        &mut self,
        sessions: impl Iterator<Item = &'a Session>,
        amounts: &ConsumptionAmounts,
    ) {
        let mut harness = None;
        let mut token_sessions = 0;
        let mut cost_sessions = 0;
        self.unioned = true;
        for session in sessions {
            self.add_facts(session);
            harness.get_or_insert(session.harness());
            if session.tokens.is_some() {
                token_sessions += 1;
            }
            if session.estimated_cost().is_some() {
                cost_sessions += 1;
            }
            if session
                .usage_detail
                .as_ref()
                .is_some_and(|detail| detail.unexplained.is_some())
            {
                self.unioned_unexplained = true;
            }
        }
        self.disjoint.sessions += if token_sessions > 0 {
            token_sessions
        } else {
            usize::from(amounts.events > 0)
        };
        self.measurement_completeness
            .merge(&amounts.measurement_completeness);
        if let Some(harness) = harness {
            self.disjoint.add_disjoint(harness, &amounts.disjoint);
        }
        if let Some(coverage) = &amounts.cost_coverage {
            self.add_cost_coverage(coverage);
        }
        if let Some(cost) = &amounts.cost {
            self.cost_usd += cost.usd;
            self.cost_counted += cost_sessions.max(1);
        }
    }

    fn add_cost_coverage(&mut self, coverage: &CostCoverage) {
        let total = self.cost_coverage.get_or_insert(CostCoverage {
            complete: true,
            ..CostCoverage::default()
        });
        total.complete &= coverage.complete;
        total.zero_written_requests += coverage.zero_written_requests;
        total.zero_written_observations += coverage.zero_written_observations;
    }

    /// What a session contributes to a selection whatever amounts are summed:
    /// that it was selected, how its counters are accounted, and its model
    /// observations.
    fn add_facts(&mut self, session: &Session) {
        self.sessions += 1;
        // Accounting is present exactly when a counter is, so its absence is
        // the session that recorded nothing to sum.
        match session
            .accounting
            .as_ref()
            .map(|accounting| accounting.basis)
        {
            None => self.coverage.no_accounting += 1,
            Some(AccountingBasis::RecordedTotal) => self.coverage.recorded_total += 1,
            Some(AccountingBasis::SummedRequests) => {
                match session
                    .accounting
                    .as_ref()
                    .map(|accounting| accounting.coverage)
                {
                    Some(AccountingCoverage::ReadWindow) => self.coverage.summed_read_window += 1,
                    _ => self.coverage.summed_session += 1,
                }
            }
        }
        if session
            .accounting
            .as_ref()
            .is_some_and(|accounting| accounting.coverage == AccountingCoverage::SinceReset)
        {
            self.coverage.since_reset += 1;
        }
        if let Some(status) = &session.model_observation {
            if status.mixed {
                self.mixed_models += 1;
            }
            if status.attribution_uncertain {
                self.attribution_uncertain += 1;
            }
        }
    }

    fn finish(self) -> UsageTally {
        let counted = CountedSessions {
            input: self.input.counted,
            output: self.output.counted,
            reasoning: self.reasoning.counted,
            cache_read: self.cache_read.counted,
            cache_write: self.cache_write.counted,
            cost: self.cost_counted,
        };
        let any_token_counted = counted.input
            + counted.output
            + counted.reasoning
            + counted.cache_read
            + counted.cache_write
            > 0;
        UsageTally {
            measurement_completeness: self.measurement_completeness,
            measurement_coverage: self.measurement_coverage,
            mixed_accounting: false,
            mixed_models: self.mixed_models,
            attribution_uncertain: self.attribution_uncertain,
            sessions: self.sessions,
            tokens: any_token_counted.then(|| Tokens {
                input: self.input.sum(),
                output: self.output.sum(),
                reasoning: self.reasoning.sum(),
                cache_read: self.cache_read.sum(),
                cache_write: self.cache_write.sum(),
            }),
            disjoint: self.disjoint.finish(),
            cost: (self.cost_counted > 0).then_some(Cost { usd: self.cost_usd }),
            cost_coverage: self.cost_coverage,
            coverage: self.coverage,
            counted,
            identity_unestablished: false,
            identity_bounds: None,
            session_figures: Vec::new(),
            overlap: None,
            allowance: Vec::new(),
            list_price_withheld: if self.unioned && self.estimate.is_some() {
                vec![EstimateWithheld::ExactUnion]
            } else {
                Vec::new()
            },
            list_price_estimate: self
                .estimate
                .filter(|_| !self.unioned)
                .and_then(EstimateSum::finish),
            unexplained: (!self.unioned_unexplained)
                .then(|| {
                    Unexplained::sum(&self.unexplained).map(|mut unexplained| {
                        let mut estimates = self.unexplained_estimates;
                        for (placed, entries) in [
                            (true, &mut unexplained.by_model),
                            (false, &mut unexplained.unplaced),
                        ] {
                            for entry in entries {
                                entry.list_price_estimate = estimates
                                    .remove(&(placed, entry.model.clone()))
                                    .and_then(EstimateSum::finish);
                            }
                        }
                        unexplained
                    })
                })
                .flatten(),
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use serde_json::{json, Value};

    use super::*;
    use crate::model::{
        AccountingBasis, AccountingCoverage, Session, SourceDescriptor, Turn, TurnKind,
    };

    pub(super) fn session() -> Session {
        let ts = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        Session {
            id: "fixture-session".to_owned(),
            source: SourceDescriptor::installed("fixture", "fixture-recording"),
            metadata: None,
            model: None,
            model_observation: None,
            model_selections: Vec::new(),
            launch: None,
            title: None,
            derived_title: None,
            derived_title_truncated: None,
            directory: None,
            started_at: Some(ts),
            last_activity_at: Some(ts),
            live: None,
            cost: None,
            tokens: None,
            accounting: None,
            start_uncertain: false,
            occurrence: None,
            usage_detail: None,
            list_price_estimate: None,
            t3: None,
        }
    }

    fn turn(role: Role) -> Turn {
        Turn {
            origin: None,
            text_truncated: None,
            text_chars: None,
            context_event: None,
            model: None,
            kind: role.kind().unwrap_or(TurnKind::Operator),
            role,
            text: "fixture".to_owned(),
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
        }
    }

    #[test]
    fn a_session_without_harness_detail_omits_every_optional_object() {
        let transcript = Transcript::new(
            session(),
            vec![turn(Role::User), turn(Role::Assistant)],
            Truncation::default(),
            None,
            Vec::new(),
        );
        let value = serde_json::to_value(usage(&transcript)).unwrap();

        assert_eq!(value["schema"], USAGE_SCHEMA);
        for absent in [
            "tokens",
            "cost",
            "cost_coverage",
            "disjoint",
            "accounting",
            "context_window",
            "rate_limits",
            "durations_ms",
            "by_model",
            "attribution",
            "requests",
            "request_failures",
            "unrecognized_usage",
            "consumption",
            "recorded_total",
            "reconciliation",
            "truncation",
            "notes",
        ] {
            assert!(value.get(absent).is_none(), "{absent} in {value}");
        }
        assert_eq!(
            value["turns"],
            json!({
                "user": 1,
                "assistant": 1,
                "tool": 0,
                "reasoning": 0,
                "total": 2,
                "coverage": "session"
            })
        );
    }

    #[test]
    fn the_view_repeats_the_sessions_counters_and_its_recorded_detail() {
        let mut session = session();
        session.tokens = Some(Tokens {
            input: Some(10),
            output: Some(20),
            reasoning: None,
            cache_read: None,
            cache_write: None,
        });
        session.cost = Some(Cost { usd: 1.5 });
        session.accounting = Some(Accounting {
            basis: AccountingBasis::RecordedTotal,
            coverage: AccountingCoverage::Session,
            selection: None,
        });
        session.usage_detail = Some(UsageDetail {
            context_window: Some(828_400),
            rate_limits: Some(RateLimits {
                primary: Some(RateWindow {
                    used_percent: json!(1.0),
                    window_minutes: Some(300),
                    resets_at: Some(Utc.timestamp_opt(1_788_512_962, 0).unwrap()),
                }),
                secondary: None,
                plan: Some("plus".to_owned()),
                credits: None,
                spend_control_reached: None,
                rate_limit_reached: None,
                rate_limit_reached_type: None,
                observed_at: None,
            }),
            durations_ms: Some(Durations {
                api: Some(1_000),
                api_without_retries: None,
                tool: None,
                total: Some(2_000),
            }),
            by_model: Some(vec![ModelUsage {
                list_price_estimate: None,
                cache_write_by_ttl: None,
                measurement_completeness: Default::default(),
                model: "fixture-model".to_owned(),
                variant: None,
                tokens: Some(Tokens {
                    input: Some(10),
                    output: Some(20),
                    reasoning: None,
                    cache_read: None,
                    cache_write: None,
                }),
                cost: Some(Cost { usd: 1.5 }),
                cost_coverage: None,
                request_count: None,
                measurement_coverage: std::collections::BTreeMap::new(),
                measurement_incomplete: Vec::new(),
            }]),
            attribution: None,
            cache_write_by_ttl: None,
            requests: None,
            cost_coverage: None,
            request_failures: 0,
            unrecognized_usage: 0,
            consumption: None,
            recorded_total: None,
            accounting_notes: Vec::new(),
            ..UsageDetail::default()
        });
        let transcript = Transcript::new(
            session,
            vec![turn(Role::Tool), turn(Role::Reasoning)],
            Truncation::default(),
            None,
            Vec::new(),
        );

        let value: Value = serde_json::to_value(usage(&transcript)).unwrap();
        assert_eq!(value["tokens"], json!({ "input": 10, "output": 20 }));
        assert_eq!(value["cost"]["usd"], 1.5);
        assert_eq!(value["cost"]["kind"], "harness-calculated-estimate");
        assert_eq!(value["cost"]["missing"], json!(["pricing_basis"]));
        assert!(value.get("disjoint").is_none(), "{value}");
        assert_eq!(
            value["accounting"],
            json!({ "basis": "recorded-total", "coverage": "session" })
        );
        assert_eq!(value["context_window"], 828_400);
        assert_eq!(
            value["rate_limits"],
            json!({
                "primary": {
                    "used_percent": 1.0,
                    "window_minutes": 300,
                    "resets_at": "2026-09-04T09:09:22Z"
                },
                "plan": "plus"
            })
        );
        assert_eq!(value["durations_ms"], json!({ "api": 1000, "total": 2000 }));
        assert_eq!(value["by_model"].as_array().unwrap().len(), 1);
        let model = &value["by_model"][0];
        assert_eq!(model["model"], "fixture-model");
        assert_eq!(model["tokens"], json!({ "input": 10, "output": 20 }));
        assert_eq!(model["cost"]["usd"], 1.5);
        assert_eq!(model["cost"]["kind"], "harness-calculated-estimate");
        assert_eq!(model["cost"]["missing"], json!(["pricing_basis"]));
        assert_eq!(value["turns"]["tool"], 1);
        assert_eq!(value["turns"]["reasoning"], 1);
    }

    #[test]
    fn a_bound_that_withheld_turns_makes_the_counts_a_read_window() {
        for (source, expected) in [
            (Vec::new(), "session"),
            (
                vec![SourceBound::FileTail { bytes: 4_194_304 }],
                "read-window",
            ),
            (
                vec![SourceBound::RecordPage {
                    records: 1_000,
                    of: "messages".to_owned(),
                }],
                "read-window",
            ),
            (
                vec![SourceBound::TurnText {
                    turns: 1,
                    chars: 4_000,
                }],
                "session",
            ),
        ] {
            let transcript = Transcript::new(
                session(),
                vec![turn(Role::User)],
                Truncation {
                    window: None,
                    range: None,
                    source,
                },
                None,
                Vec::new(),
            );
            let value = serde_json::to_value(usage(&transcript)).unwrap();
            assert_eq!(value["turns"]["coverage"], expected, "{value}");
        }
    }

    fn spender(
        harness: &str,
        model: Option<(&str, Option<&str>)>,
        tokens: Option<Tokens>,
        cost: Option<f64>,
        accounting: Option<(AccountingBasis, AccountingCoverage)>,
    ) -> Session {
        Session {
            source: SourceDescriptor::installed(harness, "fixture-recording"),
            model: model.map(|(id, variant)| Model {
                id: id.to_owned(),
                variant: variant.map(str::to_owned),
            }),
            model_observation: None,
            model_selections: Vec::new(),
            tokens,
            cost: cost.map(|usd| Cost { usd }),
            accounting: accounting.map(|(basis, coverage)| Accounting {
                basis,
                coverage,
                selection: None,
            }),
            ..session()
        }
    }

    fn tokens(input: Option<u64>, output: Option<u64>, reasoning: Option<u64>) -> Option<Tokens> {
        Some(Tokens {
            input,
            output,
            reasoning,
            cache_read: None,
            cache_write: None,
        })
    }

    pub(super) fn spenders() -> Vec<Session> {
        vec![
            spender(
                "codex",
                Some(("gpt-fixture", Some("high"))),
                tokens(Some(100), Some(10), Some(5)),
                Some(1.0),
                Some((AccountingBasis::RecordedTotal, AccountingCoverage::Session)),
            ),
            spender(
                "codex",
                Some(("gpt-fixture", Some("high"))),
                tokens(Some(200), Some(20), None),
                None,
                Some((
                    AccountingBasis::SummedRequests,
                    AccountingCoverage::ReadWindow,
                )),
            ),
            spender("codex", Some(("gpt-fixture", None)), None, None, None),
            spender(
                "claude",
                Some(("claude-fixture", None)),
                Some(Tokens {
                    input: None,
                    output: None,
                    reasoning: None,
                    cache_read: Some(7),
                    cache_write: None,
                }),
                Some(2.5),
                Some((AccountingBasis::SummedRequests, AccountingCoverage::Session)),
            ),
        ]
    }

    /// A sum is over the sessions that recorded the counter, and `counted`
    /// says how many those were, so a group of three sessions whose figure
    /// came from two is not read as three.
    #[test]
    fn a_group_sums_only_the_counters_its_sessions_recorded() {
        let aggregate = unchecked_aggregate(&spenders(), &[GroupBy::Harness, GroupBy::Model]);
        let value = serde_json::to_value(&aggregate).unwrap();

        let codex_native = json!({
            "input": ["missing-counter", "read-window"],
            "output": ["missing-counter", "read-window"],
            "reasoning": ["missing-counter", "read-window"],
            "cache_read": ["missing-counter", "read-window"],
            "cache_write": ["missing-counter", "read-window"],
            "cost": ["missing-price", "read-window"]
        });
        let codex_disjoint = json!({
            "uncached_input": ["missing-counter", "read-window"],
            "output": ["missing-counter", "read-window"],
            "reasoning": ["missing-counter", "read-window"],
            "cache_read": ["missing-counter", "read-window"],
            "cache_write": ["missing-counter", "read-window"]
        });
        assert_eq!(
            value["groups"],
            json!([
                {
                    "key": { "harness": "claude", "model": "claude-fixture" },
                    "sessions": 1,
                    "tokens": { "cache_read": 7 },
                    "measurement_completeness": {
                        "input": ["missing-counter"], "output": ["missing-counter"],
                        "reasoning": ["missing-counter"], "cache_write": ["missing-counter"]
                    },
                    "disjoint": {
                        "conventions": {
                            "claude": { "input": "excludes-cache", "output": "includes-reasoning" }
                        },
                        "sessions": 1,
                        "cache_read": 7,
                        "measurement_completeness": {
                            "uncached_input": ["missing-counter"], "output": ["missing-counter"],
                            "reasoning": ["missing-counter"], "cache_write": ["missing-counter"]
                        },
                        "missing": { "cache_write": 1, "output": 1, "reasoning": 1, "uncached_input": 1 }
                    },
                    "cost": { "usd": 2.5, "kind": "harness-calculated-estimate", "missing": ["pricing_basis"] },
                    "coverage": {
                        "recorded_total": 0,
                        "summed_session": 1,
                        "summed_read_window": 0,
                        "since_reset": 0,
                        "no_accounting": 0
                    },
                    "counted": {
                        "input": 0,
                        "output": 0,
                        "reasoning": 0,
                        "cache_read": 1,
                        "cache_write": 0,
                        "cost": 1
                    }
                },
                {
                    "key": { "harness": "codex", "model": "gpt-fixture" },
                    "sessions": 3,
                    "tokens": { "input": 300, "output": 30, "reasoning": 5 },
                    "measurement_completeness": codex_native,
                    "disjoint": {
                        "conventions": {
                            "codex": { "input": "includes-cache-read", "output": "includes-reasoning" }
                        },
                        "sessions": 2,
                        "output": 30,
                        "reasoning": 5,
                        "measurement_completeness": codex_disjoint,
                        "missing": { "cache_read": 3, "cache_write": 3, "output": 2, "reasoning": 2, "uncached_input": 3 }
                    },
                    "cost": { "usd": 1.0, "kind": "harness-calculated-estimate", "missing": ["pricing_basis"] },
                    "cost_coverage": { "complete": false, "zero_written_requests": 0, "zero_written_observations": 0 },
                    "coverage": {
                        "recorded_total": 1,
                        "summed_session": 0,
                        "summed_read_window": 1,
                        "since_reset": 0,
                        "no_accounting": 1
                    },
                    "counted": {
                        "input": 2,
                        "output": 2,
                        "reasoning": 1,
                        "cache_read": 0,
                        "cache_write": 0,
                        "cost": 1
                    }
                }
            ])
        );
        assert_eq!(
            value["totals"],
            json!({
                "sessions": 4,
                "measurement_completeness": codex_native,
                "tokens": { "input": 300, "output": 30, "reasoning": 5, "cache_read": 7 },
                "disjoint": {
                    "conventions": {
                        "claude": { "input": "excludes-cache", "output": "includes-reasoning" },
                        "codex": { "input": "includes-cache-read", "output": "includes-reasoning" }
                    },
                    "sessions": 3,
                    "cache_read": 7,
                    "output": 30,
                    "reasoning": 5,
                    "measurement_completeness": codex_disjoint,
                    "missing": {
                        "cache_read": 3,
                        "cache_write": 4,
                        "output": 3,
                        "reasoning": 3,
                        "uncached_input": 4
                    }
                },
                "cost": { "usd": 3.5, "kind": "harness-calculated-estimate", "missing": ["pricing_basis"] },
                "cost_coverage": { "complete": false, "zero_written_requests": 0, "zero_written_observations": 0 },
                "coverage": {
                    "recorded_total": 1,
                    "summed_session": 1,
                    "summed_read_window": 1,
                    "since_reset": 0,
                    "no_accounting": 1
                },
                "counted": {
                    "input": 2,
                    "output": 2,
                    "reasoning": 1,
                    "cache_read": 1,
                    "cache_write": 0,
                    "cost": 2
                }
            })
        );
    }

    /// A model without a variant is its own group, keyed by the absence
    /// rather than by an empty string, and a group whose sessions recorded
    /// nothing carries no counters at all.
    #[test]
    fn an_unrecorded_variant_keys_a_group_by_its_absence() {
        let aggregate = aggregate(&spenders()[..3], &[GroupBy::Variant]);
        let value = serde_json::to_value(&aggregate).unwrap();

        assert_eq!(value["groups"][0]["key"], json!({}));
        assert_eq!(value["groups"][0]["sessions"], 1);
        for absent in ["tokens", "cost"] {
            assert!(
                value["groups"][0].get(absent).is_none(),
                "{absent} in {value}"
            );
        }
        assert_eq!(value["groups"][0]["coverage"]["no_accounting"], 1);
        assert_eq!(value["groups"][1]["key"], json!({ "variant": "high" }));
        assert_eq!(value["groups"][1]["sessions"], 2);
        assert_eq!(value["groups"].as_array().unwrap().len(), 2);
    }

    /// Without a dimension the selection is one group, so a summary can be
    /// asked for a single total.
    #[test]
    fn no_dimension_leaves_one_group_over_the_whole_selection() {
        let aggregate = aggregate(&spenders(), &[]);
        assert_eq!(aggregate.groups.len(), 1);
        assert_eq!(aggregate.groups[0].key, GroupKey::default());
        assert_eq!(aggregate.groups[0].tally, aggregate.totals);
    }
}

/// A compatible accounting domain; missing counters remain absent within it.
#[derive(Debug, Serialize)]
pub struct AccountingPartition {
    pub harness: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accounting: Option<Accounting>,
    #[serde(flatten)]
    pub tally: UsageTally,
}

pub fn partitioned_aggregate(
    sessions: &[Session],
    by: &[GroupBy],
) -> (UsageAggregate, Vec<AccountingPartition>) {
    partitioned_aggregate_with(sessions, by, &Overlap::of(sessions, &mut |_| None))
}

/// As [`partitioned_aggregate`], relating the sessions by `overlap`, which
/// was computed over the same `sessions`.
pub fn partitioned_aggregate_with(
    sessions: &[Session],
    by: &[GroupBy],
    overlap: &Overlap,
) -> (UsageAggregate, Vec<AccountingPartition>) {
    partitioned_aggregate_priced(sessions, by, overlap, None)
}

/// As [`partitioned_aggregate_with`], adding each session's list-price
/// estimate under `prices` where one is given.
pub fn partitioned_aggregate_priced(
    sessions: &[Session],
    by: &[GroupBy],
    overlap: &Overlap,
    prices: Option<&PriceTable>,
) -> (UsageAggregate, Vec<AccountingPartition>) {
    partitioned_aggregate_related(sessions, by, overlap, prices, &SessionRelations::default())
}

/// As [`partitioned_aggregate_priced`], grouping `parent` by `relations`.
pub fn partitioned_aggregate_related(
    sessions: &[Session],
    by: &[GroupBy],
    overlap: &Overlap,
    prices: Option<&PriceTable>,
    relations: &SessionRelations,
) -> (UsageAggregate, Vec<AccountingPartition>) {
    let mut groups: BTreeMap<Vec<Option<String>>, Vec<usize>> = BTreeMap::new();
    let mut partitions: BTreeMap<(String, String), (Option<Accounting>, Vec<usize>)> =
        BTreeMap::new();
    for (index, session) in sessions.iter().enumerate() {
        groups
            .entry(
                by.iter()
                    .map(|dimension| dimension.of_in(session, relations))
                    .collect(),
            )
            .or_default()
            .push(index);
        partitions
            .entry(accounting_key(session))
            .or_insert_with(|| (session.accounting.clone(), Vec::new()))
            .1
            .push(index);
    }
    let everything = (0..sessions.len()).collect::<Vec<_>>();
    let aggregate = UsageAggregate {
        groups: groups
            .into_iter()
            .map(|(values, members)| UsageGroup {
                key: group_key(by, &values),
                tally: summarize(sessions, &members, overlap, prices),
            })
            .collect(),
        totals: summarize(sessions, &everything, overlap, prices),
    };
    let partitions = partitions
        .into_iter()
        .map(
            |((harness, _), (accounting, members))| AccountingPartition {
                harness,
                accounting,
                tally: summarize(sessions, &members, overlap, prices),
            },
        )
        .collect();
    (aggregate, partitions)
}

fn accounting_key(session: &Session) -> (String, String) {
    (
        session.harness().to_owned(),
        format!("{:?}", session.accounting),
    )
}

/// The figure of the sessions at `members`. Sessions the overlap relates
/// within the set are added as one unit: by their exact union where their
/// event keys establish it, and otherwise not at all, their exact totals
/// withheld and bounded.
fn summarize(
    sessions: &[Session],
    members: &[usize],
    overlap: &Overlap,
    prices: Option<&PriceTable>,
) -> UsageTally {
    let buckets = overlap.buckets(members);
    let bucketed = buckets
        .iter()
        .flat_map(|bucket| bucket.members.iter().copied())
        .collect::<std::collections::BTreeSet<_>>();
    let mut tally = Tally::default();
    let mut domains = Domains::default();
    let mut position = std::collections::BTreeMap::new();
    for index in members {
        let session = &sessions[*index];
        position.insert(
            *index,
            domains.add(session, &accounting_key(session), prices),
        );
        if !bucketed.contains(index) {
            tally.add(session);
            if let Some(table) = prices {
                tally.price(session, table);
            }
        }
    }
    for bucket in &buckets {
        let held = bucket.members.iter().map(|index| &sessions[*index]);
        match bucket.exact() {
            Some(amounts) => {
                tally.add_union(held, amounts);
                if prices.is_some() {
                    tally.estimate.get_or_insert_with(EstimateSum::default);
                }
            }
            None => held.for_each(|session| {
                tally.add(session);
                if let Some(table) = prices {
                    tally.price(session, table);
                }
            }),
        }
        domains.relate(
            bucket.members.iter().map(|index| position[index]).collect(),
            bucket.related(sessions),
            bucket.exact().is_some(),
        );
    }
    let mut tally = tally.finish();
    domains.apply(&mut tally);
    tally
}

fn withhold_estimate(tally: &mut UsageTally, reason: EstimateWithheld) {
    let had_estimate =
        tally.list_price_estimate.take().is_some() || !tally.list_price_withheld.is_empty();
    if had_estimate && !tally.list_price_withheld.contains(&reason) {
        tally.list_price_withheld.push(reason);
    }
}

/// The accounting domains one group's counters span. Native counters add
/// only within one harness and accounting; disjoint categories add across
/// harnesses but still only within one accounting basis and coverage.
#[derive(Default)]
struct Domains {
    native: std::collections::BTreeSet<(String, String)>,
    /// The domains of sessions that counted events and hold an accounting,
    /// with the basis each counts events on: events add only within one
    /// domain.
    covered: std::collections::BTreeMap<(String, String), AccountingBasis>,
    /// The harnesses of sessions that counted events and wrote no counter, so
    /// hold no accounting. Only a request sum counts events without writing
    /// an amount: a recorded total is one event that holds its counters.
    covered_unestablished: std::collections::BTreeSet<String>,
    accounting: std::collections::BTreeSet<String>,
    figures: Vec<SessionUsageFigure>,
    /// The overlap groups among the figures, as positions in `figures`.
    units: Vec<Vec<usize>>,
    related: Vec<RelatedSessions>,
    /// The sessions whose id check kept only a sample of their ids.
    sampled: Vec<String>,
    /// Some overlap group's exact totals are withheld.
    withheld: bool,
    /// Some overlap group was added by its exact union.
    unioned: bool,
}

impl Domains {
    /// Record `session`, answering the position of its figure.
    fn add(
        &mut self,
        session: &Session,
        key: &(String, String),
        prices: Option<&PriceTable>,
    ) -> usize {
        let mut figure = SessionUsageFigure::from(session);
        figure.list_price_estimate = prices
            .and_then(|table| session.list_price(table))
            .and_then(EstimateSum::finish);
        self.figures.push(figure);
        if session
            .usage_detail
            .as_ref()
            .and_then(|detail| detail.copy_evidence.as_ref())
            .is_some_and(CopyEvidence::sampled)
        {
            self.sampled.push(session.id.clone());
        }
        if session.tokens.is_some() || session.cost.is_some() {
            self.native.insert(key.clone());
        }
        if session
            .usage_detail
            .as_ref()
            .is_some_and(|detail| !detail.measurement_coverage.is_empty())
        {
            match &session.accounting {
                Some(accounting) => {
                    self.covered.insert(key.clone(), accounting.basis);
                }
                None => {
                    self.covered_unestablished
                        .insert(session.harness().to_owned());
                }
            }
        }
        if session.tokens.is_some() {
            self.accounting.insert(key.1.clone());
        }
        self.figures.len() - 1
    }

    fn relate(&mut self, unit: Vec<usize>, related: RelatedSessions, exact: bool) {
        self.units.push(unit);
        self.withheld |= !exact;
        self.unioned |= exact;
        self.related.push(related);
    }

    fn apply(self, tally: &mut UsageTally) {
        if self.withheld || self.unioned {
            tally.session_figures.clone_from(&self.figures);
        }
        if !self.events_share_a_domain() {
            tally.measurement_coverage.clear();
        }
        if self.native.len() > 1 {
            tally.tokens = None;
            tally.cost = None;
            tally.cost_coverage = None;
            tally.unexplained = None;
            tally.measurement_coverage.clear();
            tally.mixed_accounting = true;
        }
        if self.accounting.len() > 1 {
            tally.disjoint = None;
            tally.unexplained = None;
            withhold_estimate(tally, EstimateWithheld::MixedAccounting);
        }
        if self.unioned {
            // A union has only disjoint categories, so the native counters
            // that would sum the same sessions again are not offered.
            tally.tokens = None;
            tally.measurement_coverage.clear();
        }
        if self.withheld {
            tally.identity_unestablished = true;
            tally.identity_bounds = (self.native.len() == 1).then(|| self.bounds());
            tally.tokens = None;
            tally.cost = None;
            tally.disjoint = None;
            tally.unexplained = None;
            withhold_estimate(tally, EstimateWithheld::IdentityUnestablished);
            tally.measurement_coverage.clear();
        }
        if self.figures.len() > 1 {
            let disjoint = self.units().len() > 1;
            let sampled = if disjoint { self.sampled } else { Vec::new() };
            tally.overlap = Some(UsageOverlap {
                disjointness: disjoint.then_some(if sampled.is_empty() {
                    Disjointness::InferredFromAbsentCopyEvidence
                } else {
                    Disjointness::InferredFromSampledCopyEvidence
                }),
                sampled,
                related: self.related,
            });
        }
    }

    /// Whether every session that counted events counted them in one
    /// harness and accounting basis, so their events may be added.
    fn events_share_a_domain(&self) -> bool {
        let harnesses = self
            .covered
            .keys()
            .map(|(harness, _)| harness)
            .chain(&self.covered_unestablished)
            .collect::<std::collections::BTreeSet<_>>();
        self.covered.len() <= 1
            && harnesses.len() <= 1
            && self.covered.values().all(|basis| {
                self.covered_unestablished.is_empty() || *basis == AccountingBasis::SummedRequests
            })
    }

    /// The figures grouped into units that may share events: each overlap
    /// group, and every other session alone.
    fn units(&self) -> Vec<Vec<usize>> {
        let grouped = self
            .units
            .iter()
            .flatten()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        self.units
            .iter()
            .cloned()
            .chain(
                (0..self.figures.len())
                    .filter(|position| !grouped.contains(position))
                    .map(|position| vec![position]),
            )
            .collect()
    }

    /// Bounds on what the selection spent. A unit's sessions may share all
    /// their events, so it spends at least its largest member's amount and at
    /// most the sum; units share nothing, so they add.
    fn bounds(&self) -> UsageIdentityBounds {
        let units = self.units();
        let tokens = |name: &str, counter: fn(&Tokens) -> Option<u64>| {
            let values = self
                .figures
                .iter()
                .map(|figure| figure.tokens.as_ref().and_then(counter))
                .collect::<Vec<_>>();
            values.iter().flatten().next()?;
            let at_least = units
                .iter()
                .map(|unit| {
                    unit.iter()
                        .filter_map(|position| values[*position])
                        .max()
                        .unwrap_or(0)
                })
                .fold(0u64, u64::saturating_add);
            let complete = self
                .figures
                .iter()
                .zip(&values)
                .all(|(figure, value)| value.is_some() && figure.counter_complete(name));
            Some(QuantityBounds {
                at_least,
                at_most: complete.then(|| {
                    values
                        .iter()
                        .flatten()
                        .fold(0u64, |sum, v| sum.saturating_add(*v))
                }),
            })
        };
        let costs = self
            .figures
            .iter()
            .map(|figure| figure.cost.as_ref().map(|cost| cost.usd))
            .collect::<Vec<_>>();
        UsageIdentityBounds {
            input: tokens("input", |tokens| tokens.input),
            output: tokens("output", |tokens| tokens.output),
            reasoning: tokens("reasoning", |tokens| tokens.reasoning),
            cache_read: tokens("cache_read", |tokens| tokens.cache_read),
            cache_write: tokens("cache_write", |tokens| tokens.cache_write),
            cost: costs.iter().flatten().next().map(|_| QuantityBounds {
                at_least: units
                    .iter()
                    .map(|unit| {
                        unit.iter()
                            .filter_map(|position| costs[*position])
                            .reduce(f64::max)
                            .unwrap_or(0.0)
                    })
                    .sum(),
                at_most: self
                    .figures
                    .iter()
                    .all(|figure| figure.cost.is_some() && figure.counter_complete("cost"))
                    .then(|| costs.iter().flatten().sum()),
            }),
        }
    }
}

impl SessionUsageFigure {
    fn counter_complete(&self, counter: &str) -> bool {
        self.measurement_completeness.is_complete(&[counter])
    }
}

#[cfg(test)]
mod partition_tests {
    use serde_json::json;

    use super::*;
    use crate::model::{InputConvention, OutputConvention};

    fn native(
        input: u64,
        output: u64,
        reasoning: u64,
        cache_read: u64,
        cache_write: u64,
    ) -> Tokens {
        Tokens {
            input: Some(input),
            output: Some(output),
            reasoning: Some(reasoning),
            cache_read: Some(cache_read),
            cache_write: Some(cache_write),
        }
    }

    fn recorded(harness: &str, tokens: Tokens) -> Session {
        Session {
            source: SourceDescriptor::installed(harness, "fixture-recording"),
            tokens: Some(tokens),
            accounting: Some(Accounting {
                basis: AccountingBasis::RecordedTotal,
                coverage: AccountingCoverage::Session,
                selection: None,
            }),
            ..super::tests::session()
        }
    }

    /// Each harness's native counters land in the same four categories: Codex
    /// cache reads leave its input, OpenCode reasoning joins its output.
    #[test]
    fn each_convention_maps_onto_the_same_disjoint_categories() {
        let codex = DisjointTokens::from_native(
            &native(1_200, 300, 50, 1_000, 0),
            TokenConvention::of("codex").unwrap(),
            None,
        );
        assert_eq!(
            (codex.uncached_input, codex.output, codex.total),
            (Some(200), Some(300), Some(1_500))
        );
        let opencode = DisjointTokens::from_native(
            &native(3, 237, 53, 182_960, 1_122),
            TokenConvention::of("opencode").unwrap(),
            None,
        );
        assert_eq!(
            opencode.convention,
            TokenConvention {
                input: InputConvention::ExcludesCache,
                output: OutputConvention::ExcludesReasoning,
            }
        );
        assert_eq!(
            (opencode.output, opencode.reasoning, opencode.total),
            (Some(290), Some(53), Some(184_375))
        );
        assert_eq!(opencode.missing, vec!["cache_write_ttl"]);
    }

    /// A category the native counters do not determine is named, not filled
    /// in: Codex input with cache writes may or may not include them, and
    /// reasoning beyond its output contradicts the convention.
    #[test]
    fn an_undetermined_category_is_named_missing_and_withholds_the_total() {
        let codex = DisjointTokens::from_native(
            &native(1_200, 300, 400, 1_000, 10),
            TokenConvention::of("codex").unwrap(),
            None,
        );
        assert_eq!(codex.uncached_input, None);
        assert_eq!(codex.reasoning, None);
        assert_eq!(codex.total, None);
        assert_eq!(
            codex.missing,
            vec!["uncached_input", "cache_write_ttl", "reasoning"]
        );
        let unsplit = DisjointTokens::from_native(
            &native(1, 2, 0, 3, 40),
            TokenConvention::of("claude").unwrap(),
            Some(&CacheWrites {
                ephemeral_5m: Some(10),
                ephemeral_1h: Some(10),
                ttl_unrecorded: None,
            }),
        );
        assert_eq!(
            unsplit.cache_write,
            Some(CacheWrites {
                ttl_unrecorded: Some(40),
                ..CacheWrites::default()
            })
        );
    }

    /// A Claude and a Codex total have no raw input sum, but their disjoint
    /// categories add; sessions of different accounting add in neither form.
    #[test]
    fn disjoint_categories_add_across_harnesses_but_not_across_accounting() {
        let sessions = vec![
            recorded("claude", native(5, 65, 12, 2_300, 360)),
            recorded("codex", native(1_200, 300, 50, 1_000, 0)),
        ];
        let (aggregate, partitions) = partitioned_aggregate(&sessions, &[]);
        let totals = &aggregate.totals;
        assert!(totals.mixed_accounting);
        assert!(totals.tokens.is_none());
        let disjoint = totals.disjoint.as_ref().unwrap();
        assert_eq!(disjoint.sessions, 2);
        assert_eq!(disjoint.uncached_input, Some(205));
        assert_eq!(disjoint.cache_read, Some(3_300));
        assert_eq!(disjoint.output, Some(365));
        assert_eq!(disjoint.reasoning, Some(62));
        assert_eq!(disjoint.total, Some(5 + 2_300 + 360 + 65 + 1_500));
        assert_eq!(
            disjoint.conventions.keys().collect::<Vec<_>>(),
            ["claude", "codex"]
        );
        assert_eq!(partitions.len(), 2);

        let mut summed = sessions;
        summed[0].accounting = Some(Accounting {
            basis: AccountingBasis::SummedRequests,
            coverage: AccountingCoverage::Session,
            selection: None,
        });
        let (aggregate, partitions) = partitioned_aggregate(&summed, &[]);
        assert!(aggregate.totals.disjoint.is_none());
        assert!(partitions
            .iter()
            .all(|partition| partition.tally.disjoint.is_some()));
    }

    #[test]
    fn public_aggregate_refuses_cross_basis_disjoint_sums() {
        let mut sessions = vec![
            recorded("claude", native(5, 65, 12, 2_300, 360)),
            recorded("claude", native(5, 65, 12, 2_300, 360)),
        ];
        sessions[1].accounting.as_mut().unwrap().basis = AccountingBasis::SummedRequests;
        let result = aggregate(&sessions, &[GroupBy::Harness]);
        assert!(result.totals.mixed_accounting);
        assert!(result.totals.disjoint.is_none());
        assert!(result.groups[0].tally.disjoint.is_none());
        let (_, partitions) = partitioned_aggregate(&sessions, &[]);
        assert_eq!(partitions.len(), 2);
        assert!(partitions.iter().all(|part| part.tally.disjoint.is_some()));
    }

    #[test]
    fn aggregate_reports_incomplete_cost_and_the_zero_written_count() {
        let mut priced = recorded("claude", native(1, 2, 0, 0, 0));
        priced.cost = Some(Cost { usd: 0.5 });
        let mut unpriced = priced.clone();
        unpriced.cost = None;
        let value = serde_json::to_value(aggregate(&[priced, unpriced], &[])).unwrap();
        assert_eq!(value["totals"]["cost_coverage"]["complete"], false);
    }

    #[test]
    fn public_aggregates_classify_incoming_zero_cost_and_keep_priced_subtotals() {
        let mut zero = identified("pi", "origin", native(40, 60, 10, 12, 14));
        zero.cost = Some(Cost { usd: 0.0 });
        let alone = aggregate(&[zero.clone()], &[]);
        assert!(alone.totals.cost.is_none());
        let value = serde_json::to_value(&alone).unwrap();
        assert_eq!(value["totals"]["cost_coverage"]["complete"], false);
        assert_eq!(
            value["totals"]["cost_coverage"]["zero_written_observations"],
            1
        );
        assert_eq!(value["totals"]["counted"]["cost"], 0);
        let mut priced = forked_from(zero.clone(), "origin");
        priced.id = "fork".to_owned();
        priced.cost = Some(Cost { usd: 0.5 });
        let (mixed, partitions) = partitioned_aggregate(&[zero, priced], &[]);
        assert!(mixed.totals.cost.is_none());
        assert_eq!(
            mixed
                .totals
                .identity_bounds
                .as_ref()
                .unwrap()
                .cost
                .as_ref()
                .unwrap()
                .at_least,
            0.5
        );
        assert!(mixed
            .totals
            .identity_bounds
            .as_ref()
            .unwrap()
            .cost
            .as_ref()
            .unwrap()
            .at_most
            .is_none());
        assert_eq!(
            mixed.totals.session_figures[1].cost.as_ref().unwrap().usd,
            0.5
        );
        assert_eq!(mixed.totals.counted.cost, 1);
        let value = serde_json::to_value(&partitions).unwrap();
        assert_eq!(value[0]["cost_coverage"]["complete"], false);
        assert_eq!(value[0]["cost_coverage"]["zero_written_observations"], 1);
    }

    #[test]
    fn an_empty_group_does_not_shift_a_later_mixed_group() {
        let sessions = super::tests::spenders()[..3].to_vec();
        let (aggregate, _) = partitioned_aggregate(&sessions, &[GroupBy::Variant]);
        let empty_variant = &aggregate.groups[0];
        let high = &aggregate.groups[1];
        assert!(empty_variant.key.variant.is_none());
        assert!(!empty_variant.tally.mixed_accounting);
        assert_eq!(high.key.variant.as_deref(), Some("high"));
        assert!(high.tally.mixed_accounting);
        assert!(high.tally.tokens.is_none());
    }

    fn identified(harness: &str, id: &str, tokens: Tokens) -> Session {
        Session {
            id: id.to_owned(),
            ..recorded(harness, tokens)
        }
    }

    fn with_evidence(mut session: Session, edit: impl FnOnce(&mut CopyEvidence)) -> Session {
        let detail = session
            .usage_detail
            .get_or_insert_with(UsageDetail::default);
        edit(
            detail
                .copy_evidence
                .get_or_insert_with(CopyEvidence::default),
        );
        session
    }

    fn forked_from(session: Session, origin: &str) -> Session {
        with_evidence(session, |evidence| {
            evidence.origins = vec![origin.to_owned()]
        })
    }

    fn holding_request(session: Session, request: &str) -> Session {
        with_evidence(session, |evidence| evidence.request_ids.observe(request))
    }

    /// Every figure a selection reports: the total, its one group, and its
    /// one partition.
    fn figures(sessions: &[Session]) -> Vec<serde_json::Value> {
        let (aggregate, partitions) = partitioned_aggregate(sessions, &[GroupBy::Harness]);
        [
            &aggregate.totals,
            &aggregate.groups[0].tally,
            &partitions[0].tally,
        ]
        .into_iter()
        .map(|tally| serde_json::to_value(tally).unwrap())
        .collect()
    }

    fn assert_withheld(value: &serde_json::Value) {
        for absent in ["tokens", "cost", "disjoint"] {
            assert!(value.get(absent).is_none(), "{absent} in {value}");
        }
        assert_eq!(value["identity_unestablished"], true, "{value}");
    }

    /// A Codex fork names its origin in its header, so the two are one
    /// overlap group whatever their recorded amounts.
    #[test]
    fn a_codex_fork_and_its_origin_withhold_their_exact_union_with_bounds() {
        let origin = identified("codex", "origin", native(1_000, 100, 10, 400, 0));
        let fork = forked_from(
            identified("codex", "fork", native(1_300, 150, 20, 700, 0)),
            "origin",
        );
        for value in figures(&[origin, fork]) {
            assert_withheld(&value);
            assert_eq!(
                value["identity_bounds"]["input"],
                json!({"at_least": 1_300, "at_most": 2_300}),
                "{value}"
            );
            assert_eq!(value["session_figures"].as_array().unwrap().len(), 2);
            assert_eq!(
                value["overlap"]["related"],
                json!([{
                    "sessions": ["origin", "fork"],
                    "evidence": ["declared-fork"],
                    "union": "withheld",
                    "withheld": ["omitted-keys"],
                }]),
                "{value}"
            );
        }
    }

    /// A Claude fork keeps no field naming its origin; the request ids it
    /// copied are the evidence.
    #[test]
    fn claude_sessions_sharing_a_request_id_withhold_their_exact_union() {
        let first = holding_request(
            identified("claude", "first", native(5, 65, 12, 2_300, 360)),
            "req-shared",
        );
        let second = holding_request(
            identified("claude", "second", native(7, 80, 12, 2_400, 360)),
            "req-shared",
        );
        for value in figures(&[first, second]) {
            assert_withheld(&value);
            assert_eq!(
                value["identity_bounds"]["output"],
                json!({"at_least": 80, "at_most": 145}),
                "{value}"
            );
            assert_eq!(
                value["overlap"]["related"][0]["evidence"],
                json!(["shared-request-id"]),
                "{value}"
            );
        }
    }

    #[test]
    fn claude_sessions_sharing_a_message_uuid_are_related() {
        let share = |session: Session| {
            with_evidence(session, |evidence| evidence.message_uuids.observe("uuid-1"))
        };
        let first = share(identified("claude", "first", native(1, 2, 0, 3, 4)));
        let second = share(identified("claude", "second", native(1, 2, 0, 3, 4)));
        for value in figures(&[first, second]) {
            assert_withheld(&value);
            assert_eq!(
                value["overlap"]["related"][0]["evidence"],
                json!(["shared-message-uuid"]),
                "{value}"
            );
        }
    }

    /// Sessions no recording relates are added, and the figure says its
    /// disjointness is inferred from the absence of copy evidence.
    #[test]
    fn unrelated_sessions_are_summed_and_labelled_inferred() {
        for harness in ["claude", "pi", "codex", "opencode"] {
            let first = holding_request(
                identified(harness, "first", native(5, 65, 12, 2_300, 360)),
                "req-1",
            );
            let second = holding_request(
                identified(harness, "second", native(7, 80, 12, 2_400, 360)),
                "req-2",
            );
            for value in figures(&[first, second]) {
                assert_eq!(value["tokens"]["output"], 145, "{harness}: {value}");
                assert!(value.get("identity_unestablished").is_none(), "{value}");
                assert!(value.get("session_figures").is_none(), "{value}");
                assert_eq!(
                    value["overlap"],
                    json!({"disjointness": "inferred-from-absent-copy-evidence"}),
                    "{harness}: {value}"
                );
            }
        }
    }

    /// An id check that kept only a sample of a recording's ids is weaker
    /// than a complete one, and the figure names the recordings it applies to.
    #[test]
    fn a_sampled_id_check_names_its_sessions_in_the_disjointness_basis() {
        let long = with_evidence(
            identified("claude", "long", native(5, 65, 12, 2_300, 360)),
            |evidence| {
                for index in 0..crate::overlap::Witnesses::CAP * 2 {
                    evidence.request_ids.observe(&format!("req-{index}"));
                }
            },
        );
        let other = holding_request(
            identified("claude", "other", native(7, 80, 12, 2_400, 360)),
            "elsewhere",
        );
        for value in figures(&[long, other]) {
            assert_eq!(value["tokens"]["output"], 145, "{value}");
            assert_eq!(
                value["overlap"],
                json!({
                    "disjointness": "inferred-from-sampled-copy-evidence",
                    "sampled": ["long"],
                }),
                "{value}"
            );
        }
    }

    /// When every session is in one overlap group nothing was added as
    /// disjoint, so no disjointness is stated, sampled or not.
    #[test]
    fn a_figure_with_nothing_added_as_disjoint_states_no_disjointness() {
        let origin = with_evidence(
            identified("codex", "origin", native(1_000, 100, 10, 400, 0)),
            |evidence| {
                for index in 0..crate::overlap::Witnesses::CAP * 2 {
                    evidence.request_ids.observe(&format!("req-{index}"));
                }
            },
        );
        let fork = forked_from(
            identified("codex", "fork", native(1_300, 150, 20, 700, 0)),
            "origin",
        );
        for value in figures(&[origin, fork]) {
            assert_withheld(&value);
            assert!(value["overlap"].get("disjointness").is_none(), "{value}");
            assert!(value["overlap"].get("sampled").is_none(), "{value}");
        }
    }

    #[test]
    fn a_single_session_states_no_disjointness() {
        for value in figures(&[identified("pi", "only", native(1, 2, 0, 3, 4))]) {
            assert!(value.get("overlap").is_none(), "{value}");
            assert!(value.get("session_figures").is_none(), "{value}");
        }
    }

    /// The healthy session keeps its figure and its amount stays in the
    /// bounds; the group names the part that was withheld.
    #[test]
    fn a_healthy_session_beside_a_withheld_pair_keeps_its_figure() {
        let origin = identified("codex", "origin", native(1_000, 100, 10, 400, 0));
        let fork = forked_from(
            identified("codex", "fork", native(1_300, 150, 20, 700, 0)),
            "origin",
        );
        let healthy = identified("codex", "healthy", native(500, 50, 5, 100, 0));
        for value in figures(&[origin, healthy, fork]) {
            assert_withheld(&value);
            assert_eq!(
                value["identity_bounds"]["input"],
                json!({"at_least": 1_800, "at_most": 2_800}),
                "{value}"
            );
            let figures = value["session_figures"].as_array().unwrap();
            let healthy = figures.iter().find(|f| f["id"] == "healthy").unwrap();
            assert_eq!(healthy["tokens"]["input"], 500, "{value}");
            assert_eq!(
                value["overlap"]["related"][0]["sessions"],
                json!(["origin", "fork"]),
                "{value}"
            );
            assert_eq!(value["overlap"]["related"].as_array().unwrap().len(), 1);
        }
    }

    /// Relatedness is transitive: a fork of a fork shares the origin's
    /// history, and a union is computed for one parent and one fork.
    #[test]
    fn a_chain_of_forks_is_one_withheld_group() {
        let origin = identified("codex", "origin", native(100, 10, 0, 0, 0));
        let middle = forked_from(
            identified("codex", "middle", native(120, 12, 0, 0, 0)),
            "origin",
        );
        let last = forked_from(
            identified("codex", "last", native(140, 14, 0, 0, 0)),
            "middle",
        );
        for value in figures(&[origin, middle, last]) {
            assert_withheld(&value);
            assert_eq!(
                value["overlap"]["related"][0]["sessions"],
                json!(["origin", "middle", "last"]),
                "{value}"
            );
            assert_eq!(
                value["overlap"]["related"][0]["withheld"],
                json!(["more-than-two-selections"]),
                "{value}"
            );
        }
    }

    /// A recording that says it is a fork without naming an origin cannot be
    /// shown apart from any session of its harness.
    #[test]
    fn a_fork_with_an_unplaced_origin_is_related_to_its_harness() {
        let fork = with_evidence(
            identified("pi", "fork", native(100, 10, 0, 0, 0)),
            |evidence| evidence.origin_unplaced = true,
        );
        let peer = identified("pi", "peer", native(200, 20, 0, 0, 0));
        for value in figures(&[fork, peer]) {
            assert_withheld(&value);
            assert_eq!(
                value["overlap"]["related"][0]["evidence"],
                json!(["fork-origin-unplaced"]),
                "{value}"
            );
        }
    }

    /// An overlap group split by a grouping dimension has no related
    /// members within either group, but the selection's total still sees it.
    #[test]
    fn a_pair_split_across_groups_is_withheld_in_the_total() {
        let mut fork = forked_from(
            identified("codex", "fork", native(1_300, 150, 20, 700, 0)),
            "origin",
        );
        fork.model = Some(Model {
            id: "other".to_owned(),
            variant: None,
        });
        let origin = identified("codex", "origin", native(1_000, 100, 10, 400, 0));
        let aggregate = aggregate(&[origin, fork], &[GroupBy::Model]);
        assert!(aggregate.totals.identity_unestablished);
        assert!(aggregate.totals.tokens.is_none());
        assert!(aggregate
            .groups
            .iter()
            .all(|group| !group.tally.identity_unestablished && group.tally.tokens.is_some()));
    }

    fn unexplained_fixture(model: &str, tokens: Tokens) -> Unexplained {
        Unexplained {
            explained_by: Some(crate::unexplained::ExplainedBy::SessionRequests),
            by_model: vec![crate::unexplained::UnexplainedModel {
                model: model.to_owned(),
                tokens,
                list_price_estimate: None,
            }],
            placement: None,
            unplaced: Vec::new(),
            unplaced_reasons: Vec::new(),
        }
    }

    fn fixture_price_table() -> PriceTable {
        PriceTable::parse(
            r#"
schema = "tapes-price-table/1"
currency = "USD"

[[models]]
id = "claude-fixture"
effective = 2026-01-01
source = "fixture"
per_million = { uncached_input = 1.0, cache_read = 0.1, cache_write_5m = 1.25, cache_write_1h = 2.0, output = 5.0 }
"#,
        )
        .unwrap()
    }

    #[test]
    fn withheld_overlap_does_not_double_count_unexplained_usage() {
        let mut first = holding_request(
            identified("claude", "first", native(10, 20, 0, 30, 40)),
            "req-shared",
        );
        first.model = Some(Model {
            id: "claude-fixture".to_owned(),
            variant: None,
        });
        first
            .usage_detail
            .get_or_insert_with(UsageDetail::default)
            .unexplained = Some(unexplained_fixture(
            "claude-fixture",
            native(5, 10, 0, 15, 20),
        ));

        let mut second = first.clone();
        second.id = "second".to_owned();

        let table = fixture_price_table();
        let sessions = [first, second];
        let overlap = Overlap::of(&sessions, &mut |_| None);
        let (aggregate, partitions) =
            partitioned_aggregate_priced(&sessions, &[], &overlap, Some(&table));
        assert!(aggregate.totals.identity_unestablished);
        assert!(aggregate.totals.unexplained.is_none());
        assert!(aggregate.totals.list_price_estimate.is_none());
        assert_eq!(
            aggregate.totals.list_price_withheld,
            vec![EstimateWithheld::IdentityUnestablished]
        );
        assert!(partitions[0].tally.unexplained.is_none());
    }

    #[test]
    fn mixed_domains_withhold_unexplained_cost_coverage_and_retain_all_withhold_reasons() {
        let mut recorded_first = holding_request(
            identified("claude", "first", native(10, 20, 0, 30, 40)),
            "req-shared",
        );
        recorded_first.model = Some(Model {
            id: "claude-fixture".to_owned(),
            variant: None,
        });
        recorded_first.cost = Some(Cost { usd: 0.0 });
        recorded_first
            .usage_detail
            .get_or_insert_with(UsageDetail::default)
            .unexplained = Some(unexplained_fixture(
            "claude-fixture",
            native(5, 10, 0, 15, 20),
        ));

        let mut recorded_second = recorded_first.clone();
        recorded_second.id = "second".to_owned();

        let mut summed = identified("claude", "third", native(10, 20, 0, 30, 40));
        summed.model = Some(Model {
            id: "claude-fixture".to_owned(),
            variant: None,
        });
        summed.cost = Some(Cost { usd: 0.5 });
        summed.accounting.as_mut().unwrap().basis = AccountingBasis::SummedRequests;

        let table = fixture_price_table();
        let sessions = [recorded_first, recorded_second, summed];
        let overlap = Overlap::of(&sessions, &mut |_| None);
        let (aggregate, _) = partitioned_aggregate_priced(&sessions, &[], &overlap, Some(&table));
        assert!(aggregate.totals.mixed_accounting);
        assert!(aggregate.totals.cost.is_none());
        assert!(aggregate.totals.cost_coverage.is_none());
        assert!(aggregate.totals.unexplained.is_none());
        assert!(aggregate.totals.list_price_estimate.is_none());
        assert_eq!(
            aggregate.totals.list_price_withheld,
            vec![
                EstimateWithheld::MixedAccounting,
                EstimateWithheld::IdentityUnestablished,
            ]
        );
    }
}
