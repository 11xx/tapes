//! One session's recorded statistics: what a read holds, counted.
//!
//! Every figure here is a count of records the harness wrote, and every total
//! says what it covers. Nothing is labelled useful or wasteful, no reason is
//! attributed to a latency or an ending, and no counter is derived from
//! another: a fact the read did not reach is absent rather than zero.

use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::backend::Backend;
use crate::content::ContentInventory;
use crate::event::{self, EventKind, EventRecord, Incomplete, PairIndex, PairRef};
use crate::lineage::Lineage;
use crate::model::{
    Accounting, Cost, KindDeclaration, ReadEvidence, RecordRef, Role, Session, TerminalObservation,
    TextTailEvidence, Tokens, Transcript, Truncation, Turn, TurnKind,
};
use crate::stretch::StretchFold;
use crate::usage::{self, ModelUsage, TurnCoverage, UsageSession, UsageView};

pub const DEFAULT_IDLE_MS: i64 = 45 * 60 * 1000;

pub const STATS_SCHEMA: &str = "tapes-stats/16";

/// One session's counted facts, in the order a reader takes them: what the
/// figures cover, the turns, the tool calls behind them, the recorded clock,
/// the recorded counters, the recorded relatives, and what the read could
/// not settle.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StatsView {
    pub schema: &'static str,
    pub session: UsageSession,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read: Option<ReadEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<TerminalObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_tail: Option<TextTailEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<ContentInventory>,
    pub coverage: Coverage,
    pub turns: TurnKindCounts,
    /// The kinds the harness can record, so a zero for a kind outside them
    /// reads as not recordable rather than as none observed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kinds: Option<KindDeclaration>,
    pub tools: ToolStats,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub durations_ms: Option<TimeStats>,
    /// The wall clock of the model responses the read reached, absent when it
    /// holds no interval to measure one from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assistant_turns_ms: Option<AssistantTurnDurations>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lineage: Option<LineageStats>,
    pub warnings: Vec<Warning>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// What the figures are figures about. `turns` is `read-window` when a source
/// bound withheld whole turns, `pairs` says that every duration comes from a
/// call and result the read holds both halves of, and `truncation` is the
/// read's own record of what it did not reach.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Coverage {
    pub turns: TurnCoverage,
    pub pairs: PairCoverage,
    #[serde(skip_serializing_if = "Truncation::is_empty")]
    pub truncation: Truncation,
}

/// Durations are measured over complete pairs only: a call whose result the
/// read never reached contributes no time at all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PairCoverage {
    #[default]
    CompleteOnly,
}

/// Normalized turns the read reached, by the kind the harness recorded them
/// as.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TurnKindCounts {
    pub operator: usize,
    pub assistant: usize,
    pub tool: usize,
    pub reasoning: usize,
    pub control: usize,
    pub ambient: usize,
    pub notice: usize,
    pub unknown: usize,
    pub total: usize,
}

impl TurnKindCounts {
    /// The turns counted of one kind.
    pub fn of(&self, kind: TurnKind) -> usize {
        match kind {
            TurnKind::Operator => self.operator,
            TurnKind::Assistant => self.assistant,
            TurnKind::Reasoning => self.reasoning,
            TurnKind::Tool => self.tool,
            TurnKind::Control => self.control,
            TurnKind::Ambient => self.ambient,
            TurnKind::Notice => self.notice,
            TurnKind::Unknown => self.unknown,
        }
    }

    /// Add another count's turns to this one.
    pub fn add(&mut self, other: &Self) {
        self.operator += other.operator;
        self.assistant += other.assistant;
        self.tool += other.tool;
        self.reasoning += other.reasoning;
        self.control += other.control;
        self.ambient += other.ambient;
        self.notice += other.notice;
        self.unknown += other.unknown;
        self.total += other.total;
    }
}

/// One session a selection counted: its identity, what its figures cover,
/// its tools, its turns by kind, and its harness's declaration.
pub(crate) struct SessionCount {
    pub(crate) session: UsageSession,
    pub(crate) coverage: Coverage,
    pub(crate) tools: ToolStats,
    pub(crate) durations_ms: Option<TimeStats>,
    pub(crate) turns: TurnKindCounts,
    pub(crate) kinds: Option<KindDeclaration>,
}

/// The tool records the read reached. `calls` and `results` count typed event
/// records, `paired` counts the distinct call-and-result pairs among them,
/// and `errors` counts calls whose recorded outcome is an error, once per
/// call however many halves the harness wrote it on.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ToolStats {
    pub calls: usize,
    pub results: usize,
    pub paired: usize,
    pub incomplete: IncompleteCounts,
    pub by_name: Vec<ToolNameStats>,
    pub errors: usize,
}

/// Unpaired events by the boundary that left them unpaired, in the terms the
/// event projection names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct IncompleteCounts {
    #[serde(rename = "no-result-in-read")]
    pub no_result_in_read: usize,
    #[serde(rename = "call-before-read-bound")]
    pub call_before_read_bound: usize,
    #[serde(rename = "call-not-recorded")]
    pub call_not_recorded: usize,
}

