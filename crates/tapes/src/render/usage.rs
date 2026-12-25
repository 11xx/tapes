//! Human-readable renderers for usage, window, allowance, and forecast views.

use agent_tapes_core::measurement::{MeasurementCompleteness, COUNTERS};
use agent_tapes_core::model::{
    human_timestamp, Accounting, AccountingBasis, AccountingCoverage, AccountingSelection,
    CacheWrites, Cost, CostCoverage, DisjointTokens, InputConvention, OutputConvention,
    TokenConvention, Tokens, SUMMED_CATEGORIES,
};
use agent_tapes_core::overlap::Disjointness;
use agent_tapes_core::pricing::ListPriceEstimate;
use agent_tapes_core::reconcile::{CounterStatus, Reconciliation, SourceRole};
use agent_tapes_core::span::{Instant, SpanBounds, SpanPlacement};
use agent_tapes_core::unexplained::{ExplainedBy, Placement, Unexplained, UnexplainedModel};
use agent_tapes_core::usage::{
    Consumption, ConsumptionEventKeys, ConsumptionEventMeasurement, DisjointSum, Durations,
    GroupBy, GroupKey, ModelUsage, ObservationClassification, RateLimits, RateWindow,
    RecordedUsage, RequestDimensions, TurnCoverage, UsageAttribution, UsageObservation, UsageTally,
    UsageView,
};
use agent_tapes_core::window::WindowRecord;
use agent_tapes_core::UsageSummary;

use super::transcript::{render_notes, render_truncation_notes};
use super::{serde_kebab, source_harness};

/// One line per fact, and a fact the harness did not record has no line.
/// The closing notes are `show`'s, because the read behind them is the same.
fn render_span(span: &SpanPlacement) -> String {
    let bounds = match span.bounds {
        Some(SpanBounds::Time { from, to }) => format!(
            "{} .. {}",
            from.map_or_else(|| "start".to_owned(), |from| from.to_rfc3339()),
            to.map_or_else(|| "end".to_owned(), |to| to.to_rfc3339())
        ),
        Some(SpanBounds::Requests { first, last }) => format!(
            "requests {}..{}",
            first.map_or_else(String::new, |first| first.to_string()),
            last.map_or_else(String::new, |last| last.to_string())
        ),
        None => "remainder".to_owned(),
    };
    let mut out = format!(
        "span: {bounds}: {} of {} requests\n",
        span.requests, span.session_requests
    );
    for (label, request) in [("first", &span.first), ("last", &span.last)] {
        if let Some(request) = request {
            out.push_str(&format!("span {label}: request {}", request.ordinal));
            if let Some(at) = request.timestamp {
                out.push_str(&format!(" at {}", at.to_rfc3339()));
            }
            if let Some(id) = &request.id {
                out.push_str(&format!(" ({id})"));
            }
            out.push('\n');
        }
    }
    if span.unplaced > 0 {
        out.push_str(&format!(
            "span unplaced: {} requests or records could not be placed for or against it\n",
            span.unplaced
        ));
    }
    if span.overlapped > 0 {
        out.push_str(&format!(
            "span overlapped: {} requests are in another span too\n",
            span.overlapped
        ));
    }
    out
}

pub(crate) fn render_usage(usage: &UsageView) -> String {
    let mut out = format!(
        "session: {} {}",
        source_harness(&usage.session.source),
        usage.session.id
    );
    if let Some(model) = &usage.session.model {
        out.push_str(&format!(" {}", model.identity()));
    }
    out.push('\n');
    if let Some(span) = &usage.span {
        out.push_str(&render_span(span));
    }
    if let Some(tokens) = &usage.tokens {
        out.push_str(&format!("tokens: {}\n", render_tokens(tokens)));
    }
    if let Some(disjoint) = &usage.disjoint {
        out.push_str(&render_disjoint(disjoint));
    }
    if let Some(cost) = &usage.cost {
        out.push_str(&format!("cost: {}\n", render_cost(cost)));
    }
    if let Some(estimate) = &usage.list_price_estimate {
        out.push_str(&render_estimate_lines("", estimate));
    }
    if let Some(coverage) = &usage.cost_coverage {
        out.push_str(&format!(
            "cost coverage: {}\n",
            render_cost_coverage(coverage)
        ));
    }
    render_measurement_coverage(
        &mut out,
        coverage_label(usage.accounting.as_ref()),
        &usage.measurement_coverage,
    );
    if !usage.measurement_incomplete.is_empty() {
        out.push_str(&format!(
            "measurement incomplete: {}\n",
            usage.measurement_incomplete.join(", ")
        ));
    }
    render_completeness(&mut out, "", &usage.measurement_completeness);
    if usage.request_failures > 0 {
        out.push_str(&format!(
            "failed request observations: {}; consumption unknown\n",
            usage.request_failures
        ));
    }
    if usage.unrecognized_usage > 0 {
        out.push_str(&format!(
            "unrecognized records carrying usage: {}; their consumption is in no counter\n",
            usage.unrecognized_usage
        ));
    }
    if let Some(recorded) = &usage.recorded_total {
        out.push_str(&render_recorded_usage(recorded));
    }
    if let Some(accounting) = &usage.accounting {
        let within = if usage.span.is_some() {
            ", within the span"
        } else {
            ""
        };
        out.push_str(&format!(
            "accounting: {}{within}\n",
            render_accounting(accounting)
        ));
    }
    if let Some(status) = &usage.session.model_observation {
        out.push_str(&format!(
            "model observations: mixed={}, attribution-uncertain={}{}\n",
            status.mixed,
            status.attribution_uncertain,
            status
                .distinct_observed
                .map_or_else(String::new, |count| format!(", {count} distinct observed"))
        ));
    }
    let turns = &usage.turns;
    out.push_str(&format!(
        "turns: {} total, {} user, {} assistant, {} tool, {} reasoning, covering {}\n",
        turns.total,
        turns.user,
        turns.assistant,
        turns.tool,
        turns.reasoning,
        match turns.coverage {
            TurnCoverage::Session => "the whole session",
            TurnCoverage::ReadWindow => "the bounded read window",
        }
    ));
    if let Some(context_window) = usage.context_window {
        out.push_str(&format!("context window: {context_window} tokens\n"));
    }
    if let Some(rate_limits) = &usage.rate_limits {
        render_rate_limits(&mut out, rate_limits);
    }
    if let Some(durations) = &usage.durations_ms {
        out.push_str(&format!("durations: {}\n", render_durations(durations)));
    }
    for model in usage.by_model.iter().flatten() {
        out.push_str(&render_model_usage(model));
    }
    if let Some(unexplained) = &usage.unexplained {
        out.push_str(&render_unexplained("", unexplained));
    }
    if let Some(attribution) = &usage.attribution {
        out.push_str(&render_attribution(attribution));
    }
    if let Some(requests) = &usage.requests {
        out.push_str(&render_request_dimensions(requests));
    }
    if let Some(consumption) = &usage.consumption {
        out.push_str(&render_consumption(consumption));
    }
    if let Some(reconciliation) = &usage.reconciliation {
        out.push_str(&render_reconciliation(reconciliation));
    }
    if let Some(keys) = &usage.consumption_event_keys {
        out.push_str(&render_consumption_keys(keys));
    }
    if let Some(series) = &usage.series {
        out.push_str(&format!(
            "series: {} observations returned of {}; basis and counted status are read-local\n",
            series.returned, series.observed
        ));
        if series.omissions.row_cap > 0
            || series.omissions.byte_budget > 0
            || series.omissions.oversized_row > 0
        {
            out.push_str(&format!(
                "series omissions: row-cap {}, byte-budget {}, oversized {}\n",
                series.omissions.row_cap,
                series.omissions.byte_budget,
                series.omissions.oversized_row
            ));
        }
        for row in &series.rows {
            out.push_str(&render_observation(row));
        }
    }
    render_truncation_notes(&mut out, &usage.truncation);
    render_notes(&mut out, &usage.notes);
    if let Some(read) = usage.read.as_ref().filter(|read| {
        read.projection_options
            .iter()
            .any(|option| option == "full")
    }) {
        let length = match read.coordinate_domain.as_str() {
            "opencode-message" => format!("{} messages", read.source_length),
            _ => format!("source length {} bytes", read.source_length),
        };
        out.push_str(&format!(
            "Read evidence: the whole recording was streamed; {length}.\n"
        ));
    }
    out
}

