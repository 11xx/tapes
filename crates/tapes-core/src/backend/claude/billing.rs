use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use anyhow::Result;
use serde_json::Value;

use super::claude_model;
use super::lineage::{check_child_agent, ChildIdentity};
use crate::backend::{stream_jsonl, timestamp, ReadPin, TokenTotals};
use crate::measurement::{known_subtotal_notes, MeasurementReason};
use crate::model::{
    Accounting, AccountingBasis, AccountingCoverage, CacheWrites, Cost, CostCoverage, Model, Tokens,
};
use crate::reconcile::{FailureReason, FamilyLedger};
use crate::span::Placer;
use crate::usage::{
    Durations, MeasurementCoverage, ModelUsage, RecordedUsage, RequestDimensions, UsageDetail,
};

pub(super) fn newest_cost_state(values: &[Value]) -> Option<&Value> {
    values
        .iter()
        .rev()
        .find(|value| value["type"] == "cost-state")
}

/// The newest `cost-state` whose counters cover the recording's request sum.
/// A total below that sum cannot cover the requests read; its recorded
/// observation remains separate from the selected request accounting.
pub(super) fn covering_cost_state<'a>(
    cost_state: Option<&'a Value>,
    requests: Option<&Tokens>,
) -> Option<&'a Value> {
    cost_state.filter(|cost_state| {
        requests.is_none_or(|requests| covers(cost_state_tokens(cost_state), requests))
    })
}

/// Whether `total` counts at least as many input, output, and cache tokens as
/// `part`. Reasoning is left out: it is a share of output, and a `cost-state`
/// often records no thinking count at all.
fn covers(total: Option<Tokens>, part: &Tokens) -> bool {
    let kinds = |tokens: &Tokens| {
        [
            tokens.input,
            tokens.output,
            tokens.cache_read,
            tokens.cache_write,
        ]
        .map(|count| count.unwrap_or(0))
    };
    let total = total.as_ref().map_or([0; 4], kinds);
    total
        .iter()
        .zip(kinds(part))
        .all(|(total, part)| *total >= part)
}

/// A covering `cost-state` record is the session's cumulative total wherever
/// the read reached it. Without one, the counters are a sum over the requests
/// read.
pub(super) fn recorded_accounting(
    cost_state: Option<&Value>,
    requests: Option<Tokens>,
) -> (Option<Tokens>, Option<Cost>, AccountingBasis) {
    match cost_state {
        Some(cost_state) => (
            cost_state_tokens(cost_state),
            cost_state["totalCostUSD"]
                .as_f64()
                .and_then(|usd| Cost::from_written(usd, cost_state_tokens(cost_state).as_ref())),
            AccountingBasis::RecordedTotal,
        ),
        None => (requests, None, AccountingBasis::SummedRequests),
    }
}

/// What a request sum established beside its counters and dimensions.
pub(super) struct RequestFacts {
    pub(super) by_model: Option<Vec<ModelUsage>>,
    pub(super) failures: usize,
    pub(super) unrecognized_usage: usize,
    pub(super) placeholders: usize,
    pub(super) uses: crate::pricing::RequestUses,
    pub(super) billing: Option<crate::pricing::Billing>,
    /// The recorded totals and the requests between them, from a read that
    /// reached every record.
    pub(super) chain: Option<crate::unexplained::RecordedChain>,
    pub(super) timed: Option<Vec<crate::unexplained::TimedRequest>>,
}

/// `split` with what it leaves of `recorded` cache writes as written at no
/// recorded TTL, or none where it holds more than `recorded`.
fn split_within(split: CacheWrites, recorded: Option<u64>) -> Option<CacheWrites> {
    let recorded = recorded?;
    let known = split.total();
    let left = recorded.checked_sub(known)?;
    let mut split = split;
    if left > 0 {
        split.ttl_unrecorded = Some(split.ttl_unrecorded.unwrap_or(0) + left);
    }
    Some(split)
}