impl IncompleteCounts {
    pub fn total(&self) -> usize {
        self.no_result_in_read + self.call_before_read_bound + self.call_not_recorded
    }
}

/// One tool's calls, ordered by calls descending and then by name. A record
/// whose tool name neither it nor its counterpart carries is counted in the
/// totals and has no row here, because the read holds no name to put on one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ToolNameStats {
    pub name: String,
    pub calls: usize,
    pub paired: usize,
    pub errors: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<DurationStats>,
}

/// Time spent in one tool's calls. `count` is how many complete pairs carried
/// both timestamps, which is what the total and the maximum are over.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DurationStats {
    pub total: i64,
    pub max: i64,
    pub count: usize,
}

/// The clock the recording carries. A turn without a timestamp is in no
/// figure here but its own count, so `count_with_timestamps` is what the rest
/// covers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TimeStats {
    /// Sum of nonnegative consecutive timestamp gaps at or below the idle threshold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<i64>,
    /// Timestamped stretches separated by gaps above the idle threshold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stretches: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_threshold: Option<i64>,
    /// From the first timestamped turn to the last.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_span: Option<i64>,
    /// Summed durations of the complete pairs that carried both timestamps.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_tool: Option<i64>,
    /// The longest interval between two consecutive timestamped turns.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub between_turns_max: Option<i64>,
    pub count_with_timestamps: usize,
}

/// The wall clock of assistant turns, in milliseconds. A sample is one source
/// record that carries a model response — its text, its reasoning, or a tool
/// call it made — measured from the previous turn's source record. A record
/// whose normalized turns share one timestamp contributes once, and a
/// tool-result record contributes no sample of its own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AssistantTurnDurations {
    /// How many intervals the figures cover.
    pub count: usize,
    /// The sample at rank `ceil(count / 2)` in ascending order, which is the
    /// lower of the two middle samples when the count is even.
    pub median: i64,
    /// The sample at rank `ceil(count * 9 / 10)` in ascending order.
    pub p90: i64,
    pub max: i64,
}

/// The session's own counters, repeated, with the share of
/// `input + cache_read + cache_write` each cache counter accounts for. A
/// ratio is a ratio of recorded token counts and never a share of cost, and
/// it is present only when every counter in its denominator is. Whether a
/// harness's `input` already includes what it read from the cache is that
/// harness's own convention, so a ratio compares recordings of one harness
/// rather than of two.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UsageStats {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Tokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    /// The counters priced by a caller's price table, as `usage` prices
    /// them, beside the harness's cost and never in its place.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_price_estimate: Option<crate::pricing::ListPriceEstimate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accounting: Option<Accounting>,
    /// The session's counters split by the model, and the reasoning effort
    /// qualifying it, that spent them, as the usage view states the split.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by_model: Option<Vec<ModelUsage>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub measurement_coverage: BTreeMap<String, usage::MeasurementCoverage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub measurement_incomplete: Vec<String>,
    #[serde(skip_serializing_if = "crate::measurement::MeasurementCompleteness::is_empty")]
    pub measurement_completeness: crate::measurement::MeasurementCompleteness,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_ratio: Option<f64>,
}

/// The children this session's store records, counted without reading one.
/// `by_disposition` keys the outcomes the harness wrote; a child whose
/// outcome it did not write is in `children` and in no disposition.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LineageStats {
    pub children: usize,
    pub resolved: usize,
    pub by_disposition: BTreeMap<String, usize>,
}

/// A limit of the read the figures came from, so a total is not read as more
/// than it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Warning {
    /// A source bound withheld whole turns; the counts are the read's.
    ReadWindow,
    /// A turn window dropped turns the read had produced.
    TailWindow,
    /// A user-envelope turn carries no evidence of what it is.
    KindUnknown,
    /// A turn carries a kind its harness's declaration says it cannot record,
    /// so the declaration or the reader is wrong.
    KindUndeclared,
    /// A call or result the read holds has no counterpart in it.
    IncompletePairs,
    /// A turn the read reached carries no timestamp, so the clock covers
    /// fewer turns than the counts do.
    NoTimestamps,
}

/// Count one read session and the relatives its store records. The counters
/// come from the transcript's turns and from the same typed event projection
/// `events` returns, so nothing is parsed twice and nothing is read from a
/// turn's harness envelope.
pub fn stats(transcript: Transcript, lineage: &Lineage) -> StatsView {
    Counted::bounded(transcript).view(lineage)
}

/// One read counted: its usage answer, which carries the read's evidence and
/// coverage, the turns by kind with their clock, and the tool figures.
pub(crate) struct Counted {
    usage: UsageView,
    turns: TurnFold,
    tools: ToolTally,
    kinds: Option<KindDeclaration>,
}