pub(crate) fn render_tokens(tokens: &Tokens) -> String {
    [
        ("input", tokens.input),
        ("output", tokens.output),
        ("reasoning", tokens.reasoning),
        ("cache read", tokens.cache_read),
        ("cache write", tokens.cache_write),
    ]
    .into_iter()
    .filter_map(|(name, count)| count.map(|count| format!("{name} {count}")))
    .collect::<Vec<_>>()
    .join(", ")
}

/// The disjoint categories and the native convention they were mapped from.
fn render_disjoint(disjoint: &DisjointTokens) -> String {
    let mut out = format!(
        "disjoint: {} [{}]\n",
        render_categories(&DisjointCells {
            uncached_input: disjoint.uncached_input,
            cache_read: disjoint.cache_read,
            cache_write: disjoint.cache_write.as_ref(),
            output: disjoint.output,
            reasoning: disjoint.reasoning,
            total: disjoint.total,
        }),
        render_convention(&disjoint.convention)
    );
    if !disjoint.missing.is_empty() {
        out.push_str(&format!(
            "disjoint missing: {}\n",
            disjoint.missing.join(", ")
        ));
    }
    render_disjoint_subtotals(
        &mut out,
        "disjoint",
        &DisjointCells {
            uncached_input: disjoint.uncached_input,
            cache_read: disjoint.cache_read,
            cache_write: disjoint.cache_write.as_ref(),
            output: disjoint.output,
            reasoning: disjoint.reasoning,
            total: disjoint.total,
        },
        &disjoint.measurement_completeness,
    );
    out
}

/// A line per incompletely measured category that holds a known amount,
/// then the categories and reasons that withheld the total.
fn render_disjoint_subtotals(
    out: &mut String,
    prefix: &str,
    cells: &DisjointCells<'_>,
    completeness: &MeasurementCompleteness,
) {
    for (category, present) in [
        ("uncached_input", cells.uncached_input.is_some()),
        ("cache_read", cells.cache_read.is_some()),
        ("cache_write", cells.cache_write.is_some()),
        ("output", cells.output.is_some()),
        ("reasoning", cells.reasoning.is_some()),
    ] {
        if let Some(reasons) = present
            .then(|| render_reasons(completeness, category))
            .flatten()
        {
            out.push_str(&format!("{prefix} {category}: known subtotal; {reasons}\n"));
        }
    }
    if cells.total.is_none() {
        if let Some(withheld) = render_withholders(completeness) {
            out.push_str(&format!("{prefix} total withheld: {withheld}\n"));
        }
    }
}

/// The disjoint categories one figure or one sum holds.
struct DisjointCells<'a> {
    uncached_input: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<&'a CacheWrites>,
    output: Option<u64>,
    reasoning: Option<u64>,
    total: Option<u64>,
}

fn render_categories(cells: &DisjointCells<'_>) -> String {
    let mut parts = Vec::new();
    if let Some(count) = cells.uncached_input {
        parts.push(format!("uncached input {count}"));
    }
    if let Some(count) = cells.cache_read {
        parts.push(format!("cache read {count}"));
    }
    if let Some(writes) = cells.cache_write {
        parts.push(format!("cache write {}", render_cache_writes(writes)));
    }
    if let Some(count) = cells.output {
        parts.push(match cells.reasoning {
            Some(reasoning) => format!("output {count} (reasoning {reasoning})"),
            None => format!("output {count}"),
        });
    }
    if let Some(total) = cells.total {
        parts.push(format!("total {total}"));
    }
    parts.join(", ")
}

fn render_cache_writes(writes: &CacheWrites) -> String {
    [
        ("5m", writes.ephemeral_5m),
        ("1h", writes.ephemeral_1h),
        ("TTL unrecorded", writes.ttl_unrecorded),
    ]
    .into_iter()
    .filter_map(|(name, count)| count.map(|count| format!("{name} {count}")))
    .collect::<Vec<_>>()
    .join(" + ")
}

fn render_convention(convention: &TokenConvention) -> String {
    let input = match convention.input {
        InputConvention::ExcludesCache => "input excludes cache",
        InputConvention::IncludesCacheRead => "input includes cache read",
    };
    let output = match convention.output {
        OutputConvention::IncludesReasoning => "output includes reasoning",
        OutputConvention::ExcludesReasoning => "output excludes reasoning",
    };
    format!("native {input}, {output}")
}