/// Selected accounting detail, with a set-aside cumulative state kept
/// separately. Request dimensions describe the requests read; their TTL
/// split, overall and by model, splits the session counters and each model's
/// share under either basis wherever it sums to their cache writes.
pub(super) fn claude_usage_detail(
    cost_state: Option<&Value>,
    requests: Option<RequestDimensions>,
    request_coverage: BTreeMap<String, MeasurementCoverage>,
    facts: RequestFacts,
    basis: AccountingBasis,
    selected_tokens: Option<&Tokens>,
) -> Option<UsageDetail> {
    // A request of unknown consumption counts with its counters missing, so
    // a recording holding one holds consumption of its own.
    let counted_requests = MeasurementCoverage::counted_any(&request_coverage);
    let RequestFacts {
        by_model,
        failures,
        unrecognized_usage,
        placeholders,
        uses,
        billing,
        chain,
        timed,
    } = facts;
    let mut detail = if basis == AccountingBasis::RecordedTotal {
        cost_state.map(cost_state_detail).unwrap_or_default()
    } else {
        UsageDetail::default()
    };
    // The counters count the requests read, or the models a recorded total
    // sums.
    detail.measurement_coverage = match (basis, cost_state) {
        (AccountingBasis::RecordedTotal, Some(cost_state)) => {
            cost_state_totals(cost_state).finish_covered().1
        }
        _ => request_coverage,
    };
    detail.measurement_incomplete = known_subtotal_notes(&detail.measurement_coverage);
    if basis == AccountingBasis::SummedRequests {
        if let Some(value) = cost_state {
            let recorded = recorded_usage(value);
            detail.accounting_notes.push(format!(
                "Newest recorded cost-state total {} was set aside because its counters are below or omit the request sum {}; accounting uses summed-requests. Its dollar facts remain separate in recorded_total.",
                serde_json::to_string(&recorded.tokens).unwrap_or_default(),
                serde_json::to_string(&selected_tokens).unwrap_or_default(),
            ));
            detail.recorded_total = Some(recorded);
        }
        detail.by_model = by_model;
        detail.cache_write_by_ttl = requests.as_ref().map(|requests| requests.cache_write);
    } else {
        // The requests a total covers split the cache writes they explain by
        // their recorded TTLs; what the total holds beyond them is written
        // at no recorded TTL.
        let covered = chain
            .as_ref()
            .map(crate::unexplained::RecordedChain::covered);
        let mut session_split = detail.by_model.as_ref().map(|_| CacheWrites::default());
        for model in detail.by_model.iter_mut().flatten() {
            let split = match &covered {
                Some(covered) => covered.get(&model.model).map(|spent| spent.writes),
                None => by_model
                    .iter()
                    .flatten()
                    .filter(|share| share.model == model.model)
                    .filter_map(|share| share.cache_write_by_ttl)
                    .reduce(|mut sum, writes| {
                        sum.add(&writes);
                        sum
                    }),
            };
            let recorded = model.tokens.as_ref().and_then(|tokens| tokens.cache_write);
            model.cache_write_by_ttl = split.and_then(|split| split_within(split, recorded));
            if let Some(sum) = &mut session_split {
                match (model.cache_write_by_ttl, recorded) {
                    (Some(split), _) => sum.add(&split),
                    (None, Some(recorded)) => sum.add(&CacheWrites {
                        ttl_unrecorded: Some(recorded),
                        ..CacheWrites::default()
                    }),
                    (None, None) => {}
                }
            }
        }
        detail.cache_write_by_ttl =
            session_split.or_else(|| requests.as_ref().map(|requests| requests.cache_write));
        detail.unexplained = chain.as_ref().and_then(|chain| chain.accrual(None).whole());
    }
    detail.recorded_chain = chain;
    detail.timed_requests = timed;
    match placeholders {
        0 => {}
        count if selected_tokens.is_none() && !counted_requests && failures == 0 => {
            detail.accounting_notes.push(format!(
                "{count} assistant records stand in for requests without being any (no request \
                 id, every usage counter written as zero), as a delegated run's mirror rows are written; the \
                 recording holds no consumption of its own, and its work's consumption is in that \
                 work's own recording."
            ));
        }
        count => detail.accounting_notes.push(format!(
            "{count} assistant records stand in for requests without being any (no request id, \
             every usage counter written as zero); they count as no requests."
        )),
    }
    detail.requests = requests;
    detail.request_failures = failures;
    detail.unrecognized_usage = unrecognized_usage;
    detail.request_uses = Some(uses).filter(|uses| !uses.is_empty());
    detail.billing = billing;
    detail.into_option()
}

fn recorded_usage(value: &Value) -> RecordedUsage {
    let tokens = cost_state_tokens(value);
    let detail = cost_state_detail(value);
    RecordedUsage {
        accounting: Accounting {
            basis: AccountingBasis::RecordedTotal,
            coverage: AccountingCoverage::Session,
            selection: None,
        },
        cost: value["totalCostUSD"]
            .as_f64()
            .and_then(|usd| Cost::from_written(usd, tokens.as_ref())),
        written_cost_usd: value["totalCostUSD"].as_f64(),
        tokens,
        cost_coverage: detail.cost_coverage,
        by_model: detail.by_model,
    }
}

/// The durations and the per-model split a `cost-state` records beside its
/// totals. The durations are milliseconds of wall clock; the split names each
/// model the session spent on, ordered by model id so one recording reads the
/// same way twice.
fn cost_state_detail(value: &Value) -> UsageDetail {
    let milliseconds = |name: &str| value[name].as_u64();
    let durations = Durations {
        api: milliseconds("totalAPIDuration"),
        api_without_retries: milliseconds("totalAPIDurationWithoutRetries"),
        tool: milliseconds("totalToolDuration"),
        total: milliseconds("totalDuration"),
    };
    let by_model = value["modelUsage"].as_object().map(|models| {
        let mut usage = models
            .iter()
            .map(|(model, usage)| ModelUsage {
                list_price_estimate: None,
                cache_write_by_ttl: None,
                measurement_completeness: Default::default(),
                model: model.clone(),
                variant: None,
                tokens: model_usage_tokens(usage),
                cost: usage["costUSD"]
                    .as_f64()
                    .and_then(|usd| Cost::from_written(usd, model_usage_tokens(usage).as_ref())),
                cost_coverage: CostCoverage::written(
                    usage["costUSD"].as_f64(),
                    model_usage_tokens(usage).as_ref(),
                ),
                request_count: None,
                measurement_coverage: std::collections::BTreeMap::new(),
                measurement_incomplete: Vec::new(),
            })
            .collect::<Vec<_>>();
        usage.sort_by(|left, right| left.model.cmp(&right.model));
        usage
    });
    let mut cost_coverage = CostCoverage::written(
        value["totalCostUSD"].as_f64(),
        cost_state_tokens(value).as_ref(),
    );
    if let Some(models) = &by_model {
        for coverage in models
            .iter()
            .filter_map(|model| model.cost_coverage.as_ref())
        {
            let total = cost_coverage.get_or_insert_with(CostCoverage::default);
            total.zero_written_observations += coverage.zero_written_observations;
        }
    }
    UsageDetail {
        context_window: None,
        rate_limits: None,
        durations_ms: (!durations.is_empty()).then_some(durations),
        by_model: by_model.filter(|usage| !usage.is_empty()),
        cost_coverage,
        ..UsageDetail::default()
    }
}

fn model_usage_tokens(usage: &Value) -> Option<Tokens> {
    let mut totals = TokenTotals::default();
    totals.add(
        usage["inputTokens"].as_u64(),
        usage["outputTokens"].as_u64(),
        usage["thinkingTokens"].as_u64(),
        usage["cacheReadInputTokens"].as_u64(),
        usage["cacheCreationInputTokens"].as_u64(),
    );
    totals.finish()
}

fn cost_state_tokens(value: &Value) -> Option<Tokens> {
    cost_state_totals(value).finish()
}