impl Counted {
    /// The counted read with its usage priced under `prices`, as a usage
    /// answer is priced.
    pub(crate) fn priced(mut self, prices: Option<&crate::pricing::PriceTable>) -> Self {
        if let Some(table) = prices {
            crate::pricing::price_view(&mut self.usage, table);
        }
        self
    }

    /// Count a read held whole, folding its turns and the records its event
    /// projection pairs.
    pub(crate) fn bounded(transcript: Transcript) -> Self {
        Self::bounded_with_idle(transcript, DEFAULT_IDLE_MS)
    }

    pub(crate) fn bounded_with_idle(transcript: Transcript, idle: i64) -> Self {
        let usage = usage::usage(&transcript);
        let kinds = transcript.kinds.clone();
        let mut turns = TurnFold::default();
        turns.clock.stretches = StretchFold::new(idle);
        for turn in &transcript.turns {
            turns.add(turn);
        }
        let events = event::project(transcript, usize::MAX);
        let mut tools = ToolFold::default();
        for record in &events.events {
            tools.add(record);
        }
        Self {
            usage,
            turns,
            tools: tools.finish(events.pairs.complete),
            kinds,
        }
    }

    /// Count a whole recording without holding it: the first streamed pass
    /// folds the turns and observes every tool record, and the second,
    /// replaying the first, pairs each record and folds it as it is emitted.
    /// The counters and activity come from every record the turn read
    /// covered, so memory follows the open calls rather than the file.
    pub(crate) fn whole_with_idle(
        backend: &dyn Backend,
        session: &Session,
        idle: i64,
    ) -> Result<Self> {
        let mut tally = usage::TurnTally::default();
        let mut turns = TurnFold::default();
        turns.clock.stretches = StretchFold::new(idle);
        let mut index = PairIndex::default();
        backend.replayable(session)?;
        let read = crate::stream_numbered(backend, session, None, &mut |turn| {
            tally.add(&turn);
            turns.add(&turn);
            event::turn_records(&turn).for_each(|record| index.observe(&record));
            Ok(())
        })?;
        let mut pairing = index.pairing(event::read_was_bounded(&read.source_bounds));
        let mut tools = ToolFold::default();
        crate::stream_numbered(backend, session, Some(&read), &mut |turn| {
            for record in event::turn_records(&turn) {
                tools.add(&pairing.emit(record)?);
            }
            Ok(())
        })?;
        let pairs = pairing.finish()?;
        let whole = backend.stream_session(session, &read)?;
        Ok(Self {
            usage: usage::streamed(&whole, tally, &read),
            turns,
            tools: tools.finish(pairs.complete),
            kinds: read.kinds.clone(),
        })
    }

    fn coverage(&self) -> Coverage {
        Coverage {
            turns: self.usage.turns.coverage,
            pairs: PairCoverage::CompleteOnly,
            truncation: self.usage.truncation.clone(),
        }
    }

    /// The session, what its figures cover, and its tools, as a selection
    /// reports each session it read, with its turns by kind and its harness's
    /// declaration.
    pub(crate) fn session_tools(self) -> SessionCount {
        let coverage = self.coverage();
        SessionCount {
            session: self.usage.session,
            coverage,
            durations_ms: self.turns.clock.finish(self.tools.in_tool),
            tools: self.tools.stats,
            turns: self.turns.kinds,
            kinds: self.kinds,
        }
    }

    pub(crate) fn view(self, lineage: &Lineage) -> StatsView {
        let coverage = self.coverage();
        let Self {
            usage,
            turns,
            tools,
            kinds,
        } = self;
        let durations_ms = turns.clock.finish(tools.in_tool);
        let assistant_turns_ms = turns.assistant.finish();
        let warnings = warnings(
            &coverage,
            &turns.kinds,
            kinds.as_ref(),
            &tools.stats,
            durations_ms.as_ref(),
        );
        let usage_stats = usage_stats(&usage);
        StatsView {
            schema: STATS_SCHEMA,
            session: usage.session,
            read: usage.read,
            terminal: usage.terminal,
            text_tail: usage.text_tail,
            content: usage.content,
            coverage,
            turns: turns.kinds,
            kinds,
            tools: tools.stats,
            durations_ms,
            assistant_turns_ms,
            usage: usage_stats,
            lineage: lineage_stats(lineage),
            warnings,
            notes: usage.notes,
        }
    }
}

/// Turns by kind and the recorded clock, folded one turn at a time.
#[derive(Default)]
struct TurnFold {
    kinds: TurnKindCounts,
    clock: Clock,
    assistant: AssistantClock,
}