fn render_counts(counts: impl IntoIterator<Item = (impl AsRef<str>, usize)>) -> String {
    counts
        .into_iter()
        .map(|(name, count)| format!("{} {count}", name.as_ref()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What the read's requests recorded beside their tokens, one dimension per
/// clause; a dimension no request recorded has no clause.
fn render_request_dimensions(requests: &RequestDimensions) -> String {
    let mut parts = vec![format!("{} identified", requests.requests)];
    if requests.cache_write.total() > 0 {
        parts.push(format!(
            "cache write {}",
            render_cache_writes(&requests.cache_write)
        ));
    }
    for (name, values) in [
        ("service tier", &requests.service_tier),
        ("speed", &requests.speed),
        ("inference geo", &requests.inference_geo),
    ] {
        if !values.is_empty() {
            parts.push(format!(
                "{name} {}",
                render_counts(values.iter().map(|(value, count)| (value, *count)))
            ));
        }
    }
    for (name, count) in [
        ("web search", requests.web_search_requests),
        ("web fetch", requests.web_fetch_requests),
    ] {
        if let Some(count) = count {
            parts.push(format!("{name} {count}"));
        }
    }
    let mut out = format!("requests: {}\n", parts.join("; "));
    if !requests.missing.is_empty() {
        out.push_str(&format!(
            "requests missing: {}\n",
            render_counts(requests.missing.iter().map(|(name, count)| (name, *count)))
        ));
    }
    if !requests.conflicting.is_empty() {
        out.push_str(&format!(
            "requests conflicting: {}\n",
            render_counts(
                requests
                    .conflicting
                    .iter()
                    .map(|(name, count)| (name, *count))
            )
        ));
    }
    if requests.omitted_values > 0 {
        out.push_str(&format!(
            "requests omitted values: {}\n",
            requests.omitted_values
        ));
    }
    out
}

/// The recorded total, the identified union, and each counter's comparison,
/// then the per-model split and the sources read.
fn render_recorded_usage(recorded: &RecordedUsage) -> String {
    let mut out = format!(
        "set-aside recorded cost-state: {}\n",
        render_accounting(&recorded.accounting)
    );
    if let Some(tokens) = &recorded.tokens {
        out.push_str(&format!("  recorded tokens: {}\n", render_tokens(tokens)));
    }
    if let Some(cost) = &recorded.cost {
        out.push_str(&format!("  recorded cost: {}\n", render_cost(cost)));
    }
    if let Some(coverage) = &recorded.cost_coverage {
        out.push_str(&format!(
            "  recorded cost coverage: {}\n",
            render_cost_coverage(coverage)
        ));
    }
    for model in recorded.by_model.iter().flatten() {
        out.push_str(&format!("  recorded {}", render_model_usage(model)));
    }
    out
}

fn render_reconciliation(reconciliation: &Reconciliation) -> String {
    let mut out = format!("reconciliation: rules {}", reconciliation.rules);
    match &reconciliation.recorded {
        Some(recorded) => out.push_str(&format!(
            "; recorded total from the newest of {} cost-states, {} resets{}",
            recorded.observations,
            recorded.resets,
            if recorded.after_last_request {
                ""
            } else {
                ", comparison frontier unestablished"
            }
        )),
        None => out.push_str("; no recorded total"),
    }
    if let Some(recorded) = &reconciliation.recorded {
        if let Some(cost) = &recorded.cost {
            out.push_str(&format!(
                "; recorded cost {} [{}]",
                render_cost(cost),
                render_accounting(&recorded.accounting)
            ));
        }
        if let Some(coverage) = &recorded.cost_coverage {
            out.push_str(&format!(
                "; recorded cost coverage {}",
                render_cost_coverage(coverage)
            ));
        }
    }
    let identified = &reconciliation.identified;
    out.push_str(&format!(
        "; family request count {} across {} recordings; {} revised, {} conflicting identities{}\n",
        identified
            .requests
            .map_or_else(|| "unestablished".to_owned(), |count| count.to_string()),
        reconciliation.sources.len(),
        identified.revised,
        identified.conflicts,
        if identified.complete {
            ""
        } else {
            ", incomplete"
        }
    ));
    out.push_str(&format!(
        "request identity coverage: {}\n",
        identified.identity_coverage
    ));
    if !reconciliation.scope_established {
        out.push_str(&format!(
            "reconciliation scope: not established; missing {}\n",
            reconciliation.missing.join(", ")
        ));
    }
    for row in &reconciliation.counters {
        let figure =
            |value: Option<u64>| value.map_or_else(|| "-".to_owned(), |value| value.to_string());
        let status = match row.status {
            CounterStatus::Reconciled => "reconciled",
            CounterStatus::Discrepancy => "discrepancy",
            CounterStatus::Conflict => "conflict",
            CounterStatus::Withheld => "withheld",
        };
        out.push_str(&format!(
            "  {}: recorded {}, identified {}, difference {}, {status}{}\n",
            row.counter,
            figure(row.recorded),
            figure(row.identified),
            row.difference
                .map_or_else(|| "-".to_owned(), |difference| difference.to_string()),
            if row.reasons.is_empty() {
                String::new()
            } else {
                format!(" ({})", row.reasons.join(", "))
            }
        ));
    }
    if let Some(unkeyed) = &identified.unkeyed {
        out.push_str(&format!(
            "  without request identity: {}\n",
            render_tokens(unkeyed)
        ));
    }
    for model in &reconciliation.by_model {
        out.push_str(&format!(
            "  model {}: recorded {}; identified {} in {} requests\n",
            model.model,
            model
                .recorded
                .as_ref()
                .map_or_else(|| "-".to_owned(), render_tokens),
            model
                .identified
                .as_ref()
                .map_or_else(|| "-".to_owned(), render_tokens),
            model
                .requests
                .map_or_else(|| "unestablished".to_owned(), |count| count.to_string())
        ));
        if let Some(cost) = &model.cost {
            out.push_str(&format!(
                "    recorded cost: {} [{}]\n",
                render_cost(cost),
                model
                    .accounting
                    .as_ref()
                    .map_or_else(String::new, render_accounting)
            ));
        }
        if let Some(coverage) = &model.cost_coverage {
            out.push_str(&format!(
                "    recorded cost coverage: {}\n",
                render_cost_coverage(coverage)
            ));
        }
    }
    for source in &reconciliation.sources {
        let role = match source.role {
            SourceRole::Parent => "parent".to_owned(),
            SourceRole::Child => {
                format!("child {}", source.agent_id.as_deref().unwrap_or_default())
            }
        };
        out.push_str(&format!(
            "  source {role}: {}, {} records, {} local requests, {} without identity, {} answered without \
             request, {} failed{}{}\n",
            if source.complete { "complete" } else { "incomplete" },
            source.records,
            source.requests,
            source.unkeyed,
            source.unrequested,
            source.failed,
            if source.unrecognized_usage > 0 {
                format!(", {} unrecognized with usage", source.unrecognized_usage)
            } else {
                String::new()
            },
            source
                .error
                .as_ref()
                .map_or_else(String::new, |error| format!("; {error}"))
        ));
        if let Some(tokens) = &source.identified {
            out.push_str(&format!(
                "    local request tokens: {}\n",
                render_tokens(tokens)
            ));
        }
        if let Some(tokens) = &source.unkeyed_tokens {
            out.push_str(&format!(
                "    without request identity: {}\n",
                render_tokens(tokens)
            ));
        }
    }
    render_notes(&mut out, &reconciliation.notes);
    out
}

/// Four decimal places, so a fraction of a cent is neither rounded away nor
/// dressed up as more precision than the harness recorded. Every recorded
/// cost is the harness's own estimate on a basis the recording does not
/// state.
pub(crate) fn render_cost_coverage(coverage: &CostCoverage) -> String {
    format!("{}; {} zero-written requests, {} zero-written observations; any cost is a known priced subtotal",
        if coverage.complete { "complete" } else { "incomplete" },
        coverage.zero_written_requests, coverage.zero_written_observations)
}

/// A list-price estimate as one phrase: the amount or its bounds, marked
/// as an estimate from the caller's table, with the rows it used.
fn render_estimate(estimate: &ListPriceEstimate) -> String {
    let amount = match (estimate.amount, estimate.at_least, estimate.at_most) {
        (Some(amount), _, _) => format!("{amount:.4}"),
        (None, Some(low), Some(high)) => format!("{low:.4} to {high:.4}"),
        _ => "unpriced".to_owned(),
    };
    let models = estimate
        .models
        .iter()
        .map(|model| format!("{} effective {}", model.id, model.effective))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "list-price estimate {amount} {} (from the price table: {models})",
        estimate.currency
    )
}

pub(crate) fn estimate_incomplete(estimate: &ListPriceEstimate) -> Option<String> {
    render_incomplete_names(
        &estimate.measurement_completeness,
        &agent_tapes_core::pricing::PRICED_CATEGORIES,
        "priced categories",
    )
}

pub(crate) fn render_estimate_lines(prefix: &str, estimate: &ListPriceEstimate) -> String {
    let mut out = format!("{prefix}{}\n", render_estimate(estimate));
    for billing in &estimate.billing {
        use agent_tapes_core::pricing::BillingTerms;
        let terms = match (billing.terms, &billing.plan) {
            (BillingTerms::Subscription, Some(plan)) => {
                format!("{plan} plan, billed as subscription")
            }
            (BillingTerms::Api, Some(plan)) => format!("{plan} plan, billed as api"),
            (BillingTerms::Unestablished, Some(plan)) => format!(
                "{plan} plan, no plan rule, billing unestablished, between base and long-context rates"
            ),
            (BillingTerms::Subscription, None) => "subscription terms".to_owned(),
            (BillingTerms::Api, None) => "per-token API terms".to_owned(),
            (BillingTerms::Unestablished, None) => {
                "billing unestablished, between base and long-context rates".to_owned()
            }
        };
        out.push_str(&format!(
            "{prefix}list-price billing: {terms} ({})\n",
            billing.evidence
        ));
    }
    if let Some(incomplete) = estimate_incomplete(estimate) {
        out.push_str(&format!(
            "{prefix}list-price estimate completeness: {incomplete}\n"
        ));
    }
    out
}

pub(crate) fn render_cost(cost: &Cost) -> String {
    format!(
        "{:.4} USD (harness-calculated estimate, pricing basis not recorded)",
        cost.usd
    )
}

pub(crate) fn render_accounting(accounting: &Accounting) -> String {
    let basis = match accounting.basis {
        AccountingBasis::RecordedTotal => "a recorded total",
        AccountingBasis::SummedRequests => "a sum of per-request records",
    };
    let (selection, coverage) = match (accounting.selection, accounting.coverage) {
        (_, AccountingCoverage::SinceReset) => ("", "since the observed counter reset"),
        (None, AccountingCoverage::Session) => ("", "the whole session"),
        (None, AccountingCoverage::ReadWindow) => ("", "the bounded read window"),
        (Some(AccountingSelection::ActiveBranch), AccountingCoverage::Session) => {
            (" along the active branch", "the whole branch")
        }
        (Some(AccountingSelection::ActiveBranch), AccountingCoverage::ReadWindow) => (
            " along the active branch",
            "only the part of it the read could link",
        ),
        (Some(AccountingSelection::RetainedBranches), AccountingCoverage::Session) => {
            (" over every retained branch", "the whole recording")
        }
        (Some(AccountingSelection::RetainedBranches), AccountingCoverage::ReadWindow) => {
            (" over every retained branch", "the bounded read window")
        }
    };
    format!("{basis}{selection}, covering {coverage}")
}

/// What every retained branch consumed, beside the session's own counters
/// when those select one branch.
fn render_consumption(consumption: &Consumption) -> String {
    let mut figures = Vec::new();
    if let Some(tokens) = &consumption.tokens {
        figures.push(format!("tokens {}", render_tokens(tokens)));
    }
    if let Some(cost) = &consumption.cost {
        figures.push(format!("cost {}", render_cost(cost)));
    }
    if let Some(estimate) = &consumption.list_price_estimate {
        figures.push(render_estimate(estimate));
    }
    let events = &consumption.events;
    let identity = &consumption.identity;
    let mut out = format!(
        "consumption: {}; {}\n",
        figures.join(", "),
        render_accounting(&consumption.accounting)
    );
    if let Some(coverage) = &consumption.cost_coverage {
        out.push_str(&format!(
            "consumption cost coverage: {}\n",
            render_cost_coverage(coverage)
        ));
    }
    out.push_str(&format!(
        "consumption events: {} counted, {} on the active branch, {} on other branches, {} repeats\n",
        events.counted, events.active_branch, events.other_branches, events.repeats
    ));
    render_measurement_coverage(&mut out, "consumption", &consumption.measurement_coverage);
    render_completeness(
        &mut out,
        "consumption ",
        &consumption.measurement_completeness,
    );
    out.push_str(&format!(
        "consumption identity: {} by observed provider response (account namespace unestablished), {} by recording entry, {} unidentified",
        identity.provider_response, identity.recording_entry, identity.unidentified
    ));
    if let Some(parent) = &identity.forked_from {
        out.push_str(&format!(
            "; forked from {parent}, whose events it may repeat"
        ));
    }
    if identity.fork_parent_unestablished {
        out.push_str("; fork parent identity unestablished");
    }
    out.push('\n');
    if !consumption.incomplete.is_empty() {
        out.push_str(&format!(
            "consumption incomplete: {}\n",
            consumption.incomplete.join(", ")
        ));
    }
    out
}

/// What a harness's counters select, as a coverage line names the figure:
/// the active branch where a recording retains others, else the session.
pub(crate) fn coverage_label(accounting: Option<&Accounting>) -> &'static str {
    match accounting.and_then(|accounting| accounting.selection) {
        Some(AccountingSelection::ActiveBranch) => "active",
        _ => "session",
    }
}

/// The reasons one counter or category is incompletely measured, in the
/// fixed labels `measurement_completeness` carries.
fn render_reasons(completeness: &MeasurementCompleteness, name: &str) -> Option<String> {
    completeness
        .iter()
        .find(|(counter, _)| *counter == name)
        .map(|(_, reasons)| {
            reasons
                .iter()
                .map(|reason| reason.label())
                .collect::<Vec<_>>()
                .join(", ")
        })
}

/// The incompletely measured `names` of one figure, each distinct reason set
/// once with the names that share it: `input: missing-counter; output,
/// cache_read: stopped-attempt`. A set covering all of `names` reads `all
/// <noun>`.
fn render_incomplete_names(
    completeness: &MeasurementCompleteness,
    names: &[&str],
    noun: &str,
) -> Option<String> {
    let mut groups: std::collections::BTreeMap<String, Vec<&str>> = Default::default();
    for name in names {
        if let Some(reasons) = render_reasons(completeness, name) {
            groups.entry(reasons).or_default().push(name);
        }
    }
    let clauses = groups
        .into_iter()
        .map(|(reasons, members)| {
            let members = if members.len() == names.len() {
                format!("all {noun}")
            } else {
                members.join(", ")
            };
            format!("{members}: {reasons}")
        })
        .collect::<Vec<_>>();
    (!clauses.is_empty()).then(|| clauses.join("; "))
}

/// The line naming a figure's incomplete counters, where it has any.
pub(crate) fn render_completeness(
    out: &mut String,
    prefix: &str,
    completeness: &MeasurementCompleteness,
) {
    if let Some(incomplete) = render_incomplete_names(completeness, &COUNTERS, "counters") {
        out.push_str(&format!("{prefix}completeness: {incomplete}\n"));
    }
}

/// The summed categories that withheld a disjoint total, with their reasons.
fn render_withholders(completeness: &MeasurementCompleteness) -> Option<String> {
    render_incomplete_names(completeness, &SUMMED_CATEGORIES, "summed categories")
}

pub(crate) fn render_measurement_coverage(
    out: &mut String,
    prefix: &str,
    counters: &std::collections::BTreeMap<String, agent_tapes_core::usage::MeasurementCoverage>,
) {
    for (counter, coverage) in counters {
        if coverage.missing > 0 || coverage.unpriced > 0 {
            out.push_str(&format!(
                "{prefix} {counter}: known subtotal; {}/{} events measured, {} missing, {} unpriced\n",
                coverage.measured, coverage.measured + coverage.missing + coverage.unpriced, coverage.missing, coverage.unpriced
            ));
        }
    }
}

fn render_consumption_keys(series: &ConsumptionEventKeys) -> String {
    let observed = series
        .observed
        .map_or_else(|| "unmeasured".to_owned(), |count| count.to_string());
    let mut out = format!("consumption event keys: {} returned of {observed}; provider account namespace unestablished, recording entries local\n", series.returned);
    let omitted = &series.omissions;
    if omitted.row_cap
        + omitted.byte_budget
        + omitted.oversized_key
        + omitted.unidentified
        + omitted.private_or_invalid_identity
        + omitted.unavailable_source
        > 0
    {
        out.push_str(&format!("consumption key omissions: row-cap {}, byte-budget {}, oversized {}, unidentified {}, private-or-invalid {}, unavailable-source {}\n", omitted.row_cap, omitted.byte_budget, omitted.oversized_key, omitted.unidentified, omitted.private_or_invalid_identity, omitted.unavailable_source));
    }
    if let Some(reason) = series.unavailable {
        out.push_str(&format!("consumption keys unavailable: {reason}\n"));
    }
    if let (Some(coverage), Some(unreadable)) = (series.coverage, series.unreadable_records) {
        out.push_str(&format!(
            "consumption key coverage: {coverage:?}; {unreadable} unreadable records\n"
        ));
    }
    if let Some(coverage) = series.copy_coverage {
        out.push_str(&format!(
            "fork copy coverage: {coverage:?}; {} conflicts\n",
            series.copy_conflicts
        ));
    }
    for key in &series.keys {
        out.push_str(&format!("  {:?}", key.kind));
        if let (Some(provider), Some(response)) = (&key.provider, &key.response_id) {
            out.push_str(&format!(" {provider} {response}"));
        }
        if let Some(entry) = &key.recording_entry {
            out.push_str(&format!(
                "; recording {} entry {}",
                entry.session_id, entry.entry_id
            ));
        }
        if let Some(copy) = &key.copy_of {
            out.push_str(&format!(
                "; verified copy of {} entry {}",
                copy.session_id, copy.entry_id
            ));
        }
        if let Some(measurement) = &key.measurement {
            out.push_str(&render_event_measurement(measurement));
        }
        out.push('\n');
    }
    out
}

/// One event's amounts on its key's line: the disjoint total or the
/// categories it holds, the cost, and the counters it did not record.
fn render_event_measurement(measurement: &ConsumptionEventMeasurement) -> String {
    let mut out = String::new();
    match &measurement.disjoint {
        Some(disjoint) => match disjoint.total {
            Some(total) => out.push_str(&format!("; tokens {total}")),
            None => out.push_str("; tokens known subtotal"),
        },
        None => out.push_str("; tokens unmeasured"),
    }
    match &measurement.cost {
        Some(cost) => out.push_str(&format!("; cost ${:.4}", cost.usd)),
        None => out.push_str("; cost unmeasured"),
    }
    if !measurement.measurement_completeness.is_empty() {
        let incomplete = measurement
            .measurement_completeness
            .iter()
            .map(|(counter, _)| counter)
            .collect::<Vec<_>>();
        out.push_str(&format!("; incomplete: {}", incomplete.join(", ")));
    }
    out
}

fn render_rate_limits(out: &mut String, limits: &RateLimits) {
    for (name, window) in [
        ("primary", &limits.primary),
        ("secondary", &limits.secondary),
    ] {
        if let Some(window) = window {
            out.push_str(&format!(
                "rate limit {name}: {}\n",
                render_rate_window(window)
            ));
        }
    }
    if let Some(plan) = &limits.plan {
        out.push_str(&format!("plan: {plan}\n"));
    }
    if let Some(credits) = &limits.credits {
        if let Some(balance) = &credits.balance {
            out.push_str(&format!(
                "credits balance: {}\n",
                render_recorded_value(balance)
            ));
        }
        if let Some(has_credits) = credits.has_credits {
            out.push_str(&format!("credits available: {has_credits}\n"));
        }
        if let Some(unlimited) = credits.unlimited {
            out.push_str(&format!("credits unlimited: {unlimited}\n"));
        }
    }
    if let Some(reached) = limits.spend_control_reached {
        out.push_str(&format!("spend control reached: {reached}\n"));
    }
    if let Some(reached) = limits.rate_limit_reached {
        out.push_str(&format!("rate limit reached: {reached}\n"));
    }
    if let Some(kind) = &limits.rate_limit_reached_type {
        out.push_str(&format!("rate limit reached type: {kind}\n"));
    }
    if let Some(observed_at) = limits.observed_at {
        out.push_str(&format!(
            "quota observed: {}\n",
            human_timestamp(observed_at)
        ));
    }
}

fn render_rate_window(window: &RateWindow) -> String {
    let mut rendered = format!("{}% used", render_recorded_value(&window.used_percent));
    if let Some(minutes) = window.window_minutes {
        rendered.push_str(&format!(" of a {minutes}-minute window"));
    }
    if let Some(resets_at) = window.resets_at {
        rendered.push_str(&format!(", resets {}", human_timestamp(resets_at)));
    }
    rendered
}

fn render_recorded_value(value: &serde_json::Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

fn render_durations(durations: &Durations) -> String {
    [
        ("api", durations.api),
        ("api without retries", durations.api_without_retries),
        ("tool", durations.tool),
        ("total", durations.total),
    ]
    .into_iter()
    .filter_map(|(name, value)| value.map(|value| format!("{name} {value}ms")))
    .collect::<Vec<_>>()
    .join(", ")
}

/// The part of a recorded total that no request explains, model by model,
/// how a span or window placed it, and what it could not place.
pub(crate) fn render_unexplained(prefix: &str, unexplained: &Unexplained) -> String {
    let whose = match unexplained.explained_by {
        Some(ExplainedBy::SessionRequests) => "the session's requests",
        Some(ExplainedBy::FamilyRequests) => "the requests of the session and its subagents",
        None => "the sessions' requests",
    };
    let entry = |model: &UnexplainedModel| {
        let estimate = model
            .list_price_estimate
            .as_ref()
            .map_or_else(String::new, |estimate| {
                format!("; {}", render_estimate(estimate))
            });
        format!(
            "model {}: {}{estimate}",
            model.model,
            render_tokens(&model.tokens)
        )
    };
    let mut out = String::new();
    for model in &unexplained.by_model {
        out.push_str(&format!(
            "{prefix}recorded total not explained by {whose}: {}\n",
            entry(model)
        ));
    }
    match unexplained.placement {
        Some(Placement::Bounded) if !unexplained.by_model.is_empty() => out.push_str(&format!(
            "{prefix}unexplained placement: bounded, each recorded total's interval held whole\n"
        )),
        Some(Placement::Estimated { basis, .. }) => out.push_str(&format!(
            "{prefix}unexplained placement: estimated, an interval between recorded totals \
             shared where cut ({basis})\n"
        )),
        _ => {}
    }
    let reasons = unexplained
        .unplaced_reasons
        .iter()
        .map(serde_kebab)
        .collect::<Vec<_>>()
        .join(", ");
    for model in &unexplained.unplaced {
        out.push_str(&format!(
            "{prefix}unexplained and not placed ({reasons}), held by the remainder: {}\n",
            entry(model)
        ));
    }
    out
}

pub(crate) fn render_model_usage(model: &ModelUsage) -> String {
    let mut rendered = format!(
        "model {}{}:",
        model.model,
        model
            .variant
            .as_ref()
            .map_or_else(String::new, |variant| format!(" ({variant})"))
    );
    if let Some(tokens) = &model.tokens {
        rendered.push_str(&format!(" {}", render_tokens(tokens)));
    }
    if let Some(cost) = &model.cost {
        rendered.push_str(&format!("; {}", render_cost(cost)));
    }
    if let Some(coverage) = &model.cost_coverage {
        rendered.push_str(&format!(
            "; cost coverage {}",
            render_cost_coverage(coverage)
        ));
    }
    if let Some(requests) = model.request_count {
        rendered.push_str(&format!("; {requests} observed requests"));
    }
    if let Some(estimate) = &model.list_price_estimate {
        rendered.push_str(&format!("; {}", render_estimate(estimate)));
    }
    rendered.push('\n');
    if let Some(estimate) = &model.list_price_estimate {
        if let Some(incomplete) = estimate_incomplete(estimate) {
            rendered.push_str(&format!(
                "model {} list-price estimate completeness: {incomplete}\n",
                model.model
            ));
        }
    }
    render_measurement_coverage(
        &mut rendered,
        &format!("model {}", model.model),
        &model.measurement_coverage,
    );
    if !model.measurement_incomplete.is_empty() {
        rendered.push_str(&format!(
            "model {} measurement incomplete: {}\n",
            model.model,
            model.measurement_incomplete.join(", ")
        ));
    }
    render_completeness(
        &mut rendered,
        &format!("model {} ", model.model),
        &model.measurement_completeness,
    );
    rendered
}

fn render_attribution(attribution: &UsageAttribution) -> String {
    let basis = match attribution.basis {
        agent_tapes_core::usage::ObservationBasis::UsageRecord => "usage-record",
        agent_tapes_core::usage::ObservationBasis::TokenEventAdvance => "token-event-advance",
    };
    let coverage = match attribution.coverage {
        AccountingCoverage::Session => "the whole session",
        AccountingCoverage::ReadWindow => "the bounded read window",
        AccountingCoverage::SinceReset => "the portion since an observed reset",
    };
    let mut rendered = format!(
        "attribution: basis {basis}, covering {coverage}; {} observed, {} counted, {} attributed, {} unattributed, {} leading uncounted, {} resets\n",
        attribution.observed,
        attribution.counted,
        attribution.attributed,
        attribution.unattributed,
        attribution.leading_uncounted,
        attribution.resets
    );
    if !attribution.incomplete.is_empty() {
        rendered.push_str(&format!(
            "attribution incomplete: {}\n",
            attribution.incomplete.join(", ")
        ));
    }
    if !attribution.bounds.is_empty() {
        rendered.push_str(&format!(
            "attribution bounds: {}\n",
            attribution.bounds.join(", ")
        ));
    }
    if attribution.outside_total > 0 {
        rendered.push_str(&format!(
            "outside the recorded total: {} requests{}\n",
            attribution.outside_total,
            attribution
                .outside_total_tokens
                .as_ref()
                .map(|tokens| format!(", {}", render_tokens(tokens)))
                .unwrap_or_default()
        ));
    }
    rendered
}

fn render_observation(row: &UsageObservation) -> String {
    let classification = match row.classification {
        ObservationClassification::Request => "request",
        ObservationClassification::Repeat => "repeat",
        ObservationClassification::Advance => "advance",
        ObservationClassification::LeadingUncounted => "leading-uncounted",
        ObservationClassification::UnchangedTotal => "unchanged-total",
        ObservationClassification::ResetAdvance => "reset-advance",
        ObservationClassification::QuotaOnly => "quota-only",
        ObservationClassification::Unattributed => "unattributed",
        ObservationClassification::Incomplete => "incomplete",
    };
    let ordinal = row.native_ordinal.map_or_else(
        || "ordinal -".to_owned(),
        |ordinal| format!("ordinal {ordinal}"),
    );
    let model = row.model.as_ref().map_or_else(String::new, |model| {
        row.variant.as_ref().map_or_else(
            || format!(" model {model}"),
            |variant| format!(" model {model} ({variant})"),
        )
    });
    format!(
        "  observation {} {} {}{}{}\n",
        row.record_type,
        ordinal,
        classification,
        if row.counted {
            " counted"
        } else {
            " uncounted"
        },
        model
    )
}

/// One row per group and a closing total, each counter cell naming how many
/// of the row's sessions recorded it whenever that is fewer than all of
/// them. A counter no session recorded has no figure to print.
pub(crate) fn render_window(window: &WindowRecord) -> String {
    let edge =
        |at: Option<Instant>, open: &str| at.map_or_else(|| open.to_owned(), |at| at.to_rfc3339());
    let mut out = format!(
        "window: {} .. {} ({})\n",
        edge(window.bounds.from, "start"),
        edge(window.bounds.to, "now"),
        serde_kebab(&window.boundary)
    );
    if let Some(quota) = &window.quota {
        out.push_str(&format!(
            "quota: {} {} window of {} minutes resetting {}, observed in {}{}\n",
            quota.harness,
            serde_kebab(&quota.observation.quota),
            quota.observation.window_minutes,
            quota.observation.resets_at.to_rfc3339(),
            quota.session,
            quota
                .inferred
                .map_or_else(String::new, |reason| format!("; inferred: {reason}"))
        ));
    }
    let allowance = window
        .sessions
        .iter()
        .any(|share| !share.allowance.is_empty());
    out.push_str("SESSION\tHARNESS\tLAUNCH\tROOT\tREQUESTS\tDISJOINT TOKENS");
    out.push_str(if allowance { "\tALLOWANCE\n" } else { "\n" });
    let shared = shared_ids(window.sessions.iter().flat_map(|share| {
        [
            (share.harness.as_str(), share.id.as_str()),
            (share.root_harness.as_str(), share.root.as_str()),
        ]
    }));
    for share in &window.sessions {
        let root = session_cell(&share.root_harness, &share.root, &shared);
        let root = if (&share.root_harness, &share.root) == (&share.harness, &share.id) {
            "-".to_owned()
        } else if share.root_resolved {
            root
        } else {
            format!("{root} (unresolved)")
        };
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{} of {}{}\t{}\n",
            share.id,
            share.harness,
            share.launch.map_or("-", |launch| launch.as_str()),
            root,
            share.requests,
            share.session_requests,
            if share.unplaced > 0 {
                format!(" ({} unplaced)", share.unplaced)
            } else {
                String::new()
            },
            share.consumed()
        ));
        if allowance {
            out.pop();
            let cell = if share.allowance.is_empty() {
                "-".to_owned()
            } else {
                share
                    .allowance
                    .iter()
                    .map(render_allowance)
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            out.push_str(&format!("\t{cell}\n"));
        }
    }
    for pool in &window.allowance {
        out.push_str(&format!(
            "allowance pool {} {} {}{} window: observed {}, attributed {}, outside the selection {}, without recorded use {} ({} observations, {} intervals)\n",
            pool.pool.harness,
            pool.pool.plan.as_deref().unwrap_or("-"),
            serde_kebab(&pool.pool.window),
            pool.pool
                .window_minutes
                .map_or_else(String::new, |minutes| format!(" {minutes}-minute")),
            render_percent(&pool.observed),
            render_percent(&pool.attributed),
            render_percent(&pool.outside_selection),
            render_percent(&pool.without_recorded_use),
            pool.coverage.observations,
            pool.coverage.intervals,
        ));
    }
    if let Some(assumption) = window.allowance_assumption {
        out.push_str(&format!("allowance pool assumption: {assumption}\n"));
    }
    if window.empty > 0 {
        out.push_str(&format!(
            "{} selected sessions placed no request inside the window\n",
            window.empty
        ));
    }
    out.push('\n');
    out
}

fn render_percent(percent: &agent_tapes_core::allowance::PercentBounds) -> String {
    format!(
        "{:.1}% ({:.1}-{:.1})",
        percent.estimate, percent.at_least, percent.at_most
    )
}

fn render_allowance(allowance: &agent_tapes_core::allowance::Allowance) -> String {
    format!(
        "{} {}",
        serde_kebab(&allowance.window),
        render_percent(&allowance.percent)
    )
}

pub(crate) fn render_allowance_rates(
    rates: &agent_tapes_core::allowance::AllowanceRates,
    by: &[GroupBy],
) -> String {
    let edge = |at: Option<Instant>| at.map_or_else(|| "open".to_owned(), |at| at.to_rfc3339());
    let mut out = format!(
        "allowance rates: {} window, lookback {} .. {}, weighted by {}\n",
        serde_kebab(&rates.window),
        edge(rates.lookback.from),
        edge(rates.lookback.to),
        serde_kebab(&rates.weighting)
    );
    let mut columns = by.iter().map(key_column).collect::<Vec<_>>();
    columns.extend([
        "PLAN",
        "LIMIT",
        "WINDOW MIN",
        "LANES",
        "%/LANE MEDIAN",
        "P90",
        "MAX",
        "SMOOTHED %/LANE MEDIAN",
        "TOKENS/% TOTAL",
        "UNCACHED",
        "CACHE READ",
        "OUTPUT",
        "REASONING",
        "MEDIAN MIN",
        "MEASURED",
    ]);
    out.push_str(&columns.join("\t"));
    out.push('\n');
    let shared = SharedKeyIds::of(rates.groups.iter().map(|group| &group.key));
    for group in &rates.groups {
        let mut cells = by
            .iter()
            .map(|dimension| key_cell(&group.key, *dimension, &shared).unwrap_or_default())
            .collect::<Vec<_>>();
        let stat_of =
            |lane: &agent_tapes_core::allowance::LanePercent,
             pick: fn(&agent_tapes_core::allowance::Quantiles) -> f64| {
                format!(
                    "{:.2} ({:.2}-{:.2})",
                    pick(&lane.estimate),
                    pick(&lane.at_least),
                    pick(&lane.at_most)
                )
            };
        let stat = |pick: fn(&agent_tapes_core::allowance::Quantiles) -> f64| {
            stat_of(&group.percent_per_lane, pick)
        };
        let ratio = |ratio: &agent_tapes_core::allowance::TokensPerPercent| {
            format!("{:.0}", ratio.estimate)
        };
        cells.push(group.plan.clone().unwrap_or_else(|| "-".to_owned()));
        cells.push(group.limit.clone().unwrap_or_else(|| "-".to_owned()));
        cells.push(
            group
                .window_minutes
                .map_or_else(|| "-".to_owned(), |minutes| minutes.to_string()),
        );
        cells.push(group.lanes.to_string());
        cells.push(stat(|quantiles| quantiles.median));
        cells.push(stat(|quantiles| quantiles.p90));
        cells.push(stat(|quantiles| quantiles.max));
        cells.push(stat_of(&group.smoothed_percent_per_lane, |quantiles| {
            quantiles.median
        }));
        match &group.tokens_per_percent {
            Some(split) => cells.extend([
                ratio(&split.total),
                ratio(&split.uncached_input),
                ratio(&split.cache_read),
                ratio(&split.output),
                ratio(&split.reasoning),
            ]),
            None => cells.extend(std::iter::repeat_n("-".to_owned(), 5)),
        }
        cells.push(format!("{:.1}", group.median_duration_minutes));
        cells.push(format!(
            "{} .. {}",
            group.measured_over.from.to_rfc3339(),
            group.measured_over.to.to_rfc3339()
        ));
        out.push_str(&cells.join("\t"));
        out.push('\n');
    }
    out.push_str(&format!(
        "left out: {} running, {} without allowance, {} from harnesses that record no used percent\n",
        rates.excluded_running,
        rates.excluded_without_allowance,
        rates.excluded_absent.len()
    ));
    out.push_str(&render_lanes_read(&rates.lanes_read));
    out
}

fn render_lanes_read(lanes: &agent_tapes_core::allowance::LanesRead) -> String {
    let mut out = format!(
        "lanes read: up to {} sessions per harness ({})",
        lanes.limit,
        if lanes.explicit_limit {
            "--limit"
        } else {
            "the lane bound"
        }
    );
    if lanes.left_out_by_limit > 0 {
        out.push_str(&format!(
            "; {} sessions beyond it left out",
            lanes.left_out_by_limit
        ));
    }
    if lanes.lane_bound_reached {
        out.push_str("; the listing reached its bound, so sessions beyond it were not read");
    }
    out.push('\n');
    out
}

pub(crate) fn render_forecast(forecast: &agent_tapes_core::allowance::AllowanceForecast) -> String {
    let bounds = |bounds: &agent_tapes_core::allowance::PercentBounds, digits: usize| {
        let open = |value: f64| {
            if value.is_finite() {
                format!("{value:.digits$}")
            } else {
                "open".to_owned()
            }
        };
        format!(
            "{} ({}-{})",
            open(bounds.estimate),
            open(bounds.at_least),
            open(bounds.at_most)
        )
    };
    let state = &forecast.window_state;
    let mut out = format!(
        "forecast: {} {} window of {}, plan {}\n",
        state.pool.harness,
        serde_kebab(&forecast.window),
        state.window_minutes.map_or_else(
            || "unrecorded length".to_owned(),
            |minutes| format!("{minutes} minutes")
        ),
        state.pool.plan.as_deref().unwrap_or("unrecorded"),
    );
    out.push_str(&format!(
        "newest observation {}: {}% used, {}% left{}{}\n",
        state.observed_at.to_rfc3339(),
        state.used_percent,
        bounds(&state.remaining_percent, 1),
        state
            .resets_at
            .map(|reset| format!(", resets {}", reset.to_rfc3339()))
            .unwrap_or_default(),
        if state.reset_since_observed {
            " (passed: the window is taken as whole)"
        } else {
            ""
        }
    ));
    out.push_str("MODEL\tVARIANT\tLANES\tMEASURED\tMEDIAN TOKENS\tTOKENS/%\t%/LANE\t%\n");
    for lanes in &forecast.plan {
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{:.0}\t{:.0}\t{}\t{}\n",
            lanes.model,
            lanes.variant.as_deref().unwrap_or("-"),
            lanes.lanes,
            lanes.measured_lanes,
            lanes.median_lane_tokens,
            lanes.tokens_per_percent.estimate,
            bounds(&lanes.percent_per_lane, 2),
            bounds(&lanes.percent, 2),
        ));
    }
    out.push_str(&render_lanes_read(&forecast.lanes_read));
    out.push_str(&format!(
        "mix: {}% of the window, fits: {}\n",
        bounds(&forecast.percent, 2),
        serde_kebab(&forecast.fits)
    ));
    out.push_str(&format!(
        "with {} lanes at once: {}%/min, the window spent in {} min{}\n",
        forecast.concurrency,
        bounds(&forecast.percent_per_minute, 4),
        bounds(&forecast.minutes_to_exhaustion, 0),
        match forecast.exhausted_before_reset {
            Some(true) => ", before the reset",
            Some(false) => ", not before the reset",
            None => "",
        }
    ));
    out
}