/// A cost-state's counters summed over the models it names.
fn cost_state_totals(value: &Value) -> TokenTotals {
    let mut totals = TokenTotals::default();
    if let Some(model_usage) = value["modelUsage"].as_object() {
        for usage in model_usage.values() {
            totals.add(
                usage.get("inputTokens").and_then(Value::as_u64),
                usage.get("outputTokens").and_then(Value::as_u64),
                usage.get("thinkingTokens").and_then(Value::as_u64),
                usage.get("cacheReadInputTokens").and_then(Value::as_u64),
                usage
                    .get("cacheCreationInputTokens")
                    .and_then(Value::as_u64),
            );
        }
    }
    totals
}

/// A cost-state's counters per model, as a chain mark holds them.
fn cost_state_counts(value: &Value) -> BTreeMap<String, crate::unexplained::Counts> {
    value["modelUsage"]
        .as_object()
        .map(|models| {
            models
                .iter()
                .filter_map(|(model, usage)| {
                    let tokens = model_usage_tokens(usage)?;
                    Some((model.clone(), crate::unexplained::Counts::of(&tokens)))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn claude_request_tokens(values: &[Value]) -> RequestUsage {
    let mut requests = RequestTokens::default();
    for value in values {
        requests.add(value);
    }
    requests.finish()
}

/// Per-request usage summed once per request id, since Claude repeats a
/// request's usage on every record the response spans. A response streamed
/// into several records can carry a partial count before its final one, so a
/// request counts the witness that dominates the others; of two witnesses
/// neither of which dominates, the first stands. The same requests'
/// price dimensions retain compatible observations independently of that
/// token selection. Absence erases no observed value; a TTL split applies
/// only to its recorded cache-write count, and incompatible dimensions are
/// qualified separately. `answeredWithoutRequest` contributes no request.
#[derive(Default)]
pub(super) struct RequestTokens {
    requests: BTreeMap<String, RequestWitness>,
    unkeyed: TokenTotals,
    /// Requests without a request id, by the model each names, with their
    /// cache writes by TTL.
    unkeyed_by_model: BTreeMap<(String, Option<String>), (TokenTotals, usize, CacheWrites)>,
    dimensions: RequestDimensions,
    failures: usize,
    unrecognized_usage: usize,
    /// Assistant records that stand in for a request without being one.
    placeholders: usize,
    /// Requests without a request id, kept for pricing as they are read.
    unkeyed_uses: crate::pricing::RequestUses,
    billing: ClaudeBilling,
    /// The recorded totals and the requests written between them.
    chain: crate::unexplained::ChainBuilder,
    /// Each request in time, kept only for a child recording, whose parent's
    /// family read places them against its totals.
    timed: Option<Vec<crate::unexplained::TimedRequest>>,
}

/// The OAuth beta Claude Code sends on every request of a subscription
/// sign-in, and never with an API key.
const OAUTH_BETA: &str = "oauth-2025-04-20";

/// What a Claude recording says about its billing: whether its recorded
/// API requests carried the OAuth beta, and a plan quota a refused request
/// named.
#[derive(Default)]
struct ClaudeBilling {
    oauth: bool,
    without_oauth: bool,
    quota: Option<String>,
}

impl ClaudeBilling {
    fn observe(&mut self, value: &Value) {
        if value["type"] == "api-request" {
            if let Some(betas) = value["params"]["betas"].as_array() {
                if betas.iter().any(|beta| beta == OAUTH_BETA) {
                    self.oauth = true;
                } else {
                    self.without_oauth = true;
                }
            }
        }
        if self.quota.is_none() {
            self.quota = value["quotaLimits"]["rateLimitType"]
                .as_str()
                .filter(|kind| kind.len() <= 32)
                .map(str::to_owned);
        }
    }

    /// A subscription sign-in sends the OAuth beta and has plan quotas, the
    /// `claude-subscription` plan; an API key sends requests without it, the
    /// `anthropic-api` plan. Both, or neither, establish nothing.
    fn finish(self) -> Option<crate::pricing::Billing> {
        use crate::pricing::Billing;
        let (plan, billing) = match (self.oauth, self.without_oauth, self.quota) {
            (true, false, _) => (
                "claude-subscription",
                Billing::subscription(format!(
                    "claude api-request carries the `{OAUTH_BETA}` beta"
                )),
            ),
            (false, false, Some(quota)) => (
                "claude-subscription",
                Billing::subscription(format!(
                    "claude quotaLimits refusal names the `{quota}` plan quota"
                )),
            ),
            (false, true, None) => (
                "anthropic-api",
                Billing::api(format!(
                    "claude api-request without the `{OAUTH_BETA}` beta"
                )),
            ),
            _ => return None,
        };
        Some(billing.with_plan(plan))
    }
}

struct RequestWitness {
    tokens: Tokens,
    /// When the request's first record was written.
    at: Option<chrono::DateTime<chrono::Utc>>,
    /// How many recorded totals preceded the request's first record.
    epoch: usize,
    /// The model the request's first record names.
    model: Option<Model>,
    dimensions: RequestDimensions,
    ttl_witnesses: BTreeMap<u64, Option<CacheWrites>>,
    tool_envelope: [Option<u64>; 2],
}

const MAX_TTL_WITNESSES: usize = 16;
const TOOL_DIMENSIONS: [&str; 2] = ["web_search_requests", "web_fetch_requests"];

impl RequestWitness {
    fn new(
        tokens: Tokens,
        at: Option<chrono::DateTime<chrono::Utc>>,
        epoch: usize,
        model: Option<Model>,
        dimensions: RequestDimensions,
    ) -> Self {
        let mut witness = Self {
            tokens,
            at,
            epoch,
            model,
            dimensions,
            ttl_witnesses: BTreeMap::new(),
            tool_envelope: [None; 2],
        };
        witness.remember_ttl(witness.dimensions.cache_write);
        witness.tool_envelope = witness.tools();
        witness
    }

    fn tools(&self) -> [Option<u64>; 2] {
        [
            self.dimensions.web_search_requests,
            self.dimensions.web_fetch_requests,
        ]
    }

    fn remember_ttl(&mut self, split: CacheWrites) {
        if split.ephemeral_5m.is_none() || split.ephemeral_1h.is_none() {
            return;
        }
        let count = split.total();
        if let Some(held) = self.ttl_witnesses.get_mut(&count) {
            if *held != Some(split) {
                *held = None;
            }
        } else if self.ttl_witnesses.len() < MAX_TTL_WITNESSES {
            self.ttl_witnesses.insert(count, Some(split));
        } else {
            self.dimensions.omitted_values += 1;
        }
    }

    fn retain_tools(&mut self, incoming: &RequestDimensions) {
        let held = self.tools();
        let fresh = [incoming.web_search_requests, incoming.web_fetch_requests];
        let values = [fresh[0].or(held[0]), fresh[1].or(held[1])];
        let conflicting = TOOL_DIMENSIONS
            .iter()
            .any(|name| self.dimensions.conflicting.contains_key(name));
        let dominates = |left: [Option<u64>; 2], right: [Option<u64>; 2]| {
            left.into_iter()
                .zip(right)
                .all(|(left, right)| match (left, right) {
                    (_, None) => true,
                    (Some(left), Some(right)) => left >= right,
                    _ => false,
                })
        };
        if dominates(values, self.tool_envelope)
            && (!conflicting || dominates(fresh, self.tool_envelope))
        {
            self.dimensions.web_search_requests = values[0];
            self.dimensions.web_fetch_requests = values[1];
            for name in TOOL_DIMENSIONS {
                self.dimensions.conflicting.remove(name);
            }
        } else if !dominates(held, values) {
            for (index, name) in TOOL_DIMENSIONS.iter().enumerate() {
                if held[index] != values[index] {
                    self.dimensions.conflicting.insert(name, 1);
                }
            }
        }
        for (bound, value) in self.tool_envelope.iter_mut().zip(values) {
            if let Some(value) = value {
                *bound = Some(bound.unwrap_or(0).max(value));
            }
        }
    }

    fn observe(&mut self, tokens: Tokens, dimensions: RequestDimensions) {
        self.remember_ttl(dimensions.cache_write);
        self.retain_tools(&dimensions);
        self.dimensions.requests = self.dimensions.requests.max(dimensions.requests);
        self.dimensions.omitted_values += dimensions.omitted_values;
        for (name, held, incoming) in [
            (
                "service_tier",
                &mut self.dimensions.service_tier,
                dimensions.service_tier,
            ),
            ("speed", &mut self.dimensions.speed, dimensions.speed),
            (
                "inference_geo",
                &mut self.dimensions.inference_geo,
                dimensions.inference_geo,
            ),
        ] {
            if self.dimensions.conflicting.contains_key(name) {
                continue;
            }
            if !incoming.is_empty() {
                if held.is_empty() {
                    *held = incoming;
                } else if *held != incoming {
                    held.clear();
                    self.dimensions.conflicting.insert(name, 1);
                }
            }
        }
        if tokens.dominates(&self.tokens) {
            self.tokens = tokens;
        }
    }

    fn finish(mut self) -> (Tokens, RequestDimensions) {
        if self.dimensions.requests == 0 {
            return (self.tokens, self.dimensions);
        }
        for (name, missing) in [
            ("service_tier", self.dimensions.service_tier.is_empty()),
            ("speed", self.dimensions.speed.is_empty()),
            ("inference_geo", self.dimensions.inference_geo.is_empty()),
            (
                "web_search_requests",
                self.dimensions.web_search_requests.is_none(),
            ),
            (
                "web_fetch_requests",
                self.dimensions.web_fetch_requests.is_none(),
            ),
        ] {
            self.dimensions.missing.remove(name);
            if missing && !self.dimensions.conflicting.contains_key(name) {
                self.dimensions.missing.insert(name, 1);
            }
        }
        for (name, value) in [
            (
                "web_search_requests",
                &mut self.dimensions.web_search_requests,
            ),
            (
                "web_fetch_requests",
                &mut self.dimensions.web_fetch_requests,
            ),
        ] {
            if self.dimensions.conflicting.contains_key(name) {
                *value = None;
            }
        }
        self.dimensions.missing.remove("cache_write_ttl");
        self.dimensions.cache_write = match self.tokens.cache_write {
            Some(count) => match self.ttl_witnesses.get(&count) {
                Some(Some(split)) => *split,
                held => {
                    if held.is_some() {
                        self.dimensions.conflicting.insert("cache_write_ttl", 1);
                    } else if count > 0 {
                        self.dimensions.missing.insert("cache_write_ttl", 1);
                    }
                    CacheWrites {
                        ttl_unrecorded: Some(count),
                        ..CacheWrites::default()
                    }
                }
            },
            None => CacheWrites::default(),
        };
        (self.tokens, self.dimensions)
    }
}

/// What the requests a read reached sum to, and what they recorded beside it.
pub(super) struct RequestUsage {
    pub(super) tokens: Option<Tokens>,
    pub(super) coverage: BTreeMap<String, MeasurementCoverage>,
    pub(super) dimensions: Option<RequestDimensions>,
    /// Each model's share of the sum, by the model each request names.
    pub(super) by_model: Option<Vec<ModelUsage>>,
    pub(super) failures: usize,
    pub(super) unrecognized_usage: usize,
    pub(super) placeholders: usize,
    /// Each counted request, kept for price-table terms priced by the
    /// request.
    pub(super) uses: crate::pricing::RequestUses,
    pub(super) billing: Option<crate::pricing::Billing>,
    /// The recorded totals the read reached, with the requests between them.
    pub(super) chain: Option<crate::unexplained::RecordedChain>,
    /// Each request in time, where the read kept them.
    pub(super) timed: Option<Vec<crate::unexplained::TimedRequest>>,
}

impl RequestTokens {
    /// A fold that keeps each request in time, as a child recording's
    /// family read needs.
    pub(super) fn timed() -> Self {
        Self {
            timed: Some(Vec::new()),
            ..Self::default()
        }
    }

    /// Keep one request in time, while the bound allows: past it the read
    /// keeps none.
    fn keep_timed(&mut self, request: crate::unexplained::TimedRequest) {
        if let Some(timed) = &mut self.timed {
            if timed.len() < crate::unexplained::MAX_FAMILY_REQUESTS {
                timed.push(request);
            } else {
                self.timed = None;
            }
        }
    }

    pub(super) fn finish(mut self) -> RequestUsage {
        let mut totals = self.unkeyed;
        let mut by_model = self.unkeyed_by_model;
        let mut dimensions = self.dimensions;
        let mut uses = self.unkeyed_uses;
        let convention = crate::model::TokenConvention::of("claude");
        let mut chain = self.chain;
        let mut timed = self.timed.take();
        for (request_id, witness) in self.requests {
            let model = witness.model.clone();
            let at = witness.at;
            let epoch = witness.epoch;
            let (tokens, request_dimensions) = witness.finish();
            let request_writes = request_dimensions.cache_write;
            if let Some(model) = &model {
                let counts = crate::unexplained::Counts::of(&tokens);
                chain.explain(
                    epoch,
                    &model.id,
                    crate::unexplained::Spent {
                        counts,
                        writes: request_writes,
                    },
                );
                if let Some(kept) = &mut timed {
                    if kept.len() < crate::unexplained::MAX_FAMILY_REQUESTS {
                        kept.push(crate::unexplained::TimedRequest {
                            id: Some(request_id),
                            at,
                            model: model.id.clone(),
                            counts,
                        });
                    } else {
                        timed = None;
                    }
                }
            }
            match convention {
                Some(convention) => {
                    let disjoint = crate::model::DisjointTokens::from_native(
                        &tokens,
                        convention,
                        Some(&request_writes),
                    );
                    uses.push(at, model.as_ref(), &disjoint);
                }
                None => uses.discard(),
            }
            dimensions.add(request_dimensions);
            totals.add(
                tokens.input,
                tokens.output,
                tokens.reasoning,
                tokens.cache_read,
                tokens.cache_write,
            );
            if let Some(model) = model {
                let (share, requests, writes) =
                    by_model.entry((model.id, model.variant)).or_default();
                share.add(
                    tokens.input,
                    tokens.output,
                    tokens.reasoning,
                    tokens.cache_read,
                    tokens.cache_write,
                );
                *requests += 1;
                writes.add(&request_writes);
            }
        }
        let (tokens, coverage) = totals.finish_covered();
        let by_model = by_model
            .into_iter()
            .map(|((model, variant), (share, requests, writes))| {
                let (tokens, measurement_coverage) = share.finish_covered();
                ModelUsage {
                    list_price_estimate: None,
                    cache_write_by_ttl: Some(writes),
                    measurement_completeness: Default::default(),
                    model,
                    variant,
                    tokens,
                    cost: None,
                    cost_coverage: None,
                    request_count: Some(requests),
                    measurement_incomplete: known_subtotal_notes(&measurement_coverage),
                    measurement_coverage,
                }
            })
            .collect::<Vec<_>>();
        RequestUsage {
            tokens,
            coverage,
            by_model: (!by_model.is_empty()).then_some(by_model),
            failures: self.failures,
            unrecognized_usage: self.unrecognized_usage,
            placeholders: self.placeholders,
            dimensions: (dimensions.requests > 0).then_some(dimensions),
            uses,
            billing: self.billing.finish(),
            chain: chain.finish(),
            timed,
        }
    }

    pub(super) fn add(&mut self, value: &Value) {
        self.chain.stamp(timestamp(&value["timestamp"]));
        if value["type"] == "cost-state" {
            self.chain
                .mark(value["startTime"].as_i64(), cost_state_counts(value));
            return;
        }
        self.billing.observe(value);
        if claude_unread_usage(value) {
            self.unrecognized_usage += 1;
            return;
        }
        let Some(record) = classify_assistant_record(value) else {
            return;
        };
        let usage = match record {
            AssistantRecord::Failed => {
                self.failures += 1;
                return;
            }
            AssistantRecord::SyntheticNonError | AssistantRecord::AnsweredWithoutRequest => {
                return;
            }
            AssistantRecord::Placeholder => {
                self.placeholders += 1;
                return;
            }
            AssistantRecord::Request(usage) => usage,
        };
        let tokens = usage.map_or(
            Tokens {
                input: None,
                output: None,
                reasoning: None,
                cache_read: None,
                cache_write: None,
            },
            request_usage_tokens,
        );
        let mut dimensions = RequestDimensions::default();
        if let Some(usage) = usage {
            request_dimensions(&mut dimensions, usage);
        }
        match value["requestId"].as_str() {
            Some(request_id) => match self.requests.get_mut(request_id) {
                Some(held) => {
                    held.observe(tokens, dimensions);
                    return;
                }
                None => {
                    self.requests.insert(
                        request_id.to_owned(),
                        RequestWitness::new(
                            tokens,
                            timestamp(&value["timestamp"]),
                            self.chain.epoch(),
                            claude_model(value),
                            dimensions,
                        ),
                    );
                    return;
                }
            },
            None => {
                match crate::model::TokenConvention::of("claude") {
                    Some(convention) => {
                        let disjoint = crate::model::DisjointTokens::from_native(
                            &tokens,
                            convention,
                            Some(&dimensions.cache_write),
                        );
                        self.unkeyed_uses.push(
                            timestamp(&value["timestamp"]),
                            claude_model(value).as_ref(),
                            &disjoint,
                        );
                    }
                    None => self.unkeyed_uses.discard(),
                }
                self.unkeyed.add(
                    tokens.input,
                    tokens.output,
                    tokens.reasoning,
                    tokens.cache_read,
                    tokens.cache_write,
                );
                if let Some(model) = claude_model(value) {
                    let counts = crate::unexplained::Counts::of(&tokens);
                    let epoch = self.chain.epoch();
                    self.chain.explain(
                        epoch,
                        &model.id,
                        crate::unexplained::Spent {
                            counts,
                            writes: dimensions.cache_write,
                        },
                    );
                    self.keep_timed(crate::unexplained::TimedRequest {
                        id: None,
                        at: timestamp(&value["timestamp"]),
                        model: model.id.clone(),
                        counts,
                    });
                    let (share, requests, writes) = self
                        .unkeyed_by_model
                        .entry((model.id, model.variant))
                        .or_default();
                    share.add(
                        tokens.input,
                        tokens.output,
                        tokens.reasoning,
                        tokens.cache_read,
                        tokens.cache_write,
                    );
                    *requests += 1;
                    writes.add(&dimensions.cache_write);
                }
            }
        }
        self.dimensions.add(dimensions);
    }
}

/// The requests of a Claude recording, placed one record at a time: a
/// request id counts once, at its first record, and every later record of
/// it joins the figures that hold it. The span read and the transcript read
/// count requests through here.
#[derive(Default)]
pub(super) struct ClaudeRequests {
    placed: HashMap<String, Vec<usize>>,
}

impl ClaudeRequests {
    /// The figures a record joins, or nothing when it is no request, failed
    /// attempt or unread usage. A cost-state is a running total, not a
    /// request.
    pub(super) fn place(&mut self, value: &Value, placer: &mut Placer) -> Option<Vec<usize>> {
        if value["type"] == "cost-state" {
            return None;
        }
        let at = timestamp(&value["timestamp"]);
        Some(match span_item(value) {
            SpanItem::Request(Some(id)) => self
                .placed
                .entry(id.to_owned())
                .or_insert_with(|| placer.request(at, Some(id)))
                .clone(),
            SpanItem::Request(None) => placer.request(at, None),
            SpanItem::Failure => placer.record(at, MeasurementReason::StoppedAttempt),
            SpanItem::Unrecognized => placer.record(at, MeasurementReason::UnrecognizedUsage),
            SpanItem::Other => return None,
        })
    }
}

/// Whether an assistant record stands in for a request without being one:
/// it names no request id and writes every usage counter as zero. A
/// plugin that mirrors work done elsewhere into a session as a native row,
/// such as a delegated run's progress, writes these; that work's consumption
/// is in its own recording, and the row carries none.
fn placeholder_request(value: &Value) -> bool {
    let message = &value["message"];
    value["type"] == "assistant"
        && message["role"] == "assistant"
        && value["requestId"].as_str().is_none()
        && message["usage"].as_object().is_some_and(|usage| {
            [
                "input_tokens",
                "output_tokens",
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
            ]
            .iter()
            .all(|counter| usage.get(*counter).and_then(Value::as_u64) == Some(0))
        })
}

/// Canonical classification of a Claude `assistant` record with
/// `message.role == "assistant"`, shared by request accounting, span
/// placement, and family reconciliation.
enum AssistantRecord<'a> {
    /// Failed API response (`isApiErrorMessage == true`). Its counters are
    /// placeholders rather than a measurement.
    Failed,
    /// Local `<synthetic>` record without `isApiErrorMessage == true`. It
    /// made no request and did not fail an API call.
    SyntheticNonError,
    /// Record marked `answeredWithoutRequest == true`, such as a hook answer.
    /// It made no request regardless of any attached `usage` object.
    AnsweredWithoutRequest,
    /// Unkeyed all-zero assistant row standing in for work recorded elsewhere.
    Placeholder,
    /// Assistant request record, carrying its optional `message.usage` object.
    Request(Option<&'a serde_json::Map<String, Value>>),
}

fn classify_assistant_record(value: &Value) -> Option<AssistantRecord<'_>> {
    if value["type"] != "assistant" {
        return None;
    }
    let message = value.get("message")?;
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    if value["isApiErrorMessage"] == true {
        return Some(AssistantRecord::Failed);
    }
    if message["model"] == "<synthetic>" {
        return Some(AssistantRecord::SyntheticNonError);
    }
    if value["answeredWithoutRequest"] == true {
        return Some(AssistantRecord::AnsweredWithoutRequest);
    }
    if placeholder_request(value) {
        return Some(AssistantRecord::Placeholder);
    }
    Some(AssistantRecord::Request(
        message.get("usage").and_then(Value::as_object),
    ))
}

/// What a record is to a span: a counted request, keyed by its request id
/// where it has one, an attempt that failed, usage no counter reads, or
/// none of these. The classification is the request sum's own.
enum SpanItem<'a> {
    Request(Option<&'a str>),
    Failure,
    Unrecognized,
    Other,
}

fn span_item(value: &Value) -> SpanItem<'_> {
    if claude_unread_usage(value) {
        return SpanItem::Unrecognized;
    }
    match classify_assistant_record(value) {
        Some(AssistantRecord::Failed) => SpanItem::Failure,
        Some(AssistantRecord::Request(_)) => SpanItem::Request(value["requestId"].as_str()),
        Some(
            AssistantRecord::SyntheticNonError
            | AssistantRecord::AnsweredWithoutRequest
            | AssistantRecord::Placeholder,
        )
        | None => SpanItem::Other,
    }
}

/// Whether a record carries Claude's usage shape, a `message.usage` object
/// holding a token counter, where no reading counts it: the request sum
/// reads it on an assistant record only.
fn claude_unread_usage(value: &Value) -> bool {
    let read = value["type"] == "assistant" && value["message"]["role"] == "assistant";
    !read
        && value["message"]["usage"].as_object().is_some_and(|usage| {
            [
                "input_tokens",
                "output_tokens",
                "cache_read_input_tokens",
                "cache_creation_input_tokens",
            ]
            .iter()
            .any(|counter| usage.get(*counter).is_some_and(Value::is_number))
        })
}

/// One request record's native counters; thinking is a share of output.
fn request_usage_tokens(usage: &serde_json::Map<String, Value>) -> Tokens {
    let counter = |name: &str| usage.get(name).and_then(Value::as_u64);
    Tokens {
        input: counter("input_tokens"),
        output: counter("output_tokens"),
        reasoning: usage
            .get("output_tokens_details")
            .and_then(|details| details.get("thinking_tokens"))
            .and_then(Value::as_u64),
        cache_read: counter("cache_read_input_tokens"),
        cache_write: counter("cache_creation_input_tokens"),
    }
}

/// Read one family recording whole into the reconciliation ledger: its
/// request records, its hook answers, the `<synthetic>` records Claude writes
/// in place of a failed response, and, for the parent, every cost-state it
/// recorded. A child must positively witness matching native parent identity;
/// validation pins its bytes before any counters enter the ledger.
/// A recording whose native identity rules it out of a reconciliation.
#[derive(Debug)]
struct IdentityFailure(FailureReason);

impl std::fmt::Display for IdentityFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self.0 {
            FailureReason::NoIdentity => "child recording has no native parent identity evidence",
            _ => "claude recording contains a different or invalid native session ID",
        })
    }
}