impl TurnFold {
    fn add(&mut self, turn: &Turn) {
        let counts = &mut self.kinds;
        let slot = match turn.kind {
            TurnKind::Operator => &mut counts.operator,
            TurnKind::Assistant => &mut counts.assistant,
            TurnKind::Tool => &mut counts.tool,
            TurnKind::Reasoning => &mut counts.reasoning,
            TurnKind::Control => &mut counts.control,
            TurnKind::Ambient => &mut counts.ambient,
            TurnKind::Notice => &mut counts.notice,
            TurnKind::Unknown => &mut counts.unknown,
        };
        *slot += 1;
        counts.total += 1;
        if let Some(ts) = turn.ts {
            self.clock.add(ts);
            self.assistant.add(turn, ts);
        }
    }
}

/// What makes two normalized turns the same source record: the reader's own
/// record reference, else the harness's record id, else the turn on its own.
#[derive(PartialEq, Eq)]
enum RecordKey {
    Reference(RecordRef),
    Native(String),
    Turn(usize),
}

impl RecordKey {
    fn of(turn: &Turn) -> Self {
        if let Some(reference) = &turn.record_ref {
            // The record, not the turn or part inside it: the positions are
            // what differ between the turns one record normalizes to.
            let mut record = reference.clone();
            record.part_index = 0;
            record.content_part_index = None;
            return Self::Reference(record);
        }
        if let Some(native_id) = &turn.native_id {
            return Self::Native(native_id.clone());
        }
        Self::Turn(turn.ordinal)
    }
}

/// Whether a turn evidences a model response: the model's own text, its
/// reasoning, or a tool call it made. Role alone cannot say so, because a tool
/// call and a tool result both normalize to a tool turn, and a harness that
/// projects no event for one leaves its provenance unstated; the event kind
/// separates them.
fn is_model_response(turn: &Turn) -> bool {
    match turn.role {
        Role::Assistant | Role::Reasoning => true,
        // One record carrying its own invocation and result is the model's
        // call as much as a separate call record is.
        Role::Tool => turn
            .tool
            .as_ref()
            .is_some_and(|tool| tool.kind == EventKind::ToolCall || tool.self_contained),
        Role::User | Role::System | Role::Developer => false,
    }
}

/// The assistant-turn wall clock, folded one turn at a time. A source record
/// contributes at most one sample, at its first model-response turn, because a
/// record that normalizes to several turns is one record's wall clock rather
/// than several.
#[derive(Default)]
struct AssistantClock {
    current: Option<RecordKey>,
    /// The first timestamp the current record carried.
    current_ts: Option<DateTime<Utc>>,
    /// The first timestamp the record before the current one carried.
    previous_ts: Option<DateTime<Utc>>,
    /// Whether the current record already contributed its sample.
    sampled: bool,
    samples: Vec<i64>,
}

impl AssistantClock {
    fn add(&mut self, turn: &Turn, ts: DateTime<Utc>) {
        let key = RecordKey::of(turn);
        if self.current.as_ref() != Some(&key) {
            self.previous_ts = self.current_ts;
            self.current_ts = None;
            self.current = Some(key);
            self.sampled = false;
        }
        self.current_ts.get_or_insert(ts);
        if self.sampled || !is_model_response(turn) {
            return;
        }
        self.sampled = true;
        let Some(before) = self.previous_ts else {
            return;
        };
        // The record's own stamp, not the turn's, so a record whose parts
        // disagree about the time is still measured once.
        let duration = self
            .current_ts
            .unwrap_or(ts)
            .signed_duration_since(before)
            .num_milliseconds();
        if duration >= 0 {
            self.samples.push(duration);
        }
    }

    /// The distribution, or nothing when no model response had a measurable
    /// preceding record.
    fn finish(mut self) -> Option<AssistantTurnDurations> {
        if self.samples.is_empty() {
            return None;
        }
        self.samples.sort_unstable();
        let at = |percent: usize| {
            let rank = (self.samples.len() * percent).div_ceil(100);
            self.samples[rank - 1]
        };
        Some(AssistantTurnDurations {
            count: self.samples.len(),
            median: at(50),
            p90: at(90),
            max: *self.samples.last().expect("a non-empty distribution"),
        })
    }
}

/// The recorded clock, accumulated over the turns that carry a timestamp.
struct Clock {
    active: i64,
    stretches: StretchFold,
    first: Option<DateTime<Utc>>,
    last: Option<DateTime<Utc>>,
    between_turns_max: Option<i64>,
    counted: usize,
}

impl Default for Clock {
    fn default() -> Self {
        Self {
            active: 0,
            stretches: StretchFold::new(DEFAULT_IDLE_MS),
            first: None,
            last: None,
            between_turns_max: None,
            counted: 0,
        }
    }
}

impl Clock {
    fn add(&mut self, ts: DateTime<Utc>) {
        self.counted += 1;
        self.first.get_or_insert(ts);
        self.last = Some(ts);
        if let Some(gap) = self.stretches.add(ts) {
            if (0..=self.stretches.idle_threshold()).contains(&gap) {
                self.active = self.active.saturating_add(gap);
            }
            if gap >= 0 {
                self.between_turns_max = Some(self.between_turns_max.unwrap_or(gap).max(gap));
            }
        }
    }