pub(crate) fn render_usage_summary(summary: &UsageSummary, by: &[GroupBy]) -> String {
    let key_columns: Vec<&str> = if by.is_empty() {
        vec!["GROUP"]
    } else {
        by.iter().map(key_column).collect()
    };
    let priced = std::iter::once(&summary.totals)
        .chain(summary.groups.iter().map(|group| &group.tally))
        .any(|tally| tally.list_price_estimate.is_some() || !tally.list_price_withheld.is_empty());
    let tally_cells = |tally: &UsageTally| {
        let mut cells = tally_cells(tally);
        if priced {
            cells.push(estimate_cell(tally));
        }
        cells
    };
    let mut out = key_columns.join("\t");
    out.push_str(
        "\tSESSIONS\tINPUT\tOUTPUT\tREASONING\tCACHE READ\tCACHE WRITE\tDISJOINT TOTAL\tCOST\t\
         COVERAGE (RECORDED/SUMMED/WINDOW/SINCE-RESET/NONE)",
    );
    out.push_str(if priced {
        "\tLIST-PRICE ESTIMATE\n"
    } else {
        "\n"
    });
    let shared = SharedKeyIds::of(summary.groups.iter().map(|group| &group.key));
    for group in &summary.groups {
        let mut cells: Vec<String> = by
            .iter()
            .map(|dimension| key_cell(&group.key, *dimension, &shared).unwrap_or_default())
            .collect();
        cells.resize(key_columns.len(), String::new());
        cells.extend(tally_cells(&group.tally));
        out.push_str(&cells.join("\t"));
        out.push('\n');
    }
    let mut total = vec!["TOTAL".to_owned()];
    total.resize(key_columns.len(), String::new());
    total.extend(tally_cells(&summary.totals));
    out.push_str(&total.join("\t"));
    out.push('\n');
    if let Some(disjoint) = &summary.totals.disjoint {
        out.push_str(&render_disjoint_sum(disjoint));
    }
    if summary
        .groups
        .iter()
        .any(|group| group.tally.cost.is_some())
        || summary
            .partitions
            .iter()
            .any(|partition| partition.tally.cost.is_some())
    {
        out.push_str(
            "Cost is each harness's own estimate; no recording states its pricing basis.\n",
        );
    }
    if let Some(coverage) = &summary.totals.cost_coverage {
        out.push_str(&format!(
            "Cost coverage: {}\n",
            render_cost_coverage(coverage)
        ));
    }
    if let Some(estimate) = &summary.totals.list_price_estimate {
        out.push_str(&format!("Total {}", render_estimate_lines("", estimate)));
    }
    if let Some(unexplained) = &summary.totals.unexplained {
        out.push_str(&render_unexplained("Total ", unexplained));
    }
    if !summary.totals.list_price_withheld.is_empty() {
        out.push_str(&format!(
            "List-price estimate withheld: {}\n",
            summary
                .totals
                .list_price_withheld
                .iter()
                .map(serde_kebab)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    render_measurement_coverage(&mut out, "summed", &summary.totals.measurement_coverage);
    if summary.totals.mixed_accounting {
        out.push_str(
            "Mixed accounting: total counters are omitted; compatible partitions follow.\n",
        );
    }
    render_identity_bounds(&mut out, &summary.totals);
    if summary.totals.mixed_models > 0 || summary.totals.attribution_uncertain > 0 {
        out.push_str(&format!(
            "Model observations: {} mixed, {} attribution-uncertain sessions; grouping uses the latest observed model only.\n",
            summary.totals.mixed_models,
            summary.totals.attribution_uncertain
        ));
    }
    for partition in &summary.partitions {
        out.push_str(&format!(
            "Accounting partition {} ({}): {} sessions; {}\n",
            partition.harness,
            partition
                .accounting
                .as_ref()
                .map(render_accounting)
                .unwrap_or_else(|| "no accounting".to_owned()),
            partition.tally.sessions,
            tally_cells(&partition.tally).join(" | ")
        ));
        render_identity_bounds(&mut out, &partition.tally);
    }
    out
}

fn render_overlap(out: &mut String, tally: &UsageTally) {
    let Some(overlap) = &tally.overlap else {
        return;
    };
    match overlap.disjointness {
        Some(Disjointness::InferredFromAbsentCopyEvidence) => out.push_str(
            "Sessions no recording relates are summed as disjoint, inferred from absent copy evidence.\n",
        ),
        Some(Disjointness::InferredFromSampledCopyEvidence) => out.push_str(&format!(
            "Sessions no recording relates are summed as disjoint, inferred from sampled copy evidence: \
             the id check kept only a sample of the ids of {}.\n",
            overlap.sampled.join(", ")
        )),
        None => {}
    }
    for related in &overlap.related {
        let evidence = related
            .evidence
            .iter()
            .map(serde_kebab)
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "Related sessions {} ({evidence}): union {}",
            related.sessions.join(", "),
            serde_kebab(&related.union),
        ));
        if !related.withheld.is_empty() {
            let reasons = related.withheld.iter().map(serde_kebab).collect::<Vec<_>>();
            out.push_str(&format!(" [{}]", reasons.join(", ")));
        }
        out.push('\n');
    }
}

pub(crate) fn render_identity_bounds(out: &mut String, tally: &UsageTally) {
    render_overlap(out, tally);
    if tally.identity_unestablished {
        out.push_str(
            "Event equality across these sessions is unestablished; exact totals are withheld.\n",
        );
    }
    if let Some(bounds) = &tally.identity_bounds {
        for (name, bound) in [
            ("input", &bounds.input),
            ("output", &bounds.output),
            ("reasoning", &bounds.reasoning),
            ("cache read", &bounds.cache_read),
            ("cache write", &bounds.cache_write),
        ] {
            if let Some(bound) = bound {
                out.push_str(&format!(
                    "Identity bound {name}: at least {}",
                    bound.at_least
                ));
                match bound.at_most {
                    Some(upper) => out.push_str(&format!(", at most {upper}\n")),
                    None => out.push_str("; upper bound unmeasured\n"),
                }
            }
        }
        if let Some(bound) = &bounds.cost {
            out.push_str(&format!(
                "Identity bound cost: at least {} USD",
                bound.at_least
            ));
            match bound.at_most {
                Some(upper) => out.push_str(&format!(", at most {upper} USD\n")),
                None => out.push_str("; upper bound unmeasured\n"),
            }
        }
    }
    for figure in &tally.session_figures {
        out.push_str(&format!("Session figure {} {}", figure.harness, figure.id));
        if let Some(tokens) = &figure.tokens {
            out.push_str(&format!(": {}", render_tokens(tokens)));
        }
        if let Some(cost) = &figure.cost {
            out.push_str(&format!("; {}", render_cost(cost)));
        }
        if figure.tokens.is_none() && figure.cost.is_none() {
            out.push_str(": unmeasured");
        }
        if let Some(estimate) = &figure.list_price_estimate {
            out.push_str(&format!("; {}", render_estimate(estimate)));
        }
        out.push('\n');
        render_measurement_coverage(
            out,
            &format!("session {}", figure.id),
            &figure.measurement_coverage,
        );
        for reason in &figure.measurement_incomplete {
            out.push_str(&format!("session {}: {reason}\n", figure.id));
        }
        render_completeness(
            out,
            &format!("session {} ", figure.id),
            &figure.measurement_completeness,
        );
    }
}

/// The selection's disjoint categories, the native conventions they were
/// mapped from, and how many sessions could not supply each category.
pub(crate) fn render_disjoint_sum(disjoint: &DisjointSum) -> String {
    let mut out = format!(
        "Disjoint total over {} sessions: {}\n",
        disjoint.sessions,
        render_categories(&DisjointCells {
            uncached_input: disjoint.uncached_input,
            cache_read: disjoint.cache_read,
            cache_write: disjoint.cache_write.as_ref(),
            output: disjoint.output,
            reasoning: disjoint.reasoning,
            total: disjoint.total,
        })
    );
    for (harness, convention) in &disjoint.conventions {
        out.push_str(&format!(
            "Convention {harness}: {}\n",
            render_convention(convention)
        ));
    }
    if !disjoint.missing.is_empty() {
        out.push_str(&format!(
            "Disjoint missing, sessions per category: {}\n",
            render_counts(disjoint.missing.iter().map(|(name, count)| (name, *count)))
        ));
    }
    render_disjoint_subtotals(
        &mut out,
        "Disjoint",
        &DisjointCells {
            uncached_input: disjoint.uncached_input,
            cache_read: disjoint.cache_read,
            cache_write: disjoint.cache_write.as_ref(),
            output: disjoint.output,
            reasoning: disjoint.reasoning,
            total: disjoint.total,
        },
        &disjoint.measurement_completeness,
    );
    out
}

fn key_column(dimension: &GroupBy) -> &'static str {
    match dimension {
        GroupBy::Harness => "HARNESS",
        GroupBy::Model => "MODEL",
        GroupBy::Variant => "VARIANT",
        GroupBy::Directory => "DIRECTORY",
        GroupBy::Session => "SESSION",
        GroupBy::Launch => "LAUNCH",
        GroupBy::Parent => "PARENT",
    }
}

