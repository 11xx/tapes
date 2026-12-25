use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::Path;

use anyhow::{anyhow, Result};
use serde_json::Value;

use super::{inherited_meta, turn_context_effort};
use crate::backend::{
    accounting_for, recorded_total_coverage, stream_jsonl_with_gaps, timestamp, ActivityRange,
    TokenTotals,
};
use crate::measurement::{known_subtotal_notes, MeasurementReason};
use crate::model::{
    AccountingBasis, AccountingCoverage, ByteSpan, DisjointTokens, Model, ModelObservationStatus,
    ReadGap, RecordRef, Session, TokenConvention, Tokens,
};
use crate::span::Placer;
use crate::usage::{
    Credits, ModelUsage, ObservationBasis, ObservationClassification, RateLimits, RateWindow,
    UsageAttribution, UsageDetail, UsageObservation, UsageObservationOmissions,
    UsageObservationOptions, UsageObservationSeries,
};

const MAX_MODEL_KEYS: usize = 32;
const MAX_MODEL_KEY_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_IDS: usize = 16_384;
const MAX_RESPONSE_ID_BYTES: usize = 1024 * 1024;
const MAX_IDENTITY_BYTES: usize = 16 * 1024;
const MAX_ATTRIBUTION_REASONS: usize = 32;
const MAX_SERIES_BYTES: usize = 8 * 1024 * 1024;
const MAX_SERIES_GAPS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ModelKey {
    model: String,
    variant: Option<String>,
}

impl ModelKey {
    fn from_model(model: &Model) -> Option<Self> {
        (model.id.len() <= MAX_IDENTITY_BYTES
            && model
                .variant
                .as_ref()
                .is_none_or(|variant| variant.len() <= MAX_IDENTITY_BYTES))
        .then(|| Self {
            model: model.id.clone(),
            variant: model.variant.clone(),
        })
    }

    fn bytes(&self) -> usize {
        self.model.len() + self.variant.as_ref().map_or(0, String::len)
    }
}

#[derive(Default)]
struct ModelBudget {
    keys: BTreeSet<ModelKey>,
    bytes: usize,
    exhausted: bool,
}

impl ModelBudget {
    /// How many distinct keys the budget retained, which is the read's
    /// distinct-model count exactly while the budget has room for every key
    /// observed.
    fn retained(&self) -> usize {
        self.keys.len()
    }

    fn reserve(&mut self, key: &ModelKey) -> bool {
        if self.keys.contains(key) {
            return true;
        }
        if self.keys.len() >= MAX_MODEL_KEYS
            || self.bytes.saturating_add(key.bytes()) > MAX_MODEL_KEY_BYTES
        {
            self.exhausted = true;
            return false;
        }
        self.bytes += key.bytes();
        self.keys.insert(key.clone());
        true
    }
}

#[derive(Default)]
struct BoundedReasons(Vec<String>);

impl BoundedReasons {
    fn add(&mut self, reason: &str) {
        if !self.0.iter().any(|existing| existing == reason)
            && self.0.len() < MAX_ATTRIBUTION_REASONS
        {
            self.0.push(reason.to_owned());
        }
    }

    fn extend(&mut self, reasons: &Self) {
        for reason in &reasons.0 {
            self.add(reason);
        }
    }

    fn into_inner(self) -> Vec<String> {
        self.0
    }
}

#[derive(Default)]
struct CandidateModel {
    tokens: TokenTotals,
    request_count: usize,
}

#[derive(Default)]
struct UsageCandidate {
    observed: usize,
    counted: usize,
    attributed: usize,
    unattributed: usize,
    leading_uncounted: usize,
    resets: usize,
    outside_total: usize,
    outside_total_tokens: TokenTotals,
    by_model: BTreeMap<ModelKey, CandidateModel>,
    unattributed_tokens: TokenTotals,
    incomplete: BoundedReasons,
    bounds: BoundedReasons,
    /// Each counted request, kept for price-table terms priced by the
    /// request.
    uses: crate::pricing::RequestUses,
}

impl UsageCandidate {
    fn observe(&mut self) {
        self.observed += 1;
    }

    fn leave_total(&mut self, tokens: &Tokens) {
        self.outside_total += 1;
        self.outside_total_tokens.add(
            tokens.input,
            tokens.output,
            tokens.reasoning,
            tokens.cache_read,
            tokens.cache_write,
        );
    }

    fn add_unattributed(&mut self, tokens: Option<&Tokens>) {
        self.unattributed += 1;
        // An unattributed request that recorded no usage still counts, with
        // every counter missing.
        self.unattributed_tokens.add(
            tokens.and_then(|tokens| tokens.input),
            tokens.and_then(|tokens| tokens.output),
            tokens.and_then(|tokens| tokens.reasoning),
            tokens.and_then(|tokens| tokens.cache_read),
            tokens.and_then(|tokens| tokens.cache_write),
        );
    }

    /// Count one request, keeping it for pricing; its position among the
    /// kept requests, where it was kept, goes in `kept`.
    fn count_request(
        &mut self,
        tokens: Option<&Tokens>,
        model: Option<&Model>,
        at: Option<chrono::DateTime<chrono::Utc>>,
        identity_valid: bool,
        model_budget: &mut ModelBudget,
        kept: &mut Option<usize>,
    ) -> bool {
        if !identity_valid {
            self.add_unattributed(tokens);
            self.incomplete.add("request-identity-missing");
            return false;
        }
        self.counted += 1;
        *kept = match codex_disjoint(tokens) {
            Some(disjoint) => self.uses.push(at, model, &disjoint),
            None => {
                self.uses.discard();
                None
            }
        };
        let Some(model) = model else {
            self.add_unattributed(tokens);
            self.incomplete.add("model-attribution-unknown");
            return true;
        };
        let Some(key) = ModelKey::from_model(model) else {
            self.add_unattributed(tokens);
            self.bounds.add("model-identity-too-large");
            return true;
        };
        if !model_budget.reserve(&key) {
            self.add_unattributed(tokens);
            self.bounds.add("model-key-budget");
            return true;
        }
        let entry = self.by_model.entry(key).or_default();
        // A counted request that recorded no usage still counts, with every
        // counter missing.
        entry.tokens.add(
            tokens.and_then(|tokens| tokens.input),
            tokens.and_then(|tokens| tokens.output),
            tokens.and_then(|tokens| tokens.reasoning),
            tokens.and_then(|tokens| tokens.cache_read),
            tokens.and_then(|tokens| tokens.cache_write),
        );
        entry.request_count += 1;
        self.attributed += 1;
        true
    }

    fn attribution(
        &self,
        basis: ObservationBasis,
        coverage: AccountingCoverage,
        global_incomplete: &BoundedReasons,
        global_bounds: &BoundedReasons,
    ) -> UsageAttribution {
        let mut incomplete = BoundedReasons::default();
        incomplete.extend(&self.incomplete);
        incomplete.extend(global_incomplete);
        let mut bounds = BoundedReasons::default();
        bounds.extend(&self.bounds);
        bounds.extend(global_bounds);
        let (unattributed_tokens, unattributed_coverage) =
            self.unattributed_tokens.clone().finish_covered();
        let (outside_total_tokens, outside_total_coverage) =
            self.outside_total_tokens.clone().finish_covered();
        UsageAttribution {
            basis,
            coverage,
            observed: self.observed,
            counted: self.counted,
            attributed: self.attributed,
            unattributed: self.unattributed,
            leading_uncounted: self.leading_uncounted,
            resets: self.resets,
            outside_total: self.outside_total,
            outside_total_tokens,
            outside_total_coverage,
            unattributed_tokens,
            unattributed_coverage,
            unattributed_completeness: Default::default(),
            incomplete: incomplete.into_inner(),
            bounds: bounds.into_inner(),
        }
    }