    /// The clock, or nothing when no turn the read reached carried a stamp.
    fn finish(self, in_tool: Option<i64>) -> Option<TimeStats> {
        (self.counted > 0).then(|| TimeStats {
            active: (self.counted > 1).then_some(self.active),
            stretches: (self.counted > 1).then_some(self.stretches.count()),
            idle_threshold: (self.counted > 1).then_some(self.stretches.idle_threshold()),
            // One stamp is a moment rather than a span, so a session with a
            // single timestamped turn records no span at all.
            recorded_span: (self.counted > 1)
                .then(|| self.first.zip(self.last))
                .flatten()
                .map(|(first, last)| last.signed_duration_since(first).num_milliseconds()),
            in_tool,
            between_turns_max: self.between_turns_max,
            count_with_timestamps: self.counted,
        })
    }
}

/// What a paired counterpart contributes to a record that carries neither the
/// tool's name nor the outcome: a harness may write either on one half alone.
struct CallFacts {
    name: Option<String>,
    status: Option<String>,
}

struct ToolTally {
    stats: ToolStats,
    in_tool: Option<i64>,
}

const ERROR_STATUS: &str = "error";

/// The tool figures of paired event records, folded one record at a time in
/// the order pairing emits them, where a call always precedes its result.
/// Pairing, and therefore every duration, is the event projection's own; this
/// adds nothing to it. A paired call's name and outcome are kept until its
/// result passes, so memory follows the calls still awaiting one.
#[derive(Default)]
struct ToolFold {
    stats: ToolStats,
    by_name: HashMap<String, ToolNameStats>,
    in_tool: Option<i64>,
    calls: HashMap<PairRef, CallFacts>,
}

impl ToolFold {
    fn add(&mut self, record: &EventRecord) {
        let counterpart = match record.event.kind {
            EventKind::ToolCall => {
                if record.pair.is_some() {
                    self.calls
                        .entry(PairRef {
                            ordinal: record.ordinal,
                            native_id: record.native_id.clone(),
                            record_ref: record.record_ref.clone(),
                        })
                        .or_insert_with(|| CallFacts {
                            name: record.event.name.clone(),
                            status: record.event.status.clone(),
                        });
                }
                None
            }
            EventKind::ToolResult => record
                .pair
                .as_ref()
                .and_then(|pair| self.calls.remove(pair)),
        };
        let name = record
            .event
            .name
            .clone()
            .or_else(|| counterpart.as_ref().and_then(|call| call.name.clone()));
        let own_error = record.event.status.as_deref() == Some(ERROR_STATUS);
        // A harness records the outcome on the call, on the result, or on
        // both. Counting a paired call's error at its result leaves one count
        // per call whichever half carries it.
        let counted_error = match record.event.kind {
            EventKind::ToolCall => own_error && record.pair.is_none(),
            EventKind::ToolResult => {
                own_error
                    || counterpart
                        .as_ref()
                        .is_some_and(|call| call.status.as_deref() == Some(ERROR_STATUS))
            }
        };
        let stats = &mut self.stats;
        match record.event.kind {
            EventKind::ToolCall => stats.calls += 1,
            EventKind::ToolResult => stats.results += 1,
        }
        if counted_error {
            stats.errors += 1;
        }
        if let Some(incomplete) = &record.incomplete {
            let slot = match incomplete {
                Incomplete::NoResultInRead => &mut stats.incomplete.no_result_in_read,
                Incomplete::CallBeforeReadBound => &mut stats.incomplete.call_before_read_bound,
                Incomplete::CallNotRecorded => &mut stats.incomplete.call_not_recorded,
            };
            *slot += 1;
        }
        if let Some(duration) = record.duration_ms {
            self.in_tool = Some(self.in_tool.unwrap_or_default().saturating_add(duration));
        }
        let Some(name) = name else {
            return;
        };
        let entry = self
            .by_name
            .entry(name.clone())
            .or_insert_with(|| ToolNameStats {
                name,
                calls: 0,
                paired: 0,
                errors: 0,
                duration_ms: None,
            });
        if record.event.kind == EventKind::ToolCall {
            entry.calls += 1;
            if record.pair.is_some() {
                entry.paired += 1;
            }
        }
        if counted_error {
            entry.errors += 1;
        }
        if let Some(duration) = record.duration_ms {
            let durations = entry.duration_ms.get_or_insert_with(DurationStats::default);
            durations.total = durations.total.saturating_add(duration);
            durations.max = durations.max.max(duration);
            durations.count += 1;
        }
    }

    /// Close the fold with the pairing's own count of complete pairs.
    fn finish(self, paired: usize) -> ToolTally {
        let mut stats = ToolStats {
            paired,
            by_name: self.by_name.into_values().collect(),
            ..self.stats
        };
        stats.by_name.sort_by(|left, right| {
            right
                .calls
                .cmp(&left.calls)
                .then_with(|| left.name.cmp(&right.name))
        });
        ToolTally {
            stats,
            in_tool: self.in_tool,
        }
    }
}