/// A group's cell for one dimension. A session or parent whose id `shared`
/// holds for that dimension is qualified with its harness.
fn key_cell(key: &GroupKey, dimension: GroupBy, shared: &SharedKeyIds<'_>) -> Option<String> {
    match dimension {
        GroupBy::Harness => key.harness.clone(),
        GroupBy::Model => key.model.clone(),
        GroupBy::Variant => key.variant.clone(),
        GroupBy::Directory => key.directory.clone(),
        GroupBy::Session => {
            let harness = key.session_harness.as_deref().unwrap_or_default();
            Some(session_cell(
                harness,
                key.session.as_deref()?,
                &shared.sessions,
            ))
        }
        GroupBy::Launch => key.launch.clone(),
        GroupBy::Parent => {
            let harness = key.parent_harness.as_deref().unwrap_or_default();
            Some(session_cell(
                harness,
                key.parent.as_deref()?,
                &shared.parents,
            ))
        }
    }
}

/// The session and parent ids that name sessions of more than one harness
/// among the groups.
struct SharedKeyIds<'a> {
    sessions: std::collections::HashSet<&'a str>,
    parents: std::collections::HashSet<&'a str>,
}

impl<'a> SharedKeyIds<'a> {
    fn of(keys: impl Iterator<Item = &'a GroupKey> + Clone) -> Self {
        Self {
            sessions: shared_ids(keys.clone().filter_map(|key| {
                Some((key.session_harness.as_deref()?, key.session.as_deref()?))
            })),
            parents: shared_ids(
                keys.filter_map(|key| {
                    Some((key.parent_harness.as_deref()?, key.parent.as_deref()?))
                }),
            ),
        }
    }
}