impl std::error::Error for IdentityFailure {}

/// The fixed category of a source's read failure.
pub(super) fn failure_reason(error: &anyhow::Error) -> FailureReason {
    error
        .downcast_ref::<IdentityFailure>()
        .map_or(FailureReason::SourceUnreadableOrChanged, |failure| {
            failure.0
        })
}

/// Whether a record states the source's identity: the family's session for
/// its parent, and for a child the owner its [`ChildIdentity`] admits. A
/// record in a child's recording that names another agent is foreign.
fn source_identity(
    value: &Value,
    session_id: &str,
    child: Option<&mut (&str, ChildIdentity)>,
) -> Result<bool> {
    let foreign = || IdentityFailure(FailureReason::ForeignIdentity);
    match child {
        Some((agent, identity)) => {
            check_child_agent(value, agent).map_err(|_| foreign())?;
            identity.admits(value).ok_or_else(|| foreign().into())
        }
        None => crate::backend::validate_native_identity(value, "claude", session_id)
            .map_err(|_| foreign().into()),
    }
}

/// Stream a source whole, checking every record's identity. A child must
/// name its owner.
fn validate_source(
    path: &Path,
    session_id: &str,
    child: Option<&str>,
) -> Result<crate::backend::StreamedJsonl> {
    let mut child = child.map(|agent| (agent, ChildIdentity::new(session_id, path)));
    let mut identity_seen = false;
    let validation = stream_jsonl(path, None, |value, _, _| {
        identity_seen |= source_identity(value, session_id, child.as_mut())?;
        Ok(false)
    })?;
    if child.is_some() && !identity_seen {
        return Err(IdentityFailure(FailureReason::NoIdentity).into());
    }
    Ok(validation)
}