    fn into_models(self) -> Option<Vec<ModelUsage>> {
        let models = self
            .by_model
            .into_iter()
            .map(|(key, value)| {
                let (tokens, measurement_coverage) = value.tokens.finish_covered();
                ModelUsage {
                    list_price_estimate: None,
                    cache_write_by_ttl: None,
                    measurement_completeness: Default::default(),
                    model: key.model,
                    variant: key.variant,
                    tokens,
                    cost: None,
                    cost_coverage: None,
                    request_count: Some(value.request_count),
                    measurement_incomplete: known_subtotal_notes(&measurement_coverage),
                    measurement_coverage,
                }
            })
            .collect::<Vec<_>>();
        (!models.is_empty()).then_some(models)
    }
}

struct PendingSeriesRow {
    row: UsageObservation,
    basis: ObservationBasis,
    counted: bool,
}

struct SeriesBuffer {
    limit: usize,
    bytes: usize,
    observed: usize,
    rows: VecDeque<PendingSeriesRow>,
    omissions: UsageObservationOmissions,
    gaps: Vec<ReadGap>,
    gaps_omitted: usize,
}

impl SeriesBuffer {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            bytes: 0,
            observed: 0,
            rows: VecDeque::new(),
            omissions: UsageObservationOmissions::default(),
            gaps: Vec::new(),
            gaps_omitted: 0,
        }
    }

    fn add_gap(&mut self, gap: &ReadGap) {
        if self.gaps.iter().any(|existing| existing == gap) {
            return;
        }
        if self.gaps.len() < MAX_SERIES_GAPS {
            self.gaps.push(gap.clone());
        } else {
            self.gaps_omitted += 1;
        }
    }

    fn push(&mut self, mut row: UsageObservation, basis: ObservationBasis, counted: bool) {
        self.observed += 1;
        row.counted = counted;
        let Ok(size) = serde_json::to_vec(&row).map(|bytes| bytes.len()) else {
            self.omissions.oversized_row += 1;
            return;
        };
        if size > MAX_SERIES_BYTES {
            self.omissions.oversized_row += 1;
            return;
        }
        while self.rows.len() >= self.limit {
            if let Some(old) = self.rows.pop_front() {
                self.bytes = self.bytes.saturating_sub(serialized_size(&old.row));
                self.omissions.row_cap += 1;
            }
        }
        while self.bytes.saturating_add(size) > MAX_SERIES_BYTES {
            let Some(old) = self.rows.pop_front() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(serialized_size(&old.row));
            self.omissions.byte_budget += 1;
        }
        self.bytes += size;
        self.rows.push_back(PendingSeriesRow {
            row,
            basis,
            counted,
        });
    }

    fn finish(mut self, basis: ObservationBasis) -> UsageObservationSeries {
        let mut rows = VecDeque::new();
        let mut bytes: usize = 0;
        while let Some(mut pending) = self.rows.pop_back() {
            pending.row.counted = pending.basis == basis && pending.counted;
            let size = serialized_size(&pending.row);
            if size > MAX_SERIES_BYTES {
                self.omissions.oversized_row += 1;
                continue;
            }
            if bytes.saturating_add(size) > MAX_SERIES_BYTES {
                self.omissions.byte_budget += 1;
                continue;
            }
            bytes += size;
            rows.push_front(pending.row);
        }
        let rows = rows.into_iter().collect::<Vec<_>>();
        UsageObservationSeries {
            observed: self.observed,
            returned: rows.len(),
            rows,
            omissions: self.omissions,
            gaps: self.gaps,
            gaps_omitted: self.gaps_omitted,
        }
    }
}

fn serialized_size<T: serde::Serialize>(value: &T) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

pub(super) struct CodexUsageObserver {
    domain: String,
    read_window: bool,
    tokens: Option<Tokens>,
    context_window: Option<u64>,
    rate_limits: Option<RateLimits>,
    latest_model: Option<Model>,
    current_model: Option<Model>,
    selections: crate::model_observation::Selections,
    model_budget: ModelBudget,
    model_observed: bool,
    mixed: bool,
    previous_model_key: Option<ModelKey>,
    seen_response_ids: HashSet<String>,
    seen_response_id_bytes: usize,
    response_id_budget_exhausted: bool,
    previous_total: Option<Tokens>,
    /// Each request counted since the last token count that carried a
    /// total, which settles whether the total moved for them.
    unsettled: Vec<UsageRequest>,
    /// Settled requests the total never moved for, held for a reader that
    /// places them, until it takes them.
    outside: Option<Vec<UsageRequest>>,
    modern_seen: bool,
    legacy_seen: bool,
    legacy_preceded_modern: bool,
    reset_seen: bool,
    observed_resets: usize,
    gap_seen: bool,
    modern: UsageCandidate,
    legacy: UsageCandidate,
    incomplete: BoundedReasons,
    bounds: BoundedReasons,
    /// Records carrying codex's usage shape that neither usage reading counts.
    unrecognized_usage: usize,
    activity: ActivityRange,
    series: Option<SeriesBuffer>,
    /// The model provider the rollout's own `session_meta`, its first, names.
    pub(super) provider: Option<String>,
    /// Whether that `session_meta` has gone by; a later one may be a fork's
    /// copy of its origin's.
    pub(super) own_meta_seen: bool,
    /// Set by a `rate_limits` window reporting a used percent: the quota of
    /// a ChatGPT plan, with the plan's name where it was recorded.
    plan_quota: Option<Option<String>>,
}

/// The longest provider or plan name a billing's evidence quotes.
pub(in crate::backend) const MAX_BILLING_NAME_BYTES: usize = 64;

/// The plan a ChatGPT sign-in bills under.
const CHATGPT_PLAN: &str = "chatgpt-subscription";

/// A session's billing from what its recording names. A ChatGPT plan's
/// quota windows report a used percent, which only a subscription has: the
/// `chatgpt-subscription` plan. A model provider other than `openai` bills
/// through its own API key, since ChatGPT sign-in serves only the built-in
/// provider, and is the plan that provider names. Both together, or neither,
/// establish nothing.
fn codex_billing(
    provider: Option<&str>,
    plan_quota: Option<Option<&str>>,
) -> Option<crate::pricing::Billing> {
    use crate::pricing::Billing;
    let short = |name: &str| name.len() <= MAX_BILLING_NAME_BYTES;
    let foreign = provider.filter(|provider| *provider != "openai");
    match (foreign, plan_quota) {
        (Some(provider), None) if short(provider) => {
            Some(Billing::api(format!("codex model_provider `{provider}`")).with_plan(provider))
        }
        (None, Some(Some(plan))) if short(plan) => Some(
            Billing::subscription(format!("codex rate_limits quota window, plan `{plan}`"))
                .with_plan(CHATGPT_PLAN),
        ),
        (None, Some(_)) => {
            Some(Billing::subscription("codex rate_limits quota window").with_plan(CHATGPT_PLAN))
        }
        _ => None,
    }
}