/// The ids among these sessions that name sessions of more than one harness.
fn shared_ids<'a>(
    sessions: impl Iterator<Item = (&'a str, &'a str)>,
) -> std::collections::HashSet<&'a str> {
    let mut harnesses = std::collections::HashMap::<&str, &str>::new();
    let mut shared = std::collections::HashSet::new();
    for (harness, id) in sessions {
        if *harnesses.entry(id).or_insert(harness) != harness {
            shared.insert(id);
        }
    }
    shared
}

/// A session's id, as `<harness>:<id>` where `shared` holds the id.
fn session_cell(harness: &str, id: &str, shared: &std::collections::HashSet<&str>) -> String {
    if shared.contains(id) {
        format!("{harness}:{id}")
    } else {
        id.to_owned()
    }
}

/// A summary row's list-price estimate cell, its incomplete categories in
/// brackets, or `withheld` with the reasons.
pub(crate) fn estimate_cell(tally: &UsageTally) -> String {
    if !tally.list_price_withheld.is_empty() {
        let reasons = tally
            .list_price_withheld
            .iter()
            .map(serde_kebab)
            .collect::<Vec<_>>();
        return format!("withheld [{}]", reasons.join(", "));
    }
    let Some(estimate) = &tally.list_price_estimate else {
        return "-".to_owned();
    };
    let amount = match (estimate.amount, estimate.at_least, estimate.at_most) {
        (Some(amount), _, _) => format!("{amount:.4} {}", estimate.currency),
        (None, Some(low), Some(high)) => format!("{low:.4}-{high:.4} {}", estimate.currency),
        _ => "-".to_owned(),
    };
    match estimate_incomplete(estimate) {
        Some(incomplete) => format!("{amount} [{incomplete}]"),
        None => amount,
    }
}