/// Whether a subagent kept under `parent_id` and carried over from another
/// session names that session throughout its recording, as a family read of
/// that session admits it.
pub(super) fn carried_identity(path: &Path, parent_id: &str, agent: &str) -> Result<()> {
    validate_source(path, parent_id, Some(agent)).map(drop)
}

pub(super) fn reconcile_source(
    ledger: &mut FamilyLedger,
    source: usize,
    path: &Path,
    session_id: &str,
    child: Option<&str>,
    validated: Option<ReadPin<'_>>,
) -> Result<()> {
    let parent = child.is_none();
    let validation;
    let pin = match validated {
        Some(pin) => pin,
        None => {
            validation = validate_source(path, session_id, child)?;
            validation.pin()
        }
    };
    let mut identity = child.map(|agent| (agent, ChildIdentity::new(session_id, path)));
    let mut position = 0;
    let read = stream_jsonl(path, Some(pin), |value, _, _| {
        source_identity(value, session_id, identity.as_mut())?;
        position += 1;
        if let Some(at) = timestamp(&value["timestamp"]).filter(|_| parent) {
            ledger.parent_stamp(at);
        }
        if parent && value["type"] == "cost-state" {
            let by_model = value["modelUsage"]
                .as_object()
                .map(|models| {
                    models
                        .iter()
                        .filter_map(|(model, usage)| {
                            model_usage_tokens(usage).map(|tokens| (model.clone(), tokens))
                        })
                        .collect()
                })
                .unwrap_or_default();
            ledger.recorded(
                position,
                recorded_counters(&by_model),
                by_model,
                recorded_usage(value),
                timestamp(&value["timestamp"]),
            );
        } else if claude_unread_usage(value) {
            ledger.unrecognized_usage(source);
        } else if let Some(record) = classify_assistant_record(value) {
            match record {
                AssistantRecord::Failed => ledger.failed_request(source),
                AssistantRecord::SyntheticNonError => {}
                AssistantRecord::AnsweredWithoutRequest | AssistantRecord::Placeholder => {
                    ledger.unrequested(source);
                }
                AssistantRecord::Request(usage) => {
                    let tokens = usage.map_or(
                        Tokens {
                            input: None,
                            output: None,
                            reasoning: None,
                            cache_read: None,
                            cache_write: None,
                        },
                        request_usage_tokens,
                    );
                    ledger.request(
                        source,
                        position,
                        value["requestId"].as_str(),
                        value["message"]["model"].as_str(),
                        tokens,
                        timestamp(&value["timestamp"]),
                    );
                }
            }
        }
        Ok(false)
    })?;
    let sha256 = read
        .prefix_sha256
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    ledger.read(
        source,
        read.revision,
        read.source_length,
        sha256,
        read.skipped,
    );
    Ok(())
}