fn usage_stats(usage: &UsageView) -> Option<UsageStats> {
    if usage.tokens.is_none()
        && usage.cost.is_none()
        && usage.accounting.is_none()
        && usage.measurement_coverage.is_empty()
        && usage.measurement_completeness.is_empty()
    {
        return None;
    }
    // The share of the summed input counters each cache counter accounts for.
    // It needs every counter in its denominator, so a harness that recorded
    // only some of them yields no ratio.
    let context = usage.tokens.as_ref().and_then(|tokens| {
        if !usage
            .measurement_completeness
            .is_complete(&["input", "cache_read", "cache_write"])
        {
            return None;
        }
        let read = tokens.cache_read?;
        let write = tokens.cache_write?;
        let counted = tokens.input? + read + write;
        (counted > 0).then_some((read, write, counted))
    });
    Some(UsageStats {
        cache_read_ratio: context.map(|(read, _, counted)| read as f64 / counted as f64),
        cache_write_ratio: context.map(|(_, write, counted)| write as f64 / counted as f64),
        tokens: usage.tokens.clone(),
        cost: usage.cost.clone(),
        list_price_estimate: usage.list_price_estimate.clone(),
        accounting: usage.accounting.clone(),
        by_model: usage.by_model.clone(),
        measurement_coverage: usage.measurement_coverage.clone(),
        measurement_incomplete: usage.measurement_incomplete.clone(),
        measurement_completeness: usage.measurement_completeness.clone(),
    })
}

fn lineage_stats(lineage: &Lineage) -> Option<LineageStats> {
    if lineage.children.is_empty() {
        return None;
    }
    let mut stats = LineageStats {
        children: lineage.children.len(),
        ..LineageStats::default()
    };
    for child in &lineage.children {
        if child.resolved {
            stats.resolved += 1;
        }
        if let Some(disposition) = &child.disposition {
            *stats.by_disposition.entry(disposition.clone()).or_default() += 1;
        }
    }
    Some(stats)
}