pub(crate) fn tally_cells(tally: &UsageTally) -> Vec<String> {
    let tokens = tally.tokens.as_ref();
    let sessions = tally.sessions;
    let counted = &tally.counted;
    let coverage = &tally.coverage;
    let completeness = &tally.measurement_completeness;
    let counter = |name: &str, sum: Option<u64>, counted: usize| {
        qualified_cell(
            counter_cell(sum, counted, sessions),
            render_reasons(completeness, name),
        )
    };
    vec![
        sessions.to_string(),
        counter(
            "input",
            tokens.and_then(|tokens| tokens.input),
            counted.input,
        ),
        counter(
            "output",
            tokens.and_then(|tokens| tokens.output),
            counted.output,
        ),
        counter(
            "reasoning",
            tokens.and_then(|tokens| tokens.reasoning),
            counted.reasoning,
        ),
        counter(
            "cache_read",
            tokens.and_then(|tokens| tokens.cache_read),
            counted.cache_read,
        ),
        counter(
            "cache_write",
            tokens.and_then(|tokens| tokens.cache_write),
            counted.cache_write,
        ),
        tally
            .disjoint
            .as_ref()
            .map_or_else(String::new, |disjoint| match disjoint.total {
                Some(total) => counter_cell(Some(total), disjoint.sessions, sessions),
                None => render_withholders(&disjoint.measurement_completeness)
                    .map_or_else(String::new, |withheld| format!("withheld [{withheld}]")),
            }),
        qualified_cell(
            sum_cell(
                tally
                    .cost
                    .as_ref()
                    .map(|cost| format!("{:.4} USD", cost.usd)),
                counted.cost,
                sessions,
            ),
            render_reasons(completeness, "cost"),
        ),
        format!(
            "{}/{}/{}/{}/{}",
            coverage.recorded_total,
            coverage.summed_session,
            coverage.summed_read_window,
            coverage.since_reset,
            coverage.no_accounting
        ),
    ]
}