/// A cost-state's counters summed over its models. A counter one model
/// does not record has no total: a sum over the others would understate it.
fn recorded_counters(by_model: &BTreeMap<String, Tokens>) -> Tokens {
    let sum = |counter: fn(&Tokens) -> Option<u64>| {
        (!by_model.is_empty())
            .then(|| {
                by_model.values().map(counter).try_fold(0u64, |sum, count| {
                    count.map(|count| sum.saturating_add(count))
                })
            })
            .flatten()
    };
    Tokens {
        input: sum(|tokens| tokens.input),
        output: sum(|tokens| tokens.output),
        reasoning: sum(|tokens| tokens.reasoning),
        cache_read: sum(|tokens| tokens.cache_read),
        cache_write: sum(|tokens| tokens.cache_write),
    }
}

/// Tally one request's price-relevant dimensions. Its cache writes count
/// toward a TTL only when `cache_creation` splits exactly the writes
/// `cache_creation_input_tokens` counts; otherwise they are writes without a
/// recorded TTL. A dimension recorded as null is not recorded.
fn request_dimensions(dimensions: &mut RequestDimensions, usage: &serde_json::Map<String, Value>) {
    dimensions.requests += 1;
    let counter = |value: Option<&Value>, name: &str| value.and_then(|value| value[name].as_u64());
    if let Some(written) = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
    {
        let split = usage.get("cache_creation");
        let request = match (
            counter(split, "ephemeral_5m_input_tokens"),
            counter(split, "ephemeral_1h_input_tokens"),
        ) {
            (Some(short), Some(long)) if short.checked_add(long) == Some(written) => CacheWrites {
                ephemeral_5m: Some(short),
                ephemeral_1h: Some(long),
                ttl_unrecorded: None,
            },
            _ => {
                if written > 0 {
                    *dimensions.missing.entry("cache_write_ttl").or_default() += 1;
                }
                CacheWrites {
                    ttl_unrecorded: Some(written),
                    ..CacheWrites::default()
                }
            }
        };
        dimensions.cache_write.add(&request);
    }
    for name in ["service_tier", "speed", "inference_geo"] {
        dimensions.tally(name, usage.get(name).and_then(Value::as_str));
    }
    let server = usage.get("server_tool_use");
    for name in ["web_search_requests", "web_fetch_requests"] {
        dimensions.count(name, counter(server, name));
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::reconcile::SourceRole;

    #[test]
    fn assistant_record_classification_aligns_request_tokens_spans_and_reconciliation() {
        let session_id = "22222222-2222-4222-8222-222222222222";
        let synthetic_non_error = serde_json::json!({
            "type": "assistant",
            "sessionId": session_id,
            "uuid": "u-1",
            "timestamp": "2026-01-01T10:00:01Z",
            "message": {
                "role": "assistant",
                "model": "<synthetic>",
                "content": [{"type": "text", "text": "No response requested."}]
            }
        });
        let non_synthetic_api_error = serde_json::json!({
            "type": "assistant",
            "sessionId": session_id,
            "uuid": "u-2",
            "requestId": "req-err",
            "isApiErrorMessage": true,
            "timestamp": "2026-01-01T10:00:02Z",
            "message": {
                "role": "assistant",
                "model": "claude-fixture",
                "usage": {"input_tokens": 0, "output_tokens": 0},
                "content": [{"type": "text", "text": "API error"}]
            }
        });
        let answered_without_request_with_usage = serde_json::json!({
            "type": "assistant",
            "sessionId": session_id,
            "uuid": "u-3",
            "requestId": "req-hook",
            "answeredWithoutRequest": true,
            "timestamp": "2026-01-01T10:00:03Z",
            "message": {
                "role": "assistant",
                "model": "claude-fixture",
                "usage": {"input_tokens": 12, "output_tokens": 3},
                "content": [{"type": "text", "text": "Hook"}]
            }
        });
        let assistant_without_usage = serde_json::json!({
            "type": "assistant",
            "sessionId": session_id,
            "uuid": "u-4",
            "requestId": "req-missing-usage",
            "timestamp": "2026-01-01T10:00:04Z",
            "message": {
                "role": "assistant",
                "model": "claude-fixture",
                "content": [{"type": "text", "text": "Unmeasured"}]
            }
        });

        assert!(matches!(span_item(&synthetic_non_error), SpanItem::Other));
        assert!(matches!(
            span_item(&non_synthetic_api_error),
            SpanItem::Failure
        ));
        assert!(matches!(
            span_item(&answered_without_request_with_usage),
            SpanItem::Other
        ));
        assert!(matches!(
            span_item(&assistant_without_usage),
            SpanItem::Request(Some("req-missing-usage"))
        ));

        let mut tokens = RequestTokens::default();
        for record in [
            &synthetic_non_error,
            &non_synthetic_api_error,
            &answered_without_request_with_usage,
            &assistant_without_usage,
        ] {
            tokens.add(record);
        }
        let summary = tokens.finish();
        assert_eq!(summary.failures, 1);
        assert_eq!(summary.placeholders, 0);
        assert!(summary.tokens.is_none());
        assert_eq!(summary.coverage["input"].missing, 1);
        assert_eq!(summary.coverage["input"].measured, 0);

        let temporary = tempfile::TempDir::with_prefix("tapes-claude-reconcile-align-").unwrap();
        let path = temporary.path().join(format!("{session_id}.jsonl"));
        let body = [
            &synthetic_non_error,
            &non_synthetic_api_error,
            &answered_without_request_with_usage,
            &assistant_without_usage,
        ]
        .into_iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        fs::write(&path, body).unwrap();

        let mut ledger = FamilyLedger::default();
        let source = ledger.source(SourceRole::Parent, None, format!("file:{}", path.display()));
        reconcile_source(&mut ledger, source, &path, session_id, None, None).unwrap();
        let report = serde_json::to_value(ledger.finish()).unwrap();
        assert_eq!(report["sources"][0]["failed"], 1);
        assert_eq!(report["sources"][0]["unrequested"], 1);
        assert_eq!(report["sources"][0]["requests"], 1);
        assert_eq!(report["identified"]["requests"], 1);
    }
}