fn warnings(
    coverage: &Coverage,
    turns: &TurnKindCounts,
    kinds: Option<&KindDeclaration>,
    tools: &ToolStats,
    durations: Option<&TimeStats>,
) -> Vec<Warning> {
    let stamped = durations.map_or(0, |durations| durations.count_with_timestamps);
    let undeclared = kinds.is_some_and(|kinds| {
        TurnKind::ALL
            .into_iter()
            .any(|kind| turns.of(kind) > 0 && !kinds.recordable.keeps(kind))
    });
    [
        (
            coverage.turns == TurnCoverage::ReadWindow,
            Warning::ReadWindow,
        ),
        (coverage.truncation.window.is_some(), Warning::TailWindow),
        (turns.unknown > 0, Warning::KindUnknown),
        (undeclared, Warning::KindUndeclared),
        (tools.incomplete.total() > 0, Warning::IncompletePairs),
        (stamped < turns.total, Warning::NoTimestamps),
    ]
    .into_iter()
    .filter_map(|(present, warning)| present.then_some(warning))
    .collect()
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use serde_json::{json, Value};

    use super::*;
    use crate::event::{Bounded, ToolEvent};
    use crate::lineage::ChildRef;
    use crate::model::{
        AccountingBasis, AccountingCoverage, Role, Session, SourceBound, SourceDescriptor, Turn,
    };

    #[test]
    fn active_clock_splits_only_above_threshold_and_omits_insufficient_evidence() {
        let mut clock = Clock {
            stretches: StretchFold::new(90_000),
            ..Clock::default()
        };
        assert!(Clock::default().finish(None).is_none());
        clock.add(Utc.timestamp_opt(0, 0).unwrap());
        let one = serde_json::to_value(clock.finish(None).unwrap()).unwrap();
        for key in ["active", "stretches", "idle_threshold"] {
            assert!(one.get(key).is_none());
        }
        let mut fold = TurnFold::default();
        fold.clock.stretches = StretchFold::new(90_000);
        for (ordinal, ts) in [
            Some(0),
            None,
            Some(90),
            Some(181),
            Some(181),
            Some(180),
            Some(200),
        ]
        .into_iter()
        .enumerate()
        {
            fold.add(&turn(ordinal, TurnKind::Operator, ts));
        }
        let clock = fold.clock.finish(None).unwrap();
        assert_eq!(clock.active, Some(110_000));
        assert_eq!(clock.stretches, Some(2));
        assert_eq!(clock.idle_threshold, Some(90_000));
        assert_eq!(clock.count_with_timestamps, 6);
    }

    fn session() -> Session {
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

    fn turn(ordinal: usize, kind: TurnKind, seconds: Option<i64>) -> Turn {
        Turn {
            origin: None,
            text_truncated: None,
            text_chars: None,
            context_event: None,
            model: None,
            role: match kind {
                TurnKind::Assistant => Role::Assistant,
                TurnKind::Reasoning => Role::Reasoning,
                TurnKind::Tool => Role::Tool,
                _ => Role::User,
            },
            kind,
            text: "fixture envelope".to_owned(),
            ts: seconds.map(|seconds| Utc.timestamp_opt(seconds, 0).unwrap()),
            ordinal,
            native_id: Some(format!("native-{ordinal}")),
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

    fn tool_turn(ordinal: usize, seconds: i64, event: ToolEvent) -> Turn {
        Turn {
            tool: Some(event),
            ..turn(ordinal, TurnKind::Tool, Some(seconds))
        }
    }

    fn call(name: Option<&str>, call_id: &str, status: Option<&str>) -> ToolEvent {
        ToolEvent {
            kind: EventKind::ToolCall,
            subtype: "function_call".to_owned(),
            name: name.map(str::to_owned),
            call_id: Some(call_id.to_owned()),
            status: status.map(str::to_owned),
            arguments: Some(Bounded::from_text("{}")),
            output: None,
            read: None,
            returned_read: None,
            commit_scan: None,
            edit_scan: None,
            completed_ts: None,
            invocations: Vec::new(),
            artifact_references: Vec::new(),
            artifact_consumptions: Vec::new(),
            exit: None,
            self_contained: false,
        }
    }

    fn result(call_id: &str, status: Option<&str>) -> ToolEvent {
        ToolEvent {
            kind: EventKind::ToolResult,
            subtype: "function_call_output".to_owned(),
            name: None,
            call_id: Some(call_id.to_owned()),
            status: status.map(str::to_owned),
            arguments: None,
            output: Some(Bounded::from_text("done")),
            read: None,
            returned_read: None,
            commit_scan: None,
            edit_scan: None,
            completed_ts: None,
            invocations: Vec::new(),
            artifact_references: Vec::new(),
            artifact_consumptions: Vec::new(),
            exit: None,
            self_contained: false,
        }
    }

    fn transcript(session: Session, turns: Vec<Turn>, source: Vec<SourceBound>) -> Transcript {
        Transcript::new(
            session,
            turns,
            Truncation {
                window: None,
                range: None,
                source,
            },
            None,
            Vec::new(),
        )
    }

    #[test]
    fn a_session_with_no_tools_counters_or_children_omits_every_optional_group() {
        let view = stats(
            transcript(
                session(),
                vec![
                    turn(0, TurnKind::Operator, Some(10)),
                    turn(1, TurnKind::Assistant, Some(30)),
                ],
                Vec::new(),
            ),
            &Lineage::default(),
        );
        let value = serde_json::to_value(&view).unwrap();

        assert_eq!(value["schema"], STATS_SCHEMA);
        assert_eq!(
            value["coverage"],
            json!({ "turns": "session", "pairs": "complete-only" })
        );
        assert_eq!(
            value["turns"],
            json!({
                "operator": 1,
                "assistant": 1,
                "tool": 0,
                "reasoning": 0,
                "control": 0,
                "ambient": 0,
                "notice": 0,
                "unknown": 0,
                "total": 2
            })
        );
        assert_eq!(
            value["tools"],
            json!({
                "calls": 0,
                "results": 0,
                "paired": 0,
                "incomplete": {
                    "no-result-in-read": 0,
                    "call-before-read-bound": 0,
                    "call-not-recorded": 0
                },
                "by_name": [],
                "errors": 0
            })
        );
        assert_eq!(
            value["durations_ms"],
            json!({ "active": 20_000, "stretches": 1, "idle_threshold": DEFAULT_IDLE_MS, "recorded_span": 20_000, "between_turns_max": 20_000, "count_with_timestamps": 2 })
        );
        assert_eq!(value["warnings"], json!([]) as Value);
        for absent in ["usage", "lineage"] {
            assert!(value.get(absent).is_none(), "{absent} in {value}");
        }
    }

    /// The tool name and the outcome may each be recorded on one half of a
    /// pair alone, and a failure recorded on both halves is one failure.
    #[test]
    fn an_error_counts_once_per_call_under_the_name_either_half_carries() {
        let combined = ToolEvent {
            subtype: "tool".to_owned(),
            status: Some("error".to_owned()),
            completed_ts: Some(Utc.timestamp_opt(43, 0).unwrap()),
            ..call(Some("edit"), "part-1", None)
        };
        let view = stats(
            transcript(
                session(),
                vec![
                    tool_turn(0, 10, call(Some("read"), "call-1", None)),
                    tool_turn(1, 12, result("call-1", Some("error"))),
                    tool_turn(2, 40, combined),
                ],
                Vec::new(),
            ),
            &Lineage::default(),
        );

        assert_eq!(view.tools.errors, 2);
        assert_eq!(view.tools.calls, 2);
        assert_eq!(view.tools.results, 2);
        assert_eq!(view.tools.paired, 2);
        assert_eq!(
            serde_json::to_value(&view.tools.by_name).unwrap(),
            json!([
                {
                    "name": "edit",
                    "calls": 1,
                    "paired": 1,
                    "errors": 1,
                    "duration_ms": { "total": 3_000, "max": 3_000, "count": 1 }
                },
                {
                    "name": "read",
                    "calls": 1,
                    "paired": 1,
                    "errors": 1,
                    "duration_ms": { "total": 2_000, "max": 2_000, "count": 1 }
                }
            ])
        );
        assert_eq!(view.durations_ms.unwrap().in_tool, Some(5_000));
    }

    /// An unpaired call contributes no duration, and the boundary that left
    /// it unpaired is the bucket it lands in.
    #[test]
    fn an_incomplete_call_is_bucketed_and_times_nothing() {
        let view = stats(
            transcript(
                session(),
                vec![
                    tool_turn(0, 10, call(Some("read"), "call-1", None)),
                    tool_turn(1, 20, result("call-orphan", None)),
                ],
                vec![SourceBound::FileTail { bytes: 4_194_304 }],
            ),
            &Lineage::default(),
        );
        let value = serde_json::to_value(&view).unwrap();

        assert_eq!(
            value["tools"]["incomplete"],
            json!({
                "no-result-in-read": 1,
                "call-before-read-bound": 1,
                "call-not-recorded": 0
            })
        );
        assert_eq!(value["tools"]["paired"], 0);
        assert!(
            value["tools"]["by_name"][0].get("duration_ms").is_none(),
            "{value}"
        );
        assert!(value["durations_ms"].get("in_tool").is_none(), "{value}");
        assert_eq!(value["coverage"]["turns"], "read-window");
        assert_eq!(
            value["coverage"]["truncation"]["source"],
            json!([{ "kind": "file-tail", "bytes": 4_194_304 }])
        );
        assert_eq!(
            value["warnings"],
            json!(["read-window", "incomplete-pairs"])
        );
    }

    /// A ratio is a ratio of recorded counts, and it needs every counter in
    /// its denominator before it can be one.
    #[test]
    fn cache_ratios_need_every_counter_they_divide_by() {
        let mut spender = session();
        spender.tokens = Some(Tokens {
            input: Some(600),
            output: Some(50),
            reasoning: None,
            cache_read: Some(300),
            cache_write: Some(100),
        });
        spender.accounting = Some(Accounting {
            basis: AccountingBasis::RecordedTotal,
            coverage: AccountingCoverage::Session,
            selection: None,
        });
        let with_cache = stats(
            transcript(
                spender.clone(),
                vec![turn(0, TurnKind::Operator, None)],
                Vec::new(),
            ),
            &Lineage::default(),
        );
        let value = serde_json::to_value(&with_cache).unwrap();
        assert_eq!(value["usage"]["cache_read_ratio"], 0.3);
        assert_eq!(value["usage"]["cache_write_ratio"], 0.1);
        assert_eq!(
            value["usage"]["accounting"],
            json!({ "basis": "recorded-total", "coverage": "session" })
        );
        assert!(value.get("durations_ms").is_none(), "{value}");
        assert_eq!(value["warnings"], json!(["no-timestamps"]));

        spender.tokens = Some(Tokens {
            input: Some(600),
            output: Some(50),
            reasoning: None,
            cache_read: Some(300),
            cache_write: None,
        });
        let partial = serde_json::to_value(stats(
            transcript(spender, vec![turn(0, TurnKind::Operator, None)], Vec::new()),
            &Lineage::default(),
        ))
        .unwrap();
        assert_eq!(partial["usage"]["tokens"]["cache_read"], 300);
        for absent in ["cache_read_ratio", "cache_write_ratio"] {
            assert!(
                partial["usage"].get(absent).is_none(),
                "{absent} in {partial}"
            );
        }
    }

    /// Children are counted from the references the store recorded; an
    /// outcome it did not record keys no disposition.
    #[test]
    fn children_are_counted_by_reference_and_by_recorded_outcome() {
        let lineage = Lineage {
            children: vec![
                ChildRef {
                    resolved: true,
                    disposition: Some("completed".to_owned()),
                    ..ChildRef::new("first".to_owned(), "fixture")
                },
                ChildRef {
                    disposition: Some("completed".to_owned()),
                    ..ChildRef::new("second".to_owned(), "fixture")
                },
                ChildRef::new("third".to_owned(), "fixture"),
            ],
            ..Lineage::default()
        };
        let value = serde_json::to_value(stats(
            transcript(
                session(),
                vec![turn(0, TurnKind::Unknown, Some(10))],
                Vec::new(),
            ),
            &lineage,
        ))
        .unwrap();

        assert_eq!(
            value["lineage"],
            json!({
                "children": 3,
                "resolved": 1,
                "by_disposition": { "completed": 2 }
            })
        );
        assert_eq!(value["warnings"], json!(["kind-unknown"]));
    }
}