/// A figure's cell followed by the reasons it is incomplete. A cell with no
/// figure stays empty.
fn qualified_cell(cell: String, reasons: Option<String>) -> String {
    match reasons {
        Some(reasons) if !cell.is_empty() => format!("{cell} [{reasons}]"),
        _ => cell,
    }
}

fn counter_cell(sum: Option<u64>, counted: usize, sessions: usize) -> String {
    sum_cell(sum.map(|sum| sum.to_string()), counted, sessions)
}

/// A sum covers the sessions that recorded the counter. When that is fewer
/// than the row holds, the cell says how many, so the figure is not read as
/// every session's.
fn sum_cell(sum: Option<String>, counted: usize, sessions: usize) -> String {
    match sum {
        None => String::new(),
        Some(sum) if counted < sessions => format!("{sum} ({counted} of {sessions})"),
        Some(sum) => sum,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_is_labelled_by_what_the_counters_select() {
        use agent_tapes_core::model::AccountingBasis;
        let accounting = |selection| Accounting {
            basis: AccountingBasis::SummedRequests,
            coverage: AccountingCoverage::Session,
            selection,
        };
        assert_eq!(
            coverage_label(Some(&accounting(Some(AccountingSelection::ActiveBranch)))),
            "active"
        );
        assert_eq!(coverage_label(Some(&accounting(None))), "session");
        assert_eq!(coverage_label(None), "session");
    }

    #[test]
    fn incomplete_counters_share_a_clause_by_reason_set() {
        use agent_tapes_core::measurement::MeasurementReason::{MissingCounter, StoppedAttempt};
        let mut completeness = MeasurementCompleteness::default();
        completeness.qualify("input", MissingCounter);
        completeness.qualify("input", StoppedAttempt);
        completeness.qualify("output", StoppedAttempt);
        completeness.qualify("cost", StoppedAttempt);
        assert_eq!(
            render_incomplete_names(&completeness, &COUNTERS, "counters").as_deref(),
            Some("input: missing-counter, stopped-attempt; output, cost: stopped-attempt")
        );
        completeness.qualify_all(StoppedAttempt);
        assert_eq!(
            render_incomplete_names(&completeness, &COUNTERS, "counters").as_deref(),
            Some("input: missing-counter, stopped-attempt; output, reasoning, cache_read, cache_write, cost: stopped-attempt")
        );
        let mut stopped = MeasurementCompleteness::default();
        stopped.qualify_all(StoppedAttempt);
        assert_eq!(
            render_incomplete_names(&stopped, &COUNTERS, "counters").as_deref(),
            Some("all counters: stopped-attempt")
        );
    }
}