impl CodexUsageObserver {
    fn new(path: &Path, read_window: bool, series_limit: Option<usize>) -> Self {
        Self {
            domain: format!("file:{}", path.display()),
            read_window,
            tokens: None,
            context_window: None,
            rate_limits: None,
            latest_model: None,
            current_model: None,
            selections: crate::model_observation::Selections::default(),
            model_budget: ModelBudget::default(),
            model_observed: false,
            mixed: false,
            previous_model_key: None,
            seen_response_ids: HashSet::new(),
            seen_response_id_bytes: 0,
            response_id_budget_exhausted: false,
            previous_total: None,
            unsettled: Vec::new(),
            outside: None,
            modern_seen: false,
            legacy_seen: false,
            legacy_preceded_modern: false,
            reset_seen: false,
            observed_resets: 0,
            gap_seen: false,
            modern: UsageCandidate::default(),
            legacy: UsageCandidate::default(),
            incomplete: BoundedReasons::default(),
            bounds: BoundedReasons::default(),
            unrecognized_usage: 0,
            activity: ActivityRange::default(),
            series: series_limit.map(SeriesBuffer::new),
            provider: None,
            own_meta_seen: false,
            plan_quota: None,
        }
    }

    pub(super) fn observe_gap(&mut self, gap: &ReadGap) {
        self.gap_seen = true;
        self.selections.interrupt();
        self.current_model = None;
        self.previous_total = None;
        self.incomplete.add("source-gap");
        if let Some(series) = self.series.as_mut() {
            series.add_gap(gap);
        }
    }

    pub(super) fn observe_read_gap(&mut self, gap: &ReadGap) {
        self.gap_seen = true;
        self.incomplete.add("source-gap");
        if let Some(series) = self.series.as_mut() {
            series.add_gap(gap);
        }
    }

    pub(super) fn observe(&mut self, value: &Value, span: Option<ByteSpan>, revision: &str) {
        self.activity.observe(value);
        if value["type"] == "session_meta" && !self.own_meta_seen {
            self.own_meta_seen = true;
            self.provider = value["payload"]["model_provider"]
                .as_str()
                .map(str::to_owned);
        }
        if is_token_count(value) && self.plan_quota.is_none() {
            let limits = &value["payload"]["rate_limits"];
            if ["primary", "secondary"]
                .iter()
                .any(|window| limits[window]["used_percent"].is_number())
            {
                self.plan_quota = Some(limits["plan_type"].as_str().map(str::to_owned));
            }
        }
        if value["type"] == "turn_context" {
            self.observe_context(value);
        }
        if value["type"] == "token_usage_record" {
            self.observe_modern(value, span, revision);
        } else if value["type"] == "compacted" {
            self.settle_compaction(&value["payload"]["compaction_response_id"]);
        } else if is_token_count(value) {
            self.observe_legacy(value, span, revision);
        } else if codex_unread_usage(value) {
            self.unrecognized_usage += 1;
        }
    }

    fn observe_context(&mut self, value: &Value) {
        self.model_observed = true;
        let payload = &value["payload"];
        let Some(id) = payload["model"].as_str() else {
            self.current_model = None;
            self.incomplete.add("model-attribution-unknown");
            return;
        };
        if id.len() > MAX_IDENTITY_BYTES {
            self.current_model = None;
            self.latest_model = None;
            self.incomplete.add("model-identity-too-large");
            self.bounds.add("model-identity-budget");
            return;
        }
        let variant = turn_context_effort(payload).map(|effort| {
            if effort.len() <= MAX_IDENTITY_BYTES {
                effort.to_owned()
            } else {
                self.incomplete.add("model-variant-too-large");
                String::new()
            }
        });
        let variant = variant.filter(|variant| !variant.is_empty());
        let model = Model {
            id: id.to_owned(),
            variant,
        };
        let Some(key) = ModelKey::from_model(&model) else {
            self.current_model = None;
            self.latest_model = None;
            self.incomplete.add("model-identity-too-large");
            return;
        };
        if self.previous_model_key.as_ref() != Some(&key) {
            if self.previous_model_key.is_some() {
                self.mixed = true;
            }
            self.previous_model_key = Some(key.clone());
        }
        if !self.model_budget.reserve(&key) {
            self.bounds.add("model-key-budget");
        }
        self.selections.observe(
            model.clone(),
            timestamp(&value["timestamp"]),
            payload["id"].as_str(),
        );
        self.current_model = Some(model.clone());
        self.latest_model = Some(model);
    }

    fn record_ref(
        &self,
        span: Option<ByteSpan>,
        revision: &str,
        native_id: Option<String>,
    ) -> Option<RecordRef> {
        Some(RecordRef {
            domain: self.domain.clone(),
            revision: Some(revision.to_owned()),
            span,
            native_id,
            pointer: None,
            part_index: 0,
            content_part_index: None,
        })
    }

    fn observe_modern(&mut self, value: &Value, span: Option<ByteSpan>, revision: &str) {
        let payload = &value["payload"];
        let usage = tokens_from_object(&payload["usage"]);
        let response_id_raw = payload["response_id"].as_str();
        let response_id = response_id_raw
            .filter(|id| id.len() <= MAX_IDENTITY_BYTES)
            .map(str::to_owned);
        let mut row = UsageObservation {
            record_type: "token_usage_record".to_owned(),
            payload_type: None,
            native_ordinal: value["ordinal"].as_u64(),
            record_ref: self.record_ref(span, revision, response_id.clone()),
            timestamp: timestamp(&value["timestamp"]),
            response_id,
            model: self.current_model.as_ref().map(|model| model.id.clone()),
            variant: self
                .current_model
                .as_ref()
                .and_then(|model| model.variant.clone()),
            classification: ObservationClassification::Incomplete,
            counted: false,
            usage: usage.clone(),
            total_token_usage: None,
            last_token_usage: None,
            disjoint: codex_disjoint(usage.as_ref()),
            context_window: None,
            rate_limits: None,
        };
        let Some(usage) = usage else {
            self.incomplete.add("modern-usage-missing");
            self.push_series(row, ObservationBasis::UsageRecord, false);
            return;
        };
        self.legacy_preceded_modern |= self.legacy_seen && !self.modern_seen;
        self.modern_seen = true;
        self.modern.observe();
        let Some(response_id) = response_id_raw.filter(|id| !id.is_empty()) else {
            self.modern.add_unattributed(Some(&usage));
            self.modern.incomplete.add("request-identity-missing");
            row.classification = ObservationClassification::Unattributed;
            self.push_series(row, ObservationBasis::UsageRecord, false);
            return;
        };
        if response_id.len() > MAX_IDENTITY_BYTES {
            self.modern.add_unattributed(Some(&usage));
            self.modern.incomplete.add("request-identity-too-large");
            self.bounds.add("response-id-size");
            row.classification = ObservationClassification::Incomplete;
            self.push_series(row, ObservationBasis::UsageRecord, false);
            return;
        }
        if self.seen_response_ids.contains(response_id) {
            row.classification = ObservationClassification::Repeat;
            self.push_series(row, ObservationBasis::UsageRecord, false);
            return;
        }
        if self.response_id_budget_exhausted
            || self.seen_response_ids.len() >= MAX_RESPONSE_IDS
            || self
                .seen_response_id_bytes
                .saturating_add(response_id.len())
                > MAX_RESPONSE_ID_BYTES
        {
            self.response_id_budget_exhausted = true;
            self.modern.add_unattributed(Some(&usage));
            self.modern.incomplete.add("response-id-dedup-incomplete");
            self.bounds.add("response-id-budget");
            row.classification = ObservationClassification::Incomplete;
            self.push_series(row, ObservationBasis::UsageRecord, false);
            return;
        }
        self.seen_response_id_bytes += response_id.len();
        self.seen_response_ids.insert(response_id.to_owned());
        let attributed_before = self.modern.attributed;
        let mut kept = None;
        let counted = self.modern.count_request(
            Some(&usage),
            self.current_model.as_ref(),
            timestamp(&value["timestamp"]),
            true,
            &mut self.model_budget,
            &mut kept,
        );
        row.classification = if self.modern.attributed > attributed_before {
            ObservationClassification::Request
        } else if counted {
            ObservationClassification::Unattributed
        } else {
            ObservationClassification::Incomplete
        };
        if counted {
            self.unsettled.push(UsageRequest {
                usage,
                at: timestamp(&value["timestamp"]),
                response_id: response_id.to_owned(),
                model: self.current_model.clone(),
                kept,
            });
        }
        self.push_series(row, ObservationBasis::UsageRecord, counted);
    }

    /// A token count carrying a total settles the requests counted since
    /// the previous one, by how far the total moved: a total that stood
    /// still moved for none of them, and one that moved by exactly the
    /// newest request's usage moved for it alone. Any other move, such as
    /// one that covers several requests at once, leaves none of them outside
    /// the total. A compaction a `compacted` record named has already
    /// settled outside it.
    fn settle(&mut self, previous: Option<&Tokens>, total: &Tokens) {
        let mut unsettled = std::mem::take(&mut self.unsettled);
        let change = previous.map(|previous| compare_totals(previous, total));
        let moved = match change {
            Some(TotalChange::Unchanged) => {
                self.leave_total(unsettled);
                return;
            }
            Some(TotalChange::Incomparable) => return,
            // A restarted total, like the first, counts from zero.
            Some(TotalChange::Reset) | None => total.clone(),
            Some(TotalChange::Advance) => total_move(previous.expect("an advance"), total),
        };
        if unsettled
            .last()
            .is_some_and(|request| same_counters(&moved, &request.usage))
        {
            unsettled.pop();
            self.leave_total(unsettled);
        }
    }

    /// A `compacted` record names the usage record of the compaction it
    /// closes. Codex's cumulative total never moves for a compaction, so
    /// that request settles outside the total as soon as it is named,
    /// whatever later moves of the total cover.
    fn settle_compaction(&mut self, response_id: &Value) {
        let Some(response_id) = response_id.as_str() else {
            return;
        };
        if let Some(position) = self
            .unsettled
            .iter()
            .position(|request| request.response_id == response_id)
        {
            let compaction = self.unsettled.remove(position);
            self.leave_total(vec![compaction]);
        }
    }

    fn leave_total(&mut self, requests: Vec<UsageRequest>) {
        for request in &requests {
            self.modern.leave_total(&request.usage);
            // The figure is the cumulative total, which never counted it.
            if let Some(kept) = request.kept {
                self.modern.uses.uncount(kept);
            }
        }
        if let Some(outside) = &mut self.outside {
            outside.extend(requests);
        }
    }

    /// No token count followed the requests still unsettled at the end of a
    /// read, so the total never moved for them.
    fn settle_end(&mut self) {
        let unsettled = std::mem::take(&mut self.unsettled);
        self.leave_total(unsettled);
    }

    fn observe_legacy(&mut self, value: &Value, span: Option<ByteSpan>, revision: &str) {
        let total = codex_tokens(value);
        let last = codex_last_tokens(value);
        if let Some(total) = &total {
            self.tokens = Some(total.clone());
        }
        if let Some(window) = codex_context_window(value) {
            self.context_window = Some(window);
        }
        let context_window = codex_context_window(value);
        let rate_limits = codex_rate_limits(value);
        if let Some(limits) = &rate_limits {
            self.rate_limits = Some(limits.clone());
        }
        let row_total = total.clone();
        let row_last = last.clone();
        let row_record_ref = self.record_ref(span, revision, None);
        let row_model = self.current_model.as_ref().map(|model| model.id.clone());
        let row_variant = self
            .current_model
            .as_ref()
            .and_then(|model| model.variant.clone());
        let row_ordinal = value["ordinal"].as_u64();
        let row_timestamp = timestamp(&value["timestamp"]);
        let row = move |classification, counted| UsageObservation {
            record_type: "event_msg".to_owned(),
            payload_type: Some("token_count".to_owned()),
            native_ordinal: row_ordinal,
            record_ref: row_record_ref.clone(),
            timestamp: row_timestamp,
            response_id: None,
            model: row_model.clone(),
            variant: row_variant.clone(),
            classification,
            counted,
            usage: None,
            total_token_usage: row_total.clone(),
            disjoint: codex_disjoint(row_last.as_ref()),
            last_token_usage: row_last.clone(),
            context_window,
            rate_limits: rate_limits.clone(),
        };
        let Some(total) = total else {
            self.push_series(
                row(ObservationClassification::QuotaOnly, false),
                ObservationBasis::TokenEventAdvance,
                false,
            );
            return;
        };
        self.legacy_seen = true;
        self.legacy.observe();
        let previous = self.previous_total.replace(total.clone());
        self.settle(previous.as_ref(), &total);
        let (classification, counted) = match previous {
            None if !self.read_window && supports_single_legacy_request(&total, last.as_ref()) => {
                let counted = self.legacy.count_request(
                    last.as_ref(),
                    self.current_model.as_ref(),
                    row_timestamp,
                    true,
                    &mut self.model_budget,
                    &mut None,
                );
                (ObservationClassification::Advance, counted)
            }
            None => {
                self.legacy.leading_uncounted += 1;
                self.legacy.add_unattributed(last.as_ref());
                self.legacy.incomplete.add("leading-uncounted");
                (ObservationClassification::LeadingUncounted, false)
            }
            Some(previous) => match compare_totals(&previous, &total) {
                TotalChange::Advance => {
                    let counted = if last.is_some() {
                        self.legacy.count_request(
                            last.as_ref(),
                            self.current_model.as_ref(),
                            row_timestamp,
                            true,
                            &mut self.model_budget,
                            &mut None,
                        )
                    } else {
                        self.legacy.add_unattributed(None);
                        self.legacy.incomplete.add("last-usage-missing");
                        false
                    };
                    (ObservationClassification::Advance, counted)
                }
                TotalChange::Reset => {
                    self.legacy.resets += 1;
                    self.observed_resets += 1;
                    self.reset_seen = true;
                    let counted = if last.is_some() {
                        self.legacy.count_request(
                            last.as_ref(),
                            self.current_model.as_ref(),
                            row_timestamp,
                            true,
                            &mut self.model_budget,
                            &mut None,
                        )
                    } else {
                        self.legacy.add_unattributed(None);
                        self.legacy.incomplete.add("reset-last-usage-missing");
                        false
                    };
                    (ObservationClassification::ResetAdvance, counted)
                }
                TotalChange::Unchanged => (ObservationClassification::UnchangedTotal, false),
                TotalChange::Incomparable => {
                    self.legacy.add_unattributed(last.as_ref());
                    self.legacy.incomplete.add("cumulative-gap");
                    (ObservationClassification::Incomplete, false)
                }
            },
        };
        self.push_series(
            row(classification, counted),
            ObservationBasis::TokenEventAdvance,
            counted,
        );
    }

    fn push_series(&mut self, row: UsageObservation, basis: ObservationBasis, counted: bool) {
        if let Some(series) = self.series.as_mut() {
            series.push(row, basis, counted);
        }
    }

    fn finish(mut self) -> CodexUsageFacts {
        self.settle_end();
        let basis = if self.modern_seen {
            ObservationBasis::UsageRecord
        } else {
            ObservationBasis::TokenEventAdvance
        };
        let mut selected = if self.modern_seen {
            self.modern
        } else {
            self.legacy
        };
        if self.read_window && !self.modern_seen {
            selected
                .incomplete
                .add("modern-records-not-observed-in-read");
        }
        // Choosing the modern basis discards the legacy candidate whole. Where
        // legacy observations came first, the requests behind them are not in
        // the selected aggregate and summing the two would be worse, so the
        // read names what its basis cannot account for.
        if self.legacy_preceded_modern {
            selected
                .incomplete
                .add("legacy-observations-before-modern-basis");
        }
        selected.resets = self.observed_resets;
        if self.model_budget.exhausted {
            selected.bounds.add("model-key-budget");
        }
        if self.response_id_budget_exhausted {
            selected.bounds.add("response-id-budget");
        }
        let accounting_coverage = if self.reset_seen {
            AccountingCoverage::SinceReset
        } else if self.read_window || self.gap_seen {
            AccountingCoverage::ReadWindow
        } else {
            AccountingCoverage::Session
        };
        let observation_coverage = if self.read_window || self.gap_seen {
            AccountingCoverage::ReadWindow
        } else {
            AccountingCoverage::Session
        };
        let attribution =
            (selected.observed > 0 || self.modern_seen || self.legacy_seen).then(|| {
                selected.attribution(basis, observation_coverage, &self.incomplete, &self.bounds)
            });
        let request_uses = std::mem::take(&mut selected.uses);
        let by_model = selected.into_models();
        let (selection_status, model_selections) = self.selections.finish(!self.read_window);
        let model_observation = (self.model_observed
            || attribution
                .as_ref()
                .is_some_and(|attribution| attribution.unattributed > 0)
            || !self.incomplete.0.is_empty()
            || !self.bounds.0.is_empty())
        .then_some(ModelObservationStatus {
            mixed: self.mixed,
            head_read: !self.read_window,
            attribution_uncertain: selection_status
                .as_ref()
                .is_some_and(|s| s.attribution_uncertain)
                || attribution.as_ref().is_some_and(|attribution| {
                    attribution.unattributed > 0
                        || !attribution.incomplete.is_empty()
                        || !attribution.bounds.is_empty()
                })
                || !self.incomplete.0.is_empty()
                || !self.bounds.0.is_empty(),
            // Past the key budget the retained set is a floor rather than a
            // count, so no number is published for it.
            distinct_observed: (self.model_observed
                && !self.model_budget.exhausted
                && selection_status
                    .as_ref()
                    .is_some_and(|s| s.distinct_observed.is_some()))
            .then(|| self.model_budget.retained()),
        });
        let measurement_coverage = recorded_total_coverage(self.tokens.as_ref());
        let accounting = accounting_for(
            self.tokens.as_ref(),
            None,
            &measurement_coverage,
            AccountingBasis::RecordedTotal,
            accounting_coverage,
        );
        let usage_detail = UsageDetail {
            context_window: self.context_window,
            rate_limits: self.rate_limits,
            durations_ms: None,
            by_model,
            attribution,
            measurement_incomplete: known_subtotal_notes(&measurement_coverage),
            measurement_coverage,
            unrecognized_usage: self.unrecognized_usage,
            request_uses: Some(request_uses).filter(|uses| !uses.is_empty()),
            billing: crate::backend::bounded_billing(
                codex_billing(
                    self.provider.as_deref(),
                    self.plan_quota.as_ref().map(Option::as_deref),
                ),
                self.read_window,
            ),
            ..UsageDetail::default()
        }
        .into_option();
        let series = self.series.map(|series| series.finish(basis));
        CodexUsageFacts {
            tokens: self.tokens,
            accounting,
            model: self.latest_model,
            model_observation,
            model_selections,
            usage_detail,
            activity: self.activity,
            series,
        }
    }
}

/// Codex span figures, each the sum of its requests' shares, with what the
/// span's own token counts reported beside them. `requests` sums every
/// request's share, the whole the figures add up to.
#[derive(Default)]
pub(super) struct CodexSpans {
    previous: Option<Tokens>,
    response: Option<(String, Option<Tokens>)>,
    model: Option<Model>,
    figures: BTreeMap<usize, CodexSpanFigure>,
    requests: TokenTotals,
    restarts: usize,
    outside: usize,
}

#[derive(Default)]
struct CodexSpanFigure {
    tokens: TokenTotals,
    since_reset: bool,
    model: Option<Model>,
    /// The model ids in effect at the span's requests.
    models: BTreeSet<String>,
    /// Each model's share of the span, by model id and effort, and how many
    /// requests made it.
    split: BTreeMap<(String, Option<String>), (TokenTotals, usize)>,
    /// Requests made before any model was in effect.
    unattributed: usize,
    context_window: Option<u64>,
    rate_limits: Option<RateLimits>,
    unrecognized_usage: usize,
    /// Each request of the span, kept for price-table terms priced by the
    /// request.
    uses: crate::pricing::RequestUses,
}

/// One request's counters in disjoint categories, for pricing.
fn counters_disjoint(share: Counters) -> Option<DisjointTokens> {
    let (input, output, reasoning, cache_read, cache_write) = share;
    codex_disjoint(Some(&Tokens {
        input,
        output,
        reasoning,
        cache_read,
        cache_write,
    }))
}

type Counters = (
    Option<u64>,
    Option<u64>,
    Option<u64>,
    Option<u64>,
    Option<u64>,
);

impl CodexSpanFigure {
    /// Count one request's share under the model in effect when it was made.
    fn add(
        &mut self,
        model: Option<&Model>,
        share: Counters,
        at: Option<chrono::DateTime<chrono::Utc>>,
    ) {
        match counters_disjoint(share) {
            Some(disjoint) => {
                self.uses.push(at, model, &disjoint);
            }
            None => self.uses.discard(),
        }
        let (input, output, reasoning, cache_read, cache_write) = share;
        self.tokens
            .add(input, output, reasoning, cache_read, cache_write);
        self.model = model.cloned();
        let Some(model) = model else {
            self.unattributed += 1;
            return;
        };
        self.models.insert(model.id.clone());
        let (tokens, requests) = self
            .split
            .entry((model.id.clone(), model.variant.clone()))
            .or_default();
        tokens.add(input, output, reasoning, cache_read, cache_write);
        *requests += 1;
    }

    /// The span's model shares, where it is not one model's whole: more
    /// than one model served it, or a request no model was in effect for.
    fn shares(&mut self) -> Option<Vec<ModelUsage>> {
        if self.split.len() <= 1 && self.unattributed == 0 {
            return None;
        }
        let shares = std::mem::take(&mut self.split)
            .into_iter()
            .map(|((model, variant), (tokens, requests))| {
                let (tokens, measurement_coverage) = tokens.finish_covered();
                ModelUsage {
                    list_price_estimate: None,
                    cache_write_by_ttl: None,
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
        (!shares.is_empty()).then_some(shares)
    }
}

impl CodexSpans {
    pub(super) fn observe_gap(&mut self) {
        self.model = None;
        self.response = None;
    }

    pub(super) fn observe(&mut self, value: &Value, placer: &mut Placer) {
        let at = timestamp(&value["timestamp"]);
        if value["type"] == "turn_context" {
            let payload = &value["payload"];
            self.model = payload["model"].as_str().map(|id| Model {
                id: id.to_owned(),
                variant: turn_context_effort(payload)
                    .filter(|effort| !effort.is_empty())
                    .map(str::to_owned),
            });
        } else if value["type"] == "token_usage_record" {
            let payload = &value["payload"];
            self.response = payload["response_id"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= MAX_IDENTITY_BYTES)
                .map(|id| (id.to_owned(), tokens_from_object(&payload["usage"])));
        } else if let Some(total) = codex_tokens(value) {
            let change = self
                .previous
                .as_ref()
                .map(|previous| compare_totals(previous, &total));
            let previous = self.previous.replace(total.clone());
            if matches!(change, Some(TotalChange::Unchanged)) {
                return;
            }
            let reset = matches!(change, Some(TotalChange::Reset));
            let base = previous.filter(|_| !reset).unwrap_or(Tokens {
                input: Some(0),
                output: Some(0),
                reasoning: Some(0),
                cache_read: Some(0),
                cache_write: Some(0),
            });
            // A cumulative counter never falls within an epoch, so one that
            // stands at zero moved by zero even where the base did not write it.
            let moved = |base: Option<u64>, total: Option<u64>| match (base, total?) {
                (_, 0) => Some(0),
                (base, total) => Some(total.saturating_sub(base?)),
            };
            let last = codex_last_tokens(value);
            let response = self
                .response
                .take()
                .filter(|(_, usage)| usage.is_some() && *usage == last)
                .map(|(id, _)| id);
            let request = (
                moved(base.input, total.input),
                moved(base.output, total.output),
                moved(base.reasoning, total.reasoning),
                moved(base.cache_read, total.cache_read),
                moved(base.cache_write, total.cache_write),
            );
            self.requests
                .add(request.0, request.1, request.2, request.3, request.4);
            self.restarts += usize::from(reset);
            for index in placer.request(at, response.as_deref()) {
                let figure = self.figures.entry(index).or_default();
                figure.add(self.model.as_ref(), request, at);
                figure.since_reset |= reset;
                if let Some(window) = codex_context_window(value) {
                    figure.context_window = Some(window);
                }
                if let Some(limits) = codex_rate_limits(value) {
                    figure.rate_limits = Some(limits);
                }
            }
        } else if codex_unread_usage(value) {
            for index in placer.record(at, MeasurementReason::UnrecognizedUsage) {
                self.figures.entry(index).or_default().unrecognized_usage += 1;
            }
        }
    }

    /// Place what one record establishes, once `records` has observed it:
    /// the requests it settled outside the cumulative total, then its own.
    /// The span read and the transcript read count requests through here.
    pub(super) fn place_record(
        &mut self,
        records: &mut CodexRecords,
        value: &Value,
        placer: &mut Placer,
    ) {
        for request in records.take_outside() {
            self.place_outside(request, placer);
        }
        self.observe(value, placer);
    }

    /// Place the requests the end of the read leaves outside the total.
    pub(super) fn place_end(&mut self, records: &mut CodexRecords, placer: &mut Placer) {
        records.settle_end();
        for request in records.take_outside() {
            self.place_outside(request, placer);
        }
    }

    /// A usage record the cumulative total never moved for is a request of
    /// its own, measured by its own usage.
    fn place_outside(&mut self, request: UsageRequest, placer: &mut Placer) {
        let usage = &request.usage;
        self.requests.add(
            usage.input,
            usage.output,
            usage.reasoning,
            usage.cache_read,
            usage.cache_write,
        );
        self.outside += 1;
        for index in placer.request(request.at, Some(&request.response_id)) {
            self.figures.entry(index).or_default().add(
                request.model.as_ref(),
                (
                    usage.input,
                    usage.output,
                    usage.reasoning,
                    usage.cache_read,
                    usage.cache_write,
                ),
                request.at,
            );
        }
    }

    /// The whole the figures add up to sums every request's share. It
    /// differs from the total `usage --full` keeps where the total restarted
    /// (that total covers the requests since the last restart) or never
    /// moved for a request.
    pub(super) fn whole(&self, whole: &mut Session) -> Vec<String> {
        let (tokens, measurement_coverage) = self.requests.clone().finish_covered();
        let coverage = if self.restarts > 0 {
            AccountingCoverage::SinceReset
        } else {
            whole
                .accounting
                .as_ref()
                .map_or(AccountingCoverage::Session, |accounting| {
                    accounting.coverage
                })
        };
        whole.accounting = accounting_for(
            tokens.as_ref(),
            None,
            &measurement_coverage,
            AccountingBasis::SummedRequests,
            coverage,
        );
        whole.tokens = tokens;
        let detail = whole.usage_detail.get_or_insert_with(Default::default);
        detail.measurement_incomplete = known_subtotal_notes(&measurement_coverage);
        detail.measurement_coverage = measurement_coverage;
        let mut notes = Vec::new();
        if self.restarts > 0 {
            notes.push(format!(
                "Codex's cumulative total restarted {} time(s); the whole here sums every \
                 request across the restarts, while `usage --full` keeps the total recorded \
                 since the last restart.",
                self.restarts
            ));
        }
        if self.outside > 0 {
            notes.push(format!(
                "{} request(s) the cumulative total never moved for are counted by their own \
                 usage; the recorded total `usage --full` keeps omits them, and its \
                 `attribution.outside_total` names them.",
                self.outside
            ));
        }
        notes
    }

    pub(super) fn finish(
        mut self,
        session: &Session,
        whole: &Session,
        count: usize,
    ) -> Vec<Session> {
        (0..count)
            .map(|index| {
                let mut figure = self.figures.remove(&index).unwrap_or_default();
                let by_model = figure.shares();
                let (tokens, measurement_coverage) = figure.tokens.finish_covered();
                let mut span = session.clone();
                span.accounting = accounting_for(
                    tokens.as_ref(),
                    None,
                    &measurement_coverage,
                    AccountingBasis::SummedRequests,
                    if figure.since_reset {
                        AccountingCoverage::SinceReset
                    } else {
                        AccountingCoverage::Session
                    },
                );
                span.tokens = tokens;
                span.cost = None;
                span.usage_detail = UsageDetail {
                    context_window: figure.context_window,
                    rate_limits: figure.rate_limits,
                    measurement_incomplete: known_subtotal_notes(&measurement_coverage),
                    measurement_coverage,
                    unrecognized_usage: figure.unrecognized_usage,
                    by_model,
                    request_uses: Some(std::mem::take(&mut figure.uses))
                        .filter(|uses| !uses.is_empty()),
                    ..UsageDetail::default()
                }
                .into_option();
                span.model = figure.model;
                // A span served by more than one model, or holding a request
                // no model was in effect for, says so beside its split.
                let mixed = figure.models.len() > 1;
                span.model_observation =
                    (mixed || figure.unattributed > 0).then_some(ModelObservationStatus {
                        mixed,
                        head_read: true,
                        attribution_uncertain: true,
                        distinct_observed: Some(figure.models.len()),
                    });
                span.model_selections = Vec::new();
                crate::span::keep_identity(&mut span, whole);
                span
            })
            .collect()
    }
}

pub(super) struct CodexUsageFacts {
    pub(super) tokens: Option<Tokens>,
    pub(super) accounting: Option<crate::model::Accounting>,
    pub(super) model: Option<Model>,
    pub(super) model_observation: Option<ModelObservationStatus>,
    pub(super) model_selections: Vec<crate::model::ModelSelectionSpan>,
    pub(super) usage_detail: Option<UsageDetail>,
    pub(super) activity: ActivityRange,
    pub(super) series: Option<UsageObservationSeries>,
}

fn tokens_from_object(value: &Value) -> Option<Tokens> {
    let object = value.as_object()?;
    let mut totals = TokenTotals::default();
    totals.add(
        object.get("input_tokens").and_then(Value::as_u64),
        object.get("output_tokens").and_then(Value::as_u64),
        object
            .get("reasoning_output_tokens")
            .and_then(Value::as_u64),
        object.get("cached_input_tokens").and_then(Value::as_u64),
        object
            .get("cache_write_input_tokens")
            .and_then(Value::as_u64),
    );
    totals.finish()
}

/// One observation's request counters in disjoint categories. Codex
/// records no TTL for its cache writes.
fn codex_disjoint(tokens: Option<&Tokens>) -> Option<DisjointTokens> {
    let convention = TokenConvention::of("codex")?;
    tokens.map(|tokens| DisjointTokens::from_native(tokens, convention, None))
}

fn codex_last_tokens(value: &Value) -> Option<Tokens> {
    if !is_token_count(value) {
        return None;
    }
    tokens_from_object(&value["payload"]["info"]["last_token_usage"])
}

fn supports_single_legacy_request(total: &Tokens, last: Option<&Tokens>) -> bool {
    last.is_some_and(|last| total == last)
}

/// How far each counter of a cumulative total moved, where both totals
/// recorded it.
fn total_move(previous: &Tokens, total: &Tokens) -> Tokens {
    let moved = |previous: Option<u64>, total: Option<u64>| total?.checked_sub(previous?);
    Tokens {
        input: moved(previous.input, total.input),
        output: moved(previous.output, total.output),
        reasoning: moved(previous.reasoning, total.reasoning),
        cache_read: moved(previous.cache_read, total.cache_read),
        cache_write: moved(previous.cache_write, total.cache_write),
    }
}

/// Whether two figures agree on every counter both record, and both record
/// at least one.
fn same_counters(left: &Tokens, right: &Tokens) -> bool {
    let pairs = [
        (left.input, right.input),
        (left.output, right.output),
        (left.reasoning, right.reasoning),
        (left.cache_read, right.cache_read),
        (left.cache_write, right.cache_write),
    ];
    pairs.iter().any(|pair| matches!(pair, (Some(_), Some(_))))
        && pairs.iter().all(|pair| match pair {
            (Some(left), Some(right)) => left == right,
            _ => true,
        })
}

enum TotalChange {
    Advance,
    Reset,
    Unchanged,
    Incomparable,
}

fn compare_totals(previous: &Tokens, current: &Tokens) -> TotalChange {
    let pairs = [
        (previous.input, current.input),
        (previous.output, current.output),
        (previous.reasoning, current.reasoning),
        (previous.cache_read, current.cache_read),
        (previous.cache_write, current.cache_write),
    ];
    let mut comparable = false;
    let mut increased = false;
    let mut decreased = false;
    for (previous, current) in pairs {
        if let (Some(previous), Some(current)) = (previous, current) {
            comparable = true;
            increased |= current > previous;
            decreased |= current < previous;
        }
    }
    if !comparable {
        TotalChange::Incomparable
    } else if decreased {
        TotalChange::Reset
    } else if increased {
        TotalChange::Advance
    } else {
        TotalChange::Unchanged
    }
}

/// A request the cumulative total never moved for, spent when it was
/// recorded.
fn outside_use(request: &UsageRequest) -> Option<crate::allowance::TimedUse> {
    let usage = &request.usage;
    let cache_read = usage.cache_read.unwrap_or(0);
    let cache_write = usage.cache_write.unwrap_or(0);
    Some(crate::allowance::TimedUse {
        at: request.at?,
        uncached_input: usage
            .input
            .unwrap_or(0)
            .saturating_sub(cache_read.saturating_add(cache_write)),
        cache_read,
        cache_write,
        output: usage.output.unwrap_or(0),
        reasoning: usage.reasoning.unwrap_or(0),
    })
}

/// A counted usage record: its own usage, when it was recorded, and the
/// model in effect.
struct UsageRequest {
    usage: Tokens,
    at: Option<chrono::DateTime<chrono::Utc>>,
    response_id: String,
    model: Option<Model>,
    /// Its position among the requests kept for pricing.
    kept: Option<usize>,
}

pub(super) struct CodexRecords {
    pub(super) observer: CodexUsageObserver,
}

impl CodexRecords {
    pub(super) fn new(path: &Path, read_window: bool) -> Self {
        Self {
            observer: CodexUsageObserver::new(path, read_window, None),
        }
    }

    /// Records whose reader places the requests the cumulative total never
    /// moved for, taking them as each record settles them.
    pub(super) fn placing_outside(path: &Path) -> Self {
        let mut records = Self::new(path, false);
        records.observer.outside = Some(Vec::new());
        records
    }

    /// The requests settled outside the total since the last call.
    fn take_outside(&mut self) -> Vec<UsageRequest> {
        self.observer
            .outside
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    /// Settle what the end of the read leaves unsettled.
    fn settle_end(&mut self) {
        self.observer.settle_end();
    }

    pub(super) fn with_series(
        path: &Path,
        read_window: bool,
        options: UsageObservationOptions,
    ) -> Self {
        Self {
            observer: CodexUsageObserver::new(path, read_window, Some(options.limit)),
        }
    }

    pub(super) fn observe(&mut self, value: &Value, span: Option<ByteSpan>, revision: &str) {
        self.observer.observe(value, span, revision);
    }

    pub(super) fn set_read_window(&mut self, read_window: bool) {
        self.observer.read_window = read_window;
    }

    pub(super) fn observe_gap(&mut self, gap: &ReadGap) {
        self.observer.observe_gap(gap);
    }

    pub(super) fn observe_read_gap(&mut self, gap: &ReadGap) {
        self.observer.observe_read_gap(gap);
    }

    pub(super) fn observe_read(
        &mut self,
        values: &[Value],
        spans: &[ByteSpan],
        gaps: &[ReadGap],
        revision: &str,
    ) {
        let mut gaps = gaps.iter().peekable();
        for (value, span) in values.iter().zip(spans.iter().copied()) {
            while gaps.peek().is_some_and(|gap| gap.span.end <= span.start) {
                self.observe_gap(gaps.next().expect("peeked gap"));
            }
            self.observe(value, Some(span), revision);
        }
        for gap in gaps {
            self.observe_read_gap(gap);
        }
    }

    pub(super) fn finish(self) -> CodexUsageFacts {
        self.observer.finish()
    }

    pub(super) fn apply(self, session: &mut Session) -> Option<UsageObservationSeries> {
        let facts = self.finish();
        session.accounting = facts.accounting;
        session.tokens = facts.tokens;
        let copies = session
            .usage_detail
            .as_ref()
            .and_then(|detail| detail.copy_evidence.clone());
        session.usage_detail = facts.usage_detail;
        if let Some(copies) = copies {
            session.record_copy_evidence(copies);
        }
        session.model = facts.model;
        session.model_observation = facts.model_observation;
        session.model_selections = facts.model_selections;
        facts.activity.apply(session);
        facts.series
    }
}

/// The cumulative session totals a `token_count` event carries. Codex writes
/// one after every model response with `info.total_token_usage` as the running
/// total and `info.last_token_usage` as that response alone; the total is what
/// the normalized counters mean, so the newest event in the read window is the
/// session's accounting so far. An event without usage carries no answer and
/// is passed over for an older one. Counters Codex did not write stay absent;
/// a counter it wrote as zero is zero.
fn codex_tokens(value: &Value) -> Option<Tokens> {
    if !is_token_count(value) {
        return None;
    }
    let usage = value["payload"]["info"]["total_token_usage"].as_object()?;
    let counter = |name: &str| usage.get(name).and_then(Value::as_u64);
    let mut totals = TokenTotals::default();
    totals.add(
        counter("input_tokens"),
        counter("output_tokens"),
        counter("reasoning_output_tokens"),
        counter("cached_input_tokens"),
        counter("cache_write_input_tokens"),
    );
    totals.finish()
}

/// The context window the newest `token_count` event naming one reports.
/// Events carrying no `info` say nothing about it and are passed over.
fn codex_context_window(value: &Value) -> Option<u64> {
    is_token_count(value)
        .then(|| value["payload"]["info"]["model_context_window"].as_u64())
        .flatten()
}

/// The provider quota the newest `token_count` event carrying one observed.
/// It rides alongside `info` and describes the account rather than this
/// session, so it is reported as its own fact and never mixed into the
/// session's counters.
fn codex_rate_limits(value: &Value) -> Option<RateLimits> {
    if !is_token_count(value) {
        return None;
    }
    let limits = &value["payload"]["rate_limits"];
    let window = |name: &str| {
        let window = &limits[name];
        window["used_percent"]
            .is_number()
            .then(|| RateWindow {
                used_percent: window["used_percent"].clone(),
                window_minutes: window["window_minutes"].as_u64(),
                resets_at: window["resets_at"].as_i64().and_then(epoch_seconds),
            })
            .or_else(|| {
                window["used_percent"].as_str().map(|_| RateWindow {
                    used_percent: window["used_percent"].clone(),
                    window_minutes: window["window_minutes"].as_u64(),
                    resets_at: window["resets_at"].as_i64().and_then(epoch_seconds),
                })
            })
    };
    let credits = limits["credits"].as_object().map(|credits| Credits {
        balance: credits.get("balance").cloned(),
        has_credits: credits.get("has_credits").and_then(Value::as_bool),
        unlimited: credits.get("unlimited").and_then(Value::as_bool),
    });
    let mut limits = RateLimits {
        primary: window("primary"),
        secondary: window("secondary"),
        plan: limits["plan_type"].as_str().map(str::to_owned),
        credits: credits.filter(|credits| !credits.is_empty()),
        spend_control_reached: limits["spend_control_reached"].as_bool(),
        rate_limit_reached: limits["rate_limit_reached"].as_bool(),
        rate_limit_reached_type: limits["rate_limit_reached_type"]
            .as_str()
            .map(str::to_owned),
        observed_at: None,
    };
    if !limits.is_empty() {
        limits.observed_at = timestamp(&value["timestamp"]);
    }
    (!limits.is_empty()).then_some(limits)
}

fn epoch_seconds(seconds: i64) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::from_timestamp(seconds, 0)
}

/// Whether a record carries codex's usage shape, a `payload.usage` object
/// holding a token counter or a `payload.info` holding a running or
/// per-response token usage, on a record that is neither a
/// `token_usage_record` nor a `token_count` event, the two the usage
/// readings count.
fn codex_unread_usage(value: &Value) -> bool {
    let payload = &value["payload"];
    let counted = value["type"] == "token_usage_record" || is_token_count(value);
    !counted
        && (payload["usage"].as_object().is_some_and(|usage| {
            [
                "input_tokens",
                "output_tokens",
                "reasoning_output_tokens",
                "cached_input_tokens",
                "cache_write_input_tokens",
                "total_tokens",
            ]
            .iter()
            .any(|counter| usage.get(*counter).is_some_and(Value::is_number))
        }) || ["total_token_usage", "last_token_usage"]
            .iter()
            .any(|usage| payload["info"][*usage].is_object()))
}

fn is_token_count(value: &Value) -> bool {
    value["type"] == "event_msg" && value["payload"]["type"] == "token_count"
}

/// Each token count that moves the cumulative total is one request whose
/// tokens are the move, and each usage record the total never moved for
/// is one spent at its own timestamp, as a span reads them. Each
/// `rate_limits` window that reports a used percent is an observation of
/// its pool: the account `session_meta` names, the limit, the plan, the
/// window and its length. A request recorded without a time is counted
/// untimed, never folded into the next timed one.
pub(super) fn allowance_timeline(session: &Session) -> Result<Option<crate::allowance::Timeline>> {
    use crate::allowance::{PoolKey, RateObservation, TimedUse};
    use crate::window::QuotaKind;
    let path = crate::backend::session_file_path(session)
        .ok_or_else(|| anyhow!("codex session {} has no file locator", session.id))?;
    let state = std::cell::RefCell::new((
        crate::allowance::Timeline::default(),
        None::<String>,
        None::<Tokens>,
        CodexRecords::placing_outside(path),
    ));
    let mut identity = crate::backend::NativeIdentity::new("codex", &session.id);
    stream_jsonl_with_gaps(
        path,
        None,
        |value, _, revision| {
            identity.check(value)?;
            let (timeline, account, previous, records) = &mut *state.borrow_mut();
            records.observe(value, None, revision);
            for request in records.take_outside() {
                match outside_use(&request) {
                    Some(spent) => timeline.requests.push(spent),
                    None => timeline.untimed += 1,
                }
            }
            if value["type"] == "session_meta"
                && account.is_none()
                && !inherited_meta(value, &session.id)
            {
                *account = value["payload"]["creator_account_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
            }
            if !is_token_count(value) {
                return Ok(false);
            }
            // A total without a time still moves the running total, so the
            // next request's move is its own; its own move is untimed.
            let at = timestamp(&value["timestamp"]);
            if let Some(total) = codex_tokens(value) {
                let change = previous
                    .as_ref()
                    .map(|previous| compare_totals(previous, &total));
                let base = previous.replace(total.clone());
                if !matches!(change, Some(TotalChange::Unchanged)) {
                    let base = base.filter(|_| !matches!(change, Some(TotalChange::Reset)));
                    let moved = |pick: fn(&Tokens) -> Option<u64>| {
                        let now = pick(&total).unwrap_or(0);
                        now.saturating_sub(base.as_ref().and_then(pick).unwrap_or(0))
                    };
                    let input = moved(|tokens| tokens.input);
                    let cache_read = moved(|tokens| tokens.cache_read);
                    let cache_write = moved(|tokens| tokens.cache_write);
                    match at {
                        Some(at) => timeline.requests.push(TimedUse {
                            at,
                            uncached_input: input
                                .saturating_sub(cache_read.saturating_add(cache_write)),
                            cache_read,
                            cache_write,
                            output: moved(|tokens| tokens.output),
                            reasoning: moved(|tokens| tokens.reasoning),
                        }),
                        None => timeline.untimed += 1,
                    }
                }
            }
            let Some(at) = at else {
                return Ok(false);
            };
            let limits = &value["payload"]["rate_limits"];
            for (quota, name) in [
                (QuotaKind::Primary, "primary"),
                (QuotaKind::Secondary, "secondary"),
            ] {
                let window = &limits[name];
                let Some(used_percent) = window["used_percent"].as_f64() else {
                    continue;
                };
                timeline.observations.push(RateObservation {
                    at,
                    pool: PoolKey {
                        harness: "codex".to_owned(),
                        account: account.clone(),
                        limit: limits["limit_id"].as_str().map(str::to_owned),
                        plan: limits["plan_type"].as_str().map(str::to_owned),
                        window: quota,
                        window_minutes: window["window_minutes"].as_u64(),
                    },
                    used_percent,
                    resets_at: window["resets_at"].as_i64().and_then(epoch_seconds),
                });
            }
            Ok(false)
        },
        |gap| {
            let (_, _, _, records) = &mut *state.borrow_mut();
            records.observe_gap(gap);
        },
    )?;
    let (mut timeline, account, _, mut records) = state.into_inner();
    records.settle_end();
    for request in records.take_outside() {
        match outside_use(&request) {
            Some(spent) => timeline.requests.push(spent),
            None => timeline.untimed += 1,
        }
    }
    timeline.account = account;
    Ok(Some(timeline))
}
